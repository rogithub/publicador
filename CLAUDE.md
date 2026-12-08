# publicador: contexto para Claude

Servicio HTTP en Rust que publica sitios estáticos multi-cliente (después,
también un buzón y avisos). Es hermano de `urlshortener`. **El encargo
completo está en `PROMPT.md`** (local, no está en git): léelo entero antes de
planear cualquier etapa. Lo que diga ese archivo manda sobre este.

**El diseño aprobado está en `docs/diseno.md`**: módulos, esquema, claves
versionadas, cuotas, rutas válidas, `Content-Type` y ajustes del revisor.
Léelo antes de planear una etapa; si la etapa cambia algo de ahí, actualízalo
en el mismo commit.

## Estado

Las 5 etapas del encargo están terminadas y aprobadas (la 5 el 8 dic 2026).
El servicio está completo; lo que siga es mantenimiento o un encargo nuevo
(vuelve a plan mode). Actualiza esta línea si cambia el estado.

## Forma de trabajo

- **Plan mode antes de cada etapa.** No escribas código hasta que Rodrigo
  apruebe el plan. Otro Claude revisa cada etapa.
- Una etapa termina con `cargo fmt --check`, `cargo clippy --all-targets -- -D
  warnings` y `cargo test` en verde, más **un commit propio**. Después te
  **detienes**: resumes qué hiciste, qué decidiste y qué quedó pendiente, y
  esperas la revisión.
- **Nunca hagas `git push`** salvo que Rodrigo lo pida: el CI publica la
  imagen en cada push a `main`.
- **Pregunta** antes de decidir algo que no esté en `PROMPT.md`: una
  dependencia grande, un cambio de API o un límite. Si algo del encargo te
  parece mal, dilo.
- Idioma: respuestas en español. Identificadores en inglés; comentarios,
  mensajes de error y logs en español, como en `urlshortener`.

## Fuentes

La especificación (fichas del catálogo), el pedido del primer cliente con sus
cambios aceptados, el modelo (`urlshortener`) y las reglas del cluster están
en otros repos de esta máquina. Las rutas están en **`CLAUDE.local.md`** (no se
sube: está en `.gitignore`). Léelo antes de planear una etapa.

Los cambios aceptados en el pedido del primer cliente (cursor por `id`,
Turnstile, `DELETE` de un mensaje y listado barato de texturas) son parte del
contrato, aunque las fichas todavía no los tengan.

## Stack y lints (igual que `urlshortener`)

- Rust 1.98.0 (`rust-toolchain.toml`), `unsafe_code = "forbid"`, y
  `unwrap_used`/`expect_used = "deny"`, permitidos solo en pruebas
  (`clippy.toml`).
- axum 0.8, tokio, sqlx 0.8 (las migraciones en `migrations/` se aplican al
  arrancar), thiserror + anyhow, tracing con logs JSON y tower-http.
- `src/lib.rs` arma el `Router` y el `AppState`; `src/main.rs` solo lee la
  config y arranca. Va un módulo por tema.
- Pruebas de punta a punta en `tests/` contra el `Router` con
  `tower::ServiceExt::oneshot` y `#[sqlx::test]`.

## Diseño

- **Handlers delgados**: solo traducen HTTP ↔ dominio. La lógica (cuotas,
  rutas, permisos, límites) se prueba sin HTTP.
- **Traits chicos** (`Store`, `Notifier`, el reloj si hace falta), con la
  implementación real armada una sola vez en `main.rs`/`AppState` y la falsa en
  las pruebas. Las pruebas del contrato de `Store` corren contra la versión en
  memoria (y contra S3 si hay MinIO a mano).
- **Sin abstracción especulativa**: solo hay trait si existen dos
  implementaciones reales. Si dudas, lo simple.
- **Tipos que impiden lo inválido**: `SafePath` solo se construye validado; un
  sitio resuelto es un `Site`; la llave tiene un `Debug` que no la muestra.
- Los errores del dominio forman un enum y se convierten a
  `{"error": "mensaje"}` en un solo lugar (`error.rs`).
- Funciones cortas; los comentarios explican el *porqué*.

## No se negocia

- **Streaming**: subidas de hasta 50 MB y descargas sin cargar el archivo
  completo en RAM. El pod tendrá un límite de unos cientos de MiB.
- **Rutas seguras**: se rechazan `..`, `//`, `\`, caracteres de control, rutas
  absolutas, nombres reservados y rutas muy largas, con pruebas que incluyan
  las variantes codificadas en `%`.
- **Sin listados** sin llave. Una carpeta sirve su `index.html` o 404.
- **Cuotas exactas en Postgres**: reemplazar descuenta el tamaño viejo, y una
  subida fallida no infla el uso ni deja un archivo a medias visible.
- **Una llave nunca sale de su prefijo** en el bucket.
- **Nunca** llaves, tokens ni credenciales en logs (tampoco en el `Debug` de la
  config). En el log va el nombre del sitio.
- Auth en tiempo constante, sin cortar en el primer sitio que coincide.

## Lo que no te toca

- **No toques** los repos del catálogo ni de los manifests del cluster (rutas en
  `CLAUDE.local.md`). Si la especificación debe cambiar, propónlo.
- Manifests, Secrets, rutas de Cloudflare, buckets, usuarios de MinIO y la BD
  de producción los hace Rodrigo. Tú documentas en el README lo que necesita el
  servicio.
- **No te conectes a la BD de producción.** Las pruebas corren contra un
  Postgres desechable en podman (puerto 55432, ver "Desarrollo" en el README).
  No se usa ningún otro Postgres compartido.
- **`PROMPT.md` no se sube** (está en `.gitignore`): el repo es público y ese
  archivo trae datos internos. No copies a `README.md` ni a `CLAUDE.md` IPs,
  puertos ni nombres internos del cluster.
- **Respaldos**: por ahora nada de publicador sale de casa (decisión del 7 dic
  2026). Ni la BD ni el bucket van al respaldo externo.
- Si hace falta correr algo en producción, deja el script en la carpeta puente
  (ver `CLAUDE.local.md`); Rodrigo lo corre y la salida queda ahí mismo. Nunca
  dejes secretos en claro.

## Comandos

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test          # DATABASE_URL del Postgres desechable (README, "Desarrollo")
cargo audit
```

Si `cargo audit` marca un crate, revisa con `cargo tree -i <crate> --target all`
si de verdad se compila. Los que solo están en `Cargo.lock` por los drivers de
sqlx que no usamos se ignoran en `.cargo/audit.toml`, con su explicación.
