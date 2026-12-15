//! Ausgabeformate: Agent (Standard), JSON, Mensch. Alles wird in einen Puffer geschrieben
//! und erst am Ende ausgegeben (kein halber Text bei Fehlern).
//!
//! Budget (Vertrag §15.3): `--budget` ist eine harte Obergrenze für stdout, gemessen wie die
//! Preise (`~t` = Zeichen × 2/7 aufgerundet, +1 je Zeile), auch mit `--json` und `--links`.
//! Kopfzeile und die kleinste sinnvolle Einheit (erster Treffer, erster Textteil) erscheinen
//! immer; reicht das Budget dafür nicht oder liegt es unter dem Mindestwert, hebt `wb` es an und
//! nennt das angehobene Budget in der Kopfzeile (`budget=N(angehoben)`, JSON `budget_raised`).
//!
//! `more:` (§15.4): unverändert ausführbarer Befehl, der vorankommt und alle ergebnisbestimmenden
//! Schalter mitführt, in Git-Bash und PowerShell gleich zitiert. Erläuterungen stehen in `note:`.

use std::borrow::Cow;

use serde::Serialize;
use wb_core::graph::{DEFAULT_PAGERANK_DAMPING, DEFAULT_PAGERANK_ITERS, EgoHop, GraphNode, IslandComponent, LinkDir, RankEntry, RelatedHit, UnlinkedMention};
use wb_core::text::{estimate_tokens, sentences, truncate_chars};
use wb_core::*;

use crate::{
    CheckArgs, ContextArgs, GraphArgs, HandoffArgs, LinksArgs, ListArgs, Mode, ReadArgs, RecentArgs, RelatedArgs, SearchArgs, StatsArgs, StatsSortKind,
};

type Res = std::result::Result<i32, Error>;
type TextRes = std::result::Result<(String, i32), Error>;

/// Mindestbudgets (in `wb --help` dokumentiert).
pub(crate) const MIN_SEARCH: u32 = 80;
pub(crate) const MIN_READ: u32 = 60;
pub(crate) const MIN_CONTEXT: u32 = 200;
pub(crate) const MIN_HANDOFF: u32 = 200;
pub(crate) const MIN_LIST_CMD: u32 = 80;

/// Aufrufumgebung aller Ausgaben.
pub(crate) struct Ctx {
    pub mode: Mode,
    pub color: bool,
    /// Globale Schalter, die beim Aufruf auf der Kommandozeile standen (Schalter, Wert), für
    /// `more:` und `next:`; Umgebungsvariablen gelten ohnehin weiter.
    pub global: Vec<(String, Option<String>)>,
}

// ---------------- Puffer, Kosten, Steuerzeichen ----------------

/// Preis einer Ausgabezeile in Token (Zeile plus Zeilenende).
pub(crate) fn cost(s: &str) -> u32 {
    estimate_tokens(s).saturating_add(1)
}

/// Preis eines mehrzeiligen Textes.
fn text_cost(s: &str) -> u32 {
    s.lines().fold(0u32, |a, l| a.saturating_add(cost(l)))
}

fn is_ctrl(c: char) -> bool {
    (c < ' ' && c != '\t') || ('\u{7f}'..='\u{9f}').contains(&c) || matches!(c, '\u{2028}' | '\u{2029}') || wb_core::is_bidi_control(c)
}

/// Steuerzeichen aus Notizinhalten sichtbar ersetzen (§15.7, §19.5): C0 außer Tabulator als
/// Steuerzeichenbild (␛ für ESC), DEL als ␡, C1 und Richtungssteuerung (U+202E u. a.) als �,
/// Zeilen- und Absatztrenner U+2028/9 als ␤. Die Zeichenzahl bleibt gleich.
pub(crate) fn clean(s: &str) -> Cow<'_, str> {
    if !s.chars().any(is_ctrl) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(
        s.chars()
            .map(|c| match c {
                '\u{0}'..='\u{1f}' if c != '\t' => char::from_u32(0x2400 + c as u32).unwrap_or('\u{fffd}'),
                '\u{7f}' => '\u{2421}',
                '\u{80}'..='\u{9f}' => '\u{fffd}',
                '\u{2028}' | '\u{2029}' => '\u{2424}',
                c if wb_core::is_bidi_control(c) => '\u{fffd}',
                _ => c,
            })
            .collect(),
    )
}

/// Ausgabepuffer mit Tokenzähler. Jede Zeile wird von Steuerzeichen befreit.
struct Buf<'a> {
    out: &'a mut Vec<u8>,
    used: u32,
    color: bool,
}

impl<'a> Buf<'a> {
    fn new(out: &'a mut Vec<u8>, color: bool) -> Self {
        Buf { out, used: 0, color }
    }
    fn line(&mut self, s: &str) {
        let s = clean(s);
        self.used = self.used.saturating_add(cost(&s));
        self.out.extend_from_slice(s.as_bytes());
        self.out.push(b'\n');
    }
    fn styled(&mut self, s: &str, code: &str) {
        let s = clean(s);
        self.used = self.used.saturating_add(cost(&s));
        if self.color {
            self.out.extend_from_slice(format!("\x1b[{code}m{s}\x1b[0m\n").as_bytes());
        } else {
            self.out.extend_from_slice(s.as_bytes());
            self.out.push(b'\n');
        }
    }
    fn bold(&mut self, s: &str) {
        self.styled(s, "1")
    }
    fn dim(&mut self, s: &str) {
        self.styled(s, "2")
    }
    /// Ausschnitt mit hervorgehobenen Trefferwörtern (nur mit Farbe).
    fn highlighted(&mut self, prefix: &str, s: &str, hl: &[(usize, usize)]) {
        if !self.color {
            return self.line(&format!("{prefix}{s}"));
        }
        let plain = clean(&format!("{prefix}{s}")).into_owned();
        self.used = self.used.saturating_add(cost(&plain));
        let mut o = String::from(prefix);
        let mut pos = 0;
        for &(a, b) in hl {
            if a < pos || b > s.len() || !s.is_char_boundary(a) || !s.is_char_boundary(b) {
                continue;
            }
            o.push_str(&clean(&s[pos..a]));
            o.push_str("\x1b[1;33m");
            o.push_str(&clean(&s[a..b]));
            o.push_str("\x1b[0m");
            pos = b;
        }
        o.push_str(&clean(&s[pos..]));
        self.out.extend_from_slice(o.as_bytes());
        self.out.push(b'\n');
    }
}

/// `p` Prozent von `x`, ohne Überlauf.
fn pct(x: u32, p: u32) -> u32 {
    (x as u64 * p as u64 / 100) as u32
}

/// Höchstzahl Zeichen, deren Zeile `room` Token kostet.
fn chars_for(room: u32) -> usize {
    (room.saturating_sub(1) as usize).saturating_mul(7) / 2
}

/// `s` auf höchstens `max` Zeichen kürzen, mit `…` am Ende, wenn gekürzt.
fn fit(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

/// Budget mit Mindestwert; `true`, wenn angehoben.
fn effective(requested: u32, min: u32) -> (u32, bool) {
    if requested < min { (min, true) } else { (requested, false) }
}

fn budget_note(budget: u32, raised: bool) -> String {
    if raised { format!(" budget={budget}(angehoben)") } else { String::new() }
}

// ---------------- Zitieren und Befehle ----------------

fn has_any(s: &str, set: &[char]) -> bool {
    s.chars().any(|c| set.contains(&c))
}

/// Ein Argument so zitieren, dass es in Git-Bash und PowerShell gleich ankommt (§15.4).
/// Zweiter Wert `false`: nur für Bash richtig (enthält `"`, oder einfache Anführungszeichen und
/// zugleich `$`, Backtick, `\` oder `!`). Windows-Dateinamen enthalten nie `"`.
pub(crate) fn shell_word(s: &str) -> (String, bool) {
    const SINGLE: &[char] = &['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}'];
    const DOUBLE_BAD: &[char] = &['"', '$', '`', '\\', '!', '\u{201c}', '\u{201d}', '\u{201e}'];
    let bare = !s.is_empty()
        && !s.starts_with(['-', '#', '~', '@'])
        && s.chars().all(|c| c.is_alphanumeric() || "/._:#-".contains(c));
    if bare {
        return (s.to_string(), true);
    }
    if !has_any(s, SINGLE) {
        // PowerShell 5.1 reicht `"` in Argumenten an Programme nicht unversehrt weiter.
        return (format!("'{s}'"), !s.contains('"'));
    }
    if !has_any(s, DOUBLE_BAD) {
        return (format!("\"{s}\""), true);
    }
    (format!("'{}'", s.replace('\'', "'\\''")), false)
}

/// Zitat für Kopfzeilen (`q="…"`); kein Befehl.
pub(crate) fn quote_arg(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\\\""))
}

/// Ausführbarer `wb`-Befehl für `more:` und `next:`.
pub(crate) struct CmdLine {
    s: String,
    portable: bool,
}

impl CmdLine {
    pub(crate) fn new(ctx: &Ctx, sub: &str) -> CmdLine {
        let mut c = CmdLine { s: "wb".into(), portable: true };
        for (flag, val) in &ctx.global {
            c.flag(flag);
            if let Some(v) = val {
                c.arg(v);
            }
        }
        match ctx.mode {
            Mode::Json => {
                c.flag("--json");
            }
            Mode::JsonUtf8 => {
                c.opt("--format", "json-utf8");
            }
            Mode::Jsonl => {
                c.opt("--format", "jsonl");
            }
            Mode::Paths => {
                c.opt("--format", "paths");
            }
            Mode::Human => {
                c.flag("--human");
            }
            Mode::Agent => {}
        }
        c.flag(sub);
        c
    }
    pub(crate) fn flag(&mut self, f: &str) -> &mut Self {
        self.s.push(' ');
        self.s.push_str(f);
        self
    }
    pub(crate) fn arg(&mut self, a: &str) -> &mut Self {
        let (q, p) = shell_word(a);
        self.portable &= p;
        self.s.push(' ');
        self.s.push_str(&q);
        self
    }
    pub(crate) fn opt(&mut self, f: &str, v: &str) -> &mut Self {
        self.flag(f);
        self.arg(v)
    }
    /// Positionsargument, das mit `-` beginnen darf.
    pub(crate) fn positional(&mut self, a: &str) -> &mut Self {
        if a.starts_with('-') {
            self.flag("--");
        }
        self.arg(a)
    }
    pub(crate) fn as_str(&self) -> &str {
        &self.s
    }
    /// Zeilen `<prefix>: <befehl>` und, falls nötig, der Hinweis auf die Bash-Zitierung.
    pub(crate) fn lines(&self, prefix: &str) -> Vec<String> {
        let mut v = vec![format!("{prefix}: {}", self.s)];
        if !self.portable {
            v.push("note: Argument mit Anführungszeichen: Befehl ist für Bash zitiert".into());
        }
        v
    }
    fn cost(&self, prefix: &str) -> u32 {
        self.lines(prefix).iter().map(|l| cost(l)).sum()
    }
}

fn parse_kind(s: &Option<String>) -> std::result::Result<Option<SectionKind>, Error> {
    match s {
        None => Ok(None),
        Some(k) => SectionKind::parse(k).map(Some).ok_or_else(|| Error::Usage {
            message: format!("unbekannte Abschnittsart: {k}"),
            hint: Some("state | open | decisions | lessons | evidence | sources | paths | topics | other".into()),
        }),
    }
}

// ---------------- JSON ----------------

/// JSON im gewünschten Modus: `Mode::Json` reines ASCII (`\uXXXX` für PowerShell 5.1),
/// `Mode::JsonUtf8` unkodiertes UTF-8, `Mode::Jsonl` ein kompaktes JSON-Objekt pro Zeile.
fn json_string_for<T: Serialize + ?Sized>(mode: Mode, v: &T) -> String {
    if mode == Mode::Jsonl {
        return json_compact_line(v);
    }
    let raw = serde_json::to_string_pretty(v).expect("json");
    let mut s = if mode == Mode::Json { ascii_json(&raw) } else { raw };
    s.push('\n');
    s
}

/// Zeilenform für die budgetierten Befehle (search, read, context, handoff, stats; Vertrag §17.2):
/// ohne Einrückung, jedes Element einer Liste der obersten Ebene auf einer eigenen Zeile, alles andere
/// kompakt. `Mode::Json` reines ASCII, `Mode::JsonUtf8` unkodiertes UTF-8, `Mode::Jsonl` einzeilig.
fn json_lines_for<T: Serialize + ?Sized>(mode: Mode, v: &T) -> String {
    if mode == Mode::Jsonl {
        return json_compact_line(v);
    }
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, LineFormatter::default());
    v.serialize(&mut ser).expect("json");
    let raw = std::str::from_utf8(&buf).expect("utf8");
    let mut s = if mode == Mode::Json { ascii_json(raw) } else { raw.to_string() };
    s.push('\n');
    s
}

/// Ein kompaktes, gültiges UTF-8-JSON-Objekt auf genau einer Zeile (für `--format jsonl`).
fn json_compact_line<T: Serialize + ?Sized>(v: &T) -> String {
    let mut s = serde_json::to_string(v).expect("json");
    s.push('\n');
    s
}

/// Packt JSONL-Zeilen (je ein Objekt pro Zeile) unter einem harten Budget (mindestens 1, wenn nicht leer).
fn emit_jsonl_budgeted<T: Serialize>(items: &[T], requested_budget: Option<u32>, min_budget: u32) -> String {
    if items.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = items.iter().map(json_compact_line).collect();
    let Some(req) = requested_budget else {
        return lines.concat();
    };
    let (budget, _) = effective(req, min_budget);
    let mut out = String::new();
    let mut used = 0u32;
    for (i, line) in lines.iter().enumerate() {
        let c = text_cost(line);
        if i > 0 && used.saturating_add(c) > budget {
            break;
        }
        out.push_str(line);
        used = used.saturating_add(c);
    }
    out
}

/// Gibt deduplizierte `NotePath`-Zeilen (eine pro Zeile, ohne Kopfzeile) für `--format paths` aus.
fn emit_paths_budgeted<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    requested_budget: Option<u32>,
    min_budget: u32,
) -> String {
    let mut seen: std::collections::HashSet<&'a str> = std::collections::HashSet::new();
    let mut uniq: Vec<&'a str> = Vec::new();
    for p in paths {
        if !p.is_empty() && seen.insert(p) {
            uniq.push(p);
        }
    }
    if uniq.is_empty() {
        return String::new();
    }
    let budget_opt = requested_budget.map(|req| effective(req, min_budget).0);
    let mut out = String::new();
    let mut used = 0u32;
    for (i, p) in uniq.iter().enumerate() {
        let cleaned = clean(p);
        let c = cost(&cleaned);
        if let Some(b) = budget_opt
            && i > 0
            && used.saturating_add(c) > b
        {
            break;
        }
        out.push_str(&cleaned);
        out.push('\n');
        used = used.saturating_add(c);
    }
    out
}

#[derive(Default)]
struct LineFormatter {
    depth: usize,
    root_array: Option<bool>,
    nonempty: Vec<bool>,
}

impl LineFormatter {
    fn array_newline_depth(&self) -> usize {
        if self.root_array == Some(true) { 1 } else { 2 }
    }
}

impl serde_json::ser::Formatter for LineFormatter {
    fn begin_array<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        if self.root_array.is_none() {
            self.root_array = Some(true);
        }
        self.depth += 1;
        self.nonempty.push(false);
        w.write_all(b"[")
    }
    fn end_array<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        let nonempty = self.nonempty.pop().unwrap_or(false);
        if self.depth == self.array_newline_depth() && nonempty {
            w.write_all(b"\n")?;
        }
        self.depth -= 1;
        w.write_all(b"]")
    }
    fn begin_array_value<W: ?Sized + std::io::Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
        if let Some(x) = self.nonempty.last_mut() {
            *x = true;
        }
        if !first {
            w.write_all(b",")?;
        }
        if self.depth == self.array_newline_depth() {
            w.write_all(b"\n")?;
        }
        Ok(())
    }
    fn begin_object<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        if self.root_array.is_none() {
            self.root_array = Some(false);
        }
        self.depth += 1;
        self.nonempty.push(false);
        w.write_all(b"{")
    }
    fn end_object<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
        self.nonempty.pop();
        self.depth -= 1;
        w.write_all(b"}")
    }
}

/// Ersetzt Nicht-ASCII in fertigem JSON durch `\uXXXX`.
fn ascii_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 1);
    let mut buf = [0u16; 2];
    for c in s.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for u in c.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{:04x}", u));
            }
        }
    }
    out
}

pub(crate) fn write_json<T: Serialize + ?Sized>(out: &mut Vec<u8>, mode: Mode, v: &T) {
    out.extend_from_slice(json_string_for(mode, v).as_bytes());
}

/// Größtes `n` in `lo..=hi`, für das `fits(n)` gilt (monoton fallend); sonst `lo`.
fn largest_fitting(lo: usize, hi: usize, fits: impl Fn(usize) -> bool) -> usize {
    if hi <= lo || fits(hi) {
        return hi.max(lo);
    }
    let (mut a, mut b) = (lo, hi); // fits(a) angenommen oder a = lo, !fits(b)
    while b - a > 1 {
        let m = a + (b - a) / 2;
        if fits(m) { a = m } else { b = m }
    }
    a
}

// ---------------- sync ----------------

pub(crate) fn sync(out: &mut Vec<u8>, mode: Mode, r: &SyncReport) {
    match mode {
        Mode::Json | Mode::JsonUtf8 | Mode::Jsonl => write_json(out, mode, r),
        Mode::Paths => {}
        Mode::Agent | Mode::Human => {
            let mut b = Buf::new(out, false);
            b.line(&format!(
                "sync scanned={} added={} changed={} removed={} touched={} full={} errors={}",
                r.scanned,
                r.added,
                r.changed,
                r.removed,
                r.touched,
                r.full_rebuild,
                r.errors.len()
            ));
        }
    }
}

// ---------------- search ----------------

