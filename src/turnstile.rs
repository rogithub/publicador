//! Turnstile de Cloudflare: la prueba de que quien manda al buzón no es un
//! robot. Solo en los buzones que tienen `…_TURNSTILE_SECRET`.
//!
//! Trait con dos implementaciones: la real ([`CloudflareVerifier`]) y una
//! falsa para las pruebas ([`FakeVerifier`]).

use std::{
    net::IpAddr,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::Duration,
};

use async_trait::async_trait;
use serde::Deserialize;

use crate::{host::normalize_host, secret::Secret};

const SITEVERIFY: &str = "https://challenges.cloudflare.com/turnstile/v0/siteverify";
const TIMEOUT: Duration = Duration::from_secs(5);
/// Largo máximo de un token, según Cloudflare.
pub const MAX_TOKEN_LEN: usize = 2048;

/// Lo que dijo Cloudflare de un token.
#[derive(Debug, PartialEq, Eq)]
pub struct Verdict {
    pub success: bool,
    /// El host de la página donde se resolvió el reto.
    pub hostname: Option<String>,
    pub error_codes: Vec<String>,
}

/// No se pudo saber si el token es bueno: Cloudflare no respondió, respondió
/// algo raro o dice que nuestro secreto está mal. Se rechaza el envío.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct VerifyError(pub String);

#[async_trait]
pub trait Verifier: Send + Sync {
    async fn verify(
        &self,
        secret: &Secret,
        token: &str,
        ip: Option<IpAddr>,
    ) -> Result<Verdict, VerifyError>;
}

/// Pasa si Cloudflare dice que sí **y** el reto se resolvió en un host del
/// sitio: un token sacado en otra página no sirve aquí.
pub fn accepted(verdict: &Verdict, hosts: &[String]) -> bool {
    verdict.success
        && verdict
            .hostname
            .as_deref()
            .and_then(normalize_host)
            .is_some_and(|h| hosts.contains(&h))
}

#[derive(Deserialize)]
struct SiteverifyResponse {
    success: bool,
    hostname: Option<String>,
    #[serde(default, rename = "error-codes")]
    error_codes: Vec<String>,
}

/// Lee la respuesta de `siteverify`. Los errores que son culpa nuestra (el
/// secreto) o de Cloudflare no son un "no" del visitante: son [`VerifyError`].
pub fn parse_verdict(body: &[u8]) -> Result<Verdict, VerifyError> {
    let r: SiteverifyResponse = serde_json::from_slice(body)
        .map_err(|e| VerifyError(format!("respuesta de siteverify ilegible: {e}")))?;
    let ours = [
        "missing-input-secret",
        "invalid-input-secret",
        "internal-error",
    ];
    if let Some(code) = r.error_codes.iter().find(|c| ours.contains(&c.as_str())) {
        return Err(VerifyError(format!("siteverify respondió {code}")));
    }
    Ok(Verdict {
        success: r.success,
        hostname: r.hostname,
        error_codes: r.error_codes,
    })
}

/// La de verdad: `POST` a `siteverify`.
pub struct CloudflareVerifier {
    client: reqwest::Client,
}

impl CloudflareVerifier {
    pub fn new() -> anyhow::Result<Self> {
        let client = reqwest::Client::builder().timeout(TIMEOUT).build()?;
        Ok(Self { client })
    }
}

#[async_trait]
impl Verifier for CloudflareVerifier {
    async fn verify(
        &self,
        secret: &Secret,
        token: &str,
        ip: Option<IpAddr>,
    ) -> Result<Verdict, VerifyError> {
        let ip = ip.map(|ip| ip.to_string());
        let mut form = vec![("secret", secret.expose()), ("response", token)];
        if let Some(ip) = ip.as_deref() {
            form.push(("remoteip", ip));
        }
        // El error de reqwest trae la URL, no el cuerpo: el secreto no sale.
        let res = self
            .client
            .post(SITEVERIFY)
            .form(&form)
            .send()
            .await
            .map_err(|e| VerifyError(format!("siteverify no respondió: {e}")))?;
        let status = res.status();
        if !status.is_success() {
            return Err(VerifyError(format!("siteverify respondió {status}")));
        }
        let body = res
            .bytes()
            .await
            .map_err(|e| VerifyError(format!("siteverify se cortó: {e}")))?;
        parse_verdict(&body)
    }
}

/// Para las pruebas: `"bueno"` pasa en `hostname`, `"otro-host"` pasa pero en
/// un host ajeno, y cualquier otro token no pasa. Cuenta las llamadas y se
/// puede "caer".
pub struct FakeVerifier {
    hostname: String,
    down: AtomicBool,
    calls: AtomicUsize,
}

impl FakeVerifier {
    pub fn new(hostname: &str) -> Self {
        Self {
            hostname: hostname.to_string(),
            down: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
        }
    }

    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::Relaxed);
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl Verifier for FakeVerifier {
    async fn verify(
        &self,
        _secret: &Secret,
        token: &str,
        _ip: Option<IpAddr>,
    ) -> Result<Verdict, VerifyError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.down.load(Ordering::Relaxed) {
            return Err(VerifyError("caído a propósito".into()));
        }
        let (success, hostname) = match token {
            "bueno" => (true, Some(self.hostname.clone())),
            "otro-host" => (true, Some("otro.example.net".to_string())),
            _ => (false, None),
        };
        Ok(Verdict {
            success,
            hostname,
            error_codes: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lee_la_respuesta_de_siteverify() {
        let ok = parse_verdict(
            br#"{"success":true,"challenge_ts":"2026-12-07T10:00:00.000Z","hostname":"visor.example.com","error-codes":[],"action":"","cdata":""}"#,
        )
        .unwrap();
        assert!(ok.success);
        assert_eq!(ok.hostname.as_deref(), Some("visor.example.com"));

        let no = parse_verdict(br#"{"success":false,"error-codes":["invalid-input-response"]}"#)
            .unwrap();
        assert!(!no.success);
        assert_eq!(no.error_codes, vec!["invalid-input-response"]);
        let usado =
            parse_verdict(br#"{"success":false,"error-codes":["timeout-or-duplicate"]}"#).unwrap();
        assert!(!usado.success);

        // Culpa nuestra o de Cloudflare: no es un "no" del visitante.
        for body in [
            &br#"{"success":false,"error-codes":["invalid-input-secret"]}"#[..],
            br#"{"success":false,"error-codes":["missing-input-secret"]}"#,
            br#"{"success":false,"error-codes":["internal-error"]}"#,
            b"<html>502</html>",
            br#"{"hostname":"x"}"#,
        ] {
            assert!(parse_verdict(body).is_err(), "{body:?}");
        }
    }

    #[test]
    fn exige_un_host_del_sitio() {
        let hosts = vec!["visor.example.com".to_string(), "v.example.com".to_string()];
        let verdict = |success, host: Option<&str>| Verdict {
            success,
            hostname: host.map(str::to_string),
            error_codes: Vec::new(),
        };
        assert!(accepted(&verdict(true, Some("visor.example.com")), &hosts));
        assert!(accepted(&verdict(true, Some("V.Example.com")), &hosts));
        assert!(!accepted(&verdict(true, Some("otro.example.net")), &hosts));
        assert!(!accepted(&verdict(true, None), &hosts));
        assert!(!accepted(
            &verdict(false, Some("visor.example.com")),
            &hosts
        ));
    }
}
