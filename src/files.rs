//! Archivos publicados (tabla `files`). Postgres decide qué existe: un objeto
//! del bucket sin fila aquí no se sirve.

use sqlx::{PgPool, Postgres, Transaction};

use crate::{
    path::{SafePath, SafePrefix},
    quota::{self, QuotaExceeded},
};

/// Lo que se sabe de un archivo sin abrir el objeto: alcanza para responder
/// 404, 304, `HEAD` y todos los encabezados.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct FileMeta {
    pub path: String,
    pub object_key: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub content_type: String,
}

/// Los archivos del sitio que existen entre `paths`, en una sola consulta (al
/// servir se pregunta por `x` y `x/index.html` a la vez).
pub async fn find(pool: &PgPool, site: &str, paths: &[&SafePath]) -> sqlx::Result<Vec<FileMeta>> {
    let paths: Vec<&str> = paths.iter().map(|p| p.as_str()).collect();
    sqlx::query_as(
        "SELECT path, object_key, size_bytes, sha256, content_type FROM files
         WHERE site = $1 AND path = ANY($2)",
    )
    .bind(site)
    .bind(&paths)
    .fetch_all(pool)
    .await
}

/// Lo que ocupa el sitio y lo que ocupa hoy `path` (0 si no existe). Solo para
/// rechazar de inmediato una subida que no cabe; la cuenta exacta se hace en
/// [`commit_upload`].
pub async fn usage_and_old(pool: &PgPool, site: &str, path: &SafePath) -> sqlx::Result<(u64, u64)> {
    let (used, old): (i64, i64) = sqlx::query_as(
        "SELECT used_bytes,
                COALESCE((SELECT size_bytes FROM files WHERE site = $1 AND path = $2), 0)
         FROM site_usage WHERE site = $1",
    )
    .bind(site)
    .bind(path.as_str())
    .fetch_one(pool)
    .await?;
    Ok((to_u64(used), to_u64(old)))
}

/// Un archivo ya guardado en el almacenamiento, listo para registrarse.
pub struct NewFile<'a> {
    pub path: &'a SafePath,
    pub object_key: &'a str,
    pub size: u64,
    pub sha256: &'a str,
    pub content_type: &'a str,
}

#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    #[error(transparent)]
    Quota(#[from] QuotaExceeded),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Registra el archivo con la cuota revisada en la misma transacción. Bloquea
/// la fila de uso del sitio, así que las subidas de un sitio se cuentan una
/// tras otra aunque lleguen juntas. Devuelve la clave del objeto que se
/// reemplazó, para borrarlo después del commit.
pub async fn commit_upload(
    pool: &PgPool,
    site: &str,
    limit: u64,
    new: &NewFile<'_>,
) -> Result<Option<String>, CommitError> {
    let mut tx = pool.begin().await?;
    let used = lock_usage(&mut tx, site).await?;
    let old: Option<(String, i64)> =
        sqlx::query_as("SELECT object_key, size_bytes FROM files WHERE site = $1 AND path = $2")
            .bind(site)
            .bind(new.path.as_str())
            .fetch_optional(&mut *tx)
            .await?;
    let old_size = old.as_ref().map_or(0, |(_, size)| to_u64(*size));
    quota::check(used, old_size, new.size, limit)?;

    sqlx::query(
        "INSERT INTO files (site, path, object_key, size_bytes, sha256, content_type)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (site, path) DO UPDATE SET
           object_key = EXCLUDED.object_key, size_bytes = EXCLUDED.size_bytes,
           sha256 = EXCLUDED.sha256, content_type = EXCLUDED.content_type,
           updated_at = now()",
    )
    .bind(site)
    .bind(new.path.as_str())
    .bind(new.object_key)
    .bind(to_i64(new.size))
    .bind(new.sha256)
    .bind(new.content_type)
    .execute(&mut *tx)
    .await?;
    let added_files = i64::from(old.is_none());
    add_usage(
        &mut tx,
        site,
        to_i64(new.size) - to_i64(old_size),
        added_files,
    )
    .await?;
    tx.commit().await?;
    Ok(old.map(|(key, _)| key))
}

/// Borra un archivo y descuenta su uso. Devuelve la clave de su objeto, o
/// `None` si no existía.
pub async fn delete_file(
    pool: &PgPool,
    site: &str,
    path: &SafePath,
) -> sqlx::Result<Option<String>> {
    let mut tx = pool.begin().await?;
    lock_usage(&mut tx, site).await?;
    let deleted: Option<(String, i64)> = sqlx::query_as(
        "DELETE FROM files WHERE site = $1 AND path = $2 RETURNING object_key, size_bytes",
    )
    .bind(site)
    .bind(path.as_str())
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((_, size)) = &deleted {
        add_usage(&mut tx, site, -size, -1).await?;
    }
    tx.commit().await?;
    Ok(deleted.map(|(key, _)| key))
}

/// Borra todo lo que hay debajo de una carpeta (no la raíz) y descuenta su
/// uso. Devuelve las claves de los objetos.
pub async fn delete_prefix(
    pool: &PgPool,
    site: &str,
    prefix: &SafePrefix,
) -> sqlx::Result<Vec<String>> {
    let Some(end) = prefix.range_end() else {
        return Ok(Vec::new());
    };
    let mut tx = pool.begin().await?;
    lock_usage(&mut tx, site).await?;
    let deleted: Vec<(String, i64)> = sqlx::query_as(
        "DELETE FROM files WHERE site = $1 AND path >= $2 AND path < $3
         RETURNING object_key, size_bytes",
    )
    .bind(site)
    .bind(prefix.as_string())
    .bind(end)
    .fetch_all(&mut *tx)
    .await?;
    if !deleted.is_empty() {
        let bytes: i64 = deleted.iter().map(|(_, size)| size).sum();
        let count = i64::try_from(deleted.len()).unwrap_or(i64::MAX);
        add_usage(&mut tx, site, -bytes, -count).await?;
    }
    tx.commit().await?;
    Ok(deleted.into_iter().map(|(key, _)| key).collect())
}

/// Un archivo en el listado de la API.
#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Entry {
    pub path: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub content_type: String,
    /// UTC, `2026-12-07T15:04:05Z`.
    pub updated_at: String,
}

