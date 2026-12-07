use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::Context;
use publicador::{app, config::Config, store::S3Store, sweep, usage, AppState};
use sqlx::postgres::PgPoolOptions;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .json()
        .init();

    let config = Config::from_env()?;

    let pool = PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(5))
        .connect(config.database_url.expose())
        .await
        .context("no se pudo conectar a Postgres")?;

    sqlx::migrate!()
        .run(&pool)
        .await
        .context("no se pudieron aplicar las migraciones")?;

    let names = config.sites.names();
    usage::ensure_sites(&pool, &names)
        .await
        .context("no se pudieron registrar los sitios")?;
    for stale in usage::stale_sites(&pool, &names).await? {
        tracing::warn!(
            site = %stale.site,
            used_bytes = stale.used_bytes,
            file_count = stale.file_count,
            "sitio con archivos que ya no está en SITES; sus datos se conservan"
        );
    }

    let store = S3Store::new(&config.minio).context("configuración de MinIO inválida")?;

    let addr = SocketAddr::from(([0, 0, 0, 0], config.port));
    tracing::info!(
        %addr,
        bucket = %config.minio.bucket,
        sites = ?names,
        "escuchando"
    );

    let state = AppState::new(pool, Arc::new(store), config);
    sweep::spawn(state.pool.clone(), Arc::clone(&state.store), names);

    let listener = TcpListener::bind(addr).await?;
    // La IP del socket es el respaldo de `CF-Connecting-IP` para el límite de
    // llaves malas.
    let app = app(state).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    Ok(())
}

/// SIGTERM (Kubernetes) o Ctrl+C.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("apagando");
}
