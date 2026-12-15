//! Textwerkzeuge: Normalisierung, Faltung, Wortzerlegung, Stämme DE/EN, Tokenschätzung, Sätze.

use rust_stemmers::{Algorithm, Stemmer};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

/// Unicode-NFC.
pub fn nfc(s: &str) -> String {
    if s.is_ascii() { s.to_string() } else { s.nfc().collect() }
}

/// Faltung für Vergleich und Index: klein, diakritische Zeichen weg (ä→a, é→e), ß→ss,
/// und die deutschen Umschreibungen ae/oe/ue → a/o/u. Wird auf Index und Anfrage gleich
/// angewandt, deshalb finden `Größe`, `groesse` und `Grosse` dasselbe.
pub fn fold(s: &str) -> String {
    let mut tmp = String::with_capacity(s.len());
    if s.is_ascii() {
        tmp.push_str(&s.to_ascii_lowercase());
    } else {
        for c in s.nfd() {
            if is_combining_mark(c) {
                continue;
            }
            match c {
                'ß' | 'ẞ' => tmp.push_str("ss"),
                'æ' | 'Æ' => tmp.push_str("ae"),
                'ø' | 'Ø' => tmp.push('o'),
                _ => tmp.extend(c.to_lowercase()),
            }
        }
    }
    // ae/oe/ue → a/o/u
    let mut out = String::with_capacity(tmp.len());
    let mut prev: Option<char> = None;
    for c in tmp.chars() {
        if c == 'e' && matches!(prev, Some('a' | 'o' | 'u')) {
            prev = Some('e');
            continue;
        }
        out.push(c);
        prev = Some(c);
    }
    out
}

/// Verlustfreie Oberflächen-Faltung für `body_exact`, `note_fts` und das Tippfehler-Vokabular:
/// kleingeschrieben, diakritische Zeichen entfernt (ä→a, é→e), ß→ss, æ→ae, œ→oe, ø→o —
/// **ohne** destruktives Entfernen von `ae`/`oe`/`ue` (so bleibt `Quelle` `quelle`, nicht `qulle`).
pub fn fold_clean(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(s.len());
    for c in s.nfd() {
        if is_combining_mark(c) {
            continue;
        }
        match c {
            'ß' | 'ẞ' => out.push_str("ss"),
            'æ' | 'Æ' => out.push_str("ae"),
            'œ' | 'Œ' => out.push_str("oe"),
            'ø' | 'Ø' => out.push('o'),
            _ => out.extend(c.to_lowercase()),
        }
    }
    out
}

/// Deutsche Umlaut-Umschreibung (ä→ae, ö→oe, ü→ue, ß→ss, sonstige Diakritika weg, klein).
/// Liefert für `Größe` → `groesse`, `Bäume` → `baeume`, `Quelle` → `quelle`.
pub fn transliterate_umlauts(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let norm = nfc(s);
    let mut out = String::with_capacity(norm.len() + 4);
    for c in norm.chars() {
        match c {
            'ä' | 'Ä' => out.push_str("ae"),
            'ö' | 'Ö' => out.push_str("oe"),
            'ü' | 'Ü' => out.push_str("ue"),
            'ß' | 'ẞ' => out.push_str("ss"),
            'æ' | 'Æ' => out.push_str("ae"),
            'œ' | 'Œ' => out.push_str("oe"),
            'ø' | 'Ø' => out.push('o'),
            _ => {
                for d in c.nfd() {
                    if !is_combining_mark(d) {
                        out.extend(d.to_lowercase());
                    }
                }
            }
        }
    }
    out
}

/// Wortzeichen: Buchstaben und Ziffern.
#[inline]
pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric()
}

