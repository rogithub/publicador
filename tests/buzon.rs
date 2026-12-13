//! Buzón (etapa 4), de punta a punta contra el `Router` con `MemoryStore` y un
//! Turnstile falso. Después de cada operación se revisa la invariante del
//! uso: `used_bytes = SUM(messages.size_bytes) + SUM(photos.size_bytes)` y
//! `message_count = count(*)`.

#![allow(clippy::unwrap_used)]

mod common;

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
    Router,
};
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use publicador::{
    store::{MemoryStore, ObjectKey, Store},
    sweep::{self, SweepReport},
    turnstile::FakeVerifier,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::{NoContext, Timestamp, Uuid};

use common::{
    buzon::{
        api, auth, content_type, jpeg, photo_keys, png, post, post_ok, post_to, usage, webp, Form,
        CF_IP,
    },
    config_with, request, send, send_body, test_app_full, TestResponse, HOST, HOST_LANDING,
    TOKEN_LANDING, TOKEN_VISOR,
};

const KB: usize = 1024;
const MIB: usize = 1024 * 1024;

/// `visor` tiene tres buzones: `cocinas` (sin Turnstile), `seguro` (con
/// Turnstile) y `chico` (1 MB, 3 mensajes, 2 por hilo). `landing` también
/// tiene un `cocinas`, que es otro buzón. Límites por IP y por hilo altos:
/// las pruebas de límites los bajan.
const BASE: &[(&str, &str)] = &[
    ("SITE_MAILBOXES_VISOR", "cocinas,seguro,chico"),
    (
        "MAILBOX_VISOR__SEGURO_TURNSTILE_SECRET",
        "secreto-de-prueba",
    ),
    ("MAILBOX_VISOR__CHICO_QUOTA_MB", "1"),
    ("MAILBOX_VISOR__CHICO_MAX_MESSAGES", "3"),
    ("MAILBOX_VISOR__CHICO_MESSAGES_PER_THREAD", "2"),
    ("SITE_MAILBOXES_LANDING", "cocinas"),
    ("MAILBOX_PER_IP_PER_MIN", "1000"),
    ("MAILBOX_PER_THREAD_PER_MIN", "1000"),
    ("UPLOAD_IDLE_TIMEOUT_SECS", "1"),
    ("UPLOAD_TOTAL_TIMEOUT_SECS", "5"),
    ("UPLOAD_QUEUE_WAIT_SECS", "1"),
    ("OLD_OBJECT_GRACE_SECS", "0"),
];

struct Setup {
    app: Router,
    store: Arc<MemoryStore>,
    verifier: Arc<FakeVerifier>,
}

async fn setup(pool: PgPool, extra: &[(&str, &str)]) -> Setup {
    let mut vars = BASE.to_vec();
    vars.extend_from_slice(extra);
    let store = Arc::new(MemoryStore::new());
    let verifier = Arc::new(FakeVerifier::new(HOST));
    let app = test_app_full(
        pool,
        Arc::clone(&store),
        Arc::clone(&verifier),
        config_with(&vars),
    )
    .await;
    Setup {
        app,
        store,
        verifier,
    }
}

async fn mark_read(app: &Router, mailbox: &str, ids: Value) -> TestResponse {
    let key = auth(TOKEN_VISOR);
    send_body(
        app,
        Method::POST,
        Some(HOST),
        &format!("/_api/buzon/{mailbox}/leidos"),
        &[
            (header::AUTHORIZATION, key.as_str()),
            (header::CONTENT_TYPE, "application/json"),
        ],
        Body::from(json!({ "ids": ids }).to_string()),
    )
    .await
}

fn ids_of(res: &TestResponse) -> Vec<String> {
    res.json()["mensajes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect()
}

#[sqlx::test]
async fn enviar_y_leer(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    let (foto1, foto2) = (jpeg(300 * KB), png(20 * KB));
    let datos = r#"{"modelo":"isla","precio":12500}"#;
    let res = post(
        &s.app,
        "cocinas/COT-2026.12",
        Form::new()
            .text("nombre", "  Ana López ")
            .text("texto", "¿Se puede en nogal?\r\nGracias")
            .text("datos", datos)
            // Un `<input type=file>` vacío no cuenta como foto.
            .file("fotos", "", b"")
            .photo(&foto1)
            .file("fotos", "plano.jpg", &foto2),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED);
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
    let id = res.json()["id"].as_str().unwrap().to_string();
    assert_eq!(Uuid::parse_str(&id).unwrap().get_version_num(), 7);

    let res = api(&s.app, Method::GET, "cocinas/mensajes").await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
    let body = res.json();
    let m = &body["mensajes"][0];
    assert_eq!(m["id"], id.as_str());
    assert_eq!(m["hilo"], "COT-2026.12");
    assert_eq!(m["nombre"], "Ana López");
    assert_eq!(m["texto"], "¿Se puede en nogal?\nGracias");
    assert_eq!(m["datos"]["precio"], 12500);
    assert_eq!(m["leido"], false);
    assert!(m["fecha"].as_str().unwrap().ends_with('Z'));
    assert_eq!(body["siguiente"], id.as_str());
    let fotos = m["fotos"].as_array().unwrap();
    assert_eq!(fotos.len(), 2);
    // El tipo es el detectado, no el que mandó el navegador.
    assert_eq!(fotos[0]["tipo"], "image/jpeg");
    assert_eq!(fotos[1]["tipo"], "image/png");
    assert_eq!(fotos[0]["bytes"], 300 * KB);

    for (foto, data, tipo) in [
        (&fotos[0], &foto1, "image/jpeg"),
        (&fotos[1], &foto2, "image/png"),
    ] {
        let res = api(
            &s.app,
            Method::GET,
            &format!("cocinas/fotos/{}", foto["id"].as_str().unwrap()),
        )
        .await;
        assert_eq!(res.status, StatusCode::OK);
        assert_eq!(&res.body[..], &data[..]);
        assert_eq!(res.header(header::CONTENT_TYPE), Some(tipo));
        assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
        assert_eq!(res.header(header::X_CONTENT_TYPE_OPTIONS), Some("nosniff"));
    }

    let keys = photo_keys(&s.store);
    assert_eq!(keys.len(), 2);
    assert!(keys
        .iter()
        .all(|k| k.starts_with("_buzon/visor/cocinas/COT-2026.12/")));
    // Cuentan el texto, el nombre y los datos, además de las fotos.
    let text_bytes = "¿Se puede en nogal?\nGracias".len() + "Ana López".len() + datos.len();
    assert_eq!(
        usage(&pool, "visor", "cocinas").await,
        ((text_bytes + foto1.len() + foto2.len()) as i64, 1)
    );
    // El buzón no toca la cuota de publicación.
    let (site_used,): (i64,) =
        sqlx::query_as("SELECT used_bytes FROM site_usage WHERE site = 'visor'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(site_used, 0);
}

#[sqlx::test]
async fn webp_y_solo_texto(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    let res = post(
        &s.app,
        "cocinas/a",
        Form::new().photo(&webp(1000)).text("texto", "foto primero"),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED);
    post_ok(&s.app, "cocinas/a", "sin fotos").await;
    let res = api(&s.app, Method::GET, "cocinas/mensajes").await;
    let body = res.json();
    assert_eq!(body["mensajes"][0]["fotos"][0]["tipo"], "image/webp");
    assert_eq!(body["mensajes"][1]["fotos"], json!([]));
    assert_eq!(body["mensajes"][1]["nombre"], Value::Null);
    assert_eq!(body["mensajes"][1]["datos"], Value::Null);
    usage(&pool, "visor", "cocinas").await;
}

#[sqlx::test]
async fn datos_invalidos_son_400(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    let ok = || Form::new().text("texto", "hola");
    let cases: Vec<(&str, Form)> = vec![
        ("sin texto", Form::new().text("nombre", "Ana")),
        ("texto vacío", Form::new().text("texto", " \r\n ")),
        ("texto largo", Form::new().text("texto", &"ñ".repeat(4001))),
        ("nombre largo", ok().text("nombre", &"x".repeat(101))),
        ("datos no JSON", ok().text("datos", "{no")),
        (
            "datos grandes",
            ok().text("datos", &format!("\"{}\"", "x".repeat(16 * KB))),
        ),
        ("texto repetido", ok().text("texto", "otra vez")),
        ("campo desconocido", ok().text("archivo", "x")),
        (
            "foto falsa",
            ok().photo(b"esto no es una foto, aunque diga .jpg"),
        ),
        ("gif", ok().photo(b"GIF89a\x01\0\x01\0\0\0\0")),
        ("seis fotos", (0..6).fold(ok(), |f, _| f.photo(&jpeg(1000)))),
        (
            "foto falsa después de una buena",
            ok().photo(&jpeg(1000)).photo(b"<html><script>"),
        ),
    ];
    for (what, form) in cases {
        let res = post(&s.app, "cocinas/a", form).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{what}");
        assert!(res.json()["error"].is_string(), "{what}");
        assert!(photo_keys(&s.store).is_empty(), "{what}");
    }

    // No es multipart.
    let res = send_body(
        &s.app,
        Method::POST,
        Some(HOST),
        "/_buzon/cocinas/a",
        &[(header::CONTENT_TYPE, "application/json")],
        Body::from("{}"),
    )
    .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    // Multipart cortado a la mitad.
    let mut body = ok().build();
    body.truncate(body.len() - 10);
    let res = send_body(
        &s.app,
        Method::POST,
        Some(HOST),
        "/_buzon/cocinas/a",
        &[(header::CONTENT_TYPE, &content_type())],
        Body::from(body),
    )
    .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);

    for thread in ["a%20b", "..", "a%2Fb", &"x".repeat(65)] {
        let res = post(&s.app, &format!("cocinas/{thread}"), ok()).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST, "{thread}");
    }
    assert_eq!(usage(&pool, "visor", "cocinas").await, (0, 0));
}

#[sqlx::test]
async fn fotos_demasiado_grandes_son_413(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    let res = post(
        &s.app,
        "cocinas/a",
        Form::new()
            .text("texto", "hola")
            .photo(&jpeg(MIB))
            .photo(&jpeg(5 * MIB + 1)),
    )
    .await;
    assert_eq!(res.status, StatusCode::PAYLOAD_TOO_LARGE);
    // La primera ya estaba en el almacenamiento y se borró.
    assert!(photo_keys(&s.store).is_empty());

    // Justo 5 MB pasa.
    let res = post(
        &s.app,
        "cocinas/a",
        Form::new().text("texto", "hola").photo(&jpeg(5 * MIB)),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED);

    // Un `Content-Length` de más se rechaza sin leer el cuerpo.
    let too_big = (5 * 5 * MIB + 64 * KB + 1).to_string();
    let res = send_body(
        &s.app,
        Method::POST,
        Some(HOST),
        "/_buzon/cocinas/a",
        &[
            (header::CONTENT_TYPE, &content_type()),
            (header::CONTENT_LENGTH, &too_big),
        ],
        Body::from("x"),
    )
    .await;
    assert_eq!(res.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(usage(&pool, "visor", "cocinas").await.1, 1);
}

#[sqlx::test]
async fn buzones_que_no_son_del_sitio_son_404(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    let form = || Form::new().text("texto", "hola");
    assert_eq!(
        post(&s.app, "nada/a", form()).await.status,
        StatusCode::NOT_FOUND
    );
    // `seguro` es de visor; desde el host de landing no existe.
    let res = post_to(&s.app, HOST_LANDING, "seguro/a", form(), &[]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = post_to(&s.app, "otro.example.net", "cocinas/a", form(), &[]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    // El `cocinas` de landing es otro buzón.
    let res = post_to(&s.app, HOST_LANDING, "cocinas/a", form(), &[]).await;
    assert_eq!(res.status, StatusCode::CREATED);
    assert_eq!(usage(&pool, "landing", "cocinas").await.1, 1);
    assert_eq!(usage(&pool, "visor", "cocinas").await.1, 0);

    // Solo `POST`; otras formas de `/_buzon` no son de ningún sitio.
    let res = send(&s.app, Method::GET, Some(HOST), "/_buzon/cocinas/a", &[]).await;
    assert_eq!(res.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(res.header(header::ALLOW), Some("POST"));
    let res = send(&s.app, Method::GET, Some(HOST), "/_buzon/cocinas", &[]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn origen_ajeno_es_403(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    let form = || Form::new().text("texto", "hola");
    for origin in ["https://otro.example.net", "null"] {
        let res = post_to(
            &s.app,
            HOST,
            "cocinas/a",
            form(),
            &[(header::ORIGIN, origin)],
        )
        .await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{origin}");
    }
    for origin in ["https://visor.example.com", "https://v.example.com"] {
        let res = post_to(
            &s.app,
            HOST,
            "cocinas/a",
            form(),
            &[(header::ORIGIN, origin)],
        )
        .await;
        assert_eq!(res.status, StatusCode::CREATED, "{origin}");
    }
    // Sin `Origin` (curl, una app) pasa.
    assert_eq!(
        post(&s.app, "cocinas/a", form()).await.status,
        StatusCode::CREATED
    );
    assert_eq!(usage(&pool, "visor", "cocinas").await.1, 3);
}

#[sqlx::test]
async fn limite_por_ip(pool: PgPool) {
    let s = setup(pool.clone(), &[("MAILBOX_PER_IP_PER_MIN", "2")]).await;
    let from = |ip: &'static str, thread: &'static str| {
        let app = s.app.clone();
        async move {
            post_to(
                &app,
                HOST,
                &format!("cocinas/{thread}"),
                Form::new().text("texto", "hola"),
                &[(CF_IP, ip)],
            )
            .await
        }
    };
    assert_eq!(from("203.0.113.9", "a").await.status, StatusCode::CREATED);
    assert_eq!(from("203.0.113.9", "b").await.status, StatusCode::CREATED);
    let res = from("203.0.113.9", "c").await;
    assert_eq!(res.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(res.header(header::RETRY_AFTER).is_some());
    assert_eq!(from("203.0.113.10", "c").await.status, StatusCode::CREATED);

    // Una IPv6 cuenta por su /64.
    assert_eq!(
        from("2001:db8:1:2::1", "d").await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        from("2001:db8:1:2::2", "d").await.status,
        StatusCode::CREATED
    );
    assert_eq!(
        from("2001:db8:1:2::3", "d").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(usage(&pool, "visor", "cocinas").await.1, 5);
}

#[sqlx::test]
async fn limite_por_hilo(pool: PgPool) {
    let s = setup(pool.clone(), &[("MAILBOX_PER_THREAD_PER_MIN", "2")]).await;
    let from = |ip: &'static str, thread: &'static str| {
        let app = s.app.clone();
        async move {
            post_to(
                &app,
                HOST,
                &format!("cocinas/{thread}"),
                Form::new().text("texto", "hola"),
                &[(CF_IP, ip)],
            )
            .await
        }
    };
    // Aunque cambie la IP.
    assert_eq!(from("203.0.113.1", "a").await.status, StatusCode::CREATED);
    assert_eq!(from("203.0.113.2", "a").await.status, StatusCode::CREATED);
    assert_eq!(
        from("203.0.113.3", "a").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(from("203.0.113.3", "b").await.status, StatusCode::CREATED);
    // El mismo hilo en otro buzón es otro hilo.
    let res = post_to(
        &s.app,
        HOST_LANDING,
        "cocinas/a",
        Form::new().text("texto", "hola"),
        &[],
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED);
}

#[sqlx::test]
async fn topes_de_mensajes_son_507(pool: PgPool) {
    // `chico`: 2 por hilo, 3 en total.
    let s = setup(pool.clone(), &[]).await;
    post_ok(&s.app, "chico/a", "uno").await;
    post_ok(&s.app, "chico/a", "dos").await;
    let res = post(&s.app, "chico/a", Form::new().text("texto", "tres")).await;
    assert_eq!(res.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(
        res.json()["error"],
        "este hilo llegó a su máximo de mensajes"
    );

    // Un hilo nuevo por mensaje no le da la vuelta al tope del buzón.
    post_ok(&s.app, "chico/b", "tres").await;
    let res = post(&s.app, "chico/c", Form::new().text("texto", "cuatro")).await;
    assert_eq!(res.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(
        res.json()["error"],
        "el buzón llegó a su máximo de mensajes"
    );
    assert_eq!(usage(&pool, "visor", "chico").await.1, 3);

    // Al borrar, vuelve a haber lugar.
    assert_eq!(
        api(&s.app, Method::DELETE, "chico/hilos/a").await.json()["borrados"],
        2
    );
    post_ok(&s.app, "chico/c", "cuatro").await;
    usage(&pool, "visor", "chico").await;
}

#[sqlx::test]
async fn buzon_lleno_es_507(pool: PgPool) {
    // `chico`: 1 MB entre fotos y texto.
    let s = setup(pool.clone(), &[]).await;
    let res = post(
        &s.app,
        "chico/a",
        Form::new().text("texto", "grande").photo(&jpeg(MIB + 1)),
    )
    .await;
    assert_eq!(res.status, StatusCode::INSUFFICIENT_STORAGE);
    assert!(photo_keys(&s.store).is_empty());

    let res = post(
        &s.app,
        "chico/a",
        Form::new().text("texto", "cabe").photo(&jpeg(900 * KB)),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED);
    // Lo que queda no alcanza para otra foto de 200 KB.
    let res = post(
        &s.app,
        "chico/b",
        Form::new().text("texto", "no cabe").photo(&jpeg(200 * KB)),
    )
    .await;
    assert_eq!(res.status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(res.json()["error"], "el buzón está lleno");
    assert_eq!(photo_keys(&s.store).len(), 1);
    let (used, count) = usage(&pool, "visor", "chico").await;
    assert_eq!((used, count), ((900 * KB + "cabe".len()) as i64, 1));

    // Lleno hasta el último byte: ni un mensaje de texto cabe.
    sqlx::query(
        "UPDATE mailbox_usage SET used_bytes = $1 WHERE site = 'visor' AND mailbox = 'chico'",
    )
    .bind(MIB as i64)
    .execute(&pool)
    .await
    .unwrap();
    let res = post(&s.app, "chico/b", Form::new().text("texto", "x")).await;
    assert_eq!(res.status, StatusCode::INSUFFICIENT_STORAGE);
}

#[sqlx::test]
async fn turnstile(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    let with_token = |token: &str| {
        Form::new()
            .text("cf-turnstile-response", token)
            .text("texto", "hola")
    };

    let res = post(&s.app, "seguro/a", Form::new().text("texto", "hola")).await;
    assert_eq!(res.status, StatusCode::FORBIDDEN);
    assert_eq!(s.verifier.calls(), 0);
    for token in ["malo", "otro-host", ""] {
        let res = post(&s.app, "seguro/a", with_token(token)).await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{token:?}");
    }

    let res = post(&s.app, "seguro/a", with_token("bueno").photo(&jpeg(1000))).await;
    assert_eq!(res.status, StatusCode::CREATED);
    assert_eq!(photo_keys(&s.store).len(), 1);

    // El token después de las fotos no sirve: no se escribe nada antes de
    // verificar.
    let calls = s.verifier.calls();
    let res = post(
        &s.app,
        "seguro/a",
        Form::new()
            .text("texto", "hola")
            .photo(&jpeg(1000))
            .text("cf-turnstile-response", "bueno"),
    )
    .await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    assert_eq!(s.verifier.calls(), calls);
    assert_eq!(photo_keys(&s.store).len(), 1);

    // Cloudflare caído: se rechaza (cerrado ante fallas).
    s.verifier.set_down(true);
    let res = post(&s.app, "seguro/a", with_token("bueno")).await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(res.header(header::RETRY_AFTER), Some("10"));
    s.verifier.set_down(false);

    // Un buzón sin Turnstile ignora el token y no llama a Cloudflare.
    let calls = s.verifier.calls();
    let res = post(&s.app, "cocinas/a", with_token("malo")).await;
    assert_eq!(res.status, StatusCode::CREATED);
    assert_eq!(s.verifier.calls(), calls);

    assert_eq!(usage(&pool, "visor", "seguro").await.1, 1);
}

/// Un cuerpo que manda lo que le pasen por el canal y termina al soltarlo.
fn channel_body() -> (mpsc::UnboundedSender<Result<Bytes, std::io::Error>>, Body) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let body = Body::from_stream(stream::poll_fn(move |cx| rx.poll_recv(cx)));
    (tx, body)
}

#[sqlx::test]
async fn cuerpo_quieto_es_408(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    let mut body = Form::new().text("texto", "hola").photo(&jpeg(1000)).build();
    body.truncate(body.len() - 200);
    let (tx, stalled) = channel_body();
    tx.send(Ok(Bytes::from(body))).unwrap();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/_buzon/cocinas/a")
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, content_type())
        .body(stalled)
        .unwrap();
    let res = request(&s.app, req).await;
    assert_eq!(res.status, StatusCode::REQUEST_TIMEOUT);
    drop(tx);
    assert!(photo_keys(&s.store).is_empty());
    assert_eq!(usage(&pool, "visor", "cocinas").await, (0, 0));
}

#[sqlx::test]
async fn sin_lugar_para_fotos_es_503(pool: PgPool) {
    let s = setup(
        pool.clone(),
        &[
            ("MAILBOX_MAX_CONCURRENT", "1"),
            ("UPLOAD_IDLE_TIMEOUT_SECS", "5"),
        ],
    )
    .await;
    // Uno que se queda a media foto, con el lugar tomado.
    let mut body = Form::new()
        .text("texto", "lento")
        .photo(&jpeg(1000))
        .build();
    body.truncate(body.len() - 200);
    let (tx, slow) = channel_body();
    tx.send(Ok(Bytes::from(body))).unwrap();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/_buzon/cocinas/a")
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, content_type())
        .body(slow)
        .unwrap();
    let first = tokio::spawn({
        let app = s.app.clone();
        async move { request(&app, req).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    let res = post(
        &s.app,
        "cocinas/b",
        Form::new().text("texto", "otra").photo(&jpeg(1000)),
    )
    .await;
    assert_eq!(res.status, StatusCode::SERVICE_UNAVAILABLE);
    // Sin fotos no hace falta lugar.
    post_ok(&s.app, "cocinas/b", "solo texto").await;

    drop(tx);
    assert_eq!(first.await.unwrap().status, StatusCode::BAD_REQUEST);
    usage(&pool, "visor", "cocinas").await;
}

#[sqlx::test]
async fn leer_requiere_la_llave_del_sitio(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    post_ok(&s.app, "cocinas/a", "de visor").await;
    let landing_id = {
        let res = post_to(
            &s.app,
            HOST_LANDING,
            "cocinas/a",
            Form::new().text("texto", "de landing"),
            &[],
        )
        .await;
        res.json()["id"].as_str().unwrap().to_string()
    };

    let uri = "/_api/buzon/cocinas/mensajes";
    let res = send(&s.app, Method::GET, Some(HOST), uri, &[]).await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);
    // La llave de landing no abre el buzón de visor.
    let landing_key = auth(TOKEN_LANDING);
    let res = send(
        &s.app,
        Method::GET,
        Some(HOST),
        uri,
        &[(header::AUTHORIZATION, &landing_key)],
    )
    .await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);

    // Cada llave ve solo el `cocinas` de su sitio.
    let res = send(
        &s.app,
        Method::GET,
        Some(HOST_LANDING),
        uri,
        &[(header::AUTHORIZATION, &landing_key)],
    )
    .await;
    assert_eq!(ids_of(&res), vec![landing_id.clone()]);
    let res = api(&s.app, Method::GET, "cocinas/mensajes").await;
    assert_eq!(res.json()["mensajes"][0]["texto"], "de visor");
    assert_eq!(res.json()["mensajes"].as_array().unwrap().len(), 1);

    // Ni marcar ni borrar lo de otro sitio.
    let res = mark_read(&s.app, "cocinas", json!([landing_id])).await;
    assert_eq!(res.json()["marcados"], 0);
    let res = api(
        &s.app,
        Method::DELETE,
        &format!("cocinas/mensajes/{landing_id}"),
    )
    .await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    assert_eq!(usage(&pool, "landing", "cocinas").await.1, 1);

    // Un buzón que no es del sitio.
    let res = api(&s.app, Method::GET, "nada/mensajes").await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

const READ_TOKEN: &str = "llave-de-lectura-de-al-menos-32-caracteres";

/// Una petición a `host` con la llave de lectura de `visor/cocinas`.
async fn as_reader(
    app: &Router,
    method: Method,
    host: &str,
    uri: &str,
    body: &'static str,
) -> TestResponse {
    let key = auth(READ_TOKEN);
    send_body(
        app,
        method,
        Some(host),
        uri,
        &[
            (header::AUTHORIZATION, key.as_str()),
            (header::CONTENT_TYPE, "application/json"),
        ],
        Body::from(body),
    )
    .await
}

#[sqlx::test]
async fn la_llave_de_lectura_lee_y_marca(pool: PgPool) {
    let s = setup(pool, &[("MAILBOX_VISOR__COCINAS_READ_TOKEN", READ_TOKEN)]).await;
    let photo = jpeg(2 * KB);
    let form = Form::new().text("texto", "con foto").photo(&photo);
    assert_eq!(
        post(&s.app, "cocinas/a", form).await.status,
        StatusCode::CREATED
    );

    let uri = "/_api/buzon/cocinas/mensajes?no_leidos=1&limite=10";
    let res = as_reader(&s.app, Method::GET, HOST, uri, "").await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.header(header::CACHE_CONTROL), Some("no-store"));
    let id = ids_of(&res)[0].clone();
    let photo_id = res.json()["mensajes"][0]["fotos"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let photo_uri = format!("/_api/buzon/cocinas/fotos/{photo_id}");
    let res = as_reader(&s.app, Method::GET, HOST, &photo_uri, "").await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.body, photo);

    let key = auth(READ_TOKEN);
    let res = send_body(
        &s.app,
        Method::POST,
        Some(HOST),
        "/_api/buzon/cocinas/leidos",
        &[
            (header::AUTHORIZATION, key.as_str()),
            (header::CONTENT_TYPE, "application/json"),
        ],
        Body::from(json!({ "ids": [id] }).to_string()),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json()["marcados"], 1);
    let res = as_reader(&s.app, Method::GET, HOST, uri, "").await;
    assert!(ids_of(&res).is_empty());

    // La del sitio sigue abriendo todo.
    let res = api(&s.app, Method::DELETE, &format!("cocinas/mensajes/{id}")).await;
    assert_eq!(res.status, StatusCode::NO_CONTENT);
}

#[sqlx::test]
async fn la_llave_de_lectura_no_abre_nada_mas(pool: PgPool) {
    let s = setup(
        pool.clone(),
        &[("MAILBOX_VISOR__COCINAS_READ_TOKEN", READ_TOKEN)],
    )
    .await;
    let id = post_ok(&s.app, "cocinas/a", "se queda").await;
    let site_key = auth(TOKEN_VISOR);
    let page = "/_api/archivos/cocinas/index.html";
    let res = send_body(
        &s.app,
        Method::PUT,
        Some(HOST),
        page,
        &[(header::AUTHORIZATION, &site_key)],
        Body::from("original"),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED);

    let message = format!("/_api/buzon/cocinas/mensajes/{id}");
    for (method, uri) in [
        // Publicar, borrar, listar archivos y ver el uso.
        (Method::PUT, page),
        (Method::PUT, "/_api/archivos/nueva.html"),
        (Method::DELETE, page),
        (Method::DELETE, "/_api/archivos/cocinas/"),
        (Method::GET, "/_api/archivos"),
        (Method::GET, "/_api/uso"),
        // Borrar mensajes.
        (Method::DELETE, message.as_str()),
        (Method::DELETE, "/_api/buzon/cocinas/hilos/a"),
        // Otro buzón del sitio, uno que no existe y rutas disfrazadas.
        (Method::GET, "/_api/buzon/seguro/mensajes"),
        (Method::POST, "/_api/buzon/seguro/leidos"),
        (Method::GET, "/_api/buzon/nada/mensajes"),
        (Method::GET, "/_api/buzon/s%65guro/mensajes"),
        (Method::GET, "/_api/buzon/cocinas/../seguro/mensajes"),
        (Method::GET, "/_api/no-existe"),
    ] {
        let res = as_reader(&s.app, method.clone(), HOST, uri, "otro").await;
        assert_eq!(res.status, StatusCode::FORBIDDEN, "{method} {uri}");
    }
    // En otro sitio no es una llave, aunque su buzón se llame igual.
    let uri = "/_api/buzon/cocinas/mensajes";
    let res = as_reader(&s.app, Method::GET, HOST_LANDING, uri, "").await;
    assert_eq!(res.status, StatusCode::UNAUTHORIZED);

    // Nada cambió.
    assert_eq!(usage(&pool, "visor", "cocinas").await.1, 1);
    let res = send(&s.app, Method::GET, Some(HOST), "/cocinas/", &[]).await;
    assert_eq!(res.body, "original");
    let res = send(&s.app, Method::GET, Some(HOST), "/nueva.html", &[]).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn paginacion_y_filtros(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    let mut ids = Vec::new();
    for (thread, text) in [("a", "1"), ("b", "2"), ("a", "3"), ("b", "4"), ("a", "5")] {
        ids.push(post_ok(&s.app, &format!("cocinas/{thread}"), text).await);
    }

    // Página por página, sin repetir ni saltar.
    let mut seen = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let uri = match &after {
            None => "cocinas/mensajes?limite=2".to_string(),
            Some(a) => format!("cocinas/mensajes?limite=2&despues={a}"),
        };
        let res = api(&s.app, Method::GET, &uri).await;
        assert_eq!(res.status, StatusCode::OK);
        let page = ids_of(&res);
        let next = res.json()["siguiente"].clone();
        if page.is_empty() {
            assert_eq!(next, Value::Null);
            break;
        }
        assert_eq!(next.as_str(), page.last().map(String::as_str));
        after = next.as_str().map(str::to_string);
        seen.extend(page);
    }
    assert_eq!(seen, ids);

    let res = api(&s.app, Method::GET, "cocinas/mensajes?hilo=a").await;
    assert_eq!(
        ids_of(&res),
        vec![ids[0].clone(), ids[2].clone(), ids[4].clone()]
    );

    // Marcar leídos: los ajenos y los repetidos no cuentan.
    let res = mark_read(
        &s.app,
        "cocinas",
        json!([ids[0], ids[1], ids[0], Uuid::now_v7().to_string()]),
    )
    .await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json()["marcados"], 2);
    assert_eq!(
        mark_read(&s.app, "cocinas", json!([ids[0]])).await.json()["marcados"],
        0
    );
    let res = api(&s.app, Method::GET, "cocinas/mensajes?no_leidos=1").await;
    assert_eq!(ids_of(&res), ids[2..].to_vec());
    let res = api(&s.app, Method::GET, "cocinas/mensajes?no_leidos=1&hilo=a").await;
    assert_eq!(ids_of(&res), vec![ids[2].clone(), ids[4].clone()]);
    let res = api(&s.app, Method::GET, "cocinas/mensajes").await;
    assert_eq!(res.json()["mensajes"][0]["leido"], true);

    for bad in [
        "cocinas/mensajes?limite=0",
        "cocinas/mensajes?limite=201",
        "cocinas/mensajes?despues=no-es-uuid",
        "cocinas/mensajes?no_leidos=si",
        "cocinas/mensajes?hilo=a%20b",
    ] {
        assert_eq!(
            api(&s.app, Method::GET, bad).await.status,
            StatusCode::BAD_REQUEST,
            "{bad}"
        );
    }
    for bad in [
        json!(["no-es-uuid"]),
        json!("x"),
        json!((0..1001).map(|_| ids[0].clone()).collect::<Vec<_>>()),
    ] {
        let res = mark_read(&s.app, "cocinas", bad).await;
        assert_eq!(res.status, StatusCode::BAD_REQUEST);
    }
}

#[sqlx::test]
async fn borrar_mensaje_e_hilo(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    let res = post(
        &s.app,
        "cocinas/a",
        Form::new()
            .text("texto", "con fotos")
            .photo(&jpeg(1000))
            .photo(&png(2000)),
    )
    .await;
    let id = res.json()["id"].as_str().unwrap().to_string();
    post_ok(&s.app, "cocinas/a", "otro de a").await;
    let keep = post_ok(&s.app, "cocinas/b", "de b").await;
    let res = api(&s.app, Method::GET, "cocinas/mensajes").await;
    let photo_id = res.json()["mensajes"][0]["fotos"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(photo_keys(&s.store).len(), 2);

    let res = api(&s.app, Method::DELETE, &format!("cocinas/mensajes/{id}")).await;
    assert_eq!(res.status, StatusCode::NO_CONTENT);
    assert!(photo_keys(&s.store).is_empty());
    let res = api(&s.app, Method::DELETE, &format!("cocinas/mensajes/{id}")).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = api(&s.app, Method::GET, &format!("cocinas/fotos/{photo_id}")).await;
    assert_eq!(res.status, StatusCode::NOT_FOUND);
    let res = api(&s.app, Method::DELETE, "cocinas/mensajes/no-es-uuid").await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        usage(&pool, "visor", "cocinas").await,
        (("otro de a".len() + "de b".len()) as i64, 2)
    );

    let res = api(&s.app, Method::DELETE, "cocinas/hilos/a").await;
    assert_eq!(res.status, StatusCode::OK);
    assert_eq!(res.json()["borrados"], 1);
    let res = api(&s.app, Method::DELETE, "cocinas/hilos/a").await;
    assert_eq!(res.json()["borrados"], 0);
    let res = api(&s.app, Method::DELETE, "cocinas/hilos/a%20b").await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    let res = api(&s.app, Method::GET, "cocinas/mensajes").await;
    assert_eq!(ids_of(&res), vec![keep]);
    assert_eq!(
        usage(&pool, "visor", "cocinas").await,
        ("de b".len() as i64, 1)
    );
}

#[sqlx::test]
async fn limpieza_de_fotos_huerfanas(pool: PgPool) {
    let s = setup(pool.clone(), &[]).await;
    let res = post(
        &s.app,
        "cocinas/a",
        Form::new().text("texto", "registrada").photo(&jpeg(1000)),
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED);
    let registered = photo_keys(&s.store);

    let now = SystemTime::now();
    let id_at = |secs_ago: u64| {
        let d = (now - Duration::from_secs(secs_ago))
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        Uuid::new_v7(Timestamp::from_unix(
            NoContext,
            d.as_secs(),
            d.subsec_nanos(),
        ))
    };
    let old = format!("_buzon/visor/cocinas/a/{}", id_at(2 * 60 * 60));
    let young = format!("_buzon/visor/cocinas/a/{}", id_at(10 * 60));
    let unknown = "_buzon/visor/cocinas/a/foto.jpg".to_string();
    let other_site = format!("_buzon/landing/cocinas/a/{}", id_at(2 * 60 * 60));
    for key in [&old, &young, &unknown, &other_site] {
        s.store
            .put(
                &ObjectKey::new(key.as_str()).unwrap(),
                stream::once(async { Ok(Bytes::from_static(b"x")) }).boxed(),
            )
            .await
            .unwrap();
    }

    let report = sweep::sweep_site(&pool, s.store.as_ref(), "visor", now)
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
    let keys = photo_keys(&s.store);
    assert!(!keys.contains(&old));
    for kept in registered.iter().chain([&young, &unknown, &other_site]) {
        assert!(keys.contains(kept), "{kept}");
    }
}
