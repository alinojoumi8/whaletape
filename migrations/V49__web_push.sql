-- Alerts as the browser's own notifications (Web Push), for readers who use
-- neither Telegram nor Discord, or whose network blocks both: an iPhone with
-- the site on its Home Screen is reached through Apple even where they are not.

-- The server's signing key for the push services (VAPID), made on first start.
CREATE TABLE push_key (
    id         INTEGER PRIMARY KEY,
    pkcs8      BYTEA NOT NULL,
    created_at BIGINT NOT NULL
);

-- One browser that said yes to notifications. The endpoint is the push
-- service's address for it; `id` is its hash, so the page can name a device
-- without the address leaving the server.
CREATE TABLE push_device (
    endpoint   TEXT PRIMARY KEY,
    id         TEXT NOT NULL,
    owner      TEXT NOT NULL,
    p256dh     TEXT NOT NULL,
    auth       TEXT NOT NULL,
    label      TEXT,
    linked_at  BIGINT NOT NULL,
    utc_offset INTEGER NOT NULL DEFAULT 0,
    zone       TEXT,
    muted      BOOLEAN NOT NULL DEFAULT false
);
CREATE INDEX push_device_owner_idx ON push_device (owner);

-- Messages sent and refused a day, per way of telling other than Telegram's
-- (which keeps `telegram_sent`), for the status page.
CREATE TABLE notify_sent (
    channel TEXT NOT NULL,
    day     BIGINT NOT NULL,
    sent    BIGINT NOT NULL DEFAULT 0,
    failed  BIGINT NOT NULL DEFAULT 0,
    expired BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (channel, day)
);
