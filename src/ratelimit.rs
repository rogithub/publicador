//! Límites de velocidad en memoria, con ventana fija de un minuto. Con una
//! sola réplica alcanza (ver README); con dos, cada una contaría por su lado.
//!
//! Sin trait de reloj: quien llama pasa `now`.
//!
//! La memoria está acotada: las ventanas vencidas se tiran una vez por minuto,
//! así que el mapa solo guarda las llaves de los últimos ~2 minutos, y nunca
//! pasa de `max_keys`.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(60);
/// Unas 100 000 llaves son ~10 MB. Llegar aquí en dos minutos ya es un ataque
/// con miles de IPs.
const DEFAULT_MAX_KEYS: usize = 100_000;
/// Con el mapa lleno, como mucho una poda extra por segundo: podar recorre
/// todo el mapa.
const FULL_PURGE_EVERY: Duration = Duration::from_secs(1);

/// Segundos que faltan para que se abra la ventana (`Retry-After`).
#[derive(Debug, PartialEq, Eq)]
pub struct RetryAfter(pub u64);

pub struct RateLimiter {
    inner: Mutex<Inner>,
    max_keys: usize,
}

#[derive(Default)]
struct Inner {
    windows: HashMap<String, Window>,
    last_purge: Option<Instant>,
}

struct Window {
    start: Instant,
    count: u32,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::with_max_keys(DEFAULT_MAX_KEYS)
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Con un techo distinto de llaves (para probar el mapa lleno).
    pub fn with_max_keys(max_keys: usize) -> Self {
        Self {
            inner: Mutex::default(),
            max_keys,
        }
    }

    /// Cuenta un intento de `key` y falla si pasa de `per_min` en la ventana.
    ///
    /// Con el mapa lleno de llaves vigentes, una llave nueva **no pasa**: es
    /// mejor un 429 de más durante un ataque que dejar de contar.
    pub fn check(&self, key: &str, per_min: u32, now: Instant) -> Result<(), RetryAfter> {
        let mut inner = self.lock();
        let Some(window) = inner.current(key, now, self.max_keys) else {
            return Err(RetryAfter(WINDOW.as_secs()));
        };
        if window.count >= per_min {
            return Err(retry_after(window, now));
        }
        window.count += 1;
        Ok(())
    }

    /// Falla si `key` ya gastó sus `per_min`, sin contar este intento ni
    /// guardar nada.
    pub fn blocked(&self, key: &str, per_min: u32, now: Instant) -> Result<(), RetryAfter> {
        let inner = self.lock();
        match inner.windows.get(key) {
            Some(w) if is_live(w, now) && w.count >= per_min => Err(retry_after(w, now)),
            _ => Ok(()),
        }
    }

    /// Cuenta un intento sin revisar el límite (p. ej. una llave mala). Con el
    /// mapa lleno no se cuenta: [`check`](Self::check) es el que se protege.
    pub fn record(&self, key: &str, now: Instant) {
        let mut inner = self.lock();
        if let Some(window) = inner.current(key, now, self.max_keys) {
            window.count = window.count.saturating_add(1);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Envenenado solo si otro hilo entró en pánico con él tomado; los
        // contadores siguen sirviendo.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().windows.len()
    }
}

impl Inner {
    /// La ventana vigente de `key`: la misma si no ha vencido, o una nueva.
    /// `None` si es nueva y no cabe.
    fn current(&mut self, key: &str, now: Instant, max_keys: usize) -> Option<&mut Window> {
        if self.since_purge(now).is_none_or(|d| d >= WINDOW) {
            self.purge(now);
        }
        if !self.windows.contains_key(key) && self.windows.len() >= max_keys {
            if self.since_purge(now).is_none_or(|d| d >= FULL_PURGE_EVERY) {
                self.purge(now);
            }
            if self.windows.len() >= max_keys {
                return None;
            }
        }
        let window = self.windows.entry(key.to_string()).or_insert(Window {
            start: now,
            count: 0,
        });
        if !is_live(window, now) {
            *window = Window {
                start: now,
                count: 0,
            };
        }
        Some(window)
    }

    fn since_purge(&self, now: Instant) -> Option<Duration> {
        self.last_purge.map(|t| now.saturating_duration_since(t))
    }

