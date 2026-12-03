//! Local folder context: an on-device index of a project folder that the copilot searches for
//! the few snippets relevant to what is being said (docs/architecture/local-folder-context.md).
//!
//! * Nothing here talks to the network. The caller sends only the returned snippets, which carry
//!   a path relative to the folder (prefixed with the folder label), never an absolute path.
//! * Secret files (`.env`, keys, credentials) are never read; secret-looking values inside other
//!   files are redacted before they enter the index.
//! * Search is BM25 over identifier-aware tokens; when the app supplies on-device embeddings
//!   (`pending_embeddings` / `set_embeddings`, query vector in `search`) the two rankings are
//!   fused with reciprocal rank fusion.
//! * `sync` is incremental: files whose size and mtime did not change keep their chunks.

mod bm25;
mod chunk;
mod gitignore;
mod walk;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::CopilotError;
use chunk::Chunk;

/// Max characters of one returned snippet (the server cuts at 1200 too).
pub const SNIPPET_MAX_CHARS: usize = 1200;
const INDEX_VERSION: u32 = 1;
const RRF_K: f32 = 60.0;
const CANDIDATES: usize = 20;
/// Results scoring below this fraction of the best BM25 hit are dropped.
const MIN_REL_SCORE: f32 = 0.35;
/// A dense-only hit (no keyword overlap) needs at least this cosine similarity.
const DENSE_ONLY_MIN_COS: f32 = 0.55;

