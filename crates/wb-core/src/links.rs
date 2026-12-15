//! Wikilinks und lokale Markdown-Links finden und umschreiben. Links in Codeblöcken
//! (Fenced, listen-eingerückt, 4-Leerzeichen-eingerückt) und Inline-Code zählen nicht.

use crate::markdown::{self, RawMdLink};
use crate::model::{LinkSyntax, NotePath, WikiLink};

/// Findet alle Wikilinks (`[[…]]` / `![[…]]`). Byte-Bereiche beziehen sich auf `text`.
/// Codeblöcke und Inline-Code werden per `pulldown-cmark` ausgeschlossen (O(N)).
pub fn parse_wikilinks(text: &str) -> Vec<WikiLink> {
    let code_ranges = markdown::code_exclusion_ranges(text);
    parse_wikilinks_with_ranges(text, 0, 1, &code_ranges)
}

/// Byte-genaue Wikilink-Suche strikt außerhalb sortierter, nicht überlappender Codebereiche
/// (`code_ranges`, relativ zu `body`). Läuft mit monoton vorrückendem Cursor in O(N).
pub(crate) fn parse_wikilinks_with_ranges(
    body: &str,
    base_offset: usize,
    base_line: u32,
    code_ranges: &[(usize, usize)],
) -> Vec<WikiLink> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    let mut code_idx = 0usize;
    for (idx, raw_line) in body.split_inclusive('\n').enumerate() {
        let line_no = base_line + idx as u32;
        let line = raw_line.trim_end_matches(['\n', '\r']);
        let line_start = offset;
        let line_end = line_start + line.len();
        offset += raw_line.len();

        while code_idx < code_ranges.len() && code_ranges[code_idx].1 <= line_start {
            code_idx += 1;
        }
        // Schneller Pfad: gesamte Zeile liegt in einem Codeblock.
        if code_idx < code_ranges.len() && code_ranges[code_idx].0 <= line_start && code_ranges[code_idx].1 >= line_end {
            continue;
        }

        let b = line.as_bytes();
        let mut i = 0usize;
        while i + 1 < b.len() {
            let abs_pos = line_start + i;
            while code_idx < code_ranges.len() && code_ranges[code_idx].1 <= abs_pos {
                code_idx += 1;
            }
            if code_idx < code_ranges.len() && abs_pos >= code_ranges[code_idx].0 {
                // Direkt hinter den aktuellen Codebereich springen.
                i = (code_ranges[code_idx].1 - line_start).min(b.len());
                continue;
            }
            if b[i] == b'['
                && b[i + 1] == b'['
                && !(i > 0 && b[i - 1] == b'\\')
                && let Some(rel_end) = line[i + 2..].find("]]")
            {
                let end = i + 2 + rel_end + 2;
                let abs_end = line_start + end;
                // Kein Wikilink, wenn zwischen `[[` und `]]` ein Inline-Code-Span beginnt.
                let overlaps_code = code_idx < code_ranges.len() && code_ranges[code_idx].0 < abs_end;
                let inner = &line[i + 2..i + 2 + rel_end];
                if !overlaps_code && !inner.is_empty() && !inner.contains('[') {
                    let embed = i > 0 && b[i - 1] == b'!';
                    let start = if embed { i - 1 } else { i };
                    let (target_part, alias, escaped_pipe) = match inner.find('|') {
                        Some(p) => {
                            let (t, esc) = match inner[..p].strip_suffix('\\') {
                                Some(t) => (t, true),
                                None => (&inner[..p], false),
                            };
                            (t, Some(inner[p + 1..].trim().to_string()), esc)
                        }
                        None => (inner, None, false),
                    };
                    let (target, heading) = match target_part.find('#') {
                        Some(h) => (&target_part[..h], Some(target_part[h + 1..].trim().to_string())),
                        None => (target_part, None),
                    };
                    out.push(WikiLink {
                        target: target.trim().to_string(),
                        heading: heading.filter(|h| !h.is_empty()),
                        alias: alias.filter(|a| !a.is_empty()),
                        embed,
                        escaped_pipe,
                        line: line_no,
                        start: base_offset + line_start + start,
                        end: base_offset + line_start + end,
                        syntax: LinkSyntax::Wiki,
                    });
                    i = end;
                    continue;
                }
            }
            i += 1;
        }
    }
    out
}

