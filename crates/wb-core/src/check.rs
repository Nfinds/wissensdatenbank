//! Prüfregeln (Frontmatter, Links, Mehrdeutigkeit, Größe, Verwaisung, Geheimnisse, Dubletten und Alter).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::params;

use crate::error::Result;
use crate::index::split_list;
use crate::model::*;
use crate::vault::Vault;

/// Übersicht länger als so viele Zeilen → Befund (wie `wiki_lint.py`).
pub const MAX_OVERVIEW_LINES: u32 = 100;
/// Notiz größer als so viele geschätzte Token → Befund.
pub const MAX_NOTE_TOKENS: u32 = 8000;
/// Richtlinie für `wb check --deep` (`overview-policy`): Zeilenobergrenze für `00 Overview.md`.
pub const POLICY_OVERVIEW_LINES: u32 = 40;
/// Richtlinie für `wb check --deep` (`overview-policy`): Tokenobergrenze für `00 Overview.md`.
pub const POLICY_OVERVIEW_TOKENS: u32 = 2000;
/// Zeilenlänge für `wb check --deep` (`line-long`) außerhalb von Codeblöcken und Tabellen.
pub const MAX_DEEP_LINE_CHARS: usize = 1500;
/// Mindest-Jaccard-Ähnlichkeit von Titeln für `near-duplicate` und `wb new`-Dublettenwarnung.
pub const TITLE_JACCARD_MIN: f64 = 0.55;
/// Höchster 64-Bit-SimHash-Hamming-Abstand für inhaltliche Dubletten.
pub const SIMHASH_MAX_HAMMING: u32 = 10;
/// Mindestzahl inhaltsstarker Wörter, ab der SimHash angewendet wird (schützt leere Vorlagen).
pub const SIMHASH_MIN_TOKENS: usize = 12;

/// Normalisierte Titel-Tokenmenge (gefaltet, ohne Füllwörter; Fallback auf alle Wörter).
pub(crate) fn title_tokens(title: &str) -> BTreeSet<String> {
    let folded = crate::text::fold(title);
    let all: Vec<String> = crate::text::words(&folded).map(|(_, w)| w.to_string()).collect();
    let filtered: BTreeSet<String> = all
        .iter()
        .filter(|w| !crate::text::is_stopword(w) && (w.chars().count() >= 2 || w.bytes().all(|b| b.is_ascii_digit())))
        .cloned()
        .collect();
    if filtered.is_empty() {
        all.into_iter().collect()
    } else {
        filtered
    }
}

/// Jaccard-Ähnlichkeit zweier Tokenmengen im Bereich `0.0..=1.0`.
pub(crate) fn title_jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count();
    let union = a.len() + b.len() - inter;
    if union == 0 { 0.0 } else { inter as f64 / union as f64 }
}

/// Deterministischer 64-Bit-SimHash (Clean-Room mit `blake3`-Wort-/Bigramm-Hashes).
/// Liefert `None`, wenn weniger als `SIMHASH_MIN_TOKENS` inhaltsstarke Wörter vorkommen.
pub(crate) fn simhash64(text: &str) -> Option<u64> {
    let folded = crate::text::fold(text);
    let toks: Vec<&str> = crate::text::words(&folded)
        .map(|(_, w)| w)
        .filter(|w| !crate::text::is_stopword(w) && w.chars().count() >= 2)
        .collect();
    if toks.len() < SIMHASH_MIN_TOKENS {
        return None;
    }
    let mut freqs: HashMap<String, i32> = HashMap::with_capacity(toks.len() * 2);
    for &t in &toks {
        *freqs.entry(t.to_string()).or_default() += 2;
    }
    for pair in toks.windows(2) {
        *freqs.entry(format!("{} {}", pair[0], pair[1])).or_default() += 1;
    }
    let mut acc = [0i64; 64];
    for (feat, weight) in freqs {
        let digest = blake3::hash(feat.as_bytes());
        let h = u64::from_le_bytes(digest.as_bytes()[..8].try_into().expect("8 Bytes"));
        let w = i64::from(weight);
        for (bit, slot) in acc.iter_mut().enumerate() {
            if (h >> bit) & 1 != 0 {
                *slot += w;
            } else {
                *slot -= w;
            }
        }
    }
    let mut fp = 0u64;
    for (bit, &v) in acc.iter().enumerate() {
        if v > 0 {
            fp |= 1u64 << bit;
        }
    }
    Some(fp)
}