pub(crate) fn short_hash(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0u8]);
    }
    h.finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ContextSnippet {
    /// `<label>/<path relative to the folder>`.
    pub path: String,
    pub line_start: u32,
    pub line_end: u32,
    pub language: String,
    pub text: String,
    pub score: f32,
    pub chunk_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SyncReport {
    pub files: u32,
    pub chunks: u32,
    pub added: u32,
    pub updated: u32,
    pub removed: u32,
    pub excluded: u32,
    /// The folder hit the file-count / total-size limit; some files are not indexed.
    pub truncated: bool,
    pub took_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ContextStats {
    pub label: String,
    pub files: u32,
    pub chunks: u32,
    pub embedded: u32,
    pub bytes: u64,
    pub last_sync_ms: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ExcludedFile {
    pub path: String,
    /// secret | ignored | binary | too_large | minified | lockfile | limit
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct EmbedRequest {
    pub chunk_hash: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ChunkEmbedding {
    pub chunk_hash: String,
    pub vector: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileEntry {
    size: u64,
    mtime_ms: u64,
    chunks: Vec<Chunk>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Persisted {
    version: u32,
    files: BTreeMap<String, FileEntry>,
    excluded: Vec<(String, String)>,
    excluded_total: usize,
    truncated: bool,
    last_sync_ms: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Vectors {
    dim: usize,
    by_hash: HashMap<String, Vec<f32>>,
}

#[derive(Default)]
struct Inner {
    data: Persisted,
    vectors: Vectors,
    /// Flat (path, chunk index) per BM25 doc.
    docs: Vec<(String, usize)>,
    bm25: bm25::Bm25,
}

impl Inner {
    fn rebuild(&mut self) {
        self.docs = self
            .data
            .files
            .iter()
            .flat_map(|(p, f)| (0..f.chunks.len()).map(move |i| (p.clone(), i)))
            .collect();
        let files = &self.data.files;
        self.bm25 = bm25::Bm25::build(
            self.docs
                .iter()
                .map(|(p, i)| (p.as_str(), files[p].chunks[*i].text.as_str())),
        );
    }

    fn chunk(&self, doc: usize) -> (&str, &Chunk) {
        let (p, i) = &self.docs[doc];
        (p.as_str(), &self.data.files[p].chunks[*i])
    }
}

#[cfg_attr(feature = "ffi", derive(uniffi::Object))]
pub struct ContextIndex {
    root: PathBuf,
    label: String,
    dir: PathBuf,
    inner: Mutex<Inner>,
}

fn io(e: impl std::fmt::Display) -> CopilotError {
    CopilotError::Io(e.to_string())
}

impl ContextIndex {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn save(&self, inner: &Inner) -> Result<(), CopilotError> {
        fs::create_dir_all(&self.dir).map_err(io)?;
        write_atomic(
            &self.dir.join("index.json"),
            &serde_json::to_vec(&inner.data).map_err(io)?,
        )?;
        write_atomic(
            &self.dir.join("vectors.json"),
            &serde_json::to_vec(&inner.vectors).map_err(io)?,
        )
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), CopilotError> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes).map_err(io)?;
    fs::rename(&tmp, path).map_err(io)
}

fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0f32, 0f32, 0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

/// Keeps whole lines up to [`SNIPPET_MAX_CHARS`]; returns (text, lines kept).
fn clip(text: &str) -> (String, u32) {
    let mut out = String::new();
    let mut n = 0u32;
    for l in text.lines() {
        if !out.is_empty() && out.len() + l.len() + 1 > SNIPPET_MAX_CHARS {
            break;
        }
        if l.len() > SNIPPET_MAX_CHARS {
            out.extend(l.chars().take(SNIPPET_MAX_CHARS));
        } else {
            out.push_str(l);
        }
        out.push('\n');
        n += 1;
    }
    (out.trim_end().to_owned(), n.max(1))
}

#[cfg_attr(feature = "ffi", uniffi::export)]
impl ContextIndex {
    /// Opens (or creates) the index of `root`. The cache lives in
    /// `<cache_dir>/<hash of root>/`. `label` (default: the folder name) prefixes every path.
    #[cfg_attr(feature = "ffi", uniffi::constructor)]
    pub fn open(
        root: String,
        cache_dir: String,
        label: Option<String>,
    ) -> Result<Self, CopilotError> {
        let root_path = PathBuf::from(&root);
        if !root_path.is_dir() {
            return Err(CopilotError::Config(format!(
                "not a folder: {}",
                root_path.display()
            )));
        }
        let root_path = root_path.canonicalize().map_err(io)?;
        let label = label
            .filter(|l| !l.trim().is_empty())
            .or_else(|| {
                root_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "project".to_owned())
            .replace('/', "-");
        let dir = PathBuf::from(cache_dir).join(short_hash(&[&root_path.to_string_lossy()]));
        let mut inner = Inner::default();
        if let Ok(b) = fs::read(dir.join("index.json"))
            && let Ok(d) = serde_json::from_slice::<Persisted>(&b)
            && d.version == INDEX_VERSION
        {
            inner.data = d;
        }
        if let Ok(b) = fs::read(dir.join("vectors.json")) {
            inner.vectors = serde_json::from_slice(&b).unwrap_or_default();
        }
        inner.data.version = INDEX_VERSION;
        inner.rebuild();
        Ok(Self {
            root: root_path,
            label,
            dir,
            inner: Mutex::new(inner),
        })
    }

    pub fn label(&self) -> String {
        self.label.clone()
    }

    /// Re-walks the folder; only files whose size or mtime changed are re-read.
    pub fn sync(&self) -> Result<SyncReport, CopilotError> {
        let t0 = Instant::now();
        let walked = walk::walk(&self.root);
        let mut inner = self.lock();
        let old = std::mem::take(&mut inner.data.files);
        let mut files = BTreeMap::new();
        let (mut added, mut updated) = (0u32, 0u32);
        let mut excluded: Vec<(String, String)> = walked
            .excluded
            .iter()
            .map(|(p, s)| (p.clone(), s.as_str().to_owned()))
            .collect();
        let mut excluded_total = walked.excluded_total;
        for c in &walked.files {
            if let Some(prev) = old.get(&c.rel)
                && prev.size == c.size
                && prev.mtime_ms == c.mtime_ms
            {
                files.insert(c.rel.clone(), prev.clone());
                continue;
            }
            match walk::read_text(&self.root.join(&c.rel)) {
                Ok(text) => {
                    let chunks = chunk::chunk_file(&c.rel, &text);
                    if old.contains_key(&c.rel) {
                        updated += 1;
                    } else {
                        added += 1;
                    }
                    files.insert(
                        c.rel.clone(),
                        FileEntry {
                            size: c.size,
                            mtime_ms: c.mtime_ms,
                            chunks,
                        },
                    );
                }
                Err(why) => {
                    excluded_total += 1;
                    if excluded.len() < 500 {
                        excluded.push((c.rel.clone(), why.as_str().to_owned()));
                    }
                }
            }
        }
        let removed = old.keys().filter(|k| !files.contains_key(*k)).count() as u32;
        inner.data.files = files;
        inner.data.excluded = excluded;
        inner.data.excluded_total = excluded_total;
        inner.data.truncated = walked.truncated;
        inner.data.last_sync_ms = now_ms();
        let live: HashSet<String> = inner
            .data
            .files
            .values()
            .flat_map(|f| f.chunks.iter().map(|c| c.hash.clone()))
            .collect();
        inner.vectors.by_hash.retain(|h, _| live.contains(h));
        inner.rebuild();
        self.save(&inner)?;
        Ok(SyncReport {
            files: inner.data.files.len() as u32,
            chunks: inner.docs.len() as u32,
            added,
            updated,
            removed,
            excluded: excluded_total as u32,
            truncated: walked.truncated,
            took_ms: t0.elapsed().as_millis() as u64,
        })
    }

    /// Top `k` snippets for `text` (an utterance, its translation, a question...).
    /// `query_vector`: on-device embedding of `text`, same model as `set_embeddings`.
    pub fn search(
        &self,
        text: String,
        k: u32,
        query_vector: Option<Vec<f32>>,
    ) -> Vec<ContextSnippet> {
        let k = (k as usize).clamp(1, 20);
        let inner = self.lock();
        if inner.docs.is_empty() || text.trim().is_empty() {
            return Vec::new();
        }
        let mut lexical = inner.bm25.search(&text, CANDIDATES);
        if let Some(top) = lexical.first().map(|x| x.1) {
            lexical.retain(|x| x.1 >= top * MIN_REL_SCORE);
        }
        let mut dense: Vec<(usize, f32)> = Vec::new();
        if let Some(q) = query_vector
            .as_deref()
            .filter(|q| q.len() == inner.vectors.dim)
        {
            for d in 0..inner.docs.len() {
                if let Some(v) = inner.vectors.by_hash.get(&inner.chunk(d).1.hash) {
                    dense.push((d, cosine(q, v)));
                }
            }
            dense.sort_by(|a, b| b.1.total_cmp(&a.1));
            dense.truncate(CANDIDATES);
        }
        let mut fused: HashMap<usize, f32> = HashMap::new();
        let lexical_docs: HashSet<usize> = lexical.iter().map(|x| x.0).collect();
        for (rank, (d, _)) in lexical.iter().enumerate() {
            *fused.entry(*d).or_default() += 1.0 / (RRF_K + rank as f32 + 1.0);
        }
        for (rank, (d, cos)) in dense.iter().enumerate() {
            if !lexical_docs.contains(d) && *cos < DENSE_ONLY_MIN_COS {
                continue;
            }
            *fused.entry(*d).or_default() += 1.0 / (RRF_K + rank as f32 + 1.0);
        }
        let mut ranked: Vec<(usize, f32)> = fused.into_iter().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut out = Vec::new();
        // At most 2 snippets from the same file, so one long file does not crowd out the rest.
        let mut per_file: HashMap<&str, usize> = HashMap::new();
        for (d, score) in ranked {
            let (path, c) = inner.chunk(d);
            let n = per_file.entry(path).or_default();
            if *n >= 2 {
                continue;
            }
            *n += 1;
            let (clipped, lines) = clip(&c.text);
            out.push(ContextSnippet {
                path: format!("{}/{}", self.label, path),
                line_start: c.line_start,
                line_end: (c.line_start + lines - 1).min(c.line_end),
                language: chunk::language_of(path).to_owned(),
                text: clipped,
                score,
                chunk_hash: c.hash.clone(),
            });
            if out.len() >= k {
                break;
            }
        }
        out
    }

    pub fn stats(&self) -> ContextStats {
        let inner = self.lock();
        ContextStats {
            label: self.label.clone(),
            files: inner.data.files.len() as u32,
            chunks: inner.docs.len() as u32,
            embedded: inner.vectors.by_hash.len() as u32,
            bytes: inner.data.files.values().map(|f| f.size).sum(),
            last_sync_ms: inner.data.last_sync_ms,
            truncated: inner.data.truncated,
        }
    }

    /// Files and folders left out of the index, with the reason (first 500).
    pub fn excluded(&self) -> Vec<ExcludedFile> {
        self.lock()
            .data
            .excluded
            .iter()
            .map(|(p, r)| ExcludedFile {
                path: p.clone(),
                reason: r.clone(),
            })
            .collect()
    }

    /// Chunks that have no embedding yet (the app embeds them on-device and calls `set_embeddings`).
    pub fn pending_embeddings(&self, max: u32) -> Vec<EmbedRequest> {
        let inner = self.lock();
        (0..inner.docs.len())
            .map(|d| inner.chunk(d).1)
            .filter(|c| !inner.vectors.by_hash.contains_key(&c.hash))
            .take(max as usize)
            .map(|c| EmbedRequest {
                chunk_hash: c.hash.clone(),
                text: c.text.clone(),
            })
            .collect()
    }

    /// Stores on-device embeddings. A different dimension (model change) drops the old ones.
    pub fn set_embeddings(&self, items: Vec<ChunkEmbedding>) -> Result<(), CopilotError> {
        let mut inner = self.lock();
        for e in items {
            if e.vector.is_empty() {
                continue;
            }
            if inner.vectors.dim != e.vector.len() {
                inner.vectors = Vectors {
                    dim: e.vector.len(),
                    by_hash: HashMap::new(),
                };
            }
            inner.vectors.by_hash.insert(e.chunk_hash, e.vector);
        }
        self.save(&inner)
    }

    /// Deletes the cached index of this folder (the folder itself is never touched).
    pub fn clear(&self) -> Result<(), CopilotError> {
        let mut inner = self.lock();
        *inner = Inner::default();
        inner.data.version = INDEX_VERSION;
        match fs::remove_dir_all(&self.dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io(e)),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    /// Split so secret scanners do not flag this fake fixture value.
    const FAKE_STRIPE_KEY: &str = concat!("sk_", "live_", "abcdefghijklmnopqrstuvwx");
    use super::*;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tmp() -> Tmp {
        let p = std::env::temp_dir().join(format!("wt-ctx-{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&p).unwrap();
        Tmp(p)
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn fixture() -> (Tmp, Tmp) {
        let proj = tmp();
        let r = &proj.0;
        write(
            r,
            "src/billing/invoice.rs",
            "pub fn create_invoice(customer_id: Uuid) -> Invoice {\n    // VAT is 10% for Vietnam customers\n    todo!()\n}\n",
        );
        write(
            r,
            "src/auth/login.ts",
            "export async function login(email: string) {\n  return issueSession(email);\n}\n",
        );
        write(
            r,
            "README.md",
            "# Acme\nAcme billing platform.\n## Deploy\nWe deploy with GitHub Actions to staging first.\n",
        );
        write(
            r,
            ".env",
            "OPENAI_API_KEY=sk-live-should-never-be-read-0123456789\n",
        );
        write(
            r,
            "config/prod.ts",
            &format!(
                "export const stripeKey = \"{FAKE_STRIPE_KEY}\";\nexport const region = 'sg';\n"
            ),
        );
        write(r, ".gitignore", "generated/\n*.log\n");
        write(
            r,
            "generated/api.ts",
            "export const createInvoiceGenerated = 1;\n",
        );
        write(r, "debug.log", "invoice invoice invoice\n");
        write(r, "node_modules/x/index.js", "invoice\n");
        write(r, "logo.png", "\u{0}PNG");
        fs::write(r.join("blob.txt"), b"abc\0def").unwrap();
        (proj, tmp())
    }

    fn open(proj: &Tmp, cache: &Tmp) -> ContextIndex {
        ContextIndex::open(
            proj.0.to_string_lossy().into_owned(),
            cache.0.to_string_lossy().into_owned(),
            Some("acme".into()),
        )
        .unwrap()
    }

    #[test]
    fn indexes_skips_and_searches() {
        let (proj, cache) = fixture();
        let idx = open(&proj, &cache);
        let rep = idx.sync().unwrap();
        assert_eq!(rep.files, 5, "{:?}", idx.excluded());
        let ex = idx.excluded();
        let reason = |p: &str| ex.iter().find(|e| e.path == p).map(|e| e.reason.clone());
        assert_eq!(reason(".env").as_deref(), Some("secret"));
        assert_eq!(reason("generated/").as_deref(), Some("ignored"));
        assert_eq!(reason("debug.log").as_deref(), Some("ignored"));
        assert_eq!(reason("node_modules/").as_deref(), Some("ignored"));
        assert_eq!(reason("logo.png").as_deref(), Some("binary"));
        assert_eq!(reason("blob.txt").as_deref(), Some("binary"));

        let hits = idx.search("what VAT do we charge on the invoice?".into(), 3, None);
        assert_eq!(hits[0].path, "acme/src/billing/invoice.rs");
        assert_eq!(hits[0].line_start, 1);
        assert!(hits[0].text.contains("VAT"));
        let hits = idx.search("how do we deploy to staging".into(), 3, None);
        assert_eq!(hits[0].path, "acme/README.md");
        assert!(idx.search("kubernetes helm".into(), 3, None).is_empty());

        // Secret values never come back, absolute paths never appear.
        let all = idx.search("stripe key region prod config".into(), 5, None);
        assert!(!all.is_empty());
        let root = proj.0.to_string_lossy().into_owned();
        for s in &all {
            assert!(!s.text.contains("sk_live_abc"), "{}", s.text);
            assert!(!s.text.contains("sk-live-should"));
            assert!(!s.path.contains(&root));
        }
    }

    #[test]
    fn incremental_sync_and_reload() {
        let (proj, cache) = fixture();
        let idx = open(&proj, &cache);
        idx.sync().unwrap();
        let again = idx.sync().unwrap();
        assert_eq!((again.added, again.updated, again.removed), (0, 0, 0));

        std::thread::sleep(std::time::Duration::from_millis(20));
        write(
            &proj.0,
            "src/auth/login.ts",
            "export async function login(email: string) {\n  // passkeys only\n  return passkeySession(email);\n}\n",
        );
        write(
            &proj.0,
            "docs/roadmap.md",
            "# Roadmap\nShip passkeys in Q3.\n",
        );
        fs::remove_file(proj.0.join("README.md")).unwrap();
        let rep = idx.sync().unwrap();
        assert_eq!((rep.added, rep.updated, rep.removed), (1, 1, 1));
        assert!(idx.search("deploy staging".into(), 3, None).is_empty());

        // A fresh handle loads the persisted index without re-walking.
        let idx2 = open(&proj, &cache);
        assert_eq!(idx2.stats().files, 5);
        let hits = idx2.search("passkeys".into(), 3, None);
        assert_eq!(hits.len(), 2);
        idx2.clear().unwrap();
        assert_eq!(idx2.stats().chunks, 0);
    }

    #[test]
    fn dense_vectors_fuse() {
        let (proj, cache) = fixture();
        let idx = open(&proj, &cache);
        idx.sync().unwrap();
        let pending = idx.pending_embeddings(100);
        assert_eq!(pending.len() as u32, idx.stats().chunks);
        // Fake 2-d embeddings: README chunks point one way, everything else the other.
        let readme: HashSet<String> = idx
            .search("Acme deploy".into(), 10, None)
            .into_iter()
            .filter(|s| s.path.ends_with("README.md"))
            .map(|s| s.chunk_hash)
            .collect();
        let embs = pending
            .iter()
            .map(|p| ChunkEmbedding {
                chunk_hash: p.chunk_hash.clone(),
                vector: if readme.contains(&p.chunk_hash) {
                    vec![1.0, 0.0]
                } else {
                    vec![0.0, 1.0]
                },
            })
            .collect();
        idx.set_embeddings(embs).unwrap();
        assert!(idx.pending_embeddings(100).is_empty());
        // No keyword overlap, but the query vector matches the README.
        let hits = idx.search("release process".into(), 3, Some(vec![0.9, 0.1]));
        assert!(hits.iter().any(|h| h.path.ends_with("README.md")));
    }

    #[test]
    fn snippet_is_clipped() {
        let (proj, cache) = fixture();
        let long: String = (0..70)
            .map(|i| format!("// invoice note line {i} with some padding text here\n"))
            .collect();
        write(&proj.0, "src/notes.rs", &long);
        let idx = open(&proj, &cache);
        idx.sync().unwrap();
        let s = &idx.search("invoice note".into(), 1, None)[0];
        assert!(s.text.len() <= SNIPPET_MAX_CHARS);
        assert!(s.line_end < 70);
    }
}
