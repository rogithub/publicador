//! Mensajes, fotos y uso de los buzones en Postgres. Como en `files.rs`, toda
//! escritura de un buzón empieza bloqueando su fila de `mailbox_usage`.

use std::collections::HashSet;

use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::{
    files::{to_i64, to_u64},
    mailbox::{config::Mailbox, Thread},
};

/// Por qué no cabe un mensaje más (507).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.message())]
pub enum Full {
    Bytes,
    Messages,
    Thread,
}

impl Full {
    pub fn message(self) -> &'static str {
        match self {
            Full::Bytes => "el buzón está lleno",
            Full::Messages => "el buzón llegó a su máximo de mensajes",
            Full::Thread => "este hilo llegó a su máximo de mensajes",
        }
    }
}

/// Lo que ya ocupa un buzón, y cuántos mensajes tiene el hilo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    pub used_bytes: u64,
    pub message_count: u64,
    pub thread_count: u64,
}

impl Room {
    /// Si cabe un mensaje más de `new_bytes` bytes.
    pub fn check(&self, mailbox: &Mailbox, new_bytes: u64) -> Result<(), Full> {
        if self.thread_count >= mailbox.messages_per_thread {
            Err(Full::Thread)
        } else if self.message_count >= mailbox.max_messages {
            Err(Full::Messages)
        } else if self.used_bytes.saturating_add(new_bytes) > mailbox.quota_bytes {
            Err(Full::Bytes)
        } else {
            Ok(())
        }
    }

    /// Bytes que quedan en el buzón.
    pub fn bytes_left(&self, mailbox: &Mailbox) -> u64 {
        mailbox.quota_bytes.saturating_sub(self.used_bytes)
    }
}

/// Para rechazar de inmediato un envío que no va a caber; la cuenta exacta
/// se hace en [`commit`].
pub async fn room(pool: &PgPool, site: &str, mailbox: &str, thread: &Thread) -> sqlx::Result<Room> {
    let (used, count, in_thread): (i64, i64, i64) = sqlx::query_as(
        "SELECT used_bytes, message_count,
                (SELECT count(*) FROM messages
                 WHERE site = $1 AND mailbox = $2 AND thread = $3)
         FROM mailbox_usage WHERE site = $1 AND mailbox = $2",
    )
    .bind(site)
    .bind(mailbox)
    .bind(thread.as_str())
    .fetch_one(pool)
    .await?;
    Ok(Room {
        used_bytes: to_u64(used),
        message_count: to_u64(count),
        thread_count: to_u64(in_thread),
    })
}

/// Una foto ya guardada en el almacenamiento.
#[derive(Debug, Clone)]
pub struct NewPhoto {
    pub id: Uuid,
    pub object_key: String,
    pub content_type: &'static str,
    pub size: u64,
}

pub struct NewMessage<'a> {
    pub thread: &'a Thread,
    pub name: Option<&'a str>,
    pub text: &'a str,
    pub data: Option<&'a Value>,
    /// Bytes del mensaje sin sus fotos: texto y nombre como se guardan, datos
    /// como llegaron.
    pub size: u64,
    pub photos: &'a [NewPhoto],
}

