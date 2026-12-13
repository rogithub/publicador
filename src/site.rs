//! Sitios publicados: cada uno con sus hosts, su llave y sus límites.
//!
//! Agregar un sitio es configuración (ver README): `SITES=visor-example`
//! y, por sitio, `SITE_HOSTS_<SITIO>` y `SITE_TOKEN_<SITIO>` (obligatorios)
//! más `SITE_QUOTA_MB_<SITIO>`, `SITE_UPLOADS_PER_MIN_<SITIO>` y sus buzones
//! (opcionales, ver [`crate::mailbox::config`]).

use std::{collections::HashMap, sync::Arc};

use anyhow::{bail, Context};

use crate::{
    config::parse_or,
    host::normalize_host,
    mailbox::config::{parse_mailboxes, Mailbox},
    secret::Secret,
};

const DEFAULT_QUOTA_MB: u64 = 5 * 1024;
const DEFAULT_UPLOADS_PER_MIN: u32 = 300;
const MAX_NAME_LEN: usize = 63;
pub(crate) const BYTES_PER_MB: u64 = 1024 * 1024;

#[derive(Debug)]
pub struct Site {
    /// También es el prefijo de sus objetos en el bucket (`<sitio>/…`).
    pub name: String,
    pub hosts: Vec<String>,
    pub token: Secret,
    pub quota_bytes: u64,
    pub uploads_per_min: u32,
    /// Los buzones del sitio; se leen con la llave del sitio o, si la tienen,
    /// con su llave de lectura.
    pub mailboxes: Vec<Mailbox>,
}

impl Site {
    pub fn mailbox(&self, name: &str) -> Option<&Mailbox> {
        self.mailboxes.iter().find(|m| m.name == name)
    }

    /// Sus llaves de lectura, con el buzón que abre cada una.
    pub fn read_tokens(&self) -> impl Iterator<Item = (&str, &Secret)> {
        self.mailboxes
            .iter()
            .filter_map(|m| Some((m.name.as_str(), m.read_token.as_ref()?)))
    }

    /// El prefijo de sus archivos en el bucket: `<sitio>/`.
    pub fn key_prefix(&self) -> String {
        format!("{}/", self.name)
    }
}

/// Los sitios configurados, con búsqueda por host.
#[derive(Debug)]
pub struct Sites {
    list: Vec<Arc<Site>>,
    by_host: HashMap<String, Arc<Site>>,
}

impl Sites {
    /// El sitio de un host ya normalizado (ver [`normalize_host`]).
    pub fn by_host(&self, host: &str) -> Option<&Arc<Site>> {
        self.by_host.get(host)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Site>> {
        self.list.iter()
    }

    pub fn names(&self) -> Vec<String> {
        self.list.iter().map(|s| s.name.clone()).collect()
    }
}

/// `visor-example` → `VISOR_EXAMPLE`, para armar los nombres de sus
/// variables de entorno.
pub(crate) fn env_key(name: &str) -> String {
    name.to_ascii_uppercase().replace('-', "_")
}

/// Letras minúsculas, números y `-`; sin `-` al inicio ni al final. Como el
/// nombre es el prefijo en el bucket, no puede empezar con `_` (eso es del
/// buzón: `_buzon/…`).
fn validate_name(name: &str) -> anyhow::Result<()> {
    let valid_chars = name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if name.is_empty()
        || name.len() > MAX_NAME_LEN
        || !valid_chars
        || name.starts_with('-')
        || name.ends_with('-')
    {
        bail!(
            "nombre de sitio inválido: '{name}' (minúsculas, números y '-', hasta {MAX_NAME_LEN})"
        );
    }
    Ok(())
}

pub fn parse_sites(
    get: &impl Fn(&str) -> Option<String>,
    min_token_len: usize,
) -> anyhow::Result<Sites> {
    let raw = get("SITES").context("falta la variable de entorno SITES")?;
    let names: Vec<String> = raw
        .split(',')
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|n| !n.is_empty())
        .collect();
    if names.is_empty() {
        bail!("SITES no tiene ningún sitio");
    }

    let mut list: Vec<Arc<Site>> = Vec::new();
    let mut by_host: HashMap<String, Arc<Site>> = HashMap::new();
    for name in names {
        validate_name(&name)?;
        if list.iter().any(|s| s.name == name) {
            bail!("sitio repetido en SITES: {name}");
        }
        let site = Arc::new(parse_site(get, &name, min_token_len)?);
        check_unique_tokens(&site, &list)?;
        for host in &site.hosts {
            if let Some(other) = by_host.get(host) {
                bail!(
                    "el host {host} está en dos sitios: {} y {}",
                    other.name,
                    site.name
                );
            }
            by_host.insert(host.clone(), Arc::clone(&site));
        }
        list.push(site);
    }
    Ok(Sites { list, by_host })
}

