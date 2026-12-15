//! Query-AST-Parser für `wb search`: Phrasen (`"…"`), Präfix-Wildcards (`monit*`),
//! Negation (`-term`, `-"phrase"`, `NOT term`), explizites `AND`/`OR`/Klammern und
//! erlaubte Inline-Filter (`title:`, `heading:`, `path:`, `tag:`, `project:`/`p:`,
//! `status:`/`s:`, `kind:`/`k:`, `since:`, `until:`).
//!
//! Fehlgeformte Eingaben (unbekannte `a:b`-Präfixe, ungeschlossene Anführungszeichen,
//! einsame Klammern/Operatoren) werden fehlertolerant als Literaltext abgebaut und
//! lösen niemals einen SQLite-/Indexfehler aus.

use crate::error::{Error, Result};
use crate::model::{NoteStatus, SectionKind};
use crate::query::days_from_date;
use crate::text::{fold_clean, scan_tokens};

/// Feld-Einschränkung eines Suchatoms (`title:`, `heading:` oder alle Felder).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FieldScope {
    Any,
    Title,
    Heading,
}

/// Einzelnes Suchatom im Query-AST.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Atom {
    /// Einzelwort, Technik-Token (`C#`, `C++`, `F#`, `.NET`, `3.3.5a`) oder Bindestrich-Kompositum (`gpt-4o`).
    Term { raw: String, field: FieldScope },
    /// Exakte Wortfolge in Anführungszeichen (1:1-Positionstreffer auf `body_exact`).
    Phrase { raw: String, tokens: Vec<String>, field: FieldScope },
    /// Präfix-Wildcard (`monit*`).
    Prefix { raw: String, prefix: String, field: FieldScope },
}

/// Boolescher Ausdruck im Query-AST.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expr {
    Atom(Atom),
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

/// Aus dem Suchtext extrahierte Inline-Filter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InlineFilters {
    pub project: Option<String>,
    pub not_projects: Vec<String>,
    pub status: Option<NoteStatus>,
    pub not_statuses: Vec<NoteStatus>,
    pub kind: Option<SectionKind>,
    pub not_kinds: Vec<SectionKind>,
    pub paths: Vec<String>,
    pub not_paths: Vec<String>,
    pub tags: Vec<String>,
    pub not_tags: Vec<String>,
    pub since: Option<String>,
    pub until: Option<String>,
}

impl InlineFilters {
    pub fn is_empty(&self) -> bool {
        self.project.is_none()
            && self.not_projects.is_empty()
            && self.status.is_none()
            && self.not_statuses.is_empty()
            && self.kind.is_none()
            && self.not_kinds.is_empty()
            && self.paths.is_empty()
            && self.not_paths.is_empty()
            && self.tags.is_empty()
            && self.not_tags.is_empty()
            && self.since.is_none()
            && self.until.is_none()
    }
}

/// Ergebnis des Query-Parsers.
#[derive(Clone, Debug)]
pub struct ParsedQuery {
    pub expr: Option<Expr>,
    pub filters: InlineFilters,
    /// `true`, wenn der Nutzer explizite Boolesche Operatoren (`OR`, `AND` oder `(...)`) genutzt hat.
    pub explicit_boolean: bool,
    /// `true`, wenn mindestens ein positives Suchatom vorhanden ist.
    pub has_positive: bool,
    /// Alle auf oberster Ebene oder im AST verneinten Atome (für schnelle Filter-Exklusion).
    pub negated: Vec<Atom>,
}

#[derive(Clone, Debug)]
enum Tok {
    LParen,
    RParen,
    And,
    Or,
    /// `leading_dash = true` für `-…`, `false` für Schlüsselwort `NOT`.
    Not { leading_dash: bool },
    Atom(Atom),
    /// Mehrere implizit verbundene Atome (z. B. aus unbekanntem `a:b` → `a`, `b`).
    Group(Vec<Atom>),
}

const FILTER_KEYS: &[&str] = &["title", "heading", "path", "tag", "project", "p", "status", "s", "kind", "k", "since", "until"];

fn is_filter_key(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    FILTER_KEYS.contains(&lower.as_str())
}

pub(crate) fn normalize_tag(raw: &str) -> String {
    raw.trim().trim_start_matches('#').trim().to_lowercase()
}

fn make_phrase_atom(content: &str, field: FieldScope) -> Option<Atom> {
    let toks = scan_tokens(content);
    if toks.is_empty() {
        return None;
    }
    let trimmed = content.trim();
    if toks.len() == 1 && !trimmed.contains(char::is_whitespace) {
        Some(Atom::Term { raw: toks[0].raw.to_string(), field })
    } else {
        Some(Atom::Phrase {
            raw: trimmed.to_string(),
            tokens: toks.into_iter().map(|t| t.exact).collect(),
            field,
        })
    }
}

