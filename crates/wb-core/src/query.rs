//! Abfragen über den Index: Notizen, Adressen, Projekte, Links, Journal, Kontext.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, Row, params};

use crate::error::{Error, Result};
use crate::fsutil::compare_key;
use crate::index::split_list;
use crate::markdown;
use crate::model::*;
use crate::text::fold;
use crate::vault::{Vault, split_address};

const META_BASE_COLS: &str = "n.path, n.title, n.ntype, n.type_raw, n.project, n.status, n.state, n.checked_on, n.summary, n.aliases,
  n.mtime_ns, n.size, n.lines, n.tokens,
  n.fm_problems, n.flagged_stale, n.flagged_reason, n.superseded_by, n.volatility, n.expires_on,
  n.pinned, n.source_url, n.published_on, n.project_status, n.id";

fn row_meta_base(r: &Row) -> rusqlite::Result<(NoteMeta, i64)> {
    let ntype: String = r.get(2)?;
    let note_type = NoteType::parse(&ntype).unwrap_or(NoteType::Other);
    let fm: String = r.get(14)?;
    let frontmatter_problems: Vec<String> = split_list(&fm)
        .into_iter()
        .filter(|p| note_type != NoteType::Journal || !p.starts_with("fm-missing"))
        .collect();
    let pinned: i64 = r.get(20)?;
    let proj_status: Option<String> = r.get(23)?;
    Ok((
        NoteMeta {
            path: NotePath::new(r.get::<_, String>(0)?),
            title: r.get(1)?,
            note_type,
            type_raw: r.get(3)?,
            project: r.get(4)?,
            status: r.get(5)?,
            state: r.get(6)?,
            checked_on: r.get(7)?,
            summary: r.get(8)?,
            aliases: split_list(&r.get::<_, String>(9)?),
            mtime: r.get::<_, i64>(10)? / 1_000_000_000,
            bytes: r.get::<_, i64>(11)? as u64,
            lines: r.get(12)?,
            tokens: r.get(13)?,
            links_out: 0,
            links_in: 0,
            frontmatter_problems,
            flagged_stale: r.get(15)?,
            flagged_reason: r.get(16)?,
            superseded_by: r.get(17)?,
            volatility: r.get(18)?,
            expires_on: r.get(19)?,
            pinned: pinned != 0,
            tags: Vec::new(),
            source_url: r.get(21)?,
            published_on: r.get(22)?,
            project_status: proj_status.as_deref().and_then(NoteStatus::parse),
        },
        r.get(24)?,
    ))
}

pub(crate) fn all_meta(v: &Vault) -> Result<Vec<(NoteMeta, i64)>> {
    let sql = format!("SELECT {META_BASE_COLS} FROM notes n ORDER BY n.path");
    let mut st = v.db.conn.prepare_cached(&sql)?;
    let mut metas: Vec<(NoteMeta, i64)> = st.query_map([], row_meta_base)?.collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out_counts: HashMap<i64, u32> = HashMap::new();
    {
        let mut ost = v.db.conn.prepare_cached("SELECT src, count(*) FROM links GROUP BY src")?;
        for r in ost.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?)))? {
            let (nid, cnt) = r?;
            out_counts.insert(nid, cnt);
        }
    }
    let mut in_counts: HashMap<i64, u32> = HashMap::new();
    {
        let mut ist = v.db.conn.prepare_cached(
            "SELECT dst, count(DISTINCT src) FROM links WHERE dst IS NOT NULL AND src <> dst GROUP BY dst",
        )?;
        for r in ist.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?)))? {
            let (nid, cnt) = r?;
            in_counts.insert(nid, cnt);
        }
    }
    let mut by_note: HashMap<i64, Vec<String>> = HashMap::new();
    {
        let mut tst = v.db.conn.prepare_cached("SELECT note_id, tag FROM note_tags ORDER BY note_id, rowid")?;
        for r in tst.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
            let (nid, tag) = r?;
            by_note.entry(nid).or_default().push(tag);
        }
    }
    for (m, id) in &mut metas {
        if let Some(&c) = out_counts.get(id) {
            m.links_out = c;
        }
        if let Some(&c) = in_counts.get(id) {
            m.links_in = c;
        }
        if let Some(tags) = by_note.remove(id) {
            m.tags = tags;
        }
    }
    Ok(metas)
}

fn eq_name(a: &str, b: &str) -> bool {
    fold(a) == fold(b)
}

pub(crate) fn notes(v: &Vault, f: &NoteFilter) -> Result<Vec<NoteMeta>> {
    let prefix = f.prefix.as_deref().map(|p| p.replace('\\', "/").to_lowercase());
    Ok(all_meta(v)?
        .into_iter()
        .map(|x| x.0)
        .filter(|m| f.include_journal || m.note_type != NoteType::Journal)
        .filter(|m| f.note_type.is_none_or(|t| t == m.note_type))
        .filter(|m| f.project.as_deref().is_none_or(|p| m.project.as_deref().is_some_and(|mp| eq_name(mp, p))))
        .filter(|m| prefix.as_deref().is_none_or(|p| m.path.as_str().to_lowercase().starts_with(p)))
        .collect())
}

