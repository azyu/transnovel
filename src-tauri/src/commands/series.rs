use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::collections::HashSet;
use tauri::{AppHandle, State};

use crate::db::get_pool;
use crate::models::novel::TranslationProgress;
use crate::parsers::get_parser_for_url;
use crate::services::background_translation::{claim_unfinished_chapter, stop_job};
use crate::services::chapter_persistence::{
    extract_chapter_paragraphs as extract_paragraphs, persist_translations,
    stored_chapter_revisions, upsert_chapter, ChapterUpsert, TranslationCompletion,
    TranslationPersistenceContext, TranslationWrite, TranslationWriteMode,
};
use crate::services::novel_metadata::upsert_novel_metadata;
use crate::services::translation_control::{
    Control, Job, Owner, TranslationEvents, TranslationGate,
};
use crate::services::translator::{run_until_stop, TranslatorService};

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchTranslateRequest {
    pub novel_id: String,
    pub site: String,
    pub start_chapter: u32,
    pub end_chapter: u32,
    pub base_url: String,
}

#[tauri::command]
pub async fn start_batch_translation(
    app: AppHandle,
    gate: State<'_, TranslationGate>,
    request: BatchTranslateRequest,
) -> Result<(), String> {
    let job = gate.begin(Owner::Desktop)?;
    run_batch_translation(&app, &job, request).await
}

pub(crate) async fn run_batch_translation(
    events: &impl TranslationEvents,
    job: &Job,
    request: BatchTranslateRequest,
) -> Result<(), String> {
    if request.end_chapter < request.start_chapter {
        return Err("종료 챕터는 시작 챕터보다 크거나 같아야 합니다.".to_string());
    }

    if request.site == "kakuyomu" {
        return Err(
            "Kakuyomu는 현재 배치 번역을 지원하지 않습니다. 개별 챕터 번역을 이용해주세요."
                .to_string(),
        );
    }

    let mut failed_count = 0;
    let batch = translate_batch_chapters(events, job, &request, &mut failed_count);
    let stopped = run_until_stop(&job.gate, batch).await?.is_none() || job.gate.stopped();
    events.emit(
        "batch-translation-complete",
        serde_json::json!({
            "novel_id": request.novel_id,
            "success": failed_count == 0 && !stopped,
            "failed_count": failed_count,
            "stopped": stopped,
        }),
    )
}

async fn translate_batch_chapters(
    events: &impl TranslationEvents,
    job: &Job,
    request: &BatchTranslateRequest,
    failed_count: &mut u32,
) -> Result<(), String> {
    let completed: HashSet<u32> = get_completed_chapters_internal(&request.site, &request.novel_id)
        .await?
        .into_iter()
        .map(|n| n as u32)
        .collect();

    let chapters_to_translate: Vec<u32> = (request.start_chapter..=request.end_chapter)
        .filter(|n| !completed.contains(n))
        .collect();
    let total_chapters = chapters_to_translate.len() as u32;

    if total_chapters == 0 {
        return Ok(());
    }

    let mut translator = TranslatorService::new().await?;
    for chapter_num in chapters_to_translate {
        while job.gate.paused() {
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }

        if job.gate.stopped() {
            break;
        }

        events.emit(
            "translation-progress",
            TranslationProgress {
                current_chapter: chapter_num,
                total_chapters,
                chapter_title: format!("제{}화", chapter_num),
                status: "translating".to_string(),
                error_message: None,
            },
        )?;

        let chapter_url = build_chapter_url(
            &request.base_url,
            &request.site,
            &request.novel_id,
            chapter_num,
        );

        let chapter = translate_single_chapter(
            job,
            &mut translator,
            &request.novel_id,
            chapter_num,
            &chapter_url,
        );
        match chapter.await {
            _ if job.gate.stopped() => break,
            Ok(_) => {
                events.emit(
                    "chapter-completed",
                    serde_json::json!({
                        "chapter": chapter_num,
                        "novel_id": request.novel_id
                    }),
                )?;
            }
            Err(error) => {
                *failed_count += 1;
                events.emit(
                    "translation-error",
                    serde_json::json!({
                        "error_type": "batch_chapter_error",
                        "title": "챕터 번역 실패",
                        "message": error,
                        "chapter": chapter_num,
                    }),
                )?;
            }
        }
    }

    Ok(())
}

