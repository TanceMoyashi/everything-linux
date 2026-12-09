//! Search query parsing and matching.
//!
//! A small subset of the ES (voidtools) search syntax, as documented at
//! https://www.voidtools.com/support/everything/command_line_interface/
//! - whitespace separates AND terms
//! - `"quoted phrase"` keeps spaces inside one term
//! - `ext:rs` or `ext:rs;toml` filters by extension
//! - a plain term is a substring match against the full path
//!   (deliberate simplification: the original matches against the name
//!   unless the term contains a path separator)
//! - regex mode treats the whole input as one regular expression

use regex::{Regex, RegexBuilder};

use crate::index::Entry;

#[derive(Debug, Clone)]
pub struct Query {
    /// substring terms, already case-folded unless `case_sensitive`
    pub terms: Vec<String>,
    /// extension filters (lowercase, no dot); empty = no filter
    pub exts: Vec<String>,
    pub regex: Option<Regex>,
    pub case_sensitive: bool,
    /// the query as given, kept for logging/debugging
    #[allow(dead_code)]
    pub raw: String,
}

pub fn parse(input: &str, regex_mode: bool, case_sensitive: bool) -> Result<Query, String> {
    if regex_mode {
        // The pattern is used completely verbatim: it arrives as a
        // JSON string value, so no transport newline is attached, and
        // leading/trailing whitespace (even a whitespace-only
        // pattern) can be meaningful in a regex.
        let raw = input.to_string();
        if raw.is_empty() {
            return Err("empty query".to_string());
        }
        let re = RegexBuilder::new(&raw)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|e| format!("invalid regex: {}", e))?;
        return Ok(Query {
            terms: Vec::new(),
            exts: Vec::new(),
            regex: Some(re),
            case_sensitive,
            raw,
        });
    }
    let raw = input.trim().to_string();
    if raw.is_empty() {
        return Err("empty query".to_string());
    }
    let mut terms = Vec::new();
    let mut exts = Vec::new();
    for (tok, quoted) in tokenize(&raw)? {
        if tok.is_empty() {
            // `""` — an empty term would match everything; skip it.
            continue;
        }
        // A quoted "ext:rs" is a literal phrase, not a filter.
        if !quoted {
            if let Some(rest) = tok.to_lowercase().strip_prefix("ext:") {
                let before = exts.len();
                for e in rest.split(|c| c == ';' || c == ',') {
                    let e = e.trim().trim_start_matches('.');
                    if !e.is_empty() {
                        exts.push(e.to_string());
                    }
                }
                if exts.len() == before {
                    return Err("ext: filter with no extension".to_string());
                }
                continue;
            }
        }
        if case_sensitive {
            terms.push(tok);
        } else {
            terms.push(tok.to_lowercase());
        }
    }
    if terms.is_empty() && exts.is_empty() {
        return Err("empty query".to_string());
    }
    Ok(Query {
        terms,
        exts,
        regex: None,
        case_sensitive,
        raw,
    })
}

/// Split on whitespace, keeping `"double quoted"` spans together.
/// Returns (token, was_quoted) pairs. An unterminated quote is an
/// error rather than silently changing the meaning of the query.
/// Note: multiple `ext:` filters union into one OR set (as in
/// `ext:rs;toml`); the AND rule applies between substring terms.
fn tokenize(input: &str) -> Result<Vec<(String, bool)>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut quoted = false;
    let mut has = false;
    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                quoted = true;
                has = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has {
                    out.push((std::mem::take(&mut cur), quoted));
                    has = false;
                    quoted = false;
                }
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if in_quotes {
        return Err("unterminated quote in query".to_string());
    }
    if has {
        out.push((cur, quoted));
    }
    Ok(out)
}

impl Query {
    pub fn matches(&self, e: &Entry) -> bool {
        if let Some(re) = &self.regex {
            return re.is_match(&e.path);
        }
        if !self.exts.is_empty() {
            let ext = e.ext_lower();
            if !self.exts.iter().any(|x| *x == ext) {
                return false;
            }
        }
        let hay = if self.case_sensitive {
            e.path.as_str()
        } else {
            e.lower.as_str()
        };
        self.terms.iter().all(|t| hay.contains(t.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> Entry {
        Entry::new(path.to_string(), 10, 100, false)
    }

    #[test]
    fn parse_terms_and_ext() {
        let q = parse("Fastsh ext:rs;toml", false, false).unwrap();
        assert_eq!(q.terms, vec!["fastsh".to_string()]);
        assert_eq!(q.exts, vec!["rs".to_string(), "toml".to_string()]);
    }

    #[test]
    fn parse_quoted_phrase() {
        let q = parse("\"my file\" other", false, false).unwrap();
        assert_eq!(q.terms, vec!["my file".to_string(), "other".to_string()]);
    }

    #[test]
    fn match_substring_and_ext() {
        let q = parse("cargo ext:toml", false, false).unwrap();
        assert!(q.matches(&entry("/home/u/proj/Cargo.toml")));
        assert!(!q.matches(&entry("/home/u/proj/Cargo.lock")));
        assert!(!q.matches(&entry("/home/u/other/readme.toml")));
    }

    #[test]
    fn match_case_sensitive() {
        let q = parse("Cargo", false, true).unwrap();
        assert!(q.matches(&entry("/home/u/Cargo.toml")));
        assert!(!q.matches(&entry("/home/u/cargo.toml")));
    }

    #[test]
    fn match_regex() {
        let q = parse(r".*\.rs$", true, false).unwrap();
        assert!(q.matches(&entry("/a/b/c.rs")));
        assert!(!q.matches(&entry("/a/b/c.rs.bak")));
    }

    #[test]
    fn empty_query_errors() {
        assert!(parse("   ", false, false).is_err());
    }

    #[test]
    fn quoted_ext_is_literal() {
        let q = parse("\"ext:rs\"", false, false).unwrap();
        assert_eq!(q.terms, vec!["ext:rs".to_string()]);
        assert!(q.exts.is_empty());
    }

    #[test]
    fn unterminated_quote_errors() {
        assert!(parse("\"abc", false, false).is_err());
    }

    #[test]
    fn bare_ext_filter_errors() {
        assert!(parse("foo ext:", false, false).is_err());
    }
}