pub(crate) fn search(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, a: &SearchArgs) -> Res {
    if a.limit == 0 {
        return Err(Error::Usage { message: "--limit muss mindestens 1 sein".into(), hint: Some("--limit 8 (Standard)".into()) });
    }
    if a.per_note == 0 {
        return Err(Error::Usage { message: "--per-note muss mindestens 1 sein".into(), hint: Some("--per-note 2 (Standard)".into()) });
    }
    let text = a.terms.join(" ");
    let note_type = match &a.note_type {
        None => None,
        Some(t) => Some(NoteType::parse(t).ok_or_else(|| Error::Usage {
            message: format!("unbekannte Notizart: {t}"),
            hint: Some("overview | topic | source | other".into()),
        })?),
    };
    let status = match &a.status {
        None => None,
        Some(s) => Some(NoteStatus::parse(s).ok_or_else(|| Error::Usage {
            message: format!("unbekannter status: {s}"),
            hint: Some("active | paused | done | superseded".into()),
        })?),
    };
    let sort = SearchSort::parse(&a.sort).ok_or_else(|| Error::Usage {
        message: format!("unbekannte Sortierung: {}", a.sort),
        hint: Some("score | updated | checked".into()),
    })?;
    let q = SearchQuery {
        text: text.clone(),
        project: a.project.clone(),
        note_type,
        kind: parse_kind(&a.kind)?,
        prefix: a.prefix.clone(),
        status,
        include_superseded: a.all,
        tags: a.tags.clone(),
        since: a.since.clone(),
        until: a.until.clone(),
        sort,
        offset: a.offset,
        limit: a.limit,
        per_note: a.per_note,
    };
    let r = v.search(&q)?;
    let code = if r.total == 0 { exit::NOT_FOUND } else { exit::OK };
    let total = r.total as u64;
    let more_cmd = |next: u64| -> CmdLine {
        let mut c = CmdLine::new(ctx, "search");
        if let Some(p) = &a.project {
            c.opt("-p", p);
        }
        if let Some(t) = &a.note_type {
            c.opt("-t", t);
        }
        if let Some(k) = &a.kind {
            c.opt("-k", k);
        }
        if let Some(p) = &a.prefix {
            c.opt("--prefix", p);
        }
        if let Some(s) = &a.status {
            c.opt("-s", s);
        }
        if a.all {
            c.flag("--all");
        }
        for tag in &a.tags {
            c.opt("--tag", tag);
        }
        if let Some(s) = &a.since {
            c.opt("--since", s);
        }
        if let Some(u) = &a.until {
            c.opt("--until", u);
        }
        if sort != SearchSort::Score {
            c.opt("--sort", sort.as_str());
        }
        if a.per_note != crate::SEARCH_PER_NOTE {
            c.opt("--per-note", &a.per_note.to_string());
        }
        if a.limit != crate::SEARCH_LIMIT {
            c.opt("--limit", &a.limit.to_string());
        }
        if a.budget != crate::SEARCH_BUDGET {
            c.opt("--budget", &a.budget.to_string());
        }
        c.opt("--offset", &next.to_string());
        if !text.is_empty() {
            c.positional(&text);
        }
        c
    };
    let next_of = |shown: usize| r.offset as u64 + shown as u64;

    if ctx.mode == Mode::Paths {
        let s = emit_paths_budgeted(r.hits.iter().map(|h| h.path.as_str()), Some(a.budget), MIN_SEARCH);
        out.extend_from_slice(s.as_bytes());
        return Ok(code);
    }

    if ctx.mode.is_json_obj() || ctx.mode == Mode::Jsonl {
        // Schlanke Form (Vertrag §17.2): kompakt, eine Zeile je Treffer, keine Felder, die ein
        // anderes wiederholen (`path` und `section_title` stehen in `address`, `rank` ordnet,
        // `highlights` und `score` dienen nur der Anzeige), leere Felder fallen weg, `terms` nur
        // mit Begriffen, zu denen der Text eine `note:` schriebe.
        #[derive(Clone, Copy, Serialize)]
        struct JTerm<'a> {
            raw: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            corrected: Option<&'a str>,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            stopword: bool,
            sections: u32,
        }
        #[derive(Serialize)]
        struct J<'a> {
            query: &'a str,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            terms: Vec<JTerm<'a>>,
            total: u32,
            offset: usize,
            budget: u32,
            budget_raised: bool,
            shown: usize,
            more: Option<String>,
            hits: Vec<JHit<'a>>,
        }
        #[derive(Serialize)]
        struct JHit<'a> {
            rank: u32,
            address: &'a str,
            line_start: u32,
            line_end: u32,
            #[serde(skip_serializing_if = "is_other")]
            kind: SectionKind,
            note_type: NoteType,
            #[serde(skip_serializing_if = "Option::is_none")]
            status: Option<NoteStatus>,
            #[serde(skip_serializing_if = "Option::is_none")]
            project: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            date: Option<&'a str>,
            tokens: u32,
            snippet: Cow<'a, str>,
            #[serde(skip_serializing_if = "is_zero")]
            more_in_note: u32,
            #[serde(skip_serializing_if = "str::is_empty")]
            breadcrumb: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            flagged_stale: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            flagged_reason: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            superseded_by: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            project_status: Option<NoteStatus>,
        }
        fn is_other(k: &SectionKind) -> bool {
            *k == SectionKind::Other
        }
        fn is_zero(n: &u32) -> bool {
            *n == 0
        }
        let terms: Vec<JTerm> = r
            .terms
            .iter()
            .filter(|t| t.corrected.is_some() || t.stopword || t.sections == 0)
            .map(|t| JTerm { raw: &t.raw, corrected: t.corrected.as_deref(), stopword: t.stopword, sections: t.sections })
            .collect();
        fn jhit(h: &SearchHit) -> JHit<'_> {
            JHit {
                rank: h.rank,
                address: &h.address,
                line_start: h.line_start,
                line_end: h.line_end,
                kind: h.kind,
                note_type: h.note_type,
                status: h.status,
                project: h.project.as_deref(),
                date: h.date.as_deref(),
                tokens: h.tokens,
                snippet: Cow::Borrowed(&h.snippet),
                more_in_note: h.more_in_note,
                breadcrumb: &h.breadcrumb,
                flagged_stale: h.flagged_stale.as_deref(),
                flagged_reason: h.flagged_reason.as_deref(),
                superseded_by: h.superseded_by.as_deref(),
                project_status: h.project_status,
            }
        }
        // `first`: gekürzter Ausschnitt des ersten Treffers.
        let render = |n: usize, budget: u32, raised: bool, first: Option<&str>| -> String {
            let more = (next_of(n) < total).then(|| more_cmd(next_of(n)).as_str().to_string());
            let mut hits: Vec<JHit> = r.hits.iter().take(n).map(jhit).collect();
            if let (Some(f), Some(h)) = (first, hits.first_mut()) {
                h.snippet = Cow::Borrowed(f);
            }
            json_lines_for(
                ctx.mode,
                &J {
                    query: &r.query,
                    terms: terms.clone(),
                    total: r.total,
                    offset: r.offset,
                    budget,
                    budget_raised: raised,
                    shown: n,
                    more,
                    hits,
                },
            )
        };
        if ctx.mode == Mode::Jsonl {
            let jhits: Vec<JHit> = r.hits.iter().map(jhit).collect();
            let s = emit_jsonl_budgeted(&jhits, Some(a.budget), MIN_SEARCH);
            out.extend_from_slice(s.as_bytes());
            return Ok(code);
        }
        let (budget, raised) = effective(a.budget, MIN_SEARCH);
        let min_n = r.hits.len().min(1);
        let n = largest_fitting(min_n, r.hits.len(), |n| text_cost(&render(n, budget, raised, None)) <= budget);
        let mut s = render(n, budget, raised, None);
        const MIN_SNIPPET: usize = 40;
        let mut first: Option<String> = None;
        if text_cost(&s) > budget && n == 1 {
            // Wie im Text: der erste Ausschnitt wird gekürzt, bevor das Budget steigt.
            let full = r.hits[0].snippet.chars().count();
            if full > MIN_SNIPPET {
                let (mut lo, mut hi) = (MIN_SNIPPET, full);
                while hi - lo > 1 {
                    let m = lo + (hi - lo) / 2;
                    if text_cost(&render(1, budget, raised, Some(&fit(&r.hits[0].snippet, m)))) <= budget { lo = m } else { hi = m }
                }
                let f = fit(&r.hits[0].snippet, lo);
                s = render(1, budget, raised, Some(&f));
                first = Some(f);
            }
        }
        if text_cost(&s) > budget {
            // Selbst der gekürzte erste Treffer passt nicht: Budget anheben und das sagen.
            let need = text_cost(&render(n, 99_999, true, first.as_deref()));
            s = render(n, need, true, first.as_deref());
        }
        out.extend_from_slice(s.as_bytes());
        return Ok(code);
    }

    // Zeilen vorbereiten, dann nach Budget packen
    let today_days = days_from_date(&local_today());
    let mut blocks: Vec<(String, &SearchHit)> = Vec::new();
    for h in &r.hits {
        let age_tag = match (today_days, h.date.as_deref().and_then(days_from_date)) {
            (Some(t), Some(d)) if t - d >= 60 => format!(" [ALT:{}d]", t - d),
            (Some(t), Some(d)) if t - d >= 30 => format!(" ({}d)", t - d),
            _ => String::new(),
        };
        let mut head = format!(
            "{} {} L{}-{} {} {}{} ~{}t",
            h.rank,
            h.address,
            h.line_start,
            h.line_end,
            h.note_type,
            h.date.as_deref().unwrap_or("-"),
            age_tag,
            h.tokens
        );
        if h.kind != SectionKind::Other {
            head.push_str(&format!(" [{}]", h.kind));
        }
        let is_superseded = h.status == Some(NoteStatus::Superseded) || h.project_status == Some(NoteStatus::Superseded);
        if h.flagged_stale.is_some() && !is_superseded {
            head.push_str(" [FLAGGED-STALE]");
        }
        if is_superseded {
            head.push_str(" [SUPERSEDED]");
        }
        if h.more_in_note > 0 {
            head.push_str(&format!(" +{}sec", h.more_in_note));
        }
        if h.breadcrumb.matches(" > ").count() >= 2 {
            head.push_str(&format!(" ({})", truncate_chars(&h.breadcrumb, 80)));
        }
        blocks.push((head, h));
    }
    let mut notes = Vec::new();
    for t in &r.terms {
        if let Some(cor) = &t.corrected {
            notes.push(format!("{}→{} (Tippfehler?)", t.raw, cor));
        }
        if t.stopword {
            notes.push(format!("{} ignoriert", t.raw));
        }
        if t.sections == 0 && !t.stopword {
            notes.push(format!("{} ohne Treffer", t.raw));
        }
    }
    let filtered = q.project.is_some()
        || q.note_type.is_some()
        || q.kind.is_some()
        || q.prefix.is_some()
        || q.status.is_some()
        || !q.tags.is_empty()
        || q.since.is_some()
        || q.until.is_some();
    if r.total == 0
        && filtered
        && !text.trim().is_empty()
        && let Ok(all) = v.search(&SearchQuery { text: text.clone(), offset: 0, limit: 1, per_note: a.per_note, ..Default::default() })
        && all.total > 0
    {
        notes.push(format!("{} Treffer ohne Filter", all.total));
    }
    let note_line = (!notes.is_empty()).then(|| format!("note: {}", notes.join("; ")));
    let header = |shown: usize, price: u32, budget: u32, raised: bool| -> String {
        let range = if shown == 0 { "0".to_string() } else { format!("{}-{}", r.offset as u64 + 1, next_of(shown)) };
        format!("q={} hits={}/{} ~{}t{}", quote_arg(&text), range, r.total, price, budget_note(budget, raised))
    };
    let (mut budget, mut raised) = effective(a.budget, MIN_SEARCH);
    let price_all = r.hits.iter().fold(0u32, |s, h| s.saturating_add(h.tokens));
    // Obere Schranken für Kopfzeile, Hinweis und `more:` (längste denkbare Zahlen).
    let fixed = cost(&clean(&header(r.hits.len(), price_all, 99_999, true)))
        + note_line.as_deref().map(|l| cost(&clean(l))).unwrap_or(0)
        + if next_of(0) < total { more_cmd(next_of(r.hits.len()).max(next_of(0))).cost("more") } else { 0 };
    const MIN_SNIPPET: usize = 40;
    let unit = blocks.first().map(|(h, hit)| cost(&clean(h)) + cost(&fit(&format!("  {}", hit.snippet), MIN_SNIPPET))).unwrap_or(0);
    if fixed + unit > budget {
        budget = fixed + unit;
        raised = true;
    }
    let mut used = fixed;
    let mut shown = 0usize;
    let mut first_snip: Option<String> = None;
    for (i, (h, hit)) in blocks.iter().enumerate() {
        let snip = clean(&format!("  {}", hit.snippet)).into_owned();
        let cst = cost(&clean(h)) + cost(&snip);
        if used + cst <= budget {
            used += cst;
            shown += 1;
        } else if i == 0 {
            let room = budget.saturating_sub(used).saturating_sub(cost(&clean(h)));
            first_snip = Some(fit(&snip, chars_for(room).max(MIN_SNIPPET)));
            shown = 1;
            break;
        } else {
            break;
        }
    }
    let price: u32 = blocks.iter().take(shown).fold(0u32, |s, b| s.saturating_add(b.1.tokens));
    let mut b = Buf::new(out, ctx.color);
    b.bold(&header(shown, price, budget, raised));
    if let Some(l) = &note_line {
        b.line(l);
    }
    for (i, (h, hit)) in blocks.iter().take(shown).enumerate() {
        b.bold(h);
        match (&first_snip, i) {
            (Some(s), 0) => b.line(s),
            _ => b.highlighted("  ", &hit.snippet, &hit.highlights),
        }
    }
    if next_of(shown) < total {
        for l in more_cmd(next_of(shown)).lines("more") {
            b.dim(&l);
        }
    }
    Ok(code)
}

// ---------------- read ----------------

/// Ausgewählter Text: Zeile `from` ab Spalte `col` (1-basiert, Zeichen) bis Zeile `to`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Range {
    from: u32,
    col: u32,
    to: u32,
}

impl Range {
    fn spec(&self) -> String {
        let a = if self.col > 1 { format!("{}:{}", self.from, self.col) } else { self.from.to_string() };
        if self.to == self.from { a } else { format!("{a}-{}", self.to) }
    }
}

fn ranges_spec(r: &[Range]) -> String {
    r.iter().map(Range::spec).collect::<Vec<_>>().join(",")
}

/// `--lines`: `A`, `A-B`, `A-` oder `A:S-B` (ab Zeichen S der Zeile A), mehrere mit Komma.
fn parse_lines(s: &str, total: u32) -> std::result::Result<Vec<Range>, Error> {
    let bad = || Error::Usage {
        message: format!("ungültiger Zeilenbereich: {s}"),
        hint: Some("--lines 10-20, --lines 10, --lines 10-, --lines 8:1201-10 (ab Zeichen 1201), mehrere mit Komma".into()),
    };
    let num = |x: &str| x.trim().parse::<u32>().map_err(|_| bad());
    let mut out = Vec::new();
    for part in s.split(',') {
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a, Some(b)),
            None => (part, None),
        };
        let (from, col) = match a.split_once(':') {
            Some((l, c)) => (num(l)?, num(c)?),
            None => (num(a)?, 1),
        };
        let to = match b {
            None => from,
            Some(b) if b.trim().is_empty() => total.max(from),
            Some(b) => num(b)?,
        };
        if from == 0 || col == 0 || to < from {
            return Err(bad());
        }
        if from > total {
            return Err(Error::NotFound {
                what: "Zeile",
                query: format!("{from} (Notiz hat {total} Zeilen)"),
                suggestions: vec![format!("--lines 1-{total}")],
            });
        }
        out.push(Range { from, col, to: to.min(total) });
    }
    Ok(out)
}

/// Erstes Zeichen ab Spalte `col` (1-basiert).
fn from_col(s: &str, col: u32) -> &str {
    match s.char_indices().nth(col.saturating_sub(1) as usize) {
        Some((i, _)) => &s[i..],
        None => "",
    }
}

/// Wie viele Zeichen von `s` in `room` Token passen (mit `…`): bevorzugt Satzende, sonst
/// Leerzeichen in der zweiten Hälfte, sonst Zeichengrenze. Mindestens 1, wenn `s` nicht leer ist.
fn cut_chars(s: &str, room: u32) -> usize {
    let n = s.chars().count();
    let max = chars_for(room).saturating_sub(1).max(1).min(n);
    if max >= n {
        return n;
    }
    let byte_max = s.char_indices().nth(max).map(|(i, _)| i).unwrap_or(s.len());
    let mut best = 0usize;
    for (_, e) in sentences(s) {
        if e <= byte_max {
            best = e;
        }
    }
    let to_chars = |b: usize| s[..b].chars().count();
    if best > 0 && to_chars(best) * 2 >= max {
        return to_chars(best);
    }
    if let Some(sp) = s[..byte_max].rfind(' ')
        && to_chars(sp + 1) * 2 >= max
    {
        return to_chars(sp + 1);
    }
    max
}

/// Text der Bereiche ausgeben, solange er in `cap` passt. Liefert die nicht ausgegebenen
/// Bereiche (leer, wenn alles kam). `force`: den ersten Teil auch über `cap` hinaus zeigen.
fn emit_ranges(b: &mut Buf, lines: &[&str], ranges: &[Range], cap: u32, mut force: bool) -> Vec<Range> {
    for (ri, r) in ranges.iter().enumerate() {
        for n in r.from..=r.to {
            let full = lines.get(n as usize - 1).copied().unwrap_or("");
            let col = if n == r.from { r.col } else { 1 };
            let text = clean(from_col(full, col)).into_owned();
            if b.used.saturating_add(cost(&text)) <= cap {
                b.line(&text);
                force = false;
                continue;
            }
            let room = cap.saturating_sub(b.used);
            let room = if force { room.max(12) } else { room };
            if room >= 6 && !text.is_empty() {
                let k = cut_chars(&text, room);
                if k < text.chars().count() {
                    let part: String = text.chars().take(k).collect();
                    b.line(&format!("{part}…"));
                    let mut rest = vec![Range { from: n, col: col + k as u32, to: r.to }];
                    rest.extend_from_slice(&ranges[ri + 1..]);
                    return rest;
                }
            }
            let mut rest = vec![Range { from: n, col, to: r.to }];
            rest.extend_from_slice(&ranges[ri + 1..]);
            return rest;
        }
    }
    Vec::new()
}

/// Kopf von `read --json`: was die Textkopfzeile zeigt, dazu Titel und Auffälliges; ohne
/// `type_raw`, `summary`, `mtime`, `bytes` (Vertrag §17.2).
#[derive(Serialize)]
struct ReadMeta<'a> {
    path: &'a NotePath,
    title: &'a str,
    note_type: NoteType,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checked_on: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    aliases: &'a [String],
    lines: u32,
    tokens: u32,
    links_out: u32,
    links_in: u32,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    frontmatter_problems: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    flagged_stale: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    flagged_reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    superseded_by: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    volatility: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_on: Option<&'a str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pinned: bool,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    tags: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    project_status: Option<NoteStatus>,
}

impl<'a> ReadMeta<'a> {
    fn of(m: &'a NoteMeta) -> Self {
        ReadMeta {
            path: &m.path,
            title: &m.title,
            note_type: m.note_type,
            project: m.project.as_deref(),
            status: m.status.as_deref(),
            state: m.state.as_deref(),
            checked_on: m.checked_on.as_deref(),
            aliases: &m.aliases,
            lines: m.lines,
            tokens: m.tokens,
            links_out: m.links_out,
            links_in: m.links_in,
            frontmatter_problems: &m.frontmatter_problems,
            flagged_stale: m.flagged_stale.as_deref(),
            flagged_reason: m.flagged_reason.as_deref(),
            superseded_by: m.superseded_by.as_deref(),
            volatility: m.volatility.as_deref(),
            expires_on: m.expires_on.as_deref(),
            pinned: m.pinned,
            tags: &m.tags,
            project_status: m.project_status,
        }
    }
}

#[derive(Serialize)]
struct ReadJson<'a> {
    meta: ReadMeta<'a>,
    /// Gliederung nur beim Lesen der ganzen Notiz (wie `--outline`); bei einem Abschnitt oder
    /// `--lines` steht sie nicht dabei (`wb read <notiz> --outline --json`).
    #[serde(skip_serializing_if = "Option::is_none")]
    sections: Option<&'a [Section]>,
    line_start: u32,
    line_end: u32,
    /// Ausgewählter Text (Zeilen mit `\n`), bei Budget gekürzt.
    text: String,
    /// Erste nicht gezeigte Stelle als `Zeile` oder `Zeile:Zeichen`; `null`, wenn alles kam.
    truncated_at: Option<String>,
    sections_shown: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    links: Option<NoteLinks>,
    links_truncated: bool,
    budget: u32,
    budget_raised: bool,
    more: Vec<String>,
}

#[derive(Serialize)]
struct BatchReadItem<'a> {
    meta: ReadMeta<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sections: Option<&'a [Section]>,
    line_start: u32,
    line_end: u32,
    text: String,
    truncated_at: Option<String>,
    sections_shown: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    links: Option<NoteLinks>,
    links_truncated: bool,
}

#[derive(Serialize)]
struct BatchReadJson<'a> {
    batch: usize,
    shown: usize,
    budget: u32,
    budget_raised: bool,
    more: Vec<String>,
    items: Vec<BatchReadItem<'a>>,
}

/// Löst `#Abschnitt` auf; schlägt der direkte Treffer fehl und enthält `spec` Kommas,
/// wird auf `,` geteilt — aber NUR, wenn jeder Teilabschnitt eindeutig auflöst (`#1,2`, `#Stand,Belege`).
fn resolve_sections<'a>(v: &Vault, note: &'a Note, spec: &str) -> std::result::Result<Vec<&'a Section>, Error> {
    match v.find_section(note, spec) {
        Ok(s) => Ok(vec![s]),
        Err(orig_err) => {
            if !spec.contains(',') {
                return Err(orig_err);
            }
            let parts: Vec<&str> = spec.split(',').map(str::trim).collect();
            if parts.len() < 2 || parts.iter().any(|p| p.is_empty()) {
                return Err(orig_err);
            }
            let mut out = Vec::with_capacity(parts.len());
            let mut seen = Vec::with_capacity(parts.len());
            for part in parts {
                let Ok(s) = v.find_section(note, part) else {
                    return Err(orig_err);
                };
                if !seen.contains(&s.index) {
                    seen.push(s.index);
                    out.push(s);
                }
            }
            Ok(out)
        }
    }
}

/// Verteilt `avail` proportional zu `demands` (Water-Filling), mindestens `mins[i].min(demands[i])`,
/// höchstens `demands[i]`.
fn allocate_proportional(avail: u32, mins: &[u32], demands: &[u32]) -> Vec<u32> {
    let n = demands.len();
    let mut alloc: Vec<u32> = mins.iter().zip(demands).map(|(&m, &d)| m.min(d)).collect();
    let mut left = avail.saturating_sub(alloc.iter().copied().sum::<u32>());
    let mut active: Vec<usize> = (0..n).filter(|&i| alloc[i] < demands[i]).collect();
    while left > 0 && !active.is_empty() {
        let total_need: u64 = active.iter().map(|&i| (demands[i] - alloc[i]) as u64).sum();
        if total_need == 0 {
            break;
        }
        if total_need <= left as u64 {
            for &i in &active {
                alloc[i] = demands[i];
            }
            break;
        }
        let mut distributed = 0u32;
        let mut next_active = Vec::new();
        for &i in &active {
            let need = demands[i] - alloc[i];
            let share = ((left as u64 * need as u64) / total_need) as u32;
            let add = share.min(need);
            alloc[i] += add;
            distributed += add;
            if alloc[i] < demands[i] {
                next_active.push(i);
            }
        }
        left -= distributed;
        if distributed == 0 {
            for &i in &next_active {
                if left == 0 {
                    break;
                }
                if alloc[i] < demands[i] {
                    alloc[i] += 1;
                    left -= 1;
                }
            }
            break;
        }
        active = next_active;
    }
    alloc
}

struct PreparedRead {
    addr: String,
    canonical_spec: String,
    note: Note,
    total: u32,
    body_start: u32,
    ranges: Vec<Range>,
    titles: Vec<String>,
    selected_tokens: u32,
    whole: bool,
    explicit_lines: bool,
    links: Option<NoteLinks>,
}

impl PreparedRead {
    fn lines(&self) -> Vec<&str> {
        wb_core::markdown::lines(&self.note.text)
    }

    fn sel_ranges(&self) -> Vec<Range> {
        if self.whole {
            if self.body_start <= self.total {
                vec![Range { from: self.body_start, col: 1, to: self.total }]
            } else {
                Vec::new()
            }
        } else {
            self.ranges.clone()
        }
    }

    fn note_header(&self, budget: Option<(u32, bool)>) -> String {
        let m = &self.note.meta;
        let is_superseded = m.is_superseded() || m.project_status == Some(NoteStatus::Superseded);
        let mut hdr = format!("{} {} L1-{} ~{}t links={}/{}", self.addr, m.note_type, self.total, m.tokens, m.links_out, m.links_in);
        if let Some(d) = &m.checked_on {
            hdr.push_str(&format!(" checked={d}"));
        }
        if let Some(s) = &m.status {
            hdr.push_str(&format!(" status={}", truncate_chars(s, 40)));
        }
        if m.flagged_stale.is_some() && !is_superseded {
            hdr.push_str(" [FLAGGED-STALE]");
        }
        if is_superseded {
            hdr.push_str(" [SUPERSEDED]");
        }
        if let Some((b, r)) = budget {
            hdr.push_str(&budget_note(b, r));
        }
        hdr
    }

    fn warns(&self) -> Vec<String> {
        let m = &self.note.meta;
        let is_superseded = m.is_superseded() || m.project_status == Some(NoteStatus::Superseded);
        let mut warns: Vec<String> = Vec::new();
        if !m.frontmatter_problems.is_empty() {
            let codes: Vec<&str> = m.frontmatter_problems.iter().map(|p| p.split(':').next().unwrap_or(p)).collect();
            warns.push(format!("warn: {}", codes.join(",")));
        }
        if let Some(flagged_at) = m.flagged_stale.as_deref()
            && !is_superseded
        {
            match m.flagged_reason.as_deref() {
                Some(r) => warns.push(format!("warn: flagged-stale ({flagged_at}): {}", truncate_chars(r, 120))),
                None => warns.push(format!("warn: flagged-stale ({flagged_at})")),
            }
        }
        if is_superseded {
            let mut parts = Vec::new();
            if let Some(rep) = m.superseded_by.as_deref() {
                parts.push(format!("superseded_by={rep}"));
            } else if !m.is_superseded() && m.project_status == Some(NoteStatus::Superseded) {
                parts.push("project status=superseded".to_string());
            }
            if let Some(r) = m.flagged_reason.as_deref() {
                parts.push(truncate_chars(r, 120));
            }
            if !parts.is_empty() {
                warns.push(format!("warn: {}", parts.join(" | ")));
            }
        }
        warns
    }

    fn link_lines(&self) -> Vec<String> {
        self.links
            .as_ref()
            .map(|l| {
                let mut v: Vec<String> = l
                    .outgoing
                    .iter()
                    .map(|o| {
                        let t = match &o.status {
                            LinkStatus::Ok(p) => p.without_ext().to_string(),
                            LinkStatus::Dead => "DEAD".into(),
                            LinkStatus::Ambiguous(c) => format!("AMBIGUOUS({})", c.len()),
                        };
                        format!("out L{} {t}", o.line)
                    })
                    .collect();
                v.extend(l.incoming.iter().map(|i| format!("in {} L{}", i.source.without_ext(), i.line)));
                v
            })
            .unwrap_or_default()
    }
}

