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
///
/// Solo borra claves dentro de `prefix` (`<sitio>/` o
/// `_buzon/<sitio>/<buzon>/`, con la `/` final). Las claves vienen de la BD;
/// si una fila mala apuntara fuera, no se borra nada ajeno: se avisa en el
/// log, igual que al leer.
pub async fn delete_later(
    store: &Arc<dyn Store>,
    prefix: &str,
    keys: Vec<String>,
    grace: Duration,
) {
    let (keys, outside): (Vec<String>, Vec<String>) =
        keys.into_iter().partition(|k| in_prefix(k, prefix));
    for key in outside {
        tracing::error!(%key, %prefix, "clave fuera de su prefijo en la BD; no se borra");
    }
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

/// `key` está debajo de `prefix` (que termina en `/`) y no es el prefijo
/// solo.
fn in_prefix(key: &str, prefix: &str) -> bool {
    prefix.ends_with('/') && key.len() > prefix.len() && key.starts_with(prefix)
}

#[cfg(test)]
mod tests {
    use crate::store::MemoryStore;

    use super::*;

    #[test]
    fn revisa_el_prefijo() {
        assert!(in_prefix("visor/a.html@v1", "visor/"));
        assert!(in_prefix(
            "_buzon/visor/cocinas/k3x9/id",
            "_buzon/visor/cocinas/"
        ));
        for (key, prefix) in [
            ("visor/a.html@v1", "visor"),
            ("visor-2/a.html@v1", "visor/"),
            ("landing/a.html@v1", "visor/"),
            ("visor/", "visor/"),
            ("_buzon/visor/otro/k3x9/id", "_buzon/visor/cocinas/"),
        ] {
            assert!(!in_prefix(key, prefix), "{key} en {prefix}");
        }
    }

    #[tokio::test]
    async fn no_borra_fuera_del_prefijo() {
        let mem = Arc::new(MemoryStore::new());
        for key in ["visor/a@v1", "landing/a@v1"] {
            let k = ObjectKey::new(key).unwrap();
            let body = futures_util::stream::once(async { Ok(bytes::Bytes::from_static(b"x")) });
            mem.put(&k, body.boxed()).await.unwrap();
        }
        let store: Arc<dyn Store> = mem.clone();
        let keys = vec!["visor/a@v1".to_string(), "landing/a@v1".to_string()];
        delete_later(&store, "visor/", keys, Duration::ZERO).await;
        let left: Vec<String> = mem.keys().into_iter().map(|k| k.to_string()).collect();
        assert_eq!(left, vec!["landing/a@v1".to_string()]);
    }
}
