//! Ansicht 6: Journal (`6 Journal`). Frage: Was ist wann über alle Projekte passiert?

use crate::app::*;
use crate::model::*;
use crate::text::{highlight, put, put_spans, query_terms, term_marks, truncate, wrap, Spans};
use crate::ui::*;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;

/// Falten für einfache Textsuche (auch 1-Zeichen-Begriffe beim Tippen).
fn fold_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'ä' | 'Ä' => out.push('a'),
            'ö' | 'Ö' => out.push('o'),
            'ü' | 'Ü' => out.push('u'),
            'ß' => out.push('s'),
            _ => out.extend(c.to_lowercase()),
        }
    }
    out
}

fn entry_matches_query(row: &JournalRow, query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return true;
    }
    let hay = format!(
        "{} {} {} {}",
        fold_simple(&row.date),
        fold_simple(row.project.as_deref().unwrap_or("")),
        fold_simple(row.target.as_deref().unwrap_or("")),
        fold_simple(&row.text),
    );
    q.split_whitespace().all(|term| {
        let f = fold_simple(term);
        f.is_empty() || hay.contains(&f)
    })
}

fn target_stem(target: &str) -> &str {
    let t = target.split('#').next().unwrap_or(target);
    let t = t.strip_suffix(".md").or_else(|| t.strip_suffix(".MD")).unwrap_or(t);
    t.rsplit('/').next().unwrap_or(t)
}

