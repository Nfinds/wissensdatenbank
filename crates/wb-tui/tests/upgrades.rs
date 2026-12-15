//! Tests für UPG-07 (`wb-tui`):
//! 1. Golden-Snapshots & englische Labels bewahrt
//! 2. Versteckte `superseded`-Suche behoben + Statusfilter-Toggle in der Suche
//! 3. N+1-Plattenzugriffe in `CoreSource::notes` durch `section_kind_masks` ersetzt
//! 4. Ansichten `5 Findings` und `6 Journal` (Sortierung, Filter, Enter-Sprung, Tiny-Size, ASCII, Ctrl-C)
//! 5. Leser-Upgrade (`#heading`-Anker-Sprung, tote/mehrdeutige Links, `[FLAGGED-STALE]`-Banner)
//! 6. `stats::StatsOptions` & `render_stats_with_options`

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::HashMap;
use unicode_width::UnicodeWidthStr;
use wb_tui::fixture::FixtureSource;
use wb_tui::snapshot;
use wb_tui::stats::{self, StatsOptions, StatsSort};
use wb_tui::{
    App, DataSource, Date, FindingRow, FindingSeverity, Findings, JournalRow, Link, LinkKind,
    NoteDoc, NoteInfo, NoteLinks, NoteType, ProjectEdge, ProjectInfo, SearchHit, Section,
    SectionKind, Status, Theme, View,
};

fn text_of(app: &App, w: u16, h: u16) -> String {
    snapshot::to_text(&snapshot::render_app(app, w, h))
}

fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, mods)
}

// ---------- Synthetische Mock-Datenquelle für Views 5, 6 und Leser-Features ----------

struct RichMockSource {
    today: Date,
    projects: Vec<ProjectInfo>,
    docs: HashMap<String, NoteDoc>,
    links: HashMap<String, NoteLinks>,
    findings: Vec<FindingRow>,
    journal: Vec<JournalRow>,
}

