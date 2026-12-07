use std::{ops::Range, sync::Arc, time::Duration};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{stream::BoxStream, StreamExt};
use object_store::{
    aws::{AmazonS3, AmazonS3Builder},
    path::Path,
    ClientOptions, GetOptions, ObjectStore, ObjectStoreExt, PutPayload, WriteMultipart,
};

use super::{BodyStream, ObjectKey, ObjectStream, Store, StoreError};
use crate::config::MinioConfig;

/// Tamaño de cada parte del multipart (el mínimo de S3 es 5 MiB). Un cuerpo
/// más chico se sube en una sola petición.
const PART_SIZE: usize = 5 * 1024 * 1024;
/// Partes subiendo a la vez por cada subida: acota la memoria a unas
/// `PART_SIZE × (PARTS_IN_FLIGHT + 1)` por subida.
const PARTS_IN_FLIGHT: usize = 2;
/// Tiempo máximo de una petición a MinIO, contando el cuerpo. Una descarga
/// pasa el stream de MinIO directo al visitante, así que debe alcanzar para un
/// `modelo.bin` grande en un celular lento.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PING_TIMEOUT: Duration = Duration::from_secs(2);

/// MinIO (o cualquier S3) por path-style.
pub struct S3Store {
    inner: Arc<AmazonS3>,
}

impl S3Store {
    pub fn new(config: &MinioConfig) -> Result<Self, StoreError> {
        let inner = AmazonS3Builder::new()
            .with_endpoint(&config.endpoint)
            .with_bucket_name(&config.bucket)
            .with_region(&config.region)
            .with_access_key_id(&config.access_key)
            .with_secret_access_key(config.secret_key.expose())
            // MinIO dentro del cluster: el bucket va en la ruta, no en el host.
            .with_virtual_hosted_style_request(false)
            // Ojo: estas opciones reemplazan completas las del cliente, así
            // que `allow_http` va aquí y no con `with_allow_http` del builder.
            .with_client_options(
                ClientOptions::new()
                    .with_allow_http(true)
                    .with_timeout(REQUEST_TIMEOUT)
                    .with_connect_timeout(CONNECT_TIMEOUT),
            )
            .build()
            .map_err(backend)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }
}

fn path(key: &ObjectKey) -> Result<Path, StoreError> {
    Path::parse(key.as_str()).map_err(|e| StoreError::Backend(e.to_string()))
}

fn backend(err: object_store::Error) -> StoreError {
    match err {
        object_store::Error::NotFound { .. } => StoreError::NotFound,
        other => StoreError::Backend(with_causes(&other)),
    }
}

/// El mensaje con su cadena de causas: los de reqwest solos ("builder error")
/// no dicen qué pasó. Se salta la causa que ya viene dentro del mensaje.
fn with_causes(err: &dyn std::error::Error) -> String {
    let mut msg = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !msg.contains(&text) {
            msg.push_str(": ");
            msg.push_str(&text);
        }
        source = cause.source();
    }
    msg
}

#[async_trait]
impl Store for S3Store {
    async fn put(&self, key: &ObjectKey, mut body: BodyStream) -> Result<(), StoreError> {
        let location = path(key)?;

        // Junta hasta una parte. Si el cuerpo termina antes, va en una sola
        // petición (atómica en S3: el objeto no existe hasta que termina).
        let mut first = Vec::new();
        let mut buffered = 0;
        while buffered < PART_SIZE {
            match body.next().await {
                Some(Ok(chunk)) => {
                    buffered += chunk.len();
                    first.push(chunk);
                }
                Some(Err(e)) => return Err(StoreError::Body(e)),
                None => {
                    self.inner
                        .put(&location, PutPayload::from_iter(first))
                        .await
                        .map_err(backend)?;
                    return Ok(());
                }
            }
        }

        // Cuerpo grande: multipart. El objeto aparece hasta `finish`; si algo
        // falla se aborta. Si el proceso muere a la mitad, las partes quedan
        // en MinIO hasta que las borra la regla de lifecycle del bucket
        // (AbortIncompleteMultipartUpload, ver README).
        let upload = self.inner.put_multipart(&location).await.map_err(backend)?;
        let mut writer = WriteMultipart::new_with_chunk_size(upload, PART_SIZE);
        for chunk in first {
            writer.put(chunk);
        }
        loop {
            if let Err(e) = writer.wait_for_capacity(PARTS_IN_FLIGHT).await {
                // `wait_for_capacity` ya abortó el upload al fallar.
                return Err(backend(e));
            }
            match body.next().await {
                Some(Ok(chunk)) => writer.put(chunk),
                Some(Err(e)) => {
                    let _ = writer.abort().await;
                    return Err(StoreError::Body(e));
                }
                None => break,
            }
        }
        writer.finish().await.map_err(backend)?;
        Ok(())
    }

    async fn get(
        &self,
        key: &ObjectKey,
        range: Option<Range<u64>>,
    ) -> Result<ObjectStream, StoreError> {
        let options = GetOptions::new().with_range(range);
        let result = self
            .inner
            .get_opts(&path(key)?, options)
            .await
            .map_err(backend)?;
        Ok(result
            .into_stream()
            .map(|chunk: Result<Bytes, _>| chunk.map_err(backend))
            .boxed())
    }

    async fn delete(&self, key: &ObjectKey) -> Result<(), StoreError> {
        match self.inner.delete(&path(key)?).await {
            Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(backend(e)),
        }
    }

    fn list(&self, dir: &ObjectKey) -> BoxStream<'static, Result<ObjectKey, StoreError>> {
        let prefix = match path(dir) {
            Ok(p) => p,
            Err(e) => return futures_util::stream::once(async move { Err(e) }).boxed(),
        };
        self.inner
            .list(Some(&prefix))
            .map(|meta| {
                let meta = meta.map_err(backend)?;
                ObjectKey::new(meta.location.as_ref())
                    .map_err(|e| StoreError::Backend(e.to_string()))
            })
            .boxed()
    }

    async fn ping(&self) -> Result<(), StoreError> {
        // Pedir la primera clave del bucket: falla si MinIO no responde, si las
        // credenciales están mal o si el bucket no existe.
        let mut keys = self.inner.list(None);
        match tokio::time::timeout(PING_TIMEOUT, keys.next()).await {
            Ok(None | Some(Ok(_))) => Ok(()),
            Ok(Some(Err(e))) => Err(backend(e)),
            Err(_) => Err(StoreError::Backend("MinIO no respondió a tiempo".into())),
        }
    }
}
