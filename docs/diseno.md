# Diseño de publicador (etapa 0, aprobado el 7 dic 2026)

Decisiones de diseño que valen para todas las etapas. Si una etapa cambia algo de
aquí, se actualiza este archivo en el mismo commit.

## Ajustes del revisor (aprobados el 7 dic 2026)

Dudas resueltas: 1 clave versionada; 2 rutas solo ASCII, documentado; 3 la
llave del sitio lee sus buzones (Rodrigo corrige la ficha); 4 tope propio por
buzón; 5 el Service es solo ClusterIP; 6 y 8 de acuerdo; 7 se verifica en la
etapa 1.

1. **Subidas lentas (etapa 3):** timeout por inactividad (30 s sin bytes) y
   total (10 min), los dos configurables, dentro de `upload.rs`. La espera por
   el semáforo también tiene límite (5 s); si no hay lugar, 503 con
   `Retry-After`.
2. **Errores sin caché:** 404, 401, 413, 429, 5xx y todo `/_api/` con
   `Cache-Control: no-store`. Se pone en `error.rs` (etapa 1) y con una capa
   sobre `/_api` (etapa 3).
3. **Multipart abortado:** el README pide la regla de lifecycle
   `AbortIncompleteMultipartUpload` (1 día) en el bucket; la pone Rodrigo.
4. **Sitios que salen de `SITES`:** no se borran; al arrancar se avisa en el log.
5. **Disponibilidad:** `/readyz` depende solo de Postgres; el README dice que
   servir depende de Postgres. *(Revisión de la etapa 1: MinIO ya no da 503,
   porque con una réplica un parpadeo de MinIO sacaría al pod del Service y
   tumbaría también los `HEAD` y `304`, que no lo tocan. Su estado queda en el
   log y en el cuerpo de `/readyz`.)*


## 1. Crate de S3: `object_store` 0.14 (feature `aws`)

| | `object_store` | `aws-sdk-s3` | `rust-s3` |
|---|---|---|---|
| Streaming al subir | `put_multipart` + `WriteMultipart` (partes de 5 MB) | sí (`ByteStream`) | `put_object_stream` |
| Streaming al leer, con `Range` | `get_opts` (rango) → stream | sí | sí |
| MinIO (path-style, http) | `with_virtual_hosted_style_request(false)`, `with_allow_http(true)` | `force_path_style` | sí |
| Mantenimiento | Apache Arrow, muy activo | AWS, activo | irregular |
| Peso de compilación | medio (reqwest + rustls + aws-lc-rs) | **muy pesado** (código generado, binario grande) | ligero |

**Elijo `object_store`.** Cumple todo con una API pequeña y estable. Riesgo: usa
`aws-lc-rs`, que necesita un compilador de C al construir. `rust:1.98.0-bookworm`
lo trae; lo confirmo en la etapa 1 con `cargo build` en el Containerfile y con
`cargo audit`.

Para la versión en memoria **no** uso `object_store::memory::InMemory`. Escribo
una propia de ~60 líneas que permite **inyectar fallas**: cortar una subida a la
mitad o marcar el almacenamiento como caído. Así, el trait tiene dos
implementaciones reales.

## 2. Crates nuevos respecto a `urlshortener`

| Crate | Para qué |
|---|---|
| `object_store` (`aws`) | MinIO |
| `async-trait` | `Arc<dyn Store>` (ya viene con `object_store`) |
| `bytes`, `futures-util` | streams de cuerpo (ya vienen con axum) |
| `sha2` | ETag fuerte = sha256 del contenido, calculado al subir |
| `uuid` (`v7`) + feature `uuid` de sqlx | versiones de objeto y, después, ids del buzón (ordenables por tiempo, tipo nativo en Postgres) |
| `percent-encoding` | decodificar la ruta antes de validarla (ya viene con `url`) |
| `reqwest` (rustls), etapas 4-5 | Turnstile y ntfy (es el mismo que usa `object_store`) |
| `multer`, etapa 4 | `multipart/form-data` del buzón. Es el que usa axum por dentro; se usa directo porque su `Field` es `'static` y pasa en streaming a `Store::put` |

Lo que **no** agrego, porque es poco código y propio: limitador de velocidad
(sin `governor`), tabla de tipos por extensión (sin `mime_guess`) y detección de
JPG/PNG/WebP por sus bytes mágicos (sin `infer`). `rand`/`url` se van si no se
usan.

## 3. Módulos (`src/`)