impl RichMockSource {
    fn sample() -> Self {
        let today = Date::from_ymd(2026, 11, 10);
        let mut docs = HashMap::new();
        let mut links = HashMap::new();

        let alpha_path = "Projects/Alpha/IndexNote".to_string();
        let mut alpha_lines = vec![
            "---".to_string(),
            "type: topic".to_string(),
            "flagged_stale: 2026-11-01".to_string(),
            "flagged_reason: Old API endpoint deprecated".to_string(),
            "---".to_string(),
            "# Index Note".to_string(),
            String::new(),
            "## Intro".to_string(),
            String::new(),
        ];
        for i in 1..=26 {
            alpha_lines.push(format!("Filler line {i:02} for scrolling test."));
        }
        alpha_lines.push("Broken line marker: [[MissingTarget]]".to_string());
        alpha_lines.push("Ambiguous line marker: [[DupTarget]]".to_string());
        alpha_lines.push("Anchored link: [[Projects/Alpha/TargetNote#Deep Target Section]]".to_string());
        let alpha_text = alpha_lines.join("\n");

        let alpha_info = NoteInfo {
            path: alpha_path.clone(),
            title: "Index Note".into(),
            project: Some("Alpha".into()),
            ntype: NoteType::Topic,
            status: Some(Status::Active),
            state: None,
            checked_on: Some(Date::from_ymd(2026, 11, 1)),
            modified: Some(today),
            tokens: 420,
            bytes: alpha_text.len() as u64,
            summary: "Main index note with links.".into(),
            sections: SectionKind::State.bit(),
            links_out: 3,
            links_in: 0,
            findings: Findings { dead_links: 1, other: 2, ..Default::default() },
            flagged_stale: Some("2026-11-01".into()),
            flagged_reason: Some("Old API endpoint deprecated".into()),
        };
        docs.insert(
            alpha_path.clone(),
            NoteDoc {
                info: alpha_info,
                sections: vec![Section {
                    level: 2,
                    title: "Intro".into(),
                    kind: SectionKind::Other,
                    line_start: 8,
                    line_end: 38,
                    tokens: 300,
                }],
                text: alpha_text,
            },
        );

        let target_path = "Projects/Alpha/TargetNote".to_string();
        let mut target_lines = vec![
            "---".to_string(),
            "type: topic".to_string(),
            "---".to_string(),
            "# Target Note".to_string(),
            String::new(),
            "## Top Section".to_string(),
            String::new(),
        ];
        for i in 1..=35 {
            target_lines.push(format!("Top section body paragraph line {i:02}."));
        }
        target_lines.push(String::new());
        target_lines.push("## Deep Target Section".to_string());
        target_lines.push(String::new());
        target_lines.push("ANCHOR_LANDING_MARKER reached via heading link.".to_string());
        let target_text = target_lines.join("\n");

        let target_info = NoteInfo {
            path: target_path.clone(),
            title: "Target Note".into(),
            project: Some("Alpha".into()),
            ntype: NoteType::Topic,
            status: Some(Status::Active),
            state: None,
            checked_on: Some(today),
            modified: Some(today),
            tokens: 500,
            bytes: target_text.len() as u64,
            summary: "Target note with deep heading.".into(),
            sections: SectionKind::Decisions.bit(),
            links_out: 0,
            links_in: 1,
            findings: Findings::default(),
            flagged_stale: None,
            flagged_reason: None,
        };
        docs.insert(
            target_path.clone(),
            NoteDoc {
                info: target_info,
                sections: vec![
                    Section {
                        level: 2,
                        title: "Top Section".into(),
                        kind: SectionKind::Other,
                        line_start: 6,
                        line_end: 42,
                        tokens: 350,
                    },
                    Section {
                        level: 2,
                        title: "Deep Target Section".into(),
                        kind: SectionKind::Decisions,
                        line_start: 44,
                        line_end: 46,
                        tokens: 150,
                    },
                ],
                text: target_text,
            },
        );

        let beta_path = "Projects/Beta/DeployLog".to_string();
        let beta_text = "---\ntype: topic\n---\n# Deploy Log\n\n## Status\n\nBETA_NOTE_BODY deployed cleanly.\n".to_string();
        let beta_info = NoteInfo {
            path: beta_path.clone(),
            title: "Deploy Log".into(),
            project: Some("Beta".into()),
            ntype: NoteType::Topic,
            status: Some(Status::Active),
            state: None,
            checked_on: Some(today),
            modified: Some(today),
            tokens: 120,
            bytes: beta_text.len() as u64,
            summary: "Deployment notes.".into(),
            sections: SectionKind::State.bit(),
            links_out: 0,
            links_in: 0,
            findings: Findings::default(),
            flagged_stale: None,
            flagged_reason: None,
        };
        docs.insert(
            beta_path.clone(),
            NoteDoc {
                info: beta_info,
                sections: vec![Section {
                    level: 2,
                    title: "Status".into(),
                    kind: SectionKind::State,
                    line_start: 6,
                    line_end: 8,
                    tokens: 80,
                }],
                text: beta_text,
            },
        );

        links.insert(
            alpha_path.clone(),
            NoteLinks {
                out: vec![
                    Link {
                        path: target_path.clone(),
                        title: "Target Note".into(),
                        project: Some("Alpha".into()),
                        ntype: NoteType::Topic,
                        status: Some(Status::Active),
                        modified: Some(today),
                        anchor: Some("Deep Target Section".into()),
                        kind: LinkKind::Ok,
                    },
                    Link {
                        path: "MissingTarget".into(),
                        title: "MissingTarget".into(),
                        project: None,
                        ntype: NoteType::Topic,
                        status: None,
                        modified: None,
                        anchor: None,
                        kind: LinkKind::Dead,
                    },
                    Link {
                        path: "DupTarget".into(),
                        title: "DupTarget (2)".into(),
                        project: None,
                        ntype: NoteType::Topic,
                        status: None,
                        modified: None,
                        anchor: None,
                        kind: LinkKind::Ambiguous,
                    },
                ],
                inc: Vec::new(),
            },
        );

        // Bewusst unsortiert (Info, Warning, Error), damit die Findings-Ansicht die Sortierung beweist.
        let findings = vec![
            FindingRow {
                path: beta_path.clone(),
                project: Some("Beta".into()),
                line: 1,
                code: "orphan".into(),
                severity: FindingSeverity::Info,
                message: "no incoming links".into(),
                hint: "link from overview".into(),
            },
            FindingRow {
                path: alpha_path.clone(),
                project: Some("Alpha".into()),
                line: 1,
                code: "flagged-stale".into(),
                severity: FindingSeverity::Warning,
                message: "flagged stale (2026-11-01): Old API endpoint deprecated".into(),
                hint: "review and run wb flag --clear".into(),
            },
            FindingRow {
                path: alpha_path.clone(),
                project: Some("Alpha".into()),
                line: 36,
                code: "link-dead".into(),
                severity: FindingSeverity::Error,
                message: "[[MissingTarget]] does not resolve".into(),
                hint: "fix or create target".into(),
            },
        ];

        let journal = vec![
            JournalRow {
                date: "2026-11-08".into(),
                time: Some("09:15".into()),
                project: Some("Alpha".into()),
                target: Some(format!("{target_path}#Deep Target Section")),
                text: "Reviewed deep heading anchor behavior".into(),
                file: "Journal/2026-11".into(),
                line: 3,
            },
            JournalRow {
                date: "2026-11-10".into(),
                time: Some("14:30".into()),
                project: Some("Beta".into()),
                target: Some(beta_path.clone()),
                text: "Shipped release v2 to staging".into(),
                file: "Journal/2026-11".into(),
                line: 7,
            },
        ];

        let projects = vec![
            ProjectInfo {
                name: "Alpha".into(),
                notes: 2,
                bytes: 2048,
                tokens: 920,
                last_change: Some(today),
                open_points: 1,
                findings: Findings { dead_links: 1, other: 1, ..Default::default() },
                weekly: vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2],
                status: Some(Status::Active),
                state: None,
                paths: vec![],
                overview: Some(alpha_path),
            },
            ProjectInfo {
                name: "Beta".into(),
                notes: 1,
                bytes: 512,
                tokens: 120,
                last_change: Some(today),
                open_points: 0,
                findings: Findings { orphans: 1, ..Default::default() },
                weekly: vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                status: Some(Status::Active),
                state: None,
                paths: vec![],
                overview: Some(beta_path),
            },
        ];