impl NewMessage<'_> {
    /// Lo que suma al uso del buzón.
    pub fn total_bytes(&self) -> u64 {
        self.photos
            .iter()
            .fold(self.size, |acc, p| acc.saturating_add(p.size))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    #[error(transparent)]
    Full(#[from] Full),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Registra el mensaje con sus fotos, con los topes revisados en la misma
/// transacción. El id se asigna **con la fila de uso bloqueada**: así, dentro
/// de un buzón, un id mayor siempre se hace visible después, y quien lee con
/// `despues=<último id>` no se salta ningún mensaje.
pub async fn commit(
    pool: &PgPool,
    site: &str,
    mailbox: &Mailbox,
    msg: &NewMessage<'_>,
) -> Result<Uuid, CommitError> {
    let mut tx = pool.begin().await?;
    let (used, count): (i64, i64) = sqlx::query_as(
        "SELECT used_bytes, message_count FROM mailbox_usage
         WHERE site = $1 AND mailbox = $2 FOR UPDATE",
    )
    .bind(site)
    .bind(&mailbox.name)
    .fetch_one(&mut *tx)
    .await?;
    let in_thread: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE site = $1 AND mailbox = $2 AND thread = $3",
    )
    .bind(site)
    .bind(&mailbox.name)
    .bind(msg.thread.as_str())
    .fetch_one(&mut *tx)
    .await?;
    let room = Room {
        used_bytes: to_u64(used),
        message_count: to_u64(count),
        thread_count: to_u64(in_thread),
    };
    let total = msg.total_bytes();
    room.check(mailbox, total)?;

    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO messages (id, site, mailbox, thread, name, text, data, size_bytes)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(site)
    .bind(&mailbox.name)
    .bind(msg.thread.as_str())
    .bind(msg.name)
    .bind(msg.text)
    .bind(msg.data)
    .bind(to_i64(msg.size))
    .execute(&mut *tx)
    .await?;
    for (position, photo) in msg.photos.iter().enumerate() {
        sqlx::query(
            "INSERT INTO photos (id, message_id, position, object_key, content_type, size_bytes)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(photo.id)
        .bind(id)
        .bind(i16::try_from(position).unwrap_or(i16::MAX))
        .bind(&photo.object_key)
        .bind(photo.content_type)
        .bind(to_i64(photo.size))
        .execute(&mut *tx)
        .await?;
    }
    add_usage(&mut tx, site, &mailbox.name, to_i64(total), 1).await?;
    tx.commit().await?;
    Ok(id)
}

/// Un mensaje del listado.
#[derive(Debug, sqlx::FromRow)]
pub struct MessageRow {
    pub id: Uuid,
    pub thread: String,
    /// UTC, `2026-12-07T15:04:05Z`.
    pub created_at: String,
    pub name: Option<String>,
    pub text: String,
    pub data: Option<Value>,
    pub read: bool,
}

#[derive(Debug, sqlx::FromRow)]
pub struct PhotoRow {
    pub id: Uuid,
    pub message_id: Uuid,
    pub content_type: String,
    pub size_bytes: i64,
}

pub struct ListFilter<'a> {
    pub thread: Option<&'a Thread>,
    pub unread_only: bool,
    pub after: Option<Uuid>,
    pub limit: u32,
}

/// Una página de mensajes, del más viejo al más nuevo, con sus fotos.
pub async fn list(
    pool: &PgPool,
    site: &str,
    mailbox: &str,
    filter: &ListFilter<'_>,
) -> sqlx::Result<(Vec<MessageRow>, Vec<PhotoRow>)> {
    let messages: Vec<MessageRow> = sqlx::query_as(
        "SELECT id, thread, name, text, data, read,
                to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS created_at
         FROM messages
         WHERE site = $1 AND mailbox = $2
           AND ($3::text IS NULL OR thread = $3)
           AND (NOT $4 OR NOT read)
           AND ($5::uuid IS NULL OR id > $5)
         ORDER BY id
         LIMIT $6",
    )
    .bind(site)
    .bind(mailbox)
    .bind(filter.thread.map(Thread::as_str))
    .bind(filter.unread_only)
    .bind(filter.after)
    .bind(i64::from(filter.limit))
    .fetch_all(pool)
    .await?;
    if messages.is_empty() {
        return Ok((messages, Vec::new()));
    }
    let ids: Vec<Uuid> = messages.iter().map(|m| m.id).collect();
    let photos = sqlx::query_as(
        "SELECT id, message_id, content_type, size_bytes FROM photos
         WHERE message_id = ANY($1) ORDER BY message_id, position",
    )
    .bind(&ids)
    .fetch_all(pool)
    .await?;
    Ok((messages, photos))
}

/// Lo necesario para servir una foto.
#[derive(Debug, sqlx::FromRow)]
pub struct PhotoMeta {
    pub object_key: String,
    pub content_type: String,
    pub size_bytes: i64,
}

/// Una foto, solo si es de un mensaje de **este** buzón de **este** sitio.
pub async fn find_photo(
    pool: &PgPool,
    site: &str,
    mailbox: &str,
    id: Uuid,
) -> sqlx::Result<Option<PhotoMeta>> {
    sqlx::query_as(
        "SELECT p.object_key, p.content_type, p.size_bytes
         FROM photos p JOIN messages m ON m.id = p.message_id
         WHERE p.id = $1 AND m.site = $2 AND m.mailbox = $3",
    )
    .bind(id)
    .bind(site)
    .bind(mailbox)
    .fetch_optional(pool)
    .await
}

/// Marca como leídos los mensajes de `ids` que son de este buzón y no lo
/// estaban. Devuelve cuántos cambiaron.
pub async fn mark_read(
    pool: &PgPool,
    site: &str,
    mailbox: &str,
    ids: &[Uuid],
) -> sqlx::Result<u64> {
    let done = sqlx::query(
        "UPDATE messages SET read = true
         WHERE id = ANY($1) AND site = $2 AND mailbox = $3 AND NOT read",
    )
    .bind(ids)
    .bind(site)
    .bind(mailbox)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

/// Qué borrar: un mensaje, un hilo completo, o un hilo completo solo si no
/// tiene mensajes desde `cutoff` (segundos Unix; la retención).
pub enum Target<'a> {
    Message(Uuid),
    Thread(&'a Thread),
    StaleThread { thread: &'a Thread, cutoff: f64 },
}

/// Borra mensajes (y sus fotos, por la cascada) y descuenta su uso. Devuelve
/// cuántos mensajes se borraron y las claves de sus fotos.
pub async fn delete(
    pool: &PgPool,
    site: &str,
    mailbox: &str,
    target: Target<'_>,
) -> sqlx::Result<(u64, Vec<String>)> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM mailbox_usage WHERE site = $1 AND mailbox = $2 FOR UPDATE")
        .bind(site)
        .bind(mailbox)
        .execute(&mut *tx)
        .await?;
    let (id, thread, cutoff) = match target {
        Target::Message(id) => (Some(id), None, None),
        Target::Thread(t) => (None, Some(t.as_str()), None),
        Target::StaleThread { thread, cutoff } => (None, Some(thread.as_str()), Some(cutoff)),
    };
    // Con la fila de uso bloqueada no entra ningún mensaje: si el hilo
    // recibió uno después de que se eligió para la retención, se queda entero.
    let gone: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT id, size_bytes FROM messages
         WHERE site = $1 AND mailbox = $2
           AND ($3::uuid IS NULL OR id = $3)
           AND ($4::text IS NULL OR thread = $4)
           AND ($5::float8 IS NULL OR NOT EXISTS (
                SELECT 1 FROM messages n
                WHERE n.site = $1 AND n.mailbox = $2 AND n.thread = $4
                  AND n.created_at >= to_timestamp($5)))",
    )
    .bind(site)
    .bind(mailbox)
    .bind(id)
    .bind(thread)
    .bind(cutoff)
    .fetch_all(&mut *tx)
    .await?;
    if gone.is_empty() {
        return Ok((0, Vec::new()));
    }
    let ids: Vec<Uuid> = gone.iter().map(|(id, _)| *id).collect();
    let photos: Vec<(String, i64)> =
        sqlx::query_as("SELECT object_key, size_bytes FROM photos WHERE message_id = ANY($1)")
            .bind(&ids)
            .fetch_all(&mut *tx)
            .await?;
    sqlx::query("DELETE FROM messages WHERE id = ANY($1)")
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    let bytes: i64 =
        gone.iter().map(|(_, s)| s).sum::<i64>() + photos.iter().map(|(_, s)| s).sum::<i64>();
    let count = i64::try_from(ids.len()).unwrap_or(i64::MAX);
    add_usage(&mut tx, site, mailbox, -bytes, -count).await?;
    tx.commit().await?;
    Ok((
        u64::try_from(ids.len()).unwrap_or(u64::MAX),
        photos.into_iter().map(|(key, _)| key).collect(),
    ))
}

/// Hilos cuyo último mensaje es anterior a `cutoff` (segundos Unix). Sin
/// bloquear: el borrado vuelve a revisarlo con la fila de uso bloqueada
/// ([`Target::StaleThread`]).
pub async fn stale_threads(
    pool: &PgPool,
    site: &str,
    mailbox: &str,
    cutoff: f64,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT thread FROM messages
         WHERE site = $1 AND mailbox = $2
         GROUP BY thread
         HAVING max(created_at) < to_timestamp($3)
         ORDER BY thread",
    )
    .bind(site)
    .bind(mailbox)
    .bind(cutoff)
    .fetch_all(pool)
    .await
}

