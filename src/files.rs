//! Archivos publicados (tabla `files`). Postgres decide qué existe: un objeto
//! del bucket sin fila aquí no se sirve.

use sqlx::PgPool;

use crate::path::SafePath;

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
