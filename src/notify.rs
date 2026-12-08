//! Avisos al celular (ntfy) cuando llega un mensaje a un buzón con tema.
//!
//! El aviso **no** lleva el contenido: solo el sitio, el buzón, el hilo y
//! cuántas fotos trae. El texto, el nombre, los datos y la IP de quien
//! manda no entran en [`Notice`], así que no hay manera de que salgan.
//!
//! Se manda después de guardar el mensaje, en una tarea aparte: si ntfy
//! falla, el envío ya respondió 201 y el mensaje está en Postgres. Lo único
//! que se pierde es el aviso (ntfy, además, solo los guarda 12 h).
//!
//! Trait con dos implementaciones: la real ([`NtfyNotifier`]) y una falsa
//! para las pruebas ([`FakeNotifier`]).

use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::{Notify, Semaphore};

use crate::{config::NtfyConfig, secret::Secret};

const TIMEOUT: Duration = Duration::from_secs(5);
/// Esperas entre intentos: tres en total, para cubrir un parpadeo de ntfy.
pub const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(30)];
/// Avisos pendientes (en curso o esperando reintento). Si ntfy está caído y
/// llegan muchos mensajes, los de más se tiran en vez de juntarse en memoria.
pub const MAX_PENDING: usize = 32;

/// Lo único que dice un aviso.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub site: String,
    pub mailbox: String,
    pub thread: String,
    pub photos: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum NotifyError {
    /// ntfy no respondió, se cortó, o respondió 429 o 5xx: puede pasar sola.
    #[error("{0}")]
    Retry(String),
    /// Otro 4xx (token o permiso mal, tema inválido): reintentar no lo arregla.
    #[error("{0}")]
    Fatal(String),
}

#[async_trait]
pub trait Notifier: Send + Sync {
    async fn send(&self, topic: &str, notice: &Notice) -> Result<(), NotifyError>;
}

/// El JSON de publicación de ntfy (`POST` a la raíz). JSON y no headers
/// (`Title:`): así el título y el mensaje llevan UTF-8 sin problemas.
pub fn payload(topic: &str, notice: &Notice) -> Value {
    json!({
        "topic": topic,
        "title": format!("Mensaje nuevo en {}", notice.mailbox),
        "message": format!(
            "Sitio {}, hilo {}, {}",
            notice.site,
            notice.thread,
            photos_text(notice.photos)
        ),
        "tags": ["envelope"],
    })
}

fn photos_text(n: usize) -> String {
    match n {
        0 => "sin fotos".to_string(),
        1 => "1 foto".to_string(),
        n => format!("{n} fotos"),
    }
}

/// Qué hacer con la respuesta de ntfy.
pub fn classify(status: u16) -> Result<(), NotifyError> {
    match status {
        200..=299 => Ok(()),
        429 | 500..=599 => Err(NotifyError::Retry(format!("ntfy respondió {status}"))),
        _ => Err(NotifyError::Fatal(format!("ntfy respondió {status}"))),
    }
}

/// La de verdad: `POST` con `Authorization: Bearer`.
pub struct NtfyNotifier {
    client: reqwest::Client,
    url: String,
    token: Secret,
}

impl NtfyNotifier {
    pub fn new(config: &NtfyConfig) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder().timeout(TIMEOUT).build()?;
        Ok(Self {
            client,
            url: format!("{}/", config.url),
            token: config.token.clone(),
        })
    }
}

#[async_trait]
impl Notifier for NtfyNotifier {
    async fn send(&self, topic: &str, notice: &Notice) -> Result<(), NotifyError> {
        let body = serde_json::to_vec(&payload(topic, notice))
            .map_err(|e| NotifyError::Fatal(format!("aviso ilegible: {e}")))?;
        // El token va en un header, que no sale en el error de reqwest; la
        // URL se quita de todos modos.
        let res = self
            .client
            .post(&self.url)
            .bearer_auth(self.token.expose())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| NotifyError::Retry(format!("ntfy no respondió: {}", e.without_url())))?;
        classify(res.status().as_u16())
    }
}

