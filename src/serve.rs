//! El lado público: `GET`/`HEAD` de los archivos de un sitio. Todo lo que
//! decide la respuesta (404, 308, 304, 206/416 y encabezados) sale de la fila de
//! `files`; MinIO solo se abre para mandar los bytes de un `GET`.

use std::ops::Range;

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};

use crate::{
    content_type,
    error::{AppError, AppResult},
    files::{self, FileMeta},
    host::ResolvedSite,
    path::SafePath,
    range::{self, RangeRequest},
    site::Site,
    store::ObjectKey,
    AppState,
};

const INDEX: &str = "index.html";
const CACHE_HTML: &str = "no-cache";
const CACHE_LONG: &str = "public, max-age=31536000, immutable";

/// Qué archivo pide una URL.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    /// `/` o `/x/`: el `index.html` de la carpeta, nunca un listado.
    Dir(SafePath),
    /// `/x`: el archivo `x`. Si no existe pero `x/index.html` sí, es la carpeta
    /// pedida sin la barra final (`index` es `None` si no cabe en los límites).
    File {
        path: SafePath,
        index: Option<SafePath>,
    },
}

/// La ruta de la URL, todavía codificada, a un [`Target`]. `None` si no es una
/// ruta válida (se responde 404, sin decir por qué).
pub fn target(raw_path: &str) -> Option<Target> {
    let rest = raw_path.strip_prefix('/')?;
    if rest.is_empty() {
        return SafePath::new(INDEX).ok().map(Target::Dir);
    }
    if let Some(dir) = rest.strip_suffix('/') {
        let dir = SafePath::from_encoded(dir).ok()?;
        return dir.join(INDEX).ok().map(Target::Dir);
    }
    let path = SafePath::from_encoded(rest).ok()?;
    let index = path.join(INDEX).ok();
    Some(Target::File { path, index })
}

/// Cómo se responde a un archivo que existe, según los headers condicionales.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    NotModified,
    Full,
    Partial(Range<u64>),
    Unsatisfiable,
}

/// `If-None-Match` primero (304); después `Range`, que solo vale si no hay
/// `If-Range` o si trae el mismo ETag.
pub fn plan(headers: &HeaderMap, etag: &str, len: u64) -> Plan {
    let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
    if header(header::IF_NONE_MATCH).is_some_and(|v| etag_matches(v, etag)) {
        return Plan::NotModified;
    }
    // Sin `Last-Modified` no hay fechas que comparar: un `If-Range` con fecha
    // cuenta como distinto y se manda el archivo completo.
    if header(header::IF_RANGE).is_some_and(|v| v.trim() != etag) {
        return Plan::Full;
    }
    match range::parse(header(header::RANGE), len) {
        RangeRequest::Full => Plan::Full,
        RangeRequest::Partial(r) => Plan::Partial(r),
        RangeRequest::Unsatisfiable => Plan::Unsatisfiable,
    }
}

/// `If-None-Match` usa comparación débil: `W/"x"` coincide con `"x"`.
pub fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    let value = if_none_match.trim();
    value == "*"
        || value.split(',').any(|candidate| {
            let candidate = candidate.trim();
            candidate.strip_prefix("W/").unwrap_or(candidate) == etag
        })
}

pub fn cache_control(content_type: &str) -> &'static str {
    if content_type::is_html(content_type) {
        CACHE_HTML
    } else {
        CACHE_LONG
    }
}

/// Atiende todo lo que no es una ruta propia del servicio.
pub async fn site_file(
    State(state): State<AppState>,
    method: Method,
    site: Result<ResolvedSite, AppError>,
    uri: Uri,
    headers: HeaderMap,
) -> AppResult<Response> {
    if method != Method::GET && method != Method::HEAD {
        return Err(AppError::MethodNotAllowed { allow: "GET, HEAD" });
    }
    let ResolvedSite(site) = site?;
    let target = target(uri.path()).ok_or(AppError::NotFound)?;

    let (path, index) = match &target {
        Target::Dir(index) => (index, None),
        Target::File { path, index } => (path, index.as_ref()),
    };
    let candidates: Vec<&SafePath> = std::iter::once(path).chain(index).collect();
    let found = files::find(&state.pool, &site.name, &candidates).await?;
    let get = |p: &SafePath| found.iter().find(|f| f.path == p.as_str());

    if let Some(meta) = get(path) {
        return respond(&state, &site, meta, &method, &headers).await;
    }
    if index.is_some_and(|i| get(i).is_some()) {
        return Ok(redirect_to_dir(&uri));
    }
    Err(AppError::NotFound)
}

