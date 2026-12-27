# TransNovel - Technical Reference

**Generated:** 2026-02-20 | **Commit:** 7ead666 (main) | **253 commits**

## 1. Architecture Overview

Tauri 2.0 desktop app: React 19 frontend (thin UI) + Rust backend (heavy logic) + SQLite persistence.

```
User → React UI → Tauri IPC (invoke/emit) → Rust Commands → Services → External APIs
                                                            → Parsers  → Novel Sites
                                                            → DB       → SQLite
```

**Data flow for a single chapter translation:**
1. Frontend `invoke('parse_chapter', { url })` → Parser scrapes HTML → Chapter content and a SHA-256 revision of title, subtitle, and raw body are upserted in SQLite
2. Frontend `invoke('translate_paragraphs_streaming', { request })` with the source revision → TranslatorService
3. TranslatorService: Substitution(Pre) → Cache Check → 작품별 고유명사 사전 주입 → LLM API Call → Substitution(Post) → Cache Save
4. Successful body translations and the completion marker are transactionally persisted against the same source revision
5. The frontend uses `translation-chunk` events to update paragraphs incrementally.
6. The command returns `{ translated, success }` to its caller. Stopped translations return `success: false` even on a full cache hit. Every nonblank original needs a nonblank translation, including text erased by a substitution. Blank spacers do not count as failures.
7. Automatic dictionary review uses only a successful result for the chapter that started the request. Candidates wait for an open manual editor to close. Both editors retain the original site and novel ID. A work change discards the session and its pending responses.

## 2. Tech Stack

### Frontend
| Tech | Version | Purpose |
|------|---------|---------|
| React | 19.2.0 | UI framework |
| TypeScript | 5.9.3 | Type safety (`strict`, `verbatimModuleSyntax`) |
| Vite | 7.2.4 | Build tool |
| Tailwind CSS | 3.4.19 | Styling (dark mode default) |
| Zustand | 5.0.5 | State management |
| Headless UI | 2.2.9 | Accessible modal, select components |
| Vitest | 4.0.17 | Test framework (jsdom) |

### Backend (Rust)
| Crate | Version | Purpose |
|-------|---------|---------|
| tauri | 2.9.5 | App framework |
| sqlx | 0.9 | SQLite async ORM |
| tokio | 1.x | Async runtime |
| reqwest | 0.13 | HTTP client (JSON + SSE streaming, native-tls) |
| scraper | 0.29 | HTML DOM parsing |
| serde/serde_json | 1.0 | Serialization |
| sha2 + hex | 0.11/0.4 | Cache hashing |
| regex | 1.11 | Text substitution, HTML parsing |
| async-trait | 0.1 | Parser trait |
| chrono | 0.4 | Timestamps |
| uuid | 1.0 | Log entry IDs |

### Tauri Plugins
| Plugin | Purpose |
|--------|---------|
| tauri-plugin-http | Initialized in `lib.rs`; no frontend or Rust consumer, and the main window has no `http:*` permission |
| tauri-plugin-dialog | `ask`/`message` dialogs from the frontend; the chapter save dialog runs from Rust (`save_chapter_with_dialog`) |
| tauri-plugin-log | Backend for the Rust `log` macros; the frontend does not log through it |
| tauri-plugin-updater | Desktop only; used from Rust through the `check_for_update` and `install_update` commands |

## 3. Frontend Architecture

### 3.1 Component Tree
```
App.tsx                              # Tab-based routing via uiStore.currentTab
├── Header.tsx                       # Tab navigation (translation | series | settings)
├── [tabpanel: translation]
│   └── TranslationView.tsx          # Main translation UI
│       ├── UrlInput.tsx             # URL entry with history dropdown
│       ├── ParagraphList.tsx        # Parallel text display (original ↔ translated)
│       └── SaveModal.tsx            # Export dialog (TXT/HTML, with/without original)
├── [tabpanel: series]
│   └── SeriesManager.tsx            # Batch translation entry
│       ├── ChapterList.tsx          # Chapter list with completion status
│       └── BatchTranslationModal.tsx # Real-time batch progress
├── [tabpanel: settings]
│   └── SettingsPanel.tsx            # Tabbed settings container
│       ├── LLMSettings.tsx          # Provider + Model management
│       │   └── llm/
│       │       ├── ProviderList.tsx  # Provider CRUD
│       │       ├── ProviderModal.tsx # Add/edit provider
│       │       ├── ModelList.tsx     # Model CRUD
│       │       ├── ModelModal.tsx    # Add/edit model (with API fetch)
│       │       └── types.ts         # LLM-specific types
│       ├── TranslationSettings.tsx  # System prompt, notes, substitution
│       ├── ViewSettings.tsx         # Font size, weight, spacing
│       ├── ApiLogsSettings.tsx      # API request/response history
│       │   └── ApiLogDetailModal.tsx # Log detail viewer
│       ├── AdvancedSettings.tsx     # Cache management, reset
│       └── AboutSettings.tsx        # Version info
├── StatusBar.tsx                    # Bottom status bar
├── Toast.tsx                        # Notification popups
└── common/                          # Shared atomic components
    ├── Button.tsx
    ├── Input.tsx
    ├── Modal.tsx                    # Headless UI Dialog wrapper
    ├── Toggle.tsx                   # Switch component
    ├── NumberStepper.tsx            # Numeric +/- control
    ├── SearchableSelect.tsx         # Headless UI Combobox wrapper
    └── DebugPanel.tsx               # Translation debug log viewer
```

