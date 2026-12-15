//! Statische Übersicht für `wb stats`: Kopfsatz, die obersten Projekte, Aktivitäts-Heatmap.
//! Eine Bibliotheksfunktion, die A in die CLI einhängt.

use crate::app::{App, OvSort};
use crate::snapshot::{to_ansi, to_text};
use crate::source::DataSource;
use crate::text::{put, truncate, width};
use crate::theme::Theme;
use crate::ui::HEATMAP_ROWS;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

/// Kleinste und größte Breite von `wb stats --width N` (Vertrag §16.4). Kleinere Werte werden auf
/// `STATS_MIN_WIDTH` gesetzt, größere auf `STATS_MAX_WIDTH`; die Hilfe von `--width` soll das sagen
/// (`STATS_WIDTH_HELP`).
pub const STATS_MIN_WIDTH: u16 = 40;
pub const STATS_MAX_WIDTH: u16 = 240;
pub const STATS_WIDTH_HELP: &str = "Breite in Spalten, 40 bis 240 (kleinere Werte gelten als 40, größere als 240)";

/// Höchstens so viele Projekte stehen in der Tabelle (der Rest wird als „n von m“ angezeigt).
pub const STATS_ROWS: usize = 12;

/// Sortierung der Projekttabelle in `wb stats`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum StatsSort {
    #[default]
    Activity,
    Size,
    Tokens,
    Notes,
    Age,
    Name,
    Findings,
}

impl StatsSort {
    pub fn parse(s: &str) -> Option<StatsSort> {
        match s.trim().to_ascii_lowercase().as_str() {
            "activity" | "aktivitaet" | "aktivität" => Some(StatsSort::Activity),
            "size" | "groesse" | "größe" | "bytes" => Some(StatsSort::Size),
            "tokens" => Some(StatsSort::Tokens),
            "notes" | "notizen" => Some(StatsSort::Notes),
            "age" | "alter" => Some(StatsSort::Age),
            "name" => Some(StatsSort::Name),
            "findings" | "befunde" => Some(StatsSort::Findings),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            StatsSort::Activity => "activity",
            StatsSort::Size => "size",
            StatsSort::Tokens => "tokens",
            StatsSort::Notes => "notes",
            StatsSort::Age => "age",
            StatsSort::Name => "name",
            StatsSort::Findings => "findings",
        }
    }

    fn to_ov_sort(self) -> OvSort {
        match self {
            StatsSort::Activity => OvSort::Activity,
            StatsSort::Size | StatsSort::Tokens | StatsSort::Notes => OvSort::Size,
            StatsSort::Age => OvSort::Age,
            StatsSort::Name => OvSort::Name,
            StatsSort::Findings => OvSort::Findings,
        }
    }
}

/// Filter-, Sortier- und Begrenzungsoptionen für `wb stats`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatsOptions {
    /// Höchstzahl angezeigter Projektzeilen, wenn `all == false` (Standard: `Some(12)`).
    pub limit: Option<usize>,
    /// Alle passenden Projekte anzeigen (ignoriert `limit`).
    pub all: bool,
    /// Sortierordnung der Projekttabelle (Standard: `StatsSort::Activity`).
    pub sort: StatsSort,
    /// Nur Projekte mit diesem Status (`active`, `paused`, `done`, `superseded`).
    pub status: Option<String>,
    /// Nur Projekte mit mindestens einem Befund anzeigen.
    pub findings_only: bool,
}

impl Default for StatsOptions {
    fn default() -> Self {
        StatsOptions {
            limit: Some(STATS_ROWS),
            all: false,
            sort: StatsSort::Activity,
            status: None,
            findings_only: false,
        }
    }
}

/// Rendert die Übersicht auf `width` Spalten. `color=false` liefert reinen Text ohne
/// Escape-Folgen, sonst ANSI mit 24-Bit-Farben. Deterministisch, wenn die Quelle es ist.
pub fn render(src: &dyn DataSource, width_cols: u16, color: bool) -> String {
    render_with(src, width_cols, if color { Theme::color() } else { Theme::mono() }, color)
}

/// Einstieg für `wb stats`: `ascii` für `--ascii`, `tty` = Ausgabe geht an ein Terminal. Farbe gibt es nur
/// am Terminal und nur ohne `NO_COLOR` (gesetzt und nicht leer, Vertrag §16.7).
pub fn render_for(src: &dyn DataSource, width_cols: u16, ascii: bool, tty: bool) -> String {
    render_stats_with_options(src, width_cols, ascii, tty, &StatsOptions::default())
}

/// Erweiterter Einstieg für `wb stats` mit [`StatsOptions`] (wie [`render_for`], beachtet `NO_COLOR` und `--ascii`).
pub fn render_stats_with_options(
    src: &dyn DataSource,
    width_cols: u16,
    ascii: bool,
    tty: bool,
    opts: &StatsOptions,
) -> String {
    let ansi = tty && Theme::from_env().color;
    let theme = if ansi { Theme::color() } else { Theme::mono() }.with_ascii(ascii);
    render_with_options(src, width_cols, theme, ansi, opts)
}

pub fn render_with(src: &dyn DataSource, width_cols: u16, theme: Theme, ansi: bool) -> String {
    render_with_options(src, width_cols, theme, ansi, &StatsOptions::default())
}

/// Rendert `wb stats` mit explizitem [`Theme`], ANSI-Schalter und [`StatsOptions`].
pub fn render_with_options(
    src: &dyn DataSource,
    width_cols: u16,
    theme: Theme,
    ansi: bool,
    opts: &StatsOptions,
) -> String {
    let w = width_cols.clamp(STATS_MIN_WIDTH, STATS_MAX_WIDTH);
    let mut app = App::new(src, theme);
    app.plain = true;
    app.ov.sort = opts.sort.to_ov_sort();
    app.plain_sort = Some(opts.sort);
    app.plain_limit = if opts.all { None } else { opts.limit };
    app.plain_status = opts.status.clone();
    app.plain_findings_only = opts.findings_only;

    let order_len = app.ov_order().len();
    let max_rows = app.plain_limit.unwrap_or(order_len);
    let shown = order_len.min(max_rows);
    let rows_slot = if order_len == 0 { 1 } else { shown };
    let hint = order_len > shown;
    // Kopfzeile + Projekte (+ „n von m“) + Leerzeile + Heatmap (+ Legende darunter, wenn sie daneben nicht passt)
    let legend_below = crate::views::overview::heat_side_width(w) < 26;
    let body_h = (1 + rows_slot + usize::from(hint) + 1 + HEATMAP_ROWS as usize + usize::from(legend_below))
        .min((u16::MAX - 2) as usize) as u16;
    let h = 2 + body_h;
    let area = Rect::new(0, 0, w, h);
    app.area.set(area);
    let mut buf = Buffer::empty(area);
    let g = theme.glyphs();
    put(&mut buf, 1, 0, "wb", 2, theme.title());
    let label = src.label();
    let lw = width(&label) as u16;
    if lw + 14 <= w {
        put(&mut buf, w - lw - 1, 0, &label, lw as usize, theme.dim());
    }
    let headline = app.overview_headline_fit(w as usize - 2);
    put(&mut buf, 1, 1, &truncate(&headline, w as usize - 2, g.ellipsis), w as usize - 2, theme.title());
    let body = Rect::new(0, 2, w, body_h);
    app.overview_draw(body, &mut buf);
    if theme.ascii {
        crate::text::asciify_buffer(&mut buf, area);
    }
    if ansi {
        to_ansi(&buf)
    } else {
        to_text(&buf)
    }
}
