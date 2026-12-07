//! Qué es una foto según sus primeros bytes. La extensión y el tipo que manda
//! el navegador no cuentan: el tipo que se guarda (y con el que se sirve) es
//! el detectado.

/// Bytes que hacen falta para decidir.
pub const NEEDED: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageType {
    Jpeg,
    Png,
    Webp,
}

impl ImageType {
    pub fn content_type(self) -> &'static str {
        match self {
            ImageType::Jpeg => "image/jpeg",
            ImageType::Png => "image/png",
            ImageType::Webp => "image/webp",
        }
    }
}

/// JPEG, PNG o WebP, o `None` si es otra cosa (también GIF, HEIC o algo
/// demasiado corto).
pub fn detect(head: &[u8]) -> Option<ImageType> {
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageType::Jpeg)
    } else if head.starts_with(PNG) {
        Some(ImageType::Png)
    } else if head.len() >= NEEDED && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some(ImageType::Webp)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconoce_las_tres() {
        assert_eq!(detect(b"\xFF\xD8\xFF\xE0\0\x10JFIF"), Some(ImageType::Jpeg));
        assert_eq!(
            detect(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"),
            Some(ImageType::Png)
        );
        assert_eq!(detect(b"RIFF\x24\0\0\0WEBPVP8 "), Some(ImageType::Webp));
        assert_eq!(ImageType::Webp.content_type(), "image/webp");
    }

    #[test]
    fn rechaza_lo_demas() {
        for bad in [
            &b""[..],
            b"\xFF\xD8",
            b"\x89PNG\r\n",
            b"RIFF\x24\0\0\0WEB",
            b"RIFF\x24\0\0\0WAVEfmt ",
            b"GIF89a\x01\0\x01\0",
            // HEIC: se convierte a JPG en el navegador antes de mandar.
            b"\0\0\0\x18ftypheic\0\0\0\0",
            b"<html><script>",
            // Texto con nombre `.jpg`: el nombre no importa.
            b"esto no es una foto",
        ] {
            assert_eq!(detect(bad), None, "{bad:?}");
        }
    }
}
