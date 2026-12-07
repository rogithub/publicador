//! Rutas de archivos dentro de un sitio. Toda ruta que viene de afuera (URL
//! pública o API) pasa por [`SafePath`] antes de tocar la BD o el bucket.

use std::fmt;

use percent_encoding::percent_decode_str;

const MAX_SEGMENT_LEN: usize = 255;
const MAX_PATH_LEN: usize = 1024;
const MAX_SEGMENTS: usize = 32;

/// Primeros segmentos que no pueden ser de un sitio porque los usa el
/// servicio. Todo lo que empieza con `_` (`_api`, `_buzon`) también se
/// reserva.
const RESERVED: [&str; 2] = ["healthz", "readyz"];

/// Una ruta relativa ya validada: segmentos de `[A-Za-z0-9._~-]` separados por
/// `/`, sin `.` ni `..`, sin segmentos vacíos y dentro de los límites. Solo se
/// construye validada, así que nadie más tiene que revisarla.
#[derive(Clone, PartialEq, Eq)]
pub struct SafePath(String);

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("ruta vacía")]
    Empty,
    #[error("codificación % inválida")]
    BadEncoding,
    #[error("segmento vacío, '.' o '..'")]
    BadSegment,
    #[error("carácter no permitido en la ruta")]
    BadChar,
    #[error("ruta demasiado larga")]
    TooLong,
    #[error("ruta reservada")]
    Reserved,
    #[error("una carpeta debe terminar en '/'")]
    NotFolder,
}

impl SafePath {
    /// Valida una ruta tal como llega en la URL (sin la `/` inicial).
    ///
    /// Se parte por `/` **antes** de decodificar: así un `%2F` decodificado
    /// queda dentro de su segmento y se rechaza como carácter, en vez de
    /// convertirse en un separador. Cada segmento se decodifica una sola vez;
    /// si después queda un `%` (`%252e`), se rechaza.
    pub fn from_encoded(raw: &str) -> Result<Self, PathError> {
        let segments = raw
            .split('/')
            .map(decode_segment)
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_segments(&segments)
    }

    /// Valida una ruta ya decodificada.
    pub fn new(path: &str) -> Result<Self, PathError> {
        let segments: Vec<&str> = path.split('/').collect();
        Self::from_segments(&segments)
    }

    /// `self/name`, validado de nuevo (puede pasarse de los límites).
    pub fn join(&self, name: &str) -> Result<Self, PathError> {
        Self::new(&format!("{}/{name}", self.0))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn from_segments<S: AsRef<str>>(segments: &[S]) -> Result<Self, PathError> {
        let first = segments.first().map(AsRef::as_ref).unwrap_or_default();
        if segments.len() == 1 && first.is_empty() {
            return Err(PathError::Empty);
        }
        if segments.len() > MAX_SEGMENTS {
            return Err(PathError::TooLong);
        }
        for seg in segments {
            validate_segment(seg.as_ref())?;
        }
        if first.starts_with('_') || RESERVED.contains(&first) {
            return Err(PathError::Reserved);
        }
        let path = segments
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>()
            .join("/");
        if path.len() > MAX_PATH_LEN {
            return Err(PathError::TooLong);
        }
        Ok(Self(path))
    }
}

/// Una carpeta del sitio (`cocinas/k3x9/`), o la raíz. Se usa para listar y
/// borrar por prefijo.
#[derive(Clone, PartialEq, Eq)]
pub struct SafePrefix(Option<SafePath>);

impl SafePrefix {
    /// Todo el sitio. Solo para listar: borrar la raíz no se permite.
    pub fn root() -> Self {
        Self(None)
    }

    /// Una carpeta tal como llega en la URL: termina en `/`.
    pub fn from_encoded(raw: &str) -> Result<Self, PathError> {
        let dir = raw.strip_suffix('/').ok_or(PathError::NotFolder)?;
        SafePath::from_encoded(dir).map(|p| Self(Some(p)))
    }

    /// Una carpeta ya decodificada (de un parámetro de query); vacío es la
    /// raíz.
    pub fn new(prefix: &str) -> Result<Self, PathError> {
        if prefix.is_empty() {
            return Ok(Self::root());
        }
        let dir = prefix.strip_suffix('/').ok_or(PathError::NotFolder)?;
        SafePath::new(dir).map(|p| Self(Some(p)))
    }

    pub fn is_root(&self) -> bool {
        self.0.is_none()
    }

