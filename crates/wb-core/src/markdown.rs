//! Überschriften, Abschnitte, Code-Ausschlussbereiche und Abschnittsarten (CommonMark via `pulldown-cmark`).

use pulldown_cmark::{Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd};

use crate::links::fence_marker;
use crate::model::{Section, SectionKind};
use crate::text::{estimate_tokens, fold, words};

pub(crate) fn parser_options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH
}

/// CommonMark §4.2: schließende `#`-Folge nur entfernen, wenn davor Leerzeichen/Tab
/// (oder der Anfang nach den öffnenden `#`) steht — so bleiben `# C#`, `## F#` und
/// `# Werkzeug *Pro*` unverändert.
fn strip_atx_closing_hashes(s: &str) -> &str {
    let trimmed_end = s.trim_end_matches([' ', '\t']);
    let without_hashes = trimmed_end.trim_end_matches('#');
    if without_hashes.len() < trimmed_end.len()
        && (without_hashes.is_empty() || without_hashes.ends_with([' ', '\t']))
    {
        without_hashes.trim_end_matches([' ', '\t'])
    } else {
        trimmed_end
    }
}

/// ATX-Überschrift (`#`…`######`, bis drei Leerzeichen Einrückung): Ebene und Titel.
pub fn heading(line: &str) -> Option<(u8, &str)> {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return None;
    }
    let n = t.bytes().take_while(|&b| b == b'#').count();
    if n == 0 || n > 6 {
        return None;
    }
    let rest = &t[n..];
    if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let title = strip_atx_closing_hashes(rest.trim_start_matches([' ', '\t']));
    Some((n as u8, title))
}

fn is_setext_underline(line: &str) -> bool {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return false;
    }
    let t = t.trim_end_matches([' ', '\t']);
    !t.is_empty() && (t.bytes().all(|b| b == b'=') || t.bytes().all(|b| b == b'-'))
}

fn extract_raw_heading(raw: &str) -> String {
    let raw = raw.trim_end_matches(['\n', '\r']);
    if let Some(last_nl) = raw.rfind('\n') {
        // Setext-Überschrift: letzte Zeile ist die Unterstreichung (`===` / `---`).
        let content = &raw[..last_nl];
        return content
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l).trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
    }
    if let Some((_, title)) = heading(raw) {
        title.to_string()
    } else {
        raw.trim().to_string()
    }
}

fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, &b) in text.as_bytes().iter().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn line_index_of(starts: &[usize], offset: usize) -> usize {
    starts.partition_point(|&s| s <= offset).saturating_sub(1)
}

fn normalize_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_unstable_by_key(|&(a, b)| (a, b));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        if a >= b {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && a <= last.1
        {
            last.1 = last.1.max(b);
            continue;
        }
        merged.push((a, b));
    }
    merged
}

/// Sortierte, nicht überlappende Byte-Ausschlussbereiche für alle Codeblöcke
/// (Fenced, listen-eingerückte Fences, 4-Leerzeichen-Codeblöcke) und Inline-Code-Spans.
pub fn code_exclusion_ranges(body: &str) -> Vec<(usize, usize)> {
    let mut raw = Vec::new();
    for (ev, range) in Parser::new_ext(body, parser_options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::CodeBlock(_)) | Event::Code(_) if range.start < range.end => {
                raw.push((range.start, range.end));
            }
            _ => {}
        }
    }
    normalize_ranges(raw)
}

/// Sortierte, nicht überlappende Byte-Bereiche ausschließlich für Codeblöcke
/// (Fenced, listen-eingerückte Fences und 4-Leerzeichen-Codeblöcke; Inline-Code bleibt erhalten).
pub fn code_block_ranges(body: &str) -> Vec<(usize, usize)> {
    let mut raw = Vec::new();
    for (ev, range) in Parser::new_ext(body, parser_options()).into_offset_iter() {
        if let Event::Start(Tag::CodeBlock(_)) = ev
            && range.start < range.end
        {
            raw.push((range.start, range.end));
        }
    }
    normalize_ranges(raw)
}

