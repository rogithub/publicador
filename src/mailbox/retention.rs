//! Retención: un hilo sin mensajes nuevos en el plazo de su buzón
//! (`…_RETENTION_DAYS`, 6 meses por defecto) se borra con sus fotos.
//!
//! Corre al arrancar y cada 24 h. Los buzones que salieron de la config no se
//! tocan (pudo ser un error de config), igual que en la limpieza de
//! huérfanos.

use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use sqlx::PgPool;

use crate::{
    config::Config,
    mailbox::{
        config::Mailbox,
        db::{self, Target},
        photos_prefix, Thread,
    },
    objects::delete_later,
    store::Store,
};

const EVERY: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RetentionReport {
    pub threads: u64,
    pub messages: u64,
    pub photos: u64,
}

/// El momento antes del cual un hilo está vencido, en segundos Unix (como lo
/// recibe `to_timestamp` en Postgres).
pub fn cutoff(now: SystemTime, retention: Duration) -> f64 {
    let at = now.checked_sub(retention).unwrap_or(UNIX_EPOCH);
    at.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Borra los hilos vencidos de un buzón. Las fotos se borran después de
/// `grace`; si eso falla, las recoge la limpieza de huérfanos.
pub async fn expire_mailbox(
    pool: &PgPool,
    store: &Arc<dyn Store>,
    site: &str,
    mailbox: &Mailbox,
    now: SystemTime,
    grace: Duration,
) -> anyhow::Result<RetentionReport> {
    let cutoff = cutoff(now, mailbox.retention);
    let prefix = photos_prefix(site, &mailbox.name);
    let mut report = RetentionReport::default();
    for raw in db::stale_threads(pool, site, &mailbox.name, cutoff).await? {
        // Lo que está en la BD entró validado; si no, mejor no tocarlo.
        let Ok(thread) = Thread::new(&raw) else {
            tracing::warn!(%site, buzon = %mailbox.name, "hilo con nombre inválido en la BD; no se borra");
            continue;
        };
        let target = Target::StaleThread {
            thread: &thread,
            cutoff,
        };
        let (count, keys) = db::delete(pool, site, &mailbox.name, target).await?;
        if count == 0 {
            // Llegó un mensaje entre la búsqueda y el borrado.
            continue;
        }
        report.threads += 1;
        report.messages += count;
        report.photos += keys.len() as u64;
        delete_later(store, &prefix, keys, grace).await;
    }
    Ok(report)
}

/// Corre la retención de cada buzón configurado, al arrancar y cada 24 h.
pub fn spawn(pool: PgPool, store: Arc<dyn Store>, config: Arc<Config>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(EVERY);
        loop {
            tick.tick().await;
            for site in config.sites.iter() {
                for mailbox in &site.mailboxes {
                    let grace = config.uploads.old_object_grace;
                    let result = expire_mailbox(
                        &pool,
                        &store,
                        &site.name,
                        mailbox,
                        SystemTime::now(),
                        grace,
                    )
                    .await;
                    match result {
                        Ok(r) => tracing::info!(
                            site = %site.name,
                            buzon = %mailbox.name,
                            hilos = r.threads,
                            mensajes = r.messages,
                            fotos = r.photos,
                            "retención de hilos"
                        ),
                        Err(error) => tracing::warn!(
                            site = %site.name,
                            buzon = %mailbox.name,
                            %error,
                            "falló la retención de hilos"
                        ),
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn el_corte_es_ahora_menos_el_plazo() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let day = Duration::from_secs(24 * 60 * 60);
        assert_eq!(cutoff(now, day * 10), (1_800_000_000 - 864_000) as f64);
        let precise = UNIX_EPOCH + Duration::from_millis(1_800_000_000_500);
        assert_eq!(cutoff(precise, Duration::ZERO), 1_800_000_000.5);
        // Un plazo más largo que la historia no se va antes de 1970.
        assert_eq!(cutoff(now, day * 10_000_000), 0.0);
    }
}