### 3.2 Navigation
- **No router** (react-router not used)
- Tab-based: `uiStore.currentTab` controls visibility via CSS (`opacity-0 invisible` / `opacity-100 visible`)
- Lazy rendering: `SeriesManager` and `SettingsPanel` only mount when their tab is active

### 3.3 Zustand Stores
| Store | File | State | Purpose |
|-------|------|-------|---------|
| `useTranslationStore` | `translationStore.ts` | `chapter`, `paragraphById`, `translatedCount`, `isTranslating`, `failedParagraphIndices` | Current chapter state, paragraph-level translation tracking |
| `useSeriesStore` | `seriesStore.ts` | `novelMetadata`, `chapterList`, `batchProgress` | Series/batch translation state |
| `useUIStore` | `uiStore.ts` | `currentTab`, `theme`, `toast`, `viewConfigVersion` | App-wide UI state |
| `useApiLogStore` | `apiLogStore.ts` | `logs`, `totalCount`, `currentPage`, `filter` | API log pagination + filtering |
| `useDebugStore` | `debugStore.ts` | `debugMode`, `debugLogs` | In-memory debug log stream (buffered, max 500 entries) |

### 3.4 Custom Hooks
| Hook | File | Purpose |
|------|------|---------|
| `useTranslation` | `useTranslation.ts` | **Primary logic hub.** Wraps all Tauri invocations (parse, translate, batch, retry, export, 작품별 고유명사 사전). Sets up event listeners for streaming. |
| `useTauriEvents` | `useTauriEvents.ts` | Global background event listeners (batch progress, chapter-completed) |
| `useKeyboardShortcuts` | `useKeyboardShortcuts.ts` | App-wide keyboard shortcuts |
| `useViewSettings` | `useViewSettings.ts` | Loads font/spacing settings from backend, computes CSS values |

### 3.5 Frontend → Backend Communication
| Pattern | API | Usage |
|---------|-----|-------|
| Command-Response | `invoke(cmd, args)` | Parsing, settings CRUD, export |
| Event Streaming | `listen(event, handler)` | `translation-chunk`, `translation-complete`, `translation-error`, `translation-failed-paragraphs`, `debug-cache`, `debug-api`, `translation-progress`, `batch-translation-complete`, `chapter-completed` |

### 3.6 Types (`src/types/index.ts`)
| Type | Fields | Usage |
|------|--------|-------|
| `TabType` | `'translation' \| 'series' \| 'settings'` | Navigation |
| `NovelMetadata` | `site, novel_id, title, author, total_chapters` | Series info |
| `Chapter` | `number, title, url, status?` | Chapter list |
| `Paragraph` | `id, original, translated?` | Translation unit |
| `ChapterContent` | `site, novel_id, chapter_number, episode_id?, content_hash, title, subtitle, paragraphs, prev_url, next_url, novel_title` | Parsed chapter |
| `TranslationChunk` | `paragraph_id, text, is_complete` | Streaming event payload |
| `ApiKey` | `id, key_type, api_key, is_active` | API key management |
| `TranslationProgress` | `current_chapter, total_chapters, chapter_title, status, error_message?` | Batch progress |
| `ExportOptions` | `format, include_original, include_notes, output_dir?` | Export config |
| `ExportRequest` | `novel_id, novel_title, chapters, options` | Export payload |
| `ApiLogSummary/Entry` | `id, timestamp, method, path, status, durationMs, model?, provider, protocol, inputTokens?, outputTokens?, error?` | API debugging |

## 4. Backend Architecture

