-- Alerts can go to more than one place, and each place can be turned off
-- without being disconnected.
ALTER TABLE telegram_chat ADD COLUMN muted BOOLEAN NOT NULL DEFAULT false;

-- Discord users an alert is sent to, per browser id like the Telegram chats:
-- the bot writes to them in a direct message it opened when they connected.
CREATE TABLE discord_user (
    owner      TEXT NOT NULL,
    user_id    BIGINT NOT NULL,
    name       TEXT,
    dm_channel BIGINT NOT NULL,
    linked_at  BIGINT NOT NULL,
    utc_offset INTEGER NOT NULL DEFAULT 0,
    zone       TEXT,
    muted      BOOLEAN NOT NULL DEFAULT false,
    PRIMARY KEY (owner, user_id)
);
CREATE INDEX discord_user_owner_idx ON discord_user (owner);

-- A connect waiting on Discord's authorize page: the state it carries says
-- which browser it is for, and the redirect it must be finished with.
CREATE TABLE discord_link (
    state      TEXT PRIMARY KEY,
    owner      TEXT NOT NULL,
    redirect   TEXT NOT NULL,
    created_at BIGINT NOT NULL,
    utc_offset INTEGER NOT NULL DEFAULT 0,
    zone       TEXT
);
