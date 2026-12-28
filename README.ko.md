<div align="center">
  <img src="src-tauri/icons/icon.png" alt="TransNovel icon" width="128">
  <h1>TransNovel</h1>
  <p>일본 웹소설을 한국어로 편하게 읽기 위한 번역 데스크톱 앱입니다.</p>
</div>

<p align="center">
  <a href="https://github.com/azyu/transnovel/releases"><img src="https://img.shields.io/github/v/release/azyu/transnovel?display_name=tag" alt="Latest Release"></a>
  <a href="https://github.com/azyu/transnovel/actions/workflows/ci.yml"><img src="https://github.com/azyu/transnovel/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <img src="https://img.shields.io/badge/platform-macOS%20arm64-black?logo=apple" alt="macOS arm64">
  <img src="https://img.shields.io/badge/platform-Windows%20x64-0078D6?logo=windows" alt="Windows x64">
  <img src="https://img.shields.io/badge/platform-Windows%20ARM64-0078D6?logo=windows" alt="Windows ARM64">
</p>

<p align="center">
  <a href="./README.en.md">English</a>
</p>

## 소개

TransNovel은 일본 웹소설 URL만 붙여 넣으면 작품을 불러오고, 원하는 LLM으로 한국어 번역을 진행할 수 있게 만든 앱입니다. 한 화를 빠르게 읽고 저장하는 흐름에 맞춰 설계했습니다.

웹에서 원문을 찾아다니고, 번역기를 따로 붙여 넣고, 이미 읽은 화를 다시 정리하는 과정을 줄이는 데 초점을 맞췄습니다.

<p align="center">
  <img src="docs/images/transnovel-translate.png" alt="TransNovel translation screen" width="1100">
</p>

## 이런 점이 편합니다

- 지원 사이트 URL을 넣으면 챕터와 작품 정보를 바로 불러옵니다.
- 번역 결과가 문단 단위로 실시간 표시되어 긴 화도 기다리기 덜 답답합니다.
- 같은 문장을 다시 번역할 때는 캐시를 활용해 속도와 비용을 줄입니다.
- 자주 보는 작품은 관심작품에 넣고 새 화가 올라왔는지 확인할 수 있습니다.
- 읽는 동안 다음 화를 미리 번역해 두도록 설정하면 다음 화가 바로 열립니다.
- 번역 결과를 TXT, HTML 또는 EPUB으로 저장해 오프라인으로 보관할 수 있습니다.
- 앱 안에서 제공자, 모델, 프롬프트, 치환 규칙, 보기 방식을 바꿀 수 있습니다.
- 요청/응답 로그를 확인해 어떤 API 호출이 실패했는지 점검할 수 있습니다.

## 설치하기

macOS Apple Silicon에서는 Homebrew로 설치할 수 있습니다.

```bash
brew install --cask azyu/tap/transnovel
```

> [!IMPORTANT]
> 현재 macOS 앱은 ad-hoc 서명 상태이며 Apple 공증을 받지 않았습니다. macOS에서 실행을 차단하면 Finder에서 TransNovel을 Control-click한 뒤 **열기**를 선택하거나, **시스템 설정 > 개인정보 보호 및 보안 > 확인 없이 열기**를 사용하세요. 배포 파일을 신뢰할 때만 이 경고를 우회하세요.

