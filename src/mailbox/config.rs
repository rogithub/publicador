//! Buzones de cada sitio, desde variables de entorno (ver README):
//!
//! - `SITE_MAILBOXES_<SITIO>=cocinas,contacto` (opcional);
//! - por buzón, con la clave `<SITIO>__<BUZON>`: `MAILBOX_<CLAVE>_QUOTA_MB`,
//!   `…_MAX_MESSAGES`, `…_MESSAGES_PER_THREAD`, `…_TURNSTILE_SECRET`,
//!   `…_NTFY_TOPIC`, `…_RETENTION_DAYS` y `…_READ_TOKEN`;
//! - globales: `MAILBOX_PER_IP_PER_MIN`, `MAILBOX_PER_THREAD_PER_MIN` y
//!   `MAILBOX_MAX_CONCURRENT`.

use std::time::Duration;

use anyhow::{bail, Context};

use crate::{
    config::parse_or,
    secret::Secret,
    site::{env_key, BYTES_PER_MB},
};

const DEFAULT_QUOTA_MB: u64 = 1024;
const DEFAULT_MAX_MESSAGES: u64 = 20_000;
const DEFAULT_MESSAGES_PER_THREAD: u64 = 500;
/// Seis meses: el plazo de la ficha del buzón.
const DEFAULT_RETENTION_DAYS: u64 = 183;
/// Tope para que el plazo no desborde al pasarlo a segundos (unos 27 000 años).
const MAX_RETENTION_DAYS: u64 = 10_000_000;
const SECS_PER_DAY: u64 = 24 * 60 * 60;
const MAX_NAME_LEN: usize = 63;
/// Regla de ntfy para los temas.
const MAX_TOPIC_LEN: usize = 64;

#[derive(Debug)]
pub struct Mailbox {
    pub name: String,
    /// Bytes de todo el buzón: fotos más texto, nombre y datos de cada
    /// mensaje. No cuenta para la cuota del sitio.
    pub quota_bytes: u64,
    pub max_messages: u64,
    pub messages_per_thread: u64,
    /// Si está, el buzón **exige** Turnstile.
    pub turnstile_secret: Option<Secret>,
    /// Llave que solo lee este buzón y marca como leído (ver [`crate::auth`]).
    /// Que no repita otra llave se revisa en [`crate::site`].
    pub read_token: Option<Secret>,
    /// Tema de ntfy al que se avisa cada mensaje nuevo. Sin él, no se avisa.
    pub ntfy_topic: Option<String>,
    /// Un hilo sin mensajes nuevos en este plazo se borra con sus fotos.
    pub retention: Duration,
}

/// Lo que comparten todos los buzones.
#[derive(Debug, Clone)]
pub struct MailboxLimits {
    /// Envíos por minuto por IP (una IPv6 cuenta por su `/64`).
    pub per_ip_per_min: u32,
    /// Envíos por minuto a un mismo hilo, vengan de donde vengan.
    pub per_thread_per_min: u32,
    /// Envíos con fotos a la vez, aparte de las subidas de la API.
    pub max_concurrent: usize,
}

impl MailboxLimits {
    pub fn from_lookup(get: &impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let positive = |name: &str, default: u32| -> anyhow::Result<u32> {
            let value: u32 = parse_or(get, name, default)?;
            if value == 0 {
                bail!("{name} debe ser mayor que 0");
            }
            Ok(value)
        };
        Ok(Self {
            per_ip_per_min: positive("MAILBOX_PER_IP_PER_MIN", 5)?,
            per_thread_per_min: positive("MAILBOX_PER_THREAD_PER_MIN", 10)?,
            max_concurrent: usize::try_from(positive("MAILBOX_MAX_CONCURRENT", 2)?)
                .context("MAILBOX_MAX_CONCURRENT inválido")?,
        })
    }
}

/// Los buzones de un sitio. `site_key` es la clave de sus variables
/// (`VISOR_EXAMPLE`).
pub fn parse_mailboxes(
    get: &impl Fn(&str) -> Option<String>,
    site_key: &str,
    min_token_len: usize,
) -> anyhow::Result<Vec<Mailbox>> {
    let Some(raw) = get(&format!("SITE_MAILBOXES_{site_key}")) else {
        return Ok(Vec::new());
    };
    let mut list: Vec<Mailbox> = Vec::new();
    for name in raw
        .split(',')
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| !n.is_empty())
    {
        validate_name(&name)?;
        if list.iter().any(|m| m.name == name) {
            bail!("buzón repetido en SITE_MAILBOXES_{site_key}: {name}");
        }
        list.push(parse_mailbox(get, site_key, name, min_token_len)?);
    }
    Ok(list)
}