    /// `cocinas/k3x9/`, o vacío para la raíz.
    pub fn as_string(&self) -> String {
        self.0
            .as_ref()
            .map_or_else(String::new, |p| format!("{p}/"))
    }

    /// El primer texto que ya no está dentro de la carpeta, en orden de bytes
    /// (`COLLATE "C"`): la `/` final cambiada por `0`, el byte siguiente. Así
    /// `path >= prefijo AND path < fin` es un rango de la llave primaria, y
    /// `cocinas/a/` no incluye `cocinas/ab/`. `None` para la raíz.
    pub fn range_end(&self) -> Option<String> {
        self.0.as_ref().map(|p| format!("{p}0"))
    }
}

impl fmt::Debug for SafePrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SafePrefix({})", self.as_string())
    }
}

fn decode_segment(raw: &str) -> Result<String, PathError> {
    let decoded = percent_decode_str(raw)
        .decode_utf8()
        .map_err(|_| PathError::BadEncoding)?;
    // Un `%` que sobrevive a la decodificación es un intento de doble
    // codificación (`%252e`) o un `%` suelto: no hay rutas legítimas así.
    if decoded.contains('%') {
        return Err(PathError::BadEncoding);
    }
    Ok(decoded.into_owned())
}

fn validate_segment(seg: &str) -> Result<(), PathError> {
    if seg.is_empty() || seg == "." || seg == ".." {
        return Err(PathError::BadSegment);
    }
    if seg.len() > MAX_SEGMENT_LEN {
        return Err(PathError::TooLong);
    }
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-');
    if !seg.bytes().all(allowed) {
        return Err(PathError::BadChar);
    }
    Ok(())
}

impl fmt::Debug for SafePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SafePath({})", self.0)
    }
}

