//! API de subida (etapa 3), de punta a punta contra el `Router` con
//! `MemoryStore`. Después de cada operación se revisa la invariante de la
//! cuota: `used_bytes = SUM(size_bytes)` y `file_count = count(*)`.

#![allow(clippy::unwrap_used)]

mod common;

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use axum::{
    body::Body,
    http::{header, HeaderValue, Method, Request, StatusCode},
    Router,
};
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use publicador::{
    store::{MemoryStore, ObjectKey, Store},
    sweep::{self, SweepReport},
    upload::sha256_hex,
};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::{NoContext, Timestamp, Uuid};

use common::{
    config_with, get, request, send, send_body, test_app_with, TestResponse, HOST, HOST_LANDING,
    TOKEN_LANDING, TOKEN_VISOR,
};

const MIB: usize = 1024 * 1024;
const AUTH_VISOR: &str = "Bearer llave-del-sitio-de-al-menos-32-caracteres";

/// La config de estas pruebas: archivos de hasta 1 MiB, 2 MiB de cuota en
/// `visor`, 2 subidas por minuto en `landing`, timeouts cortos y sin espera
/// para borrar los objetos viejos.
const BASE: &[(&str, &str)] = &[
    ("MAX_FILE_MB", "1"),
    ("SITE_QUOTA_MB_VISOR", "2"),
    ("SITE_UPLOADS_PER_MIN_LANDING", "2"),
    ("MAX_CONCURRENT_UPLOADS", "1"),
    ("UPLOAD_QUEUE_WAIT_SECS", "1"),
    ("UPLOAD_IDLE_TIMEOUT_SECS", "1"),
    ("UPLOAD_TOTAL_TIMEOUT_SECS", "5"),
    ("OLD_OBJECT_GRACE_SECS", "0"),
    ("AUTH_FAILURES_PER_MIN", "3"),
];

async fn setup(pool: PgPool, extra: &[(&str, &str)]) -> (Router, Arc<MemoryStore>) {
    let mut vars = BASE.to_vec();
    vars.extend_from_slice(extra);
    let store = Arc::new(MemoryStore::new());
    let app = test_app_with(pool, Arc::clone(&store), config_with(&vars)).await;
    (app, store)
}

fn url(path: &str) -> String {
    format!("/_api/archivos/{path}")
}

/// `PUT` a `visor` con `Content-Length`, como lo manda cualquier cliente.
async fn put(app: &Router, path: &str, data: &[u8]) -> TestResponse {
    put_typed(app, path, data, None).await
}

async fn put_typed(app: &Router, path: &str, data: &[u8], tipo: Option<&str>) -> TestResponse {
    let len = data.len().to_string();
    let mut headers = vec![
        (header::AUTHORIZATION, AUTH_VISOR),
        (header::CONTENT_LENGTH, len.as_str()),
    ];
    if let Some(t) = tipo {
        headers.push((header::CONTENT_TYPE, t));
    }
    send_body(
        app,
        Method::PUT,
        Some(HOST),
        &url(path),
        &headers,
        Body::from(data.to_vec()),
    )
    .await
}

/// `PUT` sin `Content-Length` (chunked): el límite lo pone el stream.
async fn put_chunked(app: &Router, path: &str, data: Vec<u8>) -> TestResponse {
    let chunks: Vec<Result<Bytes, std::io::Error>> = data
        .chunks(64 * 1024)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    send_body(
        app,
        Method::PUT,
        Some(HOST),
        &url(path),
        &[(header::AUTHORIZATION, AUTH_VISOR)],
        Body::from_stream(stream::iter(chunks)),
    )
    .await
}

async fn api(app: &Router, method: Method, uri: &str) -> TestResponse {
    send(
        app,
        method,
        Some(HOST),
        uri,
        &[(header::AUTHORIZATION, AUTH_VISOR)],
    )
    .await
}

