//! El `Content-Type` con que se guarda y se sirve cada archivo.

use crate::path::SafePath;

const OCTET_STREAM: &str = "application/octet-stream";

/// Tipos que no dicen nada del archivo. `application/x-www-form-urlencoded` es
/// lo que manda `curl --data-binary` si no se pone `-H "Content-Type: …"`.
const GENERIC: [&str; 3] = [
    "application/octet-stream",
    "binary/octet-stream",
    "application/x-www-form-urlencoded",
];

/// Más largo que esto no es un tipo de verdad.
const MAX_LEN: usize = 200;

/// El tipo declarado en la subida si es específico y bien formado; si falta,
/// es genérico o es basura, el de la extensión de la ruta. Lo que devuelve
/// siempre sirve como valor de header (si no, el GET respondería 500).
pub fn resolve(declared: Option<&str>, path: &SafePath) -> String {
    match declared.map(str::trim) {
        Some(t) if is_well_formed(t) && !is_generic(t) => t.to_string(),
        _ => by_extension(path).to_string(),
    }
}

/// ASCII visible (con espacios), hasta 200 bytes y `tipo/subtipo` con tokens
/// de HTTP; los parámetros después de `;` solo se revisan como ASCII visible.
fn is_well_formed(content_type: &str) -> bool {
    let printable = content_type
        .bytes()
        .all(|b| b == b' ' || b.is_ascii_graphic());
    let Some((kind, subtype)) = essence(content_type).split_once('/') else {
        return false;
    };
    content_type.len() <= MAX_LEN && printable && is_token(kind) && is_token(subtype)
}

/// `token` de RFC 9110: sin espacios, `/`, `;` ni otros separadores.
fn is_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Los HTML nunca se guardan en caché (cada visita ve el último avance).
pub fn is_html(content_type: &str) -> bool {
    essence(content_type).eq_ignore_ascii_case("text/html")
}

/// `text/html; charset=utf-8` → `text/html`.
fn essence(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or_default().trim()
}

fn is_generic(content_type: &str) -> bool {
    let essence = essence(content_type);
    GENERIC.iter().any(|g| g.eq_ignore_ascii_case(essence))
}

fn by_extension(path: &SafePath) -> &'static str {
    let name = path.as_str().rsplit('/').next().unwrap_or_default();
    let Some((_, ext)) = name.rsplit_once('.') else {
        return OCTET_STREAM;
    };
    match ext.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "avif" => "image/avif",
        "glb" => "model/gltf-binary",
        "gltf" => "model/gltf+json",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        // `bin` (buffers de glTF) y todo lo desconocido.
        _ => OCTET_STREAM,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(p: &str) -> SafePath {
        SafePath::new(p).unwrap()
    }

    #[test]
    fn respeta_el_tipo_especifico() {
        assert_eq!(
            resolve(Some("model/gltf+json"), &path("a/modelo.json")),
            "model/gltf+json"
        );
        assert_eq!(resolve(Some(" image/png "), &path("a/x.bin")), "image/png");
    }

    #[test]
    fn deduce_si_falta_o_es_generico() {
        for declared in [
            None,
            Some(""),
            Some("application/octet-stream"),
            Some("binary/octet-stream"),
            Some("application/x-www-form-urlencoded"),
            Some("Application/X-WWW-Form-Urlencoded; charset=utf-8"),
        ] {
            assert_eq!(
                resolve(declared, &path("cocinas/a/index.html")),
                "text/html; charset=utf-8",
                "{declared:?}"
            );
        }
        assert_eq!(resolve(None, &path("a/FOTO.JPG")), "image/jpeg");
        assert_eq!(resolve(None, &path("a/modelo.glb")), "model/gltf-binary");
        assert_eq!(resolve(None, &path("a/modelo.bin")), OCTET_STREAM);
        assert_eq!(resolve(None, &path("a/x.desconocida")), OCTET_STREAM);
        assert_eq!(resolve(None, &path("a/sin-extension")), OCTET_STREAM);
        assert_eq!(resolve(None, &path(".well-known/x")), OCTET_STREAM);
    }

    #[test]
    fn ignora_tipos_mal_formados() {
        let long = format!("application/{}", "x".repeat(MAX_LEN));
        for bad in [
            "texto",
            "a/",
            "/b",
            "a/b/c",
            "text/html\u{7}",
            "text/html\r\nX-Malo: 1",
            "text/htmlñ",
            "imagen/pñg",
            "text /html",
            long.as_str(),
        ] {
            assert_eq!(resolve(Some(bad), &path("a/x.png")), "image/png", "{bad:?}");
        }
        // Con parámetros sigue valiendo.
        assert_eq!(
            resolve(Some("text/plain; charset=utf-8"), &path("a/x.bin")),
            "text/plain; charset=utf-8"
        );
        let max = format!("application/{}", "x".repeat(MAX_LEN - 12));
        assert_eq!(max.len(), MAX_LEN);
        assert_eq!(resolve(Some(&max), &path("a/x.png")), max);
    }

    #[test]
    fn reconoce_html() {
        assert!(is_html("text/html"));
        assert!(is_html("text/html; charset=utf-8"));
        assert!(is_html("Text/HTML ;charset=utf-8"));
        assert!(!is_html("text/plain"));
        assert!(!is_html("application/xhtml+xml"));
    }
}
