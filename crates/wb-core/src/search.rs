//! Passagensuche über Abschnitte (Wave 2A / UPG-02):
//!
//! - Voller Query-AST (`"Phrasen"`, `präfix*`, `-term`/`NOT`, `AND`/`OR`/Klammern, Inline-Filter)
//! - Unverzerrtes Dual-Table-FTS5: `note_fts` (1 Zeile/Notiz, unverzerrte IDF) +
//!   `sec_fts(breadcrumb, heading, body_exact, body_stems)` (1:1-Wortpositionen für Phrasen/`NEAR`)
//! - DE↔EN-Synonyme (`0.65×`), vokabulargestützte DP-Komposita-Zerlegung (`0.75×`),
//!   sparse-gegated Trigramm-Fallback (`sec_tri`, `0.55×`), anfangsbuchstabenfreie
//!   OSA-Tippfehlerkorrektur ausschließlich über sauberes Oberflächenvokabular (`sec_vocab`
//!   auf `breadcrumb`/`heading`/`body_exact` + `note_vocab`)
//! - Wettbewerbsgeranktes RRF (Gleichstände erhalten denselben Rang → Invarianz über Filter),
//!   Notizfaktoren (`SOURCE_WEIGHT = SUPERSEDED_WEIGHT = 0.7`, `flagged_stale = 0.55`,
//!   `paused/done = 0.85`, Hub-Zentralität ab `links_in >= 3`, Overview-Boost, H1-Echo-Abwertung)
//!   und deterministisches MMR (`lambda = 0.82`) über die Top-K-Kandidaten.

use std::collections::{HashMap, HashSet};

use rusqlite::params;

use crate::error::{Error, Result};
use crate::index::split_list;
use crate::markdown;
use crate::model::*;
use crate::query::days_from_date;
use crate::query_parser::{Atom, Expr, FieldScope, ParsedQuery, normalize_tag, parse_query};
use crate::synonyms::{SYNONYM_WEIGHT, SynonymTable};
use crate::text::{Analyzer, fold, fold_clean, is_stopword, osa_distance, scan_tokens, sentences};
use crate::vault::Vault;

// Spaltengewichte für Dual-Table BM25F
const W_SEC_BREADCRUMB: f64 = 3.0;
const W_SEC_HEADING: f64 = 5.0;
const W_SEC_BODY_EXACT: f64 = 2.0;
const W_SEC_BODY_STEMS: f64 = 1.0;

const W_NOTE_TITLE: f64 = 6.0;
const W_NOTE_ALIASES: f64 = 5.0;
const W_NOTE_PATH: f64 = 3.5;
const W_NOTE_SUMMARY: f64 = 1.5;
const W_NOTE_TAGS: f64 = 3.0;

// RRF-Konstante & Leg-Gewichte
const RRF_K: f64 = 60.0;
const W_LEG_SEC: f64 = 1.0;
const W_LEG_NOTE_META: f64 = 1.35;
const W_LEG_NOTE_SUMMARY: f64 = 0.25;
const W_LEG_COMPOUND: f64 = 0.75;
const W_LEG_TRI: f64 = 0.55;
const W_LEG_TYPO: f64 = 0.85;
const W_LEG_PROX: f64 = 0.45;

// Notizfaktoren
const SOURCE_WEIGHT: f64 = 0.7;
const SUPERSEDED_WEIGHT: f64 = 0.7;
const FLAGGED_STALE_WEIGHT: f64 = 0.55;
const INACTIVE_STATUS_WEIGHT: f64 = 0.85;
const H1_ECHO_WEIGHT: f64 = 0.65;
const MMR_LAMBDA: f64 = 0.82;
const MMR_WINDOW: usize = 20;

fn tune(name: &str, default: f64) -> f64 {
    if cfg!(debug_assertions) {
        std::env::var(name).ok().and_then(|x| x.parse().ok()).unwrap_or(default)
    } else {
        default
    }
}

fn overview_boost() -> f64 {
    tune("WB_TUNE_OVERVIEW", 2.0)
}

fn source_weight() -> f64 {
    tune("WB_TUNE_SOURCE", SOURCE_WEIGHT)
}

fn superseded_weight() -> f64 {
    tune("WB_TUNE_SUPERSEDED", SUPERSEDED_WEIGHT)
}

struct SecMeta {
    note_id: i64,
    idx: u32,
    title: String,
    kind: SectionKind,
    line_start: u32,
    line_end: u32,
    own_end: u32,
    tokens: u32,
    anchor: String,
    path: NotePath,
    ntype: NoteType,
    project: Option<String>,
    date: Option<String>,
    checked_on: Option<String>,
    mtime_ns: i64,
    status: Option<NoteStatus>,
    level: u8,
    breadcrumb: String,
    flagged_stale: Option<String>,
    flagged_reason: Option<String>,
    superseded_by: Option<String>,
    project_status: Option<NoteStatus>,
    tags: Vec<String>,
}

impl SecMeta {
    fn heading_only(&self) -> bool {
        self.level > 0 && self.line_end == self.line_start
    }

    /// Reiner H1-Echo-Abschnitt ohne eigenen Fließtext vor dem ersten Unterabschnitt.
    fn is_h1_echo(&self) -> bool {
        self.level == 1 && self.own_end == self.line_start && self.line_end > self.line_start
    }
}

type VocabEntry = (String, i64, Vec<[char; 2]>);

/// Sauberes Oberflächenvokabular (strictly `sec_vocab` auf `breadcrumb`/`heading`/`body_exact`
/// plus `note_vocab`, niemals `body_stems`).
struct CleanVocab {
    terms: HashMap<String, i64>,
    by_len: HashMap<usize, Vec<VocabEntry>>,
}

impl CleanVocab {
    fn load(conn: &rusqlite::Connection) -> Result<Self> {
        let mut st = conn.prepare_cached(
            "SELECT term, sum(doc) FROM (
                SELECT term, doc FROM sec_vocab WHERE col IN ('breadcrumb', 'heading', 'body_exact')
                UNION ALL
                SELECT term, doc FROM note_vocab
            ) GROUP BY term",
        )?;
        let mut terms: HashMap<String, i64> = HashMap::new();
        let mut by_len: HashMap<usize, Vec<VocabEntry>> = HashMap::new();
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for r in rows {
            let (term, doc) = r?;
            terms.insert(term.clone(), doc);
            // Interne Technik-Tokens (`cpp_tok`, `3_3_5a`) nie als Tippfehler vorschlagen.
            if !term.contains('_') && term.chars().any(|c| c.is_alphabetic()) {
                let chars: Vec<char> = term.chars().collect();
                let len = chars.len();
                if len >= 3 {
                    let bg = make_bigrams(&chars);
                    by_len.entry(len).or_default().push((term, doc, bg));
                }
            }
        }
        Ok(CleanVocab { terms, by_len })
    }
}

fn make_bigrams(chars: &[char]) -> Vec<[char; 2]> {
    if chars.len() < 2 {
        return Vec::new();
    }
    let mut v: Vec<[char; 2]> = chars.windows(2).map(|w| [w[0], w[1]]).collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn count_shared_bigrams(a: &[[char; 2]], b: &[[char; 2]]) -> usize {
    let (mut i, mut j, mut shared) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Equal => {
                shared += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
    }
    shared
}

/// Anfangsbuchstabenfreie OSA-Tippfehlerkorrektur ausschließlich auf dem sauberen
/// Oberflächenvokabular mit Längen-Bucket und garantiert falsch-negativ-freiem 2-Gramm-Vorfilter.
fn correct_osa(vocab: &CleanVocab, query: &str) -> Option<String> {
    let qchars: Vec<char> = query.chars().collect();
    let qlen = qchars.len();
    if qlen < 4 {
        return None;
    }
    let max_dist = if qlen <= 5 { 1 } else { 2 };
    let qbg = make_bigrams(&qchars);
    let min_shared = qlen.saturating_sub(1).saturating_sub(3 * max_dist);
    let lo = qlen.saturating_sub(max_dist).max(3);
    let hi = qlen + max_dist;
    let mut best: Option<(usize, i64, &str)> = None;
    for len in lo..=hi {
        let Some(bucket) = vocab.by_len.get(&len) else { continue };
        for (cand, doc, cbg) in bucket {
            if is_stopword(cand) {
                continue;
            }
            if min_shared > 0 && count_shared_bigrams(&qbg, cbg) < min_shared {
                continue;
            }
            if let Some(d) = osa_distance(query, cand, max_dist) {
                if d == 0 {
                    continue;
                }
                let better = match best {
                    None => true,
                    Some((bd, bdoc, bt)) => d < bd || (d == bd && (*doc > bdoc || (*doc == bdoc && cand.as_str() < bt))),
                };
                if better {
                    best = Some((d, *doc, cand.as_str()));
                }
            }
        }
    }
    best.map(|b| b.2.to_string())
}

/// Vokabulargestützter DP-Komposita-Zerleger für deutsche Zusammensetzungen (≥ 7 Zeichen)
/// mit Fugenelementen (`""`, `"s"`, `"es"`, `"n"`, `"en"`) und Stamm-Abgleich (`farb`→`farbe`).
fn split_compound(vocab: &CleanVocab, word: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = word.chars().collect();
    let n = chars.len();
    if n < 7 {
        return None;
    }
    let lookup_part = |part: &str| -> Option<(String, bool, i64)> {
        if part.chars().count() < 3 || is_stopword(part) {
            return None;
        }
        if let Some(&df) = vocab.terms.get(part) {
            return Some((part.to_string(), true, df));
        }
        let mut best: Option<(String, i64)> = None;
        for suffix in ["e", "en", "n", "s"] {
            let cand = format!("{part}{suffix}");
            if let Some(&df) = vocab.terms.get(&cand)
                && !is_stopword(&cand)
                && best.as_ref().is_none_or(|(_, bdf)| df > *bdf)
            {
                best = Some((cand, df));
            }
        }
        best.map(|(c, df)| (c, false, df))
    };

    // dp[pos] = bestes (Score, Teile) für chars[0..pos], höchstens 3 Teile
    let mut dp: Vec<Option<(f64, Vec<String>)>> = vec![None; n + 1];
    dp[0] = Some((0.0, Vec::new()));
    let links: &[&[char]] = &[&[], &['s'], &['e', 's'], &['n'], &['e', 'n']];

    for i in 0..n {
        let Some((base_score, base_parts)) = dp[i].clone() else { continue };
        if base_parts.len() >= 3 {
            continue;
        }
        let allowed_links: &[&[char]] = if i == 0 { &[&[]] } else { links };
        for link in allowed_links {
            let start = i + link.len();
            if start + 3 > n {
                continue;
            }
            if !link.is_empty() && &chars[i..start] != *link {
                continue;
            }
            for j in (start + 3)..=n {
                if i == 0 && j == n {
                    continue; // Muss mindestens 2 Teile ergeben
                }
                let seg: String = chars[start..j].iter().collect();
                let Some((canon, exact, df)) = lookup_part(&seg) else { continue };
                let part_len = (j - start) as f64;
                let exact_bonus = if exact { 1.5 } else { 0.4 };
                let link_pen = if link.is_empty() { 0.0 } else { 0.15 };
                let split_pen = if base_parts.is_empty() { 0.0 } else { 1.2 };
                let sc = base_score + part_len.sqrt() * 2.0 + exact_bonus + (df as f64).ln_1p() * 0.2 - link_pen - split_pen;
                let mut next_parts = base_parts.clone();
                next_parts.push(canon);
                let better = match &dp[j] {
                    None => true,
                    Some((prev_sc, prev_parts)) => {
                        sc > *prev_sc + 1e-9 || ((sc - *prev_sc).abs() < 1e-9 && next_parts.len() < prev_parts.len())
                    }
                };
                if better {
                    dp[j] = Some((sc, next_parts));
                }
            }
        }
    }
    dp[n].as_ref().filter(|(_, parts)| parts.len() >= 2).map(|(_, parts)| parts.clone())
}

// ---------------- FTS5-Hilfen ----------------

fn fts_quote(s: &str) -> String {
    let cleaned: String = s.chars().filter(|&c| c != '"' && !c.is_control()).collect();
    format!("\"{cleaned}\"")
}

fn fts_or_list(terms: &[String]) -> Option<String> {
    let parts: Vec<String> = terms.iter().filter(|s| !s.is_empty()).map(|s| fts_quote(s)).collect();
    if parts.is_empty() {
        None
    } else if parts.len() == 1 {
        Some(parts.into_iter().next().unwrap())
    } else {
        Some(format!("({})", parts.join(" OR ")))
    }
}

fn fts_prefix_or_list(terms: &[String]) -> Option<String> {
    let parts: Vec<String> = terms.iter().filter(|s| !s.is_empty()).map(|s| format!("{}*", fts_quote(s))).collect();
    if parts.is_empty() {
        None
    } else if parts.len() == 1 {
        Some(parts.into_iter().next().unwrap())
    } else {
        Some(format!("({})", parts.join(" OR ")))
    }
}

fn query_sec_fts(conn: &rusqlite::Connection, match_expr: &str) -> Result<HashMap<i64, f64>> {
    if match_expr.trim().is_empty() {
        return Ok(HashMap::new());
    }
    let mut st = conn.prepare_cached(&format!(
        "SELECT rowid, bm25(sec_fts, {W_SEC_BREADCRUMB}, {W_SEC_HEADING}, {W_SEC_BODY_EXACT}, {W_SEC_BODY_STEMS})
         FROM sec_fts WHERE sec_fts MATCH ?1"
    ))?;
    let mut out = HashMap::new();
    let rows = st.query_map(params![match_expr], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))?;
    for r in rows {
        let (id, s) = r?;
        out.insert(id, (-s).max(1e-9));
    }
    Ok(out)
}

