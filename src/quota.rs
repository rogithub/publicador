//! Cuota por sitio. Reemplazar un archivo descuenta lo que ocupaba el viejo.

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("sin espacio: el sitio llegó a su cuota")]
pub struct QuotaExceeded;

/// Cuánto puede medir el archivo nuevo: lo libre más lo que ocupa el viejo.
pub fn remaining(used: u64, old: u64, limit: u64) -> u64 {
    limit.saturating_sub(used.saturating_sub(old))
}

/// `used − old + new ≤ limit`.
pub fn check(used: u64, old: u64, new: u64, limit: u64) -> Result<(), QuotaExceeded> {
    if new <= remaining(used, old, limit) {
        Ok(())
    } else {
        Err(QuotaExceeded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuota_exacta() {
        // Justo en el borde, y un byte más.
        assert_eq!(check(90, 0, 10, 100), Ok(()));
        assert_eq!(check(90, 0, 11, 100), Err(QuotaExceeded));
        // Reemplazar descuenta el viejo.
        assert_eq!(check(100, 30, 30, 100), Ok(()));
        assert_eq!(check(100, 30, 31, 100), Err(QuotaExceeded));
        // Vacío y lleno.
        assert_eq!(check(0, 0, 0, 1), Ok(()));
        assert_eq!(check(100, 0, 1, 100), Err(QuotaExceeded));
        assert_eq!(check(100, 0, 0, 100), Ok(()));
    }

    #[test]
    fn no_desborda() {
        assert_eq!(check(0, 0, u64::MAX, u64::MAX), Ok(()));
        assert_eq!(check(1, 0, u64::MAX, u64::MAX), Err(QuotaExceeded));
        // Una cuota bajada por config deja `used > limit`: nada cabe.
        assert_eq!(remaining(200, 0, 100), 0);
        assert_eq!(check(200, 50, 1, 100), Err(QuotaExceeded));
        // `old > used` solo pasaría con datos rotos; no debe entrar en pánico.
        assert_eq!(remaining(10, 20, 100), 100);
    }
}
