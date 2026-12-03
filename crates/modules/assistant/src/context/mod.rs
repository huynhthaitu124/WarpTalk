//! Local folder context (docs/architecture/local-folder-context.md).
//!
//! The project folder is indexed and searched on the user's Mac; per utterance / question the app
//! posts only the few relevant snippets (`POST /meetings/{room}/context-snippets`, or
//! `localContext` in an ask). This module checks them again ([`sanitize`]: relative paths only,
//! secret files dropped, secret values redacted, sizes capped), keeps the last ones per room
//! ([`RoomContextStore`]) and serves them to:
//!
//! * live suggestions: [`CompositeRetriever`] = workspace knowledge + [`RoomContextRetriever`];
//! * the meeting ask (snippets of the question itself come first);
//! * the post-meeting summary (a "project context" block, see [`summary_block`]).

mod pg;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use warptalk_kernel::secrets::{is_secret_file, redact_secrets};
use warptalk_kernel::{RoomId, WorkspaceId};

use crate::suggestion::ports::{
    GroundedSnippet, KnowledgeQuery, KnowledgeRetriever, RetrieveError,
};

pub use pg::PgRoomContextStore;

/// Max snippets accepted per post / ask.
pub const MAX_SNIPPETS_PER_POST: usize = 6;
pub const MAX_SNIPPET_CHARS: usize = 1200;
pub const MAX_PATH_CHARS: usize = 200;
pub const MAX_QUERY_CHARS: usize = 500;
pub const MAX_LABEL_CHARS: usize = 80;
/// Snippets kept per room (least recently seen are dropped).
pub const MAX_PER_ROOM: i64 = 40;
/// Citation kind of a local snippet.
pub const KIND: &str = "project_file";
const CHUNK_PREFIX: &str = "local:";

/// One snippet as the app sends it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSnippet {
    /// `<label>/<path relative to the folder>`.
    pub path: String,
    #[serde(alias = "line_start")]
    pub line_start: u32,
    #[serde(alias = "line_end")]
    pub line_end: u32,
    #[serde(default)]
    pub language: String,
    pub text: String,
}

/// A stored snippet (age from the database clock, so app and server clocks never mix).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSnippet {
    pub snippet: LocalSnippet,
    pub hits: i32,
    pub age_ms: i64,
}

impl LocalSnippet {
    pub fn chunk_id(&self) -> String {
        format!(
            "{CHUNK_PREFIX}{}#L{}-L{}",
            self.path, self.line_start, self.line_end
        )
    }

    pub fn title(&self) -> String {
        format!("{}:L{}-L{}", self.path, self.line_start, self.line_end)
    }

    pub fn grounded(&self, score: f32) -> GroundedSnippet {
        GroundedSnippet {
            chunk_id: self.chunk_id(),
            title: self.title(),
            text: self.text.clone(),
            score,
            kind: KIND.to_owned(),
        }
    }
}

pub fn is_local_chunk(chunk_id: &str) -> bool {
    chunk_id.starts_with(CHUNK_PREFIX)
}

