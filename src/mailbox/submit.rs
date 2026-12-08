//! `POST /_buzon/{buzon}/{hilo}`: un visitante manda un mensaje, sin llave.
//!
//! Lo barato va primero (buzón, origen, hilo, límites, tamaño declarado, lugar
//! en el buzón) y solo después se lee el cuerpo. El formulario se lee en
//! orden, en streaming: las fotos van directo a MinIO sin juntarse en
//! memoria, y el token de Turnstile se verifica en cuanto llega, antes de la
//! primera foto.

use std::{
    error::Error,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    extract::{rejection::PathRejection, ConnectInfo, Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use multer::{Field, Multipart};
use serde_json::{json, Value};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use crate::{
    api::content_length,
    error::{AppError, AppResult},
    host::{normalize_host, ResolvedSite},
    ip,
    mailbox::{
        self,
        config::Mailbox,
        db::{self, CommitError, Full, NewMessage, NewPhoto},
        magic, photos_prefix, validate_data, validate_name, validate_text, Thread, MAX_DATA_BYTES,
        MAX_NAME_CHARS, MAX_PHOTOS, MAX_PHOTO_BYTES, MAX_TEXT_CHARS,
    },
    notify::Notice,
    objects::delete_later,
    secret::Secret,
    site::Site,
    store::{BodyError, BodyStream, ObjectKey, StoreError},
    turnstile::{self, MAX_TOKEN_LEN},
    upload::{self, Limit, Meter, UploadError},
    AppState,
};

/// El campo que agrega el widget de Turnstile al formulario.
pub const TURNSTILE_FIELD: &str = "cf-turnstile-response";
/// Todo el formulario: las 5 fotos más 64 KB para texto, nombre, datos, token
/// y encabezados de las partes.
pub const MAX_BODY_BYTES: u64 = MAX_PHOTOS as u64 * MAX_PHOTO_BYTES + 64 * 1024;
/// Lo que se lee de `texto` y `nombre` antes de contar caracteres: hasta 4
/// bytes por carácter, más los `\r` del navegador.
const MAX_TEXT_BYTES: usize = MAX_TEXT_CHARS * 5;
const MAX_NAME_BYTES: usize = MAX_NAME_CHARS * 5;
const VERIFIER_RETRY_SECS: u64 = 10;

/// Lo que se anota en el log de cada envío.
#[derive(Default)]
struct Progress {
    received: u64,
    photos: usize,
}

/// `POST /_buzon/{buzon}/{hilo}`. Una línea de log por envío, salga como
/// salga, sin la IP ni el contenido.
pub async fn submit(
    State(state): State<AppState>,
    ResolvedSite(site): ResolvedSite,
    path: Result<Path<(String, String)>, PathRejection>,
    socket: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Ok(Path((mailbox, thread))) = path else {
        return AppError::BadRequest("ruta del buzón inválida".into()).into_response();
    };
    let started = Instant::now();
    let ip = ip::client_ip(&headers, socket.as_ref().map(|Extension(c)| c));
    let mut progress = Progress::default();
    let result = receive(
        &state,
        &site,
        &mailbox,
        &thread,
        ip,
        &headers,
        body,
        &mut progress,
    )
    .await;

    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match result {
        Ok(id) => {
            tracing::info!(
                site = %site.name,
                buzon = %mailbox,
                hilo = %thread,
                fotos = progress.photos,
                bytes = progress.received,
                ms,
                status = 201,
                "buzón: mensaje"
            );
            notify(&state, &site, &mailbox, &thread, progress.photos);
            (StatusCode::CREATED, Json(json!({ "id": id }))).into_response()
        }
        Err(err) => {
            tracing::warn!(
                site = %site.name,
                buzon = %mailbox,
                hilo = %thread,
                fotos = progress.photos,
                bytes = progress.received,
                ms,
                status = err.status().as_u16(),
                motivo = err.reason(),
                "buzón: mensaje rechazado"
            );
            err.into_response()
        }
    }
}

/// Avisa del mensaje ya guardado, si el buzón tiene tema. No espera a ntfy
/// ni puede fallar: el envío ya salió bien. Solo van el sitio, el buzón, el
/// hilo y cuántas fotos; nada de lo que escribió el visitante.
fn notify(state: &AppState, site: &Site, mailbox_name: &str, thread: &str, photos: usize) {
    let (Some(notices), Some(topic)) = (
        state.notices.as_ref(),
        site.mailbox(mailbox_name)
            .and_then(|m| m.ntfy_topic.as_deref()),
    ) else {
        return;
    };
    let notice = Notice {
        site: site.name.clone(),
        mailbox: mailbox_name.to_string(),
        thread: thread.to_string(),
        photos,
    };
    notices.dispatch(topic, notice);
}

#[allow(clippy::too_many_arguments)]
async fn receive(
    state: &AppState,
    site: &Site,
    mailbox_name: &str,
    thread: &str,
    ip: Option<IpAddr>,
    headers: &HeaderMap,
    body: Body,
    progress: &mut Progress,
) -> AppResult<Uuid> {
    let mailbox = mailbox::find(site, mailbox_name)?;
    if !origin_allowed(headers, site) {
        return Err(AppError::Forbidden("origen no permitido".into()));
    }
    let thread = Thread::new(thread)?;
    check_limits(state, site, mailbox, &thread, ip)?;

    if content_length(headers).is_some_and(|n| n > MAX_BODY_BYTES) {
        return Err(AppError::PayloadTooLarge);
    }
    let boundary = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| multer::parse_boundary(ct).ok())
        .ok_or_else(|| AppError::BadRequest("se espera multipart/form-data".into()))?;
    let room = db::room(&state.pool, &site.name, &mailbox.name, &thread).await?;
    // Todo mensaje ocupa al menos un byte (el texto es obligatorio).
    room.check(mailbox, 1).map_err(full)?;

    // El cuerpo entero, con tope y timeouts: también corta un cuerpo sin
    // `Content-Length` o un cliente que se queda quieto.
    let uploads = &state.config.uploads;
    let meter = Meter {
        cap: MAX_BODY_BYTES,
        cap_kind: Limit::File,
        idle: uploads.idle_timeout,
        deadline: tokio::time::Instant::now() + uploads.total_timeout,
    };
    let (stream, receipt) = upload::metered(body.into_data_stream(), meter);
    let mut form = Form {
        state,
        site,
        mailbox,
        thread: &thread,
        ip,
        bytes_left: room.bytes_left(mailbox),
        verified: false,
        photos: Vec::new(),
        slot: None,
    };
    let read = form.read(Multipart::new(stream, boundary)).await;
    progress.received = receipt.received();
    progress.photos = form.photos.len();

    let result = match read {
        Ok(fields) => commit(state, site, mailbox, &thread, &fields, &form.photos).await,
        Err(e) => Err(e),
    };
    if result.is_err() {
        // Las fotos que ya están en MinIO no quedaron registradas: nadie las
        // ve, y si esto falla las recoge la limpieza.
        let keys = form.photos.iter().map(|p| p.object_key.clone()).collect();
        let prefix = mailbox::photos_prefix(&site.name, &mailbox.name);
        delete_later(&state.store, &prefix, keys, Duration::ZERO).await;
    }
    result
}

/// Un formulario ajeno no puede mandar al buzón desde el navegador: si viene
/// `Origin`, tiene que ser un host del sitio. Sin `Origin` (curl, una app) se
/// deja pasar; para eso está Turnstile.
fn origin_allowed(headers: &HeaderMap, site: &Site) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    origin
        .to_str()
        .ok()
        .and_then(|o| {
            o.strip_prefix("https://")
                .or_else(|| o.strip_prefix("http://"))
        })
        .filter(|host| !host.contains('/'))
        .and_then(normalize_host)
        .is_some_and(|host| site.hosts.contains(&host))
}