async fn add_usage(
    tx: &mut Transaction<'_, Postgres>,
    site: &str,
    mailbox: &str,
    bytes: i64,
    messages: i64,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE mailbox_usage
         SET used_bytes = used_bytes + $3, message_count = message_count + $4
         WHERE site = $1 AND mailbox = $2",
    )
    .bind(site)
    .bind(mailbox)
    .bind(bytes)
    .bind(messages)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Crea la fila de uso de cada buzón configurado que todavía no la tiene.
pub async fn ensure_mailboxes(pool: &PgPool, pairs: &[(String, String)]) -> sqlx::Result<()> {
    let (sites, mailboxes): (Vec<&str>, Vec<&str>) =
        pairs.iter().map(|(s, m)| (s.as_str(), m.as_str())).unzip();
    sqlx::query(
        "INSERT INTO mailbox_usage (site, mailbox)
         SELECT * FROM unnest($1::text[], $2::text[])
         ON CONFLICT (site, mailbox) DO NOTHING",
    )
    .bind(&sites)
    .bind(&mailboxes)
    .execute(pool)
    .await?;
    Ok(())
}

/// Un buzón con mensajes que ya no está en la config.
#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct StaleMailbox {
    pub site: String,
    pub mailbox: String,
    pub message_count: i64,
}

