//! Farbsprache und Zeichensätze. Farbe gehört dem Zustand (Frische, Befund, Treffer, Fokus),
//! nie der Identität. Ohne Farbe bleibt alles über Zeichen und Modifikatoren lesbar.

use crate::model::Freshness;
use ratatui::style::{Color, Modifier, Style};

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub color: bool,
    pub ascii: bool,
    /// 24-Bit-Farbe; sonst nähert `Color::Indexed` (xterm-256) die Markenfarben an.
    pub truecolor: bool,
}

/// Markenpalette: Smaragd ist die einzige laute Farbe; Bernstein und Rot nur für Alter.
pub mod palette {
    pub const FG: (u8, u8, u8) = (0xFF, 0xFF, 0xFF);
    pub const MUTED: (u8, u8, u8) = (0x8A, 0x8A, 0x8C);
    pub const LINE: (u8, u8, u8) = (0x3C, 0x3C, 0x3D);
    pub const TRACK: (u8, u8, u8) = (0x26, 0x26, 0x2A);
    pub const ACCENT: (u8, u8, u8) = (0x10, 0x93, 0x6B);
    pub const ACCENT_HI: (u8, u8, u8) = (0x2B, 0xD2, 0x9A);
    pub const SELECT_BG: (u8, u8, u8) = (0x12, 0x25, 0x1F);
    pub const RECENT: (u8, u8, u8) = (0x8F, 0xB8, 0x7A);
    pub const AMBER: (u8, u8, u8) = (0xD9, 0xA4, 0x41);
    pub const RED: (u8, u8, u8) = (0xD9, 0x64, 0x5A);
    pub const HEAT_LOW: (u8, u8, u8) = (0x0E, 0x4D, 0x3A);
    pub const HEAT_MID: (u8, u8, u8) = (0x0F, 0x70, 0x55);
    pub const CODE: (u8, u8, u8) = (0xD4, 0xD5, 0xD8);
    pub const CODE_BG: (u8, u8, u8) = (0x1C, 0x1C, 0x1F);
    /// Befundarten, entsättigt: veraltet, groß, tote Links, Waise.
    pub const FINDINGS: [(u8, u8, u8); 4] = [(0xC9, 0xA2, 0x5A), (0xA7, 0x92, 0xC0), (0xC9, 0x74, 0x6B), (0x8F, 0xA0, 0xB4)];
}
use palette::*;

/// Heatmap-Stufen 0..=4 im 256-Farben-Modus, alle verschieden (Linie, dunkles bis helles Smaragd).
pub const HEAT_256: [u8; 5] = [237, 22, 23, 29, 42];

/// Nächste xterm-256-Farbe (Würfel 16..=231 oder Graustufe 232..=255).
pub fn to_indexed((r, g, b): (u8, u8, u8)) -> u8 {
    const LV: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let near = |v: u8| (0..6).min_by_key(|&i| (LV[i] - v as i32).abs()).unwrap_or(0);
    let (ri, gi, bi) = (near(r), near(g), near(b));
    let d = |a: (i32, i32, i32)| (a.0 - r as i32).pow(2) + (a.1 - g as i32).pow(2) + (a.2 - b as i32).pow(2);
    let cube = d((LV[ri], LV[gi], LV[bi]));
    let avg = (r as i32 + g as i32 + b as i32) / 3;
    let gi_ = ((avg - 8).max(0) / 10).min(23);
    let gv = 8 + gi_ * 10;
    if d((gv, gv, gv)) < cube {
        232 + gi_ as u8
    } else {
        16 + 36 * ri as u8 + 6 * gi as u8 + bi as u8
    }
}

/// `NO_COLOR` ist gesetzt und nicht leer (https://no-color.org). Eine Stelle für `wb ui` und `wb stats`.
pub fn no_color_env() -> bool {
    std::env::var_os("NO_COLOR").map(|v| !v.is_empty()).unwrap_or(false)
}