impl fmt::Display for SafePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acepta_rutas_validas() {
        for (raw, expected) in [
            (
                "cocinas/k3x9a2m7qp/a2/modelo.bin",
                "cocinas/k3x9a2m7qp/a2/modelo.bin",
            ),
            ("index.html", "index.html"),
            ("~a", "~a"),
            ("a.b-c_d", "a.b-c_d"),
            ("a/_privado", "a/_privado"),
            // Dotfiles: solo `.` y `..` están prohibidos.
            (".well-known/x", ".well-known/x"),
            (".algo", ".algo"),
            ("...", "..."),
            // Un carácter válido codificado se acepta ya decodificado.
            ("%41.html", "A.html"),
            ("a%2Db", "a-b"),
        ] {
            assert_eq!(
                SafePath::from_encoded(raw).map(|p| p.to_string()),
                Ok(expected.to_string()),
                "{raw}"
            );
        }
        let max_segment = "a".repeat(MAX_SEGMENT_LEN);
        assert!(SafePath::from_encoded(&max_segment).is_ok());
        let max_segments = vec!["a"; MAX_SEGMENTS].join("/");
        assert!(SafePath::from_encoded(&max_segments).is_ok());
    }

    #[test]
    fn rechaza_rutas_peligrosas() {
        use PathError::*;
        for (raw, err) in [
            ("", Empty),
            ("..", BadSegment),
            (".", BadSegment),
            ("a/../b", BadSegment),
            ("a/./b", BadSegment),
            ("a//b", BadSegment),
            ("/a", BadSegment),
            ("a/", BadSegment),
            ("/", BadSegment),
            ("a\\b", BadChar),
            ("\\evil.com", BadChar),
            ("%2e%2e", BadSegment),
            ("%2E%2e/x", BadSegment),
            ("a/%2e/b", BadSegment),
            ("a%2Fb", BadChar),
            ("a%2fb", BadChar),
            ("%2F%2Fevil.com", BadChar),
            ("a%5cb", BadChar),
            ("%5Cevil.com", BadChar),
            ("%00", BadChar),
            ("a%0Ab", BadChar),
            ("a\u{7}b", BadChar),
            ("a\u{7f}b", BadChar),
            ("%252e%252e", BadEncoding),
            ("%25", BadEncoding),
            ("%", BadEncoding),
            ("%zz", BadEncoding),
            ("a%2", BadEncoding),
            ("%FF", BadEncoding),
            ("%C3%B1", BadChar),
            ("ñ", BadChar),
            ("a b", BadChar),
            ("a%20b", BadChar),
            ("a+b", BadChar),
            ("a@1", BadChar),
            ("a:b", BadChar),
            ("a?b", BadChar),
            ("_api/x", Reserved),
            ("_buzon", Reserved),
            ("%5Fapi/archivos", Reserved),
            ("_", Reserved),
            ("healthz", Reserved),
            ("readyz/x", Reserved),
        ] {
            assert_eq!(SafePath::from_encoded(raw), Err(err), "{raw:?}");
        }

        let long_segment = "a".repeat(MAX_SEGMENT_LEN + 1);
        assert_eq!(
            SafePath::from_encoded(&long_segment),
            Err(PathError::TooLong)
        );
        let long_path = vec!["a".repeat(200); 6].join("/"); // 1205 bytes
        assert_eq!(SafePath::from_encoded(&long_path), Err(PathError::TooLong));
        // Justo en el límite y un byte después, con segmentos cortos.
        let base = vec!["b".repeat(200); 5].join("/"); // 1004 bytes
        let path_1024 = format!("{base}/{}", "c".repeat(19));
        assert_eq!(path_1024.len(), MAX_PATH_LEN);
        assert!(SafePath::from_encoded(&path_1024).is_ok());
        assert_eq!(
            SafePath::from_encoded(&format!("{path_1024}c")),
            Err(PathError::TooLong)
        );
        let many = vec!["a"; MAX_SEGMENTS + 1].join("/");
        assert_eq!(SafePath::from_encoded(&many), Err(PathError::TooLong));
    }

    #[test]
    fn carpetas() {
        let p = SafePrefix::from_encoded("cocinas/k3x9/").unwrap();
        assert_eq!(p.as_string(), "cocinas/k3x9/");
        assert_eq!(p.range_end().as_deref(), Some("cocinas/k3x90"));
        assert!(!p.is_root());
        assert_eq!(
            SafePrefix::from_encoded("cocinas/%6B3x9/")
                .unwrap()
                .as_string(),
            "cocinas/k3x9/"
        );

        let root = SafePrefix::new("").unwrap();
        assert!(root.is_root());
        assert_eq!(root.as_string(), "");
        assert_eq!(root.range_end(), None);
        assert_eq!(SafePrefix::new("t/").unwrap().as_string(), "t/");

        for (raw, err) in [
            ("", PathError::NotFolder),
            ("cocinas", PathError::NotFolder),
            ("/", PathError::Empty),
            ("a//", PathError::BadSegment),
            ("../", PathError::BadSegment),
            ("%2e%2e/", PathError::BadSegment),
            ("_api/", PathError::Reserved),
        ] {
            assert_eq!(SafePrefix::from_encoded(raw), Err(err), "{raw:?}");
        }
        assert_eq!(SafePrefix::new("a"), Err(PathError::NotFolder));
        assert_eq!(SafePrefix::new("a/../"), Err(PathError::BadSegment));
        assert_eq!(SafePrefix::new("/"), Err(PathError::Empty));
    }

    #[test]
    fn el_rango_de_la_carpeta_es_exacto() {
        // Lo que Postgres compara con COLLATE "C" es el orden de bytes, igual
        // que `str` en Rust.
        let p = SafePrefix::new("cocinas/a/").unwrap();
        let (start, end) = (p.as_string(), p.range_end().unwrap());
        let inside = |s: &str| s >= start.as_str() && s < end.as_str();
        for yes in ["cocinas/a/x", "cocinas/a/~", "cocinas/a/b/c", "cocinas/a/."] {
            assert!(inside(yes), "{yes}");
        }
        for no in [
            "cocinas/a",
            "cocinas/ab/x",
            "cocinas/a-b/x",
            "cocinas/a.b",
            "cocinas/a0",
        ] {
            assert!(!inside(no), "{no}");
        }
    }

    #[test]
    fn join_revalida() {
        let dir = SafePath::new("cocinas/k3x9").unwrap();
        assert_eq!(
            dir.join("index.html").unwrap().as_str(),
            "cocinas/k3x9/index.html"
        );
        assert_eq!(dir.join(".."), Err(PathError::BadSegment));

        let full = SafePath::new(&vec!["a"; MAX_SEGMENTS].join("/")).unwrap();
        assert_eq!(full.join("index.html"), Err(PathError::TooLong));
        let long = SafePath::new(&vec!["b".repeat(255); 4].join("/")).unwrap();
        assert_eq!(long.as_str().len(), 1023);
        assert_eq!(long.join("index.html"), Err(PathError::TooLong));
    }
}
