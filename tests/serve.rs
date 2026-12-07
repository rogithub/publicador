//! Servir sitios (etapa 2), de punta a punta contra el `Router`, con los
//! archivos sembrados directo en la BD y en `MemoryStore`.

#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Arc;

use axum::{
    http::{header, Method, StatusCode},
    Router,
};
use publicador::store::MemoryStore;
use sqlx::PgPool;

use common::{
    fake_sha256, get, seed, seed_row, send, test_app, TestResponse, HOST, HOST_ALIAS, HOST_LANDING,
};

const HTML: &str = "text/html; charset=utf-8";
const BIN: &str = "application/octet-stream";
const CACHE_LONG: &str = "public, max-age=31536000, immutable";

const INDEX: &[u8] = b"<!doctype html><title>cocina</title>";
const MODEL: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";

/// Un sitio `visor` con una cocina publicada y la raíz.
async fn setup(pool: PgPool) -> (Router, Arc<MemoryStore>, PgPool) {
    let store = Arc::new(MemoryStore::new());
    let app = test_app(pool.clone(), Arc::clone(&store)).await;
    for (path, data, tipo) in [
        ("index.html", &b"<p>raiz</p>"[..], HTML),
        ("cocinas/k3x9/index.html", INDEX, HTML),
        ("cocinas/k3x9/a2/modelo.bin", MODEL, BIN),
        ("A.html", b"<p>A</p>", HTML),
        (
            ".well-known/security.txt",
            b"contacto",
            "text/plain; charset=utf-8",
        ),
    ] {
        seed(&pool, &store, "visor", path, data, tipo).await;
    }
    (app, store, pool)
}

fn etag(data: &[u8]) -> String {
    format!("\"{}\"", fake_sha256(data))
}

fn assert_not_found(res: &TestResponse, what: &str) {
    assert_eq!(res.status, StatusCode::NOT_FOUND, "{what}");
    assert_eq!(
        res.header(header::CACHE_CONTROL),
        Some("no-store"),
        "{what}"
    );
    assert_eq!(
        res.header(header::X_CONTENT_TYPE_OPTIONS),
        Some("nosniff"),
        "{what}"
    );
    assert!(res.header(header::LOCATION).is_none(), "{what}");
}

#[sqlx::test]
async fn el_host_decide_el_sitio(pool: PgPool) {
    let (app, store, pool) = setup(pool).await;
    seed(&pool, &store, "landing", "solo-landing.html", b"L", HTML).await;

    for host in [
        HOST,
        HOST_ALIAS,
        "VISOR.Example.com",
        "visor.example.com:443",
        "visor.example.com.",
    ] {
        let res = send(&app, Method::GET, Some(host), "/cocinas/k3x9/", &[]).await;
        assert_eq!(res.status, StatusCode::OK, "{host}");
        assert_eq!(res.body, INDEX, "{host}");
    }

    // Host desconocido, vacío o ausente: 404 como una ruta que no existe.
    for host in [Some("otro.com"), Some(""), None] {
        let res = send(&app, Method::GET, host, "/cocinas/k3x9/", &[]).await;
        assert_not_found(&res, &format!("Host {host:?}"));
    }

    // Cada sitio ve solo lo suyo.
    assert_not_found(&get(&app, "/solo-landing.html").await, "landing por visor");
    let res = send(
        &app,
        Method::GET,
        Some(HOST_LANDING),
        "/solo-landing.html",
        &[],
    )
    .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_not_found(
        &send(&app, Method::GET, Some(HOST_LANDING), "/cocinas/k3x9/", &[]).await,
        "visor por landing",
    );
}

