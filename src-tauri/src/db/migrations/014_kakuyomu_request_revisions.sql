-- Number requests before network I/O and record the most recent catalog applied per work.
ALTER TABLE novels ADD COLUMN catalog_request INTEGER NOT NULL DEFAULT 0;
ALTER TABLE novels ADD COLUMN catalog_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chapters ADD COLUMN body_request INTEGER;
