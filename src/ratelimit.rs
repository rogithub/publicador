//! Límites de velocidad en memoria, con ventana fija de un minuto. Con una
//! sola réplica alcanza (ver README); con dos, cada una contaría por su lado.
//!
//! Sin trait de reloj: quien llama pasa `now`.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(60);
/// Con más llaves que esto se tiran las ventanas vencidas, para que un barrido
/// de IPs no haga crecer el mapa sin fin.
const PURGE_AT: usize = 4096;

/// Segundos que faltan para que se abra la ventana (`Retry-After`).
#[derive(Debug, PartialEq, Eq)]
pub struct RetryAfter(pub u64);

#[derive(Default)]
pub struct RateLimiter {
    windows: Mutex<HashMap<String, Window>>,
}

struct Window {
    start: Instant,
    count: u32,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cuenta un intento de `key` y falla si pasa de `per_min` en la ventana.
    pub fn check(&self, key: &str, per_min: u32, now: Instant) -> Result<(), RetryAfter> {
        let mut windows = self.lock();
        let window = current(&mut windows, key, now);
        if window.count >= per_min {
            return Err(retry_after(window, now));
        }
        window.count += 1;
        Ok(())
    }

    /// Falla si `key` ya gastó sus `per_min`, sin contar este intento.
    pub fn blocked(&self, key: &str, per_min: u32, now: Instant) -> Result<(), RetryAfter> {
        let mut windows = self.lock();
        let window = current(&mut windows, key, now);
        if window.count >= per_min {
            Err(retry_after(window, now))
        } else {
            Ok(())
        }
    }

    /// Cuenta un intento sin revisar el límite (p. ej. una llave mala).
    pub fn record(&self, key: &str, now: Instant) {
        let mut windows = self.lock();
        let window = current(&mut windows, key, now);
        window.count = window.count.saturating_add(1);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Window>> {
        // Envenenado solo si otro hilo entró en pánico con él tomado; los
        // contadores siguen sirviendo.
        self.windows.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// La ventana vigente de `key`: la misma si no ha vencido, o una nueva.
fn current<'a>(
    windows: &'a mut HashMap<String, Window>,
    key: &str,
    now: Instant,
) -> &'a mut Window {
    if windows.len() >= PURGE_AT && !windows.contains_key(key) {
        windows.retain(|_, w| now.saturating_duration_since(w.start) < WINDOW);
    }
    let window = windows.entry(key.to_string()).or_insert(Window {
        start: now,
        count: 0,
    });
    if now.saturating_duration_since(window.start) >= WINDOW {
        *window = Window {
            start: now,
            count: 0,
        };
    }
    window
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
        limiter.record("ip:1.2.3.4", t0);
        limiter.record("ip:1.2.3.4", t0);
        assert_eq!(limiter.blocked("ip:1.2.3.4", 2, t0), Err(RetryAfter(60)));
        assert_eq!(limiter.blocked("ip:5.6.7.8", 2, t0), Ok(()));
        assert_eq!(limiter.blocked("ip:1.2.3.4", 2, t0 + WINDOW), Ok(()));
    }

    #[test]
    fn tira_las_ventanas_vencidas() {
        let limiter = RateLimiter::new();
        let t0 = Instant::now();
        for i in 0..PURGE_AT {
            limiter.record(&format!("ip:{i}"), t0);
        }
        limiter.record("ip:nueva", t0 + WINDOW);
        assert_eq!(limiter.lock().len(), 1);
    }
}
