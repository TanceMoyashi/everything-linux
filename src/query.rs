//! Search query parsing and matching.

use regex::{Regex, RegexBuilder};

use crate::index::Entry;

#[derive(Debug, Clone)]
pub struct Query {
    expression: Option<Node>,
    pub regex: Option<Regex>,
    pub case_sensitive: bool,
    /// The query as given, kept for logging/debugging.
    #[allow(dead_code)]
    pub raw: String,
}

#[derive(Debug, Clone)]
enum Node {
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Substr(String),
    Ext(Vec<String>),
    Date(Bounds<i64>),
    Size(Bounds<u128>),
}

#[derive(Debug, Clone)]
struct Bounds<T> {
    min: Option<T>,
    max: Option<T>,
}

impl<T: Ord> Bounds<T> {
    fn contains(&self, value: T) -> bool {
        self.min.as_ref().map_or(true, |min| &value >= min)
            && self.max.as_ref().map_or(true, |max| &value <= max)
    }
}

pub fn parse(input: &str, regex_mode: bool, case_sensitive: bool) -> Result<Query, String> {
    if regex_mode {
        // Whitespace is meaningful in regex mode, including at the edges.
        if input.is_empty() {
            return Err("empty query".to_string());
        }
        let re = RegexBuilder::new(input)
            .case_insensitive(!case_sensitive)
            .build()
            .map_err(|e| format!("invalid regex: {}", e))?;
        return Ok(Query {
            expression: None,
            regex: Some(re),
            case_sensitive,
            raw: input.to_string(),
        });
    }

    let raw = input.trim().to_string();
    let tokens = tokenize(&raw)?;
    let mut parser = Parser {
        tokens: tokens.into_iter().peekable(),
        case_sensitive,
        // Capture the clock once so relative dates agree across a query.
        now: unsafe { libc::time(std::ptr::null_mut()) },
    };
    if parser.tokens.peek().is_none() {
        return Err("empty query".to_string());
    }
    let expression = parser.parse_or()?;
    if parser.tokens.next().is_some() {
        return Err("unexpected token after expression".to_string());
    }
    Ok(Query {
        expression: Some(expression),
        regex: None,
        case_sensitive,
        raw,
    })
}

#[derive(Debug)]
enum Token {
    Or,
    Open,
    Close,
    Not,
    Term { text: String, quoted: bool },
}

fn tokenize(input: &str) -> Result<Vec<(Token, bool)>, String> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();
    let mut separated = false;
    while let Some(ch) = chars.peek().copied() {
        if ch.is_whitespace() {
            chars.next();
            separated = true;
            continue;
        }
        let token = match ch {
            '|' => Token::Or,
            '<' => Token::Open,
            '>' => Token::Close,
            '!' => Token::Not,
            _ => {
                let mut text = String::new();
                let mut quoted = false;
                let mut quote_start = None;
                let mut filter_comparison = false;
                while let Some(ch) = chars.peek().copied() {
                    if ch == '"' {
                        if filter_comparison {
                            return Err(
                                "unexpected quote in dm: or size: comparison filter".to_string()
                            );
                        }
                        quoted = true;
                        // Reject empty phrases before they can change how adjacent operators bind.
                        if let Some(start) = quote_start.take() {
                            if text.len() == start {
                                return Err("empty quoted phrase in query".to_string());
                            }
                        } else {
                            quote_start = Some(text.len());
                        }
                    } else if quote_start.is_none()
                        && (ch.is_whitespace() || matches!(ch, '|' | '<' | '>'))
                    {
                        // A leading comparison sign belongs to an unquoted date or size value.
                        if !quoted
                            && matches!(ch, '<' | '>')
                            && (text.eq_ignore_ascii_case("dm:")
                                || text.eq_ignore_ascii_case("size:"))
                        {
                            text.push(ch);
                            filter_comparison = true;
                        } else {
                            break;
                        }
                    } else {
                        text.push(ch);
                    }
                    chars.next();
                }
                if quote_start.is_some() {
                    return Err("unterminated quote in query".to_string());
                }
                tokens.push((Token::Term { text, quoted }, separated));
                separated = false;
                continue;
            }
        };
        chars.next();
        tokens.push((token, separated));
        separated = false;
    }
    Ok(tokens)
}

