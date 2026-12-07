use std::{
    collections::BTreeMap,
    ops::Range,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard, PoisonError,
    },
};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{stream, stream::BoxStream, StreamExt};

use super::{BodyStream, ObjectKey, ObjectStream, Store, StoreError};

/// Almacenamiento en memoria para las pruebas, con fallas a pedido: caerse
/// completo o cortar una subida después de cierto número de bytes.
#[derive(Default)]
pub struct MemoryStore {
    objects: Mutex<BTreeMap<ObjectKey, Bytes>>,
    down: AtomicBool,
    fail_put_after: Mutex<Option<usize>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Simula que MinIO no responde: toda operación falla.
    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    /// Las subidas fallan al pasar de `bytes` (simula que MinIO se cae a la
    /// mitad). `None` lo quita.
    pub fn fail_put_after(&self, bytes: Option<usize>) {
        *lock(&self.fail_put_after) = bytes;
    }

    /// Las claves guardadas, para revisar en las pruebas que no queda basura.
    pub fn keys(&self) -> Vec<ObjectKey> {
        lock(&self.objects).keys().cloned().collect()
    }

    fn check_up(&self) -> Result<(), StoreError> {
        if self.down.load(Ordering::SeqCst) {
            Err(StoreError::Backend("almacenamiento caído (prueba)".into()))
        } else {
            Ok(())
        }
    }
}

/// Un `Mutex` envenenado solo significa que otra prueba entró en pánico con
/// él tomado; los datos siguen sirviendo.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[async_trait]
impl Store for MemoryStore {
    async fn put(&self, key: &ObjectKey, mut body: BodyStream) -> Result<(), StoreError> {
        self.check_up()?;
        let fail_after = *lock(&self.fail_put_after);
        // Se junta aparte y se guarda al final: nunca queda un objeto a medias.
        let mut data = Vec::new();
        while let Some(chunk) = body.next().await {
            data.extend_from_slice(&chunk.map_err(StoreError::Body)?);
            if fail_after.is_some_and(|n| data.len() > n) {
                return Err(StoreError::Backend("subida cortada (prueba)".into()));
            }
        }
        lock(&self.objects).insert(key.clone(), Bytes::from(data));
        Ok(())
    }

    async fn get(
        &self,
        key: &ObjectKey,
        range: Option<Range<u64>>,
    ) -> Result<ObjectStream, StoreError> {
        self.check_up()?;
        let data = lock(&self.objects)
            .get(key)
            .cloned()
            .ok_or(StoreError::NotFound)?;
        let data = match range {
            None => data,
            Some(r) => {
                let len = data.len();
                let start = usize::try_from(r.start).unwrap_or(usize::MAX).min(len);
                let end = usize::try_from(r.end).unwrap_or(usize::MAX).min(len);
                if start >= end {
                    return Err(StoreError::Backend(format!(
                        "rango fuera del objeto: {r:?} de {len}"
                    )));
                }
                data.slice(start..end)
            }
        };
        Ok(stream::once(async move { Ok(data) }).boxed())
    }

    async fn delete(&self, key: &ObjectKey) -> Result<(), StoreError> {
        self.check_up()?;
        lock(&self.objects).remove(key);
        Ok(())
    }

    fn list(&self, dir: &ObjectKey) -> BoxStream<'static, Result<ObjectKey, StoreError>> {
        if let Err(e) = self.check_up() {
            return stream::once(async move { Err(e) }).boxed();
        }
        let prefix = format!("{dir}/");
        let keys: Vec<_> = lock(&self.objects)
            .keys()
            .filter(|k| k.as_str().starts_with(&prefix))
            .cloned()
            .map(Ok)
            .collect();
        stream::iter(keys).boxed()
    }

    async fn ping(&self) -> Result<(), StoreError> {
        self.check_up()
    }
}
