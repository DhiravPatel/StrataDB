//! What a refused query is told (ADR-0074): where the mistake is, the text
//! as the user wrote it, and the name that was probably meant.
//!
//! A message never repeats more than [`MAX_ECHO`] characters of a name, a
//! literal or an expression, because messages go to logs and terminals.

use std::fmt::{self, Display, Formatter, Write as _};

use stratadb_common::Error;

/// Most characters of one piece of the query in a message.
pub const MAX_ECHO: usize = 40;

/// Shows the first [`MAX_ECHO`] characters of a text, on one line.
pub(crate) struct Clip<T>(pub T);

impl<T: Display> Display for Clip<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let mut out = Room(f, MAX_ECHO);
        match write!(out, "{}", self.0) {
            // It stopped because the text is longer.
            Err(_) if out.1 == 0 => f.write_str("…"),
            r => r,
        }
    }
}

/// Fails once it has no room for another character, which also ends the
/// formatting of a long expression.
struct Room<'a, 'f>(&'a mut Formatter<'f>, usize);

impl fmt::Write for Room<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            self.1 = self.1.checked_sub(1).ok_or(fmt::Error)?;
            self.0.write_char(if c.is_control() { ' ' } else { c })?;
        }
        Ok(())
    }
}

pub(crate) fn clip(text: impl Display) -> String {
    Clip(text).to_string()
}

/// An error about byte `pos` of `src`. Clients read the offset out of the
/// text `at offset N` (Studio marks the place in its editor); the line and
/// the column, counted in characters from 1, are for people.
pub(crate) fn syntax_error(src: &str, pos: usize, msg: impl Display) -> Error {
    let before = src.get(..pos).unwrap_or(src);
    let start = before.rfind('\n').map_or(0, |i| i + 1);
    Error::invalid_input(format!(
        "syntax error at offset {pos} (line {}, column {}): {msg}",
        before.matches('\n').count() + 1,
        before[start..].chars().count() + 1,
    ))
}

/// The candidate that `word` is probably a misspelling of, ignoring case:
/// one letter wrong, missing, extra or swapped with its neighbour, or one
/// per three letters of a longer word. Words of one or two letters are too
/// short to guess from.
pub(crate) fn near_miss<'c>(
    word: &str,
    candidates: impl IntoIterator<Item = &'c str>,
) -> Option<&'c str> {
    const MAX_WORD: usize = 32;
    let letters = |s: &str| -> Vec<char> {
        s.chars()
            .take(MAX_WORD + 1)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let w = letters(word);
    if !(3..=MAX_WORD).contains(&w.len()) {
        return None;
    }
    let most = (w.len() / 3).max(1);
    let mut best: Option<(usize, &str)> = None;
    for c in candidates {
        let d = distance(&w, &letters(c));
        if d <= most && best.is_none_or(|(b, _)| d < b) {
            best = Some((d, c));
        }
    }
    best.map(|(_, c)| c)
}

/// Edit distance in which swapping two neighbouring letters is one edit
/// (optimal string alignment).
fn distance(a: &[char], b: &[char]) -> usize {
    let mut before: Vec<usize> = Vec::new();
    let mut last: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let same = usize::from(a[i - 1] != b[j - 1]);
            let mut d = (last[j - 1] + same).min(last[j] + 1).min(row[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d = d.min(before[j - 2] + 1);
            }
            row.push(d);
        }
        before = std::mem::replace(&mut last, row);
    }
    last[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn near_misses() {
        let names = ["SELECT", "NOT", "count", "severity", "severity_number"];
        for (word, meant) in [
            ("SELEC", Some("SELECT")),
            ("select", Some("SELECT")),
            ("sevrity", Some("severity")),
            ("cuont", Some("count")),
            ("nto", Some("NOT")),
            ("severty_nubmer", Some("severity_number")),
            ("no", None),
            ("host", None),
            ("region", None),
            ("", None),
        ] {
            assert_eq!(near_miss(word, names), meant, "{word}");
        }
        assert_eq!(near_miss(&"s".repeat(60_000), names), None);
        assert_eq!(near_miss("abcd", ["abxd", "abcd"]), Some("abcd"));
    }

    #[test]
    fn long_or_broken_text_is_clipped_to_one_line() {
        assert_eq!(clip("a\nb\tc"), "a b c");
        assert_eq!(clip("é".repeat(MAX_ECHO)), "é".repeat(MAX_ECHO));
        assert_eq!(clip("é".repeat(MAX_ECHO + 1)), "é".repeat(MAX_ECHO) + "…");
    }

    #[test]
    fn positions_are_bytes_lines_and_characters() {
        let src = "SELECT 'é',\n  'ü' x";
        let pos = src.find('x').unwrap();
        assert_eq!(pos, 20);
        let e = syntax_error(src, pos, "no").to_string();
        assert!(
            e.ends_with("syntax error at offset 20 (line 2, column 7): no"),
            "{e}"
        );
        let e = syntax_error("", 0, "no").to_string();
        assert!(e.ends_with("at offset 0 (line 1, column 1): no"), "{e}");
    }
}