### 4.1 Module Structure
```
src-tauri/src/
├── lib.rs              # App setup: plugins, command registration, DB init
├── main.rs             # Binary entry (DO NOT modify cfg_attr)
├── commands/           # Tauri IPC handlers (thin wrappers → services)
│   ├── mod.rs
│   ├── translation.rs  # translate_chapter, translate_text, translate_paragraphs, translate_paragraphs_streaming
│   ├── parser.rs       # parse_url, parse_chapter, get_chapter_content, get_chapter_list, get_series_info
│   ├── series.rs       # start_batch_translation, pause/resume/stop, get_completed_chapters
│   ├── export.rs       # export_novel, save_chapter, save_chapter_with_dialog
│   ├── settings.rs     # get/set_setting, API key CRUD, fetch_*_models, cache stats, reset
│   └── api_logs.rs     # get_api_logs, get_api_log_detail, get_api_logs_count, clear_api_logs
├── services/           # Business logic
│   ├── mod.rs
│   ├── translator.rs   # TranslatorService: provider switching, pipeline orchestration
│   ├── chapter_persistence.rs # Transactional chapter/translation upserts and reads
│   ├── gemini.rs       # GeminiClient: Google Generative AI API (REST + SSE streaming)
│   ├── openai_compatible.rs   # OpenAICompatibleClient: OpenAI-compatible API (REST + SSE streaming)
│   ├── openai_oauth.rs # OpenAI OAuth sign-in, refresh, sign-out; secrets in the OS credential store
│   ├── credential_store.rs # CredentialStore trait, KeyringStore (OS store), test FakeStore
│   ├── cache.rs        # SHA256 cache: get_cached_translations, cache_translations (batched tx)
│   ├── paragraph.rs    # Semantic ID encoding (title/subtitle/p-N), HTML response parsing
│   ├── substitution.rs # Regex-based pre/post text substitution
│   └── api_logger.rs   # API request/response logging to SQLite
├── parsers/            # Site scrapers (async_trait NovelParser)
│   ├── mod.rs          # ParsedUrl::from_url(), get_parser_for_url(), fetch_html()
│   ├── syosetu.rs      # ncode.syosetu.com
│   ├── hameln.rs       # syosetu.org
│   ├── kakuyomu.rs     # kakuyomu.jp (JS-rendered, uses embedded JSON)
│   └── nocturne.rs     # novel18.syosetu.com (18+ cookie handling)
├── models/             # Shared data structs
│   ├── mod.rs
│   ├── novel.rs        # Novel, Chapter, ChapterContent, ChapterInfo, SeriesInfo, TranslationProgress
│   ├── translation.rs  # TranslationRequest, TranslationResult, StreamingTranslationResult, Paragraph, TranslationCache
│   └── api_log.rs      # ApiLogEntry, ApiLogSummary
└── db/                 # SQLite persistence
    ├── mod.rs           # init_db(), get_pool() (OnceLock<Pool<Sqlite>>), run_migrations()
    ├── schema.rs        # SCHEMA_VERSION constant
    └── migrations/
        ├── 001_initial.sql                    # Core application tables
        ├── 002_api_logs.sql                   # api_logs table
        ├── 003_api_logs_provider.sql          # api_logs provider column
        ├── 004_novel_character_dictionary.sql # Per-novel character dictionary
        ├── 005_watchlist.sql                  # Watchlist tables
        ├── 006_watchlist_site_scope.sql       # Site-scoped watchlist identities
        ├── 007_cache_identity.sql             # Site/context-scoped cache identities
        ├── 008_completed_chapter_site.sql     # Site-scoped completion identities
        ├── 009_chapter_content_hash.sql       # Source revision guard for translations
        ├── 010_canonical_translation_cache.sql # One-time cache reset; hit_count defaults to 0
        ├── 011_watchlist_order.sql            # Persisted watchlist order (sort_order)
        ├── 012_watchlist_episode_dates.sql    # Source posting/revision datetime per episode
        ├── 013_kakuyomu_episode_identity.sql  # Stable episode IDs and catalog positions
        ├── 014_kakuyomu_request_revisions.sql # Catalog order and per-episode fetch reservations
        └── 015_kakuyomu_catalog_sync.sql      # Catalog fingerprint, watchlist check and body revisions
```

