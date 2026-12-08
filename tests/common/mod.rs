//! Lo que comparten las pruebas de punta a punta: una config con dos sitios,
//! la app armada con `MemoryStore` y la siembra directa de archivos (sin pasar
//! por la API, que llega en la etapa 3).

// Cada archivo de `tests/` compila este módulo por su cuenta y no usa todo.
#![allow(dead_code)]
#![allow(clippy::unwrap_used)] // helpers de prueba: un fallo aquí es un fallo de la prueba

use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};

use axum::{
    body::Body,
    http::{header, HeaderMap, Method, Request, StatusCode},
    Router,
};
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use http_body_util::BodyExt;
use publicador::{
    app,
    config::Config,
    mailbox,
    notify::{FakeNotifier, Notifier},
    store::{MemoryStore, ObjectKey, Store},
    turnstile::FakeVerifier,
    usage, AppState,
};
use sqlx::PgPool;
use tower::ServiceExt;

pub mod buzon;

/// Sitio `visor`, con dos hosts.
pub const HOST: &str = "visor.example.com";
pub const HOST_ALIAS: &str = "v.example.com";
/// Sitio `landing`.
pub const HOST_LANDING: &str = "landing.example.com";

pub const TOKEN_VISOR: &str = "llave-del-sitio-de-al-menos-32-caracteres";
pub const TOKEN_LANDING: &str = "otra-llave-de-sitio-de-al-menos-32-caracteres";

pub fn config() -> Config {
    config_with(&[])
}

/// La config base con algunas variables cambiadas o agregadas.
pub fn config_with(extra: &[(&str, &str)]) -> Config {
    let hosts = format!("{HOST},{HOST_ALIAS}");
    let mut vars: HashMap<&str, &str> = [
        ("DATABASE_URL", "postgres://no-se-usa"),
        ("MINIO_ENDPOINT", "http://no-se-usa:9000"),
        ("MINIO_BUCKET", "sitios"),
        ("MINIO_ACCESS_KEY", "publicador"),
        ("MINIO_SECRET_KEY", "no-se-usa"),
        ("SITES", "visor,landing"),
        ("SITE_HOSTS_VISOR", hosts.as_str()),
        ("SITE_TOKEN_VISOR", TOKEN_VISOR),
        ("SITE_HOSTS_LANDING", HOST_LANDING),
        ("SITE_TOKEN_LANDING", TOKEN_LANDING),
    ]
    .into_iter()
    .collect();
    vars.extend(extra.iter().copied());
    Config::from_lookup(|k| vars.get(k).map(|v| (*v).to_string())).unwrap()
}

/// La app con su BD temporal y un `MemoryStore`, con las filas de
/// `site_usage` creadas como al arrancar.
pub async fn test_app(pool: PgPool, store: Arc<MemoryStore>) -> Router {
    test_app_with(pool, store, config()).await
}

pub async fn test_app_with(pool: PgPool, store: Arc<MemoryStore>, config: Config) -> Router {
    let verifier = Arc::new(FakeVerifier::new(HOST));
    test_app_full(pool, store, verifier, config).await
}

/// Con el verificador de Turnstile a la mano (para tirarlo o contar llamadas).
pub async fn test_app_full(
    pool: PgPool,
    store: Arc<MemoryStore>,
    verifier: Arc<FakeVerifier>,
    config: Config,
) -> Router {
    test_app_notify(pool, store, verifier, None, config).await
}

/// Con avisos: `notifier` hace las veces de ntfy.
pub async fn test_app_notify(
    pool: PgPool,
    store: Arc<MemoryStore>,
    verifier: Arc<FakeVerifier>,
    notifier: Option<Arc<FakeNotifier>>,
    config: Config,
) -> Router {
    usage::ensure_sites(&pool, &config.sites.names())
        .await
        .unwrap();
    let mailboxes: Vec<(String, String)> = config
        .sites
        .iter()
        .flat_map(|s| s.mailboxes.iter().map(|m| (s.name.clone(), m.name.clone())))
        .collect();
    mailbox::db::ensure_mailboxes(&pool, &mailboxes)
        .await
        .unwrap();
    let notifier = notifier.map(|n| n as Arc<dyn Notifier>);
    app(AppState::new(pool, store, verifier, notifier, config))
}

/// Un sha256 de mentira pero estable: en la etapa 2 nadie lo recalcula.
pub fn fake_sha256(data: &[u8]) -> String {
    let mut h = DefaultHasher::new();
    data.hash(&mut h);
    format!("{:064x}", h.finish())
}

/// Siembra un archivo publicado: el objeto en el almacenamiento y su fila en
/// `files`, como lo dejará la API de subida.
pub async fn seed(
    pool: &PgPool,
    store: &MemoryStore,
    site: &str,
    path: &str,
    data: &[u8],
    content_type: &str,
) {
    let key = format!("{site}/{path}@v1");
    seed_row(pool, site, path, &key, data, content_type).await;
    let body = Bytes::copy_from_slice(data);
    store
        .put(
            &ObjectKey::new(key).unwrap(),
            stream::once(async move { Ok(body) }).boxed(),
        )
        .await
        .unwrap();
}

/// Solo la fila, con la clave que se quiera (para probar incoherencias).
pub async fn seed_row(
    pool: &PgPool,
    site: &str,
    path: &str,
    object_key: &str,
    data: &[u8],
    content_type: &str,
) {
    sqlx::query(
        "INSERT INTO files (site, path, object_key, size_bytes, sha256, content_type)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(site)
    .bind(path)
    .bind(object_key)
    .bind(i64::try_from(data.len()).unwrap())
    .bind(fake_sha256(data))
    .bind(content_type)
    .execute(pool)
    .await
    .unwrap();
}

pub struct TestResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl TestResponse {
    pub fn header(&self, name: header::HeaderName) -> Option<&str> {
        self.headers.get(name).map(|v| v.to_str().unwrap())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// Una petición con `host` (o sin `Host` si es `None`) y headers extra.
pub async fn send(
    app: &Router,
    method: Method,
    host: Option<&str>,
    uri: &str,
    headers: &[(header::HeaderName, &str)],
) -> TestResponse {
    send_body(app, method, host, uri, headers, Body::empty()).await
}

/// Como [`send`], con cuerpo.
pub async fn send_body(
    app: &Router,
    method: Method,
    host: Option<&str>,
    uri: &str,
    headers: &[(header::HeaderName, &str)],
    body: Body,
) -> TestResponse {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(host) = host {
        req = req.header(header::HOST, host);
    }
    for (name, value) in headers {
        req = req.header(name.clone(), *value);
    }
    request(app, req.body(body).unwrap()).await
}

/// Manda una petición ya armada y junta la respuesta.
pub async fn request(app: &Router, req: Request<Body>) -> TestResponse {
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    TestResponse {
        status,
        headers,
        body,
    }
}

/// `GET` al sitio `visor`.
pub async fn get(app: &Router, uri: &str) -> TestResponse {
    send(app, Method::GET, Some(HOST), uri, &[]).await
}