fn prepare_read_item(
    v: &Vault,
    raw_address: &str,
    a: &ReadArgs,
    kind: Option<SectionKind>,
    active_flags: &[&'static str],
) -> std::result::Result<PreparedRead, Error> {
    let (path, sec_spec) = v.resolve_address(raw_address)?;
    if let Some(spec) = &sec_spec
        && !active_flags.is_empty()
    {
        return Err(Error::Usage {
            message: format!("Abschnittsangabe `#{spec}` lässt sich nicht mit {} kombinieren", active_flags[0]),
            hint: Some("entweder `#Abschnitt` oder den Schalter allein angeben".into()),
        });
    }
    let note = v.note(&path)?;
    let lines = wb_core::markdown::lines(&note.text);
    let total = (lines.len() as u32).max(1);
    let addr = path.without_ext().to_string();
    let canonical_spec = match &sec_spec {
        Some(spec) => format!("{addr}#{spec}"),
        None => addr.clone(),
    };
    let links = if a.links { Some(v.links(&path)?) } else { None };
    let body_start = match &note.frontmatter {
        FrontmatterState::Present { end_line, .. } => end_line + 1,
        _ => 1,
    };
    let mut ranges: Vec<Range> = Vec::new();
    let mut titles: Vec<String> = Vec::new();
    let mut selected_tokens: u32 = 0;
    let explicit_lines = a.lines.is_some() || a.tail.is_some();
    if let Some(l) = &a.lines {
        ranges = parse_lines(l, total)?;
        selected_tokens = estimate_tokens(&ranges_text(&lines, &ranges, usize::MAX).0);
    } else if let Some(n) = a.tail {
        let from = (total as usize).saturating_sub(n).saturating_add(1).min(total as usize) as u32;
        ranges = vec![Range { from, col: 1, to: total }];
        selected_tokens = estimate_tokens(&ranges_text(&lines, &ranges, usize::MAX).0);
    } else if let Some(k) = kind {
        let mut covered: Vec<(u32, u32)> = Vec::new();
        for s in note.sections.iter().filter(|s| s.kind == k) {
            if covered.iter().any(|&(lo, hi)| lo <= s.line_start && s.line_end <= hi) {
                continue;
            }
            covered.push((s.line_start, s.line_end));
            ranges.push(section_range(&lines, s));
            titles.push(format!("§ {} L{}-{} ~{}t", s.title, s.line_start, s.line_end, s.tokens));
            selected_tokens = selected_tokens.saturating_add(s.tokens);
        }
        if ranges.is_empty() {
            return Err(Error::NotFound {
                what: "Abschnittsart",
                query: format!("{addr} --part {k}"),
                suggestions: note.sections.iter().filter(|s| s.kind != SectionKind::Other).map(|s| format!("{} [{}]", s.title, s.kind)).collect(),
            });
        }
    } else if let Some(spec) = &sec_spec {
        for s in resolve_sections(v, &note, spec)? {
            ranges.push(section_range(&lines, s));
            titles.push(format!("§ {} L{}-{} ~{}t", s.title, s.line_start, s.line_end, s.tokens));
            selected_tokens = selected_tokens.saturating_add(s.tokens);
        }
    }
    let whole = ranges.is_empty();
    if whole {
        selected_tokens = note.meta.tokens;
    }
    Ok(PreparedRead { addr, canonical_spec, note, total, body_start, ranges, titles, selected_tokens, whole, explicit_lines, links })
}

pub(crate) fn read(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, a: &ReadArgs) -> Res {
    if a.tail == Some(0) {
        return Err(Error::Usage {
            message: "--tail muss mindestens 1 sein".into(),
            hint: Some("z. B. --tail 10".into()),
        });
    }
    let mut active_flags: Vec<&'static str> = Vec::new();
    if a.part.is_some() {
        active_flags.push("--part");
    }
    if a.lines.is_some() {
        active_flags.push("--lines");
    }
    if a.tail.is_some() {
        active_flags.push("--tail");
    }
    if a.outline {
        active_flags.push("--outline");
    }
    if active_flags.len() > 1 {
        return Err(Error::Usage {
            message: format!("widersprüchliche Auswahl-Schalter: {}", active_flags.join(" und ")),
            hint: Some("nur eine Auswahl angeben: `#Abschnitt`, `--part`, `--lines`, `--tail` oder `--outline`".into()),
        });
    }
    let kind = parse_kind(&a.part)?;

    let mut items: Vec<PreparedRead> = Vec::with_capacity(a.addresses.len());
    for raw in &a.addresses {
        items.push(prepare_read_item(v, raw, a, kind, &active_flags)?);
    }

    if ctx.mode == Mode::Paths {
        let s = emit_paths_budgeted(items.iter().map(|it| it.note.meta.path.as_str()), Some(a.budget), MIN_READ);
        out.extend_from_slice(s.as_bytes());
        return Ok(exit::OK);
    }

    if items.len() == 1 {
        let item = items.into_iter().next().unwrap();
        return read_single(out, ctx, item, a);
    }

    if ctx.mode.is_json_obj() || ctx.mode == Mode::Jsonl {
        return read_batch_json(out, ctx, &items, a);
    }
    read_batch_text(out, ctx, &items, a)
}

fn read_single(out: &mut Vec<u8>, ctx: &Ctx, item: PreparedRead, a: &ReadArgs) -> Res {
    let lines = wb_core::markdown::lines(&item.note.text);
    let total = item.total;
    let addr = &item.addr;
    let body_start = item.body_start;
    let whole = item.whole;
    let explicit_lines = item.explicit_lines;
    let lines_cmd = |rest: &[Range]| -> CmdLine {
        let mut c = CmdLine::new(ctx, "read");
        c.positional(addr);
        c.opt("--lines", &ranges_spec(rest));
        if a.budget != crate::READ_BUDGET {
            c.opt("--budget", &a.budget.to_string());
        }
        c
    };

    if ctx.mode.is_json_obj() || ctx.mode == Mode::Jsonl {
        return read_json(
            out,
            ctx,
            &item.note,
            &lines,
            addr,
            a,
            whole,
            body_start,
            total,
            &item.ranges,
            item.links,
            &lines_cmd,
        );
    }

    let (mut budget, mut raised) = effective(a.budget, MIN_READ);
    let m = &item.note.meta;
    let header = |budget: u32, raised: bool| item.note_header(Some((budget, raised)));
    let warns = item.warns();
    // Links-Zeilen vorab, damit ihr Platz reserviert werden kann (höchstens 30 % des Budgets).
    let link_lines = item.link_lines();
    let links_cost: u32 = link_lines.iter().map(|l| cost(&clean(l))).sum();
    let links_cmd = || {
        let mut c = CmdLine::new(ctx, "read");
        c.positional(addr);
        c.flag("--outline");
        c.flag("--links");
        let need = text_cost(&outline_text(&item.note)) + links_cost + cost(&header(99_999, true)) + 40;
        c.opt("--budget", &need.max(a.budget).to_string());
        c
    };
    // Obere Schranke für `more:`: längste denkbare Fortsetzung.
    let max_col = lines.iter().map(|l| l.chars().count() as u32).max().unwrap_or(1).max(1);
    // Nur für die Preisschranke: jede Zahl mindestens so lang wie jede echte.
    let wide = total.saturating_mul(10).saturating_add(9);
    let worst = Range { from: total, col: max_col, to: wide };
    let worst_rest: Vec<Range> = if whole { vec![worst] } else { item.ranges.iter().map(|_| worst).collect() };
    let links_note = |shown: usize| format!("note: {} von {} Links gezeigt", shown, link_lines.len());
    let outline_cmd = || {
        let mut c = CmdLine::new(ctx, "read");
        c.positional(addr);
        c.flag("--outline");
        let need = text_cost(&outline_text(&item.note)) + cost(&header(99_999, true)) + 20;
        c.opt("--budget", &need.max(a.budget.saturating_add(1)).to_string());
        c
    };
    // Ganze Notiz zu groß: Gliederung gekürzt und Text als zwei Fortsetzungen möglich.
    let more_reserve = if whole { lines_cmd(&worst_rest).cost("more") + outline_cmd().cost("more") } else { lines_cmd(&worst_rest).cost("more") }
        + if item.links.is_some() { links_cmd().cost("more") + cost(&links_note(link_lines.len())) } else { 0 }
        + if whole { cost("note: Notiz größer als das Budget: Abschnitt per #Titel oder #L<Zeile> lesen") } else { 0 };
    // Die erste Abschnittszeile (`§ Titel L…`) kommt immer; ein langer Titel gehört in die Anhebung (§19.5).
    let first_title = if explicit_lines { 0 } else { item.titles.first().map(|t| cost(&clean(t))).unwrap_or(0) };
    let warns_cost: u32 = warns.iter().map(|w| cost(&clean(w))).sum();
    let fixed = cost(&clean(&header(99_999, true))) + warns_cost + more_reserve + first_title;
    let unit = 14; // erster Textteil bzw. erste Gliederungszeile
    if fixed + unit > budget {
        budget = fixed + unit;
        raised = true;
    }
    let mut b = Buf::new(out, ctx.color);
    b.bold(&header(budget, raised));
    for w in &warns {
        b.line(w);
    }
    let avail = budget.saturating_sub(fixed);
    let link_share = links_cost.min(pct(avail, 30));
    let text_cap = budget.saturating_sub(more_reserve).saturating_sub(link_share);
    let fits = m.tokens.saturating_add(text_cost(&item.titles.join("\n"))) <= text_cap.saturating_sub(b.used);
    let mut more: Vec<CmdLine> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    if whole && (a.outline || !fits) {
        let mut cut = false;
        for (i, line) in outline_text(&item.note).lines().enumerate() {
            if b.used + cost(&clean(line)) > text_cap && i > 0 {
                cut = true;
                break;
            }
            b.line(line);
        }
        if cut {
            more.push(outline_cmd());
        }
        if !a.outline {
            notes.push("note: Notiz größer als das Budget: Abschnitt per #Titel oder #L<Zeile> lesen".into());
            if body_start <= total {
                more.push(lines_cmd(&[Range { from: body_start, col: 1, to: total }]));
            }
        }
    } else {
        let sel = item.sel_ranges();
        let mut rest: Vec<Range> = Vec::new();
        let mut force = true;
        for (i, r) in sel.iter().enumerate() {
            if let Some(t) = item.titles.get(i).filter(|_| !explicit_lines) {
                if b.used + cost(&clean(t)) > text_cap && !force {
                    rest = sel[i..].to_vec();
                    break;
                }
                b.dim(t);
            }
            let left = emit_ranges(&mut b, &lines, std::slice::from_ref(r), text_cap, force);
            force = false;
            if !left.is_empty() {
                rest = left;
                rest.extend_from_slice(&sel[i + 1..]);
                break;
            }
        }
        if !rest.is_empty() {
            more.push(lines_cmd(&rest));
        }
    }
    if !link_lines.is_empty() {
        let cap = budget.saturating_sub(more_reserve);
        let mut shown = 0;
        for l in &link_lines {
            if b.used + cost(&clean(l)) > cap {
                break;
            }
            b.line(l);
            shown += 1;
        }
        if shown < link_lines.len() {
            notes.push(links_note(shown));
            more.push(links_cmd());
        }
    }
    for n in &notes {
        b.dim(n);
    }
    for c in &more {
        for l in c.lines("more") {
            b.dim(&l);
        }
    }
    Ok(exit::OK)
}

fn batch_lines_cmd(ctx: &Ctx, addr: &str, rest: &[Range], budget: u32) -> CmdLine {
    let mut c = CmdLine::new(ctx, "read");
    c.positional(addr);
    c.opt("--lines", &ranges_spec(rest));
    if budget != crate::READ_BUDGET {
        c.opt("--budget", &budget.to_string());
    }
    c
}

fn batch_remaining_cmd(ctx: &Ctx, rem: &[PreparedRead], a: &ReadArgs) -> CmdLine {
    let mut c = CmdLine::new(ctx, "read");
    if let Some(p) = &a.part {
        c.opt("--part", p);
    }
    if let Some(l) = &a.lines {
        c.opt("--lines", l);
    }
    if let Some(t) = a.tail {
        c.opt("--tail", &t.to_string());
    }
    if a.outline {
        c.flag("--outline");
    }
    if a.links {
        c.flag("--links");
    }
    if a.budget != crate::READ_BUDGET {
        c.opt("--budget", &a.budget.to_string());
    }
    if rem.iter().any(|it| it.canonical_spec.starts_with('-')) {
        c.flag("--");
    }
    for it in rem {
        c.arg(&it.canonical_spec);
    }
    c
}

fn render_batch_item_into(
    b: &mut Buf,
    ctx: &Ctx,
    item: &PreparedRead,
    a: &ReadArgs,
    cap: u32,
    more: &mut Vec<CmdLine>,
) {
    let lines = item.lines();
    let hdr = item.note_header(None);
    let warns = item.warns();
    let link_lines = item.link_lines();
    b.bold(&hdr);
    for w in &warns {
        b.line(w);
    }
    let links_cost: u32 = link_lines.iter().map(|l| cost(&clean(l))).sum();
    let avail_for_item = cap.saturating_sub(b.used);
    let link_share = links_cost.min(pct(avail_for_item, 30));
    let text_cap = cap.saturating_sub(link_share);
    let fits = item.note.meta.tokens.saturating_add(text_cost(&item.titles.join("\n"))) <= text_cap.saturating_sub(b.used);
    if item.whole && (a.outline || !fits) {
        let mut cut = false;
        for (i, line) in outline_text(&item.note).lines().enumerate() {
            if b.used + cost(&clean(line)) > text_cap && i > 0 {
                cut = true;
                break;
            }
            b.line(line);
        }
        if cut {
            let mut c = CmdLine::new(ctx, "read");
            c.positional(&item.addr);
            c.flag("--outline");
            let need = text_cost(&outline_text(&item.note)) + cost(&hdr) + 20;
            c.opt("--budget", &need.max(a.budget.saturating_add(1)).to_string());
            more.push(c);
        }
        if !a.outline && item.body_start <= item.total {
            more.push(batch_lines_cmd(ctx, &item.addr, &[Range { from: item.body_start, col: 1, to: item.total }], a.budget));
        }
    } else {
        let sel = item.sel_ranges();
        let mut rest: Vec<Range> = Vec::new();
        let mut force = true;
        for (i, r) in sel.iter().enumerate() {
            if let Some(t) = item.titles.get(i).filter(|_| !item.explicit_lines) {
                if b.used + cost(&clean(t)) > text_cap && !force {
                    rest = sel[i..].to_vec();
                    break;
                }
                b.dim(t);
            }
            let left = emit_ranges(b, &lines, std::slice::from_ref(r), text_cap, force);
            force = false;
            if !left.is_empty() {
                rest = left;
                rest.extend_from_slice(&sel[i + 1..]);
                break;
            }
        }
        if !rest.is_empty() {
            more.push(batch_lines_cmd(ctx, &item.addr, &rest, a.budget));
        }
    }
    if !link_lines.is_empty() {
        let mut shown = 0;
        for l in &link_lines {
            if b.used + cost(&clean(l)) > cap {
                break;
            }
            b.line(l);
            shown += 1;
        }
        if shown < link_lines.len() {
            let mut c = CmdLine::new(ctx, "read");
            c.positional(&item.addr);
            c.flag("--outline");
            c.flag("--links");
            let need = text_cost(&outline_text(&item.note)) + links_cost + cost(&hdr) + 40;
            c.opt("--budget", &need.max(a.budget).to_string());
            more.push(c);
        }
    }
}

fn read_batch_text(out: &mut Vec<u8>, ctx: &Ctx, items: &[PreparedRead], a: &ReadArgs) -> Res {
    let n = items.len();
    let total_tokens: u32 = items.iter().fold(0u32, |acc, it| acc.saturating_add(it.selected_tokens));
    let batch_hdr = |shown: usize, b: u32, r: bool| -> String {
        if shown == n {
            format!("read batch={n} ~{total_tokens}t{}", budget_note(b, r))
        } else {
            format!("read batch={n} shown={shown} ~{total_tokens}t{}", budget_note(b, r))
        }
    };

    // Vollbedarf und Mindestbedarf je Eintrag bestimmen.
    let mut demands = Vec::with_capacity(n);
    let mut mins = Vec::with_capacity(n);
    let mut worst_item_more = Vec::with_capacity(n);
    for it in items {
        let mut tmp_out = Vec::new();
        let mut tmp_more = Vec::new();
        let mut tmp_buf = Buf::new(&mut tmp_out, false);
        render_batch_item_into(&mut tmp_buf, ctx, it, a, u32::MAX / 4, &mut tmp_more);
        let dem = tmp_buf.used;
        demands.push(dem);
        let hdr_c = cost(&clean(&it.note_header(None)));
        let warn_c: u32 = it.warns().iter().map(|w| cost(&clean(w))).sum();
        let title_c = if it.explicit_lines { 0 } else { it.titles.first().map(|t| cost(&clean(t))).unwrap_or(0) };
        let min_c = hdr_c.saturating_add(warn_c).saturating_add(title_c).saturating_add(14).min(dem);
        mins.push(min_c);
        let lines = it.lines();
        let max_col = lines.iter().map(|l| l.chars().count() as u32).max().unwrap_or(1).max(1);
        let wide = it.total.saturating_mul(10).saturating_add(9);
        let worst = Range { from: it.total, col: max_col, to: wide };
        let worst_rest: Vec<Range> = if it.whole { vec![worst] } else { it.ranges.iter().map(|_| worst).collect() };
        let mut mc = batch_lines_cmd(ctx, &it.addr, &worst_rest, a.budget).cost("more");
        if it.whole {
            let mut oc = CmdLine::new(ctx, "read");
            oc.positional(&it.addr);
            oc.flag("--outline");
            oc.opt("--budget", "999999");
            mc = mc.saturating_add(oc.cost("more"));
        }
        if it.links.is_some() {
            let mut lc = CmdLine::new(ctx, "read");
            lc.positional(&it.addr);
            lc.flag("--outline");
            lc.flag("--links");
            lc.opt("--budget", "999999");
            mc = mc.saturating_add(lc.cost("more"));
        }
        worst_item_more.push(mc);
    }

    let (mut budget, mut raised) = effective(a.budget, MIN_READ);
    let hdr_worst = cost(&clean(&batch_hdr(n, 999_999, true)));
    let total_demand: u32 = demands.iter().copied().fold(0u32, u32::saturating_add);

    // 1. Passt alles komplett ohne Kürzung und ohne `more:`?
    if hdr_worst.saturating_add(total_demand) <= budget {
        let mut b = Buf::new(out, ctx.color);
        b.bold(&batch_hdr(n, budget, raised));
        let mut unused_more = Vec::new();
        for it in items {
            render_batch_item_into(&mut b, ctx, it, a, u32::MAX / 4, &mut unused_more);
        }
        return Ok(exit::OK);
    }

    // 2. Größtes k (1..=n), für das Mindestbedarf + Worst-Case-`more:` ins Budget passen.
    let more_reserve_for = |k: usize| -> u32 {
        let mut r: u32 = worst_item_more[..k].iter().copied().fold(0u32, u32::saturating_add);
        if k < n {
            r = r.saturating_add(batch_remaining_cmd(ctx, &items[k..], a).cost("more"));
        }
        r
    };
    let mut k = 1usize;
    for cand in (1..=n).rev() {
        let min_sum: u32 = mins[..cand].iter().copied().fold(0u32, u32::saturating_add);
        if hdr_worst.saturating_add(more_reserve_for(cand)).saturating_add(min_sum) <= budget {
            k = cand;
            break;
        }
    }
    let min_sum_k: u32 = mins[..k].iter().copied().fold(0u32, u32::saturating_add);
    let more_res = more_reserve_for(k);
    let need_min = hdr_worst.saturating_add(more_res).saturating_add(min_sum_k);
    if need_min > budget {
        budget = need_min;
        raised = true;
    }

    let render_pass = |b_val: u32, b_raised: bool| -> (Vec<u8>, u32) {
        let mut buf_vec = Vec::new();
        let mut b = Buf::new(&mut buf_vec, ctx.color);
        b.bold(&batch_hdr(k, b_val, b_raised));
        let avail = b_val.saturating_sub(b.used).saturating_sub(more_res);
        let alloc = allocate_proportional(avail, &mins[..k], &demands[..k]);
        let mut more: Vec<CmdLine> = Vec::new();
        let mut slack = 0u32;
        let hard_body_cap = b_val.saturating_sub(more_res);
        for i in 0..k {
            let before = b.used;
            let share = alloc[i].saturating_add(slack);
            let item_cap = before.saturating_add(share).min(hard_body_cap);
            render_batch_item_into(&mut b, ctx, &items[i], a, item_cap, &mut more);
            let spent = b.used.saturating_sub(before);
            slack = share.saturating_sub(spent);
        }
        if k < n {
            more.push(batch_remaining_cmd(ctx, &items[k..], a));
        }
        for c in &more {
            for l in c.lines("more") {
                b.dim(&l);
            }
        }
        let used = b.used;
        (buf_vec, used)
    };

    let (mut buf_vec, used) = render_pass(budget, raised);
    if used > budget {
        budget = used;
        raised = true;
        let (buf2, used2) = render_pass(budget, raised);
        if used2 > budget {
            buf_vec = render_pass(used2, true).0;
        } else {
            buf_vec = buf2;
        }
    }
    out.extend_from_slice(&buf_vec);
    Ok(exit::OK)
}

fn read_batch_json(out: &mut Vec<u8>, ctx: &Ctx, items: &[PreparedRead], a: &ReadArgs) -> Res {
    let n = items.len();
    let (budget, raised) = effective(a.budget, MIN_READ);
    let prepared_lines: Vec<Vec<&str>> = items.iter().map(PreparedRead::lines).collect();
    let prepared_sels: Vec<Vec<Range>> = items.iter().map(PreparedRead::sel_ranges).collect();
    let full_chars: Vec<usize> = items
        .iter()
        .enumerate()
        .map(|(i, it)| {
            if it.whole && a.outline {
                0
            } else {
                ranges_text(&prepared_lines[i], &prepared_sels[i], usize::MAX).0.chars().count()
            }
        })
        .collect();

    let build_items = |k: usize, char_caps: &[usize], include_meta_extras: bool| -> (Vec<BatchReadItem<'_>>, Vec<String>) {
        let mut jitems = Vec::with_capacity(k);
        let mut more = Vec::new();
        for i in 0..k {
            let it = &items[i];
            let sel = &prepared_sels[i];
            let no_text = it.whole && a.outline;
            let (line_start, line_end) = sel.first().map(|r| (r.from, sel.last().unwrap().to)).unwrap_or((it.total, it.total));
            let (text, rest) = if no_text { (String::new(), Vec::new()) } else { ranges_text(&prepared_lines[i], sel, char_caps[i]) };
            if !rest.is_empty() {
                more.push(batch_lines_cmd(ctx, &it.addr, &rest, a.budget).as_str().to_string());
            }
            let nsec = if it.whole && include_meta_extras { it.note.sections.len() } else { 0 };
            let (links, links_truncated) = match &it.links {
                Some(l) if include_meta_extras => (Some(l.clone()), false),
                Some(l) => (Some(NoteLinks::default()), !l.outgoing.is_empty() || !l.incoming.is_empty()),
                None => (None, false),
            };
            jitems.push(BatchReadItem {
                meta: ReadMeta::of(&it.note.meta),
                sections: it.whole.then(|| &it.note.sections[..nsec]),
                line_start,
                line_end,
                text,
                truncated_at: rest.first().map(Range::spec).map(|s| s.split('-').next().unwrap_or("").to_string()),
                sections_shown: nsec,
                links,
                links_truncated,
            });
        }
        if k < n {
            more.push(batch_remaining_cmd(ctx, &items[k..], a).as_str().to_string());
        }
        (jitems, more)
    };

    let render = |k: usize, char_caps: &[usize], extras: bool, b: u32, r: bool| -> String {
        let (jitems, more) = build_items(k, char_caps, extras);
        if ctx.mode == Mode::Jsonl {
            jitems.iter().map(json_compact_line).collect()
        } else {
            json_lines_for(ctx.mode, &BatchReadJson { batch: n, shown: k, budget: b, budget_raised: r, more, items: jitems })
        }
    };

    let ok = |s: &str| text_cost(s) <= budget;
    let s_full = render(n, &full_chars, true, budget, raised);
    if ok(&s_full) {
        out.extend_from_slice(s_full.as_bytes());
        return Ok(exit::OK);
    }

    let min_caps: Vec<usize> = full_chars.iter().map(|&c| c.min(40)).collect();
    let k = largest_fitting(1, n, |cand| ok(&render(cand, &min_caps[..cand], false, budget, raised)));
    let demands_u32: Vec<u32> = full_chars[..k].iter().map(|&c| c.min(u32::MAX as usize) as u32).collect();
    let mins_u32: Vec<u32> = min_caps[..k].iter().map(|&c| c.min(u32::MAX as usize) as u32).collect();
    let total_chars: usize = full_chars[..k].iter().sum();
    let min_total: usize = min_caps[..k].iter().sum();
    let char_budget = largest_fitting(min_total, total_chars, |tot| {
        let alloc = allocate_proportional(tot.min(u32::MAX as usize) as u32, &mins_u32, &demands_u32);
        let caps: Vec<usize> = alloc.into_iter().map(|x| x as usize).collect();
        ok(&render(k, &caps, false, budget, raised))
    });
    let alloc = allocate_proportional(char_budget.min(u32::MAX as usize) as u32, &mins_u32, &demands_u32);
    let caps: Vec<usize> = alloc.into_iter().map(|x| x as usize).collect();
    let extras = ok(&render(k, &caps, true, budget, raised));
    let mut s = render(k, &caps, extras, budget, raised);
    if !ok(&s) && ctx.mode != Mode::Jsonl {
        let need = text_cost(&render(k, &caps, extras, 999_999, true)).max(budget);
        s = render(k, &caps, extras, need, true);
        if text_cost(&s) > need {
            let need2 = text_cost(&s);
            s = render(k, &caps, extras, need2, true);
        }
    }
    out.extend_from_slice(s.as_bytes());
    Ok(exit::OK)
}

/// Bereich eines Abschnitts ohne die Überschriftszeile (die steht im Titel).
fn section_range(lines: &[&str], s: &Section) -> Range {
    let head = lines.get(s.line_start as usize - 1).is_some_and(|l| wb_core::markdown::heading(l).is_some());
    let from = if head && s.line_end > s.line_start { s.line_start + 1 } else { s.line_start };
    Range { from, col: 1, to: s.line_end.max(from) }
}

fn outline_text(note: &Note) -> String {
    let mut o = String::new();
    for s in &note.sections {
        let k = if s.kind != SectionKind::Other { format!(" [{}]", s.kind) } else { String::new() };
        let title = if s.level == 0 { "(Vorspann)".to_string() } else { format!("{} {}", "#".repeat(s.level as usize), s.title) };
        o.push_str(&format!("{} {title}{k} L{}-{} ~{}t\n", s.index, s.line_start, s.line_end, s.tokens));
    }
    o
}

/// Text der Bereiche bis höchstens `max_chars` Zeichen; dazu die erste nicht gezeigte Stelle.
fn ranges_text(lines: &[&str], ranges: &[Range], max_chars: usize) -> (String, Vec<Range>) {
    let mut out = String::new();
    let mut left = max_chars;
    for (ri, r) in ranges.iter().enumerate() {
        for n in r.from..=r.to {
            let full = lines.get(n as usize - 1).copied().unwrap_or("");
            let col = if n == r.from { r.col } else { 1 };
            let t = from_col(full, col);
            let len = t.chars().count();
            if len < left {
                out.push_str(t);
                out.push('\n');
                left -= len + 1;
                continue;
            }
            let k = left;
            out.extend(t.chars().take(k));
            let mut rest = vec![Range { from: n, col: col + k as u32, to: r.to }];
            rest.extend_from_slice(&ranges[ri + 1..]);
            return (out, rest);
        }
    }
    (out, Vec::new())
}

#[allow(clippy::too_many_arguments)]
fn read_json(
    out: &mut Vec<u8>,
    ctx: &Ctx,
    note: &Note,
    lines: &[&str],
    addr: &str,
    a: &ReadArgs,
    whole: bool,
    body_start: u32,
    total: u32,
    ranges: &[Range],
    links: Option<NoteLinks>,
    lines_cmd: &dyn Fn(&[Range]) -> CmdLine,
) -> Res {
    let sel: Vec<Range> = if whole {
        if body_start <= total { vec![Range { from: body_start, col: 1, to: total }] } else { Vec::new() }
    } else {
        ranges.to_vec()
    };
    let no_text = whole && a.outline;
    let (line_start, line_end) = sel.first().map(|r| (r.from, sel.last().unwrap().to)).unwrap_or((total, total));
    let full_chars: usize = if no_text { 0 } else { ranges_text(lines, &sel, usize::MAX).0.chars().count() };
    let (budget, raised) = effective(a.budget, MIN_READ);
    let links_cmd = || {
        let mut c = CmdLine::new(ctx, "read");
        c.positional(addr);
        c.flag("--outline");
        c.flag("--links");
        c
    };
    let render = |chars: usize, nsec: usize, nlinks: (usize, usize), budget: u32, raised: bool| -> String {
        let (text, rest) = if no_text { (String::new(), Vec::new()) } else { ranges_text(lines, &sel, chars) };
        let l = links.as_ref().map(|l| NoteLinks {
            outgoing: l.outgoing.iter().take(nlinks.0).cloned().collect(),
            incoming: l.incoming.iter().take(nlinks.1).cloned().collect(),
        });
        let links_truncated = links.as_ref().is_some_and(|l| nlinks.0 < l.outgoing.len() || nlinks.1 < l.incoming.len());
        let mut more = Vec::new();
        if !rest.is_empty() {
            more.push(lines_cmd(&rest).as_str().to_string());
        }
        if links_truncated {
            more.push(links_cmd().as_str().to_string());
        }
        json_lines_for(
            ctx.mode,
            &ReadJson {
                meta: ReadMeta::of(&note.meta),
                sections: whole.then(|| &note.sections[..nsec]),
                line_start,
                line_end,
                text,
                truncated_at: rest.first().map(Range::spec).map(|s| s.split('-').next().unwrap_or("").to_string()),
                sections_shown: nsec,
                links: l,
                links_truncated,
                budget,
                budget_raised: raised,
                more,
            },
        )
    };
    let nsec_all = if whole { note.sections.len() } else { 0 };
    let (lo, li) = links.as_ref().map(|l| (l.outgoing.len(), l.incoming.len())).unwrap_or((0, 0));
    let ok = |s: &str| text_cost(s) <= budget;
    let s_full = render(full_chars, nsec_all, (lo, li), budget, raised);
    let s = if ok(&s_full) {
        s_full
    } else {
        // Vorrang: Text (mindestens ein erster Teil), dann Gliederung, dann Links.
        let min_chars = full_chars.min(40);
        let chars = largest_fitting(min_chars, full_chars, |c| ok(&render(c, 0, (0, 0), budget, raised)));
        let nsec = largest_fitting(0, nsec_all, |n| ok(&render(chars, n, (0, 0), budget, raised)));
        let nout = largest_fitting(0, lo, |n| ok(&render(chars, nsec, (n, 0), budget, raised)));
        let nin = largest_fitting(0, li, |n| ok(&render(chars, nsec, (nout, n), budget, raised)));
        let s = render(chars, nsec, (nout, nin), budget, raised);
        if ok(&s) {
            s
        } else {
            let need = text_cost(&render(chars, nsec, (nout, nin), 99_999, true));
            render(chars, nsec, (nout, nin), need, true)
        }
    };
    out.extend_from_slice(s.as_bytes());
    Ok(exit::OK)
}

// ---------------- context ----------------

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

pub(crate) fn context(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, a: &ContextArgs) -> Res {
    if a.journal > crate::CONTEXT_JOURNAL_MAX {
        return Err(Error::Usage {
            message: format!("--journal höchstens {}", crate::CONTEXT_JOURNAL_MAX),
            hint: Some("ältere Zeilen mit `wb search <begriffe> -p <projekt>` oder im Journal lesen".into()),
        });
    }
    if a.topics_limit == Some(0) {
        return Err(Error::Usage {
            message: "--topics-limit muss mindestens 1 sein".into(),
            hint: Some("z. B. --topics-limit 20".into()),
        });
    }
    let target = match (&a.project, &a.cwd) {
        (Some(p), _) => ContextTarget::Project(p.clone()),
        (None, Some(d)) => ContextTarget::Cwd(d.clone()),
        (None, None) => ContextTarget::Cwd(std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default()),
    };
    let today = local_today();
    let mut cx = match v.context_as_of(&target, Some(&today)) {
        // Ohne Angabe und ohne Projekt zum Arbeitsordner: knappe Projektliste (ersetzt `00 Home.md`, §13.12).
        Err(Error::NotFound { .. }) if a.project.is_none() && a.cwd.is_none() => return project_list(out, ctx, v, a.budget),
        // Derselbe Ordner gehört zu zwei Projekten: je Kandidat der ausführbare Befehl (§17.3).
        Err(Error::Ambiguous { what, query, candidates }) if a.project.is_none() => {
            let candidates = candidates
                .iter()
                .map(|name| {
                    let mut c = CmdLine::new(ctx, "context");
                    c.positional(name);
                    format!("`{}`", c.as_str())
                })
                .collect();
            return Err(Error::Ambiguous { what, query, candidates });
        }
        r => r?,
    };
    let proj_findings = v.project_findings(&cx.project.name, Some(&today))?;
    cx.journal.truncate(a.journal);

    let total_topics = cx.topics.len();
    let t_offset = a.topics_offset.min(total_topics);
    let t_end = match a.topics_limit {
        Some(l) => t_offset.saturating_add(l).min(total_topics),
        None => total_topics,
    };

    if ctx.mode == Mode::Paths {
        let mut paths: Vec<&str> = Vec::new();
        if !a.topics_only
            && let Some(ov) = &cx.overview
        {
            paths.push(ov.path.as_str());
        }
        for t in &cx.topics[t_offset..t_end] {
            paths.push(t.path.as_str());
        }
        let s = emit_paths_budgeted(paths, Some(a.budget), MIN_CONTEXT);
        out.extend_from_slice(s.as_bytes());
        return Ok(exit::OK);
    }

    let budget_cmd = |m: u32| {
        let mut c = CmdLine::new(ctx, "context");
        c.positional(&cx.project.name);
        if a.topics_only {
            c.flag("--topics-only");
        }
        if a.topics_offset > 0 {
            c.opt("--topics-offset", &a.topics_offset.to_string());
        }
        if let Some(lim) = a.topics_limit {
            c.opt("--topics-limit", &lim.to_string());
        }
        if a.journal != crate::CONTEXT_JOURNAL && !a.topics_only {
            c.opt("--journal", &a.journal.to_string());
        }
        c.opt("--budget", &m.to_string());
        c
    };
    let topics_more_cmd = |next_offset: usize, force_topics_only: bool| {
        let mut c = CmdLine::new(ctx, "context");
        c.positional(&cx.project.name);
        if a.topics_only || force_topics_only {
            c.flag("--topics-only");
        }
        if let Some(lim) = a.topics_limit {
            c.opt("--topics-limit", &lim.to_string());
        }
        if next_offset > 0 {
            c.opt("--topics-offset", &next_offset.to_string());
        }
        if a.journal != crate::CONTEXT_JOURNAL && !(a.topics_only || force_topics_only) {
            c.opt("--journal", &a.journal.to_string());
        }
        if a.budget != crate::CONTEXT_BUDGET {
            c.opt("--budget", &a.budget.to_string());
        }
        c
    };

    if ctx.mode.is_json_obj() || ctx.mode == Mode::Jsonl {
        return context_json(out, ctx, &cx, a, total_topics, t_offset, t_end, &budget_cmd, &topics_more_cmd);
    }

    // Voller Preis ohne Budget: daraus das Budget für `more:`, das alles zeigt.
    let mut scratch = Vec::new();
    let full = context_text(
        &mut scratch,
        ctx,
        &cx,
        &proj_findings,
        a,
        total_topics,
        t_offset,
        t_end,
        u32::MAX / 4,
        false,
        &budget_cmd,
        &topics_more_cmd,
        true,
    );
    let (budget, raised) = effective(a.budget, MIN_CONTEXT);
    if full.used <= budget {
        if !raised {
            out.extend_from_slice(&scratch);
            return Ok(exit::OK);
        }
        // Angehoben, aber alles passt: dieselbe Ausgabe, die Kopfzeile nennt die Anhebung (§19.5).
        let mut again = Vec::new();
        if context_text(
            &mut again,
            ctx,
            &cx,
            &proj_findings,
            a,
            total_topics,
            t_offset,
            t_end,
            budget,
            true,
            &budget_cmd,
            &topics_more_cmd,
            true,
        )
        .used
            <= budget
        {
            out.extend_from_slice(&again);
            return Ok(exit::OK);
        }
    }
    let full_more_cmd = |_: u32| budget_cmd(full.used.saturating_add(10));
    let mut rendered = Vec::new();
    let res = context_text(
        &mut rendered,
        ctx,
        &cx,
        &proj_findings,
        a,
        total_topics,
        t_offset,
        t_end,
        budget,
        raised,
        &full_more_cmd,
        &topics_more_cmd,
        false,
    );
    if res.used > budget {
        let mut b2 = res.used;
        let mut r2 = Vec::new();
        let res2 = context_text(
            &mut r2,
            ctx,
            &cx,
            &proj_findings,
            a,
            total_topics,
            t_offset,
            t_end,
            b2,
            true,
            &full_more_cmd,
            &topics_more_cmd,
            false,
        );
        if res2.used > b2 {
            b2 = res2.used;
            r2.clear();
            let _ = context_text(
                &mut r2,
                ctx,
                &cx,
                &proj_findings,
                a,
                total_topics,
                t_offset,
                t_end,
                b2,
                true,
                &full_more_cmd,
                &topics_more_cmd,
                false,
            );
        }
        out.extend_from_slice(&r2);
    } else {
        out.extend_from_slice(&rendered);
    }
    Ok(exit::OK)
}

struct Packed {
    used: u32,
}

/// `context` als Text; `unbounded` nur für die Preisermittlung.
#[allow(clippy::too_many_arguments)]
fn context_text(
    out: &mut Vec<u8>,
    ctx: &Ctx,
    cx: &ProjectContext,
    proj_findings: &[Finding],
    a: &ContextArgs,
    total_topics: usize,
    t_offset: usize,
    t_end: usize,
    budget: u32,
    raised: bool,
    budget_cmd: &dyn Fn(u32) -> CmdLine,
    topics_more_cmd: &dyn Fn(usize, bool) -> CmdLine,
    unbounded: bool,
) -> Packed {
    let p = &cx.project;
    let header = |budget: u32, raised: bool| {
        let mut hdr = format!("project={} notes={} ~{}t", p.name, p.notes, p.tokens);
        if let Some(d) = &p.last_checked {
            hdr.push_str(&format!(" checked={d}"));
        }
        if let Some(s) = &p.status {
            hdr.push_str(&format!(" status={}", truncate_chars(s, 30)));
        }
        hdr.push_str(&format!(" open={} match={}", p.open_items, cx.matched_by));
        if p.status.as_deref().and_then(NoteStatus::parse) == Some(NoteStatus::Superseded) {
            hdr.push_str(" [SUPERSEDED]");
        }
        hdr.push_str(&budget_note(budget, raised));
        hdr
    };
    let overview = match &cx.overview {
        Some(o) => {
            let mut s = format!("overview: {} L1-{} ~{}t", o.path.without_ext(), o.lines, o.tokens);
            let ov_sup = o.is_superseded() || o.project_status == Some(NoteStatus::Superseded);
            if o.flagged_stale.is_some() && !ov_sup {
                s.push_str(" [FLAGGED-STALE]");
            }
            if ov_sup {
                s.push_str(" [SUPERSEDED]");
            }
            s
        }
        None => "overview: -".to_string(),
    };
    let paths = (!p.paths.is_empty()).then(|| truncate_chars(&format!("paths{}: {}", if p.paths_inferred { "~" } else { "" }, p.paths.join(" | ")), 240));
    let section_cmd = |s: &SectionText| {
        let mut c = CmdLine::new(ctx, "read");
        c.positional(&s.address);
        c
    };
    // Obere Schranke für alle `more:`-Zeilen, die entstehen können.
    let reserve: u32 = if unbounded {
        0
    } else if a.topics_only {
        topics_more_cmd(total_topics.max(1), true).cost("more")
    } else {
        cx.state.iter().chain(&cx.open).map(|s| section_cmd(s).cost("more")).sum::<u32>()
            + topics_more_cmd(total_topics.max(1), true).cost("more")
            + budget_cmd(99_999).cost("more")
    };
    let mut b = Buf::new(out, ctx.color);
    b.bold(&header(budget, raised));
    if !a.topics_only {
        b.line(&overview);
        if let Some(l) = &paths {
            b.line(l);
        }
    }
    let cap = budget.saturating_sub(reserve);
    let avail = cap.saturating_sub(b.used);

    let journal_lines: Vec<String> = if a.topics_only {
        Vec::new()
    } else {
        cx.journal
            .iter()
            .map(|j| {
                let t = wb_core::markdown::plain_inline(&j.text);
                format!("  {}{} {}", j.date, j.time.as_deref().map(|t| format!(" {t}")).unwrap_or_default(), truncate_chars(&t, 140))
            })
            .collect()
    };
    let journal_head_for = |shown_j: usize| {
        if shown_j == journal_lines.len() {
            format!("journal {}:", journal_lines.len())
        } else {
            format!("journal {shown_j}/{}:", journal_lines.len())
        }
    };
    let journal_cost: u32 = if journal_lines.is_empty() {
        0
    } else {
        cost(&journal_head_for(journal_lines.len())) + journal_lines.iter().map(|l| cost(&clean(l))).sum::<u32>()
    };
    let journal_share = journal_cost.min(avail / 4);
    let mut more_sec: Vec<CmdLine> = Vec::new();
    let mut cut_other = false;

    if !a.topics_only {
        // Projektbefunde (Fehler + Warnungen + flagged-stale Pfade/Gründe) im Agent-Text sichtbar machen.
        let mut err_cnt = 0u32;
        let mut warn_cnt = 0u32;
        let mut ew_codes: std::collections::BTreeMap<&str, u32> = std::collections::BTreeMap::new();
        let mut stale_flags: Vec<&Finding> = Vec::new();
        for f in proj_findings {
            match f.severity {
                Severity::Error => {
                    err_cnt += 1;
                    *ew_codes.entry(f.code.as_str()).or_default() += 1;
                }
                Severity::Warning => {
                    warn_cnt += 1;
                    *ew_codes.entry(f.code.as_str()).or_default() += 1;
                    if f.code == "flagged-stale" {
                        stale_flags.push(f);
                    }
                }
                Severity::Info => {}
            }
        }
        if err_cnt > 0 || warn_cnt > 0 {
            let codes = ew_codes.iter().map(|(k, n)| format!("{k}={n}")).collect::<Vec<_>>().join(", ");
            let f_head = format!("findings: errors={err_cnt} warn={warn_cnt} ({codes})");
            let content_cap = cap.saturating_sub(journal_share);
            if b.used + cost(&clean(&f_head)) <= content_cap {
                b.bold(&f_head);
                let findings_cap = if unbounded {
                    content_cap
                } else {
                    b.used.saturating_add(pct(avail, 20).max(24)).min(content_cap)
                };
                let max_stale = if unbounded { stale_flags.len() } else { stale_flags.len().min(6) };
                let mut shown_stale = 0usize;
                for sf in stale_flags.iter().take(max_stale) {
                    let line = format!("  warn flagged-stale {}: {}", sf.path.without_ext(), truncate_chars(&sf.message, 120));
                    if b.used + cost(&clean(&line)) > findings_cap {
                        cut_other = true;
                        break;
                    }
                    b.line(&line);
                    shown_stale += 1;
                }
                if shown_stale < stale_flags.len() {
                    let rem = stale_flags.len() - shown_stale;
                    let more_note = format!("  note: +{rem} weitere flagged-stale");
                    if b.used + cost(&more_note) <= findings_cap {
                        b.dim(&more_note);
                    }
                    cut_other = true;
                }
            } else {
                cut_other = true;
            }
        }

        let state_cap = b.used.saturating_add(pct(avail, 35)).min(cap.saturating_sub(journal_share));
        for s in &cx.state {
            if !section_block(&mut b, s, state_cap) {
                more_sec.push(section_cmd(s));
            }
        }
        if cx.state.is_empty() {
            let empty_state = "state: - (keine Abschnitt Stand/Status in der Übersicht)";
            if b.used + cost(empty_state) <= cap.saturating_sub(journal_share) {
                b.line(empty_state);
            }
        }
        let open_cap = b.used.saturating_add(pct(avail, 20)).min(cap.saturating_sub(journal_share));
        for s in &cx.open {
            if !section_block(&mut b, s, open_cap) {
                more_sec.push(section_cmd(s));
            }
        }
    }

    // Themenliste (paginiert + `topics <shown>/<total> in <folder>` bei Kürzung; nie leerer Kopf!)
    let folder = cx.overview.as_ref().map(|o| format!("{}/", o.path.folder())).unwrap_or_else(|| format!("Projects/{}/", p.name));
    let slice = &cx.topics[t_offset..t_end];
    let formatted_topics: Vec<String> = slice
        .iter()
        .map(|t| {
            let rel = t.path.without_ext().strip_prefix(folder.as_str()).unwrap_or(t.path.without_ext());
            let kinds = if t.kinds.is_empty() {
                String::new()
            } else {
                format!(" [{}]", t.kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(","))
            };
            let stale_badge = if t.flagged_stale.is_some() { " [FLAGGED-STALE]" } else { "" };
            let sum = t.summary.as_deref().map(|s| format!(" | {}", truncate_chars(s, 110))).unwrap_or_default();
            format!("  {rel} {} ~{}t{kinds}{stale_badge}{sum}", t.date.as_deref().unwrap_or("-"), t.tokens)
        })
        .collect();
    let topics_head_for = |shown: usize| -> String {
        if t_offset == 0 && shown == total_topics {
            format!("topics {total_topics} in {folder} (stem date ~t [kinds] summary):")
        } else if t_offset == 0 {
            format!("topics {shown}/{total_topics} in {folder} (stem date ~t [kinds] summary):")
        } else {
            format!("topics {shown}/{total_topics} in {folder} (offset={t_offset}, stem date ~t [kinds] summary):")
        }
    };
    let sup_line = (cx.superseded > 0).then(|| {
        let mut c = CmdLine::new(ctx, "search");
        c.opt("-p", &p.name).opt("-s", "superseded").flag("<begriffe>");
        format!("  superseded: {} ({})", cx.superseded, c.as_str())
    });

    let topics_cap = cap.saturating_sub(journal_share);
    let head_est = cost(&clean(&topics_head_for(formatted_topics.len().max(1))));
    let mut shown_topics = 0usize;
    let mut topics_lines_cost = 0u32;
    if b.used + head_est <= topics_cap || (a.topics_only && !formatted_topics.is_empty()) {
        for (i, line) in formatted_topics.iter().enumerate() {
            let lc = cost(&clean(line));
            if b.used + head_est + topics_lines_cost + lc <= topics_cap {
                topics_lines_cost += lc;
                shown_topics += 1;
            } else if i == 0 && a.topics_only {
                topics_lines_cost += lc;
                shown_topics = 1;
                break;
            } else {
                break;
            }
        }
    }
    let show_sup = sup_line.as_ref().is_some_and(|sl| {
        !a.topics_only
            && t_offset + shown_topics >= total_topics
            && (shown_topics > 0 || total_topics == 0)
            && b.used + head_est + topics_lines_cost + cost(&clean(sl)) <= topics_cap
    });
    if sup_line.is_some() && !a.topics_only && t_offset + shown_topics >= total_topics && !show_sup {
        cut_other = true;
    }

    if shown_topics > 0 || show_sup {
        let head = topics_head_for(shown_topics);
        b.bold(&head);
        for line in formatted_topics.iter().take(shown_topics) {
            b.line(line);
        }
        if show_sup && let Some(sl) = &sup_line {
            b.line(sl);
        }
    } else if total_topics == 0 && a.topics_only {
        b.bold(&format!("topics 0 in {folder}"));
    }

    // Journal: Kopfzeile NUR ausgeben, wenn mindestens eine Zeile passt (kein leerer `journal:`-Kopf!).
    if !journal_lines.is_empty() {
        let j_head_est = cost(&journal_head_for(journal_lines.len()));
        let mut shown_j = 0usize;
        let mut j_lines_cost = 0u32;
        if b.used + j_head_est <= cap {
            for l in &journal_lines {
                let lc = cost(&clean(l));
                if b.used + j_head_est + j_lines_cost + lc > cap {
                    break;
                }
                j_lines_cost += lc;
                shown_j += 1;
            }
        }
        if shown_j > 0 {
            b.bold(&journal_head_for(shown_j));
            for l in journal_lines.iter().take(shown_j) {
                b.line(l);
            }
        }
        if shown_j < journal_lines.len() {
            cut_other = true;
        }
    }

    for c in &more_sec {
        for l in c.lines("more") {
            b.dim(&l);
        }
    }
    let more_topics_remain = t_offset + shown_topics < total_topics;
    if more_topics_remain {
        let next_off = t_offset + shown_topics;
        let force_only = shown_topics == 0 || (!a.topics_only && a.topics_offset == 0 && a.topics_limit.is_none());
        for l in topics_more_cmd(next_off, force_only).lines("more") {
            b.dim(&l);
        }
    }
    if cut_other && !a.topics_only {
        for l in budget_cmd(0).lines("more") {
            b.dim(&l);
        }
    }
    Packed { used: b.used }
}

#[allow(clippy::too_many_arguments)]
fn context_json(
    out: &mut Vec<u8>,
    ctx: &Ctx,
    cx: &ProjectContext,
    a: &ContextArgs,
    total_topics: usize,
    t_offset: usize,
    t_end: usize,
    budget_cmd: &dyn Fn(u32) -> CmdLine,
    topics_more_cmd: &dyn Fn(usize, bool) -> CmdLine,
) -> Res {
    // Schlanke Form (Vertrag §17.2): was der Text zeigt, ohne Felder, die ein anderes wiederholen
    // (Titel neben Adresse oder Pfad, Projekt an jeder Journalzeile, Metadaten der Übersicht,
    // Wochenaktivität, die nur `wb stats` braucht).
    #[derive(Serialize)]
    struct JProject<'a> {
        name: &'a str,
        notes: u32,
        bytes: u64,
        tokens: u64,
        last_modified: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_checked: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<&'a str>,
        open_items: u32,
        findings: &'a std::collections::BTreeMap<String, u32>,
        paths: &'a [String],
        paths_inferred: bool,
    }
    #[derive(Serialize)]
    struct JOverview<'a> {
        path: &'a NotePath,
        lines: u32,
        tokens: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        checked_on: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        flagged_stale: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        flagged_reason: Option<&'a str>,
    }
    #[derive(Serialize)]
    struct JSection<'a> {
        address: &'a str,
        kind: SectionKind,
        line_start: u32,
        line_end: u32,
        tokens: u32,
        text: &'a str,
    }
    #[derive(Serialize)]
    struct JTopic<'a> {
        path: &'a NotePath,
        #[serde(skip_serializing_if = "Option::is_none")]
        date: Option<&'a str>,
        tokens: u32,
        kinds: &'a [SectionKind],
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        flagged_stale: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        flagged_reason: Option<&'a str>,
    }
    #[derive(Serialize)]
    struct JJournal<'a> {
        date: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        time: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<&'a str>,
        text: &'a str,
        file: &'a NotePath,
        line: u32,
    }
    #[derive(Serialize)]
    struct J<'a> {
        project: JProject<'a>,
        matched_by: &'a str,
        overview: Option<JOverview<'a>>,
        state: Vec<JSection<'a>>,
        open: Vec<JSection<'a>>,
        topics_total: usize,
        #[serde(skip_serializing_if = "is_zero_usize")]
        topics_offset: usize,
        topics: Vec<JTopic<'a>>,
        superseded: u32,
        journal: Vec<JJournal<'a>>,
        budget: u32,
        budget_raised: bool,
        /// Gekürzte Felder (`state`, `open`, `topics`, `journal`).
        truncated: Vec<&'static str>,
        more: Option<String>,
    }
    fn sections(v: &[SectionText]) -> Vec<JSection<'_>> {
        v.iter()
            .map(|s| JSection {
                address: &s.address,
                kind: s.kind,
                line_start: s.line_start,
                line_end: s.line_end,
                tokens: s.tokens,
                text: s.text.trim_start_matches('\n'),
            })
            .collect()
    }
    fn jtopic(t: &TopicLine) -> JTopic<'_> {
        JTopic {
            path: &t.path,
            date: t.date.as_deref(),
            tokens: t.tokens,
            kinds: &t.kinds,
            summary: t.summary.as_deref(),
            flagged_stale: t.flagged_stale.as_deref(),
            flagged_reason: t.flagged_reason.as_deref(),
        }
    }

    if ctx.mode == Mode::Jsonl && a.topics_only {
        let jtopics: Vec<JTopic> = cx.topics[t_offset..t_end].iter().map(jtopic).collect();
        let s = emit_jsonl_budgeted(&jtopics, Some(a.budget), MIN_CONTEXT);
        out.extend_from_slice(s.as_bytes());
        return Ok(exit::OK);
    }

    let mut base = cx.clone();
    base.topics = cx.topics[t_offset..t_end].to_vec();
    if a.topics_only {
        base.state.clear();
        base.open.clear();
        base.journal.clear();
    }

    fn view<'a>(
        c: &'a ProjectContext,
        total_topics: usize,
        t_offset: usize,
        budget: u32,
        budget_raised: bool,
        truncated: Vec<&'static str>,
        more: Option<String>,
    ) -> J<'a> {
        let p = &c.project;
        J {
            project: JProject {
                name: &p.name,
                notes: p.notes,
                bytes: p.bytes,
                tokens: p.tokens,
                last_modified: p.last_modified,
                last_checked: p.last_checked.as_deref(),
                status: p.status.as_deref(),
                open_items: p.open_items,
                findings: &p.findings,
                paths: &p.paths,
                paths_inferred: p.paths_inferred,
            },
            matched_by: &c.matched_by,
            overview: c.overview.as_ref().map(|m| JOverview {
                path: &m.path,
                lines: m.lines,
                tokens: m.tokens,
                checked_on: m.checked_on.as_deref(),
                flagged_stale: m.flagged_stale.as_deref(),
                flagged_reason: m.flagged_reason.as_deref(),
            }),
            state: sections(&c.state),
            open: sections(&c.open),
            topics_total: total_topics,
            topics_offset: t_offset,
            topics: c.topics.iter().map(jtopic).collect(),
            superseded: c.superseded,
            journal: c
                .journal
                .iter()
                .map(|j| JJournal { date: &j.date, time: j.time.as_deref(), target: j.target.as_deref(), text: &j.text, file: &j.file, line: j.line })
                .collect(),
            budget,
            budget_raised,
            truncated,
            more,
        }
    }
    let (budget, raised) = effective(a.budget, MIN_CONTEXT);
    let full_cost = text_cost(&json_lines_for(ctx.mode, &view(&base, total_topics, t_offset, 99_999, true, Vec::new(), None)));
    let max_text = base.state.iter().chain(&base.open).map(|s| s.text.chars().count()).max().unwrap_or(0);
    let render = |chars: usize, ntop: usize, nj: usize, budget: u32, raised: bool| -> String {
        let mut c = base.clone();
        let mut tr: Vec<&'static str> = Vec::new();
        for (name, list) in [("state", &mut c.state), ("open", &mut c.open)] {
            let mut cut = false;
            for s in list.iter_mut() {
                if s.text.chars().count() > chars {
                    s.text = s.text.chars().take(chars).collect();
                    cut = true;
                }
            }
            if cut {
                tr.push(name);
            }
        }
        if ntop < c.topics.len() {
            c.topics.truncate(ntop);
            tr.push("topics");
        } else if t_offset + ntop < total_topics {
            tr.push("topics");
        }
        if nj < c.journal.len() {
            c.journal.truncate(nj);
            tr.push("journal");
        }
        let next_off = t_offset + ntop;
        let more = if !tr.is_empty() {
            if (a.topics_only || a.topics_offset > 0 || a.topics_limit.is_some()) && next_off < total_topics {
                Some(topics_more_cmd(next_off, ntop == 0).as_str().to_string())
            } else if tr == ["topics"] && next_off < total_topics {
                Some(topics_more_cmd(next_off, true).as_str().to_string())
            } else {
                Some(budget_cmd(full_cost.saturating_add(10)).as_str().to_string())
            }
        } else {
            None
        };
        json_lines_for(ctx.mode, &view(&c, total_topics, t_offset, budget, raised, tr, more))
    };
    let ok = |s: &str| text_cost(s) <= budget;
    let min_ntop = if a.topics_only { base.topics.len().min(1) } else { 0 };
    let s = render(max_text, base.topics.len(), base.journal.len(), budget, raised);
    let s = if ok(&s) {
        s
    } else {
        let chars = largest_fitting(max_text.min(80), max_text, |c| ok(&render(c, min_ntop, 0, budget, raised)));
        let ntop = largest_fitting(min_ntop, base.topics.len(), |n| ok(&render(chars, n, 0, budget, raised)));
        let nj = largest_fitting(0, base.journal.len(), |n| ok(&render(chars, ntop, n, budget, raised)));
        let s = render(chars, ntop, nj, budget, raised);
        if ok(&s) {
            s
        } else {
            let need = text_cost(&render(chars, ntop, nj, 99_999, true)).max(budget);
            let s2 = render(chars, ntop, nj, need, true);
            if text_cost(&s2) > need {
                let need2 = text_cost(&s2);
                render(chars, ntop, nj, need2, true)
            } else {
                s2
            }
        }
    };
    out.extend_from_slice(s.as_bytes());
    Ok(exit::OK)
}