fn query_note_fts(conn: &rusqlite::Connection, match_expr: &str) -> Result<HashMap<i64, f64>> {
    if match_expr.trim().is_empty() {
        return Ok(HashMap::new());
    }
    let mut st = conn.prepare_cached(&format!(
        "SELECT rowid, bm25(note_fts, {W_NOTE_TITLE}, {W_NOTE_ALIASES}, {W_NOTE_PATH}, {W_NOTE_SUMMARY}, {W_NOTE_TAGS})
         FROM note_fts WHERE note_fts MATCH ?1"
    ))?;
    let mut out = HashMap::new();
    let rows = st.query_map(params![match_expr], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))?;
    for r in rows {
        let (id, s) = r?;
        out.insert(id, (-s).max(1e-9));
    }
    Ok(out)
}

fn query_sec_tri(conn: &rusqlite::Connection, needle: &str) -> Result<HashMap<i64, f64>> {
    let cleaned: String = needle.chars().filter(|&c| c != '"' && !c.is_control()).collect();
    if cleaned.chars().count() < 3 {
        return Ok(HashMap::new());
    }
    let mut st = conn.prepare_cached("SELECT rowid, bm25(sec_tri) FROM sec_tri WHERE sec_tri MATCH ?1")?;
    let mut out = HashMap::new();
    let rows = st.query_map(params![format!("\"{cleaned}\"")], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)))?;
    for r in rows {
        let (id, s) = r?;
        out.insert(id, (-s).max(1e-9));
    }
    Ok(out)
}

fn sections_of_notes(conn: &rusqlite::Connection, note_ids: &[i64]) -> Result<HashMap<i64, Vec<i64>>> {
    let mut out: HashMap<i64, Vec<i64>> = HashMap::new();
    for chunk in note_ids.chunks(400) {
        let qs = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT id, note_id FROM sections WHERE note_id IN ({qs})");
        let mut st = conn.prepare(&sql)?;
        let rows = st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        for r in rows {
            let (sid, nid) = r?;
            out.entry(nid).or_default().push(sid);
        }
    }
    Ok(out)
}

/// Lädt die repräsentativste Abschnitts-ID je Notiz (erster Abschnitt mit Text, sonst erster Abschnitt)
/// für reine Notiz-Treffer ohne direkten `sec_fts`-Treffer.
fn representative_sections(conn: &rusqlite::Connection, note_ids: &[i64]) -> Result<HashMap<i64, i64>> {
    let mut out: HashMap<i64, (bool, u32, i64)> = HashMap::new(); // note_id -> (has_text, idx, sec_id)
    for chunk in note_ids.chunks(400) {
        let qs = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT id, note_id, idx, level, line_start, line_end FROM sections WHERE note_id IN ({qs}) ORDER BY note_id, idx");
        let mut st = conn.prepare(&sql)?;
        let rows = st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, u32>(2)?,
                r.get::<_, u8>(3)?,
                r.get::<_, u32>(4)?,
                r.get::<_, u32>(5)?,
            ))
        })?;
        for r in rows {
            let (sid, nid, idx, level, ls, le) = r?;
            let has_text = !(level > 0 && le == ls);
            match out.get(&nid) {
                None => {
                    out.insert(nid, (has_text, idx, sid));
                }
                Some(&(prev_text, prev_idx, _)) => {
                    if (has_text && !prev_text) || (has_text == prev_text && idx < prev_idx) {
                        out.insert(nid, (has_text, idx, sid));
                    }
                }
            }
        }
    }
    Ok(out.into_iter().map(|(nid, (_, _, sid))| (nid, sid)).collect())
}

fn note_ids_of_sections(conn: &rusqlite::Connection, sec_ids: &[i64]) -> Result<HashMap<i64, i64>> {
    let mut out = HashMap::with_capacity(sec_ids.len());
    for chunk in sec_ids.chunks(400) {
        let qs = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT id, note_id FROM sections WHERE id IN ({qs})");
        let mut st = conn.prepare(&sql)?;
        for r in st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            let (sid, nid) = r?;
            out.insert(sid, nid);
        }
    }
    Ok(out)
}

fn competition_rrf(scores: &HashMap<i64, f64>, weight: f64) -> HashMap<i64, f64> {
    if scores.is_empty() {
        return HashMap::new();
    }
    let mut pairs: Vec<(i64, f64)> = scores.iter().map(|(&id, &s)| (id, s)).collect();
    pairs.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut out = HashMap::with_capacity(pairs.len());
    let mut rank = 1usize;
    for (idx, (id, s)) in pairs.iter().enumerate() {
        if idx > 0 && (pairs[idx - 1].1 - s).abs() >= 1e-9 {
            rank = idx + 1;
        }
        out.insert(*id, weight / (RRF_K + rank as f64));
    }
    out
}

/// Kombiniert Notiz-Metadaten-Treffer (`title`/`aliases`/`path`/`tags`, höher gewichtet) und
/// reine `summary`-Treffer (niedriger gewichtet, verhindert Doppelzählung des ersten Satzes)
/// unverzerrt auf Notizebene (`note_id -> rrf`).
fn combine_note_rrf(meta_scores: &HashMap<i64, f64>, summary_scores: &HashMap<i64, f64>, scale: f64) -> HashMap<i64, f64> {
    let mut out = competition_rrf(meta_scores, W_LEG_NOTE_META * scale);
    let sum_rrf = competition_rrf(summary_scores, W_LEG_NOTE_SUMMARY * scale);
    for (nid, val) in sum_rrf {
        out.entry(nid).or_insert(val);
    }
    out
}

fn merge_max(dst: &mut HashMap<i64, f64>, src: HashMap<i64, f64>) {
    for (k, v) in src {
        dst.entry(k).and_modify(|e| *e = e.max(v)).or_insert(v);
    }
}

// ---------------- Ausgewertete Atome ----------------

struct EvalAtom {
    raw: String,
    exact_token: Option<String>,
    forms: Vec<String>,
    highlight_forms: HashSet<String>,
    substring_needle: Option<String>,
    stop: bool,
    corrected: Option<String>,
    substring: bool,
    /// Abschnittsebene (`sec_fts`, Synonyme-`sec_fts`, Komposita, `sec_tri`, Tippfehler-`sec_fts`).
    sec_rrf: HashMap<i64, f64>,
    /// Notizebene (`note_fts`: 1 Eintrag/Notiz, unverzerrtes Ranking).
    note_rrf: HashMap<i64, f64>,
    /// Nach Projektion zusammengeführter RRF-Wert je Abschnitt.
    rrf: HashMap<i64, f64>,
    /// Alle getroffenen Abschnitte (nach Projektion).
    all_matched: HashSet<i64>,
    idf: f64,
}

fn eval_positive_atom(
    conn: &rusqlite::Connection,
    an: &Analyzer,
    syns: &SynonymTable,
    vocab: &mut Option<CleanVocab>,
    atom: &Atom,
    is_stop: bool,
) -> Result<EvalAtom> {
    if is_stop {
        let raw = match atom {
            Atom::Term { raw, .. } | Atom::Phrase { raw, .. } | Atom::Prefix { raw, .. } => raw.clone(),
        };
        return Ok(EvalAtom {
            forms: an.surface_forms(&raw),
            raw,
            exact_token: None,
            highlight_forms: HashSet::new(),
            substring_needle: None,
            stop: true,
            corrected: None,
            substring: false,
            sec_rrf: HashMap::new(),
            note_rrf: HashMap::new(),
            rrf: HashMap::new(),
            all_matched: HashSet::new(),
            idf: 0.0,
        });
    }

    match atom {
        Atom::Phrase { raw, tokens, field } => {
            let phrase_exact = tokens.join(" ");
            let mut phrase_variants = vec![phrase_exact.clone()];
            let folded_phrase: String = tokens.iter().map(|t| fold(t)).collect::<Vec<_>>().join(" ");
            if folded_phrase != phrase_exact && !folded_phrase.is_empty() {
                phrase_variants.push(folded_phrase);
            }
            let qexpr = fts_or_list(&phrase_variants).unwrap_or_default();
            let mut sec_scores = HashMap::new();
            let mut note_meta = HashMap::new();
            let mut note_summary = HashMap::new();
            match field {
                FieldScope::Title => {
                    note_meta = query_note_fts(conn, &format!("title : {qexpr}"))?;
                }
                FieldScope::Heading => {
                    sec_scores = query_sec_fts(conn, &format!("{{breadcrumb heading}} : {qexpr}"))?;
                }
                FieldScope::Any => {
                    sec_scores = query_sec_fts(conn, &format!("{{breadcrumb heading body_exact}} : {qexpr}"))?;
                    note_meta = query_note_fts(conn, &format!("{{title aliases path tags}} : {qexpr}"))?;
                    note_summary = query_note_fts(conn, &format!("summary : {qexpr}"))?;
                }
            }
            let sec_rrf = competition_rrf(&sec_scores, W_LEG_SEC);
            let note_rrf = combine_note_rrf(&note_meta, &note_summary, 1.0);
            let hl: HashSet<String> = tokens.iter().cloned().collect();
            Ok(EvalAtom {
                raw: raw.clone(),
                exact_token: None,
                forms: tokens.clone(),
                highlight_forms: hl,
                substring_needle: None,
                stop: false,
                corrected: None,
                substring: false,
                sec_rrf,
                note_rrf,
                rrf: HashMap::new(),
                all_matched: HashSet::new(),
                idf: 0.1,
            })
        }
        Atom::Prefix { raw, prefix, field } => {
            let mut prefs = vec![prefix.clone()];
            let fp = fold(prefix);
            if !fp.is_empty() && fp != *prefix {
                prefs.push(fp);
            }
            let pexpr = fts_prefix_or_list(&prefs).unwrap_or_default();
            let mut sec_scores = HashMap::new();
            let mut note_meta = HashMap::new();
            let mut note_summary = HashMap::new();
            match field {
                FieldScope::Title => {
                    note_meta = query_note_fts(conn, &format!("title : {pexpr}"))?;
                }
                FieldScope::Heading => {
                    sec_scores = query_sec_fts(conn, &format!("{{breadcrumb heading}} : {pexpr}"))?;
                }
                FieldScope::Any => {
                    sec_scores = query_sec_fts(conn, &format!("{{breadcrumb heading body_exact}} : {pexpr}"))?;
                    note_meta = query_note_fts(conn, &format!("{{title aliases path tags}} : {pexpr}"))?;
                    note_summary = query_note_fts(conn, &format!("summary : {pexpr}"))?;
                }
            }
            let sec_rrf = competition_rrf(&sec_scores, W_LEG_SEC);
            let note_rrf = combine_note_rrf(&note_meta, &note_summary, 1.0);
            Ok(EvalAtom {
                raw: raw.clone(),
                exact_token: None,
                forms: prefs,
                highlight_forms: HashSet::new(),
                substring_needle: Some(prefix.clone()),
                stop: false,
                corrected: None,
                substring: false,
                sec_rrf,
                note_rrf,
                rrf: HashMap::new(),
                all_matched: HashSet::new(),
                idf: 0.1,
            })
        }
        Atom::Term { raw, field } => eval_term_atom(conn, an, syns, vocab, raw, *field),
    }
}