/// Wörter mit Byte-Anfang. Trennt an allem, was kein Buchstabe und keine Ziffer ist.
pub fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut iter = text.char_indices().peekable();
    std::iter::from_fn(move || {
        loop {
            let (start, c) = iter.next()?;
            if !is_word_char(c) {
                continue;
            }
            let mut end = start + c.len_utf8();
            while let Some(&(i, c2)) = iter.peek() {
                if is_word_char(c2) {
                    end = i + c2.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            return Some((start, &text[start..end]));
        }
    })
}

/// Erkanntes Such- bzw. Indextoken samt Byte-Spanne und kodierter Oberflächenform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScannedToken<'a> {
    pub start: usize,
    pub end: usize,
    pub raw: &'a str,
    pub exact: String,
    pub is_code_tok: bool,
}

fn prev_is_alnum(text: &str, byte_idx: usize) -> bool {
    text[..byte_idx].chars().next_back().is_some_and(is_word_char)
}

fn next_is_alpha(text: &str, byte_idx: usize) -> bool {
    text[byte_idx..].chars().next().is_some_and(|c| c.is_alphabetic())
}

/// Zerlegt Text symmetrisch (für Index und Anfrage) in Oberflächen-Tokens:
/// - Kodiert `C++`→`cpp_tok`, `C#`→`csharp_tok`, `F#`→`fsharp_tok`, `.NET`→`dotnet_tok`
/// - Bewahrt gepunktete Versions-Tokens (`3.3.5a`→`3_3_5a`, `v1.2.3`→`v1_2_3`, `2.1`→`2_1`)
/// - Faltet normale Wörter verlustfrei via [`fold_clean`].
pub fn scan_tokens(text: &str) -> Vec<ScannedToken<'_>> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        // .NET (nur wenn kein Wortzeichen davor und kein Buchstabe direkt danach)
        if b == b'.'
            && !prev_is_alnum(text, i)
            && i + 4 <= bytes.len()
            && bytes[i..i + 4].eq_ignore_ascii_case(b".net")
            && !next_is_alpha(text, i + 4)
        {
            out.push(ScannedToken {
                start: i,
                end: i + 4,
                raw: &text[i..i + 4],
                exact: "dotnet_tok".to_string(),
                is_code_tok: true,
            });
            i += 4;
            continue;
        }
        // C++, C#, F#
        if !prev_is_alnum(text, i) {
            if b.eq_ignore_ascii_case(&b'c')
                && bytes.get(i + 1..i + 3) == Some(b"++")
                && bytes.get(i + 3) != Some(&b'+')
                && !next_is_alpha(text, i + 3)
            {
                out.push(ScannedToken {
                    start: i,
                    end: i + 3,
                    raw: &text[i..i + 3],
                    exact: "cpp_tok".to_string(),
                    is_code_tok: true,
                });
                i += 3;
                continue;
            }
            if b.eq_ignore_ascii_case(&b'c')
                && bytes.get(i + 1) == Some(&b'#')
                && bytes.get(i + 2) != Some(&b'#')
                && !next_is_alpha(text, i + 2)
            {
                out.push(ScannedToken {
                    start: i,
                    end: i + 2,
                    raw: &text[i..i + 2],
                    exact: "csharp_tok".to_string(),
                    is_code_tok: true,
                });
                i += 2;
                continue;
            }
            if b.eq_ignore_ascii_case(&b'f')
                && bytes.get(i + 1) == Some(&b'#')
                && bytes.get(i + 2) != Some(&b'#')
                && !next_is_alpha(text, i + 2)
            {
                out.push(ScannedToken {
                    start: i,
                    end: i + 2,
                    raw: &text[i..i + 2],
                    exact: "fsharp_tok".to_string(),
                    is_code_tok: true,
                });
                i += 2;
                continue;
            }
        }
        // Gepunktete Versions-Tokens: `\d+(\.\d+)+[a-zA-Z0-9]*` oder `v\d+(\.\d+)+[a-zA-Z0-9]*`
        if !prev_is_alnum(text, i)
            && (b.is_ascii_digit()
                || (b.eq_ignore_ascii_case(&b'v') && bytes.get(i + 1).is_some_and(|x| x.is_ascii_digit())))
        {
            let mut j = i;
            if b.eq_ignore_ascii_case(&b'v') {
                j += 1;
            }
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let mut dots = 0usize;
            while j + 1 < bytes.len() && bytes[j] == b'.' && bytes[j + 1].is_ascii_digit() {
                dots += 1;
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_alphanumeric() {
                    j += 1;
                }
            }
            if dots > 0 {
                let raw = &text[i..j];
                let exact = fold_clean(raw).replace('.', "_");
                out.push(ScannedToken { start: i, end: j, raw, exact, is_code_tok: true });
                i = j;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        if is_word_char(ch) {
            let start = i;
            i += ch.len_utf8();
            while i < bytes.len() {
                let c2 = text[i..].chars().next().unwrap();
                if is_word_char(c2) {
                    i += c2.len_utf8();
                } else {
                    break;
                }
            }
            let raw = &text[start..i];
            let exact = fold_clean(raw);
            out.push(ScannedToken { start, end: i, raw, exact, is_code_tok: false });
        } else {
            i += ch.len_utf8();
        }
    }
    out
}

