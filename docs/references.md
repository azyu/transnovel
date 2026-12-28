# TransNovel - Technical Reference

**Generated:** 2026-02-20 | **Commit:** 7ead666 (main) | **253 commits**

## 1. Architecture Overview

Tauri 2.0 desktop app: React 19 frontend (thin UI) + Rust backend (heavy logic) + SQLite persistence.

```
Desktop → React UI → Tauri IPC ───┐
Browser → React UI → HTTP/NDJSON ─┴→ Rust Commands → Services → External APIs
                                                  → Parsers  → Novel Sites
                                                  → DB       → SQLite
```

**Data flow for a single chapter translation:**
1. Frontend `invoke('parse_chapter', { url })` → Parser scrapes HTML → Chapter content and a SHA-256 revision of title, subtitle, and raw body are upserted in SQLite
2. Frontend `invoke('translate_paragraphs_streaming', { request })` with the source revision → TranslatorService
3. TranslatorService: Substitution(Pre) → Cache Check → 작품별 고유명사 사전 주입 → LLM API Call → Substitution(Post) → Cache Save
4. Successful body translations and the completion marker are transactionally persisted against the same source revision
5. `TranslationEvents` sends each chunk to the desktop through Tauri events or to the requesting browser through its HTTP response.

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
| axum | 0.8 | Optional HTTP listener in the desktop process |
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
| tauri-plugin-http | CSP-aware HTTP requests |
| tauri-plugin-dialog | Native file save dialogs |
| tauri-plugin-log | Structured logging |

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

#### Browser access

`src/platform/client.ts` selects Tauri IPC or the same-origin HTTP client. The desktop starts the listener after database initialization when launched with `--listen [PORT] [--bind IP]`. The default address is `127.0.0.1:8787`. The Advanced settings panel can start and stop the listener at runtime. The app window stays open. Run `pnpm build` to populate `dist/` before using the listener in development.

- `GET /` and build assets come from Tauri's asset resolver. Each server start generates a new access code. The browser keeps it in page memory and sends it as a bearer token on every `POST /api`. HTTP requires a trusted network or VPN.
- The command enum in `services/web/api.rs` limits access to reading, translation, watchlists, dictionaries, chapter downloads and a filtered settings response. Credentials, API logs, host file paths, server controls and administrative commands stay on the desktop.
- Each streaming response carries newline-delimited JSON event frames followed by a result or error frame. Losing the stream or stopping the server cancels that browser's translation. Provider diagnostics stay on the host.
- Language, theme, reading preferences and recent URLs use browser `localStorage` with an in-memory fallback. The host's SQLite database holds shared novel data. A browser downloads TXT or HTML through a Blob.

### 3.6 Types (`src/types/index.ts`)
| Type | Fields | Usage |
|------|--------|-------|
| `TabType` | `'translation' \| 'series' \| 'settings'` | Navigation |
| `NovelMetadata` | `site, novel_id, title, author, total_chapters` | Series info |
| `Chapter` | `number, title, url, status?` | Chapter list |
| `Paragraph` | `id, original, translated?` | Translation unit |
| `ChapterContent` | `site, novel_id, chapter_number, content_hash, title, subtitle, paragraphs, prev_url, next_url, novel_title` | Parsed chapter |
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
│   ├── web.rs          # Desktop listener controls
│   ├── export.rs       # export_novel, save_chapter, save_chapter_with_dialog
│   ├── settings.rs     # get/set_setting, API key CRUD, fetch_*_models, cache stats, reset
│   └── api_logs.rs     # get_api_logs, get_api_log_detail, get_api_logs_count, clear_api_logs
├── services/           # Business logic
│   ├── mod.rs
│   ├── translator.rs   # TranslatorService: provider switching, pipeline orchestration
│   ├── translation_control.rs # Shared job ownership, pause/stop flags, event delivery
│   ├── web/            # HTTP listener, browser command allowlist, NDJSON events
│   ├── chapter_persistence.rs # Transactional chapter/translation upserts and reads
│   ├── gemini.rs       # GeminiClient: Google Generative AI API (REST + SSE streaming)
│   ├── openai_compatible.rs   # OpenAICompatibleClient: OpenAI-compatible API (REST + SSE streaming)
│   ├── background_translation.rs # Event-free whole-chapter translation (next-chapter prefetch), per-chapter claims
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
│   ├── translation.rs  # TranslationRequest, TranslationResult, Paragraph, TranslationCache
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
        └── 012_watchlist_episode_dates.sql    # Source posting/revision datetime per episode
