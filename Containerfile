# Multi-stage. CI la construye solo para amd64; localmente sirve para la
# arquitectura de la máquina.

# La misma versión de Rust que rust-toolchain.toml, sobre bookworm como el
# runtime: el binario se compila con la misma glibc con la que corre. La imagen
# trae el compilador de C que necesita aws-lc-rs (TLS de object_store).
FROM rust:1.98.0-bookworm AS build

WORKDIR /app
COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY migrations ./migrations
COPY src ./src

RUN cargo build --release

# ── runtime ─────────────────────────────────────────────────────────────
FROM debian:bookworm-slim

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates && \
    rm -rf /var/lib/apt/lists/* && \
    useradd --system --uid 10001 app

WORKDIR /app
COPY --from=build /app/target/release/publicador ./publicador

USER 10001
# Un solo puerto: sitios, API y salud (lo que ve el túnel).
ENV PORT=3000
EXPOSE 3000
CMD ["./publicador"]