/// Por IP real y por hilo; los dos cuentan al entrar.
fn check_limits(
    state: &AppState,
    site: &Site,
    mailbox: &Mailbox,
    thread: &Thread,
    ip: Option<IpAddr>,
) -> AppResult<()> {
    let limits = &state.config.mailbox;
    let now = Instant::now();
    let too_many = |r: crate::ratelimit::RetryAfter| AppError::TooManyRequests { retry_after: r.0 };
    state
        .mailbox_limiter
        .check(
            &format!("ip:{}", ip::limit_key(ip)),
            limits.per_ip_per_min,
            now,
        )
        .map_err(too_many)?;
    state
        .mailbox_limiter
        .check(
            &format!("hilo:{}/{}/{thread}", site.name, mailbox.name),
            limits.per_thread_per_min,
            now,
        )
        .map_err(too_many)
}

fn full(f: Full) -> AppError {
    AppError::MailboxFull(f.message())
}

/// Lo que llegó en el formulario, ya validado (las fotos quedan en [`Form`]).
struct Fields {
    text: String,
    name: Option<String>,
    /// El JSON y cuántos bytes medía al llegar.
    data: Option<(Value, usize)>,
}

struct Form<'a> {
    state: &'a AppState,
    site: &'a Site,
    mailbox: &'a Mailbox,
    thread: &'a Thread,
    ip: Option<IpAddr>,
    /// Lo que queda de cuota del buzón; acota cada foto.
    bytes_left: u64,
    verified: bool,
    /// Las fotos ya guardadas en MinIO, para registrarlas o borrarlas.
    photos: Vec<NewPhoto>,
    /// Lugar en el semáforo del buzón, tomado con la primera foto.
    slot: Option<OwnedSemaphorePermit>,
}

