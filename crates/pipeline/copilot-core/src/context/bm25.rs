//! Identifier-aware tokenizer + BM25.

use std::collections::HashMap;

const K1: f32 = 1.2;
const B: f32 = 0.75;
/// Path tokens are counted this many times (a file named after the topic is a strong hint).
const PATH_BOOST: usize = 3;

const STOP: &[&str] = &[
    "the", "and", "for", "you", "are", "this", "that", "with", "have", "not", "but", "can", "was",
    "what", "how", "our", "your", "will", "would", "about", "from", "they", "there", "then", "let",
    "pub", "fn", "use", "mut", "self", "const", "var", "return", "import", "export", "function",
    "is", "it", "to", "of", "in", "on", "we", "be", "do", "an", "as", "at", "if", "or", "so", "la",
    "va", "co", "khong", "cua", "cho", "nhu", "thi", "mot", "nay", "duoc", "de", "toi", "là", "và",
    "có", "không", "của", "cho", "như", "thì", "một", "này", "được", "để", "tôi", "anh", "chị",
    "em", "bạn", "nó", "những", "các", "với", "trong", "khi", "đã", "sẽ", "đang",
];

/// Splits on non-alphanumerics; each word yields itself (lowercased) and its camelCase /
/// snake_case / digit parts, so `getUserById` matches "user" and "get user by id".
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        if word.is_empty() {
            continue;
        }
        let lower = word.to_lowercase();
        let parts = split_ident(word);
        if parts.len() > 1 {
            for p in parts {
                push(&mut out, p.to_lowercase());
            }
        }
        push(&mut out, lower);
    }
    out
}

fn push(out: &mut Vec<String>, t: String) {
    if t.chars().count() >= 2 && !STOP.contains(&t.as_str()) && t.len() <= 64 {
        out.push(t);
    }
}

fn split_ident(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    let mut parts = Vec::new();
    let mut cur = String::new();
    for i in 0..chars.len() {
        let c = chars[i];
        let prev = if i > 0 { Some(chars[i - 1]) } else { None };
        let next = chars.get(i + 1).copied();
        let boundary = match prev {
            None => false,
            Some(p) => {
                (p.is_lowercase() && c.is_uppercase())
                    || (p.is_alphabetic() && c.is_ascii_digit())
                    || (p.is_ascii_digit() && c.is_alphabetic())
                    // "HTTPServer" -> HTTP | Server
                    || (p.is_uppercase() && c.is_uppercase() && next.is_some_and(char::is_lowercase))
            }
        };
        if boundary && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

#[derive(Debug, Default)]
pub struct Bm25 {
    /// term -> postings (doc index, term frequency)
    postings: HashMap<String, Vec<(u32, u16)>>,
    doc_len: Vec<u32>,
    avg_len: f32,
}

impl Bm25 {
    /// `docs`: (path, text) per chunk, in index order.
    pub fn build<'a>(docs: impl Iterator<Item = (&'a str, &'a str)>) -> Self {
        let mut postings: HashMap<String, Vec<(u32, u16)>> = HashMap::new();
        let mut doc_len = Vec::new();
        for (i, (path, text)) in docs.enumerate() {
            let mut tf: HashMap<String, u16> = HashMap::new();
            let mut n = 0u32;
            for t in tokenize(text) {
                *tf.entry(t).or_default() += 1;
                n += 1;
            }
            for t in tokenize(path) {
                *tf.entry(t).or_default() += PATH_BOOST as u16;
                n += PATH_BOOST as u32;
            }
            for (t, f) in tf {
                postings.entry(t).or_default().push((i as u32, f));
            }
            doc_len.push(n);
        }
        let avg_len = if doc_len.is_empty() {
            1.0
        } else {
            doc_len.iter().map(|&l| l as f32).sum::<f32>() / doc_len.len() as f32
        };
        Self {
            postings,
            doc_len,
            avg_len: avg_len.max(1.0),
        }
    }

    /// Top `k` (doc index, score), best first.
    pub fn search(&self, query: &str, k: usize) -> Vec<(usize, f32)> {
        let n = self.doc_len.len() as f32;
        let mut terms = tokenize(query);
        terms.sort();
        terms.dedup();
        let mut scores: HashMap<u32, f32> = HashMap::new();
        for t in &terms {
            let Some(p) = self.postings.get(t) else {
                continue;
            };
            let df = p.len() as f32;
            let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
            for &(d, f) in p {
                let f = f as f32;
                let len = self.doc_len[d as usize] as f32;
                let s = idf * f * (K1 + 1.0) / (f + K1 * (1.0 - B + B * len / self.avg_len));
                *scores.entry(d).or_default() += s;
            }
        }
        let mut v: Vec<(usize, f32)> = scores.into_iter().map(|(d, s)| (d as usize, s)).collect();
        v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        v.truncate(k);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_split() {
        let t = tokenize("getUserById HTTPServer snake_case_name v2Api");
        for want in [
            "get",
            "user",
            "by",
            "id",
            "getuserbyid",
            "http",
            "server",
            "snake",
            "case",
            "name",
            "api",
        ] {
            assert!(t.contains(&want.to_owned()), "{want} missing from {t:?}");
        }
    }

    #[test]
    fn ranks_relevant_first() {
        let docs = [
            (
                "src/billing/invoice.rs",
                "fn create_invoice(customer: &Customer) -> Invoice { total }",
            ),
            (
                "src/auth/login.rs",
                "fn login(email: &str, password_hash: &str) -> Session",
            ),
            ("README.md", "Project overview and setup"),
        ];
        let idx = Bm25::build(docs.iter().map(|(p, t)| (*p, *t)));
        let r = idx.search("how do we create the invoice for a customer", 3);
        assert_eq!(r[0].0, 0);
        let r = idx.search("login session", 3);
        assert_eq!(r[0].0, 1);
        assert!(idx.search("kubernetes", 3).is_empty());
    }
}