struct Parser {
    tokens: std::iter::Peekable<std::vec::IntoIter<(Token, bool)>>,
    case_sensitive: bool,
    now: libc::time_t,
}

impl Parser {
    fn parse_or(&mut self) -> Result<Node, String> {
        let first = self.parse_and()?;
        if !matches!(self.tokens.peek(), Some((Token::Or, _))) {
            return Ok(first);
        }
        let mut alternatives = vec![first];
        while matches!(self.tokens.peek(), Some((Token::Or, _))) {
            self.tokens.next();
            alternatives.push(self.parse_and()?);
        }
        Ok(Node::Or(alternatives))
    }

    fn parse_and(&mut self) -> Result<Node, String> {
        let mut predicates = Vec::new();
        let mut exts = Vec::new();
        loop {
            match self.parse_unary()? {
                // Preserve the 0.1 union rule for positive ext filters in this AND chain.
                Node::Ext(values) => exts.extend(values),
                predicate => predicates.push(predicate),
            }
            if !matches!(
                self.tokens.peek(),
                Some((Token::Open | Token::Not | Token::Term { .. }, true))
            ) {
                break;
            }
        }
        if !exts.is_empty() {
            predicates.push(Node::Ext(exts));
        }
        // Keep each AND chain intact, including a group with a single extension filter.
        Ok(Node::And(predicates))
    }

    fn parse_unary(&mut self) -> Result<Node, String> {
        let mut negate = false;
        while matches!(self.tokens.peek(), Some((Token::Not, _))) {
            self.tokens.next();
            negate = !negate;
        }
        let node = match self.tokens.next() {
            Some((Token::Open, _)) => {
                let node = self.parse_or()?;
                if !matches!(self.tokens.next(), Some((Token::Close, _))) {
                    return Err("expected '>' to close group".to_string());
                }
                node
            }
            Some((Token::Term { text, quoted }, _)) => self.parse_term(text, quoted)?,
            _ => return Err("expected query predicate".to_string()),
        };
        Ok(if negate {
            Node::Not(Box::new(node))
        } else {
            node
        })
    }

    fn parse_term(&self, text: String, quoted: bool) -> Result<Node, String> {
        if !quoted {
            if let Some((prefix, value)) = text.split_once(':') {
                match prefix.to_ascii_lowercase().as_str() {
                    "ext" => {
                        let exts: Vec<_> = value
                            .split([';', ','])
                            .map(|ext| ext.trim().trim_start_matches('.'))
                            .filter(|ext| !ext.is_empty())
                            .map(str::to_lowercase)
                            .collect();
                        if exts.is_empty() {
                            return Err("ext: filter with no extension".to_string());
                        }
                        return Ok(Node::Ext(exts));
                    }
                    "dm" => return parse_date(value, self.now).map(Node::Date),
                    "size" => return parse_size(value).map(Node::Size),
                    _ => {}
                }
            }
        }
        Ok(Node::Substr(if self.case_sensitive {
            text
        } else {
            text.to_lowercase()
        }))
    }
}

enum Comparison {
    Exact,
    Greater,
    GreaterEqual,
    Less,
    LessEqual,
}

fn comparison(value: &str) -> (Comparison, &str) {
    for (prefix, op) in [
        (">=", Comparison::GreaterEqual),
        ("<=", Comparison::LessEqual),
        (">", Comparison::Greater),
        ("<", Comparison::Less),
        ("=", Comparison::Exact),
    ] {
        if let Some(value) = value.strip_prefix(prefix) {
            return (op, value);
        }
    }
    (Comparison::Exact, value)
}

fn parse_date(value: &str, now: libc::time_t) -> Result<Bounds<i64>, String> {
    let invalid = || format!("invalid dm: value '{value}'");
    if let Some((start, end)) = value.split_once("..") {
        let (start, _) = date_period(start, now).ok_or_else(invalid)?;
        let (_, end) = date_period(end, now).ok_or_else(invalid)?;
        return Ok(Bounds {
            min: Some(start),
            max: Some(end),
        });
    }
    let (op, period) = comparison(value);
    let (start, end) = date_period(period, now).ok_or_else(invalid)?;
    let (min, max) = match op {
        Comparison::Exact => (Some(start), Some(end)),
        Comparison::Greater => (Some(end + 1), None),
        Comparison::GreaterEqual => (Some(start), None),
        Comparison::Less => (None, Some(start - 1)),
        Comparison::LessEqual => (None, Some(end)),
    };
    Ok(Bounds { min, max })
}