        RichMockSource { today, projects, docs, links, findings, journal }
    }
}

impl DataSource for RichMockSource {
    fn today(&self) -> Date {
        self.today
    }
    fn label(&self) -> String {
        "mock".into()
    }
    fn projects(&self) -> Vec<ProjectInfo> {
        self.projects.clone()
    }
    fn notes(&self, project: &str) -> Vec<NoteInfo> {
        self.docs
            .values()
            .filter(|d| d.info.project.as_deref() == Some(project))
            .map(|d| d.info.clone())
            .collect()
    }
    fn note(&self, path: &str) -> Option<NoteDoc> {
        self.docs.get(path).cloned()
    }
    fn search(&self, _query: &str, _limit: usize) -> Vec<SearchHit> {
        Vec::new()
    }
    fn links(&self, path: &str) -> NoteLinks {
        self.links.get(path).cloned().unwrap_or_default()
    }
    fn activity(&self, days: u32) -> Vec<u16> {
        vec![0; days as usize]
    }
    fn project_edges(&self) -> Vec<ProjectEdge> {
        Vec::new()
    }
    fn findings_list(&self) -> Vec<FindingRow> {
        self.findings.clone()
    }
    fn journal_entries(&self) -> Vec<JournalRow> {
        self.journal.clone()
    }
}

// ---------- Item 2: Suche Statusfilter-Toggle (FixtureSource) ----------

#[test]
fn search_status_filter_cycles_without_breaking_default() {
    let src = FixtureSource::new();
    let mut app = App::new(&src, Theme::mono());
    app.open_search("probelauf lieferant");

    let default_out = text_of(&app, 160, 45);
    assert!(default_out.contains("· superseded"), "Standardsuche zeigt auch superseded:\n{default_out}");
    assert!(!default_out.contains("no superseded"), "Standardsuche trägt keinen Status-Pill");

    // 1x Ctrl-S → HideSuperseded
    app.press("Ctrl-s");
    let hidden = text_of(&app, 160, 45);
    assert!(hidden.contains("no superseded"), "Status-Pill fehlt:\n{hidden}");
    assert!(!hidden.contains("· superseded"), "superseded müssen ausgeblendet sein:\n{hidden}");

    // 2x Ctrl-S → ActiveOnly
    app.press("Ctrl-s");
    let active_only = text_of(&app, 160, 45);
    assert!(active_only.contains("active only"), "Active-Only-Status fehlt:\n{active_only}");

    // 3x Ctrl-S → SupersededOnly
    app.press("Ctrl-s");
    let sup_only = text_of(&app, 160, 45);
    assert!(sup_only.contains("superseded only"), "Superseded-Only-Status fehlt:\n{sup_only}");
    assert!(sup_only.contains("· superseded"), "Nur superseded-Treffer erwartet:\n{sup_only}");

    // 4x Ctrl-S → wieder Standard (All); `Home` stellt auch die Ausgangsauswahl wieder her → bytegenau identisch!
    app.press("Ctrl-s Home");
    assert_eq!(text_of(&app, 160, 45), default_out, "Rückkehr auf All muss bytegenau identisch sein");
}

// ---------- Item 4: Ansichten 5 Findings & 6 Journal (MockSource) ----------

#[test]
fn findings_view_sorts_by_severity_filters_and_jumps_to_line() {
    let src = RichMockSource::sample();
    let mut app = App::new(&src, Theme::mono());
    app.press("5");
    assert_eq!(app.view(), View::Findings);

    let t = text_of(&app, 120, 30);
    assert!(t.contains("5 Findings") && t.contains("6 Journal"), "Reiter 5/6 fehlen:\n{t}");
    let err_pos = t.find("ERR").expect("ERR-Befund fehlt");
    let wrn_pos = t.find("WRN").expect("WRN-Befund fehlt");
    let inf_pos = t.find("INF").expect("INF-Befund fehlt");
    assert!(err_pos < wrn_pos && wrn_pos < inf_pos, "Sortierung ERR < WRN < INF verletzt:\n{t}");
    assert!(t.contains("flagged-stale") && t.contains("Old API endpoint"), "flagged-stale-Zeile fehlt:\n{t}");

    // Auswahl auf WRN flagged-stale bewegen → Detailfeld zeigt den vollen Grund ungekürzt
    app.press("j");
    let wrn_detail = text_of(&app, 120, 30);
    assert!(wrn_detail.contains("Old API endpoint deprecated"), "Voller flagged-stale-Grund im Detailfeld fehlt:\n{wrn_detail}");
    app.press("k");

    // Enter auf erstem Befund (ERR link-dead auf Zeile 36) → Reader auf exakter Zeile!
    app.press("Enter");
    assert_eq!(app.view(), View::Reader);
    assert!(app.reader_scroll() > 10, "Reader muss zur Befundzeile 36 gescrollt sein, scroll={}", app.reader_scroll());
    let rd = text_of(&app, 120, 30);
    assert!(rd.contains("Broken line marker"), "Befundzeile im Leser nicht sichtbar:\n{rd}");

    // Zurück zur Findings-Ansicht & Filter testen
    app.press("Esc");
    assert_eq!(app.view(), View::Findings);

    // f → nur Error
    app.press("f");
    let only_err = text_of(&app, 120, 30);
    assert!(only_err.contains("link-dead") && !only_err.contains("orphan"), "Severity-Filter Error:\n{only_err}");

    // f → nur Warning (flagged-stale)
    app.press("f");
    let only_wrn = text_of(&app, 120, 30);
    assert!(only_wrn.contains("flagged-stale") && !only_wrn.contains("link-dead"), "Severity-Filter Warning:\n{only_wrn}");

    // x → Filter löschen, dann c → Regel-Filter durchschalten
    app.press("x");
    app.press("c");
    let by_rule = text_of(&app, 120, 30);
    assert!(by_rule.contains("rule: flagged-stale"), "Regel-Filter aktiv:\n{by_rule}");
    assert!(!by_rule.contains("orphan"), "Nur gefilterte Regel sichtbar:\n{by_rule}");
}