| Módulo | Responsabilidad |
|---|---|
| `main.rs` | logs JSON, config, pool, migraciones, `S3Store`, tareas de fondo, `serve` y apagado (como `urlshortener`) |
| `lib.rs` | `AppState { pool, store, config, limiter, uploads, mailbox_limiter, mailbox_slots, verifier, notices }` y `app(state) -> Router` |
| `config.rs` | `Config::from_lookup`, falla al arrancar. Sin `Debug` (o con `Debug` que oculta) |
| `secret.rs` | `Secret`: llaves, contraseña de MinIO y `DATABASE_URL`; su `Debug` imprime `***` y no tiene `Display` |
| `site.rs` | `Site` (la llave es un `Secret`), `parse_sites`, `Sites` (host → `Arc<Site>`) |
| `usage.rs` | tabla `site_usage`: crear las filas al arrancar y avisar de los sitios que salieron de `SITES` (en la etapa 3 suma el bloqueo de la cuota) |
| `host.rs` | `normalize_host` (copiado) y el extractor `ResolvedSite` (404 si el host es desconocido) |
| `auth.rs` | middleware de `/_api`: compara la llave en tiempo constante **contra el sitio del host** y registra el nombre del sitio |
| `path.rs` | `SafePath` y `SafePrefix`, que solo se construyen validados |
| `content_type.rs` | `resolve(declarado, &SafePath) -> String` |
| `store/{mod,s3,memory}.rs` | trait `Store`, `ObjectKey`, `StoreError` y las dos implementaciones |
| `upload.rs` | envuelve el stream del cuerpo: cuenta bytes, corta al pasar el límite y calcula el sha256 |
| `files.rs` | lógica de archivos en Postgres: buscar, registrar con cuota, borrar, borrar carpeta, listar y uso |
| `quota.rs` | `check(usado, viejo, nuevo, límite)`, una función pura |
| `serve.rs` | GET/HEAD públicos: `index.html`, condicionales, `Range` y encabezados |
| `range.rs` | parseo puro de `Range` |
| `api.rs` | handlers delgados de `/_api/archivos` y `/_api/uso` |
| `ratelimit.rs` | ventana fija en memoria por llave, con poda por minuto y techo de llaves |
| `ip.rs` | la IP real (`CF-Connecting-IP` o el socket) y su llave para los límites (IPv6 por `/64`) |
| `objects.rs` | `delete_later`: borrar objetos sin fila, con la espera de `OLD_OBJECT_GRACE_SECS`, solo dentro del prefijo que se le da |
| `mailbox/{mod,config,db,magic,submit,read,retention}.rs` | buzón: hilo y validación de texto; config por buzón; Postgres; bytes mágicos; envío público; lectura con llave; retención de hilos |
| `notify.rs` | trait `Notifier` (`NtfyNotifier` y `FakeNotifier`), `payload` y `Dispatcher` (tarea aparte, reintentos, tope de pendientes) |
| `turnstile.rs` | trait `Verifier` con `CloudflareVerifier` y `FakeVerifier` |
| `sweep.rs` | limpieza de objetos huérfanos |
| `error.rs` | `AppError` → `{"error"}` con status, en un solo lugar |

**Sin trait de reloj**: las funciones que dependen del tiempo reciben `now` como
parámetro, como `Client::resolve_expiry` en `urlshortener/src/client.rs`.

### Trait `Store` (chico)

```rust
pub type BodyStream = BoxStream<'static, Result<Bytes, BodyError>>;   // cuerpo de una subida
pub type ObjectStream = BoxStream<'static, Result<Bytes, StoreError>>; // objeto leído

#[async_trait]
pub trait Store: Send + Sync {
    async fn put(&self, key: &ObjectKey, body: BodyStream) -> Result<(), StoreError>; // todo o nada
    async fn get(&self, key: &ObjectKey, range: Option<Range<u64>>) -> Result<ObjectStream, StoreError>;
    async fn delete(&self, key: &ObjectKey) -> Result<(), StoreError>;   // idempotente
    fn list(&self, dir: &ObjectKey) -> BoxStream<'static, Result<ObjectKey, StoreError>>; // solo para la limpieza
    async fn ping(&self) -> Result<(), StoreError>;                      // /readyz
}
```

`BodyError` envuelve el error de quien produce el cuerpo. `upload.rs` (etapa 3)
pone ahí el suyo (muy grande, timeout) y lo recupera con `downcast_ref` para
decidir entre 413, 408 y otros. `ObjectKey` solo se construye validada.

El tamaño, el tipo y el ETag **no** se leen de MinIO: viven en Postgres.

## 4. Esquema de Postgres

```sql
-- 0001_archivos.sql
CREATE TABLE site_usage (            -- una fila por sitio; se crea al arrancar (ON CONFLICT DO NOTHING)
  site        TEXT PRIMARY KEY,
  used_bytes  BIGINT NOT NULL DEFAULT 0 CHECK (used_bytes >= 0),
  file_count  BIGINT NOT NULL DEFAULT 0 CHECK (file_count >= 0)
);
CREATE TABLE files (
  site         TEXT NOT NULL REFERENCES site_usage(site),
  path         TEXT COLLATE "C" NOT NULL,      -- orden por bytes: listado por prefijo con rango del índice
  object_key   TEXT NOT NULL UNIQUE,           -- <sitio>/<ruta>@<uuidv7>
  size_bytes   BIGINT NOT NULL CHECK (size_bytes >= 0),
  sha256       TEXT NOT NULL,
  content_type TEXT NOT NULL,
  updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (site, path)
);
```

