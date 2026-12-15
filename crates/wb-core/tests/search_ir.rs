//! Adversarial Information Retrieval Test Suite für Wave 2A (`UPG-02`).
//! Prüft sämtliche Abnahmekriterien (a)–(k) sowie Dual-Table-BM25F, RRF-Invarianz,
//! Projekt-Präfixauflösung, Sortierung, Hub-Zentralität, Vertrauensabwertung,
//! H1-Echo-Abwertung, Overview-Boost (inkl. Aliase) und MMR-Diversität.

use std::fs;
use std::path::PathBuf;

use wb_core::*;

struct Fx {
    _tmp: tempfile::TempDir,
    vault: PathBuf,
    index: PathBuf,
}

impl Fx {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let vault = tmp.path().join("vault");
        let index = tmp.path().join("index");
        fs::create_dir_all(&vault).unwrap();
        Fx { _tmp: tmp, vault, index }
    }
    fn write(&self, rel: &str, content: impl AsRef<[u8]>) {
        let p = self.vault.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, content).unwrap();
    }
    fn synced(&self) -> Vault {
        let v = Vault::open(OpenOptions::new(&self.vault).index_dir(&self.index)).expect("open");
        v.sync().expect("sync");
        v
    }
}

fn q(text: &str) -> SearchQuery {
    SearchQuery { text: text.into(), limit: 50, ..Default::default() }
}

fn paths(r: &SearchResult) -> Vec<String> {
    r.hits.iter().map(|h| h.path.as_str().to_string()).collect()
}

fn addrs(r: &SearchResult) -> Vec<String> {
    r.hits.iter().map(|h| h.address.clone()).collect()
}

// (a) Negation: `rust -tui`, `rust NOT tui`, `-"phrase"`, führendes `-` ohne Filter vs. mit Filter
#[test]
fn ir_a_negation_excludes_strictly() {
    let fx = Fx::new();
    fx.write("Projects/Dev/00 Overview.md", "---\ntype: overview\nstatus: active\n---\n# Dev\n");
    fx.write("Projects/Dev/Rust Core.md", "---\ntype: topic\n---\n# Rust Core\n\nOwnership und Borrowing in Rust.\n");
    fx.write("Projects/Dev/Rust TUI.md", "---\ntype: topic\n---\n# Rust TUI\n\nEin Terminal-Interface in Rust mit tui Widgets.\n");
    fx.write(
        "Projects/Dev/Rust Mixed.md",
        "---\ntype: topic\n---\n# Rust Mixed\n\n## Core\n\nReiner Rust Compiler Kern.\n\n## Widgets\n\nRust tui Ansicht für das Terminal.\n",
    );
    fx.write("Projects/Dev/Rust Phrase.md", "---\ntype: topic\n---\n# Rust Phrase\n\nRust ohne legacy mode bitte.\n");
    let v = fx.synced();

    let all = v.search(&SearchQuery { per_note: 5, ..q("rust") }).unwrap();
    let dash = v.search(&SearchQuery { per_note: 5, ..q("rust -tui") }).unwrap();
    let kw = v.search(&SearchQuery { per_note: 5, ..q("rust NOT tui") }).unwrap();

    assert!(all.total > dash.total, "rust ({}) muss mehr Treffer liefern als rust -tui ({})", all.total, dash.total);
    assert_eq!(addrs(&dash), addrs(&kw), "`rust -tui` und `rust NOT tui` müssen identisch ausschließen");
    for h in &dash.hits {
        assert!(!h.path.as_str().contains("Rust TUI"), "TUI-Notiz muss ausgeschlossen sein: {}", h.address);
        assert!(!h.section_title.eq_ignore_ascii_case("Widgets"), "TUI-Abschnitt muss ausgeschlossen sein: {}", h.address);
    }
    assert!(addrs(&dash).iter().any(|a| a == "Projects/Dev/Rust Mixed#Core"));
    assert!(addrs(&dash).iter().any(|a| a.starts_with("Projects/Dev/Rust Core#")));

    // Phrasen-Negation `-"legacy mode"`
    let no_phrase = v.search(&q("rust -\"legacy mode\"")).unwrap();
    assert!(!paths(&no_phrase).iter().any(|p| p.contains("Rust Phrase")), "{:?}", paths(&no_phrase));

    // Einzelnes führendes `-` ohne positive Begriffe & ohne Filter → Literalsuche (Griller-Regel)
    let lit = v.search(&q("-Ownership")).unwrap();
    assert_eq!(paths(&lit), ["Projects/Dev/Rust Core.md"]);

    // Mit Filter bleibt `-tui` strikte Negation
    let filt_neg = v.search(&SearchQuery { project: Some("Dev".into()), ..q("-tui") }).unwrap();
    assert!(!paths(&filt_neg).iter().any(|p| p.contains("Rust TUI")));
}