fn date_period(value: &str, now: libc::time_t) -> Option<(i64, i64)> {
    if value.eq_ignore_ascii_case("today") || value.eq_ignore_ascii_case("yesterday") {
        let day = local_day(now)? - i64::from(value.eq_ignore_ascii_case("yesterday"));
        return Some((day, day));
    }
    fn component(text: &str, width: usize) -> Option<i64> {
        if text.len() != width || !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.parse().ok()
    }

    let separator = if value.contains('/') { '/' } else { '-' };
    let mut parts = value.split(separator);
    let year = component(parts.next()?, 4)?;
    if year == 0 {
        return None;
    }
    let Some(month) = parts.next() else {
        return Some((days_from_civil(year, 1, 1), days_from_civil(year, 12, 31)));
    };
    let month = component(month, 2)?;
    let last_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return None,
    };
    let Some(day) = parts.next() else {
        return Some((
            days_from_civil(year, month, 1),
            days_from_civil(year, month, last_day),
        ));
    };
    let day = component(day, 2)?;
    if !(1..=last_day).contains(&day) || parts.next().is_some() {
        return None;
    }
    let day = days_from_civil(year, month, day);
    Some((day, day))
}

// Howard Hinnant's days-from-civil algorithm, with 1970-01-01 as day zero.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_from_march = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn local_day(seconds: libc::time_t) -> Option<i64> {
    let mut time = std::mem::MaybeUninit::<libc::tm>::uninit();
    // localtime_r initializes the output only on success.
    if unsafe { libc::localtime_r(&seconds, time.as_mut_ptr()) }.is_null() {
        return None;
    }
    let time = unsafe { time.assume_init() };
    Some(days_from_civil(
        i64::from(time.tm_year) + 1900,
        i64::from(time.tm_mon) + 1,
        i64::from(time.tm_mday),
    ))
}

fn parse_size(value: &str) -> Result<Bounds<u128>, String> {
    let invalid = || format!("invalid size: value '{value}'");
    if let Some((start, end)) = value.split_once("..") {
        return Ok(Bounds {
            min: Some(byte_count(start).ok_or_else(invalid)?),
            max: Some(byte_count(end).ok_or_else(invalid)?),
        });
    }
    let (op, amount) = comparison(value);
    let bytes = byte_count(amount).ok_or_else(invalid)?;
    let (min, max) = match op {
        Comparison::Exact => (Some(bytes), Some(bytes)),
        Comparison::Greater => match bytes.checked_add(1) {
            Some(min) => (Some(min), None),
            None => (Some(1), Some(0)),
        },
        Comparison::GreaterEqual => (Some(bytes), None),
        Comparison::Less => match bytes.checked_sub(1) {
            Some(max) => (None, Some(max)),
            None => (Some(1), Some(0)),
        },
        Comparison::LessEqual => (None, Some(bytes)),
    };
    Ok(Bounds { min, max })
}

fn byte_count(value: &str) -> Option<u128> {
    let unit_start = value
        .find(|ch: char| ch.is_ascii_alphabetic())
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(unit_start);
    let scale = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1u128,
        "kb" => 1 << 10,
        "mb" => 1 << 20,
        "gb" => 1 << 30,
        "tb" => 1 << 40,
        _ => return None,
    };
    let (whole, fraction) = match number.split_once('.') {
        Some((whole, fraction)) if !fraction.is_empty() => (whole, fraction),
        Some(_) => return None,
        None => (number, ""),
    };
    if whole.is_empty() || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let whole = whole.parse::<u128>().ok()?.checked_mul(scale)?;
    // Multiply the fractional digits right to left to get the whole-byte
    // carry and the first sub-byte digit, without floating point or a large denominator.
    let mut carry = 0;
    let mut tenths = 0;
    for digit in fraction.bytes().rev() {
        if !digit.is_ascii_digit() {
            return None;
        }
        let product = u128::from(digit - b'0') * scale + carry;
        carry = product / 10;
        tenths = product % 10;
    }
    whole.checked_add(carry + u128::from(tenths >= 5))
}