### 4.2 Registered Tauri Commands
```
commands::translation::  translate_chapter, translate_text, translate_paragraphs, translate_paragraphs_streaming
commands::character_dictionary:: get_novel_character_dictionary, save_novel_character_dictionary, extract_character_dictionary_candidates
commands::parser::       parse_url, parse_chapter, get_chapter_content, get_chapter_list, get_series_info
commands::chapter_persistence:: get_persisted_chapter
commands::series::       start_batch_translation, pause_translation, resume_translation, stop_translation,
                         get_translation_progress, get_completed_chapters
commands::export::       export_novel, save_chapter, save_chapter_with_dialog
commands::settings::     get_settings, set_setting, get_api_keys, add_api_key, remove_api_key,
                         open_url,
                         fetch_gemini_models, fetch_openrouter_models, fetch_openai_compatible_models,
                         get_cache_stats, get_cache_stats_detailed, clear_cache, clear_cache_by_novel, reset_all,
                         prepare_openai_oauth_login, start_openai_oauth, check_openai_oauth_status, sign_out_openai_oauth,
                         start_openai_oauth_draft, finish_openai_oauth_draft,
                         refresh_openai_token, fetch_openai_oauth_models
commands::updater::      check_for_update, install_update
commands::api_logs::     get_api_logs, get_api_log_detail, get_api_logs_count, clear_api_logs
commands::watchlist::    add_watchlist_item, remove_watchlist_item, move_watchlist_item,
                         list_watchlist_items, refresh_watchlist, get_watchlist_episodes, mark_episode_viewed
```

### 4.3 Parser Trait
```rust
#[async_trait]
pub trait NovelParser: Send + Sync {
    fn matches_url(&self, url: &str) -> bool;
    async fn get_chapter(&self, url: &str) -> Result<ChapterContent, String>;
    async fn get_series_info(&self, url: &str) -> Result<SeriesInfo, String>;
}
```

**Supported sites:**
| Site | Parser | Domain | Notes |
|------|--------|--------|-------|
| Syosetu | `syosetu.rs` | `ncode.syosetu.com` | Most common, used as reference pattern |
| Hameln | `hameln.rs` | `syosetu.org` | Similar to Syosetu |
| Kakuyomu | `kakuyomu.rs` | `kakuyomu.jp` | JS-rendered; parses embedded `__NEXT_DATA__` JSON |
| Nocturne | `nocturne.rs` | `novel18.syosetu.com` | 18+ site; sends `over18=yes` cookie |

**URL routing:** `ParsedUrl::from_url()` tries each parser's static URL matcher in order.

For Kakuyomu, `parse_chapter` returns a decimal string in `episode_id`, including when the input is a work URL. The client sends it as `episodeId` to `mark_episode_viewed` and to the streaming translation request for both initial translations and retries. Chapter numbers in the UI reflect the current table of contents.

### 4.4 TranslatorService Pipeline
```
TranslatorService::new()
  → load_settings() → read providers/models from settings table
  → create ApiClient enum (Gemini | OpenAICompatible)
  → create SubstitutionService from config

translate_paragraphs_streaming()
  1. substitution.apply_to_paragraphs(input)             # Pre-process
  2. get_cached_translations(novel_id, preprocessed)      # Cache lookup
  3. emit("debug-cache") for each paragraph               # Debug events
  4. emit("translation-chunk") for cache hits              # Send cached results immediately
  5. For uncached: chunk by 50KB threshold
     a. Request an SSE stream or a non-streaming response from the provider.
     b. paragraph.rs extracts complete <p id="..."> paragraphs from either response.
     c. During streaming, post-process and cache each completed paragraph before
        emitting "translation-chunk". Skip empty text and failed cache writes.
     d. postprocess_translations()                         # Leave missing paragraphs empty
     e. cache_translations(novel_id, pairs)                # Save to cache
     f. Emit each completed paragraph once the cache holds its exact processed text.
        Skip any paragraph already streamed with the same text. Paragraphs sharing a
        source use one cache row. Hold the remaining chunks until persistence succeeds.
        Whitespace-only text counts as a failed paragraph and is never emitted.
  6. Unless stopped, report missing indices with "translation-failed-paragraphs".
     Check each nonblank original even if substitution left no text to send.
  7. persist_translations() validates the parsed chapter source revision and canonical
     paragraph identity, then transactionally writes successful body paragraphs and
     updates the completion marker in SQLite. A stop or stream error preserves delivered
     rows for the next retry. Titles and subtitles require a successful cache write.
  8. Emit "translation-complete" with the outcome after persistence succeeds.
  9. Return the translated slots and success flag to the caller.
```

### 4.5 API Providers
| Provider | API Format | Auth | Streaming | Base URL |
|----------|-----------|------|-----------|----------|
| Gemini | Google Generative AI | `x-goog-api-key` header | SSE (`?alt=sse`) | `generativelanguage.googleapis.com/v1beta` |
| OpenRouter | OpenAI Chat Completions | `Bearer` token | SSE (`stream: true`) | `openrouter.ai/api/v1` |
| Custom | OpenAI Chat Completions | `Bearer` token | SSE | User-configured base URL |