fn make_word_atoms(raw: &str, field: FieldScope) -> Vec<Atom> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    // Präfix-Wildcard `monit*` / `Okapi*` / `3.3*` (aber kein einzelnes `*`)
    if let Some(stem) = trimmed.strip_suffix('*') {
        let stem = stem.trim_end_matches('*');
        let toks = scan_tokens(stem);
        if toks.len() == 1 && !toks[0].exact.is_empty() {
            return vec![Atom::Prefix {
                raw: format!("{}*", toks[0].raw),
                prefix: toks[0].exact.clone(),
                field,
            }];
        }
        return toks.into_iter().map(|t| Atom::Term { raw: t.raw.to_string(), field }).collect();
    }
    let toks = scan_tokens(trimmed);
    if toks.is_empty() {
        return Vec::new();
    }
    if toks.len() == 1 {
        return vec![Atom::Term { raw: toks[0].raw.to_string(), field }];
    }
    // Bindestrich-Ketten wie `gpt-4o`, `Windows-PC`, `claude-3-5` bleiben ein Atom.
    let all_hyphen = toks.windows(2).all(|w| trimmed.get(w[0].end..w[1].start) == Some("-"));
    if all_hyphen {
        let span = &trimmed[toks[0].start..toks.last().unwrap().end];
        return vec![Atom::Term { raw: span.to_string(), field }];
    }
    toks.into_iter().map(|t| Atom::Term { raw: t.raw.to_string(), field }).collect()
}

fn apply_inline_filter(key: &str, val: &str, negated: bool, filters: &mut InlineFilters) -> Result<()> {
    match key {
        "path" => {
            let v = val.trim().replace('\\', "/");
            if !v.is_empty() {
                if negated {
                    filters.not_paths.push(v);
                } else {
                    filters.paths.push(v);
                }
            }
        }
        "tag" => {
            let t = normalize_tag(val);
            if !t.is_empty() {
                if negated {
                    filters.not_tags.push(t);
                } else if !filters.tags.contains(&t) {
                    filters.tags.push(t);
                }
            }
        }
        "project" | "p" => {
            let p = val.trim();
            if !p.is_empty() {
                if negated {
                    filters.not_projects.push(p.to_string());
                } else {
                    filters.project = Some(p.to_string());
                }
            }
        }
        "status" | "s" => {
            let st = NoteStatus::parse(val).ok_or_else(|| Error::Usage {
                message: format!("unbekannter status im Filter: {val}"),
                hint: Some("active | paused | done | superseded".into()),
            })?;
            if negated {
                filters.not_statuses.push(st);
            } else {
                filters.status = Some(st);
            }
        }
        "kind" | "k" => {
            let kd = SectionKind::parse(val).ok_or_else(|| Error::Usage {
                message: format!("unbekannte Abschnittsart im Filter: {val}"),
                hint: Some("state | open | decisions | lessons | evidence | sources | paths | topics | other".into()),
            })?;
            if negated {
                filters.not_kinds.push(kd);
            } else {
                filters.kind = Some(kd);
            }
        }
        "since" => {
            if negated {
                return Err(Error::Usage {
                    message: "negierter Datumsfilter `-since:` wird nicht unterstützt".into(),
                    hint: Some("stattdessen `until:JJJJ-MM-TT` verwenden".into()),
                });
            }
            let d = val.trim();
            if days_from_date(d).is_none() {
                return Err(Error::Usage {
                    message: format!("ungültiges Datum in since:{d}"),
                    hint: Some("Datum als JJJJ-MM-TT angeben, z. B. since:2026-01-01".into()),
                });
            }
            filters.since = Some(d.to_string());
        }
        "until" => {
            if negated {
                return Err(Error::Usage {
                    message: "negierter Datumsfilter `-until:` wird nicht unterstützt".into(),
                    hint: Some("stattdessen `since:JJJJ-MM-TT` verwenden".into()),
                });
            }
            let d = val.trim();
            if days_from_date(d).is_none() {
                return Err(Error::Usage {
                    message: format!("ungültiges Datum in until:{d}"),
                    hint: Some("Datum als JJJJ-MM-TT angeben, z. B. until:2026-12-31".into()),
                });
            }
            filters.until = Some(d.to_string());
        }
        _ => {}
    }
    Ok(())
}

