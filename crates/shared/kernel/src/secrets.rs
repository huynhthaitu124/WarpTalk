//! Secret detection shared by the macOS context index (`copilot-core`, runs on the user's Mac
//! before anything leaves it) and the server (`assistant`, re-checks every snippet it receives).
//!
//! * [`is_secret_file`]: paths that are never read at all (`.env`, keys, credential files, ...).
//! * [`redact_secrets`]: masks secrets inside text (API keys with known prefixes, JWTs, private
//!   key blocks, URL passwords, `password = "..."` style assignments, long high-entropy tokens).
//!
//! Hand-written scanners (no regex dependency); tuned to over-redact rather than leak.
//!
//! ```
//! use warptalk_kernel::secrets::{is_secret_file, redact_secrets};
//! assert!(is_secret_file("config/.env.production"));
//! let r = redact_secrets("OPENAI_API_KEY=sk-proj-abcdefghijklmnopqrstuvwxyz0123");
//! assert!(!r.text.contains("abcdefghij") && r.count == 1);
//! ```

/// Replacement for a masked value.
pub const REDACTED: &str = "[REDACTED]";

/// Text with secrets masked, and how many were masked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redacted {
    pub text: String,
    pub count: usize,
}

const ENV_SAFE_SUFFIXES: &[&str] = &["example", "sample", "template", "dist", "defaults"];
const SECRET_EXTS: &[&str] = &[
    "pem",
    "key",
    "p12",
    "pfx",
    "p8",
    "keystore",
    "jks",
    "ppk",
    "kdbx",
    "gpg",
    "asc",
    "tfstate",
    "tfvars",
    "mobileprovision",
    "cer",
    "der",
];
const SECRET_NAMES: &[&str] = &[
    ".npmrc",
    ".pypirc",
    ".netrc",
    ".pgpass",
    ".git-credentials",
    ".htpasswd",
    ".dockercfg",
    "kubeconfig",
    "credentials",
    "auth.json",
];
const SECRET_PREFIXES: &[&str] = &[
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "credentials.",
    "credentials-",
    "secrets.",
    "secret.",
    "service-account",
    "serviceaccount",
    "terraform.tfstate",
];
const SECRET_DIRS: &[&str] = &[
    ".ssh", ".aws", ".gnupg", ".docker", ".kube", ".azure", ".gcloud",
];

/// True for a path (relative, `/`-separated) whose content must never be read.
pub fn is_secret_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let mut parts: Vec<&str> = lower.split(['/', '\\']).filter(|p| !p.is_empty()).collect();
    let Some(name) = parts.pop() else {
        return false;
    };
    if parts.iter().any(|d| SECRET_DIRS.contains(d)) {
        return true;
    }
    if name == ".env" || name.ends_with(".env") {
        return true;
    }
    if let Some(rest) = name.strip_prefix(".env.") {
        return !ENV_SAFE_SUFFIXES
            .iter()
            .any(|s| rest == *s || rest.ends_with(s));
    }
    if SECRET_NAMES.contains(&name) || SECRET_PREFIXES.iter().any(|p| name.starts_with(p)) {
        return true;
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => SECRET_EXTS.contains(&ext),
        _ => false,
    }
}

/// Masks secrets in `text`. Line structure is kept, except that a private key block collapses
/// to one `[REDACTED]` line.
pub fn redact_secrets(text: &str) -> Redacted {
    let mut out = String::with_capacity(text.len());
    let mut count = 0usize;
    let mut in_key_block = false;
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 && !in_key_block {
            out.push('\n');
        }
        if in_key_block {
            if line.contains("-----END") {
                in_key_block = false;
            }
            continue;
        }
        if line.contains("-----BEGIN") && line.contains("PRIVATE KEY") {
            out.push_str(REDACTED);
            count += 1;
            in_key_block = !line.contains("-----END");
            continue;
        }
        let ranges = line_secret_ranges(line);
        if ranges.is_empty() {
            out.push_str(line);
            continue;
        }
        count += ranges.len();
        let mut last = 0;
        for (s, e) in ranges {
            out.push_str(&line[last..s]);
            out.push_str(REDACTED);
            last = e;
        }
        out.push_str(&line[last..]);
    }
    Redacted { text: out, count }
}

/// True when `text` would be changed by [`redact_secrets`].
pub fn contains_secret(text: &str) -> bool {
    redact_secrets(text).count > 0
}

/// Sorted, non-overlapping byte ranges of secrets in one line.
fn line_secret_ranges(line: &str) -> Vec<(usize, usize)> {
    let mut r = Vec::new();
    token_ranges(line, &mut r);
    url_password_ranges(line, &mut r);
    assignment_ranges(line, &mut r);
    r.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(r.len());
    for (s, e) in r {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    merged
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '=' | '.')
}