fn eval_term_atom(
    conn: &rusqlite::Connection,
    an: &Analyzer,
    syns: &SynonymTable,
    vocab: &mut Option<CleanVocab>,
    raw: &str,
    field: FieldScope,
) -> Result<EvalAtom> {
    let scanned = scan_tokens(raw);
    if scanned.is_empty() {
        return Ok(EvalAtom {
            raw: raw.to_string(),
            exact_token: None,
            forms: Vec::new(),
            highlight_forms: HashSet::new(),
            substring_needle: None,
            stop: false,
            corrected: None,
            substring: false,
            sec_rrf: HashMap::new(),
            note_rrf: HashMap::new(),
            rrf: HashMap::new(),
            all_matched: HashSet::new(),
            idf: 0.1,
        });
    }

    // Bindestrich-Kompositum (`gpt-4o`, `Windows-PC`, `link-dead`)
    if scanned.len() >= 2 {
        let exact_parts: Vec<String> = scanned.iter().map(|t| t.exact.clone()).collect();
        let phrase = exact_parts.join(" ");
        let joined = exact_parts.join("_");
        let p_q = fts_quote(&phrase);
        let j_q = fts_quote(&joined);
        let mut sec_scores = HashMap::new();
        let mut note_meta = HashMap::new();
        let mut note_summary = HashMap::new();
        match field {
            FieldScope::Title => {
                note_meta = query_note_fts(conn, &format!("title : {p_q}"))?;
            }
            FieldScope::Heading => {
                sec_scores = query_sec_fts(conn, &format!("{{breadcrumb heading}} : {p_q}"))?;
            }
            FieldScope::Any => {
                sec_scores = query_sec_fts(
                    conn,
                    &format!("{{breadcrumb heading body_exact}} : {p_q} OR body_stems : {j_q}"),
                )?;
                note_meta = query_note_fts(conn, &format!("{{title aliases path tags}} : {p_q}"))?;
                note_summary = query_note_fts(conn, &format!("summary : {p_q}"))?;
            }
        }
        if sec_scores.is_empty() && note_meta.is_empty() && note_summary.is_empty() && field == FieldScope::Any {
            let and_q = exact_parts.iter().map(|p| fts_quote(p)).collect::<Vec<_>>().join(" AND ");
            sec_scores = query_sec_fts(conn, &and_q)?;
            note_meta = query_note_fts(conn, &format!("{{title aliases path tags}} : ({and_q})"))?;
            note_summary = query_note_fts(conn, &format!("summary : ({and_q})"))?;
        }
        let sec_rrf = competition_rrf(&sec_scores, W_LEG_SEC);
        let note_rrf = combine_note_rrf(&note_meta, &note_summary, 1.0);
        let hl: HashSet<String> = exact_parts.iter().cloned().collect();
        return Ok(EvalAtom {
            raw: raw.to_string(),
            exact_token: None,
            forms: exact_parts,
            highlight_forms: hl,
            substring_needle: None,
            stop: false,
            corrected: None,
            substring: false,
            sec_rrf,
            note_rrf,
            rrf: HashMap::new(),
            all_matched: HashSet::new(),
            idf: 0.1,
        });
    }

    let tok = &scanned[0];
    let exact = tok.exact.clone();
    let is_code_tok = tok.is_code_tok;
    let surface = if is_code_tok { vec![exact.clone()] } else { an.surface_forms(tok.raw) };
    let all_forms = if is_code_tok { vec![exact.clone()] } else { an.stem_forms(tok.raw) };
    let stem_prefixes: Vec<String> = if is_code_tok {
        Vec::new()
    } else {
        all_forms
            .iter()
            .filter(|f| !surface.contains(f) && f.chars().count() >= 4)
            .cloned()
            .collect()
    };

    let mut sec_scores = HashMap::new();
    let mut note_meta = HashMap::new();
    let mut note_summary = HashMap::new();
    run_term_fts(conn, field, &surface, &all_forms, &stem_prefixes, &mut sec_scores, &mut note_meta, &mut note_summary)?;

    let mut sec_rrf = competition_rrf(&sec_scores, W_LEG_SEC);
    let mut note_rrf = combine_note_rrf(&note_meta, &note_summary, 1.0);

    let exact_hit_count = sec_rrf.len().max(note_rrf.len());
    let mut highlight_forms: HashSet<String> = all_forms.iter().cloned().collect();
    let mut forms_out = all_forms.clone();
    let mut corrected: Option<String> = None;
    let mut substring = false;
    let mut substring_needle: Option<String> = None;

    // Leg 3: DE↔EN-Synonyme (0.65×, nur für normale Wörter ohne Feldeinschränkung)
    if field == FieldScope::Any && !is_code_tok {
        let syn_words = syns.lookup(tok.raw);
        if !syn_words.is_empty() {
            let mut syn_surface = Vec::new();
            let mut syn_all = Vec::new();
            let mut syn_prefixes = Vec::new();
            for sw in &syn_words {
                for sf in an.surface_forms(sw) {
                    if !syn_surface.contains(&sf) {
                        syn_surface.push(sf);
                    }
                }
                for af in an.stem_forms(sw) {
                    highlight_forms.insert(af.clone());
                    if !syn_all.contains(&af) {
                        syn_all.push(af);
                    }
                }
            }
            for af in &syn_all {
                if !syn_surface.contains(af) && af.chars().count() >= 4 {
                    syn_prefixes.push(af.clone());
                }
            }
            let mut syn_sec = HashMap::new();
            let mut syn_meta = HashMap::new();
            let mut syn_sum = HashMap::new();
            run_term_fts(conn, FieldScope::Any, &syn_surface, &syn_all, &syn_prefixes, &mut syn_sec, &mut syn_meta, &mut syn_sum)?;
            // Exakt-Treffer (>= 1.0/61) schlagen Synonym-Treffer stets:
            // Synonyme summieren sich aus sec (0.45*0.65) + note_meta (0.55*0.65) <= 0.65/61 < 1.0/61.
            for (sid, val) in competition_rrf(&syn_sec, 0.45 * SYNONYM_WEIGHT) {
                sec_rrf.entry(sid).or_insert(val);
            }
            let syn_note_meta = competition_rrf(&syn_meta, 0.55 * SYNONYM_WEIGHT);
            for (nid, val) in syn_note_meta {
                note_rrf.entry(nid).or_insert(val);
            }
            let syn_note_sum = competition_rrf(&syn_sum, 0.15 * SYNONYM_WEIGHT);
            for (nid, val) in syn_note_sum {
                note_rrf.entry(nid).or_insert(val);
            }
        }
    }

    // Leg 4: Vokabulargestützte DP-Komposita-Zerlegung (≥ 7 Zeichen, < 3 exakte Treffer)
    if field == FieldScope::Any && !is_code_tok && exact.chars().count() >= 7 && exact_hit_count < 3 {
        if vocab.is_none() {
            *vocab = Some(CleanVocab::load(conn)?);
        }
        if let Some(parts) = split_compound(vocab.as_ref().unwrap(), &exact) {
            let comp_sec = eval_compound_parts(conn, an, &parts)?;
            for p in &parts {
                for f in an.stem_forms(p) {
                    highlight_forms.insert(f);
                }
            }
            for (sid, val) in comp_sec {
                sec_rrf.entry(sid).and_modify(|e| *e = e.max(val)).or_insert(val);
            }
        }
    }

    // Leg 5: Sparse-gegated Trigramm-Fallback (< 3 FTS5-Treffer oder Code-/Pfad-Tokens).
    // Symmetrisch kodierte Sprachtokens (`C++`, `C#`, `F#`, `.NET`) laufen nie über `sec_tri`,
    // damit z. B. `.NET` kein `example.net` anzieht.
    let is_encoded_lang = matches!(exact.as_str(), "cpp_tok" | "csharp_tok" | "fsharp_tok" | "dotnet_tok");
    let is_code_or_path = !is_encoded_lang && (is_code_tok || raw.contains(['.', '/', '\\', '_', '-']));
    let clean_raw = fold_clean(raw);
    let min_tri_len = if is_code_or_path { 3 } else { 4 };
    let allow_tri = !is_encoded_lang
        && field == FieldScope::Any
        && clean_raw.chars().count() >= min_tri_len
        && if is_code_tok { exact_hit_count == 0 } else { exact_hit_count < 3 || is_code_or_path };
    if allow_tri {
        let mut tri_scores = query_sec_tri(conn, &clean_raw)?;
        let folded_raw = fold(raw);
        if folded_raw != clean_raw && folded_raw.chars().count() >= min_tri_len {
            merge_max(&mut tri_scores, query_sec_tri(conn, &folded_raw)?);
        }
        let tri_rrf = competition_rrf(&tri_scores, W_LEG_TRI);
        for (sid, val) in tri_rrf {
            if let std::collections::hash_map::Entry::Vacant(e) = sec_rrf.entry(sid) {
                e.insert(val);
                substring = true;
            }
        }
        if substring {
            substring_needle = Some(clean_raw);
        }
    }

    // Leg 6: Anfangsbuchstabenfreie OSA-Tippfehlerkorrektur über sauberes Oberflächenvokabular
    if sec_rrf.is_empty() && note_rrf.is_empty() && !is_code_tok && exact.chars().count() >= 4 {
        if vocab.is_none() {
            *vocab = Some(CleanVocab::load(conn)?);
        }
        if let Some(cor) = correct_osa(vocab.as_ref().unwrap(), &exact) {
            let c_surface = an.surface_forms(&cor);
            let c_all = an.stem_forms(&cor);
            let c_prefixes: Vec<String> = c_all
                .iter()
                .filter(|f| !c_surface.contains(f) && f.chars().count() >= 4)
                .cloned()
                .collect();
            let mut c_sec = HashMap::new();
            let mut c_meta = HashMap::new();
            let mut c_sum = HashMap::new();
            run_term_fts(conn, field, &c_surface, &c_all, &c_prefixes, &mut c_sec, &mut c_meta, &mut c_sum)?;
            sec_rrf = competition_rrf(&c_sec, W_LEG_SEC * W_LEG_TYPO);
            note_rrf = combine_note_rrf(&c_meta, &c_sum, W_LEG_TYPO);
            // Re-Expansion über Komposita, falls korrigiertes Wort lang und selten ist
            if field == FieldScope::Any && sec_rrf.len().max(note_rrf.len()) < 3 && cor.chars().count() >= 7
                && let Some(parts) = split_compound(vocab.as_ref().unwrap(), &cor)
            {
                let comp_sec = eval_compound_parts(conn, an, &parts)?;
                for p in &parts {
                    for f in an.stem_forms(p) {
                        highlight_forms.insert(f);
                    }
                }
                for (sid, val) in comp_sec {
                    sec_rrf.entry(sid).or_insert(val * W_LEG_TYPO);
                }
            }
            for f in &c_all {
                highlight_forms.insert(f.clone());
                if !forms_out.contains(f) {
                    forms_out.push(f.clone());
                }
            }
            corrected = Some(cor);
        }
    }

    Ok(EvalAtom {
        raw: raw.to_string(),
        exact_token: Some(exact),
        forms: forms_out,
        highlight_forms,
        substring_needle,
        stop: false,
        corrected,
        substring,
        sec_rrf,
        note_rrf,
        rrf: HashMap::new(),
        all_matched: HashSet::new(),
        idf: 0.1,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_term_fts(
    conn: &rusqlite::Connection,
    field: FieldScope,
    surface: &[String],
    all_forms: &[String],
    stem_prefixes: &[String],
    sec_scores: &mut HashMap<i64, f64>,
    note_meta: &mut HashMap<i64, f64>,
    note_summary: &mut HashMap<i64, f64>,
) -> Result<()> {
    let Some(surf_q) = fts_or_list(surface) else { return Ok(()) };
    let all_q = fts_or_list(all_forms).unwrap_or_else(|| surf_q.clone());
    let pref_q = fts_prefix_or_list(stem_prefixes);
    match field {
        FieldScope::Title => {
            merge_max(note_meta, query_note_fts(conn, &format!("title : {surf_q}"))?);
            if note_meta.is_empty()
                && let Some(pq) = pref_q
            {
                let mut fb = query_note_fts(conn, &format!("title : {pq}"))?;
                for v in fb.values_mut() {
                    *v *= 0.8;
                }
                merge_max(note_meta, fb);
            }
        }
        FieldScope::Heading => {
            merge_max(sec_scores, query_sec_fts(conn, &format!("{{breadcrumb heading}} : {surf_q}"))?);
            if sec_scores.is_empty()
                && let Some(pq) = pref_q
            {
                let mut fb = query_sec_fts(conn, &format!("{{breadcrumb heading}} : {pq}"))?;
                for v in fb.values_mut() {
                    *v *= 0.8;
                }
                merge_max(sec_scores, fb);
            }
        }
        FieldScope::Any => {
            let sec_expr = if surface == all_forms {
                surf_q.clone()
            } else {
                format!("{{breadcrumb heading body_exact}} : {surf_q} OR body_stems : {all_q}")
            };
            merge_max(sec_scores, query_sec_fts(conn, &sec_expr)?);
            if let Some(ref pq) = pref_q {
                let heading_fb = query_sec_fts(conn, &format!("{{breadcrumb heading}} : {pq}"))?;
                for (id, sc) in heading_fb {
                    sec_scores.entry(id).or_insert(sc * 0.75);
                }
            }
            merge_max(note_meta, query_note_fts(conn, &format!("{{title aliases path tags}} : {surf_q}"))?);
            merge_max(note_summary, query_note_fts(conn, &format!("summary : {surf_q}"))?);
            if let Some(pq) = pref_q {
                let meta_fb = query_note_fts(conn, &format!("{{title aliases path tags}} : {pq}"))?;
                for (id, sc) in meta_fb {
                    note_meta.entry(id).or_insert(sc * 0.75);
                }
            }
        }
    }
    Ok(())
}

fn eval_compound_parts(conn: &rusqlite::Connection, an: &Analyzer, parts: &[String]) -> Result<HashMap<i64, f64>> {
    if parts.len() < 2 {
        return Ok(HashMap::new());
    }
    let mut part_maps: Vec<HashMap<i64, f64>> = Vec::with_capacity(parts.len());
    for p in parts {
        let surf = an.surface_forms(p);
        let all = an.stem_forms(p);
        let pref: Vec<String> = all.iter().filter(|f| !surf.contains(f) && f.chars().count() >= 4).cloned().collect();
        let mut s_map = HashMap::new();
        let mut n_meta = HashMap::new();
        let mut n_sum = HashMap::new();
        run_term_fts(conn, FieldScope::Any, &surf, &all, &pref, &mut s_map, &mut n_meta, &mut n_sum)?;
        let mut combined = competition_rrf(&s_map, 0.55);
        let n_rrf = combine_note_rrf(&n_meta, &n_sum, 0.35);
        if !n_rrf.is_empty() {
            let mut nids: Vec<i64> = n_rrf.keys().copied().collect();
            nids.sort_unstable();
            let by_note = sections_of_notes(conn, &nids)?;
            for (nid, val) in n_rrf {
                if let Some(sids) = by_note.get(&nid) {
                    for &sid in sids {
                        *combined.entry(sid).or_insert(0.0) += val;
                    }
                }
            }
        }
        if combined.is_empty() {
            return Ok(HashMap::new());
        }
        part_maps.push(combined);
    }
    let mut it = part_maps.into_iter();
    let mut acc = it.next().unwrap_or_default();
    for m in it {
        acc.retain(|k, v| {
            if let Some(&v2) = m.get(k) {
                *v += v2;
                true
            } else {
                false
            }
        });
        if acc.is_empty() {
            return Ok(HashMap::new());
        }
    }
    let denom = parts.len() as f64;
    for v in acc.values_mut() {
        *v = ((*v / denom) * W_LEG_COMPOUND).min(W_LEG_COMPOUND / (RRF_K + 1.0));
    }
    Ok(acc)
}

/// Bestimmt alle Abschnitte, die durch ein verneintes Atom (`-tui`, `NOT tui`, `-"a b"`)
/// strikt ausgeschlossen werden müssen.
fn eval_negated_atom(conn: &rusqlite::Connection, an: &Analyzer, atom: &Atom) -> Result<HashSet<i64>> {
    let mut sec_ids: HashSet<i64> = HashSet::new();
    let mut note_ids: HashSet<i64> = HashSet::new();
    match atom {
        Atom::Phrase { tokens, field, .. } => {
            let p = fts_quote(&tokens.join(" "));
            match field {
                FieldScope::Title => {
                    note_ids.extend(query_note_fts(conn, &format!("title : {p}"))?.keys().copied());
                }
                FieldScope::Heading => {
                    sec_ids.extend(query_sec_fts(conn, &format!("{{breadcrumb heading}} : {p}"))?.keys().copied());
                }
                FieldScope::Any => {
                    sec_ids.extend(query_sec_fts(conn, &format!("{{breadcrumb heading body_exact}} : {p}"))?.keys().copied());
                    note_ids.extend(query_note_fts(conn, &format!("{{title aliases path tags}} : {p}"))?.keys().copied());
                }
            }
        }
        Atom::Prefix { prefix, field, .. } => {
            let p = format!("{}*", fts_quote(prefix));
            match field {
                FieldScope::Title => {
                    note_ids.extend(query_note_fts(conn, &format!("title : {p}"))?.keys().copied());
                }
                FieldScope::Heading => {
                    sec_ids.extend(query_sec_fts(conn, &format!("{{breadcrumb heading}} : {p}"))?.keys().copied());
                }
                FieldScope::Any => {
                    sec_ids.extend(query_sec_fts(conn, &format!("{{breadcrumb heading body_exact}} : {p}"))?.keys().copied());
                    note_ids.extend(query_note_fts(conn, &format!("{{title aliases path tags}} : {p}"))?.keys().copied());
                }
            }
        }
        Atom::Term { raw, field } => {
            let scanned = scan_tokens(raw);
            if scanned.is_empty() {
                return Ok(HashSet::new());
            }
            if scanned.len() >= 2 {
                let phrase = fts_quote(&scanned.iter().map(|t| t.exact.as_str()).collect::<Vec<_>>().join(" "));
                let joined = fts_quote(&scanned.iter().map(|t| t.exact.as_str()).collect::<Vec<_>>().join("_"));
                match field {
                    FieldScope::Title => {
                        note_ids.extend(query_note_fts(conn, &format!("title : {phrase}"))?.keys().copied());
                    }
                    FieldScope::Heading => {
                        sec_ids.extend(query_sec_fts(conn, &format!("{{breadcrumb heading}} : {phrase}"))?.keys().copied());
                    }
                    FieldScope::Any => {
                        sec_ids.extend(
                            query_sec_fts(conn, &format!("{{breadcrumb heading body_exact}} : {phrase} OR body_stems : {joined}"))?
                                .keys()
                                .copied(),
                        );
                        note_ids.extend(query_note_fts(conn, &format!("{{title aliases path tags}} : {phrase}"))?.keys().copied());
                    }
                }
            } else {
                let tok = &scanned[0];
                let surf = if tok.is_code_tok { vec![tok.exact.clone()] } else { an.surface_forms(tok.raw) };
                let all = if tok.is_code_tok { vec![tok.exact.clone()] } else { an.stem_forms(tok.raw) };
                let Some(sq) = fts_or_list(&surf) else { return Ok(HashSet::new()) };
                let aq = fts_or_list(&all).unwrap_or_else(|| sq.clone());
                match field {
                    FieldScope::Title => {
                        note_ids.extend(query_note_fts(conn, &format!("title : {sq}"))?.keys().copied());
                    }
                    FieldScope::Heading => {
                        sec_ids.extend(query_sec_fts(conn, &format!("{{breadcrumb heading}} : {sq}"))?.keys().copied());
                    }
                    FieldScope::Any => {
                        let expr = if surf == all {
                            sq.clone()
                        } else {
                            format!("{{breadcrumb heading body_exact}} : {sq} OR body_stems : {aq}")
                        };
                        sec_ids.extend(query_sec_fts(conn, &expr)?.keys().copied());
                        note_ids.extend(query_note_fts(conn, &format!("{{title aliases path tags}} : {sq}"))?.keys().copied());
                    }
                }
            }
        }
    }
    if !note_ids.is_empty() {
        let mut nids: Vec<i64> = note_ids.into_iter().collect();
        nids.sort_unstable();
        for sids in sections_of_notes(conn, &nids)?.into_values() {
            sec_ids.extend(sids);
        }
    }
    Ok(sec_ids)
}

// ---------------- Projekt-Auflösung ----------------

fn resolve_project_filter(conn: &rusqlite::Connection, want: &str) -> Result<String> {
    let trimmed = want.trim();
    let f = fold(trimmed);
    let norm = |s: &str| s.replace(['_', '-', ' '], "");
    let fnorm = norm(&f);

    let mut st = conn.prepare_cached("SELECT DISTINCT project FROM notes WHERE project IS NOT NULL ORDER BY project")?;
    let projects: Vec<String> = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<_>>()?;
    let folded_names: Vec<String> = projects.iter().map(|p| fold(p)).collect();

    let pick = |idx: Vec<usize>| -> Option<Result<String>> {
        match idx.len() {
            0 => None,
            1 => Some(Ok(projects[idx[0]].clone())),
            _ => Some(Err(Error::Ambiguous {
                what: "Projekt",
                query: trimmed.to_string(),
                candidates: idx.iter().map(|&i| projects[i].clone()).collect(),
            })),
        }
    };

    if let Some(r) = pick((0..projects.len()).filter(|&i| folded_names[i] == f).collect()) {
        return r;
    }
    if let Some(r) = pick((0..projects.len()).filter(|&i| norm(&folded_names[i]) == fnorm).collect()) {
        return r;
    }
    if !fnorm.is_empty() {
        if let Some(r) = pick((0..projects.len()).filter(|&i| folded_names[i].starts_with(&f)).collect()) {
            return r;
        }
        if let Some(r) = pick((0..projects.len()).filter(|&i| norm(&folded_names[i]).starts_with(&fnorm)).collect()) {
            return r;
        }
    }
    // Alias der Projektübersicht
    {
        let mut ost = conn.prepare_cached("SELECT project, aliases, title FROM notes WHERE ntype = 'overview' AND project IS NOT NULL")?;
        let mut alias_hits: Vec<String> = Vec::new();
        for r in ost.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))? {
            let (p, aliases, title) = r?;
            if (split_list(&aliases).iter().any(|a| fold(a) == f) || fold(&title) == f) && !alias_hits.contains(&p) {
                alias_hits.push(p);
            }
        }
        alias_hits.sort();
        match alias_hits.len() {
            1 => return Ok(alias_hits.into_iter().next().unwrap()),
            n if n > 1 => {
                return Err(Error::Ambiguous { what: "Projekt", query: trimmed.to_string(), candidates: alias_hits });
            }
            _ => {}
        }
    }
    // Unbekanntes Projekt → `error[not-found]` mit nächstliegenden Projektnamen per OSA
    let fc = fold_clean(trimmed);
    let max_d = (fc.chars().count() / 2).clamp(2, 5);
    let mut ranked: Vec<(usize, String)> = projects
        .iter()
        .filter_map(|p| {
            let pc = fold_clean(p);
            let d = osa_distance(&fc, &pc, max_d)
                .or_else(|| (pc.contains(&fc) || fc.contains(&pc)).then_some(max_d))
                .or_else(|| (pc.chars().next() == fc.chars().next()).then_some(max_d + 1))?;
            Some((d, p.clone()))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut suggestions: Vec<String> = ranked.into_iter().take(5).map(|x| x.1).collect();
    if suggestions.is_empty() {
        suggestions = projects.into_iter().take(5).collect();
    }
    Err(Error::NotFound { what: "Projekt", query: trimmed.to_string(), suggestions })
}

// ---------------- AST-Planung & Auswertung ----------------

enum PlanExpr {
    Atom(usize),
    Not(Box<PlanExpr>),
    And(Vec<PlanExpr>),
    Or(Vec<PlanExpr>),
}

fn build_plan(expr: &Expr, pos_atoms: &mut Vec<Atom>, neg_atoms: &mut Vec<Atom>, in_not: bool) -> PlanExpr {
    match expr {
        Expr::Atom(a) => {
            if in_not {
                let idx = neg_atoms.len();
                neg_atoms.push(a.clone());
                PlanExpr::Atom(idx)
            } else {
                let idx = pos_atoms.len();
                pos_atoms.push(a.clone());
                PlanExpr::Atom(idx)
            }
        }
        Expr::Not(inner) => PlanExpr::Not(Box::new(build_plan(inner, pos_atoms, neg_atoms, !in_not))),
        Expr::And(es) => PlanExpr::And(es.iter().map(|e| build_plan(e, pos_atoms, neg_atoms, in_not)).collect()),
        Expr::Or(es) => PlanExpr::Or(es.iter().map(|e| build_plan(e, pos_atoms, neg_atoms, in_not)).collect()),
    }
}

fn eval_bool_plan(
    plan: &PlanExpr,
    sid: i64,
    note_id: i64,
    pos_eval: &[EvalAtom],
    pos_note_hits: &[HashSet<i64>],
    neg_sets: &[HashSet<i64>],
    in_not: bool,
) -> bool {
    match plan {
        PlanExpr::Atom(idx) => {
            if in_not {
                neg_sets[*idx].contains(&sid)
            } else {
                let ev = &pos_eval[*idx];
                ev.stop || ev.all_matched.contains(&sid) || pos_note_hits[*idx].contains(&note_id)
            }
        }
        PlanExpr::Not(inner) => !eval_bool_plan(inner, sid, note_id, pos_eval, pos_note_hits, neg_sets, !in_not),
        PlanExpr::And(es) => es.iter().all(|e| eval_bool_plan(e, sid, note_id, pos_eval, pos_note_hits, neg_sets, in_not)),
        PlanExpr::Or(es) => es.iter().any(|e| eval_bool_plan(e, sid, note_id, pos_eval, pos_note_hits, neg_sets, in_not)),
    }
}

fn is_atom_stopword(a: &Atom) -> bool {
    match a {
        Atom::Term { raw, field: FieldScope::Any } => {
            let toks = scan_tokens(raw);
            toks.len() == 1 && !toks[0].is_code_tok && is_stopword(&toks[0].exact)
        }
        _ => false,
    }
}

// ---------------- Hauptsuche ----------------

pub(crate) fn search(v: &Vault, q: &SearchQuery) -> Result<SearchResult> {
    let conn = &v.db.conn;
    let an = Analyzer::new();

    // Datumsfilter der CLI vorab validieren
    if let Some(s) = &q.since
        && days_from_date(s).is_none()
    {
        return Err(Error::Usage {
            message: format!("ungültiges Datum in --since: {s}"),
            hint: Some("Datum als JJJJ-MM-TT angeben, z. B. --since 2026-01-01".into()),
        });
    }
    if let Some(u) = &q.until
        && days_from_date(u).is_none()
    {
        return Err(Error::Usage {
            message: format!("ungültiges Datum in --until: {u}"),
            hint: Some("Datum als JJJJ-MM-TT angeben, z. B. --until 2026-12-31".into()),
        });
    }

    let has_external_filters = q.project.is_some()
        || q.note_type.is_some()
        || q.kind.is_some()
        || q.prefix.is_some()
        || q.status.is_some()
        || !q.tags.is_empty()
        || q.since.is_some()
        || q.until.is_some();

    let parsed: ParsedQuery = parse_query(&q.text, has_external_filters)?;
    let has_any_filter = has_external_filters || !parsed.filters.is_empty();

    if !parsed.has_positive && !has_any_filter {
        return Err(Error::Usage {
            message: "Suchanfrage ohne Wort oder Filter (nur Satzzeichen oder Operatoren)".into(),
            hint: Some("mindestens ein Wort oder einen Filter angeben, z. B. wb search Messung oder wb search -k open".into()),
        });
    }

    // Effektive Filter zusammenführen (CLI + Inline)
    let mut project_conflict = false;
    let eff_project: Option<String> = match (&q.project, &parsed.filters.project) {
        (Some(a), Some(b)) => {
            let ra = resolve_project_filter(conn, a)?;
            let rb = resolve_project_filter(conn, b)?;
            if ra != rb {
                project_conflict = true;
            }
            Some(ra)
        }
        (Some(p), None) | (None, Some(p)) => Some(resolve_project_filter(conn, p)?),
        (None, None) => None,
    };
    let not_projects: Vec<String> = parsed
        .filters
        .not_projects
        .iter()
        .map(|p| resolve_project_filter(conn, p).unwrap_or_else(|_| p.clone()))
        .collect();
    let eff_status = match (q.status, parsed.filters.status) {
        (Some(a), Some(b)) if a != b => {
            return Ok(SearchResult { query: q.text.clone(), terms: Vec::new(), total: 0, offset: q.offset, hits: Vec::new() });
        }
        (Some(s), _) | (None, Some(s)) => Some(s),
        (None, None) => None,
    };
    let eff_kind = match (q.kind, parsed.filters.kind) {
        (Some(a), Some(b)) if a != b => {
            return Ok(SearchResult { query: q.text.clone(), terms: Vec::new(), total: 0, offset: q.offset, hits: Vec::new() });
        }
        (Some(k), _) | (None, Some(k)) => Some(k),
        (None, None) => None,
    };
    let mut eff_tags: Vec<String> = q.tags.iter().map(|t| normalize_tag(t)).filter(|t| !t.is_empty()).collect();
    for t in &parsed.filters.tags {
        if !eff_tags.contains(t) {
            eff_tags.push(t.clone());
        }
    }
    let eff_since: Option<String> = match (&q.since, &parsed.filters.since) {
        (Some(a), Some(b)) => Some(a.max(b).clone()),
        (Some(s), None) | (None, Some(s)) => Some(s.clone()),
        (None, None) => None,
    };
    let eff_until: Option<String> = match (&q.until, &parsed.filters.until) {
        (Some(a), Some(b)) => Some(a.min(b).clone()),
        (Some(u), None) | (None, Some(u)) => Some(u.clone()),
        (None, None) => None,
    };
    let eff_prefix = q.prefix.as_deref().map(|p| p.replace('\\', "/").to_lowercase());
    let eff_paths: Vec<String> = parsed
        .filters
        .paths
        .iter()
        .map(|p| p.replace('\\', "/").trim_start_matches("./").trim_start_matches('/').to_lowercase())
        .collect();
    let not_paths: Vec<String> = parsed
        .filters
        .not_paths
        .iter()
        .map(|p| p.replace('\\', "/").trim_start_matches("./").trim_start_matches('/').to_lowercase())
        .collect();

    if project_conflict {
        return Ok(SearchResult { query: q.text.clone(), terms: Vec::new(), total: 0, offset: q.offset, hits: Vec::new() });
    }

    let total_sections: f64 = (conn.query_row("SELECT count(*) FROM sec_fts", [], |r| r.get::<_, i64>(0))? as f64).max(1.0);

    // Filter-only-Modus (keine positiven Suchbegriffe, aber mindestens ein Filter, z. B. `-k open`, `--tag active`)
    if !parsed.has_positive {
        let mut neg_excluded: HashSet<i64> = HashSet::new();
        for na in &parsed.negated {
            neg_excluded.extend(eval_negated_atom(conn, &an, na)?);
        }
        let mut st = conn.prepare_cached("SELECT s.id FROM sections s JOIN notes n ON n.id = s.note_id WHERE n.is_journal = 0")?;
        let all_ids: Vec<i64> = st
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|id| !neg_excluded.contains(id))
            .collect();
        let metas = load_meta(v, &all_ids)?;
        let filter_ctx = FilterCtx {
            project: eff_project.as_deref(),
            not_projects: &not_projects,
            note_type: q.note_type,
            kind: eff_kind,
            not_kinds: &parsed.filters.not_kinds,
            status: eff_status,
            not_statuses: &parsed.filters.not_statuses,
            include_superseded: q.include_superseded,
            prefix: eff_prefix.as_deref(),
            paths: &eff_paths,
            not_paths: &not_paths,
            tags: &eff_tags,
            not_tags: &parsed.filters.not_tags,
            since: eff_since.as_deref(),
            until: eff_until.as_deref(),
        };
        let hubs = load_hubs(conn)?;
        let named = find_named_projects(conn, &q.text, eff_project.as_deref())?;
        let mut scored: Vec<(f64, i64)> = Vec::new();
        for id in &all_ids {
            let Some(m) = metas.get(id) else { continue };
            if !matches_filters(m, &filter_ctx) {
                continue;
            }
            let sc = apply_note_factors(1.0, m, &named, &hubs, q.note_type, eff_status);
            scored.push(((sc * 1e9).round() / 1e9, *id));
        }
        // In reinen Notizfilter-Suchen (ohne `-k`) H1-Echos überspringen, sobald echte
        // Unterabschnitte existieren, und höchstens 1 repräsentativen Abschnitt je Notiz liefern.
        let notes_with_real_child: HashSet<i64> = scored
            .iter()
            .filter_map(|(_, id)| metas.get(id))
            .filter(|m| m.level >= 2 && !m.heading_only())
            .map(|m| m.note_id)
            .collect();
        scored.retain(|(_, id)| {
            let m = &metas[id];
            !(m.is_h1_echo() && notes_with_real_child.contains(&m.note_id))
        });
        sort_scored(&mut scored, &metas, q.sort, true);
        let mut q_eff = q.clone();
        if eff_kind.is_none() {
            q_eff.per_note = 1;
        }
        return finalize_results(v, &q_eff, &an, scored, &metas, &[], &[]);
    }

    // Volltextsuche: Plan aus AST erstellen
    let expr = parsed.expr.as_ref().expect("has_positive impliziert expr");
    let mut pos_atoms: Vec<Atom> = Vec::new();
    let mut neg_atoms: Vec<Atom> = Vec::new();
    let plan = build_plan(expr, &mut pos_atoms, &mut neg_atoms, false);

    // Stoppwörter erkennen (nur wenn mind. ein Nicht-Stoppwort bleibt)
    let mut stop_flags: Vec<bool> = pos_atoms.iter().map(is_atom_stopword).collect();
    if stop_flags.iter().all(|&s| s) {
        stop_flags.fill(false);
    }

    let syns = SynonymTable::load(v.root());
    let mut vocab: Option<CleanVocab> = None;

    let mut pos_eval: Vec<EvalAtom> = Vec::with_capacity(pos_atoms.len());
    for (atom, &stop) in pos_atoms.iter().zip(&stop_flags) {
        pos_eval.push(eval_positive_atom(conn, &an, &syns, &mut vocab, atom, stop)?);
    }
    // Gezielte Projektion von `note_fts` auf Abschnitte:
    // Hat eine Notiz bereits direkte `sec_fts`-Treffer (über beliebige positive Atome),
    // verstärkt `note_fts` nur diese aktiven Abschnitte — fremde Abschnitte derselben Notiz
    // werden nicht aufgebläht. Andernfalls erhält der repräsentativste Abschnitt den Treffer.
    let mut all_sec_ids: Vec<i64> = pos_eval.iter().flat_map(|e| e.sec_rrf.keys().copied()).collect();
    all_sec_ids.sort_unstable();
    all_sec_ids.dedup();
    let sec_to_note = note_ids_of_sections(conn, &all_sec_ids)?;
    let mut active_secs_by_note: HashMap<i64, Vec<i64>> = HashMap::new();
    for (sid, nid) in &sec_to_note {
        active_secs_by_note.entry(*nid).or_default().push(*sid);
    }
    let mut need_rep_notes: Vec<i64> = pos_eval
        .iter()
        .flat_map(|e| e.note_rrf.keys().copied())
        .filter(|nid| !active_secs_by_note.contains_key(nid))
        .collect();
    need_rep_notes.sort_unstable();
    need_rep_notes.dedup();
    let rep_sec = representative_sections(conn, &need_rep_notes)?;
    for ev in &mut pos_eval {
        if ev.stop {
            continue;
        }
        ev.rrf = ev.sec_rrf.clone();
        for (&nid, &val) in &ev.note_rrf {
            if let Some(sids) = active_secs_by_note.get(&nid) {
                for &sid in sids {
                    *ev.rrf.entry(sid).or_insert(0.0) += val;
                }
            } else if let Some(&sid) = rep_sec.get(&nid) {
                *ev.rrf.entry(sid).or_insert(0.0) += val;
            }
        }
        ev.all_matched = ev.rrf.keys().copied().collect();
        let df = (ev.all_matched.len() as f64).min(total_sections);
        ev.idf = ((total_sections - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.1);
    }
    let mut neg_sets: Vec<HashSet<i64>> = Vec::with_capacity(neg_atoms.len());
    for atom in &neg_atoms {
        neg_sets.push(eval_negated_atom(conn, &an, atom)?);
    }
    let mut all_excluded: HashSet<i64> = HashSet::new();
    for s in &neg_sets {
        all_excluded.extend(s.iter().copied());
    }

    // Nähe-/Phrasen-Bonus für Mehrfachbegriffe (`NEAR("a" "b", 8)` auf `body_exact`/`heading`/`breadcrumb`)
    let active_indices: Vec<usize> = pos_eval.iter().enumerate().filter(|(_, e)| !e.stop).map(|(i, _)| i).collect();
    let mut prox_rrf: HashMap<i64, f64> = HashMap::new();
    if active_indices.len() >= 2 {
        let exact_toks: Vec<&str> = active_indices
            .iter()
            .filter_map(|&i| pos_eval[i].exact_token.as_deref())
            .collect();
        if exact_toks.len() >= 2 {
            let mut prox_raw: HashMap<i64, f64> = HashMap::new();
            for pair in exact_toks.windows(2).take(4) {
                let near_q = format!("{{breadcrumb heading body_exact}} : NEAR({} {}, 8)", fts_quote(pair[0]), fts_quote(pair[1]));
                if let Ok(hits) = query_sec_fts(conn, &near_q) {
                    for (id, sc) in hits {
                        *prox_raw.entry(id).or_insert(0.0) += sc;
                    }
                }
            }
            prox_rrf = competition_rrf(&prox_raw, W_LEG_PROX);
        }
    }

    // Kandidaten sammeln (Vereinigung aller positiven Treffer ohne Negationen)
    let mut cand_set: HashSet<i64> = HashSet::new();
    for &i in &active_indices {
        cand_set.extend(pos_eval[i].all_matched.iter().copied());
    }
    if !parsed.explicit_boolean {
        cand_set.retain(|id| !all_excluded.contains(id));
    }
    let mut cand: Vec<i64> = cand_set.into_iter().collect();
    cand.sort_unstable();
    let metas = load_meta(v, &cand)?;

    // Notiz-weite Treffer je Atom (für Coverage & explizite Boolesche Auswertung)
    let mut pos_note_hits: Vec<HashSet<i64>> = vec![HashSet::new(); pos_eval.len()];
    for &i in &active_indices {
        for &sid in &pos_eval[i].all_matched {
            if let Some(m) = metas.get(&sid) {
                pos_note_hits[i].insert(m.note_id);
            }
        }
    }

    // Normalisierte IDF-Gewichte je aktivem Begriff (bei 1 Begriff immer 1.0 → Invarianz!)
    let idf_sum_all: f64 = active_indices.iter().map(|&i| pos_eval[i].idf).sum::<f64>().max(1e-9);
    let mean_idf = idf_sum_all / active_indices.len().max(1) as f64;
    let term_weights: Vec<f64> = pos_eval
        .iter()
        .map(|e| if e.stop || active_indices.len() <= 1 { 1.0 } else { (e.idf / mean_idf).clamp(0.4, 2.5) })
        .collect();

    let hubs = load_hubs(conn)?;
    let named = find_named_projects(conn, &q.text, eff_project.as_deref())?;
    let filter_ctx = FilterCtx {
        project: eff_project.as_deref(),
        not_projects: &not_projects,
        note_type: q.note_type,
        kind: eff_kind,
        not_kinds: &parsed.filters.not_kinds,
        status: eff_status,
        not_statuses: &parsed.filters.not_statuses,
        include_superseded: q.include_superseded,
        prefix: eff_prefix.as_deref(),
        paths: &eff_paths,
        not_paths: &not_paths,
        tags: &eff_tags,
        not_tags: &parsed.filters.not_tags,
        since: eff_since.as_deref(),
        until: eff_until.as_deref(),
    };

    let mut scored: Vec<(f64, i64)> = Vec::new();
    for id in &cand {
        let Some(m) = metas.get(id) else { continue };
        if !matches_filters(m, &filter_ctx) {
            continue;
        }
        if parsed.explicit_boolean && !eval_bool_plan(&plan, *id, m.note_id, &pos_eval, &pos_note_hits, &neg_sets, false) {
            continue;
        }
        let mut rrf_sum = 0.0;
        let mut sec_idf_hit = 0.0;
        let mut note_idf_hit = 0.0;
        let mut matched_in_sec = 0usize;
        let mut matched_in_note = 0usize;
        for &i in &active_indices {
            let ev = &pos_eval[i];
            if let Some(&s) = ev.rrf.get(id) {
                rrf_sum += s * term_weights[i];
                sec_idf_hit += ev.idf;
                matched_in_sec += 1;
            }
            if pos_note_hits[i].contains(&m.note_id) {
                note_idf_hit += ev.idf;
                matched_in_note += 1;
            }
        }
        if let Some(&p) = prox_rrf.get(id) {
            rrf_sum += p;
        }
        let mut score = if active_indices.len() <= 1 {
            rrf_sum
        } else {
            // IDF-gewichtete weiche Abdeckung + strikte AND-Priorisierung über OR-Fallback
            let sec_cov = sec_idf_hit / idf_sum_all;
            let note_cov = note_idf_hit / idf_sum_all;
            let cov = 0.65 * sec_cov + 0.35 * note_cov;
            let and_boost = if !parsed.explicit_boolean {
                if matched_in_sec == active_indices.len() {
                    1.5
                } else if matched_in_note == active_indices.len() {
                    1.25
                } else {
                    1.0
                }
            } else {
                1.0
            };
            rrf_sum * cov * cov * and_boost
        };
        score = apply_note_factors(score, m, &named, &hubs, q.note_type, eff_status);
        scored.push(((score * 1e9).round() / 1e9, *id));
    }

    // H1-Echo-Abschnitte abwerten, wenn echte Unterabschnitte derselben Notiz ebenfalls treffen
    // (`edge_cases.rs:692` bleibt erhalten, weil dort alle Unterabschnitte `heading_only()` sind!)
    let notes_with_real_child: HashSet<i64> = scored
        .iter()
        .filter_map(|(_, id)| metas.get(id))
        .filter(|m| m.level >= 2 && !m.heading_only())
        .map(|m| m.note_id)
        .collect();
    for (sc, id) in &mut scored {
        if let Some(m) = metas.get(id)
            && m.is_h1_echo()
            && notes_with_real_child.contains(&m.note_id)
        {
            *sc = ((*sc * H1_ECHO_WEIGHT) * 1e9).round() / 1e9;
        }
    }

    sort_scored(&mut scored, &metas, q.sort, false);

    let snippet_terms: Vec<SnippetTerm> = active_indices
        .iter()
        .map(|&i| SnippetTerm {
            forms: pos_eval[i].highlight_forms.clone(),
            substring: pos_eval[i].substring_needle.clone(),
            idf: pos_eval[i].idf,
        })
        .collect();
    let terms_out: Vec<QueryTerm> = pos_eval
        .iter()
        .map(|t| QueryTerm {
            raw: t.raw.clone(),
            forms: t.forms.clone(),
            corrected: t.corrected.clone(),
            substring: t.substring,
            stopword: t.stop,
            sections: t.all_matched.len() as u32,
        })
        .collect();

    finalize_results(v, q, &an, scored, &metas, &snippet_terms, &terms_out)
}

struct FilterCtx<'a> {
    project: Option<&'a str>,
    not_projects: &'a [String],
    note_type: Option<NoteType>,
    kind: Option<SectionKind>,
    not_kinds: &'a [SectionKind],
    status: Option<NoteStatus>,
    not_statuses: &'a [NoteStatus],
    include_superseded: bool,
    prefix: Option<&'a str>,
    paths: &'a [String],
    not_paths: &'a [String],
    tags: &'a [String],
    not_tags: &'a [String],
    since: Option<&'a str>,
    until: Option<&'a str>,
}

fn matches_filters(m: &SecMeta, f: &FilterCtx<'_>) -> bool {
    if m.ntype == NoteType::Journal {
        return false;
    }
    if f.note_type.is_some_and(|t| t != m.ntype) {
        return false;
    }
    if f.kind.is_some_and(|k| k != m.kind) {
        return false;
    }
    if f.not_kinds.contains(&m.kind) {
        return false;
    }
    let is_superseded = m.status == Some(NoteStatus::Superseded) || m.project_status == Some(NoteStatus::Superseded);
    if let Some(want_status) = f.status {
        let ok = if want_status == NoteStatus::Superseded { is_superseded } else { m.status == Some(want_status) };
        if !ok {
            return false;
        }
    }
    if f.not_statuses.iter().any(|&ns| {
        if ns == NoteStatus::Superseded { is_superseded } else { m.status == Some(ns) }
    }) {
        return false;
    }
    if !f.include_superseded && f.status != Some(NoteStatus::Superseded) && is_superseded {
        return false;
    }
    if let Some(p) = f.project
        && !m.project.as_deref().is_some_and(|mp| fold(mp) == fold(p))
    {
        return false;
    }
    if !f.not_projects.is_empty()
        && let Some(mp) = m.project.as_deref()
        && f.not_projects.iter().any(|np| fold(np) == fold(mp))
    {
        return false;
    }
    let path_lower = m.path.as_str().to_lowercase();
    if let Some(p) = f.prefix
        && !path_lower.starts_with(p)
    {
        return false;
    }
    for p in f.paths {
        if !path_lower.contains(p) {
            return false;
        }
    }
    for p in f.not_paths {
        if path_lower.contains(p) {
            return false;
        }
    }
    for tag in f.tags {
        if !m.tags.iter().any(|t| t == tag) {
            return false;
        }
    }
    for tag in f.not_tags {
        if m.tags.iter().any(|t| t == tag) {
            return false;
        }
    }
    if let Some(since) = f.since
        && m.date.as_deref().is_none_or(|d| d < since)
    {
        return false;
    }
    if let Some(until) = f.until
        && m.date.as_deref().is_none_or(|d| d > until)
    {
        return false;
    }
    true
}

fn apply_note_factors(
    mut score: f64,
    m: &SecMeta,
    named: &HashSet<String>,
    hubs: &HashMap<i64, u32>,
    filter_type: Option<NoteType>,
    filter_status: Option<NoteStatus>,
) -> f64 {
    let is_superseded = m.status == Some(NoteStatus::Superseded) || m.project_status == Some(NoteStatus::Superseded);
    if m.path.is_overview() && m.project.as_ref().is_some_and(|p| named.contains(p)) {
        score *= overview_boost();
    }
    if m.ntype == NoteType::Source && filter_type != Some(NoteType::Source) {
        score *= source_weight();
    }
    if is_superseded && filter_status != Some(NoteStatus::Superseded) {
        score *= superseded_weight();
    }
    if m.flagged_stale.is_some() {
        score *= FLAGGED_STALE_WEIGHT;
    }
    let eff_inactive = matches!(m.status, Some(NoteStatus::Paused | NoteStatus::Done))
        || matches!(m.project_status, Some(NoteStatus::Paused | NoteStatus::Done));
    if eff_inactive && !is_superseded && !matches!(filter_status, Some(NoteStatus::Paused | NoteStatus::Done)) {
        score *= INACTIVE_STATUS_WEIGHT;
    }
    // Hub-Zentralität strikt nur für echte Hubs (`links_in >= 3`)
    if let Some(&links_in) = hubs.get(&m.note_id)
        && links_in >= 3
    {
        let hub_factor = (1.0 + 0.08 * ((links_in - 2) as f64).ln_1p()).min(1.25);
        score *= hub_factor;
    }
    score
}

fn load_hubs(conn: &rusqlite::Connection) -> Result<HashMap<i64, u32>> {
    let mut st = conn.prepare_cached(
        "SELECT dst, count(DISTINCT src) FROM links
         WHERE dst IS NOT NULL AND src <> dst
         GROUP BY dst HAVING count(DISTINCT src) >= 3",
    )?;
    let mut out = HashMap::new();
    for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?)))? {
        let (nid, cnt) = r?;
        out.insert(nid, cnt);
    }
    Ok(out)
}

