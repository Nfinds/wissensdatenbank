//! Eine Notiz aus Bytes zerlegen (reine Funktion, ohne Index): Frontmatter, Titel,
//! Abschnitte, Links, Kennzahlen. Grundlage für Index, TUI-Fixtures und Migration.

use serde::{Deserialize, Serialize};

use crate::frontmatter::{self, FrontmatterState};
use crate::markdown;
use crate::model::{NotePath, NoteType, Section, WikiLink};
use crate::text::estimate_tokens;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ParsedNote {
    pub path: NotePath,
    pub frontmatter: FrontmatterState,
    /// Erste Inhaltszeile (1-basiert) nach dem Frontmatter.
    pub body_line: u32,
    /// Byte-Anfang des Inhalts im dekodierten Text.
    pub body_offset: usize,
    pub title: String,
    pub note_type: NoteType,
    pub type_raw: Option<String>,
    pub status: Option<String>,
    pub state: Option<String>,
    pub checked_on: Option<String>,
    pub summary: Option<String>,
    pub aliases: Vec<String>,
    /// Frontmatter `paths` (Übersichten).
    pub paths: Vec<String>,
    /// Datum/Markierung aus `flagged_stale` (oder Fallback aus `state: flagged-stale (…)`).
    pub flagged_stale: Option<String>,
    /// Grund aus `flagged_reason` (oder Fallback aus `state: flagged-stale (…): …`).
    pub flagged_reason: Option<String>,
    /// Nachfolgenotiz (`superseded_by` / `replaced_by`).
    pub superseded_by: Option<String>,
    /// Flüchtigkeit (`volatility`).
    pub volatility: Option<String>,
    /// Ablaufdatum (`expires_on`).
    pub expires_on: Option<String>,
    /// Angeheftet (`pinned: true`).
    pub pinned: bool,
    /// Normalisierte Schlagwörter (`tags` / `tag`).
    pub tags: Vec<String>,
    /// Quellen-URL (`source_url` / `url`).
    pub source_url: Option<String>,
    /// Veröffentlichungsdatum (`published_on` / `published`).
    pub published_on: Option<String>,
    pub sections: Vec<Section>,
    pub links: Vec<WikiLink>,
    pub lines: u32,
    pub bytes: u64,
    pub tokens: u32,
    pub bom: bool,
    pub crlf: bool,
    pub invalid_utf8: bool,
}

/// Bytes → Text: BOM entfernen, ungültiges UTF-8 ersetzen. Liefert (Text, BOM, ungültig).
pub fn decode(bytes: &[u8]) -> (String, bool, bool) {
    let (b, bom) = match bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(rest) => (rest, true),
        None => (bytes, false),
    };
    match std::str::from_utf8(b) {
        Ok(s) => (s.to_string(), bom, false),
        Err(_) => (String::from_utf8_lossy(b).into_owned(), bom, true),
    }
}

/// Zerlegt eine Notiz. `bytes` ist der rohe Dateiinhalt.
pub fn parse_note(path: &NotePath, bytes: &[u8]) -> ParsedNote {
    let (text, bom, invalid) = decode(bytes);
    let mut p = parse_text(path, &text);
    p.bom = bom;
    p.invalid_utf8 = invalid;
    p.bytes = bytes.len() as u64;
    p
}

/// Fallback für ältere Notizen mit `state: flagged-stale (2026-12-02): Grund`.
pub(crate) fn parse_legacy_flagged_state(state: &str) -> Option<(Option<String>, Option<String>)> {
    let prefix = "flagged-stale";
    if state.len() < prefix.len() || !state.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes()) {
        return None;
    }
    let after_prefix = &state[prefix.len()..];
    if let Some(first) = after_prefix.chars().next()
        && !first.is_whitespace()
        && first != '('
        && first != ':'
    {
        return None;
    }
    let rest = after_prefix.trim();
    if let Some(after_open) = rest.strip_prefix('(')
        && let Some(close) = after_open.find(')')
    {
        let date_part = after_open[..close].trim();
        let stale = if date_part.is_empty() { Some("flagged".to_string()) } else { Some(date_part.to_string()) };
        let reason = after_open[close + 1..]
            .trim()
            .strip_prefix(':')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return Some((stale, reason));
    }
    if let Some(after_colon) = rest.strip_prefix(':') {
        let reason = Some(after_colon.trim()).filter(|s| !s.is_empty()).map(str::to_string);
        return Some((Some("flagged".to_string()), reason));
    }
    let reason = (!rest.is_empty()).then(|| rest.to_string());
    Some((Some("flagged".to_string()), reason))
}

/// Prüft, ob ein `state:`-Wert eine ältere `flagged-stale…`-Altmarkierung ist.
pub(crate) fn is_legacy_flagged_state(state: &str) -> bool {
    parse_legacy_flagged_state(state).is_some()
}

fn normalize_tags(raw: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for t in raw {
        let cleaned = crate::text::nfc(t.trim().trim_start_matches('#').trim()).to_lowercase();
        if !cleaned.is_empty() && !out.contains(&cleaned) {
            out.push(cleaned);
        }
    }
    out
}

