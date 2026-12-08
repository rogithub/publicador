//! Etapa 5: avisos por ntfy al llegar un mensaje y retención de hilos
//! viejos. Contra el `Router` con `MemoryStore`, un ntfy falso y, para el
//! cliente real, un servidor HTTP local.

#![allow(clippy::unwrap_used)]

mod common;

use std::{
    sync::{
        atomic::{AtomicU16, Ordering},
        Arc,
    },
    time::{Duration, SystemTime},
};

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    routing, Router,
};
use publicador::{
    config::{Config, NtfyConfig},
    mailbox::{
        db::{self, Target},
        retention::{self, RetentionReport},
        Thread,
    },
    notify::{payload, FakeMode, FakeNotifier, Notice, Notifier, NotifyError, NtfyNotifier},
    secret::Secret,
    store::{MemoryStore, Store},
    turnstile::FakeVerifier,
};
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::sync::mpsc;

use common::{
    buzon::{api, jpeg, photo_keys, post, post_ok, post_to, usage, Form, CF_IP},
    config_with, test_app_notify, HOST, HOST_LANDING,
};

const TOPIC: &str = "jonas-cocinas";

/// `visor` tiene `cocinas` (avisa a [`TOPIC`]), `mudo` (no avisa) y `corto`
/// (retención de 10 días). `landing` tiene su propio `cocinas`.
const BASE: &[(&str, &str)] = &[
    ("SITE_MAILBOXES_VISOR", "cocinas,mudo,corto"),
    ("MAILBOX_VISOR__COCINAS_NTFY_TOPIC", TOPIC),
    ("MAILBOX_VISOR__CORTO_RETENTION_DAYS", "10"),
    ("SITE_MAILBOXES_LANDING", "cocinas"),
    ("NTFY_URL", "http://no-se-usa"),
    ("NTFY_TOKEN", "token-de-ntfy-que-no-se-usa"),
    ("MAILBOX_PER_IP_PER_MIN", "1000"),
    ("MAILBOX_PER_THREAD_PER_MIN", "1000"),
    ("OLD_OBJECT_GRACE_SECS", "0"),
];

struct Setup {
    app: Router,
    store: Arc<MemoryStore>,
    notifier: Arc<FakeNotifier>,
    config: Config,
}

async fn setup(pool: PgPool) -> Setup {
    let store = Arc::new(MemoryStore::new());
    let notifier = Arc::new(FakeNotifier::new());
    let app = test_app_notify(
        pool,
        Arc::clone(&store),
        Arc::new(FakeVerifier::new(HOST)),
        Some(Arc::clone(&notifier)),
        config_with(BASE),
    )
    .await;
    Setup {
        app,
        store,
        notifier,
        config: config_with(BASE),
    }
}

