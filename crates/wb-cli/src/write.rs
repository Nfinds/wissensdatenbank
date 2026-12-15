//! Schreibbefehle `wb new`, `wb log`, `wb mv`, `wb flag`, `wb patch`, `wb fm`:
//! eine Kopfzeile mit dem Ergebnis, dann Einzelheiten; Git- und Dublettenhinweise strikt auf `stderr`.

use std::io::Read;

use wb_core::*;

use crate::fmt::{CmdLine, Ctx, clean, write_json};
use crate::{FlagArgs, FmArgs, LogArgs, Mode, MvArgs, NewArgs, PatchArgs};

type Res = std::result::Result<i32, Error>;

fn line(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(clean(s).as_bytes());
    out.push(b'\n');
}

fn emit_git_warning(warn: Option<&str>) {
    if let Some(w) = warn {
        eprintln!("warn: {}", clean(w));
    }
}

fn read_stdin_string() -> std::result::Result<String, Error> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s).map_err(|e| Error::Io { path: "stdin".into(), source: e })?;
    Ok(s)
}

pub(crate) fn new(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, a: &NewArgs) -> Res {
    let mode = ctx.mode;
    if v.is_read_only() {
        return Err(Error::ReadOnly { action: "wb new".into(), hint: None });
    }
    let note_type = match a.note_type.as_str() {
        "topic" => NoteType::Topic,
        "overview" => NoteType::Overview,
        "source" => NoteType::Source,
        t => return Err(Error::Usage { message: format!("unbekannte Notizart: {t}"), hint: Some("topic | overview | source".into()) }),
    };
    let status = match &a.status {
        None => None,
        Some(s) => Some(NoteStatus::parse(s).ok_or_else(|| Error::Usage {
            message: format!("unbekannter status: {s}"),
            hint: Some("active | paused | done | superseded".into()),
        })?),
    };
    let body = if a.stdin { Some(read_stdin_string()?) } else { a.body.clone() };
    let r = v.new_note(&NewNote {
        title: a.title.clone(),
        note_type,
        project: a.project.clone(),
        status,
        date: a.date.clone(),
        paths: a.paths.clone(),
        source_url: a.url.clone(),
        summary: a.summary.clone(),
        no_link: a.no_link,
        body,
        volatility: a.volatility.clone(),
        expires_on: a.expires_on.clone(),
        tags: a.tags.clone(),
        aliases: a.aliases.clone(),
        folder: a.folder.clone(),
        create_topics_section: a.create_topics_section,
        strict_dedup: a.strict_dedup,
        allow_secret_suspect: a.allow_secret_suspect,
        no_git: a.no_git,
    })?;
    if !r.near_duplicates.is_empty() {
        eprintln!("note: mögliche Dublette im Projekt: {}", clean(&r.near_duplicates.join(", ")));
    }
    emit_git_warning(r.git_warning.as_deref());
    if matches!(mode, Mode::Json | Mode::JsonUtf8 | Mode::Jsonl) {
        write_json(out, mode, &r);
        return Ok(exit::OK);
    }
    if mode == Mode::Paths {
        line(out, r.path.as_str());
        return Ok(exit::OK);
    }
    line(out, &format!("created {}", r.path));
    line(out, &format!("link: {}", r.link));
    // Themennotiz: in der Übersicht eingetragen (`linked:`), sonst der Eintrag zum Nachtragen.
    match (&r.overview, &r.entry, r.linked_line) {
        (Some(o), _, Some(l)) => line(out, &format!("linked: {o} L{l}")),
        (Some(o), Some(e), None) => line(out, &format!("next: in {o} unter Themen verlinken: {e}")),
        _ => {}
    }
    Ok(exit::OK)
}

