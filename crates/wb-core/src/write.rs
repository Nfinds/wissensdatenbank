//! Schreibweg (Vertrag §5, §14 A.2): `new`, `log`, `mv`. Jeder Befehl verweigert im Nur-Lese-Modus.
//!
//! - `new` legt exklusiv an (temporäre Datei, dann Hardlink auf das Ziel, der scheitert, wenn es
//!   das Ziel schon gibt): nie überschreiben, nie halbe Dateien.
//! - `log` hängt eine ganze Zeile unter exklusiver Dateisperre an (`File::lock`), mit einem
//!   einzigen Schreibaufruf und `fsync`; zwei gleichzeitige Schreiber verlieren keine Zeile.
//! - `mv` prüft erst alles Vorhersehbare (Ziel, Namen- und Pfadlänge, Ordner auf dem Weg),
//!   berechnet dann alle neuen Inhalte und schreibt sie samt Sicherung der alten als
//!   Zwischendateien nach `.wb-tmp/`, legt eine Liste der Schritte an (`.wb-mv-pending` in der
//!   Vault-Wurzel) und führt sie aus. Scheitert ein Schritt, nimmt es alle zurück. Bricht der
//!   Prozess ab, schließt das nächste Öffnen des Vaults (nicht im Nur-Lese-Modus) die Liste ab
//!   oder nimmt sie zurück; bricht er davor ab, ist nichts geändert (§19.1).
//! - Alle drei halten während des Schreibens eine Sperre für den ganzen Vault (`.wb-lock`,
//!   §19.2); ein zweiter Schreiber wartet kurz und endet sonst mit Exit 3.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use rusqlite::params;

use crate::error::{Error, Result};
use crate::model::*;
use crate::vault::Vault;

pub(crate) const PENDING: &str = ".wb-mv-pending";
/// Sperrdatei der Schreibbefehle (bleibt liegen; gesperrt wird die offene Datei, nicht ihr Dasein).
const LOCK: &str = ".wb-lock";
/// Ordner für Zwischendateien und Sicherungen.
const TMP_DIR: &str = ".wb-tmp";
/// Erste Zeile einer Liste dieser Fassung.
const HEADER: &str = "wb-mv 2";
/// Marke am Ende der Liste: zurücknehmen statt abschließen.
const UNDO: &str = "undo";
/// So lange wartet ein Schreibbefehl auf die Sperre.
const LOCK_WAIT_MS: u64 = 5000;

// ---------------- Datum ----------------

/// Heutiges Datum `JJJJ-MM-TT` in Ortszeit (unter Windows über `GetLocalTime`, sonst UTC).
/// `WB_TODAY` überschreibt den Wert (für Tests und Wiederholungen).
pub fn local_today() -> String {
    if let Ok(t) = std::env::var("WB_TODAY")
        && crate::query::days_from_date(&t).is_some()
    {
        return t;
    }
    let (y, m, d, _, _) = local_now();
    format!("{y:04}-{m:02}-{d:02}")
}

/// Uhrzeit `HH:MM` in Ortszeit.
pub fn local_time() -> String {
    let (_, _, _, h, min) = local_now();
    format!("{h:02}:{min:02}")
}

#[cfg(windows)]
fn local_now() -> (u16, u16, u16, u16, u16) {
    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        millis: u16,
    }
    unsafe extern "system" {
        fn GetLocalTime(st: *mut SystemTime);
    }
    let mut st = SystemTime { year: 0, month: 0, day_of_week: 0, day: 0, hour: 0, minute: 0, second: 0, millis: 0 };
    // SAFETY: GetLocalTime füllt nur die übergebene Struktur (kernel32, immer vorhanden).
    unsafe { GetLocalTime(&mut st) };
    (st.year, st.month, st.day, st.hour, st.minute)
}

#[cfg(not(windows))]
fn local_now() -> (u16, u16, u16, u16, u16) {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let date = crate::query::date_of_mtime(secs);
    let y = date[0..4].parse().unwrap_or(1970);
    let m = date[5..7].parse().unwrap_or(1);
    let d = date[8..10].parse().unwrap_or(1);
    let rem = secs.rem_euclid(86_400);
    (y, m, d, (rem / 3600) as u16, (rem % 3600 / 60) as u16)
}

// ---------------- Namen ----------------

const RESERVED: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2", "lpt3", "lpt4",
    "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Prüft einen Datei- oder Ordnernamen (ohne `.md`) für Windows.
fn check_name(name: &str) -> Result<()> {
    let bad = |m: String| Err(Error::Usage { message: m, hint: Some("ohne \\ / : * ? \" < > | und ohne Punkt oder Leerzeichen am Ende".into()) });
    if name.trim().is_empty() {
        return bad("leerer Name".into());
    }
    if let Some(c) = name.chars().find(|c| "\\/:*?\"<>|".contains(*c) || c.is_control()) {
        return bad(format!("Zeichen {c:?} ist in Dateinamen nicht erlaubt: {name}"));
    }
    if name.ends_with('.') || name.ends_with(' ') || name.starts_with(' ') {
        return bad(format!("Name beginnt oder endet mit Leerzeichen oder Punkt: {name:?}"));
    }
    if name.starts_with('.') {
        return bad(format!("versteckte Namen werden nicht indexiert: {name}"));
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
    if RESERVED.contains(&stem.as_str()) {
        return bad(format!("reservierter Name unter Windows: {name}"));
    }
    Ok(())
}

/// Vault-relativer Notizpfad aus einer Eingabe (`/` oder `\`, `.md` optional), jeder Teil geprüft.
fn note_path_from(input: &str) -> Result<NotePath> {
    let s = input.trim().trim_matches('"').replace('\\', "/");
    let b = s.as_bytes();
    if s.starts_with('/') || (b.len() >= 2 && b[1] == b':') {
        return Err(Error::Usage {
            message: format!("Ziel außerhalb des Vaults: {input}"),
            hint: Some("Pfad relativ zur Vault-Wurzel angeben, z. B. Projects/<Projekt>/<Name>".into()),
        });
    }
    let s = s.trim_start_matches("./").trim_end_matches('/');
    let s = s.strip_suffix(".md").or_else(|| s.strip_suffix(".MD")).unwrap_or(s);
    for part in s.split('/') {
        check_name(part)?;
    }
    Ok(NotePath::new(format!("{s}.md")))
}

fn ensure_writable(v: &Vault, action: &str) -> Result<()> {
    if v.read_only {
        return Err(Error::ReadOnly { action: action.into(), hint: None });
    }
    Ok(())
}

fn write_file(p: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = fs::File::create(p).map_err(|e| Error::io(p, e))?;
    f.write_all(bytes).map_err(|e| Error::io(p, e))?;
    f.sync_all().map_err(|e| Error::io(p, e))
}

/// Legt `dest` exklusiv an; `false`, wenn es die Datei schon gibt.
fn create_new(root: &Path, dest: &Path, bytes: &[u8]) -> Result<bool> {
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    }
    let tmp = tmp_file(root, "new")?;
    write_file(&tmp, bytes)?;
    let r = match fs::hard_link(&tmp, dest) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        // Dateisystem ohne Hardlinks: prüfen und umbenennen (nicht ganz wettlauffrei, aber nie halb).
        Err(_) if !dest.exists() => fs::rename(&tmp, dest).map(|_| true).map_err(|e| Error::io(dest, e)),
        Err(_) => Ok(false),
    };
    let _ = fs::remove_file(&tmp);
    r
}

// ---------------- new ----------------

/// Vorlage einer neuen Notiz.
fn template(n: &NewNote, title: &str, date: &str) -> String {
    let mut s = String::from("---\n");
    s.push_str(&format!("type: {}\n", n.note_type.as_str()));
    if let Some(st) = n.status {
        s.push_str(&format!("status: {st}\n"));
    }
    s.push_str(&format!("checked_on: {date}\n"));
    if let Some(vol) = &n.volatility {
        s.push_str(&format!("volatility: {vol}\n"));
    }
    if let Some(exp) = &n.expires_on {
        s.push_str(&format!("expires_on: {exp}\n"));
    }
    if !n.tags.is_empty() {
        s.push_str(&format!("tags: {}\n", crate::frontmatter::render_inline_list_yaml(&n.tags)));
    }
    if !n.aliases.is_empty() {
        s.push_str(&format!("aliases: {}\n", crate::frontmatter::render_inline_list_yaml(&n.aliases)));
    }
    match n.note_type {
        NoteType::Overview => {
            let paths: Vec<String> = n.paths.iter().map(|p| format!("\"{}\"", p.replace('\\', "/").replace('"', ""))).collect();
            s.push_str(&format!("paths: [{}]\n", paths.join(", ")));
        }
        NoteType::Source => {
            if let Some(u) = &n.source_url {
                s.push_str(&format!("source_url: {u}\n"));
            }
        }
        _ => {}
    }
    s.push_str("---\n");
    if let Some(body) = &n.body {
        let body_lf = body.replace("\r\n", "\n");
        let trimmed_start = body_lf.trim_start_matches('\n');
        if trimmed_start.starts_with("# ") {
            s.push_str(trimmed_start);
        } else {
            s.push_str(&format!("# {title}\n\n"));
            s.push_str(trimmed_start);
        }
        if !s.ends_with('\n') {
            s.push('\n');
        }
    } else {
        s.push_str(&format!("# {title}\n\n"));
        match n.note_type {
            NoteType::Overview => s.push_str("## Stand\n\n## Offene Punkte\n\n## Themen\n"),
            NoteType::Source => s.push_str("## Inhalt\n"),
            _ => s.push_str("## Stand\n\n## Offen\n"),
        }
    }
    s
}

// ---------------- Pre-Write Secret Gate, Unified Diff & Locked Git ----------------

fn check_secret_gate(findings: Vec<(u32, &'static str)>, allow_secret_suspect: bool) -> Result<()> {
    if !allow_secret_suspect && !findings.is_empty() {
        return Err(Error::SecretSuspect { findings });
    }
    Ok(())
}

/// Prüft alle per Diff neu eingefügten/geänderten Zeilen auf Geheimnisse (mit 1-basierter Zielzeile).
fn scan_diff_secrets(old_lf: &str, new_lf: &str) -> Vec<(u32, &'static str)> {
    let diff = similar::TextDiff::from_lines(old_lf, new_lf);
    let mut out = Vec::new();
    for change in diff.iter_all_changes() {
        if change.tag() == similar::ChangeTag::Insert
            && let Some(idx) = change.new_index()
            && let Some(cls) = crate::secrets::classify_line(change.value().trim_end_matches(['\n', '\r']))
        {
            out.push((idx as u32 + 1, cls));
        }
    }
    out
}

/// Unified-Diff zweier LF-normalisierter Texte via `similar`.
fn unified_diff(label: &str, old_lf: &str, new_lf: &str) -> String {
    if old_lf == new_lf {
        return String::new();
    }
    similar::TextDiff::from_lines(old_lf, new_lf)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{label}"), &format!("b/{label}"))
        .to_string()
}

fn git_first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("unbekannter Git-Fehler")
        .chars()
        .take(180)
        .collect()
}