// (b) Exakte Phrasen: `"Nano Banana 3"` trifft angrenzende Reihenfolge, lehnt `"3 Banana Nano"` ab
#[test]
fn ir_b_exact_phrase_preserves_adjacency_and_order() {
    let fx = Fx::new();
    fx.write("Projects/AI/Exact.md", "---\ntype: topic\n---\n# Bildmodell\n\nStandardmodell ist Nano Banana 3 im Ultra-Abo.\n");
    fx.write("Projects/AI/Reversed.md", "---\ntype: topic\n---\n# Falschrum\n\nHier steht 3 Banana Nano in umgekehrter Folge.\n");
    fx.write("Projects/AI/Spread.md", "---\ntype: topic\n---\n# Verteilt\n\nNano nutzt eine Banana mit Faktor 3 getrennt.\n");
    let v = fx.synced();

    let r = v.search(&q("\"Nano Banana 3\"")).unwrap();
    assert_eq!(paths(&r), ["Projects/AI/Exact.md"], "nur exakte angrenzende Phrase darf treffen: {:?}", paths(&r));

    let rev = v.search(&q("\"3 Banana Nano\"")).unwrap();
    assert_eq!(paths(&rev), ["Projects/AI/Reversed.md"]);
}

// (c) Explizites Boolesches `(claude OR codex) rust` und Präfix-Wildcard `monit*`
#[test]
fn ir_c_explicit_boolean_and_prefix_wildcard() {
    let fx = Fx::new();
    fx.write("Projects/Lab/ClaudeRust.md", "---\ntype: topic\n---\n# Claude Rust\n\nClaude baut Rust Crates.\n");
    fx.write("Projects/Lab/CodexRust.md", "---\ntype: topic\n---\n# Codex Rust\n\nCodex prüft Rust Code.\n");
    fx.write("Projects/Lab/ClaudeOnly.md", "---\ntype: topic\n---\n# Claude Python\n\nClaude schreibt Python Skripte.\n");
    fx.write("Projects/Lab/RustOnly.md", "---\ntype: topic\n---\n# Pure Rust\n\nReines Rust ohne Agent.\n");
    fx.write("Projects/Lab/Monitor.md", "---\ntype: topic\n---\n# Monitore\n\nDas Monitoring prüft den Monitor.\n");
    fx.write("Projects/Lab/Other.md", "---\ntype: topic\n---\n# Sonstiges\n\nKein passendes Wort.\n");
    let v = fx.synced();

    let b = v.search(&q("(claude OR codex) rust")).unwrap();
    let bp = paths(&b);
    assert_eq!(bp.len(), 2, "{bp:?}");
    assert!(bp.contains(&"Projects/Lab/ClaudeRust.md".to_string()));
    assert!(bp.contains(&"Projects/Lab/CodexRust.md".to_string()));
    assert!(!bp.contains(&"Projects/Lab/ClaudeOnly.md".to_string()));
    assert!(!bp.contains(&"Projects/Lab/RustOnly.md".to_string()));

    let p = v.search(&q("monit*")).unwrap();
    assert_eq!(paths(&p), ["Projects/Lab/Monitor.md"]);
}

