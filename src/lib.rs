//! Publicador de sitios estáticos multi-cliente. El header `Host` decide el
//! sitio; todo (sitios, API y salud) va por un solo puerto, el que ve el túnel
//! de Cloudflare.
//!
//! Los archivos viven en MinIO (detrás del trait [`store::Store`]) y los
//! metadatos y las cuotas en Postgres, que es lo que decide qué se sirve.

pub mod config;
pub mod error;
pub mod host;
pub mod secret;
pub mod site;
pub mod store;
pub mod usage;

use std::{sync::Arc, time::Duration};

use axum::{
    extract::State,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use sqlx::PgPool;
use tower_http::trace::TraceLayer;

use crate::{config::Config, error::AppError, store::Store};

/// Tiempo máximo de cada revisión de `/readyz`.
const READY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub store: Arc<dyn Store>,
    pub config: Arc<Config>,
}

pub fn app(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .fallback(not_found)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// El proceso vive.
async fn healthz() -> Response {
    no_store(StatusCode::OK, "ok")
}

/// Listo para recibir tráfico solo si responden Postgres (sin él no se sirve
/// ningún archivo) y MinIO.
async fn readyz(State(state): State<AppState>) -> Response {
    let db = async {
        let ping = sqlx::query("SELECT 1").execute(&state.pool);
        match tokio::time::timeout(READY_TIMEOUT, ping).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("Postgres no respondió a tiempo".to_string()),
        }
    };
    let store = async {
        match tokio::time::timeout(READY_TIMEOUT, state.store.ping()).await {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(_) => Err("MinIO no respondió a tiempo".to_string()),
        }
    };
    let (db, store) = tokio::join!(db, store);

    let mut ready = true;
    if let Err(error) = db {
        tracing::warn!(%error, "readyz: Postgres no responde");
        ready = false;
    }
    if let Err(error) = store {
        tracing::warn!(%error, "readyz: MinIO no responde");
        ready = false;
    }
    if ready {
        no_store(StatusCode::OK, "ok")
    } else {
        no_store(StatusCode::SERVICE_UNAVAILABLE, "no disponible")
    }
}

/// Mientras no se sirven sitios (etapa 2), todo lo demás es 404.
async fn not_found() -> AppError {
    AppError::NotFound
}

fn no_store(status: StatusCode, body: &'static str) -> Response {
    let mut res = (status, body).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}