fn git_is_tracked(root: &Path, rel_path: &str) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "--error-unmatch", "--"])
        .arg(rel_path)
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Selektiver Git-Commit strikt auf die angegebenen Pfade (nie `git add -A`), innerhalb von `.wb-lock`.
/// Prüft bei entfernten Pfaden (`wb mv`) vorab per `git ls-files`, damit das Umbenennen einer
/// unversionierten Datei nie das Staging sprengt. Liefert bei Fehlern eine Warnung für `stderr`.
fn git_commit_locked(
    root: &Path,
    present_files: &[String],
    removed_files: &[String],
    case_only_rename: Option<(&str, &str)>,
    msg: &str,
) -> Option<String> {
    if !root.join(".git").exists() {
        return None;
    }
    let mut present: Vec<String> = Vec::new();
    for f in present_files {
        if !f.is_empty() && !present.contains(f) {
            present.push(f.clone());
        }
    }
    let mut removed: Vec<String> = Vec::new();
    for f in removed_files {
        if !f.is_empty() && !removed.contains(f) && git_is_tracked(root, f) {
            removed.push(f.clone());
        }
    }
    let mut all_paths: Vec<String> = present.clone();
    for f in &removed {
        if !all_paths.contains(f) {
            all_paths.push(f.clone());
        }
    }
    let mut is_case_rename_tracked = false;
    if let Some((from, to)) = case_only_rename
        && git_is_tracked(root, from)
    {
        is_case_rename_tracked = true;
        let _ = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["rm", "--cached", "--quiet", "--"])
            .arg(from)
            .output();
        if !all_paths.iter().any(|p| p == from) {
            all_paths.push(from.to_string());
        }
        if !present.iter().any(|p| p == to) {
            present.push(to.to_string());
        }
        if !all_paths.iter().any(|p| p == to) {
            all_paths.push(to.to_string());
        }
    }
    if all_paths.is_empty() {
        return None;
    }
    if !present.is_empty() {
        let mut add = std::process::Command::new("git");
        add.arg("-C").arg(root).arg("add").arg("--");
        for f in &present {
            add.arg(f);
        }
        match add.output() {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let detail = if !o.stderr.is_empty() { git_first_line(&o.stderr) } else { git_first_line(&o.stdout) };
                return Some(format!("git add fehlgeschlagen: {detail}"));
            }
            Err(e) => return Some(format!("git nicht ausführbar: {e}")),
        }
    }
    if !removed.is_empty() {
        let mut rm = std::process::Command::new("git");
        rm.arg("-C").arg(root).args(["rm", "--cached", "--quiet", "--"]);
        for f in &removed {
            rm.arg(f);
        }
        match rm.output() {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                let detail = if !o.stderr.is_empty() { git_first_line(&o.stderr) } else { git_first_line(&o.stdout) };
                return Some(format!("git rm --cached fehlgeschlagen: {detail}"));
            }
            Err(e) => return Some(format!("git nicht ausführbar: {e}")),
        }
    }
    let mut status = std::process::Command::new("git");
    status.arg("-C").arg(root).args(["status", "--porcelain", "--"]);
    for f in &all_paths {
        status.arg(f);
    }
    if let Ok(o) = status.output()
        && o.status.success()
        && o.stdout.iter().all(|b| b.is_ascii_whitespace())
    {
        return None;
    }
    let clean_msg: String = strip_controls(msg).split_whitespace().collect::<Vec<_>>().join(" ").chars().take(120).collect();
    let clean_msg = if clean_msg.is_empty() { "wb: update".to_string() } else { clean_msg };
    let mut commit = std::process::Command::new("git");
    commit.arg("-C").arg(root).arg("commit").arg("-m").arg(&clean_msg);
    if !is_case_rename_tracked {
        commit.arg("--");
        for f in &all_paths {
            commit.arg(f);
        }
    }
    match commit.output() {
        Ok(o) if o.status.success() => None,
        Ok(o) => {
            let detail = if !o.stderr.is_empty() { git_first_line(&o.stderr) } else { git_first_line(&o.stdout) };
            Some(format!("git commit fehlgeschlagen: {detail}"))
        }
        Err(e) => Some(format!("git nicht ausführbar: {e}")),
    }
}

/// Ein Feld, das in genau einer Zeile von Frontmatter oder Überschrift landet, darf keinen
/// Zeilenumbruch tragen. `field` nennt den Schalter für die Fehlermeldung (`--url`, `--path`, `Titel`).
fn single_line(field: &str, value: &str) -> Result<()> {
    if value.contains(['\n', '\r']) {
        return Err(Error::Usage {
            message: format!("{field} enthält einen Zeilenumbruch"),
            hint: Some(format!("{field} in einer Zeile angeben")),
        });
    }
    Ok(())
}

/// Steuerzeichen beim Schreiben entfernen (§19.5): C0/C1, Richtungssteuerung (U+202A–202E,
/// U+2066–2069, U+200E/F); Zeilen- und Absatztrenner U+2028/9 werden zu Leerzeichen.
pub(crate) fn strip_controls(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\u{2028}' | '\u{2029}' => Some(' '),
            '\t' | '\n' => Some(c),
            c if c.is_control() || is_bidi_control(c) => None,
            c => Some(c),
        })
        .collect()
}

/// Unsichtbare Richtungssteuerung.
pub fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Datum, das es gibt (`2026-02-30` nicht).
fn valid_date(d: &str) -> bool {
    d.len() == 10 && crate::query::days_from_date(d).is_some_and(|n| crate::query::date_from_days(n) == d)
}

/// Beschreibung eines Links als Alias: eine Zeile, ohne die Zeichen, die einen Wikilink beenden
/// oder teilen (`|`, `[`, `]`).
fn link_text(s: &str) -> Option<String> {
    let t = strip_controls(s).split_whitespace().collect::<Vec<_>>().join(" ");
    let t = t.replace('|', "/").replace('[', "(").replace(']', ")");
    (!t.is_empty()).then_some(t)
}

/// Trägt eine neue Themennotiz in der Übersicht ihres Projekts ein (§23.1).
/// Liefert `(Zeile des Links, Datei geändert)`. Mit `create_topics_section = true` wird
/// bei fehlendem Abschnitt „Themen“ automatisch `## Themen` am Dateiende angehängt.
fn link_in_overview(v: &Vault, overview: &NotePath, target: &str, entry: &str, create_topics_section: bool) -> (Option<u32>, bool) {
    let p = crate::query::fs_path(v, overview);
    let Ok(bytes) = fs::read(&p) else { return (None, false) };
    let bom = bytes.starts_with(b"\xEF\xBB\xBF");
    let Ok(text) = std::str::from_utf8(&bytes[if bom { 3 } else { 0 }..]) else { return (None, false) };
    let sp = crate::frontmatter::split(text);
    let body = &text[sp.body_offset..];
    let all = crate::markdown::lines(text);
    let parsed_body = crate::markdown::parse_body(&all, body, sp.body_line);
    let (full, stem) = (path_key(target), path_key(target.rsplit('/').next().unwrap_or(target)));
    let known = crate::links::parse_wikilinks_with_ranges(body, sp.body_offset, sp.body_line, &parsed_body.code_ranges)
        .into_iter()
        .find(|l| {
            let k = path_key(&l.target);
            k == full || k == stem
        });
    if let Some(l) = known {
        return (Some(l.line), false);
    }
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let secs = parsed_body.sections;
    let Some(sec) = secs.iter().find(|s| s.level > 0 && s.kind == SectionKind::Topics) else {
        if !create_topics_section {
            return (None, false);
        }
        let mut out = String::with_capacity(text.len() + entry.len() + 32);
        if bom {
            out.push('\u{feff}');
        }
        out.push_str(text);
        if !text.is_empty() && !text.ends_with('\n') {
            out.push_str(nl);
        }
        if !text.trim().is_empty() && !text.ends_with("\n\n") && !text.ends_with("\r\n\r\n") {
            out.push_str(nl);
        }
        out.push_str("## Themen");
        out.push_str(nl);
        out.push_str(nl);
        let item = entry.strip_prefix("- ").unwrap_or(entry);
        out.push_str(&format!("- {item}{nl}"));
        let linked_line = out.strip_prefix('\u{feff}').unwrap_or(&out).lines().count() as u32;
        let Ok(tmp) = tmp_file(&v.root, "link") else { return (None, false) };
        if write_file(&tmp, out.as_bytes()).and_then(|_| rename_retry(&tmp, &p)).is_err() {
            let _ = fs::remove_file(&tmp);
            return (None, false);
        }
        return (Some(linked_line), true);
    };
    if sec.line_end != sec.own_end {
        return (None, false); // Unterabschnitte: in welche Gruppe der Link gehört, entscheidet der Schreiber
    }
    let indent = |l: &str| l.len() - l.trim_start().len();
    let is_item = |l: &str| ["- ", "* ", "+ "].iter().any(|b| l.trim_start().starts_with(b));
    // Letzte Listenzeile und die letzte mit der geringsten Einrückung (ihr Aufzählungszeichen gilt).
    let (mut last, mut top): (Option<u32>, Option<(usize, u32)>) = (None, None);
    let mut fence: Option<(u8, usize)> = None;
    for ln in sec.line_start + 1..=sec.own_end {
        let line = all[(ln - 1) as usize];
        if let Some((ch, len)) = crate::links::fence_marker(line) {
            match fence {
                None => fence = Some((ch, len)),
                Some((fc, fl)) if fc == ch && len >= fl => fence = None,
                _ => {}
            }
            continue;
        }
        if fence.is_none() && is_item(line) {
            last = Some(ln);
            if top.is_none_or(|(i, _)| indent(line) <= i) {
                top = Some((indent(line), ln));
            }
        }
    }
    let (after, bullet, empty) = match (last, top) {
        (Some(mut end), Some((ind, t))) => {
            // eingerückte Folgezeilen gehören zum letzten Listenpunkt
            while end < sec.own_end && all[end as usize].starts_with([' ', '\t']) && !all[end as usize].trim().is_empty() {
                end += 1;
            }
            (end, all[(t - 1) as usize][..ind + 2].to_string(), false)
        }
        _ if sec.own_end == sec.line_start => (sec.line_start, "- ".to_string(), true),
        _ => return (None, false), // Text ohne Liste (Tabelle, Absatz)
    };
    let item = entry.strip_prefix("- ").unwrap_or(entry);
    let mut out = String::with_capacity(text.len() + entry.len() + 8);
    if bom {
        out.push('\u{feff}');
    }
    for (i, raw) in text.split_inclusive('\n').enumerate() {
        out.push_str(raw);
        if i as u32 + 1 != after {
            continue;
        }
        if !raw.ends_with('\n') {
            out.push_str(nl);
        }
        if empty {
            out.push_str(nl);
        }
        out.push_str(&format!("{bullet}{item}{nl}"));
        if empty && all.get(after as usize).is_some_and(|l| !l.trim().is_empty()) {
            out.push_str(nl);
        }
    }
    let Ok(tmp) = tmp_file(&v.root, "link") else { return (None, false) };
    if write_file(&tmp, out.as_bytes()).and_then(|_| rename_retry(&tmp, &p)).is_err() {
        let _ = fs::remove_file(&tmp);
        return (None, false);
    }
    (Some(after + 1 + u32::from(empty)), true)
}