/// Zerlegt Text in Indexformen: je Wort die gefaltete Form und die gefalteten Stämme
/// (deutsch und englisch), ohne Doppelte.
pub struct Analyzer {
    de: Stemmer,
    en: Stemmer,
}

impl Default for Analyzer {
    fn default() -> Self {
        Analyzer::new()
    }
}

impl Analyzer {
    pub fn new() -> Self {
        Analyzer { de: Stemmer::create(Algorithm::German), en: Stemmer::create(Algorithm::English) }
    }

    /// Formen eines Wortes: [gefaltet, Stamm DE, Stamm EN], Doppelte entfernt, Reihenfolge fest.
    pub fn forms(&self, word: &str) -> Vec<String> {
        let lower = word.to_lowercase();
        let f = fold(&lower);
        let mut out = vec![f];
        if lower.chars().any(|c| c.is_alphabetic()) && lower.chars().count() > 2 {
            let d = fold(&self.de.stem(&lower));
            let e = fold(&self.en.stem(&lower));
            if !out.contains(&d) && !d.is_empty() {
                out.push(d);
            }
            if !out.contains(&e) && !e.is_empty() {
                out.push(e);
            }
        }
        out
    }

    /// Verlustfreie Oberflächen- und Umlaut-Varianten eines Wortes (ohne Snowball-Stämme).
    pub fn surface_forms(&self, word: &str) -> Vec<String> {
        let clean = fold_clean(word);
        let mut out = vec![clean];
        let f = fold(word);
        if !f.is_empty() && !out.contains(&f) {
            out.push(f);
        }
        let tr = transliterate_umlauts(word);
        if !tr.is_empty() && !out.contains(&tr) {
            out.push(tr);
        }
        out
    }

    /// Alle Stamm- und Umschreibungsformen eines Wortes für `body_stems` (DE/EN-Stämme +
    /// verlustfreie und Umlaut-Varianten, ohne Doppelte).
    pub fn stem_forms(&self, word: &str) -> Vec<String> {
        let lower = word.to_lowercase();
        let mut out = self.surface_forms(word);
        if lower.chars().any(|c| c.is_alphabetic()) && lower.chars().count() > 2 {
            for stemmed in [self.de.stem(&lower), self.en.stem(&lower)] {
                let sc = fold_clean(&stemmed);
                if !sc.is_empty() && !out.contains(&sc) {
                    out.push(sc);
                }
                let sf = fold(&stemmed);
                if !sf.is_empty() && !out.contains(&sf) {
                    out.push(sf);
                }
            }
        }
        out
    }

