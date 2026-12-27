//! Normalized query fingerprints (spec STRATA-SYS-13-009).
//!
//! Two queries that differ only in literal values, whitespace, comments or
//! keyword case get the same fingerprint, so a workload can be ranked by
//! total CPU per query shape. Normalization works on tokens:
//! - string, integer and float literals become `?`, and a negative number
//!   (`- 5`) becomes one `?`;
//! - a run of `?` separated by commas collapses to one `?`, so `IN (1, 2)`
//!   and `IN (1, 2, 3)` share a fingerprint;
//! - attribute subscripts keep their key (`attributes['region']`): a
//!   different key reads a different column, so it is a different query;
//! - so does a `GROUP BY` position: `GROUP BY 1` and `GROUP BY 2` group by
//!   different columns (`ORDER BY` positions are literals here, as they were
//!   before `GROUP BY` had positions);
//! - unquoted identifiers and keywords are lowercased; quoted identifiers
//!   keep their case.
//!
//! The fingerprint is FNV-1a 64 of the normalized text. It is stable across
//! processes, versions and platforms; changing it needs a changelog entry,
//! since stored query logs would no longer group with new entries.
//!
//! [`identify`] also returns the query's [`PlanKey`], from the same tokens.

use stratadb_common::codec::Encoder;

use crate::lexer::{tokenize, Tok, Token};
use crate::parser::{is_late_word, is_reserved};

/// Longest normalized text kept (longer text is still hashed in full).
pub const MAX_NORMALIZED_BYTES: usize = 4096;

/// A query's normalized text and its 64-bit fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    pub hash: u64,
    /// Normalized text, truncated to [`MAX_NORMALIZED_BYTES`] on a character
    /// boundary.
    pub normalized: String,
}

impl Fingerprint {
    /// The hash as 16 lowercase hex digits.
    pub fn hex(&self) -> String {
        format!("{:016x}", self.hash)
    }

    fn of(mut normalized: String) -> Self {
        let hash = fnv1a(normalized.as_bytes());
        if normalized.len() > MAX_NORMALIZED_BYTES {
            let mut end = MAX_NORMALIZED_BYTES;
            while !normalized.is_char_boundary(end) {
                end -= 1;
            }
            normalized.truncate(end);
        }
        Self { hash, normalized }
    }
}

/// FNV-1a, 64-bit.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[derive(Debug, Clone, PartialEq)]
enum Part {
    Placeholder,
    Text(String),
    Comma,
    Minus,
}

/// Identifies a query's plan: texts have the same key when they differ only
/// in white space, comments and the case of keywords and function names.
/// Everything else is kept as written: literals with their type, quoted
/// names, and the case of names, since an output alias is a name.
///
/// Texts with the same key are parsed the same way, so they have the same
/// plan (and fail alike, except for the positions in error messages).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PlanKey(Box<[u8]>);

impl PlanKey {
    /// Heap bytes, for cache budgets.
    pub fn heap_bytes(&self) -> usize {
        self.0.len()
    }

