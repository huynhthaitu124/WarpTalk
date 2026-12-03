//! Line-based chunking: code in fixed windows with overlap, Markdown by heading.

use serde::{Deserialize, Serialize};

const CODE_WINDOW: usize = 70;
const CODE_OVERLAP: usize = 10;
const MD_MAX_LINES: usize = 80;
/// Hard cap on chunk text (the server cuts snippets at 1200 chars anyway).
const MAX_CHUNK_CHARS: usize = 2400;
const MAX_LINE_CHARS: usize = 300;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Chunk {
    /// Stable id: hash of path + line range + text (vectors are cached by it).
    pub hash: String,
    pub line_start: u32,
    pub line_end: u32,
    pub text: String,
}

pub fn language_of(rel: &str) -> &'static str {
    let ext = rel
        .rsplit_once('.')
        .map(|(_, x)| x.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "rs" => "rust",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "py" => "python",
        "swift" => "swift",
        "kt" | "kts" => "kotlin",
        "java" => "java",
        "go" => "go",
        "rb" => "ruby",
        "php" => "php",
        "cs" => "csharp",
        "c" | "h" => "c",
        "cc" | "cpp" | "hpp" | "cxx" | "mm" | "m" => "cpp",
        "sql" => "sql",
        "md" | "mdx" | "markdown" => "markdown",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "html" | "htm" => "html",
        "css" | "scss" | "less" => "css",
        "sh" | "bash" | "zsh" => "shell",
        "txt" | "rst" | "adoc" => "text",
        _ => "text",
    }
}

pub fn chunk_file(rel: &str, text: &str) -> Vec<Chunk> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.iter().all(|l| l.trim().is_empty()) {
        return Vec::new();
    }
    let ranges = if language_of(rel) == "markdown" {
        markdown_ranges(&lines)
    } else {
        window_ranges(lines.len(), CODE_WINDOW, CODE_OVERLAP)
    };
    ranges
        .into_iter()
        .filter_map(|(s, e)| make_chunk(rel, &lines, s, e))
        .collect()
}

fn window_ranges(n: usize, window: usize, overlap: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut s = 0;
    while s < n {
        let e = (s + window).min(n);
        out.push((s, e));
        if e == n {
            break;
        }
        s = e - overlap;
    }
    out
}

fn markdown_ranges(lines: &[&str]) -> Vec<(usize, usize)> {
    let mut heads: Vec<usize> = vec![0];
    let mut fence = false;
    for (i, l) in lines.iter().enumerate() {
        let t = l.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fence = !fence;
        }
        if !fence && i > 0 && t.starts_with('#') {
            heads.push(i);
        }
    }
    heads.push(lines.len());
    let mut out = Vec::new();
    for w in heads.windows(2) {
        let (s, e) = (w[0], w[1]);
        if e - s <= MD_MAX_LINES {
            out.push((s, e));
        } else {
            out.extend(
                window_ranges(e - s, MD_MAX_LINES, CODE_OVERLAP)
                    .into_iter()
                    .map(|(a, b)| (s + a, s + b)),
            );
        }
    }
    out
}

fn make_chunk(rel: &str, lines: &[&str], s: usize, e: usize) -> Option<Chunk> {
    let mut text = String::new();
    for l in &lines[s..e] {
        if text.len() >= MAX_CHUNK_CHARS {
            break;
        }
        let l = l.trim_end();
        if l.chars().count() > MAX_LINE_CHARS {
            text.extend(l.chars().take(MAX_LINE_CHARS));
            text.push('…');
        } else {
            text.push_str(l);
        }
        text.push('\n');
    }
    if text.trim().is_empty() {
        return None;
    }
    // Secrets inside otherwise normal files never reach the index.
    let text = warptalk_kernel::secrets::redact_secrets(&text).text;
    let hash = super::short_hash(&[rel, &s.to_string(), &e.to_string(), &text]);
    Some(Chunk {
        hash,
        line_start: (s + 1) as u32,
        line_end: e as u32,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_windows_overlap() {
        let src: String = (1..=150).map(|i| format!("let x{i} = {i};\n")).collect();
        let c = chunk_file("a.rs", &src);
        assert_eq!(c.len(), 3);
        assert_eq!((c[0].line_start, c[0].line_end), (1, 70));
        assert_eq!((c[1].line_start, c[1].line_end), (61, 130));
        assert_eq!((c[2].line_start, c[2].line_end), (121, 150));
    }

    #[test]
    fn markdown_by_heading() {
        let md =
            "# Title\nintro\n## Install\nrun it\n```\n# not a heading\n```\n## Usage\nuse it\n";
        let c = chunk_file("README.md", md);
        assert_eq!(c.len(), 3);
        assert!(c[1].text.contains("# not a heading"));
        assert_eq!(c[2].line_start, 8);
    }

    #[test]
    fn secrets_redacted_in_chunks() {
        let c = chunk_file(
            "cfg.ts",
            "const apiKey = \"sk-abcdefghijklmnopqrstuvwxyz123456\";\n",
        );
        assert!(!c[0].text.contains("sk-abc"));
    }
}
