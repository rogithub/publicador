//! El cuerpo de una subida, medido mientras pasa hacia MinIO: cuenta bytes,
//! corta al pasar el tope, corta si el cliente se queda quieto o tarda
//! demasiado, y calcula el sha256 (el ETag) sin juntar el archivo en memoria.
//!
//! También el semáforo que acota cuántas subidas corren a la vez.

use std::{
    fmt::Display,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::{stream, Stream, StreamExt};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{oneshot, OwnedSemaphorePermit, Semaphore},
    time::{timeout_at, Instant},
};

use crate::store::{BodyError, BodyStream};

/// Qué tope se pasó: el del archivo (413) o lo que queda de cuota (507).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    File,
    Quota,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UploadError {
    #[error("el cuerpo pasa del tope ({0:?})")]
    TooLarge(Limit),
    #[error("la subida se quedó sin mandar datos")]
    IdleTimeout,
    #[error("la subida tardó demasiado")]
    TotalTimeout,
    #[error("el cliente cortó la subida: {0}")]
    Client(String),
}

/// Los topes de una subida.
#[derive(Debug, Clone, Copy)]
pub struct Meter {
    /// Bytes máximos; uno más corta la subida.
    pub cap: u64,
    /// Si `cap` es el máximo por archivo o lo que queda de cuota.
    pub cap_kind: Limit,
    pub idle: Duration,
    pub deadline: Instant,
}

/// Lo que se sabe de un cuerpo que llegó completo.
#[derive(Debug, PartialEq, Eq)]
pub struct Summary {
    pub bytes: u64,
    pub sha256: String,
}

/// Para leer el resultado mientras el stream va hacia el almacenamiento.
pub struct Receipt {
    received: Arc<AtomicU64>,
    summary: oneshot::Receiver<Summary>,
}

impl Receipt {
    /// Bytes recibidos hasta ahora, aunque la subida se haya cortado (para el
    /// log).
    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    /// El tamaño y el sha256, solo si el cuerpo llegó completo.
    pub fn summary(&mut self) -> Option<Summary> {
        self.summary.try_recv().ok()
    }
}

struct State<S> {
    inner: S,
    meter: Meter,
    hasher: Sha256,
    count: u64,
    received: Arc<AtomicU64>,
    done: Option<oneshot::Sender<Summary>>,
}

/// Envuelve el cuerpo. Si algo corta la subida, el error viaja dentro del
/// stream como [`BodyError`] con un [`UploadError`] adentro, y el stream
/// termina.
pub fn metered<S, E>(inner: S, meter: Meter) -> (BodyStream, Receipt)
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Display,
{
    let received = Arc::new(AtomicU64::new(0));
    let (tx, rx) = oneshot::channel();
    let state = State {
        inner,
        meter,
        hasher: Sha256::new(),
        count: 0,
        received: Arc::clone(&received),
        done: Some(tx),
    };
    let body = stream::unfold(Some(state), |state| async move {
        let mut state = state?;
        match step(&mut state).await {
            Step::Chunk(chunk) => Some((Ok(chunk), Some(state))),
            Step::Fail(err) => Some((Err(BodyError::new(err)), None)),
            Step::End => {
                let sha256 = hex(&std::mem::take(&mut state.hasher).finalize());
                if let Some(done) = state.done.take() {
                    let _ = done.send(Summary {
                        bytes: state.count,
                        sha256,
                    });
                }
                None
            }
        }
    });
    let receipt = Receipt {
        received,
        summary: rx,
    };
    (body.boxed(), receipt)
}

enum Step {
    Chunk(Bytes),
    Fail(UploadError),
    End,
}