// (d) Inline-Filter, Filter-only-Suche, `--sort`, Projekt-Präfix & unbekanntes `-p` mit Hint
#[test]
fn ir_d_inline_filters_filter_only_sort_and_project_prefix() {
    let fx = Fx::new();
    fx.write("Projects/Wissensbank/00 Overview.md", "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-01\ntags: [active, rust]\n---\n# Wissensbank\n\n## Offen\n\n- Suche testen\n");
    fx.write("Projects/Wissensbank/Architektur.md", "---\ntype: topic\nstatus: active\nchecked_on: 2026-11-15\ntags: [rust, sqlite]\n---\n# Architektur\n\n## Entscheidungen\n\nDual-Table FTS5 gewählt.\n");
    fx.write("Projects/Wissensbank/Alt.md", "---\ntype: topic\nstatus: active\nchecked_on: 2026-01-10\ntags: [legacy]\n---\n# Alt\n\n## Offen\n\n- Altes Todo\n");
    fx.write("Projects/Filmstudio/00 Overview.md", "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-10\ntags: [active, video]\n---\n# Filmstudio\n\n## Stand\n\nSchnitt läuft.\n");
    let v = fx.synced();

    // Inline `title:` und `heading:`
    let t = v.search(&q("title:Architektur")).unwrap();
    assert_eq!(paths(&t), ["Projects/Wissensbank/Architektur.md"]);
    let h = v.search(&q("heading:Entscheidungen")).unwrap();
    assert_eq!(addrs(&h), ["Projects/Wissensbank/Architektur#Entscheidungen"]);

    // Inline `path:`, `tag:`, `project:`, `since:`, `until:`
    let pf = v.search(&q("path:Filmstudio Schnitt")).unwrap();
    assert_eq!(paths(&pf), ["Projects/Filmstudio/00 Overview.md"]);

    let tf = v.search(&q("tag:sqlite FTS5")).unwrap();
    assert_eq!(paths(&tf), ["Projects/Wissensbank/Architektur.md"]);

    let pr = v.search(&q("project:Wissen Dual")).unwrap();
    assert_eq!(paths(&pr), ["Projects/Wissensbank/Architektur.md"], "eindeutiger Projektpräfix muss greifen");

    let df = v.search(&q("since:2026-11-01 until:2026-12-05 Dual")).unwrap();
    assert_eq!(paths(&df), ["Projects/Wissensbank/Architektur.md"]);
    let df_out = v.search(&q("since:2026-12-05 Dual")).unwrap();
    assert!(df_out.hits.is_empty());

    // Filter-only-Suche (`-k open` und `--tag active`)
    let open_only = v.search(&SearchQuery { kind: Some(SectionKind::Open), ..Default::default() }).unwrap();
    assert_eq!(open_only.hits.len(), 2, "{:?}", addrs(&open_only));
    assert!(open_only.hits.iter().all(|h| h.kind == SectionKind::Open));

    let tag_only = v.search(&SearchQuery { tags: vec!["active".into()], ..Default::default() }).unwrap();
    assert_eq!(tag_only.hits.len(), 2, "{:?}", paths(&tag_only));

    // Inline-Filter-only (`tag:legacy`)
    let inline_only = v.search(&q("tag:legacy")).unwrap();
    assert_eq!(paths(&inline_only), ["Projects/Wissensbank/Alt.md"]);

    // Sortierung `--sort checked`
    let sorted = v.search(&SearchQuery {
        kind: Some(SectionKind::Open),
        sort: SearchSort::Checked,
        ..Default::default()
    }).unwrap();
    assert_eq!(paths(&sorted), ["Projects/Wissensbank/00 Overview.md", "Projects/Wissensbank/Alt.md"]);

    // Eindeutiger Projekt-Präfix über `-p`
    let pref_ok = v.search(&SearchQuery { project: Some("Film".into()), ..q("Schnitt") }).unwrap();
    assert_eq!(paths(&pref_ok), ["Projects/Filmstudio/00 Overview.md"]);

    // Unbekanntes `-p` → `error[not-found]` + nächstliegender Projektvorschlag
    let err = v.search(&SearchQuery { project: Some("Wissensbonk".into()), ..q("Suche") }).unwrap_err();
    assert_eq!(err.code(), "not-found");
    assert_eq!(err.exit_code(), exit::NOT_FOUND);
    let hint = err.hint().unwrap_or_default();
    assert!(hint.contains("Wissensbank"), "erwartet Vorschlag Wissensbank, bekam: {hint}");
}