pub(crate) fn meta(v: &Vault, path: &NotePath) -> Result<NoteMeta> {
    let sql = format!("SELECT {META_BASE_COLS} FROM notes n WHERE n.path = ?1");
    let mut st = v.db.conn.prepare_cached(&sql)?;
    let Some((mut m, id)) = st.query_row(params![path.as_str()], row_meta_base).optional()? else {
        return Err(Error::NotFound { what: "Notiz", query: path.to_string(), suggestions: Vec::new() });
    };
    m.links_out = v.db.conn.query_row("SELECT count(*) FROM links WHERE src = ?1", params![id], |r| r.get(0))?;
    m.links_in = v.db.conn.query_row("SELECT count(DISTINCT src) FROM links WHERE dst = ?1 AND src <> ?1", params![id], |r| r.get(0))?;
    let mut tst = v.db.conn.prepare_cached("SELECT tag FROM note_tags WHERE note_id = ?1 ORDER BY rowid")?;
    m.tags = tst.query_map(params![id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(m)
}

pub(crate) fn note_id(v: &Vault, path: &NotePath) -> Result<i64> {
    v.db.conn
        .query_row("SELECT id FROM notes WHERE path = ?1", params![path.as_str()], |r| r.get(0))
        .optional()?
        .ok_or_else(|| Error::NotFound { what: "Notiz", query: path.to_string(), suggestions: Vec::new() })
}

/// Adresse mit Abschnitt auflösen. Enthält sie `#`, gilt zuerst der längste Teil vor einem `#`,
/// der genau als Pfad existiert (Dateiname mit `#`), sonst die Trennung am ersten `#` (§15.5).
pub(crate) fn resolve_address(v: &Vault, address: &str) -> Result<(NotePath, Option<String>)> {
    let a = address.trim();
    let a = a.strip_prefix("[[").and_then(|x| x.strip_suffix("]]")).unwrap_or(a);
    let a = a.split('|').next().unwrap_or(a);
    if a.contains('#') {
        let mut cuts: Vec<usize> = a.match_indices('#').map(|(i, _)| i).collect();
        cuts.push(a.len());
        for &i in cuts.iter().rev() {
            let (name, rest) = (&a[..i], a.get(i + 1..).unwrap_or(""));
            if name.is_empty() {
                continue;
            }
            if let Some(p) = exact_path(v, name)? {
                return Ok((p, Some(rest.to_string()).filter(|s| !s.is_empty())));
            }
        }
    }
    let (_, sec) = split_address(a);
    Ok((resolve(v, a)?, sec.map(str::to_string)))
}

/// Notiz genau unter diesem Pfad (Groß/Klein und Normalform egal) oder mit eindeutigem
/// Pfadschluss bzw. Dateinamen; ohne unscharfes Raten.
fn exact_path(v: &Vault, raw: &str) -> Result<Option<NotePath>> {
    let a = raw.trim().trim_matches('"').replace('\\', "/");
    let key = path_key(&a);
    if key.is_empty() {
        return Ok(None);
    }
    let p: Option<String> =
        v.db.conn.query_row("SELECT path FROM notes WHERE path_key = ?1 ORDER BY path LIMIT 1", params![key], |r| r.get(0)).optional()?;
    if p.is_some() {
        return Ok(p.map(NotePath::new));
    }
    // Eindeutiger Pfadschluss oder Dateiname (`C# Grundlagen` ohne Ordner), nichts Unscharfes.
    let mut st = v.db.conn.prepare_cached("SELECT path, path_key, stem_key FROM notes ORDER BY path")?;
    let all: Vec<(String, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let suffix = format!("/{key}");
    let by_suffix: Vec<&String> = all.iter().filter(|x| x.1.ends_with(&suffix)).map(|x| &x.0).collect();
    if by_suffix.len() == 1 {
        return Ok(Some(NotePath::new(by_suffix[0])));
    }
    if by_suffix.is_empty() && !key.contains('/') {
        let by_stem: Vec<&String> = all.iter().filter(|x| x.2 == key).map(|x| &x.0).collect();
        if by_stem.len() == 1 {
            return Ok(Some(NotePath::new(by_stem[0])));
        }
    }
    Ok(None)
}

pub(crate) fn resolve(v: &Vault, address: &str) -> Result<NotePath> {
    let (raw, _) = split_address(address);
    let mut a = raw.trim().trim_matches('"').replace('\\', "/");
    // Absoluter Pfad im Vault → relativ
    let root_key = compare_key(&v.root);
    // Laufwerksbuchstabe (Windows) oder ein auf dem System absoluter Pfad (`/…` unter Linux und macOS).
    if (a.len() > 2 && a.as_bytes()[1] == b':') || std::path::Path::new(&a).is_absolute() {
        let ak = compare_key(std::path::Path::new(&a));
        if let Some(rest) = ak.strip_prefix(&format!("{root_key}/")) {
            a = rest.to_string();
        }
    }
    let key = path_key(&a);
    if key.is_empty() {
        return Err(Error::usage("leere Notizadresse"));
    }
    let conn = &v.db.conn;
    let exact: Option<String> =
        conn.query_row("SELECT path FROM notes WHERE path_key = ?1 ORDER BY path LIMIT 1", params![key], |r| r.get(0)).optional()?;
    if let Some(p) = exact {
        return Ok(NotePath::new(p));
    }
    let all: Vec<(String, String, String, String)> = {
        let mut st = conn.prepare_cached("SELECT path, path_key, stem_key, title FROM notes ORDER BY path")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?
    };
    let pick = |c: Vec<&String>, how: &str| -> Option<Result<NotePath>> {
        match c.len() {
            0 => None,
            1 => Some(Ok(NotePath::new(c[0]))),
            _ => {
                let _ = how;
                Some(Err(Error::Ambiguous {
                    what: "Notiz",
                    query: raw.to_string(),
                    candidates: c.iter().map(|p| crate::model::strip_md(p).to_string()).collect(),
                }))
            }
        }
    };
    let suffix = format!("/{key}");
    if let Some(r) = pick(all.iter().filter(|x| x.1.ends_with(&suffix)).map(|x| &x.0).collect(), "suffix") {
        return r;
    }
    if !key.contains('/')
        && let Some(r) = pick(all.iter().filter(|x| x.2 == key).map(|x| &x.0).collect(), "stem") {
            return r;
        }
    let fkey = fold(&key);
    if let Some(r) = pick(all.iter().filter(|x| fold(&x.3) == fkey).map(|x| &x.0).collect(), "title") {
        return r;
    }
    if let Some(r) = pick(all.iter().filter(|x| fold(&x.1) == fkey).map(|x| &x.0).collect(), "folded") {
        return r;
    }
    let contains: Vec<&String> = all.iter().filter(|x| fold(&x.1).contains(&fkey)).map(|x| &x.0).collect();
    if contains.len() == 1 {
        return Ok(NotePath::new(contains[0]));
    }
    Err(Error::NotFound {
        what: "Notiz",
        query: raw.to_string(),
        suggestions: contains.iter().take(5).map(|p| crate::model::strip_md(p).to_string()).collect(),
    })
}

fn resolve_exact_raw(
    v: &Vault,
    all: &[(String, String, String)],
    root_key: &str,
    raw: &str,
) -> Result<Option<NotePath>> {
    let mut s = raw.trim().trim_matches('"').replace('\\', "/");
    if (s.len() > 2 && s.as_bytes()[1] == b':') || std::path::Path::new(&s).is_absolute() {
        let ak = compare_key(std::path::Path::new(&s));
        if let Some(rest) = ak.strip_prefix(&format!("{root_key}/")) {
            s = rest.to_string();
        }
    }
    let key = path_key(&s);
    if key.is_empty() {
        return Err(Error::usage("leere Notizadresse"));
    }
    let fkey = fold(&key);
    let pick = |c: Vec<&String>| -> Option<Result<NotePath>> {
        match c.len() {
            0 => None,
            1 => Some(Ok(NotePath::new(c[0]))),
            _ => Some(Err(Error::Ambiguous {
                what: "Notiz",
                query: raw.to_string(),
                candidates: c.iter().map(|p| crate::model::strip_md(p).to_string()).collect(),
            })),
        }
    };
    let bare = !key.contains('/');
    // Erst genau, dann gefaltet (Groß/Klein, Umlaute).
    for folded in [false, true] {
        let hit = |path_key: &String, stem_key: &String| {
            if folded {
                fold(path_key) == fkey || (bare && fold(stem_key) == fkey)
            } else {
                *path_key == key || (bare && *stem_key == key)
            }
        };
        if let Some(r) = pick(all.iter().filter(|x| hit(&x.1, &x.2)).map(|x| &x.0).collect()) {
            return r.map(Some);
        }
    }
    let _ = v;
    Ok(None)
}

/// Genaue Adresse für Schreibbefehle (§19.3): voller Pfad (ab Vault-Wurzel, mit oder ohne `.md`)
/// oder voller Dateiname, Groß/Klein, Normalform und Umlaut-Umschrift egal; nie ein Namensanfang,
/// ein Pfadschluss oder ein Titel. Ein `#Abschnitt` am Ende wird ignoriert. Findet die unscharfe
/// Auflösung eine Notiz, steht sie als Vorschlag im Fehler.
pub(crate) fn resolve_exact(v: &Vault, address: &str) -> Result<NotePath> {
    let a = address.trim();
    let a = a.strip_prefix("[[").and_then(|x| x.strip_suffix("]]")).unwrap_or(a);
    let a = a.split('|').next().unwrap_or(a);
    // Erst die ganze Eingabe (Dateiname mit `#`), dann ohne `#Abschnitt`.
    let mut tries = vec![a];
    let (cut, _) = split_address(a);
    if cut != a {
        tries.push(cut);
    }
    let all: Vec<(String, String, String)> = {
        let mut st = v.db.conn.prepare_cached("SELECT path, path_key, stem_key FROM notes ORDER BY path")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
    };
    let root_key = compare_key(&v.root);
    for raw in tries {
        if let Some(found) = resolve_exact_raw(v, &all, &root_key, raw)? {
            return Ok(found);
        }
    }
    let suggestions = match resolve(v, address) {
        Ok(p) => vec![format!("\"{}\"", p.without_ext())],
        Err(Error::Ambiguous { candidates, .. }) => candidates.into_iter().take(8).map(|c| format!("\"{c}\"")).collect(),
        Err(Error::NotFound { suggestions, .. }) => suggestions.into_iter().map(|c| format!("\"{c}\"")).collect(),
        Err(e) => return Err(e),
    };
    Err(Error::NotFound { what: "Notiz (genaue Adresse: voller Pfad oder voller Name)", query: address.trim().to_string(), suggestions })
}

/// Wie [`resolve_exact`], trennt aber optionales `#Abschnitt` ab (Dateinamen mit `#` bleiben intakt).
pub(crate) fn resolve_exact_address(v: &Vault, address: &str) -> Result<(NotePath, Option<String>)> {
    let a = address.trim();
    let a = a.strip_prefix("[[").and_then(|x| x.strip_suffix("]]")).unwrap_or(a);
    let a = a.split('|').next().unwrap_or(a);
    let all: Vec<(String, String, String)> = {
        let mut st = v.db.conn.prepare_cached("SELECT path, path_key, stem_key FROM notes ORDER BY path")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
    };
    let root_key = compare_key(&v.root);
    if a.contains('#') {
        let mut cuts: Vec<usize> = a.match_indices('#').map(|(i, _)| i).collect();
        cuts.push(a.len());
        for &i in cuts.iter().rev() {
            let (name, rest) = (&a[..i], a.get(i + 1..).unwrap_or(""));
            if name.trim().is_empty() {
                continue;
            }
            if let Some(p) = resolve_exact_raw(v, &all, &root_key, name)? {
                return Ok((p, Some(rest.trim().to_string()).filter(|s| !s.is_empty())));
            }
        }
    }
    let (note_part, sec) = split_address(a);
    let p = resolve_exact(v, note_part)?;
    Ok((p, sec.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())))
}

pub(crate) fn fs_path(v: &Vault, p: &NotePath) -> PathBuf {
    let rel: Option<String> =
        v.db.conn.query_row("SELECT fs_path FROM notes WHERE path = ?1", params![p.as_str()], |r| r.get(0)).optional().ok().flatten();
    v.root.join(rel.unwrap_or_else(|| p.as_str().to_string()))
}

/// Datei lesen; eine nicht-leere Datei mit gesetzter Änderungszeit (≥ 2 s) oder passendem
/// Index-Hash gilt sofort (kein Polling unter `--no-sync`). Leere oder frisch veränderte Dateien
/// warten kurz, bis sie sich setzen ([`crate::fsutil::read_settled`]).
fn read_settled(v: &Vault, path: &NotePath, file: &Path) -> std::io::Result<Vec<u8>> {
    let indexed: Option<(i64, Vec<u8>)> = v
        .db
        .conn
        .query_row("SELECT size, hash FROM notes WHERE path = ?1", params![path.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .ok()
        .flatten();
    let mtime_ns = std::fs::metadata(file)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64);
    let now_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    let settled_on_disk = mtime_ns.is_some_and(|m| now_ns.saturating_sub(m) >= 2_000_000_000);
    crate::fsutil::read_settled(file, |b| {
        if b.is_empty() {
            return indexed.as_ref().is_some_and(|(sz, _)| *sz == 0);
        }
        if settled_on_disk {
            return true;
        }
        indexed.as_ref().is_some_and(|(_, h)| h.as_slice() == blake3::hash(b).as_bytes().as_slice())
    })
}

pub(crate) fn note(v: &Vault, path: &NotePath) -> Result<Note> {
    let file = fs_path(v, path);
    let bytes = read_settled(v, path, &file).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::NotFound { what: "Notizdatei", query: path.to_string(), suggestions: Vec::new() }
        } else {
            Error::io(&file, e)
        }
    })?;
    let parsed = crate::note::parse_note(path, &bytes);
    let (text, _, _) = crate::note::decode(&bytes);
    let meta = match meta(v, path) {
        Ok(m) => m,
        Err(_) => NoteMeta {
            path: path.clone(),
            title: parsed.title.clone(),
            note_type: parsed.note_type,
            type_raw: parsed.type_raw.clone(),
            project: path.project().map(str::to_string),
            status: parsed.status.clone(),
            state: parsed.state.clone(),
            checked_on: parsed.checked_on.clone(),
            summary: parsed.summary.clone(),
            aliases: parsed.aliases.clone(),
            mtime: 0,
            bytes: parsed.bytes,
            lines: parsed.lines,
            tokens: parsed.tokens,
            links_out: parsed.links.len() as u32,
            links_in: 0,
            frontmatter_problems: if parsed.note_type == NoteType::Journal && matches!(parsed.frontmatter, crate::FrontmatterState::Missing) {
                Vec::new()
            } else {
                parsed.frontmatter.problem_codes()
            },
            flagged_stale: parsed.flagged_stale.clone(),
            flagged_reason: parsed.flagged_reason.clone(),
            superseded_by: parsed.superseded_by.clone(),
            volatility: parsed.volatility.clone(),
            expires_on: parsed.expires_on.clone(),
            pinned: parsed.pinned,
            tags: parsed.tags.clone(),
            source_url: parsed.source_url.clone(),
            published_on: parsed.published_on.clone(),
            project_status: None,
        },
    };
    Ok(Note { meta, frontmatter: parsed.frontmatter, sections: parsed.sections, text })
}