#[sqlx::test]
async fn el_aviso_no_lleva_el_contenido(pool: PgPool) {
    let s = setup(pool).await;
    let form = Form::new()
        .text("texto", "El cajón secreto de la izquierda")
        .text("nombre", "Elizabeth Ejemplo")
        .text("datos", r#"{"marca":"dato-privado-123"}"#)
        .photo(&jpeg(2000))
        .photo(&jpeg(3000));
    let ip = "203.0.113.77";
    let res = post_to(&s.app, HOST, "cocinas/k3x9a2m7qp", form, &[(CF_IP, ip)]).await;
    assert_eq!(res.status, StatusCode::CREATED, "{:?}", res.body);

    assert!(s.notifier.wait_for(1).await, "no llegó el aviso");
    let sent = s.notifier.sent();
    assert_eq!(sent.len(), 1);
    let (topic, notice) = &sent[0];
    assert_eq!(topic, TOPIC);
    assert_eq!(
        notice,
        &Notice {
            site: "visor".into(),
            mailbox: "cocinas".into(),
            thread: "k3x9a2m7qp".into(),
            photos: 2,
        }
    );
    // Lo que de verdad sale hacia ntfy.
    let wire = payload(topic, notice).to_string();
    for private in [
        "cajón",
        "secreto",
        "Elizabeth",
        "dato-privado-123",
        "marca",
        ip,
    ] {
        assert!(
            !wire.contains(private),
            "el aviso lleva '{private}': {wire}"
        );
    }
}

#[sqlx::test]
async fn ntfy_caido_no_pierde_el_mensaje(pool: PgPool) {
    let s = setup(pool).await;
    for mode in [FakeMode::Retry, FakeMode::Fatal] {
        s.notifier.set_mode(mode);
        let before = s.notifier.sent().len();
        let id = post_ok(&s.app, "cocinas/k3x9", "hola").await;
        assert!(s.notifier.wait_for(before + 1).await, "{mode:?}");

        let res = api(&s.app, Method::GET, "cocinas/mensajes?hilo=k3x9").await;
        assert_eq!(res.status, StatusCode::OK);
        let ids: Vec<Value> = res.json()["mensajes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].clone())
            .collect();
        assert!(ids.contains(&json!(id)), "{mode:?}");
    }
}

#[sqlx::test]
async fn solo_avisa_lo_que_se_guardo_en_buzones_con_tema(pool: PgPool) {
    let s = setup(pool).await;
    // Buzón sin tema.
    post_ok(&s.app, "mudo/k3x9", "hola").await;
    // Rechazado: sin texto.
    let res = post(&s.app, "cocinas/k3x9", Form::new().text("nombre", "x")).await;
    assert_eq!(res.status, StatusCode::BAD_REQUEST);
    // Rechazado: hilo inválido.
    let res = post(&s.app, "cocinas/..", Form::new().text("texto", "x")).await;
    assert_ne!(res.status, StatusCode::CREATED);
    // El otro sitio tiene un `cocinas` sin tema.
    let res = post_to(
        &s.app,
        HOST_LANDING,
        "cocinas/k3x9",
        Form::new().text("texto", "hola"),
        &[],
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED);

    // El único que avisa.
    post_ok(&s.app, "cocinas/bueno", "hola").await;
    assert!(s.notifier.wait_for(1).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let sent = s.notifier.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].1.thread, "bueno");
}

/// Un ntfy de mentira en `127.0.0.1`: guarda cada petición y responde con
/// el status que se le diga.
struct FakeNtfy {
    url: String,
    status: Arc<AtomicU16>,
    seen: mpsc::UnboundedReceiver<(Uri, HeaderMap, Bytes)>,
}

async fn fake_ntfy() -> FakeNtfy {
    type Shared = (
        Arc<AtomicU16>,
        mpsc::UnboundedSender<(Uri, HeaderMap, Bytes)>,
    );
    async fn handle(
        State((status, tx)): State<Shared>,
        uri: Uri,
        headers: HeaderMap,
        body: Bytes,
    ) -> StatusCode {
        tx.send((uri, headers, body)).unwrap();
        StatusCode::from_u16(status.load(Ordering::Relaxed)).unwrap()
    }
    let status = Arc::new(AtomicU16::new(200));
    let (tx, seen) = mpsc::unbounded_channel();
    let app = Router::new()
        .route("/", routing::post(handle))
        .with_state((Arc::clone(&status), tx));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    FakeNtfy {
        url: format!("http://{addr}"),
        status,
        seen,
    }
}

#[tokio::test]
async fn el_cliente_de_ntfy_publica_con_el_token() {
    let mut ntfy = fake_ntfy().await;
    let token = "tk_token-de-prueba";
    let client = NtfyNotifier::new(&NtfyConfig {
        url: ntfy.url.clone(),
        token: Secret::new(token),
    })
    .unwrap();
    let notice = Notice {
        site: "visor".into(),
        mailbox: "cocinas".into(),
        thread: "k3x9".into(),
        photos: 1,
    };

    client.send(TOPIC, &notice).await.unwrap();
    let (uri, headers, body) = ntfy.seen.recv().await.unwrap();
    assert_eq!(uri.path(), "/");
    assert_eq!(headers["authorization"], format!("Bearer {token}").as_str());
    assert_eq!(headers["content-type"], "application/json");
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body, payload(TOPIC, &notice));

    ntfy.status.store(500, Ordering::Relaxed);
    let err = client.send(TOPIC, &notice).await.unwrap_err();
    assert!(matches!(err, NotifyError::Retry(_)), "{err:?}");
    ntfy.status.store(403, Ordering::Relaxed);
    let err = client.send(TOPIC, &notice).await.unwrap_err();
    assert!(matches!(err, NotifyError::Fatal(_)), "{err:?}");
    assert!(!err.to_string().contains(token));
}

