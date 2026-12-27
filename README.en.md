<div align="center">
  <img src="src-tauri/icons/icon.png" alt="TransNovel icon" width="128">
  <h1>TransNovel</h1>
  <p>Desktop app for reading Japanese web novels in Korean through LLM translation.</p>
</div>

<p align="center">
  <a href="https://github.com/azyu/transnovel/releases"><img src="https://img.shields.io/github/v/release/azyu/transnovel?display_name=tag" alt="Latest Release"></a>
  <a href="https://github.com/azyu/transnovel/actions/workflows/ci.yml"><img src="https://github.com/azyu/transnovel/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20arm64-black?logo=apple" alt="macOS arm64">
  <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D6?logo=windows" alt="Windows x64">
  <img src="https://img.shields.io/badge/platform-Windows%20ARM64-0078D6?logo=windows" alt="Windows ARM64">
</p>

<p align="center">
  <a href="./README.ko.md">한국어</a>
</p>

## Overview

TransNovel lets you paste a Japanese web novel URL, load the work, and translate it into Korean with the LLM provider you prefer. It is designed around a simple flow for reading and saving chapters comfortably.

It is built to reduce the manual work of hopping between raw source pages, translation tools, and saved notes just to keep reading.

<p align="center">
  <img src="docs/images/transnovel-translate.png" alt="TransNovel translation screen" width="1100">
</p>

## Why It Helps

- Load chapter and series information directly from supported novel sites
- See translated text stream paragraph by paragraph instead of waiting for the entire chapter
- Reuse cached translations to save time and API cost on repeated text
- Add frequently followed works to a watchlist and check for new episodes
- Export translated output as TXT, HTML, or EPUB for offline reading
- Manage providers, models, prompts, substitutions, and reading view settings inside the app
- Inspect API request and response logs when something fails

## Install

On Apple Silicon Macs, install TransNovel through Homebrew:

```bash
brew install --cask azyu/tap/transnovel
```

> [!IMPORTANT]
> The macOS app is currently ad-hoc signed and not Apple-notarized. If macOS blocks it, Control-click TransNovel in Finder and choose **Open**, or use **System Settings > Privacy & Security > Open Anyway**. Only bypass the warning if you trust the published artifact.

For a manual installation or another platform, choose the appropriate file from [Releases](https://github.com/azyu/transnovel/releases).

| Platform | Installer |
| --- | --- |
| macOS | `.dmg` |
| Windows | `.exe`, `.msi` |
| Linux | `.AppImage`, `.deb` |

> [!TIP]
> If you just want to use the app, start with a release build instead of running from source.

## Quick Start

1. Open `Settings > LLM Settings` and add the provider you want to use.
2. Enter an API key, or choose `OpenAI (Codex)` and sign in.
3. Paste the URL of a supported chapter or series.
4. Translate the chapter you want to read and start reading right away.
5. Optionally add the work to your watchlist to keep an eye on new episodes.
6. Export the result as TXT, HTML, or EPUB if you want to keep a copy.

> [!TIP]
> Start with a short chapter first to check that the model, prompt, and substitution rules match the reading style you want.

## Advanced: Manage LLM Settings With External YAML

Advanced users can pin the provider, model, and streaming behavior through an external `config.yaml` instead of editing LLM settings in the app UI.

- macOS: `~/.config/transnovel/config.yaml`
- Windows: `%APPDATA%\transnovel\config.yaml`
- Linux: `~/.config/transnovel/config.yaml`

The easiest starting point is to copy [config.example.yaml](./config.example.yaml) and edit the values you need.

```yaml
active_model: google/gemma-4-31b-it
use_streaming: true

providers:
  nvidia:
    type: openai-compatible
    api_key: your-api-key
    base_url: https://integrate.api.nvidia.com/v1

models:
  google/gemma-4-31b-it:
    provider: nvidia
    model_id: google/gemma-4-31b-it
```

- If the file exists, the `LLM Settings` UI becomes read-only.
- YAML-managed config supports API-key-based providers only. `OpenAI (Codex)` OAuth sign-in is not available in this mode.
- Invalid YAML surfaces a configuration error instead of silently falling back to DB-backed settings.

## Supported Sites

| Site | Domain | Current Status |
| --- | --- | --- |
| Syosetu | `ncode.syosetu.com` | Chapter and series translation supported |
| Hameln | `syosetu.org` | Chapter and series translation supported |
| Kakuyomu | `kakuyomu.jp` | Single-episode translation supported |
| Nocturne | `novel18.syosetu.com` | Chapter and series translation supported |

## Supported LLM Providers

| Provider | Auth | Notes |
| --- | --- | --- |
| Gemini | API key | Google Gemini models |
| OpenRouter | API key | Access multiple model families in one place |
| Anthropic | API key | Connected through an OpenAI-compatible path |
| OpenAI | API key | Connected through an OpenAI-compatible path |
| OpenAI (Codex) | ChatGPT sign-in | Uses the Codex Backend API |
| Custom | API key + base URL | Connect your own OpenAI-compatible server |

## Current Limitations

- Watchlist registration currently supports Syosetu, Nocturne, and Kakuyomu work pages.
- On Linux, `OpenAI (Codex)` OAuth sign-in is kept in the kernel keyring, which a reboot clears. Sign in again after a reboot.

> [!IMPORTANT]
> Translation quality, speed, and cost depend heavily on the provider, model, and prompt you choose. The same novel can feel noticeably different when you switch models.

## Run From Source

If you want to develop or modify the app locally, run it from source.

### Prerequisites

- Node.js 26+ (matching CI)
- pnpm
- Rust toolchain 1.94+
- Tauri build prerequisites for your OS

```bash
git clone https://github.com/azyu/transnovel.git
cd transnovel
pnpm install
```

### Development Mode

```bash
pnpm run tauri dev
```

### Build

```bash
pnpm run tauri build
```

<details>
<summary>Developer Notes</summary>

### Tech Stack

- Frontend: React 19, TypeScript, Vite, Zustand, Headless UI, Tailwind CSS
- Backend: Rust, Tauri 2.0, tokio, sqlx, reqwest, scraper
- Persistence: SQLite for settings, API logs, and progress metadata

### Project Layout

```text
src/                    React UI, hooks, Zustand stores
src-tauri/src/          Tauri commands, services, parsers, DB code
docs/references.md      Detailed architecture and command reference
.context/               Shared task and steering documents
```

### Verification Commands

```bash
pnpm run lint
pnpm run build
pnpm run test
cd src-tauri && cargo test
cd src-tauri && cargo clippy -- -D warnings
```

</details>

## More

- For detailed architecture notes and internal command references, see [docs/references.md](./docs/references.md).