pub(crate) fn find_section<'a>(note: &'a Note, spec: &str) -> Result<&'a Section> {
    let s = spec.trim();
    let nf = || Error::NotFound {
        what: "Abschnitt",
        query: format!("{}#{s}", note.meta.path.without_ext()),
        suggestions: note.sections.iter().filter(|x| !x.title.is_empty()).take(12).map(|x| x.title.clone()).collect(),
    };
    if let Some(n) = s.strip_prefix(['L', 'l']).map(|r| r.split('-').next().unwrap_or(r)).and_then(|r| r.parse::<u32>().ok()) {
        // Abschnitt, der an der Zeile beginnt, sonst der innerste, der sie enthält
        if let Some(x) = note.sections.iter().find(|x| x.line_start == n) {
            return Ok(x);
        }
        return note
            .sections
            .iter()
            .filter(|x| x.line_start <= n && n <= x.line_end)
            .max_by_key(|x| (x.level, x.line_start))
            .ok_or_else(nf);
    }
    if let Ok(i) = s.parse::<usize>() {
        return note.sections.iter().find(|x| x.index as usize == i).ok_or_else(nf);
    }
    let f = fold(s);
    if f.is_empty() {
        return Err(nf());
    }
    let ft = |x: &Section| fold(&x.title);
    note.sections
        .iter()
        .find(|x| ft(x) == f)
        .or_else(|| note.sections.iter().find(|x| ft(x).starts_with(&f)))
        .or_else(|| note.sections.iter().find(|x| ft(x).contains(&f)))
        .ok_or_else(nf)
}