/// Sortierte, nicht überlappende Byte-Bereiche für Codeblöcke und Markdown-Tabellen
/// (für `line-long` in `wb check --deep`).
pub(crate) fn code_and_table_ranges(body: &str) -> Vec<(usize, usize)> {
    let mut raw = Vec::new();
    for (ev, range) in Parser::new_ext(body, parser_options()).into_offset_iter() {
        if matches!(ev, Event::Start(Tag::CodeBlock(_) | Tag::Table(_))) && range.start < range.end {
            raw.push((range.start, range.end));
        }
    }
    normalize_ranges(raw)
}

/// Roher Markdown-Link aus einem einzelnen `pulldown-cmark`-Durchlauf.
pub(crate) struct RawMdLink {
    pub dest_url: String,
    pub label: String,
    pub start: usize,
    pub end: usize,
    pub line: u32,
    pub is_inline: bool,
}

/// Ergebnis eines einzelnen CommonMark-Durchlaufs über den Notizinhalt (ohne Frontmatter).
pub(crate) struct ParsedBody {
    pub sections: Vec<Section>,
    pub code_ranges: Vec<(usize, usize)>,
    pub md_links: Vec<RawMdLink>,
}

/// Zeilen eines Textes ohne Zeilenende; eine abschließende Leerzeile nach `\n` zählt nicht.
pub fn lines(text: &str) -> Vec<&str> {
    let mut v: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    if v.last() == Some(&"") {
        v.pop();
    }
    v
}

/// Zerlegt `body` (ab `body_line`, 1-basiert) in einem einzigen `pulldown-cmark`-Durchlauf
/// in Abschnitte (ATX + Setext), sortierte Code-Ausschlussbereiche und rohe Markdown-Links.
pub(crate) fn parse_body(all_lines: &[&str], body: &str, body_line: u32) -> ParsedBody {
    let starts = line_starts(body);
    let mut heads: Vec<(u32, u8, String)> = Vec::new();
    let mut raw_code: Vec<(usize, usize)> = Vec::new();
    let mut md_links: Vec<RawMdLink> = Vec::new();
    let mut container_depth = 0usize;
    let mut active_link: Option<(String, std::ops::Range<usize>, String, bool)> = None;

    for (ev, range) in Parser::new_ext(body, parser_options()).into_offset_iter() {
        match ev {
            Event::Start(Tag::BlockQuote(_) | Tag::List(_)) => {
                container_depth += 1;
            }
            Event::End(TagEnd::BlockQuote(_) | TagEnd::List(_)) => {
                container_depth = container_depth.saturating_sub(1);
            }
            Event::Start(Tag::CodeBlock(_)) => {
                if range.start < range.end {
                    raw_code.push((range.start, range.end));
                }
            }
            Event::Code(c) => {
                if range.start < range.end {
                    raw_code.push((range.start, range.end));
                }
                if let Some((_, _, ref mut label, _)) = active_link {
                    label.push_str(&c);
                }
            }
            Event::Start(Tag::Heading { level, .. }) if container_depth == 0 => {
                let lvl = match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                };
                let ln = body_line + line_index_of(&starts, range.start) as u32;
                let title = body.get(range.start..range.end).map(extract_raw_heading).unwrap_or_default();
                heads.push((ln, lvl, title));
            }
            Event::Start(Tag::Link { link_type, dest_url, .. }) => {
                if !matches!(link_type, LinkType::Autolink | LinkType::Email) {
                    active_link = Some((dest_url.into_string(), range, String::new(), matches!(link_type, LinkType::Inline)));
                }
            }
            Event::End(TagEnd::Link) => {
                if let Some((dest_url, lrange, label, is_inline)) = active_link.take() {
                    let line = body_line + line_index_of(&starts, lrange.start) as u32;
                    md_links.push(RawMdLink { dest_url, label, start: lrange.start, end: lrange.end, line, is_inline });
                }
            }
            Event::Text(t) => {
                if let Some((_, _, ref mut label, _)) = active_link {
                    label.push_str(&t);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, _, ref mut label, _)) = active_link {
                    label.push(' ');
                }
            }
            _ => {}
        }
    }

    let sections = build_sections(all_lines, body_line, &heads);
    let code_ranges = normalize_ranges(raw_code);
    ParsedBody { sections, code_ranges, md_links }
}