pub(crate) fn new_note(v: &Vault, n: &NewNote) -> Result<NewNoteReport> {
    ensure_writable(v, "wb new")?;
    let mut cleaned_tags = Vec::new();
    for t in &n.tags {
        let s = strip_controls(t);
        single_line("--tag", &s)?;
        let clean = crate::text::nfc(s.trim().trim_start_matches('#').trim()).to_lowercase();
        if clean.is_empty() {
            return Err(Error::usage("leerer Wert bei --tag"));
        }
        if !cleaned_tags.contains(&clean) {
            cleaned_tags.push(clean);
        }
    }
    let mut cleaned_aliases = Vec::new();
    for a in &n.aliases {
        let s = strip_controls(a);
        single_line("--aliases", &s)?;
        let clean = s.trim().to_string();
        if clean.is_empty() {
            return Err(Error::usage("leerer Wert bei --aliases"));
        }
        if !cleaned_aliases.contains(&clean) {
            cleaned_aliases.push(clean);
        }
    }
    let volatility = match &n.volatility {
        None => None,
        Some(vol) => {
            let v_clean = strip_controls(vol).trim().to_ascii_lowercase();
            if !matches!(v_clean.as_str(), "low" | "normal" | "high") {
                return Err(Error::Usage {
                    message: format!("unbekannte Flüchtigkeit: {vol}"),
                    hint: Some("low | normal | high".into()),
                });
            }
            Some(v_clean)
        }
    };
    let expires_on = match &n.expires_on {
        None => None,
        Some(d) => {
            let d_clean = strip_controls(d).trim().to_string();
            if !valid_date(&d_clean) {
                return Err(Error::usage(format!("kein Datum bei --expires-on: {d_clean} (JJJJ-MM-TT)")));
            }
            Some(d_clean)
        }
    };
    let folder = match &n.folder {
        None => None,
        Some(raw) => {
            if n.note_type == NoteType::Overview {
                return Err(Error::Usage {
                    message: "--folder gilt nicht für Projektübersichten (00 Overview.md)".into(),
                    hint: Some("Übersichten liegen immer direkt unter Projects/<Projekt>/00 Overview.md".into()),
                });
            }
            let s = strip_controls(raw).trim().replace('\\', "/");
            if s.starts_with('/') || (s.len() >= 2 && s.as_bytes()[1] == b':') {
                return Err(Error::usage(format!("--folder muss relativ sein: {raw}")));
            }
            let s = s.trim_start_matches("./").trim_matches('/').to_string();
            if s.is_empty() {
                return Err(Error::usage("leerer Wert bei --folder"));
            }
            for seg in s.split('/') {
                check_name(seg)?;
            }
            Some(s)
        }
    };
    let n = &NewNote {
        title: n.title.as_deref().map(strip_controls),
        project: n.project.as_deref().map(strip_controls),
        paths: n.paths.iter().map(|p| strip_controls(p)).collect(),
        source_url: n.source_url.as_deref().map(strip_controls),
        body: n.body.as_deref().map(strip_controls),
        volatility,
        expires_on,
        tags: cleaned_tags,
        aliases: cleaned_aliases,
        folder,
        ..n.clone()
    };
    if !matches!(n.note_type, NoteType::Overview | NoteType::Topic | NoteType::Source) {
        return Err(Error::Usage { message: format!("Notizart {} kann man nicht anlegen", n.note_type), hint: Some("overview | topic | source".into()) });
    }
    if n.summary.is_some() && n.note_type != NoteType::Topic {
        return Err(Error::Usage {
            message: format!("--summary gilt nur für Themennotizen, nicht für {}", n.note_type),
            hint: Some("die Beschreibung steht im Link der Übersicht: wb new <Titel> -p <Projekt> --summary <Satz>".into()),
        });
    }
    let summary = n.summary.as_deref().and_then(link_text);
    let date = n.date.clone().unwrap_or_else(local_today);
    if !valid_date(&date) {
        return Err(Error::usage(format!("kein Datum: {date} (JJJJ-MM-TT, den Tag muss es geben)")));
    }
    if let Some(u) = &n.source_url {
        single_line("--url", u)?;
    }
    for p in &n.paths {
        single_line("--path", p)?;
    }
    // Pre-Write-Geheimnis-Gate früh prüfen (vor Sperre/Platte), damit bei Exit 2 nichts angelegt wird.
    if let Some(b) = &n.body {
        check_secret_gate(crate::secrets::scan(b), n.allow_secret_suspect)?;
    }
    if let Some(s) = &summary {
        check_secret_gate(crate::secrets::scan(s), n.allow_secret_suspect)?;
    }

    let _lock = begin_write(v, "wb new")?;
    v.sync()?;
    // Projekt: vorhandenes Projekt in seiner Schreibweise, sonst nur für eine neue Übersicht.
    let project = match (&n.project, n.note_type) {
        (_, NoteType::Source) => None,
        (None, _) => return Err(Error::Usage { message: "Projekt fehlt".into(), hint: Some("-p <Projekt>".into()) }),
        (Some(p), t) => {
            let known = v.projects()?;
            let f = crate::text::fold(p);
            match known.iter().find(|k| crate::text::fold(&k.name) == f) {
                Some(k) => Some(k.name.clone()),
                None if t == NoteType::Overview => {
                    check_name(p.trim())?;
                    Some(p.trim().to_string())
                }
                None => {
                    let mut sugg: Vec<String> = known.iter().filter(|k| crate::text::fold(&k.name).contains(&f)).map(|k| k.name.clone()).collect();
                    sugg.truncate(5);
                    return Err(Error::NotFound { what: "Projekt", query: p.clone(), suggestions: sugg });
                }
            }
        }
    };
    let title = match (&n.title, n.note_type, &project) {
        (Some(t), _, _) if !t.trim().is_empty() => t.trim().to_string(),
        (_, NoteType::Overview, Some(p)) => p.clone(),
        _ => return Err(Error::Usage { message: "Titel fehlt".into(), hint: Some("wb new <Titel> -p <Projekt>".into()) }),
    };
    single_line("Titel", &title)?;
    let rel = match (n.note_type, &project, &n.folder) {
        (NoteType::Overview, Some(p), _) => format!("Projects/{p}/00 Overview"),
        (NoteType::Topic, Some(p), Some(sub)) => {
            check_name(&title)?;
            format!("Projects/{p}/{sub}/{title}")
        }
        (NoteType::Topic, Some(p), None) => {
            check_name(&title)?;
            format!("Projects/{p}/{title}")
        }
        (_, _, Some(sub)) => {
            check_name(&title)?;
            format!("Sources/Web/{sub}/{title}")
        }
        _ => {
            check_name(&title)?;
            format!("Sources/Web/{title}")
        }
    };
    let path = note_path_from(&rel)?;
    check_target(&v.root, &path)?;
    let full = v.root.join(path.as_str());
    let exists = |what: &str| Error::Usage { message: format!("{what} gibt es schon: {path}"), hint: Some(format!("wb read \"{}\"", path.without_ext())) };
    // Gleicher Name in anderer Schreibweise (Umlaute, Groß/Klein) wäre für Links mehrdeutig.
    let folded = crate::text::fold(path.without_ext());
    match crate::query::resolve(v, path.without_ext()) {
        Ok(found) if crate::text::fold(found.without_ext()) == folded => return Err(exists("Notiz")),
        Err(Error::Ambiguous { .. }) => return Err(exists("Notiz")),
        _ => {}
    }
    let content = template(n, &title, &date);
    // Vollständiger Pre-Write-Geheimnis-Check auf das gesamte gerenderte Dokument (inkl. Frontmatter).
    check_secret_gate(crate::secrets::scan(&content), n.allow_secret_suspect)?;

    // Dublettenprüfung im selben Projekt (Titel-Jaccard >= 0,55 + 64-Bit-SimHash).
    let near_duplicates = crate::check::find_near_duplicates_for_new(v, project.as_deref(), n.note_type, &title, n.body.as_deref())?;
    if n.strict_dedup && !near_duplicates.is_empty() {
        return Err(Error::Usage {
            message: format!("mögliche Dublette im Projekt erkannt (--strict-dedup): {}", near_duplicates.join(", ")),
            hint: Some("bestehende Notiz mit `wb read` prüfen oder ohne --strict-dedup anlegen".into()),
        });
    }

    if !create_new(&v.root, &full, content.as_bytes())? {
        return Err(exists("Datei"));
    }
    let link = format!("[[{}]]", path.without_ext());
    let overview = project.as_ref().filter(|_| n.note_type != NoteType::Overview).map(|p| NotePath::new(format!("Projects/{p}/00 Overview.md")));
    let entry = overview.as_ref().map(|_| match &summary {
        Some(s) => format!("- [[{}|{s}]]", path.without_ext()),
        None => format!("- {link}"),
    });
    // Die Notiz ist angelegt; scheitert das Eintragen, bleibt es beim Hinweis (kein Fehler).
    let (linked_line, overview_modified) = match (&overview, &entry) {
        (Some(o), Some(e)) if !n.no_link => link_in_overview(v, o, path.without_ext(), e, n.create_topics_section),
        _ => (None, false),
    };
    v.sync()?;
    let git_warning = if !n.no_git && v.root.join(".git").exists() {
        let mut files = vec![path.as_str().to_string()];
        if overview_modified
            && let Some(o) = &overview
        {
            files.push(o.as_str().to_string());
        }
        git_commit_locked(&v.root, &files, &[], None, &format!("wb new: {}", path.without_ext()))
    } else {
        None
    };
    Ok(NewNoteReport { link, path, overview, entry, linked_line, near_duplicates, git_warning })
}

// ---------------- log ----------------

/// `HH:MM` mit 00–23 und 00–59.
fn valid_time(t: &str) -> bool {
    let b = t.as_bytes();
    t.len() == 5 && b[2] == b':' && b.iter().enumerate().all(|(i, c)| i == 2 || c.is_ascii_digit()) && t[..2] < *"24" && t[3..] < *"60"
}

pub(crate) fn append_journal(v: &Vault, e: &NewJournalEntry) -> Result<JournalWrite> {
    ensure_writable(v, "wb log")?;
    let date = e.date.clone().unwrap_or_else(local_today);
    if !valid_date(&date) {
        return Err(Error::usage(format!("kein Datum: {date} (JJJJ-MM-TT, den Tag muss es geben)")));
    }
    if let Some(t) = &e.time
        && !valid_time(t)
    {
        return Err(Error::usage(format!("keine Uhrzeit: {t} (HH:MM)")));
    }
    let agent = match &e.agent {
        None => None,
        Some(a) => {
            let s = strip_controls(a);
            single_line("--agent", &s)?;
            let s = s.trim().replace(['[', ']'], "");
            if s.is_empty() {
                return Err(Error::usage("leerer Wert bei --agent"));
            }
            Some(s)
        }
    };
    let text: String = strip_controls(&e.text).split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return Err(Error::Usage { message: "leerer Journaltext".into(), hint: Some("wb log \"Text\" oder Text über stdin".into()) });
    }
    // Pre-Write-Geheimnis-Gate früh prüfen (vor Sperre/Platte).
    check_secret_gate(crate::secrets::scan(&text), e.allow_secret_suspect)?;

    let _lock = begin_write(v, "wb log")?;
    let mut raw_notes: Vec<&str> = Vec::new();
    if let Some(a) = &e.note {
        raw_notes.push(a.as_str());
    }
    for a in &e.notes {
        raw_notes.push(a.as_str());
    }
    let mut resolved_notes: Vec<NotePath> = Vec::new();
    if !raw_notes.is_empty() {
        v.sync()?;
        for a in raw_notes {
            let p = crate::query::resolve_exact(v, a)?;
            if !resolved_notes.contains(&p) {
                resolved_notes.push(p);
            }
        }
    }
    let mut line = format!("- {date}");
    if let Some(t) = &e.time {
        line.push_str(&format!(" {t}"));
    }
    if let Some(ag) = &agent {
        line.push_str(&format!(" [{ag}]"));
    }
    for p in &resolved_notes {
        line.push_str(&format!(" [[{}]]", p.without_ext()));
    }
    line.push_str(&format!(" {text}\n"));
    // Vollständige Zeile nochmals gegen das Geheimnis-Gate prüfen.
    check_secret_gate(crate::secrets::scan(&line), e.allow_secret_suspect)?;

    let file = NotePath::new(format!("Journal/{}.md", &date[..7]));
    let full = v.root.join(file.as_str());
    if let Some(d) = full.parent() {
        fs::create_dir_all(d).map_err(|e| Error::io(d, e))?;
    }
    let io = |err| Error::io(&full, err);
    let mut f = fs::OpenOptions::new().read(true).append(true).create(true).open(&full).map_err(io)?;
    f.lock().map_err(io)?;
    // Unter der Sperre: Ende prüfen (fehlender Zeilenumbruch nach Handbearbeitung), Zeilen zählen.
    let mut old = Vec::new();
    f.seek(SeekFrom::Start(0)).map_err(io)?;
    f.read_to_end(&mut old).map_err(io)?;
    let mut buf = Vec::with_capacity(line.len() + 1);
    if !old.is_empty() && !old.ends_with(b"\n") {
        buf.push(b'\n');
    }
    buf.extend_from_slice(line.as_bytes());
    f.write_all(&buf).map_err(io)?;
    f.sync_data().map_err(io)?;
    let line_no = old.iter().filter(|&&b| b == b'\n').count() as u32 + 1 + u32::from(!old.is_empty() && !old.ends_with(b"\n"));
    drop(f);
    let git_warning = if !e.no_git && v.root.join(".git").exists() {
        let mut files = vec![file.as_str().to_string()];
        for p in &resolved_notes {
            if v.root.join(p.as_str()).exists() {
                files.push(p.as_str().to_string());
            }
        }
        git_commit_locked(&v.root, &files, &[], None, &format!("wb: {text}"))
    } else {
        None
    };
    Ok(JournalWrite { file, line: line_no, text: line.trim_end().to_string(), git_warning })
}