// ---------- Datum ----------

/// Tage seit 1970-01-01 für ein gültiges ISO-8601-Datum `JJJJ-MM-TT`.
/// Lehnt falsche Trenner, Zusätze (`2026-11-09xyz`) und unmögliche Tage (`2026-02-31`, `2026-04-31`) ab.
pub fn days_from_date(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    if !b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()) {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&m) {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0);
    let max_day = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if leap { 29 } else { 28 },
        _ => return None,
    };
    if d < 1 || d > max_day {
        return None;
    }
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe - 719468)
}

pub(crate) fn date_from_days(z: i64) -> String {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Datum der Änderungszeit (UTC).
pub fn date_of_mtime(secs: i64) -> String {
    date_from_days(secs.div_euclid(86400))
}

/// Parst ein ISO-Datum (`JJJJ-MM-TT`) oder eine relative Angabe (`24h`, `7d`, `2w`, `1m`,
/// `today`/`heute`, `yesterday`/`gestern`) bezogen auf `today` (`JJJJ-MM-TT`) in ein ISO-Datum `JJJJ-MM-TT`.
pub fn parse_date_or_relative(spec: &str, today: &str) -> Result<String> {
    let trimmed = spec.trim();
    if days_from_date(trimmed).is_some() {
        return Ok(trimmed.to_string());
    }
    let today_days = days_from_date(today).ok_or_else(|| Error::Usage {
        message: format!("ungültiges Bezugsdatum: {today}"),
        hint: Some("JJJJ-MM-TT angeben".into()),
    })?;
    let lower = trimmed.to_ascii_lowercase();
    let bad = || Error::Usage {
        message: format!("ungültiges Datum oder Zeitspanne: {trimmed}"),
        hint: Some("JJJJ-MM-TT oder relativ wie 24h, 7d, 2w, 1m, today, yesterday angeben".into()),
    };
    match lower.as_str() {
        "today" | "heute" => return Ok(date_from_days(today_days)),
        "yesterday" | "gestern" => return Ok(date_from_days(today_days - 1)),
        _ => {}
    }
    if lower.len() >= 2 && lower.is_ascii() {
        let (num_s, unit) = lower.split_at(lower.len() - 1);
        if !num_s.is_empty()
            && num_s.bytes().all(|b| b.is_ascii_digit())
            && let Ok(n) = num_s.parse::<i64>()
        {
            let delta = match unit {
                "h" if n <= 36_500 * 24 => Some((n as u64).div_ceil(24) as i64),
                "d" if n <= 36_500 => Some(n),
                "w" if n <= 36_500 => n.checked_mul(7),
                "m" if n <= 36_500 => n.checked_mul(30),
                _ => None,
            };
            if let Some(d) = delta {
                return Ok(date_from_days(today_days - d));
            }
        }
    }
    Err(bad())
}

/// Löst einen Projektnamen oder eindeutigen Präfix gegen den Index auf (mit OSA-Vorschlägen bei Miss).
pub(crate) fn resolve_project_name(conn: &rusqlite::Connection, want: &str, include_journal: bool) -> Result<String> {
    let trimmed = want.trim();
    if trimmed.is_empty() {
        return Err(Error::usage("leerer Projektname"));
    }
    let f = fold(trimmed);
    let norm = |s: &str| s.replace(['_', '-', ' '], "");
    let fnorm = norm(&f);

    let mut project_set: BTreeSet<String> = BTreeSet::new();
    {
        let mut st = conn.prepare_cached("SELECT DISTINCT project FROM notes WHERE project IS NOT NULL ORDER BY project")?;
        for r in st.query_map([], |r| r.get::<_, String>(0))? {
            project_set.insert(r?);
        }
    }
    if include_journal {
        let mut st = conn.prepare_cached("SELECT DISTINCT project FROM journal WHERE project IS NOT NULL ORDER BY project")?;
        for r in st.query_map([], |r| r.get::<_, String>(0))? {
            let p = r?;
            if !project_set.iter().any(|existing| eq_name(existing, &p)) {
                project_set.insert(p);
            }
        }
    }
    let projects: Vec<String> = project_set.into_iter().collect();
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
    // Alias oder Titel der Projektübersicht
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
    let fc = crate::text::fold_clean(trimmed);
    let max_d = (fc.chars().count() / 2).clamp(2, 5);
    let mut ranked: Vec<(usize, String)> = projects
        .iter()
        .filter_map(|p| {
            let pc = crate::text::fold_clean(p);
            let d = crate::text::osa_distance(&fc, &pc, max_d)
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

fn monday_of(days: i64) -> i64 {
    // 1970-01-01 war ein Donnerstag
    days - (days + 3).rem_euclid(7)
}

// ---------- Projekte ----------

pub(crate) fn section_kind_masks(v: &Vault, project: &str) -> Result<HashMap<String, u8>> {
    let mut matching_projects: Vec<String> = Vec::new();
    {
        let mut st = v.db.conn.prepare_cached("SELECT DISTINCT project FROM notes WHERE project IS NOT NULL")?;
        for r in st.query_map([], |r| r.get::<_, String>(0))? {
            let p = r?;
            if eq_name(&p, project) {
                matching_projects.push(p);
            }
        }
    }
    let mut masks: HashMap<String, u8> = HashMap::new();
    let mut st = v.db.conn.prepare_cached(
        "SELECT n.path, s.kind FROM sections s JOIN notes n ON n.id = s.note_id WHERE n.project = ?1 AND s.kind <> 'other'",
    )?;
    for proj in matching_projects {
        for r in st.query_map(params![proj], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (p, k) = r?;
            if let Some(sk) = SectionKind::parse(&k) {
                *masks.entry(p).or_default() |= sk.bit();
            }
        }
    }
    Ok(masks)
}

pub(crate) fn projects_as_of(v: &Vault, today: Option<&str>) -> Result<Vec<ProjectInfo>> {
    let metas = all_meta(v)?;
    let findings = crate::check::all_findings_as_of(v, today)?;
    let conn = &v.db.conn;
    let mut open_items: BTreeMap<String, u32> = BTreeMap::new();
    {
        let mut st = conn.prepare_cached(
            "SELECT n.project, sum(s.list_items) FROM sections s JOIN notes n ON n.id = s.note_id
             WHERE s.kind = 'open' AND n.project IS NOT NULL
               AND n.ntype = 'overview' AND (n.status IS NULL OR lower(n.status) = 'active')
             GROUP BY n.project",
        )?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
            let (p, c) = r?;
            open_items.insert(p, c as u32);
        }
    }
    // Aktivität: Journalzeilen je Projekt und Woche, die letzten 12 Wochen bis zum jüngsten Eintrag.
    let mut weekly: BTreeMap<String, BTreeMap<i64, u32>> = BTreeMap::new();
    let mut max_day = None::<i64>;
    {
        let mut st = conn.prepare_cached("SELECT project, date, count(*) FROM journal WHERE project IS NOT NULL GROUP BY project, date")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))? {
            let (p, d, c) = r?;
            if let Some(days) = days_from_date(&d) {
                max_day = Some(max_day.map_or(days, |m: i64| m.max(days)));
                *weekly.entry(fold(&p)).or_default().entry(monday_of(days)).or_default() += c as u32;
            }
        }
    }
    let weeks: Vec<i64> = match max_day {
        Some(m) => (0..12).rev().map(|i| monday_of(m) - 7 * i).collect(),
        None => Vec::new(),
    };
    let mut by_project: BTreeMap<String, Vec<&NoteMeta>> = BTreeMap::new();
    for (m, _) in &metas {
        if let Some(p) = &m.project {
            by_project.entry(p.clone()).or_default().push(m);
        }
    }
    let mut out = Vec::new();
    for (name, notes) in by_project {
        let overview = notes.iter().find(|m| m.note_type == NoteType::Overview && m.path.is_overview()).or_else(|| {
            notes.iter().find(|m| m.note_type == NoteType::Overview)
        });
        let (paths, inferred) = match overview {
            Some(o) => project_paths(v, &o.path)?,
            None => (Vec::new(), false),
        };
        let mut f: BTreeMap<String, u32> = BTreeMap::new();
        for x in findings.iter().filter(|x| x.path.project() == Some(name.as_str())) {
            *f.entry(x.code.clone()).or_default() += 1;
        }
        let wk = weekly.get(&fold(&name));
        out.push(ProjectInfo {
            overview: overview.map(|o| o.path.clone()),
            notes: notes.len() as u32,
            bytes: notes.iter().map(|m| m.bytes).sum(),
            tokens: notes.iter().map(|m| m.tokens as u64).sum(),
            last_modified: notes.iter().map(|m| m.mtime).max().unwrap_or(0),
            last_checked: notes.iter().filter_map(|m| m.checked_on.clone()).max(),
            status: overview.and_then(|o| o.status.clone()),
            open_items: open_items.get(&name).copied().unwrap_or(0),
            findings: f,
            activity: weeks
                .iter()
                .map(|w| WeekActivity { week: date_from_days(*w), count: wk.and_then(|m| m.get(w)).copied().unwrap_or(0) })
                .collect(),
            paths,
            paths_inferred: inferred,
            name,
        });
    }
    Ok(out)
}

/// Projektwurzeln einer Übersicht: Frontmatter `paths`, sonst aus dem Text abgeleitet.
pub(crate) fn project_paths(v: &Vault, overview: &NotePath) -> Result<(Vec<String>, bool)> {
    let (p, i): (String, String) = v.db.conn.query_row(
        "SELECT paths, inferred_paths FROM notes WHERE path = ?1",
        params![overview.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let strong: Vec<String> = split_list(&p).iter().filter_map(|x| crate::note::normalize_disk_path(x)).collect();
    if !strong.is_empty() {
        return Ok((strong, false));
    }
    Ok((split_list(&i), true))
}

// ---------- Links ----------

pub(crate) fn links(v: &Vault, path: &NotePath) -> Result<NoteLinks> {
    let id = note_id(v, path)?;
    let conn = &v.db.conn;
    let status = |s: &str, dst: Option<String>, cands: Option<String>| match s {
        "ok" => LinkStatus::Ok(NotePath::new(dst.unwrap_or_default())),
        "ambiguous" => LinkStatus::Ambiguous(split_list(&cands.unwrap_or_default()).into_iter().map(NotePath::new).collect()),
        _ => LinkStatus::Dead,
    };
    let mut out = NoteLinks::default();
    {
        let mut st = conn.prepare_cached(
            "SELECT l.line, l.target, l.heading, l.alias, l.status, d.path, l.candidates FROM links l
             LEFT JOIN notes d ON d.id = l.dst WHERE l.src = ?1 ORDER BY l.line, l.id",
        )?;
        for r in st.query_map(params![id], |r| {
            Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?, r.get::<_, String>(4)?, r.get(5)?, r.get(6)?))
        })? {
            let (line, target, heading, alias, s, dst, c) = r?;
            out.outgoing.push(LinkInfo { source: path.clone(), line, target, heading, alias, status: status(&s, dst, c) });
        }
    }
    {
        let mut st = conn.prepare_cached(
            "SELECT s.path, l.line, l.target, l.heading, l.alias FROM links l JOIN notes s ON s.id = l.src
             WHERE l.dst = ?1 AND l.src <> ?1 ORDER BY s.path, l.line, l.id",
        )?;
        for r in st.query_map(params![id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?, r.get(3)?, r.get(4)?))
        })? {
            let (src, line, target, heading, alias) = r?;
            out.incoming.push(LinkInfo {
                source: NotePath::new(src),
                line,
                target,
                heading,
                alias,
                status: LinkStatus::Ok(path.clone()),
            });
        }
    }
    Ok(out)
}