async fn translate_single_chapter(
    job: &Job,
    translator: &mut TranslatorService,
    novel_id: &str,
    chapter_number: u32,
    url: &str,
) -> Result<Vec<String>, String> {
    let parser = get_parser_for_url(url).ok_or("지원하지 않는 사이트입니다.")?;
    let parsed = crate::parsers::ParsedUrl::from_url(url).ok_or("지원하지 않는 URL 형식입니다.")?;
    let before_fetch = stored_chapter_revisions(&parsed.site, novel_id).await?;
    let content = parser.get_chapter(url).await?;
    let resolved_chapter_number = content.chapter_number.unwrap_or(chapter_number);
    let source = ChapterUpsert {
        site: &parsed.site,
        novel_id,
        chapter_number: resolved_chapter_number,
        chapter_url: url,
        title: content.title.as_deref(),
        subtitle: content.subtitle.as_deref(),
        original_content: &content.content,
    };
    // A prefetch may be translating this chapter right now. Wait for its result instead
    // of paying for the chapter twice.
    let Some(_chapter_claim) =
        claim_unfinished_chapter(get_pool()?, source, &before_fetch, || job.gate.stopped()).await?
    else {
        return Ok(Vec::new());
    };
    upsert_novel_metadata(
        &parsed.site,
        novel_id,
        content.novel_title.as_deref(),
        None,
        None,
    )
    .await?;
    let persisted_chapter = upsert_chapter(source).await?;

    if job.gate.stopped() {
        return Ok(Vec::new());
    }

    let paragraphs = extract_paragraphs(&content.content);
    if paragraphs.is_empty() {
        persist_translations(
            TranslationPersistenceContext {
                site: &parsed.site,
                novel_id,
                chapter_number: resolved_chapter_number,
                expected_content_hash: &persisted_chapter.content_hash,
                model_used: translator.model_name(),
                completion: TranslationCompletion::MarkIfComplete,
            },
            TranslationWriteMode::Full { body_length: 0 },
            &[],
        )
        .await?;
        return Ok(vec![]);
    }

    let translated = translator
        .translate_paragraphs(&parsed.site, novel_id, &paragraphs, true, None)
        .await?;
    ensure_complete_batch_translation(&paragraphs, &translated)?;
    if job.gate.stopped() {
        return Ok(Vec::new());
    }
    let writes = paragraphs
        .iter()
        .zip(&translated)
        .enumerate()
        .map(|(paragraph_index, (original_text, translated_text))| {
            TranslationWrite::success(paragraph_index, original_text, translated_text)
        })
        .collect::<Vec<_>>();
    persist_translations(
        TranslationPersistenceContext {
            site: &parsed.site,
            novel_id,
            chapter_number: resolved_chapter_number,
            expected_content_hash: &persisted_chapter.content_hash,
            model_used: translator.model_name(),
            completion: TranslationCompletion::MarkIfComplete,
        },
        TranslationWriteMode::Full {
            body_length: paragraphs.len(),
        },
        &writes,
    )
    .await?;

    Ok(translated)
}

fn ensure_complete_batch_translation(
    originals: &[String],
    translated: &[String],
) -> Result<(), String> {
    if originals.len() != translated.len() {
        return Err(format!(
            "번역 결과가 완전하지 않습니다: 요청 {}개, 응답 {}개",
            originals.len(),
            translated.len()
        ));
    }
    if let Some(index) = translated
        .iter()
        .position(|translation| translation.trim().is_empty())
    {
        return Err(format!(
            "번역 결과가 완전하지 않습니다: {}번째 문단이 비어 있습니다.",
            index + 1
        ));
    }
    Ok(())
}

fn build_chapter_url(base_url: &str, site: &str, novel_id: &str, chapter: u32) -> String {
    match site {
        "syosetu" => format!("https://ncode.syosetu.com/{}/{}/", novel_id, chapter),
        "hameln" => format!("https://syosetu.org/novel/{}/{}.html", novel_id, chapter),
        "kakuyomu" => base_url.to_string(),
        "nocturne" => format!("https://novel18.syosetu.com/{}/{}/", novel_id, chapter),
        _ => base_url.to_string(),
    }
}

#[tauri::command]
pub async fn pause_translation(gate: State<'_, TranslationGate>) -> Result<(), String> {
    gate.control(Owner::Desktop, Control::Pause)
        .map_err(String::from)
}

