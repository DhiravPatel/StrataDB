//! The parser's error messages (ADR-0074).
//!
//! The parser notes every keyword and sign it looks for at a token without
//! finding it. An error at that token then says exactly what could stand
//! there, and a near miss is searched among the same words.

use stratadb_common::Error;

use super::{is_reserved, Parser, FUNCTIONS};
use crate::ast::Table;
use crate::diag::{clip, near_miss, syntax_error};
use crate::lexer::Tok;

/// Keywords that can start an expression.
const FIRST_WORDS: [&str; 5] = ["NOT", "TRUE", "FALSE", "NULL", "TIMESTAMP"];
/// Keywords after an expression that go on with it.
const OPERATORS: [&str; 8] = ["IS", "NOT", "IN", "LIKE", "ILIKE", "BETWEEN", "AND", "OR"];
const CLAUSES: [&str; 6] = ["FROM", "WHERE", "GROUP", "HAVING", "ORDER", "LIMIT"];
/// Aliases looked at for a suggestion.
const MAX_ALIASES: usize = 100;

pub(super) const END: &str = "the end of the query";

/// Clauses of two words are named by both.
fn whole(keyword: &str) -> &str {
    match keyword {
        "GROUP" => "GROUP BY",
        "ORDER" => "ORDER BY",
        k => k,
    }
}

fn did_you_mean(name: &str) -> String {
    format!("; did you mean `{name}`?")
}

impl Parser<'_> {
    /// Note that `what` could have stood at the current token.
    pub(super) fn missed(&mut self, what: &'static str) {
        if self.tried_at != self.i {
            self.tried_at = self.i;
            self.tried.clear();
        }
        if !self.tried.contains(&what) {
            self.tried.push(what);
        }
    }

    fn tried_at(&self, i: usize) -> &[&'static str] {
        if self.tried_at == i {
            &self.tried
        } else {
            &[]
        }
    }

    /// An error about token `i`.
    pub(super) fn err_at(&self, i: usize, msg: impl std::fmt::Display) -> Error {
        syntax_error(self.src, self.token(i).pos, msg)
    }

    /// An error about the current token.
    pub(super) fn err(&self, msg: impl std::fmt::Display) -> Error {
        self.err_at(self.i, msg)
    }

    /// `expected {what}, found {the current token}`.
    pub(super) fn expected(&self, what: impl std::fmt::Display) -> Error {
        self.expected_or(what, "")
    }

    /// [`Self::expected`], with `hint` unless the token is a near miss of a
    /// keyword that could stand there.
    fn expected_or(&self, what: impl std::fmt::Display, hint: &str) -> Error {
        let t = self.token(self.i);
        let found = match t.tok {
            Tok::Eof => END.to_owned(),
            _ => format!("`{}`", clip(&self.src[t.pos..t.end])),
        };
        let meant = match &t.tok {
            Tok::Ident(w) => near_miss(w, self.tried_at(self.i).iter().copied()),
            _ => None,
        };
        let hint = meant.map_or(hint.to_owned(), |k| did_you_mean(whole(k)));
        self.err(format!("expected {what}, found {found}{hint}"))
    }

    /// The current token is none of those that could stand there.
    pub(super) fn unexpected(&self) -> Error {
        let tried = self.tried_at(self.i);
        let operators = tried.iter().filter(|t| OPERATORS.contains(t)).count();
        let mut names: Vec<&str> = Vec::new();
        for t in tried {
            let name = if operators > 1 && OPERATORS.contains(t) {
                "an operator"
            } else {
                whole(t)
            };
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let what = match names.split_last() {
            None => END.to_owned(),
            Some((last, [])) => (*last).to_owned(),
            Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        };
        let hint = match self.peek() {
            // A clause in brackets is a bracket too few, not a wrong order.
            Tok::Ident(w)
                if CLAUSES.iter().any(|c| w.eq_ignore_ascii_case(c)) && !tried.contains(&"`)`") =>
            {
                "; the order is SELECT, FROM, WHERE, GROUP BY, HAVING, ORDER BY, LIMIT"
            }
            Tok::Ident(w) if tried.contains(&"AS") && !is_reserved(w) => {
                "; an alias is written after AS"
            }
            _ => "",
        };
        self.expected_or(what, hint)
    }

    /// Token `i` names no column (nor an alias, where one could stand).
    pub(super) fn unknown_column(&self, i: usize, name: &str) -> Error {
        let shown = clip(name);
        let table = self.table;
        let columns = table.columns().iter().map(|c| c.name);
        let place = if table.is_built() {
            format!(" in {}", table.name())
        } else {
            String::new()
        };
        let kind = if self.aliases {
            "column or alias"
        } else {
            "column"
        };
        let aliases = self.items.iter().filter_map(|it| it.alias.as_deref());
        let hint = if !self.aliases && aliases.clone().any(|a| a == name) {
            "; an alias can be used in GROUP BY, HAVING and ORDER BY, not here".to_owned()
        } else {
            let aliases = aliases
                .take(MAX_ALIASES)
                .filter(|_| self.aliases)
                .chain(FIRST_WORDS)
                .chain(self.tried_at(i).iter().copied());
            if let Some(c) = near_miss(name, columns.clone().chain(aliases)) {
                did_you_mean(&clip(c))
            } else if let Some(f) = near_miss(name, FUNCTIONS.iter().copied()) {
                did_you_mean(&format!("{f}(...)"))
            } else {
                let text = clip(name.replace('\'', "''"));
                // `severity = ERROR` and `severity = "ERROR"`.
                let compared = i > 0 && matches!(self.token(i - 1).tok, Tok::Eq | Tok::Ne);
                if compared || matches!(self.token(i).tok, Tok::QuotedIdent(_)) {
                    format!("; text is written in single quotes: '{text}'")
                } else if table.is_built() {
                    let names: Vec<&str> = columns.collect();
                    format!("; its columns are {}", names.join(", "))
                } else {
                    format!("; attribute fields are accessed as attributes['{text}']")
                }
            }
        };
        self.err_at(i, format!("unknown {kind} `{shown}`{place}{hint}"))
    }

    /// Token `i` is followed by `(` but names no function.
    pub(super) fn unknown_function(&self, i: usize, name: &str) -> Error {
        let hint = near_miss(name, FUNCTIONS.iter().copied()).map_or_else(
            || format!("; the functions are {}", FUNCTIONS.join(", ")),
            did_you_mean,
        );
        self.err_at(i, format!("unknown function `{}`{hint}", clip(name)))
    }

    /// The current token starts no table name.
    pub(super) fn unknown_table(&self) -> Error {
        let list = format!("the tables are {}", Table::names());
        let is_name = |i: usize| matches!(self.token(i).tok, Tok::Ident(_) | Tok::QuotedIdent(_));
        if !is_name(self.i) {
            return self.err(format!("expected a table; {list}"));
        }
        // `a.b` is one name.
        let mut last = self.i;
        while self.token(last + 1).tok == Tok::Dot && is_name(last + 2) {
            last += 2;
        }
        let name = &self.src[self.token(self.i).pos..self.token(last).end];
        // `parts` for `system.parts`.
        let short = Table::system(&name.to_ascii_lowercase()).map(Table::name);
        let hint = short
            .or_else(|| near_miss(name, Table::ALL.iter().map(|t| t.name())))
            .map_or(String::new(), did_you_mean);
        self.err(format!("unknown table `{}`; {list}{hint}", clip(name)))
    }
}