fn parse_mailbox(
    get: &impl Fn(&str) -> Option<String>,
    site_key: &str,
    name: String,
    min_token_len: usize,
) -> anyhow::Result<Mailbox> {
    // Doble `_` entre sitio y buzón. Como el nombre del buzón no puede tener
    // `--`, su clave no tiene `__` y dos buzones nunca comparten variables.
    let prefix = format!("MAILBOX_{site_key}__{}", env_key(&name));
    let positive = |suffix: &str, default: u64| -> anyhow::Result<u64> {
        let var = format!("{prefix}_{suffix}");
        let value: u64 = parse_or(get, &var, default)?;
        if value == 0 {
            bail!("{var} debe ser mayor que 0");
        }
        Ok(value)
    };
    let quota_bytes = positive("QUOTA_MB", DEFAULT_QUOTA_MB)?
        .checked_mul(BYTES_PER_MB)
        .with_context(|| format!("{prefix}_QUOTA_MB inválido"))?;
    let turnstile_secret = match get(&format!("{prefix}_TURNSTILE_SECRET")) {
        Some(s) if s.trim().is_empty() => bail!("{prefix}_TURNSTILE_SECRET está vacío"),
        Some(s) => Some(Secret::new(s.trim())),
        None => None,
    };
    let read_token = match get(&format!("{prefix}_READ_TOKEN")) {
        Some(t) if t.trim().len() < min_token_len => {
            bail!("{prefix}_READ_TOKEN debe tener al menos {min_token_len} caracteres")
        }
        Some(t) => Some(Secret::new(t.trim())),
        None => None,
    };
    let ntfy_topic = match get(&format!("{prefix}_NTFY_TOPIC")) {
        Some(t) => Some(validate_topic(t.trim(), &format!("{prefix}_NTFY_TOPIC"))?),
        None => None,
    };
    let days = positive("RETENTION_DAYS", DEFAULT_RETENTION_DAYS)?;
    if days > MAX_RETENTION_DAYS {
        bail!("{prefix}_RETENTION_DAYS es demasiado grande");
    }
    Ok(Mailbox {
        quota_bytes,
        max_messages: positive("MAX_MESSAGES", DEFAULT_MAX_MESSAGES)?,
        messages_per_thread: positive("MESSAGES_PER_THREAD", DEFAULT_MESSAGES_PER_THREAD)?,
        turnstile_secret,
        read_token,
        ntfy_topic,
        retention: Duration::from_secs(days * SECS_PER_DAY),
        name,
    })
}

/// Un tema de ntfy: letras, números, `_` y `-`, hasta 64.
fn validate_topic(topic: &str, var: &str) -> anyhow::Result<String> {
    let valid = !topic.is_empty()
        && topic.len() <= MAX_TOPIC_LEN
        && topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid {
        bail!("{var} inválido: '{topic}' (letras, números, '_' y '-', hasta {MAX_TOPIC_LEN})");
    }
    Ok(topic.to_string())
}