/// Alle ausgehenden Links des Vaults in einer Abfrage, nach Quelle, Zeile sortiert.
pub(crate) fn all_links(v: &Vault) -> Result<Vec<LinkInfo>> {
    let mut st = v.db.conn.prepare_cached(
        "SELECT s.path, l.line, l.target, l.heading, l.alias, l.status, d.path, l.candidates FROM links l
         JOIN notes s ON s.id = l.src LEFT JOIN notes d ON d.id = l.dst ORDER BY s.path, l.line, l.id",
    )?;
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, u32>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<String>>(7)?,
        ))
    })?;
    let mut out = Vec::new();
    for r in rows {
        let (src, line, target, heading, alias, s, dst, cands) = r?;
        let status = match s.as_str() {
            "ok" => LinkStatus::Ok(NotePath::new(dst.unwrap_or_default())),
            "ambiguous" => LinkStatus::Ambiguous(split_list(&cands.unwrap_or_default()).into_iter().map(NotePath::new).collect()),
            _ => LinkStatus::Dead,
        };
        out.push(LinkInfo { source: NotePath::new(src), line, target, heading, alias, status });
    }
    Ok(out)
}

/// Fehlerhafte, mehrdeutige oder ankerlose ausgehende Links einer Notiz (`dead`, `ambiguous`,
/// oder `status = 'ok' AND heading_ok = 0`), sortiert nach `(line, id)`.
pub(crate) fn dead_links_for_note(v: &Vault, path: &NotePath) -> Result<Vec<DeadLinkInfo>> {
    let id = note_id(v, path)?;
    let mut st = v.db.conn.prepare_cached(
        "SELECT l.line, l.target, l.heading, l.alias, l.status, d.path, l.candidates, l.heading_ok,
                COALESCE(s.breadcrumb, ''), l.context, l.syntax
         FROM links l
         LEFT JOIN notes d ON d.id = l.dst
         LEFT JOIN sections s ON s.id = l.src_section_id
         WHERE l.src = ?1 AND (l.status <> 'ok' OR l.heading_ok = 0)
         ORDER BY l.line, l.id",
    )?;
    let rows = st.query_map(params![id], |r| {
        Ok((
            r.get::<_, u32>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, i64>(7)? != 0,
            r.get::<_, String>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, String>(10)?,
        ))
    })?;
    let mut out = Vec::new();
    for r in rows {
        let (line, target, heading, alias, s, dst, cands, heading_ok, breadcrumb, context, syntax_s) = r?;
        let status = match s.as_str() {
            "ok" => LinkStatus::Ok(NotePath::new(dst.unwrap_or_default())),
            "ambiguous" => LinkStatus::Ambiguous(split_list(&cands.unwrap_or_default()).into_iter().map(NotePath::new).collect()),
            _ => LinkStatus::Dead,
        };
        out.push(DeadLinkInfo {
            source: path.clone(),
            line,
            target,
            heading,
            alias,
            status,
            heading_ok,
            breadcrumb,
            context: context.trim().to_string(),
            syntax: LinkSyntax::parse(&syntax_s),
        });
    }
    Ok(out)
}