// ---------------- Sperre, Zwischendateien ----------------

/// Sperre eines Schreibbefehls für den ganzen Vault (§19.2). Fällt mit dem Wert oder dem Prozess.
pub(crate) struct WriteLock {
    _file: fs::File,
}

fn lock_file(root: &Path) -> Result<fs::File> {
    let p = root.join(LOCK);
    fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&p).map_err(|e| Error::io(&p, e))
}

/// Sperre ohne Warten; `None`, wenn ein anderer Schreibbefehl sie hält.
fn try_lock(root: &Path) -> Result<Option<WriteLock>> {
    let f = lock_file(root)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(WriteLock { _file: f })),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(Error::io(root.join(LOCK), e)),
    }
}

fn lock_wait() -> Duration {
    let ms = if cfg!(debug_assertions) { std::env::var("WB_LOCK_WAIT_MS").ok().and_then(|x| x.parse().ok()) } else { None };
    Duration::from_millis(ms.unwrap_or(LOCK_WAIT_MS))
}

/// Sperre mit kurzem Warten; danach Exit 3 mit Hinweis, ohne etwas anzulegen.
fn lock(root: &Path, action: &str) -> Result<WriteLock> {
    let wait = lock_wait();
    let t0 = Instant::now();
    loop {
        if let Some(l) = try_lock(root)? {
            return Ok(l);
        }
        if t0.elapsed() >= wait {
            return Err(Error::Vault {
                message: format!("{action}: ein anderer Schreibbefehl läuft in diesem Vault (nach {} s aufgegeben)", wait.as_secs()),
                hint: Some(format!("später erneut ausführen; nichts wurde geändert (Sperre {})", root.join(LOCK).display())),
            });
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Zwischendatei im Ordner `.wb-tmp` der Vault-Wurzel: kurzer Name, unabhängig von der Länge
/// des Notiznamens, und auf demselben Laufwerk wie jede Notiz (Umbenennen bleibt atomar).
fn tmp_file(root: &Path, tag: &str) -> Result<PathBuf> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = root.join(TMP_DIR);
    fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    Ok(dir.join(format!("{tag}-{}-{nonce}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed))))
}

/// Verwaiste Zwischendateien abgebrochener Schreibbefehle entfernen (§19.5): den Ordner
/// `.wb-tmp` und Reste älterer Fassungen (`.<Name>.md.wbtmp-…` neben den Notizen). Nur unter
/// der Sperre aufrufen und nur ohne ausstehende Liste.
fn cleanup_temps(root: &Path) {
    if let Ok(rd) = fs::read_dir(root.join(TMP_DIR)) {
        for e in rd.flatten() {
            let _ = fs::remove_file(e.path());
        }
    }
    let walk = walkdir::WalkDir::new(root).follow_links(false).into_iter().filter_entry(|e| {
        e.depth() == 0 || !e.file_type().is_dir() || !e.file_name().to_string_lossy().starts_with('.')
    });
    for e in walk.flatten() {
        let n = e.file_name().to_string_lossy();
        if e.file_type().is_file() && n.starts_with('.') && n.contains(".wbtmp-") {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Fehler der Schreibbefehle, solange ein unterbrochenes `mv` hängt (§19.1).
fn stuck_error(root: &Path, e: &Error) -> Error {
    Error::Vault {
        message: format!("unterbrochenes wb mv lässt sich weder abschließen noch zurücknehmen ({}): {e}", root.join(PENDING).display()),
        hint: Some(format!(
            "Ursache beheben (Datei in einem anderen Programm schließen, Schreibrechte prüfen), dann heilt `wb sync`; Sicherungen liegen in {}",
            root.join(TMP_DIR).display()
        )),
    }
}

/// Beginn jedes Schreibbefehls: Nur-Lese-Schutz, Sperre, hängendes `mv` abschließen oder
/// zurücknehmen, Reste wegräumen.
fn begin_write(v: &Vault, action: &str) -> Result<WriteLock> {
    ensure_writable(v, action)?;
    let l = lock(&v.root, action)?;
    if v.root.join(PENDING).exists() {
        recover(&v.root).map_err(|e| stuck_error(&v.root, &e))?;
    }
    cleanup_temps(&v.root);
    Ok(l)
}

/// Beim Öffnen (nicht im Nur-Lese-Modus): liegt eine Liste und hält niemand die Sperre, das
/// unterbrochene `mv` abschließen oder zurücknehmen. Gelingt beides nicht, kommt der Text der
/// `note:`-Zeile zurück; Lesebefehle laufen weiter.
pub(crate) fn recover_at_open(root: &Path) -> Option<String> {
    if !root.join(PENDING).exists() {
        return None;
    }
    let held = match try_lock(root) {
        Ok(Some(l)) => l,
        Ok(None) => return None, // ein `mv` läuft gerade
        Err(e) => return Some(format!("{e}")),
    };
    let r = recover(root);
    drop(held);
    match r {
        Ok(_) => None,
        Err(e) => Some(format!(
            "unterbrochenes wb mv hängt ({}): {e}; der Index kann einen halben Umzug zeigen, `wb sync` versucht es erneut",
            root.join(PENDING).display()
        )),
    }
}

// ---------------- mv ----------------

/// Sicherung einer Datei vor dem Überschreiben.
#[derive(Clone, Debug, PartialEq)]
enum Bak {
    /// Die Datei gab es vorher nicht.
    New,
    /// Ursprünglicher Inhalt in dieser Datei (relativ zur Vault-Wurzel).
    File(String),
    /// Liste einer älteren Fassung ohne Sicherung: nicht zurücknehmbar.
    Unknown,
}

impl Bak {
    fn field(&self) -> &str {
        match self {
            Bak::New => "-",
            Bak::File(f) => f,
            Bak::Unknown => "?",
        }
    }
    fn parse(s: &str) -> Bak {
        match s {
            "-" => Bak::New,
            "?" => Bak::Unknown,
            f => Bak::File(f.to_string()),
        }
    }
}

/// Ein Schritt der Ausführungsliste (Pfade relativ zur Vault-Wurzel, `/`).
#[derive(Debug)]
enum Op {
    /// Ordner anlegen, den es vorher nicht gab.
    Mkdir { dir: String },
    /// Temporäre Datei über das Ziel legen.
    Replace { tmp: String, dest: String, bak: Bak },
    /// Datei umbenennen (wenn die Quelle noch da und das Ziel frei ist).
    Rename { from: String, to: String },
    /// Datei löschen, falls vorhanden.
    Remove { path: String, bak: Bak },
}

impl Op {
    fn line(&self) -> String {
        match self {
            Op::Mkdir { dir } => format!("mkdir\t{dir}"),
            Op::Replace { tmp, dest, bak } => format!("replace\t{tmp}\t{dest}\t{}", bak.field()),
            Op::Rename { from, to } => format!("rename\t{from}\t{to}"),
            Op::Remove { path, bak } => format!("remove\t{path}\t{}", bak.field()),
        }
    }
    fn parse(l: &str) -> Option<Op> {
        let p: Vec<&str> = l.split('\t').collect();
        let s = |x: &&str| x.to_string();
        match p.as_slice() {
            ["mkdir", d] => Some(Op::Mkdir { dir: s(d) }),
            ["replace", t, d, b] => Some(Op::Replace { tmp: s(t), dest: s(d), bak: Bak::parse(b) }),
            ["replace", t, d] => Some(Op::Replace { tmp: s(t), dest: s(d), bak: Bak::Unknown }),
            ["rename", f, t] => Some(Op::Rename { from: s(f), to: s(t) }),
            ["remove", p, b] => Some(Op::Remove { path: s(p), bak: Bak::parse(b) }),
            ["remove", p] => Some(Op::Remove { path: s(p), bak: Bak::Unknown }),
            _ => None,
        }
    }
    /// Vorwärts; idempotent: zweimal ausführen schadet nicht.
    fn run(&self, root: &Path) -> Result<()> {
        match self {
            Op::Mkdir { dir } => {
                let d = root.join(dir);
                fs::create_dir_all(&d).map_err(|e| Error::io(&d, e))?;
            }
            Op::Replace { tmp, dest, .. } => {
                let (t, d) = (root.join(tmp), root.join(dest));
                if t.exists() {
                    rename_retry(&t, &d)?;
                }
            }
            Op::Rename { from, to } => {
                let (f, t) = (root.join(from), root.join(to));
                let case_only = crate::fsutil::compare_key(&f) == crate::fsutil::compare_key(&t);
                if f.exists() && (case_only || !t.exists()) {
                    rename_retry(&f, &t)?;
                }
            }
            Op::Remove { path, .. } => {
                let p = root.join(path);
                if p.exists() {
                    fs::remove_file(&p).map_err(|e| Error::io(&p, e))?;
                }
            }
        }
        Ok(())
    }
    /// Rückwärts; idempotent und auch für Schritte richtig, die nie liefen.
    fn undo(&self, root: &Path) -> Result<()> {
        let unknown = |p: &str| Error::Vault { message: format!("{p}: Liste einer älteren Fassung ohne Sicherung"), hint: None };
        match self {
            Op::Mkdir { dir } => {
                let _ = fs::remove_dir(root.join(dir)); // nur, wenn leer
            }
            Op::Replace { tmp, dest, bak } => {
                let (t, d) = (root.join(tmp), root.join(dest));
                match bak {
                    Bak::File(b) => {
                        let b = root.join(b);
                        if b.exists() {
                            rename_retry(&b, &d)?;
                        }
                    }
                    Bak::New => {
                        if d.exists() {
                            fs::remove_file(&d).map_err(|e| Error::io(&d, e))?;
                        }
                    }
                    Bak::Unknown => return Err(unknown(dest)),
                }
                if t.exists() {
                    fs::remove_file(&t).map_err(|e| Error::io(&t, e))?;
                }
            }
            Op::Rename { from, to } => {
                let (f, t) = (root.join(from), root.join(to));
                let case_only = crate::fsutil::compare_key(&f) == crate::fsutil::compare_key(&t);
                if t.exists() && (case_only || !f.exists()) {
                    rename_retry(&t, &f)?;
                }
            }
            Op::Remove { path, bak } => {
                let p = root.join(path);
                if !p.exists() {
                    match bak {
                        Bak::File(b) => rename_retry(&root.join(b), &p)?,
                        _ => return Err(unknown(path)),
                    }
                }
            }
        }
        Ok(())
    }
}

fn rename_retry(from: &Path, to: &Path) -> Result<()> {
    let mut last = None;
    for attempt in 0..20u64 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                last = Some(e);
                std::thread::sleep(Duration::from_millis(50 + attempt * 5));
            }
            Err(e) => return Err(Error::io(to, e)),
        }
    }
    Err(Error::io(to, last.unwrap_or_else(|| std::io::Error::other("rename fehlgeschlagen"))))
}

fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

/// Haken nur für Tests im Debug-Build: `WB_FAULT_MV=<art>:<n>` vor Schritt n.
/// `crash` beendet den Prozess (wie ein Abschuss), `fail` lässt den Schritt scheitern,
/// `stuck` lässt den Schritt scheitern und dazu jede Rücknahme und jede Wiederherstellung.
fn fault() -> Option<(String, usize)> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let f = std::env::var("WB_FAULT_MV").ok()?;
    let (kind, n) = f.split_once(':')?;
    Some((kind.to_string(), n.parse().ok()?))
}

fn fault_error(what: &str) -> Error {
    Error::Vault { message: format!("simulierter Fehler ({what}, WB_FAULT_MV)"), hint: None }
}

fn stuck_fault() -> bool {
    fault().is_some_and(|f| f.0 == "stuck")
}

/// Rücknahmemarke ans Ende der Liste schreiben (danach nimmt die Wiederherstellung zurück).
fn mark_undo(root: &Path) -> Result<()> {
    let p = root.join(PENDING);
    let mut f = fs::OpenOptions::new().append(true).open(&p).map_err(|e| Error::io(&p, e))?;
    f.write_all(format!("{UNDO}\n").as_bytes()).map_err(|e| Error::io(&p, e))?;
    f.sync_all().map_err(|e| Error::io(&p, e))
}

fn undo_all(root: &Path, ops: &[Op]) -> Result<()> {
    if stuck_fault() {
        return Err(fault_error("Rücknahme"));
    }
    for op in ops.iter().rev() {
        op.undo(root)?;
    }
    Ok(())
}

/// Liste entfernen und Zwischendateien wegräumen (unter der Sperre).
fn finish(root: &Path) -> Result<()> {
    let list = root.join(PENDING);
    fs::remove_file(&list).map_err(|e| Error::io(&list, e))?;
    cleanup_temps(root);
    Ok(())
}

/// Unterbrochenes `mv` abschließen oder, wenn das scheitert oder die Liste die Rücknahmemarke
/// trägt, zurücknehmen. Nur unter der Sperre. Fehler nur, wenn beides scheitert.
pub(crate) fn recover(root: &Path) -> Result<bool> {
    let list = root.join(PENDING);
    let Ok(text) = fs::read_to_string(&list) else { return Ok(false) };
    let ops: Vec<Op> = text.lines().filter_map(Op::parse).collect();
    let undo = text.lines().any(|l| l == UNDO);
    if stuck_fault() {
        return Err(fault_error("Wiederherstellung"));
    }
    if !undo {
        let Err(fwd) = ops.iter().try_for_each(|op| op.run(root)) else {
            finish(root)?;
            return Ok(true);
        };
        mark_undo(root)?;
        return match undo_all(root, &ops) {
            Ok(()) => finish(root).map(|_| true),
            Err(back) => Err(Error::Vault { message: format!("vorwärts: {fwd}; zurück: {back}"), hint: None }),
        };
    }
    undo_all(root, &ops)?;
    finish(root)?;
    Ok(true)
}

/// Höchstlänge eines Datei- oder Ordnernamens in UTF-16-Einheiten (NTFS).
const NAME_MAX: usize = 255;
/// Höchstlänge des ganzen Pfads (MAX_PATH ohne Endzeichen): darüber scheitern viele Programme.
const PATH_MAX: usize = 259;

/// Vorhersehbares vor dem ersten Schreiben prüfen (§19.1): Länge von Namen und Pfad, Ordner
/// auf dem Weg, die es schon als Datei gibt. Liefert die fehlenden Ordner (von oben nach unten).
fn check_target(root: &Path, to: &NotePath) -> Result<Vec<String>> {
    let parts: Vec<&str> = to.as_str().split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        let n = part.encode_utf16().count();
        if n > NAME_MAX {
            let what = if i + 1 == parts.len() { "Dateiname" } else { "Ordnername" };
            return Err(Error::Usage {
                message: format!("{what} zu lang: {n} Zeichen (höchstens {NAME_MAX}): {}…", part.chars().take(40).collect::<String>()),
                hint: Some("kürzeren Namen wählen".into()),
            });
        }
    }
    let full = root.join(to.as_str());
    let n = full.to_string_lossy().encode_utf16().count();
    if n > PATH_MAX {
        return Err(Error::Usage {
            message: format!("Pfad zu lang: {n} Zeichen (höchstens {PATH_MAX}): {to}"),
            hint: Some("kürzeren Namen oder flacheren Ordner wählen".into()),
        });
    }
    let mut missing = Vec::new();
    let mut acc = String::new();
    for part in &parts[..parts.len() - 1] {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(part);
        match fs::metadata(root.join(&acc)) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(Error::Usage { message: format!("Zielordner {acc} gibt es schon als Datei"), hint: Some("anderen Ordner wählen".into()) });
            }
            Err(_) => missing.push(acc.clone()),
        }
    }
    Ok(missing)
}

fn is_journal_path(p: &str) -> bool {
    p.len() > 8 && p.as_bytes()[..8].eq_ignore_ascii_case(b"journal/")
}

/// Quelle und Ziel eines `mv`, geprüft auf alles Vorhersehbare.
struct MvTarget {
    from: NotePath,
    to: NotePath,
    from_fs: PathBuf,
    to_fs: PathBuf,
    case_only: bool,
    missing_dirs: Vec<String>,
}

fn mv_target(v: &Vault, from_addr: &str, to_input: &str) -> Result<MvTarget> {
    let from = crate::query::resolve_exact(v, from_addr)?;
    if is_journal_path(from.as_str()) {
        return Err(Error::Usage {
            message: format!("Journaldateien lassen sich nicht umbenennen: {from}"),
            hint: Some("`wb log` schreibt nach Journal/JJJJ-MM.md; eine Notiz mit vollem Pfad oder vollem Namen angeben".into()),
        });
    }
    // Ziel: ohne `/` im selben Ordner, mit `/` am Ende in diesen Ordner, sonst ab Vault-Wurzel.
    let t = to_input.trim().trim_matches('"').replace('\\', "/");
    if t.trim_matches('/').trim().is_empty() {
        return Err(Error::Usage { message: "leeres Ziel".into(), hint: Some("wb mv <Notiz> <neuer Name | Ordner/ | Pfad ab Vault-Wurzel>".into()) });
    }
    let to_rel = if t.ends_with('/') {
        format!("{}{}", t, from.stem())
    } else if !t.contains('/') {
        let folder = from.folder();
        if folder.is_empty() { t.clone() } else { format!("{folder}/{t}") }
    } else {
        t.clone()
    };
    let to = note_path_from(&to_rel)?;
    if is_journal_path(to.as_str()) {
        return Err(Error::Usage { message: format!("Ziel im Journal-Ordner: {to}"), hint: Some("Notizen gehören nach Projects/ oder Sources/".into()) });
    }
    if to.key() == from.key() && to.as_str() == from.as_str() {
        return Err(Error::usage(format!("Ziel gleich Quelle: {from}")));
    }
    let from_fs = crate::query::fs_path(v, &from);
    let to_fs = v.root.join(to.as_str());
    let case_only = crate::fsutil::compare_key(&from_fs) == crate::fsutil::compare_key(&to_fs);
    if !case_only && (to_fs.exists() || crate::query::resolve(v, to.without_ext()).is_ok_and(|p| p.key() == to.key())) {
        return Err(Error::Usage { message: format!("Ziel gibt es schon: {to}"), hint: Some("anderen Namen wählen".into()) });
    }
    let missing_dirs = check_target(&v.root, &to)?;
    Ok(MvTarget { from, to, from_fs, to_fs, case_only, missing_dirs })
}

pub(crate) fn move_note(v: &Vault, from_addr: &str, to_input: &str) -> Result<MoveReport> {
    move_note_with(
        v,
        &MoveNote { from: from_addr.to_string(), to: to_input.to_string(), dry_run: false, no_git: false },
    )
}

pub(crate) fn move_note_with(v: &Vault, req: &MoveNote) -> Result<MoveReport> {
    let from_addr = req.from.as_str();
    let to_input = req.to.as_str();
    // Vorhersehbares zuerst ohne Sperre prüfen: ein Aufruf mit Exit 1 oder 2 legt nichts an,
    // auch keine Sperrdatei (§19.1). Hängt eine Liste, meldet `begin_write` das.
    ensure_writable(v, "wb mv")?;
    if !v.root.join(PENDING).exists() {
        v.sync()?;
        mv_target(v, from_addr, to_input)?;
    }
    let _lock = if req.dry_run { None } else { Some(begin_write(v, "wb mv")?) };
    // Unter der Sperre noch einmal: ein anderes `mv` kann inzwischen fertig sein (§19.2).
    v.sync()?;
    let MvTarget { from, to, from_fs, to_fs, case_only, missing_dirs } = mv_target(v, from_addr, to_input)?;
    let new_target = to.without_ext().to_string();

    // Eingehende Links (Wikilinks + lokale Markdown-Links) aus dem Index:
    // Quelle → (Zeile, Ziel wie geschrieben, Syntax)
    let (from_id, from_title): (i64, String) =
        v.db.conn.query_row("SELECT id, title FROM notes WHERE path = ?1", params![from.as_str()], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let mut by_src_wiki: BTreeMap<String, HashSet<(u32, String)>> = BTreeMap::new();
    let mut by_src_md: BTreeMap<String, HashSet<(u32, String)>> = BTreeMap::new();
    let mut touched_srcs: BTreeMap<String, ()> = BTreeMap::new();
    {
        let mut st = v.db.conn.prepare(
            "SELECT n.path, l.line, l.target, l.syntax FROM links l JOIN notes n ON n.id = l.src WHERE l.dst = ?1 AND l.status = 'ok'",
        )?;
        for r in st.query_map(params![from_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
        })? {
            let (src, line, target, syntax) = r?;
            if target.trim().is_empty() {
                continue;
            }
            touched_srcs.insert(src.clone(), ());
            if syntax == "markdown" {
                by_src_md.entry(src).or_default().insert((line, target));
            } else {
                by_src_wiki.entry(src).or_default().insert((line, target));
            }
        }
    }
    // Wechselt die verschobene Notiz den Ordner, müssen auch ihre eigenen ausgehenden
    // relativen Markdown-Links angepasst werden, damit sie nicht abreißen.
    let mut moved_outgoing_md: BTreeMap<(u32, String), NotePath> = BTreeMap::new();
    if from.folder() != to.folder() {
        let mut st = v.db.conn.prepare(
            "SELECT l.line, l.target, d.path FROM links l JOIN notes d ON d.id = l.dst
             WHERE l.src = ?1 AND l.dst <> ?1 AND l.status = 'ok' AND l.syntax = 'markdown'",
        )?;
        for r in st.query_map(params![from_id], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))? {
            let (line, target, dst_path) = r?;
            if !target.trim().is_empty() {
                moved_outgoing_md.insert((line, target), NotePath::new(dst_path));
            }
        }
        if !moved_outgoing_md.is_empty() {
            touched_srcs.insert(from.as_str().to_string(), ());
        }
    }

    // Journal: über den Index `idx_journal_target_key` auf die Dateien eingrenzen, die die alte Notiz verlinken.
    let mut target_keys: Vec<String> = Vec::new();
    let full_key = from.key();
    target_keys.push(full_key.clone());
    for (idx, ch) in full_key.char_indices() {
        if ch == '/' && idx + 1 < full_key.len() {
            target_keys.push(full_key[idx + 1..].to_string());
        }
    }
    let title_key = path_key(&from_title);
    if !title_key.is_empty() {
        target_keys.push(title_key);
    }
    target_keys.sort();
    target_keys.dedup();
    let mut journals: Vec<String> = Vec::new();
    if !target_keys.is_empty() {
        let qs = vec!["?"; target_keys.len()].join(",");
        let sql = format!(
            "SELECT DISTINCT n.path FROM journal j JOIN notes n ON n.id = j.note_id WHERE j.target_key IN ({qs}) ORDER BY n.path"
        );
        let mut st = v.db.conn.prepare(&sql)?;
        for r in st.query_map(rusqlite::params_from_iter(target_keys.iter()), |r| r.get::<_, String>(0))? {
            journals.push(r?);
        }
    }

    struct EditedLinks {
        old_bytes: Vec<u8>,
        old_lf: String,
        new_with_bom: String,
        new_lf: String,
        count: u32,
    }
    // Liest eine Notiz und schreibt Wikilinks + lokale Markdown-Links um.
    let edit_note_links = |src: &NotePath,
                           wiki_pred: &dyn Fn(&WikiLink) -> bool,
                           md_incoming: Option<&HashSet<(u32, String)>>,
                           outgoing_md: Option<&BTreeMap<(u32, String), NotePath>>|
     -> Result<Option<EditedLinks>> {
        let p = crate::query::fs_path(v, src);
        let bytes = fs::read(&p).map_err(|e| Error::io(&p, e))?;
        let bom = bytes.starts_with(b"\xEF\xBB\xBF");
        let text = String::from_utf8(bytes[if bom { 3 } else { 0 }..].to_vec()).map_err(|_| Error::Vault {
            message: format!("{src}: kein gültiges UTF-8, Links nicht umschreibbar"),
            hint: Some("Datei als UTF-8 speichern".into()),
        })?;
        let sp = crate::frontmatter::split(&text);
        let body = &text[sp.body_offset..];
        let all = crate::markdown::lines(&text);
        let parsed = crate::markdown::parse_body(&all, body, sp.body_line);
        let wlinks = crate::links::parse_wikilinks_with_ranges(body, sp.body_offset, sp.body_line, &parsed.code_ranges);
        let effective_src = if src.key() == from.key() { &to } else { src };

        let mut spans: Vec<(usize, usize, String)> = Vec::new();
        for l in &wlinks {
            if wiki_pred(l) {
                spans.push((l.start, l.end, l.render_with_target(&new_target)));
            }
        }
        if md_incoming.is_some() || outgoing_md.is_some() {
            for raw in &parsed.md_links {
                if !raw.is_inline {
                    continue;
                }
                let Some((t, _)) = crate::links::parse_local_md_dest_pub(&raw.dest_url, Some(src)) else {
                    continue;
                };
                if t.is_empty() {
                    continue;
                }
                let target_dst = if md_incoming.is_some_and(|set| set.contains(&(raw.line, t.clone()))) {
                    Some(&to)
                } else if !raw.dest_url.trim().starts_with('/')
                    && !raw.dest_url.trim().starts_with('#')
                    && let Some(out_map) = outgoing_md
                {
                    out_map.get(&(raw.line, t.clone()))
                } else {
                    None
                };
                if let Some(dst_note) = target_dst {
                    let abs_start = sp.body_offset + raw.start;
                    let abs_end = sp.body_offset + raw.end;
                    let new_dest = crate::links::relative_md_dest(effective_src, dst_note, &raw.dest_url);
                    if let Some(orig_slice) = text.get(abs_start..abs_end)
                        && let Some(rep) = crate::links::rewrite_inline_md_link_dest(orig_slice, &new_dest)
                        && rep != orig_slice
                    {
                        spans.push((abs_start, abs_end, rep));
                    }
                }
            }
        }
        if spans.is_empty() {
            return Ok(None);
        }
        spans.sort_by_key(|(s, e, _)| (*s, *e));
        let mut n = 0u32;
        let mut out = String::with_capacity(text.len() + 32);
        let mut pos = 0usize;
        for (s, e, rep) in spans {
            if s < pos || e > text.len() {
                continue;
            }
            n += 1;
            out.push_str(&text[pos..s]);
            out.push_str(&rep);
            pos = e;
        }
        out.push_str(&text[pos..]);
        if n == 0 {
            return Ok(None);
        }
        let old_lf = text.replace("\r\n", "\n");
        let new_lf = out.replace("\r\n", "\n");
        let with_bom = if bom { format!("\u{feff}{out}") } else { out };
        Ok(Some(EditedLinks { old_bytes: bytes, old_lf, new_with_bom: with_bom, new_lf, count: n }))
    };

    // Dry-Run: alle Link-Umschreibungen im Speicher berechnen und Unified-Diffs liefern, nichts schreiben.
    if req.dry_run {
        let mut changed: Vec<(NotePath, u32)> = Vec::new();
        let mut diffs: Vec<FileDiff> = Vec::new();
        for src in touched_srcs.keys() {
            let sp = NotePath::new(src.clone());
            let wiki_set = by_src_wiki.get(src);
            let md_set = by_src_md.get(src);
            let out_md = if sp.key() == from.key() && !moved_outgoing_md.is_empty() {
                Some(&moved_outgoing_md)
            } else {
                None
            };
            let wiki_pred = |l: &WikiLink| wiki_set.is_some_and(|set| set.contains(&(l.line, l.target.clone())));
            if let Some(ed) = edit_note_links(&sp, &wiki_pred, md_set, out_md)? {
                let disp = if sp.key() == from.key() { to.clone() } else { sp.clone() };
                let d = unified_diff(disp.as_str(), &ed.old_lf, &ed.new_lf);
                changed.push((disp.clone(), ed.count));
                if !d.is_empty() {
                    diffs.push(FileDiff { path: disp, diff: d });
                }
            }
        }
        let from_key = from.without_ext().to_string();
        for j in &journals {
            let jp = NotePath::new(j.clone());
            let matches = |l: &WikiLink| {
                !l.target.trim().is_empty()
                    && (path_key(&l.target) == path_key(&from_key) || crate::query::resolve(v, &l.target).is_ok_and(|p| p.key() == from.key()))
            };
            if let Some(ed) = edit_note_links(&jp, &matches, None, None)? {
                let d = unified_diff(jp.as_str(), &ed.old_lf, &ed.new_lf);
                changed.push((jp.clone(), ed.count));
                if !d.is_empty() {
                    diffs.push(FileDiff { path: jp, diff: d });
                }
            }
        }
        changed.sort_by(|a, b| a.0.cmp(&b.0));
        diffs.sort_by(|a, b| a.path.cmp(&b.path));
        let links = changed.iter().map(|c| c.1).sum();
        return Ok(MoveReport { from, to, links, changed, dry_run: true, diffs, git_warning: None });
    }

    // Vorbereiten: neue Inhalte und Sicherungen in `.wb-tmp` (scheitert hier etwas, ist nichts geändert).
    let root = &v.root;
    let mut ops: Vec<Op> = missing_dirs.into_iter().map(|dir| Op::Mkdir { dir }).collect();
    let mut changed: Vec<(NotePath, u32)> = Vec::new();
    let prep = (|| -> Result<()> {
        // Neuer Inhalt und Sicherung des alten als Zwischendateien.
        let stage = |old: &[u8], content: &str| -> Result<(String, Bak)> {
            let tmp = tmp_file(root, "mv")?;
            write_file(&tmp, content.as_bytes())?;
            let bp = tmp_file(root, "bak")?;
            write_file(&bp, old)?;
            Ok((rel(root, &tmp), Bak::File(rel(root, &bp))))
        };
        let mut moved: Option<(Vec<u8>, String)> = None;
        for src in touched_srcs.keys() {
            let sp = NotePath::new(src.clone());
            let wiki_set = by_src_wiki.get(src);
            let md_set = by_src_md.get(src);
            let out_md = if sp.key() == from.key() && !moved_outgoing_md.is_empty() {
                Some(&moved_outgoing_md)
            } else {
                None
            };
            let wiki_pred = |l: &WikiLink| wiki_set.is_some_and(|set| set.contains(&(l.line, l.target.clone())));
            if let Some(ed) = edit_note_links(&sp, &wiki_pred, md_set, out_md)? {
                changed.push((if sp.key() == from.key() { to.clone() } else { sp.clone() }, ed.count));
                if sp.key() == from.key() {
                    moved = Some((ed.old_bytes, ed.new_with_bom));
                } else {
                    let dest = crate::query::fs_path(v, &sp);
                    let (tmp, bak) = stage(&ed.old_bytes, &ed.new_with_bom)?;
                    ops.push(Op::Replace { tmp, dest: rel(root, &dest), bak });
                }
            }
        }
        let from_key = from.without_ext().to_string();
        for j in &journals {
            let jp = NotePath::new(j.clone());
            let matches = |l: &WikiLink| {
                !l.target.trim().is_empty()
                    && (path_key(&l.target) == path_key(&from_key) || crate::query::resolve(v, &l.target).is_ok_and(|p| p.key() == from.key()))
            };
            if let Some(ed) = edit_note_links(&jp, &matches, None, None)? {
                changed.push((jp.clone(), ed.count));
                let dest = crate::query::fs_path(v, &jp);
                let (tmp, bak) = stage(&ed.old_bytes, &ed.new_with_bom)?;
                ops.push(Op::Replace { tmp, dest: rel(root, &dest), bak });
            }
        }
        match moved {
            // Die verschobene Notiz enthält umgeschriebene Links: neuer Inhalt ans Ziel, Quelle löschen.
            Some((old, content)) => {
                let (tmp, bak) = stage(&old, &content)?;
                if case_only {
                    ops.push(Op::Rename { from: rel(root, &from_fs), to: rel(root, &to_fs) });
                    ops.push(Op::Replace { tmp, dest: rel(root, &to_fs), bak });
                } else {
                    ops.push(Op::Replace { tmp, dest: rel(root, &to_fs), bak: Bak::New });
                    ops.push(Op::Remove { path: rel(root, &from_fs), bak });
                }
            }
            None => ops.push(Op::Rename { from: rel(root, &from_fs), to: rel(root, &to_fs) }),
        }
        let mut list = format!("{HEADER}\n");
        for o in &ops {
            list.push_str(&o.line());
            list.push('\n');
        }
        write_file(&root.join(PENDING), list.as_bytes())
    })();
    if let Err(e) = prep {
        let _ = fs::remove_file(root.join(PENDING));
        cleanup_temps(root);
        return Err(e);
    }
    // Ausführen. Scheitert ein Schritt, wird alles zurückgenommen; bricht der Prozess ab,
    // schließt das nächste Öffnen die Liste ab (oder nimmt sie zurück, siehe `recover`).
    let f = fault();
    let mut failed: Option<Error> = None;
    for (i, op) in ops.iter().enumerate() {
        if let Some((kind, n)) = &f
            && *n == i
        {
            if kind == "crash" {
                std::process::exit(99);
            }
            failed = Some(fault_error("Ausführung"));
            break;
        }
        if let Err(e) = op.run(root) {
            failed = Some(e);
            break;
        }
    }
    if let Some(e) = failed {
        let back = mark_undo(root).and_then(|_| undo_all(root, &ops)).and_then(|_| finish(root));
        let _ = v.sync();
        return Err(match back {
            Ok(()) => Error::Vault {
                message: format!("wb mv gescheitert und vollständig zurückgenommen: {e}"),
                hint: Some("nichts geändert; Ursache beheben (z. B. die Datei in einem anderen Programm schließen) und erneut ausführen".into()),
            },
            Err(b) => stuck_error(root, &Error::Vault { message: format!("vorwärts: {e}; zurück: {b}"), hint: None }),
        });
    }
    finish(root)?;
    v.sync()?;
    changed.sort_by(|a, b| a.0.cmp(&b.0));
    let links = changed.iter().map(|c| c.1).sum();
    let git_warning = if !req.no_git && v.root.join(".git").exists() {
        let mut present = vec![to.as_str().to_string()];
        for (p, _) in &changed {
            present.push(p.as_str().to_string());
        }
        let (removed, case_rename) = if case_only {
            (Vec::new(), Some((from.as_str(), to.as_str())))
        } else {
            (vec![from.as_str().to_string()], None)
        };
        git_commit_locked(
            &v.root,
            &present,
            &removed,
            case_rename,
            &format!("wb mv: {} -> {}", from.without_ext(), to.without_ext()),
        )
    } else {
        None
    };
    Ok(MoveReport { from, to, links, changed, dry_run: false, diffs: Vec::new(), git_warning })
}

// ---------------- flag ----------------

pub(crate) fn flag_note(v: &Vault, f: &FlagNote) -> Result<FlagReport> {
    ensure_writable(v, "wb flag")?;
    let modes = usize::from(f.stale) + usize::from(f.superseded) + usize::from(f.clear);
    if modes != 1 {
        return Err(Error::Usage {
            message: "genau einen Modus angeben: --stale, --superseded oder --clear".into(),
            hint: Some("wb flag <Notiz> --stale --reason \"Grund\"".into()),
        });
    }
    let date = f.date.clone().unwrap_or_else(local_today);
    if !valid_date(&date) {
        return Err(Error::usage(format!("kein Datum: {date} (JJJJ-MM-TT)")));
    }
    let reason = f.reason.as_deref().map(|r| strip_controls(r).trim().to_string()).filter(|r| !r.is_empty());
    if let Some(r) = &reason {
        single_line("--reason", r)?;
        check_secret_gate(crate::secrets::scan(r), f.allow_secret_suspect)?;
    }
    let replaced_by = f.replaced_by.as_deref().map(|r| strip_controls(r).trim().to_string()).filter(|r| !r.is_empty());
    if let Some(rep) = &replaced_by {
        if !f.superseded {
            return Err(Error::Usage {
                message: "--replaced-by gilt nur zusammen mit --superseded".into(),
                hint: Some("wb flag <Notiz> --superseded --replaced-by <Nachfolger>".into()),
            });
        }
        single_line("--replaced-by", rep)?;
        check_secret_gate(crate::secrets::scan(rep), f.allow_secret_suspect)?;
    }
    let _lock = begin_write(v, "wb flag")?;
    v.sync()?;
    let path = crate::query::resolve_exact(v, &f.note)?;
    if crate::model::is_journal_path(&path) {
        return Err(Error::Usage { message: format!("Journaldatei kann nicht markiert werden: {path}"), hint: None });
    }
    let full = crate::query::fs_path(v, &path);
    let raw = fs::read_to_string(&full).map_err(|e| Error::io(&full, e))?;
    let (bom, text) = match raw.strip_prefix('\u{feff}') {
        Some(rest) => (true, rest),
        None => (false, raw.as_str()),
    };
    let sp = crate::frontmatter::split(text);
    let mut fm = match sp.state {
        crate::frontmatter::FrontmatterState::Present { fm, .. } => fm,
        _ => crate::frontmatter::Frontmatter::default(),
    };
    let is_legacy_flagged_state = crate::note::is_legacy_flagged_state;
    let action = if f.stale {
        // Bestehendes `state:`-Frontmatter bleibt unangetastet; Markierung steht in eigenen Schlüsseln.
        // Nur eine ältere `state: flagged-stale…`-Altmarkierung wird bereinigt, damit kein alter Grund hängenbleibt.
        fm.set("flagged_stale", crate::frontmatter::FmValue::Scalar(date.clone()));
        match &reason {
            Some(r) => fm.set("flagged_reason", crate::frontmatter::FmValue::Scalar(r.clone())),
            None => {
                fm.remove("flagged_reason");
            }
        }
        if fm.get_str("state").is_some_and(is_legacy_flagged_state) {
            fm.remove("state");
        }
        "flagged-stale".to_string()
    } else if f.superseded {
        fm.set("status", crate::frontmatter::FmValue::Scalar("superseded".into()));
        fm.remove("flagged_stale");
        if let Some(r) = &reason {
            fm.set("flagged_reason", crate::frontmatter::FmValue::Scalar(r.clone()));
        }
        if let Some(rep) = &replaced_by {
            fm.set("superseded_by", crate::frontmatter::FmValue::Scalar(rep.clone()));
        }
        if fm.get_str("state").is_some_and(is_legacy_flagged_state) {
            fm.remove("state");
        }
        "superseded".to_string()
    } else {
        fm.remove("flagged_stale");
        fm.remove("flagged_reason");
        if fm.get_str("state").is_some_and(is_legacy_flagged_state) {
            fm.remove("state");
        }
        "cleared".to_string()
    };
    let out_no_bom = crate::frontmatter::replace_in_text(text, &fm);
    let old_lf = text.replace("\r\n", "\n");
    let new_lf = out_no_bom.replace("\r\n", "\n");
    check_secret_gate(scan_diff_secrets(&old_lf, &new_lf), f.allow_secret_suspect)?;
    let mut out = out_no_bom;
    if bom {
        out.insert(0, '\u{feff}');
    }
    crate::fsutil::write_atomic(&full, out.as_bytes()).map_err(|e| Error::io(&full, e))?;
    v.sync()?;
    let git_warning = if !f.no_git && v.root.join(".git").exists() {
        git_commit_locked(
            &v.root,
            &[path.as_str().to_string()],
            &[],
            None,
            &format!("wb flag ({action}): {}", path.without_ext()),
        )
    } else {
        None
    };
    Ok(FlagReport { path, action, git_warning })
}

// ---------------- patch ----------------

fn validate_expect_hash(raw: &str) -> Result<String> {
    let h = raw.trim().to_ascii_lowercase();
    if h.len() < 8 || h.len() > 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Usage {
            message: format!("ungültiger --expect-hash: {raw}"),
            hint: Some("BLAKE3-Hex-Hash (mindestens 8 bis 64 Hex-Zeichen) angeben".into()),
        });
    }
    Ok(h)
}