/// Wie [`parse_note`], aber für bereits dekodierten Text (ohne BOM).
pub fn parse_text(path: &NotePath, text: &str) -> ParsedNote {
    let sp = frontmatter::split(text);
    let all = markdown::lines(text);
    let body = &text[sp.body_offset..];
    let parsed_body = markdown::parse_body(&all, body, sp.body_line);
    let fm = sp.state.frontmatter();
    let get = |k: &str| fm.and_then(|f| f.get_str(k)).map(str::to_string);
    let type_raw = get("type");
    let note_type = NoteType::classify(type_raw.as_deref(), path);
    let sections = if note_type == NoteType::Journal {
        markdown::synthesize_journal_sections(&all, sp.body_line, parsed_body.sections)
    } else {
        parsed_body.sections
    };
    let mut links = crate::links::parse_wikilinks_with_ranges(body, sp.body_offset, sp.body_line, &parsed_body.code_ranges);
    links.extend(crate::links::markdown_links_from_raw(&parsed_body.md_links, sp.body_offset, Some(path)));
    links.sort_by_key(|l| (l.start, l.line));
    let title = sections
        .iter()
        .find(|s| s.level == 1)
        .map(|s| crate::markdown::plain_inline(&s.title))
        .filter(|t| !t.is_empty())
        .or_else(|| get("title"))
        .unwrap_or_else(|| path.stem().to_string());
    let summary = get("summary").or_else(|| markdown::first_sentence(&all, sp.body_line, 160));
    let mut aliases = fm.map(|f| f.get_list("aliases")).unwrap_or_default();
    aliases.extend(fm.map(|f| f.get_list("alias")).unwrap_or_default());
    let paths = fm.map(|f| f.get_list("paths")).unwrap_or_default();
    let state = get("state");
    let mut flagged_stale = get("flagged_stale");
    let mut flagged_reason = get("flagged_reason");
    if (flagged_stale.is_none() || flagged_reason.is_none())
        && let Some(st) = state.as_deref()
        && let Some((legacy_stale, legacy_reason)) = parse_legacy_flagged_state(st)
    {
        if flagged_stale.is_none() {
            flagged_stale = legacy_stale;
        }
        if flagged_reason.is_none() {
            flagged_reason = legacy_reason;
        }
    }
    let superseded_by = get("superseded_by").or_else(|| get("replaced_by"));
    let volatility = get("volatility");
    let expires_on = get("expires_on");
    let pinned = get("pinned").is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "1"));
    let mut raw_tags = fm.map(|f| f.get_list("tags")).unwrap_or_default();
    raw_tags.extend(fm.map(|f| f.get_list("tag")).unwrap_or_default());
    let tags = normalize_tags(raw_tags);
    let source_url = get("source_url").or_else(|| get("url"));
    let published_on = get("published_on").or_else(|| get("published"));
    ParsedNote {
        path: path.clone(),
        note_type,
        type_raw,
        status: get("status"),
        state,
        checked_on: get("checked_on"),
        summary,
        aliases,
        paths,
        flagged_stale,
        flagged_reason,
        superseded_by,
        volatility,
        expires_on,
        pinned,
        tags,
        source_url,
        published_on,
        title,
        body_line: sp.body_line,
        body_offset: sp.body_offset,
        frontmatter: sp.state,
        sections,
        links,
        lines: all.len() as u32,
        bytes: text.len() as u64,
        tokens: estimate_tokens(text),
        bom: false,
        crlf: text.contains("\r\n"),
        invalid_utf8: false,
    }
}

/// Absolute Pfade auf der Platte, die eine Übersicht in Backticks nennt (`G:/X/…`), als
/// Kandidaten für Projektwurzeln. Dateipfade werden auf ihren Ordner gekürzt.
pub fn infer_paths(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some(a) = rest.find('`') {
        let after = &rest[a + 1..];
        let Some(b) = after.find('`') else { break };
        let span = &after[..b];
        rest = &after[b + 1..];
        let s = span.trim();
        let bytes = s.as_bytes();
        if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'/' || bytes[2] == b'\\')
            && let Some(p) = normalize_disk_path(s)
                && !out.contains(&p) {
                    out.push(p);
                }
    }
    out.sort();
    out
}

