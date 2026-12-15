//! Ansicht 5: Befunde (`5 Findings`). Frage: Was ist kaputt, veraltet oder markiert?

use crate::app::*;
use crate::model::*;
use crate::text::{put, put_spans, truncate, wrap, Spans};
use crate::ui::*;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;

impl App<'_> {
    /// Alle vorkommenden Regelcodes, alphabetisch sortiert.
    pub(crate) fn fi_rules(&self) -> Vec<String> {
        let mut codes: Vec<String> = self.findings.iter().map(|f| f.code.clone()).collect();
        codes.sort();
        codes.dedup();
        codes
    }

    /// Gefilterte und nach Schweregrad (Error -> Warning -> Info) sortierte Indizes.
    pub(crate) fn fi_order(&self) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..self.findings.len())
            .filter(|&i| {
                let f = &self.findings[i];
                let sev_ok = match self.fi.severity {
                    SeverityFilter::All => true,
                    SeverityFilter::Error => f.severity == FindingSeverity::Error,
                    SeverityFilter::Warning => f.severity == FindingSeverity::Warning,
                    SeverityFilter::Info => f.severity == FindingSeverity::Info,
                };
                let rule_ok = self.fi.rule.as_deref().is_none_or(|r| f.code == r);
                sev_ok && rule_ok
            })
            .collect();
        idx.sort_by(|&a, &b| {
            let fa = &self.findings[a];
            let fb = &self.findings[b];
            fa.severity
                .cmp(&fb.severity)
                .then_with(|| fa.code.cmp(&fb.code))
                .then_with(|| fa.path.cmp(&fb.path))
                .then_with(|| fa.line.cmp(&fb.line))
        });
        idx
    }

    pub(crate) fn findings_selected(&self) -> Option<&FindingRow> {
        let order = self.fi_order();
        let pos = self.fi.sel.min(order.len().saturating_sub(1));
        order.get(pos).map(|&i| &self.findings[i])
    }

    pub(crate) fn findings_headline(&self) -> String {
        let total = self.findings.len();
        if total == 0 {
            return "Findings · no findings".to_string();
        }
        let errs = self.findings.iter().filter(|f| f.severity == FindingSeverity::Error).count();
        let warns = self.findings.iter().filter(|f| f.severity == FindingSeverity::Warning).count();
        let infos = self.findings.iter().filter(|f| f.severity == FindingSeverity::Info).count();
        let pl = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let mut tail = String::new();
        if self.fi.severity != SeverityFilter::All {
            tail.push_str(&format!(" · sev: {}", self.fi.severity.label()));
        }
        if let Some(ref r) = self.fi.rule {
            tail.push_str(&format!(" · rule: {r}"));
        }
        format!(
            "Findings · {total} total ({} · {} · {infos} info){tail}",
            pl(errs, "error", "errors"),
            pl(warns, "warning", "warnings"),
        )
    }

    pub(crate) fn findings_hints(&self) -> Vec<(&'static str, &'static str)> {
        vec![("↑↓", "select"), ("Enter", "read"), ("f", "severity"), ("c", "rule"), ("x", "clear"), ("Esc", "back")]
    }

    pub(crate) fn findings_key(&mut self, key: KeyEvent) {
        let order = self.fi_order();
        let n = order.len();
        let page = (self.area.get().height as usize).saturating_sub(12).max(3);
        let cur = self.fi.sel.min(n.saturating_sub(1));
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => {
                if n > 0 {
                    self.fi.sel = (cur + 1).min(n - 1);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.fi.sel = cur.saturating_sub(1);
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                if n > 0 {
                    self.fi.sel = (cur + page).min(n - 1);
                }
            }
            KeyCode::PageUp => {
                self.fi.sel = cur.saturating_sub(page);
            }
            KeyCode::Home => self.fi.sel = 0,
            KeyCode::End => self.fi.sel = n.saturating_sub(1),
            KeyCode::Char('f') | KeyCode::Tab => {
                self.fi.severity = self.fi.severity.next();
                self.fi.sel = 0;
            }
            KeyCode::BackTab => {
                self.fi.severity = self.fi.severity.prev();
                self.fi.sel = 0;
            }
            KeyCode::Char('c') => {
                let rules = self.fi_rules();
                if rules.is_empty() {
                    self.fi.rule = None;
                } else {
                    self.fi.rule = match &self.fi.rule {
                        None => Some(rules[0].clone()),
                        Some(cur_rule) => match rules.iter().position(|r| r == cur_rule) {
                            Some(i) if i + 1 < rules.len() => Some(rules[i + 1].clone()),
                            _ => None,
                        },
                    };
                }
                self.fi.sel = 0;
            }
            KeyCode::Char('x') => {
                self.fi.severity = SeverityFilter::All;
                self.fi.rule = None;
                self.fi.sel = 0;
            }
            KeyCode::Enter => {
                if let Some(&idx) = order.get(cur) {
                    let path = self.findings[idx].path.clone();
                    let line = self.findings[idx].line;
                    if self.doc(&path).is_some() {
                        self.open_reader_at(&path, if line > 0 { Some(line) } else { None });
                    } else {
                        self.message = Some(format!("Note not found: {path}"));
                    }
                }
            }
            KeyCode::Esc | KeyCode::Backspace => self.go_back(),
            _ => {}
        }
    }

    pub(crate) fn findings_draw(&self, body: Rect, buf: &mut Buffer) {
        if body.width < 4 || body.height < 3 {
            return;
        }
        let theme = self.theme;
        let g = theme.glyphs();
        let order = self.fi_order();
        let pos = self.fi.sel.min(order.len().saturating_sub(1));

        let detail_h: u16 = if body.height >= 12 {
            5
        } else if body.height >= 7 {
            3
        } else {
            0
        };
        let list_h = body.height.saturating_sub(detail_h);
        let list_box = Rect::new(body.x, body.y, body.width, list_h);

        let inner = panel(buf, list_box, &theme, true);
        let mut title: Spans = vec![("Findings".to_string(), theme.panel_title())];
        if !order.is_empty() {
            title.push((format!(" {}/{}", pos + 1, order.len()), theme.dim()));
        }
        let taken = panel_title(buf, list_box, &title);
        let rule_lbl = self.fi.rule.as_deref().unwrap_or("all");
        let filter_note = format!("sev: {} · rule: {rule_lbl}", self.fi.severity.label());
        panel_note(buf, list_box, taken, &[(filter_note, theme.dim())]);

        if inner.height > 0 && inner.width > 0 {
            let iw = inner.width as usize;
            let sev_w = 3usize;
            let rule_w = if iw >= 76 { 16 } else { 12 };
            let line_w = 5usize;
            let fixed = sev_w + 1 + rule_w + 1 + line_w + 2;
            let rem = iw.saturating_sub(fixed);
            let (path_w, msg_w) = if rem >= 32 {
                let pw = (rem * 42 / 100).clamp(14, 38);
                (pw, rem.saturating_sub(pw + 1))
            } else {
                (rem.max(8), 0)
            };

            // Kopfzeile
            {
                let mut rw = RowWriter::new(buf, inner.x, inner.y, inner.width);
                rw.cell("Sev", sev_w, Align::Left, theme.dim(), g.ellipsis);
                rw.gap();
                rw.cell("Rule", rule_w, Align::Left, theme.dim(), g.ellipsis);
                rw.gap();
                rw.cell("Note", path_w, Align::Left, theme.dim(), g.ellipsis);
                rw.gap();
                rw.cell("Line", line_w, Align::Right, theme.dim(), g.ellipsis);
                if msg_w > 0 {
                    rw.gap();
                    rw.cell("Message", msg_w, Align::Left, theme.dim(), g.ellipsis);
                }
            }

            let rows = inner.height.saturating_sub(1) as usize;
            if order.is_empty() && rows > 0 {
                let msg = if self.findings.is_empty() {
                    "No findings. Vault checks are clean."
                } else {
                    "No findings match the current filter. Press x to clear."
                };
                put(buf, inner.x + 1, inner.y + 1, &truncate(msg, iw.saturating_sub(2), g.ellipsis), iw.saturating_sub(2), theme.dim());
            } else {
                let off = scroll_offset(pos, order.len(), rows);
                for r in 0..rows {
                    let Some(&fi) = order.get(off + r) else { break };
                    let f = &self.findings[fi];
                    let y = inner.y + 1 + r as u16;
                    let selected = off + r == pos;
                    if selected {
                        crate::text::fill(buf, Rect::new(inner.x, y, inner.width, 1), theme.selected());
                    }
                    let sev_st = severity_style(f.severity, &theme);
                    let row_st = if selected { theme.title() } else { theme.text() };
                    let line_s = if f.line > 0 { format!("L{}", f.line) } else { "–".to_string() };
                    let mut rw = RowWriter::new(buf, inner.x, y, inner.width);
                    rw.cell(f.severity.short(), sev_w, Align::Left, sev_st, g.ellipsis);
                    rw.gap();
                    rw.cell(&f.code, rule_w, Align::Left, if f.code == "flagged-stale" { theme.finding(0) } else { row_st }, g.ellipsis);
                    rw.gap();
                    rw.cell(&f.path, path_w, Align::Left, row_st, g.ellipsis);
                    rw.gap();
                    rw.cell(&line_s, line_w, Align::Right, theme.dim(), g.ellipsis);
                    if msg_w > 0 {
                        rw.gap();
                        rw.cell(&f.message, msg_w, Align::Left, if selected { theme.text() } else { theme.dim() }, g.ellipsis);
                    }
                }
            }
        }

        if detail_h < 3 {
            return;
        }
        let detail_box = Rect::new(body.x, body.y + list_h, body.width, detail_h);
        let di = panel(buf, detail_box, &theme, false);
        let sel = order.get(pos).map(|&i| &self.findings[i]);
        let dtitle: Spans = match sel {
            Some(f) => vec![
                (f.code.clone(), theme.panel_title()),
                (format!(" [{}]", f.severity.label()), severity_style(f.severity, &theme)),
            ],
            None => vec![("Details".to_string(), theme.panel_title())],
        };
        panel_title(buf, detail_box, &dtitle);
        if di.height == 0 || di.width < 4 {
            return;
        }
        let Some(f) = sel else { return };
        let x = di.x + 1;
        let w = di.width.saturating_sub(2) as usize;
        let mut y = di.y;
        let end = di.y + di.height;
        let loc = if f.line > 0 { format!("{} · L{}", f.path, f.line) } else { f.path.clone() };
        if y < end {
            put(buf, x, y, &truncate(&loc, w, g.ellipsis), w, theme.title());
            y += 1;
        }
        if y < end && !f.message.is_empty() {
            let max_msg_lines = if !f.hint.is_empty() && end.saturating_sub(y) > 1 {
                (end - y - 1) as usize
            } else {
                (end - y) as usize
            };
            let wrapped = wrap(&[(f.message.clone(), theme.text())], w.max(1), 0, 0);
            for line in wrapped.iter().take(max_msg_lines) {
                if y >= end {
                    break;
                }
                put_spans(buf, x, y, line, w);
                y += 1;
            }
        }
        if y < end && !f.hint.is_empty() {
            let hint_line = format!("Hint: {}", f.hint);
            put(buf, x, y, &truncate(&hint_line, w, g.ellipsis), w, theme.dim());
        }
    }
}