El listado y el borrado por prefijo usan `path >= $p AND path < $p_sig` sobre la
PK. `$p_sig` es el prefijo con su `/` final cambiado por `0`, el byte siguiente.
Así es barato para que la suite pregunte qué texturas `t/` ya existen.

```sql
-- 0002_buzon.sql (resumen; el archivo tiene los comentarios)
CREATE TABLE mailbox_usage (          -- una fila por buzón configurado; se crea al arrancar
  site, mailbox,                      -- PK (site, mailbox)
  used_bytes    BIGINT,               -- SUM(messages.size_bytes) + SUM(photos.size_bytes)
  message_count BIGINT);
CREATE TABLE messages (
  id UUID PRIMARY KEY,                -- v7, asignado con mailbox_usage bloqueada
  site, mailbox,                      -- FK a mailbox_usage
  thread TEXT COLLATE "C", name TEXT, text TEXT, data JSONB,
  size_bytes BIGINT,                  -- texto y nombre guardados + datos como llegaron
  read BOOLEAN, created_at TIMESTAMPTZ);
-- índices (site, mailbox, id) y (site, mailbox, thread, id)
CREATE TABLE photos (
  id UUID PRIMARY KEY,                -- v7; también el último segmento de la clave
  message_id UUID REFERENCES messages ON DELETE CASCADE,
  position SMALLINT,                  -- UNIQUE (message_id, position)
  object_key TEXT UNIQUE,             -- _buzon/<sitio>/<buzon>/<hilo>/<id>
  content_type TEXT, size_bytes BIGINT);
```

La retención (etapa 5) se calcula con `max(created_at)` por hilo. La IP del
remitente no se guarda.

## 5. Cuotas exactas y subidas atómicas

**Clave del objeto con versión:** `<sitio>/<ruta>@<uuidv7>`. Cada `PUT` escribe un
objeto **nuevo**; nunca sobrescribe el que se está sirviendo.

`PUT /_api/archivos/{ruta}`:
1. Sitio por host, llave, `SafePath`, límite de velocidad. Si `Content-Length`
   pasa de 50 MB, responde 413 de inmediato. Si pasa de lo que queda de cuota
   (más lo que ocupa el archivo viejo), 507 de inmediato.
2. Stream del cuerpo → `upload.rs` (cuenta bytes, corta en
   `min(50 MB, cuota restante + viejo)` y calcula el sha256) → `store.put` a la
   clave nueva. El PUT de S3 es atómico: el objeto no existe hasta que termina.
   Si se corta, no queda nada visible. Si se corta durante un multipart, se aborta
   el upload.
3. **Después de que MinIO confirma**, una transacción:
   `SELECT … FROM site_usage WHERE site=$1 FOR UPDATE` (serializa las subidas del
   sitio), lee la fila vieja de `files` y hace `quota::check(usado − viejo + nuevo
   ≤ límite)`. Luego upsert de `files`, actualiza `site_usage` y commit. Si no
   alcanza, rollback y 507.
4. Después del commit se borra el objeto viejo (best effort).

**Si MinIO confirma y Postgres falla, o la cuota ya no alcanza en el paso 3:** se
borra el objeto nuevo (best effort) y se responde el error. Si ese borrado
también falla, queda un **huérfano**: es invisible, porque todo lo público pasa
por `files`, y además no cuenta para la cuota.

**Limpieza de huérfanos** (`sweep.rs`): al arrancar y cada 24 h lista el bucket
por sitio. Borra cada clave que no esté en `files` y cuya versión uuidv7 tenga
más de 1 h. Esa hora protege a las subidas en curso, que todavía no tienen fila.
La misma limpieza recoge los objetos viejos de los reemplazos y de los borrados
de carpeta que no se pudieron borrar al momento. En la etapa 4 se extiende a
`_buzon/` contra `photos`.

**Por qué la versión en la clave, y no `<sitio>/<ruta>` tal cual:** con la clave
fija, reemplazar el `index.html` sobrescribe el objeto antes de que Postgres
confirme. Si después Postgres falla o la cuota no alcanza, se sirve el contenido
nuevo con el tamaño y el ETag viejos, y una subida que respondió 507 ya dejó
cambiado el archivo. Con la versión, el archivo viejo sigue completo y coherente
hasta el commit. La clave conserva el prefijo legible (`<sitio>/<ruta>`), así
que, si se perdiera Postgres, se puede reconstruir tomando la versión más nueva
de cada ruta.

**Borrar:** una transacción borra la fila (o las filas del prefijo) y descuenta
`site_usage`; después del commit se borran los objetos (best effort). La
invariante `used_bytes = SUM(size_bytes)` se comprueba en las pruebas después de
cada operación.

**Memoria:** `WriteMultipart` con partes de 5 MB y 2 en vuelo da unos 15 MB por
subida. Un semáforo global limita a 4 subidas simultáneas (unos 60 MB en el peor
caso); la quinta espera. En las rutas de subida se desactiva el
`DefaultBodyLimit` de axum: el límite real lo pone `upload.rs`, que también
funciona sin `Content-Length` (chunked). Al servir, el stream de MinIO pasa
directo al cuerpo de la respuesta.