/// Extrahiert lokale `.md`- und endungslose relative Markdown-Links `[Label](ziel.md#H)`
/// per `pulldown-cmark`. Externe URIs (`http://`, `https://`, `mailto:`, `file:`, …) und
/// Asset-/Code-Endungen (`.png`, `.pdf`, `.rs`, `.json`, …) werden ignoriert.
pub fn parse_markdown_links(text: &str, source_path: Option<&NotePath>) -> Vec<WikiLink> {
    let all = markdown::lines(text);
    let parsed = markdown::parse_body(&all, text, 1);
    markdown_links_from_raw(&parsed.md_links, 0, source_path)
}

pub(crate) fn markdown_links_from_raw(raw: &[RawMdLink], base_offset: usize, source_path: Option<&NotePath>) -> Vec<WikiLink> {
    let mut out = Vec::new();
    for item in raw {
        let Some((target, heading)) = parse_local_md_dest(&item.dest_url, source_path) else {
            continue;
        };
        let alias = item.label.trim();
        let alias = (!alias.is_empty()).then(|| alias.to_string());
        out.push(WikiLink {
            target,
            heading,
            alias,
            embed: false,
            escaped_pipe: false,
            line: item.line,
            start: base_offset + item.start,
            end: base_offset + item.end,
            syntax: LinkSyntax::Markdown,
        });
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut buf = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            buf.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        buf.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn strip_md_or_markdown(s: &str) -> &str {
    if s.len() >= 3 && s.as_bytes()[s.len() - 3..].eq_ignore_ascii_case(b".md") {
        &s[..s.len() - 3]
    } else if s.len() >= 9 && s.as_bytes()[s.len() - 9..].eq_ignore_ascii_case(b".markdown") {
        &s[..s.len() - 9]
    } else {
        s
    }
}

fn is_local_note_path(path: &str) -> bool {
    if path.is_empty() {
        return true; // reiner Anker `#Abschnitt` auf dieselbe Notiz
    }
    if path.ends_with('/') {
        return false; // Ordnerlink
    }
    let last = path.rsplit('/').next().unwrap_or(path);
    if last.is_empty() || last == "." || last == ".." || last.starts_with('.') {
        return false;
    }
    let Some(dot) = last.rfind('.') else {
        return true; // endungsloser relativer Notizlink
    };
    let ext = &last[dot + 1..];
    if ext.is_empty() {
        return false;
    }
    if ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown") {
        return true;
    }
    // Reine Ziffern (z. B. `Release 2.0`) oder Leerzeichen nach Punkt gelten nicht als Asset-Endung.
    ext.bytes().all(|b| b.is_ascii_digit()) || ext.contains(' ')
}

fn resolve_dot_segments(joined: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

fn parse_local_md_dest(dest_url: &str, source_path: Option<&NotePath>) -> Option<(String, Option<String>)> {
    let trimmed = dest_url.trim();
    if trimmed.is_empty() || trimmed.starts_with("//") {
        return None;
    }
    let (before_frag, frag) = match trimmed.split_once('#') {
        Some((a, b)) => (a, Some(percent_decode(b).trim().to_string()).filter(|h| !h.is_empty())),
        None => (trimmed, None),
    };
    let before_query = before_frag.split('?').next().unwrap_or(before_frag).trim();
    if let Some(colon) = before_query.find(':')
        && !before_query[..colon].contains('/')
    {
        // URI-Schema (`http:`, `https:`, `mailto:`, `file:`, `obsidian:`, …) oder Laufwerk (`C:`, `G:`)
        return None;
    }
    let decoded = percent_decode(before_query).replace('\\', "/");
    let decoded = decoded.trim();
    if decoded.is_empty() && frag.is_none() {
        return None;
    }
    if !is_local_note_path(decoded) {
        return None;
    }
    if decoded.is_empty() {
        return Some((String::new(), frag));
    }
    let no_ext = strip_md_or_markdown(decoded);
    let target = if let Some(root_rel) = no_ext.strip_prefix('/') {
        resolve_dot_segments(root_rel).unwrap_or_else(|| root_rel.to_string())
    } else if no_ext.starts_with("./") || no_ext.starts_with("../") {
        match source_path {
            Some(src) => {
                let folder = src.folder();
                let joined = if folder.is_empty() { no_ext.to_string() } else { format!("{folder}/{no_ext}") };
                resolve_dot_segments(&joined).unwrap_or_else(|| no_ext.to_string())
            }
            None => no_ext.to_string(),
        }
    } else {
        no_ext.to_string()
    };
    Some((target, frag))
}

/// Codezaun ``` oder ~~~ (bis drei Leerzeichen Einrückung): Zeichen und Länge.
pub(crate) fn fence_marker(line: &str) -> Option<(u8, usize)> {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return None;
    }
    let b = t.as_bytes();
    let ch = *b.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let n = b.iter().take_while(|&&c| c == ch).count();
    if n >= 3 { Some((ch, n)) } else { None }
}

impl WikiLink {
    /// Link als Text mit neuem Ziel; Überschrift, Alias, Embed und Tabellen-Escape bleiben.
    pub fn render_with_target(&self, target: &str) -> String {
        let mut s = String::new();
        if self.embed {
            s.push('!');
        }
        s.push_str("[[");
        s.push_str(target);
        if let Some(h) = &self.heading {
            s.push('#');
            s.push_str(h);
        }
        if let Some(a) = &self.alias {
            s.push_str(if self.escaped_pipe { "\\|" } else { "|" });
            s.push_str(a);
        }
        s.push_str("]]");
        s
    }
}

/// Schreibt Links um. `f` liefert für einen Link den neuen Linktext (ganz, mit `[[ ]]`)
/// oder `None` (unverändert). Alles andere bleibt bytegleich.
pub fn rewrite_wikilinks(text: &str, mut f: impl FnMut(&WikiLink) -> Option<String>) -> String {
    let links = parse_wikilinks(text);
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for l in &links {
        if let Some(rep) = f(l) {
            out.push_str(&text[pos..l.start]);
            out.push_str(&rep);
            pos = l.end;
        }
    }
    out.push_str(&text[pos..]);
    out
}

/// Ziel eines Links ohne `.md`, mit `/`, NFC (zum Auflösen).
pub fn normalize_target(target: &str) -> String {
    crate::model::path_key(target)
}

/// Zerlegt ein lokales Markdown-Linkziel (`dest_url`) gegen `source_path` in `(target, heading)`.
pub(crate) fn parse_local_md_dest_pub(dest_url: &str, source_path: Option<&NotePath>) -> Option<(String, Option<String>)> {
    parse_local_md_dest(dest_url, source_path)
}

/// Percent-kodiert Zeichen, die eine Markdown-Link-Destination `[Label](dest)` brechen würden.
fn percent_encode_md_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    for ch in path.chars() {
        match ch {
            ' ' => out.push_str("%20"),
            '%' => out.push_str("%25"),
            '(' => out.push_str("%28"),
            ')' => out.push_str("%29"),
            '#' => out.push_str("%23"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            _ => out.push(ch),
        }
    }
    out
}

/// Berechnet eine relative Markdown-Link-Destination von `src_note` nach `dst_note` und bewahrt
/// Stil (`.md`/`.markdown`/endungslos, führendes `/` oder `./`) sowie `#Anker` und `?Query`.
pub(crate) fn relative_md_dest(src_note: &NotePath, dst_note: &NotePath, orig_dest_url: &str) -> String {
    let trimmed = orig_dest_url.trim();
    let (before_frag, frag_part) = match trimmed.split_once('#') {
        Some((a, b)) => (a, Some(b)),
        None => (trimmed, None),
    };
    let (path_raw, query_part) = match before_frag.split_once('?') {
        Some((a, b)) => (a, Some(b)),
        None => (before_frag, None),
    };
    let path_norm = path_raw.replace('\\', "/");
    let ext = if path_norm.len() >= 9 && path_norm.as_bytes()[path_norm.len() - 9..].eq_ignore_ascii_case(b".markdown") {
        &path_norm[path_norm.len() - 9..]
    } else if path_norm.len() >= 3 && path_norm.as_bytes()[path_norm.len() - 3..].eq_ignore_ascii_case(b".md") {
        &path_norm[path_norm.len() - 3..]
    } else {
        ""
    };
    let dst_file = format!("{}{}", dst_note.without_ext(), ext);
    let new_path = if path_norm.starts_with('/') {
        format!("/{dst_file}")
    } else {
        let src_segs: Vec<&str> = if src_note.folder().is_empty() { Vec::new() } else { src_note.folder().split('/').collect() };
        let dst_dir_segs: Vec<&str> = if dst_note.folder().is_empty() { Vec::new() } else { dst_note.folder().split('/').collect() };
        let mut common = 0usize;
        while common < src_segs.len() && common < dst_dir_segs.len() && src_segs[common].eq_ignore_ascii_case(dst_dir_segs[common]) {
            common += 1;
        }
        let up = src_segs.len() - common;
        let down = &dst_dir_segs[common..];
        let leaf = format!("{}{}", dst_note.stem(), ext);
        let mut parts: Vec<&str> = Vec::with_capacity(up + down.len() + 1);
        parts.extend(std::iter::repeat_n("..", up));
        parts.extend_from_slice(down);
        parts.push(&leaf);
        let rel = parts.join("/");
        if up == 0 && (!down.is_empty() || path_norm.starts_with("./")) {
            format!("./{rel}")
        } else {
            rel
        }
    };
    let mut out = percent_encode_md_path(&new_path);
    if let Some(q) = query_part {
        out.push('?');
        out.push_str(q);
    }
    if let Some(f) = frag_part {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// Ersetzt in einem einzelnen Inline-Markdown-Link `[Label](dest "title")` nur den
/// Ziel-Span `dest` (erhält Label, Formatierung, optionalen Titel und Leerzeichen).
pub(crate) fn rewrite_inline_md_link_dest(raw_link: &str, new_dest: &str) -> Option<String> {
    if !raw_link.starts_with('[') || !raw_link.ends_with(')') {
        return None;
    }
    let bytes = raw_link.as_bytes();
    // Passendes `]` zum öffnenden `[` finden (beachtet Escapes, verschachtelte `[…]` und Backticks).
    let mut i = 1usize;
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => {
                let mut ticks = 0usize;
                while i + ticks < bytes.len() && bytes[i + ticks] == b'`' {
                    ticks += 1;
                }
                i += ticks;
                while i < bytes.len() {
                    if bytes[i] == b'`' {
                        let mut k = 0usize;
                        while i + k < bytes.len() && bytes[i + k] == b'`' {
                            k += 1;
                        }
                        i += k;
                        if k == ticks {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    if depth != 0 || bytes.get(i) != Some(&b'(') {
        return None;
    }
    let mut pos = i + 1;
    let end_paren = bytes.len() - 1;
    while pos < end_paren && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    let (dest_start, dest_end, angle) = if pos < end_paren && bytes[pos] == b'<' {
        let mut p = pos + 1;
        while p < end_paren {
            if bytes[p] == b'\\' {
                p += 1;
                if p < end_paren {
                    p += raw_link[p..end_paren].chars().next().map_or(0, char::len_utf8);
                }
                continue;
            }
            if bytes[p] == b'>' {
                break;
            }
            p += 1;
        }
        if p >= end_paren || bytes[p] != b'>' {
            return None;
        }
        (pos, p + 1, true)
    } else {
        let mut p = pos;
        let mut paren_depth = 0usize;
        while p < end_paren {
            match bytes[p] {
                b'\\' => {
                    p += 1;
                    if p < end_paren {
                        p += raw_link[p..end_paren].chars().next().map_or(0, char::len_utf8);
                    }
                }
                b'(' => {
                    paren_depth += 1;
                    p += 1;
                }
                b')' => {
                    if paren_depth == 0 {
                        break;
                    }
                    paren_depth -= 1;
                    p += 1;
                }
                c if c.is_ascii_whitespace() => break,
                _ => p += 1,
            }
        }
        (pos, p.min(end_paren), false)
    };
    let mut out = String::with_capacity(raw_link.len() + new_dest.len());
    out.push_str(&raw_link[..dest_start]);
    if angle {
        out.push('<');
        out.push_str(new_dest);
        out.push('>');
    } else {
        out.push_str(new_dest);
    }
    out.push_str(&raw_link[dest_end..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_links_with_alias_heading_embed() {
        let t = "a [[Projects/X/00 Overview|X]] b ![[Bild.png]]\n| [[T\\|Alias]] |\n[[N#Stand (2026)]]";
        let l = parse_wikilinks(t);
        assert_eq!(l.len(), 4);
        assert_eq!(l[0].target, "Projects/X/00 Overview");
        assert_eq!(l[0].alias.as_deref(), Some("X"));
        assert!(l[1].embed);
        assert!(l[2].escaped_pipe);
        assert_eq!(l[2].target, "T");
        assert_eq!(l[3].heading.as_deref(), Some("Stand (2026)"));
        assert_eq!(l[3].line, 3);
        assert_eq!(&t[l[0].start..l[0].end], "[[Projects/X/00 Overview|X]]");
    }

    #[test]
    fn skips_code() {
        let t = "`[[nein]]` ja [[ja]]\n```\n[[nein2]]\n```\n``x [[nein3]] ``";
        let l = parse_wikilinks(t);
        assert_eq!(l.iter().map(|x| x.target.as_str()).collect::<Vec<_>>(), ["ja"]);
    }

    #[test]
    fn skips_indented_and_list_fenced_and_multiline_code() {
        let t = "\
Absatz mit [[Ok1]].

    [[Indented4Spaces]]

- Listenpunkt:

  ```
  [[ListFenced]]
  ```

Hier `mehrzeiliger
[[InlineMultiline]]
code` und [[Ok2]].
";
        let l = parse_wikilinks(t);
        assert_eq!(l.iter().map(|x| x.target.as_str()).collect::<Vec<_>>(), ["Ok1", "Ok2"]);
    }

    #[test]
    fn parses_local_markdown_links_and_ignores_external_and_assets() {
        let src = NotePath::new("Projects/Alpha/Sub/Doc.md");
        let t = "\
Siehe [Andere](../Other.md#Stand), [Geschwister](./Sib), [Mit Leerzeichen](My%20Note.md#Abschnitt%201), [Intern](#Lokal).
Ignoriert: [Web](https://example.org/a.md), [Http](http://localhost:8080/x), [Mail](mailto:a@b.de), [Datei](file:///C:/x.md),
[Bild](pic.png), [Foto](photo.jpg), [Vektor](icon.svg), [PDF](doc.pdf), [Skript](run.ps1),
[Rust](main.rs), [JSON](data.json), [TOML](Cargo.toml), [Bin](tool.exe), ![Embed](img.png).
Code: `[No](ignored.md)`

    [Indented](ignored2.md)
";
        let l = parse_markdown_links(t, Some(&src));
        let got: Vec<_> = l.iter().map(|x| (x.target.as_str(), x.heading.as_deref(), x.alias.as_deref(), x.syntax)).collect();
        assert_eq!(
            got,
            [
                ("Projects/Alpha/Other", Some("Stand"), Some("Andere"), LinkSyntax::Markdown),
                ("Projects/Alpha/Sub/Sib", None, Some("Geschwister"), LinkSyntax::Markdown),
                ("My Note", Some("Abschnitt 1"), Some("Mit Leerzeichen"), LinkSyntax::Markdown),
                ("", Some("Lokal"), Some("Intern"), LinkSyntax::Markdown),
            ]
        );
    }

    #[test]
    fn rewrite_keeps_rest() {
        let t = "vor [[Alt|A]] mitte [[Bleibt]] ende\n| [[Alt\\|B]] |";
        let out = rewrite_wikilinks(t, |l| (l.target == "Alt").then(|| l.render_with_target("Neu/Ort")));
        assert_eq!(out, "vor [[Neu/Ort|A]] mitte [[Bleibt]] ende\n| [[Neu/Ort\\|B]] |");
    }

    #[test]
    fn relative_md_dest_and_inline_rewrite_preserve_style_and_anchors() {
        let src_same = NotePath::new("Projects/Alpha/00 Overview.md");
        let src_sub = NotePath::new("Projects/Alpha/Sub/Doc.md");
        let dst_same = NotePath::new("Projects/Alpha/Neu Name.md");
        let dst_other = NotePath::new("Projects/Beta/Ziel.md");

        assert_eq!(relative_md_dest(&src_same, &dst_same, "Alt.md"), "Neu%20Name.md");
        assert_eq!(relative_md_dest(&src_same, &dst_same, "./Alt.md#Stand"), "./Neu%20Name.md#Stand");
        assert_eq!(relative_md_dest(&src_same, &dst_same, "./Alt"), "./Neu%20Name");
        assert_eq!(relative_md_dest(&src_sub, &dst_same, "../Alt.md#A%201"), "../Neu%20Name.md#A%201");
        assert_eq!(relative_md_dest(&src_same, &dst_other, "./Alt.md"), "../Beta/Ziel.md");
        assert_eq!(relative_md_dest(&src_same, &dst_other, "/Projects/Alpha/Alt.md"), "/Projects/Beta/Ziel.md");

        assert_eq!(
            rewrite_inline_md_link_dest("[**Bold** `code`](Alt.md \"Titel\")", "Neu%20Name.md").as_deref(),
            Some("[**Bold** `code`](Neu%20Name.md \"Titel\")")
        );
        assert_eq!(
            rewrite_inline_md_link_dest("[Label](<Alt Name.md#Stand>)", "Neu%20Name.md#Stand").as_deref(),
            Some("[Label](<Neu%20Name.md#Stand>)")
        );
        // Malformed trailing backslash and escaped multi-byte UTF-8 must never panic or drop `)`
        assert_eq!(rewrite_inline_md_link_dest("[a](foo\\)", "bar.md").as_deref(), Some("[a](bar.md)"));
        assert_eq!(rewrite_inline_md_link_dest("[a](foo\\ä)", "bar.md").as_deref(), Some("[a](bar.md)"));
        assert_eq!(rewrite_inline_md_link_dest("[a](<foo\\>)", "bar.md"), None);
        assert_eq!(rewrite_inline_md_link_dest("[a](<foo\\ä>)", "bar.md").as_deref(), Some("[a](<bar.md>)"));
    }
}
