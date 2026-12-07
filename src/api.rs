//! `/_api`: subir, borrar y listar archivos, y el uso del sitio. Los handlers
//! solo traducen HTTP ↔ dominio; la llave ya la revisó [`crate::auth`].

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    extract::{rejection::QueryRejection, DefaultBodyLimit, OriginalUri, Query, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, put},
    Extension, Json, Router,
};
use futures_util::{stream, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    content_type,
    error::{AppError, AppResult},
    files::{self, CommitError, NewFile},
    path::{SafePath, SafePrefix},
    quota,
    site::Site,
    store::{ObjectKey, Store, StoreError},
    sweep,
    upload::{self, Limit, Meter, UploadError},
    AppState,
};

const FILES_PREFIX: &str = "/_api/archivos/";
const DEFAULT_LIMIT: u32 = 200;
const MAX_LIMIT: u32 = 1000;
/// Objetos borrados a la vez al vaciar una carpeta.
const DELETE_CONCURRENCY: usize = 8;

/// Las rutas de `/_api` (se montan con `nest`, detrás de la llave).
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/archivos", get(list_files))
        .route("/archivos/", put(root_rejected).delete(root_rejected))
        .route(
            "/archivos/{*ruta}",
            // El límite real lo pone `upload.rs`, también sin `Content-Length`.
            put(put_file)
                .layer(DefaultBodyLimit::disable())
                .delete(delete_path),
        )
        .route("/uso", get(usage))
        .fallback(not_found)
}

async fn not_found() -> AppError {
    AppError::NotFound
}

async fn root_rejected() -> AppError {
    AppError::BadRequest("falta la ruta (la raíz del sitio no se puede subir ni borrar)".into())
}

/// La ruta tal como llegó en la URL, todavía codificada: `Path` de axum ya la
/// decodificaría, y `SafePath` necesita ver los `%`.
fn raw_file_path(uri: &Uri) -> &str {
    uri.path().strip_prefix(FILES_PREFIX).unwrap_or_default()
}

fn bad_path(e: impl std::fmt::Display) -> AppError {
    AppError::BadRequest(format!("ruta inválida: {e}"))
}

/// `PUT /_api/archivos/{ruta}`. Escribe una línea de log por subida, salga
/// como salga: es lo que se mira cuando alguien dice "no me subió".
async fn put_file(
    State(state): State<AppState>,
    Extension(site): Extension<Arc<Site>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let started = Instant::now();
    let raw = raw_file_path(&uri);
    let mut received = 0;
    let result = upload(&state, &site, raw, &headers, body, &mut received).await;

    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match result {
        Ok(created) => {
            tracing::info!(site = %site.name, ruta = raw, bytes = received, ms, status = 201, "subida");
            (StatusCode::CREATED, Json(created)).into_response()
        }
        Err(err) => {
            tracing::warn!(
                site = %site.name,
                ruta = raw,
                bytes = received,
                ms,
                status = err.status().as_u16(),
                motivo = err.reason(),
                "subida fallida"
            );
            err.into_response()
        }
    }
}

/// Los pasos de `docs/diseno.md` §5, en orden.
async fn upload(
    state: &AppState,
    site: &Site,
    raw: &str,
    headers: &HeaderMap,
    body: Body,
    received: &mut u64,
) -> AppResult<Value> {
    if raw.ends_with('/') {
        return Err(AppError::BadRequest(
            "ruta inválida: un archivo no puede terminar en '/'".into(),
        ));
    }
    let path = SafePath::from_encoded(raw).map_err(bad_path)?;
    state
        .limiter
        .check(
            &format!("site:{}", site.name),
            site.uploads_per_min,
            Instant::now(),
        )
        .map_err(|r| AppError::TooManyRequests { retry_after: r.0 })?;

    // Lo que se puede rechazar sin leer el cuerpo.
    let limits = &state.config.uploads;
    let declared = content_length(headers);
    if declared.is_some_and(|n| n > limits.max_file_bytes) {
        return Err(AppError::PayloadTooLarge);
    }
    let (used, old) = files::usage_and_old(&state.pool, &site.name, &path).await?;
    let room = quota::remaining(used, old, site.quota_bytes);
    if declared.is_some_and(|n| n > room) {
        return Err(AppError::InsufficientStorage);
    }

    let _slot = state.uploads.acquire().await.map_err(|b| AppError::Busy {
        retry_after: b.retry_after,
    })?;

    // Una versión nueva: nunca se sobrescribe lo que se está sirviendo.
    let key = ObjectKey::new(format!("{}/{path}@{}", site.name, sweep::new_version()))
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let (cap, cap_kind) = if limits.max_file_bytes <= room {
        (limits.max_file_bytes, Limit::File)
    } else {
        (room, Limit::Quota)
    };
    let meter = Meter {
        cap,
        cap_kind,
        idle: limits.idle_timeout,
        deadline: tokio::time::Instant::now() + limits.total_timeout,
    };
    let (stream, mut receipt) = upload::metered(body.into_data_stream(), meter);
    let stored = state.store.put(&key, stream).await;
    *received = receipt.received();
    stored.map_err(|e| store_error(e, site, &path))?;
    let summary = receipt
        .summary()
        .ok_or_else(|| AppError::Internal("el cuerpo terminó sin resumen".into()))?;

    let declared_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let content_type = content_type::resolve(declared_type, &path);
    let new = NewFile {
        path: &path,
        object_key: key.as_str(),
        size: summary.bytes,
        sha256: &summary.sha256,
        content_type: &content_type,
    };
    match files::commit_upload(&state.pool, &site.name, site.quota_bytes, &new).await {
        Ok(replaced) => {
            delete_later(
                &state.store,
                replaced.into_iter().collect(),
                limits.old_object_grace,
            )
            .await;
        }
        Err(err) => {
            // MinIO ya lo tiene pero no quedó registrado: se borra para que no
            // quede huérfano (si esto falla, lo recoge la limpieza).
            if let Err(e) = state.store.delete(&key).await {
                tracing::warn!(site = %site.name, key = %key, error = %e, "no se pudo borrar el objeto no registrado");
            }
            return Err(match err {
                CommitError::Quota(_) => AppError::InsufficientStorage,
                CommitError::Db(e) => AppError::Db(e),
            });
        }
    }

    Ok(json!({
        "ruta": path.as_str(),
        "bytes": summary.bytes,
        "etag": summary.sha256,
        "tipo": content_type,
    }))
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
}