/// Manda los avisos en tareas aparte, con reintentos y un tope de
/// pendientes.
#[derive(Clone)]
pub struct Dispatcher {
    notifier: Arc<dyn Notifier>,
    pending: Arc<Semaphore>,
    delays: Vec<Duration>,
}

impl Dispatcher {
    pub fn new(notifier: Arc<dyn Notifier>) -> Self {
        Self::with_limits(notifier, MAX_PENDING, RETRY_DELAYS.to_vec())
    }

    /// Con otro tope y otras esperas (para las pruebas).
    pub fn with_limits(
        notifier: Arc<dyn Notifier>,
        max_pending: usize,
        delays: Vec<Duration>,
    ) -> Self {
        Self {
            notifier,
            pending: Arc::new(Semaphore::new(max_pending)),
            delays,
        }
    }

    /// Lanza el aviso y vuelve de inmediato. Nunca falla: si no hay lugar o
    /// ntfy no responde, queda en el log y nada más.
    pub fn dispatch(&self, topic: &str, notice: Notice) {
        let Ok(permit) = Arc::clone(&self.pending).try_acquire_owned() else {
            tracing::warn!(
                site = %notice.site,
                buzon = %notice.mailbox,
                hilo = %notice.thread,
                "aviso descartado: demasiados pendientes"
            );
            return;
        };
        let notifier = Arc::clone(&self.notifier);
        let delays = self.delays.clone();
        let topic = topic.to_string();
        tokio::spawn(async move {
            let _permit = permit;
            send_with_retries(notifier.as_ref(), &topic, &notice, &delays).await;
        });
    }
}