**Provider switching:** Uses `ApiClient` enum. `provider_type` field from settings determines which variant.

**Also supports `anthropic`, `openai`, `custom` provider types** — these all route through `OpenAICompatibleClient::new_with_base_url()`.

### 4.6 Paragraph ID Encoding
The system uses semantic IDs to track paragraph identity through the translation pipeline:

```
Index 0           → "title"
Index 1 (if sub)  → "subtitle"
Index 2+ (if sub) → "p-1", "p-2", ...
Index 1+ (no sub) → "p-1", "p-2", ...
```

LLM input format: `<p id="title">日本語タイトル</p>`
LLM output format: `<p id="title">일본어 타이틀</p>`

Streaming and final parsing accept a paragraph when they see `</p>`, `</main>` or the next paragraph tag. Single and double quotes delimit IDs. A paragraph without a recognized ID supplies no translation. Parsing ends at the first `</main>`. A literal less-than sign can appear in the body. If the response ends with an open paragraph, that paragraph stays eligible for retry. Only complete paragraphs enter the cache and saved translations.

### 4.7 Caching
- **Hash:** `SHA256` over length-prefixed `site`, `novel_id`, `context_fingerprint`, and `normalized_source` (CRLF/CR → LF, trimmed) — scoped per site, novel, and translation context
- **Storage:** `translation_cache` table with `hit_count` (cache reads only; writes do not increment it) and `last_used_at`
- **Batch:** Uses SQLite transactions for bulk inserts
- **Cache invalidation:** Manual (`clear_cache`, `clear_cache_by_novel`), plus one-time automatic resets on schema upgrades (`007_cache_identity.sql`, `010_canonical_translation_cache.sql`)

### 4.8 Substitution Service
Regex-based text replacement applied before and after translation.

```
# Config format (from settings "substitutions" key):
pattern/replacement     # One rule per line
# Comments start with #

# Examples:
상하이/상해              # Simple text replacement
(철수)([은는이가을를])/영희$2  # Regex with capture groups
```

### 4.9 Batch Translation
- **Control:** `AtomicBool` statics (`IS_PAUSED`, `SHOULD_STOP`) for thread-safe pause/stop
- **Skip completed:** Reads `completed_chapters`; a marker is created only by the same transaction that persists a complete chapter translation
- **Events:** `translation-progress`, `chapter-completed`, `batch-translation-complete`, `translation-error`
- **Terminal outcome:** `batch-translation-complete` reports success, failure count, and stopped state instead of treating every exit as successful
- **Limitation:** Kakuyomu batch is rejected because episode IDs do not provide a reliable sequential URL mapping

### 4.10 Export
| Format | Implementation | Output |
|--------|---------------|--------|
| TxtSingle | `export_txt_single()` | Single `.txt` file with all chapters |
| TxtChapters | `export_txt_chapters()` | Directory with `{NNNN}_{title}.txt` per chapter |
| Html (save) | `save_chapter_with_dialog()` | Single HTML with ruby text support |
| Epub | `services::exporter::export_epub()` | One EPUB 3 archive containing metadata, navigation, and ordered XHTML chapters |

**Ruby text conversion:** `漢字(읽는법)` → `<ruby>漢字<rt>읽는법</rt></ruby>` (HTML and EPUB export)

## 5. Database Schema

### Tables (12 total)
```sql
novels (id, site, novel_id, title, author, total_chapters, created_at, updated_at, catalog_request, catalog_revision, catalog_fingerprint)
  UNIQUE(site, novel_id)

chapters (id, novel_id FK→novels, chapter_number, chapter_url, title, subtitle, original_content, content_hash, status, created_at, episode_id, display_number, body_request, body_revision)
  UNIQUE(novel_id, chapter_number)

translations (id, chapter_id FK→chapters, paragraph_index, original_text, translated_text, model_used, created_at)
  UNIQUE(chapter_id, paragraph_index)

translation_cache (id, text_hash UNIQUE, site, novel_id, context_fingerprint, normalized_source, original_text, translated_text, hit_count, created_at, last_used_at)

api_keys (id, key_type, api_key, is_active, daily_usage, last_used_at, last_error, created_at)

settings (key PK, value, updated_at)

completed_chapters (site, novel_id, chapter_number, paragraph_count, completed_at)
  PRIMARY KEY (site, novel_id, chapter_number)

api_logs (id PK, timestamp, method, path, status, duration_ms, model, provider, protocol, input_tokens, output_tokens, request_body, response_body, error)

novel_character_dictionary (site, novel_id, entries_json, updated_at)
  PRIMARY KEY (site, novel_id)

watchlist_items (id, site, work_url, novel_id, title, author, last_known_chapter, last_checked_at, last_check_status, last_check_error, created_at, updated_at, sort_order, last_check_revision)
  UNIQUE(site, novel_id)

watchlist_episodes (id, site, novel_id, chapter_number, chapter_url, title, is_new, created_at, updated_at, published_at, revised_at, episode_id, display_number)
  UNIQUE(site, novel_id, chapter_number)

viewed_episodes (id, site, novel_id, chapter_number, viewed_at, episode_id)
  UNIQUE(site, novel_id, chapter_number)
```

