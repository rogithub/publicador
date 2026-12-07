//! Middleware de `/_api`: la llave del sitio del host, y un tope de intentos
//! fallidos por IP.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Instant,
};

use axum::{
    extract::{ConnectInfo, OriginalUri, Request, State},
    http::{header, HeaderMap},
    middleware::Next,
    response::Response,
};
use sha2::{Digest, Sha256};

use crate::{error::AppError, host::request_host, site::Site, AppState};

/// Cloudflare pone aquí la IP real del visitante. Es confiable porque el
/// servicio solo se alcanza por el túnel (ver README).
const CF_CONNECTING_IP: &str = "cf-connecting-ip";

/// Exige `Authorization: Bearer <llave>` con la llave **del sitio del host**:
/// la de otro sitio no sirve. Deja el `Arc<Site>` en las extensiones y
/// registra sitio, método, ruta y status, nunca la llave.
pub async fn require_site_key(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, AppError> {
    let site = request_host(req.headers(), req.uri())
        .and_then(|host| state.config.sites.by_host(&host).cloned())
        .ok_or(AppError::NotFound)?;

    // Una IP que ya falló demasiadas veces ni siquiera llega a compararse.
    let ip = client_ip(
        req.headers(),
        req.extensions().get::<ConnectInfo<SocketAddr>>(),
    );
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
    if !token.is_some_and(|t| key_matches(t, &site)) {
        state.limiter.record(&ip_key, Instant::now());
        tracing::warn!(site = %site.name, %ip, method = %req.method(), path, "api: llave inválida");
        return Err(AppError::Unauthorized);
    }

    let method = req.method().clone();
    req.extensions_mut().insert(Arc::clone(&site));
    let res = next.run(req).await;
    tracing::info!(
        site = %site.name,
        %method,
        path,
        status = res.status().as_u16(),
        "api"
    );
    Ok(res)
}

/// Compara los sha256 de las dos llaves, sin cortar en el primer byte
/// distinto: así el tiempo no dice cuánto se acertó, ni el largo de la llave.
fn key_matches(given: &str, site: &Site) -> bool {
    let a = Sha256::digest(given.as_bytes());
    let b = Sha256::digest(site.token.expose().as_bytes());
    constant_time_eq(&a, &b)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// La IP real: `CF-Connecting-IP` si viene y es una IP, si no la del socket.
fn client_ip(headers: &HeaderMap, socket: Option<&ConnectInfo<SocketAddr>>) -> String {
    headers
        .get(CF_CONNECTING_IP)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
        .or_else(|| socket.map(|c| c.0.ip()))
        .map_or_else(|| "desconocida".to_string(), |ip| ip.to_string())
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn compara_sin_cortar() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn ip_real() {
        let socket = ConnectInfo(SocketAddr::from(([10, 42, 0, 7], 5000)));
        let mut headers = HeaderMap::new();
        assert_eq!(client_ip(&headers, Some(&socket)), "10.42.0.7");
        assert_eq!(client_ip(&headers, None), "desconocida");

        headers.insert(CF_CONNECTING_IP, HeaderValue::from_static(" 203.0.113.9 "));
        assert_eq!(client_ip(&headers, Some(&socket)), "203.0.113.9");
        headers.insert(CF_CONNECTING_IP, HeaderValue::from_static("2001:db8::1"));
        assert_eq!(client_ip(&headers, None), "2001:db8::1");
        // Algo que no es una IP no se usa como llave del límite.
        headers.insert(CF_CONNECTING_IP, HeaderValue::from_static("x, 1.2.3.4"));
        assert_eq!(client_ip(&headers, Some(&socket)), "10.42.0.7");
    }
}
