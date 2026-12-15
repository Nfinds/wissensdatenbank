//! Inkrementeller Sync: Verzeichnislauf mit Größe und Änderungszeit, Inhalt nur bei
//! Abweichung lesen und hashen, geänderte Notizen in einer Transaktion neu indexieren.
//! Notizdateien werden nur gelesen, nie geschrieben.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Instant, UNIX_EPOCH};

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use walkdir::WalkDir;

use crate::error::{Error, Result};
use crate::index::join_list;
use crate::markdown;
use crate::model::{NotePath, NoteType, SyncReport, is_journal_path, path_key};
use crate::note::{ParsedNote, infer_paths};
use crate::text::{Analyzer, fold, fold_clean};
use crate::vault::Vault;

pub(crate) struct ScanEntry {
    pub path: NotePath,
    pub fs_rel: String,
    pub size: u64,
    pub mtime_ns: i64,
}

/// Ergebnis eines Verzeichnislaufs.
pub(crate) struct Scan {
    pub entries: Vec<ScanEntry>,
    pub errors: Vec<(String, String)>,
    /// Dateien, die sich nur in der Unicode-Normalform vom Namen einer indizierten Notiz
    /// unterscheiden: (Notizpfad, nicht indizierter Dateiname). Sortiert.
    pub collisions: Vec<(String, String)>,
}

/// Alle `*.md` unter `root`, versteckte Ordner (`.wb`, `.obsidian`, `.git`, `.trash`) ausgenommen.
/// Sortiert nach Pfad (deterministisch). Ergeben zwei Dateinamen denselben NFC-Pfad, gilt
/// beständig der Dateiname, der als Bytefolge zuerst kommt (§15.5); der andere steht in `collisions`.
pub(crate) fn scan(root: &Path) -> Scan {
    let (mut entries, errors) = scan_raw(root);
    entries.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.fs_rel.as_bytes().cmp(b.fs_rel.as_bytes())));
    let mut collisions = Vec::new();
    entries.dedup_by(|later, first| {
        if later.path == first.path {
            collisions.push((first.path.as_str().to_string(), later.fs_rel.clone()));
            true
        } else {
            false
        }
    });
    Scan { entries, errors, collisions }
}

fn scan_raw(root: &Path) -> (Vec<ScanEntry>, Vec<(String, String)>) {
    let mut out = Vec::new();
    let mut errors = Vec::new();
    let walker = WalkDir::new(root).follow_links(false).sort_by_file_name().into_iter().filter_entry(|e| {
        e.depth() == 0 || !e.file_name().to_string_lossy().starts_with('.')
    });
    for entry in walker {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                errors.push((e.path().map(|p| p.display().to_string()).unwrap_or_default(), e.to_string()));
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if !(name.len() > 3 && crate::model::has_md_ext(&name)) {
            continue;
        }
        let rel = match entry.path().strip_prefix(root) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let Some(rel_s) = rel.to_str() else {
            errors.push((rel.display().to_string(), "Dateiname ist kein gültiges Unicode".into()));
            continue;
        };
        let fs_rel = rel_s.replace('\\', "/");
        let md = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                errors.push((fs_rel, e.to_string()));
                continue;
            }
        };
        let mtime_ns = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        out.push(ScanEntry { path: NotePath::new(&fs_rel), fs_rel, size: md.len(), mtime_ns });
    }
    (out, errors)
}

/// Dateien, deren Änderungszeit nicht älter ist als der Beginn des letzten Syncs, werden auch bei
/// gleicher Größe und Zeit gehasht (§15.8); 2 s Spielraum für grobe Zeitstempel.
const RACY_SLACK_NS: i64 = 2_000_000_000;

fn now_ns() -> i64 {
    std::time::SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0)
}

struct Stored {
    size: i64,
    mtime: i64,
    hash: Vec<u8>,
}

enum Kind {
    Add,
    Change,
    Touch,
}

struct PreparedSection {
    index: u32,
    level: u8,
    title: String,
    kind: &'static str,
    line_start: u32,
    line_end: u32,
    own_end: u32,
    tokens: u32,
    own_tokens: u32,
    anchor: String,
    body: String,
    list_items: u32,
    parent_idx: Option<u32>,
    breadcrumb: String,
    fts_breadcrumb: String,
    fts_heading: String,
    fts_body_exact: String,
    fts_body_stems: String,
    tri_text: String,
}