    /// One tag per token, with its value where it has one: two token streams
    /// have the same key only when their values are the same.
    fn of(toks: &[Token]) -> Self {
        let mut e = Encoder::from_vec(Vec::with_capacity(toks.len() * 4));
        for (i, t) in toks.iter().enumerate() {
            match &t.tok {
                Tok::Ident(s) => {
                    let after = i.checked_sub(1).map(|j| &toks[j].tok);
                    let follows =
                        |w: &str| matches!(after, Some(Tok::Ident(a)) if a.eq_ignore_ascii_case(w));
                    let call = toks.get(i + 1).is_some_and(|t| t.tok == Tok::LParen);
                    // `AS` may give any word as the output's name, and some
                    // reserved words can name it where a key starts.
                    let key_starts = follows("BY") || after == Some(&Tok::Comma);
                    let alias = follows("AS") || (is_late_word(s) && key_starts);
                    e.put_u8(1);
                    if !alias && (call || is_reserved(s)) {
                        e.put_str(&s.to_ascii_lowercase());
                    } else {
                        e.put_str(s);
                    }
                }
                Tok::QuotedIdent(s) => {
                    e.put_u8(2);
                    e.put_str(s);
                }
                Tok::Str(s) => {
                    e.put_u8(3);
                    e.put_str(s);
                }
                Tok::Int(v) => {
                    e.put_u8(4);
                    e.put_u64(*v as u64);
                }
                Tok::Float(v) => {
                    e.put_u8(5);
                    e.put_u64(v.to_bits());
                }
                Tok::Comma => e.put_u8(6),
                Tok::LParen => e.put_u8(7),
                Tok::RParen => e.put_u8(8),
                Tok::LBracket => e.put_u8(9),
                Tok::RBracket => e.put_u8(10),
                Tok::Dot => e.put_u8(11),
                Tok::Star => e.put_u8(12),
                Tok::Eq => e.put_u8(13),
                Tok::Ne => e.put_u8(14),
                Tok::Lt => e.put_u8(15),
                Tok::Le => e.put_u8(16),
                Tok::Gt => e.put_u8(17),
                Tok::Ge => e.put_u8(18),
                Tok::Semi => e.put_u8(19),
                Tok::Minus => e.put_u8(20),
                Tok::Eof => {}
            }
        }
        Self(e.into_inner().into())
    }
}

/// Fingerprint of `sql` and the key of its plan (`None` for text the lexer
/// rejects), from one pass over the text.
pub fn identify(sql: &str) -> (Fingerprint, Option<PlanKey>) {
    match tokenize(sql) {
        Ok(toks) => (
            Fingerprint::of(normalize_tokens(sql, &toks)),
            Some(PlanKey::of(&toks)),
        ),
        Err(_) => (Fingerprint::of(collapse(sql)), None),
    }
}

/// Normalized text of `sql`. Text the lexer rejects is normalized by
/// collapsing whitespace and lowercasing, so failed queries still group.
pub fn normalize(sql: &str) -> String {
    match tokenize(sql) {
        Ok(toks) => normalize_tokens(sql, &toks),
        Err(_) => collapse(sql),
    }
}