fn token_ranges(line: &str, out: &mut Vec<(usize, usize)>) {
    let mut start: Option<usize> = None;
    let push = |s: usize, e: usize, out: &mut Vec<(usize, usize)>| {
        let tok = line[s..e].trim_end_matches(['.', '=', '-']);
        if is_secret_token(tok) {
            out.push((s, s + tok.len()));
        }
    };
    for (i, c) in line.char_indices() {
        if is_token_char(c) {
            start.get_or_insert(i);
        } else if let Some(s) = start.take() {
            push(s, i, out);
        }
    }
    if let Some(s) = start {
        push(s, line.len(), out);
    }
}

fn is_secret_token(t: &str) -> bool {
    let n = t.len();
    let tail_ok = |prefix: &str, min: usize| t.starts_with(prefix) && n >= prefix.len() + min;
    if (t.starts_with("AKIA") || t.starts_with("ASIA"))
        && n >= 20
        && t[4..20]
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return true;
    }
    if tail_ok("sk-", 20)
        || tail_ok("sk_live_", 12)
        || tail_ok("sk_test_", 12)
        || tail_ok("rk_live_", 12)
        || tail_ok("whsec_", 16)
        || tail_ok("github_pat_", 20)
        || tail_ok("glpat-", 16)
        || tail_ok("AIza", 30)
        || tail_ok("hf_", 30)
        || tail_ok("npm_", 30)
    {
        return true;
    }
    for p in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        if tail_ok(p, 30) {
            return true;
        }
    }
    for p in ["xoxa-", "xoxb-", "xoxp-", "xoxr-", "xoxs-"] {
        if tail_ok(p, 10) {
            return true;
        }
    }
    if t.starts_with("eyJ") {
        let parts: Vec<&str> = t.split('.').collect();
        if parts.len() == 3 && parts.iter().all(|p| p.len() >= 8) {
            return true;
        }
    }
    high_entropy(t)
}

/// Long random-looking tokens (base64 / mixed-case keys). Pure hex (hashes, git SHAs) and
/// identifiers stay below the threshold.
fn high_entropy(t: &str) -> bool {
    if t.len() < 32 || t.contains('.') {
        return false;
    }
    let digits = t.chars().filter(char::is_ascii_digit).count();
    let upper = t.chars().filter(char::is_ascii_uppercase).count();
    let lower = t.chars().filter(char::is_ascii_lowercase).count();
    if digits < 2 || upper == 0 || lower == 0 {
        return false;
    }
    let mut freq = [0u32; 128];
    let mut total = 0f64;
    for b in t.bytes() {
        if (b as usize) < 128 {
            freq[b as usize] += 1;
            total += 1.0;
        }
    }
    let entropy: f64 = freq
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = f64::from(c) / total;
            -p * p.log2()
        })
        .sum();
    entropy >= 4.3
}

/// `scheme://user:password@host` -> the password.
fn url_password_ranges(line: &str, out: &mut Vec<(usize, usize)>) {
    let mut from = 0;
    while let Some(pos) = line[from..].find("://") {
        let auth_start = from + pos + 3;
        let auth_end = line[auth_start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '"' | '\'' | '`' | '?' | '#'))
            .map_or(line.len(), |e| auth_start + e);
        let auth = &line[auth_start..auth_end];
        if let Some(at) = auth.rfind('@')
            && let Some(colon) = auth[..at].find(':')
            && at > colon + 1
        {
            out.push((auth_start + colon + 1, auth_start + at));
        }
        from = auth_end.max(auth_start);
        if from >= line.len() {
            break;
        }
    }
}

const KEY_WORDS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "api-key",
    "access_key",
    "accesskey",
    "private_key",
    "privatekey",
    "credential",
];