fn is_setext_underline_line(line: &str) -> bool {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return false;
    }
    let t = t.trim_end_matches([' ', '\t']);
    !t.is_empty() && (t.bytes().all(|b| b == b'=') || t.bytes().all(|b| b == b'-'))
}

fn line_byte_range(text_lf: &str, from_line: u32, to_line: u32) -> (usize, usize) {
    let mut offset = 0usize;
    let mut start_b = text_lf.len();
    let mut end_b = text_lf.len();
    for (i, raw) in text_lf.split_inclusive('\n').enumerate() {
        let ln = i as u32 + 1;
        if ln == from_line {
            start_b = offset;
        }
        offset += raw.len();
        if ln == to_line {
            end_b = offset;
            break;
        }
    }
    if start_b > end_b {
        start_b = end_b;
    }
    (start_b, end_b)
}

fn apply_str_replace(text_lf: &str, scope: Option<(usize, usize)>, old_pat: &str, new_rep: &str) -> Result<String> {
    let (s_start, s_end) = scope.unwrap_or((0, text_lf.len()));
    let slice = &text_lf[s_start..s_end];
    let matches: Vec<usize> = slice.match_indices(old_pat).map(|(i, _)| s_start + i).collect();
    match matches.len() {
        0 => Err(Error::NotFound {
            what: "Textstelle",
            query: crate::text::truncate_chars(old_pat, 60),
            suggestions: Vec::new(),
        }),
        1 => {
            let pos = matches[0];
            let mut out = String::with_capacity(text_lf.len() + new_rep.len());
            out.push_str(&text_lf[..pos]);
            out.push_str(new_rep);
            out.push_str(&text_lf[pos + old_pat.len()..]);
            Ok(out)
        }
        _ => {
            let candidates: Vec<String> = matches
                .iter()
                .map(|&pos| {
                    let ln = text_lf[..pos].bytes().filter(|&b| b == b'\n').count() + 1;
                    format!("L{ln}")
                })
                .collect();
            Err(Error::Ambiguous {
                what: "Textstelle",
                query: crate::text::truncate_chars(old_pat, 60),
                candidates,
            })
        }
    }
}