fn find_named_projects(conn: &rusqlite::Connection, query_text: &str, resolved_project: Option<&str>) -> Result<HashSet<String>> {
    let mut named = HashSet::new();
    if let Some(p) = resolved_project {
        named.insert(p.to_string());
    }
    let qwords: Vec<String> = crate::text::words(query_text).map(|(_, w)| fold(w)).collect();
    if qwords.is_empty() {
        return Ok(named);
    }
    let mut st = conn.prepare_cached("SELECT DISTINCT project FROM notes WHERE project IS NOT NULL")?;
    for r in st.query_map([], |r| r.get::<_, String>(0))? {
        let p = r?;
        let pw: Vec<String> = crate::text::words(&p).map(|(_, w)| fold(w)).collect();
        if !pw.is_empty() && qwords.windows(pw.len()).any(|w| w == pw.as_slice()) {
            named.insert(p);
        }
    }
    // Aliase der Projektübersichten ebenfalls für Overview-Boost berücksichtigen
    let mut ast = conn.prepare_cached("SELECT project, aliases FROM notes WHERE ntype = 'overview' AND project IS NOT NULL AND aliases <> ''")?;
    for r in ast.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (p, aliases) = r?;
        for alias in split_list(&aliases) {
            let aw: Vec<String> = crate::text::words(&alias).map(|(_, w)| fold(w)).collect();
            if !aw.is_empty() && qwords.windows(aw.len()).any(|w| w == aw.as_slice()) {
                named.insert(p.clone());
                break;
            }
        }
    }
    Ok(named)
}