### Kakuyomu episode identity

Kakuyomu stores an episode ID as text. Each chapter and watchlist row retains its original storage number. The two tables allocate numbers independently. Catalog refresh updates `display_number` and hides entries that leave the catalog.

Each work numbers catalog requests before the network call. A chapter load, list read or watchlist refresh updates the chapter positions and any existing watchlist in one transaction. A late response can still load a chapter or register the work if its full catalog fingerprint matches the current one. The watchlist records the latest completed check separately so an older success cannot clear a newer error.

A first chapter request reserves its episode ID with status `awaiting_body` before fetching the body. The row stays unreadable until the body arrives. A body response must still own the request for its episode. Reordering keeps that request valid, while a newer fetch of the same episode or its removal cancels the reservation. The chapter retains the last reservation number after saving the body so a late catalog cannot start an older fetch.

During upgrade the saved watchlist provides the initial display order. A uniquely identifiable direct view stays hidden from the watchlist until a refresh confirms its position. Legacy records with missing, conflicting or duplicate identities stay in the database without assigning their state to another episode. Sequential sites continue to use chapter numbers.

### Settings Keys (key-value store)
| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `llm_providers` | JSON array | `[]` | `[{id, type, name, apiKey, baseUrl}]` |
| `llm_models` | JSON array | `[]` | `[{id, providerId, modelId}]` |
| `active_model_id` | string | none | Currently selected model |
| `system_prompt` | string | Built-in Korean translation prompt | LLM system instruction |
| `translation_note` | string | `""` | Additional per-novel instructions |
| `substitutions` | string | `""` | Pre/post processing rules |
| `auto_proper_noun_dictionary_enabled` | `"true"/"false"` | `"true"` | 각 화 번역 후 루비가 명시된 신규 고유명사 후보 자동 추출 및 검토 모달 표시 |
| `use_streaming` | `"true"/"false"` | `"true"` | Enable SSE streaming |
| `model` | string | `gemini-2.0-flash` | Legacy default model |
| `temperature` | string | `1.0` | Legacy default temperature |
| `top_p` | string | `0.95` | Legacy default top_p |

`get_settings` returns the frontend view, not the stored rows: only the keys the frontend reads
(`services/settings_view.rs`), providers as `{id, type, name, baseUrl, apiKeyConfigured}` and models as
`{id, name, providerId, modelId}`. The view omits `baseUrl` when the address contains user information,
a query, a fragment, or the stored key. Re-saving the same provider and type without that field
preserves the address. Replacing a key embedded in the address requires a new address without the
previous key. Stored keys stay in the backend. The read writes nothing.
Backend code reads the full settings through `load_settings`.

After Reset All, the view includes a `reset_revision` string. Each `set_setting` call sends that
snapshot's `resetRevision`. The write transaction rejects older snapshots so a delayed save in
another app instance cannot restore deleted settings.

A `set_setting("llm_providers")` entry handles `apiKey` as follows:
- A non-blank value is a new key. A blank value rejects the save.
- `""` removes the key.
- Without `apiKey`, the entry keeps the stored key of the same id while type and key destination stay the
  same (Gemini and OpenRouter: fixed endpoints; other types: base URL). Otherwise it has no key.

The model list commands take only `providerId`. The backend picks the stored key and its destination: fixed
endpoints for Gemini and OpenRouter, the stored base URL or `https://api.openai.com` for `openai`, and the
stored base URL for `custom` (refused without one). Their errors carry the HTTP status or the request
failure without the URL. The model list commands reject model identifiers or labels that echo
the credential. A pending replacement key defers model discovery until the save succeeds.

Models of the format before providers existed (`providerType` and `apiKey` in each model) move into
providers at app startup, after the database is available (`db::migrate_legacy_settings`), one entry at a
time; current entries stay unchanged. The conversion does nothing while `config.yaml` exists. A stored
`llm_providers` value that is not a JSON array stops it; a failure rolls back and is logged, and the
database stays available. Until the conversion runs, a `llm_providers` save over an unreadable stored value
is refused, and a `llm_models` save keeps the stored legacy entries it sends back without `providerId`.

