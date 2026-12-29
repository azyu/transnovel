use serde::{Deserialize, Serialize};
use sqlx::{Pool, Sqlite, SqliteConnection};

use crate::commands::settings::{current_reset_revision, API_LOG_FENCE_KEY};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct CharacterDictionaryEntry {
    pub source_text: String,
    #[serde(default)]
    pub reading: Option<String>,
    pub target_name: String,
    #[serde(default)]
    pub note: Option<String>,
}

/// The dictionary of a work with the reset revision of the same read. A save sends the revision
/// back, so an edit of a dictionary that a reset deleted is refused.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NovelCharacterDictionary {
    pub entries: Vec<CharacterDictionaryEntry>,
    pub reset_revision: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SaveDictionaryOutcome {
    Saved,
    /// Nothing changed: Reset All ran after the dictionary was read, or the work is not stored.
    Refused,
}

pub async fn get_novel_character_dictionary(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
) -> Result<NovelCharacterDictionary, String> {
    // One statement reads one snapshot, so a reset cannot fall between the two values.
    let (entries_json, reset_revision): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT
           (SELECT entries_json FROM novel_character_dictionary WHERE site = ? AND novel_id = ?),
           (SELECT value FROM settings WHERE key = ?)",
    )
    .bind(site)
    .bind(novel_id)
    .bind(API_LOG_FENCE_KEY)
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;

    let entries = match entries_json {
        Some(json) => normalize_entries(serde_json::from_str(&json).map_err(|e| e.to_string())?),
        None => vec![],
    };
    Ok(NovelCharacterDictionary {
        entries,
        reset_revision,
    })
}

/// Saves the dictionary only when no reset ran since the read that returned `reset_revision` and
/// the work is stored. The checks and the write are one transaction, so a reset of another app
/// instance cannot run between them.
pub async fn save_novel_character_dictionary(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
    entries: &[CharacterDictionaryEntry],
    reset_revision: Option<&str>,
) -> Result<SaveDictionaryOutcome, String> {
    let mut transaction = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    let is_stored: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM novels WHERE site = ? AND novel_id = ?)")
            .bind(site)
            .bind(novel_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(|e| e.to_string())?;
    if !is_stored || current_reset_revision(&mut transaction).await?.as_deref() != reset_revision {
        return Ok(SaveDictionaryOutcome::Refused);
    }
    write_entries(&mut transaction, site, novel_id, entries).await?;
    transaction.commit().await.map_err(|e| e.to_string())?;
    Ok(SaveDictionaryOutcome::Saved)
}

async fn write_entries(
    connection: &mut SqliteConnection,
    site: &str,
    novel_id: &str,
    entries: &[CharacterDictionaryEntry],
) -> Result<(), String> {
    let normalized = normalize_entries(entries.to_vec());

    if normalized.is_empty() {
        sqlx::query("DELETE FROM novel_character_dictionary WHERE site = ? AND novel_id = ?")
            .bind(site)
            .bind(novel_id)
            .execute(&mut *connection)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }

    let entries_json = serde_json::to_string(&normalized).map_err(|e| e.to_string())?;

    sqlx::query(
        "INSERT INTO novel_character_dictionary (site, novel_id, entries_json, updated_at)
         VALUES (?, ?, ?, CURRENT_TIMESTAMP)
         ON CONFLICT(site, novel_id) DO UPDATE SET
           entries_json = excluded.entries_json,
           updated_at = CURRENT_TIMESTAMP",
    )
    .bind(site)
    .bind(novel_id)
    .bind(entries_json)
    .execute(connection)
    .await
    .map_err(|e| e.to_string())?;

    Ok(())
}

