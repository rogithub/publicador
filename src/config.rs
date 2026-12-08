use std::time::Duration;

use anyhow::{bail, Context};

use crate::{
    mailbox::config::MailboxLimits,
    secret::Secret,
    site::{parse_sites, Sites},
};

const MIN_TOKEN_LEN: usize = 32;
const DEFAULT_REGION: &str = "us-east-1";
const BYTES_PER_MB: u64 = 1024 * 1024;

/// Configuración desde variables de entorno (ver README). Si algo falta o está
/// mal, el servicio no arranca. El `Debug` es seguro: los secretos son
/// [`Secret`].
#[derive(Debug)]
pub struct Config {
    pub database_url: Secret,
    /// Único puerto: sitios, API y salud.
    pub port: u16,
    pub minio: MinioConfig,
    pub sites: Sites,
    pub uploads: UploadConfig,
    /// Intentos con llave mala por minuto y por IP antes de responder 429.
    pub auth_failures_per_min: u32,
    pub mailbox: MailboxLimits,
    /// Para avisar por ntfy. Obligatorio si algún buzón tiene tema.
    pub ntfy: Option<NtfyConfig>,
}

#[derive(Debug, Clone)]
pub struct NtfyConfig {
    /// Base de ntfy, sin `/` al final (p. ej. el Service interno).
    pub url: String,
    /// Token con permiso de escritura en los temas de los buzones.
    pub token: Secret,
}

impl NtfyConfig {
    /// `NTFY_URL` y `NTFY_TOKEN`: las dos o ninguna. Si algún buzón tiene
    /// tema, son obligatorias.
    fn from_lookup(
        get: &impl Fn(&str) -> Option<String>,
        sites: &Sites,
    ) -> anyhow::Result<Option<Self>> {
        let wanted = sites
            .iter()
            .flat_map(|s| s.mailboxes.iter())
            .any(|m| m.ntfy_topic.is_some());
        let url = get("NTFY_URL").map(|u| u.trim().trim_end_matches('/').to_string());
        let token = get("NTFY_TOKEN").map(|t| t.trim().to_string());
        let (url, token) = match (url, token) {
            (None, None) if wanted => {
                bail!("falta la variable de entorno NTFY_URL (hay buzones con NTFY_TOPIC)")
            }
            (None, None) => return Ok(None),
            (None, Some(_)) => bail!("falta la variable de entorno NTFY_URL"),
            (Some(_), None) => bail!("falta la variable de entorno NTFY_TOKEN"),
            (Some(url), Some(token)) => (url, token),
        };
        if !(url.starts_with("http://") || url.starts_with("https://"))
            || url.len() <= "https://".len()
        {
            bail!("NTFY_URL debe empezar con http:// o https://");
        }
        // Una credencial en la URL podría salir en un error; va en el token.
        if url.contains('@') {
            bail!("NTFY_URL no lleva usuario ni contraseña: el token va en NTFY_TOKEN");
        }
        if token.is_empty() {
            bail!("NTFY_TOKEN está vacío");
        }
        Ok(Some(Self {
            url,
            token: Secret::new(token),
        }))
    }
}

/// Límites de las subidas: acotan la memoria y que un cliente lento no acapare
/// el servicio.
#[derive(Debug, Clone)]
pub struct UploadConfig {
    pub max_file_bytes: u64,
    /// Subidas a la vez en todo el servicio (cada una usa ~15 MB de buffers).
    pub max_concurrent: usize,
    /// Espera máxima por un lugar; después, 503.
    pub queue_wait: Duration,
    /// Se corta la subida que pasa este tiempo sin mandar bytes.
    pub idle_timeout: Duration,
    /// Tiempo máximo de una subida completa.
    pub total_timeout: Duration,
    /// Espera antes de borrar un objeto reemplazado o borrado, para no cortar
    /// a quien lo está descargando en ese momento. Puede ser 0.
    pub old_object_grace: Duration,
}

impl UploadConfig {
    fn from_lookup(get: &impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let positive = |name: &str, default: u64| -> anyhow::Result<u64> {
            let value: u64 = parse_or(get, name, default)?;
            if value == 0 {
                bail!("{name} debe ser mayor que 0");
            }
            Ok(value)
        };
        let max_file_bytes = positive("MAX_FILE_MB", 50)?
            .checked_mul(BYTES_PER_MB)
            .context("MAX_FILE_MB inválido")?;
        let max_concurrent = usize::try_from(positive("MAX_CONCURRENT_UPLOADS", 4)?)
            .context("MAX_CONCURRENT_UPLOADS inválido")?;
        let idle = positive("UPLOAD_IDLE_TIMEOUT_SECS", 30)?;
        let total = positive("UPLOAD_TOTAL_TIMEOUT_SECS", 600)?;
        if idle > total {
            bail!("UPLOAD_IDLE_TIMEOUT_SECS no puede ser mayor que UPLOAD_TOTAL_TIMEOUT_SECS");
        }
        Ok(Self {
            max_file_bytes,
            max_concurrent,
            queue_wait: Duration::from_secs(positive("UPLOAD_QUEUE_WAIT_SECS", 5)?),
            idle_timeout: Duration::from_secs(idle),
            total_timeout: Duration::from_secs(total),
            old_object_grace: Duration::from_secs(parse_or(get, "OLD_OBJECT_GRACE_SECS", 30)?),
        })
    }
}