The LLM settings screen runs its autosaves one at a time, and a save requested meanwhile replaces the waiting
one. The screen holds a typed key only until a save stores it (`llm/pendingKeys.ts`); the provider list and
queued saves carry a revision number instead of the key. A failed provider save shows a localized message.

Changing the type of a new provider clears the key and starts a new draft with a fresh ID.
`prepare_openai_oauth_login` returns a webview resource ID before the browser opens. The screen passes it
to `start_openai_oauth_draft` for a new provider or `start_openai_oauth` for reauthentication. Both return
only the sign-in status and email. Cancelling through `finish_openai_oauth_draft` releases the callback
listener before the next sign-in or discards a completed draft. Closing the webview also cancels the login.

The draft holds tokens in Rust until `finish_openai_oauth_draft` saves the matching provider. Before writing
to the OS credential store, the backend records a nonsecret deletion marker so Reset All can find any
credentials left by an interrupted save. A successful save publishes the provider and its metadata and
clears the marker in one transaction. A failed save keeps the marker until credential deletion succeeds.
The next sign-in for that unsaved provider uses a fresh ID so it cannot pick up those credentials.

### Migration Strategy
- **No sqlx::migrate!** — Uses `include_str!()` + manual `sqlx::query().execute()` per migration
- **Schema evolution:** `run_migrations()` checks columns via `pragma_table_info()` before ALTER TABLE
- **Connection:** `OnceLock<Pool<Sqlite>>` singleton, 5 max connections

## 6. Tauri Events (Backend → Frontend)

| Event | Payload | Source | Description |
|-------|---------|--------|-------------|
| `translation-chunk` | `{paragraph_id, text, is_complete}` | `translator.rs`, streaming clients | Real-time paragraph translation |
| `translation-complete` | `{success, total, failed_count, input_tokens, output_tokens, stopped?}` | `translator.rs` | Translation finished |
| `translation-failed-paragraphs` | `{failed_indices, total}` | `translator.rs` | List of failed paragraph indices |
| `translation-error` | `{error_type, title, message, request_preview?, response_preview?}` | `translator.rs` | Error with context |
| `translation-progress` | `TranslationProgress` | `series.rs` | Batch: current chapter progress |
| `chapter-completed` | `{chapter, novel_id}` | `series.rs` | Batch: one chapter done |
| `batch-translation-complete` | `{novel_id, success, failed_count, stopped}` | `series.rs` | Batch terminal outcome |
| `debug-cache` | `{paragraph_id, cache_hit, original_preview}` | `translator.rs` | Cache hit/miss debug |
| `debug-api` | `{type, provider, model?, status?, body}` | streaming clients | API request/response debug |

## 7. Configuration

### Tauri App Config (`tauri.conf.json`)
- **Identifier:** `com.azyu.noveltr`
- **Window:** 1200x800 (min 800x600), centered, resizable
- **CSP:** `self`, `generativelanguage.googleapis.com`, `localhost:8080`
- **Targets:** All platforms (macOS, Windows, Linux)
- **iOS:** Initialized (`tauri ios init` done)

### Main Window Capability (`src-tauri/capabilities/default.json`)
The `default` capability applies to the `main` window on every platform. It grants only the plugin commands that the frontend sends. `src-tauri/src/capability_tests.rs` checks the grants through Tauri's runtime ACL with the compiled context.

| Permission | Command | Consumer |
|------------|---------|----------|
| `core:app:allow-version` | `plugin:app\|version` | `getVersion()` in `AboutSettings.tsx` |
| `core:event:allow-listen` | `plugin:event\|listen` | `listen()` in `useTauriEvents.ts` and `useTranslation.ts` |
| `core:event:allow-unlisten` | `plugin:event\|unlisten` | Cleanup functions that `listen()` returns |
| `dialog:allow-message` | `plugin:dialog\|message` | `ask()` and `message()` from `@tauri-apps/plugin-dialog` (settings, series, translation screens). Outside Android, the dialog plugin also sends `message` for `window.alert` and `window.confirm`. |
| `core:webview:allow-internal-toggle-devtools` | `plugin:webview\|internal_toggle_devtools` | Devtools hotkey (Cmd+Option+I, Ctrl+Shift+I) that Tauri injects into debug builds. Release builds do not inject it. |

