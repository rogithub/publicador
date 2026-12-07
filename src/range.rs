//! El header `Range` (RFC 9110 §14). Solo se atiende **un** rango de bytes: los
//! `modelo.bin` del visor llegan a 10 MB y un navegador o visor puede pedir un
//! pedazo. Con varios rangos se manda el archivo completo, que el RFC permite.

use std::ops::Range;

#[derive(Debug, PartialEq, Eq)]
pub enum RangeRequest {
    /// Sin `Range`, o uno que se ignora (varios rangos, otra unidad, basura).
    Full,
    /// Un rango dentro del archivo, sin incluir el final.
    Partial(Range<u64>),
    /// Bien escrito pero fuera del archivo: 416.
    Unsatisfiable,
}

/// Interpreta `Range` para un archivo de `len` bytes.
pub fn parse(header: Option<&str>, len: u64) -> RangeRequest {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
        return RangeRequest::Full;
    };
    // Un archivo vacío no tiene ningún rango posible; se manda completo (0
    // bytes) en vez de un 416 que nadie espera.
    if len == 0 || spec.contains(',') {
        return RangeRequest::Full;
    }
    let Some((start, end)) = spec.trim().split_once('-') else {
        return RangeRequest::Full;
    };
    match (parse_num(start), parse_num(end)) {
        // `-n`: los últimos n bytes.
        (None, Some(Ok(n))) if start.is_empty() => {
            if n == 0 {
                RangeRequest::Unsatisfiable
            } else {
                RangeRequest::Partial(len.saturating_sub(n)..len)
            }
        }
        // `a-`: desde a hasta el final.
        (Some(Ok(a)), None) if end.is_empty() => partial(a, len, len),
        // `a-b`: b incluido; si se pasa del archivo, se recorta.
        (Some(Ok(a)), Some(Ok(b))) if a <= b => partial(a, b.saturating_add(1).min(len), len),
        _ => RangeRequest::Full,
    }
}

fn partial(start: u64, end: u64, len: u64) -> RangeRequest {
    if start >= len {
        RangeRequest::Unsatisfiable
    } else {
        RangeRequest::Partial(start..end)
    }
}

/// `None` si está vacío; `Some(Err)` si no es un número de solo dígitos.
fn parse_num(s: &str) -> Option<Result<u64, ()>> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Err(()));
    }
    Some(s.parse().map_err(|_| ()))
}

#[cfg(test)]
mod tests {
    use super::RangeRequest::*;
    use super::*;

    #[test]
    fn rangos() {
        let len = 100;
        for (header, expected) in [
            (None, Full),
            (Some("bytes=0-9"), Partial(0..10)),
            (Some("bytes=10-10"), Partial(10..11)),
            (Some(" bytes=0-9 "), Partial(0..10)),
            (Some("bytes=90-"), Partial(90..100)),
            (Some("bytes=0-"), Partial(0..100)),
            (Some("bytes=-10"), Partial(90..100)),
            (Some("bytes=-500"), Partial(0..100)),
            (Some("bytes=50-500"), Partial(50..100)),
            (Some("bytes=99-99"), Partial(99..100)),
            (Some("bytes=-0"), Unsatisfiable),
            (Some("bytes=100-"), Unsatisfiable),
            (Some("bytes=100-200"), Unsatisfiable),
            (Some("bytes=9-0"), Full),
            (Some("bytes=0-9,20-29"), Full),
            (Some("items=0-9"), Full),
            (Some("bytes=-"), Full),
            (Some("bytes=a-b"), Full),
            (Some("bytes=+1-2"), Full),
            (Some("bytes=0x1-2"), Full),
            (Some("bytes=99999999999999999999-"), Full),
            (Some("bytes="), Full),
            (Some("basura"), Full),
        ] {
            assert_eq!(parse(header, len), expected, "{header:?}");
        }
    }

    #[test]
    fn archivo_vacio_se_manda_completo() {
        assert_eq!(parse(Some("bytes=0-0"), 0), Full);
        assert_eq!(parse(Some("bytes=-1"), 0), Full);
    }
}
