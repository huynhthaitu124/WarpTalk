//! Folder walk with `.gitignore` / `.git/info/exclude` / `.warptalkignore`, hard skips and the
//! size / count limits. Symlinks are never followed (no escape out of the chosen folder).

use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

use warptalk_kernel::secrets::is_secret_file;

use super::gitignore::{self, Rule};

pub const MAX_FILE_BYTES: u64 = 256 * 1024;
pub const MAX_FILES: usize = 5000;
pub const MAX_TOTAL_BYTES: u64 = 20 * 1024 * 1024;
/// Excluded entries kept for the settings preview.
const MAX_EXCLUDED: usize = 500;

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    "vendor",
    "Pods",
    "DerivedData",
    "__pycache__",
    ".venv",
    "venv",
    ".gradle",
    ".idea",
    "coverage",
    ".svn",
    ".hg",
    ".turbo",
    ".cache",
    ".terraform",
];

const LOCKFILES: &[&str] = &[
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "Cargo.lock",
    "Podfile.lock",
    "composer.lock",
    "poetry.lock",
    "Gemfile.lock",
    "go.sum",
    "bun.lockb",
    "Package.resolved",
    "flake.lock",
    "uv.lock",
    "Pipfile.lock",
];

const BINARY_EXT: &[&str] = &[
    "png",
    "jpg",
    "jpeg",
    "gif",
    "webp",
    "bmp",
    "ico",
    "icns",
    "tiff",
    "heic",
    "psd",
    "pdf",
    "zip",
    "gz",
    "tgz",
    "bz2",
    "xz",
    "7z",
    "rar",
    "tar",
    "dmg",
    "pkg",
    "iso",
    "exe",
    "dll",
    "so",
    "dylib",
    "a",
    "o",
    "lib",
    "class",
    "jar",
    "war",
    "wasm",
    "bin",
    "dat",
    "db",
    "sqlite",
    "sqlite3",
    "mp3",
    "mp4",
    "m4a",
    "wav",
    "aac",
    "flac",
    "ogg",
    "mov",
    "avi",
    "mkv",
    "webm",
    "ttf",
    "otf",
    "woff",
    "woff2",
    "eot",
    "car",
    "nib",
    "xcassets",
    "pyc",
    "pyo",
    "rlib",
    "node",
    "map",
    "lockb",
    "parquet",
    "onnx",
    "pt",
    "safetensors",
    "mlmodel",
    "mlpackage",
    "xlsx",
    "docx",
    "pptx",
];

/// Why a file is not indexed (shown in the settings preview).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    Secret,
    Ignored,
    Binary,
    TooLarge,
    Minified,
    Lockfile,
    Limit,
}

impl Skip {
    pub fn as_str(self) -> &'static str {
        match self {
            Skip::Secret => "secret",
            Skip::Ignored => "ignored",
            Skip::Binary => "binary",
            Skip::TooLarge => "too_large",
            Skip::Minified => "minified",
            Skip::Lockfile => "lockfile",
            Skip::Limit => "limit",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Candidate {
    /// `/`-separated, relative to the root.
    pub rel: String,
    pub size: u64,
    pub mtime_ms: u64,
}

#[derive(Debug, Default)]
pub struct WalkResult {
    pub files: Vec<Candidate>,
    pub excluded: Vec<(String, Skip)>,
    pub excluded_total: usize,
    pub truncated: bool,
}

impl WalkResult {
    fn exclude(&mut self, rel: &str, why: Skip) {
        self.excluded_total += 1;
        if self.excluded.len() < MAX_EXCLUDED {
            self.excluded.push((rel.to_owned(), why));
        }
    }
}

/// Lists indexable files under `root` (stat only, contents are checked by [`read_text`]).
pub fn walk(root: &Path) -> WalkResult {
    let mut out = WalkResult::default();
    let mut rules: Vec<Rule> = Vec::new();
    for extra in [".git/info/exclude", ".warptalkignore"] {
        if let Ok(s) = fs::read_to_string(root.join(extra)) {
            rules.extend(gitignore::parse(&s, ""));
        }
    }
    let mut total: u64 = 0;
    walk_dir(root, "", &mut rules, &mut out, &mut total);
    out.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    out
}

fn walk_dir(
    root: &Path,
    rel_dir: &str,
    rules: &mut Vec<Rule>,
    out: &mut WalkResult,
    total: &mut u64,
) {
    let dir = if rel_dir.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_dir)
    };
    let saved = rules.len();
    if let Ok(s) = fs::read_to_string(dir.join(".gitignore")) {
        rules.extend(gitignore::parse(&s, rel_dir));
    }
    // Nested `.warptalkignore` files work like nested `.gitignore` files.
    if !rel_dir.is_empty()
        && let Ok(s) = fs::read_to_string(dir.join(".warptalkignore"))
    {
        rules.extend(gitignore::parse(&s, rel_dir));
    }
    let Ok(rd) = fs::read_dir(&dir) else {
        rules.truncate(saved);
        return;
    };
    let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let rel = if rel_dir.is_empty() {
            name.clone()
        } else {
            format!("{rel_dir}/{name}")
        };
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if SKIP_DIRS.contains(&name.as_str()) || is_secret_file(&format!("{rel}/x")) {
                out.exclude(
                    &format!("{rel}/"),
                    if is_secret_file(&format!("{rel}/x")) {
                        Skip::Secret
                    } else {
                        Skip::Ignored
                    },
                );
                continue;
            }
            if gitignore::decide(rules, &rel, true) == Some(true) {
                out.exclude(&format!("{rel}/"), Skip::Ignored);
                continue;
            }
            walk_dir(root, &rel, rules, out, total);
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        if is_secret_file(&rel) {
            out.exclude(&rel, Skip::Secret);
            continue;
        }
        if gitignore::decide(rules, &rel, false) == Some(true) {
            out.exclude(&rel, Skip::Ignored);
            continue;
        }
        if LOCKFILES.contains(&name.as_str()) {
            out.exclude(&rel, Skip::Lockfile);
            continue;
        }
        let ext = name
            .rsplit_once('.')
            .map(|(_, x)| x.to_ascii_lowercase())
            .unwrap_or_default();
        if BINARY_EXT.contains(&ext.as_str())
            || name.ends_with(".min.js")
            || name.ends_with(".min.css")
        {
            out.exclude(
                &rel,
                if ext.is_empty() || BINARY_EXT.contains(&ext.as_str()) {
                    Skip::Binary
                } else {
                    Skip::Minified
                },
            );
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        let size = md.len();
        if size > MAX_FILE_BYTES {
            out.exclude(&rel, Skip::TooLarge);
            continue;
        }
        if out.files.len() >= MAX_FILES || *total + size > MAX_TOTAL_BYTES {
            out.truncated = true;
            out.exclude(&rel, Skip::Limit);
            continue;
        }
        *total += size;
        let mtime_ms = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        out.files.push(Candidate {
            rel,
            size,
            mtime_ms,
        });
    }
    rules.truncate(saved);
}

/// Reads a candidate as UTF-8 text, or tells why it is skipped (binary / minified).
pub fn read_text(path: &Path) -> Result<String, Skip> {
    let bytes = fs::read(path).map_err(|_| Skip::Binary)?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Err(Skip::Binary);
    }
    let text = String::from_utf8(bytes).map_err(|_| Skip::Binary)?;
    if text.lines().any(|l| l.len() > 1000) && text.lines().count() < 20 {
        return Err(Skip::Minified);
    }
    Ok(text)
}
