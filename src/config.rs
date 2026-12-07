use anyhow::{bail, Context};

use crate::{
    secret::Secret,
    site::{parse_sites, Sites},
};

const MIN_TOKEN_LEN: usize = 32;
const DEFAULT_REGION: &str = "us-east-1";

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

        Ok(Self {
            database_url,
            port,
            minio,
            sites,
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
        ] {
            let mut v = vars();
            v.insert(name.to_string(), value.to_string());
            assert!(load(&v).is_err(), "{name}={value}");
        }
    }

    #[test]
    fn el_debug_no_muestra_secretos() {
        let shown = format!("{:?}", load(&vars()).unwrap());
        for secret in [TOKEN, DB_PASS, MINIO_PASS] {
            assert!(!shown.contains(secret), "se filtró {secret}");
        }
    }
}
