use async_trait::async_trait;
use regex::Regex;
use scraper::{Html, Selector};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::LazyLock;

use super::{fetch_html, NovelParser, ParsedUrl};
use crate::models::novel::{ChapterContent, ChapterInfo, SeriesInfo};

static WORK_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https?://kakuyomu\.jp/works/([0-9]+)(?:/episodes/([0-9]+))?/?(?:[?#].*)?$")
        .expect("static Kakuyomu URL pattern")
});

pub(crate) fn episode_id<'a>(url: &'a str, novel_id: &str) -> Option<&'a str> {
    let caps = WORK_URL.captures(url)?;
    if caps.get(1)?.as_str() != novel_id {
        return None;
    }
    Some(caps.get(2)?.as_str())
}

pub struct KakuyomuParser;

impl KakuyomuParser {
    pub fn new() -> Self {
        Self
    }

    pub fn parse_url_static(url: &str) -> Option<ParsedUrl> {
        let caps = WORK_URL.captures(url)?;

        Some(ParsedUrl {
            site: "kakuyomu".to_string(),
            novel_id: caps.get(1)?.as_str().to_string(),
            chapter: caps.get(2).and_then(|m| m.as_str().parse().ok()),
        })
    }

    fn extract_next_data_json(html: &str) -> Result<Value, String> {
        let pattern =
            Regex::new(r#"<script id="__NEXT_DATA__" type="application/json">(.*?)</script>"#)
                .map_err(|e| e.to_string())?;

        let payload = pattern
            .captures(html)
            .and_then(|captures| captures.get(1))
            .map(|matched| matched.as_str())
            .ok_or("Kakuyomu 작품 정보를 찾을 수 없습니다.")?;

        serde_json::from_str(payload).map_err(|e| format!("Kakuyomu 작품 정보 파싱 실패: {e}"))
    }

    fn get_apollo_state(next_data: &Value) -> Result<&serde_json::Map<String, Value>, String> {
        next_data
            .get("props")
            .and_then(Value::as_object)
            .and_then(|props| props.get("pageProps"))
            .and_then(Value::as_object)
            .and_then(|page_props| page_props.get("__APOLLO_STATE__"))
            .and_then(Value::as_object)
            .ok_or("Kakuyomu 작품 데이터가 비어 있습니다.".to_string())
    }

    fn build_series_info_from_apollo_state(
        novel_id: &str,
        apollo_state: &serde_json::Map<String, Value>,
    ) -> Result<SeriesInfo, String> {
        let work_key = format!("Work:{novel_id}");
        let work = apollo_state
            .get(&work_key)
            .and_then(Value::as_object)
            .ok_or("Kakuyomu 작품 정보를 찾을 수 없습니다.".to_string())?;

        let title = work
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(novel_id)
            .to_string();

        let author = work
            .get("author")
            .and_then(Value::as_object)
            .and_then(|author_ref| author_ref.get("__ref"))
            .and_then(Value::as_str)
            .and_then(|ref_key| apollo_state.get(ref_key))
            .and_then(Value::as_object)
            .and_then(|author_object| {
                author_object
                    .get("activityName")
                    .and_then(Value::as_str)
                    .or_else(|| author_object.get("name").and_then(Value::as_str))
            })
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string);

        let table_of_contents = work
            .get("tableOfContentsV2")
            .and_then(Value::as_array)
            .ok_or_else(|| "Kakuyomu 목차 데이터가 없습니다.".to_string())?;
        let mut chapters = Vec::new();
        let mut episode_ids = HashSet::new();

        for chapter_entry in table_of_contents {
            let chapter_ref = chapter_entry
                .as_object()
                .and_then(|entry| entry.get("__ref"))
                .and_then(Value::as_str)
                .ok_or_else(|| "Kakuyomu 목차 참조가 올바르지 않습니다.".to_string())?;
            let episode_unions = apollo_state
                .get(chapter_ref)
                .and_then(Value::as_object)
                .and_then(|entry| entry.get("episodeUnions"))
                .and_then(Value::as_array)
                .ok_or_else(|| "Kakuyomu 목차의 에피소드 목록을 확인할 수 없습니다.".to_string())?;

            for episode_union in episode_unions {
                let episode_ref = episode_union
                    .as_object()
                    .and_then(|entry| entry.get("__ref"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Kakuyomu 에피소드 참조가 올바르지 않습니다.".to_string())?;
                let episode = apollo_state
                    .get(episode_ref)
                    .and_then(Value::as_object)
                    .ok_or_else(|| "Kakuyomu 에피소드 데이터를 확인할 수 없습니다.".to_string())?;
                let episode_id = episode
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| episode_ref.trim_start_matches("Episode:"));
                if episode_id.is_empty()
                    || !episode_id.bytes().all(|byte| byte.is_ascii_digit())
                    || !episode_ids.insert(episode_id.to_string())
                {
                    return Err(
                        "Kakuyomu 목차에 중복되거나 잘못된 에피소드 ID가 있습니다.".to_string()
                    );
                }

                let episode_title = episode
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(ToString::to_string);
                let chapter_number = u32::try_from(chapters.len() + 1)
                    .map_err(|_| "Kakuyomu 챕터 수가 너무 많습니다.".to_string())?;
                chapters.push(ChapterInfo {
                    number: chapter_number,
                    url: format!("https://kakuyomu.jp/works/{novel_id}/episodes/{episode_id}"),
                    title: episode_title,
                    status: "pending".to_string(),
                    published_at: None,
                    revised_at: None,
                });
            }
        }

        if chapters.is_empty() {
            return Err("Kakuyomu 목차에 에피소드가 없습니다.".to_string());
        }

        Ok(SeriesInfo {
            site: "kakuyomu".to_string(),
            novel_id: novel_id.to_string(),
            title,
            author,
            total_chapters: chapters.len() as u32,
            chapters,
        })
    }
}

#[async_trait]
impl NovelParser for KakuyomuParser {
    fn matches_url(&self, url: &str) -> bool {
        WORK_URL.is_match(url)
    }