/// Eine Zeile je Projekt, zuletzt geänderte zuerst.
fn project_list(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, requested: u32) -> Res {
    let mut ps = v.projects_as_of(Some(&local_today()))?;
    ps.sort_by(|a, b| b.last_modified.cmp(&a.last_modified).then_with(|| a.name.cmp(&b.name)));
    let date_of = |p: &ProjectInfo| p.last_checked.clone().unwrap_or_else(|| wb_core::date_of_secs(p.last_modified));
    let more_cmd = |m: u32| {
        let mut c = CmdLine::new(ctx, "context");
        c.opt("--budget", &m.to_string());
        c
    };
    let (budget, raised) = effective(requested, MIN_CONTEXT);
    if ctx.mode == Mode::Paths {
        let s = emit_paths_budgeted(
            ps.iter().filter_map(|p| p.overview.as_ref().map(|o| o.as_str())),
            Some(requested),
            MIN_CONTEXT,
        );
        out.extend_from_slice(s.as_bytes());
        return Ok(exit::OK);
    }
    if ctx.mode.is_json_obj() || ctx.mode == Mode::Jsonl {
        #[derive(Serialize)]
        struct Row<'a> {
            name: &'a str,
            notes: u32,
            tokens: u64,
            date: String,
            open: u32,
            status: Option<&'a str>,
            overview: Option<String>,
        }
        #[derive(Serialize)]
        struct J<'a> {
            projects: Vec<Row<'a>>,
            total: usize,
            budget: u32,
            budget_raised: bool,
            more: Option<String>,
        }
        let rows = |n: usize| -> Vec<Row> {
            ps.iter()
                .take(n)
                .map(|p| Row {
                    name: &p.name,
                    notes: p.notes,
                    tokens: p.tokens,
                    date: date_of(p),
                    open: p.open_items,
                    status: p.status.as_deref().filter(|s| NoteStatus::parse(s).is_some()),
                    overview: p.overview.as_ref().map(|o| o.without_ext().to_string()),
                })
                .collect()
        };
        if ctx.mode == Mode::Jsonl {
            let all_rows = rows(ps.len());
            let s = emit_jsonl_budgeted(&all_rows, Some(requested), MIN_CONTEXT);
            out.extend_from_slice(s.as_bytes());
            return Ok(exit::OK);
        }
        let full = text_cost(&json_lines_for(ctx.mode, &J { projects: rows(ps.len()), total: ps.len(), budget: 99_999, budget_raised: true, more: None }));
        let render = |n: usize, budget: u32, raised: bool| {
            let more = (n < ps.len()).then(|| more_cmd(full.saturating_add(10)).as_str().to_string());
            json_lines_for(ctx.mode, &J { projects: rows(n), total: ps.len(), budget, budget_raised: raised, more })
        };
        let n = largest_fitting(ps.len().min(1), ps.len(), |n| text_cost(&render(n, budget, raised)) <= budget);
        let mut s = render(n, budget, raised);
        if text_cost(&s) > budget {
            let need = text_cost(&render(n, 99_999, true)).max(budget);
            s = render(n, need, true);
        }
        out.extend_from_slice(s.as_bytes());
        return Ok(exit::OK);
    }
    let header = |b: u32, r: bool| {
        format!("projects={} (kein Projekt zum Arbeitsordner; name notes ~t date open status){}", ps.len(), budget_note(b, r))
    };
    let row = |p: &ProjectInfo| {
        let status = p.status.as_deref().and_then(NoteStatus::parse).map(|s| format!(" {s}")).unwrap_or_default();
        format!("  {} {} ~{}t {} open={}{status}", shell_word(&p.name).0, p.notes, p.tokens, date_of(p), p.open_items)
    };
    let note = "note: `wb context <projekt>` öffnet ein Projekt";
    let all: u32 = cost(&header(99_999, true)) + ps.iter().map(|p| cost(&clean(&row(p)))).sum::<u32>() + cost(note);
    let reserve = more_cmd(99_999).cost("more") + cost(note);
    let mut b = Buf::new(out, ctx.color);
    b.bold(&header(budget, raised));
    let mut shown = 0;
    for p in &ps {
        let line = row(p);
        if b.used + cost(&clean(&line)) + reserve > budget && shown > 0 {
            break;
        }
        b.line(&line);
        shown += 1;
    }
    if shown < ps.len() {
        for l in more_cmd(all.saturating_add(10)).lines("more") {
            b.dim(&l);
        }
    }
    b.dim(note);
    Ok(exit::OK)
}

