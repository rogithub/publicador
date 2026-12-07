-- Uso por sitio y archivos publicados. Postgres es la fuente de verdad de qué
-- se sirve: un objeto de MinIO sin fila aquí no existe para nadie (es un
-- huérfano que la limpieza borra).

-- Una fila por sitio configurado; el servicio la crea al arrancar. Se bloquea
-- con FOR UPDATE en cada subida para que la cuota sea exacta aunque lleguen
-- subidas en paralelo.
CREATE TABLE site_usage (
    site        TEXT PRIMARY KEY,
    used_bytes  BIGINT NOT NULL DEFAULT 0 CHECK (used_bytes >= 0),
    file_count  BIGINT NOT NULL DEFAULT 0 CHECK (file_count >= 0)
);

CREATE TABLE files (
    site         TEXT NOT NULL REFERENCES site_usage (site),
    -- COLLATE "C": orden por bytes, para listar y borrar por prefijo con un
    -- rango sobre la llave primaria.
    path         TEXT COLLATE "C" NOT NULL,
    -- <sitio>/<ruta>@<uuidv7>: cada subida escribe un objeto nuevo y nunca
    -- sobrescribe el que se está sirviendo.
    object_key   TEXT NOT NULL UNIQUE,
    size_bytes   BIGINT NOT NULL CHECK (size_bytes >= 0),
    sha256       TEXT NOT NULL,
    content_type TEXT NOT NULL,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (site, path)
);