fn lex(input: &str, filters: &mut InlineFilters) -> Result<Vec<Tok>> {
    let mut toks = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Leerraum überspringen
        let ch = input[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if ch == '(' {
            toks.push(Tok::LParen);
            i += 1;
            continue;
        }
        if ch == ')' {
            toks.push(Tok::RParen);
            i += 1;
            continue;
        }
        // Führendes `-` als Negation, wenn direkt ein Ausdruck folgt
        let mut neg_dash = false;
        if ch == '-' {
            let next = input[i + 1..].chars().next();
            if let Some(nc) = next
                && !nc.is_whitespace()
                && nc != ')'
            {
                neg_dash = true;
                i += 1;
            } else {
                i += 1;
                continue;
            }
        }
        // Anführungszeichen (auch nach `-`)
        if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let content = &input[start..i];
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
            }
            if let Some(atom) = make_phrase_atom(content, FieldScope::Any) {
                if neg_dash {
                    toks.push(Tok::Not { leading_dash: true });
                }
                toks.push(Tok::Atom(atom));
            }
            continue;
        }
        if neg_dash && i < bytes.len() && bytes[i] == b'(' {
            toks.push(Tok::Not { leading_dash: true });
            toks.push(Tok::LParen);
            i += 1;
            continue;
        }
        // Normales Token bis Leerraum, Klammer oder Anführungszeichen
        let start = i;
        while i < bytes.len() {
            let c = input[i..].chars().next().unwrap();
            if c.is_whitespace() || matches!(c, '(' | ')' | '"') {
                break;
            }
            i += c.len_utf8();
        }
        let raw = &input[start..i];
        // Erlaubter Inline-Filter `key:value` oder `key:"quoted value"`
        if let Some((key_raw, rest)) = raw.split_once(':')
            && !key_raw.is_empty()
            && is_filter_key(key_raw)
        {
            let key = key_raw.to_ascii_lowercase();
            let (val, was_quoted) = if rest.is_empty() && i < bytes.len() && bytes[i] == b'"' {
                i += 1;
                let qstart = i;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += 1;
                }
                let q = &input[qstart..i];
                if i < bytes.len() && bytes[i] == b'"' {
                    i += 1;
                }
                (q, true)
            } else {
                (rest, false)
            };
            if val.trim().is_empty() {
                // Leerer Filter wie `title:` → als normales Wort abbauen
                if neg_dash {
                    toks.push(Tok::Not { leading_dash: true });
                }
                for a in make_word_atoms(key_raw, FieldScope::Any) {
                    toks.push(Tok::Atom(a));
                }
            } else if key == "title" || key == "heading" {
                let scope = if key == "title" { FieldScope::Title } else { FieldScope::Heading };
                let atoms = if was_quoted {
                    make_phrase_atom(val, scope).into_iter().collect()
                } else {
                    make_word_atoms(val, scope)
                };
                if !atoms.is_empty() {
                    if neg_dash {
                        toks.push(Tok::Not { leading_dash: true });
                    }
                    if atoms.len() == 1 {
                        toks.push(Tok::Atom(atoms.into_iter().next().unwrap()));
                    } else {
                        toks.push(Tok::Group(atoms));
                    }
                }
            } else {
                apply_inline_filter(&key, val, neg_dash, filters)?;
            }
            continue;
        }
        // Großgeschriebene boolesche Schlüsselwörter (nur ohne führendes `-`)
        if !neg_dash {
            match raw {
                "AND" => {
                    toks.push(Tok::And);
                    continue;
                }
                "OR" => {
                    toks.push(Tok::Or);
                    continue;
                }
                "NOT" => {
                    toks.push(Tok::Not { leading_dash: false });
                    continue;
                }
                _ => {}
            }
        }
        let atoms = make_word_atoms(raw, FieldScope::Any);
        if atoms.is_empty() {
            continue;
        }
        if neg_dash {
            toks.push(Tok::Not { leading_dash: true });
        }
        if atoms.len() == 1 {
            toks.push(Tok::Atom(atoms.into_iter().next().unwrap()));
        } else {
            toks.push(Tok::Group(atoms));
        }
    }
    Ok(toks)
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    explicit_boolean: bool,
    single_leading_dash_only: bool,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn bump(&mut self) -> Option<Tok> {
        if self.pos < self.toks.len() {
            let t = self.toks[self.pos].clone();
            self.pos += 1;
            Some(t)
        } else {
            None
        }
    }

    fn parse_or(&mut self) -> Option<Expr> {
        let mut items = Vec::new();
        while let Some(Tok::Or | Tok::And | Tok::RParen) = self.peek() {
            self.bump();
        }
        if let Some(first) = self.parse_and() {
            items.push(first);
        }
        while matches!(self.peek(), Some(Tok::Or)) {
            self.bump();
            while matches!(self.peek(), Some(Tok::Or | Tok::And)) {
                self.bump();
            }
            if let Some(rhs) = self.parse_and() {
                self.explicit_boolean = true;
                items.push(rhs);
            }
        }
        match items.len() {
            0 => None,
            1 => items.into_iter().next(),
            _ => Some(Expr::Or(items)),
        }
    }

    fn parse_and(&mut self) -> Option<Expr> {
        let mut items = Vec::new();
        while let Some(tok) = self.peek() {
            match tok {
                Tok::Or | Tok::RParen => break,
                Tok::And => {
                    self.bump();
                    if !items.is_empty()
                        && let Some(rhs) = self.parse_not()
                    {
                        self.explicit_boolean = true;
                        items.push(rhs);
                    }
                }
                _ => {
                    if let Some(item) = self.parse_not() {
                        items.push(item);
                    } else {
                        break;
                    }
                }
            }
        }
        match items.len() {
            0 => None,
            1 => items.into_iter().next(),
            _ => Some(Expr::And(items)),
        }
    }

    fn parse_not(&mut self) -> Option<Expr> {
        if matches!(self.peek(), Some(Tok::Not { .. })) {
            self.bump();
            // Mehrfaches `NOT` oder fehlender Operand sauber behandeln
            let inner = self.parse_primary()?;
            return Some(Expr::Not(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Option<Expr> {
        while matches!(self.peek(), Some(Tok::RParen)) {
            self.bump();
        }
        match self.bump()? {
            Tok::LParen => {
                let inner = self.parse_or();
                if matches!(self.peek(), Some(Tok::RParen)) {
                    self.bump();
                    if inner.is_some() {
                        self.explicit_boolean = true;
                    }
                }
                inner
            }
            Tok::Atom(a) => Some(Expr::Atom(a)),
            Tok::Group(atoms) => {
                let mut v: Vec<Expr> = atoms.into_iter().map(Expr::Atom).collect();
                match v.len() {
                    0 => None,
                    1 => v.pop(),
                    _ => Some(Expr::And(v)),
                }
            }
            Tok::Not { .. } => {
                let inner = self.parse_primary()?;
                Some(Expr::Not(Box::new(inner)))
            }
            Tok::And | Tok::Or | Tok::RParen => None,
        }
    }
}

fn collect_stats(expr: &Expr, positive: &mut bool, negated: &mut Vec<Atom>, in_not: bool) {
    match expr {
        Expr::Atom(a) => {
            if in_not {
                negated.push(a.clone());
            } else {
                *positive = true;
            }
        }
        Expr::Not(inner) => collect_stats(inner, positive, negated, !in_not),
        Expr::And(es) | Expr::Or(es) => {
            for e in es {
                collect_stats(e, positive, negated, in_not);
            }
        }
    }
}

/// Parst eine Suchanfrage in einen fehlertoleranten Query-AST plus Inline-Filter.
///
/// Griller-Regel: Besteht die Anfrage bei Abwesenheit jeglicher Filter (`!has_external_filters`
/// und leere Inline-Filter) nur aus einer einzelnen führenden Minus-Negation (`wb search -- -Okapi`),
/// wird sie als positiver Literalsuchbegriff (`Okapi`) behandelt. Sobald mindestens ein positiver
/// Begriff oder irgendein Filter vorliegt, schließt Negation strikt aus.
pub fn parse_query(input: &str, has_external_filters: bool) -> Result<ParsedQuery> {
    let mut filters = InlineFilters::default();
    let toks = lex(input, &mut filters)?;
    let single_leading_dash_only = toks.len() == 2
        && matches!(toks[0], Tok::Not { leading_dash: true })
        && matches!(toks[1], Tok::Atom(_) | Tok::Group(_));
    let mut parser = Parser {
        toks,
        pos: 0,
        explicit_boolean: false,
        single_leading_dash_only,
    };
    let mut expr = parser.parse_or();
    // Falls nach einem `)` noch weitere Ausdrücke folgen, implizit per AND verknüpfen.
    while parser.pos < parser.toks.len() {
        if let Some(more) = parser.parse_or() {
            expr = match expr {
                None => Some(more),
                Some(Expr::And(mut v)) => {
                    v.push(more);
                    Some(Expr::And(v))
                }
                Some(prev) => Some(Expr::And(vec![prev, more])),
            };
        } else {
            parser.pos += 1;
        }
    }
    let mut has_positive = false;
    let mut negated = Vec::new();
    if let Some(ref e) = expr {
        collect_stats(e, &mut has_positive, &mut negated, false);
    }
    // Negation-only führendes `-` ohne positive Begriffe und ohne Filter → Literalsuche (`wb search -- -Okapi`).
    if !has_positive
        && !has_external_filters
        && filters.is_empty()
        && parser.single_leading_dash_only
        && let Some(Expr::Not(inner)) = expr
    {
        expr = Some(*inner);
        has_positive = true;
        negated.clear();
    }
    Ok(ParsedQuery {
        expr,
        filters,
        explicit_boolean: parser.explicit_boolean,
        has_positive,
        negated,
    })
}

/// Hilfsfunktion: normalisiert einen Atom-Schlüssel für Debug-/Testzwecke.
pub fn atom_label(a: &Atom) -> String {
    match a {
        Atom::Term { raw, .. } | Atom::Phrase { raw, .. } | Atom::Prefix { raw, .. } => fold_clean(raw),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_phrases_wildcards_negation_boolean_and_filters() {
        let q = parse_query("rust -tui", false).unwrap();
        assert!(q.has_positive);
        assert!(!q.explicit_boolean);
        assert_eq!(q.negated.len(), 1);
        assert_eq!(atom_label(&q.negated[0]), "tui");

        let q = parse_query("rust NOT tui", false).unwrap();
        assert!(q.has_positive);
        assert_eq!(q.negated.len(), 1);

        let q = parse_query("\"Nano Banana 3\"", false).unwrap();
        assert!(matches!(q.expr, Some(Expr::Atom(Atom::Phrase { ref tokens, .. })) if tokens == &["nano", "banana", "3"]));

        let q = parse_query("(claude OR codex) rust", false).unwrap();
        assert!(q.explicit_boolean);
        assert!(q.has_positive);

        let q = parse_query("monit*", false).unwrap();
        assert!(matches!(q.expr, Some(Expr::Atom(Atom::Prefix { ref prefix, .. })) if prefix == "monit"));

        let q = parse_query("title:Messung heading:Stand path:Projects/Demo tag:#Rust p:Demo since:2026-01-01 until:2026-12-31", false).unwrap();
        assert!(q.has_positive);
        assert_eq!(q.filters.project.as_deref(), Some("Demo"));
        assert_eq!(q.filters.paths, ["Projects/Demo"]);
        assert_eq!(q.filters.tags, ["rust"]);
        assert_eq!(q.filters.since.as_deref(), Some("2026-01-01"));
        assert_eq!(q.filters.until.as_deref(), Some("2026-12-31"));
    }

    #[test]
    fn leading_dash_without_positive_or_filters_becomes_literal() {
        let q = parse_query("-Okapi", false).unwrap();
        assert!(q.has_positive);
        assert!(q.negated.is_empty());
        assert!(matches!(q.expr, Some(Expr::Atom(Atom::Term { ref raw, .. })) if raw == "Okapi"));

        // Mit externem Filter bleibt `-Okapi` strikte Negation!
        let q = parse_query("-Okapi", true).unwrap();
        assert!(!q.has_positive);
        assert_eq!(q.negated.len(), 1);
    }

    #[test]
    fn malformed_and_unknown_prefixes_degrade_gracefully() {
        for raw in ["\"", "*", "NEAR", "AND", "OR NOT", "(", ")", "Okapi*", "\"Okapi", "NEAR(Okapi Feld)", "^Okapi", "a:b", "{x}", "Okapi AND (", "-"] {
            assert!(parse_query(raw, false).is_ok(), "darf nie fehlschlagen: {raw}");
        }
        let ab = parse_query("a:b", false).unwrap();
        assert!(ab.has_positive && ab.filters.is_empty());
        let ok = parse_query("Okapi AND (", false).unwrap();
        assert!(ok.has_positive);
    }

    #[test]
    fn code_tokens_and_hyphenated_terms_stay_intact() {
        for raw in ["C#", "C++", "F#", ".NET", "3.3.5a", "gpt-4o"] {
            let q = parse_query(raw, false).unwrap();
            assert!(matches!(q.expr, Some(Expr::Atom(Atom::Term { raw: ref r, .. })) if r == raw), "{raw}: {:?}", q.expr);
        }
    }

    #[test]
    fn negated_date_bounds_return_usage_error() {
        for raw in ["-since:2026-01-01", "rust -until:2026-12-31"] {
            let err = parse_query(raw, false).unwrap_err();
            assert_eq!(err.code(), "usage", "{raw}: {err}");
        }
    }
}
