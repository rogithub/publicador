//! Salud y arranque, contra Postgres. `#[sqlx::test]` crea una BD temporal por
//! prueba con las migraciones aplicadas; necesita `DATABASE_URL` con un
//! usuario que pueda crear bases (ver "Desarrollo" en el README).

#![allow(clippy::unwrap_used)] // helpers de prueba: un fallo aquí es un fallo de la prueba

use std::{collections::HashMap, sync::Arc};

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    Router,
};
use publicador::{
    app,
    config::Config,
    store::MemoryStore,
    usage::{self, StaleSite},
    AppState,
};
use sqlx::PgPool;
use tower::ServiceExt;

const HOST: &str = "visor.example.com";

fn config() -> Config {
    let vars: HashMap<&str, &str> = [
        ("DATABASE_URL", "postgres://no-se-usa"),
        ("MINIO_ENDPOINT", "http://no-se-usa:9000"),
        ("MINIO_BUCKET", "sitios"),
        ("MINIO_ACCESS_KEY", "publicador"),
        ("MINIO_SECRET_KEY", "no-se-usa"),
        ("SITES", "visor"),
        ("SITE_HOSTS_VISOR", HOST),
        (
            "SITE_TOKEN_VISOR",
            "llave-del-sitio-de-al-menos-32-caracteres",
        ),
    ]
    .into_iter()
    .collect();
    Config::from_lookup(|k| vars.get(k).map(|v| (*v).to_string())).unwrap()
}

fn test_app(pool: PgPool, store: Arc<MemoryStore>) -> Router {
    app(AppState {
        pool,
        store,
        config: Arc::new(config()),
    })
}

async fn get(app: &Router, path: &str) -> (StatusCode, Option<String>) {
    let req = Request::builder()
        .uri(path)
        .header(header::HOST, HOST)
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let cache = res
        .headers()
        .get(header::CACHE_CONTROL)
        .map(|v| v.to_str().unwrap().to_string());
    (res.status(), cache)
}

#[sqlx::test]
async fn healthz_responde(pool: PgPool) {
    let app = test_app(pool, Arc::new(MemoryStore::new()));
    assert_eq!(
        get(&app, "/healthz").await,
        (StatusCode::OK, Some("no-store".into()))
    );
}

#[sqlx::test]
async fn readyz_revisa_postgres_y_minio(pool: PgPool) {
    let store = Arc::new(MemoryStore::new());
    let app = test_app(pool.clone(), Arc::clone(&store));
    assert_eq!(get(&app, "/readyz").await.0, StatusCode::OK);

    store.set_down(true);
    assert_eq!(
        get(&app, "/readyz").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    store.set_down(false);
    assert_eq!(get(&app, "/readyz").await.0, StatusCode::OK);

    pool.close().await;
    assert_eq!(
        get(&app, "/readyz").await,
        (StatusCode::SERVICE_UNAVAILABLE, Some("no-store".into()))
    );
}

#[sqlx::test]
async fn lo_demas_es_404_sin_cache(pool: PgPool) {
    let app = test_app(pool, Arc::new(MemoryStore::new()));
    assert_eq!(
        get(&app, "/cocinas/k3x9a2m7qp/").await,
        (StatusCode::NOT_FOUND, Some("no-store".into()))
    );
}

#[sqlx::test]
async fn registra_sitios_y_avisa_de_los_que_salieron(pool: PgPool) {
    let names = |n: &[&str]| n.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

    usage::ensure_sites(&pool, &names(&["visor", "landing"]))
        .await
        .unwrap();
    // Idempotente.
    usage::ensure_sites(&pool, &names(&["visor", "landing"]))
        .await
        .unwrap();

    // `landing` tiene datos; `vacio` sale de la config sin datos y no se avisa.
    usage::ensure_sites(&pool, &names(&["vacio"]))
        .await
        .unwrap();
    sqlx::query("UPDATE site_usage SET used_bytes = 10, file_count = 1 WHERE site = 'landing'")
        .execute(&pool)
        .await
        .unwrap();

    let stale = usage::stale_sites(&pool, &names(&["visor"])).await.unwrap();
    assert_eq!(
        stale,
        vec![StaleSite {
            site: "landing".into(),
            used_bytes: 10,
            file_count: 1,
        }]
    );

    // No se borra nada.
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM site_usage")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 3);
}
