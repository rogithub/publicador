//! Middleware de `/_api`: la llave del sitio del host o la de lectura de uno de
//! sus buzones, y un tope de intentos fallidos por IP.

use std::{net::SocketAddr, sync::Arc, time::Instant};

use axum::{
    extract::{ConnectInfo, OriginalUri, Request, State},
    http::{header, Method},
    middleware::Next,
    response::Response,
};
use sha2::{Digest, Sha256};

use crate::{error::AppError, host::request_host, ip, secret::Secret, site::Site, AppState};

/// Lo que abre una llave válida.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access<'a> {
    /// La llave del sitio: todo `/_api`.
    Site,
    /// La de lectura de este buzón: solo lo que diga [`Access::allows`].
    ReadMailbox(&'a str),
}

impl Access<'_> {
    /// Una lista de lo permitido, no de lo prohibido: una ruta nueva de la API
    /// queda cerrada para las llaves de lectura hasta que se agregue aquí.
    /// `path` es la ruta completa tal como llegó, sin decodificar.
    fn allows(self, method: &Method, path: &str) -> bool {
        let Access::ReadMailbox(mailbox) = self else {
            return true;
        };
        let Some((name, rest)) = path
            .strip_prefix("/_api/buzon/")
            .and_then(|p| p.split_once('/'))
        else {
            return false;
        };
        if name != mailbox {
            return false;
        }
        let photo = |r: &str| {
            r.strip_prefix("fotos/")
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
        };
        (method == Method::GET && (rest == "mensajes" || photo(rest)))
            || (method == Method::POST && rest == "leidos")
    }

    /// Qué llave fue, para el log.
    fn label(self) -> &'static str {
        match self {
            Access::Site => "sitio",
            Access::ReadMailbox(_) => "lectura",
        }
    }
}

/// Exige `Authorization: Bearer <llave>` con una llave **del sitio del host**:
/// la de otro sitio no sirve. Una de lectura fuera de lo suyo es 403. Deja el
/// `Arc<Site>` en las extensiones y registra sitio, qué llave fue, método, ruta
/// y status, nunca la llave.
pub async fn require_site_key(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, AppError> {
    let site = request_host(req.headers(), req.uri())
        .and_then(|host| state.config.sites.by_host(&host).cloned())
        .ok_or(AppError::NotFound)?;

    // Una IP que ya falló demasiadas veces ni siquiera llega a compararse.
    let ip = ip::limit_key(ip::client_ip(
        req.headers(),
        req.extensions().get::<ConnectInfo<SocketAddr>>(),
    ));
    let ip_key = format!("ip:{ip}");
    let per_min = state.config.auth_failures_per_min;
    state
        .limiter
        .blocked(&ip_key, per_min, Instant::now())
        .map_err(|r| AppError::TooManyRequests { retry_after: r.0 })?;

    let path = req
        .extensions()
        .get::<OriginalUri>()
        .map_or_else(|| req.uri().path(), |u| u.path())
        .to_string();
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let Some(access) = token.and_then(|t| access_for(t, &site)) else {
        state.limiter.record(&ip_key, Instant::now());
        tracing::warn!(site = %site.name, %ip, method = %req.method(), path, "api: llave inválida");
        return Err(AppError::Unauthorized);
    };

    let method = req.method().clone();
    let key = access.label();
    if !access.allows(&method, &path) {
        tracing::warn!(site = %site.name, %ip, key, %method, path, "api: fuera de lo que abre la llave");
        return Err(AppError::Forbidden(
            "esta llave solo sirve para leer su buzón y marcar mensajes como leídos".into(),
        ));
    }
    req.extensions_mut().insert(Arc::clone(&site));
    let res = next.run(req).await;
    tracing::info!(
        site = %site.name,
        key,
        %method,
        path,
        status = res.status().as_u16(),
        "api"
    );
    Ok(res)
}

/// Compara los sha256 de las dos llaves, sin cortar en el primer byte
/// distinto: así el tiempo no dice cuánto se acertó, ni el largo de la llave.
fn key_matches(given: &str, key: &Secret) -> bool {
    let a = Sha256::digest(given.as_bytes());
    let b = Sha256::digest(key.expose().as_bytes());
    constant_time_eq(&a, &b)
}

/// Qué abre esta llave en el sitio. Compara con todas, sin cortar en la que
/// coincide. La config no deja que dos sean iguales.
fn access_for<'a>(given: &str, site: &'a Site) -> Option<Access<'a>> {
    let mut found = key_matches(given, &site.token).then_some(Access::Site);
    for (mailbox, token) in site.read_tokens() {
        if key_matches(given, token) {
            found = found.or(Some(Access::ReadMailbox(mailbox)));
        }
    }
    found
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_llave_de_lectura_solo_abre_lo_suyo() {
        let read = Access::ReadMailbox("cocinas");
        for (method, path) in [
            (Method::GET, "/_api/buzon/cocinas/mensajes"),
            (Method::GET, "/_api/buzon/cocinas/fotos/abc"),
            (Method::POST, "/_api/buzon/cocinas/leidos"),
        ] {
            assert!(read.allows(&method, path), "{method} {path}");
        }
        for (method, path) in [
            (Method::DELETE, "/_api/buzon/cocinas/mensajes/abc"),
            (Method::DELETE, "/_api/buzon/cocinas/mensajes"),
            (Method::DELETE, "/_api/buzon/cocinas/fotos/abc"),
            (Method::DELETE, "/_api/buzon/cocinas/hilos/k3x9"),
            (Method::POST, "/_api/buzon/cocinas/mensajes"),
            (Method::GET, "/_api/buzon/cocinas/nueva"),
            (Method::GET, "/_api/buzon/cocinas/fotos/"),
            (Method::GET, "/_api/buzon/cocinas/fotos/a/b"),
            (Method::GET, "/_api/buzon/cocinas"),
            (Method::GET, "/_api/buzon/cocinas2/mensajes"),
            (Method::GET, "/_api/buzon/otro/mensajes"),
            (Method::GET, "/_api/buzon//mensajes"),
            (Method::GET, "/_api/archivos"),
            (Method::PUT, "/_api/archivos/buzon/cocinas/mensajes"),
            (Method::GET, "/_api/uso"),
        ] {
            assert!(!read.allows(&method, path), "{method} {path}");
            assert!(Access::Site.allows(&method, path), "{method} {path}");
        }
    }

    #[test]
    fn compara_sin_cortar() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }
}