fn collapse(sql: &str) -> String {
    sql.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_tokens(sql: &str, toks: &[Token]) -> String {
    let mut parts: Vec<Part> = Vec::with_capacity(toks.len());
    let mut positions = GroupPositions::default();
    for (i, t) in toks.iter().enumerate() {
        let prev = i.checked_sub(1).map(|j| &toks[j].tok);
        let next = toks.get(i + 1).map(|t| &t.tok);
        let position = positions.is_position(prev, &t.tok, next);
        let part = match &t.tok {
            Tok::Eof => break,
            Tok::Int(n) if position => Part::Text(n.to_string()),
            // A subscript key names a column: keep it.
            Tok::Str(s) if prev == Some(&Tok::LBracket) && next == Some(&Tok::RBracket) => {
                Part::Text(format!("'{}'", s.replace('\'', "''")))
            }
            Tok::Str(_) | Tok::Int(_) | Tok::Float(_) => {
                // `- 5` (unary minus) is one literal.
                if parts.last() == Some(&Part::Minus) && !value_before_minus(&parts) {
                    parts.pop();
                }
                // `?, ?` collapses to one `?`.
                if parts.last() == Some(&Part::Comma)
                    && parts.len() >= 2
                    && parts[parts.len() - 2] == Part::Placeholder
                {
                    parts.pop();
                    continue;
                }
                Part::Placeholder
            }
            Tok::Ident(s) => Part::Text(s.to_ascii_lowercase()),
            Tok::QuotedIdent(s) => Part::Text(format!("\"{}\"", s.replace('"', "\"\""))),
            Tok::Comma => Part::Comma,
            Tok::Minus => Part::Minus,
            Tok::LParen => Part::Text("(".into()),
            Tok::RParen => Part::Text(")".into()),
            Tok::LBracket => Part::Text("[".into()),
            Tok::RBracket => Part::Text("]".into()),
            Tok::Dot => Part::Text(".".into()),
            Tok::Star => Part::Text("*".into()),
            Tok::Eq => Part::Text("=".into()),
            Tok::Ne => Part::Text("!=".into()),
            Tok::Lt => Part::Text("<".into()),
            Tok::Le => Part::Text("<=".into()),
            Tok::Gt => Part::Text(">".into()),
            Tok::Ge => Part::Text(">=".into()),
            Tok::Semi => Part::Text(";".into()),
        };
        parts.push(part);
    }
    // A trailing `;` does not change the query.
    while parts.last() == Some(&Part::Text(";".into())) {
        parts.pop();
    }
    let mut out = String::with_capacity(sql.len());
    for (i, p) in parts.iter().enumerate() {
        let s = text(p);
        if i > 0 {
            let prev = text(&parts[i - 1]);
            // `count(` and `attributes[` attach to their name; `in (` does not.
            let call = matches!(s, "(" | "[") && is_name(prev) && !is_keyword(prev);
            let tight =
                matches!(s, "," | ")" | "]" | ".") || matches!(prev, "(" | "[" | ".") || call;
            if !tight {
                out.push(' ');
            }
        }
        out.push_str(s);
    }
    out
}

/// Follows the tokens of a query to find the positions in its `GROUP BY`.
#[derive(Default)]
struct GroupPositions {
    in_group_by: bool,
    /// Brackets open since `GROUP BY`.
    depth: usize,
}

impl GroupPositions {
    /// Whether `tok`, the next token of the query, is an integer that is a
    /// whole `GROUP BY` key.
    fn is_position(&mut self, prev: Option<&Tok>, tok: &Tok, next: Option<&Tok>) -> bool {
        let is = |t: Option<&Tok>, words: &[&str]| matches!(t, Some(Tok::Ident(s)) if words.iter().any(|w| s.eq_ignore_ascii_case(w)));
        const ENDS: &[&str] = &["having", "order", "limit"];
        if is(Some(tok), &["by"]) && is(prev, &["group"]) {
            (self.in_group_by, self.depth) = (true, 0);
        } else if self.depth == 0 && is(Some(tok), ENDS) {
            self.in_group_by = false;
        }
        match tok {
            Tok::LParen | Tok::LBracket => self.depth += 1,
            Tok::RParen | Tok::RBracket => self.depth = self.depth.saturating_sub(1),
            _ => {}
        }
        matches!(tok, Tok::Int(_))
            && self.in_group_by
            && self.depth == 0
            && (prev == Some(&Tok::Comma) || is(prev, &["by"]))
            && (matches!(next, Some(Tok::Comma | Tok::Semi | Tok::Eof)) || is(next, ENDS))
    }
}

fn text(p: &Part) -> &str {
    match p {
        Part::Placeholder => "?",
        Part::Text(t) => t.as_str(),
        Part::Comma => ",",
        Part::Minus => "-",
    }
}

fn is_name(t: &str) -> bool {
    !t.is_empty()
        && t.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '"')
}

/// Whether the token before a `-` ends a value (then the `-` is binary).
fn value_before_minus(parts: &[Part]) -> bool {
    match parts.len().checked_sub(2).map(|i| &parts[i]) {
        Some(Part::Placeholder) => true,
        Some(Part::Text(t)) => t == ")" || t == "]" || (is_name(t) && !is_keyword(t)),
        _ => false,
    }
}

/// Keywords after which a `-` starts a negative literal.
fn is_keyword(t: &str) -> bool {
    matches!(
        t,
        "select"
            | "where"
            | "and"
            | "or"
            | "not"
            | "in"
            | "limit"
            | "by"
            | "interval"
            | "between"
            | "like"
            | "ilike"
            | "is"
            | "timestamp"
            | "then"
            | "else"
            | "when"
            | "from"
            | "on"
            | "as"
            | "having"
            | "distinct"
    )
}

