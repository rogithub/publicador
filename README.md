# publicador

Publica **sitios estáticos** (HTML, JS, JSON, imágenes, modelos 3D…) para
varios clientes, cada uno con su llave. Rust (axum + sqlx) sobre Postgres
(metadatos y cuotas) y MinIO (los archivos). No ejecuta código del lado del
servidor.

Más adelante tendrá un **buzón**: mensajes con fotos que los visitantes de un
sitio mandan sin iniciar sesión y que el dueño del sitio lee con su llave, con
aviso al celular por ntfy.

> **Estado: en construcción.** Este README describe lo que el servicio va a
> hacer. Mientras una etapa no esté ✅, no programes contra esa parte.

| Etapa | Qué | Estado |
|-------|-----|--------|
| 0 | Plan | ✅ |
| 1 | Esqueleto: config, salud, migraciones, almacenamiento, CI | ✅ |
| 2 | Servir sitios (solo lectura) | ✅ |
| 3 | API de subida (aquí ya sirve para el visor de cocinas) | 🔍 en revisión |
| 4 | Buzón: recibir y leer | ⏳ |
| 5 | Avisos por ntfy y limpieza de hilos viejos | ⏳ |

## Un solo puerto, el `Host` decide el sitio

El servicio sale a internet **solo** por el túnel de Cloudflare, que termina
HTTPS y manda la petición por HTTP con el `Host` original y la IP real del
visitante en `CF-Connecting-IP`.

- El `Host` se normaliza (minúsculas, sin puerto) y decide el sitio. Un sitio
  puede tener varios hosts. Un host desconocido responde **404**.
- La API **sí** es pública (la suite de SketchUp sube desde internet), así que
  vive en el mismo host bajo `/_api/` y se protege con la llave del sitio.
- Rutas reservadas en todos los sitios: `/_api/`, `/_buzon/`, `/healthz` y
  `/readyz`.

## Cómo se sirve un sitio

- `https://visor.example.com/cocinas/k3x9a2m7qp/` sirve
  `cocinas/k3x9a2m7qp/index.html`. Una carpeta sin `index.html` responde
  **404**.
- `/cocinas/k3x9a2m7qp` (sin la barra final) responde **308** a
  `/cocinas/k3x9a2m7qp/` cuando existe su `index.html`. Así funcionan las rutas
  relativas del visor (`a2/modelo.json`). El `Location` es solo la ruta (nunca
  otro host), conserva el query y va con `Cache-Control: no-store`.
- El query string no cambia qué archivo se sirve: `modelo.bin?v=3` es
  `modelo.bin`.
- Un host desconocido, un `Host` vacío o sin `Host` → **404**. Un método que no
  sea `GET` ni `HEAD` → **405**.
- **No se puede listar** nada sin llave: solo se abre lo que tiene un link
  exacto. Conviene usar códigos difíciles de adivinar en las rutas.