impl Node {
    fn matches(&self, entry: &Entry, path: &str) -> bool {
        match self {
            Self::And(nodes) => nodes.iter().all(|node| node.matches(entry, path)),
            Self::Or(nodes) => nodes.iter().any(|node| node.matches(entry, path)),
            Self::Not(node) => !node.matches(entry, path),
            Self::Substr(term) => path.contains(term.as_str()),
            Self::Ext(exts) => {
                let ext = entry.ext_lower();
                exts.iter().any(|candidate| *candidate == ext)
            }
            Self::Date(bounds) => libc::time_t::try_from(entry.mtime)
                .ok()
                .and_then(local_day)
                .is_some_and(|day| bounds.contains(day)),
            Self::Size(bounds) => bounds.contains(u128::from(entry.size)),
        }
    }
}

impl Query {
    pub fn matches(&self, entry: &Entry) -> bool {
        if let Some(regex) = &self.regex {
            return regex.is_match(&entry.path);
        }
        let path = if self.case_sensitive {
            &entry.path
        } else {
            &entry.lower
        };
        self.expression
            .as_ref()
            .is_some_and(|node| node.matches(entry, path))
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
        assert!(matches!(
            q.expression,
            Some(Node::And(nodes)) if matches!(nodes.as_slice(),
                [Node::Substr(term), Node::Ext(exts)]
                    if term == "fastsh" && exts == &["rs", "toml"])
        ));
    }

    #[test]
    fn parse_quoted_phrase() {
        let q = parse("\"my file\" other", false, false).unwrap();
        assert!(matches!(
            q.expression,
            Some(Node::And(nodes)) if matches!(nodes.as_slice(),
                [Node::Substr(first), Node::Substr(second)]
                    if first == "my file" && second == "other")
        ));
    }

    #[test]
    fn empty_quoted_phrases_error() {
        for query in ["\"\"", "a \"\"", "!\"\" a", "a | \"\" b", "\"\"!a", "a\"\"b"] {
            assert_eq!(
                parse(query, false, false).unwrap_err(),
                "empty quoted phrase in query",
                "{query}"
            );
        }
    }

    #[test]
    fn quotes_in_comparison_filters_error() {
        for query in [r#"dm:<"2024""#, r#"SIZE:>=1"kb""#] {
            assert_eq!(
                parse(query, false, false).unwrap_err(),
                "unexpected quote in dm: or size: comparison filter",
                "{query}"
            );
        }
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
        assert!(matches!(
            q.expression,
            Some(Node::And(nodes)) if matches!(nodes.as_slice(),
                [Node::Substr(term)] if term == "ext:rs")
        ));
    }

    #[test]
    fn unterminated_quote_errors() {
        assert!(parse("\"abc", false, false).is_err());
    }

    #[test]
    fn bare_ext_filter_errors() {
        assert!(parse("foo ext:", false, false).is_err());
    }