fn build_sections(all_lines: &[&str], body_line: u32, heads: &[(u32, u8, String)]) -> Vec<Section> {
    let n = all_lines.len() as u32;
    let last_nonblank = |from: u32, to: u32| -> u32 {
        let mut e = to;
        while e > from && all_lines[(e - 1) as usize].trim().is_empty() {
            e -= 1;
        }
        e
    };
    let tokens = |from: u32, to: u32| -> u32 {
        if to < from {
            return 0;
        }
        let s: usize = (from..=to).map(|l| all_lines[(l - 1) as usize].chars().count() + 1).sum();
        // chars/3.5 wie estimate_tokens, ohne den Text zu kopieren
        ((s as u64 * 2).div_ceil(7)) as u32
    };
    let mut out = Vec::new();
    let first_head = heads.first().map(|h| h.0).unwrap_or(n + 1);
    if body_line < first_head && body_line <= n {
        let pre_end = (first_head - 1).min(n);
        let has_text = (body_line..=pre_end).any(|l| !all_lines[(l - 1) as usize].trim().is_empty());
        if has_text {
            let start = (body_line..=pre_end).find(|&l| !all_lines[(l - 1) as usize].trim().is_empty()).unwrap();
            let end = last_nonblank(start, pre_end);
            out.push(Section {
                index: 0,
                level: 0,
                title: String::new(),
                kind: SectionKind::Other,
                line_start: start,
                line_end: end,
                own_end: end,
                tokens: tokens(start, end),
                own_tokens: tokens(start, end),
                parent_id: None,
                breadcrumb: String::new(),
            });
        }
    }
    let h1_count = heads.iter().filter(|h| h.1 == 1).count();
    let mut stack: Vec<(u8, u32, String)> = Vec::new();
    for (i, (ln, lvl, title)) in heads.iter().enumerate() {
        while stack.last().is_some_and(|&(sl, _, _)| sl >= *lvl) {
            stack.pop();
        }
        let parent_id = stack.last().map(|&(_, pi, _)| pi);
        let sec_index = out.len() as u32;
        let mut kind = section_kind(title);
        if kind == SectionKind::Other
            && let Some(pi) = parent_id
            && let Some(parent) = out.get(pi as usize)
            && (parent.level >= 2 || h1_count > 1)
        {
            kind = parent.kind;
        }
        let mut crumbs: Vec<&str> = stack.iter().map(|(_, _, t)| t.as_str()).filter(|t| !t.is_empty()).collect();
        if !title.is_empty() {
            crumbs.push(title.as_str());
        }
        let breadcrumb = crumbs.join(" > ");
        let own_raw = heads.get(i + 1).map(|h| h.0 - 1).unwrap_or(n);
        let end_raw = heads[i + 1..].iter().find(|h| h.1 <= *lvl).map(|h| h.0 - 1).unwrap_or(n);
        let own_end = last_nonblank(*ln, own_raw);
        let line_end = last_nonblank(*ln, end_raw);
        out.push(Section {
            index: sec_index,
            level: *lvl,
            title: title.clone(),
            kind,
            line_start: *ln,
            line_end,
            own_end,
            tokens: tokens(*ln, line_end),
            own_tokens: tokens(*ln, own_end),
            parent_id,
            breadcrumb,
        });
        stack.push((*lvl, sec_index, title.clone()));
    }
    out
}

