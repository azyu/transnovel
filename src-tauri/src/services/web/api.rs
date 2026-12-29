use super::events::{self, Work};
use crate::commands::{
    character_dictionary, export, parser, series, settings, translation, watchlist,
};
use crate::models::novel::WatchlistMoveDirection;
use crate::parsers::{novel_url, ParsedUrl};
use crate::services::background_translation::stop_job;
use crate::services::character_dictionary::CharacterDictionaryEntry;
use crate::services::translation_control::{Control, Owner, TranslationGate};
use axum::{
    extract::{rejection::JsonRejection, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone)]
pub(super) struct WebState {
    pub gate: TranslationGate,
    pub shutdown: CancellationToken,
}

// This is the complete browser API. Never forward arbitrary IPC names or settings.
#[derive(Deserialize)]
#[serde(
    tag = "command",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(super) enum Command {
    Connect,
    GetSettings,
    ParseChapter {
        url: String,
    },
    GetChapterList {
        url: String,
    },
    GetCompletedChapters {
        site: String,
        novel_id: String,
    },
    ListWatchlistItems,
    RefreshWatchlist,
    AddWatchlistItem {
        url: String,
    },
    RemoveWatchlistItem {
        site: String,
        novel_id: String,
    },
    MoveWatchlistItem {
        site: String,
        novel_id: String,
        direction: WatchlistMoveDirection,
    },
    GetWatchlistEpisodes {
        site: String,
        novel_id: String,
    },
    MarkEpisodeViewed {
        site: String,
        novel_id: String,
        chapter_number: u32,
        episode_id: Option<String>,
    },
    GetNovelCharacterDictionary {
        site: String,
        novel_id: String,
    },
    SaveNovelCharacterDictionary {
        site: String,
        novel_id: String,
        entries: Vec<CharacterDictionaryEntry>,
        reset_revision: Option<String>,
    },
    ExtractCharacterDictionaryCandidates {
        request: character_dictionary::ExtractCharacterDictionaryCandidatesRequest,
    },
    DownloadChapter {
        request: export::SaveChapterWithDialogRequest,
    },
    TranslateParagraphsStreaming {
        job_id: String,
        request: translation::TranslateParagraphsStreamingRequest,
    },
    StartBatchTranslation {
        job_id: String,
        request: series::BatchTranslateRequest,
    },
    PauseTranslation {
        job_id: String,
    },
    ResumeTranslation {
        job_id: String,
    },
    StopTranslation {
        job_id: String,
    },
}

type ApiError = (StatusCode, &'static str);
const BAD_URL: ApiError = (StatusCode::BAD_REQUEST, "지원하는 소설 주소를 입력하세요.");

fn source(url: String) -> Result<String, ApiError> {
    let mut parsed = novel_url(&url).map_err(|_| BAD_URL)?;
    parsed.set_fragment(None);
    parsed.set_query(None);
    ParsedUrl::from_url(parsed.as_str()).ok_or(BAD_URL)?;
    Ok(parsed.into())
}

fn public_settings(settings: Vec<settings::Setting>) -> Vec<settings::Setting> {
    settings
        .into_iter()
        .filter_map(|mut entry| {
            match entry.key.as_str() {
                "active_model_id" | "use_streaming" | "auto_proper_noun_dictionary_enabled" => {}
                "llm_providers" | "llm_models" => {
                    let mut rows: Vec<Value> = serde_json::from_str(&entry.value).ok()?;
                    for row in &mut rows {
                        row.as_object_mut()?.retain(|key, value| {
                            matches!(key.as_str(), "id" | "name" | "providerId")
                                && value.is_string()
                        });
                    }
                    entry.value = json!(rows).to_string();
                }
                _ => return None,
            }
            Some(entry)
        })
        .collect()
}

fn response<T: Serialize>(result: Result<T, String>) -> Result<Response, ApiError> {
    result
        .map(|value| Json(value).into_response())
        .map_err(|_| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "요청을 처리할 수 없습니다. 입력과 서버 설정을 확인하세요.",
            )
        })
}

fn owner(id: &str) -> Result<Owner, ApiError> {
    Uuid::parse_str(id)
        .map(Owner::Browser)
        .map_err(|_| (StatusCode::BAD_REQUEST, "번역 작업을 확인하세요."))
}

pub(super) async fn invoke(
    State(state): State<WebState>,
    body: Result<Json<Command>, JsonRejection>,
) -> Response {
    let command = match body {
        Ok(Json(command)) => command,
        Err(error) => return (error.status(), "웹 요청 형식을 확인하세요.").into_response(),
    };
    tokio::select! {
        biased;
        _ = state.shutdown.cancelled() => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        result = dispatch(&state, command) => result.into_response(),
    }
}