#[tauri::command]
pub async fn resume_translation(gate: State<'_, TranslationGate>) -> Result<(), String> {
    gate.control(Owner::Desktop, Control::Resume)
        .map_err(String::from)
}

#[tauri::command]
pub async fn stop_translation(gate: State<'_, TranslationGate>) -> Result<(), String> {
    stop_job(&gate, Owner::Desktop).await.map_err(String::from)
}

#[tauri::command]
pub async fn get_translation_progress(
    gate: State<'_, TranslationGate>,
    _novel_id: String,
) -> Result<TranslationProgress, String> {
    Ok(TranslationProgress {
        current_chapter: 0,
        total_chapters: 0,
        chapter_title: String::new(),
        status: if gate.paused() { "paused" } else { "idle" }.to_string(),
        error_message: None,
    })
}

#[tauri::command]
pub async fn get_completed_chapters(site: String, novel_id: String) -> Result<Vec<i32>, String> {
    get_completed_chapters_internal(&site, &novel_id).await
}

async fn get_completed_chapters_internal(site: &str, novel_id: &str) -> Result<Vec<i32>, String> {
    let pool = get_pool()?;
    get_completed_chapters_with_pool(pool, site, novel_id).await
}

async fn get_completed_chapters_with_pool(
    pool: &sqlx::Pool<sqlx::Sqlite>,
    site: &str,
    novel_id: &str,
) -> Result<Vec<i32>, String> {
    let rows = sqlx::query(
        "SELECT chapter_number
         FROM completed_chapters
         WHERE site = ? AND novel_id = ?
         ORDER BY chapter_number",
    )
    .bind(site)
    .bind(novel_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    Ok(rows
        .iter()
        .map(|row| row.get::<i32, _>("chapter_number"))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{sqlite::SqlitePoolOptions, Pool, Sqlite};

    async fn setup_test_pool() -> Pool<Sqlite> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("create sqlite memory pool");
        sqlx::query(include_str!("../db/migrations/001_initial.sql"))
            .execute(&pool)
            .await
            .expect("apply initial migration");
        pool
    }

    #[tokio::test]
    async fn completed_chapters_are_isolated_by_site() {
        let pool = setup_test_pool().await;
        sqlx::query(
            "INSERT INTO completed_chapters
                (site, novel_id, chapter_number, paragraph_count)
             VALUES (?, ?, ?, ?)",
        )
        .bind("syosetu")
        .bind("shared-id")
        .bind(1_i64)
        .bind(10_i64)
        .execute(&pool)
        .await
        .expect("insert syosetu completion");

        sqlx::query(
            "INSERT INTO completed_chapters
                (site, novel_id, chapter_number, paragraph_count)
             VALUES (?, ?, ?, ?)",
        )
        .bind("nocturne")
        .bind("shared-id")
        .bind(2_i64)
        .bind(12_i64)
        .execute(&pool)
        .await
        .expect("insert nocturne completion");

        assert_eq!(
            get_completed_chapters_with_pool(&pool, "syosetu", "shared-id")
                .await
                .expect("read syosetu completions"),
            vec![1]
        );
        assert_eq!(
            get_completed_chapters_with_pool(&pool, "nocturne", "shared-id")
                .await
                .expect("read nocturne completions"),
            vec![2]
        );
    }

    #[test]
    fn incomplete_batch_translation_is_rejected() {
        assert!(ensure_complete_batch_translation(
            &["첫 문단".to_string(), "둘째 문단".to_string()],
            &["첫 번역".to_string()],
        )
        .is_err());
        assert!(ensure_complete_batch_translation(
            &["첫 문단".to_string(), "둘째 문단".to_string()],
            &["첫 번역".to_string(), String::new()],
        )
        .is_err());
    }

    #[test]
    fn complete_batch_translation_is_accepted() {
        ensure_complete_batch_translation(
            &["첫 문단".to_string(), "둘째 문단".to_string()],
            &["첫 번역".to_string(), "둘째 번역".to_string()],
        )
        .expect("all paragraphs translated");
    }

    #[test]
    fn batch_uses_the_same_empty_paragraph_grouping_as_interactive_parsing() {
        assert_eq!(
            extract_paragraphs(
                r#"<p>一段落目。</p>
<p>一段落目の続き。</p>
<p><br></p>
<p>二段落目。</p>"#,
            ),
            vec![
                "一段落目。\n一段落目の続き。".to_string(),
                "二段落目。".to_string(),
            ]
        );
    }
}