/// Kann das Terminal 24-Bit-Farbe? `COLORTERM=truecolor|24bit`, Windows Terminal, bekannte Programme
/// und Windows-Konsolen gelten als ja; sonst nähert die Palette xterm-256 an.
pub fn truecolor_env() -> bool {
    let var = |k: &str| std::env::var(k).unwrap_or_default().to_ascii_lowercase();
    let ct = var("COLORTERM");
    cfg!(windows)
        || ct == "truecolor"
        || ct == "24bit"
        || std::env::var_os("WT_SESSION").is_some()
        || matches!(var("TERM_PROGRAM").as_str(), "vscode" | "iterm.app" | "wezterm" | "ghostty")
}

impl Theme {
    pub fn color() -> Theme {
        Theme { color: true, ascii: false, truecolor: true }
    }
    pub fn mono() -> Theme {
        Theme { color: false, ascii: false, truecolor: true }
    }
    pub fn with_ascii(mut self, ascii: bool) -> Theme {
        self.ascii = ascii;
        self
    }

    /// `NO_COLOR` (gesetzt und nicht leer) schaltet Farbe aus; dieselbe Regel gilt für `wb stats`.
    pub fn from_env() -> Theme {
        Theme { color: !no_color_env(), ascii: false, truecolor: truecolor_env() }
    }

    /// Eine Palettenfarbe für dieses Terminal.
    pub fn rgb(&self, c: (u8, u8, u8)) -> Color {
        if self.truecolor {
            Color::Rgb(c.0, c.1, c.2)
        } else {
            Color::Indexed(to_indexed(c))
        }
    }

    fn c(&self, color: (u8, u8, u8), fallback: Modifier) -> Style {
        if self.color {
            Style::default().fg(self.rgb(color))
        } else {
            Style::default().add_modifier(fallback)
        }
    }