// (e) Unbekanntes `a:b` / `foo:bar` degeneriert sicher zu Literaltext
#[test]
fn ir_e_unknown_colon_prefix_degrades_safely() {
    let fx = Fx::new();
    fx.write("Projects/P/Doc.md", "---\ntype: topic\n---\n# Doc\n\nKonfiguration a:b und foo:bar im Text.\n");
    let v = fx.synced();

    for raw in ["a:b", "foo:bar", "http://example.org", "14:05", "\"unclosed quote", "Doc AND ("] {
        let res = v.search(&q(raw));
        assert!(res.is_ok(), "{raw} darf nie scheitern: {res:?}");
    }
    let ab = v.search(&q("a:b")).unwrap();
    assert_eq!(paths(&ab), ["Projects/P/Doc.md"]);
}

// (f) Technik-/Code-Tokens: `C#`, `C++`, `F#`, `.NET`, `3.3.5a`, `gpt-4o` exakt und trennscharf
#[test]
fn ir_f_code_tokens_are_distinct_and_accurate() {
    let fx = Fx::new();
    // 40 Rauschnotizen mit alleinstehendem "C" und "3", "5a", "example.net"
    for i in 0..40 {
        fx.write(
            &format!("Projects/Noise/N{i:02}.md"),
            format!("---\ntype: topic\n---\n# Notiz {i}\n\nLaufwerk C hat 3 Dateien, 5a Einträge und https://example.net/p{i}.\n"),
        );
    }
    fx.write("Projects/Tech/CSharp.md", "---\ntype: topic\n---\n# C# Grundlagen\n\nAsync/Await in C#.\n");
    fx.write("Projects/Tech/Cpp.md", "---\ntype: topic\n---\n# C++ Speicher\n\nRAII und Smart Pointer in C++.\n");
    fx.write("Projects/Tech/FSharp.md", "---\ntype: topic\n---\n# F# Funktional\n\nPattern Matching in F#.\n");
    fx.write("Projects/Tech/DotNet.md", "---\ntype: topic\n---\n# Dotnet Runtime\n\nMigration auf .NET 8 abgeschlossen.\n");
    fx.write("Projects/Tech/WoW.md", "---\ntype: topic\n---\n# WotLK Client\n\nLokaler Build 3.3.5a mit Interface 30300.\n");
    fx.write("Projects/Tech/Gpt.md", "---\ntype: topic\n---\n# Modelltest\n\nVergleich mit gpt-4o im Benchmark.\n");
    let v = fx.synced();

    assert_eq!(paths(&v.search(&q("C#")).unwrap()), ["Projects/Tech/CSharp.md"]);
    assert_eq!(paths(&v.search(&q("C++")).unwrap()), ["Projects/Tech/Cpp.md"]);
    assert_eq!(paths(&v.search(&q("F#")).unwrap()), ["Projects/Tech/FSharp.md"]);
    assert_eq!(paths(&v.search(&q(".NET")).unwrap()), ["Projects/Tech/DotNet.md"]);
    assert_eq!(paths(&v.search(&q("3.3.5a")).unwrap()), ["Projects/Tech/WoW.md"]);
    assert_eq!(paths(&v.search(&q("gpt-4o")).unwrap()), ["Projects/Tech/Gpt.md"]);
}