Access without a capability entry:
- App commands (`invoke('get_settings')` and the other commands in section 4.2) do not pass the ACL. The app defines no app ACL manifest in `build.rs`, so Tauri accepts every registered command from a local origin. `src/ipcCommands.test.ts` fails when the frontend invokes a command that `generate_handler!` does not register. 12 registered commands have no frontend caller: `add_api_key`, `get_api_keys`, `get_cache_stats`, `get_chapter_content`, `get_persisted_chapter`, `get_series_info`, `get_translation_progress`, `parse_url`, `refresh_openai_token`, `remove_api_key`, `save_chapter`, `translate_chapter`.
- `Channel` messages (update download progress from `install_update`) need no permission. Tauri delivers a JSON message under 8192 bytes (raw bytes: under 1024) with `webview.eval`, without IPC. A larger message falls back to `plugin:__TAURI_CHANNEL__|fetch`, and Tauri exempts that command from the ACL. The update progress events are small JSON objects, so they take the eval path.
- No flow opens a file that the user picks. The frontend has no `<input type="file">` and no dialog `open` call. Outside its SQLite database, the backend reads a file only at the fixed settings path `config.yaml` (`llm_config.rs`). The chapter save dialog (`save_chapter_with_dialog`) picks a file to write, and it runs in Rust.
- Rust code uses plugins without IPC: the save dialog, the updater, and logging. These calls do not need a permission.

Grants with no consumer that the capability does not include: `core:default` (window, webview, path, menu, tray, image, resources, and the other app and event commands), `core:window:allow-start-dragging`, `allow-close`, `allow-minimize`, `allow-maximize`, `allow-unmaximize` (the window uses native decorations and the page has no `data-tauri-drag-region`), `core:event:allow-emit` (the frontend does not emit), `dialog:default` (`open` and `save` have no frontend caller), `http:default`, and `log:default`. On macOS Tauri replaces `window.print` with `plugin:webview|print`. The app does not print, and no capability granted print before.

When the frontend starts to call a plugin or core API, add the narrowest `allow-*` permission and add the command to `capability_tests.rs`. Without the permission, the call fails at runtime with "not allowed".

### TypeScript Config
- **Strict mode:** Enabled (`strict`, `noUnusedLocals`, `noUnusedParameters`)
- **Module:** `verbatimModuleSyntax: true` — must use `import type` for type-only imports
- **Target:** ES2022
- **No path aliases configured**

### ESLint
- Flat config format (`eslint.config.js`)
- `typescript-eslint` + `eslint-plugin-react-hooks` + `eslint-plugin-react-refresh`

## 8. Implementation Status

### Done
- 4 site parsers (Syosetu, Hameln, Kakuyomu, Nocturne)
- 3 API providers (Gemini, OpenRouter via shared OpenAICompatible transport) + custom/anthropic/openai routing
- SSE streaming translation with real-time UI updates
- Per-novel SHA256 translation cache
- Batch translation with pause/stop/resume controls
- TXT export (single file + per-chapter)
- HTML export with ruby text support via save dialog
- EPUB 3 export with metadata, navigation, and ordered XHTML chapters
- Dark/Light theme
- API request/response logging with detail viewer
- Debug panel with buffered log stream
- Provider/Model CRUD with dynamic model fetching
- Regex-based text substitution (pre/post processing)
- URL history with metadata
- Chapter completion tracking
- View settings (font size, weight, spacing)
- Failed paragraph retry mechanism
- iOS project initialized

### Not Implemented
- Auto-retry on API failure (manual retry only, MAX_RETRIES=1)
- API key rotation (single key per provider)
- Persisted chapter history/hydration UI (backend read command only)

## 9. Key Patterns & Conventions

### Error Handling
- **Rust commands:** Return `Result<T, String>` — Tauri serializes errors as strings to frontend
- **No custom error types in commands** — errors are mapped to `String` at the command boundary
- **Frontend:** Try/catch with `showError()` toast notifications

### State Flow
- **Settings:** Stored in SQLite `settings` table as key-value pairs. Loaded fresh on each `TranslatorService::new()`
- **Translation state:** Active UI state remains in Zustand. Parser output and successful body translations are also stored in SQLite through `chapters` and `translations`; the file-backed translation cache remains separate.
- **Completion tracking:** `completed_chapters` survives restarts. Re-parsing changed source content invalidates that chapter's saved translations and completion marker.

### Code Style
- **Korean** error messages and UI text throughout
- **Feature-based** component organization (`translation/`, `series/`, `settings/`)
- **Commands are thin wrappers** — business logic lives in services
- **No global app state** in Rust — DB pool via `OnceLock`, control flags via `AtomicBool`