    fn purge(&mut self, now: Instant) {
        self.windows.retain(|_, w| is_live(w, now));
        self.last_purge = Some(now);
    }
}

fn is_live(window: &Window, now: Instant) -> bool {
    now.saturating_duration_since(window.start) < WINDOW
}

fn retry_after(window: &Window, now: Instant) -> RetryAfter {
    let left = WINDOW.saturating_sub(now.saturating_duration_since(window.start));
    // Hacia arriba y al menos 1: `Retry-After: 0` invitaría a reintentar ya.
    let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
    RetryAfter(secs.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ventana_fija_por_llave() {
        let limiter = RateLimiter::new();
        let t0 = Instant::now();
        for _ in 0..3 {
            assert_eq!(limiter.check("visor", 3, t0), Ok(()));
        }
        assert_eq!(limiter.check("visor", 3, t0), Err(RetryAfter(60)));
        let later = t0 + Duration::from_millis(45_500);
        assert_eq!(limiter.check("visor", 3, later), Err(RetryAfter(15)));
        // Otra llave tiene su propia cuenta.
        assert_eq!(limiter.check("landing", 3, later), Ok(()));
        // Al vencer la ventana se vuelve a poder.
        assert_eq!(limiter.check("visor", 3, t0 + WINDOW), Ok(()));
    }

    #[test]
    fn bloqueo_sin_contar() {
        let limiter = RateLimiter::new();
        let t0 = Instant::now();
        for _ in 0..10 {
            assert_eq!(limiter.blocked("ip:1.2.3.4", 2, t0), Ok(()));
        }
        // Preguntar no guarda nada.
        assert_eq!(limiter.len(), 0);
        limiter.record("ip:1.2.3.4", t0);
        limiter.record("ip:1.2.3.4", t0);
        assert_eq!(limiter.blocked("ip:1.2.3.4", 2, t0), Err(RetryAfter(60)));
        assert_eq!(limiter.blocked("ip:5.6.7.8", 2, t0), Ok(()));
        assert_eq!(limiter.blocked("ip:1.2.3.4", 2, t0 + WINDOW), Ok(()));
    }

    #[test]
    fn poda_las_ventanas_vencidas_cada_minuto() {
        let limiter = RateLimiter::new();
        let t0 = Instant::now();
        for i in 0..1000 {
            limiter.record(&format!("ip:{i}"), t0);
        }
        assert_eq!(limiter.len(), 1000);
        // Antes del minuto no se poda: siguen vigentes.
        limiter.record("ip:a", t0 + Duration::from_secs(30));
        assert_eq!(limiter.len(), 1001);
        // Al minuto se van las de t0; queda la de t0+30 s y la nueva.
        limiter.record("ip:b", t0 + WINDOW);
        assert_eq!(limiter.len(), 2);
        // Y lo mismo con `check`.
        assert_eq!(limiter.check("ip:c", 5, t0 + 3 * WINDOW), Ok(()));
        assert_eq!(limiter.len(), 1);
    }

    #[test]
    fn con_el_mapa_lleno_una_llave_nueva_no_pasa() {
        let limiter = RateLimiter::with_max_keys(3);
        let t0 = Instant::now();
        for key in ["a", "b", "c"] {
            assert_eq!(limiter.check(key, 5, t0), Ok(()));
        }
        assert_eq!(limiter.check("d", 5, t0), Err(RetryAfter(60)));
        // `record` no falla, pero tampoco guarda.
        limiter.record("d", t0);
        assert_eq!(limiter.len(), 3);
        // Las que ya estaban siguen contando.
        assert_eq!(limiter.check("a", 5, t0), Ok(()));
        // Cuando vencen, hay lugar otra vez.
        assert_eq!(limiter.check("d", 5, t0 + WINDOW), Ok(()));
        assert_eq!(limiter.len(), 1);
    }

    #[test]
    fn con_el_mapa_lleno_poda_aunque_no_haya_pasado_el_minuto() {
        let limiter = RateLimiter::with_max_keys(2);
        let t0 = Instant::now();
        // Primera poda en t0; "a" vence en t0+60.
        limiter.record("a", t0);
        // "b" se mete a t0+50 (no hay poda: no ha pasado el minuto).
        limiter.record("b", t0 + Duration::from_secs(50));
        // A t0+61 "a" ya venció: la poda por minuto la tira y "c" cabe.
        assert_eq!(limiter.check("c", 5, t0 + Duration::from_secs(61)), Ok(()));
        // A t0+62 el mapa está lleno (b, c) y ninguna venció: "d" no pasa,
        // aunque se intente la poda extra.
        assert_eq!(
            limiter.check("d", 5, t0 + Duration::from_secs(62)),
            Err(RetryAfter(60))
        );
        // A t0+111 "b" ya venció; la poda por minuto aún no toca (la última
        // fue en t0+61), pero con el mapa lleno se poda igual.
        assert_eq!(limiter.check("d", 5, t0 + Duration::from_secs(111)), Ok(()));
    }
}