// (g) DE↔EN-Synonyme (Grafikkarte→GPU/RTX, Datensicherung→Backup, Farbprofil→ICC/LUT)
//     mit striktem Vorrang für Exakt-Treffer + optionales `.wb/synonyms.toml`
#[test]
fn ir_g_bilingual_synonyms_and_exact_outranks_expanded() {
    let fx = Fx::new();
    // Synonyme sogar im Titel, Exakt-Treffer nur im Text → Exakt muss trotzdem gewinnen!
    fx.write("Projects/HW/GPU.md", "---\ntype: topic\n---\n# GPU RTX\n\nRTX 4090 GPU unter Last.\n");
    fx.write("Projects/HW/Bauteil.md", "---\ntype: topic\n---\n# Bauteil\n\nDie neue Grafikkarte läuft leise.\n");
    fx.write("Projects/HW/Backup.md", "---\ntype: topic\n---\n# Backup Strategie\n\nTägliches Backup auf NAS.\n");
    fx.write("Projects/HW/Monitor.md", "---\ntype: topic\n---\n# Monitor ICC LUT\n\nICC und LUT Kalibrierung aktiv.\n");
    fx.write("Projects/HW/Custom.md", "---\ntype: topic\n---\n# Eigenname\n\nDas interne Werkzeug heißt Sternwarte.\n");
    fx.write(".wb/synonyms.toml", "groups = [[\"Teleskop\", \"Sternwarte\"]]\n");
    let v = fx.synced();

    let gpu = v.search(&q("Grafikkarte")).unwrap();
    let gp = paths(&gpu);
    assert!(gp.contains(&"Projects/HW/GPU.md".to_string()), "Grafikkarte muss GPU/RTX finden: {gp:?}");
    assert_eq!(gp[0], "Projects/HW/Bauteil.md", "Exakt-Treffer muss vor Synonym-Titel landen: {gp:?}");

    let bak = v.search(&q("Datensicherung")).unwrap();
    assert_eq!(paths(&bak), ["Projects/HW/Backup.md"]);

    let icc = v.search(&q("Farbprofil")).unwrap();
    assert_eq!(paths(&icc), ["Projects/HW/Monitor.md"]);

    // Vault-lokale Erweiterung über `.wb/synonyms.toml`
    let cust = v.search(&q("Teleskop")).unwrap();
    assert_eq!(paths(&cust), ["Projects/HW/Custom.md"]);
}

// (h) Deutsche Komposita-Zerlegung (`Farbprofil`, `Darkmode`, `Datensicherung`, Fugenelemente)
#[test]
fn ir_h_german_compound_splitting() {
    let fx = Fx::new();
    fx.write("Projects/C/Farbe.md", "---\ntype: topic\n---\n# Anzeige\n\nDie Farbe und das Profil wurden abgeglichen.\n");
    fx.write("Projects/C/Dark.md", "---\ntype: topic\n---\n# Design\n\nStandardmäßig ist dark mode aktiviert.\n");
    fx.write("Projects/C/Daten.md", "---\ntype: topic\n---\n# Betrieb\n\nAlle Daten erhalten eine tägliche Sicherung.\n");
    fx.write("Projects/C/Fuge.md", "---\ntype: topic\n---\n# Karte\n\nDie Karte zeigt eine detaillierte Ansicht mit Arbeit am Speicher.\n");
    let v = fx.synced();

    assert_eq!(paths(&v.search(&q("Farbprofil")).unwrap()), ["Projects/C/Farbe.md"]);
    assert_eq!(paths(&v.search(&q("Darkmode")).unwrap()), ["Projects/C/Dark.md"]);
    assert_eq!(paths(&v.search(&q("Datensicherung")).unwrap()), ["Projects/C/Daten.md"]);
    assert_eq!(paths(&v.search(&q("Kartenansicht")).unwrap()), ["Projects/C/Fuge.md"]);
    assert_eq!(paths(&v.search(&q("Arbeitsspeicher")).unwrap()), ["Projects/C/Fuge.md"]);
}