    pub fn text(&self) -> Style {
        if self.color {
            Style::default().fg(self.rgb(FG))
        } else {
            Style::default()
        }
    }
    pub fn bold(&self) -> Style {
        self.text().add_modifier(Modifier::BOLD)
    }
    /// Zurückgenommener Text (Spaltenköpfe, Hinweise); nie dunkler als `MUTED`.
    pub fn dim(&self) -> Style {
        if self.color {
            Style::default().fg(self.rgb(MUTED))
        } else {
            Style::default()
        }
    }
    pub fn accent(&self) -> Style {
        self.c(ACCENT, Modifier::BOLD)
    }
    /// Hervorgehobener Wert (aktuelle Woche, Tokenpreise, Erfolgsmeldung).
    pub fn accent_hi(&self) -> Style {
        self.c(ACCENT_HI, Modifier::BOLD)
    }
    pub fn success(&self) -> Style {
        self.accent_hi()
    }
    pub fn title(&self) -> Style {
        self.text().add_modifier(Modifier::BOLD)
    }
    /// Tasten in Fuß und Hilfe: weiß und fett.
    pub fn key(&self) -> Style {
        self.text().add_modifier(Modifier::BOLD)
    }
    pub fn selected(&self) -> Style {
        if self.color {
            Style::default().bg(self.rgb(SELECT_BG)).add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::REVERSED)
        }
    }
    /// Aktiver Reiter bzw. Filter: weiß, fett, unterstrichen; ohne Farbe invertiert.
    pub fn tab_active(&self) -> Style {
        if self.color {
            self.text().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        }
    }
    /// Ziffer des aktiven Reiters.
    pub fn tab_digit_active(&self) -> Style {
        if self.color {
            Style::default().fg(self.rgb(ACCENT_HI)).add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            self.tab_active()
        }
    }
    /// Ziffer eines inaktiven Reiters (weiß neben gedämpftem Namen).
    pub fn tab_digit(&self) -> Style {
        self.text()
    }
    /// Unterstrich unter dem aktiven Reiter (Zeile darunter).
    pub fn tab_marker(&self) -> Style {
        self.c(ACCENT, Modifier::BOLD)
    }
    /// Rahmen eines Feldes; `focus` = das führende Feld der Ansicht.
    pub fn border(&self, focus: bool) -> Style {
        if self.color {
            Style::default().fg(self.rgb(if focus { ACCENT } else { LINE }))
        } else {
            Style::default()
        }
    }
    /// Feldtitel im Rahmen.
    pub fn panel_title(&self) -> Style {
        self.title()
    }
    pub fn link(&self) -> Style {
        if self.color {
            Style::default().fg(self.rgb(ACCENT_HI)).add_modifier(Modifier::UNDERLINED)
        } else {
            Style::default().add_modifier(Modifier::UNDERLINED)
        }
    }
    pub fn code(&self) -> Style {
        if self.color {
            Style::default().fg(self.rgb(CODE)).bg(self.rgb(CODE_BG))
        } else {
            Style::default()
        }
    }
    pub fn quote(&self) -> Style {
        if self.color {
            Style::default().fg(self.rgb(MUTED)).add_modifier(Modifier::ITALIC)
        } else {
            Style::default().add_modifier(Modifier::ITALIC)
        }
    }
    /// Treffer in der Vorschau: hellgrün auf dunkelgrünem Grund; ohne Farbe fett und unterstrichen.
    pub fn hit(&self) -> Style {
        if self.color {
            Style::default()
                .fg(self.rgb(ACCENT_HI))
                .bg(self.rgb(SELECT_BG))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        }
    }

    pub fn fresh(&self, f: Freshness) -> Style {
        match f {
            Freshness::Fresh => self.c(ACCENT, Modifier::BOLD),
            Freshness::Recent => self.c(RECENT, Modifier::empty()),
            Freshness::Aging => self.c(AMBER, Modifier::empty()),
            Freshness::Stale => self.c(RED, Modifier::empty()),
            Freshness::Unknown => self.dim(),
        }
    }

    /// Befundzahl: entsättigte Farbe je Art (veraltet, groß, tote Links, Waise).
    pub fn finding(&self, kind: usize) -> Style {
        self.c(FINDINGS[kind.min(3)], Modifier::BOLD)
    }

    pub fn spark_old(&self) -> Style {
        self.c(MUTED, Modifier::empty())
    }
    pub fn spark_now(&self) -> Style {
        self.c(ACCENT_HI, Modifier::BOLD)
    }
    /// Größenbalken: Smaragd auf dunkler Spur.
    pub fn bar(&self) -> Style {
        if self.color {
            Style::default().fg(self.rgb(ACCENT)).bg(self.rgb(TRACK))
        } else {
            Style::default()
        }
    }

    /// Stufe 0..=4 der Heatmap (eine Smaragd-Rampe).
    pub fn heat(&self, level: u8) -> Style {
        if self.color && !self.truecolor {
            // Feste xterm-256-Stufen: die nächste Farbe würde LOW und MID auf denselben Index legen.
            let i = HEAT_256[usize::from(level.min(4))];
            let st = Style::default().fg(Color::Indexed(i));
            return if level >= 4 { st.add_modifier(Modifier::BOLD) } else { st };
        }
        match level {
            0 => self.c(LINE, Modifier::empty()),
            1 => self.c(HEAT_LOW, Modifier::empty()),
            2 => self.c(HEAT_MID, Modifier::empty()),
            3 => self.c(ACCENT, Modifier::empty()),
            _ => self.c(ACCENT_HI, Modifier::BOLD),
        }
    }

    pub fn glyphs(&self) -> Glyphs {
        if self.ascii {
            Glyphs::ascii()
        } else {
            Glyphs::unicode()
        }
    }
}

