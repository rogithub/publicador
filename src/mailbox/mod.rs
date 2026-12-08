//! Buzón: los visitantes de un sitio mandan mensajes con fotos sin iniciar
//! sesión ([`submit`]) y el dueño los lee con la llave del sitio ([`read`]).
//!
//! El texto, el nombre, los datos y el hilo vienen de desconocidos: se
//! guardan tal cual (sin caracteres de control) y quien los muestre debe
//! tratarlos como texto, nunca como HTML.

pub mod config;
pub mod db;
pub mod magic;
pub mod read;
pub mod retention;
pub mod submit;

use std::fmt;

use crate::{error::AppError, mailbox::config::Mailbox, site::Site};

/// Prefijo de las fotos en el bucket: `_buzon/<sitio>/<buzon>/<hilo>/<id>`.
/// Los sitios no pueden empezar con `_`, así que nunca choca con sus archivos.
pub const PHOTOS_PREFIX: &str = "_buzon";

/// Donde van las fotos de un buzón: `_buzon/<sitio>/<buzon>/`.
pub fn photos_prefix(site: &str, mailbox: &str) -> String {
    format!("{PHOTOS_PREFIX}/{site}/{mailbox}/")
}

pub const MAX_TEXT_CHARS: usize = 4000;
pub const MAX_NAME_CHARS: usize = 100;
pub const MAX_DATA_BYTES: usize = 16 * 1024;
pub const MAX_PHOTOS: usize = 5;
pub const MAX_PHOTO_BYTES: u64 = 5 * 1024 * 1024;
const MAX_THREAD_LEN: usize = 64;

/// El hilo de una conversación. Lo elige quien manda (p. ej. el código de
/// una cotización): agrupa mensajes, no prueba nada. Un solo segmento de
/// `[A-Za-z0-9._~-]`, sin `.` ni `..`, de hasta 64 bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct Thread(String);

impl Thread {
    pub fn new(raw: &str) -> Result<Self, AppError> {
        let valid = !raw.is_empty()
            && raw.len() <= MAX_THREAD_LEN
            && raw != "."
            && raw != ".."
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-'));
        if valid {
            Ok(Self(raw.to_string()))
        } else {
            Err(AppError::BadRequest(format!(
                "hilo inválido (letras, números, '.', '_', '~' y '-', hasta {MAX_THREAD_LEN})"
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Thread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Thread({})", self.0)
    }
}

impl fmt::Display for Thread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// El buzón `name` del sitio, o 404: el de otro sitio no existe aquí.
pub fn find<'a>(site: &'a Site, name: &str) -> Result<&'a Mailbox, AppError> {
    site.mailbox(name).ok_or(AppError::NotFound)
}

/// Quita los caracteres de control salvo `\n` y `\t` (también el `\r` que
/// agrega el navegador al mandar un `<textarea>`), y los espacios de las
/// orillas.
pub fn clean_text(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect::<String>()
        .trim()
        .to_string()
}

/// El texto del mensaje: obligatorio y de hasta [`MAX_TEXT_CHARS`].
pub fn validate_text(raw: &str) -> Result<String, AppError> {
    let text = clean_text(raw);
    if text.is_empty() {
        return Err(AppError::BadRequest("el texto está vacío".into()));
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(AppError::BadRequest(format!(
            "el texto pasa de {MAX_TEXT_CHARS} caracteres"
        )));
    }
    Ok(text)
}

/// El nombre: una sola línea (los caracteres de control se vuelven espacios)
/// de hasta [`MAX_NAME_CHARS`]; vacío es `None`.
pub fn validate_name(raw: &str) -> Result<Option<String>, AppError> {
    let name: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let name = name.trim();
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(AppError::BadRequest(format!(
            "el nombre pasa de {MAX_NAME_CHARS} caracteres"
        )));
    }
    Ok((!name.is_empty()).then(|| name.to_string()))
}

/// `datos`: JSON válido de hasta [`MAX_DATA_BYTES`].
pub fn validate_data(raw: &[u8]) -> Result<serde_json::Value, AppError> {
    if raw.len() > MAX_DATA_BYTES {
        return Err(AppError::BadRequest(format!(
            "'datos' pasa de {} KB",
            MAX_DATA_BYTES / 1024
        )));
    }
    serde_json::from_slice(raw)
        .map_err(|_| AppError::BadRequest("'datos' no es JSON válido".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hilos() {
        for ok in ["k3x9", "COT-2026.12_a~b", &"a".repeat(64), "..."] {
            assert!(Thread::new(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a b",
            "a%2Fb",
            "ñ",
            "a\\b",
            &"a".repeat(65),
        ] {
            assert!(Thread::new(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn texto() {
        assert_eq!(
            validate_text("  hola\r\nmundo\t!\u{7}\u{1b}[31m  ").unwrap(),
            "hola\nmundo\t![31m"
        );
        assert!(validate_text(" \r\n\t ").is_err());
        let max = "ñ".repeat(MAX_TEXT_CHARS);
        assert_eq!(validate_text(&max).unwrap(), max);
        assert!(validate_text(&format!("{max}a")).is_err());
        // Los `\r` de un `<textarea>` no cuentan.
        let lines = "a\r\n".repeat(MAX_TEXT_CHARS / 2);
        assert!(validate_text(&lines).is_ok());
    }

    #[test]
    fn nombre() {
        assert_eq!(
            validate_name(" Ana\nLópez ").unwrap().as_deref(),
            Some("Ana López")
        );
        assert_eq!(validate_name("  ").unwrap(), None);
        assert!(validate_name(&"x".repeat(MAX_NAME_CHARS)).is_ok());
        assert!(validate_name(&"x".repeat(MAX_NAME_CHARS + 1)).is_err());
    }

    #[test]
    fn datos() {
        assert_eq!(
            validate_data(br#"{"modelo":"isla","precio":12}"#).unwrap()["precio"],
            12
        );
        assert!(validate_data(b"{no es json").is_err());
        assert!(validate_data(b"").is_err());
        let big = format!("\"{}\"", "x".repeat(MAX_DATA_BYTES));
        assert!(validate_data(big.as_bytes()).is_err());
        let fits = format!("\"{}\"", "x".repeat(MAX_DATA_BYTES - 2));
        assert!(validate_data(fits.as_bytes()).is_ok());
    }
}