impl Form<'_> {
    async fn read(&mut self, mut multipart: Multipart<'static>) -> AppResult<Fields> {
        let mut text: Option<String> = None;
        let mut name: Option<Option<String>> = None;
        let mut data: Option<(Value, usize)> = None;
        let mut token_seen = false;

        while let Some(field) = multipart.next_field().await.map_err(form_error)? {
            let field_name = field.name().unwrap_or_default().to_string();
            match field_name.as_str() {
                "texto" => {
                    once(text.is_some(), "texto")?;
                    let raw = read_string(field, MAX_TEXT_BYTES, "texto").await?;
                    text = Some(validate_text(&raw)?);
                }
                "nombre" => {
                    once(name.is_some(), "nombre")?;
                    let raw = read_string(field, MAX_NAME_BYTES, "nombre").await?;
                    name = Some(validate_name(&raw)?);
                }
                "datos" => {
                    once(data.is_some(), "datos")?;
                    let raw = read_bytes(field, MAX_DATA_BYTES, "datos").await?;
                    data = Some((validate_data(&raw)?, raw.len()));
                }
                TURNSTILE_FIELD => {
                    once(token_seen, TURNSTILE_FIELD)?;
                    token_seen = true;
                    let token = read_string(field, MAX_TOKEN_LEN, TURNSTILE_FIELD).await?;
                    let mailbox = self.mailbox;
                    // En un buzón sin Turnstile el token se ignora.
                    if let Some(secret) = &mailbox.turnstile_secret {
                        self.verify(secret, token.trim()).await?;
                    }
                }
                "fotos" => self.photo(field).await?,
                other => {
                    let shown: String = other.chars().take(40).collect();
                    return Err(AppError::BadRequest(format!(
                        "campo desconocido: '{shown}'"
                    )));
                }
            }
        }

        let text = text.ok_or_else(|| AppError::BadRequest("falta el texto".into()))?;
        if self.mailbox.turnstile_secret.is_some() && !self.verified {
            return Err(AppError::Forbidden(format!(
                "falta la verificación anti-robots ({TURNSTILE_FIELD})"
            )));
        }
        Ok(Fields {
            text,
            name: name.flatten(),
            data,
        })
    }

    async fn verify(&mut self, secret: &Secret, token: &str) -> AppResult<()> {
        let rejected = || AppError::Forbidden("no pasó la verificación anti-robots".into());
        if token.is_empty() {
            return Err(rejected());
        }
        match self.state.verifier.verify(secret, token, self.ip).await {
            Ok(v) if turnstile::accepted(&v, &self.site.hosts) => {
                self.verified = true;
                Ok(())
            }
            Ok(v) => {
                tracing::info!(
                    site = %self.site.name,
                    buzon = %self.mailbox.name,
                    hostname = ?v.hostname,
                    codes = ?v.error_codes,
                    "turnstile: rechazado"
                );
                Err(rejected())
            }
            Err(error) => {
                tracing::error!(
                    site = %self.site.name,
                    buzon = %self.mailbox.name,
                    %error,
                    "turnstile: no se pudo verificar"
                );
                Err(AppError::VerifierDown {
                    retry_after: VERIFIER_RETRY_SECS,
                })
            }
        }
    }

    /// Una foto: se miran sus primeros bytes y, si es JPG, PNG o WebP, pasa en
    /// streaming a MinIO. Una parte vacía (un `<input type=file>` sin
    /// archivo) se ignora.
    async fn photo(&mut self, mut field: Field<'static>) -> AppResult<()> {
        let head = read_head(&mut field).await?;
        if head.is_empty() {
            return Ok(());
        }
        if self.mailbox.turnstile_secret.is_some() && !self.verified {
            return Err(AppError::BadRequest(format!(
                "'{TURNSTILE_FIELD}' debe ir antes de las fotos"
            )));
        }
        if self.photos.len() >= MAX_PHOTOS {
            return Err(AppError::BadRequest(format!(
                "son {MAX_PHOTOS} fotos como máximo"
            )));
        }
        let prefix: Vec<u8> = head
            .iter()
            .flat_map(|c| c.iter().copied())
            .take(magic::NEEDED)
            .collect();
        let kind = magic::detect(&prefix).ok_or_else(|| {
            AppError::BadRequest(format!(
                "la foto {} no es JPG, PNG ni WebP",
                self.photos.len() + 1
            ))
        })?;

        if self.slot.is_none() {
            let slot = self
                .state
                .mailbox_slots
                .acquire()
                .await
                .map_err(|b| AppError::Busy {
                    retry_after: b.retry_after,
                })?;
            self.slot = Some(slot);
        }

        let id = Uuid::now_v7();
        let key = ObjectKey::new(format!(
            "{}{}/{id}",
            photos_prefix(&self.site.name, &self.mailbox.name),
            self.thread
        ))
        .map_err(|e| AppError::Internal(e.to_string()))?;
        let (cap, limit) = if MAX_PHOTO_BYTES <= self.bytes_left {
            (MAX_PHOTO_BYTES, Limit::File)
        } else {
            (self.bytes_left, Limit::Quota)
        };
        let size = Arc::new(AtomicU64::new(0));
        let body = capped(head, field, cap, limit, Arc::clone(&size));
        self.state
            .store
            .put(&key, body)
            .await
            .map_err(|e| store_error(e, self.site, &key))?;

        let size = size.load(Ordering::Relaxed);
        self.bytes_left = self.bytes_left.saturating_sub(size);
        self.photos.push(NewPhoto {
            id,
            object_key: key.to_string(),
            content_type: kind.content_type(),
            size,
        });
        Ok(())
    }
}