/// Zeichensatz; der ASCII-Rückfall ist für alte Konsolenschriften gedacht.
#[derive(Clone, Copy, Debug)]
pub struct Glyphs {
    pub spark: [char; 8],
    pub spark_zero: char,
    /// Teilblöcke von 1/8 bis 7/8 und voller Block.
    pub eighths: [char; 8],
    pub heat: [&'static str; 5],
    pub dot_full: char,
    /// ≤ 30 Tage; ein eigenes Zeichen, damit der Unterschied zu „frisch“ ohne Farbe bleibt.
    pub dot_recent: char,
    pub dot_half: char,
    pub dot_empty: char,
    pub dot_none: char,
    pub ellipsis: char,
    pub sort_down: char,
    pub sort_up: char,
    pub arrow: char,
    pub bullet: char,
    pub bullet2: char,
    pub quote_bar: char,
    pub rule: char,
    pub sep: char,
    pub cursor: char,
    /// Marke vor überholten Notizen und Projekten (ohne Farbe erkennbar).
    pub superseded: char,
    ascii: bool,
}

impl Glyphs {
    pub fn unicode() -> Glyphs {
        Glyphs {
            spark: ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'],
            spark_zero: '·',
            eighths: ['▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'],
            heat: ["· ", "░░", "▒▒", "▓▓", "██"],
            dot_full: '●',
            dot_recent: '◕',
            dot_half: '◐',
            dot_empty: '○',
            dot_none: '·',
            ellipsis: '…',
            sort_down: '▼',
            sort_up: '▲',
            arrow: '▸',
            bullet: '•',
            bullet2: '◦',
            quote_bar: '▎',
            rule: '─',
            sep: '│',
            cursor: '▏',
            superseded: '×',
            ascii: false,
        }
    }

    pub fn ascii() -> Glyphs {
        Glyphs {
            spark: ['_', '.', '-', '=', '+', '*', '#', '@'],
            spark_zero: '.',
            eighths: ['-', '-', '=', '=', '=', '#', '#', '#'],
            heat: [". ", "::", "++", "**", "##"],
            dot_full: '*',
            dot_recent: '+',
            dot_half: 'o',
            dot_empty: '-',
            dot_none: '.',
            ellipsis: '~',
            sort_down: 'v',
            sort_up: '^',
            arrow: '>',
            bullet: '*',
            bullet2: '-',
            quote_bar: '|',
            rule: '-',
            sep: '|',
            cursor: '_',
            superseded: 'x',
            ascii: true,
        }
    }

    pub fn freshness(&self, f: Freshness) -> char {
        match f {
            Freshness::Fresh => self.dot_full,
            Freshness::Recent => self.dot_recent,
            Freshness::Aging => self.dot_half,
            Freshness::Stale => self.dot_empty,
            Freshness::Unknown => self.dot_none,
        }
    }

    /// Linienzeichen aus Richtungsmaske: oben=1, unten=2, links=4, rechts=8.
    pub fn line(&self, mask: u8) -> char {
        if self.ascii {
            return match mask {
                0 => ' ',
                m if m & 3 != 0 && m & 12 != 0 => '+',
                m if m & 3 != 0 => '|',
                _ => '-',
            };
        }
        match mask {
            0 => ' ',
            1..=3 => '│',
            4 | 8 | 12 => '─',
            10 => '┌',
            6 => '┐',
            9 => '└',
            5 => '┘',
            11 => '├',
            7 => '┤',
            14 => '┬',
            13 => '┴',
            15 => '┼',
            _ => ' ',
        }
    }
}

#[cfg(test)]
mod palette_tests {
    use super::*;

    #[test]
    fn heat_256_levels_are_distinct() {
        let mut v = HEAT_256.to_vec();
        v.dedup();
        assert_eq!(v.len(), HEAT_256.len(), "{HEAT_256:?}");
    }

    #[test]
    fn indexed_fallback_keeps_brand_colours_apart() {
        assert_eq!(to_indexed(ACCENT), 29);
        assert_eq!(to_indexed(ACCENT_HI), 42);
        assert!((232..=255).contains(&to_indexed(MUTED)));
        assert!((232..=255).contains(&to_indexed(LINE)));
        assert_ne!(to_indexed(ACCENT), to_indexed(ACCENT_HI));
    }
}