fn sort_scored(scored: &mut [(f64, i64)], metas: &HashMap<i64, SecMeta>, sort: SearchSort, filter_only: bool) {
    match sort {
        SearchSort::Score => {
            if filter_only {
                scored.sort_by(|a, b| {
                    b.0.total_cmp(&a.0)
                        .then_with(|| metas[&b.1].date.cmp(&metas[&a.1].date))
                        .then_with(|| metas[&a.1].path.cmp(&metas[&b.1].path))
                        .then_with(|| metas[&a.1].line_start.cmp(&metas[&b.1].line_start))
                });
            } else {
                scored.sort_by(|a, b| {
                    b.0.total_cmp(&a.0)
                        .then_with(|| metas[&a.1].path.cmp(&metas[&b.1].path))
                        .then_with(|| metas[&a.1].line_start.cmp(&metas[&b.1].line_start))
                });
            }
        }
        SearchSort::Updated => {
            scored.sort_by(|a, b| {
                metas[&b.1]
                    .mtime_ns
                    .cmp(&metas[&a.1].mtime_ns)
                    .then_with(|| b.0.total_cmp(&a.0))
                    .then_with(|| metas[&a.1].path.cmp(&metas[&b.1].path))
                    .then_with(|| metas[&a.1].line_start.cmp(&metas[&b.1].line_start))
            });
        }
        SearchSort::Checked => {
            scored.sort_by(|a, b| {
                let ca = metas[&a.1].checked_on.as_deref().unwrap_or("");
                let cb = metas[&b.1].checked_on.as_deref().unwrap_or("");
                cb.cmp(ca)
                    .then_with(|| metas[&b.1].date.cmp(&metas[&a.1].date))
                    .then_with(|| b.0.total_cmp(&a.0))
                    .then_with(|| metas[&a.1].path.cmp(&metas[&b.1].path))
                    .then_with(|| metas[&a.1].line_start.cmp(&metas[&b.1].line_start))
            });
        }
    }
}