// ---------- Zeitliche Übersicht & Notizliste ----------

fn matches_folded_query(haystack: &str, needle_words: &[String]) -> bool {
    if needle_words.is_empty() {
        return true;
    }
    let f = fold(haystack);
    needle_words.iter().all(|w| f.contains(w.as_str()))
}

pub(crate) fn recent_activity(v: &Vault, f: &RecentFilter) -> Result<RecentResult> {
    if f.journal_only && f.notes_only {
        return Err(Error::Usage {
            message: "--journal-only und --notes-only schließen sich gegenseitig aus".into(),
            hint: Some("nur eine der beiden Optionen oder keine angeben".into()),
        });
    }
    if let Some(s) = &f.since
        && days_from_date(s).is_none()
    {
        return Err(Error::Usage {
            message: format!("ungültiges Datum in --since: {s}"),
            hint: Some("JJJJ-MM-TT oder relativ wie 7d, 2w, 1m angeben".into()),
        });
    }
    if let Some(u) = &f.until
        && days_from_date(u).is_none()
    {
        return Err(Error::Usage {
            message: format!("ungültiges Datum in --until: {u}"),
            hint: Some("JJJJ-MM-TT oder relativ wie today, yesterday angeben".into()),
        });
    }
    let resolved_project = match &f.project {
        Some(p) => Some(resolve_project_name(&v.db.conn, p, !f.notes_only)?),
        None => None,
    };
    let needle_words: Vec<String> = f
        .query
        .as_deref()
        .map(|q| fold(q).split_whitespace().map(str::to_string).collect())
        .unwrap_or_default();

    let mut items: Vec<RecentItem> = Vec::new();

    if !f.notes_only {
        let j_entries = journal(
            v,
            &JournalFilter {
                project: resolved_project.clone(),
                note: None,
                since: f.since.clone(),
                until: f.until.clone(),
                limit: 0,
            },
        )?;
        for e in j_entries {
            if !needle_words.is_empty() {
                let hay = format!(
                    "{} {} {} {}",
                    e.file.without_ext(),
                    e.project.as_deref().unwrap_or(""),
                    e.target.as_deref().unwrap_or(""),
                    e.text
                );
                if !matches_folded_query(&hay, &needle_words) {
                    continue;
                }
            }
            let address = format!("{}#{}", e.file.without_ext(), e.date);
            items.push(RecentItem {
                kind: RecentItemKind::Journal,
                date: e.date,
                time: e.time,
                project: e.project,
                path: e.file,
                address,
                line: e.line,
                target: e.target,
                note_type: None,
                status: None,
                tokens: 0,
                flagged_stale: None,
                text: e.text,
            });
        }
    }

    if !f.journal_only {
        for (m, _) in all_meta(v)? {
            if m.note_type == NoteType::Journal {
                continue;
            }
            if let Some(rp) = resolved_project.as_deref()
                && !m.project.as_deref().is_some_and(|mp| eq_name(mp, rp))
            {
                continue;
            }
            let date = m
                .checked_on
                .as_deref()
                .filter(|c| days_from_date(c).is_some())
                .map(str::to_string)
                .unwrap_or_else(|| date_of_mtime(m.mtime));
            if let Some(since) = f.since.as_deref()
                && date.as_str() < since
            {
                continue;
            }
            if let Some(until) = f.until.as_deref()
                && date.as_str() > until
            {
                continue;
            }
            if !needle_words.is_empty() {
                let hay = format!(
                    "{} {} {} {}",
                    m.path.without_ext(),
                    m.title,
                    m.summary.as_deref().unwrap_or(""),
                    m.project.as_deref().unwrap_or("")
                );
                if !matches_folded_query(&hay, &needle_words) {
                    continue;
                }
            }
            let text = match m.summary.as_deref() {
                Some(s) if !s.is_empty() && fold(s) != fold(&m.title) => format!("{} — {s}", m.title),
                _ => m.title.clone(),
            };
            let address = m.path.without_ext().to_string();
            let status = m.status_kind();
            items.push(RecentItem {
                kind: RecentItemKind::Note,
                date,
                time: None,
                project: m.project,
                path: m.path,
                address,
                line: 1,
                target: None,
                note_type: Some(m.note_type),
                status,
                tokens: m.tokens,
                flagged_stale: m.flagged_stale,
                text,
            });
        }
    }

    items.sort_by(|a, b| {
        b.date
            .cmp(&a.date)
            .then_with(|| b.time.cmp(&a.time))
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| b.line.cmp(&a.line))
    });

    let total = items.len();
    let offset = f.offset.min(total);
    let mut page: Vec<RecentItem> = items.into_iter().skip(offset).collect();
    if f.limit > 0 {
        page.truncate(f.limit);
    }
    Ok(RecentResult { total, offset, items: page })
}