    async fn get_chapter(&self, url: &str) -> Result<ChapterContent, String> {
        let html = fetch_html(url).await?;
        let document = Html::parse_document(&html);

        let content_selector = Selector::parse(".widget-episodeBody").unwrap();
        let content = document
            .select(&content_selector)
            .next()
            .map(|el| el.inner_html())
            .ok_or("본문을 찾을 수 없습니다.")?;

        let title_selector = Selector::parse(".widget-episodeTitle").unwrap();
        let subtitle = document
            .select(&title_selector)
            .next()
            .map(|el| el.text().collect::<String>().trim().to_string());

        let prev_selector = Selector::parse("#contentMain-readPreviousEpisode").unwrap();
        let prev_url = document
            .select(&prev_selector)
            .next()
            .and_then(|el| el.value().attr("href"))
            .map(|href| {
                let clean_href = href.split('#').next().unwrap_or(href);
                format!("https://kakuyomu.jp{}", clean_href)
            });

        let next_selector = Selector::parse("#contentMain-readNextEpisode").unwrap();
        let next_url = document
            .select(&next_selector)
            .next()
            .and_then(|el| el.value().attr("href"))
            .map(|href| format!("https://kakuyomu.jp{}", href));

        let novel_title_selector = Selector::parse("#contentMain-header-workTitle").unwrap();
        let novel_title = document
            .select(&novel_title_selector)
            .next()
            .map(|el| el.text().collect::<String>().trim().to_string());

        let chapter_number = subtitle.as_ref().and_then(|s| {
            let re = Regex::new(r"第(\d+)話").ok()?;
            re.captures(s)?.get(1)?.as_str().parse::<u32>().ok()
        });

        Ok(ChapterContent {
            title: None,
            subtitle,
            content,
            author_note: None,
            prev_url,
            next_url,
            novel_title,
            chapter_number,
        })
    }