// (i) Anfangsbuchstaben- & Transpositions-OSA-Tippfehler strikt aus sauberem Oberflächenvokabular
#[test]
fn ir_i_osa_typos_from_clean_surface_vocab_never_stems() {
    let fx = Fx::new();
    fx.write("Projects/T/FileNote.md", "---\ntype: topic\n---\n# File Handling\n\nEach file is validated cleanly.\n");
    fx.write("Projects/T/ColorNote.md", "---\ntype: topic\n---\n# Farbeinstellungen\n\nDie Farbeinstellungen bleiben gespeichert.\n");
    fx.write("Projects/T/SearchNote.md", "---\ntype: topic\n---\n# Search Engine\n\nFast lexical search over notes.\n");
    fx.write("Projects/T/VocabCheck.md", "---\ntype: topic\n---\n# Quelle\n\nAll providers read from Quelle.\n");
    let v = fx.synced();

    // Transposition `fiel -> file` (OSA = 1, Levenshtein wäre 2!)
    let r1 = v.search(&q("fiel")).unwrap();
    assert_eq!(paths(&r1), ["Projects/T/FileNote.md"]);
    assert_eq!(r1.terms[0].corrected.as_deref(), Some("file"));

    // Kombinierte Auslassung + Transposition `Farbeinstelugnen -> farbeinstellungen` (OSA = 2, Levenshtein wäre 3!)
    let r2 = v.search(&q("Farbeinstelugnen")).unwrap();
    assert_eq!(paths(&r2), ["Projects/T/ColorNote.md"]);
    assert_eq!(r2.terms[0].corrected.as_deref(), Some("farbeinstellungen"));

    // Auslassung `sarch -> search`
    let r3 = v.search(&q("sarch")).unwrap();
    assert_eq!(paths(&r3), ["Projects/T/SearchNote.md"]);
    assert_eq!(r3.terms[0].corrected.as_deref(), Some("search"));

    // Anfangsbuchstaben-Tippfehler `xile -> file` & `xearch -> search`
    let r4 = v.search(&q("xile")).unwrap();
    assert_eq!(paths(&r4), ["Projects/T/FileNote.md"]);
    assert_eq!(r4.terms[0].corrected.as_deref(), Some("file"));

    let r5 = v.search(&q("xearch")).unwrap();
    assert_eq!(paths(&r5), ["Projects/T/SearchNote.md"]);
    assert_eq!(r5.terms[0].corrected.as_deref(), Some("search"));

    // Niemals Snowball-Stämme (`provid`) oder kaputte Faltung (`qulle`) als Korrektur vorschlagen!
    let r6 = v.search(&q("providrs")).unwrap();
    assert_eq!(r6.terms[0].corrected.as_deref(), Some("providers"), "muss Oberflächenwort providers wählen, nie provid");
    let r7 = v.search(&q("quellle")).unwrap();
    assert_eq!(r7.terms[0].corrected.as_deref(), Some("quelle"), "muss Oberflächenwort quelle wählen, nie qulle");
}

// (j) Negative / Out-of-Vault-Anfragen liefern sauber 0 Treffer
#[test]
fn ir_j_negative_out_of_vault_queries_return_zero_hits() {
    let fx = Fx::new();
    fx.write("Projects/P/Note.md", "---\ntype: topic\n---\n# Note\n\nGanz normaler Inhalt über Rust und SQLite.\n");
    let v = fx.synced();

    for absent in ["quarzsanduhrwerk", "xyzzyplugh", "gibtesnicht999", "zxqvbnm"] {
        let r = v.search(&q(absent)).unwrap();
        assert_eq!(r.total, 0, "{absent} darf keine Scheintreffer liefern: {:?}", r.hits);
        assert!(r.hits.is_empty());
        assert_eq!(r.terms[0].corrected, None, "{absent} darf nicht falsch korrigiert werden");
    }
}