#[test]
fn journal_view_chronology_filters_and_opens_referenced_note() {
    let src = RichMockSource::sample();
    let mut app = App::new(&src, Theme::mono());
    app.press("6");
    assert_eq!(app.view(), View::Journal);

    let t = text_of(&app, 120, 30);
    let newest_pos = t.find("2026-11-10").expect("neuester Eintrag fehlt");
    let older_pos = t.find("2026-11-08").expect("älterer Eintrag fehlt");
    assert!(newest_pos < older_pos, "Neueste Einträge zuerst:\n{t}");

    // Reihenfolge umkehren (`s`)
    app.press("s");
    let rev = text_of(&app, 120, 30);
    assert!(rev.find("2026-11-08").unwrap() < rev.find("2026-11-10").unwrap(), "Älteste zuerst nach `s`:\n{rev}");
    app.press("s");

    // Projektfilter (`p` → Alpha)
    app.press("p");
    let alpha = text_of(&app, 120, 30);
    assert!(alpha.contains("project: Alpha") && alpha.contains("2026-11-08") && !alpha.contains("Shipped release"), "Projektfilter Alpha:\n{alpha}");

    // Enter auf Alpha-Eintrag öffnet TargetNote direkt am `#Deep Target Section`-Anker!
    app.press("Enter");
    assert_eq!(app.view(), View::Reader);
    assert!(app.reader_scroll() > 10, "Journal-Zielanker muss scrollen, scroll={}", app.reader_scroll());
    let rd = text_of(&app, 120, 30);
    assert!(rd.contains("ANCHOR_LANDING_MARKER"), "Zielabschnitt im Leser nicht sichtbar:\n{rd}");

    // Zurück ins Journal, Filter leeren, Textfilter (`/`) testen
    app.press("Esc");
    assert_eq!(app.view(), View::Journal);
    app.press("x");
    app.press("/");
    app.type_text("staging");
    let filtered = text_of(&app, 120, 30);
    assert!(filtered.contains("Shipped release v2 to staging") && !filtered.contains("Reviewed deep heading"), "Textfilter:\n{filtered}");
    // Enter aus Filter-Eingabe öffnet direkt die Beta-Notiz
    app.press("Enter");
    assert_eq!(app.view(), View::Reader);
    assert!(text_of(&app, 120, 30).contains("BETA_NOTE_BODY"));
}

#[test]
fn findings_and_journal_tiny_size_ascii_and_ctrl_c_safety() {
    let src = RichMockSource::sample();
    for view_key in ["5", "6"] {
        // Zero-Panic bei winzigen Größen inkl. 10x5 und 1x1
        for (w, h) in [(1u16, 1u16), (10, 5), (40, 10), (60, 16), (80, 24), (160, 45)] {
            let mut app = App::new(&src, Theme::color());
            let _ = snapshot::render_app(&app, 80, 24);
            app.press(view_key);
            let buf = snapshot::render_app(&app, w, h);
            let txt = snapshot::to_text(&buf);
            assert_eq!(txt.lines().count(), h as usize);
            for l in txt.lines() {
                assert!(UnicodeWidthStr::width(l) <= w as usize, "view {view_key} {w}x{h}: {l:?}");
            }
            // Auch Tasten bei 10x5 dürfen nie paniken
            app.press("j k f c p s / a Backspace Esc Enter");
            let _ = snapshot::render_app(&app, w, h);
        }

        // Reine ASCII-Sicherheit bei allen Größen >= Mindestgröße
        let theme = Theme::mono().with_ascii(true);
        for (w, h) in [(60u16, 16u16), (80, 24), (120, 32)] {
            let mut app = App::new(&src, theme);
            app.press(view_key);
            let t = text_of(&app, w, h);
            assert!(t.is_ascii(), "view {view_key} {w}x{h} nicht reines ASCII:\n{t}");
            app.press("?");
            let help = text_of(&app, w, h);
            assert!(help.is_ascii() && help.contains("Keys"), "Hilfe view {view_key} nicht ASCII");
        }

        // Ctrl-C beendet in normaler Ansicht, bei Filter-Eingabe und bei 10x5
        let mut app = App::new(&src, Theme::mono());
        app.press(view_key);
        if view_key == "6" {
            app.press("/");
            app.type_text("abc");
        }
        app.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit, "Ctrl-C muss in view {view_key} (auch beim Tippen) beenden");

        let mut tiny = App::new(&src, Theme::mono());
        tiny.press(view_key);
        let _ = snapshot::render_app(&tiny, 10, 5);
        tiny.handle_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(tiny.quit, "Ctrl-C muss auch bei 10x5 in view {view_key} beenden");
    }
}

