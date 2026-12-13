//! `/_api/buzon/{buzon}/…`: el dueño lee, marca y borra los mensajes con la
//! llave de su sitio (ya revisada por [`crate::auth`]). La llave de lectura del
//! buzón solo llega a listar, bajar fotos y marcar. Un buzón de otro sitio no
//! existe aquí: 404.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{
        rejection::{JsonRejection, PathRejection, QueryRejection},
        Path, Query, State,
    },
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Extension, Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    error::{AppError, AppResult},
    mailbox::{
        self,
        db::{self, ListFilter, Target},
        photos_prefix, Thread,
    },
    objects::delete_later,
    site::Site,
    store::{ObjectKey, StoreError},
    AppState,
};

const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 200;
const MAX_IDS: usize = 1000;

/// Se monta en `/_api/buzon`.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/{buzon}/mensajes", get(list))
        .route("/{buzon}/mensajes/{id}", delete(delete_message))
        .route("/{buzon}/hilos/{hilo}", delete(delete_thread))
        .route("/{buzon}/fotos/{id}", get(photo))
        .route("/{buzon}/leidos", post(mark_read))
}

fn bad_path(e: &PathRejection) -> AppError {
    AppError::BadRequest(format!("ruta inválida: {}", e.body_text()))
}

fn parse_id(raw: &str, what: &str) -> AppResult<Uuid> {
    Uuid::parse_str(raw).map_err(|_| AppError::BadRequest(format!("{what} inválido: '{raw}'")))
}

#[derive(Deserialize)]
struct ListParams {
    hilo: Option<String>,
    despues: Option<String>,
    no_leidos: Option<String>,
    limite: Option<String>,
}

/// `GET …/mensajes?hilo=&despues=&no_leidos=1&limite=`: del más viejo al más
/// nuevo. `siguiente` es el id del último de la página (`null` si vino
/// vacía): se vuelve a pedir con `despues=siguiente` hasta que la página
/// venga corta o vacía. Así sirve para paginar y para preguntar si hay algo
/// nuevo.
async fn list(
    State(state): State<AppState>,
    Extension(site): Extension<Arc<Site>>,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> AppResult<Json<Value>> {
    let Path(name) = path.map_err(|e| bad_path(&e))?;
    let mailbox = mailbox::find(&site, &name)?;
    let Query(params) = params.map_err(|e| AppError::BadRequest(e.body_text()))?;
    let thread = params.hilo.as_deref().map(Thread::new).transpose()?;
    let after = params
        .despues
        .as_deref()
        .map(|d| parse_id(d, "'despues'"))
        .transpose()?;
    let unread_only = match params.no_leidos.as_deref() {
        None | Some("0") => false,
        Some("1") => true,
        Some(_) => return Err(AppError::BadRequest("'no_leidos' es 0 o 1".into())),
    };
    let limit = match params.limite.as_deref() {
        None => DEFAULT_LIMIT,
        Some(raw) => raw
            .parse()
            .ok()
            .filter(|n| (1..=MAX_LIMIT).contains(n))
            .ok_or_else(|| AppError::BadRequest(format!("'limite' va de 1 a {MAX_LIMIT}")))?,
    };

    let filter = ListFilter {
        thread: thread.as_ref(),
        unread_only,
        after,
        limit,
    };
    let (messages, photos) = db::list(&state.pool, &site.name, &mailbox.name, &filter).await?;
    let next = messages.last().map(|m| m.id);
    let mensajes: Vec<Value> = messages
        .into_iter()
        .map(|m| {
            let fotos: Vec<Value> = photos
                .iter()
                .filter(|p| p.message_id == m.id)
                .map(|p| json!({ "id": p.id, "tipo": p.content_type, "bytes": p.size_bytes }))
                .collect();
            json!({
                "id": m.id,
                "hilo": m.thread,
                "fecha": m.created_at,
                "nombre": m.name,
                "texto": m.text,
                "datos": m.data,
                "fotos": fotos,
                "leido": m.read,
            })
        })
        .collect();
    Ok(Json(json!({ "mensajes": mensajes, "siguiente": next })))
}

/// `GET …/fotos/{id}`: la foto en streaming, con el tipo detectado al
/// recibirla.
async fn photo(
    State(state): State<AppState>,
    Extension(site): Extension<Arc<Site>>,
    path: Result<Path<(String, String)>, PathRejection>,
) -> AppResult<Response> {
    let Path((name, id)) = path.map_err(|e| bad_path(&e))?;
    let mailbox = mailbox::find(&site, &name)?;
    let id = parse_id(&id, "id de foto")?;
    let meta = db::find_photo(&state.pool, &site.name, &mailbox.name, id)
        .await?
        .ok_or(AppError::NotFound)?;

    // Una clave fuera del buzón sería un error nuestro: no se sirve.
    let prefix = photos_prefix(&site.name, &mailbox.name);
    if !meta.object_key.starts_with(&prefix) {
        return Err(AppError::Internal(format!(
            "la foto {id} de {}/{} apunta a {}",
            site.name, mailbox.name, meta.object_key
        )));
    }
    let key =
        ObjectKey::new(meta.object_key.as_str()).map_err(|e| AppError::Internal(e.to_string()))?;
    let stream = state.store.get(&key, None).await.map_err(|e| match e {
        StoreError::NotFound => AppError::Internal(format!("falta el objeto de la foto {key}")),
        other => AppError::Storage(format!("foto {key}: {other}")),
    })?;

    let mut res = Body::from_stream(stream).into_response();
    let headers = res.headers_mut();
    let content_type =
        HeaderValue::from_str(&meta.content_type).map_err(|e| AppError::Internal(e.to_string()))?;
    headers.insert(header::CONTENT_TYPE, content_type);
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(meta.size_bytes));
    Ok(res)
}

