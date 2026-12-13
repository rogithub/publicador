# publicador

Publica **sitios estáticos** (HTML, JS, JSON, imágenes, modelos 3D…) para
varios clientes, cada uno con su llave. Rust (axum + sqlx) sobre Postgres
(metadatos y cuotas) y MinIO (los archivos). No ejecuta código del lado del
servidor.

También tiene un **buzón**: mensajes con fotos que los visitantes de un sitio
mandan sin iniciar sesión y que el dueño del sitio lee con su llave, con
aviso al celular por ntfy.

> **Estado:** las etapas aprobadas están ✅. Mientras una etapa no esté ✅,
> no programes contra esa parte.

| Etapa | Qué | Estado |
|-------|-----|--------|
| 0 | Plan | ✅ |
| 1 | Esqueleto: config, salud, migraciones, almacenamiento, CI | ✅ |
| 2 | Servir sitios (solo lectura) | ✅ |
| 3 | API de subida (aquí ya sirve para el visor de cocinas) | ✅ |
| 4 | Buzón: recibir y leer | ✅ |
| 5 | Avisos por ntfy y limpieza de hilos viejos | ✅ |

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
| `403` | Es una [llave de lectura](#llave-de-lectura) y eso no lo abre |
| `408` | La subida pasó `UPLOAD_IDLE_TIMEOUT_SECS` sin mandar datos, o pasó de `UPLOAD_TOTAL_TIMEOUT_SECS` |
| `413` | Archivo de más de `MAX_FILE_MB`; por `Content-Length` se rechaza sin leer el cuerpo |
| `429` | Demasiadas subidas por minuto del sitio, o demasiadas llaves malas desde la misma IP (trae `Retry-After`) |
| `503` | El servidor está ocupado con otras subidas (trae `Retry-After`) |
| `507` | Sin espacio: el archivo no cabe en la cuota del sitio |

Cada `PUT` deja una línea en el log (`subida` o `subida fallida`) con el sitio,
la ruta, los bytes recibidos, la duración en ms, el status y, si falló, el
`motivo`: `tamaño`, `cuota`, `timeout`, `cliente`, `ocupado`, `velocidad`,
`almacenamiento`, `bd`, `petición` (un 400) o `ruta`. Nunca la llave.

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

## Buzón

Los visitantes de un sitio mandan mensajes con fotos sin iniciar sesión, y el
dueño los lee con **la llave de su sitio**. Un buzón puede tener además una
[llave de lectura](#llave-de-lectura). Cada sitio declara sus buzones en la config
(`SITE_MAILBOXES_<SITIO>`, ver [Configuración](#configuración)). Un buzón que
no es del sitio del host responde 404.

### Enviar (público)

`POST /_buzon/{buzon}/{hilo}` al host del sitio, en `multipart/form-data`.
Responde `201 {"id": "…"}`.

| Campo | | Límite |
|---|---|---|
| `texto` | obligatorio | 4000 caracteres |
| `nombre` | opcional | 100 caracteres, una línea |
| `datos` | opcional | JSON válido de hasta 16 KB (p. ej. el modelo y el precio que se estaba viendo) |
| `fotos` | hasta 5 | JPG, PNG o WebP de hasta 5 MB cada una |
| `cf-turnstile-response` | si el buzón tiene Turnstile | lo pone el widget |

- El tipo de cada foto se decide por **sus primeros bytes**, no por la
  extensión ni por lo que diga el navegador; se guarda y se sirve con el tipo
  detectado. HEIC (iPhone) no se acepta: hay que convertirlo a JPG en el
  navegador antes de mandarlo. Un `<input type=file>` sin archivo se ignora.
- Un campo desconocido o repetido es 400.
- El `hilo` agrupa una conversación (p. ej. el código de una cotización):
  letras, números, `.`, `_`, `~` y `-`, hasta 64. **Lo elige quien manda y no
  prueba nada**: cualquiera puede mandar a cualquier hilo.
- Si la petición trae `Origin` (todo navegador lo manda en un `POST`), tiene
  que ser un host del sitio; si no, 403. Sin `Origin` (curl, una app) pasa:
  para eso está Turnstile.
- **Turnstile** es opcional por buzón (`…_TURNSTILE_SECRET`). Si el buzón lo
  tiene, el token se verifica con Cloudflare (`siteverify`) y además tiene que
  venir de una página de un host del sitio. Si Cloudflare no responde, el
  envío se rechaza con 503: un buzón con Turnstile no recibe sin verificar.
- El campo `cf-turnstile-response` tiene que ir **antes de las fotos** (si no,
  400): se verifica en cuanto llega, y así no se guarda ninguna foto antes de
  saber que no es un robot. Con el widget dentro del `<form>`, basta con
  ponerlo antes de los `<input type=file>`.
- La **IP del remitente no se guarda**: solo se usa, en memoria, para el
  límite por IP. El log de cada envío (`buzón: mensaje` o `buzón: mensaje
  rechazado`) lleva el sitio, el buzón, el hilo, cuántas fotos, los bytes, la
  duración, el status y el `motivo`; ni la IP ni el contenido.

| Status | Cuándo |
|---|---|
| `400` | Campo que falta, sobra, se repite o es inválido; una foto que no es JPG, PNG ni WebP; hilo inválido; token de Turnstile después de las fotos; el cliente cortó el envío |
| `403` | `Origin` ajeno, o Turnstile que falta o no pasó |
| `404` | El buzón no es de este sitio |
| `408` | El envío pasó `UPLOAD_IDLE_TIMEOUT_SECS` sin mandar datos, o pasó de `UPLOAD_TOTAL_TIMEOUT_SECS` |
| `413` | Una foto de más de 5 MB, o un cuerpo de más de 25 MB + 64 KB (por `Content-Length` se rechaza sin leerlo) |
| `429` | Demasiados envíos por minuto desde la IP o al mismo hilo (trae `Retry-After`) |
| `503` | No hay lugar para recibir fotos, o Cloudflare no respondió al verificar Turnstile (trae `Retry-After`) |
| `507` | El buzón está lleno, llegó a su máximo de mensajes, o el hilo llegó al suyo |

```html
<form id="buzon">
  <input name="nombre" maxlength="100">
  <textarea name="texto" maxlength="4000" required></textarea>
  <!-- El widget va antes de las fotos. -->
  <div class="cf-turnstile" data-sitekey="…"></div>
  <input type="file" name="fotos" accept="image/jpeg,image/png,image/webp" multiple>
  <button>Enviar</button>
</form>
<script>
  document.getElementById("buzon").addEventListener("submit", async (e) => {
    e.preventDefault();
    const form = new FormData(e.target);
    form.append("datos", JSON.stringify({ modelo: "isla", precio: 12500 }));
    const res = await fetch("/_buzon/cocinas/COT-2026-118", { method: "POST", body: form });
    const { id, error } = await res.json();
    // 201 → id; si no, `error` trae el motivo en español.
  });
</script>
```

### Llave de lectura

Opcional, con `MAILBOX_<SITIO>__<BUZON>_READ_TOKEN`. Es para leer el buzón
desde un lugar donde no conviene guardar la llave del sitio, como el navegador
de quien atiende a los clientes. Solo sirve en su buzón y solo para **listar
mensajes, bajar fotos y marcar como leídos**. Todo lo demás de `/_api/`
(publicar, borrar, listar archivos, otro buzón) responde `403`.

Quien la tenga puede leer todo el buzón: si se filtra, se cambia sin tocar la
llave del sitio. En el log, `key` dice qué llave se usó (`sitio` o `lectura`).

### Leer (con la llave del sitio)

| Método y ruta | Qué hace |
|---|---|
| `GET /_api/buzon/{buzon}/mensajes?hilo=&despues=&no_leidos=1&limite=` | Mensajes del más viejo al más nuevo (`limite` de 1 a 200, 50 por defecto) |
| `GET /_api/buzon/{buzon}/fotos/{id}` | Una foto, con su tipo |
| `POST /_api/buzon/{buzon}/leidos` | `{"ids": [...]}` (hasta 1000) → `{"marcados": n}`, los que cambiaron |
| `DELETE /_api/buzon/{buzon}/mensajes/{id}` | Un mensaje con sus fotos → `204`, o `404` |
| `DELETE /_api/buzon/{buzon}/hilos/{hilo}` | Todo el hilo → `{"borrados": n}` |

```json
{
  "mensajes": [
    {
      "id": "01a2527c-588d-7256-a920-1a3db5803dc6",
      "hilo": "COT-2026-118",
      "fecha": "2026-12-07T21:50:10Z",
      "nombre": "Ana",
      "texto": "¿Se puede en nogal?",
      "datos": { "modelo": "isla", "precio": 12500 },
      "fotos": [{ "id": "01a2527c-5698-76fd-b960-f54ece07c092", "tipo": "image/jpeg", "bytes": 418304 }],
      "leido": false
    }
  ],
  "siguiente": "01a2527c-588d-7256-a920-1a3db5803dc6"
}
```

- La paginación va **por `id`** (UUIDv7, ordenados por tiempo), no por fecha.
  `siguiente` es el `id` del último mensaje de la página (`null` si vino
  vacía). Se guarda y se vuelve a pedir con `despues=<siguiente>`; se terminó
  cuando la página viene con menos de `limite`. Lo mismo sirve para preguntar
  "¿hay algo nuevo?" de vez en cuando: un mensaje que llega después siempre
  tiene un `id` mayor que todos los ya visibles, así que no se salta ninguno.
- `fecha` va en UTC.
- **`texto`, `nombre`, `datos` e `hilo` los escribió un desconocido.** El
  servicio quita los caracteres de control, pero no "limpia" HTML: el panel
  del dueño tiene que mostrarlos **como texto** (`textContent`, no
  `innerHTML`), nunca como HTML.
- Las fotos solo se bajan con la llave; no hay URL pública.
- Las tres primeras rutas también aceptan la llave de lectura del buzón.

```ruby
require "net/http"
require "json"

uri = URI("https://visor.example.com/_api/buzon/cocinas/mensajes")
despues = File.exist?("ultimo-id") ? File.read("ultimo-id") : nil
loop do
  uri.query = URI.encode_www_form({ despues: despues, limite: 200 }.compact)
  req = Net::HTTP::Get.new(uri)
  req["Authorization"] = "Bearer #{ENV.fetch('PUBLICADOR_TOKEN')}"
  res = Net::HTTP.start(uri.host, uri.port, use_ssl: true) { |http| http.request(req) }
  pagina = JSON.parse(res.body)
  pagina["mensajes"].each do |m|
    puts "#{m['fecha']} [#{m['hilo']}] #{m['nombre']}: #{m['texto']}"
  end
  despues = pagina["siguiente"] || despues
  break if pagina["mensajes"].size < 200
end
File.write("ultimo-id", despues) if despues
```

### Topes del buzón

Cada buzón tiene su **propio tope**, que **no** cuenta contra la cuota de
publicación del sitio: nadie puede llenar la cuota desde un formulario público
y bloquear las publicaciones.

- **Espacio** (`…_QUOTA_MB`): las fotos más el texto, el nombre y los datos
  de cada mensaje.
- **Mensajes en todo el buzón** (`…_MAX_MESSAGES`): sin este, un hilo nuevo
  por mensaje le daría la vuelta al tope por hilo.
- **Mensajes por hilo** (`…_MESSAGES_PER_THREAD`).

Al llegar a cualquiera, 507 hasta que el dueño borre mensajes. El uso se lleva
exacto en Postgres, como el de los sitios.

### Aviso al celular (ntfy)

Si el buzón tiene tema (`…_NTFY_TOPIC`), cada mensaje guardado manda un aviso
a ese tema de ntfy. Por ejemplo:

> **Mensaje nuevo en cocinas**
> Sitio visor-elcocinator, hilo k3x9a2m7qp, 2 fotos

- **El aviso no lleva el contenido**: ni el texto, ni el nombre, ni `datos`,
  ni la IP de quien lo mandó. Solo el sitio, el buzón, el hilo y cuántas
  fotos. Para leer el mensaje hay que pedirlo con la llave.
- **Un fallo de ntfy nunca hace fallar el envío.** El aviso sale después de
  guardar el mensaje, en una tarea aparte: el visitante ya recibió su 201.
  - Si ntfy no responde, o responde 429 o 5xx, se intenta 3 veces (de
    inmediato, a los 5 s y a los 30 s).
  - Un 4xx (token o permiso mal) no se reintenta.
  - Si fallan todos los intentos, queda en el log y el mensaje sigue en el
    buzón.
- Hay un tope de 32 avisos pendientes. Si ntfy está caído y llegan más, los
  de más se tiran (con aviso en el log) en vez de juntarse en memoria.
- Envíos rechazados (400, 429, 507…) no avisan.

### Retención

Un hilo sin mensajes nuevos en **6 meses** (183 días; `…_RETENTION_DAYS`
para otro plazo) se borra solo, con sus fotos.

- Corre al arrancar y cada 24 h.
- Cuenta desde el **último** mensaje del hilo: un hilo con actividad reciente
  se queda entero.
- Si llega un mensaje mientras se borra, el hilo se salva (se revisa con el
  buzón bloqueado).
- Los buzones que salieron de la config no se tocan.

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
| `SITE_MAILBOXES_<SITIO>` | no | | Buzones del sitio, separados por comas (p. ej. `cocinas`): minúsculas, números y `-` sin repetir |
| `MAILBOX_<SITIO>__<BUZON>_QUOTA_MB` | no | `1024` | Espacio del buzón: fotos más texto, nombre y datos |
| `MAILBOX_<SITIO>__<BUZON>_MAX_MESSAGES` | no | `20000` | Mensajes en todo el buzón |
| `MAILBOX_<SITIO>__<BUZON>_MESSAGES_PER_THREAD` | no | `500` | Mensajes por hilo |
| `MAILBOX_<SITIO>__<BUZON>_TURNSTILE_SECRET` | no | | Secreto de Turnstile. Si está, el buzón **exige** Turnstile |
| `MAILBOX_<SITIO>__<BUZON>_READ_TOKEN` | no | | [Llave de lectura](#llave-de-lectura) del buzón (Secret): mínimo 32 caracteres y distinta a todas las demás llaves |
| `MAILBOX_<SITIO>__<BUZON>_NTFY_TOPIC` | no | | Tema de ntfy al que se avisa cada mensaje (letras, números, `_` y `-`, hasta 64). Sin él, el buzón no avisa |
| `MAILBOX_<SITIO>__<BUZON>_RETENTION_DAYS` | no | `183` | Días sin mensajes tras los que se borra un hilo |
| `NTFY_URL` | si algún buzón tiene tema | | Base de ntfy, `http://` o `https://`, sin usuario ni contraseña |
| `NTFY_TOKEN` | si algún buzón tiene tema | | Token de ntfy con permiso de escritura en esos temas (Secret) |
| `MAILBOX_PER_IP_PER_MIN` | no | `5` | Envíos al buzón por minuto desde una IP (una IPv6 cuenta por su `/64`) |
| `MAILBOX_PER_THREAD_PER_MIN` | no | `10` | Envíos por minuto a un mismo hilo, de cualquier IP |
| `MAILBOX_MAX_CONCURRENT` | no | `2` | Envíos con fotos a la vez, aparte de las subidas de la API (que un formulario público no deje a la API en 503) |
| `PORT` | no | `3000` | Único puerto (sitios, API y salud) |
| `RUST_LOG` | no | `info` | |

`<SITIO>` es el nombre en mayúsculas con `-` cambiado por `_`
(`visor-example` → `SITE_TOKEN_VISOR_EXAMPLE`), y lo mismo `<BUZON>`, con
**doble** `_` entre los dos (`MAILBOX_VISOR_EXAMPLE__COCINAS_QUOTA_MB`). Si
algo falta o está mal, el servicio no arranca. Agregar un sitio es solo configuración. Para
revocar una llave basta con cambiarla. Los logs llevan el nombre del sitio,
**nunca** la llave.

Si se quita un sitio de `SITES` (o un buzón de `SITE_MAILBOXES_<SITIO>`), sus
archivos y mensajes **no se borran** (pudo ser un error al editar la config).
Al arrancar, el log avisa de cada sitio con archivos y cada buzón con mensajes
que ya no está configurado.

## Almacenamiento y cuotas

- Hay un solo bucket. Cada sitio va en su prefijo y las fotos del buzón en
  `_buzon/<sitio>/<buzon>/<hilo>/<id>` (ningún sitio puede llamarse `_…`).
  Una llave nunca sale de su prefijo.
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
  borra cuando su versión tiene más de una hora; el log dice cuántos borró. Lo
  mismo con las fotos del buzón sin fila en Postgres (p. ej. de un envío que
  falló después de guardarlas). Una clave sin versión no se borra (solo se
  avisa), y los sitios que salieron de `SITES` no se tocan.
- Las subidas de hasta 50 MB pasan a MinIO **en streaming** (multipart en
  partes de 5 MB), sin cargarse completas en memoria. Hay un máximo de subidas
  simultáneas y timeouts, para que un cliente lento no acapare el servicio.
- **No hay respaldo fuera de casa.** La copia maestra está en el programa de
  cada cliente (p. ej. el modelo de SketchUp), que puede volver a publicar.

## Límites de velocidad y réplicas

Los límites (subidas por minuto por sitio, llaves malas por IP y, en el buzón,
mensajes por IP y por hilo) se llevan **en memoria**. Por eso el servicio
corre con **una sola réplica**: con dos, cada una contaría por su lado (y el
orden de los `id` del buzón también depende de eso).

La memoria de los límites está acotada: las ventanas vencidas se tiran una vez
por minuto y nunca hay más de 100 000 contadores por limitador. Si un ataque
con muchas IPs los llena, una IP nueva recibe 429 hasta que se libere lugar
(mejor un 429 de más que dejar de contar).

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
- Si algún buzón usa Turnstile: el **secreto** en el Secret del servicio y
  **salida HTTPS** hacia `challenges.cloudflare.com` (si hay NetworkPolicy de
  egress).
- Si algún buzón avisa por ntfy:
  - `NTFY_TOKEN` va en el **Secret** del servicio;
  - `NTFY_URL` puede ser el Service interno de ntfy (no hace falta salir a
    internet);
  - salida hacia ntfy, si hay NetworkPolicy de egress;
  - un **usuario de ntfy propio** del servicio, con escritura **solo** en los
    temas de los buzones, y no un token que pueda escribir en cualquier tema;
  - los temas, con quién los lee.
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