// ---------- Item 5: Leser-Upgrade (Anker, Dead/Ambiguous Links, [FLAGGED-STALE]) ----------

#[test]
fn reader_shows_flagged_stale_banner_only_on_flagged_notes_and_distinguishes_links() {
    let src = RichMockSource::sample();
    let mut app = App::new(&src, Theme::mono());

    // Markierte Notiz → kompaktes [FLAGGED-STALE]-Banner + Link-Unterscheidung
    app.open_reader("Projects/Alpha/IndexNote");
    let flagged_view = text_of(&app, 120, 30);
    assert!(
        flagged_view.contains("[FLAGGED-STALE] 2026-11-01: Old API endpoint deprecated"),
        "Flagged-Stale-Banner fehlt:\n{flagged_view}"
    );
    assert!(flagged_view.contains("[dead]"), "Toter Link muss mit [dead] markiert sein:\n{flagged_view}");
    assert!(flagged_view.contains("[ambiguous]"), "Mehrdeutiger Link muss mit [ambiguous] markiert sein:\n{flagged_view}");
    assert!(flagged_view.contains("#Deep Target"), "Anker muss im Link sichtbar sein:\n{flagged_view}");

    // Link 1 (#Deep Target Section) per Tab + Enter folgen → scrollt direkt zum Abschnitt!
    app.press("Tab Enter");
    assert_eq!(app.view(), View::Reader);
    let target_view = text_of(&app, 120, 30);
    assert!(app.reader_scroll() > 10, "Anker-Sprung muss scrollen");
    assert!(target_view.contains("ANCHOR_LANDING_MARKER"), "Ziel-Abschnitt nach Link-Sprung fehlt:\n{target_view}");
    // Unmarkierte Notiz → KEIN [FLAGGED-STALE]-Banner!
    assert!(!target_view.contains("[FLAGGED-STALE]"), "Unmarkierte Notiz darf kein Banner zeigen:\n{target_view}");

    // Zurück zur IndexNote, toten Link wählen → bleibt im Leser mit Meldung statt "Note not found"
    app.press("Esc");
    app.press("Tab Down Enter");
    let after_dead = text_of(&app, 120, 30);
    assert!(after_dead.contains("Dead link: MissingTarget"), "Meldung für toten Link fehlt:\n{after_dead}");
    assert!(!after_dead.contains("Note not found."), "Toter Link darf nicht in leeren Leser navigieren");

    // Mehrdeutigen Link wählen → Meldung
    app.press("Down Enter");
    let after_amb = text_of(&app, 120, 30);
    assert!(after_amb.contains("Ambiguous link: DupTarget"), "Meldung für mehrdeutigen Link fehlt:\n{after_amb}");
}

// ---------- Item 6: stats.rs StatsOptions & render_stats_with_options ----------

