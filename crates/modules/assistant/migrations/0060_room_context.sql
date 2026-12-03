-- Local folder context (docs/architecture/local-folder-context.md). The folder is indexed on the
-- user's Mac; only its label and the few snippets relevant to what was said reach the server
-- (redacted again on arrival). Not in 05a; schema `assistant` owns them. Ids of other modules
-- (workspace, room) are plain uuid columns.

CREATE TABLE IF NOT EXISTS assistant.room_context (
    room_id      uuid        PRIMARY KEY,
    workspace_id uuid        NOT NULL,
    label        text        NOT NULL,
    updated_at   timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS assistant.room_context_snippets (
    id           uuid        PRIMARY KEY,
    workspace_id uuid        NOT NULL,
    room_id      uuid        NOT NULL,
    path         text        NOT NULL,   -- "<label>/<relative path>", never absolute
    line_start   integer     NOT NULL,
    line_end     integer     NOT NULL,
    language     text        NOT NULL DEFAULT '',
    text         text        NOT NULL,
    query        text        NOT NULL DEFAULT '',
    hits         integer     NOT NULL DEFAULT 1,
    created_at   timestamptz NOT NULL DEFAULT now(),
    last_seen_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (room_id, path, line_start, line_end)
);

CREATE INDEX IF NOT EXISTS room_context_snippets_room_seen_idx
    ON assistant.room_context_snippets (room_id, last_seen_at DESC);
