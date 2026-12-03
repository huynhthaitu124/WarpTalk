//! Minimal `.gitignore` matcher: comments, `!` negation, trailing `/` (directories only),
//! anchoring (a `/` anywhere but the end), `*`, `?`, `[...]`, `**`, `\` escapes. Rules of
//! deeper files are appended later and win (last match decides), as in git.

/// One parsed pattern line.
#[derive(Debug, Clone)]
pub struct Rule {
    negate: bool,
    dir_only: bool,
    anchored: bool,
    segs: Vec<String>,
    /// Directory (relative to the root, `/`-separated, empty for the root) of the file the rule
    /// came from; the rule only applies below it.
    base: String,
}

/// Parses the content of an ignore file found in `base`.
pub fn parse(content: &str, base: &str) -> Vec<Rule> {
    content
        .lines()
        .filter_map(|l| parse_line(l, base))
        .collect()
}

fn parse_line(line: &str, base: &str) -> Option<Rule> {
    let line = line.trim_end_matches('\r');
    // Trailing spaces are ignored unless escaped.
    let mut line = line.trim_end_matches(' ').to_owned();
    if line.ends_with('\\') && line.len() < line.trim_end().len() + 1 {
        line.push(' ');
    }
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut p = line.as_str();
    let negate = p.starts_with('!');
    if negate || p.starts_with("\\!") || p.starts_with("\\#") {
        p = &p[1..];
    }
    let dir_only = p.ends_with('/');
    let p = p.trim_end_matches('/');
    if p.is_empty() {
        return None;
    }
    let anchored = p.contains('/');
    let p = p.trim_start_matches('/');
    let segs: Vec<String> = p
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if segs.is_empty() {
        return None;
    }
    Some(Rule {
        negate,
        dir_only,
        anchored,
        segs,
        base: base.trim_matches('/').to_owned(),
    })
}

/// `Some(true)` ignored, `Some(false)` re-included, `None` no rule matched.
pub fn decide(rules: &[Rule], rel_path: &str, is_dir: bool) -> Option<bool> {
    rules
        .iter()
        .rev()
        .find(|r| matches(r, rel_path, is_dir))
        .map(|r| !r.negate)
}

fn matches(r: &Rule, rel_path: &str, is_dir: bool) -> bool {
    if r.dir_only && !is_dir {
        return false;
    }
    let sub = if r.base.is_empty() {
        rel_path
    } else {
        match rel_path.strip_prefix(r.base.as_str()) {
            Some(rest) if rest.starts_with('/') => &rest[1..],
            _ => return false,
        }
    };
    let parts: Vec<&str> = sub.split('/').filter(|s| !s.is_empty()).collect();
    if r.anchored {
        match_segs(&r.segs, &parts)
    } else {
        parts.last().is_some_and(|name| glob(&r.segs[0], name))
    }
}

fn match_segs(pat: &[String], path: &[&str]) -> bool {
    match pat.split_first() {
        None => path.is_empty(),
        Some((first, rest)) if first == "**" => {
            if rest.is_empty() {
                return !path.is_empty();
            }
            (0..=path.len()).any(|i| match_segs(rest, &path[i..]))
        }
        Some((first, rest)) => match path.split_first() {
            Some((p, prest)) => glob(first, p) && match_segs(rest, prest),
            None => false,
        },
    }
}

/// Glob for one path segment: `*`, `?`, `[a-z]`, `[!x]`, `\` escape.
pub fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_at(&p, &t)
}

fn glob_at(p: &[char], t: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    while pi < p.len() && p[pi] == '*' {
                        pi += 1;
                    }
                    star = Some((pi, ti));
                    continue;
                }
                '?' => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                '[' => {
                    if let Some((ok, next)) = class(p, pi, t[ti]) {
                        if ok {
                            pi = next;
                            ti += 1;
                            continue;
                        }
                    } else if t[ti] == '[' {
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                }
                '\\' if pi + 1 < p.len() => {
                    if p[pi + 1] == t[ti] {
                        pi += 2;
                        ti += 1;
                        continue;
                    }
                }
                c => {
                    if c == t[ti] {
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                }
            }
        }
        match star {
            Some((sp, st)) => {
                pi = sp;
                ti = st + 1;
                star = Some((sp, st + 1));
            }
            None => return false,
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// `[...]` at `p[start]`: (matched, index after `]`), `None` if unterminated.
fn class(p: &[char], start: usize, c: char) -> Option<(bool, usize)> {
    let mut i = start + 1;
    let negate = i < p.len() && (p[i] == '!' || p[i] == '^');
    if negate {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            return Some((matched != negate, i + 1));
        }
        first = false;
        let lo = p[i];
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            if lo <= c && c <= p[i + 2] {
                matched = true;
            }
            i += 3;
        } else {
            if lo == c {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn ignored(rules: &[Rule], path: &str, dir: bool) -> bool {
        decide(rules, path, dir).unwrap_or(false)
    }

    #[test]
    fn globs() {
        assert!(glob("*.rs", "main.rs"));
        assert!(!glob("*.rs", "main.rsx"));
        assert!(glob("a?c", "abc"));
        assert!(glob("[abc]x", "bx"));
        assert!(!glob("[!abc]x", "bx"));
        assert!(glob("[a-z]1", "q1"));
        assert!(glob("*", ""));
        assert!(glob("foo*bar*", "foo-x-bar-y"));
        assert!(glob("\\*x", "*x"));
    }

    #[test]
    fn basename_and_dirs() {
        let r = parse("# c\n*.log\nbuild/\n/root-only.txt\n", "");
        assert!(ignored(&r, "a/b/x.log", false));
        assert!(ignored(&r, "build", true));
        assert!(ignored(&r, "sub/build", true));
        assert!(!ignored(&r, "build", false));
        assert!(ignored(&r, "root-only.txt", false));
        assert!(!ignored(&r, "sub/root-only.txt", false));
    }

    #[test]
    fn negation_and_order() {
        let r = parse("*.md\n!README.md\n", "");
        assert!(ignored(&r, "docs/a.md", false));
        assert!(!ignored(&r, "docs/README.md", false));
        assert_eq!(decide(&r, "src/main.rs", false), None);
    }

    #[test]
    fn anchored_and_double_star() {
        let r = parse("docs/*.tmp\n**/gen/**\na/**/z\n", "");
        assert!(ignored(&r, "docs/x.tmp", false));
        assert!(!ignored(&r, "other/docs/x.tmp", false));
        assert!(ignored(&r, "x/gen/y.rs", false));
        assert!(ignored(&r, "gen/y.rs", false));
        assert!(ignored(&r, "a/z", false));
        assert!(ignored(&r, "a/b/c/z", false));
    }

    #[test]
    fn nested_base() {
        let mut r = parse("*.gen\n", "");
        r.extend(parse("secret/\n!keep.gen\n", "pkg"));
        assert!(ignored(&r, "x.gen", false));
        assert!(!ignored(&r, "pkg/keep.gen", false));
        assert!(ignored(&r, "pkg/secret", true));
        assert!(!ignored(&r, "secret", true));
    }
}