/// `password = "..."`, `"apiKey": "..."`, `SECRET_KEY=...` -> the value.
fn assignment_ranges(line: &str, out: &mut Vec<(usize, usize)>) {
    let lower = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    for kw in KEY_WORDS {
        let mut from = 0;
        while let Some(p) = lower[from..].find(kw) {
            let mut i = from + p + kw.len();
            from = i;
            // Rest of the key name (`_KEY`, `Hash`, ...), then closing quote / spaces.
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-'))
            {
                i += 1;
            }
            while i < bytes.len() && matches!(bytes[i], b'"' | b'\'' | b'`' | b' ' | b'\t' | b']') {
                i += 1;
            }
            let op_len = if line[i..].starts_with(":=") || line[i..].starts_with("=>") {
                2
            } else if i < bytes.len() && matches!(bytes[i], b'=' | b':') {
                1
            } else {
                continue;
            };
            i += op_len;
            if i < bytes.len() && bytes[i] == b'=' {
                continue; // `==` comparison
            }
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            if i >= bytes.len() {
                continue;
            }
            if let Some(q) = b"\"'`".iter().copied().find(|q| *q == bytes[i]) {
                let vs = i + 1;
                if let Some(len) = line[vs..].find(q as char) {
                    let v = &line[vs..vs + len];
                    if v.len() >= 8 && !v.contains(char::is_whitespace) && !v.starts_with("${") {
                        out.push((vs, vs + len));
                    }
                }
                continue;
            }
            let ve = line[i..]
                .find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '#'))
                .map_or(line.len(), |e| i + e);
            let v = &line[i..ve];
            let plain = v
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-+/=.!@$%^&*~".contains(c));
            let has_digit = v.chars().any(|c| c.is_ascii_digit());
            let code_like = v.starts_with('$') || v.contains("::") || v.ends_with('.');
            if plain && !code_like && (v.len() >= 16 || (v.len() >= 8 && has_digit)) {
                out.push((i, ve));
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn secret_files() {
        for p in [
            ".env",
            "apps/api/.env.local",
            "deploy/prod.env",
            "certs/server.pem",
            "keys/app.key",
            "home/.ssh/config",
            "id_ed25519",
            "id_rsa.pub",
            ".npmrc",
            "config/credentials.json",
            "secrets.yaml",
            "infra/terraform.tfstate",
            "infra/prod.tfvars",
            "gcp/service-account-prod.json",
        ] {
            assert!(is_secret_file(p), "{p}");
        }
        for p in [
            ".env.example",
            "apps/web/.env.sample",
            "src/main.rs",
            "src/secret_store.rs",
            "docs/keys.md",
            "README.md",
            "Makefile",
            "src/token.rs",
        ] {
            assert!(!is_secret_file(p), "{p}");
        }
    }

    #[test]
    fn known_prefixes() {
        for s in [
            "sk-proj-abcdefghijklmnopqrstuvwxyz0123",
            "AKIAIOSFODNN7EXAMPLE",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "xoxb-1234567890-abcdefghij",
            "sk_live_abcdefghijklmnop",
            "AIzaSyA1234567890abcdefghijklmnopqrstu",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
        ] {
            let line = format!("let k = {s};");
            let r = redact_secrets(&line);
            assert_eq!(r.count, 1, "{s}");
            assert_eq!(r.text, format!("let k = {REDACTED};"), "{s}");
        }
    }

    #[test]
    fn private_key_block_collapses() {
        let t = "a\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow\nxyz\n-----END RSA PRIVATE KEY-----\nb";
        let r = redact_secrets(t);
        assert_eq!(r.text, format!("a\n{REDACTED}\nb"));
        assert_eq!(r.count, 1);
    }

    #[test]
    fn url_password() {
        let r = redact_secrets("DATABASE_URL=postgres://app:s3cretPass@db:5432/x");
        assert_eq!(
            r.text,
            format!("DATABASE_URL=postgres://app:{REDACTED}@db:5432/x")
        );
        // No password: untouched.
        let r = redact_secrets("postgres://postgres@localhost:5432/warptalk");
        assert_eq!(r.count, 0);
    }

    #[test]
    fn assignments() {
        let r = redact_secrets(r#"  "apiKey": "abc123def456ghi","#);
        assert_eq!(r.text, format!(r#"  "apiKey": "{REDACTED}","#));
        let r = redact_secrets("password = 'hunter2hunter2'");
        assert_eq!(r.text, format!("password = '{REDACTED}'"));
        let r = redact_secrets("JWT_SECRET=supersecretvalue123");
        assert_eq!(r.text, format!("JWT_SECRET={REDACTED}"));
    }

    #[test]
    fn code_is_left_alone() {
        for l in [
            "let token = get_token(&cfg)?;",
            "pub password: Option<String>,",
            "if token == expected {",
            "fn api_key(&self) -> &str { &self.api_key }",
            "token: String,",
            "secret = ${JWT_SECRET}",
            "let hash = \"3f786850e387550fdab836ed7e6dc881de23001b\";",
            "use warptalk_kernel::secrets::redact_secrets;",
            "const VeryLongIdentifierNameForTestingPurposesOnly: u32 = 1;",
            "password: \"short\"",
        ] {
            assert_eq!(redact_secrets(l).count, 0, "{l}");
        }
    }

    #[test]
    fn high_entropy_token() {
        let r = redact_secrets("key: Zx8Kq2Lm9Vb4Nr7Tp1Wy6Hs3Jd5Fg0Qa");
        assert_eq!(r.count, 1);
    }
}