/// Abschnitt mit Text bis `cap` ausgeben; `false`, wenn gekürzt.
/// Unterdrückt leere Kopfzeilen unter engem Budget (mindestens eine Zeile oder gekürzte erste Zeile muss passen).
fn section_block(b: &mut Buf, s: &SectionText, cap: u32) -> bool {
    let non_empty: Vec<&str> = s.text.lines().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() {
        return true;
    }
    let head = format!("{}: {} L{}-{} ~{}t", s.kind, s.address, s.line_start, s.line_end, s.tokens);
    let head_cost = cost(&clean(&head));
    let first_line = clean(&format!("  {}", non_empty[0].trim_end())).into_owned();
    let min_body = cost(&first_line).min(8);
    if b.used.saturating_add(head_cost).saturating_add(min_body) > cap {
        return false;
    }
    b.bold(&head);
    for line in non_empty {
        let l = clean(&format!("  {}", line.trim_end())).into_owned();
        if b.used + cost(&l) > cap {
            let room = cap.saturating_sub(b.used);
            if room >= 8 {
                let k = cut_chars(&l, room);
                if k > 2 {
                    let part: String = l.chars().take(k).collect();
                    b.line(&format!("{part}…"));
                }
            }
            return false;
        }
        b.line(&l);
    }
    true
}

// ---------------- handoff ----------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct DirtyFile {
    status: String,
    path: String,
}

fn unquote_git_path(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].replace("\\\"", "\"").replace("\\\\", "\\")
    } else {
        trimmed.to_string()
    }
}

/// Liest geänderte/unversionierte Notizen rein lesend über `git --no-optional-locks status --porcelain`
/// (legt keine `.git/index.lock` an und fasst `.git/index` nicht an).
fn git_dirty_notes(root: &std::path::Path, project: &str) -> Vec<DirtyFile> {
    if !root.join(".git").exists() {
        return Vec::new();
    }
    let Ok(out) = std::process::Command::new("git")
        .args(["--no-optional-locks", "-C"])
        .arg(root)
        .args(["-c", "core.quotepath=false", "status", "--porcelain", "-uall"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let proj_prefix = format!("projects/{}/", project.to_lowercase());
    let text = String::from_utf8_lossy(&out.stdout);
    let mut dirty: Vec<DirtyFile> = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.len() < 4 || !line.is_char_boundary(2) || !line.is_char_boundary(3) {
            continue;
        }
        let status = line[..2].to_string();
        let rest = line[3..].trim();
        let path_part = rest.rsplit(" -> ").next().unwrap_or(rest);
        let path = unquote_git_path(path_part).replace('\\', "/");
        let lower = path.to_lowercase();
        if lower == ".wb"
            || lower.starts_with(".wb/")
            || lower == ".wb-lock"
            || lower == ".wb-mv-pending"
            || lower == ".wb-tmp"
            || lower.starts_with(".wb-tmp/")
        {
            continue;
        }
        let in_scope = if lower.starts_with("projects/") {
            lower.starts_with(&proj_prefix)
        } else {
            lower.starts_with("journal/") || lower.ends_with(".md")
        };
        if in_scope {
            dirty.push(DirtyFile { status, path });
        }
    }
    dirty.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.status.cmp(&b.status)));
    dirty
}

pub(crate) fn handoff(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, a: &HandoffArgs) -> Res {
    let today = local_today();
    let since_spec = a.since.as_deref().unwrap_or("7d");
    let since = parse_date_or_relative(since_spec, &today)?;
    let target = match (&a.project, &a.cwd) {
        (Some(p), _) => ContextTarget::Project(p.clone()),
        (None, Some(d)) => ContextTarget::Cwd(d.clone()),
        (None, None) => ContextTarget::Cwd(std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_default()),
    };
    let cx = match v.context_as_of(&target, Some(&today)) {
        Err(Error::Ambiguous { what, query, candidates }) if a.project.is_none() => {
            let candidates = candidates
                .iter()
                .map(|name| {
                    let mut c = CmdLine::new(ctx, "handoff");
                    c.positional(name);
                    format!("`{}`", c.as_str())
                })
                .collect();
            return Err(Error::Ambiguous { what, query, candidates });
        }
        r => r?,
    };
    let mut active_findings: Vec<Finding> = v
        .project_findings(&cx.project.name, Some(&today))?
        .into_iter()
        .filter(|f| f.severity != Severity::Info)
        .collect();
    active_findings.sort_by(|x, y| {
        x.severity
            .cmp(&y.severity)
            .then_with(|| x.path.cmp(&y.path))
            .then_with(|| x.line.cmp(&y.line))
            .then_with(|| x.code.cmp(&y.code))
    });
    let dirty = git_dirty_notes(v.root(), &cx.project.name);
    let journal = v.journal(&JournalFilter {
        project: Some(cx.project.name.clone()),
        note: None,
        since: Some(since.clone()),
        until: None,
        limit: 50,
    })?;

    if ctx.mode == Mode::Paths {
        let mut paths: Vec<&str> = Vec::new();
        if let Some(ov) = &cx.overview {
            paths.push(ov.path.as_str());
        }
        for f in &active_findings {
            paths.push(f.path.as_str());
        }
        for d in &dirty {
            if d.path.to_ascii_lowercase().ends_with(".md") {
                paths.push(d.path.as_str());
            }
        }
        for j in &journal {
            paths.push(j.file.as_str());
        }
        let s = emit_paths_budgeted(paths, Some(a.budget), MIN_HANDOFF);
        out.extend_from_slice(s.as_bytes());
        return Ok(exit::OK);
    }

    let more_cmd = |m: u32| {
        let mut c = CmdLine::new(ctx, "handoff");
        c.positional(&cx.project.name);
        if let Some(s) = &a.since {
            c.opt("--since", s);
        }
        c.opt("--budget", &m.to_string());
        c
    };

    if ctx.mode.is_json_obj() || ctx.mode == Mode::Jsonl {
        return handoff_json(out, ctx, &cx, &since, &active_findings, &dirty, &journal, a.budget, &more_cmd);
    }

    let mut scratch = Vec::new();
    let full = handoff_text(
        &mut scratch,
        ctx,
        &cx,
        &since,
        &active_findings,
        &dirty,
        &journal,
        u32::MAX / 4,
        false,
        &more_cmd,
        true,
    );
    let (budget, raised) = effective(a.budget, MIN_HANDOFF);
    if full.used <= budget {
        if !raised {
            out.extend_from_slice(&scratch);
            return Ok(exit::OK);
        }
        let mut again = Vec::new();
        if handoff_text(&mut again, ctx, &cx, &since, &active_findings, &dirty, &journal, budget, true, &more_cmd, true).used <= budget {
            out.extend_from_slice(&again);
            return Ok(exit::OK);
        }
    }
    let full_more = |_: u32| more_cmd(full.used.saturating_add(10));
    let mut rendered = Vec::new();
    let res = handoff_text(
        &mut rendered,
        ctx,
        &cx,
        &since,
        &active_findings,
        &dirty,
        &journal,
        budget,
        raised,
        &full_more,
        false,
    );
    if res.used > budget {
        let mut b2 = res.used;
        let mut r2 = Vec::new();
        let res2 = handoff_text(&mut r2, ctx, &cx, &since, &active_findings, &dirty, &journal, b2, true, &full_more, false);
        if res2.used > b2 {
            b2 = res2.used;
            r2.clear();
            let _ = handoff_text(&mut r2, ctx, &cx, &since, &active_findings, &dirty, &journal, b2, true, &full_more, false);
        }
        out.extend_from_slice(&r2);
    } else {
        out.extend_from_slice(&rendered);
    }
    Ok(exit::OK)
}