fn clean_line(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Relative, normalised path or `None` (absolute, home-relative, drive letter, secret file).
pub fn sanitize_path(path: &str) -> Option<String> {
    let p = clean_line(&path.replace('\\', "/"), MAX_PATH_CHARS * 2);
    let bytes = p.as_bytes();
    if p.starts_with('/') || p.starts_with('~') || (bytes.len() > 1 && bytes[1] == b':') {
        return None;
    }
    let segs: Vec<&str> = p
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect();
    if segs.is_empty() {
        return None;
    }
    let p = segs.join("/");
    if is_secret_file(&p) || p.contains("/Users/") || p.contains("/home/") {
        return None;
    }
    Some(p.chars().take(MAX_PATH_CHARS).collect())
}

/// Server-side check of snippets sent by the app (the app already filtered and redacted; this
/// is the second line). Drops what cannot be made safe, caps count and size.
pub fn sanitize(items: &[LocalSnippet]) -> Vec<LocalSnippet> {
    let mut out: Vec<LocalSnippet> = Vec::new();
    for s in items {
        if out.len() >= MAX_SNIPPETS_PER_POST {
            break;
        }
        let Some(path) = sanitize_path(&s.path) else {
            continue;
        };
        let raw: String = s
            .text
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
            .take(MAX_SNIPPET_CHARS)
            .collect();
        let text = redact_secrets(&raw).text.trim().to_owned();
        if text.is_empty() {
            continue;
        }
        let line_start = s.line_start.max(1);
        let snippet = LocalSnippet {
            path,
            line_start,
            line_end: s.line_end.max(line_start),
            language: clean_line(&s.language, 24),
            text,
        };
        if !out.iter().any(|o| o.chunk_id() == snippet.chunk_id()) {
            out.push(snippet);
        }
    }
    out
}

pub fn sanitize_query(q: &str) -> String {
    redact_secrets(&clean_line(q, MAX_QUERY_CHARS)).text
}

pub fn sanitize_label(label: &str) -> Option<String> {
    let l = clean_line(&label.replace(['/', '\\'], "-"), MAX_LABEL_CHARS);
    (!l.is_empty()).then_some(l)
}

#[derive(Debug, thiserror::Error)]
#[error("room context store: {0}")]
pub struct StoreError(pub String);

/// Per-room folder label and recent snippets.
#[async_trait]
pub trait RoomContextStore: Send + Sync {
    /// `None` detaches the folder (snippets already stored stay for the summary).
    async fn set_label(
        &self,
        ws: WorkspaceId,
        room: RoomId,
        label: Option<&str>,
    ) -> Result<(), StoreError>;
    async fn label(&self, room: RoomId) -> Result<Option<String>, StoreError>;
    /// Workspace documents WarpBot may search in this room; `None` = all of them.
    async fn set_documents(
        &self,
        ws: WorkspaceId,
        room: RoomId,
        ids: Option<&[Uuid]>,
    ) -> Result<(), StoreError>;
    async fn documents(&self, room: RoomId) -> Result<Option<Vec<Uuid>>, StoreError>;
    /// Upserts (hits + 1 on a repeat) and keeps the newest [`MAX_PER_ROOM`]. Returns the count stored.
    async fn add(
        &self,
        ws: WorkspaceId,
        room: RoomId,
        query: &str,
        snippets: &[LocalSnippet],
    ) -> Result<usize, StoreError>;
    /// Snippets seen in the last `within_ms`, newest first.
    async fn recent(&self, room: RoomId, within_ms: i64) -> Result<Vec<StoredSnippet>, StoreError>;
    /// All kept snippets, most referenced first.
    async fn all(&self, room: RoomId) -> Result<Vec<StoredSnippet>, StoreError>;
}

fn words(s: &str) -> std::collections::HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_lowercase)
        .collect()
}

/// How the live retriever waits for the app's snippets of the current utterance.
#[derive(Debug, Clone, Copy)]
pub struct RetrieverTiming {
    /// A snippet seen this recently belongs to the utterance being handled.
    pub fresh_ms: i64,
    /// Wait at most this long for fresh snippets.
    pub wait_ms: u64,
    pub poll_ms: u64,
    /// Older snippets still count when they share words with the query.
    pub window_ms: i64,
}

impl Default for RetrieverTiming {
    fn default() -> Self {
        Self {
            fresh_ms: 2_000,
            wait_ms: 800,
            poll_ms: 150,
            window_ms: 5 * 60_000,
        }
    }
}

/// Live retrieval from the room's local snippets. Rooms without a folder answer at once.
pub struct RoomContextRetriever {
    store: Arc<dyn RoomContextStore>,
    timing: RetrieverTiming,
}

impl RoomContextRetriever {
    pub fn new(store: Arc<dyn RoomContextStore>) -> Self {
        Self {
            store,
            timing: RetrieverTiming::default(),
        }
    }

    pub fn with_timing(mut self, timing: RetrieverTiming) -> Self {
        self.timing = timing;
        self
    }
}

fn err(e: StoreError) -> RetrieveError {
    RetrieveError::Failed(e.to_string())
}

