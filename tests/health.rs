//! Salud y arranque, contra Postgres. `#[sqlx::test]` crea una BD temporal por
//! prueba con las migraciones aplicadas; necesita `DATABASE_URL` con un
//! usuario que pueda crear bases (ver "Desarrollo" en el README).

#![allow(clippy::unwrap_used)] // helpers de prueba: un fallo aquí es un fallo de la prueba

mod common;

use std::sync::Arc;

use axum::{
    http::{header, Method, StatusCode},
    Router,
};
use publicador::{
    store::MemoryStore,
    usage::{self, StaleSite},
};
use sqlx::PgPool;

use common::{send, test_app};

async fn get(app: &Router, path: &str) -> (StatusCode, Option<String>) {
    let res = common::get(app, path).await;
    let cache = res.header(header::CACHE_CONTROL).map(str::to_string);
    (res.status, cache)
}

#[sqlx::test]
async fn healthz_responde(pool: PgPool) {
    let app = test_app(pool, Arc::new(MemoryStore::new())).await;
    assert_eq!(
        get(&app, "/healthz").await,
        (StatusCode::OK, Some("no-store".into()))
    );
}

#[sqlx::test]
async fn readyz_depende_solo_de_postgres(pool: PgPool) {
    let store = Arc::new(MemoryStore::new());
    let app = test_app(pool.clone(), Arc::clone(&store)).await;
    let readyz = |app: Router| async move {
        let res = common::get(&app, "/readyz").await;
        (res.status, String::from_utf8(res.body.to_vec()).unwrap())
    };
    assert_eq!(readyz(app.clone()).await, (StatusCode::OK, "ok".into()));

    // MinIO caído no saca al pod del Service: solo se avisa.
    store.set_down(true);
    assert_eq!(
        readyz(app.clone()).await,
        (StatusCode::OK, "ok; MinIO no responde".into())
    );
    store.set_down(false);
    assert_eq!(readyz(app.clone()).await, (StatusCode::OK, "ok".into()));

    pool.close().await;
    assert_eq!(
        get(&app, "/readyz").await,
        (StatusCode::SERVICE_UNAVAILABLE, Some("no-store".into()))
    );
}

#[sqlx::test]
async fn lo_demas_es_404_sin_cache(pool: PgPool) {
    let app = test_app(pool, Arc::new(MemoryStore::new())).await;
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

#[sqlx::test]
async fn las_sondas_no_dependen_del_host(pool: PgPool) {
    let app = test_app(pool, Arc::new(MemoryStore::new())).await;
    for host in [None, Some(""), Some("10.42.0.7:3000"), Some("otro.com")] {
        for path in ["/healthz", "/readyz"] {
            let res = send(&app, Method::GET, host, path, &[]).await;
            assert_eq!(res.status, StatusCode::OK, "{path} con Host {host:?}");
        }
    }
}
