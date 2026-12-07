//! Limpieza de objetos huérfanos: claves del bucket sin fila en `files`.
//!
//! Quedan cuando MinIO confirmó una subida pero Postgres falló, o cuando no se
//! pudo borrar el objeto viejo de un reemplazo o de un borrado (o el pod se
//! apagó antes de la espera). Son invisibles (todo lo público pasa por
//! `files`) y no cuentan para la cuota, así que no hay prisa: corre al arrancar
//! y cada 24 h.

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures_util::StreamExt;
use sqlx::PgPool;
use uuid::Uuid;

use crate::store::{ObjectKey, Store};

/// Un objeto más joven que esto puede ser una subida en curso, que todavía no
/// tiene fila: no se toca.
pub const MIN_AGE: Duration = Duration::from_secs(60 * 60);
const EVERY: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub deleted: usize,
    /// Huérfanos de menos de [`MIN_AGE`].
    pub young: usize,
    /// Claves sin versión legible: no se borra lo que no se entiende.
    pub unknown: usize,
}

/// Limpia los huérfanos de un sitio. Lee las claves de la BD **antes** de
/// listar el bucket: una subida que se registra en medio es más joven que
/// [`MIN_AGE`], así que no se borra.
pub async fn sweep_site(
    pool: &PgPool,
    store: &dyn Store,
    site: &str,
    now: SystemTime,
) -> anyhow::Result<SweepReport> {
    let known: HashSet<String> =
        sqlx::query_scalar::<_, String>("SELECT object_key FROM files WHERE site = $1")
            .bind(site)
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();

    let mut report = SweepReport::default();
    let mut keys = store.list(&ObjectKey::new(site)?);
    while let Some(key) = keys.next().await {
        let key = key?;
        if known.contains(key.as_str()) {
            continue;
        }
        match version_time(key.as_str()) {
            None => {
                tracing::warn!(%site, key = %key, "objeto sin versión en el bucket; no se borra");
                report.unknown += 1;
            }
            Some(t) if now.duration_since(t).unwrap_or_default() >= MIN_AGE => {
                store.delete(&key).await?;
                report.deleted += 1;
            }
            Some(_) => report.young += 1,
        }
    }
    Ok(report)
}

/// La hora de la versión de una clave `<sitio>/<ruta>@<uuidv7>`.
pub fn version_time(key: &str) -> Option<SystemTime> {
    let (_, version) = key.rsplit_once('@')?;
    let uuid = Uuid::parse_str(version).ok()?;
    if uuid.get_version_num() != 7 {
        return None;
    }
    let (secs, nanos) = uuid.get_timestamp()?.to_unix();
    Some(UNIX_EPOCH + Duration::new(secs, nanos))
}

/// Una versión nueva para una clave (uuidv7: ordenable por tiempo).
pub fn new_version() -> String {
    Uuid::now_v7().to_string()
}

/// Corre la limpieza de cada sitio configurado, al arrancar y cada 24 h. Los
/// sitios que salieron de `SITES` no se tocan (pudo ser un error de config).
pub fn spawn(pool: PgPool, store: Arc<dyn Store>, sites: Vec<String>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(EVERY);
        loop {
            tick.tick().await;
            for site in &sites {
                match sweep_site(&pool, store.as_ref(), site, SystemTime::now()).await {
                    Ok(r) => tracing::info!(
                        %site,
                        deleted = r.deleted,
                        young = r.young,
                        unknown = r.unknown,
                        "limpieza de huérfanos"
                    ),
                    Err(error) => tracing::warn!(%site, %error, "falló la limpieza de huérfanos"),
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use uuid::{NoContext, Timestamp};

    use super::*;

    #[test]
    fn lee_la_hora_de_la_version() {
        let ts = Timestamp::from_unix(NoContext, 1_800_000_000, 0);
        let key = format!("visor/a/b.bin@{}", Uuid::new_v7(ts));
        assert_eq!(
            version_time(&key),
            Some(UNIX_EPOCH + Duration::from_secs(1_800_000_000))
        );
        assert!(version_time(&format!("visor/a@{}", new_version())).is_some());

        for bad in [
            "visor/a/b.bin",
            "visor/a/b.bin@",
            "visor/a/b.bin@no-es-uuid",
            // Un uuid v4 no trae hora.
            "visor/a@6f9619ff-8b86-4011-b42d-00cf4fc964ff",
        ] {
            assert_eq!(version_time(bad), None, "{bad}");
        }
    }
}