/// Virtuelle Tagesabschnitte (`## JJJJ-MM-TT`) für eine Journaldatei (`NoteType::Journal`)
/// ohne explizite H2+-Überschriften erzeugen, indem aufeinanderfolgende Einträge desselben
/// Datums gruppiert werden. Eventuelle H1-Überschriften oder Vorspannzeilen bleiben erhalten.
pub(crate) fn synthesize_journal_sections(all_lines: &[&str], body_line: u32, existing: Vec<Section>) -> Vec<Section> {
    if existing.iter().any(|s| s.level >= 2) {
        return existing;
    }
    let n = all_lines.len() as u32;
    if body_line == 0 || body_line > n {
        return existing;
    }

    let last_nonblank = |from: u32, to: u32| -> u32 {
        let mut e = to;
        while e > from && all_lines[(e - 1) as usize].trim().is_empty() {
            e -= 1;
        }
        e
    };
    let tokens = |from: u32, to: u32| -> u32 {
        if to < from {
            return 0;
        }
        let s: usize = (from..=to).map(|l| all_lines[(l - 1) as usize].chars().count() + 1).sum();
        ((s as u64 * 2).div_ceil(7)) as u32
    };

    // Alle Journalzeilen im Body sammeln; wenn keine vorhanden sind, bleibt `existing` unverändert.
    let mut entries: Vec<(u32, String)> = Vec::new();
    for lno in body_line..=n {
        if let Some(d) = crate::journal::line_date(all_lines[(lno - 1) as usize]) {
            entries.push((lno, d.to_string()));
        }
    }
    if entries.is_empty() {
        return existing;
    }

    // Eventuelle H1-Abschnitte aus `existing` sammeln (meist 0 oder 1).
    let h1s: Vec<&Section> = existing.iter().filter(|s| s.level == 1).collect();

    // Hilfsfunktion: Tagesgruppen innerhalb eines exklusiven Zeilenbereichs `from..=to`
    // (ohne H1-Zeilen) als `level = 2`-Abschnitte anhängen.
    let push_date_groups = |out: &mut Vec<Section>, from: u32, to: u32, parent: Option<(u32, &str)>| {
        let slice: Vec<&(u32, String)> = entries.iter().filter(|(l, _)| *l >= from && *l <= to).collect();
        if slice.is_empty() {
            return;
        }
        // Aufeinanderfolgende Einträge desselben Datums zu einem Block zusammenfassen.
        let mut runs: Vec<(u32, &str)> = Vec::new();
        for (lno, d) in slice {
            if runs.last().is_some_and(|(_, prev)| *prev == d.as_str()) {
                continue;
            }
            runs.push((*lno, d.as_str()));
        }
        for (k, &(start, date)) in runs.iter().enumerate() {
            let raw_end = runs.get(k + 1).map(|(next_l, _)| next_l - 1).unwrap_or(to);
            let end = last_nonblank(start, raw_end);
            let sec_index = out.len() as u32;
            let (parent_id, breadcrumb) = match parent {
                Some((pid, ptitle)) if !ptitle.is_empty() => (Some(pid), format!("{ptitle} > {date}")),
                Some((pid, _)) => (Some(pid), date.to_string()),
                None => (None, date.to_string()),
            };
            let t = tokens(start, end);
            out.push(Section {
                index: sec_index,
                level: 2,
                title: date.to_string(),
                kind: SectionKind::Other,
                line_start: start,
                line_end: end,
                own_end: end,
                tokens: t,
                own_tokens: t,
                parent_id,
                breadcrumb,
            });
        }
    };

    let mut out: Vec<Section> = Vec::new();
    let first_h1_line = h1s.first().map(|h| h.line_start).unwrap_or(n + 1);
    let pre_limit = (first_h1_line - 1).min(n);
    if body_line <= pre_limit {
        let first_entry_before_h1 = entries.iter().find(|(l, _)| *l <= pre_limit).map(|(l, _)| *l);
        let pre_text_end = first_entry_before_h1.map(|l| l.saturating_sub(1)).unwrap_or(pre_limit);
        if body_line <= pre_text_end
            && let Some(start) = (body_line..=pre_text_end).find(|&l| !all_lines[(l - 1) as usize].trim().is_empty())
        {
            let end = last_nonblank(start, pre_text_end);
            let t = tokens(start, end);
            out.push(Section {
                index: out.len() as u32,
                level: 0,
                title: String::new(),
                kind: SectionKind::Other,
                line_start: start,
                line_end: end,
                own_end: end,
                tokens: t,
                own_tokens: t,
                parent_id: None,
                breadcrumb: String::new(),
            });
        }
        if first_entry_before_h1.is_some() {
            push_date_groups(&mut out, body_line, pre_limit, None);
        }
    }

    for h1 in h1s {
        let h1_idx = out.len() as u32;
        let first_child_entry = entries
            .iter()
            .find(|(l, _)| *l > h1.line_start && *l <= h1.line_end)
            .map(|(l, _)| *l);
        let own_end = match first_child_entry {
            Some(fl) => last_nonblank(h1.line_start, (fl - 1).max(h1.line_start)),
            None => h1.own_end,
        };
        let mut h1_sec = h1.clone();
        h1_sec.index = h1_idx;
        h1_sec.own_end = own_end;
        h1_sec.own_tokens = tokens(h1_sec.line_start, own_end);
        let h1_title = h1_sec.title.clone();
        let h1_start = h1_sec.line_start;
        let h1_end = h1_sec.line_end;
        out.push(h1_sec);
        if h1_start < h1_end {
            push_date_groups(&mut out, h1_start + 1, h1_end, Some((h1_idx, h1_title.as_str())));
        }
    }

    out
}