    /// Indextext: alle Formen aller Wörter, durch Leerzeichen getrennt (Altschnittstelle).
    pub fn index_text(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len() * 2);
        for (_, w) in words(text) {
            for f in self.forms(w) {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&f);
            }
        }
        out
    }

    /// 1:1-Oberflächen-Indextext für `body_exact`, `heading`, `breadcrumb` und `note_fts`:
    /// behält Wortpositionen für FTS5-Phrasen/`NEAR` und kodiert Technik-Tokens symmetrisch.
    pub fn index_exact_text(&self, text: &str) -> String {
        let toks = scan_tokens(text);
        let mut out = String::with_capacity(text.len());
        for t in toks {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&t.exact);
        }
        out
    }

    /// Stamm- und Umschreibungs-Indextext für `sec_fts.body_stems`:
    /// DE/EN-Snowball-Stämme, deutsche Umlaut-Umschreibungen, Bindestrich-Verbindungen (`gpt_4o`)
    /// und Versions-Aliase (`v1_2_3` → `1_2_3`), getrennt von `body_exact`.
    pub fn index_stem_text(&self, text: &str) -> String {
        let toks = scan_tokens(text);
        let mut out = String::with_capacity(text.len() * 2);
        let push = |out: &mut String, s: &str| {
            if s.is_empty() {
                return;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(s);
        };
        let mut idx = 0usize;
        while idx < toks.len() {
            let t = &toks[idx];
            if t.is_code_tok {
                push(&mut out, &t.exact);
                if let Some(stripped) = t.exact.strip_prefix('v')
                    && stripped.as_bytes().first().is_some_and(|b| b.is_ascii_digit())
                {
                    push(&mut out, stripped);
                }
            } else {
                for f in self.stem_forms(t.raw) {
                    push(&mut out, &f);
                }
            }
            // Bindestrich-Ketten (`gpt-4o`, `Windows-PC`, `claude-3-5`) zusätzlich als
            // verbundenes Token (`gpt_4o`, `windows_pc`) in `body_stems` hinterlegen.
            if idx + 1 < toks.len() && text.get(t.end..toks[idx + 1].start) == Some("-") {
                let start_idx = idx;
                let mut end_idx = idx + 1;
                while end_idx + 1 < toks.len() && text.get(toks[end_idx].end..toks[end_idx + 1].start) == Some("-") {
                    end_idx += 1;
                }
                if start_idx == 0 || text.get(toks[start_idx - 1].end..t.start) != Some("-") {
                    let joined: String = toks[start_idx..=end_idx].iter().map(|x| x.exact.as_str()).collect::<Vec<_>>().join("_");
                    push(&mut out, &joined);
                }
            }
            idx += 1;
        }
        out
    }
}

/// Geschätzte Token: Zeichen / 3,5, aufgerundet (Formel steht in `wb --help`).
pub fn estimate_tokens(s: &str) -> u32 {
    let chars = s.chars().count() as u64;
    (chars * 2).div_ceil(7) as u32
}

