//! Uso de espacio por sitio (`site_usage`).

use sqlx::PgPool;

/// Un sitio que tiene archivos en la BD pero ya no está en `SITES`.
#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct StaleSite {
    pub site: String,
    pub used_bytes: i64,
    pub file_count: i64,
}

/// Crea la fila de uso de cada sitio configurado que todavía no la tiene.
pub async fn ensure_sites(pool: &PgPool, names: &[String]) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO site_usage (site) SELECT unnest($1::text[])
         ON CONFLICT (site) DO NOTHING",
    )
    .bind(names)
    .execute(pool)
    .await?;
    Ok(())
}

/// Sitios con datos que ya no están en la config. No se borran solos (pudo ser
/// un error al editar `SITES`); solo se avisan al arrancar.
pub async fn stale_sites(pool: &PgPool, names: &[String]) -> sqlx::Result<Vec<StaleSite>> {
    sqlx::query_as(
        "SELECT site, used_bytes, file_count FROM site_usage
         WHERE NOT (site = ANY($1)) AND (file_count > 0 OR used_bytes > 0)
         ORDER BY site",
    )
    .bind(names)
    .fetch_all(pool)
    .await
}