/// Abschnitte ab `body_line` (1-basiert). Überschriften in Codeblöcken zählen nicht.
pub fn sections(all_lines: &[&str], body_line: u32) -> Vec<Section> {
    let start_idx = (body_line as usize).saturating_sub(1);
    if start_idx >= all_lines.len() {
        return Vec::new();
    }
    let body = all_lines[start_idx..].join("\n");
    parse_body(all_lines, &body, body_line).sections
}

/// Abschnittsart aus der Überschrift (Vertrag §4). Datumszusätze und Nummerierung stören nicht.
pub fn section_kind(title: &str) -> SectionKind {
    let f = fold(title);
    let raw_ws: Vec<String> = words(&f).map(|(_, w)| w.to_string()).filter(|w| !w.chars().all(|c| c.is_ascii_digit())).collect();
    // Mehrwort-Ausschlüsse (`open source`, `state machine`, `source code`, `unit test`) und
    // falsche Freunde (`offensichtlich`, `offenbar`, `öffentlich`) ausblenden.
    let mut ws: Vec<String> = Vec::with_capacity(raw_ws.len());
    let mut idx = 0usize;
    while idx < raw_ws.len() {
        if idx + 1 < raw_ws.len() {
            let (a, b) = (raw_ws[idx].as_str(), raw_ws[idx + 1].as_str());
            if (a == "open" && b == "source")
                || (a == "state" && (b == "machine" || b == "machines"))
                || (a == "source" && b == "code")
                || (a == "unit" && (b == "test" || b == "tests"))
            {
                idx += 2;
                continue;
            }
        }
        let w = raw_ws[idx].as_str();
        if w.starts_with("offensicht") || w.starts_with("offenbar") || w.starts_with("offentlich") {
            idx += 1;
            continue;
        }
        ws.push(raw_ws[idx].clone());
        idx += 1;
    }
    // Schlüsselwörter werden wie die Überschrift gefaltet (z. B. „quellen“ → „qullen“).
    let has = |w: &str| {
        let w = fold(w);
        ws.contains(&w)
    };
    let pre = |p: &str| {
        let p = fold(p);
        ws.iter().any(|x| x.starts_with(&p))
    };
    let contains = |p: &str| {
        let p = fold(p);
        ws.iter().any(|x| x.contains(&p))
    };
    let seq = |a: &str, b: &str| {
        let (a, b) = (fold(a), fold(b));
        ws.windows(2).any(|p| p[0] == a && p[1].starts_with(&b))
    };

    if pre("offen") || has("open") || pre("nachst") || seq("next", "step") || has("todo") || pre("ausstehend") || has("pending") || has("backlog") {
        return SectionKind::Open;
    }
    if has("stand") || has("status") || pre("kurzstatus") || has("zustand") || has("state") || pre("lagebild") || seq("current", "stat") {
        return SectionKind::State;
    }
    if contains("entscheid") || pre("decision") || pre("beschluss") {
        return SectionKind::Decisions;
    }
    if contains("sackgass") || contains("stolperstein") || pre("lesson") || pre("pitfall") || seq("dead", "end") || seq("was", "funktion") || pre("fallstrick") || pre("erkenntnis") || pre("gotcha") || pre("lehre") {
        return SectionKind::Lessons;
    }
    if pre("prufung") || pre("gepruft") || has("test") || has("tests") || pre("testergebnis") || pre("verifi") || pre("beleg") || pre("messung") || has("checks") || pre("validier") || pre("abnahme") {
        return SectionKind::Evidence;
    }
    if pre("quelle") || contains("quellen") || has("sources") || has("source") || pre("referenz") || has("references") {
        return SectionKind::Sources;
    }
    if has("pfade") || has("pfad") || has("dateien") || has("paths") || has("files") || pre("location") || seq("zweck", "und") && (has("ort") || has("orte") || has("pfade")) || pre("speicherort") || has("ablage") {
        return SectionKind::Paths;
    }
    if has("themen") || pre("themennotiz") || has("topics") || pre("unterseite") {
        return SectionKind::Topics;
    }
    SectionKind::Other
}

