use std::collections::BTreeMap;

use anyhow::{Context as _, Result, bail, ensure};
use regex::{Regex, RegexBuilder};

use super::Entry;

#[derive(Debug)]
pub(super) enum Query {
    All(Vec<Query>),
    Any(Vec<Query>),
    Not(Box<Query>),
    Text(String, Regex),
    Mine,
    Level(u8),
    Age(i64),
    Crash,
    Stack,
}

impl Query {
    pub fn compile(source: &str, sensitive: bool) -> Result<Self> {
        let mut tokens = Vec::new();
        let mut token = String::new();
        let mut quote = None;
        let mut chars = source.chars().peekable();
        while let Some(character) = chars.next() {
            if let Some(end) = quote {
                if character == end {
                    quote = None;
                } else if character == '\\' && chars.peek() == Some(&end) {
                    token.push(end);
                    chars.next();
                } else {
                    token.push(character);
                }
            } else if matches!(character, '\'' | '"') {
                quote = Some(character);
            } else if character.is_whitespace() || "()&|".contains(character) {
                if !token.is_empty() {
                    tokens.push(std::mem::take(&mut token));
                }
                if !character.is_whitespace() {
                    tokens.push(character.to_string());
                }
            } else {
                token.push(character);
            }
        }
        ensure!(quote.is_none(), "Unclosed quote");
        if !token.is_empty() {
            tokens.push(token);
        }
        ensure!(tokens.len() <= 256, "Filter is too long");
        let mut parser = Parser {
            tokens: &tokens,
            sensitive,
        };
        let query = parser.expression()?;
        ensure!(parser.tokens.is_empty(), "Unexpected closing parenthesis");
        Ok(query)
    }

    pub fn uses_age(&self) -> bool {
        match self {
            Self::Age(_) => true,
            Self::Not(term) => term.uses_age(),
            Self::All(terms) | Self::Any(terms) => terms.iter().any(Query::uses_age),
            _ => false,
        }
    }

    pub fn matches(&self, entry: &Entry, mine: &[String], now: i64) -> bool {
        let record = &entry.record;
        match self {
            Self::All(terms) => terms.iter().all(|term| term.matches(entry, mine, now)),
            Self::Any(terms) => terms.iter().any(|term| term.matches(entry, mine, now)),
            Self::Not(term) => !term.matches(entry, mine, now),
            Self::Level(level) => record.priority >= *level,
            Self::Mine => mine.iter().any(|pkg| pkg == entry.package.as_ref()),
            Self::Age(seconds) => now.saturating_sub(record.seconds) <= *seconds,
            Self::Crash => {
                matches!(record.tag.as_str(), "AndroidRuntime" | "DEBUG" | "libc")
                    && record.priority >= 4
            }
            Self::Stack => record
                .message
                .lines()
                .any(|line| line.trim_start().starts_with("at ") && line.contains('(')),
            Self::Text(key, regex) => match key.as_str() {
                "tag" => regex.is_match(&record.tag),
                "package" => regex.is_match(&entry.package),
                "process" => regex.is_match(&entry.process),
                "message" => regex.is_match(&record.message),
                "line" => regex.is_match(&entry.line()),
                _ => false,
            },
        }
    }
}

struct Parser<'a> {
    tokens: &'a [String],
    sensitive: bool,
}

impl Parser<'_> {
    fn take(&mut self, token: &str) -> bool {
        if self.tokens.first().is_some_and(|first| first == token) {
            self.tokens = &self.tokens[1..];
            true
        } else {
            false
        }
    }

    // Whitespace groups positive terms with the same key. Explicit operators bind tighter.
    fn expression(&mut self) -> Result<Query> {
        let mut groups: BTreeMap<String, Vec<Query>> = BTreeMap::new();
        let mut terms = Vec::new();
        while self.tokens.first().is_some_and(|token| token != ")") {
            let mut alternatives = vec![self.and()?];
            while self.take("|") {
                alternatives.push(self.and()?);
            }
            let term = combine(alternatives, Query::Any);
            if let Query::Text(key, _) = &term {
                groups.entry(key.clone()).or_default().push(term);
            } else {
                terms.push(term);
            }
        }
        terms.extend(groups.into_values().map(|group| combine(group, Query::Any)));
        Ok(combine(terms, Query::All))
    }

    fn and(&mut self) -> Result<Query> {
        let mut terms = vec![self.atom()?];
        while self.take("&") {
            terms.push(self.atom()?);
        }
        Ok(combine(terms, Query::All))
    }

    fn atom(&mut self) -> Result<Query> {
        if self.take("(") {
            ensure!(
                self.tokens.first().is_some_and(|token| token != ")"),
                "Expected a term"
            );
            let result = self.expression()?;
            ensure!(self.take(")"), "Missing closing parenthesis");
            return Ok(result);
        }
        let (token, rest) = self
            .tokens
            .split_first()
            .context("Expected a filter term")?;
        self.tokens = rest;
        ensure!(
            !matches!(token.as_str(), "&" | "|" | ")"),
            "Expected a filter term"
        );
        let (key, raw) = token.split_once(':').unwrap_or(("message", token));
        let (key, negated) = key
            .strip_prefix('-')
            .map_or((key, false), |key| (key, true));
        let (key, pattern) = key
            .strip_suffix('~')
            .map_or((key, false), |key| (key, true));
        let mut value = raw.to_string();
        if !token.contains(':') {
            while let Some((next, rest)) = self.tokens.split_first() {
                if next.contains(':') || matches!(next.as_str(), "(" | ")" | "&" | "|") {
                    break;
                }
                value.push(' ');
                value.push_str(next);
                self.tokens = rest;
            }
        }
        ensure!(!value.is_empty(), "Missing value for {key}");
        let term = match key {
            "level" => Query::Level(match value.to_ascii_lowercase().as_str() {
                "v" | "verbose" => 0,
                "d" | "debug" => 1,
                "i" | "info" => 2,
                "w" | "warn" | "warning" => 3,
                "e" | "error" => 4,
                "a" | "assert" | "f" | "fatal" => 5,
                _ => bail!("Unknown level: {value}"),
            }),
            "package" if value == "mine" && !pattern => Query::Mine,
            "age" => {
                let (last, number) = value.as_bytes().split_last().context("Missing age")?;
                let multiplier = match last {
                    b's' => 1,
                    b'm' => 60,
                    b'h' => 3600,
                    b'd' => 86400,
                    _ => bail!("Use s, m, h or d for age"),
                };
                let number: u32 = std::str::from_utf8(number)?.parse()?;
                Query::Age(i64::from(number) * multiplier)
            }
            "is" if value == "crash" => Query::Crash,
            "is" if value == "stacktrace" => Query::Stack,
            "name" => Query::All(Vec::new()),
            "tag" | "package" | "process" | "message" | "line" => {
                let pattern = if pattern {
                    value
                } else {
                    regex::escape(&value)
                };
                Query::Text(
                    key.to_owned(),
                    RegexBuilder::new(&pattern)
                        .case_insensitive(!self.sensitive)
                        .build()?,
                )
            }
            _ => bail!("Unknown Logcat filter: {key}"),
        };
        Ok(if negated {
            Query::Not(Box::new(term))
        } else {
            term
        })
    }
}

fn combine(mut terms: Vec<Query>, group: fn(Vec<Query>) -> Query) -> Query {
    if terms.len() == 1 {
        terms.remove(0)
    } else {
        group(terms)
    }
}
