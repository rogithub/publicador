use std::sync::Arc;

use axum::{
    extract::FromRequestParts,
    http::{header, request::Parts, HeaderMap, Uri},
};

use crate::{error::AppError, site::Site, AppState};

/// El sitio al que va la petición, según su `Host`. Si el host no es de ningún
/// sitio (o no viene), la petición termina en 404.
pub struct ResolvedSite(pub Arc<Site>);

impl FromRequestParts<AppState> for ResolvedSite {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, AppError> {
        request_host(&parts.headers, &parts.uri)
            .and_then(|host| state.config.sites.by_host(&host).cloned())
            .map(ResolvedSite)
            .ok_or(AppError::NotFound)
    }
}

/// Deja un host comparable con la configuración: sin espacios, sin puerto,
/// sin punto final y en minúsculas.
pub fn normalize_host(raw: &str) -> Option<String> {
    let host = raw.trim();
    let host = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// El host por el que llegó la petición. Detrás del túnel de Cloudflare el
/// header `Host` trae el hostname público.
pub fn request_host(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| uri.host())
        .and_then(normalize_host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normaliza_hosts() {
        assert_eq!(
            normalize_host("Visor.Example.com"),
            Some("visor.example.com".into())
        );
        assert_eq!(
            normalize_host("visor.example.com:3000"),
            Some("visor.example.com".into())
        );
        assert_eq!(
            normalize_host("visor.example.com."),
            Some("visor.example.com".into())
        );
        assert_eq!(normalize_host("  "), None);
    }
}