#[test]
fn stats_options_default_matches_existing_render_and_supports_all_filters_and_sorts() {
    let src = FixtureSource::new();
    let def = StatsOptions::default();
    assert_eq!(def.limit, Some(12));
    assert!(!def.all);
    assert_eq!(def.sort, StatsSort::Activity);
    assert_eq!(def.status, None);
    assert!(!def.findings_only);

    // Standard-Optionen sind bytegenau identisch zu `stats::render` und `stats::render_for`
    for w in [60u16, 80, 120] {
        assert_eq!(
            stats::render_stats_with_options(&src, w, false, false, &def),
            stats::render_for(&src, w, false, false),
            "render_stats_with_options default weicht ab bei {w}"
        );
        assert_eq!(
            stats::render_stats_with_options(&src, w, false, false, &def),
            stats::render(&src, w, false),
            "render_stats_with_options default weicht von render ab bei {w}"
        );
    }

    // `--all`: alle 24 Projekte, keine „12 of 24“-Kürzungszeile
    let all_out = stats::render_stats_with_options(
        &src,
        120,
        false,
        false,
        &StatsOptions { all: true, ..Default::default() },
    );
    assert!(all_out.contains("Zeitkapsel") && all_out.contains("Steuerkram"), "all=true muss alle Projekte zeigen:\n{all_out}");
    assert!(!all_out.contains(" of 24 projects"), "all=true darf keine Kürzungszeile zeigen:\n{all_out}");

    // `--limit 5`: genau 5 Projekte + „5 of 24 projects“
    let lim5 = stats::render_stats_with_options(
        &src,
        100,
        false,
        false,
        &StatsOptions { limit: Some(5), ..Default::default() },
    );
    assert!(lim5.contains("5 of 24 projects (by activity)"), "limit=5 Hinweis fehlt:\n{lim5}");
    for l in lim5.lines() {
        assert!(UnicodeWidthStr::width(l) <= 100);
    }

    // `--limit 0`: kein Panic
    let lim0 = stats::render_stats_with_options(
        &src,
        80,
        false,
        false,
        &StatsOptions { limit: Some(0), ..Default::default() },
    );
    assert!(lim0.contains("0 of 24 projects") && lim0.contains("Activity"));

    // `--sort name`: alphabetisch
    let by_name = stats::render_stats_with_options(
        &src,
        100,
        false,
        false,
        &StatsOptions { limit: Some(5), sort: StatsSort::Name, ..Default::default() },
    );
    assert!(by_name.contains("Balkonbewaesserung") && by_name.contains("(by name)"), "sort=name:\n{by_name}");
    assert!(!by_name.contains("Wetterstation"));

    // `--status active`: nur die 5 aktiven Projekte
    let active = stats::render_stats_with_options(
        &src,
        120,
        false,
        false,
        &StatsOptions { status: Some("active".into()), ..Default::default() },
    );
    assert!(active.contains("Fahrrad-Werkstatt") && active.contains("Podcast-Schnitt"), "active Projekte fehlen:\n{active}");
    assert!(!active.contains("Steuerkram") && !active.contains("Imkerei"), "nicht-aktive Projekte ausgeschlossen:\n{active}");

    // `--findings-only`: Projekte ohne Befunde (z. B. Balkonbewaesserung) werden gefiltert
    let findings_only = stats::render_stats_with_options(
        &src,
        120,
        false,
        false,
        &StatsOptions { all: true, findings_only: true, ..Default::default() },
    );
    assert!(findings_only.contains("Segelboot-Restaurierung"), "Projekt mit Befunden fehlt:\n{findings_only}");
    assert!(!findings_only.contains("Balkonbewaesserung"), "Projekt ohne Befunde muss entfallen:\n{findings_only}");

    // Leeres Filterergebnis: saubere Meldung, kein Panic
    let empty_filter = stats::render_stats_with_options(
        &src,
        80,
        true,
        false,
        &StatsOptions { status: Some("superseded".into()), ..Default::default() },
    );
    assert!(empty_filter.is_ascii());
    assert!(empty_filter.contains("No projects match the current filters."), "Leerer Filter:\n{empty_filter}");

    // `StatsSort::parse`
    assert_eq!(StatsSort::parse("activity"), Some(StatsSort::Activity));
    assert_eq!(StatsSort::parse("size"), Some(StatsSort::Size));
    assert_eq!(StatsSort::parse("age"), Some(StatsSort::Age));
    assert_eq!(StatsSort::parse("name"), Some(StatsSort::Name));
    assert_eq!(StatsSort::parse("findings"), Some(StatsSort::Findings));
    assert_eq!(StatsSort::parse("invalid"), None);
}

// ---------- Integrationstests mit echtem `wb_core::Vault` (`--features core`) ----------

#[cfg(feature = "core")]
mod core_upgrades {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use wb_core::{OpenOptions, Vault};
    use wb_tui::core_source::CoreSource;

    struct Fx {
        _tmp: tempfile::TempDir,
        vault: PathBuf,
        index: PathBuf,
    }