pub(crate) fn list_notes(v: &Vault, f: &ListFilter) -> Result<ListResult> {
    let resolved_project = match &f.project {
        Some(p) => Some(resolve_project_name(&v.db.conn, p, false)?),
        None => None,
    };
    let mut req_tags: Vec<String> = Vec::new();
    for t in &f.tags {
        let cleaned = crate::text::nfc(t.trim().trim_start_matches('#').trim()).to_lowercase();
        if !cleaned.is_empty() && !req_tags.contains(&cleaned) {
            req_tags.push(cleaned);
        }
    }
    let today_days = if f.stale {
        let today_s = f.today.clone().unwrap_or_else(crate::write::local_today);
        Some(days_from_date(&today_s).ok_or_else(|| Error::Usage {
            message: format!("ungültiges Bezugsdatum: {today_s}"),
            hint: Some("JJJJ-MM-TT angeben".into()),
        })?)
    } else {
        None
    };
    let stale_limit_default = f.stale_days.unwrap_or(60) as i64;
    let include_journal = f.note_type == Some(NoteType::Journal);

    let metas = all_meta(v)?;
    let mut project_status: BTreeMap<String, NoteStatus> = BTreeMap::new();
    for (m, _) in &metas {
        if let Some(p) = &m.project
            && m.path.is_overview()
            && let Some(st) = m.status_kind()
        {
            project_status.insert(p.clone(), st);
        }
    }

    let mut filtered: Vec<NoteMeta> = metas
        .into_iter()
        .map(|(m, _)| m)
        .filter(|m| include_journal || m.note_type != NoteType::Journal)
        .filter(|m| f.note_type.is_none_or(|t| m.note_type == t))
        .filter(|m| resolved_project.as_deref().is_none_or(|rp| m.project.as_deref().is_some_and(|mp| eq_name(mp, rp))))
        .filter(|m| f.status.is_none_or(|st| m.status_kind() == Some(st)))
        .filter(|m| req_tags.iter().all(|t| m.tags.iter().any(|mt| mt == t)))
        .filter(|m| {
            let proj_st = m.project.as_ref().and_then(|p| project_status.get(p)).copied().or(m.project_status);
            if f.flagged {
                let is_flagged = m.flagged_stale.is_some()
                    && !m.is_superseded()
                    && proj_st != Some(NoteStatus::Superseded);
                if !is_flagged {
                    return false;
                }
            }
            if let Some(today) = today_days {
                let note_inactive = matches!(m.status_kind(), Some(NoteStatus::Paused | NoteStatus::Done | NoteStatus::Superseded));
                let proj_inactive = proj_st.is_some_and(|st| matches!(st, NoteStatus::Paused | NoteStatus::Done | NoteStatus::Superseded));
                if note_inactive || proj_inactive {
                    return false;
                }
                let vol = m.volatility.as_deref().map(|x| x.trim().to_ascii_lowercase());
                let limit_opt: Option<i64> = match vol.as_deref() {
                    Some("low") => None,
                    Some("high") => Some(stale_limit_default.min(30)),
                    _ => Some(stale_limit_default),
                };
                let is_aged = limit_opt.is_some_and(|lim| {
                    m.checked_on
                        .as_deref()
                        .and_then(days_from_date)
                        .is_some_and(|d| today - d > lim)
                });
                let is_expired = m
                    .expires_on
                    .as_deref()
                    .and_then(days_from_date)
                    .is_some_and(|d| today > d);
                if !is_aged && !is_expired {
                    return false;
                }
            }
            true
        })
        .collect();

    match f.sort {
        NoteSort::Path => filtered.sort_by(|a, b| a.path.cmp(&b.path)),
        NoteSort::Updated => filtered.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.path.cmp(&b.path))),
        NoteSort::Checked => filtered.sort_by(|a, b| {
            let ca = a.checked_on.as_deref().filter(|d| days_from_date(d).is_some()).unwrap_or("");
            let cb = b.checked_on.as_deref().filter(|d| days_from_date(d).is_some()).unwrap_or("");
            cb.cmp(ca).then_with(|| b.mtime.cmp(&a.mtime)).then_with(|| a.path.cmp(&b.path))
        }),
        NoteSort::Tokens => filtered.sort_by(|a, b| b.tokens.cmp(&a.tokens).then_with(|| a.path.cmp(&b.path))),
    }

    let total = filtered.len();
    let offset = f.offset.min(total);
    let mut page: Vec<NoteMeta> = filtered.into_iter().skip(offset).collect();
    if f.limit > 0 {
        page.truncate(f.limit);
    }
    Ok(ListResult { total, offset, notes: page })
}

pub(crate) fn journal(v: &Vault, f: &JournalFilter) -> Result<Vec<JournalEntry>> {
    let target_key = f.note.as_ref().map(|n| resolve(v, n).map(|p| p.key()).unwrap_or_else(|_| path_key(n)));
    let mut st = v.db.conn.prepare_cached(
        "SELECT j.date, j.time, j.target, j.project, j.text, n.path, j.line FROM journal j JOIN notes n ON n.id = j.note_id
         WHERE (?1 IS NULL OR j.date >= ?1) AND (?2 IS NULL OR j.date <= ?2) AND (?3 IS NULL OR j.target_key = ?3)
         ORDER BY j.date DESC, coalesce(j.time, '') DESC, n.path DESC, j.line DESC",
    )?;
    let rows = st.query_map(params![f.since, f.until, target_key], |r| {
        Ok(JournalEntry {
            date: r.get(0)?,
            time: r.get(1)?,
            target: r.get(2)?,
            project: r.get(3)?,
            text: r.get(4)?,
            file: NotePath::new(r.get::<_, String>(5)?),
            line: r.get(6)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        let e = r?;
        if let Some(p) = &f.project
            && !e.project.as_deref().is_some_and(|ep| eq_name(ep, p)) {
                continue;
            }
        out.push(e);
        if f.limit > 0 && out.len() >= f.limit {
            break;
        }
    }
    Ok(out)
}

pub(crate) fn activity(v: &Vault, f: &ActivityFilter) -> Result<Vec<DayActivity>> {
    let mut st = v.db.conn.prepare_cached(
        "SELECT date, project, count(*) FROM journal WHERE (?1 IS NULL OR date >= ?1) AND (?2 IS NULL OR date <= ?2)
         GROUP BY date, project ORDER BY date, project",
    )?;
    let rows = st.query_map(params![f.since, f.until], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)?)))?;
    let mut agg: BTreeMap<(String, Option<String>), u32> = BTreeMap::new();
    for r in rows {
        let (d, p, c) = r?;
        match &f.project {
            Some(want) => {
                if p.as_deref().is_some_and(|x| eq_name(x, want)) {
                    *agg.entry((d, Some(want.clone()))).or_default() += c as u32;
                }
            }
            None => *agg.entry((d, p)).or_default() += c as u32,
        }
    }
    Ok(agg.into_iter().map(|((date, project), count)| DayActivity { date, project, count }).collect())
}

// ---------- Kontext ----------

fn find_project(v: &Vault, projects: &[ProjectInfo], target: &ContextTarget) -> Result<(usize, String)> {
    match target {
        ContextTarget::Project(name) => {
            let f = fold(name.trim());
            let names: Vec<String> = projects.iter().map(|p| fold(&p.name)).collect();
            let pick = |idx: Vec<usize>, how: &str| -> Option<Result<(usize, String)>> {
                match idx.len() {
                    0 => None,
                    1 => Some(Ok((idx[0], how.to_string()))),
                    _ => Some(Err(Error::Ambiguous {
                        what: "Projekt",
                        query: name.clone(),
                        candidates: idx.iter().map(|&i| projects[i].name.clone()).collect(),
                    })),
                }
            };
            let norm = |s: &str| s.replace(['_', '-', ' '], "");
            let fnorm = norm(&f);
            type Try<'a> = (&'static str, Box<dyn Fn(&str) -> bool + 'a>);
            let tries: [Try; 4] = [
                ("name", Box::new(|n: &str| n == f)),
                ("name", Box::new(|n: &str| norm(n) == fnorm)),
                ("name-prefix", Box::new(|n: &str| norm(n).starts_with(&fnorm))),
                ("name-contains", Box::new(|n: &str| norm(n).contains(&fnorm))),
            ];
            for (how, t) in tries.iter() {
                if let Some(r) = pick((0..names.len()).filter(|&i| t(&names[i])).collect(), how) {
                    return r;
                }
            }
            // Alias der Übersicht
            let mut hits = Vec::new();
            for (i, p) in projects.iter().enumerate() {
                if let Some(o) = &p.overview
                    && let Ok(m) = meta(v, o)
                        && (m.aliases.iter().any(|a| fold(a) == f) || fold(&m.title) == f) {
                            hits.push(i);
                        }
            }
            if let Some(r) = pick(hits, "alias") {
                return r;
            }
            Err(Error::NotFound {
                what: "Projekt",
                query: name.clone(),
                suggestions: projects.iter().map(|p| p.name.clone()).filter(|n| fold(n).chars().next() == f.chars().next()).take(6).collect(),
            })
        }
        ContextTarget::Cwd(dir) => {
            let key = compare_key(std::path::Path::new(dir));
            let root = compare_key(&v.root);
            if let Some(rest) = key.strip_prefix(&format!("{root}/projects/")) {
                let name = rest.split('/').next().unwrap_or(rest);
                if let Some(i) = projects.iter().position(|p| p.name.to_lowercase() == name) {
                    return Ok((i, "vault-folder".into()));
                }
            }
            // Der längste passende Pfad gewinnt, gleich ob aus dem Frontmatter oder aus dem Text
            // abgeleitet (Vertrag §17.3). Derselbe Pfad in zwei Projekten bleibt mehrdeutig.
            let mut best_len = 0usize;
            let mut best: Vec<(usize, bool, &String)> = Vec::new();
            for (i, p) in projects.iter().enumerate() {
                for path in &p.paths {
                    let pk = compare_key(std::path::Path::new(path));
                    if !(key == pk || key.starts_with(&format!("{pk}/"))) {
                        continue;
                    }
                    let len = pk.len();
                    if len > best_len {
                        best_len = len;
                        best.clear();
                    }
                    if len == best_len {
                        best.push((i, !p.paths_inferred, path));
                    }
                }
            }
            let mut names: Vec<usize> = best.iter().map(|b| b.0).collect();
            names.dedup();
            match names.len() {
                0 => Err(Error::NotFound { what: "Projekt zum Ordner", query: dir.clone(), suggestions: Vec::new() }),
                1 => {
                    let (i, strong, path) = best.iter().max_by_key(|b| b.1).copied().expect("ein Treffer");
                    let how = if strong { format!("paths:{path}") } else { format!("paths~:{path}") };
                    Ok((i, how))
                }
                _ => Err(Error::Ambiguous {
                    what: "Projekt",
                    query: dir.clone(),
                    candidates: names.iter().map(|&i| projects[i].name.clone()).collect(),
                }),
            }
        }
    }
}