#[derive(Debug)]
pub struct MinioConfig {
    /// URL de MinIO, p. ej. `http://minio.minio-system:9000`.
    pub endpoint: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: Secret,
    pub region: String,
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let required =
            |name: &str| get(name).with_context(|| format!("falta la variable de entorno {name}"));

        let database_url = Secret::new(required("DATABASE_URL")?);
        let port = parse_or(&get, "PORT", 3000)?;

        let endpoint = required("MINIO_ENDPOINT")?.trim().to_string();
        if !(endpoint.starts_with("http://") || endpoint.starts_with("https://")) {
            bail!("MINIO_ENDPOINT debe empezar con http:// o https://");
        }
        let bucket = required("MINIO_BUCKET")?.trim().to_string();
        validate_bucket(&bucket)?;
        let minio = MinioConfig {
            endpoint,
            bucket,
            access_key: required("MINIO_ACCESS_KEY")?,
            secret_key: Secret::new(required("MINIO_SECRET_KEY")?),
            region: get("MINIO_REGION").unwrap_or_else(|| DEFAULT_REGION.to_string()),
        };

        let sites = parse_sites(&get, MIN_TOKEN_LEN)?;
        let uploads = UploadConfig::from_lookup(&get)?;
        let auth_failures_per_min: u32 = parse_or(&get, "AUTH_FAILURES_PER_MIN", 30)?;
        if auth_failures_per_min == 0 {
            bail!("AUTH_FAILURES_PER_MIN debe ser mayor que 0");
        }

        let ntfy = NtfyConfig::from_lookup(&get, &sites)?;

        Ok(Self {
            database_url,
            port,
            minio,
            sites,
            uploads,
            auth_failures_per_min,
            mailbox: MailboxLimits::from_lookup(&get)?,
            ntfy,
        })
    }
}

/// Reglas de nombres de bucket de S3: 3 a 63 caracteres, minúsculas, números,
/// `.` y `-`.
fn validate_bucket(bucket: &str) -> anyhow::Result<()> {
    let valid = (3..=63).contains(&bucket.len())
        && bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
    if !valid {
        bail!("MINIO_BUCKET inválido: '{bucket}'");
    }
    Ok(())
}