pub fn format_character_dictionary_note(entries: &[CharacterDictionaryEntry]) -> String {
    let normalized = normalize_entries(entries.to_vec());
    if normalized.is_empty() {
        return String::new();
    }

    let lines = normalized
        .iter()
        .map(|entry| {
            let mut line = format!("- {} => {}", entry.source_text, entry.target_name);
            if let Some(reading) = entry.reading.as_deref().filter(|v| !v.is_empty()) {
                line.push_str(&format!(" | 읽기: {}", reading));
            }
            if let Some(note) = entry.note.as_deref().filter(|v| !v.is_empty()) {
                line.push_str(&format!(" | 메모: {}", note));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "## 작품별 사용자 정의 고유명사 사전\n아래 표기를 번역 전반에서 우선 적용하세요.\n{}",
        lines
    )
}

fn normalize_entries(entries: Vec<CharacterDictionaryEntry>) -> Vec<CharacterDictionaryEntry> {
    entries
        .into_iter()
        .filter_map(|entry| {
            let source_text = entry.source_text.trim().to_string();
            let target_name = entry.target_name.trim().to_string();
            if source_text.is_empty() || target_name.is_empty() {
                return None;
            }

            let reading = entry
                .reading
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            let note = entry
                .note
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());

            Some(CharacterDictionaryEntry {
                source_text,
                reading,
                target_name,
                note,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_character_dictionary_note() {
        let note = format_character_dictionary_note(&[CharacterDictionaryEntry {
            source_text: "周".to_string(),
            reading: Some("あまね".to_string()),
            target_name: "아마네".to_string(),
            note: Some("주인공".to_string()),
        }]);

        assert!(note.contains("작품별 사용자 정의 고유명사 사전"));
        assert!(note.contains("周 => 아마네"));
        assert!(note.contains("읽기: あまね"));
        assert!(note.contains("메모: 주인공"));
    }

    #[test]
    fn test_normalize_entries_filters_invalid_rows() {
        let normalized = normalize_entries(vec![
            CharacterDictionaryEntry {
                source_text: " 周 ".to_string(),
                reading: Some(" あまね ".to_string()),
                target_name: " 아마네 ".to_string(),
                note: Some(" ".to_string()),
            },
            CharacterDictionaryEntry {
                source_text: "".to_string(),
                reading: None,
                target_name: "누락".to_string(),
                note: None,
            },
        ]);

        assert_eq!(normalized.len(), 1);
        assert_eq!(normalized[0].source_text, "周");
        assert_eq!(normalized[0].reading.as_deref(), Some("あまね"));
        assert_eq!(normalized[0].target_name, "아마네");
        assert_eq!(normalized[0].note, None);
    }

    fn entry(target_name: &str) -> CharacterDictionaryEntry {
        CharacterDictionaryEntry {
            source_text: "周".to_string(),
            target_name: target_name.to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_save_is_refused_after_a_reset_in_another_instance() {
        use crate::commands::settings::{reset_all_with_pool, ResetAllOutcome};
        use crate::db::open_test_database;
        use crate::services::credential_store::fake::FakeStore;
        use crate::services::novel_metadata::upsert_novel_metadata_with_pool;

        const SITE: &str = "syosetu";
        const WORK: &str = "n177";
        let dir = std::env::temp_dir().join(format!("transnovel-177-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        let editor = open_test_database(&url).await;
        let other = open_test_database(&url).await;
        let open_work = || upsert_novel_metadata_with_pool(&other, SITE, WORK, None, None, None);
        let read = || get_novel_character_dictionary(&editor, SITE, WORK);

        open_work().await.unwrap();
        // The second round resets a database that already has a reset revision.
        for round in ["first", "second"] {
            let before = read().await.unwrap();
            assert_eq!(before.entries, []);
            let save = |entries: Vec<CharacterDictionaryEntry>, revision: Option<String>| {
                let editor = &editor;
                async move {
                    save_novel_character_dictionary(
                        editor,
                        SITE,
                        WORK,
                        &entries,
                        revision.as_deref(),
                    )
                    .await
                    .unwrap()
                }
            };
            assert_eq!(
                save(vec![entry("아마네")], before.reset_revision.clone()).await,
                SaveDictionaryOutcome::Saved,
                "{round}"
            );
            assert_eq!(read().await.unwrap().entries, [entry("아마네")]);

            assert_eq!(
                reset_all_with_pool(&FakeStore::default(), &other).await,
                Ok(ResetAllOutcome::Completed)
            );
            let after = read().await.unwrap();
            assert_eq!(after.entries, []);
            for revision in [&before.reset_revision, &after.reset_revision] {
                assert_eq!(
                    save(vec![entry("옛 이름")], revision.clone()).await,
                    SaveDictionaryOutcome::Refused,
                    "{round}: the work is not stored"
                );
            }
            assert_eq!(read().await.unwrap().entries, []);

            open_work().await.unwrap();
            assert_eq!(
                save(vec![entry("새 이름")], after.reset_revision.clone()).await,
                SaveDictionaryOutcome::Saved,
                "{round}"
            );
            for stale in [vec![entry("옛 이름")], vec![]] {
                assert_eq!(
                    save(stale, before.reset_revision.clone()).await,
                    SaveDictionaryOutcome::Refused,
                    "{round}: the work was opened again"
                );
            }
            assert_eq!(read().await.unwrap().entries, [entry("새 이름")]);
            assert_eq!(
                save(vec![], after.reset_revision).await,
                SaveDictionaryOutcome::Saved
            );
        }

        editor.close().await;
        other.close().await;
        std::fs::remove_dir_all(dir).expect("remove temp dir");
    }
}