    #[test]
    fn civil_day_numbers() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 1, 1), 10_957);
        assert_eq!(days_from_civil(2024, 1, 1), 19_723);
    }

    fn dated_entry(day: i64) -> Entry {
        let noon = day * 86_400 + 12 * 3_600;
        // At UTC+12 and beyond, UTC noon can fall on the next local day.
        let local = local_day(libc::time_t::try_from(noon).unwrap()).unwrap();
        Entry::new("file".to_string(), 0, noon + (day - local) * 86_400, false)
    }

    #[test]
    fn date_filters() {
        let january = dated_entry(days_from_civil(2024, 1, 31));
        let february = dated_entry(days_from_civil(2024, 2, 29));
        let march = dated_entry(days_from_civil(2024, 3, 1));
        let next_year = dated_entry(days_from_civil(2025, 1, 1));
        for (query, expected) in [
            ("DM:=2024/02/29", [false, true, false, false]),
            ("dm:2024-01-31..2024-02", [true, true, false, false]),
            ("<dm:>=2024-02>", [false, true, true, true]),
            ("dm:<2024-02", [true, false, false, false]),
            ("dm:>2024-02", [false, false, true, true]),
            ("dm:<=2024-02", [true, true, false, false]),
            ("dm:2024-02", [false, true, false, false]),
            ("dm:2024", [true, true, true, false]),
        ] {
            let query = parse(query, false, false).unwrap();
            assert_eq!(
                [&january, &february, &march, &next_year].map(|e| query.matches(e)),
                expected
            );
        }
    }

    #[test]
    fn relative_date_filters() {
        let day = days_from_civil(2024, 3, 1);
        let now = libc::time_t::try_from(dated_entry(day).mtime).unwrap();
        let today = parse_date("Today", now).unwrap();
        let yesterday = parse_date("YESTERDAY", now).unwrap();
        assert!(today.contains(day));
        assert!(!today.contains(day - 1));
        assert!(yesterday.contains(day - 1));
        assert!(!yesterday.contains(day));
    }

    #[test]
    fn invalid_dates() {
        for date in ["2024-02-30", "2023-02-29", "2024-13", "0000", "2024..=2025"] {
            assert!(
                parse(&format!("dm:{date}"), false, false).is_err(),
                "{date}"
            );
        }
    }

    #[test]
    fn size_filters() {
        for (query, size, expected) in [
            ("size:10", 10, true),
            ("size:10", 11, false),
            ("size:>10", 10, false),
            ("size:>10", 11, true),
            ("size:>=10", 10, true),
            ("size:<10", 9, true),
            ("size:<=10", 10, true),
            ("size:10..20", 20, true),
            ("size:10..20", 21, false),
            ("SIZE:1KB", 1024, true),
            ("size:=1.5kb", 1536, true),
            ("size:1.5b", 2, true),
            ("size:18446744073709551615", u64::MAX, true),
            (
                "size:>340282366920938463463374607431768211455",
                u64::MAX,
                false,
            ),
            ("size:<0", 0, false),
        ] {
            let predicate = parse(query, false, false).unwrap();
            let entry = Entry::new("file".to_string(), size, 0, false);
            assert_eq!(predicate.matches(&entry), expected, "{query}");
        }
    }

    #[test]
    fn invalid_sizes() {
        for value in ["", "1pb", "1.2.3kb", "-1", "1.", "1..", "1..>2", "1e3"] {
            assert!(
                parse(&format!("size:{value}"), false, false).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn boolean_queries() {
        for (query, yes, no) in [
            ("a | b", ["a", "b"], ["c", "d"]),
            ("a !b", ["a", "ac"], ["ab", "b"]),
            ("!ext:rs", ["a.toml", "b"], ["a.rs", "b.rs"]),
            ("<a | b> c", ["ac", "bc"], ["a", "c"]),
            ("a b | c", ["ab", "c"], ["a", "b"]),
            ("!!a", ["a", "ab"], ["b", "c"]),
            ("!<a|b>", ["c", "d"], ["a", "b"]),
            ("a!b|c", ["a!b", "c"], ["ab", "a"]),
            (r#""a|b""#, ["a|b", "xa|by"], ["a", "b"]),
            ("ext:rs ext:toml", ["a.rs", "b.toml"], ["a.txt", "b"]),
            (
                "ext:rs ext:toml !ext:rs",
                ["a.toml", "b.toml"],
                ["a.rs", "b.txt"],
            ),
            (
                "a ext:rs|b ext:toml",
                ["a.rs", "b.toml"],
                ["a.toml", "b.rs"],
            ),
        ] {
            let predicate = parse(query, false, false).unwrap();
            for path in yes {
                assert!(
                    predicate.matches(&entry(path)),
                    "{query} should match {path}"
                );
            }
            for path in no {
                assert!(
                    !predicate.matches(&entry(path)),
                    "{query} should reject {path}"
                );
            }
        }
    }

    #[test]
    fn malformed_boolean_queries() {
        for query in [
            "<a", "a>", "a|", "|a", "a||b", "!", "a !", "<>", "<  >", "a<b>",
        ] {
            assert!(parse(query, false, false).is_err(), "{query}");
        }
    }
}
