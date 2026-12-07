-- Buzón (etapa 4): mensajes de visitantes, con fotos, que el dueño del sitio
-- lee con su llave.

-- Uso exacto de cada buzón configurado (la fila se crea al arrancar). Como
-- `site_usage`, cada escritura empieza con `FOR UPDATE` sobre esta fila.
-- No cuenta para la cuota de publicación del sitio.
CREATE TABLE mailbox_usage (
    site          TEXT   NOT NULL,
    mailbox       TEXT   NOT NULL,
    -- SUM(messages.size_bytes) + SUM(photos.size_bytes) del buzón.
    used_bytes    BIGINT NOT NULL DEFAULT 0 CHECK (used_bytes >= 0),
    message_count BIGINT NOT NULL DEFAULT 0 CHECK (message_count >= 0),
    PRIMARY KEY (site, mailbox)
);

CREATE TABLE messages (
    -- uuidv7, asignado con la fila de uso bloqueada: dentro de un buzón el
    -- orden de los ids es el orden en que se hicieron visibles (el cursor
    -- `despues` no se salta ninguno).
    id         UUID        PRIMARY KEY,
    site       TEXT        NOT NULL,
    mailbox    TEXT        NOT NULL,
    thread     TEXT        COLLATE "C" NOT NULL,
    name       TEXT,
    text       TEXT        NOT NULL,
    data       JSONB,
    -- Bytes del mensaje sin sus fotos: texto y nombre como se guardaron,
    -- datos como llegaron.
    size_bytes BIGINT      NOT NULL CHECK (size_bytes >= 0),
    read       BOOLEAN     NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (site, mailbox) REFERENCES mailbox_usage (site, mailbox)
);

CREATE INDEX messages_by_mailbox ON messages (site, mailbox, id);
CREATE INDEX messages_by_thread ON messages (site, mailbox, thread, id);

CREATE TABLE photos (
    id           UUID     PRIMARY KEY,
    message_id   UUID     NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    position     SMALLINT NOT NULL,
    -- `_buzon/<sitio>/<buzon>/<hilo>/<id>`.
    object_key   TEXT     NOT NULL UNIQUE,
    content_type TEXT     NOT NULL,
    size_bytes   BIGINT   NOT NULL CHECK (size_bytes >= 0),
    UNIQUE (message_id, position)
);