/// Füllwörter (deutsch und englisch, ~185 Einträge, gefaltet/clean), die in Anfragen ignoriert
/// werden, solange andere Begriffe übrig bleiben.
pub fn is_stopword(folded: &str) -> bool {
    // Alphabetisch sortiert für schnelle Binärsuche.
    const SW: &[&str] = &[
        "a", "ab", "aber", "about", "above", "after", "again", "against", "all", "alle", "allem", "allen",
        "aller", "alles", "already", "als", "also", "although", "am", "an", "and", "andere", "anderem",
        "anderen", "anderer", "anderes", "any", "are", "as", "at", "auch", "auf", "aus", "be", "because",
        "been", "before", "bei", "beim", "being", "below", "bereits", "between", "bevor", "bin", "bis",
        "bist", "bloss", "both", "but", "by", "can", "could", "da", "dabei", "dadurch", "dafuer", "dafur",
        "dagegen", "daher", "damit", "danach", "daneben", "dann", "daran", "darauf", "daraus", "darf",
        "darin", "daruber", "darueber", "darum", "darunter", "das", "dass", "davon", "davor", "dazu",
        "dazwischen", "dein", "deine", "dem", "den", "denn", "der", "des", "dich", "did", "die", "dies",
        "diese", "diesem", "diesen", "dieser", "dieses", "dir", "do", "doch", "does", "doing", "dort",
        "du", "duerfen", "durch", "durfen", "during", "each", "eben", "ein", "eine", "einem", "einen",
        "einer", "eines", "either", "er", "es", "etwa", "euch", "euer", "eure", "even", "falls", "fast",
        "few", "for", "from", "fuer", "fur", "further", "ganz", "gar", "gegen", "gewesen", "habe", "haben",
        "habt", "had", "halt", "has", "hast", "hat", "hatte", "hatten", "have", "having", "he", "her",
        "here", "hers", "herself", "hier", "hierzu", "him", "himself", "hinter", "hinzu", "his", "how",
        "i", "ich", "if", "ihm", "ihn", "ihnen", "ihr", "ihre", "im", "immer", "in", "into", "is", "ist",
        "it", "its", "itself", "ja", "jede", "jedem", "jeden", "jeder", "jedes", "jene", "jener", "jenes",
        "jetzt", "just", "kann", "kein", "keine", "keinem", "keinen", "keiner", "keines", "koennen",
        "konnen", "konnte", "konnten", "mag", "mal", "man", "manche", "mancher", "may", "me", "mehr",
        "mein", "meine", "mich", "might", "mir", "mit", "moegen", "mogen", "more", "most", "muessen",
        "muss", "mussen", "musste", "mussten", "must", "my", "myself", "nach", "nachdem", "near", "neben",
        "nein", "neither", "nicht", "no", "noch", "none", "nor", "not", "now", "nun", "nur", "ob",
        "obwohl", "oder", "of", "off", "oft", "ohne", "on", "once", "only", "onto", "or", "other", "our",
        "ours", "out", "over", "own", "per", "same", "schon", "sehr", "sei", "seid", "seien", "sein",
        "seine", "seit", "selber", "selbst", "shall", "she", "should", "sich", "sie", "since", "sind",
        "so", "solche", "solcher", "solches", "soll", "sollen", "sollte", "sollten", "some", "sondern",
        "sowie", "statt", "still", "such", "than", "that", "the", "their", "theirs", "them", "themselves",
        "then", "there", "these", "they", "this", "those", "though", "through", "to", "too", "trotz",
        "uber", "ueber", "um", "und", "under", "unless", "uns", "unser", "unsere", "unter", "until", "up",
        "upon", "us", "very", "via", "vom", "von", "vor", "waehrend", "wahrend", "wann", "war", "waren",
        "warum", "was", "we", "wegen", "weil", "welche", "welchem", "welchen", "welcher", "welches",
        "wenn", "wer", "werden", "were", "weshalb", "what", "when", "where", "whether", "which", "while",
        "who", "whom", "whose", "why", "wie", "wieder", "wieso", "will", "wir", "wird", "with", "within",
        "without", "wo", "woher", "wohin", "wohl", "wollen", "wollte", "wollten", "worden", "would",
        "wurde", "wurden", "yet", "you", "your", "yours", "zu", "zum", "zur", "zwischen",
    ];
    SW.binary_search(&folded).is_ok()
}