#[async_trait]
impl KnowledgeRetriever for RoomContextRetriever {
    async fn retrieve(&self, q: &KnowledgeQuery) -> Result<Vec<GroundedSnippet>, RetrieveError> {
        if q.top_k == 0 || self.store.label(q.room_id).await.map_err(err)?.is_none() {
            return Ok(Vec::new());
        }
        let t = self.timing;
        let mut waited = 0u64;
        let rows = loop {
            let rows = self
                .store
                .recent(q.room_id, t.window_ms)
                .await
                .map_err(err)?;
            if waited >= t.wait_ms || rows.iter().any(|r| r.age_ms <= t.fresh_ms) {
                break rows;
            }
            tokio::time::sleep(Duration::from_millis(t.poll_ms)).await;
            waited += t.poll_ms;
        };
        let qw = words(&q.query);
        let mut scored: Vec<(f32, &StoredSnippet)> = rows
            .iter()
            .filter_map(|r| {
                let overlap = words(&r.snippet.text)
                    .union(&words(&r.snippet.path))
                    .filter(|w| qw.contains(*w))
                    .count() as f32;
                let fresh = r.age_ms <= t.fresh_ms;
                (fresh || overlap > 0.0).then(|| {
                    let s = overlap + if fresh { 10.0 } else { 0.0 };
                    (s, r)
                })
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.age_ms.cmp(&b.1.age_ms)));
        Ok(scored
            .into_iter()
            .take(q.top_k as usize)
            .map(|(s, r)| r.snippet.grounded(s))
            .collect())
    }
}

/// Workspace knowledge and the room's local snippets, queried together and interleaved
/// (local first), `top_k` in total.
pub struct CompositeRetriever {
    knowledge: Arc<dyn KnowledgeRetriever>,
    local: Arc<dyn KnowledgeRetriever>,
}

impl CompositeRetriever {
    pub fn new(knowledge: Arc<dyn KnowledgeRetriever>, local: Arc<dyn KnowledgeRetriever>) -> Self {
        Self { knowledge, local }
    }
}

#[async_trait]
impl KnowledgeRetriever for CompositeRetriever {
    async fn retrieve(&self, q: &KnowledgeQuery) -> Result<Vec<GroundedSnippet>, RetrieveError> {
        let (k, l) = tokio::join!(self.knowledge.retrieve(q), self.local.retrieve(q));
        let local = l.unwrap_or_else(|e| {
            tracing::warn!(room = %q.room_id, error = %e, "local context retrieval failed");
            Vec::new()
        });
        let knowledge = match k {
            Ok(v) => v,
            Err(e) if !local.is_empty() => {
                tracing::warn!(room = %q.room_id, error = %e, "knowledge retrieval failed; local context only");
                Vec::new()
            }
            Err(e) => return Err(e),
        };
        let mut out = Vec::new();
        let (mut a, mut b) = (local.into_iter(), knowledge.into_iter());
        while out.len() < q.top_k as usize {
            match (a.next(), b.next()) {
                (None, None) => break,
                (x, y) => out.extend(x.into_iter().chain(y)),
            }
        }
        out.truncate(q.top_k as usize);
        Ok(out)
    }
}

/// Limits a document retriever to the documents chosen for the room (when the query does not
/// already carry a choice). A store error searches all documents rather than none.
pub struct RoomDocumentsRetriever {
    inner: Arc<dyn KnowledgeRetriever>,
    store: Arc<dyn RoomContextStore>,
}

impl RoomDocumentsRetriever {
    pub fn new(inner: Arc<dyn KnowledgeRetriever>, store: Arc<dyn RoomContextStore>) -> Self {
        Self { inner, store }
    }
}

#[async_trait]
impl KnowledgeRetriever for RoomDocumentsRetriever {
    async fn retrieve(&self, q: &KnowledgeQuery) -> Result<Vec<GroundedSnippet>, RetrieveError> {
        if q.document_ids.is_some() {
            return self.inner.retrieve(q).await;
        }
        match self.store.documents(q.room_id).await {
            Ok(None) => self.inner.retrieve(q).await,
            // An empty choice still reaches the search: glossary facts are not documents.
            Ok(Some(ids)) => {
                let mut scoped = q.clone();
                scoped.document_ids = Some(ids);
                self.inner.retrieve(&scoped).await
            }
            Err(e) => {
                tracing::warn!(room = %q.room_id, error = %e, "room document choice unavailable; searching all");
                self.inner.retrieve(q).await
            }
        }
    }
}

