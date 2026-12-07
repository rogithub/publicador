//! Almacenamiento de objetos. Los handlers y la lógica dependen de este trait,
//! no de MinIO: en producción va [`S3Store`] y en las pruebas [`MemoryStore`].
//!
//! Solo guarda bytes. El tamaño, el tipo y el ETag de cada archivo viven en
//! Postgres, que es lo que decide qué se sirve.

mod memory;
mod s3;

use std::{fmt, ops::Range};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream::BoxStream;

pub use memory::MemoryStore;
pub use s3::S3Store;

/// Cuerpo de una subida. Si quien lo produce falla (cliente que se corta,
/// archivo muy grande, timeout), el error viaja en el stream y `put` lo
/// devuelve como [`StoreError::Body`] sin dejar el objeto.
pub type BodyStream = BoxStream<'static, Result<Bytes, BodyError>>;

/// Contenido de un objeto leído.
pub type ObjectStream = BoxStream<'static, Result<Bytes, StoreError>>;

#[async_trait]
pub trait Store: Send + Sync {
    /// Guarda el objeto completo o nada: mientras no termina, la clave no
    /// existe para nadie.
    async fn put(&self, key: &ObjectKey, body: BodyStream) -> Result<(), StoreError>;

    /// Lee el objeto, o solo `range` (en bytes, sin incluir el final).
    async fn get(
        &self,
        key: &ObjectKey,
        range: Option<Range<u64>>,
    ) -> Result<ObjectStream, StoreError>;

    /// Borra el objeto. Borrar uno que no existe no es error.
    async fn delete(&self, key: &ObjectKey) -> Result<(), StoreError>;

    /// Claves debajo de `dir/`, a cualquier profundidad. Solo para la limpieza
    /// de huérfanos.
    fn list(&self, dir: &ObjectKey) -> BoxStream<'static, Result<ObjectKey, StoreError>>;

    /// Responde si el almacenamiento está disponible (para `/readyz`).
    async fn ping(&self) -> Result<(), StoreError>;
}

/// Una clave del bucket ya validada: segmentos separados por `/`, sin
/// segmentos vacíos, sin `.` ni `..`, y solo ASCII visible. Así ninguna
/// implementación tiene que volver a revisar ni codificar nada.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectKey(String);

impl ObjectKey {
    pub fn new(key: impl Into<String>) -> Result<Self, InvalidKey> {
        let key = key.into();
        let valid = !key.is_empty()
            && key.split('/').all(|seg| {
                !seg.is_empty()
                    && seg != "."
                    && seg != ".."
                    && seg.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
            });
        if valid {
            Ok(Self(key))
        } else {
            Err(InvalidKey(key))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectKey({})", self.0)
    }
}

impl fmt::Display for ObjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("clave de objeto inválida: {0:?}")]
pub struct InvalidKey(String);

/// Por qué se cortó el cuerpo de una subida. Quien arma el stream pone aquí su
/// propio error y lo recupera con `downcast_ref` para decidir la respuesta.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub struct BodyError(pub Box<dyn std::error::Error + Send + Sync>);

impl BodyError {
    pub fn new(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(Box::new(err))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("el objeto no existe")]
    NotFound,
    #[error("se cortó el cuerpo de la subida: {0}")]
    Body(#[source] BodyError),
    #[error("falla del almacenamiento: {0}")]
    Backend(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valida_claves() {
        for ok in [
            "visor/cocinas/a1/modelo.bin@0193",
            "a",
            "_buzon/visor/x/1.jpg",
        ] {
            assert!(ObjectKey::new(ok).is_ok(), "{ok}");
        }
        for malo in [
            "", "/a", "a/", "a//b", "a/../b", "./a", "a/b c", "a\\b", "a/\u{7}", "a/ñ",
        ] {
            assert!(ObjectKey::new(malo).is_err(), "{malo:?}");
        }
    }
}
