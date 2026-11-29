-- Meeting bots (WarpBot): a headless browser that joins an external meeting for a copilot
-- session and streams each participant's audio (docs/architecture/meet-bot.md). The table is
-- also the job queue: workers claim `queued` rows with FOR UPDATE SKIP LOCKED.
CREATE TABLE IF NOT EXISTS copilot.meeting_bots (
    id              uuid PRIMARY KEY,
    workspace_id    uuid NOT NULL,
    room_id         uuid NOT NULL,
    requested_by    uuid NOT NULL,
    platform        varchar(20) NOT NULL,
    meeting_url     varchar(1000) NOT NULL,
    bot_name        varchar(100) NOT NULL,
    status          varchar(20) NOT NULL,
    status_detail   varchar(500),
    leave_requested boolean NOT NULL DEFAULT false,
    -- true when the session was created for this bot: the bot leaving ends the session.
    owns_session    boolean NOT NULL,
    worker_id       varchar(100),
    last_seen_at    timestamptz,
    joined_at       timestamptz,
    ended_at        timestamptz,
    created_at      timestamptz NOT NULL,
    updated_at      timestamptz NOT NULL
);

CREATE INDEX IF NOT EXISTS ix_copilot_meeting_bots_room
    ON copilot.meeting_bots (room_id);
CREATE INDEX IF NOT EXISTS ix_copilot_meeting_bots_workspace
    ON copilot.meeting_bots (workspace_id, created_at DESC);
CREATE INDEX IF NOT EXISTS ix_copilot_meeting_bots_queue
    ON copilot.meeting_bots (created_at) WHERE status = 'queued';
