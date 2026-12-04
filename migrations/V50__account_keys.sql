-- An account can be signed in to with more than Telegram. Each row of `account`
-- is now one key to an account — a Telegram user, a Discord user — and the
-- account itself is the browser id the rows share (`owner`). Every "is this an
-- account" question (`WHERE owner = …`) reads as it did.
ALTER TABLE account DROP CONSTRAINT account_pkey;
ALTER TABLE account ALTER COLUMN telegram_user DROP NOT NULL;
ALTER TABLE account ADD COLUMN provider TEXT NOT NULL DEFAULT 'telegram';
ALTER TABLE account ADD COLUMN subject TEXT;
UPDATE account SET subject = telegram_user::text;
ALTER TABLE account ALTER COLUMN subject SET NOT NULL;
ALTER TABLE account ADD PRIMARY KEY (provider, subject);
CREATE UNIQUE INDEX account_telegram_user_idx ON account (telegram_user) WHERE telegram_user IS NOT NULL;

-- Which key opened a session: unlinking a key ends the sessions it opened.
ALTER TABLE account_session ALTER COLUMN telegram_user DROP NOT NULL;
ALTER TABLE account_session ADD COLUMN provider TEXT NOT NULL DEFAULT 'telegram';

-- A username was bound to the Telegram account; one chosen by an account
-- signed in with Discord alone has none.
ALTER TABLE account_username ALTER COLUMN telegram_user DROP NOT NULL;

-- A Telegram sign-in can also be a link: a browser signed in to an account
-- adding Telegram as another key to it. The session that asked is kept (as its
-- hash) so the link lands on that account and no other.
ALTER TABLE account_signin ADD COLUMN mode TEXT NOT NULL DEFAULT 'signin';
ALTER TABLE account_signin ADD COLUMN session_hash TEXT;
ALTER TABLE account_signin ADD COLUMN outcome JSONB;

-- Discord's authorize page is used to connect alerts, to sign in, and to link
-- Discord to an account signed in already. How it ended, for the tab waiting.
ALTER TABLE discord_link ADD COLUMN mode TEXT NOT NULL DEFAULT 'notify';
ALTER TABLE discord_link ADD COLUMN session_hash TEXT;
ALTER TABLE discord_link ADD COLUMN outcome JSONB;
ALTER TABLE discord_link ADD COLUMN finished BOOLEAN NOT NULL DEFAULT false;

-- A key that is already another account's, proven by the same person who holds
-- a session of this one: the two accounts may be joined, keeping one's things.
-- Good for fifteen minutes, and only for the session that asked.
CREATE TABLE account_merge_offer (
    token        TEXT PRIMARY KEY,
    session_hash TEXT NOT NULL,
    this_owner   TEXT NOT NULL,
    other_owner  TEXT NOT NULL,
    created_at   BIGINT NOT NULL
);

-- An account whose keys moved to another when two were joined. Its things stay
-- under its id, untouched, and the id stays an account's — never opened by the
-- id alone — so nothing of it can be read by whoever saw that id.
CREATE TABLE account_merged (
    owner     TEXT PRIMARY KEY,
    into_owner TEXT NOT NULL,
    at        BIGINT NOT NULL
);