/// Anker für eine Adresse `Notiz#Anker`: der Titel, wenn er in der Notiz eindeutig ist,
/// sonst `L<Zeile>`.
pub fn anchor(sections: &[Section], idx: usize) -> String {
    let s = &sections[idx];
    if s.level == 0 || s.title.is_empty() {
        return format!("L{}", s.line_start);
    }
    let key = fold(&s.title);
    let dup = sections.iter().filter(|o| fold(&o.title) == key).count() > 1;
    if dup || s.title.contains(['#', '|', '[', ']']) { format!("L{}", s.line_start) } else { s.title.clone() }
}

/// Text eines Abschnitts ohne Überschriftszeile (eigener Text oder mit Unterabschnitten).
pub fn section_body(all_lines: &[&str], s: &Section, with_children: bool) -> String {
    let end = if with_children { s.line_end } else { s.own_end };
    let mut start = if s.level == 0 {
        s.line_start
    } else if let Some(first) = all_lines.get((s.line_start - 1) as usize) {
        if heading(first).is_some() {
            s.line_start + 1
        } else if !first.trim_start().starts_with("- ") && !first.trim_start().starts_with("* ") {
            // Setext-Überschrift: nur dann bis einschließlich der Unterstreichung überspringen,
            // wenn unmittelbar eine Setext-Unterstreichung (`===`/`---`) ohne Leerzeile folgt.
            let mut probe = s.line_start + 1;
            let mut setext_end = None;
            while probe <= end {
                let Some(line) = all_lines.get((probe - 1) as usize) else { break };
                if is_setext_underline(line) {
                    setext_end = Some(probe + 1);
                    break;
                }
                if line.trim().is_empty() {
                    break;
                }
                probe += 1;
            }
            // Ohne Setext-Unterstreichung ist es ein virtueller Abschnitt (z. B. Journal-Tag).
            setext_end.unwrap_or(s.line_start)
        } else {
            // Virtueller Abschnitt (z. B. synthetischer Journal-Tagesabschnitt ab Listenzeile).
            s.line_start
        }
    } else {
        s.line_start + 1
    };
    if end < start {
        return String::new();
    }
    let mut out = String::new();
    while start <= end {
        out.push_str(all_lines[(start - 1) as usize]);
        out.push('\n');
        start += 1;
    }
    out
}

/// Listenpunkte (`-`, `*`, `+`, `1.`) in einem Text zählen.
pub fn count_list_items(text: &str) -> u32 {
    text.lines()
        .filter(|l| {
            let t = l.trim_start();
            t.starts_with("- ") || t.starts_with("* ") || t.starts_with("+ ") || {
                let d = t.bytes().take_while(|b| b.is_ascii_digit()).count();
                d > 0 && t[d..].starts_with(". ")
            }
        })
        .count() as u32
}