- Las rutas peligrosas se rechazan con 404 (ver [Rutas válidas](#rutas-válidas)).
- Encabezados:
  - HTML → `Cache-Control: no-cache` (cada visita ve el último).
  - Todo lo demás → `Cache-Control: public, max-age=31536000, immutable`.
  - Errores (404, 401, 413, 429, 5xx) y todo `/_api/` → `Cache-Control:
    no-store`, para que Cloudflare nunca guarde el 404 de un archivo que se
    sube un minuto después.
  - `ETag` (el sha256 del contenido); con `If-None-Match` se responde `304`.
    No hay `Last-Modified`: el ETag basta.
  - `HEAD` funciona igual que `GET`, pero sin cuerpo.
  - `X-Content-Type-Options: nosniff` en toda respuesta y el `Content-Type`
    del archivo (ver
    [cómo se decide](#content-type)).
  - `Range` con un solo rango (`bytes=a-b`, `a-`, `-n`) → `206`; fuera del
    archivo → `416`; con varios rangos, o con un `If-Range` de otra versión, se
    manda el archivo completo. Sirve para los `modelo.bin`, que llegan a 10 MB.
- Los archivos se mandan **en streaming** desde MinIO, sin cargarlos completos
  en memoria.
- **Servir depende de Postgres:** cada `GET` consulta la tabla de archivos (de
  ahí salen el 404, el tipo, el tamaño y el ETag). Si Postgres no responde, no
  se sirve nada y `/readyz` responde 503.

## Cómo publicar sin que el cliente vea algo a medias

Cada avance se sube a una **carpeta nueva** y el `index.html` se sube **al
final**:

```
cocinas/k3x9a2m7qp/t/3f9a…c1.jpg      ← texturas compartidas, nombradas por su contenido
cocinas/k3x9a2m7qp/a1/modelo.json     ← avance 1: no se vuelve a tocar
cocinas/k3x9a2m7qp/a1/modelo.bin
cocinas/k3x9a2m7qp/a2/...             ← avance 2: carpeta nueva
cocinas/k3x9a2m7qp/index.html         ← se sube AL FINAL; carga a2/
```

- El link fijo (`/cocinas/k3x9a2m7qp/`) siempre muestra el último avance
  completo, nunca una mezcla.
- Como un archivo que no es HTML nunca se reemplaza, la caché larga es segura.
  Si aun así se reemplaza uno con el mismo nombre, Cloudflare y el navegador
  pueden seguir mostrando el viejo hasta un año.
- Las **texturas compartidas** (`t/<hash>.jpg`) no se vuelven a subir: la
  suite pregunta con el listado por prefijo cuáles ya existen. Ese listado sale
  de Postgres, así que es barato.
- Para liberar espacio se borran las carpetas de avances viejos.

## Rutas válidas

Cada segmento de la ruta solo puede tener **letras ASCII, números, `.`, `_`,
`~` y `-`**: nada de espacios, acentos ni `ñ`. Se rechazan:

- `..` y `.` como segmento, segmentos vacíos (`//`), `\` y caracteres de
  control;
- segmentos de más de 255 bytes, rutas de más de 1024 bytes o de más de 32
  segmentos;
- un primer segmento que empiece con `_` o que sea `healthz` o `readyz`
  (reservados).

La ruta se decodifica una sola vez (`%2e%2e` cuenta como `..`). Si después
queda un `%`, se rechaza. Un carácter permitido escrito con `%` vale lo mismo
que sin codificar (`/%41.html` es `/A.html`).

Los nombres que empiezan con punto son válidos (`.well-known/security.txt`,
`.algo`): solo se prohíben `.` y `..` como segmento completo. Se publican solo
si el dueño del sitio los sube.

## API de archivos

Todas las llamadas van al host del sitio y llevan
`Authorization: Bearer <llave>`. Una llave solo puede leer y escribir en su
propio sitio; la de otro sitio responde 401.

| Método y ruta | Qué hace |
|---|---|
| `PUT /_api/archivos/{ruta}` | Sube o reemplaza un archivo. El cuerpo es el archivo tal cual (con o sin `Content-Length`). Responde `201` (también al reemplazar) con `ruta`, `bytes`, `etag` y `tipo`. |
| `DELETE /_api/archivos/{ruta}` | Borra un archivo: `204`, o `404` si no existe. |
| `DELETE /_api/archivos/{carpeta}/` | Borra una carpeta completa y responde `{"borrados": n}`. La raíz no se puede borrar así. |
| `GET /_api/archivos?prefijo={carpeta}/&despues={ruta}&limite={n}` | Lista archivos por orden de ruta (`limite` de 1 a 1000, 200 por defecto; sin `prefijo`, todo el sitio). Cada uno trae `ruta`, `bytes`, `etag`, `tipo` y `fecha` (UTC). Si hay más, `siguiente` trae la ruta para pasar en `despues`; si no, `null`. |
| `GET /_api/uso` | `usado_bytes`, `limite_bytes` y `archivos`. |

- **`etag`** es el sha256 del contenido en hex. Al servir, el header `ETag` es
  ese mismo valor entre comillas.
- Toda respuesta de `/_api/` lleva `Cache-Control: no-store`.
- Un host desconocido responde `404` antes de mirar la llave. Cualquier otra
  ruta bajo `/_api/` pide la llave primero, aunque no exista.

Errores, siempre como `{"error": "mensaje"}`:

| Status | Cuándo |
|---|---|
| `400` | Ruta, prefijo o parámetro inválido; o el cliente cortó la subida |
| `401` | Llave ausente o inválida (trae `WWW-Authenticate: Bearer`) |
| `408` | La subida pasó `UPLOAD_IDLE_TIMEOUT_SECS` sin mandar datos, o pasó de `UPLOAD_TOTAL_TIMEOUT_SECS` |
| `413` | Archivo de más de `MAX_FILE_MB`; por `Content-Length` se rechaza sin leer el cuerpo |
| `429` | Demasiadas subidas por minuto del sitio, o demasiadas llaves malas desde la misma IP (trae `Retry-After`) |
| `503` | El servidor está ocupado con otras subidas (trae `Retry-After`) |
| `507` | Sin espacio: el archivo no cabe en la cuota del sitio |

Cada `PUT` deja una línea en el log (`subida` o `subida fallida`) con el sitio,
la ruta, los bytes recibidos, la duración en ms, el status y, si falló, el
`motivo`: `tamaño`, `cuota`, `timeout`, `cliente`, `ocupado`, `velocidad`,
`almacenamiento`, `bd` o `ruta`. Nunca la llave.

### `Content-Type`

Si la subida trae un tipo específico, se respeta. Si no trae ninguno o trae
uno genérico, el tipo se deduce de la extensión. Son genéricos
`application/octet-stream`, `binary/octet-stream` y
`application/x-www-form-urlencoded`; este último es el que manda `curl
--data-binary` si no se le pone `-H`. Como se sirve con `nosniff`, el
navegador no adivina: un `.js` guardado como `octet-stream` rompería el visor.

Por extensión: `.html` → `text/html; charset=utf-8`, `.js`/`.mjs` →
`text/javascript`, `.css` → `text/css`, `.json` → `application/json`, `.txt`,
`.svg`, `.ico`, `.jpg`/`.jpeg`, `.png`, `.webp`, `.gif`, `.avif`, `.glb` →
`model/gltf-binary`, `.gltf`, `.bin` → `application/octet-stream`, `.wasm`,
`.woff`/`.woff2`, `.pdf` y `.mp4`. Cualquier otra extensión →
`application/octet-stream`.

### Ejemplos

```bash
SITIO=https://visor.example.com
AUTH="Authorization: Bearer $LLAVE"

# Subir
curl -X PUT -H "$AUTH" -H 'Content-Type: application/octet-stream' \
  --data-binary @modelo.bin $SITIO/_api/archivos/cocinas/k3x9a2m7qp/a2/modelo.bin

# ¿Qué texturas ya están?
curl -H "$AUTH" "$SITIO/_api/archivos?prefijo=cocinas/k3x9a2m7qp/t/"

# Borrar un avance viejo
curl -X DELETE -H "$AUTH" $SITIO/_api/archivos/cocinas/k3x9a2m7qp/a1/

# Espacio usado
curl -H "$AUTH" $SITIO/_api/uso
```

### Ejemplo en Ruby (SketchUp)

```ruby
require 'net/http'
require 'uri'

def subir(llave, sitio, ruta, archivo, tipo)
  uri = URI("https://#{sitio}/_api/archivos/#{ruta}")
  req = Net::HTTP::Put.new(uri)
  req['Authorization'] = "Bearer #{llave}"
  req['Content-Type'] = tipo
  req.body = File.binread(archivo)
  res = Net::HTTP.start(uri.host, uri.port, use_ssl: true) { |h| h.request(req) }
  raise "Error #{res.code}: #{res.body}" unless res.code == '201'
end

# Primero todos los archivos del avance, el index.html al final.
subir(llave, 'visor.example.com', 'cocinas/k3x9a2m7qp/a2/modelo.bin',
      'modelo.bin', 'application/octet-stream')
```

## Buzón y avisos (etapas 4 y 5)

El contrato está en las fichas de los componentes (buzón y avisos), con estos
cambios ya aceptados:

- **Envío público**: `POST /_buzon/{buzon}/{hilo}` en `multipart/form-data`
  (`texto`, `nombre`, `datos` JSON ≤ 16 KB, hasta 5 fotos JPG/PNG/WebP ≤ 5 MB,
  con el tipo validado por su contenido). Hay límites por IP real y por hilo.
- **Cloudflare Turnstile** opcional por buzón: el campo
  `cf-turnstile-response` se valida contra `siteverify`.
- **Lectura con la llave del sitio** (los buzones no tienen llave propia): la
  paginación va **por `id`**, no por fecha:
  `GET /_api/buzon/{buzon}/mensajes?despues=<id>&limite=…`, y la respuesta trae
  `siguiente` con el `id` del último mensaje. Los `id` son UUIDv7 (ordenados por
  tiempo).
- **Borrar un mensaje suelto**: `DELETE /_api/buzon/{buzon}/mensajes/{id}`.
  También se puede borrar un hilo completo.
- **Tope propio por buzón**: las fotos **no** cuentan contra la cuota del
  sitio, para que nadie pueda llenarla desde un formulario público y bloquear
  las publicaciones.
- **Aviso por ntfy** al llegar un mensaje. Si ntfy falla, el mensaje no se
  pierde.
- **Limpieza**: los hilos sin mensajes en 6 meses se borran con sus fotos. El
  plazo se configura por buzón.

## Configuración

| Variable | Obligatoria | Default | Qué es |
|----------|-------------|---------|--------|
| `DATABASE_URL` | sí | | `postgres://usuario:pass@host:5432/publicador` |
| `MINIO_ENDPOINT` | sí | | URL de MinIO, `http://` o `https://` (se usa path-style) |
| `MINIO_BUCKET` | sí | | Bucket único para todos los sitios, p. ej. `sitios` |
| `MINIO_ACCESS_KEY` | sí | | Usuario de MinIO del servicio |
| `MINIO_SECRET_KEY` | sí | | Su contraseña |
| `MINIO_REGION` | no | `us-east-1` | |
| `SITES` | sí | | Sitios, separados por comas (p. ej. `visor-example`): minúsculas, números y `-` |
| `SITE_HOSTS_<SITIO>` | sí, uno por sitio | | Hosts del sitio, separados por comas. Un host no puede estar en dos sitios |
| `SITE_TOKEN_<SITIO>` | sí, uno por sitio | | Su llave Bearer: mínimo 32 caracteres y distinta a la de los demás |
| `SITE_QUOTA_MB_<SITIO>` | no | `5120` | Espacio máximo del sitio (1 MB = 1 048 576 bytes) |
| `SITE_UPLOADS_PER_MIN_<SITIO>` | no | `300` | Subidas por minuto con esa llave |
| `MAX_FILE_MB` | no | `50` | Tamaño máximo por archivo |
| `MAX_CONCURRENT_UPLOADS` | no | `4` | Subidas a la vez en todo el servicio; acota la memoria |
| `UPLOAD_QUEUE_WAIT_SECS` | no | `5` | Espera máxima por un lugar para subir; después, 503 |
| `UPLOAD_IDLE_TIMEOUT_SECS` | no | `30` | Se corta una subida que pasa este tiempo sin mandar bytes |
| `UPLOAD_TOTAL_TIMEOUT_SECS` | no | `600` | Tiempo máximo de una subida completa |
| `OLD_OBJECT_GRACE_SECS` | no | `30` | Espera antes de borrar en MinIO un archivo reemplazado o borrado, para no cortar a quien lo descarga en ese momento (`0`: en el acto) |
| `AUTH_FAILURES_PER_MIN` | no | `30` | Llaves malas por minuto desde una IP (`CF-Connecting-IP`, o la del socket) antes de responder 429 |
| `PORT` | no | `3000` | Único puerto (sitios, API y salud) |
| `RUST_LOG` | no | `info` | |

`<SITIO>` es el nombre en mayúsculas con `-` cambiado por `_`
(`visor-example` → `SITE_TOKEN_VISOR_EXAMPLE`). Si algo falta o está
mal, el servicio no arranca. Agregar un sitio es solo configuración. Para
revocar una llave basta con cambiarla. Los logs llevan el nombre del sitio,
**nunca** la llave.

Si se quita un sitio de `SITES`, sus archivos **no se borran** (pudo ser un
error al editar la config). Al arrancar, el log avisa de cada sitio con
archivos que ya no está configurado.

## Almacenamiento y cuotas

- Hay un solo bucket. Cada sitio va en su prefijo y las fotos del buzón en
  `_buzon/<sitio>/<buzon>/…`. Una llave nunca sale de su prefijo.
- Cada subida escribe un objeto **nuevo**, `<sitio>/<ruta>@<versión>`, y nunca
  sobrescribe el que se está sirviendo. Solo cuando MinIO confirma se registra
  en Postgres (con la cuota revisada en la misma transacción), y entonces se
  borra la versión vieja (`OLD_OBJECT_GRACE_SECS` después, para no cortar una
  descarga en curso). Si algo falla a la mitad, se sigue sirviendo el
  archivo anterior completo y el uso no cambia.
- El uso por sitio se lleva en Postgres, así que no hace falta listar MinIO en
  cada petición. Reemplazar un archivo descuenta el tamaño viejo.
- Un objeto que quedó en MinIO sin fila en Postgres (por una falla entre los
  dos pasos, o porque el pod se apagó antes de borrar una versión vieja) es
  invisible y no cuenta para la cuota. Una limpieza al arrancar y cada 24 h lo
  borra cuando su versión tiene más de una hora; el log dice cuántos borró. Una
  clave sin versión no se borra (solo se avisa), y los sitios que salieron de
  `SITES` no se tocan.
- Las subidas de hasta 50 MB pasan a MinIO **en streaming** (multipart en
  partes de 5 MB), sin cargarse completas en memoria. Hay un máximo de subidas
  simultáneas y timeouts, para que un cliente lento no acapare el servicio.
- **No hay respaldo fuera de casa.** La copia maestra está en el programa de
  cada cliente (p. ej. el modelo de SketchUp), que puede volver a publicar.

## Límites de velocidad y réplicas

Los límites (subidas por minuto por sitio, llaves malas por IP y, en el buzón,
mensajes por IP y por hilo) se llevan **en memoria**. Por eso el servicio corre con **una sola
réplica**: con dos, cada una contaría por su lado.

## Qué necesita en el cluster

Lo prepara quien opera el cluster en `k3s-manifests`, no este repo:

- Una **base de Postgres** propia cuyo usuario sea dueño de la base, porque las
  migraciones (`migrations/`) se aplican solas al arrancar.
- **Respaldos: por ahora nada sale de casa.** La base **no** entra al respaldo
  externo de Postgres, y el bucket se **excluye** del respaldo externo de MinIO
  (que copia todos los buckets). Los datos viven solo en los discos replicados
  del cluster (dos copias en casa).
- El **bucket** con una regla de lifecycle **`AbortIncompleteMultipartUpload`
  a 1 día**. Si el proceso muere a media subida, MinIO guarda las partes de un
  multipart incompleto, que no son objetos y que la limpieza del servicio no
  ve; esta regla las borra.
- Un **usuario de MinIO** con permisos solo sobre ese bucket: `GetObject`,
  `PutObject`, `DeleteObject`, `AbortMultipartUpload` y `ListBucket`.
- Un **Service ClusterIP** (sin NodePort ni LoadBalancer) en el puerto `PORT`,
  y una **ruta del túnel de Cloudflare** por cada host hacia ese Service. Que
  solo se llegue por el túnel es lo que hace confiable `CF-Connecting-IP`.
- **Recursos**: una réplica, con un límite de memoria de unos cientos de MiB.
- Sondas: `/healthz` (el proceso vive) y `/readyz` (además, Postgres
  responde). `/readyz` **no** depende de MinIO: con una réplica, un parpadeo de
  MinIO sacaría al pod del Service y dejaría de responder todo, incluso los
  `HEAD` y `304` que no lo tocan. Si MinIO no responde, `/readyz` sigue en 200
  con el cuerpo `ok; MinIO no responde` y un aviso en el log.

## Desarrollo

```bash
# Postgres desechable para las pruebas
podman run -d --rm --name publicador-test -p 127.0.0.1:55432:5432 \
  -e POSTGRES_PASSWORD=test docker.io/library/postgres:18

export DATABASE_URL=postgres://postgres:test@127.0.0.1:55432/postgres
cargo test                                  # cada prueba crea y borra su propia BD
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo audit

podman stop publicador-test
```

Las pruebas usan el almacenamiento en memoria, así que no necesitan MinIO. El
contrato del almacenamiento (`tests/store_contract.rs`) también corre contra un
MinIO desechable; **hay que correrlo al cerrar cada etapa que toque el
`Store`**:

```bash
podman run -d --rm --name minio-pruebas -p 127.0.0.1:59000:9000 \
  docker.io/minio/minio:latest server /data
podman exec minio-pruebas sh -c \
  'mc alias set l http://127.0.0.1:9000 minioadmin minioadmin && mc mb l/pruebas'

TEST_S3_ENDPOINT=http://127.0.0.1:59000 cargo test --test store_contract
podman stop minio-pruebas
```

(`TEST_S3_BUCKET`, `TEST_S3_ACCESS_KEY` y `TEST_S3_SECRET_KEY` cambian los
defaults `pruebas` y `minioadmin`.)

El CI (`.github/workflows/build.yaml`) corre lo mismo, sin MinIO, y, solo si
todo pasa en `main`, publica `ghcr.io/rogithub/publicador:latest` (solo amd64).