/// `(used_bytes, file_count)` del sitio, comprobando que coinciden con la
/// tabla de archivos.
async fn usage(pool: &PgPool, site: &str) -> (i64, i64) {
    let usage: (i64, i64) =
        sqlx::query_as("SELECT used_bytes, file_count FROM site_usage WHERE site = $1")
            .bind(site)
            .fetch_one(pool)
            .await
            .unwrap();
    let real: (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(SUM(size_bytes), 0)::bigint, count(*) FROM files WHERE site = $1",
    )
    .bind(site)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(usage, real, "site_usage no cuadra con files para {site}");
    usage
}

fn keys_of(store: &MemoryStore, prefix: &str) -> Vec<String> {
    store
        .keys()
        .into_iter()
        .map(|k| k.to_string())
        .filter(|k| k.starts_with(prefix))
        .collect()
}

fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

#[sqlx::test]
async fn sin_la_llave_del_sitio_no_se_toca_nada(pool: PgPool) {
    let (app, store) = setup(pool.clone(), &[("AUTH_FAILURES_PER_MIN", "100")]).await;
    let landing_on_visor = format!("Bearer {TOKEN_LANDING}");
    let lowercase = format!("bearer {TOKEN_VISOR}");

    for auth in [
        None,
        Some("Bearer llave-equivocada-de-al-menos-32-caracteres"),
        Some(lowercase.as_str()),
        Some(TOKEN_VISOR),
        Some(landing_on_visor.as_str()),
        Some("Bearer "),
    ] {
        let mut headers = vec![(header::CONTENT_LENGTH, "1")];
        if let Some(a) = auth {
            headers.push((header::AUTHORIZATION, a));
        }
        for method in [Method::PUT, Method::DELETE] {
            let res = send_body(
                &app,
                method.clone(),
                Some(HOST),
                &url("a.txt"),
                &headers,
                Body::from("x"),
            )
            .await;
            assert_eq!(res.status, StatusCode::UNAUTHORIZED, "{method} {auth:?}");
            assert_eq!(res.header(header::WWW_AUTHENTICATE), Some("Bearer"));
            assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
        }
    }
    assert!(store.keys().is_empty());
    assert_eq!(usage(&pool, "visor").await, (0, 0));
    assert_eq!(usage(&pool, "landing").await, (0, 0));

    // La llave de landing sí sirve en su host, y solo ahí.
    let res = send(
        &app,
        Method::GET,
        Some(HOST_LANDING),
        "/_api/uso",
        &[(header::AUTHORIZATION, &format!("Bearer {TOKEN_LANDING}"))],
    )
    .await;
    assert_eq!(res.status, StatusCode::OK);

    // Host desconocido: 404 antes de mirar la llave.
    let res = send(
        &app,
        Method::GET,
        Some("otro.example.com"),
        "/_api/uso",
        &[(header::AUTHORIZATION, AUTH_VISOR)],
    )
    .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);

    // Una ruta de la API que no existe pide la llave primero.
    let res = send(&app, Method::GET, Some(HOST), "/_api/nada", &[]).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    let res = api(&app, Method::GET, "/_api/nada").await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
}

#[sqlx::test]
async fn limita_las_llaves_malas_por_ip(pool: PgPool) {
    let (app, _) = setup(pool, &[]).await;
    let attempt = |ip: &'static str, auth: &'static str| {
        let app = app.clone();
        async move {
            send(
                &app,
                Method::GET,
                Some(HOST),
                "/_api/uso",
                &[
                    (header::AUTHORIZATION, auth),
                    (header::HeaderName::from_static("cf-connecting-ip"), ip),
                ],
            )
            .await
        }
    };
    let bad = "Bearer llave-equivocada-de-al-menos-32-caracteres";

    for _ in 0..3 {
        assert_eq!(
            attempt("203.0.113.9", bad).await.status,
            StatusCode::UNAUTHORIZED
        );
    }
    for auth in [bad, AUTH_VISOR] {
        let res = attempt("203.0.113.9", auth).await;
        assert_eq!(res.status, StatusCode::TOO_MANY_REQUESTS, "{auth}");
        assert!(res.header(header::RETRY_AFTER).is_some());
    }
    // Otra IP no paga por la primera.
    assert_eq!(
        attempt("198.51.100.7", AUTH_VISOR).await.status,
        StatusCode::OK
    );
    // Los aciertos no cuentan.
    for _ in 0..5 {
        assert_eq!(
            attempt("198.51.100.7", AUTH_VISOR).await.status,
            StatusCode::OK
        );
    }
}