// (k) Snippets überspringen Fenced- & 4-Leerzeichen-Codeblöcke und zeigen Wikilink-Zieltext bei Zieltreffer
#[test]
fn ir_k_snippets_skip_code_blocks_and_fallback_to_wikilink_target() {
    let fx = Fx::new();
    fx.write(
        "Projects/S/CodeSkip.md",
        "---\ntype: topic\n---\n# CodeSkip\n\n## Aufbau\n\n```rust\nlet komet = \"FENCED_SECRET_LINE\";\n```\n\n    let komet_indent = \"INDENTED_SECRET_LINE\";\n\nDer Komet leuchtet im Klartext.\n",
    );
    fx.write(
        "Projects/S/WikiTarget.md",
        "---\ntype: topic\n---\n# WikiTarget\n\n## Verweise\n\nDetails stehen in [[Projects/S/SternbildOrion|dieser Übersicht]] für heute.\n",
    );
    let v = fx.synced();

    let r1 = v.search(&q("Komet")).unwrap();
    assert_eq!(r1.hits.len(), 1);
    let snip1 = &r1.hits[0].snippet;
    assert!(!snip1.contains("FENCED_SECRET_LINE"), "Fenced Codeblock muss übersprungen werden: {snip1}");
    assert!(!snip1.contains("INDENTED_SECRET_LINE"), "4-Leerzeichen-Codeblock muss übersprungen werden: {snip1}");
    assert!(snip1.contains("Der Komet leuchtet im Klartext."), "{snip1}");

    let r2 = v.search(&q("SternbildOrion")).unwrap();
    assert_eq!(r2.hits.len(), 1);
    let snip2 = &r2.hits[0].snippet;
    assert!(snip2.contains("SternbildOrion"), "Wikilink-Zieltext muss als Fallback im Ausschnitt stehen: {snip2}");
    assert!(!r2.hits[0].highlights.is_empty(), "Treffer im Zieltext muss hervorgehoben sein");
}