fn finalize_results(
    v: &Vault,
    q: &SearchQuery,
    an: &Analyzer,
    mut scored: Vec<(f64, i64)>,
    metas: &HashMap<i64, SecMeta>,
    snippet_terms: &[SnippetTerm],
    terms_out: &[QueryTerm],
) -> Result<SearchResult> {
    let apply_mmr = q.sort == SearchSort::Score && !snippet_terms.is_empty();
    // §23.3: Überschrift-ohne-Text entfällt, solange dieselbe Notiz einen Treffer mit Text hat.
    let with_text: HashSet<i64> = scored.iter().map(|(_, id)| &metas[id]).filter(|m| !m.heading_only()).map(|m| m.note_id).collect();
    let mut bare: HashSet<i64> = HashSet::new();
    scored.retain(|(_, id)| {
        let m = &metas[id];
        !m.heading_only() || (!with_text.contains(&m.note_id) && bare.insert(m.note_id))
    });

    // Höchstens per_note Abschnitte je Notiz
    let per_note = q.per_note.max(1);
    let mut kept: Vec<(f64, i64, u32)> = Vec::new();
    let mut count: HashMap<i64, (usize, usize)> = HashMap::new();
    for (s, id) in scored {
        let nid = metas[&id].note_id;
        match count.get_mut(&nid) {
            Some((c, first)) if *c >= per_note => {
                kept[*first].2 += 1;
            }
            Some((c, _)) => {
                *c += 1;
                kept.push((s, id, 0));
            }
            None => {
                count.insert(nid, (1, kept.len()));
                kept.push((s, id, 0));
            }
        }
    }

    // Deterministisches MMR (lambda = 0.82) über festes Top-Fenster (unabhängig von offset/limit
    // für stabile Paginierung!). Bewahrt `.score` unverändert.
    let mut body_cache: HashMap<i64, String> = HashMap::new();
    if apply_mmr && kept.len() > 2 {
        let win = kept.len().min(MMR_WINDOW);
        let win_ids: Vec<i64> = kept[..win].iter().map(|x| x.1).collect();
        load_bodies(&v.db.conn, &win_ids, &mut body_cache)?;
        mmr_rerank(&mut kept[..win], metas, &body_cache);
    }

    let total = kept.len() as u32;
    let page_ids: Vec<i64> = kept
        .iter()
        .skip(q.offset)
        .take(q.limit)
        .map(|x| x.1)
        .filter(|id| !body_cache.contains_key(id))
        .collect();
    if !page_ids.is_empty() {
        load_bodies(&v.db.conn, &page_ids, &mut body_cache)?;
    }

    let mut hits = Vec::new();
    for (i, (score, id, more)) in kept.iter().enumerate().skip(q.offset).take(q.limit) {
        let m = &metas[id];
        let body = body_cache.get(id).map(String::as_str).unwrap_or("");
        let (snippet, highlights) = make_snippet(an, body, &m.title, snippet_terms);
        hits.push(SearchHit {
            rank: i as u32 + 1,
            address: format!("{}#{}", m.path.without_ext(), m.anchor),
            path: m.path.clone(),
            section_index: m.idx,
            section_title: m.title.clone(),
            kind: m.kind,
            line_start: m.line_start,
            line_end: m.line_end,
            note_type: m.ntype,
            project: m.project.clone(),
            status: m.status,
            date: m.date.clone(),
            tokens: m.tokens,
            score: *score,
            snippet,
            highlights,
            more_in_note: *more,
            breadcrumb: m.breadcrumb.clone(),
            flagged_stale: m.flagged_stale.clone(),
            flagged_reason: m.flagged_reason.clone(),
            superseded_by: m.superseded_by.clone(),
            project_status: m.project_status,
        });
    }
    Ok(SearchResult { query: q.text.clone(), terms: terms_out.to_vec(), total, offset: q.offset, hits })
}