## 6. Servir (etapa 2)

- Host normalizado → `Site` (404). Una ruta inválida en el lado público responde
  404 (no 400, para no dar pistas). Las rutas reservadas `/_api/`, `/_buzon/`,
  `/healthz` y `/readyz` se enrutan antes.
- `/x/` o `/` → `x/index.html`. **`/x` sin barra, cuando no existe como archivo
  pero `x/index.html` sí → 308 a `/x/`**; si no, las rutas relativas del visor
  (`a2/modelo.json`) se romperían. Nunca hay listados.
- Todo sale de la fila de `files`: 404, `Content-Type`, `Content-Length`,
  `ETag: "<sha256>"` y `304` con `If-None-Match` (incluido `*` y las listas), **sin
  tocar MinIO**. `HEAD` se maneja aparte para no abrir el stream.
- `Cache-Control`: `no-cache` si el tipo es `text/html`; si no, `public,
  max-age=31536000, immutable`. Siempre `nosniff`.
- **`Range`: sí, desde la etapa 2.** Un solo rango (`a-b`, `a-`, `-n`) → 206 con
  `Content-Range` y `Accept-Ranges: bytes`. Varios rangos → 200 completo (lo
  permite el RFC). Rango imposible → 416. `If-Range` con un ETag distinto → 200
  completo. El costo es bajo, porque `get_opts` ya pide el rango a MinIO.

- **Detalles decididos en la etapa 2** (revisión del plan, 7 dic 2026):
  - El query string no cuenta para buscar el archivo (`/a2/modelo.bin?v=3` sirve
    `modelo.bin`); solo se conserva en el `Location` del 308.
  - El `Location` del 308 es **relativo al host**: la ruta cruda tal como llegó
    + `/` (+ `?query`), nunca un URL absoluto armado con el `Host`. Como la ruta
    ya pasó por `SafePath`, empieza con `/` y un segmento no vacío: `//evil.com`,
    `/\evil.com` y sus variantes con `%` responden 404 (hay prueba contra open
    redirect). El 308 lleva `Cache-Control: no-store`, porque Cloudflare guarda
    los redirects y uno guardado taparía un archivo `x` subido después.
  - Sin `Host`, con `Host` vacío o desconocido → 404 con `no-store`. `/healthz` y
    `/readyz` no dependen del `Host` (las sondas llegan con la IP del pod).
  - Otros métodos en el lado público → 405 con `Allow: GET, HEAD`.
  - Sin `Last-Modified`: basta el ETag. Por eso un `If-Range` con fecha cuenta
    como distinto (200 completo). `If-None-Match` compara débil (`W/` se ignora);
    `If-Range`, fuerte.
  - Un archivo de 0 bytes ignora `Range` (200). El 416 lleva `Content-Range:
    bytes */<largo>` y `no-store`.
  - `X-Content-Type-Options: nosniff` en **toda** respuesta (una capa en
    `lib.rs`), errores incluidos.
  - Una fila sin su objeto, o con una clave fuera de `<sitio>/`, responde 500
    (`{"error":"error interno"}`) y queda en el log con el sitio y la ruta: es una
    incoherencia, no un 404. La revisión del prefijo al leer defiende que una
    llave nunca salga de su prefijo aunque la BD tuviera una fila mala.

## 7. `Content-Type` (punto 4 del revisor)

`content_type::resolve(declarado, ruta)`:
- Si el tipo declarado es específico, se respeta.
- Si falta o es genérico (`application/octet-stream`, `binary/octet-stream` y
  `application/x-www-form-urlencoded`, que es **lo que manda `curl
  --data-binary` si no se pone `-H`**), se deduce de la extensión.
- Tabla propia: html (`text/html; charset=utf-8`), js, mjs, css, json, txt, svg,
  ico, jpg/jpeg, png, webp, gif, avif, glb, gltf, bin, wasm, woff, woff2, pdf, mp4.
  Extensión desconocida → `application/octet-stream`.
- Se guarda en `files.content_type` ya resuelto.

## 8. API de archivos (etapa 3)

- Middleware: llave del sitio del host. Una llave de otro sitio responde 401. Se
  registra `site`, método, ruta y status; nunca la llave.
- `PUT` → **201** siempre (también al reemplazar) con
  `{"ruta","bytes","etag","tipo"}`.
- `DELETE …/{ruta}` → 204, o 404 si no existe. `DELETE …/{carpeta}/` →
  `{"borrados": n}`. Se rechaza el prefijo vacío, para no borrar el sitio entero.
- `GET /_api/archivos?prefijo=…&despues=<ruta>&limite=…` (≤ 1000, 200 por
  defecto) → `{"archivos":[{ruta,bytes,etag,tipo,fecha}], "siguiente"}`, con
  paginación por ruta.