/// Summary block: the snippets referenced during the meeting, most referenced first, within
/// `max_chars`. Empty when the meeting used no folder.
pub fn summary_block(items: &[StoredSnippet], max_chars: usize) -> String {
    let mut out = String::new();
    for r in items {
        let entry = format!("- {}\n{}\n", r.snippet.title(), r.snippet.text.trim());
        if out.len() + entry.len() > max_chars {
            if out.is_empty() {
                out.extend(entry.chars().take(max_chars));
            }
            break;
        }
        out.push_str(&entry);
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn snip(path: &str, text: &str) -> LocalSnippet {
        LocalSnippet {
            path: path.into(),
            line_start: 3,
            line_end: 9,
            language: "rust".into(),
            text: text.into(),
        }
    }

    #[test]
    fn paths_must_be_relative_and_not_secret() {
        assert_eq!(
            sanitize_path("acme/src/a.rs").as_deref(),
            Some("acme/src/a.rs")
        );
        assert_eq!(
            sanitize_path("acme/../../etc/passwd").as_deref(),
            Some("acme/etc/passwd")
        );
        assert_eq!(
            sanitize_path("acme\\src\\a.rs").as_deref(),
            Some("acme/src/a.rs")
        );
        for bad in [
            "/Users/me/acme/a.rs",
            "~/acme/a.rs",
            "C:/acme/a.rs",
            "acme/.env",
            "acme/keys/id_rsa",
            "x/Users/me/a",
        ] {
            assert_eq!(sanitize_path(bad), None, "{bad}");
        }
    }

    #[test]
    fn sanitize_redacts_caps_and_dedups() {
        let long = "x".repeat(5000);
        let items = vec![
            snip(
                "acme/a.rs",
                "let key = \"sk-abcdefghijklmnopqrstuvwxyz0123\";",
            ),
            snip("acme/a.rs", "duplicate"),
            snip("/abs/b.rs", "dropped"),
            snip("acme/c.rs", &long),
            snip("acme/d.rs", "   "),
        ];
        let out = sanitize(&items);
        assert_eq!(out.len(), 2);
        assert!(!out[0].text.contains("sk-abc"));
        assert_eq!(out[1].text.chars().count(), MAX_SNIPPET_CHARS);
        let many: Vec<_> = (0..20)
            .map(|i| snip(&format!("acme/f{i}.rs"), "t"))
            .collect();
        assert_eq!(sanitize(&many).len(), MAX_SNIPPETS_PER_POST);
    }

    #[derive(Default)]
    struct Mem {
        label: Mutex<Option<String>>,
        docs: Mutex<Option<Vec<Uuid>>>,
        rows: Mutex<Vec<StoredSnippet>>,
    }

    #[async_trait]
    impl RoomContextStore for Mem {
        async fn set_label(
            &self,
            _: WorkspaceId,
            _: RoomId,
            l: Option<&str>,
        ) -> Result<(), StoreError> {
            *self.label.lock().unwrap() = l.map(str::to_owned);
            Ok(())
        }
        async fn label(&self, _: RoomId) -> Result<Option<String>, StoreError> {
            Ok(self.label.lock().unwrap().clone())
        }
        async fn set_documents(
            &self,
            _: WorkspaceId,
            _: RoomId,
            ids: Option<&[Uuid]>,
        ) -> Result<(), StoreError> {
            *self.docs.lock().unwrap() = ids.map(<[Uuid]>::to_vec);
            Ok(())
        }
        async fn documents(&self, _: RoomId) -> Result<Option<Vec<Uuid>>, StoreError> {
            Ok(self.docs.lock().unwrap().clone())
        }
        async fn add(
            &self,
            _: WorkspaceId,
            _: RoomId,
            _: &str,
            s: &[LocalSnippet],
        ) -> Result<usize, StoreError> {
            let mut rows = self.rows.lock().unwrap();
            for x in s {
                rows.insert(
                    0,
                    StoredSnippet {
                        snippet: x.clone(),
                        hits: 1,
                        age_ms: 0,
                    },
                );
            }
            Ok(s.len())
        }
        async fn recent(&self, _: RoomId, within: i64) -> Result<Vec<StoredSnippet>, StoreError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.age_ms <= within)
                .cloned()
                .collect())
        }
        async fn all(&self, _: RoomId) -> Result<Vec<StoredSnippet>, StoreError> {
            Ok(self.rows.lock().unwrap().clone())
        }
    }

    struct Fixed(Vec<GroundedSnippet>);
    #[async_trait]
    impl KnowledgeRetriever for Fixed {
        async fn retrieve(
            &self,
            _: &KnowledgeQuery,
        ) -> Result<Vec<GroundedSnippet>, RetrieveError> {
            Ok(self.0.clone())
        }
    }

    fn query(text: &str, k: u32) -> KnowledgeQuery {
        KnowledgeQuery {
            workspace_id: WorkspaceId::from_uuid(uuid::Uuid::now_v7()),
            room_id: RoomId::from_uuid(uuid::Uuid::now_v7()),
            query: text.into(),
            top_k: k,
            document_ids: None,
        }
    }

    fn fast() -> RetrieverTiming {
        RetrieverTiming {
            fresh_ms: 2000,
            wait_ms: 60,
            poll_ms: 20,
            window_ms: 300_000,
        }
    }

    #[tokio::test]
    async fn retriever_needs_a_folder_and_ranks_fresh_first() {
        let store = Arc::new(Mem::default());
        let r = RoomContextRetriever::new(store.clone()).with_timing(fast());
        assert!(r.retrieve(&query("invoice", 3)).await.unwrap().is_empty());

        store.label.lock().unwrap().replace("acme".into());
        store.rows.lock().unwrap().extend([
            StoredSnippet {
                snippet: snip("acme/old/invoice.rs", "fn invoice_total()"),
                hits: 3,
                age_ms: 60_000,
            },
            StoredSnippet {
                snippet: snip("acme/old/unrelated.rs", "fn other()"),
                hits: 1,
                age_ms: 60_000,
            },
            StoredSnippet {
                snippet: snip("acme/new/login.rs", "fn login()"),
                hits: 1,
                age_ms: 100,
            },
        ]);
        let got = r
            .retrieve(&query("what about the invoice", 3))
            .await
            .unwrap();
        let titles: Vec<_> = got.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(
            titles,
            ["acme/new/login.rs:L3-L9", "acme/old/invoice.rs:L3-L9"]
        );
        assert_eq!(got[0].kind, KIND);
        assert!(is_local_chunk(&got[0].chunk_id));
    }

    #[tokio::test]
    async fn retriever_waits_for_late_snippets() {
        let store = Arc::new(Mem::default());
        store.label.lock().unwrap().replace("acme".into());
        let r = RoomContextRetriever::new(store.clone()).with_timing(RetrieverTiming {
            wait_ms: 500,
            ..fast()
        });
        let s2 = store.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            s2.rows.lock().unwrap().push(StoredSnippet {
                snippet: snip("acme/late.rs", "late"),
                hits: 1,
                age_ms: 10,
            });
        });
        let got = r.retrieve(&query("anything", 3)).await.unwrap();
        assert_eq!(got.len(), 1);
    }

    struct Seen(Mutex<Vec<Option<Vec<Uuid>>>>);
    #[async_trait]
    impl KnowledgeRetriever for Seen {
        async fn retrieve(
            &self,
            q: &KnowledgeQuery,
        ) -> Result<Vec<GroundedSnippet>, RetrieveError> {
            self.0.lock().unwrap().push(q.document_ids.clone());
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn room_documents_scope_the_search() {
        let store = Arc::new(Mem::default());
        let seen = Arc::new(Seen(Mutex::new(Vec::new())));
        let r = RoomDocumentsRetriever::new(seen.clone(), store.clone());
        let q = query("pricing", 3);
        r.retrieve(&q).await.unwrap();
        let doc = Uuid::now_v7();
        store.docs.lock().unwrap().replace(vec![doc]);
        r.retrieve(&q).await.unwrap();
        store.docs.lock().unwrap().replace(Vec::new());
        r.retrieve(&q).await.unwrap();
        assert_eq!(
            *seen.0.lock().unwrap(),
            vec![None, Some(vec![doc]), Some(Vec::new())]
        );
    }

    #[tokio::test]
    async fn composite_interleaves_local_first() {
        let doc = |id: &str| GroundedSnippet {
            chunk_id: id.into(),
            title: id.into(),
            text: "t".into(),
            score: 1.0,
            kind: "document".into(),
        };
        let c = CompositeRetriever::new(
            Arc::new(Fixed(vec![doc("k1"), doc("k2"), doc("k3")])),
            Arc::new(Fixed(vec![doc("local:a"), doc("local:b")])),
        );
        let ids: Vec<_> = c
            .retrieve(&query("q", 3))
            .await
            .unwrap()
            .into_iter()
            .map(|g| g.chunk_id)
            .collect();
        assert_eq!(ids, ["local:a", "k1", "local:b"]);
    }

    #[test]
    fn summary_block_budget() {
        let rows: Vec<_> = (0..10)
            .map(|i| StoredSnippet {
                snippet: snip(&format!("acme/f{i}.rs"), &"y".repeat(100)),
                hits: 1,
                age_ms: 0,
            })
            .collect();
        let b = summary_block(&rows, 400);
        assert!(b.len() <= 400 && b.starts_with("- acme/f0.rs:L3-L9"));
        assert!(summary_block(&[], 400).is_empty());
    }
}