struct PreparedLink {
    line: u32,
    target: String,
    heading: Option<String>,
    alias: Option<String>,
    src_sec_idx: Option<usize>,
    context: String,
    syntax: &'static str,
}

struct PreparedNote {
    parsed: ParsedNote,
    is_journal: bool,
    flags: String,
    fm_problems: String,
    inferred_paths: String,
    aliases_joined: String,
    paths_joined: String,
    fts_title: String,
    fts_aliases: String,
    fts_path: String,
    fts_summary: String,
    fts_tags: String,
    sections: Vec<PreparedSection>,
    secrets: Vec<(u32, &'static str)>,
    links: Vec<PreparedLink>,
    journal_entries: Vec<crate::model::JournalEntry>,
}

struct Work {
    entry: ScanEntry,
    kind: Kind,
    hash: Vec<u8>,
    prepared: Option<PreparedNote>,
}

/// Bereitet eine geänderte/neue Notiz komplett außerhalb der SQLite-Schreibtransaktion vor:
/// CommonMark-Parsing (bereits in `p`), Stemming, Trigramm-Text, Secrets-Scan, Link-Kontext und Journal.
fn prepare_note(an: &Analyzer, p: ParsedNote, text: &str) -> PreparedNote {
    let is_journal = is_journal_path(&p.path);
    let mut flags_v = Vec::new();
    if p.bom {
        flags_v.push("bom".to_string());
    }
    if p.crlf {
        flags_v.push("crlf".to_string());
    }
    if p.invalid_utf8 {
        flags_v.push("invalid-utf8".to_string());
    }
    let fm_problems_v: Vec<String> = match &p.frontmatter {
        crate::FrontmatterState::Present { fm, .. } => fm.problems.iter().map(|x| format!("{}:{}:{}", x.code, x.line, x.message)).collect(),
        crate::FrontmatterState::Missing if is_journal => Vec::new(),
        crate::FrontmatterState::Missing => vec!["fm-missing:1:kein Frontmatter".into()],
        crate::FrontmatterState::Unclosed => vec!["fm-unclosed:1:Frontmatter ohne schließendes ---".into()],
    };
    let inferred = if p.note_type == NoteType::Overview { infer_paths(text) } else { Vec::new() };
    let all = markdown::lines(text);
    let mut raw_sections = p.sections.clone();
    if raw_sections.is_empty() {
        // Leere Notiz oder nur Frontmatter: ein Ersatzabschnitt, damit Titel und Pfad auffindbar sind.
        let l = p.body_line.min(p.lines.max(1));
        raw_sections.push(crate::Section {
            index: 0,
            level: 0,
            title: String::new(),
            kind: crate::SectionKind::Other,
            line_start: l,
            line_end: l.max(p.lines.min(l)),
            own_end: l,
            tokens: 0,
            own_tokens: 0,
            parent_id: None,
            breadcrumb: String::new(),
        });
    }
    let aliases_space = p.aliases.join(" ");
    let path_plain = p.path.without_ext().replace(['/', '_', '-'], " ");
    let summary_plain = p.summary.as_deref().unwrap_or("");
    let tags_space = p.tags.join(" ");
    let (fts_title, fts_aliases, fts_path, fts_summary, fts_tags) = if is_journal {
        (String::new(), String::new(), String::new(), String::new(), String::new())
    } else {
        (
            an.index_exact_text(&p.title),
            an.index_exact_text(&aliases_space),
            an.index_exact_text(&path_plain),
            an.index_exact_text(summary_plain),
            an.index_exact_text(&tags_space),
        )
    };
    let mut sections = Vec::with_capacity(raw_sections.len());
    for (i, s) in raw_sections.iter().enumerate() {
        let body = if all.is_empty() || s.line_start as usize > all.len() { String::new() } else { markdown::section_body(&all, s, false) };
        let anchor = markdown::anchor(&raw_sections, i);
        let list_items = markdown::count_list_items(&body);
        let (fts_breadcrumb, fts_heading, fts_body_exact, fts_body_stems, tri_text) = if is_journal {
            (String::new(), String::new(), String::new(), String::new(), String::new())
        } else {
            (
                an.index_exact_text(&s.breadcrumb),
                an.index_exact_text(&s.title),
                an.index_exact_text(&body),
                an.index_stem_text(&body),
                fold_clean(&format!("{} {} {} {} {}", p.title, s.title, aliases_space, path_plain, body)),
            )
        };
        sections.push(PreparedSection {
            index: s.index,
            level: s.level,
            title: s.title.clone(),
            kind: s.kind.as_str(),
            line_start: s.line_start,
            line_end: s.line_end,
            own_end: s.own_end,
            tokens: s.tokens,
            own_tokens: s.own_tokens,
            anchor,
            body,
            list_items,
            parent_idx: s.parent_id,
            breadcrumb: s.breadcrumb.clone(),
            fts_breadcrumb,
            fts_heading,
            fts_body_exact,
            fts_body_stems,
            tri_text,
        });
    }
    let secrets = crate::secrets::scan(text);
    let mut links = Vec::new();
    let mut journal_entries = Vec::new();
    if !is_journal {
        links.reserve(p.links.len());
        for l in &p.links {
            let src_sec_idx = raw_sections
                .iter()
                .enumerate()
                .filter(|(_, s)| s.line_start <= l.line && l.line <= s.own_end)
                .max_by_key(|(_, s)| (s.level, s.line_start))
                .or_else(|| {
                    raw_sections
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| s.line_start <= l.line && l.line <= s.line_end)
                        .max_by_key(|(_, s)| (s.level, s.line_start))
                })
                .map(|(idx, _)| idx);
            let context = all
                .get((l.line as usize).saturating_sub(1))
                .map(|line| crate::text::truncate_chars(line.trim(), 200))
                .unwrap_or_default();
            links.push(PreparedLink {
                line: l.line,
                target: l.target.clone(),
                heading: l.heading.clone(),
                alias: l.alias.clone(),
                src_sec_idx,
                context,
                syntax: l.syntax.as_str(),
            });
        }
    } else {
        journal_entries = crate::journal::parse_journal(&p.path, text);
    }
    let aliases_joined = join_list(&p.aliases);
    let paths_joined = join_list(&p.paths);
    PreparedNote {
        parsed: p,
        is_journal,
        flags: join_list(&flags_v),
        fm_problems: join_list(&fm_problems_v),
        inferred_paths: join_list(&inferred),
        aliases_joined,
        paths_joined,
        fts_title,
        fts_aliases,
        fts_path,
        fts_summary,
        fts_tags,
        sections,
        secrets,
        links,
        journal_entries,
    }
}

