-- Track 2: optional wallet/account attribution on whale events (on-chain CEX flows, DEX whales, Hyperliquid).

ALTER TABLE whale_event ADD COLUMN IF NOT EXISTS wallet TEXT;

CREATE INDEX IF NOT EXISTS whale_event_wallet_idx ON whale_event (wallet) WHERE wallet IS NOT NULL;