#[derive(Deserialize)]
struct ReadBody {
    ids: Vec<String>,
}

/// `POST …/leidos` con `{"ids": [...]}`: marca esos mensajes como leídos.
/// Los ids de otro buzón no cuentan; `marcados` dice cuántos cambiaron.
async fn mark_read(
    State(state): State<AppState>,
    Extension(site): Extension<Arc<Site>>,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<ReadBody>, JsonRejection>,
) -> AppResult<Json<Value>> {
    let Path(name) = path.map_err(|e| bad_path(&e))?;
    let mailbox = mailbox::find(&site, &name)?;
    let Json(body) = body.map_err(|e| AppError::BadRequest(e.body_text()))?;
    if body.ids.len() > MAX_IDS {
        return Err(AppError::BadRequest(format!(
            "son {MAX_IDS} ids como máximo"
        )));
    }
    let ids = body
        .ids
        .iter()
        .map(|id| parse_id(id, "id"))
        .collect::<AppResult<Vec<Uuid>>>()?;
    let marked = db::mark_read(&state.pool, &site.name, &mailbox.name, &ids).await?;
    Ok(Json(json!({ "marcados": marked })))
}

/// `DELETE …/mensajes/{id}`: el mensaje y sus fotos.
async fn delete_message(
    State(state): State<AppState>,
    Extension(site): Extension<Arc<Site>>,
    path: Result<Path<(String, String)>, PathRejection>,
) -> AppResult<Response> {
    let Path((name, id)) = path.map_err(|e| bad_path(&e))?;
    let mailbox = mailbox::find(&site, &name)?;
    let id = parse_id(&id, "id de mensaje")?;
    let (count, keys) =
        db::delete(&state.pool, &site.name, &mailbox.name, Target::Message(id)).await?;
    if count == 0 {
        return Err(AppError::NotFound);
    }
    let prefix = photos_prefix(&site.name, &mailbox.name);
    delete_later(
        &state.store,
        &prefix,
        keys,
        state.config.uploads.old_object_grace,
    )
    .await;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `DELETE …/hilos/{hilo}`: todos los mensajes del hilo.
async fn delete_thread(
    State(state): State<AppState>,
    Extension(site): Extension<Arc<Site>>,
    path: Result<Path<(String, String)>, PathRejection>,
) -> AppResult<Json<Value>> {
    let Path((name, thread)) = path.map_err(|e| bad_path(&e))?;
    let mailbox = mailbox::find(&site, &name)?;
    let thread = Thread::new(&thread)?;
    let (count, keys) = db::delete(
        &state.pool,
        &site.name,
        &mailbox.name,
        Target::Thread(&thread),
    )
    .await?;
    let prefix = photos_prefix(&site.name, &mailbox.name);
    delete_later(
        &state.store,
        &prefix,
        keys,
        state.config.uploads.old_object_grace,
    )
    .await;
    Ok(Json(json!({ "borrados": count })))
}
