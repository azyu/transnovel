-- Keep existing chapter numbers as storage keys for translations, completions and views.
-- Only Kakuyomu needs a separate position in the current table of contents.
ALTER TABLE chapters ADD COLUMN episode_id TEXT;
ALTER TABLE chapters ADD COLUMN display_number INTEGER;
ALTER TABLE watchlist_episodes ADD COLUMN episode_id TEXT;
ALTER TABLE watchlist_episodes ADD COLUMN display_number INTEGER;
ALTER TABLE viewed_episodes ADD COLUMN episode_id TEXT;

CREATE UNIQUE INDEX idx_chapters_episode_id
    ON chapters(novel_id, episode_id) WHERE episode_id IS NOT NULL;
CREATE UNIQUE INDEX idx_watchlist_episode_id
    ON watchlist_episodes(site, novel_id, episode_id) WHERE episode_id IS NOT NULL;