/// Una página del listado, en orden de ruta, y la ruta desde la cual seguir
/// si hay más.
pub async fn list(
    pool: &PgPool,
    site: &str,
    prefix: &SafePrefix,
    after: Option<&SafePath>,
    limit: u32,
) -> sqlx::Result<(Vec<Entry>, Option<String>)> {
    let mut rows: Vec<Entry> = sqlx::query_as(
        "SELECT path, size_bytes, sha256, content_type,
                to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS updated_at
         FROM files
         WHERE site = $1 AND path >= $2
           AND ($3::text IS NULL OR path < $3)
           AND ($4::text IS NULL OR path > $4)
         ORDER BY path
         LIMIT $5",
    )
    .bind(site)
    .bind(prefix.as_string())
    .bind(prefix.range_end())
    .bind(after.map(SafePath::as_str))
    .bind(i64::from(limit) + 1)
    .fetch_all(pool)
    .await?;
    let next = if rows.len() > limit as usize {
        rows.truncate(limit as usize);
        rows.last().map(|e| e.path.clone())
    } else {
        None
    };
    Ok((rows, next))
}

/// Bytes usados y cantidad de archivos del sitio.
pub async fn usage(pool: &PgPool, site: &str) -> sqlx::Result<(u64, u64)> {
    let (bytes, count): (i64, i64) =
        sqlx::query_as("SELECT used_bytes, file_count FROM site_usage WHERE site = $1")
            .bind(site)
            .fetch_one(pool)
            .await?;
    Ok((to_u64(bytes), to_u64(count)))
}

/// Toda escritura de un sitio empieza bloqueando su fila de uso: así las
/// transacciones del mismo sitio van en fila y no hay deadlocks entre una
/// subida y un borrado.
async fn lock_usage(tx: &mut Transaction<'_, Postgres>, site: &str) -> sqlx::Result<u64> {
    let used: i64 =
        sqlx::query_scalar("SELECT used_bytes FROM site_usage WHERE site = $1 FOR UPDATE")
            .bind(site)
            .fetch_one(&mut **tx)
            .await?;
    Ok(to_u64(used))
}

async fn add_usage(
    tx: &mut Transaction<'_, Postgres>,
    site: &str,
    bytes: i64,
    files: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE site_usage SET used_bytes = used_bytes + $2, file_count = file_count + $3
         WHERE site = $1",
    )
    .bind(site)
    .bind(bytes)
    .bind(files)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Los tamaños en la BD nunca son negativos (hay un `CHECK`).
pub(crate) fn to_u64(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// Los tamaños vienen acotados por `MAX_FILE_MB`; nunca llegan a `i64::MAX`.
pub(crate) fn to_i64(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}