#[sqlx::test]
async fn subir_y_servir(pool: PgPool) {
    let (app, _) = setup(pool.clone(), &[]).await;
    let html = b"<!doctype html><p>avance 2</p>";

    // Lo que manda `curl --data-binary` sin `-H`.
    let res = put_typed(
        &app,
        "cocinas/k3x9/index.html",
        html,
        Some("application/x-www-form-urlencoded"),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED);
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
    let sha = sha256_hex(html);
    assert_eq!(
        res.json(),
        serde_json::json!({
            "ruta": "cocinas/k3x9/index.html",
            "bytes": html.len(),
            "etag": sha,
            "tipo": "text/html; charset=utf-8",
        })
    );

    let page = get(&app, "/cocinas/k3x9/").await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(&page.body[..], html);
    assert_eq!(
        page.header(header::ETAG),
        Some(format!("\"{sha}\"").as_str())
    );
    assert_eq!(
        page.header(header::CONTENT_TYPE),
        Some("text/html; charset=utf-8")
    );

    // Un tipo declarado específico se respeta; uno basura se ignora.
    let res = put_typed(&app, "a/modelo.json", b"{}", Some("model/gltf+json")).await;
    assert_eq!(res.json()["tipo"], "model/gltf+json");
    let long = format!("application/{}", "x".repeat(300));
    for basura in ["texto", "a/b/c", long.as_str()] {
        let res = put_typed(&app, "a/foto.png", b"png", Some(basura)).await;
        assert_eq!(res.status, StatusCode::CREATED, "{basura}");
        let served = get(&app, "/a/foto.png").await;
        assert_eq!(served.status, StatusCode::OK);
        assert_eq!(
            served.header(header::CONTENT_TYPE),
            Some("image/png"),
            "{basura}"
        );
    }
    // Bytes no ASCII en el header: tampoco llegan a la BD.
    let req = Request::builder()
        .method(Method::PUT)
        .uri(url("a/x.css"))
        .header(header::HOST, HOST)
        .header(header::AUTHORIZATION, AUTH_VISOR)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_bytes(b"text/c\xf1ss").unwrap(),
        )
        .body(Body::from("p{}"))
        .unwrap();
    assert_eq!(
        request(&app, req).await.json()["tipo"],
        "text/css; charset=utf-8"
    );
    assert_eq!(get(&app, "/a/x.css").await.status, StatusCode::OK);

    // Un archivo vacío es válido.
    let res = put(&app, "vacio.txt", b"").await;
    assert_eq!(res.status, StatusCode::CREATED);
    assert_eq!(res.json()["bytes"], 0);
    usage(&pool, "visor").await;
}

#[sqlx::test]
async fn reemplazar_descuenta_el_viejo_y_borra_su_objeto(pool: PgPool) {
    let (app, store) = setup(pool.clone(), &[]).await;
    let first = put(&app, "a/modelo.bin", &bytes(1000)).await;
    assert_eq!(first.status, StatusCode::CREATED);
    let old_keys = keys_of(&store, "visor/a/modelo.bin@");
    assert_eq!(old_keys.len(), 1);

    let second = put(&app, "a/modelo.bin", b"nuevo").await;
    assert_eq!(second.status, StatusCode::CREATED);
    assert_ne!(first.json()["etag"], second.json()["etag"]);
    assert_eq!(usage(&pool, "visor").await, (5, 1));

    let keys = keys_of(&store, "visor/a/modelo.bin@");
    assert_eq!(keys.len(), 1);
    assert_ne!(keys, old_keys);
    assert_eq!(&get(&app, "/a/modelo.bin").await.body[..], b"nuevo");
}

