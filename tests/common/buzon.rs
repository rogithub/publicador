//! Lo que comparten las pruebas del buzón: el `multipart/form-data` armado a
//! mano, el envío, la lectura con la llave y la invariante del uso.

use axum::{
    body::Body,
    http::{header, HeaderName, Method, StatusCode},
    Router,
};
use publicador::store::MemoryStore;
use sqlx::PgPool;

use super::{send, send_body, TestResponse, HOST, TOKEN_VISOR};

pub const BOUNDARY: &str = "limite-de-prueba-7MA4YWxkTrZu0gW";
pub const CF_IP: HeaderName = HeaderName::from_static("cf-connecting-ip");

/// Un `multipart/form-data` armado a mano, en el orden en que se agregan las
/// partes.
#[derive(Default, Clone)]
pub struct Form {
    body: Vec<u8>,
}

impl Form {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(mut self, name: &str, value: &str) -> Self {
        self.part(
            &format!("Content-Disposition: form-data; name=\"{name}\""),
            value.as_bytes(),
        );
        self
    }

    pub fn file(mut self, name: &str, filename: &str, data: &[u8]) -> Self {
        self.part(
            &format!(
                "Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: image/jpeg"
            ),
            data,
        );
        self
    }

    pub fn photo(self, data: &[u8]) -> Self {
        self.file("fotos", "foto.jpg", data)
    }

    pub fn part(&mut self, headers: &str, data: &[u8]) {
        self.body
            .extend_from_slice(format!("--{BOUNDARY}\r\n{headers}\r\n\r\n").as_bytes());
        self.body.extend_from_slice(data);
        self.body.extend_from_slice(b"\r\n");
    }

    pub fn build(mut self) -> Vec<u8> {
        self.body
            .extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
        self.body
    }
}

pub fn content_type() -> String {
    format!("multipart/form-data; boundary={BOUNDARY}")
}

pub fn filler(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

pub fn jpeg(n: usize) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
    v.extend(filler(n - 4));
    v
}

pub fn png(n: usize) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.extend(filler(n - 8));
    v
}

pub fn webp(n: usize) -> Vec<u8> {
    let mut v = b"RIFF\0\0\0\0WEBP".to_vec();
    v.extend(filler(n - 12));
    v
}

/// `POST /_buzon/{buzon}/{hilo}` a `host` con headers extra.
pub async fn post_to(
    app: &Router,
    host: &str,
    path: &str,
    form: Form,
    extra: &[(HeaderName, &str)],
) -> TestResponse {
    let body = form.build();
    let len = body.len().to_string();
    let ct = content_type();
    let mut headers = vec![
        (header::CONTENT_TYPE, ct.as_str()),
        (header::CONTENT_LENGTH, len.as_str()),
    ];
    headers.extend(extra.iter().cloned());
    send_body(
        app,
        Method::POST,
        Some(host),
        &format!("/_buzon/{path}"),
        &headers,
        Body::from(body),
    )
    .await
}

pub async fn post(app: &Router, path: &str, form: Form) -> TestResponse {
    post_to(app, HOST, path, form, &[]).await
}

/// Un mensaje que pasa, con el texto dado; devuelve su id.
pub async fn post_ok(app: &Router, path: &str, text: &str) -> String {
    let res = post(app, path, Form::new().text("texto", text)).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.body);
    res.json()["id"].as_str().unwrap().to_string()
}

pub fn auth(token: &str) -> String {
    format!("Bearer {token}")
}

/// Una petición a `/_api/buzon/…` de `visor` con su llave.
pub async fn api(app: &Router, method: Method, uri: &str) -> TestResponse {
    let key = auth(TOKEN_VISOR);
    send(
        app,
        method,
        Some(HOST),
        &format!("/_api/buzon/{uri}"),
        &[(header::AUTHORIZATION, &key)],
    )
    .await
}

/// `(used_bytes, message_count)` del buzón, comprobando que coinciden con
/// los mensajes y las fotos.
pub async fn usage(pool: &PgPool, site: &str, mailbox: &str) -> (i64, i64) {
    let usage: (i64, i64) = sqlx::query_as(
        "SELECT used_bytes, message_count FROM mailbox_usage WHERE site = $1 AND mailbox = $2",
    )
    .bind(site)
    .bind(mailbox)
    .fetch_one(pool)
    .await
    .unwrap();
    let real: (i64, i64) = sqlx::query_as(
        "SELECT (COALESCE((SELECT SUM(size_bytes) FROM messages WHERE site = $1 AND mailbox = $2), 0)
               + COALESCE((SELECT SUM(p.size_bytes) FROM photos p JOIN messages m ON m.id = p.message_id
                           WHERE m.site = $1 AND m.mailbox = $2), 0))::bigint,
                (SELECT count(*) FROM messages WHERE site = $1 AND mailbox = $2)",
    )
    .bind(site)
    .bind(mailbox)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(usage, real, "mailbox_usage no cuadra para {site}/{mailbox}");
    usage
}

pub fn photo_keys(store: &MemoryStore) -> Vec<String> {
    store
        .keys()
        .into_iter()
        .map(|k| k.to_string())
        .filter(|k| k.starts_with("_buzon/"))
        .collect()
}