/// Minúsculas, números y `-`, sin `-` al inicio, al final ni repetido.
fn validate_name(name: &str) -> anyhow::Result<()> {
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--");
    if !valid {
        bail!(
            "nombre de buzón inválido: '{name}' (minúsculas, números y '-' sin repetir, hasta {MAX_NAME_LEN})"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const SECRET: &str = "0x4AAAAAAAsecreto-de-turnstile";
    const READ_TOKEN: &str = "llave-de-lectura-de-al-menos-32-caracteres";

    fn parse(vars: &[(&str, &str)]) -> anyhow::Result<Vec<Mailbox>> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        parse_mailboxes(&|k: &str| vars.get(k).cloned(), "VISOR_EXAMPLE", 32)
    }

    fn err(vars: &[(&str, &str)]) -> String {
        format!("{:#}", parse(vars).unwrap_err())
    }

    #[test]
    fn sin_variable_no_hay_buzones() {
        assert!(parse(&[]).unwrap().is_empty());
        assert!(parse(&[("SITE_MAILBOXES_VISOR_EXAMPLE", " , ")])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn lee_buzones_con_defaults_y_propios() {
        let list = parse(&[
            ("SITE_MAILBOXES_VISOR_EXAMPLE", " Cocinas, mis-dudas "),
            ("MAILBOX_VISOR_EXAMPLE__MIS_DUDAS_QUOTA_MB", "10"),
            ("MAILBOX_VISOR_EXAMPLE__MIS_DUDAS_MAX_MESSAGES", "100"),
            ("MAILBOX_VISOR_EXAMPLE__MIS_DUDAS_MESSAGES_PER_THREAD", "7"),
            ("MAILBOX_VISOR_EXAMPLE__MIS_DUDAS_TURNSTILE_SECRET", SECRET),
            (
                "MAILBOX_VISOR_EXAMPLE__MIS_DUDAS_NTFY_TOPIC",
                " jonas-cocinas ",
            ),
            ("MAILBOX_VISOR_EXAMPLE__MIS_DUDAS_RETENTION_DAYS", "30"),
            ("MAILBOX_VISOR_EXAMPLE__MIS_DUDAS_READ_TOKEN", READ_TOKEN),
        ])
        .unwrap();
        let cocinas = &list[0];
        assert_eq!(cocinas.name, "cocinas");
        assert_eq!(cocinas.quota_bytes, 1024 * 1024 * 1024);
        assert_eq!(cocinas.max_messages, 20_000);
        assert_eq!(cocinas.messages_per_thread, 500);
        assert!(cocinas.turnstile_secret.is_none());
        assert!(cocinas.ntfy_topic.is_none());
        assert!(cocinas.read_token.is_none());
        assert_eq!(cocinas.retention, Duration::from_secs(183 * 24 * 60 * 60));
        let dudas = &list[1];
        assert_eq!(dudas.name, "mis-dudas");
        assert_eq!(dudas.quota_bytes, 10 * 1024 * 1024);
        assert_eq!(dudas.max_messages, 100);
        assert_eq!(dudas.messages_per_thread, 7);
        assert_eq!(dudas.turnstile_secret.as_ref().unwrap().expose(), SECRET);
        assert_eq!(dudas.read_token.as_ref().unwrap().expose(), READ_TOKEN);
        assert_eq!(dudas.ntfy_topic.as_deref(), Some("jonas-cocinas"));
        assert_eq!(dudas.retention, Duration::from_secs(30 * 24 * 60 * 60));
    }

    #[test]
    fn rechaza_configuraciones_malas() {
        let list = "SITE_MAILBOXES_VISOR_EXAMPLE";
        let long_topic = "t".repeat(65);
        assert!(err(&[(list, "a,a")]).contains("repetido"));
        for bad in ["_buzon", "-a", "a-", "a--b", "a.b", "a_b", &"x".repeat(64)] {
            assert!(err(&[(list, bad)]).contains("inválido"), "{bad}");
        }
        for (var, value, msg) in [
            ("MAILBOX_VISOR_EXAMPLE__A_QUOTA_MB", "0", "mayor que 0"),
            ("MAILBOX_VISOR_EXAMPLE__A_QUOTA_MB", "-1", "inválido"),
            (
                "MAILBOX_VISOR_EXAMPLE__A_QUOTA_MB",
                "99999999999999999",
                "inválido",
            ),
            ("MAILBOX_VISOR_EXAMPLE__A_MAX_MESSAGES", "0", "mayor que 0"),
            (
                "MAILBOX_VISOR_EXAMPLE__A_MESSAGES_PER_THREAD",
                "0",
                "mayor que 0",
            ),
            ("MAILBOX_VISOR_EXAMPLE__A_TURNSTILE_SECRET", "  ", "vacío"),
            ("MAILBOX_VISOR_EXAMPLE__A_READ_TOKEN", "", "al menos 32"),
            (
                "MAILBOX_VISOR_EXAMPLE__A_READ_TOKEN",
                "corta",
                "al menos 32",
            ),
            ("MAILBOX_VISOR_EXAMPLE__A_NTFY_TOPIC", "", "inválido"),
            (
                "MAILBOX_VISOR_EXAMPLE__A_NTFY_TOPIC",
                "con espacio",
                "inválido",
            ),
            ("MAILBOX_VISOR_EXAMPLE__A_NTFY_TOPIC", "a/b", "inválido"),
            ("MAILBOX_VISOR_EXAMPLE__A_NTFY_TOPIC", "ñandú", "inválido"),
            (
                "MAILBOX_VISOR_EXAMPLE__A_NTFY_TOPIC",
                &long_topic,
                "inválido",
            ),
            (
                "MAILBOX_VISOR_EXAMPLE__A_RETENTION_DAYS",
                "0",
                "mayor que 0",
            ),
            ("MAILBOX_VISOR_EXAMPLE__A_RETENTION_DAYS", "-5", "inválido"),
            (
                "MAILBOX_VISOR_EXAMPLE__A_RETENTION_DAYS",
                "99999999999",
                "demasiado grande",
            ),
        ] {
            let e = err(&[(list, "a"), (var, value)]);
            assert!(e.contains(msg), "{var}={value}: {e}");
        }
    }

    #[test]
    fn limites_globales() {
        let vars: HashMap<&str, &str> = HashMap::new();
        let get = |k: &str| vars.get(k).map(|v| (*v).to_string());
        let l = MailboxLimits::from_lookup(&get).unwrap();
        assert_eq!(
            (l.per_ip_per_min, l.per_thread_per_min, l.max_concurrent),
            (5, 10, 2)
        );
        for name in [
            "MAILBOX_PER_IP_PER_MIN",
            "MAILBOX_PER_THREAD_PER_MIN",
            "MAILBOX_MAX_CONCURRENT",
        ] {
            let get = |k: &str| (k == name).then(|| "0".to_string());
            assert!(MailboxLimits::from_lookup(&get).is_err(), "{name}");
        }
    }

    #[test]
    fn el_debug_no_muestra_el_secreto() {
        let list = parse(&[
            ("SITE_MAILBOXES_VISOR_EXAMPLE", "a"),
            ("MAILBOX_VISOR_EXAMPLE__A_TURNSTILE_SECRET", SECRET),
            ("MAILBOX_VISOR_EXAMPLE__A_READ_TOKEN", READ_TOKEN),
        ])
        .unwrap();
        let debug = format!("{list:?}");
        assert!(!debug.contains(SECRET));
        assert!(!debug.contains(READ_TOKEN));
    }
}