#[sqlx::test]
async fn carpetas_e_index(pool: PgPool) {
    let (app, store, pool) = setup(pool).await;

    let res = get(&app, "/").await;
    assert_eq!(
        (res.status, &res.body[..]),
        (StatusCode::OK, &b"<p>raiz</p>"[..])
    );

    let res = get(&app, "/cocinas/k3x9/").await;
    assert_eq!((res.status, &res.body[..]), (StatusCode::OK, INDEX));

    // Sin la barra: 308 a la carpeta, con el query y relativo al host.
    let res = get(&app, "/cocinas/k3x9").await;
    assert_eq!(res.status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(res.header(header::LOCATION), Some("/cocinas/k3x9/"));
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
    let res = get(&app, "/cocinas/k3x9?a=1&b=2").await;
    assert_eq!(res.header(header::LOCATION), Some("/cocinas/k3x9/?a=1&b=2"));
    // El `Location` usa la ruta cruda tal como llegó.
    let res = get(&app, "/cocinas/%6B3x9").await;
    assert_eq!(res.status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(res.header(header::LOCATION), Some("/cocinas/%6B3x9/"));

    // Una carpeta sin index.html no lista nada.
    assert_not_found(&get(&app, "/cocinas/").await, "carpeta sin index");
    assert_not_found(&get(&app, "/cocinas").await, "carpeta sin index ni barra");
    assert_not_found(&get(&app, "/cocinas/k3x9/a2/").await, "avance sin index");
    assert_not_found(
        &get(&app, "/cocinas/k3x9/a2").await,
        "avance sin index ni barra",
    );

    // Si `x` es un archivo, se sirve aunque también exista `x/index.html`.
    seed(&pool, &store, "visor", "doble", b"archivo", BIN).await;
    seed(&pool, &store, "visor", "doble/index.html", b"carpeta", HTML).await;
    let res = get(&app, "/doble").await;
    assert_eq!(
        (res.status, &res.body[..]),
        (StatusCode::OK, &b"archivo"[..])
    );

    // Dotfiles y caracteres válidos codificados.
    assert_eq!(
        get(&app, "/.well-known/security.txt").await.body,
        "contacto"
    );
    assert_eq!(get(&app, "/%41.html").await.body, "<p>A</p>");
}

#[sqlx::test]
async fn el_query_se_ignora(pool: PgPool) {
    let (app, _, _) = setup(pool).await;
    let res = get(&app, "/cocinas/k3x9/a2/modelo.bin?v=3").await;
    assert_eq!((res.status, &res.body[..]), (StatusCode::OK, MODEL));
    let res = get(&app, "/cocinas/k3x9/?v=3").await;
    assert_eq!((res.status, &res.body[..]), (StatusCode::OK, INDEX));
}

#[sqlx::test]
async fn encabezados(pool: PgPool) {
    let (app, _, _) = setup(pool).await;

    let res = get(&app, "/cocinas/k3x9/").await;
    assert_eq!(res.header(header::CONTENT_TYPE), Some(HTML));
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-cache"));
    assert_eq!(res.header(header::ETAG), Some(etag(INDEX).as_str()));
    assert_eq!(
        res.header(header::CONTENT_LENGTH),
        Some(INDEX.len().to_string().as_str())
    );
    assert_eq!(res.header(header::X_CONTENT_TYPE_OPTIONS), Some("nosniff"));
    assert_eq!(res.header(header::ACCEPT_RANGES), Some("bytes"));

    let res = get(&app, "/cocinas/k3x9/a2/modelo.bin").await;
    assert_eq!(res.header(header::CONTENT_TYPE), Some(BIN));
    assert_eq!(res.header(header::CACHE_CONTROL), Some(CACHE_LONG));
    assert_eq!(res.header(header::X_CONTENT_TYPE_OPTIONS), Some("nosniff"));
}

#[sqlx::test]
async fn if_none_match(pool: PgPool) {
    let (app, _, _) = setup(pool).await;
    let path = "/cocinas/k3x9/a2/modelo.bin";
    let tag = etag(MODEL);
    let weak = format!("W/{tag}");
    let list = format!("\"otro\", {tag}");

    for value in [tag.as_str(), "*", weak.as_str(), list.as_str()] {
        for method in [Method::GET, Method::HEAD] {
            let res = send(
                &app,
                method.clone(),
                Some(HOST),
                path,
                &[(header::IF_NONE_MATCH, value)],
            )
            .await;
            assert_eq!(res.status, StatusCode::NOT_MODIFIED, "{method} {value}");
            assert!(res.body.is_empty());
            assert_eq!(res.header(header::ETAG), Some(tag.as_str()));
            assert_eq!(res.header(header::CACHE_CONTROL), Some(CACHE_LONG));
        }
    }

    let res = send(
        &app,
        Method::GET,
        Some(HOST),
        path,
        &[(header::IF_NONE_MATCH, "\"otro\"")],
    )
    .await;
    assert_eq!((res.status, &res.body[..]), (StatusCode::OK, MODEL));
}

#[sqlx::test]
async fn head_no_abre_el_objeto(pool: PgPool) {
    let (app, store, _) = setup(pool).await;
    store.set_down(true);

    let res = send(
        &app,
        Method::HEAD,
        Some(HOST),
        "/cocinas/k3x9/a2/modelo.bin",
        &[],
    )
    .await;
    assert_eq!(res.status, StatusCode::OK);
    assert!(res.body.is_empty());
    assert_eq!(
        res.header(header::CONTENT_LENGTH),
        Some(MODEL.len().to_string().as_str())
    );
    assert_eq!(res.header(header::ETAG), Some(etag(MODEL).as_str()));

    // El GET sí lo necesita: 500 sin caché.
    let res = get(&app, "/cocinas/k3x9/a2/modelo.bin").await;
    assert_eq!(res.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
}

#[sqlx::test]
async fn rangos(pool: PgPool) {
    let (app, _, _) = setup(pool).await;
    let path = "/cocinas/k3x9/a2/modelo.bin";
    let len = MODEL.len();
    let range = |value: &'static str| (header::RANGE, value);

    let res = send(&app, Method::GET, Some(HOST), path, &[range("bytes=0-9")]).await;
    assert_eq!(res.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&res.body[..], &MODEL[0..10]);
    assert_eq!(
        res.header(header::CONTENT_RANGE),
        Some(format!("bytes 0-9/{len}").as_str())
    );
    assert_eq!(res.header(header::CONTENT_LENGTH), Some("10"));

    let res = send(&app, Method::GET, Some(HOST), path, &[range("bytes=-5")]).await;
    assert_eq!(res.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(&res.body[..], &MODEL[len - 5..]);

    let res = send(&app, Method::GET, Some(HOST), path, &[range("bytes=30-")]).await;
    assert_eq!(&res.body[..], &MODEL[30..]);
    assert_eq!(
        res.header(header::CONTENT_RANGE),
        Some(format!("bytes 30-{}/{len}", len - 1).as_str())
    );

    // HEAD con rango: los encabezados del 206, sin cuerpo.
    let res = send(&app, Method::HEAD, Some(HOST), path, &[range("bytes=0-9")]).await;
    assert_eq!(res.status, StatusCode::PARTIAL_CONTENT);
    assert!(res.body.is_empty());
    assert_eq!(res.header(header::CONTENT_LENGTH), Some("10"));

    let res = send(&app, Method::GET, Some(HOST), path, &[range("bytes=1000-")]).await;
    assert_eq!(res.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        res.header(header::CONTENT_RANGE),
        Some(format!("bytes */{len}").as_str())
    );
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));

    // Varios rangos o un If-Range de otra versión: el archivo completo.
    for headers in [
        vec![range("bytes=0-1,5-6")],
        vec![range("bytes=0-9"), (header::IF_RANGE, "\"otra-version\"")],
    ] {
        let res = send(&app, Method::GET, Some(HOST), path, &headers).await;
        assert_eq!((res.status, &res.body[..]), (StatusCode::OK, MODEL));
    }
    let tag = etag(MODEL);
    let res = send(
        &app,
        Method::GET,
        Some(HOST),
        path,
        &[range("bytes=0-9"), (header::IF_RANGE, tag.as_str())],
    )
    .await;
    assert_eq!(res.status, StatusCode::PARTIAL_CONTENT);
}

#[sqlx::test]
async fn rutas_reservadas_y_peligrosas(pool: PgPool) {
    let (app, store, pool) = setup(pool).await;
    // Aunque alguien sembrara estas filas, ninguna ruta peligrosa llega a la BD.
    seed(&pool, &store, "visor", "evil.com/index.html", b"x", HTML).await;
    seed(&pool, &store, "visor", "a/b", b"x", BIN).await;

    // `/_api` es de la API: sin llave responde 401 (ver tests/api.rs), nunca
    // un archivo del sitio.
    for path in ["/_api", "/_api/archivos", "/_api/x/index.html"] {
        let res = get(&app, path).await;
        assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
    }
    // `/_api/` (solo la barra) no entra en el `nest` de axum: lo atiende el
    // lado público, que lo rechaza por empezar con `_`.
    assert_not_found(&get(&app, "/_api/").await, "/_api/");

    for path in [
        "/_buzon/x",
        "/healthz/x",
        "/readyz/",
        "/%2e%2e/index.html",
        "/cocinas/%2E%2E/index.html",
        "/cocinas/../index.html",
        "/a%2Fb",
        "/a%2fb",
        "/a%5Cb",
        "/a//b",
        "/a%00",
        "/%252e%252e/index.html",
        "/a%20b",
        "/%C3%B1",
        "/cocinas/k3x9/index.html@v1",
    ] {
        assert_not_found(&get(&app, path).await, path);
    }
}

#[sqlx::test]
async fn sin_open_redirect(pool: PgPool) {
    let (app, store, pool) = setup(pool).await;
    // Si una de estas rutas llegara a buscar `evil.com`, encontraría su
    // index.html y respondería 308 hacia otro host.
    seed(&pool, &store, "visor", "evil.com/index.html", b"x", HTML).await;
    assert_eq!(
        get(&app, "/evil.com").await.header(header::LOCATION),
        Some("/evil.com/")
    );

    for path in [
        "//evil.com",
        "//evil.com/",
        "/\\evil.com",
        "/%5Cevil.com",
        "/%5cevil.com",
        "/%2F%2Fevil.com",
        "/%2fevil.com",
        "/%2F/evil.com",
    ] {
        assert_not_found(&get(&app, path).await, path);
    }
}

#[sqlx::test]
async fn otros_metodos(pool: PgPool) {
    let (app, _, _) = setup(pool).await;
    for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
        let res = send(&app, method.clone(), Some(HOST), "/cocinas/k3x9/", &[]).await;
        assert_eq!(res.status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
        assert_eq!(res.header(header::ALLOW), Some("GET, HEAD"));
        assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
    }
}

#[sqlx::test]
async fn incoherencias_son_500(pool: PgPool) {
    let (app, _, pool) = setup(pool).await;

    // Fila sin objeto.
    seed_row(
        &pool,
        "visor",
        "perdido.bin",
        "visor/perdido.bin@v1",
        b"x",
        BIN,
    )
    .await;
    // Fila cuya clave apunta a otro sitio: nunca se lee.
    seed_row(&pool, "visor", "ajeno.bin", "landing/x@v1", b"x", BIN).await;
    seed_row(&pool, "visor", "parecido.bin", "visorx/y@v1", b"x", BIN).await;

    for path in ["/perdido.bin", "/ajeno.bin", "/parecido.bin"] {
        let res = get(&app, path).await;
        assert_eq!(res.status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
        assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
        assert_eq!(&res.body[..], br#"{"error":"error interno"}"#);
    }
}