#[sqlx::test]
async fn el_objeto_viejo_se_borra_despues_de_la_espera(pool: PgPool) {
    let (app, store) = setup(pool, &[("OLD_OBJECT_GRACE_SECS", "1")]).await;
    put(&app, "index.html", b"v1").await;
    put(&app, "index.html", b"v2").await;
    // Quien descargaba la versión vieja la sigue teniendo un rato.
    assert_eq!(keys_of(&store, "visor/index.html@").len(), 2);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(keys_of(&store, "visor/index.html@").len(), 1);
    assert_eq!(&get(&app, "/index.html").await.body[..], b"v2");
}

#[sqlx::test]
async fn cuota_exacta(pool: PgPool) {
    let (app, store) = setup(pool.clone(), &[]).await;
    // Dos archivos de 1 MiB llenan justo los 2 MiB.
    assert_eq!(
        put(&app, "a.bin", &bytes(MIB)).await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        put(&app, "b.bin", &bytes(MIB)).await.status,
        StatusCode::CREATED
    );
    assert_eq!(usage(&pool, "visor").await, (2 * MIB as i64, 2));

    // Un byte más no cabe: por `Content-Length` y por stream sin él.
    let res = put(&app, "c.bin", b"x").await;
    assert_eq!(res.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
    assert_eq!(
        put_chunked(&app, "c.bin", b"x".to_vec()).await.status,
        StatusCode::INSUFFICIENT_STORAGE
    );

    // Reemplazar cabe porque descuenta el viejo.
    let res = put(&app, "a.bin", &bytes(MIB)).await;
    assert_eq!(res.status, StatusCode::CREATED);
    // Achicarlo libera espacio.
    let res = put_chunked(&app, "a.bin", bytes(10)).await;
    assert_eq!(res.status, StatusCode::CREATED);
    assert_eq!(usage(&pool, "visor").await, (MIB as i64 + 10, 2));
    // Queda libre 2 MiB − (1 MiB + 10) = 1 MiB − 10, menos que el máximo por
    // archivo: un byte más corta por cuota (507), no por tamaño (413).
    let res = put_chunked(&app, "c.bin", bytes(MIB - 9)).await;
    assert_eq!(res.status, StatusCode::INSUFFICIENT_STORAGE);
    let res = put_chunked(&app, "c.bin", bytes(MIB - 10)).await;
    assert_eq!(res.status, StatusCode::CREATED);
    assert_eq!(usage(&pool, "visor").await, (2 * MIB as i64, 3));

    // Ningún objeto sobrante de las subidas rechazadas.
    assert_eq!(keys_of(&store, "visor/").len(), 3);
}

#[sqlx::test]
async fn archivo_demasiado_grande(pool: PgPool) {
    let (app, store) = setup(pool.clone(), &[]).await;
    // Por `Content-Length`: se rechaza sin leer el cuerpo.
    let len = (MIB + 1).to_string();
    let res = send_body(
        &app,
        Method::PUT,
        Some(HOST),
        &url("grande.bin"),
        &[
            (header::AUTHORIZATION, AUTH_VISOR),
            (header::CONTENT_LENGTH, &len),
        ],
        Body::empty(),
    )
    .await;
    assert_eq!(res.status, StatusCode::PAYLOAD_TOO_LARGE);
    // Por stream sin largo: se corta en el byte de más.
    assert_eq!(
        put_chunked(&app, "grande.bin", bytes(MIB + 1)).await.status,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // Justo en el máximo sí.
    assert_eq!(
        put_chunked(&app, "grande.bin", bytes(MIB)).await.status,
        StatusCode::CREATED
    );
    assert_eq!(usage(&pool, "visor").await, (MIB as i64, 1));
    assert_eq!(keys_of(&store, "visor/").len(), 1);
}

#[sqlx::test]
async fn limite_de_subidas_por_minuto(pool: PgPool) {
    let (app, _) = setup(pool, &[]).await;
    let auth = format!("Bearer {TOKEN_LANDING}");
    let mut statuses = Vec::new();
    for _ in 0..3 {
        let res = send_body(
            &app,
            Method::PUT,
            Some(HOST_LANDING),
            &url("x.txt"),
            &[(header::AUTHORIZATION, &auth)],
            Body::from("x"),
        )
        .await;
        statuses.push(res.status);
        if res.status == StatusCode::TOO_MANY_REQUESTS {
            assert!(res.header(header::RETRY_AFTER).is_some());
        }
    }
    assert_eq!(
        statuses,
        [
            StatusCode::CREATED,
            StatusCode::CREATED,
            StatusCode::TOO_MANY_REQUESTS
        ]
    );
    // Otro sitio tiene su propia cuenta, y leer no cuenta.
    assert_eq!(put(&app, "x.txt", b"x").await.status, StatusCode::CREATED);
    let res = send(
        &app,
        Method::GET,
        Some(HOST_LANDING),
        "/_api/uso",
        &[(header::AUTHORIZATION, &auth)],
    )
    .await;
    assert_eq!(res.status, StatusCode::OK);
}

/// Un cuerpo que manda lo que le pasen por el canal y termina al soltarlo.
fn channel_body() -> (mpsc::UnboundedSender<Result<Bytes, std::io::Error>>, Body) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let body = Body::from_stream(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    (tx, body)
}

fn put_request(path: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method(Method::PUT)
        .uri(url(path))
        .header(header::HOST, HOST)
        .header(header::AUTHORIZATION, AUTH_VISOR)
        .body(body)
        .unwrap()
}

#[sqlx::test]
async fn sin_lugar_para_subir_responde_503(pool: PgPool) {
    // El idle largo, para que la primera subida no se corte sola mientras la
    // segunda espera.
    let (app, _) = setup(
        pool.clone(),
        &[
            ("UPLOAD_IDLE_TIMEOUT_SECS", "5"),
            ("UPLOAD_TOTAL_TIMEOUT_SECS", "10"),
        ],
    )
    .await;
    let (tx, body) = channel_body();
    tx.send(Ok(Bytes::from_static(b"primera"))).unwrap();
    let first = tokio::spawn({
        let app = app.clone();
        async move { request(&app, put_request("lenta.bin", body)).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let res = put(&app, "otra.bin", b"x").await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(res.header(header::RETRY_AFTER), Some("1"));

    drop(tx);
    assert_eq!(first.await.unwrap().status, StatusCode::CREATED);
    assert_eq!(
        put(&app, "otra.bin", b"x").await.status,
        StatusCode::CREATED
    );
    usage(&pool, "visor").await;
}

#[sqlx::test]
async fn subida_quieta_se_corta(pool: PgPool) {
    let (app, store) = setup(pool.clone(), &[]).await;
    let (tx, body) = channel_body();
    tx.send(Ok(Bytes::from_static(b"empieza y se queda")))
        .unwrap();
    let res = request(&app, put_request("quieta.bin", body)).await;
    assert_eq!(res.status, StatusCode::REQUEST_TIMEOUT);
    drop(tx);
    assert!(store.keys().is_empty());
    assert_eq!(usage(&pool, "visor").await, (0, 0));
}

#[sqlx::test]
async fn falla_a_la_mitad_no_cambia_nada(pool: PgPool) {
    let (app, store) = setup(pool.clone(), &[]).await;
    let v1 = bytes(100);
    assert_eq!(
        put(&app, "a/modelo.bin", &v1).await.status,
        StatusCode::CREATED
    );
    let before = (usage(&pool, "visor").await, store.keys());

    store.fail_put_after(Some(10));
    let res = put(&app, "a/modelo.bin", &bytes(500)).await;
    assert_eq!(res.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(res.json()["error"], "error del almacenamiento");
    let res = put(&app, "a/nuevo.bin", &bytes(500)).await;
    assert_eq!(res.status, StatusCode::INTERNAL_SERVER_ERROR);
    store.fail_put_after(None);

    // Uso, objetos y lo que se sirve: igual que antes.
    assert_eq!((usage(&pool, "visor").await, store.keys()), before);
    assert_eq!(&get(&app, "/a/modelo.bin").await.body[..], &v1[..]);
    assert_eq!(
        get(&app, "/a/nuevo.bin").await.status,
        StatusCode::NOT_FOUND
    );
}

#[sqlx::test]
async fn rutas_invalidas_son_400(pool: PgPool) {
    let (app, store) = setup(pool.clone(), &[]).await;
    for path in [
        "../x",
        "a/../b",
        "%2e%2e/x",
        "a%2Fb",
        "a%5Cb",
        "a//b",
        "a%00",
        "%252e%252e/x",
        "a%20b",
        "_api/x",
        "healthz",
        "a@1",
        "%C3%B1",
        "carpeta/",
    ] {
        for method in [Method::PUT, Method::DELETE] {
            let res = send_body(
                &app,
                method.clone(),
                Some(HOST),
                &url(path),
                &[
                    (header::AUTHORIZATION, AUTH_VISOR),
                    (header::CONTENT_LENGTH, "1"),
                ],
                Body::from("x"),
            )
            .await;
            // `DELETE carpeta/` es un borrado de carpeta válido (vacía).
            if method == Method::DELETE && path == "carpeta/" {
                assert_eq!(res.status, StatusCode::OK);
                continue;
            }
            assert_eq!(res.status, StatusCode::BAD_REQUEST, "{method} {path}");
            assert!(res.json()["error"].as_str().unwrap().contains("ruta"));
        }
    }
    // La raíz no se sube ni se borra.
    for method in [Method::PUT, Method::DELETE] {
        let res = api(&app, method.clone(), "/_api/archivos/").await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{method}");
    }
    assert!(store.keys().is_empty());
    assert_eq!(usage(&pool, "visor").await, (0, 0));
}

#[sqlx::test]
async fn borrar_archivo_y_carpeta(pool: PgPool) {
    let (app, store) = setup(pool.clone(), &[]).await;
    for path in [
        "cocinas/a/1.bin",
        "cocinas/a/sub/2.bin",
        "cocinas/ab/3.bin",
        "cocinas/a.txt",
    ] {
        assert_eq!(put(&app, path, b"12345").await.status, StatusCode::CREATED);
    }
    // El mismo prefijo en otro sitio.
    let res = send_body(
        &app,
        Method::PUT,
        Some(HOST_LANDING),
        &url("cocinas/a/1.bin"),
        &[(header::AUTHORIZATION, &format!("Bearer {TOKEN_LANDING}"))],
        Body::from("ajeno"),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED);

    let res = api(&app, Method::DELETE, &url("cocinas/a.txt")).await;
    assert_eq!(res.status, StatusCode::NO_CONTENT);
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
    assert_eq!(
        api(&app, Method::DELETE, &url("cocinas/a.txt"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(usage(&pool, "visor").await, (15, 3));

    let res = api(&app, Method::DELETE, &url("cocinas/a/")).await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json(), serde_json::json!({ "borrados": 2 }));
    assert_eq!(usage(&pool, "visor").await, (5, 1));
    assert_eq!(
        get(&app, "/cocinas/a/1.bin").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(get(&app, "/cocinas/ab/3.bin").await.status, StatusCode::OK);

    // Los objetos borrados ya no están; lo de `cocinas/ab/` y de landing sí.
    let mut keys: Vec<String> = store.keys().iter().map(|k| k.to_string()).collect();
    keys.sort();
    assert_eq!(keys.len(), 2);
    assert!(keys[0].starts_with("landing/cocinas/a/1.bin@"));
    assert!(keys[1].starts_with("visor/cocinas/ab/3.bin@"));
    assert_eq!(usage(&pool, "landing").await, (5, 1));
}

#[sqlx::test]
async fn listado_paginado(pool: PgPool) {
    let (app, _) = setup(pool, &[]).await;
    for i in 1..=5 {
        put(&app, &format!("c/t/{i}.jpg"), b"jpg").await;
    }
    put(&app, "c/index.html", b"<p>").await;
    put(&app, "c/t0.jpg", b"fuera").await;
    send_body(
        &app,
        Method::PUT,
        Some(HOST_LANDING),
        &url("c/t/9.jpg"),
        &[(header::AUTHORIZATION, &format!("Bearer {TOKEN_LANDING}"))],
        Body::from("ajeno"),
    )
    .await;

    // Recorre `c/t/` de a 2 hasta el final.
    let mut seen = Vec::new();
    let mut uri = "/_api/archivos?prefijo=c/t/&limite=2".to_string();
    loop {
        let res = api(&app, Method::GET, &uri).await;
        assert_eq!(res.status, StatusCode::OK);
        assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
        let body = res.json();
        for f in body["archivos"].as_array().unwrap() {
            seen.push(f["ruta"].as_str().unwrap().to_string());
        }
        match body["siguiente"].as_str() {
            Some(next) => uri = format!("/_api/archivos?prefijo=c/t/&limite=2&despues={next}"),
            None => break,
        }
    }
    assert_eq!(
        seen,
        [
            "c/t/1.jpg",
            "c/t/2.jpg",
            "c/t/3.jpg",
            "c/t/4.jpg",
            "c/t/5.jpg"
        ]
    );

    let res = api(&app, Method::GET, "/_api/archivos?prefijo=c/t/&limite=1").await;
    let first = &res.json()["archivos"][0];
    assert_eq!(first["bytes"], 3);
    assert_eq!(first["etag"], sha256_hex(b"jpg"));
    assert_eq!(first["tipo"], "image/jpeg");
    let fecha = first["fecha"].as_str().unwrap();
    assert!(
        fecha.len() == 20 && fecha.ends_with('Z') && fecha.as_bytes()[10] == b'T',
        "{fecha}"
    );

    // Sin prefijo: todo el sitio (y nada de landing).
    let res = api(&app, Method::GET, "/_api/archivos").await;
    let body = res.json();
    assert_eq!(body["archivos"].as_array().unwrap().len(), 7);
    assert_eq!(body["siguiente"], serde_json::Value::Null);

    for bad in [
        "limite=0",
        "limite=1001",
        "limite=abc",
        "prefijo=c/t",
        "prefijo=../",
        "prefijo=%2e%2e/",
        "despues=../x",
        "despues=a//b",
    ] {
        let res = api(&app, Method::GET, &format!("/_api/archivos?{bad}")).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[sqlx::test]
async fn uso_del_sitio(pool: PgPool) {
    let (app, _) = setup(pool, &[]).await;
    put(&app, "a.bin", &bytes(1000)).await;
    put(&app, "b.bin", &bytes(24)).await;
    let res = api(&app, Method::GET, "/_api/uso").await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
    assert_eq!(
        res.json(),
        serde_json::json!({ "usado_bytes": 1024, "limite_bytes": 2 * MIB, "archivos": 2 })
    );
}

#[sqlx::test]
async fn limpieza_de_huerfanos(pool: PgPool) {
    let (app, store) = setup(pool.clone(), &[]).await;
    put(&app, "a/registrado.bin", b"si").await;

    let now = SystemTime::now();
    let version_at = |secs_ago: u64| {
        let t = now - Duration::from_secs(secs_ago);
        let d = t.duration_since(SystemTime::UNIX_EPOCH).unwrap();
        Uuid::new_v7(Timestamp::from_unix(
            NoContext,
            d.as_secs(),
            d.subsec_nanos(),
        ))
        .to_string()
    };
    let old = format!("visor/a/viejo.bin@{}", version_at(2 * 60 * 60));
    let young = format!("visor/a/joven.bin@{}", version_at(10 * 60));
    let unknown = "visor/a/sin-version.bin".to_string();
    let other_site = format!("landing/a/viejo.bin@{}", version_at(2 * 60 * 60));
    for key in [&old, &young, &unknown, &other_site] {
        store
            .put(
                &ObjectKey::new(key.as_str()).unwrap(),
                stream::once(async { Ok(Bytes::from_static(b"x")) }).boxed(),
            )
            .await
            .unwrap();
    }

    let report = sweep::sweep_site(&pool, store.as_ref(), "visor", now)
        .await
        .unwrap();
    assert_eq!(
        report,
        SweepReport {
            deleted: 1,
            young: 1,
            unknown: 1
        }
    );
    let keys: Vec<String> = store.keys().iter().map(|k| k.to_string()).collect();
    assert!(!keys.contains(&old));
    for kept in [&young, &unknown, &other_site] {
        assert!(keys.contains(kept), "{kept}");
    }
    assert_eq!(&get(&app, "/a/registrado.bin").await.body[..], b"si");
}