/// Für Ausschnitte: Wikilinks zu ihrem Anzeigetext, `**`/`__` weg, Leerraum zusammengefasst.
pub fn plain_inline(s: &str) -> String {
    let links = crate::links::parse_wikilinks(s);
    let mut out = String::with_capacity(s.len());
    let mut pos = 0;
    for l in &links {
        out.push_str(&s[pos..l.start]);
        let shown = l.alias.clone().unwrap_or_else(|| {
            let t = l.target.rsplit('/').next().unwrap_or(&l.target).to_string();
            match &l.heading {
                Some(h) => format!("{t}#{h}"),
                None => t,
            }
        });
        out.push_str(&shown);
        pos = l.end;
    }
    out.push_str(&s[pos..]);
    let out = out.replace("**", "");
    crate::text::squash_ws(&out)
}

/// Erster Satz des ersten Absatzes (für Einzeiler), ohne Überschriften, Tabellen, Code.
pub fn first_sentence(all_lines: &[&str], body_line: u32, max_chars: usize) -> Option<String> {
    let mut fence = false;
    for ln in body_line as usize..=all_lines.len() {
        let l = all_lines[ln - 1];
        if fence_marker(l).is_some() {
            fence = !fence;
            continue;
        }
        let t = l.trim();
        if fence
            || t.is_empty()
            || heading(l).is_some()
            || is_setext_underline(l)
            || all_lines.get(ln).is_some_and(|next| is_setext_underline(next))
            || t.starts_with('|')
            || t.starts_with('>')
            || t.starts_with("---")
        {
            continue;
        }
        let t = t.trim_start_matches(['-', '*', '+']).trim();
        let plain = plain_inline(t);
        if plain.chars().filter(|c| c.is_alphabetic()).count() < 3 {
            continue;
        }
        let sents = crate::text::sentences(&plain);
        let first = sents.first().map(|&(a, b)| &plain[a..b]).unwrap_or(&plain);
        let _ = estimate_tokens;
        return Some(crate::text::truncate_chars(first, max_chars));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        assert_eq!(section_kind("Stand (2026-10-16)"), SectionKind::State);
        assert_eq!(section_kind("Aktueller Stand"), SectionKind::State);
        assert_eq!(section_kind("Standort"), SectionKind::Other);
        assert_eq!(section_kind("Offene Punkte"), SectionKind::Open);
        assert_eq!(section_kind("Nächster Schritt"), SectionKind::Open);
        assert_eq!(section_kind("Kernentscheidungen"), SectionKind::Decisions);
        assert_eq!(section_kind("Was funktioniert hat und Sackgassen"), SectionKind::Lessons);
        assert_eq!(section_kind("Prüfungen 2026-11-09"), SectionKind::Evidence);
        assert_eq!(section_kind("Primärquellen"), SectionKind::Sources);
        assert_eq!(section_kind("Zweck und Pfade"), SectionKind::Paths);
        assert_eq!(section_kind("Purpose and locations"), SectionKind::Paths);
        assert_eq!(section_kind("Current status and gates"), SectionKind::State);
        assert_eq!(section_kind("Themen"), SectionKind::Topics);
        // Mehrwort-Ausschlüsse und falsche Freunde
        assert_eq!(section_kind("Open Source"), SectionKind::Other);
        assert_eq!(section_kind("Open-Source Werkzeuge"), SectionKind::Other);
        assert_eq!(section_kind("State Machine"), SectionKind::Other);
        assert_eq!(section_kind("Finite State Machines"), SectionKind::Other);
        assert_eq!(section_kind("Source Code"), SectionKind::Other);
        assert_eq!(section_kind("Unit Test"), SectionKind::Other);
        assert_eq!(section_kind("Unit Tests"), SectionKind::Other);
        assert_eq!(section_kind("Offensichtlich"), SectionKind::Other);
        assert_eq!(section_kind("Offensichtliche Grenzen"), SectionKind::Other);
        // Echtes Schlüsselwort neben Ausschluss bleibt wirksam
        assert_eq!(section_kind("Offene Punkte zu Open Source"), SectionKind::Open);
        assert_eq!(section_kind("Entscheidungen zur State Machine"), SectionKind::Decisions);
    }

    #[test]
    fn atx_and_setext_headings_preserve_raw_syntax_and_hashes() {
        assert_eq!(heading("# C#"), Some((1, "C#")));
        assert_eq!(heading("## F#"), Some((2, "F#")));
        assert_eq!(heading("## C# ##"), Some((2, "C#")));
        assert_eq!(heading("### ###"), Some((3, "")));
        assert_eq!(heading("# Werkzeug *Pro*"), Some((1, "Werkzeug *Pro*")));

        let t = "# C#\n\n## F#\nText\n\n### Werkzeug *Pro* ###\nBody\n\nSetext Titel\n============\n\nAbsatz.\n\nUntertitel\n----------\n\nMehr.\n";
        let ls = lines(t);
        let s = sections(&ls, 1);
        let titles: Vec<_> = s.iter().map(|x| (x.level, x.title.as_str(), x.breadcrumb.as_str())).collect();
        assert_eq!(
            titles,
            [
                (1, "C#", "C#"),
                (2, "F#", "C# > F#"),
                (3, "Werkzeug *Pro*", "C# > F# > Werkzeug *Pro*"),
                (1, "Setext Titel", "Setext Titel"),
                (2, "Untertitel", "Setext Titel > Untertitel"),
            ]
        );
        // Setext-Unterstreichung erscheint nicht im Abschnittstext
        let setext_body = section_body(&ls, &s[3], false);
        assert!(!setext_body.contains("===="), "{setext_body:?}");
        assert!(setext_body.contains("Absatz."), "{setext_body:?}");
    }

    #[test]
    fn skips_indented_and_list_fenced_code_headings_and_inherits_kind() {
        let t = "\
# Projekt

## Stand
Aktuell.

### Details
Tiefer.

#### Unterpunkt
Noch tiefer.

### Belege
Messwert.

    # kein Titel im 4-Leerzeichen-Codeblock

- Liste:
  ```md
  # kein Titel im listen-eingerückten Fence
  ```

## Aufbau
Sonstiges.
";
        let ls = lines(t);
        let s = sections(&ls, 1);
        let summary: Vec<_> = s.iter().map(|x| (x.index, x.parent_id, x.level, x.title.as_str(), x.kind, x.breadcrumb.as_str())).collect();
        assert_eq!(
            summary,
            [
                (0, None, 1, "Projekt", SectionKind::Other, "Projekt"),
                (1, Some(0), 2, "Stand", SectionKind::State, "Projekt > Stand"),
                (2, Some(1), 3, "Details", SectionKind::State, "Projekt > Stand > Details"),
                (3, Some(2), 4, "Unterpunkt", SectionKind::State, "Projekt > Stand > Details > Unterpunkt"),
                (4, Some(1), 3, "Belege", SectionKind::Evidence, "Projekt > Stand > Belege"),
                (5, Some(0), 2, "Aufbau", SectionKind::Other, "Projekt > Aufbau"),
            ]
        );
    }

    #[test]
    fn section_ranges() {
        let t = "---\ntype: topic\n---\nVorspann\n\n# Titel\nText\n## A\na\n### A1\nx\n\n## B\nb\n```\n# kein Titel\n```\n";
        let ls = lines(t);
        let s = sections(&ls, 4);
        let v: Vec<_> = s.iter().map(|s| (s.level, s.title.as_str(), s.line_start, s.own_end, s.line_end)).collect();
        assert_eq!(
            v,
            [(0, "", 4, 4, 4), (1, "Titel", 6, 7, 17), (2, "A", 8, 9, 11), (3, "A1", 10, 11, 11), (2, "B", 13, 17, 17)]
        );
    }
}