async fn send_with_retries(
    notifier: &dyn Notifier,
    topic: &str,
    notice: &Notice,
    delays: &[Duration],
) {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let error = match notifier.send(topic, notice).await {
            Ok(()) => {
                tracing::info!(
                    site = %notice.site,
                    buzon = %notice.mailbox,
                    hilo = %notice.thread,
                    intentos = attempt,
                    "aviso enviado"
                );
                return;
            }
            Err(e) => e,
        };
        let wait = match (&error, delays.get(attempt - 1)) {
            (NotifyError::Retry(_), Some(wait)) => *wait,
            _ => {
                tracing::warn!(
                    site = %notice.site,
                    buzon = %notice.mailbox,
                    hilo = %notice.thread,
                    intentos = attempt,
                    %error,
                    "no se pudo mandar el aviso; el mensaje sí se guardó"
                );
                return;
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// Lo que responde el [`FakeNotifier`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeMode {
    Ok = 0,
    Retry = 1,
    Fatal = 2,
}

/// Para las pruebas: guarda cada intento y puede "caerse".
pub struct FakeNotifier {
    mode: AtomicU8,
    sent: Mutex<Vec<(String, Notice)>>,
    changed: Notify,
}

impl Default for FakeNotifier {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeNotifier {
    pub fn new() -> Self {
        Self {
            mode: AtomicU8::new(FakeMode::Ok as u8),
            sent: Mutex::new(Vec::new()),
            changed: Notify::new(),
        }
    }

    pub fn set_mode(&self, mode: FakeMode) {
        self.mode.store(mode as u8, Ordering::Relaxed);
    }

    /// Cada intento, haya salido bien o no.
    pub fn sent(&self) -> Vec<(String, Notice)> {
        self.sent.lock().map(|v| v.clone()).unwrap_or_default()
    }

    /// Espera hasta que haya `n` intentos (máximo 5 s). Dice si llegaron.
    pub async fn wait_for(&self, n: usize) -> bool {
        loop {
            // Se crea antes de mirar: no se pierde un aviso entre las dos cosas.
            let changed = self.changed.notified();
            if self.sent().len() >= n {
                return true;
            }
            if tokio::time::timeout(Duration::from_secs(5), changed)
                .await
                .is_err()
            {
                return false;
            }
        }
    }
}

#[async_trait]
impl Notifier for FakeNotifier {
    async fn send(&self, topic: &str, notice: &Notice) -> Result<(), NotifyError> {
        if let Ok(mut sent) = self.sent.lock() {
            sent.push((topic.to_string(), notice.clone()));
        }
        self.changed.notify_waiters();
        match self.mode.load(Ordering::Relaxed) {
            0 => Ok(()),
            1 => Err(NotifyError::Retry("caído a propósito".into())),
            _ => Err(NotifyError::Fatal("rechazado a propósito".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(photos: usize) -> Notice {
        Notice {
            site: "visor".into(),
            mailbox: "cocinas".into(),
            thread: "k3x9a2m7qp".into(),
            photos,
        }
    }

    #[test]
    fn el_aviso_dice_sitio_buzon_hilo_y_fotos() {
        let p = payload("jonas-cocinas", &notice(2));
        assert_eq!(
            p,
            json!({
                "topic": "jonas-cocinas",
                "title": "Mensaje nuevo en cocinas",
                "message": "Sitio visor, hilo k3x9a2m7qp, 2 fotos",
                "tags": ["envelope"],
            })
        );
        assert_eq!(
            payload("t", &notice(1))["message"],
            "Sitio visor, hilo k3x9a2m7qp, 1 foto"
        );
        assert_eq!(
            payload("t", &notice(0))["message"],
            "Sitio visor, hilo k3x9a2m7qp, sin fotos"
        );
    }

    #[test]
    fn clasifica_la_respuesta() {
        for ok in [200, 201, 204] {
            assert!(classify(ok).is_ok(), "{ok}");
        }
        for retry in [429, 500, 502, 503, 504] {
            assert!(
                matches!(classify(retry), Err(NotifyError::Retry(_))),
                "{retry}"
            );
        }
        for fatal in [400, 401, 403, 404, 413, 301] {
            assert!(
                matches!(classify(fatal), Err(NotifyError::Fatal(_))),
                "{fatal}"
            );
        }
    }

    fn dispatcher(fake: &Arc<FakeNotifier>, max_pending: usize) -> Dispatcher {
        let delays = vec![Duration::from_secs(5), Duration::from_secs(30)];
        Dispatcher::with_limits(Arc::clone(fake) as Arc<dyn Notifier>, max_pending, delays)
    }

    #[tokio::test(start_paused = true)]
    async fn reintenta_solo_lo_que_puede_pasar_solo() {
        let fake = Arc::new(FakeNotifier::new());
        let d = dispatcher(&fake, 4);

        d.dispatch("t", notice(0));
        assert!(fake.wait_for(1).await);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(fake.sent().len(), 1, "un éxito no se repite");

        let fake = Arc::new(FakeNotifier::new());
        fake.set_mode(FakeMode::Retry);
        dispatcher(&fake, 4).dispatch("t", notice(0));
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(fake.sent().len(), 3, "tres intentos y se rinde");

        let fake = Arc::new(FakeNotifier::new());
        fake.set_mode(FakeMode::Fatal);
        dispatcher(&fake, 4).dispatch("t", notice(0));
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(fake.sent().len(), 1, "un 4xx no se reintenta");
    }

    #[tokio::test(start_paused = true)]
    async fn tira_los_avisos_de_mas() {
        let fake = Arc::new(FakeNotifier::new());
        fake.set_mode(FakeMode::Retry);
        let d = dispatcher(&fake, 2);
        for _ in 0..5 {
            d.dispatch("t", notice(0));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(fake.sent().len(), 2, "solo dos pendientes a la vez");

        // Al terminar los reintentos se libera el lugar.
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(fake.sent().len(), 6);
        d.dispatch("t", notice(0));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(fake.sent().len(), 7);
    }
}