#[allow(clippy::too_many_arguments)]
fn handoff_text(
    out: &mut Vec<u8>,
    ctx: &Ctx,
    cx: &ProjectContext,
    since: &str,
    findings: &[Finding],
    dirty: &[DirtyFile],
    journal: &[JournalEntry],
    budget: u32,
    raised: bool,
    more_cmd: &dyn Fn(u32) -> CmdLine,
    unbounded: bool,
) -> Packed {
    let p = &cx.project;
    let err_cnt = findings.iter().filter(|f| f.severity == Severity::Error).count();
    let warn_cnt = findings.iter().filter(|f| f.severity == Severity::Warning).count();
    let header = |b: u32, r: bool| {
        let mut hdr = format!("handoff project={} since={since} notes={} ~{}t", p.name, p.notes, p.tokens);
        if let Some(s) = &p.status {
            hdr.push_str(&format!(" status={}", truncate_chars(s, 30)));
        }
        hdr.push_str(&format!(" open={} findings={} dirty={} journal={}", p.open_items, findings.len(), dirty.len(), journal.len()));
        hdr.push_str(&budget_note(b, r));
        hdr
    };
    let section_cmd = |s: &SectionText| {
        let mut c = CmdLine::new(ctx, "read");
        c.positional(&s.address);
        c
    };
    let reserve: u32 = if unbounded {
        0
    } else {
        cx.state.iter().chain(&cx.open).map(|s| section_cmd(s).cost("more")).sum::<u32>() + more_cmd(99_999).cost("more")
    };
    let mut b = Buf::new(out, ctx.color);
    b.bold(&header(budget, raised));
    if let Some(o) = &cx.overview {
        let ov_line = format!("overview: {} L1-{} ~{}t", o.path.without_ext(), o.lines, o.tokens);
        if b.used + cost(&clean(&ov_line)) <= budget.saturating_sub(reserve) {
            b.line(&ov_line);
        }
    }
    let cap = budget.saturating_sub(reserve);
    let avail = cap.saturating_sub(b.used);

    let finding_lines: Vec<String> = findings
        .iter()
        .map(|f| format!("  {}:{} {} {}: {}", f.path.without_ext(), f.line, severity(f.severity), f.code, truncate_chars(&f.message, 120)))
        .collect();
    let dirty_lines: Vec<String> = dirty.iter().map(|d| format!("  {} {}", d.status, d.path)).collect();
    let journal_lines: Vec<String> = journal
        .iter()
        .map(|j| {
            let t = wb_core::markdown::plain_inline(&j.text);
            format!("  {}{} {}", j.date, j.time.as_deref().map(|t| format!(" {t}")).unwrap_or_default(), truncate_chars(&t, 140))
        })
        .collect();

    // Anteile für Befunde/Git/Journal reservieren, damit State/Open sie nicht komplett verdrängen.
    let f_full: u32 = if finding_lines.is_empty() {
        0
    } else {
        cost("findings 99/99 (errors=9 warn=9):") + finding_lines.iter().map(|l| cost(&clean(l))).sum::<u32>()
    };
    let d_full: u32 = if dirty_lines.is_empty() {
        0
    } else {
        cost("dirty 99/99:") + dirty_lines.iter().map(|l| cost(&clean(l))).sum::<u32>()
    };
    let j_full: u32 = if journal_lines.is_empty() {
        0
    } else {
        cost("journal 99/99:") + journal_lines.iter().map(|l| cost(&clean(l))).sum::<u32>()
    };
    let f_share = f_full.min(pct(avail, 20));
    let d_share = d_full.min(pct(avail, 15));
    let j_share = j_full.min(pct(avail, 20));
    let tail_reserve = f_share.saturating_add(d_share).saturating_add(j_share);

    let mut more_sec: Vec<CmdLine> = Vec::new();
    let mut cut_list = false;

    let state_cap = b.used.saturating_add(pct(avail, 30)).min(cap.saturating_sub(tail_reserve));
    for s in &cx.state {
        if !section_block(&mut b, s, state_cap) {
            more_sec.push(section_cmd(s));
        }
    }
    let open_cap = b.used.saturating_add(pct(avail, 25)).min(cap.saturating_sub(tail_reserve));
    for s in &cx.open {
        if !section_block(&mut b, s, open_cap) {
            more_sec.push(section_cmd(s));
        }
    }

    // Befunde (kein leerer Kopf!)
    if !finding_lines.is_empty() {
        let f_cap = cap.saturating_sub(d_share.saturating_add(j_share));
        let f_head = |shown: usize| {
            if shown == finding_lines.len() {
                format!("findings {} (errors={err_cnt} warn={warn_cnt}):", finding_lines.len())
            } else {
                format!("findings {shown}/{} (errors={err_cnt} warn={warn_cnt}):", finding_lines.len())
            }
        };
        let h_cost = cost(&f_head(finding_lines.len()));
        let mut shown = 0usize;
        let mut used_l = 0u32;
        if b.used + h_cost <= f_cap {
            for l in &finding_lines {
                let lc = cost(&clean(l));
                if b.used + h_cost + used_l + lc > f_cap {
                    break;
                }
                used_l += lc;
                shown += 1;
            }
        }
        if shown > 0 {
            b.bold(&f_head(shown));
            for l in finding_lines.iter().take(shown) {
                b.line(l);
            }
        }
        if shown < finding_lines.len() {
            cut_list = true;
        }
    }

    // Dirty Git-Dateien (kein leerer Kopf!)
    if !dirty_lines.is_empty() {
        let d_cap = cap.saturating_sub(j_share);
        let d_head = |shown: usize| {
            if shown == dirty_lines.len() {
                format!("dirty {}:", dirty_lines.len())
            } else {
                format!("dirty {shown}/{}:", dirty_lines.len())
            }
        };
        let h_cost = cost(&d_head(dirty_lines.len()));
        let mut shown = 0usize;
        let mut used_l = 0u32;
        if b.used + h_cost <= d_cap {
            for l in &dirty_lines {
                let lc = cost(&clean(l));
                if b.used + h_cost + used_l + lc > d_cap {
                    break;
                }
                used_l += lc;
                shown += 1;
            }
        }
        if shown > 0 {
            b.bold(&d_head(shown));
            for l in dirty_lines.iter().take(shown) {
                b.line(l);
            }
        }
        if shown < dirty_lines.len() {
            cut_list = true;
        }
    }

    // Journal (kein leerer Kopf!)
    if !journal_lines.is_empty() {
        let j_head = |shown: usize| {
            if shown == journal_lines.len() {
                format!("journal {} (since {since}):", journal_lines.len())
            } else {
                format!("journal {shown}/{} (since {since}):", journal_lines.len())
            }
        };
        let h_cost = cost(&j_head(journal_lines.len()));
        let mut shown = 0usize;
        let mut used_l = 0u32;
        if b.used + h_cost <= cap {
            for l in &journal_lines {
                let lc = cost(&clean(l));
                if b.used + h_cost + used_l + lc > cap {
                    break;
                }
                used_l += lc;
                shown += 1;
            }
        }
        if shown > 0 {
            b.bold(&j_head(shown));
            for l in journal_lines.iter().take(shown) {
                b.line(l);
            }
        }
        if shown < journal_lines.len() {
            cut_list = true;
        }
    }

    for c in &more_sec {
        for l in c.lines("more") {
            b.dim(&l);
        }
    }
    if cut_list {
        for l in more_cmd(0).lines("more") {
            b.dim(&l);
        }
    }
    Packed { used: b.used }
}

#[allow(clippy::too_many_arguments)]
fn handoff_json(
    out: &mut Vec<u8>,
    ctx: &Ctx,
    cx: &ProjectContext,
    since: &str,
    findings: &[Finding],
    dirty: &[DirtyFile],
    journal: &[JournalEntry],
    requested: u32,
    more_cmd: &dyn Fn(u32) -> CmdLine,
) -> Res {
    #[derive(Serialize)]
    struct HOverview<'a> {
        path: &'a NotePath,
        lines: u32,
        tokens: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        checked_on: Option<&'a str>,
    }
    #[derive(Serialize)]
    struct HSection<'a> {
        address: &'a str,
        kind: SectionKind,
        line_start: u32,
        line_end: u32,
        tokens: u32,
        text: &'a str,
    }
    #[derive(Serialize)]
    struct HJournal<'a> {
        date: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        time: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<&'a str>,
        text: &'a str,
        file: &'a NotePath,
        line: u32,
    }
    #[derive(Serialize)]
    struct H<'a> {
        project: &'a str,
        matched_by: &'a str,
        since: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<&'a str>,
        overview: Option<HOverview<'a>>,
        state: Vec<HSection<'a>>,
        open: Vec<HSection<'a>>,
        findings_total: usize,
        findings: &'a [Finding],
        dirty_total: usize,
        dirty: &'a [DirtyFile],
        journal_total: usize,
        journal: Vec<HJournal<'a>>,
        budget: u32,
        budget_raised: bool,
        truncated: Vec<&'static str>,
        more: Option<String>,
    }
    fn to_secs(v: &[SectionText]) -> Vec<HSection<'_>> {
        v.iter()
            .map(|s| HSection {
                address: &s.address,
                kind: s.kind,
                line_start: s.line_start,
                line_end: s.line_end,
                tokens: s.tokens,
                text: s.text.trim_start_matches('\n'),
            })
            .collect()
    }
    #[allow(clippy::too_many_arguments)]
    fn build<'a>(
        cx: &'a ProjectContext,
        since: &'a str,
        findings: &'a [Finding],
        dirty: &'a [DirtyFile],
        journal: &'a [JournalEntry],
        state: &'a [SectionText],
        open: &'a [SectionText],
        nf: usize,
        nd: usize,
        nj: usize,
        budget: u32,
        budget_raised: bool,
        truncated: Vec<&'static str>,
        more: Option<String>,
    ) -> H<'a> {
        H {
            project: &cx.project.name,
            matched_by: &cx.matched_by,
            since,
            status: cx.project.status.as_deref(),
            overview: cx.overview.as_ref().map(|m| HOverview {
                path: &m.path,
                lines: m.lines,
                tokens: m.tokens,
                checked_on: m.checked_on.as_deref(),
            }),
            state: to_secs(state),
            open: to_secs(open),
            findings_total: findings.len(),
            findings: &findings[..nf],
            dirty_total: dirty.len(),
            dirty: &dirty[..nd],
            journal_total: journal.len(),
            journal: journal[..nj]
                .iter()
                .map(|j| HJournal { date: &j.date, time: j.time.as_deref(), target: j.target.as_deref(), text: &j.text, file: &j.file, line: j.line })
                .collect(),
            budget,
            budget_raised,
            truncated,
            more,
        }
    }
    let (budget, raised) = effective(requested, MIN_HANDOFF);
    let full_cost = text_cost(&json_lines_for(
        ctx.mode,
        &build(cx, since, findings, dirty, journal, &cx.state, &cx.open, findings.len(), dirty.len(), journal.len(), 99_999, true, Vec::new(), None),
    ));
    let max_text = cx.state.iter().chain(&cx.open).map(|s| s.text.chars().count()).max().unwrap_or(0);
    let render = |chars: usize, nf: usize, nd: usize, nj: usize, budget: u32, raised: bool| -> String {
        let mut st = cx.state.clone();
        let mut op = cx.open.clone();
        let mut tr: Vec<&'static str> = Vec::new();
        for (name, list) in [("state", &mut st), ("open", &mut op)] {
            let mut cut = false;
            for s in list.iter_mut() {
                if s.text.chars().count() > chars {
                    s.text = s.text.chars().take(chars).collect();
                    cut = true;
                }
            }
            if cut {
                tr.push(name);
            }
        }
        if nf < findings.len() {
            tr.push("findings");
        }
        if nd < dirty.len() {
            tr.push("dirty");
        }
        if nj < journal.len() {
            tr.push("journal");
        }
        let more = (!tr.is_empty()).then(|| more_cmd(full_cost.saturating_add(10)).as_str().to_string());
        json_lines_for(ctx.mode, &build(cx, since, findings, dirty, journal, &st, &op, nf, nd, nj, budget, raised, tr, more))
    };
    let ok = |s: &str| text_cost(s) <= budget;
    let s_full = render(max_text, findings.len(), dirty.len(), journal.len(), budget, raised);
    let s = if ok(&s_full) {
        s_full
    } else {
        let chars = largest_fitting(max_text.min(80), max_text, |c| ok(&render(c, 0, 0, 0, budget, raised)));
        let nf = largest_fitting(0, findings.len(), |n| ok(&render(chars, n, 0, 0, budget, raised)));
        let nd = largest_fitting(0, dirty.len(), |n| ok(&render(chars, nf, n, 0, budget, raised)));
        let nj = largest_fitting(0, journal.len(), |n| ok(&render(chars, nf, nd, n, budget, raised)));
        let s = render(chars, nf, nd, nj, budget, raised);
        if ok(&s) {
            s
        } else {
            let need = text_cost(&render(chars, nf, nd, nj, 99_999, true)).max(budget);
            let s2 = render(chars, nf, nd, nj, need, true);
            if text_cost(&s2) > need {
                let need2 = text_cost(&s2);
                render(chars, nf, nd, nj, need2, true)
            } else {
                s2
            }
        }
    };
    out.extend_from_slice(s.as_bytes());
    Ok(exit::OK)
}

// ---------------- check ----------------

pub(crate) fn check_findings(v: &Vault, a: &CheckArgs) -> std::result::Result<Vec<Finding>, Error> {
    if a.limit == 0 {
        return Err(Error::Usage { message: "--limit muss mindestens 1 sein".into(), hint: Some("--limit 50 (Standard)".into()) });
    }
    // Ein Pfad, unter dem keine Notiz liegt (auch außerhalb des Vaults), ist ein leeres Ergebnis (§19.5).
    if let Some(p) = &a.prefix {
        let key = p.replace('\\', "/").to_lowercase();
        let any = v.notes(&NoteFilter { include_journal: true, ..Default::default() })?.iter().any(|n| n.path.as_str().to_lowercase().starts_with(&key));
        if !any {
            return Err(Error::NotFound { what: "Pfad im Vault", query: p.clone(), suggestions: Vec::new() });
        }
    }
    let min_severity = match &a.severity {
        None => None,
        Some(s) => Some(Severity::parse(s).ok_or_else(|| Error::Usage {
            message: format!("unbekannter Schweregrad: {s}"),
            hint: Some("error | warn | info".into()),
        })?),
    };
    let today = if a.no_age { None } else { Some(a.today.clone().unwrap_or_else(local_today)) };
    let mut f = v.check(&CheckOptions {
        prefix: a.prefix.clone(),
        today,
        stale_days: a.stale_days,
        rules: a.rules.clone(),
        min_severity,
        deep: a.deep,
        duplicates: a.duplicates,
    })?;
    // §23.2: Fehler vor Warnungen vor Hinweisen, darin wie bisher nach Pfad und Zeile; so
    // schneidet `--limit` nie einen Fehler hinter Hinweisen ab. Gilt für Text und JSON.
    f.sort_by_key(|x| x.severity);
    Ok(f)
}

pub(crate) fn check(out: &mut Vec<u8>, ctx: &Ctx, v: &Vault, a: &CheckArgs) -> Res {
    let f = check_findings(v, a)?;
    format_check(out, ctx, a, &f)
}

pub(crate) fn format_check(out: &mut Vec<u8>, ctx: &Ctx, a: &CheckArgs, f: &[Finding]) -> Res {
    if a.limit == 0 {
        return Err(Error::Usage { message: "--limit muss mindestens 1 sein".into(), hint: Some("--limit 50 (Standard)".into()) });
    }
    // §15.6: gelaufen heißt 0, in Text und JSON gleich; --strict: 1 bei Befunden ab Warnung.
    let code = if a.strict && f.iter().any(|x| x.severity != Severity::Info) { exit::NOT_FOUND } else { exit::OK };
    let mut by_code: std::collections::BTreeMap<&str, u32> = Default::default();
    for x in f {
        *by_code.entry(x.code.as_str()).or_default() += 1;
    }
    // §23.2: Über den ganzen Vault bündelt die Textausgabe Hinweise (info) je Regel zu einer
    // Zeile; einzeln stehen sie mit Pfadpräfix, mit --all, bei --rule/--deep/--duplicates und immer in JSON/JSONL/Paths.
    let bundle = matches!(ctx.mode, Mode::Agent | Mode::Human)
        && a.prefix.is_none()
        && !a.all
        && a.rules.is_empty()
        && !a.deep
        && !a.duplicates;
    let listed = if bundle { f.iter().take_while(|x| x.severity != Severity::Info).count() } else { f.len() };
    let start = a.offset.min(listed);
    let end = start.saturating_add(a.limit).min(listed);
    // Fortsetzung, gleich für Text und JSON (§19.4).
    let more = (end < listed).then(|| {
        let mut c = CmdLine::new(ctx, "check");
        if let Some(p) = &a.prefix {
            c.positional(p);
        }
        if let Some(t) = &a.today {
            c.opt("--today", t);
        }
        if a.no_age {
            c.flag("--no-age");
        }
        if let Some(d) = a.stale_days {
            c.opt("--stale-days", &d.to_string());
        }
        for r in &a.rules {
            c.opt("--rule", r);
        }
        if let Some(s) = &a.severity {
            c.opt("--severity", s);
        }
        if a.duplicates {
            c.flag("--duplicates");
        }
        if a.deep {
            c.flag("--deep");
        }
        if a.strict {
            c.flag("--strict");
        }
        if a.all {
            c.flag("--all");
        }
        if a.limit != crate::CHECK_LIMIT {
            c.opt("--limit", &a.limit.to_string());
        }
        c.opt("--offset", &end.to_string());
        c
    });
    if ctx.mode == Mode::Paths {
        let s = emit_paths_budgeted(f[start..end].iter().map(|x| x.path.as_str()), None, MIN_LIST_CMD);
        out.extend_from_slice(s.as_bytes());
        return Ok(code);
    }
    if ctx.mode == Mode::Jsonl {
        let s = emit_jsonl_budgeted(&f[start..end], None, MIN_LIST_CMD);
        out.extend_from_slice(s.as_bytes());
        return Ok(code);
    }
    if ctx.mode.is_json_obj() {
        #[derive(Serialize)]
        struct J<'a> {
            total: usize,
            counts: &'a std::collections::BTreeMap<&'a str, u32>,
            offset: usize,
            shown: usize,
            #[serde(skip_serializing_if = "Option::is_none")]
            more: Option<&'a str>,
            findings: &'a [Finding],
        }
        let s = json_lines_for(ctx.mode, &J { total: f.len(), counts: &by_code, offset: start, shown: end - start, more: more.as_ref().map(|c| c.as_str()), findings: &f[start..end] });
        out.extend_from_slice(s.as_bytes());
        return Ok(code);
    }
    let mut b = Buf::new(out, ctx.color);
    b.line(&format!(
        "findings={} {}",
        f.len(),
        by_code.iter().map(|(k, n)| format!("{k}={n}")).collect::<Vec<_>>().join(" ")
    ));
    for x in &f[start..end] {
        b.line(&format!("{}:{} {} {}: {} | hint: {}", x.path.without_ext(), x.line, severity(x.severity), x.code, x.message, x.hint));
    }
    if let Some(c) = &more {
        b.line(&format!("note: Befunde {}-{} von {}", start + 1, end, f.len()));
        for l in c.lines("more") {
            b.line(&l);
        }
    } else if listed < f.len() {
        // Gebündelte Hinweise: je Regel die Zahl und die Ordner mit den meisten Befunden.
        let mut rules: std::collections::BTreeMap<&str, (&str, std::collections::BTreeMap<String, u32>)> = Default::default();
        for x in &f[listed..] {
            let r = rules.entry(x.code.as_str()).or_insert((x.hint.as_str(), Default::default()));
            *r.1.entry(check_folder(x.path.as_str())).or_default() += 1;
        }
        for (rule, (hint, folders)) in &rules {
            let mut v: Vec<(&String, u32)> = folders.iter().map(|(k, n)| (k, *n)).collect();
            v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            let mut parts: Vec<String> = v.iter().take(CHECK_FOLDERS).map(|(k, n)| format!("{k} {n}")).collect();
            if v.len() > CHECK_FOLDERS {
                let rest: u32 = v[CHECK_FOLDERS..].iter().map(|x| x.1).sum();
                parts.push(format!("+{rest} in {} weiteren", v.len() - CHECK_FOLDERS));
            }
            b.line(&format!("info {rule} {}: {} | hint: {hint}", by_code[rule], parts.join(", ")));
        }
        b.line("note: Hinweise (info) je Regel gebündelt; einzeln mit `wb check <Ordner>` oder `wb check --all`");
    }
    Ok(code)
}

/// So viele Ordner nennt eine gebündelte Hinweiszeile von `wb check`.
const CHECK_FOLDERS: usize = 6;

/// Ordner eines Befunds für die Bündelung, zugleich Präfix für `wb check <Ordner>`: die ersten
/// zwei Pfadteile (`Projects/<Projekt>/`, `Sources/Web/`), bei flacheren Pfaden einer.
fn check_folder(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.len() {
        0 | 1 => "(Vault-Wurzel)".to_string(),
        n => format!("{}/", parts[..(n - 1).min(2)].join("/")),
    }
}

fn severity(s: Severity) -> &'static str {
    match s {
        Severity::Error => "error",
        Severity::Warning => "warn",
        Severity::Info => "info",
    }
}

// ---------------- Gemeinsame Budget-Packer (Wave 3A & Wave 4 MCP) ----------------

/// Packt eine Liste von `(Kopfzeile, optionale Detailzeile)` strikt in `requested_budget`
/// (mindestens `min_budget`). Hebt das Budget bei Bedarf an und nennt es in der Kopfzeile.
#[allow(clippy::too_many_arguments)]
fn pack_text_list(
    ctx: &Ctx,
    items: &[(String, Option<String>)],
    offset: usize,
    total: usize,
    requested_budget: u32,
    min_budget: u32,
    header_fn: impl Fn(usize, u32, bool) -> String,
    more_fn: impl Fn(usize) -> CmdLine,
) -> String {
    let (mut budget, mut raised) = effective(requested_budget, min_budget);

    let render = |shown: usize, first_detail_override: Option<Option<&str>>, b_val: u32, b_raised: bool| -> (String, u32) {
        let mut out = Vec::new();
        let mut buf = Buf::new(&mut out, ctx.color);
        buf.bold(&header_fn(shown, b_val, b_raised));
        for (i, (head, detail)) in items.iter().take(shown).enumerate() {
            buf.bold(head);
            let det = if i == 0 {
                match first_detail_override {
                    Some(ov) => ov,
                    None => detail.as_deref(),
                }
            } else {
                detail.as_deref()
            };
            if let Some(d) = det
                && !d.is_empty()
            {
                buf.line(d);
            }
        }
        let next = offset.saturating_add(shown);
        if next < total {
            for l in more_fn(next).lines("more") {
                buf.dim(&l);
            }
        }
        let used = buf.used;
        let s = String::from_utf8(out).expect("utf8");
        (s, used)
    };

    if items.is_empty() {
        let (mut s, used) = render(0, None, budget, raised);
        if used > budget {
            let (_, need) = render(0, None, 999_999, true);
            let final_b = need.max(budget);
            let (s2, used2) = render(0, None, final_b, true);
            s = if used2 > final_b { render(0, None, used2, true).0 } else { s2 };
        }
        return s;
    }

    // Passen alle Elemente ohne `more:` bereits ins Budget, direkt zurückgeben.
    if offset.saturating_add(items.len()) >= total {
        let (s_all, used_all) = render(items.len(), None, budget, raised);
        if used_all <= budget {
            return s_all;
        }
    }

    let worst_hdr = cost(&clean(&header_fn(items.len(), 999_999, true)));
    let worst_more = if offset.saturating_add(1) < total { more_fn(total).cost("more") } else { 0 };
    let fixed = worst_hdr.saturating_add(worst_more);

    let mut shown = 0usize;
    let mut used_est = fixed;
    let mut first_detail_override: Option<Option<String>> = None;
    const MIN_DETAIL_CHARS: usize = 32;

    for (i, (head, detail)) in items.iter().enumerate() {
        let hc = cost(&clean(head));
        let dc = detail.as_deref().filter(|d| !d.is_empty()).map(|d| cost(&clean(d))).unwrap_or(0);
        let item_cost = hc.saturating_add(dc);
        if used_est.saturating_add(item_cost) <= budget {
            used_est = used_est.saturating_add(item_cost);
            shown += 1;
        } else if i == 0 {
            if let Some(d) = detail.as_deref().filter(|d| !d.is_empty()) {
                let room = budget.saturating_sub(fixed).saturating_sub(hc);
                let max_c = if room >= 6 { chars_for(room).max(MIN_DETAIL_CHARS) } else { MIN_DETAIL_CHARS };
                first_detail_override = Some(Some(fit(d, max_c)));
            }
            shown = 1;
            break;
        } else {
            break;
        }
    }

    let ov_ref = first_detail_override.as_ref().map(|o| o.as_deref());
    let (mut s, used) = render(shown, ov_ref, budget, raised);
    if used > budget {
        let (_, need) = render(shown, ov_ref, 999_999, true);
        budget = need.max(budget);
        raised = true;
        let (s2, used2) = render(shown, ov_ref, budget, raised);
        s = if used2 > budget { render(shown, ov_ref, used2, true).0 } else { s2 };
    }
    s
}

