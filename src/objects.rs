//! Borrado de objetos que ya no tienen fila (archivos reemplazados o borrados,
//! fotos de mensajes borrados).

use std::{sync::Arc, time::Duration};

use futures_util::{stream, StreamExt};

use crate::store::{ObjectKey, Store};

/// Objetos borrados a la vez.
const DELETE_CONCURRENCY: usize = 8;

/// Borra objetos que ya no tienen fila. Espera `grace` en una tarea aparte para
/// no cortar a quien los está descargando; si el proceso se apaga antes, los
/// recoge la limpieza. Con `grace` 0 borra en el acto.
pub async fn delete_later(store: &Arc<dyn Store>, keys: Vec<String>, grace: Duration) {
    if keys.is_empty() {
        return;
    }
    let store = Arc::clone(store);
    let job = async move {
        tokio::time::sleep(grace).await;
        stream::iter(keys)
            .for_each_concurrent(DELETE_CONCURRENCY, |key| {
                let store = Arc::clone(&store);
                async move {
                    let result = match ObjectKey::new(key.as_str()) {
                        Ok(k) => store.delete(&k).await.map_err(|e| e.to_string()),
                        Err(e) => Err(e.to_string()),
                    };
                    if let Err(error) = result {
                        tracing::warn!(%key, %error, "no se pudo borrar el objeto viejo; lo recogerá la limpieza");
                    }
                }
            })
            .await;
    };
    if grace.is_zero() {
        job.await;
    } else {
        tokio::spawn(job);
    }
}
