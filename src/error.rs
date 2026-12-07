use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

/// Errores que llegan al cliente. Se convierten a `{"error": "mensaje"}` con su
/// status aquí y solo aquí.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("no encontrado")]
    NotFound,
    #[error("método no permitido")]
    MethodNotAllowed,
    #[error("error de base de datos")]
    Db(#[from] sqlx::Error),
    /// Falla del almacenamiento o una incoherencia (una fila sin su objeto,
    /// una clave fuera del prefijo del sitio). El detalle, con el sitio y la
    /// ruta, va al log; al cliente solo le llega "error interno".
    #[error("error interno")]
    Internal(String),
}

pub type AppResult<T> = Result<T, AppError>;

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = match &self {
            AppError::NotFound => StatusCode::NOT_FOUND,
            AppError::MethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            // El detalle va al log, no al cliente.
            AppError::Db(e) => {
                tracing::error!(error = %e, "error de base de datos");
                StatusCode::INTERNAL_SERVER_ERROR
            }
            AppError::Internal(detail) => {
                tracing::error!(%detail, "error interno");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        let mut res = (status, Json(json!({ "error": self.to_string() }))).into_response();
        let headers = res.headers_mut();
        // Ningún error se guarda en caché: que Cloudflare no se quede con el
        // 404 de un archivo que se sube un minuto después.
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if matches!(self, AppError::MethodNotAllowed) {
            headers.insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        }
        res
    }
}