pub(crate) fn parse_or<T: std::str::FromStr>(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: T,
) -> anyhow::Result<T> {
    match get(name) {
        Some(v) => v
            .trim()
            .parse()
            .ok()
            .with_context(|| format!("{name} inválido: {v}")),
        None => Ok(default),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const TOKEN: &str = "llave-del-sitio-de-al-menos-32-caracteres";
    const DB_PASS: &str = "pass-de-la-bd";
    const MINIO_PASS: &str = "pass-de-minio";

    fn vars() -> HashMap<String, String> {
        [
            (
                "DATABASE_URL",
                "postgres://publicador:pass-de-la-bd@db/publicador",
            ),
            ("MINIO_ENDPOINT", "http://minio:9000"),
            ("MINIO_BUCKET", "sitios"),
            ("MINIO_ACCESS_KEY", "publicador"),
            ("MINIO_SECRET_KEY", MINIO_PASS),
            ("SITES", "visor"),
            ("SITE_HOSTS_VISOR", "visor.example.com"),
            ("SITE_TOKEN_VISOR", TOKEN),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    fn load(vars: &HashMap<String, String>) -> anyhow::Result<Config> {
        Config::from_lookup(|k| vars.get(k).cloned())
    }

    #[test]
    fn lee_la_config_con_defaults() {
        let config = load(&vars()).unwrap();
        assert_eq!(config.port, 3000);
        assert_eq!(config.minio.region, "us-east-1");
        assert_eq!(config.sites.names(), vec!["visor"]);
        let u = &config.uploads;
        assert_eq!(u.max_file_bytes, 50 * 1024 * 1024);
        assert_eq!(u.max_concurrent, 4);
        assert_eq!(u.queue_wait, Duration::from_secs(5));
        assert_eq!(u.idle_timeout, Duration::from_secs(30));
        assert_eq!(u.total_timeout, Duration::from_secs(600));
        assert_eq!(u.old_object_grace, Duration::from_secs(30));
        assert_eq!(config.auth_failures_per_min, 30);
    }

    #[test]
    fn la_espera_del_objeto_viejo_puede_ser_cero() {
        let mut v = vars();
        v.insert("OLD_OBJECT_GRACE_SECS".into(), "0".into());
        assert_eq!(load(&v).unwrap().uploads.old_object_grace, Duration::ZERO);
    }

    #[test]
    fn falta_cada_obligatoria() {
        for name in [
            "DATABASE_URL",
            "MINIO_ENDPOINT",
            "MINIO_BUCKET",
            "MINIO_ACCESS_KEY",
            "MINIO_SECRET_KEY",
            "SITES",
        ] {
            let mut v = vars();
            v.remove(name);
            let err = format!("{:#}", load(&v).unwrap_err());
            assert!(err.contains(name), "{name}: {err}");
        }
    }

    #[test]
    fn rechaza_valores_malos() {
        for (name, value) in [
            ("PORT", "abc"),
            ("PORT", "70000"),
            ("MINIO_ENDPOINT", "minio:9000"),
            ("MINIO_BUCKET", "Sitios"),
            ("MINIO_BUCKET", "s"),
            ("MAX_FILE_MB", "0"),
            ("MAX_FILE_MB", "-1"),
            ("MAX_FILE_MB", "99999999999999999"),
            ("MAX_CONCURRENT_UPLOADS", "0"),
            ("UPLOAD_QUEUE_WAIT_SECS", "0"),
            ("UPLOAD_IDLE_TIMEOUT_SECS", "0"),
            ("UPLOAD_IDLE_TIMEOUT_SECS", "601"),
            ("UPLOAD_TOTAL_TIMEOUT_SECS", "0"),
            ("OLD_OBJECT_GRACE_SECS", "-1"),
            ("AUTH_FAILURES_PER_MIN", "0"),
        ] {
            let mut v = vars();
            v.insert(name.to_string(), value.to_string());
            assert!(load(&v).is_err(), "{name}={value}");
        }
    }

    const NTFY_TOKEN: &str = "tk_token-de-ntfy-de-prueba";

    /// Un buzón con tema de ntfy.
    fn with_topic() -> HashMap<String, String> {
        let mut v = vars();
        v.insert("SITE_MAILBOXES_VISOR".into(), "cocinas".into());
        v.insert(
            "MAILBOX_VISOR__COCINAS_NTFY_TOPIC".into(),
            "jonas-cocinas".into(),
        );
        v
    }

    #[test]
    fn ntfy_es_opcional_sin_temas() {
        assert!(load(&vars()).unwrap().ntfy.is_none());
        // Configurado sin temas: arranca (el log lo avisa).
        let mut v = vars();
        v.insert("NTFY_URL".into(), "http://ntfy.example".into());
        v.insert("NTFY_TOKEN".into(), NTFY_TOKEN.into());
        assert!(load(&v).unwrap().ntfy.is_some());
    }

    #[test]
    fn lee_ntfy() {
        let mut v = with_topic();
        v.insert("NTFY_URL".into(), " https://ntfy.example.com/ ".into());
        v.insert("NTFY_TOKEN".into(), NTFY_TOKEN.into());
        let ntfy = load(&v).unwrap().ntfy.unwrap();
        assert_eq!(ntfy.url, "https://ntfy.example.com");
        assert_eq!(ntfy.token.expose(), NTFY_TOKEN);
    }

    #[test]
    fn ntfy_incompleto_o_malo_no_arranca() {
        let url = ("NTFY_URL", "http://ntfy.example");
        let token = ("NTFY_TOKEN", NTFY_TOKEN);
        for (pairs, msg) in [
            (vec![], "NTFY_URL"),
            (vec![url], "NTFY_TOKEN"),
            (vec![token], "NTFY_URL"),
            (vec![("NTFY_URL", "ntfy.example"), token], "NTFY_URL"),
            (vec![("NTFY_URL", "https://"), token], "NTFY_URL"),
            (
                vec![("NTFY_URL", "https://u:p@ntfy.example"), token],
                "NTFY_TOKEN",
            ),
            (vec![url, ("NTFY_TOKEN", "  ")], "vacío"),
        ] {
            let mut v = with_topic();
            for (k, value) in &pairs {
                v.insert((*k).to_string(), (*value).to_string());
            }
            let err = format!("{:#}", load(&v).unwrap_err());
            assert!(err.contains(msg), "{pairs:?}: {err}");
        }
        // Sin temas, una sola de las dos también es un error.
        let mut v = vars();
        v.insert("NTFY_URL".into(), "http://ntfy.example".into());
        assert!(load(&v).is_err());
    }

    #[test]
    fn el_debug_no_muestra_secretos() {
        let mut v = with_topic();
        v.insert("NTFY_URL".into(), "http://ntfy.example".into());
        v.insert("NTFY_TOKEN".into(), NTFY_TOKEN.into());
        let shown = format!("{:?}", load(&v).unwrap());
        for secret in [TOKEN, DB_PASS, MINIO_PASS, NTFY_TOKEN] {
            assert!(!shown.contains(secret), "se filtró {secret}");
        }
    }
}