async fn commit(
    state: &AppState,
    site: &Site,
    mailbox: &Mailbox,
    thread: &Thread,
    fields: &Fields,
    photos: &[NewPhoto],
) -> AppResult<Uuid> {
    let name_len = fields.name.as_ref().map_or(0, String::len);
    let data_len = fields.data.as_ref().map_or(0, |(_, len)| *len);
    let msg = NewMessage {
        thread,
        name: fields.name.as_deref(),
        text: &fields.text,
        data: fields.data.as_ref().map(|(v, _)| v),
        size: (fields.text.len() + name_len + data_len) as u64,
        photos,
    };
    db::commit(&state.pool, &site.name, mailbox, &msg)
        .await
        .map_err(|e| match e {
            CommitError::Full(f) => full(f),
            CommitError::Db(e) => AppError::Db(e),
        })
}

fn once(seen: bool, field: &str) -> AppResult<()> {
    if seen {
        return Err(AppError::BadRequest(format!("campo repetido: '{field}'")));
    }
    Ok(())
}

/// Un campo chico completo, o 400 si pasa de `cap` bytes.
async fn read_bytes(mut field: Field<'static>, cap: usize, label: &str) -> AppResult<Vec<u8>> {
    let mut buf = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(form_error)? {
        if buf.len() + chunk.len() > cap {
            return Err(AppError::BadRequest(format!(
                "'{label}' es demasiado largo"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn read_string(field: Field<'static>, cap: usize, label: &str) -> AppResult<String> {
    String::from_utf8(read_bytes(field, cap, label).await?)
        .map_err(|_| AppError::BadRequest(format!("'{label}' no es UTF-8")))
}

/// Los primeros trozos de una foto, hasta tener [`magic::NEEDED`] bytes (o
/// todo, si es más corta). Vacío si la parte no trae nada.
async fn read_head(field: &mut Field<'static>) -> AppResult<Vec<Bytes>> {
    let mut head = Vec::new();
    let mut len = 0;
    while len < magic::NEEDED {
        match field.chunk().await.map_err(form_error)? {
            Some(chunk) if chunk.is_empty() => {}
            Some(chunk) => {
                len += chunk.len();
                head.push(chunk);
            }
            None => break,
        }
    }
    Ok(head)
}

/// El cuerpo de una foto hacia MinIO: lo ya leído y el resto de la parte,
/// cortado un byte después de `cap`. Va contando en `size`.
fn capped(
    head: Vec<Bytes>,
    field: Field<'static>,
    cap: u64,
    limit: Limit,
    size: Arc<AtomicU64>,
) -> BodyStream {
    let rest = field.map(|r| r.map_err(body_error));
    let all = stream::iter(head.into_iter().map(Ok)).chain(rest).boxed();
    stream::unfold(Some((all, 0u64)), move |state| {
        let size = Arc::clone(&size);
        async move {
            let (mut all, seen) = state?;
            match all.next().await? {
                Err(e) => Some((Err(e), None)),
                Ok(chunk) => {
                    let seen = seen + chunk.len() as u64;
                    size.store(seen, Ordering::Relaxed);
                    if seen > cap {
                        Some((Err(BodyError::new(UploadError::TooLarge(limit))), None))
                    } else {
                        Some((Ok(chunk), Some((all, seen))))
                    }
                }
            }
        }
    })
    .boxed()
}

/// Si el error es del cuerpo de la petición (tope, timeout, cliente que se
/// cortó), sale tal cual; si es del formato, se envuelve.
fn body_error(e: multer::Error) -> BodyError {
    match e {
        multer::Error::StreamReadFailed(inner) => BodyError(inner),
        other => BodyError::new(other),
    }
}

/// El [`UploadError`] que cortó el cuerpo, esté donde esté en la cadena.
fn find_upload_error<'a>(e: &'a (dyn Error + 'static)) -> Option<&'a UploadError> {
    if let Some(u) = e.downcast_ref::<UploadError>() {
        return Some(u);
    }
    if let Some(b) = e.downcast_ref::<BodyError>() {
        return find_upload_error(&*b.0);
    }
    e.source().and_then(find_upload_error)
}

fn upload_error(u: &UploadError) -> AppError {
    match u {
        UploadError::TooLarge(Limit::File) => AppError::PayloadTooLarge,
        UploadError::TooLarge(Limit::Quota) => full(Full::Bytes),
        UploadError::IdleTimeout | UploadError::TotalTimeout => AppError::UploadTimeout,
        UploadError::Client(_) => AppError::UploadAborted,
    }
}

fn form_error(e: multer::Error) -> AppError {
    match e {
        multer::Error::StreamReadFailed(inner) => {
            find_upload_error(&*inner).map_or(AppError::UploadAborted, upload_error)
        }
        other => AppError::BadRequest(format!("formulario inválido: {other}")),
    }
}

fn store_error(e: StoreError, site: &Site, key: &ObjectKey) -> AppError {
    match e {
        StoreError::Body(body) => match find_upload_error(&*body.0) {
            Some(u) => upload_error(u),
            None => match body.0.downcast_ref::<multer::Error>() {
                Some(m) => AppError::BadRequest(format!("formulario inválido: {m}")),
                None => AppError::UploadAborted,
            },
        },
        other => AppError::Storage(format!("sitio {}, foto {key}: {other}", site.name)),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;
    use crate::secret::Secret;

    fn site() -> Site {
        Site {
            name: "visor".into(),
            hosts: vec!["visor.example.com".into(), "v.example.com".into()],
            token: Secret::new("x"),
            quota_bytes: 1,
            uploads_per_min: 1,
            mailboxes: Vec::new(),
        }
    }

    #[test]
    fn origen() {
        let site = site();
        let allowed = |origin: Option<&'static str>| {
            let mut headers = HeaderMap::new();
            if let Some(o) = origin {
                headers.insert(header::ORIGIN, HeaderValue::from_static(o));
            }
            origin_allowed(&headers, &site)
        };
        assert!(allowed(None));
        assert!(allowed(Some("https://visor.example.com")));
        assert!(allowed(Some("https://V.Example.com:443")));
        assert!(allowed(Some("http://visor.example.com")));
        for bad in [
            "https://otro.example.net",
            "https://visor.example.com.otro.net",
            "null",
            "visor.example.com",
            "https://visor.example.com/x",
            "ftp://visor.example.com",
            "",
        ] {
            assert!(!allowed(Some(bad)), "{bad}");
        }
    }

    #[test]
    fn encuentra_el_error_del_cuerpo() {
        let inner = BodyError::new(UploadError::IdleTimeout);
        let multer_err = multer::Error::StreamReadFailed(Box::new(inner));
        assert_eq!(form_error(multer_err).status(), StatusCode::REQUEST_TIMEOUT);
        let wrapped = body_error(multer::Error::StreamReadFailed(Box::new(BodyError::new(
            UploadError::TooLarge(Limit::File),
        ))));
        assert_eq!(
            find_upload_error(&wrapped),
            Some(&UploadError::TooLarge(Limit::File))
        );
        assert!(matches!(
            form_error(multer::Error::IncompleteStream),
            AppError::BadRequest(_)
        ));
    }
}