async fn step<S, E>(state: &mut State<S>) -> Step
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Display,
{
    let meter = state.meter;
    let wait_until = (Instant::now() + meter.idle).min(meter.deadline);
    match timeout_at(wait_until, state.inner.next()).await {
        Err(_) if Instant::now() >= meter.deadline => Step::Fail(UploadError::TotalTimeout),
        Err(_) => Step::Fail(UploadError::IdleTimeout),
        Ok(None) => Step::End,
        Ok(Some(Err(e))) => Step::Fail(UploadError::Client(e.to_string())),
        Ok(Some(Ok(chunk))) => {
            state.count = state.count.saturating_add(chunk.len() as u64);
            state.received.store(state.count, Ordering::Relaxed);
            if state.count > meter.cap {
                return Step::Fail(UploadError::TooLarge(meter.cap_kind));
            }
            state.hasher.update(&chunk);
            Step::Chunk(chunk)
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// El sha256 en hex de unos bytes (también para las pruebas).
pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

/// Lugares para subir en todo el servicio. Cada subida usa unos 15 MB de
/// buffers hacia MinIO, así que esto acota la memoria.
pub struct UploadSlots {
    semaphore: Arc<Semaphore>,
    wait: Duration,
}

/// No hubo lugar a tiempo; `retry_after` en segundos.
#[derive(Debug, PartialEq, Eq)]
pub struct Busy {
    pub retry_after: u64,
}

impl UploadSlots {
    pub fn new(max_concurrent: usize, wait: Duration) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent)),
            wait,
        }
    }

    /// Espera un lugar hasta `wait`. El lugar se libera al soltar el permiso.
    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit, Busy> {
        let acquire = Arc::clone(&self.semaphore).acquire_owned();
        match tokio::time::timeout(self.wait, acquire).await {
            Ok(Ok(permit)) => Ok(permit),
            // Cerrado no pasa (nadie lo cierra); se trata como ocupado.
            Ok(Err(_)) | Err(_) => Err(Busy {
                retry_after: self.wait.as_secs().max(1),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::TryStreamExt;
    use tokio::sync::mpsc;

    use super::*;

    fn meter(cap: u64) -> Meter {
        Meter {
            cap,
            cap_kind: Limit::File,
            idle: Duration::from_secs(30),
            deadline: Instant::now() + Duration::from_secs(600),
        }
    }

    fn chunks(parts: &[&'static [u8]]) -> impl Stream<Item = Result<Bytes, String>> + Unpin {
        stream::iter(
            parts
                .iter()
                .map(|p| Ok(Bytes::from_static(p)))
                .collect::<Vec<_>>(),
        )
    }

    async fn run(body: BodyStream) -> Result<Vec<u8>, UploadError> {
        match body.try_collect::<Vec<Bytes>>().await {
            Ok(parts) => Ok(parts.concat()),
            Err(e) => Err(e.0.downcast_ref::<UploadError>().unwrap().clone()),
        }
    }

    #[tokio::test]
    async fn cuenta_y_calcula_el_sha256() {
        let (body, mut receipt) = metered(chunks(&[b"hola ", b"mundo"]), meter(10));
        assert_eq!(run(body).await.unwrap(), b"hola mundo");
        assert_eq!(
            receipt.summary(),
            Some(Summary {
                bytes: 10,
                sha256: sha256_hex(b"hola mundo"),
            })
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[tokio::test]
    async fn corta_un_byte_despues_del_tope() {
        let (body, mut receipt) = metered(chunks(&[b"hola ", b"mundo!"]), meter(10));
        assert_eq!(run(body).await, Err(UploadError::TooLarge(Limit::File)));
        assert_eq!(receipt.received(), 11);
        assert_eq!(receipt.summary(), None);

        let quota = Meter {
            cap_kind: Limit::Quota,
            ..meter(3)
        };
        let (body, _) = metered(chunks(&[b"abcd"]), quota);
        assert_eq!(run(body).await, Err(UploadError::TooLarge(Limit::Quota)));
    }

    #[tokio::test]
    async fn el_error_del_cliente_se_propaga() {
        let body = stream::iter(vec![
            Ok(Bytes::from_static(b"ab")),
            Err("se cayó".to_string()),
        ]);
        let (body, receipt) = metered(body, meter(100));
        assert_eq!(run(body).await, Err(UploadError::Client("se cayó".into())));
        assert_eq!(receipt.received(), 2);
    }

    /// Un cuerpo que manda lo que le pasen por el canal y nunca termina solo.
    fn channel() -> (
        mpsc::UnboundedSender<Result<Bytes, String>>,
        impl Stream<Item = Result<Bytes, String>> + Unpin,
    ) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let body = Box::pin(stream::poll_fn(move |cx| rx.poll_recv(cx)));
        (tx, body)
    }

    #[tokio::test(start_paused = true)]
    async fn corta_por_inactividad() {
        let (tx, body) = channel();
        tx.send(Ok(Bytes::from_static(b"a"))).unwrap();
        let (body, _) = metered(body, meter(100));
        assert_eq!(run(body).await, Err(UploadError::IdleTimeout));
    }

    #[tokio::test(start_paused = true)]
    async fn corta_por_tiempo_total_aunque_siga_mandando() {
        let (tx, body) = channel();
        let m = Meter {
            idle: Duration::from_secs(10),
            deadline: Instant::now() + Duration::from_secs(25),
            ..meter(1000)
        };
        let (body, _) = metered(body, m);
        // Un byte cada 5 s: nunca pasa el idle, pero sí el total.
        tokio::spawn(async move {
            loop {
                if tx.send(Ok(Bytes::from_static(b"x"))).is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        assert_eq!(run(body).await, Err(UploadError::TotalTimeout));
    }

    #[tokio::test(start_paused = true)]
    async fn semaforo_con_espera_acotada() {
        let slots = UploadSlots::new(1, Duration::from_secs(5));
        let first = slots.acquire().await.unwrap();
        assert_eq!(slots.acquire().await.unwrap_err(), Busy { retry_after: 5 });
        drop(first);
        assert!(slots.acquire().await.is_ok());
    }
}
