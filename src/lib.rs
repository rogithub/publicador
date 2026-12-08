//! Publicador de sitios estáticos multi-cliente. El header `Host` decide el
//! sitio; todo (sitios, API y salud) va por un solo puerto, el que ve el túnel
//! de Cloudflare.
//!
//! Los archivos viven en MinIO (detrás del trait [`store::Store`]) y los
//! metadatos y las cuotas en Postgres, que es lo que decide qué se sirve.

pub mod api;
pub mod auth;
pub mod config;
pub mod content_type;
pub mod error;
pub mod files;
pub mod host;
pub mod ip;
pub mod mailbox;
pub mod notify;
pub mod objects;
pub mod path;
pub mod quota;
pub mod range;
pub mod ratelimit;
pub mod secret;
pub mod serve;
pub mod site;
pub mod store;
pub mod sweep;
pub mod turnstile;
pub mod upload;
pub mod usage;

use std::{sync::Arc, time::Duration};

use axum::{
    extract::DefaultBodyLimit,
    extract::State,
    http::{header, HeaderValue, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use sqlx::PgPool;
use tower_http::trace::TraceLayer;

use crate::{
    config::Config,
    error::AppError,
    notify::{Dispatcher, Notifier},
    ratelimit::RateLimiter,
    store::Store,
    turnstile::Verifier,
    upload::UploadSlots,
};

/// Tiempo máximo de cada revisión de `/readyz`.
const READY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub store: Arc<dyn Store>,
    pub config: Arc<Config>,
    /// Subidas por minuto por sitio y llaves malas por minuto por IP.
    pub limiter: Arc<RateLimiter>,
    /// Lugares para subir en todo el servicio.
    pub uploads: Arc<UploadSlots>,
    /// Envíos al buzón por IP y por hilo. Aparte del de la API: un ataque al
    /// formulario público no llena el mapa con el que se cuentan las subidas.
    pub mailbox_limiter: Arc<RateLimiter>,
    /// Lugares para envíos con fotos, aparte de los de la API.
    pub mailbox_slots: Arc<UploadSlots>,
    pub verifier: Arc<dyn Verifier>,
    /// Avisos por ntfy; `None` si no está configurado (ningún buzón avisa).
    pub notices: Option<Dispatcher>,
}

impl AppState {
    pub fn new(
        pool: PgPool,
        store: Arc<dyn Store>,
        verifier: Arc<dyn Verifier>,
        notifier: Option<Arc<dyn Notifier>>,
        config: Config,
    ) -> Self {
        let wait = config.uploads.queue_wait;
        let uploads = UploadSlots::new(config.uploads.max_concurrent, wait);
        let mailbox_slots = UploadSlots::new(config.mailbox.max_concurrent, wait);
        Self {
            pool,
            store,
            config: Arc::new(config),
            limiter: Arc::new(RateLimiter::new()),
            uploads: Arc::new(uploads),
            mailbox_limiter: Arc::new(RateLimiter::new()),
            mailbox_slots: Arc::new(mailbox_slots),
            verifier,
            notices: notifier.map(Dispatcher::new),
        }
    }
}

pub fn app(state: AppState) -> Router {
    // La API pide la llave en todo `/_api`, también en rutas que no existen,
    // para no revelar cuáles hay. Nada de ahí se guarda en caché.
    let api = api::router()
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_site_key,
        ))
        .layer(middleware::map_response(no_store_response));
    // El buzón público: sin llave, el `Host` decide el sitio.
    let mailbox = post(mailbox::submit::submit)
        // El tope real lo pone `submit.rs`, también sin `Content-Length`.
        .layer(DefaultBodyLimit::disable())
        .fallback(|| async { AppError::MethodNotAllowed { allow: "POST" } })
        .layer(middleware::map_response(no_store_response));
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/_buzon/{buzon}/{hilo}", mailbox)
        .nest("/_api", api)
        // Todo lo demás es de los sitios (el `Host` decide cuál).
        .fallback(serve::site_file)
        .layer(middleware::map_response(nosniff))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// El proceso vive.
async fn healthz() -> Response {
    no_store(StatusCode::OK, "ok")
}

/// Listo para recibir tráfico si responde Postgres: sin él no se sirve nada.
///
/// MinIO **no** decide: con una réplica, un parpadeo de MinIO sacaría al pod
/// del Service y se caería todo, incluso los `HEAD` y `304` que no lo tocan.
/// Su estado queda en el log y en el cuerpo de la respuesta.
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

    let store_ok = match store {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "readyz: MinIO no responde (el pod sigue listo)");
            false
        }
    };
    match (db, store_ok) {
        (Err(error), _) => {
            tracing::warn!(%error, "readyz: Postgres no responde");
            no_store(StatusCode::SERVICE_UNAVAILABLE, "no disponible: Postgres")
        }
        (Ok(()), true) => no_store(StatusCode::OK, "ok"),
        (Ok(()), false) => no_store(StatusCode::OK, "ok; MinIO no responde"),
    }
}

/// En toda respuesta, también en los errores: el navegador usa el
/// `Content-Type` que mandamos y no adivina otro.
async fn nosniff(mut res: Response) -> Response {
    res.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

async fn no_store_response(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn no_store(status: StatusCode, body: &'static str) -> Response {
    let mut res = (status, body).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}