pub(crate) fn sync(v: &Vault, full: bool) -> Result<SyncReport> {
    if v.db.immutable {
        return Err(Error::ReadOnly {
            action: "Index angleichen (schreibgeschützter Index im Vault)".into(),
            hint: Some("--index <Ordner außerhalb des Vaults> angeben oder ohne --read-only ausführen".into()),
        });
    }
    let t0 = Instant::now();
    let full = full || v.db.fresh.get();
    let conn = &v.db.conn;
    let scan_start = now_ns();
    let Scan { entries, errors, collisions } = scan(&v.root);
    let mut report = SyncReport { scanned: entries.len() as u32, full_rebuild: full, errors, ..Default::default() };
    let meta = |k: &str| -> Result<Option<String>> {
        Ok(conn.query_row("SELECT value FROM meta WHERE key=?1", params![k], |r| r.get(0)).optional()?)
    };
    let last_sync: i64 = meta("last_sync_ns")?.and_then(|x| x.parse().ok()).unwrap_or(0);
    let racy_from = last_sync.saturating_sub(RACY_SLACK_NS);
    let collisions_s: Vec<String> = collisions.iter().map(|(a, b)| format!("{a}\t{b}")).collect();
    let collisions_s = join_list(&collisions_s);
    let collisions_changed = meta("name_collisions")?.unwrap_or_default() != collisions_s;

    let mut stored: HashMap<String, Stored> = HashMap::new();
    {
        let mut st = conn.prepare_cached("SELECT 0, path, size, mtime_ns, hash FROM notes")?;
        let rows = st.query_map([], |r| {
            Ok((r.get::<_, String>(1)?, Stored { size: r.get(2)?, mtime: r.get(3)?, hash: r.get(4)? }))
        })?;
        for row in rows {
            let (p, s) = row?;
            stored.insert(p, s);
        }
    }
    let mut seen: HashSet<String> = entries.iter().map(|e| e.path.as_str().to_string()).collect();

    // Alle Datei-I/O-, Hash-, Parse-, Stemming-, Trigramm- und Secret-Scan-Schritte strikt VOR BEGIN IMMEDIATE.
    let mut analyzer: Option<Analyzer> = None;
    let mut work: Vec<Work> = Vec::new();
    for e in entries {
        let st = stored.get(e.path.as_str());
        let needs_read = full
            || match st {
                None => true,
                Some(s) => s.size != e.size as i64 || s.mtime != e.mtime_ns || e.mtime_ns >= racy_from,
            };
        if !needs_read {
            continue;
        }
        let same_stat = st.is_some_and(|s| s.size == e.size as i64 && s.mtime == e.mtime_ns);
        let full_path = v.root.join(&e.fs_rel);
        // War die Notiz bisher nicht leer, ist eine leere Datei eher ein laufendes Neuschreiben
        // durch ein anderes Programm: kurz abwarten statt den Zwischenstand zu indizieren.
        let was_full = st.is_some_and(|s| s.size > 0);
        let bytes = match crate::fsutil::read_settled(&full_path, |b| !b.is_empty() || !was_full) {
            Ok(b) => b,
            // Zwischen Verzeichnislauf und Lesen gelöscht oder umbenannt: wie nicht vorhanden.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                seen.remove(e.path.as_str());
                continue;
            }
            Err(err) => {
                report.errors.push((e.fs_rel.clone(), err.to_string()));
                continue;
            }
        };
        let hash = blake3::hash(&bytes).as_bytes().to_vec();
        let kind = match st {
            None => Kind::Add,
            Some(_) if full => Kind::Add,
            Some(s) if s.hash == hash && same_stat => continue,
            Some(s) if s.hash == hash => Kind::Touch,
            Some(_) => Kind::Change,
        };
        let prepared = match kind {
            Kind::Touch => None,
            _ => {
                let (t, bom, invalid_utf8) = crate::note::decode(&bytes);
                let mut p = crate::note::parse_text(&e.path, &t);
                p.bom = bom;
                p.invalid_utf8 = invalid_utf8;
                p.bytes = bytes.len() as u64;
                let an = analyzer.get_or_insert_with(Analyzer::new);
                Some(prepare_note(an, p, &t))
            }
        };
        work.push(Work { entry: e, kind, hash, prepared });
    }

    // Nur zur Entscheidung, ob geschrieben werden muss; auch bei Racy-Mtime-Prüfungen ohne
    // Inhaltsänderung komplett ohne Schreibsperre und ohne Link-Auflösung zurückkehren.
    let any_removed = !full && stored.keys().any(|p| !seen.contains(p));
    if work.is_empty() && !any_removed && !full && !collisions_changed {
        report.duration_ms = t0.elapsed().as_millis() as u64;
        return Ok(report);
    }

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut need_full_links = full;
    let mut need_project_statuses = full;
    let mut changed_ids: Vec<i64> = Vec::new();
    if full {
        tx.execute_batch(
            "DELETE FROM note_fts; DELETE FROM sec_fts; DELETE FROM sec_tri; DELETE FROM note_tags; DELETE FROM secrets; DELETE FROM journal; DELETE FROM links; DELETE FROM sections; DELETE FROM notes;",
        )?;
    } else {
        // Löschliste erst hier: ein anderer Prozess kann den Index inzwischen neu aufgebaut
        // und die Ids neu vergeben haben (§15.8).
        let removed: Vec<(i64, String)> = {
            let mut st = tx.prepare("SELECT id, path, ntype FROM notes ORDER BY path")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?;
            let mut out = Vec::new();
            for row in rows {
                let (id, p, ntype) = row?;
                if !seen.contains(&p) {
                    out.push((id, ntype));
                }
            }
            out
        };
        for (id, ntype) in &removed {
            delete_note(&tx, *id)?;
            report.removed += 1;
            need_full_links = true;
            if ntype == "overview" {
                need_project_statuses = true;
            }
        }
    }
    type ExistingRow = (i64, Vec<u8>, String, String, String, Option<String>);
    for w in &work {
        // Ein anderer Prozess kann denselben Stand schon eingetragen haben.
        let current: Option<ExistingRow> = tx
            .query_row(
                "SELECT id, hash, title, aliases, ntype, project_status FROM notes WHERE path = ?1",
                params![w.entry.path.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?;
        if matches!(w.kind, Kind::Touch) || matches!(&current, Some((_, h, ..)) if *h == w.hash) {
            let n = tx.execute(
                "UPDATE notes SET size=?1, mtime_ns=?2, fs_path=?3 WHERE path=?4",
                params![w.entry.size as i64, w.entry.mtime_ns, w.entry.fs_rel, w.entry.path.as_str()],
            )?;
            if n > 0 {
                report.touched += 1;
            }
            continue;
        }
        let prep = w.prepared.as_ref().expect("vorbereitet");
        if let Some((old_id, _, old_title, old_aliases, old_ntype, old_ps)) = current {
            if old_title != prep.parsed.title || old_aliases != prep.aliases_joined {
                need_full_links = true;
            }
            if old_ntype == "overview" || prep.parsed.note_type == NoteType::Overview {
                need_project_statuses = true;
            }
            delete_note(&tx, old_id)?;
            insert_note(&tx, w, Some(old_id), old_ps.as_deref())?;
            changed_ids.push(old_id);
            report.changed += 1;
        } else {
            need_full_links = true;
            need_project_statuses = true;
            insert_note(&tx, w, None, None)?;
            report.added += 1;
        }
    }
    if need_full_links {
        resolve_links(&tx, LinkResolveScope::Full)?;
    } else if !changed_ids.is_empty() {
        resolve_links(&tx, LinkResolveScope::Incremental(&changed_ids))?;
    }
    if need_project_statuses {
        update_project_statuses(&tx)?;
    }
    tx.execute("INSERT OR REPLACE INTO meta(key, value) VALUES('core_version', ?1)", params![crate::VERSION])?;
    tx.execute("INSERT OR REPLACE INTO meta(key, value) VALUES('last_sync_ns', ?1)", params![scan_start.to_string()])?;
    if collisions_changed {
        tx.execute("INSERT OR REPLACE INTO meta(key, value) VALUES('name_collisions', ?1)", params![collisions_s])?;
    }
    tx.commit()?;
    v.db.fresh.set(false);
    report.duration_ms = t0.elapsed().as_millis() as u64;
    Ok(report)
}

fn delete_note(tx: &Transaction, id: i64) -> Result<()> {
    tx.execute("DELETE FROM note_fts WHERE rowid = ?1", params![id])?;
    tx.execute("DELETE FROM sec_fts WHERE rowid IN (SELECT id FROM sections WHERE note_id = ?1)", params![id])?;
    tx.execute("DELETE FROM sec_tri WHERE rowid IN (SELECT id FROM sections WHERE note_id = ?1)", params![id])?;
    tx.execute("DELETE FROM notes WHERE id = ?1", params![id])?;
    Ok(())
}

fn insert_note(tx: &Transaction, w: &Work, reuse_id: Option<i64>, project_status: Option<&str>) -> Result<()> {
    let prep = w.prepared.as_ref().expect("vorbereitet");
    let p = &prep.parsed;
    let note_id = if let Some(id) = reuse_id {
        tx.execute(
            "INSERT INTO notes(id, path, path_key, stem_key, fs_path, size, mtime_ns, hash, title, ntype, type_raw, project, status, state,
               checked_on, summary, aliases, paths, inferred_paths, lines, tokens, fm_problems, flags, is_journal,
               flagged_stale, flagged_reason, superseded_by, volatility, expires_on, pinned, source_url, published_on, project_status)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33)",
            params![
                id,
                p.path.as_str(),
                p.path.key(),
                path_key(p.path.stem()),
                w.entry.fs_rel,
                w.entry.size as i64,
                w.entry.mtime_ns,
                w.hash,
                p.title,
                p.note_type.as_str(),
                p.type_raw,
                p.path.project(),
                p.status,
                p.state,
                p.checked_on,
                p.summary,
                prep.aliases_joined,
                prep.paths_joined,
                prep.inferred_paths,
                p.lines,
                p.tokens,
                prep.fm_problems,
                prep.flags,
                prep.is_journal as i64,
                p.flagged_stale,
                p.flagged_reason,
                p.superseded_by,
                p.volatility,
                p.expires_on,
                i64::from(p.pinned),
                p.source_url,
                p.published_on,
                project_status,
            ],
        )?;
        id
    } else {
        tx.execute(
            "INSERT INTO notes(path, path_key, stem_key, fs_path, size, mtime_ns, hash, title, ntype, type_raw, project, status, state,
               checked_on, summary, aliases, paths, inferred_paths, lines, tokens, fm_problems, flags, is_journal,
               flagged_stale, flagged_reason, superseded_by, volatility, expires_on, pinned, source_url, published_on, project_status)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32)",
            params![
                p.path.as_str(),
                p.path.key(),
                path_key(p.path.stem()),
                w.entry.fs_rel,
                w.entry.size as i64,
                w.entry.mtime_ns,
                w.hash,
                p.title,
                p.note_type.as_str(),
                p.type_raw,
                p.path.project(),
                p.status,
                p.state,
                p.checked_on,
                p.summary,
                prep.aliases_joined,
                prep.paths_joined,
                prep.inferred_paths,
                p.lines,
                p.tokens,
                prep.fm_problems,
                prep.flags,
                prep.is_journal as i64,
                p.flagged_stale,
                p.flagged_reason,
                p.superseded_by,
                p.volatility,
                p.expires_on,
                i64::from(p.pinned),
                p.source_url,
                p.published_on,
                project_status,
            ],
        )?;
        tx.last_insert_rowid()
    };

    if !p.tags.is_empty() {
        let mut ins_tag = tx.prepare_cached("INSERT INTO note_tags(note_id, tag) VALUES(?1,?2)")?;
        for tag in &p.tags {
            ins_tag.execute(params![note_id, tag])?;
        }
    }

    if !prep.is_journal {
        let mut ins_note_fts = tx.prepare_cached(
            "INSERT INTO note_fts(rowid, title, aliases, path, summary, tags) VALUES(?1,?2,?3,?4,?5,?6)",
        )?;
        ins_note_fts.execute(params![
            note_id,
            prep.fts_title,
            prep.fts_aliases,
            prep.fts_path,
            prep.fts_summary,
            prep.fts_tags
        ])?;
    }

    let mut ins_sec = tx.prepare_cached(
        "INSERT INTO sections(note_id, idx, level, title, kind, line_start, line_end, own_end, tokens, own_tokens, anchor, body, list_items, parent_id, breadcrumb)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
    )?;
    let mut ins_fts = tx.prepare_cached(
        "INSERT INTO sec_fts(rowid, breadcrumb, heading, body_exact, body_stems) VALUES(?1,?2,?3,?4,?5)",
    )?;
    let mut ins_tri = tx.prepare_cached("INSERT INTO sec_tri(rowid, text) VALUES(?1,?2)")?;
    let mut section_ids: Vec<i64> = Vec::with_capacity(prep.sections.len());
    for s in &prep.sections {
        let parent_db_id = s.parent_idx.and_then(|pi| section_ids.get(pi as usize).copied());
        ins_sec.execute(params![
            note_id,
            s.index,
            s.level,
            s.title,
            s.kind,
            s.line_start,
            s.line_end,
            s.own_end,
            s.tokens,
            s.own_tokens,
            s.anchor,
            s.body,
            s.list_items,
            parent_db_id,
            s.breadcrumb,
        ])?;
        let sid = tx.last_insert_rowid();
        section_ids.push(sid);
        if prep.is_journal {
            continue;
        }
        ins_fts.execute(params![sid, s.fts_breadcrumb, s.fts_heading, s.fts_body_exact, s.fts_body_stems])?;
        ins_tri.execute(params![sid, s.tri_text])?;
    }
    if !prep.secrets.is_empty() {
        let mut ins_secret = tx.prepare_cached("INSERT INTO secrets(note_id, line, class) VALUES(?1,?2,?3)")?;
        for (line, class) in &prep.secrets {
            ins_secret.execute(params![note_id, line, class])?;
        }
    }
    if !prep.is_journal {
        if !prep.links.is_empty() {
            let mut ins_link = tx.prepare_cached(
                "INSERT INTO links(src, line, target, heading, alias, dst, status, candidates, src_section_id, context, heading_ok, syntax)
                 VALUES(?1,?2,?3,?4,?5,NULL,'dead',NULL,?6,?7,1,?8)",
            )?;
            for l in &prep.links {
                let src_sec_id = l.src_sec_idx.and_then(|idx| section_ids.get(idx).copied());
                ins_link.execute(params![note_id, l.line, l.target, l.heading, l.alias, src_sec_id, l.context, l.syntax])?;
            }
        }
    } else if !prep.journal_entries.is_empty() {
        let mut ins_j = tx.prepare_cached(
            "INSERT INTO journal(note_id, line, date, time, project, target, target_key, text) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        )?;
        for e in &prep.journal_entries {
            ins_j.execute(params![note_id, e.line, e.date, e.time, e.project, e.target, e.target.as_deref().map(path_key), e.text])?;
        }
    }
    Ok(())
}

