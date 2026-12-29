# Rust Backend

This document covers `src-tauri/src/`. Use the root `AGENTS.md` for repo-wide workflow and coordination rules.

## Structure

```text
src/
├── lib.rs              # Tauri builder, plugin init, command registration
├── main.rs             # Binary entry point
├── commands/           # Thin IPC handlers
├── services/           # Translation orchestration, provider clients, cache, OAuth
├── parsers/            # Site parsers implementing NovelParser
├── models/             # Shared serde structs
└── db/                 # SQLite init and migrations
```

## Current Backend Boundaries

### Service modules

- `translator.rs` owns translation orchestration and provider routing.
- `gemini.rs`, `openai_compatible.rs`, and `codex.rs` own provider-specific HTTP, auth, and streaming parsing.
- `openai_oauth.rs` owns OAuth token acquisition, refresh, and storage for `openai-oauth`.
- `credential_store.rs` owns OS credential store access (macOS Keychain, Windows Credential Manager, Linux keyutils) behind the `CredentialStore` trait; tests use its `fake::FakeStore`. Linux keyutils keeps entries in kernel memory, so they do not survive a reboot. Linux is not a release target (`release.yml` builds macOS and Windows only).
- `cache.rs`, `paragraph.rs`, and `substitution.rs` own shared translation support logic.
- `api_logger.rs` owns writes and queries for `api_logs`.
- `background_translation.rs` owns whole-chapter translation that emits no frontend events (next-chapter prefetch), its time limits, and the per-chapter claim that keeps one translation of a chapter running at a time.

### Provider routing

```rust
pub enum ApiClient {
    Gemini(GeminiClient),
    OpenAICompatible(OpenAICompatibleClient),
    Codex(CodexClient),
}
```

- `gemini` routes to `GeminiClient`.
- `openrouter` routes to `OpenAICompatibleClient::new_openrouter()`.
- `anthropic`, `openai`, and `custom` route to `OpenAICompatibleClient::new_with_base_url()`.
- `openai-oauth` routes to `CodexClient` after token refresh through `openai_oauth`.

## Working Rules

- Put Tauri commands in `commands/` and keep them thin.
- Validate command inputs, construct the service, delegate the work, and return the result.
- Keep provider-specific request formatting and SSE parsing in the provider client file, not in `translator.rs`.
- Send provider credentials in request headers, never in the URL. Request URLs are stored in `api_logs.path`, and reqwest error messages append the URL, so a URL credential reaches `api_logs.error` and user-facing errors.
- Keep OAuth secrets in the OS credential store through `credential_store.rs`, never in `settings`. On a store failure, return the error and leave settings unchanged; do not fall back to `settings`.
- Write OAuth secrets with `write_chunked`. One Windows credential holds at most 2,560 bytes, and a JWT access token plus refresh token can exceed it. Remove a settings copy only after the write reads back.
- Delete OAuth secrets with `delete_chunked`, which confirms each entry is gone. A macOS keychain delete can report success and keep the item, so drop settings references only after the confirmation.
- Run OAuth credential reads and changes inside the `BEGIN IMMEDIATE` transaction of `openai_oauth.rs`. Read the pair and its expiry in one transaction; a writer between the two reads can delete the chunks of the manifest just read, or pair an old token with a new expiry. A refresh stores its result only if the store still holds the original access and refresh tokens. A sign-in stores its result only if its login ticket is still current. Otherwise a late refresh or sign-in restores credentials after a sign-out or reset. An identity request stores and returns its result only if the store still holds the access token of the request. Otherwise the settings show the previous account after a sign-in with another one.
- Sign-out and reset first commit an `openai_oauth_<id>_deleting` marker and remove every settings copy of the secrets, then delete the store entry. A rollback after a partial store delete would otherwise restore legacy rows, and the next read would migrate them back. Reads treat a marked provider as signed out until a retry finishes.
- Report token endpoint failures with `token_endpoint_error`: status and OAuth error code only. The body and `error_description` can echo the code, the PKCE verifier or a refresh token.
- The credential store entry wins over `settings` rows. Rows next to a store entry are left over from a failed cleanup and are older than the entry.
- `save_llm_settings` keeps the stored `apiKey` of `openai-oauth` providers. The frontend saves entries from the provider list it loaded earlier, so a stale token would otherwise return to `settings` after a migration.
- Return settings to the frontend only through `settings_view::for_frontend`; backend code reads `load_settings`. The view carries `apiKeyConfigured` instead of a key, so `save_llm_settings` fills in the stored key of every API key provider saved without `apiKey`. Without that merge, a rename erases the stored key. A new settings key that the frontend reads must be added to `FRONTEND_KEYS`, or the frontend never receives it.
- Save `llm_providers` and `llm_models` as changes (`settings_view::apply_list_changes`), never as a complete list from the frontend. A list that the frontend loaded earlier can miss an entry of another app instance, and replacing the stored list then deletes that provider and its key.
- Settle the references between providers, models and the active model in the transaction of `save_llm_settings`. The frontend sends only what the user did. A follow-up change that it derives from its own lists, such as the next active model after a deletion, overwrites the choice of another app instance or points to a deleted entry.
- Keep a stored key only while type and key destination stay the same (`same_key_destination`). The frontend controls `type` and `baseUrl`, so a key kept across a change would go to an endpoint the user never entered it for. Model list commands take only a provider id for the same reason: the backend picks the destination.
- Keep `get_settings` free of writes. The legacy model list moves at startup through `db::migrate_legacy_settings`, so an invalid `config.yaml` or a read during Reset All changes nothing.
- Keep the legacy model conversion out of `initialize_database`. Its failure must roll back and be logged, not leave `DB_POOL` unset. It skips while `config.yaml` exists (the database settings are inactive then), and it never replaces a stored value it cannot parse: that value can hold keys.
- Keep parser-specific scraping in `parsers/`.
- Keep shared data contracts in `models/`.
- Return `Result<T, String>` at IPC boundaries.
- Use Korean user-facing error messages where the existing app already surfaces those errors to users.