/// Buzones con mensajes que salieron de la config. No se borran (pudo ser un
/// error al editarla); solo se avisan al arrancar.
pub async fn stale_mailboxes(
    pool: &PgPool,
    pairs: &[(String, String)],
) -> sqlx::Result<Vec<StaleMailbox>> {
    let keys: Vec<String> = pairs.iter().map(|(s, m)| format!("{s}/{m}")).collect();
    sqlx::query_as(
        "SELECT site, mailbox, message_count FROM mailbox_usage
         WHERE NOT (site || '/' || mailbox = ANY($1)) AND message_count > 0
         ORDER BY site, mailbox",
    )
    .bind(&keys)
    .fetch_all(pool)
    .await
}

/// Las claves de todas las fotos de un sitio (para la limpieza).
pub async fn photo_keys(pool: &PgPool, site: &str) -> sqlx::Result<HashSet<String>> {
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT p.object_key FROM photos p JOIN messages m ON m.id = p.message_id
         WHERE m.site = $1",
    )
    .bind(site)
    .fetch_all(pool)
    .await?;
    Ok(keys.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mailbox() -> Mailbox {
        Mailbox {
            name: "cocinas".into(),
            quota_bytes: 100,
            max_messages: 10,
            messages_per_thread: 3,
            turnstile_secret: None,
            read_token: None,
            ntfy_topic: None,
            retention: std::time::Duration::from_secs(1),
        }
    }

    #[test]
    fn topes_del_buzon() {
        let mb = mailbox();
        let room = |used_bytes, message_count, thread_count| Room {
            used_bytes,
            message_count,
            thread_count,
        };
        assert_eq!(room(0, 0, 0).check(&mb, 100), Ok(()));
        assert_eq!(room(99, 9, 2).check(&mb, 1), Ok(()));
        assert_eq!(room(99, 9, 2).check(&mb, 2), Err(Full::Bytes));
        assert_eq!(room(0, 10, 0).check(&mb, 1), Err(Full::Messages));
        assert_eq!(room(0, 9, 3).check(&mb, 1), Err(Full::Thread));
        assert_eq!(room(40, 0, 0).bytes_left(&mb), 60);
        assert_eq!(room(400, 0, 0).bytes_left(&mb), 0);
    }
}