/// Packt eine budgetierte JSON-Liste (`json_lines`, strikt ASCII) mittels Binärsuche.
fn pack_json_list(
    page_len: usize,
    requested_budget: u32,
    min_budget: u32,
    render: impl Fn(usize, u32, bool) -> String,
) -> String {
    let (budget, raised) = effective(requested_budget, min_budget);
    let min_n = page_len.min(1);
    let n = largest_fitting(min_n, page_len, |k| text_cost(&render(k, budget, raised)) <= budget);
    let mut s = render(n, budget, raised);
    if text_cost(&s) > budget {
        let need = text_cost(&render(n, 999_999, true)).max(budget);
        s = render(n, need, true);
        if text_cost(&s) > need {
            let need2 = text_cost(&s);
            s = render(n, need2, true);
        }
    }
    s
}

fn range_label(offset: usize, shown: usize) -> String {
    if shown == 0 { "0".to_string() } else { format!("{}-{}", offset + 1, offset + shown) }
}

fn detail_bc_ctx(breadcrumb: &str, context: &str) -> Option<String> {
    let bc = breadcrumb.trim();
    let cx = context.trim();
    match (bc.is_empty(), cx.is_empty()) {
        (true, true) => None,
        (false, true) => Some(format!("  {}", truncate_chars(bc, 120))),
        (true, false) => Some(format!("  {}", truncate_chars(cx, 180))),
        (false, false) => Some(format!("  {} | {}", truncate_chars(bc, 70), truncate_chars(cx, 140))),
    }
}

// ---------------- links ----------------

pub(crate) fn links(ctx: &Ctx, v: &Vault, a: &LinksArgs) -> TextRes {
    if a.depth < 1 || a.depth > 3 {
        return Err(Error::Usage {
            message: format!("--depth muss zwischen 1 und 3 liegen (erhalten: {})", a.depth),
            hint: Some("--depth 1 | 2 | 3".into()),
        });
    }
    let path = v.resolve(&a.note)?;
    let addr = path.without_ext().to_string();
    let dir = match (a.incoming, a.outgoing) {
        (true, false) => LinkDir::In,
        (false, true) => LinkDir::Out,
        _ => LinkDir::Both,
    };

    let more_cmd = |next: usize| -> CmdLine {
        let mut c = CmdLine::new(ctx, "links");
        c.positional(&addr);
        if a.incoming && !a.outgoing {
            c.flag("--in");
        } else if a.outgoing && !a.incoming {
            c.flag("--out");
        }
        if a.depth != 1 {
            c.opt("--depth", &a.depth.to_string());
        }
        if a.dead {
            c.flag("--dead");
        }
        if a.unlinked {
            c.flag("--unlinked");
        }
        if a.budget != crate::LINKS_BUDGET {
            c.opt("--budget", &a.budget.to_string());
        }
        c.opt("--offset", &next.to_string());
        c
    };

    if a.dead || a.unlinked {
        let dead = if a.dead { v.dead_links_for_note(&path)? } else { Vec::new() };
        let unlinked = if a.unlinked { v.unlinked_mentions(Some(&path), None)? } else { Vec::new() };
        let total = dead.len() + unlinked.len();
        let code = if total == 0 { exit::NOT_FOUND } else { exit::OK };
        let offset = a.offset.min(total);
        let page_len = total.saturating_sub(offset);
        let mode_label = match (a.dead, a.unlinked) {
            (true, true) => "dead+unlinked",
            (true, false) => "dead",
            (false, true) => "unlinked",
            (false, false) => unreachable!(),
        };

        if ctx.mode == Mode::Paths {
            let d_start = offset.min(dead.len());
            let u_start = offset.saturating_sub(dead.len()).min(unlinked.len());
            let mut paths: Vec<&str> = Vec::new();
            for dl in &dead[d_start..] {
                if let LinkStatus::Ok(p) = &dl.status {
                    paths.push(p.as_str());
                } else {
                    paths.push(dl.source.as_str());
                }
            }
            for u in &unlinked[u_start..] {
                paths.push(u.source_path.as_str());
            }
            return Ok((emit_paths_budgeted(paths, Some(a.budget), MIN_LIST_CMD), code));
        }

        if ctx.mode == Mode::Jsonl {
            #[derive(Serialize)]
            #[serde(tag = "kind", rename_all = "lowercase")]
            enum Row<'a> {
                Dead(&'a DeadLinkInfo),
                Unlinked(&'a UnlinkedMention),
            }
            let d_start = offset.min(dead.len());
            let u_start = offset.saturating_sub(dead.len()).min(unlinked.len());
            let mut rows: Vec<Row> = Vec::new();
            for dl in &dead[d_start..] {
                rows.push(Row::Dead(dl));
            }
            for u in &unlinked[u_start..] {
                rows.push(Row::Unlinked(u));
            }
            return Ok((emit_jsonl_budgeted(&rows, Some(a.budget), MIN_LIST_CMD), code));
        }

        if ctx.mode.is_json_obj() {
            #[derive(Serialize)]
            struct J<'a> {
                note: &'a str,
                mode: &'a str,
                total: usize,
                offset: usize,
                shown: usize,
                budget: u32,
                budget_raised: bool,
                more: Option<String>,
                #[serde(skip_serializing_if = "Option::is_none")]
                dead: Option<&'a [DeadLinkInfo]>,
                #[serde(skip_serializing_if = "Option::is_none")]
                unlinked: Option<&'a [UnlinkedMention]>,
            }
            let s = pack_json_list(page_len, a.budget, MIN_LIST_CMD, |n, budget, raised| {
                let d_start = offset.min(dead.len());
                let d_take = dead.len().saturating_sub(d_start).min(n);
                let u_start = offset.saturating_sub(dead.len()).min(unlinked.len());
                let u_take = n.saturating_sub(d_take).min(unlinked.len().saturating_sub(u_start));
                let next = offset + n;
                let more = (next < total).then(|| more_cmd(next).as_str().to_string());
                json_lines_for(
                    ctx.mode,
                    &J {
                        note: &addr,
                        mode: mode_label,
                        total,
                        offset,
                        shown: n,
                        budget,
                        budget_raised: raised,
                        more,
                        dead: a.dead.then(|| &dead[d_start..d_start + d_take]),
                        unlinked: a.unlinked.then(|| &unlinked[u_start..u_start + u_take]),
                    },
                )
            });
            return Ok((s, code));
        }

        let mut rows: Vec<(String, Option<String>)> = Vec::with_capacity(page_len);
        let d_start = offset.min(dead.len());
        for (idx, dl) in dead[d_start..].iter().enumerate() {
            let rank = offset + idx + 1;
            let kind_tag = match &dl.status {
                LinkStatus::Dead => "dead",
                LinkStatus::Ambiguous(_) => "ambiguous",
                LinkStatus::Ok(_) => "dead-heading",
            };
            let mut h = format!("{rank} {kind_tag} L{} {}", dl.line, dl.target);
            if let Some(hd) = &dl.heading {
                h.push_str(&format!("#{hd}"));
            }
            if let Some(al) = &dl.alias {
                h.push_str(&format!(" |{}", truncate_chars(al, 60)));
            }
            if let LinkStatus::Ambiguous(cands) = &dl.status {
                let cs: Vec<&str> = cands.iter().take(4).map(|p| p.without_ext()).collect();
                h.push_str(&format!(" [{}]", cs.join(", ")));
            }
            if dl.syntax == LinkSyntax::Markdown {
                h.push_str(" [md]");
            }
            rows.push((h, detail_bc_ctx(&dl.breadcrumb, &dl.context)));
        }
        let u_start = offset.saturating_sub(dead.len()).min(unlinked.len());
        for m in &unlinked[u_start..] {
            let rank = offset + rows.len() + 1;
            let h = format!(
                "{rank} unlinked {} L{} match={}",
                m.source_path.without_ext(),
                m.line,
                quote_arg(&m.matched_text)
            );
            let det = (!m.context.trim().is_empty()).then(|| format!("  {}", truncate_chars(m.context.trim(), 180)));
            rows.push((h, det));
        }

        let s = pack_text_list(
            ctx,
            &rows,
            offset,
            total,
            a.budget,
            MIN_LIST_CMD,
            |shown, budget, raised| {
                format!(
                    "links {addr} mode={mode_label} hits={}/{total}{}",
                    range_label(offset, shown),
                    budget_note(budget, raised)
                )
            },
            more_cmd,
        );
        return Ok((s, code));
    }

    let ego = v.ego_graph(&path, a.depth, dir)?;
    let total = ego.hops.len();
    let code = if total == 0 { exit::NOT_FOUND } else { exit::OK };
    let offset = a.offset.min(total);
    let page = &ego.hops[offset..];

    if ctx.mode == Mode::Paths {
        return Ok((emit_paths_budgeted(page.iter().map(|h| h.node.path.as_str()), Some(a.budget), MIN_LIST_CMD), code));
    }
    if ctx.mode == Mode::Jsonl {
        return Ok((emit_jsonl_budgeted(page, Some(a.budget), MIN_LIST_CMD), code));
    }
    if ctx.mode.is_json_obj() {
        #[derive(Serialize)]
        struct J<'a> {
            note: &'a str,
            mode: &'static str,
            direction: LinkDir,
            depth: u8,
            total: usize,
            offset: usize,
            shown: usize,
            budget: u32,
            budget_raised: bool,
            more: Option<String>,
            hops: &'a [EgoHop],
        }
        let s = pack_json_list(page.len(), a.budget, MIN_LIST_CMD, |n, budget, raised| {
            let next = offset + n;
            let more = (next < total).then(|| more_cmd(next).as_str().to_string());
            json_lines_for(
                ctx.mode,
                &J {
                    note: &addr,
                    mode: "ego",
                    direction: ego.direction,
                    depth: ego.depth,
                    total,
                    offset,
                    shown: n,
                    budget,
                    budget_raised: raised,
                    more,
                    hops: &page[..n],
                },
            )
        });
        return Ok((s, code));
    }

    let rows: Vec<(String, Option<String>)> = page
        .iter()
        .enumerate()
        .map(|(i, hop)| {
            let rank = offset + i + 1;
            let mut h = format!("{rank} d{} {} {} L{}", hop.distance, hop.direction, hop.node.path.without_ext(), hop.line);
            if hop.distance > 1 {
                h.push_str(&format!(" via {}", hop.from.without_ext()));
            }
            if let Some(hd) = &hop.heading {
                h.push_str(&format!(" #{hd}"));
                if !hop.heading_ok {
                    h.push_str("[DEAD-HEADING]");
                }
            }
            if let Some(al) = &hop.alias {
                h.push_str(&format!(" |{}", truncate_chars(al, 60)));
            }
            if hop.syntax == LinkSyntax::Markdown {
                h.push_str(" [md]");
            }
            if hop.node.status == Some(NoteStatus::Superseded) {
                h.push_str(" [SUPERSEDED]");
            } else if hop.node.flagged_stale.is_some() {
                h.push_str(" [FLAGGED-STALE]");
            }
            (h, detail_bc_ctx(&hop.breadcrumb, &hop.context))
        })
        .collect();

    let s = pack_text_list(
        ctx,
        &rows,
        offset,
        total,
        a.budget,
        MIN_LIST_CMD,
        |shown, budget, raised| {
            format!(
                "links {addr} dir={} depth={} hits={}/{total}{}",
                ego.direction,
                ego.depth,
                range_label(offset, shown),
                budget_note(budget, raised)
            )
        },
        more_cmd,
    );
    Ok((s, code))
}

// ---------------- graph ----------------

pub(crate) fn graph(ctx: &Ctx, v: &Vault, a: &GraphArgs) -> TextRes {
    if a.limit == 0 {
        return Err(Error::Usage {
            message: "--limit muss mindestens 1 sein".into(),
            hint: Some(format!("--limit {} (Standard)", crate::GRAPH_LIMIT)),
        });
    }

    // Modus 1: Kürzester Pfad (`--path A B`)
    if let Some(pair) = &a.path {
        let src = v.resolve(&pair[0])?;
        let dst = v.resolve(&pair[1])?;
        let src_addr = src.without_ext().to_string();
        let dst_addr = dst.without_ext().to_string();
        let Some(nodes) = v.shortest_path(&src, &dst, a.undirected)? else {
            let suggestion = if a.undirected {
                "beide Notizen liegen in getrennten Komponenten".to_string()
            } else {
                format!("mit `wb graph --path {} {} --undirected` Rückwärtslinks prüfen", shell_word(&src_addr).0, shell_word(&dst_addr).0)
            };
            return Err(Error::NotFound {
                what: "Pfad",
                query: format!("{src_addr} -> {dst_addr}"),
                suggestions: vec![suggestion],
            });
        };
        let total = nodes.len();
        let hops = total.saturating_sub(1);
        let offset = a.offset.min(total);
        let page = &nodes[offset..offset.saturating_add(a.limit).min(total)];
        let more_cmd = |next: usize| -> CmdLine {
            let mut c = CmdLine::new(ctx, "graph");
            c.flag("--path").arg(&src_addr).arg(&dst_addr);
            if a.undirected {
                c.flag("--undirected");
            }
            if a.limit != crate::GRAPH_LIMIT {
                c.opt("--limit", &a.limit.to_string());
            }
            if a.budget != crate::GRAPH_BUDGET {
                c.opt("--budget", &a.budget.to_string());
            }
            c.opt("--offset", &next.to_string());
            c
        };
        if ctx.mode == Mode::Paths {
            return Ok((emit_paths_budgeted(page.iter().map(|n| n.path.as_str()), Some(a.budget), MIN_LIST_CMD), exit::OK));
        }
        if ctx.mode == Mode::Jsonl {
            return Ok((emit_jsonl_budgeted(page, Some(a.budget), MIN_LIST_CMD), exit::OK));
        }
        if ctx.mode.is_json_obj() {
            #[derive(Serialize)]
            struct J<'a> {
                mode: &'static str,
                from: &'a str,
                to: &'a str,
                undirected: bool,
                hops: usize,
                total: usize,
                offset: usize,
                shown: usize,
                budget: u32,
                budget_raised: bool,
                more: Option<String>,
                nodes: &'a [GraphNode],
            }
            let s = pack_json_list(page.len(), a.budget, MIN_LIST_CMD, |n, budget, raised| {
                let next = offset + n;
                let more = (next < total).then(|| more_cmd(next).as_str().to_string());
                json_lines_for(
                    ctx.mode,
                    &J {
                        mode: "path",
                        from: &src_addr,
                        to: &dst_addr,
                        undirected: a.undirected,
                        hops,
                        total,
                        offset,
                        shown: n,
                        budget,
                        budget_raised: raised,
                        more,
                        nodes: &page[..n],
                    },
                )
            });
            return Ok((s, exit::OK));
        }
        let rows: Vec<(String, Option<String>)> = page
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let step = offset + i;
                let mut h = format!("{step} {} {}", n.path.without_ext(), n.note_type);
                if let Some(p) = &n.project {
                    h.push_str(&format!(" project={p}"));
                }
                if let Some(st) = n.status {
                    h.push_str(&format!(" status={st}"));
                }
                if n.flagged_stale.is_some() && n.status != Some(NoteStatus::Superseded) {
                    h.push_str(" [FLAGGED-STALE]");
                }
                (h, None)
            })
            .collect();
        let dir_label = if a.undirected { "undirected" } else { "directed" };
        let s = pack_text_list(
            ctx,
            &rows,
            offset,
            total,
            a.budget,
            MIN_LIST_CMD,
            |shown, budget, raised| {
                format!(
                    "graph path {src_addr} -> {dst_addr} hops={hops} mode={dir_label} nodes={}/{total}{}",
                    range_label(offset, shown),
                    budget_note(budget, raised)
                )
            },
            more_cmd,
        );
        return Ok((s, exit::OK));
    }

    let resolved_project = match &a.project {
        Some(p) => Some(v.resolve_project(p)?),
        None => None,
    };

    // Modus 2: Inseln (`--islands`)
    if a.islands {
        let components = v.islands(resolved_project.as_deref())?;
        let total = components.len();
        let total_nodes: usize = components.iter().map(|c| c.nodes.len()).sum();
        let code = if total == 0 { exit::NOT_FOUND } else { exit::OK };
        let offset = a.offset.min(total);
        let page = &components[offset..offset.saturating_add(a.limit).min(total)];
        let more_cmd = |next: usize| -> CmdLine {
            let mut c = CmdLine::new(ctx, "graph");
            c.flag("--islands");
            if let Some(p) = &resolved_project {
                c.opt("-p", p);
            }
            if a.limit != crate::GRAPH_LIMIT {
                c.opt("--limit", &a.limit.to_string());
            }
            if a.budget != crate::GRAPH_BUDGET {
                c.opt("--budget", &a.budget.to_string());
            }
            c.opt("--offset", &next.to_string());
            c
        };
        if ctx.mode == Mode::Paths {
            return Ok((
                emit_paths_budgeted(page.iter().flat_map(|c| c.nodes.iter().map(|n| n.path.as_str())), Some(a.budget), MIN_LIST_CMD),
                code,
            ));
        }
        if ctx.mode == Mode::Jsonl {
            return Ok((emit_jsonl_budgeted(page, Some(a.budget), MIN_LIST_CMD), code));
        }
        if ctx.mode.is_json_obj() {
            #[derive(Serialize)]
            struct J<'a> {
                mode: &'static str,
                #[serde(skip_serializing_if = "Option::is_none")]
                project: Option<&'a str>,
                total: usize,
                total_nodes: usize,
                offset: usize,
                shown: usize,
                budget: u32,
                budget_raised: bool,
                more: Option<String>,
                components: &'a [IslandComponent],
            }
            let s = pack_json_list(page.len(), a.budget, MIN_LIST_CMD, |n, budget, raised| {
                let next = offset + n;
                let more = (next < total).then(|| more_cmd(next).as_str().to_string());
                json_lines_for(
                    ctx.mode,
                    &J {
                        mode: "islands",
                        project: resolved_project.as_deref(),
                        total,
                        total_nodes,
                        offset,
                        shown: n,
                        budget,
                        budget_raised: raised,
                        more,
                        components: &page[..n],
                    },
                )
            });
            return Ok((s, code));
        }
        let rows: Vec<(String, Option<String>)> = page
            .iter()
            .enumerate()
            .map(|(i, comp)| {
                let rank = offset + i + 1;
                let cyc = if comp.has_cycle { " [CYCLE]" } else { "" };
                let preview: Vec<&str> = comp.nodes.iter().take(4).map(|n| n.path.without_ext()).collect();
                let extra = comp.nodes.len().saturating_sub(preview.len());
                let suffix = if extra > 0 { format!(" (+{extra} weitere)") } else { String::new() };
                let head = format!(
                    "{rank} size={} edges={}{cyc} {}{suffix}",
                    comp.nodes.len(),
                    comp.internal_edges,
                    preview.join(", ")
                );
                (head, None)
            })
            .collect();
        let proj_part = resolved_project.as_deref().map(|p| format!(" project={p}")).unwrap_or_default();
        let s = pack_text_list(
            ctx,
            &rows,
            offset,
            total,
            a.budget,
            MIN_LIST_CMD,
            |shown, budget, raised| {
                format!(
                    "graph islands{proj_part} components={}/{total} nodes={total_nodes}{}",
                    range_label(offset, shown),
                    budget_note(budget, raised)
                )
            },
            more_cmd,
        );
        return Ok((s, code));
    }

    // Modus 3: Hubs & Brücken (Standard oder `--hubs`)
    let g = v.note_graph()?;
    let graph_nodes = g.graph().node_indices().filter(|&i| g.graph()[i].note_type != NoteType::Journal).count();
    let graph_edges = g.edge_count();
    let entries = g.pagerank(resolved_project.as_deref(), DEFAULT_PAGERANK_DAMPING, DEFAULT_PAGERANK_ITERS);
    let total = entries.len();
    let code = if total == 0 { exit::NOT_FOUND } else { exit::OK };
    let offset = a.offset.min(total);
    let page = &entries[offset..offset.saturating_add(a.limit).min(total)];
    let more_cmd = |next: usize| -> CmdLine {
        let mut c = CmdLine::new(ctx, "graph");
        if a.hubs {
            c.flag("--hubs");
        }
        if let Some(p) = &resolved_project {
            c.opt("-p", p);
        }
        if a.limit != crate::GRAPH_LIMIT {
            c.opt("--limit", &a.limit.to_string());
        }
        if a.budget != crate::GRAPH_BUDGET {
            c.opt("--budget", &a.budget.to_string());
        }
        c.opt("--offset", &next.to_string());
        c
    };
    if ctx.mode == Mode::Paths {
        return Ok((emit_paths_budgeted(page.iter().map(|e| e.node.path.as_str()), Some(a.budget), MIN_LIST_CMD), code));
    }
    if ctx.mode == Mode::Jsonl {
        return Ok((emit_jsonl_budgeted(page, Some(a.budget), MIN_LIST_CMD), code));
    }
    if ctx.mode.is_json_obj() {
        #[derive(Serialize)]
        struct J<'a> {
            mode: &'static str,
            #[serde(skip_serializing_if = "Option::is_none")]
            project: Option<&'a str>,
            nodes: usize,
            edges: usize,
            total: usize,
            offset: usize,
            shown: usize,
            budget: u32,
            budget_raised: bool,
            more: Option<String>,
            hubs: &'a [RankEntry],
        }
        let s = pack_json_list(page.len(), a.budget, MIN_LIST_CMD, |n, budget, raised| {
            let next = offset + n;
            let more = (next < total).then(|| more_cmd(next).as_str().to_string());
            json_lines_for(
                ctx.mode,
                &J {
                    mode: "hubs",
                    project: resolved_project.as_deref(),
                    nodes: graph_nodes,
                    edges: graph_edges,
                    total,
                    offset,
                    shown: n,
                    budget,
                    budget_raised: raised,
                    more,
                    hubs: &page[..n],
                },
            )
        });
        return Ok((s, code));
    }

    let rows: Vec<(String, Option<String>)> = page
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let rank = offset + i + 1;
            let mut h = format!(
                "{rank} {} score={:.4} in={} out={}",
                e.node.path.without_ext(),
                e.score,
                e.in_degree,
                e.out_degree
            );
            if e.bridge_score > 0.0 {
                h.push_str(&format!(
                    " bridge={:.4} cross={} ({})",
                    e.bridge_score,
                    e.cross_project_links,
                    e.bridged_projects.join(",")
                ));
            }
            if e.node.status == Some(NoteStatus::Superseded) {
                h.push_str(" [SUPERSEDED]");
            } else if e.node.flagged_stale.is_some() {
                h.push_str(" [FLAGGED-STALE]");
            }
            (h, None)
        })
        .collect();
    let proj_part = resolved_project.as_deref().map(|p| format!(" project={p}")).unwrap_or_default();
    let s = pack_text_list(
        ctx,
        &rows,
        offset,
        total,
        a.budget,
        MIN_LIST_CMD,
        |shown, budget, raised| {
            format!(
                "graph hubs{proj_part} nodes={graph_nodes} edges={graph_edges} hits={}/{total}{}",
                range_label(offset, shown),
                budget_note(budget, raised)
            )
        },
        more_cmd,
    );
    Ok((s, code))
}