fn apply_section_patch(text_lf: &str, sec: &Section, mode: &PatchMode) -> String {
    let had_trailing_nl = text_lf.ends_with('\n');
    let mut lines: Vec<&str> = if text_lf.is_empty() {
        Vec::new()
    } else {
        let mut v: Vec<&str> = text_lf.split('\n').collect();
        if had_trailing_nl {
            v.pop();
        }
        v
    };
    if lines.is_empty() {
        lines.push("");
    }
    let start_idx = (sec.line_start as usize).saturating_sub(1).min(lines.len().saturating_sub(1));
    let end_idx_incl = (sec.line_end as usize).saturating_sub(1).min(lines.len().saturating_sub(1));
    let head_end_excl = if sec.level == 0 {
        start_idx
    } else if lines.get(start_idx).is_some_and(|l| crate::markdown::heading(l).is_some()) {
        (start_idx + 1).min(lines.len())
    } else {
        let mut probe = start_idx + 1;
        let mut found = None;
        while probe <= end_idx_incl {
            if is_setext_underline_line(lines[probe]) {
                found = Some(probe + 1);
                break;
            }
            if lines[probe].trim().is_empty() {
                break;
            }
            probe += 1;
        }
        found.unwrap_or(start_idx)
    };
    let mut next_sec_idx = end_idx_incl + 1;
    while next_sec_idx < lines.len() && lines[next_sec_idx].trim().is_empty() {
        next_sec_idx += 1;
    }

    let raw_insert = match mode {
        PatchMode::Replace { text } | PatchMode::Append { text } | PatchMode::Prepend { text } => text.as_str(),
        PatchMode::StrReplace { .. } => unreachable!(),
    };
    let cleaned = strip_controls(&raw_insert.replace("\r\n", "\n"));
    let insert_body = cleaned.trim_matches('\n');
    let insert_lines: Vec<&str> = if insert_body.is_empty() { Vec::new() } else { insert_body.split('\n').collect() };

    fn push_replaced<'a>(
        out: &mut Vec<&'a str>,
        lines: &[&'a str],
        insert_lines: &[&'a str],
        head_end_excl: usize,
        next_sec_idx: usize,
    ) {
        out.extend_from_slice(&lines[..head_end_excl]);
        if !insert_lines.is_empty() {
            if head_end_excl > 0 && !lines[head_end_excl - 1].trim().is_empty() {
                out.push("");
            }
            out.extend_from_slice(insert_lines);
        }
        if next_sec_idx < lines.len() {
            if out.last().is_some_and(|l| !l.trim().is_empty()) {
                out.push("");
            }
            out.extend_from_slice(&lines[next_sec_idx..]);
        }
    }

    let mut out_lines: Vec<&str> = Vec::with_capacity(lines.len() + insert_lines.len() + 2);
    match mode {
        PatchMode::Replace { .. } => push_replaced(&mut out_lines, &lines, &insert_lines, head_end_excl, next_sec_idx),
        PatchMode::Append { .. } => {
            let has_body = end_idx_incl >= head_end_excl && (head_end_excl..=end_idx_incl).any(|i| !lines[i].trim().is_empty());
            if !has_body {
                push_replaced(&mut out_lines, &lines, &insert_lines, head_end_excl, next_sec_idx);
            } else {
                out_lines.extend_from_slice(&lines[..=end_idx_incl]);
                out_lines.extend_from_slice(&insert_lines);
                out_lines.extend_from_slice(&lines[end_idx_incl + 1..]);
            }
        }
        PatchMode::Prepend { .. } => {
            let first_body = if end_idx_incl >= head_end_excl {
                (head_end_excl..=end_idx_incl).find(|&i| !lines[i].trim().is_empty())
            } else {
                None
            };
            match first_body {
                None => push_replaced(&mut out_lines, &lines, &insert_lines, head_end_excl, next_sec_idx),
                Some(fb) => {
                    out_lines.extend_from_slice(&lines[..fb]);
                    out_lines.extend_from_slice(&insert_lines);
                    out_lines.extend_from_slice(&lines[fb..]);
                }
            }
        }
        PatchMode::StrReplace { .. } => unreachable!(),
    }

    let mut res = out_lines.join("\n");
    if (had_trailing_nl || !res.is_empty()) && !res.ends_with('\n') {
        res.push('\n');
    }
    res
}

fn apply_whole_note_patch(text_lf: &str, mode: &PatchMode) -> String {
    let sp = crate::frontmatter::split(text_lf);
    let raw_insert = match mode {
        PatchMode::Replace { text } | PatchMode::Append { text } | PatchMode::Prepend { text } => text.as_str(),
        PatchMode::StrReplace { .. } => unreachable!(),
    };
    let cleaned = strip_controls(&raw_insert.replace("\r\n", "\n"));
    let mut out = match mode {
        PatchMode::Replace { .. } => {
            if cleaned.starts_with("---\n") {
                cleaned
            } else {
                format!("{}{}", &text_lf[..sp.body_offset], cleaned)
            }
        }
        PatchMode::Append { .. } => {
            let mut s = text_lf.to_string();
            if !s.is_empty() && !s.ends_with('\n') {
                s.push('\n');
            }
            s.push_str(&cleaned);
            s
        }
        PatchMode::Prepend { .. } => {
            let fm_part = &text_lf[..sp.body_offset];
            let body_part = &text_lf[sp.body_offset..];
            let sep = if cleaned.is_empty() || cleaned.ends_with('\n') || body_part.is_empty() { "" } else { "\n" };
            format!("{fm_part}{cleaned}{sep}{body_part}")
        }
        PatchMode::StrReplace { .. } => unreachable!(),
    };
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn encode_with_bom_and_eol(text_lf: &str, bom: bool, crlf: bool) -> Vec<u8> {
    let body = if crlf { text_lf.replace('\n', "\r\n") } else { text_lf.to_string() };
    let mut bytes = Vec::with_capacity(body.len() + if bom { 3 } else { 0 });
    if bom {
        bytes.extend_from_slice(b"\xEF\xBB\xBF");
    }
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

pub(crate) fn patch_note(v: &Vault, p: &PatchNote) -> Result<PatchReport> {
    ensure_writable(v, "wb patch")?;
    let expect_hash = match &p.expect_hash {
        Some(h) => Some(validate_expect_hash(h)?),
        None => None,
    };
    let touch_date = if p.touch {
        let d = p.date.clone().unwrap_or_else(local_today);
        if !valid_date(&d) {
            return Err(Error::usage(format!("kein Datum: {d} (JJJJ-MM-TT)")));
        }
        Some(d)
    } else {
        None
    };
    match &p.mode {
        PatchMode::StrReplace { old, new } => {
            if old.is_empty() {
                return Err(Error::usage("--str-replace verlangt einen nicht-leeren Suchtext <OLD>"));
            }
            check_secret_gate(crate::secrets::scan(new), p.allow_secret_suspect)?;
        }
        PatchMode::Replace { text } | PatchMode::Append { text } | PatchMode::Prepend { text } => {
            check_secret_gate(crate::secrets::scan(text), p.allow_secret_suspect)?;
        }
    }

    let _lock = if p.dry_run { None } else { Some(begin_write(v, "wb patch")?) };
    v.sync()?;
    let (path, sec_spec) = crate::query::resolve_exact_address(v, &p.target)?;
    let full = crate::query::fs_path(v, &path);
    let raw_bytes = fs::read(&full).map_err(|e| Error::io(&full, e))?;
    let hash_before = blake3::hash(&raw_bytes).to_hex().to_string();
    if let Some(exp) = &expect_hash
        && !hash_before.starts_with(exp.as_str())
    {
        return Err(Error::Conflict {
            message: format!(
                "Hash-Konflikt bei {path}: erwartet {exp}, aktuell {}",
                &hash_before[..exp.len().min(hash_before.len())]
            ),
            hint: Some("Notiz erneut mit `wb read` prüfen und aktuellen Hash übergeben".into()),
        });
    }
    let bom = raw_bytes.starts_with(b"\xEF\xBB\xBF");
    let raw_str = std::str::from_utf8(&raw_bytes[if bom { 3 } else { 0 }..]).map_err(|_| Error::Vault {
        message: format!("{path}: kein gültiges UTF-8"),
        hint: Some("Datei als UTF-8 speichern".into()),
    })?;
    let crlf = raw_str.contains("\r\n");
    let old_lf = raw_str.replace("\r\n", "\n");

    let (mut new_lf, resolved_section) = if let Some(spec) = &sec_spec {
        let parsed = crate::note::parse_text(&path, &old_lf);
        let meta = v.meta(&path)?;
        let note_obj = Note { meta, frontmatter: parsed.frontmatter, sections: parsed.sections, text: old_lf.clone() };
        let sec = crate::query::find_section(&note_obj, spec)?.clone();
        let next = match &p.mode {
            PatchMode::StrReplace { old, new } => {
                let old_n = old.replace("\r\n", "\n");
                let new_n = strip_controls(&new.replace("\r\n", "\n"));
                let scope = line_byte_range(&old_lf, sec.line_start, sec.line_end);
                apply_str_replace(&old_lf, Some(scope), &old_n, &new_n)?
            }
            _ => apply_section_patch(&old_lf, &sec, &p.mode),
        };
        (next, Some(sec.title))
    } else {
        let next = match &p.mode {
            PatchMode::StrReplace { old, new } => {
                let old_n = old.replace("\r\n", "\n");
                let new_n = strip_controls(&new.replace("\r\n", "\n"));
                apply_str_replace(&old_lf, None, &old_n, &new_n)?
            }
            _ => apply_whole_note_patch(&old_lf, &p.mode),
        };
        (next, None)
    };

    if let Some(d) = touch_date {
        let sp = crate::frontmatter::split(&new_lf);
        let mut fm = match sp.state {
            crate::frontmatter::FrontmatterState::Present { fm, .. } => fm,
            crate::frontmatter::FrontmatterState::Missing => crate::frontmatter::Frontmatter::default(),
            crate::frontmatter::FrontmatterState::Unclosed => {
                return Err(Error::Vault {
                    message: format!("{path}: Frontmatter nicht geschlossen (fehlendes `---`)"),
                    hint: Some("schließende Zeile `---` ergänzen".into()),
                });
            }
        };
        fm.set("checked_on", crate::frontmatter::FmValue::Scalar(d));
        new_lf = crate::frontmatter::replace_in_text(&new_lf, &fm);
    }

    // Vollständiges Pre-Write-Geheimnis-Gate auf alle neu eingefügten/geänderten Zeilen.
    check_secret_gate(scan_diff_secrets(&old_lf, &new_lf), p.allow_secret_suspect)?;

    let new_bytes = encode_with_bom_and_eol(&new_lf, bom, crlf);
    let hash_after = blake3::hash(&new_bytes).to_hex().to_string();
    let changed = new_bytes != raw_bytes;
    let diff = unified_diff(path.as_str(), &old_lf, &new_lf);

    if p.dry_run {
        return Ok(PatchReport {
            path,
            section: resolved_section,
            hash_before,
            hash_after,
            changed,
            dry_run: true,
            diff,
            git_warning: None,
        });
    }

    let mut git_warning = None;
    if changed {
        let tmp = tmp_file(&v.root, "patch")?;
        if let Err(e) = write_file(&tmp, &new_bytes).and_then(|_| rename_retry(&tmp, &full)) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        v.sync()?;
        if !p.no_git && v.root.join(".git").exists() {
            let msg = match &resolved_section {
                Some(sec) if !sec.is_empty() => format!("wb patch: {}#{sec}", path.without_ext()),
                _ => format!("wb patch: {}", path.without_ext()),
            };
            git_warning = git_commit_locked(&v.root, &[path.as_str().to_string()], &[], None, &msg);
        }
    }

    Ok(PatchReport {
        path,
        section: resolved_section,
        hash_before,
        hash_after,
        changed,
        dry_run: false,
        diff,
        git_warning,
    })
}

// ---------------- fm ----------------

fn validate_fm_key(raw: &str) -> Result<String> {
    let k = strip_controls(raw);
    single_line("Frontmatter-Schlüssel", &k)?;
    let k = k.trim();
    if k.is_empty() || k.contains(':') || k.chars().any(char::is_whitespace) || k.starts_with('-') {
        return Err(Error::Usage {
            message: format!("ungültiger Frontmatter-Schlüssel: {raw:?}"),
            hint: Some("Schlüssel ohne Leerzeichen, Doppelpunkt oder führendes `-` angeben".into()),
        });
    }
    Ok(k.to_string())
}

pub(crate) fn edit_frontmatter(v: &Vault, req: &FmEdit) -> Result<FmReport> {
    let is_write = req.is_write();
    if is_write {
        ensure_writable(v, "wb fm")?;
    }
    let mut validated_set: Vec<(String, String)> = Vec::with_capacity(req.set.len());
    for (k, val) in &req.set {
        let vk = validate_fm_key(k)?;
        let vv = strip_controls(val);
        single_line("--set", &vv)?;
        // Pre-Write-Geheimnis-Gate früh auf k: v prüfen (vor Sperre/Platte).
        check_secret_gate(crate::secrets::scan(&format!("{vk}: {vv}")), req.allow_secret_suspect)?;
        validated_set.push((vk, vv));
    }
    let mut validated_unset: Vec<String> = Vec::with_capacity(req.unset.len());
    for k in &req.unset {
        validated_unset.push(validate_fm_key(k)?);
    }
    let touch_date = if req.touch {
        let d = req.date.clone().unwrap_or_else(local_today);
        if !valid_date(&d) {
            return Err(Error::usage(format!("kein Datum: {d} (JJJJ-MM-TT)")));
        }
        Some(d)
    } else {
        None
    };

    let _lock = if is_write && !req.dry_run { Some(begin_write(v, "wb fm")?) } else { None };
    if is_write {
        v.sync()?;
    }
    let path = crate::query::resolve_exact(v, &req.note)?;
    if is_write && crate::model::is_journal_path(&path) {
        return Err(Error::Usage { message: format!("Journaldatei hat kein Frontmatter: {path}"), hint: None });
    }
    let full = crate::query::fs_path(v, &path);
    let raw_bytes = fs::read(&full).map_err(|e| Error::io(&full, e))?;
    let bom = raw_bytes.starts_with(b"\xEF\xBB\xBF");
    let raw_str = std::str::from_utf8(&raw_bytes[if bom { 3 } else { 0 }..]).map_err(|_| Error::Vault {
        message: format!("{path}: kein gültiges UTF-8"),
        hint: Some("Datei als UTF-8 speichern".into()),
    })?;
    let crlf = raw_str.contains("\r\n");
    let old_lf = raw_str.replace("\r\n", "\n");
    let sp = crate::frontmatter::split(&old_lf);
    let mut fm = match sp.state {
        crate::frontmatter::FrontmatterState::Present { fm, .. } => fm,
        crate::frontmatter::FrontmatterState::Missing => crate::frontmatter::Frontmatter::default(),
        crate::frontmatter::FrontmatterState::Unclosed => {
            if is_write {
                return Err(Error::Vault {
                    message: format!("{path}: Frontmatter nicht geschlossen (fehlendes `---`)"),
                    hint: Some("schließende Zeile `---` ergänzen".into()),
                });
            }
            crate::frontmatter::Frontmatter::default()
        }
    };

    for (k, raw_v) in &validated_set {
        let val = crate::frontmatter::parse_set_value(raw_v);
        fm.set(k, val);
    }
    for k in &validated_unset {
        fm.remove(k);
    }
    if let Some(d) = touch_date {
        fm.set("checked_on", crate::frontmatter::FmValue::Scalar(d));
    }

    let mut changed = false;
    let mut diff = String::new();
    let mut git_warning = None;

    if is_write {
        let new_lf = crate::frontmatter::replace_in_text(&old_lf, &fm);
        check_secret_gate(scan_diff_secrets(&old_lf, &new_lf), req.allow_secret_suspect)?;
        let new_bytes = encode_with_bom_and_eol(&new_lf, bom, crlf);
        changed = new_bytes != raw_bytes;
        diff = unified_diff(path.as_str(), &old_lf, &new_lf);
        if !req.dry_run && changed {
            let tmp = tmp_file(&v.root, "fm")?;
            if let Err(e) = write_file(&tmp, &new_bytes).and_then(|_| rename_retry(&tmp, &full)) {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
            v.sync()?;
            if !req.no_git && v.root.join(".git").exists() {
                git_warning = git_commit_locked(
                    &v.root,
                    &[path.as_str().to_string()],
                    &[],
                    None,
                    &format!("wb fm: {}", path.without_ext()),
                );
            }
        }
    }

    let (get_key, value) = match &req.get {
        Some(gk) => {
            let vk = validate_fm_key(gk)?;
            let val = fm.get(&vk).cloned().ok_or_else(|| Error::NotFound {
                what: "Frontmatter-Schlüssel",
                query: vk.clone(),
                suggestions: fm.keys().into_iter().map(str::to_string).collect(),
            })?;
            (Some(vk), Some(val))
        }
        None => (None, None),
    };
    let entries = if !is_write && req.get.is_none() {
        let mut map = BTreeMap::new();
        for k in fm.keys() {
            if let Some(val) = fm.get(k) {
                map.insert(k.to_string(), val.clone());
            }
        }
        map
    } else {
        BTreeMap::new()
    };

    Ok(FmReport {
        path,
        get_key,
        value,
        entries,
        changed,
        dry_run: req.dry_run,
        diff,
        git_warning,
    })
}
