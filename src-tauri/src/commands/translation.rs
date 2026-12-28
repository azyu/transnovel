use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tauri::{AppHandle, State};

use crate::db::get_pool;
use crate::models::translation::{StreamingTranslationResult, TranslationResult};
use crate::services::background_translation::{
    claim_chapter_revision, is_prefetch_enabled, translate_chapter_in_background, StopMark,
};
use crate::services::chapter_persistence::{
    chapter_for_translation, chapter_translation_texts, extract_chapter_paragraphs,
    is_chapter_completed_with_pool, PersistedChapter,
};
use crate::services::translation_control::{Job, Owner, TranslationEvents, TranslationGate};
use crate::services::translator::{
    emit_translation_stopped, run_until_stop, StreamingTranslationRequest, TokenUsage,
    TranslatorService,
};
use crate::services::work_lease::begin_work;

#[derive(Debug, Serialize, Deserialize)]
pub struct TranslateChapterRequest {
    pub novel_id: String,
    pub chapter_number: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TranslateTextResult {
    pub translated_text: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TranslateParagraphsResult {
    pub translated: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslateParagraphsStreamingRequest {
    pub site: String,
    pub novel_id: String,
    pub paragraphs: Vec<String>,
    pub has_subtitle: Option<bool>,
    pub note: Option<String>,
    pub original_indices: Option<Vec<usize>>,
    pub chapter_number: Option<u32>,
    pub episode_id: Option<String>,
    pub content_hash: Option<String>,
}

/// The completed chapter that a prefetch follows.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletedChapter {
    pub site: String,
    pub novel_id: String,
    pub chapter_number: u32,
    pub episode_id: Option<String>,
}

fn canonical_translation_input(chapter: &PersistedChapter, has_subtitle: bool) -> Vec<String> {
    chapter_translation_texts(
        chapter.title.as_deref().unwrap_or_default(),
        chapter.subtitle.as_deref().unwrap_or_default(),
        has_subtitle,
        extract_chapter_paragraphs(&chapter.original_content),
    )
}

fn validate_indexed_paragraphs(
    paragraphs: &[String],
    original_indices: &[usize],
    canonical: &[String],
) -> Result<(), String> {
    if paragraphs.len() != original_indices.len() {
        return Err("재시도 문단과 원본 색인의 개수가 일치하지 않습니다.".to_string());
    }
    let mut seen = HashSet::with_capacity(original_indices.len());
    for (paragraph, &index) in paragraphs.iter().zip(original_indices) {
        if !seen.insert(index) {
            return Err("재시도 원본 색인에 중복이 있습니다.".to_string());
        }
        let Some(canonical_paragraph) = canonical.get(index) else {
            return Err("재시도 원본 색인이 현재 챕터 범위를 벗어났습니다.".to_string());
        };
        if paragraph != canonical_paragraph {
            return Err("재시도 원문이 현재 챕터 원문과 일치하지 않습니다.".to_string());
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn translate_chapter(
    gate: State<'_, TranslationGate>,
    request: TranslateChapterRequest,
) -> Result<TranslationResult, String> {
    let _job = gate.begin(Owner::Desktop)?;
    let mut translator = TranslatorService::new().await?;
    translator
        .translate_chapter(&request.novel_id, request.chapter_number)
        .await
}

#[tauri::command]
pub async fn translate_text(
    gate: State<'_, TranslationGate>,
    site: String,
    novel_id: String,
    text: String,
    note: Option<String>,
) -> Result<TranslateTextResult, String> {
    let _job = gate.begin(Owner::Desktop)?;
    let mut translator = TranslatorService::new().await?;
    let translated = translator
        .translate_text(&site, &novel_id, &text, note.as_deref())
        .await?;
    Ok(TranslateTextResult {
        translated_text: translated,
    })
}

#[tauri::command]
pub async fn translate_paragraphs(
    gate: State<'_, TranslationGate>,
    site: String,
    novel_id: String,
    paragraphs: Vec<String>,
    has_subtitle: Option<bool>,
    note: Option<String>,
) -> Result<TranslateParagraphsResult, String> {
    let _job = gate.begin(Owner::Desktop)?;
    let mut translator = TranslatorService::new().await?;
    let translated = translator
        .translate_paragraphs(
            &site,
            &novel_id,
            &paragraphs,
            has_subtitle.unwrap_or(true),
            note.as_deref(),
        )
        .await?;
    Ok(TranslateParagraphsResult { translated })
}

#[tauri::command]
pub async fn translate_paragraphs_streaming(
    app: AppHandle,
    gate: State<'_, TranslationGate>,
    request: TranslateParagraphsStreamingRequest,
) -> Result<StreamingTranslationResult, String> {
    let job = gate.begin(Owner::Desktop)?;
    run_streaming_translation(&app, &job, request).await
}

pub(crate) async fn run_streaming_translation(
    events: &impl TranslationEvents,
    job: &Job,
    request: TranslateParagraphsStreamingRequest,
) -> Result<StreamingTranslationResult, String> {
    let has_subtitle = request.has_subtitle.unwrap_or(true);
    let mut chapter_claim = None;
    let (storage_number, canonical_result_length) =
        if let Some(chapter_number) = request.chapter_number {
            let expected_content_hash = request
                .content_hash
                .as_deref()
                .ok_or_else(|| "챕터 원문 버전이 필요합니다.".to_string())?;
            let chapter = chapter_for_translation(
                get_pool()?,
                &request.site,
                &request.novel_id,
                chapter_number,
                request.episode_id.as_deref(),
            )
            .await?
            .ok_or_else(|| "번역할 저장 챕터를 찾을 수 없습니다.".to_string())?;
            if chapter.content_hash != expected_content_hash {
                return Err("챕터 원문이 변경되어 번역을 시작하지 않았습니다.".to_string());
            }
            let canonical = canonical_translation_input(&chapter, has_subtitle);
            if let Some(indices) = request.original_indices.as_deref() {
                validate_indexed_paragraphs(&request.paragraphs, indices, &canonical)?;
            } else if request.paragraphs != canonical {
                return Err("번역 원문이 저장된 챕터 원문과 일치하지 않습니다.".to_string());
            }
            // A prefetch may be translating this chapter right now. Its result lands in
            // the cache, so wait for it instead of paying for the same paragraphs twice.
            // A retry of failed paragraphs skips the cache and only waits for its turn.
            // This job holds the gate while it waits, so no other job can clear its Stop.
            // The task that held the chapter can have stored a newer source of it, so the
            // revision is checked again after the wait.
            chapter_claim = claim_chapter_revision(
                get_pool()?,
                &request.site,
                &request.novel_id,
                chapter_number,
                request.episode_id.as_deref(),
                expected_content_hash,
                || job.gate.stopped(),
            )
            .await?;
            if chapter_claim.is_none() {
                // A Stop arrived during the wait. Another task still holds the chapter, so
                // this request ends here: it reads and stores nothing.
                emit_translation_stopped(events, request.paragraphs.len(), &TokenUsage::default());
                return Ok(StreamingTranslationResult {
                    translated: vec![String::new(); canonical.len()],
                    success: false,
                });
            }
            (Some(chapter.chapter_number), Some(canonical.len()))
        } else {
            if request.content_hash.is_some()
                || request.original_indices.is_some()
                || request.episode_id.is_some()
            {
                return Err(
                    "챕터 문맥 없는 번역에는 원문 버전이나 재시도 색인을 사용할 수 없습니다."
                        .to_string(),
                );
            }
            (None, None)
        };

    let Some(mut translator) = run_until_stop(&job.gate, TranslatorService::new()).await? else {
        let total = request.paragraphs.len();
        emit_translation_stopped(events, total, &TokenUsage::default());
        return Ok(StreamingTranslationResult {
            translated: vec![String::new(); canonical_result_length.unwrap_or(total)],
            success: false,
        });
    };
    let result = translator
        .translate_paragraphs_streaming(
            StreamingTranslationRequest {
                site: &request.site,
                novel_id: &request.novel_id,
                paragraphs: &request.paragraphs,
                has_subtitle,
                note: request.note.as_deref(),
                original_indices: request.original_indices,
                chapter_number: storage_number,
                content_hash: request.content_hash.as_deref(),
                canonical_result_length,
            },
            events,
            &job.gate,
        )
        .await;
    drop(chapter_claim);
    result
}

/// Translates the chapter at `url` in the background so that opening it later is served
/// from the cache. Returns `true` when the chapter is now stored as a completed chapter.
/// Returns `false` without doing anything when the prefetch toggle is off, or when `after`
/// is no longer marked as completed: a cache clear can have deleted its marker since the
/// frontend read it.
#[tauri::command]
pub async fn prefetch_chapter_translation(
    url: String,
    after: CompletedChapter,
) -> Result<bool, String> {
    // Taken first: a Stop while the setting is read must end this prefetch too. This
    // waits while stored translations are deleted, so the setting is read after a reset.
    let requested = StopMark::now().await;
    let pool = get_pool()?;
    // Held to the end, so that a reset by another instance of the app does not run between
    // the checks below and the writes. A reset by this one ends the prefetch first.
    let _work = begin_work(pool).await?;
    if !is_prefetch_enabled().await? {
        return Ok(false);
    }
    // Read after the mark: a deletion that comes later ends this prefetch.
    let Some(finished) = chapter_for_translation(
        pool,
        &after.site,
        &after.novel_id,
        after.chapter_number,
        after.episode_id.as_deref(),
    )
    .await?
    else {
        return Ok(false);
    };
    if !is_chapter_completed_with_pool(pool, &after.site, &after.novel_id, finished.chapter_number)
        .await?
    {
        return Ok(false);
    }
    translate_chapter_in_background(&url, requested).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_retry_rejects_mismatched_duplicate_and_out_of_range_indices() {
        let canonical = vec!["제목".to_string(), "첫".to_string(), "둘".to_string()];

        assert!(validate_indexed_paragraphs(&["첫".to_string()], &[1, 2], &canonical,).is_err());
        assert!(validate_indexed_paragraphs(
            &["첫".to_string(), "첫".to_string()],
            &[1, 1],
            &canonical,
        )
        .is_err());
        assert!(
            validate_indexed_paragraphs(&["첫".to_string()], &[usize::MAX], &canonical,).is_err()
        );
    }

    #[test]
    fn indexed_retry_rejects_text_that_does_not_match_the_canonical_revision() {
        let canonical = vec!["제목".to_string(), "첫".to_string(), "둘".to_string()];
        assert!(
            validate_indexed_paragraphs(&["변조된 원문".to_string()], &[1], &canonical,).is_err()
        );
        validate_indexed_paragraphs(&["둘".to_string()], &[2], &canonical)
            .expect("matching canonical paragraph");
    }
}