/// `/x` → `/x/` cuando `x` es una carpeta con `index.html`; si no, las rutas
/// relativas de la página (`a2/modelo.json`) se resolverían contra la carpeta
/// de arriba. El `Location` es solo la ruta, la misma que llegó (ya validada,
/// así que empieza con `/` y un segmento no vacío: nunca `//otro-host`).
fn redirect_to_dir(uri: &Uri) -> Response {
    let mut location = format!("{}/", uri.path());
    if let Some(query) = uri.query() {
        location.push('?');
        location.push_str(query);
    }
    let mut res = StatusCode::PERMANENT_REDIRECT.into_response();
    let headers = res.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&location) {
        headers.insert(header::LOCATION, value);
    }
    // Cloudflare guarda los redirects: si después se sube un archivo `x`, un
    // 308 guardado lo taparía.
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn respond(
    state: &AppState,
    site: &Site,
    meta: &FileMeta,
    method: &Method,
    req_headers: &HeaderMap,
) -> AppResult<Response> {
    let len = u64::try_from(meta.size_bytes)
        .map_err(|_| internal(site, meta, "tamaño negativo en la BD"))?;
    let etag = format!("\"{}\"", meta.sha256);
    let mut headers = file_headers(meta, &etag).map_err(|e| internal(site, meta, e))?;

    let (status, range) = match plan(req_headers, &etag, len) {
        Plan::NotModified => {
            return Ok((StatusCode::NOT_MODIFIED, headers).into_response());
        }
        Plan::Unsatisfiable => return Ok(unsatisfiable(len)),
        Plan::Full => (StatusCode::OK, None),
        Plan::Partial(r) => {
            let content_range = format!("bytes {}-{}/{len}", r.start, r.end - 1);
            headers.insert(header::CONTENT_RANGE, header_value(&content_range));
            (StatusCode::PARTIAL_CONTENT, Some(r))
        }
    };
    let body_len = range.as_ref().map_or(len, |r| r.end - r.start);
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(body_len));

    // `HEAD` responde todo con la fila, sin abrir el objeto.
    if method == Method::HEAD {
        return Ok((status, headers).into_response());
    }
    let key = object_key(site, meta)?;
    let stream = state
        .store
        .get(&key, range)
        .await
        .map_err(|e| internal(site, meta, format!("no se pudo leer el objeto: {e}")))?;
    // El stream de MinIO pasa directo al cuerpo, sin juntarlo en memoria.
    Ok((status, headers, Body::from_stream(stream)).into_response())
}

fn file_headers(meta: &FileMeta, etag: &str) -> Result<HeaderMap, String> {
    let content_type = HeaderValue::from_str(&meta.content_type)
        .map_err(|_| format!("Content-Type inválido en la BD: {:?}", meta.content_type))?;
    let etag = HeaderValue::from_str(etag)
        .map_err(|_| format!("sha256 inválido en la BD: {:?}", meta.sha256))?;
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, content_type);
    headers.insert(header::ETAG, etag);
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control(&meta.content_type)),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    Ok(headers)
}

/// La clave sale de la BD, pero igual se revisa que sea del prefijo del sitio:
/// una fila mal escrita nunca debe servir el archivo de otro sitio.
fn object_key(site: &Site, meta: &FileMeta) -> AppResult<ObjectKey> {
    let in_prefix = meta
        .object_key
        .strip_prefix(&site.name)
        .is_some_and(|rest| rest.starts_with('/'));
    if !in_prefix {
        return Err(internal(site, meta, "clave fuera del prefijo del sitio"));
    }
    ObjectKey::new(meta.object_key.as_str()).map_err(|e| internal(site, meta, e))
}