fn parse_site(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    min_token_len: usize,
) -> anyhow::Result<Site> {
    let key = env_key(name);

    let raw_hosts =
        get(&format!("SITE_HOSTS_{key}")).with_context(|| format!("falta SITE_HOSTS_{key}"))?;
    let mut hosts: Vec<String> = Vec::new();
    for host in raw_hosts.split(',').filter_map(normalize_host) {
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    if hosts.is_empty() {
        bail!("SITE_HOSTS_{key} no tiene ningún host");
    }

    let token =
        get(&format!("SITE_TOKEN_{key}")).with_context(|| format!("falta SITE_TOKEN_{key}"))?;
    if token.len() < min_token_len {
        bail!("SITE_TOKEN_{key} debe tener al menos {min_token_len} caracteres");
    }

    let quota_mb: u64 = parse_or(get, &format!("SITE_QUOTA_MB_{key}"), DEFAULT_QUOTA_MB)?;
    let quota_bytes = quota_mb
        .checked_mul(BYTES_PER_MB)
        .filter(|b| *b > 0)
        .with_context(|| format!("SITE_QUOTA_MB_{key} debe ser mayor que 0"))?;

    let uploads_per_min: u32 = parse_or(
        get,
        &format!("SITE_UPLOADS_PER_MIN_{key}"),
        DEFAULT_UPLOADS_PER_MIN,
    )?;
    if uploads_per_min == 0 {
        bail!("SITE_UPLOADS_PER_MIN_{key} debe ser mayor que 0");
    }

    Ok(Site {
        name: name.to_string(),
        hosts,
        token: Secret::new(token),
        quota_bytes,
        uploads_per_min,
        mailboxes: parse_mailboxes(get, &key, min_token_len)?,
    })
}

/// Ninguna llave se repite, ni entre sitios ni entre una de sitio y una de
/// lectura: si no, la de lectura podría publicar y borrar.
fn check_unique_tokens(site: &Site, previous: &[Arc<Site>]) -> anyhow::Result<()> {
    let key = env_key(&site.name);
    let mut seen: Vec<&str> = previous
        .iter()
        .flat_map(|s| std::iter::once(&s.token).chain(s.read_tokens().map(|(_, t)| t)))
        .map(Secret::expose)
        .collect();
    if seen.contains(&site.token.expose()) {
        bail!("SITE_TOKEN_{key} repite la llave de otro sitio");
    }
    seen.push(site.token.expose());
    for (mailbox, token) in site.read_tokens() {
        if seen.contains(&token.expose()) {
            bail!(
                "MAILBOX_{key}__{}_READ_TOKEN repite otra llave",
                env_key(mailbox)
            );
        }
        seen.push(token.expose());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TOKEN_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn parse(vars: &[(&str, &str)]) -> anyhow::Result<Sites> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        parse_sites(&|k: &str| vars.get(k).cloned(), 32)
    }

    fn err(vars: &[(&str, &str)]) -> String {
        format!("{:#}", parse(vars).unwrap_err())
    }

    #[test]
    fn lee_un_sitio_con_defaults() {
        let sites = parse(&[
            ("SITES", " Visor-Example ,"),
            (
                "SITE_HOSTS_VISOR_EXAMPLE",
                "Visor.example.com, v2.example.com:443",
            ),
            ("SITE_TOKEN_VISOR_EXAMPLE", TOKEN_A),
        ])
        .unwrap();
        let site = sites.by_host("v2.example.com").unwrap();
        assert_eq!(site.name, "visor-example");
        assert_eq!(site.hosts, vec!["visor.example.com", "v2.example.com"]);
        assert_eq!(site.quota_bytes, 5 * 1024 * 1024 * 1024);
        assert_eq!(site.uploads_per_min, 300);
        assert!(sites.by_host("otro.com").is_none());
    }

    #[test]
    fn limites_por_sitio() {
        let sites = parse(&[
            ("SITES", "a"),
            ("SITE_HOSTS_A", "a.com"),
            ("SITE_TOKEN_A", TOKEN_A),
            ("SITE_QUOTA_MB_A", "10"),
            ("SITE_UPLOADS_PER_MIN_A", "5"),
        ])
        .unwrap();
        let site = sites.by_host("a.com").unwrap();
        assert_eq!(site.quota_bytes, 10 * 1024 * 1024);
        assert_eq!(site.uploads_per_min, 5);
    }

    #[test]
    fn rechaza_configuraciones_malas() {
        let base = [
            ("SITE_HOSTS_A", "a.com"),
            ("SITE_TOKEN_A", TOKEN_A),
            ("SITE_HOSTS_B", "b.com"),
            ("SITE_TOKEN_B", TOKEN_B),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let mut v: Vec<(&str, &str)> = base.to_vec();
            v.extend_from_slice(extra);
            err(&v)
        };

        assert!(err(&[]).contains("SITES"));
        assert!(with(&[("SITES", " , ")]).contains("ningún sitio"));
        assert!(with(&[("SITES", "a,a")]).contains("repetido"));
        assert!(with(&[("SITES", "_buzon")]).contains("inválido"));
        assert!(with(&[("SITES", "-a")]).contains("inválido"));
        assert!(with(&[("SITES", "a.b")]).contains("inválido"));
        assert!(with(&[("SITES", "c")]).contains("SITE_HOSTS_C"));

        assert!(err(&[("SITES", "a"), ("SITE_HOSTS_A", " ,")]).contains("ningún host"));
        assert!(err(&[("SITES", "a"), ("SITE_HOSTS_A", "a.com")]).contains("SITE_TOKEN_A"));
        assert!(err(&[
            ("SITES", "a"),
            ("SITE_HOSTS_A", "a.com"),
            ("SITE_TOKEN_A", "corta")
        ])
        .contains("al menos 32"));
        assert!(err(&[
            ("SITES", "a,b"),
            ("SITE_HOSTS_A", "a.com"),
            ("SITE_TOKEN_A", TOKEN_A),
            ("SITE_HOSTS_B", "b.com"),
            ("SITE_TOKEN_B", TOKEN_A),
        ])
        .contains("repite la llave"));
        assert!(err(&[
            ("SITES", "a,b"),
            ("SITE_HOSTS_A", "a.com"),
            ("SITE_TOKEN_A", TOKEN_A),
            ("SITE_HOSTS_B", "A.com"),
            ("SITE_TOKEN_B", TOKEN_B),
        ])
        .contains("dos sitios"));

        assert!(with(&[("SITES", "a"), ("SITE_QUOTA_MB_A", "0")]).contains("mayor que 0"));
        assert!(with(&[("SITES", "a"), ("SITE_QUOTA_MB_A", "-1")]).contains("inválido"));
        assert!(with(&[("SITES", "a"), ("SITE_UPLOADS_PER_MIN_A", "0")]).contains("mayor que 0"));
    }

    #[test]
    fn las_llaves_de_lectura_no_repiten_otra() {
        const READ: &str = "rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr";
        let base = [
            ("SITES", "a,b"),
            ("SITE_HOSTS_A", "a.com"),
            ("SITE_TOKEN_A", TOKEN_A),
            ("SITE_MAILBOXES_A", "uno,dos"),
            ("SITE_HOSTS_B", "b.com"),
            ("SITE_TOKEN_B", TOKEN_B),
            ("SITE_MAILBOXES_B", "uno"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let mut v: Vec<(&str, &str)> = base.to_vec();
            v.extend_from_slice(extra);
            parse(&v)
        };

        let sites = with(&[("MAILBOX_A__DOS_READ_TOKEN", READ)]).unwrap();
        let site = sites.by_host("a.com").unwrap();
        let tokens: Vec<_> = site.read_tokens().map(|(m, t)| (m, t.expose())).collect();
        assert_eq!(tokens, vec![("dos", READ)]);

        for (extra, var) in [
            // La de su sitio y la de otro, antes o después en la lista.
            (
                vec![("MAILBOX_A__UNO_READ_TOKEN", TOKEN_A)],
                "MAILBOX_A__UNO_READ_TOKEN",
            ),
            (
                vec![("MAILBOX_B__UNO_READ_TOKEN", TOKEN_A)],
                "MAILBOX_B__UNO_READ_TOKEN",
            ),
            (vec![("MAILBOX_A__UNO_READ_TOKEN", TOKEN_B)], "SITE_TOKEN_B"),
            // Otra de lectura, del mismo sitio o de otro.
            (
                vec![
                    ("MAILBOX_A__UNO_READ_TOKEN", READ),
                    ("MAILBOX_A__DOS_READ_TOKEN", READ),
                ],
                "MAILBOX_A__DOS_READ_TOKEN",
            ),
            (
                vec![
                    ("MAILBOX_A__UNO_READ_TOKEN", READ),
                    ("MAILBOX_B__UNO_READ_TOKEN", READ),
                ],
                "MAILBOX_B__UNO_READ_TOKEN",
            ),
        ] {
            let e = format!("{:#}", with(&extra).unwrap_err());
            assert!(e.contains(var) && e.contains("repite"), "{e}");
        }
    }

    #[test]
    fn el_debug_no_muestra_llaves() {
        let sites = parse(&[
            ("SITES", "a"),
            ("SITE_HOSTS_A", "a.com"),
            ("SITE_TOKEN_A", TOKEN_A),
        ])
        .unwrap();
        assert!(!format!("{sites:?}").contains(TOKEN_A));
    }
}
