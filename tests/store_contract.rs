//! Contrato del trait `Store`: las mismas pruebas corren contra
//! `MemoryStore` (siempre) y contra `S3Store` si hay un MinIO de pruebas
//! (`TEST_S3_ENDPOINT`, ver README). Cualquier implementación debe pasarlas.

#![allow(clippy::unwrap_used)] // helpers de prueba: un fallo aquí es un fallo de la prueba

use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::{stream, StreamExt, TryStreamExt};
use publicador::{
    config::MinioConfig,
    secret::Secret,
    store::{BodyError, BodyStream, MemoryStore, ObjectKey, S3Store, Store, StoreError},
};

/// Más de una parte del multipart de S3 (5 MiB), para probar ese camino.
const BIG: usize = 11 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;

fn key(base: &str, rest: &str) -> ObjectKey {
    ObjectKey::new(format!("{base}/{rest}")).unwrap()
}

fn body(data: &[u8]) -> BodyStream {
    let chunks: Vec<Result<Bytes, BodyError>> = data
        .chunks(CHUNK)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    stream::iter(chunks).boxed()
}

/// `ok_bytes` bytes buenos y luego un error, como un cliente que se corta.
fn broken_body(ok_bytes: usize) -> BodyStream {
    let good = body(&vec![7u8; ok_bytes]);
    let bad =
        stream::once(async { Err(BodyError::new(std::io::Error::other("el cliente se cortó"))) });
    good.chain(bad).boxed()
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

async fn read(store: &dyn Store, k: &ObjectKey, range: Option<std::ops::Range<u64>>) -> Vec<u8> {
    let chunks: Vec<Bytes> = store
        .get(k, range)
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    chunks.concat()
}

async fn missing(store: &dyn Store, k: &ObjectKey) -> bool {
    matches!(store.get(k, None).await, Err(StoreError::NotFound))
}

/// Todo el contrato, debajo de `base/` para no chocar con otras corridas.
async fn contract(store: &dyn Store, base: &str) {
    store.ping().await.unwrap();

    // Chico: una sola petición.
    let small = key(base, "sitio/a1/modelo.json");
    let data = pattern(1000);
    store.put(&small, body(&data)).await.unwrap();
    assert_eq!(read(store, &small, None).await, data);
    assert_eq!(read(store, &small, Some(10..20)).await, data[10..20]);
    // Un rango que pasa del final trae lo que queda.
    assert_eq!(read(store, &small, Some(990..5000)).await, data[990..]);

    // Vacío.
    let empty = key(base, "sitio/vacio.txt");
    store.put(&empty, body(&[])).await.unwrap();
    assert!(read(store, &empty, None).await.is_empty());

    // Grande: multipart en S3.
    let big = key(base, "sitio/a1/modelo.bin");
    let data = pattern(BIG);
    store.put(&big, body(&data)).await.unwrap();
    assert_eq!(read(store, &big, None).await, data);
    let mid = (BIG / 2) as u64;
    assert_eq!(
        read(store, &big, Some(mid..mid + 100)).await,
        data[BIG / 2..BIG / 2 + 100]
    );

    // Reemplazar.
    store.put(&small, body(b"nuevo")).await.unwrap();
    assert_eq!(read(store, &small, None).await, b"nuevo");

    // Un cuerpo que se corta no deja objeto, ni chico ni multipart.
    for (name, ok_bytes) in [("corta-chica", 100), ("corta-grande", BIG)] {
        let k = key(base, &format!("sitio/{name}.bin"));
        let err = store.put(&k, broken_body(ok_bytes)).await.unwrap_err();
        assert!(matches!(err, StoreError::Body(_)), "{name}: {err}");
        assert!(missing(store, &k).await, "{name} quedó a medias");
    }

    versioned_keys(store, base).await;

    // Listar por carpeta: solo lo de adentro, a cualquier profundidad.
    store
        .put(&key(base, "sitio2/x.txt"), body(b"x"))
        .await
        .unwrap();
    let mut listed: Vec<String> = store
        .list(&key(base, "sitio"))
        .map(|k| k.unwrap().to_string())
        .collect()
        .await;
    listed.sort();
    assert_eq!(
        listed,
        vec![
            format!("{base}/sitio/a1/modelo.bin"),
            format!("{base}/sitio/a1/modelo.json"),
            format!("{base}/sitio/vacio.txt"),
        ]
    );

    // Borrar es idempotente.
    assert!(missing(store, &key(base, "sitio/no-existe")).await);
    for k in [&small, &big, &empty, &key(base, "sitio2/x.txt")] {
        store.delete(k).await.unwrap();
        store.delete(k).await.unwrap();
        assert!(missing(store, k).await);
    }
    assert_eq!(store.list(&key(base, "sitio")).count().await, 0);
}

/// Claves como las que escribe la API (`<sitio>/<ruta>@<uuidv7>`): el `@` y el
/// uuid no deben cambiar la clave al ir y volver de S3, ni en una subida chica
/// ni en una multipart. Dos versiones de la misma ruta son objetos distintos.
async fn versioned_keys(store: &dyn Store, base: &str) {
    let chica = key(base, "v/a1/modelo.bin@0193f6a2-6c1e-7b3d-9f2a-4c5d6e7f8a9b");
    let grande = key(base, "v/a1/modelo.bin@0193f6a3-01aa-7c00-8e11-0123456789ab");
    let small = pattern(1000);
    let big = pattern(BIG);
    store.put(&chica, body(&small)).await.unwrap();
    store.put(&grande, body(&big)).await.unwrap();

    assert_eq!(read(store, &chica, None).await, small);
    assert_eq!(read(store, &chica, Some(500..510)).await, small[500..510]);
    assert_eq!(read(store, &grande, None).await, big);
    let tail = (BIG - 100) as u64;
    assert_eq!(
        read(store, &grande, Some(tail..BIG as u64)).await,
        big[BIG - 100..]
    );

    let mut listed: Vec<String> = store
        .list(&key(base, "v"))
        .map(|k| k.unwrap().to_string())
        .collect()
        .await;
    listed.sort();
    assert_eq!(listed, vec![chica.to_string(), grande.to_string()]);

    for k in [&chica, &grande] {
        store.delete(k).await.unwrap();
        assert!(missing(store, k).await);
    }
    assert_eq!(store.list(&key(base, "v")).count().await, 0);
}

#[tokio::test]
async fn memoria_cumple_el_contrato() {
    contract(&MemoryStore::new(), "prueba").await;
}

#[tokio::test]
async fn memoria_simula_fallas() {
    let store = MemoryStore::new();
    let k = key("prueba", "a.bin");

    store.fail_put_after(Some(10));
    assert!(store.put(&k, body(&pattern(100))).await.is_err());
    assert!(store.keys().is_empty());
    store.fail_put_after(None);

    store.set_down(true);
    assert!(store.ping().await.is_err());
    assert!(store.put(&k, body(b"x")).await.is_err());
    store.set_down(false);
    store.ping().await.unwrap();
}

/// Corre solo con un MinIO de pruebas; si no hay, se salta (en CI no hay).
#[tokio::test]
async fn s3_cumple_el_contrato() {
    let Ok(endpoint) = std::env::var("TEST_S3_ENDPOINT") else {
        eprintln!("sin TEST_S3_ENDPOINT: se salta la prueba contra MinIO");
        return;
    };
    let env = |k: &str, default: &str| std::env::var(k).unwrap_or_else(|_| default.to_string());
    let config = MinioConfig {
        endpoint,
        bucket: env("TEST_S3_BUCKET", "pruebas"),
        access_key: env("TEST_S3_ACCESS_KEY", "minioadmin"),
        secret_key: Secret::new(env("TEST_S3_SECRET_KEY", "minioadmin")),
        region: "us-east-1".to_string(),
    };
    let store = S3Store::new(&config).unwrap();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    contract(&store, &format!("contrato-{nanos}")).await;
}