#[tokio::test]
async fn ntfy_que_no_responde_se_reintenta() {
    // Un puerto donde no escucha nadie.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let token = "tk_token-de-prueba";
    let client = NtfyNotifier::new(&NtfyConfig {
        url,
        token: Secret::new(token),
    })
    .unwrap();
    let notice = Notice {
        site: "visor".into(),
        mailbox: "cocinas".into(),
        thread: "k3x9".into(),
        photos: 0,
    };
    let err = client.send(TOPIC, &notice).await.unwrap_err();
    assert!(matches!(err, NotifyError::Retry(_)), "{err:?}");
    assert!(!err.to_string().contains(token));
}

// --- Retención ---

/// Hace que los mensajes de un hilo parezcan de hace `days` días.
async fn age(pool: &PgPool, site: &str, mailbox: &str, thread: &str, days: i32) {
    sqlx::query(
        "UPDATE messages SET created_at = now() - make_interval(days => $4)
         WHERE site = $1 AND mailbox = $2 AND thread = $3",
    )
    .bind(site)
    .bind(mailbox)
    .bind(thread)
    .bind(days)
    .execute(pool)
    .await
    .unwrap();
}

async fn threads(pool: &PgPool, site: &str, mailbox: &str) -> Vec<(String, i64)> {
    sqlx::query_as(
        "SELECT thread, count(*) FROM messages WHERE site = $1 AND mailbox = $2
         GROUP BY thread ORDER BY thread",
    )
    .bind(site)
    .bind(mailbox)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn expire(s: &Setup, pool: &PgPool, site: &str, mailbox: &str) -> RetentionReport {
    let site_cfg = s.config.sites.iter().find(|x| x.name == site).unwrap();
    let mailbox_cfg = site_cfg.mailbox(mailbox).unwrap();
    let store: Arc<dyn Store> = s.store.clone();
    retention::expire_mailbox(
        pool,
        &store,
        site,
        mailbox_cfg,
        SystemTime::now(),
        Duration::ZERO,
    )
    .await
    .unwrap()
}

#[sqlx::test]
async fn borra_los_hilos_viejos_con_sus_fotos(pool: PgPool) {
    let s = setup(pool.clone()).await;
    let with_photo = |text: &str, n: usize| Form::new().text("texto", text).photo(&jpeg(n));

    // `viejo`: dos mensajes con foto, de hace 200 días.
    for (i, n) in [1000, 2000].into_iter().enumerate() {
        let res = post(&s.app, "cocinas/viejo", with_photo(&format!("v{i}"), n)).await;
        assert_eq!(res.status, StatusCode::CREATED);
    }
    age(&pool, "visor", "cocinas", "viejo", 200).await;
    // `mixto`: uno viejo y uno de hoy.
    post_ok(&s.app, "cocinas/mixto", "antes").await;
    age(&pool, "visor", "cocinas", "mixto", 200).await;
    let res = post(&s.app, "cocinas/mixto", with_photo("ahora", 500)).await;
    assert_eq!(res.status, StatusCode::CREATED);
    // `reciente`: dentro del plazo (183 días).
    post_ok(&s.app, "cocinas/reciente", "hace poco").await;
    age(&pool, "visor", "cocinas", "reciente", 100).await;
    // El mismo hilo en otro buzón y en otro sitio, igual de viejo.
    post_ok(&s.app, "mudo/viejo", "otro buzón").await;
    age(&pool, "visor", "mudo", "viejo", 200).await;
    let res = post_to(
        &s.app,
        HOST_LANDING,
        "cocinas/viejo",
        with_photo("otro sitio", 700),
        &[],
    )
    .await;
    assert_eq!(res.status, StatusCode::CREATED);
    age(&pool, "landing", "cocinas", "viejo", 200).await;

    assert_eq!(photo_keys(&s.store).len(), 4);
    let (bytes_before, _) = usage(&pool, "visor", "cocinas").await;

    let report = expire(&s, &pool, "visor", "cocinas").await;
    assert_eq!(
        report,
        RetentionReport {
            threads: 1,
            messages: 2,
            photos: 2
        }
    );
    assert_eq!(
        threads(&pool, "visor", "cocinas").await,
        vec![("mixto".into(), 2), ("reciente".into(), 1)]
    );
    let (bytes_after, count_after) = usage(&pool, "visor", "cocinas").await;
    assert_eq!(count_after, 3);
    assert!(
        bytes_after < bytes_before - 3000,
        "{bytes_before} → {bytes_after}"
    );
    // Las fotos de `viejo` ya no están; las de `mixto` y de `landing`, sí.
    let keys = photo_keys(&s.store);
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert!(keys
        .iter()
        .all(|k| !k.starts_with("_buzon/visor/cocinas/viejo/")));

    // Lo demás no se tocó.
    assert_eq!(threads(&pool, "visor", "mudo").await.len(), 1);
    assert_eq!(threads(&pool, "landing", "cocinas").await.len(), 1);
    usage(&pool, "visor", "mudo").await;
    usage(&pool, "landing", "cocinas").await;

    // Correr otra vez no hace nada.
    assert_eq!(
        expire(&s, &pool, "visor", "cocinas").await,
        RetentionReport::default()
    );
}

#[sqlx::test]
async fn cada_buzon_usa_su_plazo(pool: PgPool) {
    let s = setup(pool.clone()).await;
    post_ok(&s.app, "corto/h1", "de hace 20 días").await;
    age(&pool, "visor", "corto", "h1", 20).await;
    post_ok(&s.app, "corto/h2", "de hace 5 días").await;
    age(&pool, "visor", "corto", "h2", 5).await;
    post_ok(&s.app, "cocinas/h1", "de hace 20 días").await;
    age(&pool, "visor", "cocinas", "h1", 20).await;

    assert_eq!(expire(&s, &pool, "visor", "corto").await.threads, 1);
    assert_eq!(expire(&s, &pool, "visor", "cocinas").await.threads, 0);
    assert_eq!(
        threads(&pool, "visor", "corto").await,
        vec![("h2".into(), 1)]
    );
    usage(&pool, "visor", "corto").await;
}

#[sqlx::test]
async fn un_mensaje_nuevo_salva_al_hilo(pool: PgPool) {
    let s = setup(pool.clone()).await;
    post_ok(&s.app, "cocinas/k3x9", "viejo").await;
    age(&pool, "visor", "cocinas", "k3x9", 200).await;
    let cutoff = retention::cutoff(SystemTime::now(), Duration::from_secs(183 * 86_400));
    let found = db::stale_threads(&pool, "visor", "cocinas", cutoff)
        .await
        .unwrap();
    assert_eq!(found, vec!["k3x9".to_string()]);

    // Llega un mensaje entre la búsqueda y el borrado.
    post_ok(&s.app, "cocinas/k3x9", "nuevo").await;
    let thread = Thread::new("k3x9").unwrap();
    let (count, keys) = db::delete(
        &pool,
        "visor",
        "cocinas",
        Target::StaleThread {
            thread: &thread,
            cutoff,
        },
    )
    .await
    .unwrap();
    assert_eq!((count, keys.len()), (0, 0));
    assert_eq!(
        threads(&pool, "visor", "cocinas").await,
        vec![("k3x9".into(), 2)]
    );
    usage(&pool, "visor", "cocinas").await;
}