```

### 4.2 Registered Tauri Commands
```
commands::translation::  translate_chapter, translate_text, translate_paragraphs, translate_paragraphs_streaming,
                         prefetch_chapter_translation
commands::character_dictionary:: get_novel_character_dictionary, save_novel_character_dictionary, extract_character_dictionary_candidates
commands::parser::       parse_url, parse_chapter, get_chapter_content, get_chapter_list, get_series_info
commands::chapter_persistence:: get_persisted_chapter
commands::series::       start_batch_translation, pause_translation, resume_translation, stop_translation,
                         get_translation_progress, get_completed_chapters
commands::export::       export_novel, save_chapter, save_chapter_with_dialog
commands::settings::     get_settings, set_setting, get_api_keys, add_api_key, remove_api_key,
                         open_url,
                         fetch_gemini_models, fetch_openrouter_models,
                         get_cache_stats, get_cache_stats_detailed, clear_cache, clear_cache_by_novel, reset_all
commands::api_logs::     get_api_logs, get_api_log_detail, get_api_logs_count, clear_api_logs
commands::watchlist::    add_watchlist_item, remove_watchlist_item, move_watchlist_item,
                         list_watchlist_items, refresh_watchlist, get_watchlist_episodes, mark_episode_viewed
commands::web::          web_server_status, start_web_server, stop_web_server (desktop only)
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
     a. client.translate_streaming() → SSE stream
     b. paragraph.rs parses <p id="..."> tags from stream
     c. emit("translation-chunk") per completed paragraph
     d. substitution.apply_to_paragraphs(output)          # Post-process
     e. cache_translations(novel_id, pairs)                # Save to cache
  6. persist_translations() validates the parsed chapter source revision and canonical
     paragraph identity, then transactionally writes successful body paragraphs and
     updates the completion marker in SQLite
  7. emit("translation-complete") or emit("translation-failed-paragraphs")