- `GET /_api/uso` → `{"usado_bytes","limite_bytes","archivos"}`.
- **Detalles decididos en la etapa 3** (revisión del plan, 7 dic 2026):
  - `etag` en el JSON es el sha256 en hex sin comillas; el header `ETag` lo pone
    entre comillas.
  - La llave se compara **solo con la del sitio del host**, como `sha256(dada)`
    contra `sha256(esperada)` en tiempo constante (tampoco filtra el largo). No
    se recorre la lista de sitios. Un host desconocido da 404 antes de mirar la
    llave. Todo `/_api/…` pide la llave, aunque la ruta no exista (`/_api/` a
    secas no entra en el `nest` y lo rechaza el lado público con 404).
  - **Llave de lectura por buzón** (13 dic 2026, opcional,
    `MAILBOX_<SITIO>__<BUZON>_READ_TOKEN`): para leer desde un navegador sin
    darle la llave que publica y borra. `auth.rs` compara con todas las llaves
    del sitio sin cortar, y `Access::allows` es una **lista de lo permitido**
    (listar, fotos, `leidos`, solo en su buzón): una ruta nueva queda cerrada
    para ella. Fuera de ahí es 403, también en rutas que no existen. Al arrancar
    se rechaza si repite cualquier otra llave, porque entonces podría publicar.
  - **Llaves malas por IP** (`CF-Connecting-IP`, o la del socket):
    `AUTH_FAILURES_PER_MIN` (30) y luego 429 con `Retry-After`. Se revisa
    **antes** de comparar, así que una IP bloqueada no gasta sha256 ni llena el
    log; un acierto no cuenta. Es el mismo `RateLimiter` (ventana fija de 60 s).
    Desde la etapa 4, revisar no guarda nada, las ventanas vencidas se tiran
    una vez por minuto y hay un techo de 100 000 llaves: lleno, una llave nueva
    no pasa `check` (429) y `record` no la cuenta. Una IPv6 cuenta por su
    `/64`.
  - Las subidas por minuto cuentan cada `PUT` autenticado con ruta válida, salga
    bien o mal.
  - En la API una ruta inválida es **400** (en el lado público, 404). Un `PUT` a
    una ruta con `/` final y el `PUT`/`DELETE` de la raíz son 400.
  - El cliente que corta la subida → 400; timeouts → 408. Un `PUT` sin cuerpo
    crea un archivo de 0 bytes.
  - **`Content-Type` declarado**: solo se respeta si es ASCII visible, mide hasta
    200 bytes y tiene forma `tipo/subtipo` con tokens válidos; si no, se deduce
    por la extensión (sin 400). Así lo guardado siempre sirve como header.
  - **El objeto viejo** (reemplazo o borrado) se borra `OLD_OBJECT_GRACE_SECS`
    (30) después del commit, en una tarea aparte, para no cortar una descarga en
    curso. Si el pod se apaga antes, lo recoge la limpieza.
  - **Una línea de log por `PUT`** con `site`, `ruta`, `bytes` recibidos, `ms`,
    `status` y `motivo` si falló.
  - Toda transacción que escribe empieza con `SELECT … FROM site_usage … FOR
    UPDATE`: las escrituras de un sitio van en fila y una subida y un borrado no
    se bloquean entre sí (deadlock).
  - La `fecha` del listado la formatea Postgres (`to_char`, UTC), sin `chrono`.
  - Limpieza: una clave sin `@<uuidv7>` legible no se borra (se avisa en el
    log). Solo se barren los sitios configurados.
- 429 con `Retry-After`. Solo el `PUT` cuenta para las subidas por minuto.

## 8b. Buzón (etapa 4)

Plan aprobado el 7 dic 2026, con los agregados de la revisión (tope de
mensajes por buzón, cuota que cuenta también el texto, `Origin`, memoria del
`RateLimiter` y advertencias en el README).

- **Envío** (`submit.rs`), en este orden: sitio por host (404), buzón del sitio
  (404), `Origin` (403 si viene y no es un host del sitio), hilo (400), límites
  por IP y por hilo (429, cuentan al entrar), `Content-Length` > 25 MB + 64 KB
  (413), `multipart/form-data` (400), lugar en el buzón (507). Solo después se
  lee el cuerpo, entero con tope y con los timeouts de `UploadConfig` (408).
- Las partes se leen **en orden**. `texto`/`nombre`/`datos` se juntan con su
  tope en bytes y luego se validan (caracteres, JSON). El token de Turnstile se
  verifica **al llegar** y tiene que ir antes de la primera foto (400 si no).
  Cada foto: se leen sus primeros 12 bytes (bytes mágicos), se toma el
  semáforo del buzón (con la primera foto; un mensaje sin fotos no lo necesita)
  y pasa en streaming a `Store::put` con tope de 5 MB (413) o lo que queda de
  cuota (507). Un campo desconocido o repetido es 400; una parte de foto vacía
  se ignora.
- Si algo falla después de guardar fotos, se borran en el acto; si eso falla,
  las recoge la limpieza (que barre `_buzon/<sitio>/` contra `photos` y lee la
  hora del uuidv7 del último segmento).
