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
    #[error("{0}")]
    BadRequest(String),
    #[error("llave inválida")]
    Unauthorized,
    /// Origen ajeno o Turnstile que no pasó.
    #[error("{0}")]
    Forbidden(String),
    #[error("no encontrado")]
    NotFound,
    /// `allow` va en el header `Allow`.
    #[error("método no permitido")]
    MethodNotAllowed { allow: &'static str },
    #[error("la subida tardó demasiado o se quedó sin mandar datos")]
    UploadTimeout,
    #[error("el archivo pasa del tamaño máximo")]
    PayloadTooLarge,
    #[error("demasiadas peticiones, espera un poco")]
    TooManyRequests { retry_after: u64 },
    #[error("la subida se cortó antes de terminar")]
    UploadAborted,
    #[error("el servidor está ocupado con otras subidas, intenta de nuevo")]
    Busy { retry_after: u64 },
    #[error("sin espacio: el sitio llegó a su cuota")]
    InsufficientStorage,
    /// El buzón o el hilo llegó a su tope; el mensaje dice cuál.
    #[error("{0}")]
    MailboxFull(&'static str),
    /// Cloudflare no respondió al verificar Turnstile. Se rechaza: un buzón
    /// que pide Turnstile no recibe sin verificar.
    #[error("no se pudo verificar que no eres un robot, intenta de nuevo")]
    VerifierDown { retry_after: u64 },
    #[error("error de base de datos")]
    Db(#[from] sqlx::Error),
    /// MinIO falló al guardar o leer. El detalle, con el sitio y la ruta, va
    /// al log.
    #[error("error del almacenamiento")]
    Storage(String),
    /// Una incoherencia (una fila sin su objeto, una clave fuera del prefijo
    /// del sitio). El detalle, con el sitio y la ruta, va al log; al cliente
    /// solo le llega "error interno".
    #[error("error interno")]
    Internal(String),
}

pub type AppResult<T> = Result<T, AppError>;

impl AppError {
    pub fn status(&self) -> StatusCode {
        match self {
            AppError::BadRequest(_) | AppError::UploadAborted => StatusCode::BAD_REQUEST,
            AppError::Unauthorized => StatusCode::UNAUTHORIZED,
            AppError::Forbidden(_) => StatusCode::FORBIDDEN,
            AppError::NotFound => StatusCode::NOT_FOUND,
            AppError::MethodNotAllowed { .. } => StatusCode::METHOD_NOT_ALLOWED,
            AppError::UploadTimeout => StatusCode::REQUEST_TIMEOUT,
            AppError::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            AppError::TooManyRequests { .. } => StatusCode::TOO_MANY_REQUESTS,
            AppError::Busy { .. } | AppError::VerifierDown { .. } => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            AppError::InsufficientStorage | AppError::MailboxFull(_) => {
                StatusCode::INSUFFICIENT_STORAGE
            }
            AppError::Db(_) | AppError::Storage(_) | AppError::Internal(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }
    }

    /// Una palabra para el log de cada subida o envío: por qué no se guardó.
    pub fn reason(&self) -> &'static str {
        match self {
            AppError::BadRequest(_) => "petición",
            AppError::Unauthorized => "llave",
            AppError::Forbidden(_) => "prohibido",
            AppError::NotFound | AppError::MethodNotAllowed { .. } => "ruta",
            AppError::UploadTimeout => "timeout",
            AppError::PayloadTooLarge => "tamaño",
            AppError::TooManyRequests { .. } => "velocidad",
            AppError::UploadAborted => "cliente",
            AppError::Busy { .. } => "ocupado",
            AppError::InsufficientStorage | AppError::MailboxFull(_) => "cuota",
            AppError::VerifierDown { .. } => "turnstile",
            AppError::Db(_) => "bd",
            AppError::Storage(_) => "almacenamiento",
            AppError::Internal(_) => "interno",
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        // El detalle de los 500 va al log, no al cliente.
        match &self {
            AppError::Db(e) => tracing::error!(error = %e, "error de base de datos"),
            AppError::Storage(detail) => tracing::error!(%detail, "error del almacenamiento"),
            AppError::Internal(detail) => tracing::error!(%detail, "error interno"),
            _ => {}
        }
        let mut res = (self.status(), Json(json!({ "error": self.to_string() }))).into_response();
        let headers = res.headers_mut();
        // Ningún error se guarda en caché: que Cloudflare no se quede con el
        // 404 de un archivo que se sube un minuto después.
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        match self {
            AppError::MethodNotAllowed { allow } => {
                headers.insert(header::ALLOW, HeaderValue::from_static(allow));
            }
            AppError::Unauthorized => {
                headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            }
            AppError::TooManyRequests { retry_after }
            | AppError::Busy { retry_after }
            | AppError::VerifierDown { retry_after } => {
                headers.insert(header::RETRY_AFTER, HeaderValue::from(retry_after));
            }
            _ => {}
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motivo_y_status_de_cada_corte() {
        for (err, status, reason) in [
            (AppError::PayloadTooLarge, 413, "tamaño"),
            (AppError::InsufficientStorage, 507, "cuota"),
            (AppError::UploadTimeout, 408, "timeout"),
            (AppError::UploadAborted, 400, "cliente"),
            (AppError::Busy { retry_after: 5 }, 503, "ocupado"),
            (
                AppError::TooManyRequests { retry_after: 9 },
                429,
                "velocidad",
            ),
            (AppError::Storage("x".into()), 500, "almacenamiento"),
            (AppError::Db(sqlx::Error::PoolTimedOut), 500, "bd"),
            (AppError::BadRequest("x".into()), 400, "petición"),
            (AppError::Forbidden("x".into()), 403, "prohibido"),
            (AppError::MailboxFull("x"), 507, "cuota"),
            (AppError::VerifierDown { retry_after: 5 }, 503, "turnstile"),
        ] {
            assert_eq!(err.status().as_u16(), status, "{err:?}");
            assert_eq!(err.reason(), reason, "{err:?}");
        }
    }

    #[test]
    fn encabezados_de_los_errores() {
        let res = AppError::TooManyRequests { retry_after: 42 }.into_response();
        assert_eq!(res.headers()[header::RETRY_AFTER], "42");
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        let res = AppError::Unauthorized.into_response();
        assert_eq!(res.headers()[header::WWW_AUTHENTICATE], "Bearer");
        let res = AppError::MethodNotAllowed { allow: "POST" }.into_response();
        assert_eq!(res.headers()[header::ALLOW], "POST");
        let res = AppError::VerifierDown { retry_after: 10 }.into_response();
        assert_eq!(res.headers()[header::RETRY_AFTER], "10");
    }
}