pub(crate) fn context_as_of(v: &Vault, target: &ContextTarget, today: Option<&str>) -> Result<ProjectContext> {
    let projects = projects_as_of(v, today)?;
    let (i, how) = find_project(v, &projects, target)?;
    let project = projects[i].clone();
    let mut state: Vec<SectionText> = Vec::new();
    let mut open: Vec<SectionText> = Vec::new();
    let mut overview_meta = None;
    let mut overview_aliases: BTreeMap<String, String> = BTreeMap::new();
    if let Some(op) = &project.overview {
        let n = note(v, op)?;
        let all = markdown::lines(&n.text);
        for (idx, s) in n.sections.iter().enumerate() {
            let bucket = match s.kind {
                SectionKind::State => &mut state,
                SectionKind::Open => &mut open,
                _ => continue,
            };
            // Geerbte Unterabschnitte nicht doppelt ausgeben, wenn ihr Elternabschnitt derselben Art bereits gewählt ist.
            if bucket.iter().any(|p| p.line_start <= s.line_start && s.line_end <= p.line_end) {
                continue;
            }
            bucket.push(SectionText {
                address: format!("{}#{}", op.without_ext(), markdown::anchor(&n.sections, idx)),
                title: s.title.clone(),
                kind: s.kind,
                line_start: s.line_start,
                line_end: s.line_end,
                tokens: s.tokens,
                text: markdown::section_body(&all, s, true),
            });
        }
        // Über die aufgelösten Links, damit auch Kurzlinks wie [[Thema|Beschreibung]] zählen.
        for l in links(v, op)?.outgoing {
            if let (Some(a), LinkStatus::Ok(dst)) = (l.alias, l.status) {
                overview_aliases.entry(dst.key()).or_insert(a);
            }
        }
        overview_meta = Some(n.meta);
    }
    // Abschnittsarten je Notiz
    let mut kinds: BTreeMap<String, BTreeSet<SectionKind>> = BTreeMap::new();
    {
        let mut st = v.db.conn.prepare_cached(
            "SELECT n.path, s.kind FROM sections s JOIN notes n ON n.id = s.note_id WHERE n.project = ?1 AND s.kind <> 'other'",
        )?;
        for r in st.query_map(params![project.name], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (p, k) = r?;
            if let Some(k) = SectionKind::parse(&k) {
                kinds.entry(p).or_default().insert(k);
            }
        }
    }
    let (superseded, current): (Vec<NoteMeta>, Vec<NoteMeta>) = notes(v, &NoteFilter { project: Some(project.name.clone()), ..Default::default() })?
        .into_iter()
        .filter(|m| Some(&m.path) != project.overview.as_ref())
        .partition(|m| m.is_superseded());
    let superseded = superseded.len() as u32;
    let mut topics: Vec<TopicLine> = current
        .into_iter()
        .map(|m| {
            let date = m.checked_on.clone().or_else(|| Some(date_of_mtime(m.mtime)));
            // Ein Alias, der nur Titel oder Dateinamen wiederholt, beschreibt nichts.
            let alias = overview_aliases.get(&m.path.key()).cloned().filter(|a| {
                let f = crate::text::fold(a);
                f != crate::text::fold(&m.title) && f != crate::text::fold(m.path.stem())
            });
            // Beschreibung im Themenlink der Übersicht ist kuratiert und schlägt den ersten Satz.
            let summary = alias.or(m.summary.clone());
            TopicLine {
                kinds: kinds.get(m.path.as_str()).map(|s| s.iter().copied().collect()).unwrap_or_default(),
                title: m.title.clone(),
                summary,
                date,
                tokens: m.tokens,
                path: m.path,
                flagged_stale: m.flagged_stale,
                flagged_reason: m.flagged_reason,
            }
        })
        .collect();
    topics.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| a.path.cmp(&b.path)));
    let journal = journal(v, &JournalFilter { project: Some(project.name.clone()), limit: 50, ..Default::default() })?;
    Ok(ProjectContext { project, matched_by: how, overview: overview_meta, state, open, topics, superseded, journal })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(days_from_date("1970-01-01"), Some(0));
        assert_eq!(date_from_days(days_from_date("2026-11-09").unwrap()), "2026-11-09");
        // 2026-11-09 ist ein Montag
        let d = days_from_date("2026-11-12").unwrap();
        assert_eq!(date_from_days(monday_of(d)), "2026-11-09");
        // Schaltjahre
        assert!(days_from_date("2024-02-29").is_some());
        assert!(days_from_date("2000-02-29").is_some());
        assert_eq!(days_from_date("1900-02-29"), None);
        assert_eq!(days_from_date("2026-02-29"), None);
        // Strikte ISO-8601-Validierung
        for bad in ["2026-02-31", "2026-04-31", "2026/11/09", "2026-11-09xyz", "2026-13-01", "2026-00-10", "2026-01-00", "2026-1-9", "+026-11-09"] {
            assert_eq!(days_from_date(bad), None, "{bad} muss abgelehnt werden");
        }
        // Relative Datumsangaben inkl. Stunden (`24h`, `48h`, `0h`)
        assert_eq!(parse_date_or_relative("0h", "2026-12-15").unwrap(), "2026-12-15");
        assert_eq!(parse_date_or_relative("24h", "2026-12-15").unwrap(), "2026-12-14");
        assert_eq!(parse_date_or_relative("48h", "2026-12-15").unwrap(), "2026-12-13");
        assert_eq!(parse_date_or_relative("7d", "2026-12-15").unwrap(), "2026-12-08");
        assert!(parse_date_or_relative("24x", "2026-12-15").is_err());
    }
}