- **Commit**: `FOR UPDATE` sobre `mailbox_usage`, cuenta del hilo, topes
  (507: hilo, mensajes del buzón, bytes) e `INSERT`s. El **id del mensaje se
  asigna con la fila bloqueada**: dentro de un buzón el orden de los ids es el
  orden en que se hacen visibles, y `despues=<último id>` nunca se salta uno que
  se confirmó tarde. Depende de una sola réplica (reloj y contador de uuidv7
  del proceso), como los límites.
- **Uso**: `used_bytes` cuenta las fotos más los bytes de texto, nombre y datos
  de cada mensaje (`messages.size_bytes`), para que el tope refleje lo que
  ocupa en Postgres. `message_count` acota el buzón aunque cada mensaje use un
  hilo nuevo.
- **Turnstile**: trait `Verifier` (Cloudflare y falso). Pasa si `success` y el
  `hostname` es un host del sitio. `invalid-input-secret`,
  `missing-input-secret`, `internal-error`, un status que no es 2xx o una
  respuesta ilegible no son un "no" del visitante: son 503 (`VerifierDown`)
  con error en el log. Timeout de 5 s.
- **Lectura** (`read.rs`), detrás del mismo middleware de llave: listado con
  `id > despues ORDER BY id LIMIT n` y las fotos en una segunda consulta;
  `siguiente` es el último id de la página o `null`. La foto se busca con un
  join que exige sitio y buzón, y se revisa que la clave esté en
  `_buzon/<sitio>/<buzon>/`. `leidos` solo cuenta los que cambiaron. Borrar
  bloquea el uso, junta las claves de las fotos, borra (la cascada se lleva
  las fotos) y descuenta; los objetos se borran con `delete_later`.
- **Errores nuevos**: `Forbidden` (403), `MailboxFull` (507, con el motivo),
  `VerifierDown` (503 con `Retry-After: 10`) y `MethodNotAllowed { allow }`
  (`POST` en `/_buzon`). El motivo de log de un 400 pasa de `ruta` a
  `petición`.
- **Límites aparte**: el buzón tiene su propio `RateLimiter` y su propio
  semáforo (`MAILBOX_MAX_CONCURRENT`), para que un ataque al formulario
  público no afecte a la API de subida.

## 8c. Avisos y retención (etapa 5)

Plan aprobado el 8 dic 2026.

- **Aviso** (`notify.rs`):
  - **Ntfy directo**, con `POST` del JSON de publicación a la raíz de
    `NTFY_URL` y `Authorization: Bearer`. Se descartó publicar en NATS
    (`avisos.<tema>` → `nats-ntfy`): agregaba `async-nats` y un usuario, y
    `PROMPT.md` pide ntfy directo.
  - La única entrada es `Notice { site, mailbox, thread, photos }`: por su
    tipo, el aviso no puede llevar texto, nombre, datos ni IP.
  - Sale en la rama del 201 de `submit.rs`, después del commit, con
    `Dispatcher::dispatch`. Ese método lanza una tarea y vuelve de inmediato:
    el envío nunca espera a ntfy ni falla por él.
  - **Reintentos:** 3 intentos (0, 5 y 30 s), solo para `Retry` (red, 429,
    5xx). Un 4xx es `Fatal` y no se reintenta.
  - Un semáforo con `try_acquire` acota los avisos pendientes a 32; el resto
    se tira con aviso en el log.
- **Config del aviso:**
  - `NTFY_URL` y `NTFY_TOKEN` (`Secret`) van juntas, y son obligatorias si
    algún buzón tiene `…_NTFY_TOPIC`.
  - La URL no puede llevar `@`: una credencial ahí podría salir en un error.
    Además, el error de reqwest se imprime con `without_url()`.
  - El tema sigue la regla de ntfy, `[A-Za-z0-9_-]{1,64}`.
- **Retención** (`mailbox/retention.rs`):
  - `…_RETENTION_DAYS` por buzón, 183 por defecto. Corre al arrancar y cada
    24 h, sobre los buzones configurados.
  - Busca los hilos con `max(created_at) < corte` sin bloquear. El corte va
    a Postgres como segundos Unix (`to_timestamp`), así no hace falta
    `chrono`. El `now` se inyecta.
  - Borra cada hilo con `Target::StaleThread` de `db::delete`: con la fila
    de `mailbox_usage` bloqueada, vuelve a exigir que el hilo no tenga
    mensajes desde el corte. Un mensaje que llega en medio salva al hilo.
  - Descuenta el uso como el borrado por API. Las fotos van a `delete_later`.
- **Sin migración ni crates nuevos.**

## 9. Rutas seguras (`path.rs`)