enum LinkResolveScope<'a> {
    Full,
    Incremental(&'a [i64]),
}

fn heading_words(s: &str) -> Vec<String> {
    let f = fold(s);
    crate::text::words(&f).map(|(_, w)| w.to_string()).collect()
}

fn check_heading_ok(h: &str, note_lines: u32, titles: &[String]) -> bool {
    let h = h.trim();
    if h.is_empty() || h.starts_with('^') {
        return true;
    }
    if let Some(n) = h
        .strip_prefix(['L', 'l'])
        .map(|r| r.split('-').next().unwrap_or(r))
        .and_then(|r| r.parse::<u32>().ok())
    {
        return n >= 1 && n <= note_lines.max(1);
    }
    let fh = fold(h);
    if fh.is_empty() {
        return true;
    }
    let hw = heading_words(h);
    titles.iter().any(|t| {
        fold(t) == fh
            || fold(&markdown::plain_inline(t)) == fh
            || (!hw.is_empty() && heading_words(t) == hw)
    })
}

/// Linkziele gegen den Bestand auflösen: exakter Pfad, sonst (bei Markdown-Links)
/// relativ zum Quellordner, sonst eindeutiges Pfadende bzw. eindeutiger Dateiname;
/// leeres Ziel (`[[#Abschnitt]]`) zeigt auf die Quelle. Prüft zudem `heading_ok`.
/// Bei reinen Inhalts-/Überschriftenänderungen (gleiche Pfade/Titel/Aliase/Notizzahl)
/// werden nur ausgehende Links der geänderten Notizen und eingehende `#heading`-Links
/// auf diese Notizen neu aufgelöst.
fn resolve_links(tx: &Transaction, scope: LinkResolveScope<'_>) -> Result<()> {
    let mut by_key: HashMap<String, i64> = HashMap::new();
    let mut by_stem: HashMap<String, Vec<(String, i64)>> = HashMap::new();
    let mut paths: HashMap<i64, String> = HashMap::new();
    let mut folders: HashMap<i64, String> = HashMap::new();
    let mut note_lines: HashMap<i64, u32> = HashMap::new();
    {
        let mut st = tx.prepare("SELECT id, path_key, stem_key, path, lines FROM notes ORDER BY path")?;
        let rows = st.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, u32>(4)?))
        })?;
        for row in rows {
            let (id, key, stem, path, lines) = row?;
            let folder_key = match key.rfind('/') {
                Some(i) => key[..i].to_string(),
                None => String::new(),
            };
            by_key.insert(key.clone(), id);
            by_stem.entry(stem).or_default().push((key, id));
            paths.insert(id, path);
            folders.insert(id, folder_key);
            note_lines.insert(id, lines);
        }
    }
    type LinkRow = (i64, i64, String, Option<String>, Option<i64>, String, i64, String);
    let links: Vec<LinkRow> = match scope {
        LinkResolveScope::Incremental(ids) if !ids.is_empty() && ids.len() <= 200 => {
            let qs = vec!["?"; ids.len()].join(",");
            let sql = format!(
                "SELECT id, src, target, heading, dst, status, heading_ok, syntax FROM links
                 WHERE src IN ({qs}) OR (dst IN ({qs}) AND heading IS NOT NULL AND heading <> '')"
            );
            let mut st = tx.prepare(&sql)?;
            let params_iter = ids.iter().chain(ids.iter());
            let rows = st.query_map(rusqlite::params_from_iter(params_iter), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
            })?;
            rows.collect::<std::result::Result<_, _>>()?
        }
        _ => {
            let mut st = tx.prepare("SELECT id, src, target, heading, dst, status, heading_ok, syntax FROM links")?;
            let rows = st.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
            })?;
            rows.collect::<std::result::Result<_, _>>()?
        }
    };
    if links.is_empty() {
        return Ok(());
    }
    struct ResolvedLink {
        id: i64,
        dst: Option<i64>,
        status: &'static str,
        cands: Option<String>,
        heading: Option<String>,
        old_dst: Option<i64>,
        old_status: String,
        old_hok: i64,
    }
    let mut resolved: Vec<ResolvedLink> = Vec::with_capacity(links.len());
    let mut need_headings: HashSet<i64> = HashSet::new();
    for (id, src, target, heading, old_dst, old_status, old_hok, syntax) in links {
        let t = crate::links::normalize_target(&target);
        let (dst, status, cands): (Option<i64>, &'static str, Option<String>) = if t.is_empty() {
            (Some(src), "ok", None)
        } else if let Some(&d) = by_key.get(&t) {
            (Some(d), "ok", None)
        } else if syntax == "markdown"
            && let Some(folder) = folders.get(&src)
            && !folder.is_empty()
            && let Some(&d) = by_key.get(&format!("{folder}/{t}"))
        {
            (Some(d), "ok", None)
        } else {
            let last = t.rsplit('/').next().unwrap_or(&t);
            let suffix = format!("/{t}");
            let c: Vec<i64> = by_stem
                .get(last)
                .map(|v| v.iter().filter(|(k, _)| !t.contains('/') || k.ends_with(&suffix)).map(|x| x.1).collect())
                .unwrap_or_default();
            match c.len() {
                0 => (None, "dead", None),
                1 => (Some(c[0]), "ok", None),
                _ => {
                    let names: Vec<String> = c.iter().filter_map(|i| paths.get(i).cloned()).collect();
                    (None, "ambiguous", Some(join_list(&names)))
                }
            }
        };
        if let (Some(d), Some(h)) = (dst, heading.as_deref())
            && !h.trim().is_empty()
        {
            need_headings.insert(d);
        }
        resolved.push(ResolvedLink { id, dst, status, cands, heading, old_dst, old_status, old_hok });
    }
    let mut sec_titles: HashMap<i64, Vec<String>> = HashMap::new();
    if !need_headings.is_empty() {
        let mut ids: Vec<i64> = need_headings.into_iter().collect();
        ids.sort_unstable();
        for chunk in ids.chunks(400) {
            let qs = vec!["?"; chunk.len()].join(",");
            let sql = format!("SELECT note_id, title FROM sections WHERE level > 0 AND note_id IN ({qs})");
            let mut st = tx.prepare(&sql)?;
            let rows = st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            for row in rows {
                let (nid, title) = row?;
                sec_titles.entry(nid).or_default().push(title);
            }
        }
    }
    let mut upd = tx.prepare_cached("UPDATE links SET dst=?1, status=?2, candidates=?3, heading_ok=?4 WHERE id=?5")?;
    for r in resolved {
        let hok = match (r.dst, r.heading.as_deref()) {
            (Some(d), Some(h)) if !h.trim().is_empty() => {
                let titles = sec_titles.get(&d).map(Vec::as_slice).unwrap_or(&[]);
                let lines = note_lines.get(&d).copied().unwrap_or(1);
                i64::from(check_heading_ok(h, lines, titles))
            }
            _ => 1,
        };
        if r.old_dst != r.dst || r.old_status != r.status || r.old_hok != hok || r.status == "ambiguous" {
            upd.execute(params![r.dst, r.status, r.cands, hok, r.id])?;
        }
    }
    Ok(())
}

