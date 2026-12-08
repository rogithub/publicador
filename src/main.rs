use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::Context;
use publicador::{
    app,
    config::Config,
    mailbox,
    notify::{Notifier, NtfyNotifier},
    store::S3Store,
    sweep,
    turnstile::CloudflareVerifier,
    usage, AppState,
};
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

    let mailboxes: Vec<(String, String)> = config
        .sites
        .iter()
        .flat_map(|s| s.mailboxes.iter().map(|m| (s.name.clone(), m.name.clone())))
        .collect();
    mailbox::db::ensure_mailboxes(&pool, &mailboxes)
        .await
        .context("no se pudieron registrar los buzones")?;
    for stale in mailbox::db::stale_mailboxes(&pool, &mailboxes).await? {
        tracing::warn!(
            site = %stale.site,
            buzon = %stale.mailbox,
            message_count = stale.message_count,
            "buzón con mensajes que ya no está en la config; sus datos se conservan"
        );
    }

    let store = S3Store::new(&config.minio).context("configuración de MinIO inválida")?;
    let verifier = CloudflareVerifier::new().context("no se pudo armar el cliente de Turnstile")?;
    let topics: Vec<String> = config
        .sites
        .iter()
        .flat_map(|s| {
            s.mailboxes
                .iter()
                .filter(|m| m.ntfy_topic.is_some())
                .map(|m| format!("{}/{}", s.name, m.name))
        })
        .collect();
    let notifier: Option<Arc<dyn Notifier>> = match &config.ntfy {
        Some(ntfy) => {
            if topics.is_empty() {
                tracing::warn!("NTFY_URL está configurado, pero ningún buzón tiene NTFY_TOPIC");
            }
            let n = NtfyNotifier::new(ntfy).context("no se pudo armar el cliente de ntfy")?;
            Some(Arc::new(n))
        }
        None => None,
    };

    let addr = SocketAddr::from(([0, 0, 0, 0], config.port));
    tracing::info!(
        %addr,
        bucket = %config.minio.bucket,
        sites = ?names,
        buzones = ?mailboxes
            .iter()
            .map(|(s, m)| format!("{s}/{m}"))
            .collect::<Vec<_>>(),
        avisos = ?topics,
        "escuchando"
    );

    let state = AppState::new(pool, Arc::new(store), Arc::new(verifier), notifier, config);
    sweep::spawn(state.pool.clone(), Arc::clone(&state.store), names);
    mailbox::retention::spawn(
        state.pool.clone(),
        Arc::clone(&state.store),
        Arc::clone(&state.config),
    );

    let listener = TcpListener::bind(addr).await?;
    // La IP del socket es el respaldo de `CF-Connecting-IP` para los límites
    // por IP (llaves malas y buzón).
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
