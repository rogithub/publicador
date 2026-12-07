//! La IP real del cliente, para los límites por IP (llaves malas en `/_api`,
//! envíos al buzón). No se guarda en ningún lado.

use std::net::{IpAddr, Ipv6Addr, SocketAddr};

use axum::{extract::ConnectInfo, http::HeaderMap};

/// Cloudflare pone aquí la IP real del visitante. Es confiable porque el
/// servicio solo se alcanza por el túnel (ver README).
pub const CF_CONNECTING_IP: &str = "cf-connecting-ip";

/// La IP real: `CF-Connecting-IP` si viene y es una IP, si no la del socket.
pub fn client_ip(headers: &HeaderMap, socket: Option<&ConnectInfo<SocketAddr>>) -> Option<IpAddr> {
    headers
        .get(CF_CONNECTING_IP)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<IpAddr>().ok())
        .or_else(|| socket.map(|c| c.0.ip()))
}

/// Con qué se cuenta una IP en los límites. Una IPv6 cuenta por su `/64`: un
/// cliente casi siempre tiene la red completa y podría estrenar dirección en
/// cada intento.
pub fn limit_key(ip: Option<IpAddr>) -> String {
    match ip {
        Some(IpAddr::V4(v4)) => v4.to_string(),
        Some(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let [a, b, c, d, ..] = v6.segments();
                format!("{}/64", Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
            }
        },
        None => "desconocida".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn ip(s: &str) -> Option<IpAddr> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn ip_real() {
        let socket = ConnectInfo(SocketAddr::from(([10, 42, 0, 7], 5000)));
        let mut headers = HeaderMap::new();
        assert_eq!(client_ip(&headers, Some(&socket)), ip("10.42.0.7"));
        assert_eq!(client_ip(&headers, None), None);

        headers.insert(CF_CONNECTING_IP, HeaderValue::from_static(" 203.0.113.9 "));
        assert_eq!(client_ip(&headers, Some(&socket)), ip("203.0.113.9"));
        headers.insert(CF_CONNECTING_IP, HeaderValue::from_static("2001:db8::1"));
        assert_eq!(client_ip(&headers, None), ip("2001:db8::1"));
        // Algo que no es una IP no se usa como llave del límite.
        headers.insert(CF_CONNECTING_IP, HeaderValue::from_static("x, 1.2.3.4"));
        assert_eq!(client_ip(&headers, Some(&socket)), ip("10.42.0.7"));
    }

    #[test]
    fn ipv6_cuenta_por_su_red() {
        assert_eq!(limit_key(ip("203.0.113.9")), "203.0.113.9");
        assert_eq!(limit_key(ip("2001:db8:1:2:aaaa::1")), "2001:db8:1:2::/64");
        assert_eq!(
            limit_key(ip("2001:db8:1:2:bbbb::9")),
            limit_key(ip("2001:db8:1:2:aaaa::1"))
        );
        assert_ne!(
            limit_key(ip("2001:db8:1:3::1")),
            limit_key(ip("2001:db8:1:2::1"))
        );
        assert_eq!(limit_key(ip("::ffff:203.0.113.9")), "203.0.113.9");
        assert_eq!(limit_key(None), "desconocida");
    }
}