```

### 4.5 API Providers
| Provider | API Format | Auth | Streaming | Base URL |
|----------|-----------|------|-----------|----------|
| Gemini | Google Generative AI | `x-goog-api-key` header | SSE (`?alt=sse`) | `generativelanguage.googleapis.com/v1beta` |
| OpenRouter | OpenAI Chat Completions | `Bearer` token | SSE (`stream: true`) | `openrouter.ai/api/v1` |
| Custom | OpenAI Chat Completions | `Bearer` token | SSE | User-configured base URL |

**Provider switching:** Uses `ApiClient` enum. `provider_type` field from settings determines which variant.

**Also supports `anthropic`, `openai`, `custom` provider types** — these all route through `OpenAICompatibleClient::new_with_base_url()`.

For `openai-oauth`, stopping a translation releases the translation job immediately. A token refresh already in progress finishes independently. The host stores the rotated tokens and expiry in one SQLite transaction. Subsequent OAuth requests, app reset and update installation wait for that refresh.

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

The parser (`paragraph.rs`) handles malformed HTML gracefully:
- Missing `</p>` before next `<p` tag
- A paragraph ends at the earliest `</p>` or `</main>`, else before the next `<p` tag (streaming extraction and final parsing share this rule)
- Less-than symbols in content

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
- **Control:** The desktop and all browsers share one `TranslationGate`. A single chapter, a batch, dictionary candidate extraction, app reset and update installation each require exclusive access. Only the desktop or browser job ID that started a translation can pause, resume or stop it. The UI waits for the terminal event after a stop request.
- **Skip completed:** Reads `completed_chapters`; a marker is created only by the same transaction that persists a complete chapter translation
- **Events:** `translation-progress`, `chapter-completed`, `batch-translation-complete`, `translation-error`
- **Terminal outcome:** `batch-translation-complete` reports success, failure count, and stopped state instead of treating every exit as successful
- **Limitation:** Kakuyomu batch is rejected because episode IDs do not provide a reliable sequential URL mapping

### 4.10 Next-Chapter Prefetch
- **Setting:** `prefetch_next_chapter_enabled` (off by default, because it spends provider usage without a user action). The settings screen saves the toggle at once, not with its debounced text fields. `translationStore.choosePrefetch` keeps the last selection of the session in `prefetchChoice` and appends each write to one queue, so the writes keep the order of the clicks across mounts of the settings screen. The switch shows `prefetchChoice` when there is one, and a completed chapter requests no prefetch while it is `false`. A write that fails sets `prefetchUnsaved`: until a write succeeds, the settings screen shows a notice with a button that writes the selection again, and a completed chapter requests no prefetch.
- **Trigger:** after an interactive chapter translation completes successfully, the frontend reads `get_completed_chapters` and invokes `prefetch_chapter_translation` with the chapter's `next_url` only when the backend stored the chapter as completed. The request names the completed chapter (`after`), and the command reads its completion marker again after it has taken its `StopMark`. A cache clear between the two reads, for example while the dictionary candidates are extracted, therefore leaves no prefetch behind. A retry of failed paragraphs that completes the chapter triggers it in the same way. While a proper noun review is pending, the trigger waits until the review is closed, because saving the dictionary changes the translation context; the review cannot be closed while its save is pending. Each navigation to a chapter takes a new load id (`chapterLoadId`) when it starts, and the chapter on screen keeps the id of its load. The latest load wins: an older load stops at its next step and neither shows its chapter nor translates it, so only one interactive request listens for the shared translation events. The trigger is dropped when its load is no longer the active one or its chapter is no longer on screen, and a load requests the prefetch once at most. A `translation-complete` event with `stopped: true` never triggers it. A Stop that is pressed before the translation request is sent cancels the request in the frontend (`cancelUnsentTranslation`). The desktop window also sends `stop_translation` in that case and ignores its rejection: the backend has no interactive job yet, but the Stop ends a prefetch of the chapter that can be running. Loading a chapter clears the failed paragraph indices of the previous one. The browser client does not request a prefetch: the command is not in the browser command list.
- **Work:** `background_translation::translate_chapter_in_background` fetches the chapter, reserves it, sends the translator the same input as the interactive flow (`title`, optional `subtitle`, body), and then stores the source and the result. It emits no frontend events and uses the non-streaming provider call. It takes no job of the `TranslationGate`: the gate refuses a second job, and a prefetch must not keep the reader from translating.
- **Source:** nothing is stored before the translation is complete. `store_translation` then writes the translation cache and, in one transaction (`store_fetched_chapter_translation_with_pool`), the source, the title of the work, and the chapter translations with the completion marker. A background translation that fails or is ended therefore leaves the chapter as it was, with the translation it had. A changed source deletes the translations of the chapter, so the source write also refuses a source whose fetch began before the stored revision was written: the work reads the stored `content_hash` values of the work before it fetches, and a stored revision that differs from that reading is the newer one. The background translation then fails, and the stored revision stays. The title of the work is written only when the work has none, because a stored title can be newer than the fetched one; the interactive flow and the chapter list refresh it. The work makes the same check without a write (`ensure_fetched_chapter_is_current_with_pool`) when it has reserved the chapter, so a source that is older already is refused before a provider request is sent. A revision that is stored after this check is refused by the write, after the request. A write of that transaction that fails rolls all of it back, so a changed source is never stored without its translation; the translation stays in the cache for the next request.
- **Reuse:** the interactive flow later reads every paragraph from the translation cache. The cache key includes `has_subtitle`, so the background input shape must stay identical to the interactive request. A changed model, prompt, note, or dictionary changes the key, so a chapter prefetched before such a change is translated again when it is opened.
- **One translation per chapter:** the interactive command and the background work hold a per-chapter claim. A second request for the same chapter waits for the first. The interactive request then reads the stored revision of the chapter again (`claim_chapter_revision`): the task that held the chapter can have stored a newer source, and the request fails before it translates the older text. Batch translation takes the claim after it has fetched the chapter (`claim_unfinished_chapter`). It skips the chapter only when it is completed with the text that the batch fetched. It fails the chapter when another text was stored after the batch began its fetch, because it is then unclear which one is newer. It translates the fetched text when the chapter is completed with a text from before that fetch. Batch translation sends the same input as the other flows (`chapter_texts`), so a chapter that a batch translated opens from the cache. The title and the subtitle are in the cache only, and a missing translation of them does not fail the chapter.
- **Stop:** a Stop of the desktop or of the browser client (`background_translation::stop_job`) stops the job of its owner. A Stop of the desktop window ends every background translation that was requested before it, also when the window has no job: the desktop window requests every background translation. A Stop of a browser client ends them only when it stops a job of that client; a Stop that the gate rejects (another owner, or no job) ends nothing. A Stop that ends them waits for a result that is being stored, so the command can return a short time after the interactive job has stopped. The end runs in a task of its own, so it also happens when the client that sent the Stop disconnects during that wait. The cancellation is cooperative: the Stop is checked before and after each step of the work and every 200 ms while the work waits. One that translates is dropped at the next check, together with its provider request; one that still reads the dictionary or the cache, or prepares the request, is normally dropped before the request is sent. This is not a hard time limit. One that waits for its chapter, or still fetches, ends before it translates; a running fetch is not interrupted, but what it returns is not stored. An interactive request that a Stop ends while it waits for its chapter emits the stopped `translation-complete` event and returns; it does not read or store the chapter. A Stop that arrives while an interactive translation saves its complete result is reported as `stopped: true` and `success: false`, so no prefetch follows it. A chapter that the reader stopped is therefore not translated by a prefetch that waited behind it. The interactive request holds its job of the `TranslationGate` while it waits, so no other request can clear its Stop. Background work has no job. It keeps the count of `background_translation::EndSignal` from its request in a `StopMark`; `stop_job` raises the count. `prefetch_chapter_translation` takes the mark before it reads the setting.
- **Deletion of stored translations:** `clear_cache`, `clear_cache_by_novel`, `reset_all`, and a dictionary save that drops the cache of a work call `end_background_translations()` and keep the returned guard until they return. `EndSignal` is a read-write lock around the count. A Stop or a deletion takes the write guard to raise the count. Background work holds a read guard while `store_translation` runs, and a request takes its `StopMark` under a read guard. A result is therefore stored completely before a Stop or a deletion, or not at all; a deletion then removes its cache rows and, except for a dictionary save, its completion marker. No background translation is requested or stored while a deletion runs: a request waits and then reads the setting that the deletion left. None of these commands deletes the rows of `translations`. Interactive and batch translation are not ended by a deletion. `reset_all` and the OAuth token refresh share `openai_oauth::lock_token_updates`, so a refresh ends before the reset or starts after it.
- **Result:** `prefetch_chapter_translation` returns `true` only when the chapter is now marked in `completed_chapters`. A chapter with a body paragraph that the substitution rules reduce to nothing is cached and stored, but it is not marked, and the command returns `false`. A chapter is marked when every body paragraph has a stored translation. A write for a paragraph without translatable text (`TranslationWrite::untranslatable`) removes the row that an earlier write stored for it. Once a chapter has been translated in full under the rule, a translation from before the rule therefore cannot complete it, also not after a later retry of another paragraph. This holds for the interactive flow too. A chapter that was completed before the rule existed loses its marker and that row when the interactive or the background flow translates it again. A retry does not send such a paragraph to the provider (`translator::retry_requests`), so no answer can be stored for it. The retry reports a body paragraph that it left out in `translation-failed-paragraphs` and ends with `success: false`, also when it sent nothing, so the reader can retry the paragraph after the rule is changed. While the rule removes the text, each retry reports it again. A title or a subtitle that the rules remove is left out without a report, as in a full translation. A retry that a Stop ends after a provider request emits no `translation-failed-paragraphs`. Batch translation skips a marked chapter, and fails an unmarked one on the empty paragraph before it writes. A cache write that fails is made again, three times at most, without another provider request. If it still fails, the background translation fails and nothing else is stored. A cache lookup that fails is an error in every translation flow, not a miss, so stored translations are not sent to the provider again. A failed read of the character dictionary is an error for the same reason: the dictionary is a part of the cache key.
- **Empty body:** a chapter whose fetched source has no body paragraph is not translated in the background (`background_translation::chapter_texts`). The call fails before the provider request and stores nothing. A parser can find the body element of a page and still return no paragraph (an empty element, or one with images only), and a store of that would replace the stored chapter, delete its translations, and mark the chapter as completed, because a chapter without body paragraphs counts as complete. In the interactive and the batch flow, `write_chapter_in` refuses such a source when the stored chapter has a body, so the stored chapter, its translations and its marker stay. A chapter that is new, or that has no stored body, is stored without a body and counts as complete. The frontend writes the error of a failed prefetch to the debug log only.
- **Complete answers only:** the background and the batch call parse the provider answer with `UnterminatedParagraph::Reject`. A last paragraph that neither `</p>` nor `</main>` ends counts as untranslated, so an answer that the provider cut off is neither cached for that paragraph nor stored as a finished chapter. The paragraphs before it stay in the cache. No flow applies the substitution rules to a missing translation (`SubstitutionService::apply_to_translations`), so a rule that matches the empty text cannot fill it and make the chapter look complete. This holds for the background and batch flows (`translate_paragraphs`) and for the interactive flow. The interactive flow keeps accepting an unterminated last paragraph. A model that never writes either closing tag therefore fails every prefetch and every batch chapter. Such a chapter is translated when it is opened.
- **Limits:** the chapter fetch is limited to 60 seconds and the provider call to 10 minutes; the source client and most provider clients set no timeout of their own.
- **Failure:** a failed prefetch is written to the debug log only. The next chapter is then translated normally when it is opened. `translate_chapter_in_background` removes credentials from its error text with `redact_credentials` before the text leaves the backend. The Gemini client sends the API key in the `x-goog-api-key` header and does not follow redirects, so the request URL, which the API log stores and a transport error prints, holds no key.

### 4.11 Export
| Format | Implementation | Output |
|--------|---------------|--------|
| TxtSingle | `export_txt_single()` | Single `.txt` file with all chapters |
| TxtChapters | `export_txt_chapters()` | Directory with `{NNNN}_{title}.txt` per chapter |
| Html (save) | `save_chapter_with_dialog()` | Single HTML with ruby text support |
| Epub | `services::exporter::export_epub()` | One EPUB 3 archive containing metadata, navigation, and ordered XHTML chapters |

**Ruby text conversion:** `漢字(읽는법)` → `<ruby>漢字<rt>읽는법</rt></ruby>` (HTML and EPUB export)

## 5. Database Schema

### Tables (7 total)
```sql
novels (id, site, novel_id, title, author, total_chapters, created_at, updated_at)
  UNIQUE(site, novel_id)