fn mmr_rerank(slice: &mut [(f64, i64, u32)], metas: &HashMap<i64, SecMeta>, bodies: &HashMap<i64, String>) {
    let n = slice.len();
    if n <= 2 {
        return;
    }
    let max_score = slice[0].0.max(1e-9);
    let token_sets: Vec<HashSet<String>> = slice
        .iter()
        .map(|(_, id, _)| {
            let m = &metas[id];
            let body = bodies.get(id).map(String::as_str).unwrap_or("");
            let mut set = HashSet::new();
            for t in scan_tokens(&m.title).into_iter().chain(scan_tokens(body).into_iter().take(120)) {
                if !is_stopword(&t.exact) {
                    set.insert(t.exact);
                }
            }
            set
        })
        .collect();
    let jaccard = |a: &HashSet<String>, b: &HashSet<String>| -> f64 {
        if a.is_empty() && b.is_empty() {
            return 0.0;
        }
        let inter = a.intersection(b).count();
        let uni = a.len() + b.len() - inter;
        if uni == 0 { 0.0 } else { inter as f64 / uni as f64 }
    };

    let mut chosen: Vec<usize> = Vec::with_capacity(n);
    let mut used = vec![false; n];
    chosen.push(0);
    used[0] = true;
    for _ in 1..n {
        let mut best_idx = 0usize;
        let mut best_val = f64::NEG_INFINITY;
        let mut found = false;
        for cand in 0..n {
            if used[cand] {
                continue;
            }
            let rel = slice[cand].0 / max_score;
            let max_sim = chosen.iter().map(|&sel| jaccard(&token_sets[cand], &token_sets[sel])).fold(0.0f64, f64::max);
            let val = ((MMR_LAMBDA * rel - (1.0 - MMR_LAMBDA) * max_sim) * 1e9).round() / 1e9;
            let better = if !found {
                true
            } else if (val - best_val).abs() > 1e-9 {
                val > best_val
            } else {
                // Deterministischer Gleichstand: Score DESC, Pfad ASC, Zeile ASC
                let (sa, ia, _) = slice[cand];
                let (sb, ib, _) = slice[best_idx];
                sa.total_cmp(&sb)
                    .reverse()
                    .then_with(|| metas[&ia].path.cmp(&metas[&ib].path))
                    .then_with(|| metas[&ia].line_start.cmp(&metas[&ib].line_start))
                    .is_lt()
            };
            if better {
                best_idx = cand;
                best_val = val;
                found = true;
            }
        }
        used[best_idx] = true;
        chosen.push(best_idx);
    }
    let orig = slice.to_vec();
    for (dst, src_idx) in slice.iter_mut().zip(chosen) {
        *dst = orig[src_idx];
    }
}

fn load_bodies(conn: &rusqlite::Connection, ids: &[i64], out: &mut HashMap<i64, String>) -> Result<()> {
    for chunk in ids.chunks(400) {
        let qs = vec!["?"; chunk.len()].join(",");
        let sql = format!("SELECT id, body FROM sections WHERE id IN ({qs})");
        let mut st = conn.prepare(&sql)?;
        let rows = st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for r in rows {
            let (id, body) = r?;
            out.insert(id, body);
        }
    }
    Ok(())
}

fn load_meta(v: &Vault, ids: &[i64]) -> Result<HashMap<i64, SecMeta>> {
    let mut out = HashMap::with_capacity(ids.len());
    let mut note_ids: HashSet<i64> = HashSet::new();
    for chunk in ids.chunks(400) {
        let qs = vec!["?"; chunk.len()].join(",");
        let sql = format!(
            "SELECT s.id, s.note_id, s.idx, s.title, s.kind, s.line_start, s.line_end, s.own_end, s.tokens, s.anchor,
                    n.path, n.ntype, n.project, n.checked_on, n.mtime_ns, n.status, s.level,
                    s.breadcrumb, n.flagged_stale, n.flagged_reason, n.superseded_by, n.project_status
             FROM sections s JOIN notes n ON n.id = s.note_id WHERE s.id IN ({qs})"
        );
        let mut st = v.db.conn.prepare(&sql)?;
        let rows = st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            let kind: String = r.get(4)?;
            let ntype: String = r.get(11)?;
            let checked: Option<String> = r.get(13)?;
            let mtime: i64 = r.get(14)?;
            let status: Option<String> = r.get(15)?;
            let proj_status: Option<String> = r.get(21)?;
            let nid: i64 = r.get(1)?;
            Ok((
                r.get::<_, i64>(0)?,
                SecMeta {
                    note_id: nid,
                    idx: r.get(2)?,
                    title: r.get(3)?,
                    kind: SectionKind::parse(&kind).unwrap_or(SectionKind::Other),
                    line_start: r.get(5)?,
                    line_end: r.get(6)?,
                    own_end: r.get(7)?,
                    tokens: r.get(8)?,
                    anchor: r.get(9)?,
                    path: NotePath::new(r.get::<_, String>(10)?),
                    ntype: NoteType::parse(&ntype).unwrap_or(NoteType::Other),
                    project: r.get(12)?,
                    date: checked.clone().or_else(|| Some(crate::query::date_of_mtime(mtime / 1_000_000_000))),
                    checked_on: checked,
                    mtime_ns: mtime,
                    status: status.as_deref().and_then(NoteStatus::parse),
                    level: r.get(16)?,
                    breadcrumb: r.get(17)?,
                    flagged_stale: r.get(18)?,
                    flagged_reason: r.get(19)?,
                    superseded_by: r.get(20)?,
                    project_status: proj_status.as_deref().and_then(NoteStatus::parse),
                    tags: Vec::new(),
                },
            ))
        })?;
        for r in rows {
            let (id, m) = r?;
            note_ids.insert(m.note_id);
            out.insert(id, m);
        }
    }
    if !note_ids.is_empty() {
        let mut nids: Vec<i64> = note_ids.into_iter().collect();
        nids.sort_unstable();
        let mut by_note: HashMap<i64, Vec<String>> = HashMap::new();
        for chunk in nids.chunks(400) {
            let qs = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT note_id, tag FROM note_tags WHERE note_id IN ({qs}) ORDER BY note_id, rowid");
            let mut st = v.db.conn.prepare(&sql)?;
            for r in st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
                let (nid, tag) = r?;
                by_note.entry(nid).or_default().push(tag);
            }
        }
        for m in out.values_mut() {
            if let Some(tags) = by_note.get(&m.note_id) {
                m.tags = tags.clone();
            }
        }
    }
    Ok(out)
}