impl App<'_> {
    /// Alle im Journal vorkommenden Projektnamen, sortiert und eindeutig.
    pub(crate) fn jn_projects(&self) -> Vec<String> {
        let mut ps: Vec<String> = self
            .journal
            .iter()
            .filter_map(|e| e.project.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
            .collect();
        ps.sort();
        ps.dedup();
        ps
    }

    /// Gefilterte und chronologisch sortierte Journal-Indizes.
    pub(crate) fn jn_order(&self) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..self.journal.len())
            .filter(|&i| {
                let r = &self.journal[i];
                let proj_ok = self.jn.project.as_deref().is_none_or(|p| {
                    r.project.as_deref().is_some_and(|rp| rp.eq_ignore_ascii_case(p))
                });
                proj_ok && entry_matches_query(r, &self.jn.query)
            })
            .collect();
        idx.sort_by(|&a, &b| {
            let ra = &self.journal[a];
            let rb = &self.journal[b];
            let cmp = ra
                .date
                .cmp(&rb.date)
                .then_with(|| ra.time.as_deref().unwrap_or("").cmp(rb.time.as_deref().unwrap_or("")))
                .then_with(|| ra.file.cmp(&rb.file))
                .then_with(|| ra.line.cmp(&rb.line));
            if self.jn.oldest_first { cmp } else { cmp.reverse() }
        });
        idx
    }

    pub(crate) fn journal_selected(&self) -> Option<&JournalRow> {
        let order = self.jn_order();
        let pos = self.jn.sel.min(order.len().saturating_sub(1));
        order.get(pos).map(|&i| &self.journal[i])
    }

    pub(crate) fn journal_headline(&self) -> String {
        let total = self.journal.len();
        if total == 0 {
            return "Journal · no entries".to_string();
        }
        let order = self.jn_order();
        let shown = order.len();
        let mut tail = String::new();
        if let Some(ref p) = self.jn.project {
            tail.push_str(&format!(" · project: {p}"));
        }
        if !self.jn.query.trim().is_empty() {
            tail.push_str(&format!(" · filter: “{}”", self.jn.query.trim()));
        }
        if shown == total {
            format!("Journal · {total} {}{tail}", if total == 1 { "entry" } else { "entries" })
        } else {
            format!("Journal · {shown} of {total} entries{tail}")
        }
    }

    pub(crate) fn journal_hints(&self) -> Vec<(&'static str, &'static str)> {
        if self.jn.editing {
            vec![("↑↓", "select"), ("Enter", "open note"), ("Tab", "project"), ("Esc", "done filter")]
        } else {
            vec![("↑↓", "select"), ("Enter", "open note"), ("/", "filter"), ("p", "project"), ("s", "order"), ("Esc", "back")]
        }
    }

    fn cycle_journal_project(&mut self, forward: bool) {
        let projects = self.jn_projects();
        if projects.is_empty() {
            self.jn.project = None;
            return;
        }
        self.jn.project = match &self.jn.project {
            None => {
                if forward {
                    Some(projects[0].clone())
                } else {
                    Some(projects[projects.len() - 1].clone())
                }
            }
            Some(cur) => match projects.iter().position(|p| p == cur) {
                Some(i) if forward => {
                    if i + 1 < projects.len() {
                        Some(projects[i + 1].clone())
                    } else {
                        None
                    }
                }
                Some(i) => {
                    if i > 0 {
                        Some(projects[i - 1].clone())
                    } else {
                        None
                    }
                }
                None => Some(projects[0].clone()),
            },
        };
        self.jn.sel = 0;
    }

    fn open_selected_journal_note(&mut self, row: &JournalRow) {
        self.jn.editing = false;
        if let Some(ref raw) = row.target {
            if let Some((resolved, anchor)) = self.src.resolve_note(raw) {
                if self.doc(&resolved).is_some() {
                    self.open_reader_anchor(&resolved, anchor.as_deref());
                    return;
                }
            }
            if self.doc(raw).is_some() {
                self.open_reader(raw);
                return;
            }
            if !row.file.is_empty() && self.doc(&row.file).is_some() {
                self.open_reader_at(&row.file, Some(row.line.max(1)));
                return;
            }
            self.message = Some(format!("Referenced note not found: {raw}"));
        } else if !row.file.is_empty() && self.doc(&row.file).is_some() {
            self.open_reader_at(&row.file, Some(row.line.max(1)));
        } else {
            self.message = Some("No note referenced in this journal entry".to_string());
        }
    }

    pub(crate) fn journal_key(&mut self, key: KeyEvent) {
        let ctrl = crate::app::is_ctrl(&key);
        let order = self.jn_order();
        let n = order.len();
        let page = (self.area.get().height as usize).saturating_sub(12).max(3);
        let cur = self.jn.sel.min(n.saturating_sub(1));

        if self.jn.editing {
            match key.code {
                KeyCode::Char('n') if ctrl => {
                    if n > 0 {
                        self.jn.sel = (cur + 1).min(n - 1);
                    }
                }
                KeyCode::Char('p') if ctrl => self.jn.sel = cur.saturating_sub(1),
                KeyCode::Char('u') if ctrl => {
                    self.jn.query.clear();
                    self.jn.sel = 0;
                }
                KeyCode::Char(c) if !ctrl => {
                    self.jn.query.push(c);
                    self.jn.sel = 0;
                }
                KeyCode::Backspace => {
                    self.jn.query.pop();
                    self.jn.sel = 0;
                }
                KeyCode::Down => {
                    if n > 0 {
                        self.jn.sel = (cur + 1).min(n - 1);
                    }
                }
                KeyCode::Up => self.jn.sel = cur.saturating_sub(1),
                KeyCode::PageDown => {
                    if n > 0 {
                        self.jn.sel = (cur + page).min(n - 1);
                    }
                }
                KeyCode::PageUp => self.jn.sel = cur.saturating_sub(page),
                KeyCode::Home => self.jn.sel = 0,
                KeyCode::End => self.jn.sel = n.saturating_sub(1),
                KeyCode::Tab => self.cycle_journal_project(true),
                KeyCode::BackTab => self.cycle_journal_project(false),
                KeyCode::Enter => {
                    if let Some(&idx) = order.get(cur) {
                        let row = self.journal[idx].clone();
                        self.open_selected_journal_note(&row);
                    } else {
                        self.jn.editing = false;
                    }
                }
                KeyCode::Esc => self.jn.editing = false,
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                if n > 0 {
                    self.jn.sel = (cur + 1).min(n - 1);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.jn.sel = cur.saturating_sub(1),
            KeyCode::PageDown | KeyCode::Char(' ') => {
                if n > 0 {
                    self.jn.sel = (cur + page).min(n - 1);
                }
            }
            KeyCode::PageUp => self.jn.sel = cur.saturating_sub(page),
            KeyCode::Home => self.jn.sel = 0,
            KeyCode::End => self.jn.sel = n.saturating_sub(1),
            KeyCode::Char('/') | KeyCode::Char('f') => self.jn.editing = true,
            KeyCode::Char('p') | KeyCode::Tab => self.cycle_journal_project(true),
            KeyCode::BackTab => self.cycle_journal_project(false),
            KeyCode::Char('s') => {
                self.jn.oldest_first = !self.jn.oldest_first;
                self.jn.sel = 0;
            }
            KeyCode::Char('x') => {
                self.jn.project = None;
                self.jn.query.clear();
                self.jn.sel = 0;
            }
            KeyCode::Enter => {
                if let Some(&idx) = order.get(cur) {
                    let row = self.journal[idx].clone();
                    self.open_selected_journal_note(&row);
                }
            }
            KeyCode::Esc | KeyCode::Backspace => self.go_back(),
            _ => {}
        }
    }

    pub(crate) fn journal_draw(&self, body: Rect, buf: &mut Buffer) {
        if body.width < 4 || body.height < 3 {
            return;
        }
        let theme = self.theme;
        let g = theme.glyphs();
        let order = self.jn_order();
        let pos = self.jn.sel.min(order.len().saturating_sub(1));

        // Filterzeile oben
        let proj_badge = match self.jn.project.as_deref() {
            Some(p) => format!(" project: {p} "),
            None => " project: all ".to_string(),
        };
        let pb_w = crate::text::width(&proj_badge).min(body.width as usize / 2);
        let badge_style = if self.jn.project.is_some() { theme.tab_active() } else { theme.dim() };
        let bx = body.x + body.width.saturating_sub(pb_w as u16);
        put(buf, bx, body.y, &truncate(&proj_badge, pb_w, g.ellipsis), pb_w, badge_style);

        let left_w = body.width.saturating_sub(pb_w as u16 + 2) as usize;
        if self.jn.editing {
            let prompt = format!("{} ", g.arrow);
            let x = put(buf, body.x + 1, body.y, &prompt, 2, theme.accent());
            let qw = left_w.saturating_sub(3);
            let q = truncate(&self.jn.query, qw, g.ellipsis);
            let x = put(buf, x, body.y, &q, qw, theme.title());
            put(buf, x, body.y, &g.cursor.to_string(), 1, theme.accent());
            if self.jn.query.is_empty() && qw > 16 {
                put(buf, x + 1, body.y, "type to filter …", qw.saturating_sub(1), theme.dim());
            }
        } else if !self.jn.query.is_empty() {
            let label = format!("Filter: {}", self.jn.query);
            put(buf, body.x + 1, body.y, &truncate(&label, left_w, g.ellipsis), left_w, theme.title());
        } else {
            put(buf, body.x + 1, body.y, &truncate("Timeline · / filter · p project", left_w, g.ellipsis), left_w, theme.dim());
        }

        let list_top = body.y + 1;
        let avail_h = body.height.saturating_sub(1);
        let detail_h: u16 = if avail_h >= 11 { 4 } else { 0 };
        let list_h = avail_h.saturating_sub(detail_h);
        let list_box = Rect::new(body.x, list_top, body.width, list_h);

        let inner = panel(buf, list_box, &theme, !self.jn.editing);
        let mut title: Spans = vec![("Journal".to_string(), theme.panel_title())];
        if !order.is_empty() {
            title.push((format!(" {}/{}", pos + 1, order.len()), theme.dim()));
        }
        let taken = panel_title(buf, list_box, &title);
        let sort_label = if self.jn.oldest_first {
            format!("oldest {}", g.sort_up)
        } else {
            format!("newest {}", g.sort_down)
        };
        panel_note(buf, list_box, taken, &[("order: ".to_string(), theme.dim()), (sort_label, theme.text())]);

        let terms = query_terms(&self.jn.query);
        if inner.height > 0 && inner.width > 0 {
            let iw = inner.width as usize;
            let date_w = 10usize;
            let time_w = if iw >= 90 { 5 } else { 0 };
            let proj_w = if iw >= 70 { 16 } else { 0 };
            let note_w = if iw >= 108 { 18 } else { 0 };
            let fixed = date_w
                + if time_w > 0 { 1 + time_w } else { 0 }
                + if proj_w > 0 { 1 + proj_w } else { 0 }
                + if note_w > 0 { 1 + note_w } else { 0 }
                + 1;
            let text_w = iw.saturating_sub(fixed).max(8);

            // Kopfzeile
            {
                let mut rw = RowWriter::new(buf, inner.x, inner.y, inner.width);
                rw.cell("Date", date_w, Align::Left, theme.dim(), g.ellipsis);
                if time_w > 0 {
                    rw.gap();
                    rw.cell("Time", time_w, Align::Left, theme.dim(), g.ellipsis);
                }
                if proj_w > 0 {
                    rw.gap();
                    rw.cell("Project", proj_w, Align::Left, theme.dim(), g.ellipsis);
                }
                if note_w > 0 {
                    rw.gap();
                    rw.cell("Note", note_w, Align::Left, theme.dim(), g.ellipsis);
                }
                rw.gap();
                rw.cell("Entry", text_w, Align::Left, theme.dim(), g.ellipsis);
            }

            let rows = inner.height.saturating_sub(1) as usize;
            if order.is_empty() && rows > 0 {
                let msg = if self.journal.is_empty() {
                    "No journal entries yet."
                } else {
                    "No journal entries match the current filter. Press x to clear."
                };
                put(buf, inner.x + 1, inner.y + 1, &truncate(msg, iw.saturating_sub(2), g.ellipsis), iw.saturating_sub(2), theme.dim());
            } else {
                let off = scroll_offset(pos, order.len(), rows);
                for r in 0..rows {
                    let Some(&ji) = order.get(off + r) else { break };
                    let row = &self.journal[ji];
                    let y = inner.y + 1 + r as u16;
                    let selected = off + r == pos;
                    if selected {
                        crate::text::fill(buf, Rect::new(inner.x, y, inner.width, 1), theme.selected());
                    }
                    let fr = Freshness::of(Date::parse(&row.date), self.today);
                    let row_st = if selected { theme.title() } else { theme.text() };
                    let mut rw = RowWriter::new(buf, inner.x, y, inner.width);
                    rw.cell(&row.date, date_w, Align::Left, theme.fresh(fr), g.ellipsis);
                    if time_w > 0 {
                        rw.gap();
                        rw.cell(row.time.as_deref().unwrap_or("–"), time_w, Align::Left, theme.dim(), g.ellipsis);
                    }
                    if proj_w > 0 {
                        rw.gap();
                        rw.cell(row.project.as_deref().unwrap_or("–"), proj_w, Align::Left, theme.accent(), g.ellipsis);
                    }
                    if note_w > 0 {
                        rw.gap();
                        let note_lbl = row.target.as_deref().map(target_stem).unwrap_or("–");
                        let note_st = if row.target.is_some() { theme.link() } else { theme.dim() };
                        rw.cell(note_lbl, note_w, Align::Left, if selected { theme.title() } else { note_st }, g.ellipsis);
                    }
                    rw.gap();
                    let entry_trunc = truncate(&row.text, text_w, g.ellipsis);
                    if terms.is_empty() {
                        rw.cell(&entry_trunc, text_w, Align::Left, row_st, g.ellipsis);
                    } else {
                        let marks = term_marks(&entry_trunc, &terms);
                        let spans = highlight(&entry_trunc, &marks, row_st, theme.hit());
                        rw.spans(&spans, text_w);
                    }
                }
            }
        }

        if detail_h < 3 {
            return;
        }
        let detail_box = Rect::new(body.x, list_top + list_h, body.width, detail_h);
        let di = panel(buf, detail_box, &theme, false);
        let sel = order.get(pos).map(|&i| &self.journal[i]);
        let dtitle: Spans = match sel {
            Some(r) => {
                let mut t = r.date.clone();
                if let Some(ref tm) = r.time {
                    t.push_str(&format!(" {tm}"));
                }
                if let Some(ref p) = r.project {
                    t.push_str(&format!(" · {p}"));
                }
                vec![(t, theme.panel_title())]
            }
            None => vec![("Entry".to_string(), theme.panel_title())],
        };
        panel_title(buf, detail_box, &dtitle);
        if di.height == 0 || di.width < 4 {
            return;
        }
        let Some(r) = sel else { return };
        let x = di.x + 1;
        let w = di.width.saturating_sub(2) as usize;
        let mut y = di.y;
        let end = di.y + di.height;
        if y < end {
            let meta = match &r.target {
                Some(t) => format!("Note: {t}  ({}:L{})", r.file, r.line),
                None => format!("{}:L{}", r.file, r.line),
            };
            put(buf, x, y, &truncate(&meta, w, g.ellipsis), w, theme.dim());
            y += 1;
        }
        if y < end {
            let wrapped = wrap(&[(r.text.clone(), theme.text())], w.max(1), 0, 0);
            for line in wrapped.iter().take((end - y) as usize) {
                put_spans(buf, x, y, line, w);
                y += 1;
            }
        }
    }
}