#[inline]
pub(crate) fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Lädt den zusammengeführten Abschnittstext je `note_id` direkt aus SQLite (ohne Platten-I/O).
fn load_section_bodies(v: &Vault) -> Result<HashMap<i64, String>> {
    let mut bodies: HashMap<i64, String> = HashMap::new();
    let mut st = v.db.conn.prepare_cached("SELECT note_id, body FROM sections ORDER BY note_id, idx")?;
    for r in st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
        let (nid, body) = r?;
        if body.trim().is_empty() {
            continue;
        }
        let entry = bodies.entry(nid).or_default();
        if !entry.is_empty() {
            entry.push('\n');
        }
        entry.push_str(&body);
    }
    Ok(bodies)
}

/// Sucht wahrscheinliche Dubletten für eine neu anzulegende Notiz (`wb new`) im selben Projekt
/// (bzw. unter `Sources/` für Quellennotizen) über Titel-Jaccard >= 0,55 und 64-Bit-SimHash.
pub(crate) fn find_near_duplicates_for_new(
    v: &Vault,
    project: Option<&str>,
    note_type: NoteType,
    title: &str,
    body: Option<&str>,
) -> Result<Vec<String>> {
    if note_type == NoteType::Overview {
        return Ok(Vec::new());
    }
    let metas = crate::query::all_meta(v)?;
    let new_ttoks = title_tokens(title);
    let new_fp = body.and_then(simhash64);
    let proj_fold = project.map(crate::text::fold);
    let candidates: Vec<&(NoteMeta, i64)> = metas
        .iter()
        .filter(|(m, _)| {
            if m.note_type == NoteType::Journal || m.path.is_overview() || m.is_superseded() {
                return false;
            }
            match note_type {
                NoteType::Topic => {
                    proj_fold.as_deref().is_some_and(|pf| m.project.as_deref().is_some_and(|mp| crate::text::fold(mp) == pf))
                }
                NoteType::Source => m.note_type == NoteType::Source,
                _ => false,
            }
        })
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let bodies = if new_fp.is_some() { load_section_bodies(v)? } else { HashMap::new() };
    let mut hits = Vec::new();
    for (m, nid) in candidates {
        let t_match = title_jaccard(&new_ttoks, &title_tokens(&m.title)) >= TITLE_JACCARD_MIN
            || title_jaccard(&new_ttoks, &title_tokens(m.path.stem())) >= TITLE_JACCARD_MIN;
        let b_match = if let Some(nfp) = new_fp {
            bodies.get(nid).and_then(|b| simhash64(b)).is_some_and(|cfp| hamming_distance(nfp, cfp) <= SIMHASH_MAX_HAMMING)
        } else {
            false
        };
        if t_match || b_match {
            hits.push(m.path.without_ext().to_string());
        }
    }
    hits.sort();
    hits.dedup();
    Ok(hits)
}

/// Alle Befunde ohne Filter zum Bezugsdatum `today`, zwischengespeichert bis sich
/// Index oder Bezugsdatum ändern (`projects_as_of()` und `context_as_of()` nutzen das).
pub(crate) fn all_findings_as_of(v: &Vault, today: Option<&str>) -> Result<std::rc::Rc<Vec<Finding>>> {
    let conn = &v.db.conn;
    let key = (
        conn.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))?,
        conn.total_changes(),
        today.map(str::to_string),
    );
    if let Some((k, f)) = v.db.findings.borrow().as_ref()
        && *k == key
    {
        return Ok(f.clone());
    }
    let opts = CheckOptions { prefix: None, today: key.2.clone(), stale_days: None, ..Default::default() };
    let f = std::rc::Rc::new(check(v, &opts)?);
    *v.db.findings.borrow_mut() = Some((key, f.clone()));
    Ok(f)
}