/// Satzgrenzen als Byte-Bereiche. Trennt nach `.`, `!`, `?`, `;`, `:` gefolgt von Leerraum und
/// Großbuchstabe/Ziffer/Markdown-Zeichen, sowie an Zeilenumbrüchen. Respektiert deutsche
/// Ordinalzahlen (`1. Punkt`, `am 15. Dezember`, `im 2. Schritt`) und eine kuratierte
/// Abkürzungsliste (`z. B.`, `u. a.`, `e.g.`, `bzw.`, `vgl.`, `Dr.`), ohne kurze Wörter wie
/// `ok.`, `es.`, `so.` zu verschlucken.
pub fn sentences(text: &str) -> Vec<(usize, usize)> {
    const ABBREV: &[&str] = &[
        "abs", "abzgl", "al", "approx", "apr", "aufl", "aug", "bd", "bzgl", "bzw", "ca", "corp", "dec",
        "dept", "dez", "dr", "ed", "eds", "eg", "est", "etc", "evtl", "exkl", "feb", "ff", "fig", "fr",
        "gb", "gem", "ggf", "hr", "ie", "inc", "inkl", "jan", "jul", "jun", "kap", "lt", "ltd", "mar",
        "max", "mb", "min", "mio", "mr", "mrd", "mrs", "ms", "no", "nov", "nr", "oct", "okt", "pp",
        "prof", "rev", "sek", "sep", "sept", "sog", "st", "std", "str", "tab", "tb", "tel", "tsd",
        "ver", "vgl", "vol", "vs", "zzgl",
    ];
    const MONTHS: &[&str] = &[
        "januar", "februar", "maerz", "marz", "april", "mai", "juni", "juli", "august", "september",
        "oktober", "november", "dezember", "jan", "feb", "mar", "apr", "jun", "jul", "aug", "sep",
        "okt", "nov", "dez",
    ];
    const ORD_PREV: &[&str] = &[
        "ab", "am", "beim", "bis", "das", "dem", "den", "der", "des", "die", "ein", "eine", "einem",
        "einen", "einer", "im", "klasse", "platz", "rang", "seit", "stufe", "teil", "version", "vom",
        "zum",
    ];

    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let push = |out: &mut Vec<(usize, usize)>, s: usize, e: usize| {
        let seg = &text[s..e];
        let trimmed_start = s + (seg.len() - seg.trim_start().len());
        let trimmed_end = e - (seg.len() - seg.trim_end().len());
        if trimmed_end > trimmed_start {
            out.push((trimmed_start, trimmed_end));
        }
    };
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            push(&mut out, start, i);
            start = i + 1;
        } else if matches!(b, b'.' | b'!' | b'?' | b';' | b':') && i + 1 < bytes.len() && bytes[i + 1] == b' ' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] == b' ' {
                j += 1;
            }
            let next = text[j..].chars().next();
            let starts_new = if b == b':' {
                // Doppelpunkt nur bei substantiellem Vorsatz (>= 15 Zeichen) und folgendem Großbuchstaben.
                text[start..i].trim().chars().count() >= 15 && next.is_some_and(|c| c.is_uppercase())
            } else {
                match next {
                    Some(c) => c.is_uppercase() || c.is_ascii_digit() || matches!(c, '-' | '*' | '[' | '`' | '(' | '„' | '"'),
                    None => false,
                }
            };
            let before = &text[start..i];
            let last_word = before.rsplit(|c: char| !c.is_alphanumeric()).next().unwrap_or("");
            let last_clean = fold_clean(last_word);
            let abbrev = b == b'.'
                && ((last_word.chars().count() == 1 && last_word.chars().all(|c| c.is_alphabetic()))
                    || ABBREV.binary_search(&last_clean.as_str()).is_ok());
            // Deutsche Ordinalzahlen (`1. Punkt`, `am 15. Dezember`, `im 2. Schritt`) nicht trennen.
            let ordinal = b == b'.'
                && !last_word.is_empty()
                && last_word.len() <= 2
                && last_word.bytes().all(|c| c.is_ascii_digit())
                && {
                    let trimmed_before = before.trim();
                    if trimmed_before == last_word {
                        true
                    } else {
                        let next_word = text[j..].split(|c: char| !c.is_alphanumeric()).next().unwrap_or("");
                        let next_clean = fold_clean(next_word);
                        let prev_word = trimmed_before
                            .strip_suffix(last_word)
                            .unwrap_or("")
                            .trim_end()
                            .rsplit(|c: char| !c.is_alphanumeric())
                            .next()
                            .unwrap_or("");
                        let prev_clean = fold_clean(prev_word);
                        MONTHS.contains(&next_clean.as_str()) || ORD_PREV.binary_search(&prev_clean.as_str()).is_ok()
                    }
                };
            if starts_new && !abbrev && !ordinal {
                push(&mut out, start, i + 1);
                start = i + 1;
            }
        }
        i += 1;
    }
    push(&mut out, start, bytes.len());
    out
}