Se decodifica **una vez** con `%` (los `%2F` y `%5C` decodificados quedan dentro
del segmento y se rechazan). Si queda un byte inválido o un `%`, se rechaza
(cubre `%252e`). Luego, por segmento, se aceptan solo **`[A-Za-z0-9._~-]`**. Se
rechazan: segmentos vacíos (`//`), `.` y `..`, rutas absolutas, `\`, caracteres
de control, `@` (lo usa la versión de la clave), segmentos de más de 255 bytes,
rutas de más de 1024 bytes o más de 32 segmentos, y un primer segmento que
empiece con `_` o sea `healthz` o `readyz`. `SafePrefix` pide además la `/`
final.

Precisiones de la etapa 2:
- La ruta se parte por `/` **antes** de decodificar y cada segmento se decodifica
  por separado. Así un `%2F` nunca se convierte en separador.
- Un carácter válido codificado **se acepta** ya decodificado: `/%41.html` es
  `A.html` y `/%5Fapi` es `_api` (reservado). Como lo que se busca es la ruta
  decodificada y validada, el 308 puede usar la ruta **cruda**
  (`/cocinas/%6B3x9` → `/cocinas/%6B3x9/`): solo contiene escapes de caracteres
  permitidos.
- Los dotfiles son válidos (`.well-known/x`, `.algo`): solo se prohíben `.` y
  `..` como segmento. Los sube el dueño del sitio con su llave.

## 10. Configuración

Igual a la del README. La validación al arrancar revisa:
- nombre de sitio `[a-z0-9-]` (no puede empezar con `_`, así no choca con
  `_buzon/`);
- sitios y hosts sin repetir (un host en dos sitios hace fallar el arranque);
- cada sitio con al menos un host;
- llave de 32 caracteres o más y distinta entre sitios;
- cuotas y límites mayores que 0;
- `MINIO_ENDPOINT` como URL válida;
- nombre de buzón `[a-z0-9-]` sin `--` (así su clave de variables no tiene
  `__` y `MAILBOX_<SITIO>__<BUZON>_…` nunca es de dos buzones), sin repetir en
  el sitio; secreto de Turnstile no vacío.

Prueba: el `{:?}` de cualquier parte de la config no contiene ninguna llave ni
contraseña.

## 11. Pruebas por etapa

- **1:** pruebas unitarias de la config (cada error de arriba y que no filtra
  secretos). Pruebas de **contrato de `Store`** en `tests/store_contract.rs`: las
  mismas funciones corren contra `MemoryStore` siempre, y contra `S3Store` si hay
  `TEST_S3_ENDPOINT` (MinIO desechable en podman, opcional; no corre en CI). Con
  `#[sqlx::test]`: `/healthz`, y `/readyz` 200 (también con el almacenamiento
  caído, avisándolo en el cuerpo), o 503 sin Postgres. Las claves con versión
  (`sitio/a1/modelo.bin@<uuidv7>`, chica y multipart) también están en el
  contrato, que se corre contra MinIO al cerrar cada etapa que toque el `Store`.
- **2:** tabla grande de `path.rs` (incluidas las variantes `%2e%2e`, `%2F`,
  `%5c`, `%00` y `%252e`); `range.rs` y `content_type.rs`. De punta a punta
  (`oneshot` + `MemoryStore`, con los datos sembrados directo en
  BD y almacenamiento): host desconocido, host con puerto o mayúsculas,
  `index.html`, 308, nada de listados, encabezados, 304, `HEAD` sin cuerpo,
  206/416 y rutas reservadas.
- **3:** llave ausente, mala o de otro sitio → 401, sin tocar otro sitio. Cuota
  exacta al subir, reemplazar y borrar, y en el byte límite (507 justo después).
  413 por `Content-Length` y por stream sin él. 429. Subida que falla a la mitad
  (falla inyectada) → sin fila, uso intacto y nada servido. Limpieza: borra el
  huérfano viejo y respeta el joven. Deducción del `Content-Type`. Invariante de
  `SUM` en cada prueba.
- **4** (`tests/buzon.rs`, multipart armado a mano, `MemoryStore` y
  `FakeVerifier`; invariante del uso del buzón en cada prueba): envío y
  lectura con fotos, cada 400 (sin dejar nada en el almacenamiento), 413, 404
  de buzones ajenos, 403 por `Origin`, 429 por IP (IPv6 por `/64`) y por hilo,
  507 por hilo, por mensajes y por bytes, Turnstile (falta, malo, otro host,
  bueno, después de las fotos, caído, buzón sin Turnstile), 408, 503 sin lugar,
  llave de otro sitio, paginación y filtros, `leidos`, borrar mensaje e hilo, y
  limpieza de fotos huérfanas. Unitarias: bytes mágicos, hilo, texto, nombre,
  datos, config, `siteverify`, `Origin` y la poda del `RateLimiter`.
- **5** (`tests/avisos.rs`, `FakeNotifier` y un ntfy de mentira en
  `127.0.0.1` para el cliente real):
  - el aviso no lleva texto, nombre, datos ni IP;
  - ntfy caído (reintentable o 4xx) no pierde el mensaje;
  - solo avisan los envíos guardados en buzones con tema;
  - el cliente real manda `Authorization` y JSON, y clasifica 500, 403 y "no
    responde";
  - retención: hilo viejo con fotos, hilo mixto, plazo por buzón, otro buzón
    y otro sitio intactos, y un mensaje que llega entre la búsqueda y el
    borrado salva al hilo.

  Unitarias: `payload`, la clasificación de status, reintentos y tope de
  pendientes (con el reloj de tokio en pausa), la config, el corte de la
  retención y el prefijo de `delete_later`.