fn unsatisfiable(len: u64) -> Response {
    let mut res = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_RANGE,
        header_value(&format!("bytes */{len}")),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// Para valores armados aquí solo con números (`Content-Range`).
fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn internal(site: &Site, meta: &FileMeta, detail: impl std::fmt::Display) -> AppError {
    AppError::Internal(format!("sitio {}, ruta {}: {detail}", site.name, meta.path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(p: &str) -> SafePath {
        SafePath::new(p).unwrap()
    }

    #[test]
    fn de_url_a_archivo() {
        assert_eq!(target("/"), Some(Target::Dir(path("index.html"))));
        assert_eq!(
            target("/cocinas/k3x9/"),
            Some(Target::Dir(path("cocinas/k3x9/index.html")))
        );
        assert_eq!(
            target("/cocinas/k3x9"),
            Some(Target::File {
                path: path("cocinas/k3x9"),
                index: Some(path("cocinas/k3x9/index.html")),
            })
        );
        assert_eq!(
            target("/%41.html"),
            Some(Target::File {
                path: path("A.html"),
                index: Some(path("A.html/index.html")),
            })
        );
        // Una ruta en el límite de segmentos no tiene `index.html` posible.
        let full = format!("/{}", vec!["a"; 32].join("/"));
        assert!(matches!(
            target(&full),
            Some(Target::File { index: None, .. })
        ));

        for bad in [
            "",
            "//",
            "//evil.com",
            "/\\evil.com",
            "/%5Cevil.com",
            "/%2F%2Fevil.com",
            "/%2fevil.com",
            "/a//",
            "/a//b",
            "/../x",
            "/%2e%2e/x",
            "/_api/x",
            "/_buzon/",
            "/healthz/x",
        ] {
            assert_eq!(target(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn compara_etags() {
        let etag = "\"abc\"";
        assert!(etag_matches("\"abc\"", etag));
        assert!(etag_matches("*", etag));
        assert!(etag_matches(" \"x\", \"abc\" ", etag));
        assert!(etag_matches("W/\"abc\"", etag));
        assert!(!etag_matches("\"abcd\"", etag));
        assert!(!etag_matches("abc", etag));
        assert!(!etag_matches("", etag));
    }

    #[test]
    fn decide_la_respuesta() {
        let etag = "\"abc\"";
        let with = |pairs: &[(header::HeaderName, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.insert(k.clone(), HeaderValue::from_str(v).unwrap());
            }
            plan(&h, etag, 100)
        };
        assert_eq!(with(&[]), Plan::Full);
        assert_eq!(with(&[(header::IF_NONE_MATCH, etag)]), Plan::NotModified);
        // 304 gana sobre Range.
        assert_eq!(
            with(&[(header::IF_NONE_MATCH, etag), (header::RANGE, "bytes=0-9")]),
            Plan::NotModified
        );
        assert_eq!(with(&[(header::RANGE, "bytes=0-9")]), Plan::Partial(0..10));
        assert_eq!(with(&[(header::RANGE, "bytes=200-")]), Plan::Unsatisfiable);
        assert_eq!(
            with(&[(header::RANGE, "bytes=0-9"), (header::IF_RANGE, etag)]),
            Plan::Partial(0..10)
        );
        assert_eq!(
            with(&[(header::RANGE, "bytes=0-9"), (header::IF_RANGE, "\"otro\"")]),
            Plan::Full
        );
        // `If-Range` es comparación fuerte y no acepta fechas.
        assert_eq!(
            with(&[
                (header::RANGE, "bytes=0-9"),
                (header::IF_RANGE, "W/\"abc\"")
            ]),
            Plan::Full
        );
        assert_eq!(
            with(&[
                (header::RANGE, "bytes=0-9"),
                (header::IF_RANGE, "Mon, 07 Dec 2026 08:00:00 GMT")
            ]),
            Plan::Full
        );
    }

    #[test]
    fn cache_por_tipo() {
        assert_eq!(cache_control("text/html; charset=utf-8"), CACHE_HTML);
        assert_eq!(cache_control("application/octet-stream"), CACHE_LONG);
        assert_eq!(cache_control("image/jpeg"), CACHE_LONG);
    }
}