/// Levenshtein-Abstand (für Tippfehler gegen den Index-Wortschatz), mit Abbruch über `max`.
pub fn edit_distance(a: &str, b: &str, max: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max {
        return None;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        cur[0] = i;
        let mut row_min = cur[0];
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            row_min = row_min.min(cur[j]);
        }
        if row_min > max {
            return None;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let d = prev[b.len()];
    if d <= max { Some(d) } else { None }
}

/// Beschränkter Optimal-String-Alignment-Abstand (Damerau-Levenshtein mit Nachbar-Vertauschung
/// als Kosten 1) und frühem Abbruch über `max`. Rein clean-room ohne Fremd-Crates.
pub fn osa_distance(a: &str, b: &str, max: usize) -> Option<usize> {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (m, n) = (a.len(), b.len());
    if m.abs_diff(n) > max {
        return None;
    }
    if m == 0 {
        return (n <= max).then_some(n);
    }
    if n == 0 {
        return (m <= max).then_some(m);
    }
    let mut prev2 = vec![0usize; n + 1];
    let mut prev1: Vec<usize> = (0..=n).collect();
    let mut cur = vec![0usize; n + 1];
    for i in 1..=m {
        cur[0] = i;
        let mut row_min = cur[0];
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (prev1[j] + 1).min(cur[j - 1] + 1).min(prev1[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(prev2[j - 2] + 1);
            }
            cur[j] = v;
            row_min = row_min.min(v);
        }
        if row_min > max {
            return None;
        }
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut cur);
    }
    let d = prev1[n];
    (d <= max).then_some(d)
}

/// Kürzt auf höchstens `max` Zeichen an einer Wortgrenze und hängt `…` an.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut end = s.char_indices().nth(max).map(|(i, _)| i).unwrap_or(s.len());
    if let Some(sp) = s[..end].rfind(' ')
        && sp > end / 2 {
            end = sp;
        }
    format!("{}…", s[..end].trim_end())
}

