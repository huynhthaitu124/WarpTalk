//! Meeting topic for MT: [`ContextProvider`] backed by `translationRoom:{roomId}:context`,
//! `{"title": "...", "description": "..."|null}`, which the api writes next to the room's
//! workspace key whenever it publishes the room's routes (`apps/api/src/wiring.rs`).
//!
//! The title and description become one context line, so the rolling utterances keep their
//! share of `context_lines`. Titles that say nothing about the topic (empty, a Meet code, the
//! app's placeholder names) are dropped: they would only cost tokens.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Deserialize;
use tracing::warn;
use warptalk_mt::ContextProvider;

use crate::glossary::KvSource;

pub fn room_context_key(room: &str) -> String {
    format!("translationRoom:{room}:context")
}

/// Upper bound of the description part of the line (characters).
const MAX_DESCRIPTION_CHARS: usize = 300;
const MAX_ROOMS: usize = 2_048;

#[derive(Debug, Deserialize)]
struct ContextJson {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

/// A Meet code (`abc-defg-hij`) or a generic name carries no topic.
fn is_placeholder_title(t: &str) -> bool {
    let lower = t.trim().to_lowercase();
    let lower = lower.strip_prefix("meet - ").unwrap_or(&lower);
    if lower.is_empty() {
        return true;
    }
    let meet_code = lower.len() == 12
        && lower.split('-').map(str::len).eq([3, 4, 3])
        && lower.chars().all(|c| c == '-' || c.is_ascii_lowercase());
    meet_code
        || matches!(
            lower,
            "meeting"
                | "external meeting"
                | "untitled"
                | "untitled meeting"
                | "google meet"
                | "zoom meeting"
                | "zoom"
                | "teams"
                | "microsoft teams"
        )
}

fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", s[..i].trim_end()),
        None => s.to_owned(),
    }
}

/// The context line for a stored room context, if it says anything.
pub fn context_line(raw: &str) -> Option<String> {
    let parsed: ContextJson = match serde_json::from_str(raw) {
        Ok(p) => p,
        Err(e) => {
            warn!(error = %e, "ignoring malformed room context");
            return None;
        }
    };
    let title = parsed
        .title
        .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|t| !is_placeholder_title(t));
    let description = parsed
        .description
        .map(|d| d.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|d| !d.is_empty())
        .map(|d| truncate_chars(&d, MAX_DESCRIPTION_CHARS));
    match (title, description) {
        (None, None) => None,
        (Some(t), None) => Some(format!("[Meeting topic, not spoken] {t}")),
        (None, Some(d)) => Some(format!("[Meeting topic, not spoken] {d}")),
        (Some(t), Some(d)) => Some(format!("[Meeting topic, not spoken] {t}: {d}")),
    }
}

struct Entry {
    lines: Vec<String>,
    at: Instant,
}

pub struct RedisContextProvider {
    kv: Arc<dyn KvSource>,
    ttl: Duration,
    /// How long "no context yet" is remembered before asking again.
    ttl_empty: Duration,
    cache: RwLock<HashMap<String, Entry>>,
}

impl RedisContextProvider {
    pub fn new(kv: Arc<dyn KvSource>) -> Self {
        Self::with_ttls(kv, Duration::from_secs(300), Duration::from_secs(5))
    }

    pub fn with_ttls(kv: Arc<dyn KvSource>, ttl: Duration, ttl_empty: Duration) -> Self {
        Self {
            kv,
            ttl,
            ttl_empty,
            cache: RwLock::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl ContextProvider for RedisContextProvider {
    async fn meeting_context(&self, room: &str) -> Vec<String> {
        if let Some(e) = self
            .cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(room)
        {
            let ttl = if e.lines.is_empty() {
                self.ttl_empty
            } else {
                self.ttl
            };
            if e.at.elapsed() < ttl {
                return e.lines.clone();
            }
        }
        let lines: Vec<String> = match self.kv.get(&room_context_key(room)).await {
            Ok(raw) => raw.as_deref().and_then(context_line).into_iter().collect(),
            Err(e) => {
                // Redis hiccup: translate without the topic rather than stall; not cached.
                warn!(%room, error = %e, "could not read the room context");
                return Vec::new();
            }
        };
        let mut cache = self.cache.write().unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= MAX_ROOMS {
            cache.clear();
        }
        cache.insert(
            room.to_owned(),
            Entry {
                lines: lines.clone(),
                at: Instant::now(),
            },
        );
        lines
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn line_from_title_and_description() {
        let l =
            context_line(r#"{"title":"Q3  pricing review","description":"Kubernetes\nmigration"}"#);
        assert_eq!(
            l.as_deref(),
            Some("[Meeting topic, not spoken] Q3 pricing review: Kubernetes migration")
        );
    }

    #[test]
    fn placeholder_titles_are_dropped() {
        for t in [
            "",
            "Meet - abc-defg-hij",
            "abc-defg-hij",
            "External meeting",
            "Zoom Meeting",
        ] {
            let raw = serde_json::json!({ "title": t, "description": null }).to_string();
            assert_eq!(context_line(&raw), None, "{t}");
        }
        let raw = r#"{"title":"Meet - abc-defg-hij","description":"Hiring sync"}"#;
        assert_eq!(
            context_line(raw).as_deref(),
            Some("[Meeting topic, not spoken] Hiring sync")
        );
    }

    #[test]
    fn long_description_is_cut() {
        let d = "x".repeat(1000);
        let raw = serde_json::json!({ "title": "Demo", "description": d }).to_string();
        let l = context_line(&raw).unwrap();
        assert!(l.chars().count() < 400);
        assert!(l.ends_with('…'));
    }

    #[test]
    fn malformed_is_none() {
        assert_eq!(context_line("not json"), None);
    }

    struct Kv(Mutex<Option<String>>, Mutex<usize>);

    #[async_trait]
    impl KvSource for Kv {
        async fn get(&self, _key: &str) -> Result<Option<String>, String> {
            *self.1.lock().unwrap() += 1;
            Ok(self.0.lock().unwrap().clone())
        }
    }

    #[tokio::test]
    async fn caches_and_retries_empty() {
        let kv = Arc::new(Kv(Mutex::new(None), Mutex::new(0)));
        let p =
            RedisContextProvider::with_ttls(kv.clone(), Duration::from_secs(60), Duration::ZERO);
        assert!(p.meeting_context("r").await.is_empty());
        *kv.0.lock().unwrap() = Some(r#"{"title":"Roadmap"}"#.into());
        assert_eq!(p.meeting_context("r").await.len(), 1);
        assert_eq!(p.meeting_context("r").await.len(), 1);
        assert_eq!(*kv.1.lock().unwrap(), 2);
    }
}