## State And DB Rules

- Use the existing `OnceLock` pool from `db/mod.rs` for shared DB access.
- Use the existing `AtomicBool` pause and stop flags for batch translation control.
- Add new migrations under `db/migrations/`.
- Load migrations through `include_str!()` in `db/mod.rs`.
- Guard additive SQLite schema changes with an idempotency check such as `pragma_table_info(...)`.
- Keep the current manual migration pattern instead of introducing a second migration system.
- Add every new table to `RESET_STATEMENTS` in `commands/settings.rs`. Reset All deletes the OAuth credentials first, then empties those tables in one `BEGIN IMMEDIATE` transaction. The reset tests seed every table of the migrated schema, so a missing table fails them.
- Take a `work_lease::begin_work` lease before network work that then writes app data: `TranslatorService::new`, chapter fetches, the next-chapter prefetch and watchlist add do. Each lease has a `settings` row. For file-backed databases the lease also holds a shared lock on `<database>.work-lock`. Startup and Reset All remove stale rows only under an exclusive lock, so another app instance cannot erase active leases. Reset All first ends the background translations of its own process and waits up to 2 seconds for their leases. It returns `Busy` while a lease still exists, and checks again inside its data transaction. Detached API log writes have no lease; the reset's `api_logs_reset_at_ms` fence drops logs of requests that started before it. `read_settings_rows` leaves out lease rows and the fence, so a reset database still reads the default settings. Settings IPC exposes the reset time as `reset_revision`. Pass it back as `resetRevision` on saves. The write transaction rejects a snapshot that predates a reset in another instance. A dictionary read returns the same revision, and a dictionary save checks it in the same way.

## Background Translation State

`background_translation::IN_FLIGHT` (`OnceLock<Mutex<HashSet>>`) is global mutable state beyond the DB pool and the pause and stop flags. It holds the per-chapter claims, keyed by `ChapterIdentity` (the episode ID for Kakuyomu, the chapter number for the other sites). It is a static because the interactive command and the background work have no common owner to hold it, and both must see the same set.

`background_translation::BACKGROUND_END` (`EndSignal`, a `tokio::sync::RwLock<u64>`) counts the ends of background work: each Stop of the desktop window, each Stop of a browser client that stops a job of its own (`stop_job`), and each deletion of stored translations. Background work takes no job of the `TranslationGate`, so it cannot read the stop flag of a job; it ends when the count differs from the count at its request (`StopMark`). The count sits behind a lock, and not in an atomic, because an end and a write of background work must not overlap. End background fetch and provider work through `run_unless_stopped`, so that a Stop reaches it. Store a background result only while `StopMark::hold()` returns a guard. A command that deletes stored translations calls `end_background_translations()` first and keeps the returned guard until it returns. Do not wait for the signal while a read guard of it is held.

Do not add another static for this area without the same kind of justification.

## Parser Rules

- Implement `NovelParser` with `matches_url()`, `get_chapter()`, and `get_series_info()`.
- Register new parsers in both `ParsedUrl::from_url()` and `get_parser_for_url()`.
- Add batch URL support only when chapter URLs are sequential and derivable.
- If chapter URLs are not sequential, return an explicit batch-unsupported error instead of inventing a numbering scheme.

## Events And Contracts

- Reuse existing event names and payload shapes unless the task explicitly changes the frontend contract.
- Emit `translation-chunk` only for completed paragraphs.
- A `translation-chunk` carries post-substitution text that the cache already holds or that persistence has written. The frontend retry treats an emitted chunk as a finished paragraph and drops it from the retry list, so do not emit raw provider text, whitespace-only text, or a final paragraph before its cache write or persistence succeeds.
- Keep `translation-complete`, `translation-error`, `translation-failed-paragraphs`, `translation-progress`, `batch-translation-complete`, and `chapter-completed` aligned with the current frontend listeners.

## Safety Boundaries

- Treat `src-tauri/gen/*` as generated output and leave it untouched.
- Preserve `#![cfg_attr(...)]` in `main.rs`.
- If a task appears to require new global mutable state beyond the current `OnceLock` or `AtomicBool` patterns, stop and justify it before adding a new pattern.

## Verification

- Run the backend checks that match the change:
  ```bash
  cargo test
  cargo test -- --ignored
  cargo clippy -- -D warnings
  ```
- Use the ignored test pass only when the task touches parser or network-backed behavior.
- For docs-only changes, state that backend runtime checks were skipped because no behavior changed.