pub(crate) fn log(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, a: &LogArgs) -> Res {
    let mode = ctx.mode;
    if v.is_read_only() {
        return Err(Error::ReadOnly { action: "wb log".into(), hint: None });
    }
    let text = if a.text.is_empty() { read_stdin_string()? } else { a.text.join(" ") };
    let time = a.time.as_ref().map(|t| if t == "now" { local_time() } else { t.clone() });
    let mut notes_iter = a.notes.iter().cloned();
    let first_note = notes_iter.next();
    let rest_notes: Vec<String> = notes_iter.collect();
    let r = v.append_journal(&NewJournalEntry {
        text,
        note: first_note,
        notes: rest_notes,
        date: a.date.clone(),
        time,
        agent: a.agent.clone(),
        allow_secret_suspect: a.allow_secret_suspect,
        no_git: a.no_git,
    })?;
    v.sync()?;
    emit_git_warning(r.git_warning.as_deref());
    if matches!(mode, Mode::Json | Mode::JsonUtf8 | Mode::Jsonl) {
        write_json(out, mode, &r);
        return Ok(exit::OK);
    }
    if mode == Mode::Paths {
        line(out, r.file.as_str());
        return Ok(exit::OK);
    }
    line(out, &format!("logged {} L{}", r.file, r.line));
    line(out, &format!("  {}", r.text));
    Ok(exit::OK)
}

pub(crate) fn mv(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, a: &MvArgs) -> Res {
    let mode = ctx.mode;
    let r = v.move_note_with(&MoveNote {
        from: a.from.clone(),
        to: a.to.clone(),
        dry_run: a.dry_run,
        no_git: a.no_git,
    })?;
    emit_git_warning(r.git_warning.as_deref());
    if matches!(mode, Mode::Json | Mode::JsonUtf8 | Mode::Jsonl) {
        write_json(out, mode, &r);
        return Ok(exit::OK);
    }
    if mode == Mode::Paths {
        line(out, r.to.as_str());
        return Ok(exit::OK);
    }
    if r.dry_run {
        line(out, &format!("dry-run mv {} -> {} links={} notes={}", r.from, r.to, r.links, r.changed.len()));
        for (p, n) in &r.changed {
            line(out, &format!("  {} {n}", p));
        }
        for d in &r.diffs {
            for dl in d.diff.lines() {
                line(out, dl);
            }
        }
        return Ok(exit::OK);
    }
    line(out, &format!("moved {} -> {} links={} notes={}", r.from, r.to, r.links, r.changed.len()));
    for (p, n) in &r.changed {
        line(out, &format!("  {} {n}", p));
    }
    let mut c = CmdLine::new(&Ctx { mode: Mode::Agent, color: false, global: ctx.global.clone() }, "read");
    c.positional(r.to.without_ext());
    for l in c.lines("next") {
        line(out, &l);
    }
    Ok(exit::OK)
}

pub(crate) fn flag(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, a: &FlagArgs) -> Res {
    let mode = ctx.mode;
    let r = v.flag_note(&FlagNote {
        note: a.note.clone(),
        stale: a.stale,
        superseded: a.superseded,
        clear: a.clear,
        reason: a.reason.clone(),
        replaced_by: a.replaced_by.clone(),
        date: a.date.clone(),
        allow_secret_suspect: a.allow_secret_suspect,
        no_git: a.no_git,
    })?;
    emit_git_warning(r.git_warning.as_deref());
    if matches!(mode, Mode::Json | Mode::JsonUtf8 | Mode::Jsonl) {
        write_json(out, mode, &r);
        return Ok(exit::OK);
    }
    if mode == Mode::Paths {
        line(out, r.path.as_str());
        return Ok(exit::OK);
    }
    line(out, &format!("flagged {} {}", r.path, r.action));
    Ok(exit::OK)
}