/// Plattenpfad vereinheitlichen: `/`, Laufwerk groß, ohne abschließenden `/`, Dateien → Ordner.
pub fn normalize_disk_path(s: &str) -> Option<String> {
    // `G:/x.exe --flag` → nur der Pfad; Leerzeichen in Ordnernamen bleiben
    let s = match s.find(" -").or_else(|| s.find(" \"")) {
        Some(i) => &s[..i],
        None => s,
    };
    let mut p = s.replace('\\', "/");
    while p.ends_with('/') && p.len() > 3 {
        p.pop();
    }
    let p = p.trim_end_matches(['.', ',', ';', ')']).to_string();
    let mut chars: Vec<char> = p.chars().collect();
    if chars.len() < 2 {
        return None;
    }
    chars[0] = chars[0].to_ascii_uppercase();
    let mut p: String = chars.into_iter().collect();
    if p.contains('*') || p.contains('<') || p.contains('?') {
        return None;
    }
    let last = p.rsplit('/').next().unwrap_or("");
    let looks_file = !last.starts_with('.') && last.rfind('.').is_some_and(|i| i > 0 && last.len() - i <= 6);
    if looks_file
        && let Some(i) = p.rfind('/') {
            p.truncate(i.max(3));
        }
    if p.len() <= 3 {
        return None; // nur Laufwerk
    }
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_basic_note() {
        let t = "---\ntype: project-topic\nstatus: rc7-pending\nchecked_on: 2026-11-09\n---\n# Werkzeug *Pro*\n\nNative Dateien über ein Prüfgerät. Danach mehr.\n## Offen\n- a\n";
        let n = parse_note(&NotePath::new("Projects/Beispiel/Werkzeug.md"), t.as_bytes());
        assert_eq!(n.note_type, NoteType::Topic);
        assert_eq!(n.title, "Werkzeug *Pro*");
        assert_eq!(n.summary.as_deref(), Some("Native Dateien über ein Prüfgerät."));
        assert_eq!(n.checked_on.as_deref(), Some("2026-11-09"));
        assert_eq!(n.sections.len(), 2);
    }

    #[test]
    fn infer_paths_from_overview() {
        let t = "Vault `G:/Beispiel/wissen`, Datei `C:\\Nutzer\\demo\\.konfig\\einstellungen.json`, `npm run`, `G:/X Y/z.md` und `C:/`";
        assert_eq!(infer_paths(t), ["C:/Nutzer/demo/.konfig", "G:/Beispiel/wissen", "G:/X Y"]);
    }

    #[test]
    fn extracts_v3_metadata_legacy_flag_and_skips_frontmatter_links() {
        let t = "---\n\
type: topic\n\
checked_on: 2026-11-09xyz\n\
state: \"flagged-stale (2026-12-01): Port geaendert\"\n\
superseded_by: \"[[Projects/P/Neu]]\"\n\
volatility: high\n\
expires_on: 2027-01-15\n\
pinned: true\n\
tags: [Rust, \"#SQLite\", rust]\n\
source_url: https://example.org/spec\n\
published_on: 2026-10-05\n\
---\n\
# C#\n\n\
Siehe [[Projects/P/Neu]] und [Lokal](./Other.md#Stand).\n";
        let n = parse_note(&NotePath::new("Projects/P/Alt.md"), t.as_bytes());
        // Keine blinde 10-Zeichen-Kürzung mehr bei checked_on
        assert_eq!(n.checked_on.as_deref(), Some("2026-11-09xyz"));
        assert_eq!(n.title, "C#");
        assert_eq!(n.flagged_stale.as_deref(), Some("2026-12-01"));
        assert_eq!(n.flagged_reason.as_deref(), Some("Port geaendert"));
        assert_eq!(n.superseded_by.as_deref(), Some("[[Projects/P/Neu]]"));
        assert_eq!(n.volatility.as_deref(), Some("high"));
        assert_eq!(n.expires_on.as_deref(), Some("2027-01-15"));
        assert!(n.pinned);
        assert_eq!(n.tags, ["rust", "sqlite"]);
        assert_eq!(n.source_url.as_deref(), Some("https://example.org/spec"));
        assert_eq!(n.published_on.as_deref(), Some("2026-10-05"));
        // Frontmatter-Link (`superseded_by: "[[Projects/P/Neu]]"`) wurde übersprungen; nur die 2 Body-Links zählen
        let links: Vec<_> = n.links.iter().map(|l| (l.target.as_str(), l.heading.as_deref(), l.syntax)).collect();
        assert_eq!(links, [("Projects/P/Neu", None, crate::LinkSyntax::Wiki), ("Projects/P/Other", Some("Stand"), crate::LinkSyntax::Markdown)]);
    }

    #[test]
    fn parse_legacy_flagged_state_handles_multibyte_utf8_at_byte_13() {
        // `'ß'` belegt in `"Fertig: Größe"` genau Bytes 12..14 (überquert Byte 13)
        for non_legacy in ["Fertig: Größe", "Übersicht: äöü", "123456789012🔥", "flagged-stalex", "ä"] {
            assert_eq!(parse_legacy_flagged_state(non_legacy), None, "{non_legacy}");
            assert!(!is_legacy_flagged_state(non_legacy), "{non_legacy}");
            let md = format!("---\ntype: topic\nstate: \"{non_legacy}\"\n---\n# Test\n\nInhalt.\n");
            let n = parse_note(&NotePath::new("Projects/P/Test.md"), md.as_bytes());
            assert_eq!(n.state.as_deref(), Some(non_legacy));
            assert_eq!(n.flagged_stale, None);
        }
        assert_eq!(
            parse_legacy_flagged_state("FLAGGED-STALE (2026-12-01): Größe geändert"),
            Some((Some("2026-12-01".into()), Some("Größe geändert".into())))
        );
        assert!(is_legacy_flagged_state("flagged-stale: äöü"));
    }
}