/// Fasst Leerraum zu einem Leerzeichen zusammen.
pub fn squash_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut ws = false;
    for c in s.chars() {
        if c.is_whitespace() {
            ws = true;
        } else {
            if ws && !out.is_empty() {
                out.push(' ');
            }
            ws = false;
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_umlauts_and_transliteration() {
        assert_eq!(fold("Größe"), "grosse");
        assert_eq!(fold("groesse"), "grosse");
        assert_eq!(fold("GRÜN"), "grun");
        assert_eq!(fold("gruen"), "grun");
        assert_eq!(fold("Café"), "cafe");
        // NFD-Eingabe faltet wie NFC
        assert_eq!(fold("Gro\u{0308}sse"), fold("Grösse"));
    }

    #[test]
    fn words_split() {
        let w: Vec<_> = words("karte-pro-mcp, gitter_treiber.py: Kartenansicht").map(|x| x.1).collect();
        assert_eq!(w, ["karte", "pro", "mcp", "gitter", "treiber", "py", "Kartenansicht"]);
    }

    #[test]
    fn forms_contain_stems() {
        let a = Analyzer::new();
        let f = a.forms("Installationen");
        assert_eq!(f[0], "installationen");
        assert!(f.len() >= 2);
        assert_eq!(a.forms("providers").last().unwrap(), "provid");
    }

    #[test]
    fn sentence_split_respects_abbrev() {
        let t = "Das ist z. B. gut. Danach kommt 2.1 nicht. Ende";
        let s: Vec<_> = sentences(t).into_iter().map(|(a, b)| &t[a..b]).collect();
        assert_eq!(s, ["Das ist z. B. gut.", "Danach kommt 2.1 nicht.", "Ende"]);
    }

    #[test]
    fn edit_distance_works() {
        assert_eq!(edit_distance("provder", "provider", 2), Some(1));
        assert_eq!(edit_distance("abc", "xyz", 1), None);
    }

    #[test]
    fn tokens_estimate() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcdefg"), 2);
    }

    #[test]
    fn fold_clean_preserves_ae_oe_ue_and_strips_diacritics() {
        assert_eq!(fold_clean("Quelle"), "quelle");
        assert_eq!(fold_clean("Neue"), "neue");
        assert_eq!(fold_clean("Bluetooth"), "bluetooth");
        assert_eq!(fold_clean("Größe"), "grosse");
        assert_eq!(fold_clean("Groesse"), "groesse");
        assert_eq!(fold_clean("Cœur"), "coeur");
        assert_eq!(fold_clean("Æther"), "aether");
        assert_eq!(fold_clean("Café"), "cafe");
        assert_eq!(transliterate_umlauts("Größenmaß"), "groessenmass");
        assert_eq!(transliterate_umlauts("Bäume"), "baeume");
        assert_eq!(transliterate_umlauts("Gro\u{0308}sse"), "groesse");
    }

    #[test]
    fn osa_distance_handles_transpositions_and_bounds() {
        assert_eq!(osa_distance("fiel", "file", 1), Some(1));
        assert_eq!(osa_distance("sarch", "search", 1), Some(1));
        assert_eq!(osa_distance("xile", "file", 1), Some(1));
        assert_eq!(osa_distance("farbeinstelugnen", "farbeinstellungen", 2), Some(2));
        assert_eq!(osa_distance("ab", "ba", 1), Some(1));
        assert_eq!(osa_distance("ab", "ba", 0), None);
        assert_eq!(osa_distance("abc", "xyz", 1), None);
        assert_eq!(osa_distance("", "", 0), Some(0));
    }

    #[test]
    fn scan_tokens_encodes_technical_and_version_tokens() {
        let toks: Vec<_> = scan_tokens("C# und C++ mit F#, .NET 8, example.net, WoW 3.3.5a. Ende")
            .into_iter()
            .map(|t| (t.raw, t.exact, t.is_code_tok))
            .collect();
        assert_eq!(
            toks,
            [
                ("C#", "csharp_tok".to_string(), true),
                ("und", "und".to_string(), false),
                ("C++", "cpp_tok".to_string(), true),
                ("mit", "mit".to_string(), false),
                ("F#", "fsharp_tok".to_string(), true),
                (".NET", "dotnet_tok".to_string(), true),
                ("8", "8".to_string(), false),
                ("example", "example".to_string(), false),
                ("net", "net".to_string(), false),
                ("WoW", "wow".to_string(), false),
                ("3.3.5a", "3_3_5a".to_string(), true),
                ("Ende", "ende".to_string(), false),
            ]
        );
    }

    #[test]
    fn sentences_handles_colon_ordinals_and_short_words() {
        let t = "1. Erster Punkt. Am 15. Dezember lief Lauf 1 ok. Im 2. Schritt folgt ein Fazit: Danach klappt es.";
        let s: Vec<_> = sentences(t).into_iter().map(|(a, b)| &t[a..b]).collect();
        assert_eq!(
            s,
            [
                "1. Erster Punkt.",
                "Am 15. Dezember lief Lauf 1 ok.",
                "Im 2. Schritt folgt ein Fazit:",
                "Danach klappt es.",
            ]
        );
    }

    #[test]
    fn stopwords_lookup_works_for_de_and_en() {
        for w in ["der", "die", "das", "fuer", "fur", "ueber", "uber", "the", "with", "between", "während".to_string().as_str()] {
            let f = fold_clean(w);
            assert!(is_stopword(&f), "missing stopword: {f}");
        }
        for w in ["rust", "sqlite", "gpu", "okapi", "stand", "offen", "frueher"] {
            assert!(!is_stopword(w), "unexpected stopword: {w}");
        }
    }
}