    fn fx() -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path().join("vault");
        let index = tmp.path().join("index");
        fs::create_dir_all(&vault).unwrap();
        Fx { _tmp: tmp, vault, index }
    }

    fn write_raw(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, content).unwrap();
    }

    fn open_synced(f: &Fx) -> Vault {
        let v = Vault::open(OpenOptions::new(&f.vault).index_dir(&f.index).read_only(true).create_index(true)).unwrap();
        v.sync().unwrap();
        v
    }

    // Item 2 (Core): `CoreSource::search` findet `superseded`-Notizen standardmäßig, Ctrl-S filtert sie!
    #[test]
    fn core_search_includes_superseded_by_default_and_toggles_via_ctrl_s() {
        let f = fx();
        write_raw(
            &f.vault,
            "Projects/Demo/00 Overview.md",
            "---\ntype: overview\nstatus: active\nchecked_on: 2026-11-01\n---\n# Demo\n\n## Themen\n- [[ActiveNote]]\n- [[OldNote]]\n",
        );
        write_raw(
            &f.vault,
            "Projects/Demo/ActiveNote.md",
            "---\ntype: topic\nstatus: active\nchecked_on: 2026-11-01\n---\n# Active Note\n\n## Stand\nQuantensprung in Version zwei.\n",
        );
        write_raw(
            &f.vault,
            "Projects/Demo/OldNote.md",
            "---\ntype: topic\nstatus: superseded\nchecked_on: 2026-11-01\n---\n# Old Note\n\n## Stand\nQuantensprung in Version eins.\n",
        );
        let v = open_synced(&f);
        let src = CoreSource::with_today(&v, Date::from_ymd(2026, 11, 10));

        let hits = src.search("Quantensprung", 20);
        assert_eq!(hits.len(), 2, "CoreSource::search muss auch superseded finden: {hits:?}");
        assert!(hits.iter().any(|h| h.status == Some(Status::Superseded)));

        let mut app = App::new(&src, Theme::mono());
        app.open_search("Quantensprung");
        let all_txt = text_of(&app, 120, 30);
        assert!(all_txt.contains("Old Note") && all_txt.contains("Active Note"), "Beide Treffer sichtbar:\n{all_txt}");

        app.press("Ctrl-s");
        let no_sup = text_of(&app, 120, 30);
        assert!(no_sup.contains("Active Note") && !no_sup.contains("Old Note"), "Ctrl-S blendet superseded aus:\n{no_sup}");
    }

    // Item 3 (Core): `CoreSource::notes` nutzt `section_kind_masks` ohne Plattenzugriff (0 Disk Reads!)
    #[test]
    fn core_notes_uses_section_kind_masks_without_disk_io() {
        let f = fx();
        write_raw(
            &f.vault,
            "Projects/Demo/00 Overview.md",
            "---\ntype: overview\nstatus: active\nchecked_on: 2026-11-01\n---\n# Demo\n\n## Stand\nOK\n\n## Offen\n- A\n",
        );
        write_raw(
            &f.vault,
            "Projects/Demo/RichTopic.md",
            "---\ntype: topic\nchecked_on: 2026-11-01\n---\n# Rich Topic\n\n## Stand\nS\n\n## Entscheidungen\nD\n\n## Sackgassen\nL\n\n## Prüfungen\nE\n\n## Quellen\nR\n",
        );
        let v = open_synced(&f);
        // Dateien nach dem Sync von der Platte löschen: wenn `CoreSource::notes` von Platte läse, wäre die Maske 0!
        fs::remove_file(f.vault.join("Projects/Demo/RichTopic.md")).unwrap();
        fs::remove_file(f.vault.join("Projects/Demo/00 Overview.md")).unwrap();

        let src = CoreSource::with_today(&v, Date::from_ymd(2026, 11, 10));
        let notes = src.notes("Demo");
        let rich = notes.iter().find(|n| n.title == "Rich Topic").expect("Rich Topic fehlt");
        assert!(rich.has(SectionKind::State), "State-Bit fehlt");
        assert!(rich.has(SectionKind::Decisions), "Decisions-Bit fehlt");
        assert!(rich.has(SectionKind::Lessons), "Lessons-Bit fehlt");
        assert!(rich.has(SectionKind::Evidence), "Evidence-Bit fehlt");
        assert!(rich.has(SectionKind::Sources), "Sources-Bit fehlt");
        assert!(!rich.has(SectionKind::Open), "Open-Bit darf nicht gesetzt sein");
    }

    // Items 4 & 5 (Core): Findings (inkl. flagged-stale), Journal, Reader-Banner, Dead/Ambiguous & #heading-Anker
    #[test]
    fn core_findings_journal_and_reader_upgrades_end_to_end() {
        let f = fx();
        let mut target_body = String::from(
            "---\ntype: topic\nchecked_on: 2026-11-01\n---\n# Deep Target\n\n## Intro\n\n",
        );
        for i in 1..=32 {
            target_body.push_str(&format!("Paragraph line {i:02}.\n"));
        }
        target_body.push_str("\n## Target Anchor\n\nCORE_ANCHOR_HIT reached cleanly.\n");

        let mut hub_body = String::from(
            "---\ntype: topic\nchecked_on: 2026-11-01\nflagged_stale: 2026-11-02\nflagged_reason: Needs check after migration\n---\n# Hub Note\n\n## Stand\n\n",
        );
        for i in 1..=20 {
            hub_body.push_str(&format!("Context line {i:02}.\n"));
        }
        hub_body.push_str("Anchor ref: [[Deep Target#Target Anchor]]\n");
        hub_body.push_str("Dead ref: [[TotallyMissingNote]]\n");
        hub_body.push_str("Ambiguous ref: [[DuplicateName]]\n");

        write_raw(
            &f.vault,
            "Projects/Alpha/00 Overview.md",
            "---\ntype: overview\nstatus: active\nchecked_on: 2026-11-01\n---\n# Alpha\n\n## Themen\n- [[Hub Note]]\n- [[Deep Target]]\n- [[Projects/Alpha/DuplicateName]]\n",
        );
        write_raw(&f.vault, "Projects/Alpha/Hub Note.md", &hub_body);
        write_raw(&f.vault, "Projects/Alpha/Deep Target.md", &target_body);
        write_raw(
            &f.vault,
            "Projects/Alpha/DuplicateName.md",
            "---\ntype: topic\nchecked_on: 2026-11-01\n---\n# DuplicateName A\n\nA.\n",
        );
        write_raw(
            &f.vault,
            "Projects/Beta/00 Overview.md",
            "---\ntype: overview\nstatus: active\nchecked_on: 2026-11-01\n---\n# Beta\n\n## Themen\n- [[Projects/Beta/DuplicateName]]\n",
        );
        write_raw(
            &f.vault,
            "Projects/Beta/DuplicateName.md",
            "---\ntype: topic\nchecked_on: 2026-11-01\n---\n# DuplicateName B\n\nB.\n",
        );
        write_raw(
            &f.vault,
            "Projects/Beta/OrphanNote.md",
            "---\ntype: topic\nchecked_on: 2026-11-01\n---\n# Orphan Note\n\nLonely.\n",
        );
        write_raw(
            &f.vault,
            "Journal/2026-11.md",
            "# 2026-11\n\n- 2026-11-05 10:00 [[Projects/Alpha/Deep Target]] Prepared deep anchor test\n- 2026-11-09 16:45 [[Projects/Beta/OrphanNote]] Created orphan test note\n",
        );

        let v = open_synced(&f);
        let src = CoreSource::with_today(&v, Date::from_ymd(2026, 11, 10));
        let mut app = App::new(&src, Theme::mono());

        // 5 Findings: ERR link-dead vor WRN flagged-stale vor INF orphan
        app.press("5");
        assert_eq!(app.view(), View::Findings);
        let fi = text_of(&app, 140, 32);
        assert!(fi.contains("link-dead") && fi.contains("flagged-stale") && fi.contains("Needs check after migration"), "Findings:\n{fi}");
        assert!(fi.find("ERR").unwrap() < fi.find("WRN").unwrap(), "ERR vor WRN:\n{fi}");
        assert!(fi.find("WRN").unwrap() < fi.find("INF").unwrap(), "WRN vor INF:\n{fi}");

        // Enter auf link-dead springt in Hub Note zur Zeile des toten Links + zeigt [FLAGGED-STALE]-Banner!
        app.press("Enter");
        assert_eq!(app.view(), View::Reader);
        let hub_rd = text_of(&app, 140, 32);
        assert!(hub_rd.contains("[FLAGGED-STALE] 2026-11-02: Needs check after migration"), "Banner fehlt:\n{hub_rd}");
        assert!(hub_rd.contains("TotallyMissingNote") && hub_rd.contains("[dead]"), "Toter Link im Leser:\n{hub_rd}");
        assert!(hub_rd.contains("DuplicateName") && hub_rd.contains("[ambiguous]"), "Mehrdeutiger Link im Leser:\n{hub_rd}");
        assert!(hub_rd.contains("#Target Anchor"), "Anker-Link im Leser:\n{hub_rd}");

        // Ersten ausgehenden Link (`Deep Target #Target Anchor`) folgen → scrollt direkt zu CORE_ANCHOR_HIT!
        app.press("Tab Enter");
        let target_rd = text_of(&app, 120, 24);
        assert!(app.reader_scroll() > 10, "Core-Anker muss scrollen, scroll={}", app.reader_scroll());
        assert!(target_rd.contains("CORE_ANCHOR_HIT"), "Zielabschnitt nach Link-Folge fehlt:\n{target_rd}");
        assert!(!target_rd.contains("[FLAGGED-STALE]"), "Unmarkierte Zielnotiz darf kein Banner zeigen");

        // 6 Journal: beide Projekte chronologisch, Enter öffnet referenzierte Notiz
        app.press("6");
        assert_eq!(app.view(), View::Journal);
        let jn = text_of(&app, 140, 32);
        assert!(jn.contains("2026-11-09") && jn.contains("2026-11-05"), "Journaleinträge fehlen:\n{jn}");
        assert!(jn.find("2026-11-09").unwrap() < jn.find("2026-11-05").unwrap(), "Neueste zuerst:\n{jn}");
        app.press("Enter");
        assert_eq!(app.view(), View::Reader);
        let opened = text_of(&app, 120, 24);
        assert!(opened.contains("Orphan Note") && opened.contains("Lonely."), "Journal-Enter öffnet Zielnotiz:\n{opened}");

        // Wave 5: `flagged-stale` zählt in CoreSource in `findings.stale` (S-Spalte) + StatsSort `notes`/`tokens`
        let projs = src.projects();
        let alpha = projs.iter().find(|p| p.name == "Alpha").unwrap();
        assert!(alpha.findings.stale >= 1, "flagged-stale muss in findings.stale zählen: {:?}", alpha.findings);

        assert_eq!(StatsSort::parse("notes"), Some(StatsSort::Notes));
        assert_eq!(StatsSort::parse("tokens"), Some(StatsSort::Tokens));
        let by_notes = stats::render_with_options(
            &src,
            100,
            Theme::mono(),
            false,
            &StatsOptions { sort: StatsSort::Notes, ..Default::default() },
        );
        assert!(by_notes.contains("Alpha") && by_notes.contains("Beta"), "{by_notes}");
    }
}