chapters (id, novel_id FK→novels, chapter_number, chapter_url, title, subtitle, original_content, content_hash, status, created_at)
  UNIQUE(novel_id, chapter_number)

translations (id, chapter_id FK→chapters, paragraph_index, original_text, translated_text, model_used, created_at)
  UNIQUE(chapter_id, paragraph_index)

translation_cache (id, text_hash UNIQUE, site, novel_id, context_fingerprint, normalized_source, original_text, translated_text, hit_count, created_at, last_used_at)

api_keys (id, key_type, api_key, is_active, daily_usage, last_used_at, last_error, created_at)

settings (key PK, value, updated_at)

completed_chapters (site, novel_id, chapter_number, paragraph_count, completed_at)
  PRIMARY KEY (site, novel_id, chapter_number)

api_logs (id PK, timestamp, method, path, status, duration_ms, model, provider, protocol, input_tokens, output_tokens, request_body, response_body, error)
```

### Settings Keys (key-value store)
| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `llm_providers` | JSON array | `[]` | `[{id, type, apiKey, baseUrl}]` |
| `llm_models` | JSON array | `[]` | `[{id, providerId, modelId}]` |
| `active_model_id` | string | none | Currently selected model |
| `system_prompt` | string | Built-in Korean translation prompt | LLM system instruction |
| `translation_note` | string | `""` | Additional per-novel instructions |
| `substitutions` | string | `""` | Pre/post processing rules |
| `auto_proper_noun_dictionary_enabled` | `"true"/"false"` | `"true"` | 각 화 번역 후 루비가 명시된 신규 고유명사 후보 자동 추출 및 검토 모달 표시 |
| `use_streaming` | `"true"/"false"` | `"true"` | Enable SSE streaming |
| `prefetch_next_chapter_enabled` | `"true"/"false"` | `"false"` | Translate the next chapter in the background after a chapter completes |
| `model` | string | `gemini-2.0-flash` | Legacy default model |
| `temperature` | string | `1.0` | Legacy default temperature |
| `top_p` | string | `0.95` | Legacy default top_p |

### Migration Strategy
- **No sqlx::migrate!** — Uses `include_str!()` + manual `sqlx::query().execute()` per migration
- **Schema evolution:** `run_migrations()` checks columns via `pragma_table_info()` before ALTER TABLE
- **Connection:** `OnceLock<Pool<Sqlite>>` singleton, 5 max connections

## 6. Tauri Events (Backend → Frontend)

| Event | Payload | Source | Description |
|-------|---------|--------|-------------|
| `translation-chunk` | `{paragraph_id, text, is_complete}` | `translator.rs`, streaming clients | Real-time paragraph translation |
| `translation-complete` | `{success, total, failed_count, input_tokens, output_tokens, stopped}` | `translator.rs`, `commands/translation.rs` | Translation finished |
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
- Next-chapter prefetch (optional)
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
- Rust uses a `OnceLock` database pool and Tauri-managed state for the listener and translation gate. Pause and stop flags use `AtomicBool`. The background translation keeps its chapter claims and its end signal in statics of `background_translation.rs` (section 4.10).