/// Fingerprint of `sql`.
pub fn fingerprint(sql: &str) -> Fingerprint {
    Fingerprint::of(normalize(sql))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(s: &str) -> u64 {
        fingerprint(s).hash
    }

    #[test]
    fn literals_whitespace_case_and_comments_do_not_matter() {
        let a = "SELECT count(*) FROM logs WHERE service = 'auth' AND event_time >= 5 LIMIT 10";
        let b = "select   COUNT(*)\nfrom LOGS -- dashboard\n where service='billing' and event_time >= 99 limit 1;";
        assert_eq!(fp(a), fp(b));
        assert_eq!(
            normalize(a),
            "select count(*) from logs where service = ? and event_time >= ? limit ?"
        );
    }

    #[test]
    fn lists_and_negative_numbers_collapse() {
        assert_eq!(
            fp("SELECT * FROM logs WHERE attributes['code'] IN (1, 2, 3)"),
            fp("SELECT * FROM logs WHERE attributes['code'] IN (7)")
        );
        assert_eq!(
            normalize("SELECT * FROM logs WHERE x IN (1, -2, 3)"),
            "select * from logs where x in (?)"
        );
        assert_eq!(
            fp("SELECT * FROM logs WHERE attributes['t'] > -5"),
            fp("SELECT * FROM logs WHERE attributes['t'] > 5")
        );
        // Binary minus is kept.
        assert_eq!(
            normalize("SELECT a - 1 FROM logs"),
            "select a - ? from logs"
        );
    }

    #[test]
    fn structure_changes_the_fingerprint() {
        let base = fp("SELECT * FROM logs WHERE attributes['region'] = 'eu'");
        // Different column (subscript key).
        assert_ne!(
            base,
            fp("SELECT * FROM logs WHERE attributes['user'] = 'eu'")
        );
        // Different operator, table, projection.
        assert_ne!(
            base,
            fp("SELECT * FROM logs WHERE attributes['region'] != 'eu'")
        );
        assert_ne!(
            base,
            fp("SELECT * FROM system.query_log WHERE attributes['region'] = 'eu'")
        );
        assert_ne!(
            base,
            fp("SELECT body FROM logs WHERE attributes['region'] = 'eu'")
        );
        // Quoted identifiers keep their case.
        assert_ne!(fp("SELECT \"A\" FROM logs"), fp("SELECT \"a\" FROM logs"));
    }

    fn key(s: &str) -> PlanKey {
        let (fp, key) = identify(s);
        assert_eq!(fp, fingerprint(s), "{s}");
        key.unwrap()
    }

    #[test]
    fn a_plan_key_ignores_only_how_a_query_is_written() {
        let base = "SELECT Count(*) AS N, time_bucket(INTERVAL '1 minute', event_time) AS \"Bucket\" \
                    FROM logs WHERE body = 'It''s' AND attributes['a'] IN (1, -2.5) GROUP BY service ORDER BY N;";
        let written = "select count( * ) as N,TIME_BUCKET(interval '1 minute',event_time) As \"Bucket\"\n\
                       FROM logs -- N, 'x'\n where body == 'It''s' and attributes ['a'] in(1,- 2.50)\tgroup by service order by N ;";
        assert_eq!(key(base), key(written));
        for (from, to) in [
            ("AS N", "AS n"),
            ("BY N", "BY n"),
            ("\"Bucket\"", "\"bucket\""),
            ("\"Bucket\"", "Bucket"),
            ("'It''s'", "'it''s'"),
            ("'It''s'", "'It''s '"),
            ("'1 minute'", "'1  minute'"),
            ("body =", "body !="),
            ("(1,", "(1.0,"),
            ("(1,", "('1',"),
            ("(1,", "(1, 1,"),
            ("-2.5", "2.5"),
            ("['a']", "['A']"),
            ("FROM", "FROM FROM"),
            (" AND ", " OR "),
            (";", ""),
        ] {
            assert!(base.contains(from), "{from}");
            assert_ne!(key(base), key(&base.replace(from, to)), "{from} -> {to}");
        }
        // A word after `AS` is a name, whatever it means elsewhere, and so
        // is an unknown word that is not called.
        for (a, b) in [
            (
                "SELECT body AS Select FROM logs",
                "SELECT body AS select FROM logs",
            ),
            (
                "SELECT body AS Count FROM logs",
                "SELECT body AS count FROM logs",
            ),
            (
                "SELECT min(body) AS min, max(body) AS Min FROM logs ORDER BY min",
                "SELECT min(body) AS min, max(body) AS Min FROM logs ORDER BY Min",
            ),
            // Reserved, and still the name of an output (ADR-0074).
            (
                "SELECT min(body) AS having, max(body) AS Having FROM logs ORDER BY having",
                "SELECT min(body) AS having, max(body) AS Having FROM logs ORDER BY Having",
            ),
            (
                "SELECT body AS a, service AS distinct FROM logs GROUP BY a, distinct",
                "SELECT body AS a, service AS distinct FROM logs GROUP BY a, Distinct",
            ),
            // Which column a key is.
            (
                "SELECT body, service FROM logs GROUP BY 1, 2",
                "SELECT body, service FROM logs GROUP BY 2, 1",
            ),
            (
                "SELECT count(body) FROM logs",
                "SELECT count(DISTINCT body) FROM logs",
            ),
            (
                "SELECT service FROM logs",
                "SELECT DISTINCT service FROM logs",
            ),
        ] {
            assert_ne!(key(a), key(b), "{a} / {b}");
        }
        assert_eq!(
            key("SELECT DISTINCT body FROM logs WHERE body NOT BETWEEN 1 AND 2"),
            key("select distinct body FROM logs where body not between 1 and 2")
        );
        assert_eq!(
            key("SELECT service, Count(Distinct body) FROM logs GROUP BY 1 HAVING MAX(body) > 1"),
            key("SELECT service, count(DISTINCT body) FROM logs group by 1 having max(body) > 1")
        );
        // Where one value ends is part of the key.
        assert_ne!(
            key("SELECT 'a','b' FROM logs"),
            key("SELECT 'a'',''b' FROM logs")
        );
        assert!(identify("SELECT # FROM logs").1.is_none());
        assert_eq!(
            identify("SELECT # FROM logs").0,
            fingerprint("SELECT # FROM logs")
        );
    }

    /// `q` with those letters outside quoted text in the other case for which
    /// `flip` says so.
    fn respell(q: &str, flip: &[bool]) -> String {
        let mut quote = None;
        let mut flips = flip.iter().cycle();
        q.chars()
            .map(|c| {
                match quote {
                    Some(q) if q == c => quote = None,
                    None if c == '\'' || c == '"' => quote = Some(c),
                    _ => {}
                }
                if quote.is_some() || !c.is_ascii_alphabetic() || !flips.next().unwrap() {
                    c
                } else if c.is_ascii_lowercase() {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                }
            })
            .collect()
    }

    proptest::proptest! {
        /// Whatever letters change their case: texts that share a key parse
        /// to the same statement.
        #[test]
        fn texts_with_one_key_are_one_query(
            q in proptest::sample::select(vec![
                "SELECT body AS a, service AS A FROM logs ORDER BY a",
                "SELECT max(body) AS min, min(body) AS Min FROM logs ORDER BY min DESC",
                "SELECT body AS desc, service AS Desc FROM logs LIMIT 1",
                "SELECT count(*) AS count FROM logs GROUP BY service ORDER BY count",
                "SELECT body AS as FROM logs WHERE NOT body IS NULL",
                "SELECT body AS having, service AS Having FROM logs ORDER BY having, Having",
                "SELECT body AS distinct, service AS Distinct FROM logs ORDER BY service, distinct, Distinct",
                "SELECT max(body) AS a, service AS A FROM logs GROUP BY A HAVING a BETWEEN 1 AND 2 AND A > 'x'",
                "SELECT DISTINCT service AS between, body AS Between FROM logs ORDER BY Between, between",
            ]),
            flip in proptest::collection::vec(proptest::bool::weighted(0.1), 60),
        ) {
            let other = respell(q, &flip);
            let read = |s: &str| {
                let lim = crate::parser::ParseLimits::default();
                match crate::parser::parse(s, &lim) {
                    Ok(stmt) => format!("{stmt:?}"),
                    // Its position is that of the text.
                    Err(e) => format!("{:?}", e.kind()),
                }
            };
            proptest::prop_assert!(read(q).starts_with("Statement"));
            if key(q) == key(&other) {
                proptest::prop_assert_eq!(read(q), read(&other));
            }
        }
    }

    #[test]
    fn stable_values_and_unlexable_text() {
        // Pinned: a change breaks grouping with stored query logs.
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(
            fingerprint("SELECT 1 FROM logs").hex(),
            format!("{:016x}", fnv1a(b"select ? from logs"))
        );
        // The lexer rejects `#`; the text is still normalized and hashed.
        assert_eq!(normalize("SELECT  #  FROM\tlogs"), "select # from logs");
        assert_eq!(fp("SELECT # FROM logs"), fp("select   #   from logs"));
    }

    #[test]
    fn group_by_positions_are_part_of_the_query() {
        let by = |k: &str| format!("SELECT service, severity, count(*) FROM logs GROUP BY {k}");
        assert_ne!(fp(&by("1")), fp(&by("2")));
        assert_ne!(fp(&by("1")), fp(&by("1, 2")));
        assert_eq!(fp(&by("1, 2")), fp(&by("1,2 ;")));
        assert_eq!(
            normalize(&by("1, service HAVING count(*) > 5 ORDER BY 2 LIMIT 3")),
            "select service, severity, count(*) from logs group by 1, service \
             having count(*) > ? order by ? limit ?"
        );
        // Any other number in GROUP BY is a literal, as before.
        assert_eq!(
            normalize(&by("attributes['a'] = 1, (1), 2 = 3")),
            "select service, severity, count(*) from logs group by attributes['a'] = ?, \
             (?), ? = ?"
        );
    }

    #[test]
    fn new_forms_differ_and_old_queries_keep_their_fingerprint() {
        let forms = [
            "SELECT service FROM logs",
            "SELECT DISTINCT service FROM logs",
            "SELECT service FROM logs GROUP BY service",
            "SELECT service FROM logs GROUP BY service HAVING count(*) > 1",
            "SELECT service FROM logs GROUP BY service HAVING count(*) < 1",
            "SELECT service FROM logs WHERE severity_number BETWEEN 1 AND 5",
            "SELECT service FROM logs WHERE severity_number NOT BETWEEN 1 AND 5",
            "SELECT service FROM logs WHERE severity_number >= 1 AND severity_number <= 5",
        ];
        for (i, a) in forms.iter().enumerate() {
            for b in &forms[..i] {
                assert_ne!(fp(a), fp(b), "{a} / {b}");
            }
        }
        assert_eq!(
            fp("SELECT body FROM logs WHERE severity_number BETWEEN 1 AND 5"),
            fp("select body from logs where severity_number between -7 and 9")
        );
        // Values written by the version before these forms.
        for (sql, hex) in [
            ("SELECT count(*) FROM logs", "6f2fc661372a37e0"),
            (
                "SELECT service, count(*) AS n FROM logs WHERE severity = 'ERROR' \
                 GROUP BY service ORDER BY 2 DESC, service LIMIT 10",
                "e5ce7623893cfd1a",
            ),
            (
                "SELECT time_bucket(INTERVAL '5 minutes', event_time) AS b, count(*) FROM logs \
                 GROUP BY time_bucket(INTERVAL '5 minutes', event_time) ORDER BY 1",
                "064a9a3d6fa02f2e",
            ),
        ] {
            assert_eq!(fingerprint(sql).hex(), hex, "{sql}");
        }
    }

    #[test]
    fn long_text_is_truncated_but_hashed_in_full() {
        let a = format!("SELECT {} FROM logs", "body, ".repeat(2000) + "service");
        let b = format!("SELECT {} FROM logs", "body, ".repeat(2000) + "severity");
        let (fa, fb) = (fingerprint(&a), fingerprint(&b));
        assert!(fa.normalized.len() <= MAX_NORMALIZED_BYTES);
        assert_eq!(fa.normalized, fb.normalized);
        assert_ne!(fa.hash, fb.hash);
    }
}