pub(crate) fn check(v: &Vault, opts: &CheckOptions) -> Result<Vec<Finding>> {
    let metas = crate::query::all_meta(v)?;
    let prefix = opts.prefix.as_deref().map(|p| p.replace('\\', "/").to_lowercase());
    let in_scope = |p: &NotePath| prefix.as_deref().is_none_or(|x| p.as_str().to_lowercase().starts_with(x));
    let mut out = Vec::new();
    let push = |out: &mut Vec<Finding>, path: &NotePath, line: u32, code: &str, sev: Severity, msg: String, hint: &str| {
        out.push(Finding { path: path.clone(), line, code: code.into(), severity: sev, message: msg, hint: hint.into() });
    };
    let today = opts.today.as_deref().and_then(crate::query::days_from_date);
    let stale = opts.stale_days.unwrap_or(60) as i64;
    let mut projects_with_overview = BTreeSet::new();
    let mut projects = BTreeSet::new();
    let mut project_status: BTreeMap<String, NoteStatus> = BTreeMap::new();
    for (m, _) in &metas {
        if let Some(p) = &m.project {
            projects.insert(p.clone());
            if m.path.is_overview() {
                projects_with_overview.insert(p.clone());
                if let Some(st) = m.status_kind() {
                    project_status.insert(p.clone(), st);
                }
            }
        }
    }
    for (m, _) in &metas {
        if !in_scope(&m.path) || m.note_type == NoteType::Journal {
            continue;
        }
        for p in &m.frontmatter_problems {
            let mut it = p.splitn(3, ':');
            let code = it.next().unwrap_or("fm");
            let line = it.next().and_then(|l| l.parse().ok()).unwrap_or(1);
            let msg = it.next().unwrap_or("").to_string();
            let hint = match code {
                "fm-missing" => "Frontmatter mit `type` und `checked_on` ergänzen",
                "fm-unclosed" => "schließende Zeile `---` ergänzen",
                "fm-duplicate-key" => "doppelten Schlüssel entfernen",
                _ => "Zeile als `schlüssel: wert` schreiben oder entfernen",
            };
            let sev = if code == "fm-duplicate-key" || code == "fm-invalid-line" { Severity::Warning } else { Severity::Error };
            push(&mut out, &m.path, line, code, sev, msg, hint);
        }
        if let Some(t) = m.type_raw.as_deref()
            && !NoteType::VALID.contains(&t)
        {
            push(
                &mut out,
                &m.path,
                1,
                "fm-type",
                Severity::Info,
                format!("type `{t}` ist kein Wert des Formats"),
                "overview | topic | source",
            );
        }
        if let Some(s) = m.status.as_deref() {
            if NoteStatus::parse(s).is_none() {
                push(
                    &mut out,
                    &m.path,
                    1,
                    "fm-status",
                    Severity::Warning,
                    "status ist kein Wert der Aufzählung".into(),
                    "active | paused | done | superseded; freien Text nach `state` verschieben",
                );
            } else if m.note_type == NoteType::Source {
                push(&mut out, &m.path, 1, "fm-status", Severity::Info, "status gilt nur für overview und topic".into(), "status entfernen");
            }
        }
        let note_inactive = matches!(m.status_kind(), Some(NoteStatus::Paused | NoteStatus::Done | NoteStatus::Superseded));
        let proj_status = m.project.as_ref().and_then(|p| project_status.get(p)).copied().or(m.project_status);
        let proj_inactive = proj_status.is_some_and(|st| matches!(st, NoteStatus::Paused | NoteStatus::Done | NoteStatus::Superseded));
        if let Some(flagged_at) = m.flagged_stale.as_deref()
            && !m.is_superseded()
            && proj_status != Some(NoteStatus::Superseded)
        {
            let msg = match m.flagged_reason.as_deref() {
                Some(r) => format!("als veraltet markiert ({flagged_at}): {r}"),
                None => format!("als veraltet markiert ({flagged_at})"),
            };
            push(
                &mut out,
                &m.path,
                1,
                "flagged-stale",
                Severity::Warning,
                msg,
                "prüfen und aktualisieren (`wb flag --clear`) oder ablösen (`wb flag --superseded`)",
            );
        }
        let vol = m.volatility.as_deref().map(|v| v.trim().to_ascii_lowercase());
        let note_stale_limit: Option<i64> = match vol.as_deref() {
            Some("low") => None,
            Some("high") => Some(stale.min(30)),
            _ => Some(stale),
        };
        if let Some(c) = &m.checked_on {
            match crate::query::days_from_date(c) {
                None => push(&mut out, &m.path, 1, "fm-date", Severity::Warning, format!("checked_on `{c}` ist kein Datum"), "JJJJ-MM-TT"),
                Some(d) => {
                    if let (Some(t), Some(limit)) = (today, note_stale_limit)
                        && !note_inactive
                        && !proj_inactive
                        && t - d > limit
                    {
                        push(
                            &mut out,
                            &m.path,
                            1,
                            "stale",
                            Severity::Info,
                            format!("checked_on {c} ist {} Tage alt", t - d),
                            "Inhalt prüfen und checked_on erneuern",
                        );
                    }
                }
            }
        }
        if let Some(exp) = &m.expires_on {
            match crate::query::days_from_date(exp) {
                None => push(&mut out, &m.path, 1, "fm-date", Severity::Warning, format!("expires_on `{exp}` ist kein Datum"), "JJJJ-MM-TT"),
                Some(d) => {
                    if let Some(t) = today
                        && !note_inactive
                        && !proj_inactive
                        && t > d
                    {
                        let days = t - d;
                        let unit = if days == 1 { "Tag" } else { "Tagen" };
                        push(
                            &mut out,
                            &m.path,
                            1,
                            "expired",
                            Severity::Warning,
                            format!("expires_on {exp} ist seit {days} {unit} abgelaufen"),
                            "Inhalt prüfen, expires_on aktualisieren oder per `wb flag --superseded` ablösen",
                        );
                    }
                }
            }
        }
        if m.lines == 0 || m.bytes == 0 {
            push(&mut out, &m.path, 1, "note-empty", Severity::Warning, "leere Notiz".into(), "füllen oder löschen");
        }
        if m.path.is_overview() && m.lines > MAX_OVERVIEW_LINES {
            push(
                &mut out,
                &m.path,
                MAX_OVERVIEW_LINES + 1,
                "overview-long",
                Severity::Warning,
                format!("Übersicht hat {} Zeilen (höchstens {MAX_OVERVIEW_LINES})", m.lines),
                "Details in Themennotizen auslagern",
            );
        }
        if m.tokens > MAX_NOTE_TOKENS {
            push(
                &mut out,
                &m.path,
                1,
                "note-large",
                Severity::Info,
                format!("Notiz hat ~{} Token (Grenze {MAX_NOTE_TOKENS})", m.tokens),
                "in Themennotizen teilen",
            );
        }
        let rootish = !m.path.as_str().contains('/') || m.path.is_overview();
        if m.links_in == 0 && !rootish && matches!(m.note_type, NoteType::Topic | NoteType::Source | NoteType::Other) {
            push(&mut out, &m.path, 1, "orphan", Severity::Info, "keine eingehenden Links".into(), "aus der Übersicht verlinken");
        }
    }
    for p in projects.difference(&projects_with_overview) {
        let path = NotePath::new(format!("Projects/{p}/00 Overview.md"));
        if in_scope(&path) {
            push(&mut out, &path, 0, "overview-missing", Severity::Error, format!("Projekt {p} hat keine 00 Overview.md"), "`wb new` mit --type overview");
        }
    }
    // Links
    let mut st = v.db.conn.prepare_cached(
        "SELECT n.path, l.line, l.target, l.status, l.candidates FROM links l JOIN notes n ON n.id = l.src
         WHERE l.status <> 'ok' ORDER BY n.path, l.line, l.id",
    )?;
    let rows = st.query_map(params![], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?))
    })?;
    for r in rows {
        let (src, line, target, status, cands) = r?;
        let path = NotePath::new(src);
        if !in_scope(&path) {
            continue;
        }
        if status == "ambiguous" {
            let c = split_list(&cands.unwrap_or_default());
            push(
                &mut out,
                &path,
                line,
                "link-ambiguous",
                Severity::Warning,
                format!("[[{target}]] passt auf {} Notizen", c.len()),
                &format!("Pfad angeben, z. B. [[{}]]", c.first().map(|x| crate::model::strip_md(x)).unwrap_or("")),
            );
        } else {
            push(&mut out, &path, line, "link-dead", Severity::Error, format!("[[{target}]] zeigt ins Leere"), "Ziel anlegen oder Link korrigieren");
        }
    }
    // Tote Überschriftenanker (`heading_ok = 0` bei aufgelöster Zielnotiz; `links.status` bleibt `'ok'`).
    let mut st = v.db.conn.prepare_cached(
        "SELECT n.path, l.line, l.target, l.heading, d.path FROM links l
         JOIN notes n ON n.id = l.src LEFT JOIN notes d ON d.id = l.dst
         WHERE l.status = 'ok' AND l.heading_ok = 0
         ORDER BY n.path, l.line, l.id",
    )?;
    let rows = st.query_map(params![], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?))
    })?;
    for r in rows {
        let (src, line, target, heading, dst_path) = r?;
        let path = NotePath::new(src);
        if !in_scope(&path) {
            continue;
        }
        let h = heading.as_deref().unwrap_or("");
        let disp = if target.is_empty() { format!("#{h}") } else { format!("{target}#{h}") };
        let dst_name = dst_path.as_deref().map(crate::model::strip_md).unwrap_or(&target);
        push(
            &mut out,
            &path,
            line,
            "link-dead-heading",
            Severity::Warning,
            format!("[[{disp}]] verweist auf fehlenden Abschnitt `{h}`"),
            &format!("Überschrift in {dst_name} prüfen oder Anker korrigieren"),
        );
    }
    // Verdacht auf Geheimnisse: beim Sync erkannt, nur Zeile und Klasse gespeichert (§13.9).
    let mut st = v.db.conn.prepare_cached(
        "SELECT n.path, s.line, s.class FROM secrets s JOIN notes n ON n.id = s.note_id ORDER BY n.path, s.line",
    )?;
    let rows = st.query_map(params![], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?)))?;
    for r in rows {
        let (src, line, class) = r?;
        let path = NotePath::new(src);
        if in_scope(&path) {
            push(
                &mut out,
                &path,
                line,
                "secret-suspect",
                Severity::Warning,
                format!("mögliches Geheimnis (Klasse {class})"),
                "prüfen; echte Geheimnisse entfernen und den Schlüssel erneuern",
            );
        }
    }
    // Zwei Dateien mit gleichem Namen in verschiedener Unicode-Normalform (§15.5): indiziert ist
    // beständig die erste (Bytefolge), die zweite meldet dieser Befund.
    let coll: Option<String> = v.db.conn.query_row("SELECT value FROM meta WHERE key='name_collisions'", [], |r| r.get(0)).ok();
    for item in split_list(&coll.unwrap_or_default()) {
        let Some((kept, other)) = item.split_once('\t') else { continue };
        let path = NotePath::new(kept);
        if in_scope(&path) {
            push(
                &mut out,
                &path,
                0,
                "name-collision",
                Severity::Warning,
                format!("zweite Datei mit gleichem Namen in anderer Unicode-Form wird nicht indiziert: {other}"),
                "eine der beiden Dateien umbenennen oder zusammenführen",
            );
        }
    }

    // ---------------- Optionale tiefe Regeln (`--deep` / `--rule`) ----------------
    let has_rule = |code: &str| opts.rules.iter().any(|r| r.eq_ignore_ascii_case(code));
    let run_section_empty = opts.deep || has_rule("section-empty");
    let run_line_long = opts.deep || has_rule("line-long");
    let run_journal_link_dead = opts.deep || has_rule("journal-link-dead");
    let run_overview_policy = opts.deep || has_rule("overview-policy");
    let run_duplicates = opts.duplicates || has_rule("near-duplicate");

    if run_overview_policy {
        for (m, _) in &metas {
            if !in_scope(&m.path) || !m.path.is_overview() {
                continue;
            }
            let over_lines = m.lines > POLICY_OVERVIEW_LINES;
            let over_tokens = m.tokens > POLICY_OVERVIEW_TOKENS;
            if over_lines || over_tokens {
                let msg = match (over_lines, over_tokens) {
                    (true, true) => format!(
                        "Übersicht überschreitet Richtlinie ({} Zeilen > {POLICY_OVERVIEW_LINES}, ~{} Token > {POLICY_OVERVIEW_TOKENS})",
                        m.lines, m.tokens
                    ),
                    (true, false) => format!("Übersicht hat {} Zeilen (Richtlinie höchstens {POLICY_OVERVIEW_LINES})", m.lines),
                    (false, true) => format!("Übersicht hat ~{} Token (Richtlinie höchstens {POLICY_OVERVIEW_TOKENS})", m.tokens),
                    (false, false) => unreachable!(),
                };
                let line = if over_lines { POLICY_OVERVIEW_LINES + 1 } else { 1 };
                push(
                    &mut out,
                    &m.path,
                    line,
                    "overview-policy",
                    Severity::Warning,
                    msg,
                    "Details in Themennotizen auslagern (00 Overview.md kompakt halten)",
                );
            }
        }
    }

    if run_section_empty {
        let mut by_id: HashMap<i64, &NoteMeta> = HashMap::new();
        for (m, id) in &metas {
            if in_scope(&m.path) && m.note_type != NoteType::Journal {
                by_id.insert(*id, m);
            }
        }
        let mut st = v.db.conn.prepare_cached(
            "SELECT note_id, title, line_start, line_end, own_end, body FROM sections WHERE level >= 1 ORDER BY note_id, idx",
        )?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, u32>(2)?,
                r.get::<_, u32>(3)?,
                r.get::<_, u32>(4)?,
                r.get::<_, String>(5)?,
            ))
        })? {
            let (nid, title, line_start, line_end, own_end, body) = r?;
            if let Some(m) = by_id.get(&nid)
                && line_end == own_end
                && body.trim().is_empty()
            {
                push(
                    &mut out,
                    &m.path,
                    line_start,
                    "section-empty",
                    Severity::Info,
                    format!("Abschnitt `{title}` hat keinen Inhalt"),
                    "Abschnitt füllen oder leere Überschrift entfernen",
                );
            }
        }
    }

    if run_line_long {
        for (m, _) in &metas {
            if !in_scope(&m.path) || m.note_type == NoteType::Journal || (m.bytes as usize) <= MAX_DEEP_LINE_CHARS {
                continue;
            }
            let file = crate::query::fs_path(v, &m.path);
            let Ok(bytes) = std::fs::read(&file) else { continue };
            let (text, _, _) = crate::note::decode(&bytes);
            let sp = crate::frontmatter::split(&text);
            let body = &text[sp.body_offset..];
            let excluded = crate::markdown::code_and_table_ranges(body);
            let mut offset = 0usize;
            let mut ex_idx = 0usize;
            for (idx, raw_line) in body.split_inclusive('\n').enumerate() {
                let line = raw_line.trim_end_matches(['\n', '\r']);
                let line_start = offset;
                let line_end = line_start + line.len();
                offset += raw_line.len();
                while ex_idx < excluded.len() && excluded[ex_idx].1 <= line_start {
                    ex_idx += 1;
                }
                if ex_idx < excluded.len() && excluded[ex_idx].0 < line_end && excluded[ex_idx].1 > line_start {
                    continue;
                }
                let trimmed = line.trim();
                if trimmed.len() >= 2 && trimmed.starts_with('|') && trimmed.ends_with('|') {
                    continue;
                }
                let char_len = line.chars().count();
                if char_len > MAX_DEEP_LINE_CHARS {
                    let line_no = sp.body_line + idx as u32;
                    push(
                        &mut out,
                        &m.path,
                        line_no,
                        "line-long",
                        Severity::Info,
                        format!("Zeile hat {char_len} Zeichen (Grenze {MAX_DEEP_LINE_CHARS})"),
                        "lange Zeile in Absätze oder Listen aufteilen",
                    );
                }
            }
        }
    }

    if run_journal_link_dead {
        let mut by_key: BTreeSet<String> = BTreeSet::new();
        let mut by_stem: HashMap<String, Vec<String>> = HashMap::new();
        for (m, _) in &metas {
            let k = m.path.key();
            let stem = path_key(m.path.stem());
            by_key.insert(k.clone());
            by_stem.entry(stem).or_default().push(k);
        }
        let target_exists = |raw_target: &str| -> bool {
            let t = crate::links::normalize_target(raw_target);
            if t.is_empty() {
                return true;
            }
            if by_key.contains(&t) {
                return true;
            }
            let last = t.rsplit('/').next().unwrap_or(&t);
            let suffix = format!("/{t}");
            by_stem.get(last).is_some_and(|ks| !t.contains('/') || ks.iter().any(|k| k.ends_with(&suffix)))
        };
        for (m, _) in &metas {
            if m.note_type != NoteType::Journal || !in_scope(&m.path) {
                continue;
            }
            let file = crate::query::fs_path(v, &m.path);
            let Ok(bytes) = std::fs::read(&file) else { continue };
            let (text, _, _) = crate::note::decode(&bytes);
            for l in crate::links::parse_wikilinks(&text) {
                if !l.target.trim().is_empty() && !target_exists(&l.target) {
                    push(
                        &mut out,
                        &m.path,
                        l.line,
                        "journal-link-dead",
                        Severity::Warning,
                        format!("[[{}]] im Journal zeigt ins Leere", l.target),
                        "Zielnotiz prüfen oder Link im Journal korrigieren",
                    );
                }
            }
        }
    }

    if run_duplicates {
        let bodies = load_section_bodies(v)?;
        struct DupItem<'a> {
            meta: &'a NoteMeta,
            ttoks: BTreeSet<String>,
            fp: Option<u64>,
        }
        let mut by_proj: BTreeMap<&str, Vec<DupItem<'_>>> = BTreeMap::new();
        for (m, nid) in &metas {
            if m.note_type == NoteType::Journal || m.path.is_overview() || m.is_superseded() {
                continue;
            }
            let Some(proj) = m.project.as_deref() else { continue };
            let body_text = bodies.get(nid).map(String::as_str).unwrap_or("");
            by_proj.entry(proj).or_default().push(DupItem {
                meta: m,
                ttoks: title_tokens(&m.title),
                fp: simhash64(body_text),
            });
        }
        for items in by_proj.values_mut() {
            if items.len() < 2 {
                continue;
            }
            items.sort_by(|a, b| a.meta.path.without_ext().cmp(b.meta.path.without_ext()));
            for i in 0..items.len() {
                for j in (i + 1)..items.len() {
                    let (a, b) = (&items[i], &items[j]);
                    if !in_scope(&a.meta.path) && !in_scope(&b.meta.path) {
                        continue;
                    }
                    let jacc = title_jaccard(&a.ttoks, &b.ttoks);
                    let title_hit = jacc >= TITLE_JACCARD_MIN;
                    let sim_dist = match (a.fp, b.fp) {
                        (Some(fa), Some(fb)) => Some(hamming_distance(fa, fb)),
                        _ => None,
                    };
                    let body_hit = sim_dist.is_some_and(|d| d <= SIMHASH_MAX_HAMMING);
                    if title_hit || body_hit {
                        let mut reasons = Vec::new();
                        if title_hit {
                            reasons.push(format!("Titel-Jaccard {}%", (jacc * 100.0).round() as u32));
                        }
                        if body_hit && let Some(d) = sim_dist {
                            reasons.push(format!("SimHash-Abstand {d}"));
                        }
                        let target_path = if in_scope(&b.meta.path) { &b.meta.path } else { &a.meta.path };
                        let other_path = if in_scope(&b.meta.path) { &a.meta.path } else { &b.meta.path };
                        push(
                            &mut out,
                            target_path,
                            1,
                            "near-duplicate",
                            Severity::Warning,
                            format!("mögliche Dublette zu {} ({})", other_path.without_ext(), reasons.join(", ")),
                            "prüfen, ob die Notizen zusammengeführt oder eine per `wb flag --superseded` abgelöst werden sollte",
                        );
                    }
                }
            }
        }
    }

    if !opts.rules.is_empty() {
        out.retain(|f| opts.rules.iter().any(|r| r.eq_ignore_ascii_case(&f.code)));
    }
    if let Some(min_sev) = opts.min_severity {
        out.retain(|f| f.severity <= min_sev);
    }
    out.sort_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)).then(a.code.cmp(&b.code)).then(a.message.cmp(&b.message)));
    Ok(out)
}
