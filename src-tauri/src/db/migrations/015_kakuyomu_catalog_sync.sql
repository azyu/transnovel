ALTER TABLE novels ADD COLUMN catalog_fingerprint TEXT;
ALTER TABLE watchlist_items ADD COLUMN last_check_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chapters ADD COLUMN body_revision INTEGER NOT NULL DEFAULT 0;