Cada etapa: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` y
`cargo test` contra el Postgres desechable, y su commit.

## 12. Dudas (ya resueltas, ver arriba) y riesgos

1. **Clave versionada (`@<uuidv7>`)** en vez de `<sitio>/<ruta>`: es mi
   recomendación (sección 5); confirmar.
2. **Caracteres permitidos en rutas:** solo ASCII `[A-Za-z0-9._~-]`, sin espacios
   ni acentos. Hay que confirmar con la suite del primer cliente (un visor 3D
   de cocinas) que sus nombres caben.
3. **Llave del buzón:** la ficha dice que el buzón "tiene su llave", pero
   `PROMPT.md` dice que el dueño del sitio lee con la llave del sitio. Propongo
   **la llave del sitio** para sus buzones, sin llaves aparte. *Cambiado el 13
   dic 2026:* un buzón puede tener además una llave de lectura (sección 8).
4. **Fotos del buzón y cuota:** si cuentan contra la cuota del sitio, cualquier
   visitante podría llenarla y bloquear las publicaciones del dueño. Propongo un
   **tope propio por buzón** (MB y mensajes por hilo).
5. **`CF-Connecting-IP`** solo es confiable si el Service no tiene NodePort ni
   otra salida. Lo documento como requisito; si falta el header, uso la IP del
   socket.
6. **Archivos no HTML reemplazados** con el mismo nombre quedan un año en la
   caché de Cloudflare y del navegador. Es el contrato de la ficha; se queda
   documentado.
7. `aws-lc-rs` al compilar en CI y en el Containerfile: se verifica en la
   etapa 1.
8. Ids del buzón: **UUIDv7**, no ULID, por ser un tipo nativo de Postgres. Se ven
   distintos al ejemplo `01JF8Z…` de la ficha; los dos estaban aceptados.

## 13. Revisión final de seguridad (etapa 5, 8 dic 2026)

| Punto | Resultado |
|---|---|
| Secretos en logs y `Debug` | Todos son `Secret` (`Debug` = `***`, sin `Display`): llaves de sitios, `DATABASE_URL`, MinIO, Turnstile y ntfy. `expose()` solo se usa para conectar, comparar o mandar el header. Ningún `tracing::` lleva un secreto: los `?` son nombres de sitios, buzones y temas. Hay pruebas del `Debug` de la config con todos los secretos. Los errores de reqwest no llevan headers (ntfy: además `without_url()`, y `NTFY_URL` no acepta `@`) |
| `/_api` pide la llave | Todo `/_api/…`, también rutas que no existen (`sin_la_llave_del_sitio_no_se_toca_nada`, `leer_requiere_la_llave_del_sitio`). Se compara en tiempo constante solo con la llave del sitio del host. Las llaves malas por IP llevan a 429 |
| Una llave no sale de su prefijo | Al **leer**, se revisa el prefijo (`serve.rs`, foto en `read.rs`) y una fila fuera de él da 500. **Hallazgo arreglado:** al **borrar** no se revisaba (reemplazo, borrado por API, borrado de mensajes e hilos, envío fallido); una fila mala habría podido borrar un objeto de otro sitio. Ahora `delete_later` recibe el prefijo (`<sitio>/` o `_buzon/<sitio>/<buzon>/`), se salta lo de fuera y lo deja con `error` en el log (prueba `no_borra_fuera_del_prefijo`). La limpieza ya listaba solo dentro de cada prefijo |
| Errores sin caché | `no-store` en todo error (`error.rs`), en todo `/_api` y en `/_buzon` |
| Memoria acotada | Subidas: semáforo y partes de 5 MB. Buzón: semáforo propio. `RateLimiter`: poda y techo de 100 000. Avisos: tope de 32 pendientes. Retención: un hilo por transacción |
| Buzón público | `Origin` ajeno → 403; Turnstile por buzón con host del sitio, cerrado ante fallas (503); límites por IP (`/64`) y por hilo; topes propios; tipo real de las fotos por bytes mágicos |
| Avisos | Sin contenido del visitante (por tipo); nunca hacen fallar el envío |
| `unwrap`/`expect` | Prohibidos fuera de pruebas (`clippy`, `-D warnings`) |
| Dependencias | `cargo audit` sin vulnerabilidades. Siguen las 2 advertencias "unmaintained" que ya se revisaron (`chrono` y `humantime`, por `object_store`). Las 2 que se ignoran en `.cargo/audit.toml` son de drivers de sqlx que no se compilan. Esta etapa no agrega crates |

**Pendiente, sin arreglar** (para decidir):
- **Avisos en ráfaga.** Un ataque desde muchas IPs, dentro de los límites
  por IP y por hilo, manda un aviso por mensaje aceptado. Lo frena el tope
  del buzón (`…_MAX_MESSAGES`), y con Turnstile cuesta mucho más. Si molesta,
  se puede agregar un tope de avisos por minuto por buzón.
- La unicidad de llaves entre sitios se compara con `==` al arrancar; no es
  un canal lateral, porque no depende de nada que mande un cliente.