/// Por qué no se guardó: el error que puso `upload.rs` en el cuerpo, o una
/// falla del almacenamiento.
fn store_error(err: StoreError, site: &Site, path: &SafePath) -> AppError {
    match err {
        StoreError::Body(body) => match body.0.downcast_ref::<UploadError>() {
            Some(UploadError::TooLarge(Limit::File)) => AppError::PayloadTooLarge,
            Some(UploadError::TooLarge(Limit::Quota)) => AppError::InsufficientStorage,
            Some(UploadError::IdleTimeout | UploadError::TotalTimeout) => AppError::UploadTimeout,
            Some(UploadError::Client(_)) | None => AppError::UploadAborted,
        },
        other => AppError::Storage(format!("sitio {}, ruta {path}: {other}", site.name)),
    }
}

/// Borra objetos que ya no tienen fila. Espera `grace` en una tarea aparte para
/// no cortar a quien los está descargando; si el proceso se apaga antes, los
/// recoge la limpieza. Con `grace` 0 borra en el acto.
async fn delete_later(store: &Arc<dyn Store>, keys: Vec<String>, grace: Duration) {
    if keys.is_empty() {
        return;
    }
    let store = Arc::clone(store);
    let job = async move {
        tokio::time::sleep(grace).await;
        stream::iter(keys)
            .for_each_concurrent(DELETE_CONCURRENCY, |key| {
                let store = Arc::clone(&store);
                async move {
                    let result = match ObjectKey::new(key.as_str()) {
                        Ok(k) => store.delete(&k).await.map_err(|e| e.to_string()),
                        Err(e) => Err(e.to_string()),
                    };
                    if let Err(error) = result {
                        tracing::warn!(%key, %error, "no se pudo borrar el objeto viejo; lo recogerá la limpieza");
                    }
                }
            })
            .await;
    };
    if grace.is_zero() {
        job.await;
    } else {
        tokio::spawn(job);
    }
}

/// `DELETE /_api/archivos/{ruta}` (un archivo) o `…/{carpeta}/` (todo lo de
/// adentro).
async fn delete_path(
    State(state): State<AppState>,
    Extension(site): Extension<Arc<Site>>,
    OriginalUri(uri): OriginalUri,
) -> AppResult<Response> {
    let raw = raw_file_path(&uri);
    let grace = state.config.uploads.old_object_grace;
    if raw.ends_with('/') {
        let prefix = SafePrefix::from_encoded(raw).map_err(bad_path)?;
        let keys = files::delete_prefix(&state.pool, &site.name, &prefix).await?;
        let count = keys.len();
        delete_later(&state.store, keys, grace).await;
        return Ok(Json(json!({ "borrados": count })).into_response());
    }
    let path = SafePath::from_encoded(raw).map_err(bad_path)?;
    let key = files::delete_file(&state.pool, &site.name, &path)
        .await?
        .ok_or(AppError::NotFound)?;
    delete_later(&state.store, vec![key], grace).await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct ListParams {
    prefijo: Option<String>,
    despues: Option<String>,
    limite: Option<String>,
}

/// `GET /_api/archivos?prefijo=&despues=&limite=`: en orden de ruta, paginado
/// por ruta. Sale de Postgres, así que es barato (la suite lo usa para saber
/// qué texturas ya están).
async fn list_files(
    State(state): State<AppState>,
    Extension(site): Extension<Arc<Site>>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> AppResult<Json<Value>> {
    let Query(params) = params.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let prefix = SafePrefix::new(params.prefijo.as_deref().unwrap_or_default())
        .map_err(|e| AppError::BadRequest(format!("prefijo inválido: {e}")))?;
    let after = params
        .despues
        .as_deref()
        .map(SafePath::new)
        .transpose()
        .map_err(|e| AppError::BadRequest(format!("'despues' inválido: {e}")))?;
    let limit = match params.limite.as_deref() {
        None => DEFAULT_LIMIT,
        Some(raw) => raw
            .parse()
            .ok()
            .filter(|n| (1..=MAX_LIMIT).contains(n))
            .ok_or_else(|| AppError::BadRequest(format!("'limite' va de 1 a {MAX_LIMIT}")))?,
    };

    let (entries, next) =
        files::list(&state.pool, &site.name, &prefix, after.as_ref(), limit).await?;
    let archivos: Vec<Value> = entries
        .into_iter()
        .map(|e| {
            json!({
                "ruta": e.path,
                "bytes": e.size_bytes,
                "etag": e.sha256,
                "tipo": e.content_type,
                "fecha": e.updated_at,
            })
        })
        .collect();
    Ok(Json(json!({ "archivos": archivos, "siguiente": next })))
}

/// `GET /_api/uso`.
async fn usage(
    State(state): State<AppState>,
    Extension(site): Extension<Arc<Site>>,
) -> AppResult<Json<Value>> {
    let (used, count) = files::usage(&state.pool, &site.name).await?;
    Ok(Json(json!({
        "usado_bytes": used,
        "limite_bytes": site.quota_bytes,
        "archivos": count,
    })))
}