// ---------------- related ----------------

pub(crate) fn related(ctx: &Ctx, v: &Vault, a: &RelatedArgs) -> TextRes {
    if a.limit == 0 {
        return Err(Error::Usage {
            message: "--limit muss mindestens 1 sein".into(),
            hint: Some(format!("--limit {} (Standard)", crate::RELATED_LIMIT)),
        });
    }
    let path = v.resolve(&a.note)?;
    let addr = path.without_ext().to_string();
    let all = v.related_notes(&path, usize::MAX)?;
    let total = all.len();
    let code = if total == 0 { exit::NOT_FOUND } else { exit::OK };
    let offset = a.offset.min(total);
    let page = &all[offset..offset.saturating_add(a.limit).min(total)];

    let more_cmd = |next: usize| -> CmdLine {
        let mut c = CmdLine::new(ctx, "related");
        c.positional(&addr);
        if a.limit != crate::RELATED_LIMIT {
            c.opt("--limit", &a.limit.to_string());
        }
        if a.budget != crate::RELATED_BUDGET {
            c.opt("--budget", &a.budget.to_string());
        }
        c.opt("--offset", &next.to_string());
        c
    };

    if ctx.mode == Mode::Paths {
        return Ok((emit_paths_budgeted(page.iter().map(|h| h.node.path.as_str()), Some(a.budget), MIN_LIST_CMD), code));
    }
    if ctx.mode == Mode::Jsonl {
        return Ok((emit_jsonl_budgeted(page, Some(a.budget), MIN_LIST_CMD), code));
    }
    if ctx.mode.is_json_obj() {
        #[derive(Serialize)]
        struct J<'a> {
            note: &'a str,
            total: usize,
            offset: usize,
            shown: usize,
            budget: u32,
            budget_raised: bool,
            more: Option<String>,
            hits: &'a [RelatedHit],
        }
        let s = pack_json_list(page.len(), a.budget, MIN_LIST_CMD, |n, budget, raised| {
            let next = offset + n;
            let more = (next < total).then(|| more_cmd(next).as_str().to_string());
            json_lines_for(
                ctx.mode,
                &J {
                    note: &addr,
                    total,
                    offset,
                    shown: n,
                    budget,
                    budget_raised: raised,
                    more,
                    hits: &page[..n],
                },
            )
        });
        return Ok((s, code));
    }

    let rows: Vec<(String, Option<String>)> = page
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let rank = offset + i + 1;
            let mut head = format!(
                "{rank} {} score={:.3} (term={:.2} link={:.2} hop={:.2}) {}",
                h.node.path.without_ext(),
                h.score,
                h.term_score,
                h.link_score,
                h.hop_score,
                h.node.note_type
            );
            if h.node.status == Some(NoteStatus::Superseded) {
                head.push_str(" [SUPERSEDED]");
            } else if h.node.flagged_stale.is_some() {
                head.push_str(" [FLAGGED-STALE]");
            }
            let mut parts = Vec::new();
            if !h.shared_terms.is_empty() {
                let ts: Vec<&str> = h.shared_terms.iter().take(6).map(String::as_str).collect();
                parts.push(format!("terms: {}", ts.join(", ")));
            }
            if !h.shared_links.is_empty() {
                let ls: Vec<&str> = h.shared_links.iter().take(4).map(|p| p.without_ext()).collect();
                parts.push(format!("links: {}", ls.join(", ")));
            }
            let det = (!parts.is_empty()).then(|| format!("  {}", truncate_chars(&parts.join(" | "), 180)));
            (head, det)
        })
        .collect();

    let s = pack_text_list(
        ctx,
        &rows,
        offset,
        total,
        a.budget,
        MIN_LIST_CMD,
        |shown, budget, raised| {
            format!(
                "related {addr} hits={}/{total}{}",
                range_label(offset, shown),
                budget_note(budget, raised)
            )
        },
        more_cmd,
    );
    Ok((s, code))
}

// ---------------- recent (alias: journal) ----------------

pub(crate) fn recent(ctx: &Ctx, v: &Vault, a: &RecentArgs) -> TextRes {
    if a.limit == 0 {
        return Err(Error::Usage {
            message: "--limit muss mindestens 1 sein".into(),
            hint: Some(format!("--limit {} (Standard)", crate::RECENT_LIMIT)),
        });
    }
    let today = local_today();
    let since = match &a.since {
        Some(s) => Some(parse_date_or_relative(s, &today)?),
        None => None,
    };
    let until = match &a.until {
        Some(u) => Some(parse_date_or_relative(u, &today)?),
        None => None,
    };
    let r = v.recent_activity(&RecentFilter {
        since: since.clone(),
        until: until.clone(),
        project: a.project.clone(),
        journal_only: a.journal_only,
        notes_only: a.notes_only,
        query: a.query.clone(),
        offset: a.offset,
        limit: a.limit,
    })?;
    let total = r.total;
    let offset = r.offset;
    let code = if total == 0 { exit::NOT_FOUND } else { exit::OK };

    let more_cmd = |next: usize| -> CmdLine {
        let mut c = CmdLine::new(ctx, "recent");
        if let Some(s) = &a.since {
            c.opt("--since", s);
        }
        if let Some(u) = &a.until {
            c.opt("--until", u);
        }
        if let Some(p) = &a.project {
            c.opt("-p", p);
        }
        if a.journal_only {
            c.flag("--journal-only");
        }
        if a.notes_only {
            c.flag("--notes-only");
        }
        if let Some(q) = &a.query {
            c.opt("--q", q);
        }
        if a.limit != crate::RECENT_LIMIT {
            c.opt("--limit", &a.limit.to_string());
        }
        if a.budget != crate::RECENT_BUDGET {
            c.opt("--budget", &a.budget.to_string());
        }
        c.opt("--offset", &next.to_string());
        c
    };

    if ctx.mode == Mode::Paths {
        return Ok((emit_paths_budgeted(r.items.iter().map(|it| it.path.as_str()), Some(a.budget), MIN_LIST_CMD), code));
    }
    if ctx.mode == Mode::Jsonl {
        return Ok((emit_jsonl_budgeted(&r.items, Some(a.budget), MIN_LIST_CMD), code));
    }
    if ctx.mode.is_json_obj() {
        #[derive(Serialize)]
        struct J<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            since: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            until: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            project: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            query: Option<&'a str>,
            total: usize,
            offset: usize,
            shown: usize,
            budget: u32,
            budget_raised: bool,
            more: Option<String>,
            items: &'a [RecentItem],
        }
        let s = pack_json_list(r.items.len(), a.budget, MIN_LIST_CMD, |n, budget, raised| {
            let next = offset + n;
            let more = (next < total).then(|| more_cmd(next).as_str().to_string());
            json_lines_for(
                ctx.mode,
                &J {
                    since: since.as_deref(),
                    until: until.as_deref(),
                    project: a.project.as_deref(),
                    query: a.query.as_deref(),
                    total,
                    offset,
                    shown: n,
                    budget,
                    budget_raised: raised,
                    more,
                    items: &r.items[..n],
                },
            )
        });
        return Ok((s, code));
    }

    let rows: Vec<(String, Option<String>)> = r
        .items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let rank = offset + i + 1;
            match item.kind {
                RecentItemKind::Journal => {
                    let tm = item.time.as_deref().map(|t| format!(" {t}")).unwrap_or_default();
                    let proj = item.project.as_deref().map(|p| format!(" [{p}]")).unwrap_or_default();
                    let head = format!("{rank} {}{tm} journal {} L{}{proj}", item.date, item.address, item.line);
                    let plain = wb_core::markdown::plain_inline(&item.text);
                    let det = (!plain.is_empty()).then(|| format!("  {}", truncate_chars(&plain, 180)));
                    (head, det)
                }
                RecentItemKind::Note => {
                    let nt = item.note_type.map(|t| t.as_str()).unwrap_or("other");
                    let mut head = format!("{rank} {} note {} {nt} ~{}t", item.date, item.address, item.tokens);
                    if let Some(st) = item.status {
                        head.push_str(&format!(" status={st}"));
                    }
                    if item.status == Some(NoteStatus::Superseded) {
                        head.push_str(" [SUPERSEDED]");
                    } else if item.flagged_stale.is_some() {
                        head.push_str(" [FLAGGED-STALE]");
                    }
                    let det = (!item.text.trim().is_empty()).then(|| format!("  {}", truncate_chars(item.text.trim(), 180)));
                    (head, det)
                }
            }
        })
        .collect();

    let s = pack_text_list(
        ctx,
        &rows,
        offset,
        total,
        a.budget,
        MIN_LIST_CMD,
        |shown, budget, raised| {
            let mut hdr = String::from("recent");
            if let Some(p) = &a.project {
                hdr.push_str(&format!(" project={p}"));
            }
            if let Some(d) = &since {
                hdr.push_str(&format!(" since={d}"));
            }
            if let Some(d) = &until {
                hdr.push_str(&format!(" until={d}"));
            }
            if a.journal_only {
                hdr.push_str(" only=journal");
            } else if a.notes_only {
                hdr.push_str(" only=notes");
            }
            if let Some(q) = &a.query {
                hdr.push_str(&format!(" q={}", quote_arg(q)));
            }
            hdr.push_str(&format!(" hits={}/{total}{}", range_label(offset, shown), budget_note(budget, raised)));
            hdr
        },
        more_cmd,
    );
    Ok((s, code))
}

// ---------------- list (alias: ls) ----------------

pub(crate) fn list(ctx: &Ctx, v: &Vault, a: &ListArgs) -> TextRes {
    if a.limit == 0 {
        return Err(Error::Usage {
            message: "--limit muss mindestens 1 sein".into(),
            hint: Some(format!("--limit {} (Standard)", crate::LIST_LIMIT)),
        });
    }
    let note_type = match &a.note_type {
        None => None,
        Some(t) => Some(NoteType::parse(t).ok_or_else(|| Error::Usage {
            message: format!("unbekannte Notizart: {t}"),
            hint: Some("overview | topic | source | journal | other".into()),
        })?),
    };
    let status = match &a.status {
        None => None,
        Some(s) => Some(NoteStatus::parse(s).ok_or_else(|| Error::Usage {
            message: format!("unbekannter status: {s}"),
            hint: Some("active | paused | done | superseded".into()),
        })?),
    };
    let sort = NoteSort::parse(&a.sort).ok_or_else(|| Error::Usage {
        message: format!("unbekannte Sortierung: {}", a.sort),
        hint: Some("path | updated | checked | tokens".into()),
    })?;
    let r = v.list_notes(&ListFilter {
        project: a.project.clone(),
        note_type,
        status,
        tags: a.tags.clone(),
        stale: a.stale,
        flagged: a.flagged,
        today: Some(local_today()),
        stale_days: None,
        sort,
        offset: a.offset,
        limit: a.limit,
    })?;
    let total = r.total;
    let offset = r.offset;
    let code = if total == 0 { exit::NOT_FOUND } else { exit::OK };

    let more_cmd = |next: usize| -> CmdLine {
        let mut c = CmdLine::new(ctx, "list");
        if let Some(p) = &a.project {
            c.opt("-p", p);
        }
        if let Some(t) = &a.note_type {
            c.opt("-t", t);
        }
        if let Some(s) = &a.status {
            c.opt("-s", s);
        }
        for tag in &a.tags {
            c.opt("--tag", tag);
        }
        if a.stale {
            c.flag("--stale");
        }
        if a.flagged {
            c.flag("--flagged");
        }
        if sort != NoteSort::Path {
            c.opt("--sort", sort.as_str());
        }
        if a.limit != crate::LIST_LIMIT {
            c.opt("--limit", &a.limit.to_string());
        }
        if a.budget != crate::LIST_BUDGET {
            c.opt("--budget", &a.budget.to_string());
        }
        c.opt("--offset", &next.to_string());
        c
    };

    let note_date = |m: &NoteMeta| -> String {
        m.checked_on
            .as_deref()
            .filter(|c| days_from_date(c).is_some())
            .map(str::to_string)
            .unwrap_or_else(|| date_of_secs(m.mtime))
    };

    if ctx.mode == Mode::Paths {
        return Ok((emit_paths_budgeted(r.notes.iter().map(|m| m.path.as_str()), Some(a.budget), MIN_LIST_CMD), code));
    }
    if ctx.mode.is_json_obj() || ctx.mode == Mode::Jsonl {
        #[derive(Serialize)]
        struct JNote<'a> {
            path: &'a NotePath,
            address: &'a str,
            title: &'a str,
            note_type: NoteType,
            #[serde(skip_serializing_if = "Option::is_none")]
            project: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            status: Option<NoteStatus>,
            #[serde(skip_serializing_if = "Option::is_none")]
            checked_on: Option<&'a str>,
            date: String,
            lines: u32,
            tokens: u32,
            links_out: u32,
            links_in: u32,
            #[serde(skip_serializing_if = "<[String]>::is_empty")]
            tags: &'a [String],
            #[serde(skip_serializing_if = "Option::is_none")]
            flagged_stale: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            flagged_reason: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            superseded_by: Option<&'a str>,
        }
        #[derive(Serialize)]
        struct J<'a> {
            sort: NoteSort,
            total: usize,
            offset: usize,
            shown: usize,
            budget: u32,
            budget_raised: bool,
            more: Option<String>,
            notes: Vec<JNote<'a>>,
        }
        fn make_jnote(m: &NoteMeta) -> JNote<'_> {
            let date = m
                .checked_on
                .as_deref()
                .filter(|c| days_from_date(c).is_some())
                .map(str::to_string)
                .unwrap_or_else(|| date_of_secs(m.mtime));
            JNote {
                path: &m.path,
                address: m.path.without_ext(),
                title: &m.title,
                note_type: m.note_type,
                project: m.project.as_deref(),
                status: m.status_kind(),
                checked_on: m.checked_on.as_deref(),
                date,
                lines: m.lines,
                tokens: m.tokens,
                links_out: m.links_out,
                links_in: m.links_in,
                tags: &m.tags,
                flagged_stale: m.flagged_stale.as_deref(),
                flagged_reason: m.flagged_reason.as_deref(),
                superseded_by: m.superseded_by.as_deref(),
            }
        }
        if ctx.mode == Mode::Jsonl {
            let jnotes: Vec<JNote> = r.notes.iter().map(make_jnote).collect();
            return Ok((emit_jsonl_budgeted(&jnotes, Some(a.budget), MIN_LIST_CMD), code));
        }
        let s = pack_json_list(r.notes.len(), a.budget, MIN_LIST_CMD, |n, budget, raised| {
            let next = offset + n;
            let more = (next < total).then(|| more_cmd(next).as_str().to_string());
            let notes: Vec<JNote> = r.notes[..n].iter().map(make_jnote).collect();
            json_lines_for(
                ctx.mode,
                &J {
                    sort,
                    total,
                    offset,
                    shown: n,
                    budget,
                    budget_raised: raised,
                    more,
                    notes,
                },
            )
        });
        return Ok((s, code));
    }

    let rows: Vec<(String, Option<String>)> = r
        .notes
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let rank = offset + i + 1;
            let mut h = format!(
                "{rank} {} {} {} ~{}t links={}/{}",
                m.path.without_ext(),
                m.note_type,
                note_date(m),
                m.tokens,
                m.links_out,
                m.links_in
            );
            if let Some(st) = m.status_kind() {
                h.push_str(&format!(" status={st}"));
            }
            if !m.tags.is_empty() {
                h.push_str(&format!(" tags={}", m.tags.join(",")));
            }
            let is_sup = m.is_superseded() || m.project_status == Some(NoteStatus::Superseded);
            if m.flagged_stale.is_some() && !is_sup {
                h.push_str(" [FLAGGED-STALE]");
            }
            if is_sup {
                h.push_str(" [SUPERSEDED]");
            }
            (h, None)
        })
        .collect();

    let s = pack_text_list(
        ctx,
        &rows,
        offset,
        total,
        a.budget,
        MIN_LIST_CMD,
        |shown, budget, raised| {
            let sum_t: u64 = r.notes.iter().take(shown).map(|m| m.tokens as u64).sum();
            let mut hdr = String::from("list");
            if let Some(p) = &a.project {
                hdr.push_str(&format!(" project={p}"));
            }
            if let Some(t) = note_type {
                hdr.push_str(&format!(" type={t}"));
            }
            if let Some(s) = status {
                hdr.push_str(&format!(" status={s}"));
            }
            if a.stale {
                hdr.push_str(" stale=true");
            }
            if a.flagged {
                hdr.push_str(" flagged=true");
            }
            if sort != NoteSort::Path {
                hdr.push_str(&format!(" sort={sort}"));
            }
            hdr.push_str(&format!(
                " hits={}/{total} ~{sum_t}t{}",
                range_label(offset, shown),
                budget_note(budget, raised)
            ));
            hdr
        },
        more_cmd,
    );
    Ok((s, code))
}

// ---------------- stats (JSON / JSON-UTF8 / JSONL / Paths) ----------------

pub(crate) fn stats(
    out: &mut Vec<u8>,
    ctx: &Ctx,
    v: &Vault,
    a: &StatsArgs,
    sort_kind: Option<StatsSortKind>,
    status_kind: Option<NoteStatus>,
    resolved_project: Option<&str>,
) -> Res {
    let mut ps = v.projects_as_of(Some(&local_today()))?;
    if let Some(proj) = resolved_project {
        ps.retain(|p| p.name.eq_ignore_ascii_case(proj));
    }
    if let Some(st) = status_kind {
        ps.retain(|p| p.status.as_deref().and_then(NoteStatus::parse) == Some(st));
    }
    if a.findings_only {
        ps.retain(|p| !p.findings.is_empty());
    }
    if let Some(sk) = sort_kind {
        match sk {
            StatsSortKind::Activity => ps.sort_by(|a, b| {
                let act = |p: &ProjectInfo| -> u32 { p.activity.iter().rev().take(4).map(|w| w.count).sum() };
                act(b).cmp(&act(a)).then_with(|| b.last_modified.cmp(&a.last_modified)).then_with(|| a.name.cmp(&b.name))
            }),
            StatsSortKind::Size => ps.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name))),
            StatsSortKind::Tokens => ps.sort_by(|a, b| b.tokens.cmp(&a.tokens).then_with(|| a.name.cmp(&b.name))),
            StatsSortKind::Notes => ps.sort_by(|a, b| b.notes.cmp(&a.notes).then_with(|| a.name.cmp(&b.name))),
            StatsSortKind::Age => ps.sort_by(|a, b| a.last_modified.cmp(&b.last_modified).then_with(|| a.name.cmp(&b.name))),
            StatsSortKind::Name => ps.sort_by_key(|a| a.name.to_lowercase()),
            StatsSortKind::Findings => ps.sort_by(|a, b| {
                let fc = |p: &ProjectInfo| -> u32 { p.findings.values().sum() };
                fc(b).cmp(&fc(a)).then_with(|| a.name.cmp(&b.name))
            }),
        }
    }
    if !a.all
        && let Some(lim) = a.limit
    {
        ps.truncate(lim);
    }

    if ctx.mode == Mode::Paths {
        let s = emit_paths_budgeted(
            ps.iter().filter_map(|p| p.overview.as_ref().map(|o| o.as_str())),
            a.budget,
            MIN_LIST_CMD,
        );
        out.extend_from_slice(s.as_bytes());
        return Ok(exit::OK);
    }
    if ctx.mode == Mode::Jsonl {
        let s = emit_jsonl_budgeted(&ps, a.budget, MIN_LIST_CMD);
        out.extend_from_slice(s.as_bytes());
        return Ok(exit::OK);
    }

    // Kompaktes `json_lines_for` (Array mit einem Projekt pro Zeile; strikt ASCII für `--json`,
    // unkodiertes UTF-8 für `--format json-utf8`). Optionales `--budget` kürzt deterministisch.
    let s = if let Some(req) = a.budget {
        let (budget, _) = effective(req, MIN_LIST_CMD);
        let min_n = ps.len().min(1);
        let n = largest_fitting(min_n, ps.len(), |k| text_cost(&json_lines_for(ctx.mode, &ps[..k])) <= budget);
        json_lines_for(ctx.mode, &ps[..n])
    } else {
        json_lines_for(ctx.mode, &ps)
    };
    out.extend_from_slice(s.as_bytes());
    Ok(exit::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_is_portable() {
        assert_eq!(shell_word("Projects/Demo/Messung#Stand"), ("Projects/Demo/Messung#Stand".into(), true));
        assert_eq!(shell_word("Größe neu"), ("'Größe neu'".into(), true));
        assert_eq!(shell_word("Preis $5 `x`"), ("'Preis $5 `x`'".into(), true));
        assert_eq!(shell_word("Peter's Notiz"), ("\"Peter's Notiz\"".into(), true));
        assert_eq!(shell_word("it's $x"), ("'it'\\''s $x'".into(), false));
        assert_eq!(shell_word("-foo").0, "'-foo'");
        assert_eq!(shell_word("").0, "''");
    }

    #[test]
    fn control_chars_are_visible() {
        assert_eq!(clean("a\u{1b}[31mb\u{7}c\td"), "a\u{241b}[31mb\u{2407}c\td");
        assert_eq!(clean("\u{9b}x\u{7f}"), "\u{fffd}x\u{2421}");
        assert_eq!(clean("a\u{202e}b\u{2028}c\u{2029}d\u{200f}"), "a\u{fffd}b\u{2424}c\u{2424}d\u{fffd}");
        assert!(matches!(clean("normal äöü"), Cow::Borrowed(_)));
    }

    #[test]
    fn lines_grammar() {
        let r = parse_lines("8:1201-10,12-,3", 20).unwrap();
        assert_eq!(ranges_spec(&r), "8:1201-10,12-20,3");
        assert!(parse_lines("0-3", 20).is_err());
        assert!(parse_lines("5-3", 20).is_err());
        assert_eq!(parse_lines("21", 20).unwrap_err().exit_code(), exit::NOT_FOUND);
        assert_eq!(parse_lines("4-999", 20).unwrap()[0].to, 20);
    }

    #[test]
    fn cut_prefers_sentence_then_space_then_char() {
        let s = "Erster Satz hier. Zweiter Satz folgt ohne Ende";
        assert_eq!(cut_chars(s, 7), "Erster Satz hier.".chars().count());
        let long = "x".repeat(500);
        let k = cut_chars(&long, 20);
        assert!(k > 0 && cost(&format!("{}…", "x".repeat(k))) <= 20);
    }
}