    async fn get_series_info(&self, url: &str) -> Result<SeriesInfo, String> {
        let parsed = Self::parse_url_static(url).ok_or("URL 파싱 실패")?;
        let index_url = format!("https://kakuyomu.jp/works/{}", parsed.novel_id);

        let html = fetch_html(&index_url).await?;
        let next_data = Self::extract_next_data_json(&html)?;
        let apollo_state = Self::get_apollo_state(&next_data)?;
        Self::build_series_info_from_apollo_state(&parsed.novel_id, apollo_state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn episode_identity_requires_a_complete_same_work_url_and_keeps_all_digits() {
        let id = "99999999999999999999";
        let url = format!("https://kakuyomu.jp/works/42/episodes/{id}/?ref=list#part");
        assert_eq!(episode_id(&url, "42"), Some(id));
        assert_eq!(episode_id(&url, "43"), None);
        for invalid in [
            "https://kakuyomu.jp/works/42?next=/episodes/1",
            "https://example.org/https://kakuyomu.jp/works/42/episodes/1",
            "https://kakuyomu.jp/works/42/episodes/123abc",
            "https://kakuyomu.jp/works/42/episodes/1/extra",
        ] {
            assert_eq!(episode_id(invalid, "42"), None);
        }
    }

    #[test]
    fn test_parse_url_with_episode() {
        let url = "https://kakuyomu.jp/works/16816452220096911498/episodes/123456789";
        let parsed = KakuyomuParser::parse_url_static(url).unwrap();
        assert_eq!(parsed.site, "kakuyomu");
        assert_eq!(parsed.novel_id, "16816452220096911498");
        assert_eq!(parsed.chapter, Some(123456789));
    }

    #[test]
    fn test_parse_url_series_only() {
        let url = "https://kakuyomu.jp/works/16816452220096911498";
        let parsed = KakuyomuParser::parse_url_static(url).unwrap();
        assert_eq!(parsed.site, "kakuyomu");
        assert_eq!(parsed.novel_id, "16816452220096911498");
        assert_eq!(parsed.chapter, None);
    }

    #[test]
    fn test_parse_url_with_trailing_slash() {
        let url = "https://kakuyomu.jp/works/16816452220096911498/";
        let parsed = KakuyomuParser::parse_url_static(url).unwrap();
        assert_eq!(parsed.novel_id, "16816452220096911498");
        assert_eq!(parsed.chapter, None);
    }

    #[test]
    fn test_matches_url_valid() {
        let parser = KakuyomuParser::new();
        assert!(parser.matches_url("https://kakuyomu.jp/works/1234567890"));
        assert!(parser.matches_url("https://kakuyomu.jp/works/1234567890/episodes/987654321"));
        assert!(parser.matches_url("http://kakuyomu.jp/works/1234567890"));
    }

    #[test]
    fn test_matches_url_invalid() {
        let parser = KakuyomuParser::new();
        assert!(!parser.matches_url("https://ncode.syosetu.com/n4029bs/1/"));
        assert!(!parser.matches_url("https://syosetu.org/novel/12345/1.html"));
        assert!(!parser.matches_url("https://kakuyomu.jp/users/12345"));
    }

    #[test]
    fn test_parse_url_short_id() {
        let url = "https://kakuyomu.jp/works/123/episodes/456";
        let parsed = KakuyomuParser::parse_url_static(url).unwrap();
        assert_eq!(parsed.novel_id, "123");
        assert_eq!(parsed.chapter, Some(456));
    }

    #[test]
    fn test_parse_url_large_episode_id_overflow_returns_none() {
        let url = "https://kakuyomu.jp/works/123/episodes/99999999999999999999";
        let parsed = KakuyomuParser::parse_url_static(url).unwrap();
        assert_eq!(parsed.novel_id, "123");
        assert_eq!(parsed.chapter, None);
    }

    #[test]
    fn extracts_next_data_payload() {
        let json = KakuyomuParser::extract_next_data_json(
            r#"<html><body><script id="__NEXT_DATA__" type="application/json">{"props":{"pageProps":{"__APOLLO_STATE__":{"Work:123":{"title":"작품"}}}}}</script></body></html>"#,
        )
        .expect("next data json");

        assert_eq!(
            json["props"]["pageProps"]["__APOLLO_STATE__"]["Work:123"]["title"],
            "작품"
        );
    }

    #[test]
    fn builds_series_info_from_apollo_state() {
        let next_data = serde_json::json!({
            "props": {
                "pageProps": {
                    "__APOLLO_STATE__": {
                        "Work:822139846571948770": {
                            "title": "카쿠요무 작품",
                            "author": { "__ref": "UserAccount:1" },
                            "tableOfContentsV2": [
                                { "__ref": "TableOfContentsChapter:10" },
                                { "__ref": "TableOfContentsChapter:11" }
                            ]
                        },
                        "UserAccount:1": {
                            "activityName": "작가명"
                        },
                        "TableOfContentsChapter:10": {
                            "episodeUnions": [
                                { "__ref": "Episode:100" },
                                { "__ref": "Episode:101" }
                            ]
                        },
                        "TableOfContentsChapter:11": {
                            "episodeUnions": [
                                { "__ref": "Episode:102" }
                            ]
                        },
                        "Episode:100": {
                            "id": "100",
                            "title": "첫 화"
                        },
                        "Episode:101": {
                            "id": "101",
                            "title": "둘째 화"
                        },
                        "Episode:102": {
                            "id": "102",
                            "title": "셋째 화"
                        }
                    }
                }
            }
        });

        let apollo_state = KakuyomuParser::get_apollo_state(&next_data).expect("apollo state");
        let series =
            KakuyomuParser::build_series_info_from_apollo_state("822139846571948770", apollo_state)
                .expect("series info");

        assert_eq!(series.site, "kakuyomu");
        assert_eq!(series.title, "카쿠요무 작품");
        assert_eq!(series.author.as_deref(), Some("작가명"));
        assert_eq!(series.total_chapters, 3);
        assert_eq!(series.chapters[0].number, 1);
        assert_eq!(
            series.chapters[0].url,
            "https://kakuyomu.jp/works/822139846571948770/episodes/100"
        );
        assert_eq!(series.chapters[2].title.as_deref(), Some("셋째 화"));
    }

    #[test]
    fn rejects_incomplete_apollo_episode_references() {
        let apollo_state = serde_json::json!({
            "Work:123": {
                "title": "작품",
                "tableOfContentsV2": [{ "__ref": "TableOfContentsChapter:1" }]
            },
            "TableOfContentsChapter:1": {
                "episodeUnions": [{ "__ref": "Episode:missing" }]
            }
        });

        let error = KakuyomuParser::build_series_info_from_apollo_state(
            "123",
            apollo_state.as_object().expect("apollo object"),
        )
        .expect_err("missing episode data must fail");
        assert!(error.contains("에피소드 데이터"));
    }

    #[test]
    fn rejects_duplicate_apollo_episode_ids() {
        let apollo_state = serde_json::json!({
            "Work:123": {
                "title": "작품",
                "tableOfContentsV2": [{ "__ref": "TableOfContentsChapter:1" }]
            },
            "TableOfContentsChapter:1": {
                "episodeUnions": [
                    { "__ref": "Episode:1" },
                    { "__ref": "Episode:2" }
                ]
            },
            "Episode:1": { "id": "10", "title": "첫 화" },
            "Episode:2": { "id": "10", "title": "둘째 화" }
        });

        let error = KakuyomuParser::build_series_info_from_apollo_state(
            "123",
            apollo_state.as_object().expect("apollo object"),
        )
        .expect_err("duplicate episode ID must fail");
        assert!(error.contains("중복"));
    }
}