// ---------------- Ausschnitt (Snippet) ----------------

const SNIPPET_MAX: usize = 240;

struct SnippetTerm {
    forms: HashSet<String>,
    substring: Option<String>,
    idf: f64,
}

fn token_matches_term(an: &Analyzer, raw: &str, exact: &str, is_code_tok: bool, t: &SnippetTerm) -> bool {
    if t.forms.contains(exact) {
        return true;
    }
    if !is_code_tok {
        let f = fold(raw);
        if t.forms.contains(&f) || an.stem_forms(raw).iter().any(|sf| t.forms.contains(sf)) {
            return true;
        }
        if let Some(sub) = &t.substring
            && (exact.contains(sub.as_str()) || f.contains(sub.as_str()))
        {
            return true;
        }
    } else if let Some(sub) = &t.substring
        && (exact.contains(sub.as_str()) || fold_clean(raw).contains(sub.as_str()))
    {
        return true;
    }
    false
}

fn text_matches_any(an: &Analyzer, s: &str, terms: &[SnippetTerm]) -> bool {
    if terms.is_empty() {
        return false;
    }
    for tok in scan_tokens(s) {
        if terms.iter().any(|t| token_matches_term(an, tok.raw, &tok.exact, tok.is_code_tok, t)) {
            return true;
        }
    }
    false
}

/// Entfernt Fenced-, listen-eingerückte Fenced- und 4-Leerzeichen-Codeblöcke vollständig.
fn strip_code_blocks(body: &str) -> String {
    let ranges = markdown::code_block_ranges(body);
    if ranges.is_empty() {
        return body.to_string();
    }
    let mut out = String::with_capacity(body.len());
    let mut pos = 0usize;
    for (a, b) in ranges {
        if a > pos && a <= body.len() {
            out.push_str(&body[pos..a]);
        }
        pos = b.min(body.len());
    }
    if pos < body.len() {
        out.push_str(&body[pos..]);
    }
    out
}

/// Rendert eine Textzeile für Ausschnitte: entfernt `**` und löst Wikilinks/Markdown-Links auf;
/// traf das Linkziel (nicht aber der Alias), fällt der Ausschnitt auf den Zieltext zurück.
fn plain_inline_for_snippet(an: &Analyzer, line: &str, terms: &[SnippetTerm]) -> String {
    let links = crate::links::parse_wikilinks(line);
    let mut out = String::with_capacity(line.len());
    let mut pos = 0usize;
    for l in &links {
        if l.start < pos || l.end > line.len() {
            continue;
        }
        out.push_str(&line[pos..l.start]);
        let stem = l.target.rsplit('/').next().unwrap_or(&l.target);
        let default_target = match &l.heading {
            Some(h) if !stem.is_empty() => format!("{stem}#{h}"),
            Some(h) => h.clone(),
            None => stem.to_string(),
        };
        let shown = match &l.alias {
            Some(alias) => {
                if !terms.is_empty()
                    && !text_matches_any(an, alias, terms)
                    && (text_matches_any(an, &default_target, terms) || text_matches_any(an, &l.target, terms))
                {
                    let fallback = if text_matches_any(an, &default_target, terms) {
                        default_target
                    } else {
                        l.target.clone()
                    };
                    format!("{alias} ({fallback})")
                } else {
                    alias.clone()
                }
            }
            None => default_target,
        };
        out.push_str(&shown);
        pos = l.end;
    }
    out.push_str(&line[pos..]);

    // Lokale Markdown-Links `[Label](ziel.md#H)` ebenso auflösen (mit Ziel-Fallback)
    let md_links = crate::links::parse_markdown_links(&out, None);
    let rendered = if md_links.is_empty() {
        out
    } else {
        let mut buf = String::with_capacity(out.len());
        let mut mpos = 0usize;
        for l in &md_links {
            if l.start < mpos || l.end > out.len() {
                continue;
            }
            buf.push_str(&out[mpos..l.start]);
            let stem = l.target.rsplit('/').next().unwrap_or(&l.target);
            let default_target = match &l.heading {
                Some(h) if !stem.is_empty() => format!("{stem}#{h}"),
                Some(h) => h.clone(),
                None => stem.to_string(),
            };
            let shown = match &l.alias {
                Some(alias) => {
                    if !terms.is_empty()
                        && !text_matches_any(an, alias, terms)
                        && (text_matches_any(an, &default_target, terms) || text_matches_any(an, &l.target, terms))
                    {
                        let fallback = if text_matches_any(an, &default_target, terms) {
                            default_target
                        } else {
                            l.target.clone()
                        };
                        format!("{alias} ({fallback})")
                    } else {
                        alias.clone()
                    }
                }
                None => default_target,
            };
            buf.push_str(&shown);
            mpos = l.end;
        }
        buf.push_str(&out[mpos..]);
        buf
    };

    let stripped = rendered.replace("**", "");
    crate::text::squash_ws(&stripped)
}

/// Satzgenauer Ausschnitt mit IDF-gewichteter Satzwahl, Min-Cover-Fenster,
/// Codeblock-Ausschluss und Wikilink-Ziel-Fallback.
fn make_snippet(an: &Analyzer, body: &str, title: &str, terms: &[SnippetTerm]) -> (String, Vec<(usize, usize)>) {
    let without_code = strip_code_blocks(body);
    let plain: String = without_code
        .lines()
        .map(|l| {
            let t = l.trim();
            if markdown::heading(l).is_some() || crate::links::fence_marker(l).is_some() {
                String::new()
            } else {
                plain_inline_for_snippet(an, t, terms)
            }
        })
        .filter(|l| !l.is_empty() && !l.chars().all(|c| c == '|' || c == '-' || c == ':' || c == ' '))
        .collect::<Vec<_>>()
        .join("\n");
    let text = if plain.trim().is_empty() { title.to_string() } else { plain };
    if text.is_empty() {
        return (String::new(), Vec::new());
    }

    let sents = sentences(&text);
    let mut best: Option<(f64, usize, usize)> = None; // (IDF-Summe, Trefferzahl, Satzindex)
    let mut sent_hits: Vec<Vec<(usize, usize, usize)>> = Vec::with_capacity(sents.len()); // (start, end, term_idx)
    for (si, &(a, b)) in sents.iter().enumerate() {
        let s = &text[a..b];
        let mut terms_hit: HashMap<usize, f64> = HashMap::new();
        let mut ranges = Vec::new();
        for tok in scan_tokens(s) {
            for (ti, term) in terms.iter().enumerate() {
                if token_matches_term(an, tok.raw, &tok.exact, tok.is_code_tok, term) {
                    terms_hit.entry(ti).or_insert(term.idf);
                    ranges.push((a + tok.start, a + tok.end, ti));
                    break;
                }
            }
        }
        let idf_sum: f64 = terms_hit.values().sum();
        let cnt = ranges.len();
        if !terms_hit.is_empty() {
            let better = match best {
                None => true,
                Some((bi, bc, _)) => (idf_sum - bi) > 1e-6 || ((idf_sum - bi).abs() <= 1e-6 && cnt > bc),
            };
            if better {
                best = Some((idf_sum, cnt, si));
            }
        }
        sent_hits.push(ranges);
    }

    let si = best.map(|b| b.2).unwrap_or(0);
    let Some(&(mut start, mut end)) = sents.get(si) else {
        return (String::new(), Vec::new());
    };
    let mut j = si + 1;
    while text[start..end].chars().count() < 120 && j < sents.len() && text[start..sents[j].1].chars().count() <= SNIPPET_MAX {
        end = sents[j].1;
        j += 1;
    }
    let mut ranges: Vec<(usize, usize, usize)> = sent_hits[si..j].iter().flatten().copied().collect();
    let mut lead = false;
    let mut tail = false;

    if text[start..end].chars().count() > SNIPPET_MAX {
        // Min-Cover-Fenster über möglichst viele unterschiedliche Suchbegriffe
        let max_inner = SNIPPET_MAX - 2; // Platz für führendes/abschließendes `…`
        let (cover_a, cover_b) = min_cover_span(&text, &ranges, max_inner).unwrap_or_else(|| {
            let a = ranges.first().map(|r| r.0).unwrap_or(start);
            (a, ranges.first().map(|r| r.1).unwrap_or(a))
        });
        let span_chars = text[cover_a..cover_b].chars().count();
        let pad_left = max_inner.saturating_sub(span_chars) / 2;
        let back = text[start..cover_a]
            .char_indices()
            .rev()
            .nth(pad_left.min(80))
            .map(|(i, _)| start + i)
            .unwrap_or(start);
        let back = if back > start {
            lead = true;
            text[back..cover_a].find(' ').map(|i| back + i + 1).filter(|&x| x <= cover_a).unwrap_or(back)
        } else {
            back
        };
        start = back;
        let budget_chars = if lead { SNIPPET_MAX - 2 } else { SNIPPET_MAX - 1 };
        let lim = text[start..end].char_indices().nth(budget_chars).map(|(i, _)| start + i).unwrap_or(end);
        if lim < end {
            tail = true;
            end = text[start..lim]
                .rfind(' ')
                .map(|i| start + i)
                .filter(|&x| x > start && text[start..x].chars().count() >= budget_chars / 2)
                .unwrap_or(lim);
        }
    }

    ranges.retain(|r| r.0 >= start && r.1 <= end);
    let snippet_body = text[start..end].replace('\n', " ");
    let mut out = String::new();
    let shift = if lead {
        out.push('…');
        '…'.len_utf8()
    } else {
        0
    };
    out.push_str(&snippet_body);
    if tail {
        out.push('…');
    }
    let hl = ranges.into_iter().map(|(a, b, _)| (a - start + shift, b - start + shift)).collect();
    (out, hl)
}

/// Findet das kürzeste Byte-Fenster `[a, b]` innerhalb von `max_chars` Zeichen, das die
/// meisten unterschiedlichen Trefferbegriffe abdeckt.
fn min_cover_span(text: &str, ranges: &[(usize, usize, usize)], max_chars: usize) -> Option<(usize, usize)> {
    if ranges.is_empty() {
        return None;
    }
    let mut best: Option<(usize, usize, usize, usize)> = None; // (distinct, char_len, a, b)
    for l in 0..ranges.len() {
        let mut seen = HashSet::new();
        for r in l..ranges.len() {
            let a = ranges[l].0;
            let b = ranges[r].1;
            let clen = text[a..b].chars().count();
            if clen > max_chars && r > l {
                break;
            }
            seen.insert(ranges[r].2);
            let distinct = seen.len();
            let better = match best {
                None => true,
                Some((bd, bl, _, _)) => distinct > bd || (distinct == bd && clen < bl),
            };
            if better {
                best = Some((distinct, clen, a, b));
            }
        }
    }
    best.map(|(_, _, a, b)| (a, b))
}