// Ranking-Signale: Vertrauensabwertung, Hub-Zentralität (>=3), Overview-Boost (-p & Alias),
// H1-Echo-Abwertung, Strict-AND vor Relaxed-OR und MMR-Diversität
#[test]
fn ir_ranking_factors_and_mmr_diversity() {
    let fx = Fx::new();
    fx.write(
        "Projects/Hub/00 Overview.md",
        "---\ntype: overview\nstatus: active\naliases: [Zentrale]\n---\n# Hub\n\n## Stand\n\nFalke im Überblick.\n\n- [[Aktiv]] [[Pausiert]] [[Stale]] [[Zentral]] [[R1]] [[R2]] [[R3]]\n",
    );
    fx.write("Projects/Hub/Aktiv.md", "---\ntype: topic\nstatus: active\n---\n# Aktiv\n\nFalke fliegt.\n");
    fx.write("Projects/Hub/Pausiert.md", "---\ntype: topic\nstatus: paused\n---\n# Pausiert\n\nFalke fliegt.\n");
    fx.write(
        "Projects/Hub/Stale.md",
        "---\ntype: topic\nstatus: active\nflagged_stale: 2026-12-01\nflagged_reason: Alt\n---\n# Stale\n\nFalke fliegt.\n",
    );
    // Echter Hub mit >= 3 eingehenden Links vs. normale Notiz mit 1 Link
    fx.write("Projects/Hub/Zentral.md", "---\ntype: topic\nstatus: active\n---\n# Zentral\n\nFalke fliegt.\n");
    fx.write("Projects/Hub/R1.md", "---\ntype: topic\n---\n# R1\n\nVerweist auf [[Zentral]].\n");
    fx.write("Projects/Hub/R2.md", "---\ntype: topic\n---\n# R2\n\nVerweist auf [[Zentral]].\n");
    fx.write("Projects/Hub/R3.md", "---\ntype: topic\n---\n# R3\n\nVerweist auf [[Zentral]].\n");

    // H1-Echo vs. echter Unterabschnitt
    fx.write("Projects/Hub/Echo.md", "---\ntype: topic\n---\n# Adlerhorst\n\n## Details\n\nDer Adlerhorst liegt hoch oben im Gebirge.\n");

    // Strict-AND vor Relaxed-OR
    fx.write("Projects/Hub/Both.md", "---\ntype: topic\n---\n# Beide\n\nAlbatros und Pinguin zusammen.\n");
    fx.write("Projects/Hub/OnlyOne.md", "---\ntype: topic\n---\n# Einer\n\nAlbatros Albatros Albatros allein.\n");

    let v = fx.synced();

    // Vertrauens- & Hub-Hierarchie: Zentral (Hub >=3) > Aktiv (1.0) > Pausiert (0.85) > Stale (0.55)
    let f = v.search(&q("Falke")).unwrap();
    let fp = paths(&f);
    let pos = |name: &str| fp.iter().position(|p| p.ends_with(name)).unwrap_or_else(|| panic!("{name} fehlt in {fp:?}"));
    assert!(pos("Zentral.md") < pos("Aktiv.md"), "Hub (>=3 links_in) muss Aktiv schlagen: {fp:?}");
    assert!(pos("Aktiv.md") < pos("Pausiert.md"), "Aktiv (1.0) muss Pausiert (0.85) schlagen: {fp:?}");
    assert!(pos("Pausiert.md") < pos("Stale.md"), "Pausiert (0.85) muss flagged_stale (0.55) schlagen: {fp:?}");

    // Overview-Boost per Alias (`Zentrale`) und per `-p Hub`
    let by_alias = v.search(&q("Zentrale Falke")).unwrap();
    assert_eq!(by_alias.hits[0].path.as_str(), "Projects/Hub/00 Overview.md");
    let by_proj = v.search(&SearchQuery { project: Some("Hub".into()), ..q("Falke") }).unwrap();
    assert_eq!(by_proj.hits[0].path.as_str(), "Projects/Hub/00 Overview.md");

    // H1-Echo wird hinter dem passenden Unterabschnitt `## Details` eingeordnet
    let echo = v.search(&q("Adlerhorst")).unwrap();
    assert_eq!(echo.hits[0].address, "Projects/Hub/Echo#Details", "{:?}", addrs(&echo));

    // Strict-AND schlägt Relaxed-OR trotz höherer Einzelfrequenz
    let and_vs_or = v.search(&q("Albatros Pinguin")).unwrap();
    assert_eq!(and_vs_or.hits[0].path.as_str(), "Projects/Hub/Both.md", "{:?}", paths(&and_vs_or));
    assert_eq!(and_vs_or.hits.len(), 2, "Relaxed-OR-Fallback liefert auch OnlyOne");
}

#[test]
fn ir_mmr_promotes_diverse_top_k_snippets() {
    let fx = Fx::new();
    // Zwei nahezu identische Boilerplate-Notizen + eine thematisch frische dritte Notiz mit fast gleichem Score
    fx.write(
        "Projects/M/A1.md",
        "---\ntype: topic\n---\n# Messung A1\n\nKalibrierung zeigt konstante Spannung am Sensor mit Standardwerten im Labor.\n",
    );
    fx.write(
        "Projects/M/A2.md",
        "---\ntype: topic\n---\n# Messung A2\n\nKalibrierung zeigt konstante Spannung am Sensor mit Standardwerten im Labor.\n",
    );
    fx.write(
        "Projects/M/B1.md",
        "---\ntype: topic\n---\n# Messung B1\n\nKalibrierung meldet thermische Drift bei Hochlast unter Kältebedingungen im Prüfstand.\n",
    );
    let v = fx.synced();
    let r = v.search(&q("Kalibrierung")).unwrap();
    let p = paths(&r);
    assert_eq!(p.len(), 3, "{p:?}");
    // Rang 1 = A1, Rang 2 muss wegen MMR-Diversität die abweichende B1 vor dem Fast-Duplikat A2 sein!
    assert_eq!(p[0], "Projects/M/A1.md", "{p:?}");
    assert_eq!(p[1], "Projects/M/B1.md", "MMR muss diverse Notiz B1 vor Fast-Duplikat A2 setzen: {p:?}");
    assert_eq!(p[2], "Projects/M/A2.md", "{p:?}");
}