pub(crate) fn patch(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, a: &PatchArgs) -> Res {
    let mode_out = ctx.mode;
    if v.is_read_only() {
        return Err(Error::ReadOnly { action: "wb patch".into(), hint: None });
    }
    let mode_count = usize::from(a.replace) + usize::from(a.append) + usize::from(a.prepend) + usize::from(a.str_replace.is_some());
    if mode_count != 1 {
        return Err(Error::Usage {
            message: "genau einen Patch-Modus angeben: --replace, --append, --prepend oder --str-replace".into(),
            hint: Some("wb patch <Notiz>[#Abschnitt] --append --text \"...\"".into()),
        });
    }
    let patch_mode = if let Some(pair) = &a.str_replace {
        if a.text.is_some() || a.stdin {
            return Err(Error::Usage {
                message: "--text/--stdin gilt nicht zusammen mit --str-replace".into(),
                hint: Some("wb patch <Notiz> --str-replace <ALT> <NEU>".into()),
            });
        }
        PatchMode::StrReplace { old: pair[0].clone(), new: pair[1].clone() }
    } else {
        let text = if a.stdin {
            read_stdin_string()?
        } else if let Some(t) = &a.text {
            t.clone()
        } else {
            return Err(Error::Usage {
                message: "--text <TEXT> oder --stdin erforderlich".into(),
                hint: Some("wb patch <Notiz>[#Abschnitt] --append --text \"...\"".into()),
            });
        };
        if a.replace {
            PatchMode::Replace { text }
        } else if a.append {
            PatchMode::Append { text }
        } else {
            PatchMode::Prepend { text }
        }
    };
    let r = v.patch_note(&PatchNote {
        target: a.target.clone(),
        mode: patch_mode,
        expect_hash: a.expect_hash.clone(),
        touch: a.touch,
        date: a.date.clone(),
        dry_run: a.dry_run,
        allow_secret_suspect: a.allow_secret_suspect,
        no_git: a.no_git,
    })?;
    emit_git_warning(r.git_warning.as_deref());
    if matches!(mode_out, Mode::Json | Mode::JsonUtf8 | Mode::Jsonl) {
        write_json(out, mode_out, &r);
        return Ok(exit::OK);
    }
    if mode_out == Mode::Paths {
        line(out, r.path.as_str());
        return Ok(exit::OK);
    }
    let hb = &r.hash_before[..r.hash_before.len().min(16)];
    let ha = &r.hash_after[..r.hash_after.len().min(16)];
    if r.dry_run {
        line(out, &format!("dry-run patch {} changed={} hash={hb}..{ha}", r.path, r.changed));
        for dl in r.diff.lines() {
            line(out, dl);
        }
    } else {
        line(out, &format!("patched {} changed={} hash={ha}", r.path, r.changed));
    }
    Ok(exit::OK)
}

fn fmt_fm_value(v: &FmValue) -> String {
    match v {
        FmValue::Scalar(s) => s.clone(),
        FmValue::List(items) => format!("[{}]", items.join(", ")),
        FmValue::Raw(s) => s.clone(),
    }
}

pub(crate) fn fm(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, a: &FmArgs) -> Res {
    let mode_out = ctx.mode;
    let is_write = a.is_write();
    if is_write && v.is_read_only() {
        return Err(Error::ReadOnly { action: "wb fm".into(), hint: None });
    }
    let mut set_pairs = Vec::with_capacity(a.set.len());
    for item in &a.set {
        let Some((k, val)) = item.split_once('=') else {
            return Err(Error::Usage {
                message: format!("--set erwartet `schlüssel=wert`: {item}"),
                hint: Some("wb fm <Notiz> --set status=active".into()),
            });
        };
        set_pairs.push((k.to_string(), val.to_string()));
    }
    let r = v.edit_frontmatter(&FmEdit {
        note: a.note.clone(),
        get: a.get.clone(),
        set: set_pairs,
        unset: a.unset.clone(),
        touch: a.touch,
        date: a.date.clone(),
        dry_run: a.dry_run,
        allow_secret_suspect: a.allow_secret_suspect,
        no_git: a.no_git,
    })?;
    emit_git_warning(r.git_warning.as_deref());
    if matches!(mode_out, Mode::Json | Mode::JsonUtf8 | Mode::Jsonl) {
        write_json(out, mode_out, &r);
        return Ok(exit::OK);
    }
    if mode_out == Mode::Paths {
        line(out, r.path.as_str());
        return Ok(exit::OK);
    }
    if !is_write {
        if let Some(val) = &r.value {
            line(out, &fmt_fm_value(val));
        } else {
            line(out, &format!("fm {}", r.path));
            for (k, val) in &r.entries {
                line(out, &format!("  {k}: {}", fmt_fm_value(val)));
            }
        }
        return Ok(exit::OK);
    }
    if r.dry_run {
        line(out, &format!("dry-run fm {} changed={}", r.path, r.changed));
        for dl in r.diff.lines() {
            line(out, dl);
        }
    } else {
        line(out, &format!("updated fm {} changed={}", r.path, r.changed));
    }
    if let (Some(k), Some(val)) = (&r.get_key, &r.value) {
        line(out, &format!("{k}: {}", fmt_fm_value(val)));
    }
    Ok(exit::OK)
}