async fn dispatch(state: &WebState, command: Command) -> Result<Response, ApiError> {
    use Command::*;
    let conflict = |message| (StatusCode::CONFLICT, message);
    let start = |id: &str, work| {
        let job = state.gate.begin(owner(id)?).map_err(conflict)?;
        Ok(events::stream(work, job, state.shutdown.clone()))
    };
    let control = |id: &str, action| {
        state.gate.control(owner(id)?, action).map_err(conflict)?;
        Ok(Json(()).into_response())
    };
    match command {
        Connect => Ok(Json(()).into_response()),
        GetSettings => response(settings::get_settings().await.map(public_settings)),
        ParseChapter { url } => response(parser::parse_chapter(source(url)?).await),
        GetChapterList { url } => response(parser::get_chapter_list(source(url)?).await),
        GetCompletedChapters { site, novel_id } => {
            response(series::get_completed_chapters(site, novel_id).await)
        }
        ListWatchlistItems => response(watchlist::list_watchlist_items().await),
        RefreshWatchlist => response(watchlist::refresh_watchlist().await),
        AddWatchlistItem { url } => response(watchlist::add_watchlist_item(source(url)?).await),
        RemoveWatchlistItem { site, novel_id } => {
            response(watchlist::remove_watchlist_item(site, novel_id).await)
        }
        MoveWatchlistItem {
            site,
            novel_id,
            direction,
        } => response(watchlist::move_watchlist_item(site, novel_id, direction).await),
        GetWatchlistEpisodes { site, novel_id } => {
            response(watchlist::get_watchlist_episodes(site, novel_id).await)
        }
        MarkEpisodeViewed {
            site,
            novel_id,
            chapter_number,
            episode_id,
        } => response(
            watchlist::mark_episode_viewed(site, novel_id, chapter_number, episode_id).await,
        ),
        GetNovelCharacterDictionary { site, novel_id } => {
            response(character_dictionary::get_novel_character_dictionary(site, novel_id).await)
        }
        SaveNovelCharacterDictionary {
            site,
            novel_id,
            entries,
            reset_revision,
        } => {
            // The save itself refuses entries from before a reset. This check holds back a save
            // during an app update, and reports a running reset as such.
            if state.gate.in_maintenance() {
                return Err(conflict(
                    "앱 관리 작업이 진행 중입니다. 잠시 후 다시 저장하세요.",
                ));
            }
            response(
                character_dictionary::save_novel_character_dictionary(
                    site,
                    novel_id,
                    entries,
                    reset_revision,
                )
                .await,
            )
        }
        ExtractCharacterDictionaryCandidates { request } => {
            let job = state.gate.begin(Owner::Dictionary).map_err(conflict)?;
            response(character_dictionary::run_dictionary_extraction(job, request).await)
        }
        DownloadChapter { request } => Ok(Json(
            json!({ "filename": request.filename(), "content": request.content() }),
        )
        .into_response()),
        TranslateParagraphsStreaming { job_id, request } => {
            if request.chapter_number.is_none() || request.paragraphs.is_empty() {
                return Err((StatusCode::BAD_REQUEST, "번역할 회차를 먼저 불러오세요."));
            }
            start(&job_id, Work::Chapter(request))
        }
        StartBatchTranslation { job_id, request } => {
            if !matches!(request.site.as_str(), "syosetu" | "nocturne" | "hameln")
                || request.novel_id.is_empty()
                || !request.novel_id.bytes().all(|c| c.is_ascii_alphanumeric())
                || request.start_chapter == 0
                || request.end_chapter < request.start_chapter
                || request.end_chapter - request.start_chapter >= 10_000
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "일괄 번역할 작품과 회차 범위를 확인하세요.",
                ));
            }
            start(&job_id, Work::Batch(request))
        }
        PauseTranslation { job_id } => control(&job_id, Control::Pause),
        ResumeTranslation { job_id } => control(&job_id, Control::Resume),
        StopTranslation { job_id } => {
            stop_job(&state.gate, owner(&job_id)?)
                .await
                .map_err(conflict)?;
            Ok(Json(()).into_response())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn candidate_extraction_cannot_bypass_an_active_job() {
        let state = WebState {
            gate: TranslationGate::default(),
            shutdown: CancellationToken::new(),
        };
        for owner in [
            Owner::Desktop,
            Owner::Browser(Uuid::new_v4()),
            Owner::Dictionary,
            Owner::Maintenance,
        ] {
            let _job = state.gate.begin(owner).unwrap();
            let command = serde_json::from_value(json!({
                "command": "extract_character_dictionary_candidates",
                "request": {
                    "site": "syosetu", "novelId": "n1", "chapterNumber": 1,
                    "title": "title", "originals": ["原文"], "translateds": ["원문"]
                }
            }))
            .unwrap();
            assert!(matches!(
                dispatch(&state, command).await,
                Err((StatusCode::CONFLICT, _))
            ));
        }
    }

    #[test]
    fn web_settings_exclude_credentials_paths_and_unknown_fields() {
        let rows = vec![
            (
                "llm_providers",
                r#"[{"id":"p","name":"host","apiKey":"private","baseUrl":"private"}]"#,
            ),
            (
                "llm_models",
                r#"[{"id":"m","providerId":"p","name":"model","extra":"private"}]"#,
            ),
            ("active_model_id", "m"),
            ("llm_config_path", "private"),
            ("oauth_refresh_p", "private"),
            ("ui_language", "private"),
            ("view_config", "private"),
            ("system_prompt", "private"),
        ];
        let result = public_settings(
            rows.into_iter()
                .map(|(key, value)| settings::Setting {
                    key: key.into(),
                    value: value.into(),
                })
                .collect(),
        );
        assert_eq!(result.len(), 3);
        assert!(!json!(result).to_string().contains("private"));
        assert_eq!(
            serde_json::from_str::<Value>(&result[1].value).unwrap()[0]["providerId"],
            "p"
        );
    }

    #[test]
    fn web_sources_must_use_a_supported_origin_and_path() {
        assert_eq!(
            source("https://ncode.syosetu.com/n1/2/?ref=a#b".into()).unwrap(),
            "https://ncode.syosetu.com/n1/2/"
        );
        for url in [
            "http://127.0.0.1/?https://ncode.syosetu.com/n1/2/",
            "https://ncode.syosetu.com@localhost/n1/2/",
            "https://ncode.syosetu.com:8000/n1/2/",
            "https://kakuyomu.jp/?https://ncode.syosetu.com/n1/2/",
            "file:///tmp/novels.db",
        ] {
            assert!(source(url.into()).is_err());
        }
    }

    #[test]
    fn the_browser_sends_the_episode_id_of_a_viewed_chapter() {
        let command = serde_json::from_value(json!({
            "command": "mark_episode_viewed", "site": "kakuyomu", "novelId": "42",
            "chapterNumber": 2, "episodeId": "99999999999999999999"
        }))
        .unwrap();
        assert!(matches!(
            command,
            Command::MarkEpisodeViewed { episode_id: Some(id), .. } if id == "99999999999999999999"
        ));
    }

    #[test]
    fn the_browser_cannot_name_a_credential_or_reset_command() {
        for command in [
            "reset_all",
            "set_setting",
            "save_llm_settings",
            "get_api_keys",
            "add_api_key",
            "remove_api_key",
            "prepare_openai_oauth_login",
            "start_openai_oauth",
            "start_openai_oauth_draft",
            "finish_openai_oauth_draft",
            "check_openai_oauth_status",
            "sign_out_openai_oauth",
            "refresh_openai_token",
            "fetch_gemini_models",
            "get_api_logs",
            "clear_cache",
            "prefetch_chapter_translation",
            "start_web_server",
        ] {
            assert!(
                serde_json::from_value::<Command>(json!({ "command": command }))
                    .is_err_and(|error| error.to_string().contains("unknown variant")),
                "{command}"
            );
        }
    }

    #[tokio::test]
    async fn a_dictionary_save_needs_the_read_revision_a_stored_work_and_no_maintenance() {
        let pool = crate::db::shared_test_pool().await;
        let state = WebState {
            gate: TranslationGate::default(),
            shutdown: CancellationToken::new(),
        };
        let novel_id = "web-dictionary-after-reset";
        let send = |mut command: Value| {
            command["site"] = json!("syosetu");
            command["novelId"] = json!(novel_id);
            let state = &state;
            async move {
                let response = dispatch(state, serde_json::from_value(command).unwrap()).await?;
                let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                Ok::<Value, ApiError>(serde_json::from_slice(&body).unwrap())
            }
        };
        let read = || async {
            send(json!({ "command": "get_novel_character_dictionary" }))
                .await
                .unwrap()
        };
        let save = |target: &str, revision: &Value| {
            send(json!({
                "command": "save_novel_character_dictionary",
                "entries": [{ "source_text": "周", "target_name": target }],
                "resetRevision": revision,
            }))
        };
        let opened = read().await;
        let revision = &opened["resetRevision"];

        // Reset All deleted the work while the page kept it open.
        assert_eq!(save("아마네", revision).await, Ok(json!("refused")));
        assert_eq!(read().await, opened);

        sqlx::query("INSERT INTO novels (site, novel_id, title) VALUES ('syosetu', ?, 'Work')")
            .bind(novel_id)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(save("아마네", revision).await, Ok(json!("saved")));
        assert_eq!(read().await["entries"][0]["target_name"], "아마네");
        assert_eq!(
            save("슈", &json!("another-revision")).await,
            Ok(json!("refused"))
        );

        let maintenance = state.gate.begin(Owner::Maintenance).unwrap();
        assert!(matches!(
            save("슈", revision).await,
            Err((StatusCode::CONFLICT, _))
        ));
        assert_eq!(read().await["entries"][0]["target_name"], "아마네");
        drop(maintenance);

        // A running translation does not block a save.
        let _job = state.gate.begin(Owner::Desktop).unwrap();
        assert_eq!(save("슈", revision).await, Ok(json!("saved")));
        assert_eq!(read().await["entries"][0]["target_name"], "슈");
    }
}