직접 설치 파일을 내려받으려면 [Releases](https://github.com/azyu/transnovel/releases) 페이지에서 운영체제에 맞는 파일을 선택하세요.

| 운영체제 | 설치 파일 |
| --- | --- |
| macOS | `.dmg` |
| Windows | `.exe`, `.msi` |
| Linux | `.AppImage`, `.deb` |

> [!TIP]
> 일반 사용자라면 소스 실행보다 릴리즈 설치본을 사용하는 편이 간단합니다.

## 빠르게 시작하기

1. `설정 > LLM 설정`에서 사용할 제공자를 추가합니다.
2. API 키를 넣거나 `OpenAI (Codex)`를 선택해 로그인합니다.
3. 번역하고 싶은 작품 또는 화의 URL을 입력합니다.
4. 원하는 화를 번역해서 바로 읽습니다.
5. 필요하면 관심작품에 추가해 새 화를 확인합니다.
6. 읽은 결과를 TXT, HTML 또는 EPUB으로 내보냅니다.

> [!TIP]
> 처음에는 짧은 챕터 하나로 모델, 프롬프트, 치환 규칙이 마음에 드는지 확인해 두면 이후 읽는 흐름이 훨씬 편합니다.

## 다른 기기의 브라우저에서 읽기

TransNovel 창을 열어 둔 채 휴대폰이나 다른 컴퓨터에서 번역할 수 있습니다. 웹 서버는 기본으로 꺼져 있습니다.

1. 데스크톱 앱의 `설정 > 고급 > 웹 브라우저 접속`을 엽니다.
2. 바인딩 IP 주소에 `192.168.1.20` 같은 이 컴퓨터의 사설 IP를 입력합니다. 수신 포트를 정하고 **서버 시작**을 누릅니다.
3. 같은 네트워크에 연결한 기기에서 `http://192.168.1.20:8787/`처럼 실제 IP와 포트로 접속합니다. 앱에 표시된 접속 코드를 입력합니다.
4. 사용을 마치면 **서버 중지**를 누르거나 앱을 종료합니다. 서버를 다시 시작하면 접속 코드가 바뀝니다.

앱을 실행할 때 옵션으로 지정할 수도 있습니다. macOS에서는 앱을 완전히 종료한 뒤 다음 명령을 실행합니다.

```bash
open -a TransNovel --args --listen 8787 --bind 0.0.0.0
```

`--listen`의 기본 포트는 `8787`입니다. `--bind`를 생략하면 `127.0.0.1`에서만 접속을 받습니다. `0.0.0.0`은 모든 IPv4 인터페이스에서 접속을 받습니다. 브라우저 주소창에는 컴퓨터의 실제 IP를 입력하세요.

번역 모델과 API 키는 데스크톱 앱에서 설정합니다. 관심작품과 작품별 사전은 앱과 공유합니다. 한 번에 한 창에서 번역할 수 있습니다. 브라우저는 언어, 테마, 보기 설정과 최근 주소를 기기에 저장합니다. 접속 코드는 페이지를 새로고침할 때마다 다시 입력합니다.

> [!WARNING]
> HTTP 연결은 암호화되지 않습니다. 신뢰할 수 있는 사설망이나 VPN에서만 사용하세요. 접속 코드를 아는 사람은 유료 번역을 실행하고 관심작품과 사전을 변경할 수 있습니다.

## 고급 설정: 외부 YAML로 LLM 고정하기

고급 사용자라면 앱 UI 대신 외부 `config.yaml` 파일로 LLM 제공자, 모델, 스트리밍 여부를 고정할 수 있습니다.

- macOS: `~/.config/transnovel/config.yaml`
- Windows: `%APPDATA%\transnovel\config.yaml`
- Linux: `~/.config/transnovel/config.yaml`

시작할 때는 저장소의 [config.example.yaml](./config.example.yaml)을 복사해 값을 바꾸는 편이 가장 빠릅니다.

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

- 파일이 존재하면 앱의 `LLM 설정` UI는 읽기 전용으로 잠깁니다.
- YAML 방식은 API 키 기반 제공자만 지원합니다. `OpenAI (Codex)` OAuth 로그인은 이 모드에서 사용할 수 없습니다.
- 파일 형식이 잘못되면 앱이 설정 오류를 표시하고 조용히 DB 설정으로 fallback 하지 않습니다.

## 지원 사이트

| 사이트 | 주소 | 현재 상태 |
| --- | --- | --- |
| Syosetu | `ncode.syosetu.com` | 챕터/시리즈 번역 지원 |
| Hameln | `syosetu.org` | 챕터/시리즈 번역 지원 |
| Kakuyomu | `kakuyomu.jp` | 개별 화 번역 지원 |
| Nocturne | `novel18.syosetu.com` | 챕터/시리즈 번역 지원 |

## 지원 LLM 제공자

| 제공자 | 인증 방식 | 메모 |
| --- | --- | --- |
| Gemini | API 키 | Google Gemini 계열 |
| OpenRouter | API 키 | 다양한 모델을 한 곳에서 사용 |
| Anthropic | API 키 | OpenAI 호환 방식으로 연결 |
| OpenAI | API 키 | OpenAI 호환 방식으로 연결 |
| OpenAI (Codex) | ChatGPT 로그인 | Codex Backend API 사용 |
| Custom | API 키 + Base URL | OpenAI 호환 서버 직접 연결 |

## 현재 제한 사항

- 관심작품 등록은 현재 Syosetu, Nocturne, Kakuyomu 작품 페이지에서 지원합니다.
- Linux에서는 `OpenAI (Codex)` OAuth 로그인 정보를 커널 키링에 저장합니다. 커널 키링은 재부팅하면 비워집니다. 따라서 재부팅 후에는 다시 로그인해야 합니다.

> [!IMPORTANT]
> 번역 품질과 속도, 비용은 선택한 모델과 프롬프트 설정에 따라 크게 달라집니다. 같은 작품이라도 제공자를 바꾸면 결과가 꽤 달라질 수 있습니다.

## 소스에서 직접 실행하기

현재 저장소 기준으로는 소스에서 직접 실행하는 방식이 기본입니다.

### 준비 사항

- Node.js 26+ (CI 기준)
- pnpm
- Rust toolchain 1.94+
- 사용 중인 OS에 맞는 Tauri 빌드 의존성

```bash
git clone https://github.com/azyu/transnovel.git
cd transnovel
pnpm install
```

### 개발 모드 실행

```bash
pnpm run tauri dev
```

소스에서 웹 서버도 함께 실행하려면 브라우저에 제공할 화면을 먼저 빌드합니다.

```bash
pnpm build
cargo run --manifest-path src-tauri/Cargo.toml -- --listen 8787 --bind 127.0.0.1
```

### 빌드

```bash
pnpm run tauri build
```

<details>
<summary>개발자용 참고</summary>

### 기술 스택

- 프론트엔드: React 19, TypeScript, Vite, Zustand, Headless UI, Tailwind CSS
- 백엔드: Rust, Tauri 2.0, tokio, sqlx, reqwest, scraper
- 저장소: 설정, API 로그, 진행 상태 메타데이터를 SQLite에 저장

### 프로젝트 구조

```text
src/                    React UI, hooks, Zustand stores
src-tauri/src/          Tauri commands, services, parsers, DB code
docs/references.md      상세 아키텍처 및 명령 참고 문서
.context/               공유 작업 추적 및 방향성 문서
```

### 검증 명령

```bash
pnpm run lint
pnpm run build
pnpm run test
cd src-tauri && cargo test
cd src-tauri && cargo clippy -- -D warnings
```

</details>

## 더 보기

- 자세한 아키텍처와 내부 명령은 [docs/references.md](./docs/references.md)에서 확인할 수 있습니다.