/// Überträgt den `status` jeder Projektübersicht (`Projects/<P>/00 Overview.md`) auf `notes.project_status`.
fn update_project_statuses(tx: &Transaction) -> Result<()> {
    let mut by_proj: HashMap<String, Option<String>> = HashMap::new();
    {
        let mut st = tx.prepare_cached("SELECT path, project, status FROM notes WHERE ntype = 'overview' AND project IS NOT NULL ORDER BY path")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))?;
        for row in rows {
            let (path, proj, status) = row?;
            let np = NotePath::new(path);
            let norm = status.as_deref().and_then(crate::model::NoteStatus::parse).map(|s| s.as_str().to_string());
            if np.is_overview() {
                by_proj.insert(proj, norm);
            } else {
                by_proj.entry(proj).or_insert(norm);
            }
        }
    }
    let mut cur: Vec<(i64, Option<String>, Option<String>)> = Vec::new();
    {
        let mut st = tx.prepare_cached("SELECT id, project, project_status FROM notes")?;
        for row in st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
            cur.push(row?);
        }
    }
    let mut upd = tx.prepare_cached("UPDATE notes SET project_status = ?1 WHERE id = ?2")?;
    for (id, proj, old_ps) in cur {
        let want = proj.as_deref().and_then(|p| by_proj.get(p).cloned()).flatten();
        if old_ps != want {
            upd.execute(params![want, id])?;
        }
    }
    Ok(())
}

#[allow(dead_code)]
pub(crate) fn not_found(what: &'static str, q: &str) -> Error {
    Error::NotFound { what, query: q.to_string(), suggestions: Vec::new() }
}
