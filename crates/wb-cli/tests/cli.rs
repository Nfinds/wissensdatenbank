//! Ende-zu-Ende-Tests der Binärdatei `wb` mit synthetischem Vault (zur Testzeit erzeugt).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

/// Vault und Index über die Umgebung, damit `more:`-Zeilen keine Testpfade tragen.
fn wb(vault: &Path, index: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wb"))
        .args(args)
        .env("WB_VAULT", vault)
        .env("WB_INDEX", index)
        .env_remove("WB_READONLY")
        .env_remove("WB_NO_SYNC")
        .output()
        .expect("wb starten")
}

fn fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    let w = |rel: &str, s: &str| {
        let p = vault.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    };
    w(
        "Projects/Demo/00 Overview.md",
        "---\ntype: overview\nstatus: active\npaths: [\"C:/Arbeit/Demo\"]\n---\n# Demo\n\n## Stand\n\nDer Prüfstand läuft.\n\n## Offene Punkte\n\n- Messung wiederholen\n\n## Themen\n\n- [[Messung|Messreihe am Prüfstand]]\n",
    );
    w("Projects/Demo/Messung.md", "---\ntype: topic\nchecked_on: 2026-11-01\n---\n# Messung\n\n## Stand\n\nDie Größe der Messreihe wächst. Ein zweiter Satz folgt.\n\n## Belege\n\n- Lauf 1 ok.\n");
    w("Projects/Demo/A/Gleich.md", "# Gleich A
");
    w("Projects/Demo/B/Gleich.md", "# Gleich B
");
    for i in 0..300 {
        w(&format!("Projects/Demo/Viele/Notiz {i:03}.md"), &format!("---\ntype: topic\n---\n# Notiz {i}\n\nFüllstoff {i} Okapi.\n"));
    }
    (tmp, vault, index)
}

fn stdout(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).expect("stdout ist UTF-8")
}

#[test]
fn two_processes_sync_concurrently() {
    let (_t, vault, index) = fixture();
    let spawn = || {
        Command::new(env!("CARGO_BIN_EXE_wb"))
            .arg("--vault")
            .arg(&vault)
            .arg("--index")
            .arg(&index)
            .args(["sync"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (a, b) = (spawn(), spawn());
    let (a, b) = (a.wait_with_output().unwrap(), b.wait_with_output().unwrap());
    assert!(a.status.success(), "a: {}", String::from_utf8_lossy(&a.stderr));
    assert!(b.status.success(), "b: {}", String::from_utf8_lossy(&b.stderr));
    let o = wb(&vault, &index, &["search", "Okapi", "--limit", "1"]);
    assert!(stdout(&o).contains("hits=1-1/300"), "{}", stdout(&o));
    assert_eq!(stdout(&wb(&vault, &index, &["sync"])).trim(), "sync scanned=304 added=0 changed=0 removed=0 touched=0 full=false errors=0");
}

#[test]
fn output_is_byte_identical_and_ascii_json() {
    let (_t, vault, index) = fixture();
    for args in [
        &["search", "Prüfstand", "Größe"][..],
        &["read", "Messung#Stand"],
        &["read", "Messung", "--outline"],
        &["context", "demo"],
        &["context", "--cwd", "C:/Arbeit/Demo/src"],
        &["check"],
        &["stats"],
        &["stats", "--json"],
        &["search", "Messreihe", "--json"],
    ] {
        let a = wb(&vault, &index, args);
        let b = wb(&vault, &index, args);
        assert!(a.status.success(), "{args:?}: {}", String::from_utf8_lossy(&a.stderr));
        assert_eq!(a.stdout, b.stdout, "{args:?}");
        assert!(!a.stdout.contains(&b'\r'), "nur LF: {args:?}");
        assert!(!a.stdout.contains(&0x1b), "keine ANSI-Farben: {args:?}");
    }
    let j = wb(&vault, &index, &["search", "Größe", "--json"]);
    assert!(j.stdout.is_ascii(), "JSON ist reines ASCII");
    let v: serde_json::Value = serde_json::from_slice(&j.stdout).unwrap();
    assert_eq!(v["query"], "Größe");
    let c = stdout(&wb(&vault, &index, &["context", "demo", "--budget", "50000"]));
    assert!(c.contains("Messreihe am Prüfstand"), "{c}");
    assert!(c.starts_with("project=Demo "), "{c}");
}

#[test]
fn exit_codes_and_errors() {
    let (_t, vault, index) = fixture();
    let o = wb(&vault, &index, &["search", "gibtesnichtxyz"]);
    assert_eq!(o.status.code(), Some(1));
    let o = wb(&vault, &index, &["read", "Gleich"]);
    assert_eq!(o.status.code(), Some(2), "mehrdeutig");
    assert!(String::from_utf8_lossy(&o.stderr).starts_with("error[ambiguous]"));
    let o = wb(&vault, &index, &["read", "Fehlt ganz"]);
    assert_eq!(o.status.code(), Some(1));
    // Nur-Lese mit Index im Vault: verweigert, nichts angelegt
    let o = Command::new(env!("CARGO_BIN_EXE_wb")).arg("--vault").arg(&vault).args(["--read-only", "search", "x"]).output().unwrap();
    assert_eq!(o.status.code(), Some(4), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stderr).contains("\nhint: --index"), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(!vault.join(".wb").exists());
}

#[test]
fn context_without_target_lists_projects_and_search_marks_superseded() {
    let (t, vault, index) = fixture();
    fs::write(vault.join("Projects/Demo/Alt.md"), "---\ntype: topic\nstatus: superseded\n---\n# Alt\n\nOkapi früher.\n").unwrap();
    let run = |dir: &Path, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_wb"))
            .current_dir(dir)
            .args(args)
            .env("WB_VAULT", &vault)
            .env("WB_INDEX", &index)
            .output()
            .unwrap()
    };
    let o = run(t.path(), &["context"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let s = stdout(&o);
    assert!(s.starts_with("projects=1 "), "{s}");
    assert!(s.contains("\n  Demo 305 ~"), "{s}");
    assert!(s.ends_with("note: `wb context <projekt>` öffnet ein Projekt\n"), "{s}");
    // ausdrücklich angegebener Ordner ohne Treffer bleibt ein Fehler
    assert_eq!(run(t.path(), &["context", "--cwd", "C:/nirgends"]).status.code(), Some(1));
    // Projekt: überholte nur als Zahl
    let s = stdout(&run(t.path(), &["context", "Demo", "--budget", "50000"]));
    assert!(s.contains("  superseded: 1 (wb search -p Demo -s superseded <begriffe>)"), "{s}");
    assert!(!s.contains("  Alt "), "{s}");
    // Suche: standardmäßig ohne superseded; mit --all oder -s superseded sichtbar und markiert
    let s = stdout(&run(t.path(), &["search", "Okapi", "früher", "--limit", "1"]));
    assert!(!s.contains("[SUPERSEDED]") && !s.contains("Projects/Demo/Alt"), "{s}");
    let s = stdout(&run(t.path(), &["search", "Okapi", "früher", "--all", "--limit", "1"]));
    assert!(s.lines().nth(1).is_some_and(|l| l.contains("[SUPERSEDED]")), "{s}");
    let o = run(t.path(), &["search", "Okapi", "-s", "superseded"]);
    assert!(stdout(&o).contains("hits=1-1/1"), "{}", stdout(&o));
    assert_eq!(run(t.path(), &["search", "Okapi", "-s", "veraltet"]).status.code(), Some(2));
}

#[test]
fn flag_stale_superseded_and_clear() {
    let (_t, vault, index) = fixture();
    let o = wb(&vault, &index, &["new", "Altlast Test", "-p", "demo", "--date", "2026-12-01"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    // Bestehendes `state:` im Frontmatter hinzufügen, um nicht-destruktives Markieren zu prüfen
    let p = vault.join("Projects/Demo/Altlast Test.md");
    let orig = fs::read_to_string(&p).unwrap().replace("checked_on: 2026-12-01\n", "checked_on: 2026-12-01\nstate: aktiv-im-betrieb\n");
    fs::write(&p, orig).unwrap();

    // --stale setzt flagged_stale (ohne `state:` zu überschreiben) und erscheint in wb check als Warning
    let o = wb(&vault, &index, &["flag", "Projects/Demo/Altlast Test", "--stale", "--reason", "Port geaendert", "--date", "2026-12-02"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(stdout(&o).contains("flagged-stale"), "{}", stdout(&o));
    let content = fs::read_to_string(&p).unwrap();
    assert!(content.contains("state: aktiv-im-betrieb"), "state: darf nicht ueberschrieben werden:\n{content}");
    assert!(content.contains("flagged_stale: 2026-12-02") && content.contains("flagged_reason: Port geaendert"), "{content}");
    let chk = wb(&vault, &index, &["check", "Projects/Demo/", "--no-age"]);
    assert!(stdout(&chk).contains("warn flagged-stale"), "{}", stdout(&chk));

    // --clear entfernt die Markierung wieder und bewahrt `state:`
    let o = wb(&vault, &index, &["flag", "Projects/Demo/Altlast Test", "--clear"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let content = fs::read_to_string(&p).unwrap();
    assert!(content.contains("state: aktiv-im-betrieb") && !content.contains("flagged_stale"), "{content}");
    let chk = wb(&vault, &index, &["check", "Projects/Demo/", "--no-age"]);
    assert!(!stdout(&chk).contains("flagged-stale"), "{}", stdout(&chk));

    // --superseded --replaced-by setzt status: superseded + superseded_by und blendet die Notiz in Standard-Suche aus
    let o = wb(
        &vault,
        &index,
        &["flag", "Projects/Demo/Altlast Test", "--superseded", "--reason", "abgeloest", "--replaced-by", "Projects/Demo/Messung"],
    );
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(fs::read_to_string(&p).unwrap().contains("superseded_by: Projects/Demo/Messung"));
    let s = wb(&vault, &index, &["search", "Altlast", "-t", "topic"]);
    assert_eq!(s.status.code(), Some(1), "{}", stdout(&s));
    let s_all = wb(&vault, &index, &["search", "Altlast", "-t", "topic", "--all"]);
    assert!(s_all.status.success() && stdout(&s_all).contains("[SUPERSEDED]"), "{}", stdout(&s_all));
}

fn snapshot(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    fn walk(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if p.is_dir() {
                out.insert(rel + "/", Vec::new());
                walk(root, &p, out);
            } else if rel == ".wb-lock" {
                // Sperrdatei: immer leer, und während ein Test sie hält, nicht lesbar.
                out.insert(rel, Vec::new());
            } else {
                out.insert(rel, fs::read(&p).unwrap());
            }
        }
    }
    walk(root, root, &mut out);
    out
}

#[test]
fn write_commands_new_log_mv() {
    let (_t, vault, index) = fixture();
    let o = wb(&vault, &index, &["new", "Größe neu", "-p", "demo", "--date", "2026-11-09"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(
        stdout(&o),
        "created Projects/Demo/Größe neu.md\nlink: [[Projects/Demo/Größe neu]]\nlinked: Projects/Demo/00 Overview.md L19\n"
    );
    assert_eq!(wb(&vault, &index, &["new", "größe NEU", "-p", "Demo"]).status.code(), Some(2), "Variante eines vorhandenen Namens");
    // §23.1: Beschreibung als Linktext; mit --no-link bleibt die Übersicht, der Eintrag steht in `next:`
    let o = wb(&vault, &index, &["new", "Zweite", "-p", "demo", "--summary", "Wozu die Notiz da ist"]);
    assert_eq!(stdout(&o), "created Projects/Demo/Zweite.md\nlink: [[Projects/Demo/Zweite]]\nlinked: Projects/Demo/00 Overview.md L20\n", "{}", String::from_utf8_lossy(&o.stderr));
    let o = wb(&vault, &index, &["new", "Dritte", "-p", "demo", "--summary", "Kurz", "--no-link"]);
    assert_eq!(
        stdout(&o),
        "created Projects/Demo/Dritte.md\nlink: [[Projects/Demo/Dritte]]\nnext: in Projects/Demo/00 Overview.md unter Themen verlinken: - [[Projects/Demo/Dritte|Kurz]]\n"
    );
    assert!(fs::read_to_string(vault.join("Projects/Demo/00 Overview.md")).unwrap().ends_with(
        "## Themen\n\n- [[Messung|Messreihe am Prüfstand]]\n- [[Projects/Demo/Größe neu]]\n- [[Projects/Demo/Zweite|Wozu die Notiz da ist]]\n"
    ));
    let c = stdout(&wb(&vault, &index, &["context", "demo", "--budget", "50000"]));
    assert!(c.contains("Wozu die Notiz da ist"), "{c}");
    let o = wb(&vault, &index, &["new", "Eine Quelle", "-t", "source", "--summary", "x"]);
    assert_eq!(o.status.code(), Some(2), "--summary nur für Themen");
    let o = wb(&vault, &index, &["new", "Vierte", "-p", "demo", "--json"]);
    let j: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!((j["linked_line"].as_u64(), j["entry"].as_str()), (Some(21), Some("- [[Projects/Demo/Vierte]]")), "{j}");
    let o = wb(&vault, &index, &["log", "-n", "Messung", "--date", "2026-11-09", "--time", "08:15", "Lauf", "zwei"]);
    assert_eq!(stdout(&o), "logged Journal/2026-11.md L1\n  - 2026-11-09 08:15 [[Projects/Demo/Messung]] Lauf zwei\n", "{}", String::from_utf8_lossy(&o.stderr));
    let o = wb(&vault, &index, &["mv", "Messung", "Messung alt"]);
    assert_eq!(
        stdout(&o),
        "moved Projects/Demo/Messung.md -> Projects/Demo/Messung alt.md links=2 notes=2\n  Journal/2026-11.md 1\n  Projects/Demo/00 Overview.md 1\nnext: wb read 'Projects/Demo/Messung alt'\n",
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(fs::read_to_string(vault.join("Projects/Demo/00 Overview.md")).unwrap().contains("- [[Projects/Demo/Messung alt|Messreihe am Prüfstand]]\n"));
    let o = wb(&vault, &index, &["check", "--json"]);
    assert!(!stdout(&o).contains("link-dead"), "{}", stdout(&o));
    let o = wb(&vault, &index, &["mv", "Messung alt", "Messung", "--json"]);
    assert!(stdout(&o).starts_with("{
  \"from\": \"Projects/Demo/Messung alt.md\",
  \"to\": \"Projects/Demo/Messung.md\","), "{}", stdout(&o));
    assert!(stdout(&o).is_ascii());
}

#[test]
fn two_processes_log_concurrently_lose_no_line() {
    let (_t, vault, index) = fixture();
    assert!(wb(&vault, &index, &["sync"]).status.success());
    let spawn = |who: usize| {
        let (vault, index) = (vault.clone(), index.clone());
        std::thread::spawn(move || {
            for i in 0..40 {
                let o = wb(&vault, &index, &["log", "--date", "2026-12-02", &format!("Prozess {who} Zeile {i:02}")]);
                assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            }
        })
    };
    let (a, b) = (spawn(1), spawn(2));
    a.join().unwrap();
    b.join().unwrap();
    let text = fs::read_to_string(vault.join("Journal/2026-12.md")).unwrap();
    let lines: std::collections::BTreeSet<&str> = text.lines().collect();
    assert_eq!(text.lines().count(), 80);
    assert_eq!(lines.len(), 80);
    for who in [1, 2] {
        for i in 0..40 {
            assert!(lines.contains(format!("- 2026-12-02 Prozess {who} Zeile {i:02}").as_str()));
        }
    }
}

#[test]
fn interrupted_mv_is_completed_on_next_start() {
    let (_t, clean, clean_index) = fixture();
    let (_u, vault, index) = fixture();
    assert!(wb(&clean, &clean_index, &["mv", "Messung", "Neu/Größe Messung"]).status.success());
    assert!(wb(&vault, &index, &["sync"]).status.success());
    let o = Command::new(env!("CARGO_BIN_EXE_wb"))
        .arg("--vault")
        .arg(&vault)
        .arg("--index")
        .arg(&index)
        .args(["mv", "Messung", "Neu/Größe Messung"])
        .env("WB_FAULT_MV", "crash:1")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(99), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(vault.join(".wb-mv-pending").exists(), "Ausführungsliste liegt nach dem Abbruch");
    assert_ne!(snapshot(&vault), snapshot(&clean), "Abbruch mitten im Umschreiben");
    // Nur-Lese-Aufruf rührt nichts an
    let before = snapshot(&vault);
    assert!(wb(&vault, &index, &["--read-only", "check"]).status.code().is_some());
    assert_eq!(snapshot(&vault), before);
    // nächster schreibfähiger Start führt zu Ende: gleicher Endzustand wie ohne Abbruch
    let o = wb(&vault, &index, &["check"]);
    assert!(o.status.code().is_some_and(|c| c < 3), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(snapshot(&vault), snapshot(&clean));
    assert!(!stdout(&wb(&vault, &index, &["check"])).contains("link-dead"));
}

#[test]
fn write_commands_refuse_read_only_with_exit_4() {
    let (_t, vault, index) = fixture();
    assert!(wb(&vault, &index, &["sync"]).status.success());
    let before = snapshot(&vault);
    for args in [&["new", "Neu", "-p", "Demo"][..], &["log", "Text"], &["mv", "Messung", "Anders"]] {
        let mut a = vec!["--read-only"];
        a.extend_from_slice(args);
        let o = wb(&vault, &index, &a);
        assert_eq!(o.status.code(), Some(4), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        assert!(stdout(&o).is_empty());
        let o = Command::new(env!("CARGO_BIN_EXE_wb")).arg("--vault").arg(&vault).arg("--index").arg(&index).args(args).env("WB_READONLY", "1").output().unwrap();
        assert_eq!(o.status.code(), Some(4), "WB_READONLY {args:?}");
    }
    assert_eq!(snapshot(&vault), before);
}

// ---------------- §19: wb mv abnahmereif ----------------

fn wb_env(vault: &Path, index: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_wb"));
    c.args(args).env("WB_VAULT", vault).env("WB_INDEX", index).env_remove("WB_READONLY").env_remove("WB_NO_SYNC").env_remove("WB_FAULT_MV");
    for (k, v) in envs {
        c.env(k, v);
    }
    c.output().expect("wb starten")
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Notizen und Ordner ohne die Verwaltungsdateien der Schreibbefehle (`.wb-lock`, `.wb-tmp/`).
fn notes_snapshot(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    snapshot(root).into_iter().filter(|(k, _)| k != ".wb-lock" && !k.starts_with(".wb-tmp/")).collect()
}

/// Fixture mit Journalzeile auf `Messung`, damit ein `mv` vier Schritte hat
/// (Ordner anlegen, Übersicht, Journal, Umbenennen).
fn mv_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let (t, vault, index) = fixture();
    fs::write(vault.join("Projects/Demo/Thema Zwei.md"), "---\ntype: topic\n---\n# Thema Zwei\n\nNoch ein Thema.\n").unwrap();
    let o = wb(&vault, &index, &["log", "-n", "Projects/Demo/Messung", "--date", "2026-11-09", "Lauf", "eins"]);
    assert!(o.status.success(), "{}", stderr(&o));
    (t, vault, index)
}

#[test]
fn mv_predictable_failures_exit_2_and_create_nothing() {
    let (_t, vault, index) = mv_fixture();
    let before = snapshot(&vault);
    let long_name = "x".repeat(256);
    let long_path = format!("Projects/Demo/{}/{}", "a".repeat(150), "b".repeat(120));
    for target in ["Projects/Demo/Thema Zwei.md/Neu", long_name.as_str(), long_path.as_str(), "", "  ", "/"] {
        let o = wb(&vault, &index, &["mv", "Projects/Demo/Messung", target]);
        assert_eq!(o.status.code(), Some(2), "{target:?}: {}", stderr(&o));
        assert!(stdout(&o).is_empty(), "{target:?}");
        assert_eq!(snapshot(&vault), before, "{target:?}: nichts angelegt, auch keine Sperre oder Liste");
    }
    let o = wb(&vault, &index, &["mv", "Projects/Demo/Messung", "Projects/Demo/Thema Zwei.md/Neu"]);
    assert!(stderr(&o).contains("Zielordner Projects/Demo/Thema Zwei.md gibt es schon als Datei"), "{}", stderr(&o));
    let o = wb(&vault, &index, &["mv", "Projects/Demo/Messung", &long_name]);
    assert!(stderr(&o).contains("Dateiname zu lang"), "{}", stderr(&o));
    // `wb new` prüft genauso
    let o = wb(&vault, &index, &["new", &long_name, "-p", "Demo"]);
    assert_eq!(o.status.code(), Some(2), "{}", stderr(&o));
    assert_eq!(snapshot(&vault), before);
}

#[test]
fn mv_failed_step_is_rolled_back_completely() {
    let (_t, vault, index) = mv_fixture();
    let before = notes_snapshot(&vault);
    for n in 0..4 {
        let spec = format!("fail:{n}");
        let o = wb_env(&vault, &index, &["mv", "Projects/Demo/Messung", "Neu/Größe Messung"], &[("WB_FAULT_MV", &spec)]);
        assert_eq!(o.status.code(), Some(3), "{spec}: {}", stderr(&o));
        assert!(stderr(&o).contains("vollständig zurückgenommen"), "{spec}: {}", stderr(&o));
        assert!(!vault.join(".wb-mv-pending").exists(), "{spec}: Liste entfernt");
        assert_eq!(notes_snapshot(&vault), before, "{spec}: alles wie vorher");
        assert_eq!(fs::read_dir(vault.join(".wb-tmp")).map(|d| d.count()).unwrap_or(0), 0, "{spec}: keine Reste");
    }
    // Danach gelingt derselbe Umzug.
    let o = wb(&vault, &index, &["mv", "Projects/Demo/Messung", "Neu/Größe Messung"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(vault.join("Neu/Größe Messung.md").exists());
}

/// Echter Fehler beim letzten Schritt: ein anderes Programm hält die Notiz ohne Löschfreigabe offen.
#[cfg(windows)]
#[test]
fn mv_with_note_held_open_is_rolled_back() {
    use std::os::windows::fs::OpenOptionsExt;
    let (_t, vault, index) = mv_fixture();
    let before = notes_snapshot(&vault);
    let held = fs::OpenOptions::new().read(true).share_mode(1 /* FILE_SHARE_READ */).open(vault.join("Projects/Demo/Messung.md")).unwrap();
    let o = wb(&vault, &index, &["mv", "Projects/Demo/Messung", "Neu/Größe Messung"]);
    drop(held);
    assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
    assert!(stderr(&o).contains("vollständig zurückgenommen"), "{}", stderr(&o));
    assert!(!vault.join(".wb-mv-pending").exists());
    assert_eq!(notes_snapshot(&vault), before, "Übersicht und Journal zurückgeschrieben, Ordner Neu entfernt");
}

#[test]
fn mv_stuck_keeps_reads_running_and_write_errors_name_the_cure() {
    let (_t, vault, index) = mv_fixture();
    let before = notes_snapshot(&vault);
    let stuck = [("WB_FAULT_MV", "stuck:2")];
    let o = wb_env(&vault, &index, &["mv", "Projects/Demo/Messung", "Neu/Größe Messung"], &stuck);
    assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
    assert!(stderr(&o).contains(".wb-mv-pending") && stderr(&o).contains("wb sync"), "{}", stderr(&o));
    assert!(vault.join(".wb-mv-pending").exists(), "Liste bleibt, solange nichts heilt");
    // Lesebefehle laufen weiter, mit einer note:-Zeile.
    for args in [&["search", "Okapi", "--limit", "1"][..], &["read", "Projects/Demo/00 Overview"], &["context", "Demo"], &["check", "Projects/Demo/A"]] {
        let o = wb_env(&vault, &index, args, &stuck);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {}", stderr(&o));
        assert!(stderr(&o).contains("note: unterbrochenes wb mv hängt") && stderr(&o).contains(".wb-mv-pending"), "{args:?}: {}", stderr(&o));
    }
    // Schreibbefehle verweigern mit Datei und heilendem Befehl.
    for args in [&["new", "Noch neu", "-p", "Demo"][..], &["log", "Text"], &["mv", "Projects/Demo/Thema Zwei", "Thema Drei"]] {
        let o = wb_env(&vault, &index, args, &stuck);
        assert_eq!(o.status.code(), Some(3), "{args:?}: {}", stderr(&o));
        let e = stderr(&o);
        assert!(e.contains(".wb-mv-pending") && e.contains("heilt `wb sync`"), "{args:?}: {e}");
    }
    // Ursache behoben: `wb sync` nimmt den Umzug zurück.
    let o = wb(&vault, &index, &["sync"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(!stderr(&o).contains("note:"), "{}", stderr(&o));
    assert!(!vault.join(".wb-mv-pending").exists());
    assert_eq!(notes_snapshot(&vault), before);
    assert!(wb(&vault, &index, &["mv", "Projects/Demo/Messung", "Neu/Größe Messung"]).status.success());
}

#[test]
fn three_concurrent_mv_of_one_note_make_exactly_one_target() {
    for round in 0..2 {
        let (_t, vault, index) = mv_fixture();
        assert!(wb(&vault, &index, &["sync"]).status.success());
        let targets = ["Ziel A", "Ziel B", "Ziel C"];
        let children: Vec<_> = targets
            .iter()
            .map(|t| {
                Command::new(env!("CARGO_BIN_EXE_wb"))
                    .args(["mv", "Projects/Demo/Messung", t])
                    .env("WB_VAULT", &vault)
                    .env("WB_INDEX", &index)
                    .env_remove("WB_FAULT_MV")
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let outs: Vec<Output> = children.into_iter().map(|c| c.wait_with_output().unwrap()).collect();
        let ok = outs.iter().filter(|o| o.status.success()).count();
        assert_eq!(ok, 1, "Runde {round}: genau ein mv gelingt: {:?}", outs.iter().map(stderr).collect::<Vec<_>>());
        for o in outs.iter().filter(|o| !o.status.success()) {
            assert!(matches!(o.status.code(), Some(1) | Some(3)), "Runde {round}: {}", stderr(o));
        }
        let present: Vec<_> = targets.iter().filter(|t| vault.join(format!("Projects/Demo/{t}.md")).exists()).collect();
        assert_eq!(present.len(), 1, "Runde {round}: genau eine Zielnotiz");
        assert!(!vault.join("Projects/Demo/Messung.md").exists());
        assert!(!vault.join(".wb-mv-pending").exists());
        let overview = fs::read_to_string(vault.join("Projects/Demo/00 Overview.md")).unwrap();
        assert!(overview.contains(&format!("[[Projects/Demo/{}|Messreihe am Prüfstand]]", present[0])), "{overview}");
        assert!(!stdout(&wb(&vault, &index, &["check"])).contains("link-dead"));
    }
}

#[test]
fn write_command_waits_for_lock_then_exit_3_without_change() {
    let (_t, vault, index) = mv_fixture();
    let lock = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(vault.join(".wb-lock")).unwrap();
    lock.lock().unwrap();
    let before = snapshot(&vault);
    let wait = [("WB_LOCK_WAIT_MS", "300")];
    for args in [&["mv", "Projects/Demo/Messung", "Neu/Größe Messung"][..], &["log", "Text"], &["new", "Noch neu", "-p", "Demo"]] {
        let t0 = std::time::Instant::now();
        let o = wb_env(&vault, &index, args, &wait);
        assert_eq!(o.status.code(), Some(3), "{args:?}: {}", stderr(&o));
        assert!(t0.elapsed() >= std::time::Duration::from_millis(300), "wartet kurz");
        assert!(stderr(&o).contains("ein anderer Schreibbefehl läuft") && stderr(&o).contains("nichts wurde geändert"), "{}", stderr(&o));
        assert_eq!(snapshot(&vault), before, "{args:?}");
    }
    drop(lock);
    assert!(wb(&vault, &index, &["mv", "Projects/Demo/Messung", "Neu/Größe Messung"]).status.success());
}

#[test]
fn write_commands_need_full_path_or_full_name() {
    let (_t, vault, index) = mv_fixture();
    let before = snapshot(&vault);
    // Namensanfang reicht nicht: Exit 1 mit Vorschlag.
    let o = wb(&vault, &index, &["mv", "Mess", "Anders"]);
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    assert!(stderr(&o).contains("Projects/Demo/Messung"), "Vorschlag: {}", stderr(&o));
    let o = wb(&vault, &index, &["log", "-n", "Mess", "Text"]);
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    // Pfadende ist kein voller Pfad.
    assert_eq!(wb(&vault, &index, &["mv", "Demo/Messung", "Anders"]).status.code(), Some(1));
    // Journaldateien sind nicht umbenennbar.
    for j in ["Journal/2026-11", "Journal/2026-11.md", "2026-11"] {
        let o = wb(&vault, &index, &["mv", j, "Anders"]);
        assert_eq!(o.status.code(), Some(2), "{j}: {}", stderr(&o));
        assert!(stderr(&o).contains("Journaldateien lassen sich nicht umbenennen"), "{j}: {}", stderr(&o));
    }
    assert_eq!(snapshot(&vault), before);
    // Voller Name und voller Pfad (auch mit .md, `\` und anderer Schreibweise) gehen.
    assert!(wb(&vault, &index, &["log", "-n", "messung", "Text"]).status.success());
    let o = wb(&vault, &index, &["mv", "Messung", "Messung alt"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let o = wb(&vault, &index, &["mv", "Projects\\Demo\\Messung alt.md", "Messung"]);
    assert!(o.status.success(), "{}", stderr(&o));
    // Gleicher Name in zwei Ordnern bleibt mehrdeutig.
    assert_eq!(wb(&vault, &index, &["mv", "Gleich", "Anders"]).status.code(), Some(2));
}

#[test]
fn check_json_pages_with_limit_offset_and_more() {
    let (_t, vault, index) = fixture();
    let all: serde_json::Value = serde_json::from_slice(&wb(&vault, &index, &["check", "--json", "--limit", "1000"]).stdout).unwrap();
    let total = all["total"].as_u64().unwrap() as usize;
    assert!(total > 3, "Fixture hat Befunde: {all}");
    assert_eq!(all["findings"].as_array().unwrap().len(), total);
    assert!(all.get("more").is_none());
    let o = wb(&vault, &index, &["check", "--json", "--limit", "2", "--offset", "1"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let page: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(page["total"].as_u64(), Some(total as u64));
    assert_eq!(page["offset"].as_u64(), Some(1));
    assert_eq!(page["shown"].as_u64(), Some(2));
    assert_eq!(page["findings"].as_array().unwrap()[..], all["findings"].as_array().unwrap()[1..3]);
    let more = page["more"].as_str().unwrap();
    assert!(more.starts_with("wb ") && more.contains(" check") && more.contains("--json") && more.contains("--limit 2") && more.contains("--offset 3"), "{more}");
    // Hinter dem Ende: leere Seite, Exit 0, kein more.
    let o = wb(&vault, &index, &["check", "--json", "--offset", "100000"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let end: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(end["shown"].as_u64(), Some(0));
    assert!(end.get("more").is_none());
}

/// §23.2: Fehler vor Warnungen vor Hinweisen; Hinweise über den ganzen Vault gebündelt.
#[test]
fn check_lists_errors_first_and_bundles_info() {
    let (_t, vault, index) = fixture();
    // Fehler in einer Notiz, die nach dem Pfad hinter 300 Hinweisen läge
    fs::write(vault.join("Projects/Demo/Zz Tot.md"), "---\ntype: topic\n---\n# Tot\n\n[[Gibt es nicht]]\n").unwrap();
    let rank = |l: &str| if l.contains(" error ") { 0 } else if l.contains(" warn ") { 1 } else { 2 };
    let o = wb(&vault, &index, &["check"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let s = stdout(&o);
    let lines: Vec<&str> = s.lines().collect();
    assert!(lines[0].starts_with("findings=") && lines[0].contains(" link-dead=1 ") && lines[0].contains(" orphan="), "{s}");
    let dead = lines.iter().position(|l| l.starts_with("Projects/Demo/Zz Tot:6 error link-dead: ")).expect(&s);
    let single: Vec<&str> = lines[1..].iter().copied().take_while(|l| !l.starts_with("info ") && !l.starts_with("note: ")).collect();
    assert!(dead <= single.len(), "{s}");
    assert!(single.iter().all(|l| rank(l) < 2), "kein Hinweis einzeln: {s}");
    assert!(single.windows(2).all(|w| rank(w[0]) <= rank(w[1])), "nach Schwere: {s}");
    let orphan = lines.iter().find(|l| l.starts_with("info orphan ")).expect(&s);
    assert!(orphan.contains(": Projects/Demo/ ") && orphan.ends_with(" | hint: aus der Übersicht verlinken"), "{orphan}");
    assert!(s.ends_with("note: Hinweise (info) je Regel gebündelt; einzeln mit `wb check <Ordner>` oder `wb check --all`\n"), "{s}");
    assert!(lines.len() < 20, "kurz trotz {} Befunden: {s}", lines[0]);
    assert_eq!(wb(&vault, &index, &["check", "--strict"]).status.code(), Some(1));

    // --all und Pfadpräfix: jeder Befund einzeln, die Fortsetzung führt --all mit
    let all = stdout(&wb(&vault, &index, &["check", "--all"]));
    assert!(all.contains(" info orphan: ") && !all.contains("gebündelt"), "{all}");
    let listed: Vec<&str> = all.lines().skip(1).filter(|l| !l.starts_with("note: ") && !l.starts_with("more: ")).collect();
    assert_eq!(listed.len(), 50);
    assert!(listed.windows(2).all(|w| rank(w[0]) <= rank(w[1])), "{all}");
    let more = all.lines().find(|l| l.starts_with("more: ")).expect(&all);
    assert!(more.contains(" --all") && more.contains("--offset 50"), "{more}");
    let p = stdout(&wb(&vault, &index, &["check", "Projects/Demo/Viele"]));
    assert!(p.contains("Projects/Demo/Viele/Notiz 000:1 info orphan: ") && !p.contains("gebündelt"), "{p}");

    // JSON: vollständig, dieselbe Reihenfolge wie der Text
    let j: serde_json::Value = serde_json::from_slice(&wb(&vault, &index, &["check", "--json", "--limit", "1000"]).stdout).unwrap();
    let f = j["findings"].as_array().unwrap();
    assert_eq!(Some(f.len() as u64), j["total"].as_u64());
    let sev = |x: &serde_json::Value| ["error", "warning", "info"].iter().position(|s| x["severity"] == *s).unwrap();
    assert!(f.windows(2).all(|w| sev(&w[0]) <= sev(&w[1])), "{j}");
    assert!(f.iter().filter(|x| x["code"] == "orphan").count() > 300);
    for (l, x) in listed.iter().zip(f) {
        assert!(l.contains(&format!(" {}: ", x["code"].as_str().unwrap())), "{l} / {x}");
    }
}

#[test]
fn small_fixes_of_review_19_5() {
    let (_t, vault, index) = mv_fixture();
    // Tage, die es nicht gibt
    for d in ["2026-02-29", "2026-02-30", "2026-04-31", "2026-13-01"] {
        assert_eq!(wb(&vault, &index, &["log", "--date", d, "Text"]).status.code(), Some(2), "log {d}");
        assert_eq!(wb(&vault, &index, &["new", "Datum", "-p", "Demo", "--date", d]).status.code(), Some(2), "new {d}");
    }
    assert!(wb(&vault, &index, &["log", "--date", "2028-02-29", "Schalttag"]).status.success());
    // Steuerzeichen fallen beim Schreiben weg
    let o = wb(&vault, &index, &["log", "--date", "2026-11-10", "Rot\u{1b}[31m und \u{202e}verkehrt\u{2028}Ende"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let j = fs::read_to_string(vault.join("Journal/2026-11.md")).unwrap();
    assert!(j.contains("- 2026-11-10 Rot[31m und verkehrt Ende\n"), "{j}");
    let o = wb(&vault, &index, &["new", "Kon\u{7}trolle\u{202e}", "-p", "Demo", "--date", "2026-11-10"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(vault.join("Projects/Demo/Kontrolle.md").exists());
    // Ausgabe ersetzt U+202E, U+2028, U+2029 sichtbar
    fs::write(vault.join("Projects/Demo/Zeichen.md"), "# Zeichen\n\nVor\u{202e}her und\u{2028}dann\u{2029}fertig.\n").unwrap();
    let s = stdout(&wb(&vault, &index, &["read", "Projects/Demo/Zeichen"]));
    assert!(!s.contains('\u{202e}') && !s.contains('\u{2028}') && !s.contains('\u{2029}'), "{s}");
    assert!(s.contains("Vor\u{fffd}her und\u{2424}dann\u{2424}fertig."), "{s}");
    // Verwaiste Zwischendateien räumt der nächste Schreibbefehl weg
    fs::create_dir_all(vault.join(".wb-tmp")).unwrap();
    fs::write(vault.join(".wb-tmp/mv-1-2-3"), "Rest").unwrap();
    fs::write(vault.join("Projects/Demo/.Messung.md.wbtmp-42"), "Rest").unwrap();
    assert!(wb(&vault, &index, &["log", "--date", "2026-11-10", "aufräumen"]).status.success());
    assert!(!vault.join(".wb-tmp/mv-1-2-3").exists());
    assert!(!vault.join("Projects/Demo/.Messung.md.wbtmp-42").exists());
    // Unbekannter Pfad bei check: Exit 1
    let o = wb(&vault, &index, &["check", "Projects/Gibtsnicht"]);
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    // context unter dem Mindestbudget nennt die Anhebung, auch wenn alles passt
    let s = stdout(&wb(&vault, &index, &["context", "Demo", "--budget", "50"]));
    assert!(s.lines().next().unwrap().contains("budget=200(angehoben)"), "{s}");
    // read hält sich an das angehobene Budget, auch mit langem Abschnittstitel
    let long = "Ein sehr langer Abschnittstitel mit vielen Woertern, der kaum noch in eine Zeile passt und weitergeht";
    let body: String = (0..12).map(|i| format!("Satz {i} mit etwas Text, der erklaert, was hier steht. Noch ein Satz folgt.\n")).collect();
    fs::write(vault.join("Projects/Demo/Lang.md"), format!("# Lang\n\n## {long}\n\n{body}")).unwrap();
    for b in ["1", "60", "61", "80"] {
        let s = stdout(&wb(&vault, &index, &["read", &format!("Projects/Demo/Lang#{long}"), "--budget", b]));
        // Mindestens 60; reicht das nicht für Kopf und Abschnittstitel, nennt die Kopfzeile die Anhebung.
        let first = s.lines().next().unwrap();
        let raised = first.split(" budget=").nth(1).and_then(|x| x.strip_suffix("(angehoben)")).map(|x| x.parse::<usize>().unwrap());
        let limit = raised.unwrap_or_else(|| b.parse::<usize>().unwrap().max(60));
        assert!(b.parse::<usize>().unwrap() >= 60 || raised.is_some(), "{first}");
        let used: usize = s.lines().map(|l| (l.chars().count() * 2).div_ceil(7) + 1).sum();
        assert!(used <= limit, "--budget {b}: {used} > {limit}\n{s}");
    }
}

/// §20.1: ein Index im Vault, adressiert über die UNC-Freigabe desselben Laufwerks, ist im
/// Nur-Lese-Modus verweigert (Exit 4) und wird nicht angelegt. Überspringt sich ohne Freigabe.
#[cfg(windows)]
#[test]
fn read_only_refuses_index_inside_vault_over_unc() {
    let (_t, vault, _index) = fixture();
    let local = fs::canonicalize(&vault).unwrap();
    let plain = local.to_string_lossy().trim_start_matches(r"\\?\").to_string();
    let (drive, rest) = plain.split_once(':').unwrap();
    for host in ["localhost", "127.0.0.1"] {
        let unc_vault = std::path::PathBuf::from(format!(r"\\{host}\{drive}${rest}"));
        if fs::metadata(&unc_vault).is_err() {
            eprintln!("übersprungen: keine Freigabe {}", unc_vault.display());
            return;
        }
        let before = snapshot(&vault);
        for (v, i) in [(&vault, unc_vault.join(".idx")), (&unc_vault, vault.join(".idx")), (&unc_vault, unc_vault.join("sub/.idx"))] {
            let o = Command::new(env!("CARGO_BIN_EXE_wb")).arg("--vault").arg(v).arg("--index").arg(&i).args(["--read-only", "search", "Okapi"]).output().unwrap();
            assert_eq!(o.status.code(), Some(4), "{} / {}: {}", v.display(), i.display(), String::from_utf8_lossy(&o.stderr));
            assert_eq!(snapshot(&vault), before, "nichts angelegt");
        }
    }
}

#[test]
fn read_part_deduplicates_inherited_child_sections() {
    let (_t, vault, index) = fixture();
    fs::write(
        vault.join("Projects/Demo/Hierarchie.md"),
        "---\ntype: topic\nchecked_on: 2026-11-01\n---\n# Hierarchie\n\n## Stand\n\nObertext.\n\n### Details\n\nEinmaligerDetailText.\n\n## Aufbau\n\nAnderes.\n",
    )
    .unwrap();
    let o = wb(&vault, &index, &["read", "Projects/Demo/Hierarchie", "--part", "state"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let s = stdout(&o);
    assert_eq!(s.matches("EinmaligerDetailText.").count(), 1, "geerbter Unterabschnitt darf nur einmal erscheinen:\n{s}");
    assert!(!s.contains("Anderes."), "{s}");
}

#[test]
fn trust_signals_and_unified_findings_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    let w = |rel: &str, s: &str| {
        let p = vault.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    };
    w(
        "Projects/Alpha/00 Overview.md",
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-01\n---\n# Alpha\n\n## Stand\n\nHauptstand.\n\n### Details\n\nEinmaligeDetailzeile.\n\n## Themen\n\n- [[Flagged]] [[Old]] [[Exp]] [[DeadH]]\n",
    );
    w(
        "Projects/Alpha/Flagged.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-01\nflagged_stale: 2026-12-04\nflagged_reason: Port neu\n---\n# Flagged\n\n## Stand\n\n### Tiefe\n\nLuchs im Wald.\n",
    );
    w("Projects/Alpha/Old.md", "---\ntype: topic\nstatus: active\nchecked_on: 2026-09-01\n---\n# Old\n\nAlt genug fuer stale.\n");
    w("Projects/Alpha/Exp.md", "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-01\nexpires_on: 2026-12-10\n---\n# Exp\n\nAbgelaufen.\n");
    w("Projects/Alpha/DeadH.md", "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-01\n---\n# DeadH\n\nSiehe [[Projects/Alpha/00 Overview#NichtDa]].\n");
    w("Projects/OldProj/00 Overview.md", "---\ntype: overview\nstatus: superseded\nchecked_on: 2026-12-01\n---\n# OldProj\n\n- [[StillActive]]\n");
    w("Projects/OldProj/StillActive.md", "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-01\n---\n# StillActive\n\nLuchs im alten Projekt.\n");

    let env = [("WB_TODAY", "2026-12-15")];
    // 1. Standardsuche blendet Notizen aus superseded-Projekt aus und zeigt [FLAGGED-STALE] NACH ~{t}t
    let s = stdout(&wb_env(&vault, &index, &["search", "Luchs"], &env));
    assert!(!s.contains("OldProj"), "superseded-Projekt muss ausgeblendet sein:\n{s}");
    let hit_line = s.lines().nth(1).unwrap();
    let t_pos = hit_line.find("t ").expect(hit_line);
    let badge_pos = hit_line.find("[FLAGGED-STALE]").expect(hit_line);
    assert!(badge_pos > t_pos, "Badge muss NACH ~{{tokens}}t stehen: {hit_line}");
    assert!(hit_line.contains("(Flagged > Stand > Tiefe)"), "Breadcrumb NACH ~{{tokens}}t: {hit_line}");

    // Mit --all erscheint OldProj/StillActive mit [SUPERSEDED] NACH ~{t}t
    let s_all = stdout(&wb_env(&vault, &index, &["search", "Luchs", "--all"], &env));
    let sup_line = s_all.lines().find(|l| l.contains("OldProj/StillActive")).expect(&s_all);
    let st_pos = sup_line.find("t ").expect(sup_line);
    let sb_pos = sup_line.find("[SUPERSEDED]").expect(sup_line);
    assert!(sb_pos > st_pos, "{sup_line}");

    // Search JSON liefert kompakte Vertrauensfelder (`flagged_stale` mit 0.55× abgewertet)
    let sj: serde_json::Value = serde_json::from_slice(&wb_env(&vault, &index, &["search", "Luchs", "--all", "--json"], &env).stdout).unwrap();
    let hits = sj["hits"].as_array().unwrap();
    let hf = hits.iter().find(|h| h["address"].as_str().unwrap_or("").contains("Alpha/Flagged")).expect("Flagged-Treffer");
    assert_eq!(hf["flagged_stale"], "2026-12-04");
    assert_eq!(hf["flagged_reason"], "Port neu");
    assert_eq!(hf["breadcrumb"], "Flagged > Stand > Tiefe");
    let hs = hits.iter().find(|h| h["address"].as_str().unwrap_or("").contains("OldProj/StillActive")).expect("Superseded-Treffer");
    assert_eq!(hs["project_status"], "superseded");

    // 2. wb read zeigt [FLAGGED-STALE] / [SUPERSEDED] NACH ~{t}t sowie warn:-Zeile
    let r = stdout(&wb_env(&vault, &index, &["read", "Projects/Alpha/Flagged"], &env));
    let rh = r.lines().next().unwrap();
    assert!(rh.find("[FLAGGED-STALE]").unwrap() > rh.find("~").unwrap(), "{rh}");
    assert!(r.contains("warn: flagged-stale (2026-12-04): Port neu"), "{r}");
    let r_sup = stdout(&wb_env(&vault, &index, &["read", "Projects/OldProj/StillActive"], &env));
    let rsh = r_sup.lines().next().unwrap();
    assert!(rsh.find("[SUPERSEDED]").unwrap() > rsh.find("~").unwrap(), "{rsh}");
    assert!(r_sup.contains("warn: project status=superseded"), "{r_sup}");

    // 3. wb context zeigt [FLAGGED-STALE] beim Thema, [SUPERSEDED] beim Projekt, und dedupliziert ### Details
    let c = stdout(&wb_env(&vault, &index, &["context", "Alpha", "--budget", "50000"], &env));
    assert_eq!(c.matches("EinmaligeDetailzeile.").count(), 1, "geerbter Unterabschnitt nur einmal:\n{c}");
    let t_line = c.lines().find(|l| l.contains("  Flagged ")).expect(&c);
    assert!(t_line.find("[FLAGGED-STALE]").unwrap() > t_line.find("~").unwrap(), "{t_line}");
    let c_old = stdout(&wb_env(&vault, &index, &["context", "OldProj"], &env));
    assert!(c_old.lines().next().unwrap().contains("[SUPERSEDED]"), "{c_old}");

    // 4. Einheitliche Befundzahlen: wb stats --json, wb context --json und wb check --json stimmen 100 % überein
    let stats_j: serde_json::Value = serde_json::from_slice(&wb_env(&vault, &index, &["stats", "--json"], &env).stdout).unwrap();
    let alpha_stats = stats_j.as_array().unwrap().iter().find(|p| p["name"] == "Alpha").unwrap();
    let ctx_j: serde_json::Value = serde_json::from_slice(&wb_env(&vault, &index, &["context", "Alpha", "--json"], &env).stdout).unwrap();
    let chk_j: serde_json::Value = serde_json::from_slice(&wb_env(&vault, &index, &["check", "Projects/Alpha/", "--json"], &env).stdout).unwrap();
    assert_eq!(alpha_stats["findings"], chk_j["counts"], "stats vs check");
    assert_eq!(ctx_j["project"]["findings"], chk_j["counts"], "context vs check");
    assert_eq!(chk_j["counts"]["stale"], 1);
    assert_eq!(chk_j["counts"]["flagged-stale"], 1);
    assert_eq!(chk_j["counts"]["expired"], 1);
    assert_eq!(chk_j["counts"]["link-dead-heading"], 1);
}

#[test]
fn read_only_no_sync_uses_immutable_vault_index_without_writes() {
    let (_t, vault, _ext_index) = fixture();
    // Vault-lokalen Index unter <vault>/.wb anlegen
    let init = Command::new(env!("CARGO_BIN_EXE_wb"))
        .arg("--vault")
        .arg(&vault)
        .args(["sync", "--init"])
        .env_remove("WB_INDEX")
        .env_remove("WB_READONLY")
        .env_remove("WB_NO_SYNC")
        .output()
        .unwrap();
    assert!(init.status.success(), "{}", stderr(&init));
    let before = snapshot(&vault);
    assert!(!vault.join(".wb/index.db-shm").exists());

    // Ohne --no-sync: Exit 4
    let no_flag = Command::new(env!("CARGO_BIN_EXE_wb"))
        .arg("--vault")
        .arg(&vault)
        .args(["--read-only", "search", "Okapi"])
        .env_remove("WB_INDEX")
        .env_remove("WB_NO_SYNC")
        .output()
        .unwrap();
    assert_eq!(no_flag.status.code(), Some(4), "{}", stderr(&no_flag));

    // Mit --read-only --no-sync: alle Lesebefehle laufen ohne eine einzige Dateiänderung (kein -shm!)
    for args in [
        &["--read-only", "--no-sync", "search", "Okapi", "--limit", "2"][..],
        &["--read-only", "--no-sync", "read", "Messung"],
        &["--read-only", "--no-sync", "context", "Demo"],
        &["--read-only", "--no-sync", "check"],
        &["--read-only", "--no-sync", "stats", "--json"],
    ] {
        let o = Command::new(env!("CARGO_BIN_EXE_wb"))
            .arg("--vault")
            .arg(&vault)
            .args(args)
            .env_remove("WB_INDEX")
            .output()
            .unwrap();
        assert!(o.status.success(), "{args:?}: {}", stderr(&o));
    }
    assert_eq!(snapshot(&vault), before, "--read-only --no-sync darf nichts in .wb schreiben");
    assert!(!vault.join(".wb/index.db-shm").exists());

    // Schreibbefehl / sync bleiben auch mit --no-sync verweigert (Exit 4)
    let sync_ro = Command::new(env!("CARGO_BIN_EXE_wb"))
        .arg("--vault")
        .arg(&vault)
        .args(["--read-only", "--no-sync", "sync"])
        .env_remove("WB_INDEX")
        .output()
        .unwrap();
    assert_eq!(sync_ro.status.code(), Some(4), "{}", stderr(&sync_ro));

    // Nicht-leere WAL-Datei → Exit 4
    fs::write(vault.join(".wb/index.db-wal"), b"uncheckpointed").unwrap();
    let wal_ro = Command::new(env!("CARGO_BIN_EXE_wb"))
        .arg("--vault")
        .arg(&vault)
        .args(["--read-only", "--no-sync", "search", "Okapi"])
        .env_remove("WB_INDEX")
        .output()
        .unwrap();
    assert_eq!(wal_ro.status.code(), Some(4), "{}", stderr(&wal_ro));
}

#[test]
fn search_cli_filter_only_tags_dates_sort_and_project_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    let w = |rel: &str, s: &str| {
        let p = vault.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    };
    w(
        "Projects/Wissensbank/00 Overview.md",
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-01\ntags: [active, rust]\n---\n# Wissensbank\n\n## Offen\n\n- Filter testen\n",
    );
    w(
        "Projects/Wissensbank/Alt.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-03-01\ntags: [active]\n---\n# Alt\n\n## Offen\n\n- Altes Todo\n",
    );
    w(
        "Projects/Wissensbank/Drei.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-11-15\ntags: [active, sqlite]\n---\n# Drei\n\n## Stand\n\nLäuft stabil.\n",
    );

    // Filter-only: `wb search -k open` und `wb search --tag active`
    let o_open = wb(&vault, &index, &["search", "-k", "open"]);
    assert!(o_open.status.success(), "{}", stderr(&o_open));
    let s_open = stdout(&o_open);
    assert!(s_open.contains("hits=1-2/2") && s_open.contains("[open]"), "{s_open}");

    let o_tag = wb(&vault, &index, &["search", "--tag", "active", "--sort", "checked", "--limit", "1"]);
    assert!(o_tag.status.success(), "{}", stderr(&o_tag));
    let s_tag = stdout(&o_tag);
    assert!(s_tag.contains("Projects/Wissensbank/00 Overview"), "{s_tag}");
    assert!(s_tag.contains("more: ") && s_tag.contains("--tag active") && s_tag.contains("--sort checked"), "{s_tag}");

    // Datumsfilter `--since` / `--until`
    let o_date = wb(&vault, &index, &["search", "--tag", "active", "--since", "2026-11-01", "--until", "2026-11-30"]);
    assert!(o_date.status.success(), "{}", stderr(&o_date));
    assert!(stdout(&o_date).contains("Projects/Wissensbank/Drei") && stdout(&o_date).contains("hits=1-1/1"), "{}", stdout(&o_date));

    // Eindeutiger Projekt-Präfix `-p Wissen`
    let o_pref = wb(&vault, &index, &["search", "-p", "Wissen", "stabil"]);
    assert!(o_pref.status.success(), "{}", stderr(&o_pref));
    assert!(stdout(&o_pref).contains("Projects/Wissensbank/Drei"), "{}", stdout(&o_pref));

    // Unbekanntes `-p` → Exit 1 + `error[not-found]` + nächstliegender Projekt-Hinweis
    let o_miss = wb(&vault, &index, &["search", "-p", "Wissensbonk", "stabil"]);
    assert_eq!(o_miss.status.code(), Some(1), "{}", stderr(&o_miss));
    let e_miss = stderr(&o_miss);
    assert!(e_miss.starts_with("error[not-found]: ") && e_miss.contains("Wissensbank"), "{e_miss}");

    // Weder Begriffe noch Filter → Exit 2 (`error[usage]`)
    let o_empty = wb(&vault, &index, &["search"]);
    assert_eq!(o_empty.status.code(), Some(2), "{}", stderr(&o_empty));
    assert!(stderr(&o_empty).starts_with("error[usage]: "), "{}", stderr(&o_empty));
}

// ---------------- Wave 3A (UPG-03): Graph, Discovery, Temporal, List & Journal-Fixes ----------------

fn price(s: &str) -> u32 {
    s.lines().map(|l| ((l.chars().count() as u64 * 2).div_ceil(7) + 1) as u32).sum()
}

fn announced_budget(s: &str, requested: u32) -> u32 {
    if let Some(i) = s.find("budget=") {
        let rest = &s[i + 7..];
        if let Some(j) = rest.find("(angehoben)") {
            return rest[..j].parse().unwrap();
        }
    }
    if s.starts_with('{') {
        let v: serde_json::Value = serde_json::from_str(s).unwrap();
        if v["budget_raised"] == true {
            return v["budget"].as_u64().unwrap() as u32;
        }
    }
    requested
}

fn split_more_words(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut any = false;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            ' ' => {
                if any {
                    words.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            '\'' => {
                any = true;
                for d in it.by_ref() {
                    if d == '\'' {
                        break;
                    }
                    cur.push(d);
                }
            }
            '"' => {
                any = true;
                for d in it.by_ref() {
                    if d == '"' {
                        break;
                    }
                    cur.push(d);
                }
            }
            '\\' => {
                any = true;
                if let Some(d) = it.next() {
                    cur.push(d);
                }
            }
            c => {
                any = true;
                cur.push(c);
            }
        }
    }
    if any {
        words.push(cur);
    }
    words
}

fn wave3a_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    let w = |rel: &str, s: &str| {
        let p = vault.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    };
    w(
        "Projects/Alpha/00 Overview.md",
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-14\ntags: [rust, core]\n---\n# Alpha\n\n## Themen\n\n- [[Projects/Alpha/Root|Startknoten]]\n- [[Projects/Alpha/Hub]]\n- [[Projects/Alpha/Bridge]]\n- [[Projects/Alpha/Sibling]]\n",
    );
    w(
        "Projects/Alpha/Root.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-12\ntags: [rust, graph]\n---\n# Root\n\n## Kern\n\nVerweist auf [[Projects/Alpha/Hub#Stand|Hub-Alias]], [[Projects/Alpha/Mid#Fehlt|KaputterAnker]] und [[NichtVorhanden]]. Petgraph und Ahocorasick sind Kernbegriffe.\n",
    );
    w(
        "Projects/Alpha/Hub.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-11\ntags: [rust, graph]\naliases: [Größe Engine]\n---\n# Hub\n\n## Stand\n\nZentraler Hub mit Petgraph und Ahocorasick. Verweist auf [[Projects/Alpha/Leaf]].\n",
    );
    w(
        "Projects/Alpha/Mid.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-09-01\nflagged_stale: 2026-12-03\nflagged_reason: Altlast\ntags: [rust]\n---\n# Mid\n\n## Details\n\nUnverlinkte Erwähnung von Größe Engine im Fließtext. Weiter zu [Blatt](./Leaf.md).\n",
    );
    w(
        "Projects/Alpha/Leaf.md",
        "---\ntype: topic\nstatus: done\nchecked_on: 2026-12-05\ntags: [sqlite]\n---\n# Leaf\n\nBlattknoten.\n",
    );
    w(
        "Projects/Alpha/BackOnly.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-06\n---\n# BackOnly\n\nZeigt rückwärts auf [[Projects/Alpha/Leaf]].\n",
    );
    w(
        "Projects/Alpha/Sibling.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-10\ntags: [rust, graph]\n---\n# Sibling\n\nTeilt Petgraph und Ahocorasick und verlinkt ebenfalls auf [[Projects/Alpha/Hub]] und [[Projects/Alpha/Leaf]].\n",
    );
    w(
        "Projects/Alpha/Bridge.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-13\ntags: [bridge]\n---\n# Bridge\n\nVerbindet [[Projects/Alpha/Hub]] mit [[Projects/Beta/Core]].\n",
    );
    // Isolierter 2-Knoten-Zyklus (von keiner 00 Overview.md erreichbar)
    w(
        "Projects/Alpha/CycleA.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-01\n---\n# CycleA\n\n[[Projects/Alpha/CycleB]]\n",
    );
    w(
        "Projects/Alpha/CycleB.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-01\n---\n# CycleB\n\n[[Projects/Alpha/CycleA]]\n",
    );
    w(
        "Projects/Alpha/A/Doppelt.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-01\n---\n# Doppelt A\n\n[[Projects/Alpha/Hub]]\n",
    );
    w(
        "Projects/Alpha/B/Doppelt.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-01\n---\n# Doppelt B\n\n[[Projects/Alpha/Hub]]\n",
    );
    w(
        "Projects/Beta/00 Overview.md",
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-14\ntags: [beta]\n---\n# Beta\n\n[[Projects/Beta/Core]]\n",
    );
    w(
        "Projects/Beta/Core.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-09\ntags: [beta, rust]\n---\n# Beta Core\n\nSiehe [[Projects/Alpha/Bridge]] und Petgraph.\n",
    );
    w(
        "Journal/2026-12.md",
        "- 2026-12-01 09:00 [[Projects/Alpha/Root]] Grundstein gelegt\n\
- 2026-12-01 11:30 [[Projects/Alpha/Hub]] Größe geprüft\n\
- 2026-12-10 14:00 [[Projects/Beta/Core]] Beta angebunden\n\
- 2026-12-15 08:45 [[Projects/Alpha/Bridge]] Brückentest grün\n\
- 2026-12-15 16:20 [[Projects/Alpha/Hub]] Abschlusslauf erfolgreich\n",
    );
    (tmp, vault, index)
}

#[test]
fn wave3a_links_graph_related_recent_list_and_journal_end_to_end() {
    let (_t, vault, index) = wave3a_fixture();
    let env = [("WB_TODAY", "2026-12-15")];

    // 1. wb links: ego (in/out/both, depth 1..3), --dead, --unlinked
    let o_ego = wb_env(&vault, &index, &["links", "Projects/Alpha/Root", "--out", "--depth", "2"], &env);
    assert!(o_ego.status.success(), "{}", stderr(&o_ego));
    let s_ego = stdout(&o_ego);
    assert!(s_ego.starts_with("links Projects/Alpha/Root dir=out depth=2 hits="), "{s_ego}");
    assert!(s_ego.contains("d1 out Projects/Alpha/Hub") && s_ego.contains("#Stand") && s_ego.contains("|Hub-Alias"), "{s_ego}");
    assert!(s_ego.contains("#Fehlt[DEAD-HEADING]"), "{s_ego}");
    assert!(s_ego.contains("d2 out Projects/Alpha/Leaf") && s_ego.contains("via "), "{s_ego}");

    let o_in = wb_env(&vault, &index, &["links", "Projects/Alpha/Root", "--in"], &env);
    assert!(o_in.status.success() && stdout(&o_in).contains("Projects/Alpha/00 Overview"), "{}", stdout(&o_in));

    let o_dead = wb_env(&vault, &index, &["links", "Projects/Alpha/Root", "--dead"], &env);
    assert!(o_dead.status.success(), "{}", stderr(&o_dead));
    let s_dead = stdout(&o_dead);
    assert!(s_dead.contains("dead-heading") && s_dead.contains("dead L"), "{s_dead}");

    let o_unl = wb_env(&vault, &index, &["links", "Projects/Alpha/Hub", "--unlinked"], &env);
    assert!(o_unl.status.success(), "{}", stderr(&o_unl));
    let s_unl = stdout(&o_unl);
    assert!(s_unl.contains("Projects/Alpha/Mid") && s_unl.contains("Größe Engine"), "{s_unl}");

    // 2. wb graph: --path (directed / undirected / NotFound), --hubs, --islands
    let o_path = wb_env(&vault, &index, &["graph", "--path", "Projects/Alpha/Root", "Projects/Alpha/Leaf"], &env);
    assert!(o_path.status.success(), "{}", stderr(&o_path));
    assert!(stdout(&o_path).contains("hops=2 mode=directed"), "{}", stdout(&o_path));

    let o_nopath = wb_env(&vault, &index, &["graph", "--path", "Projects/Alpha/Root", "Projects/Alpha/BackOnly"], &env);
    assert_eq!(o_nopath.status.code(), Some(1));
    assert!(stderr(&o_nopath).starts_with("error[not-found]: ") && stderr(&o_nopath).contains("--undirected"), "{}", stderr(&o_nopath));

    let o_upath = wb_env(
        &vault,
        &index,
        &["graph", "--path", "Projects/Alpha/Root", "Projects/Alpha/BackOnly", "--undirected"],
        &env,
    );
    assert!(o_upath.status.success(), "{}", stderr(&o_upath));
    assert!(stdout(&o_upath).contains("hops=3 mode=undirected"), "{}", stdout(&o_upath));

    let o_hubs = wb_env(&vault, &index, &["graph", "--hubs", "-p", "Alp"], &env);
    assert!(o_hubs.status.success(), "{}", stderr(&o_hubs));
    let s_hubs = stdout(&o_hubs);
    assert!(s_hubs.contains("project=Alpha") && s_hubs.contains("Projects/Alpha/Bridge") && s_hubs.contains("bridge="), "{s_hubs}");

    let o_isl = wb_env(&vault, &index, &["graph", "--islands"], &env);
    assert!(o_isl.status.success(), "{}", stderr(&o_isl));
    let s_isl = stdout(&o_isl);
    assert!(s_isl.contains("[CYCLE]") && s_isl.contains("Projects/Alpha/CycleA") && s_isl.contains("Projects/Alpha/CycleB"), "{s_isl}");

    // 3. wb related
    let o_rel = wb_env(&vault, &index, &["related", "Projects/Alpha/Root", "--limit", "5"], &env);
    assert!(o_rel.status.success(), "{}", stderr(&o_rel));
    let s_rel = stdout(&o_rel);
    assert!(s_rel.contains("Projects/Alpha/Hub") && s_rel.contains("Projects/Alpha/Sibling") && s_rel.contains("terms:"), "{s_rel}");
    assert!(!s_rel.contains("Journal/2026-12"), "Journal darf nicht in related erscheinen: {s_rel}");

    // 4. wb recent & alias wb journal
    let o_rec = wb_env(&vault, &index, &["recent", "--since", "7d"], &env);
    assert!(o_rec.status.success(), "{}", stderr(&o_rec));
    let s_rec = stdout(&o_rec);
    assert!(s_rec.contains("since=2026-12-08") && s_rec.contains("Journal/2026-12#2026-12-15"), "{s_rec}");
    assert!(!s_rec.contains("2026-12-01"), "vor 7d darf nicht enthalten sein: {s_rec}");

    let o_jalias = wb_env(&vault, &index, &["journal", "--since", "7d"], &env);
    assert_eq!(o_rec.stdout, o_jalias.stdout, "wb journal muss bytegleich zu wb recent sein");

    let o_rec_q = wb_env(&vault, &index, &["recent", "--journal-only", "--q", "brueckentest"], &env);
    assert!(o_rec_q.status.success(), "{}", stderr(&o_rec_q));
    assert!(stdout(&o_rec_q).contains("hits=1-1/1") && stdout(&o_rec_q).contains("Brückentest grün"), "{}", stdout(&o_rec_q));

    let o_rec_notes = wb_env(&vault, &index, &["recent", "--notes-only", "-p", "Beta"], &env);
    assert!(o_rec_notes.status.success(), "{}", stderr(&o_rec_notes));
    assert!(stdout(&o_rec_notes).contains("Projects/Beta/00 Overview") && !stdout(&o_rec_notes).contains(" journal "), "{}", stdout(&o_rec_notes));

    // 5. wb list & alias wb ls
    let o_list = wb_env(&vault, &index, &["list", "-p", "Alpha", "--tag", "rust", "--sort", "tokens"], &env);
    assert!(o_list.status.success(), "{}", stderr(&o_list));
    let s_list = stdout(&o_list);
    assert!(s_list.contains("sort=tokens") && s_list.contains("Projects/Alpha/Root"), "{s_list}");
    let o_ls = wb_env(&vault, &index, &["ls", "-p", "Alpha", "--tag", "rust", "--sort", "tokens"], &env);
    assert_eq!(o_list.stdout, o_ls.stdout, "wb ls muss bytegleich zu wb list sein");

    let o_stale = wb_env(&vault, &index, &["list", "--stale"], &env);
    assert!(o_stale.status.success() && stdout(&o_stale).contains("Projects/Alpha/Mid"), "{}", stdout(&o_stale));
    let o_flagged = wb_env(&vault, &index, &["list", "--flagged"], &env);
    assert!(o_flagged.status.success() && stdout(&o_flagged).contains("Projects/Alpha/Mid") && stdout(&o_flagged).contains("[FLAGGED-STALE]"), "{}", stdout(&o_flagged));
    let o_status = wb_env(&vault, &index, &["list", "-s", "done", "-t", "topic"], &env);
    assert!(o_status.status.success() && stdout(&o_status).contains("hits=1-1/1") && stdout(&o_status).contains("Projects/Alpha/Leaf"), "{}", stdout(&o_status));

    // 6. Journal-Fix: `wb read Journal/2026-12 --outline` ohne `warn: fm-missing`,
    //    und `wb read Journal/2026-12#2026-12-15` liest genau den Tag.
    let o_jout = wb_env(&vault, &index, &["read", "Journal/2026-12", "--outline"], &env);
    assert!(o_jout.status.success(), "{}", stderr(&o_jout));
    let s_jout = stdout(&o_jout);
    assert!(!s_jout.contains("fm-missing"), "Journal darf kein warn: fm-missing zeigen:\n{s_jout}");
    assert!(s_jout.contains("## 2026-12-01") && s_jout.contains("## 2026-12-10") && s_jout.contains("## 2026-12-15"), "{s_jout}");

    let o_jout_json = wb_env(&vault, &index, &["read", "Journal/2026-12", "--outline", "--json"], &env);
    assert!(o_jout_json.status.success() && o_jout_json.stdout.is_ascii());
    let jv: serde_json::Value = serde_json::from_slice(&o_jout_json.stdout).unwrap();
    assert!(jv["meta"].get("frontmatter_problems").is_none(), "{jv}");
    assert_eq!(jv["sections"].as_array().unwrap().len(), 3);

    let o_jday = wb_env(&vault, &index, &["read", "Journal/2026-12#2026-12-15"], &env);
    assert!(o_jday.status.success(), "{}", stderr(&o_jday));
    let s_jday = stdout(&o_jday);
    assert!(!s_jday.contains("fm-missing"), "{s_jday}");
    assert!(s_jday.contains("Brückentest grün") && s_jday.contains("Abschlusslauf erfolgreich"), "{s_jday}");
    assert!(!s_jday.contains("Grundstein gelegt") && !s_jday.contains("Beta angebunden"), "{s_jday}");
}

#[test]
fn wave3a_budget_determinism_ascii_json_more_and_exit_codes() {
    let (tmp, vault, index1) = wave3a_fixture();
    let index2 = tmp.path().join("index2");
    let env = [("WB_TODAY", "2026-12-15")];

    // 1. Bytegleiche Ausgabe über zwei unabhängig gebaute Indexe + striktes ASCII-JSON
    let commands: Vec<Vec<&str>> = vec![
        vec!["links", "Projects/Alpha/Root", "--depth", "2"],
        vec!["links", "Projects/Alpha/Root", "--depth", "2", "--json"],
        vec!["links", "Projects/Alpha/Root", "--dead", "--json"],
        vec!["links", "Projects/Alpha/Hub", "--unlinked", "--json"],
        vec!["graph", "--hubs"],
        vec!["graph", "--hubs", "--json"],
        vec!["graph", "--islands"],
        vec!["graph", "--islands", "--json"],
        vec!["graph", "--path", "Projects/Alpha/Root", "Projects/Alpha/Leaf"],
        vec!["graph", "--path", "Projects/Alpha/Root", "Projects/Alpha/Leaf", "--json"],
        vec!["related", "Projects/Alpha/Root"],
        vec!["related", "Projects/Alpha/Root", "--json"],
        vec!["recent", "--since", "7d"],
        vec!["recent", "--since", "7d", "--json"],
        vec!["journal", "--journal-only", "--json"],
        vec!["list", "--sort", "checked"],
        vec!["list", "--sort", "checked", "--json"],
        vec!["ls", "--sort", "tokens", "--json"],
    ];
    for args in &commands {
        let a = wb_env(&vault, &index1, args, &env);
        let b = wb_env(&vault, &index2, args, &env);
        assert!(a.status.success(), "{args:?}: {}", stderr(&a));
        assert!(b.status.success(), "{args:?}: {}", stderr(&b));
        assert_eq!(a.stdout, b.stdout, "{args:?}: zwei Indexe müssen bytegleich sein");
        assert!(!a.stdout.contains(&b'\r'), "nur LF: {args:?}");
        assert!(!a.stdout.contains(&0x1b), "keine ANSI-Codes im Pipe-Modus: {args:?}");
        if args.contains(&"--json") {
            assert!(a.stdout.is_ascii(), "JSON muss reines ASCII sein: {args:?}");
            let _: serde_json::Value = serde_json::from_slice(&a.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        }
    }

    // 2. Hartes --budget in Text- und JSON-Form (inkl. Untergrenzen und u32::MAX)
    let budget_cases: Vec<Vec<&str>> = vec![
        vec!["links", "Projects/Alpha/Hub", "--depth", "2"],
        vec!["links", "Projects/Alpha/Hub", "--depth", "2", "--json"],
        vec!["graph", "--hubs"],
        vec!["graph", "--hubs", "--json"],
        vec!["graph", "--islands"],
        vec!["graph", "--islands", "--json"],
        vec!["graph", "--path", "Projects/Alpha/Root", "Projects/Alpha/BackOnly", "--undirected"],
        vec!["graph", "--path", "Projects/Alpha/Root", "Projects/Alpha/BackOnly", "--undirected", "--json"],
        vec!["related", "Projects/Alpha/Root"],
        vec!["related", "Projects/Alpha/Root", "--json"],
        vec!["recent"],
        vec!["recent", "--json"],
        vec!["list"],
        vec!["list", "--json"],
    ];
    for c in &budget_cases {
        for budget in [1u32, 40, 80, 120, 200, 900, u32::MAX] {
            let b_str = budget.to_string();
            let mut args = c.clone();
            args.extend(["--budget", &b_str]);
            let o = wb_env(&vault, &index1, &args, &env);
            assert!(o.status.success(), "{args:?}: {}", stderr(&o));
            let s = stdout(&o);
            let cap = announced_budget(&s, budget);
            assert!(cap >= budget, "{args:?}: cap {cap} < budget {budget}");
            assert!(price(&s) <= cap, "{args:?}: price {} > cap {cap}\n{s}", price(&s));
            if cap > budget {
                assert!(
                    s.contains("(angehoben)") || s.contains("\"budget_raised\":true"),
                    "{args:?}: angehoben aber nicht gemeldet:\n{s}"
                );
            }
            if args.contains(&"--json") {
                assert!(o.stdout.is_ascii(), "{args:?}");
                let _: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}\n{s}"));
            }
        }
    }

    // 3. Ausführbare `more:`-Zeilen machen strikten Fortschritt bis zum Ende
    let paged_cases: Vec<Vec<&str>> = vec![
        vec!["links", "Projects/Alpha/Hub", "--depth", "2", "--budget", "95"],
        vec!["graph", "--hubs", "--budget", "105"],
        vec!["related", "Projects/Alpha/Root", "--budget", "95"],
        vec!["recent", "--budget", "105"],
        vec!["list", "--budget", "110"],
    ];
    for start_args in &paged_cases {
        let mut page = stdout(&wb_env(&vault, &index1, start_args, &env));
        let mut pages = 1usize;
        let mut saw_more = false;
        while let Some(more_line) = page.lines().find_map(|l| l.strip_prefix("more: ")).map(str::to_string) {
            saw_more = true;
            let words = split_more_words(&more_line);
            assert_eq!(words[0], "wb", "{more_line}");
            let next_args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
            let o = wb_env(&vault, &index1, &next_args, &env);
            assert!(o.status.success(), "{more_line}: {}", stderr(&o));
            let next = stdout(&o);
            assert_ne!(next, page, "more: darf nicht auf sich selbst zeigen: {more_line}");
            page = next;
            pages += 1;
            assert!(pages < 50, "Endlosschleife bei {start_args:?}");
        }
        assert!(saw_more, "{start_args:?} muss unter kleinem Budget `more:` ausgeben:\n{page}");
    }

    // 4. Exit-Codes 0 / 1 / 2
    let err_cases: Vec<(Vec<&str>, i32)> = vec![
        (vec!["links", "FehltGanz"], 1),
        (vec!["links", "Doppelt"], 2),
        (vec!["links", "Projects/Alpha/Root", "--depth", "0"], 2),
        (vec!["links", "Projects/Alpha/Root", "--depth", "4"], 2),
        (vec!["links", "Projects/Alpha/Leaf", "--dead"], 1),
        (vec!["graph", "--hubs", "--islands"], 2),
        (vec!["graph", "--hubs", "--limit", "0"], 2),
        (vec!["graph", "--hubs", "-p", "GibtsNicht"], 1),
        (vec!["graph", "--islands", "-p", "Beta"], 1),
        (vec!["related", "FehltGanz"], 1),
        (vec!["related", "Projects/Alpha/Root", "--limit", "0"], 2),
        (vec!["recent", "--journal-only", "--notes-only"], 2),
        (vec!["recent", "--since", "kaputt"], 2),
        (vec!["recent", "--since", "2099-01-01"], 1),
        (vec!["list", "--sort", "unsinn"], 2),
        (vec!["list", "-t", "unsinn"], 2),
        (vec!["list", "-s", "unsinn"], 2),
        (vec!["list", "--tag", "gibtesnicht"], 1),
    ];
    for (args, expected) in &err_cases {
        let o = wb_env(&vault, &index1, args, &env);
        assert_eq!(o.status.code(), Some(*expected), "{args:?}: stdout={} stderr={}", stdout(&o), stderr(&o));
        if *expected == 2 {
            assert!(stderr(&o).starts_with("error[") && stderr(&o).contains("\nhint: "), "{args:?}: {}", stderr(&o));
        }
    }

    // 5. Kombiniertes `--dead --unlinked`, `--human` (ohne TTY ohne ANSI), sowie `--read-only --no-sync`
    let o_du = wb_env(&vault, &index1, &["links", "Projects/Alpha/Root", "--dead", "--unlinked", "--json"], &env);
    assert!(o_du.status.success() && o_du.stdout.is_ascii(), "{}", stderr(&o_du));
    let du_v: serde_json::Value = serde_json::from_slice(&o_du.stdout).unwrap();
    assert_eq!(du_v["mode"], "dead+unlinked");
    assert!(du_v["dead"].as_array().unwrap().len() >= 2);
    assert!(du_v["unlinked"].is_array());

    for args in [
        &["links", "Projects/Alpha/Root", "--human"][..],
        &["graph", "--hubs", "--human"],
        &["related", "Projects/Alpha/Root", "--human"],
        &["recent", "--human"],
        &["list", "--human"],
    ] {
        let o = wb_env(&vault, &index1, args, &env);
        assert!(o.status.success(), "{args:?}: {}", stderr(&o));
        assert!(!o.stdout.contains(&0x1b), "ohne TTY keine ANSI-Codes: {args:?}");
    }

    // Unveränderlicher Vault-Index unter `--read-only --no-sync` für alle 5 neuen Lesebefehle
    let init = Command::new(env!("CARGO_BIN_EXE_wb"))
        .arg("--vault")
        .arg(&vault)
        .args(["sync", "--init"])
        .env_remove("WB_INDEX")
        .env_remove("WB_READONLY")
        .env_remove("WB_NO_SYNC")
        .output()
        .unwrap();
    assert!(init.status.success(), "{}", stderr(&init));
    let before = snapshot(&vault);
    for args in [
        &["--read-only", "--no-sync", "links", "Projects/Alpha/Root"][..],
        &["--read-only", "--no-sync", "graph", "--hubs"],
        &["--read-only", "--no-sync", "graph", "--islands"],
        &["--read-only", "--no-sync", "related", "Projects/Alpha/Root"],
        &["--read-only", "--no-sync", "recent"],
        &["--read-only", "--no-sync", "list"],
    ] {
        let o = Command::new(env!("CARGO_BIN_EXE_wb"))
            .arg("--vault")
            .arg(&vault)
            .args(args)
            .env("WB_TODAY", "2026-12-15")
            .env_remove("WB_INDEX")
            .output()
            .unwrap();
        assert!(o.status.success(), "{args:?}: {}", stderr(&o));
    }
    assert_eq!(snapshot(&vault), before, "--read-only --no-sync darf nichts im Vault schreiben");
}

// ---------------- Wave 3B (UPG-05): Pre-Write Gate, Patch, FM, New, Log, Mv, Locked Git, Check Deep ----------------

fn wb_stdin(vault: &Path, index: &Path, args: &[&str], stdin_data: &str) -> Output {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_wb"))
        .args(args)
        .env("WB_VAULT", vault)
        .env("WB_INDEX", index)
        .env_remove("WB_READONLY")
        .env_remove("WB_NO_SYNC")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("wb starten");
    child.stdin.take().unwrap().write_all(stdin_data.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn git_cmd(dir: &Path, args: &[&str]) -> Output {
    Command::new("git").arg("-C").arg(dir).args(args).output().expect("git starten")
}

fn git_head_count(dir: &Path) -> usize {
    let o = git_cmd(dir, &["rev-list", "--count", "HEAD"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().parse().unwrap()
}

fn git_last_commit_files(dir: &Path) -> Vec<String> {
    let o = git_cmd(dir, &["diff-tree", "--no-commit-id", "--name-only", "-r", "--root", "HEAD"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let mut v: Vec<String> = String::from_utf8_lossy(&o.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    v.sort();
    v
}

#[test]
fn upg05_pre_write_secret_gate_cli_and_read_only_exit_4() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    fs::create_dir_all(vault.join("Projects/Demo")).unwrap();
    fs::write(
        vault.join("Projects/Demo/00 Overview.md"),
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-01\n---\n# Demo\n\n## Themen\n\n- [[Notiz]]\n",
    )
    .unwrap();
    fs::write(
        vault.join("Projects/Demo/Notiz.md"),
        "---\ntype: topic\nchecked_on: 2026-12-01\n---\n# Notiz\n\n## Stand\n\nSauber.\n",
    )
    .unwrap();
    assert!(wb(&vault, &index, &["sync"]).status.success());

    // Git-Repo initialisieren, damit wir auch „zero git mutations“ verifizieren
    assert!(git_cmd(&vault, &["init"]).status.success());
    assert!(git_cmd(&vault, &["config", "user.name", "Test Bot"]).status.success());
    assert!(git_cmd(&vault, &["config", "user.email", "bot@example.invalid"]).status.success());
    assert!(git_cmd(&vault, &["add", "--", "Projects/Demo/00 Overview.md", "Projects/Demo/Notiz.md"]).status.success());
    assert!(git_cmd(&vault, &["commit", "-m", "init"]).status.success());
    let commits_before = git_head_count(&vault);
    let files_before = notes_snapshot(&vault);

    let secret = format!("{}{}", "ghp_", "Zq9xW8vU7tS6rR5qP4oN3mL2kJ1iH0gF9eD8");
    let blocked_cases: Vec<Vec<String>> = vec![
        vec!["new".into(), "Geheim".into(), "-p".into(), "Demo".into(), "--body".into(), format!("TOKEN={secret}\n")],
        vec!["log".into(), "--date".into(), "2026-12-15".into(), format!("Leck {secret}")],
        vec!["flag".into(), "Projects/Demo/Notiz".into(), "--stale".into(), "--reason".into(), format!("key={secret}")],
        vec!["patch".into(), "Projects/Demo/Notiz#Stand".into(), "--append".into(), "--text".into(), format!("KEY={secret}")],
        vec!["fm".into(), "Projects/Demo/Notiz".into(), "--set".into(), format!("token={secret}")],
    ];
    for case in &blocked_cases {
        let args: Vec<&str> = case.iter().map(String::as_str).collect();
        let o = wb(&vault, &index, &args);
        assert_eq!(o.status.code(), Some(2), "{args:?}: stdout={} stderr={}", stdout(&o), stderr(&o));
        let e = stderr(&o);
        assert!(e.starts_with("error[secret-suspect]: "), "{args:?}: {e}");
        assert!(e.contains("api-key") && e.contains("--allow-secret-suspect"), "{args:?}: {e}");
        assert!(!e.contains(&secret) && !e.contains("Zq9xW8"), "Geheimniswert darf NIE ausgegeben werden: {e}");
        assert!(stdout(&o).is_empty(), "{args:?}");
    }
    assert_eq!(notes_snapshot(&vault), files_before, "keine Dateiaenderung bei blockiertem Geheimnis");
    assert_eq!(git_head_count(&vault), commits_before, "kein Git-Commit bei blockiertem Geheimnis");

    // Mit --allow-secret-suspect gelingen alle 5 Befehle
    for case in [
        vec!["new".into(), "Geheim".into(), "-p".into(), "Demo".into(), "--body".into(), format!("TOKEN={secret}\n"), "--allow-secret-suspect".into(), "--no-git".into()],
        vec!["log".into(), "--date".into(), "2026-12-15".into(), "--allow-secret-suspect".into(), "--no-git".into(), format!("Leck {secret}")],
        vec!["flag".into(), "Projects/Demo/Notiz".into(), "--stale".into(), "--reason".into(), format!("key={secret}"), "--allow-secret-suspect".into(), "--no-git".into()],
        vec!["patch".into(), "Projects/Demo/Notiz#Stand".into(), "--append".into(), "--text".into(), format!("KEY={secret}"), "--allow-secret-suspect".into(), "--no-git".into()],
        vec!["fm".into(), "Projects/Demo/Notiz".into(), "--set".into(), format!("token={secret}"), "--allow-secret-suspect".into(), "--no-git".into()],
    ] {
        let args: Vec<&str> = case.iter().map(String::as_str).collect();
        let o = wb(&vault, &index, &args);
        assert!(o.status.success(), "{args:?}: {}", stderr(&o));
    }

    // --read-only Exit 4 auf patch, fm (write) und flag; reines fm --get bleibt lesbar
    let before_ro = notes_snapshot(&vault);
    for args in [
        &["--read-only", "patch", "Projects/Demo/Notiz#Stand", "--append", "--text", "x"][..],
        &["--read-only", "fm", "Projects/Demo/Notiz", "--set", "status=done"],
        &["--read-only", "fm", "Projects/Demo/Notiz", "--touch"],
        &["--read-only", "flag", "Projects/Demo/Notiz", "--clear"],
    ] {
        let o = wb(&vault, &index, args);
        assert_eq!(o.status.code(), Some(4), "{args:?}: {}", stderr(&o));
        assert!(stdout(&o).is_empty(), "{args:?}");
    }
    let ro_get = wb(&vault, &index, &["--read-only", "--no-sync", "fm", "Projects/Demo/Notiz", "--get", "type"]);
    assert!(ro_get.status.success(), "{}", stderr(&ro_get));
    assert_eq!(stdout(&ro_get).trim(), "topic");
    assert_eq!(notes_snapshot(&vault), before_ro);
}

#[test]
fn upg05_patch_fm_new_log_mv_cli_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    fs::create_dir_all(vault.join("Projects/Demo")).unwrap();
    fs::write(
        vault.join("Projects/Demo/00 Overview.md"),
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-11-01\n---\n# Demo\n\n## Stand\n\nSiehe [Notiz](./Notiz.md#Stand) und [[Notiz]].\n",
    )
    .unwrap();
    let bom_crlf = "\u{feff}---\r\ntype: topic\r\n# Benutzerkommentar\r\nextra_key: bleibt\r\nchecked_on: 2026-11-01\r\n---\r\n# Notiz\r\n\r\n## Stand\r\n\r\nAlpha eins.\r\n\r\n## Offen\r\n\r\n- Offen 1\r\n";
    fs::write(vault.join("Projects/Demo/Notiz.md"), bom_crlf).unwrap();
    assert!(wb(&vault, &index, &["sync"]).status.success());

    // 1. wb patch --dry-run + --expect-hash mismatch + --append --stdin + --prepend + --str-replace + --replace + --touch
    let raw0 = fs::read(vault.join("Projects/Demo/Notiz.md")).unwrap();
    let o_dr = wb(&vault, &index, &["patch", "Projects/Demo/Notiz#Stand", "--append", "--text", "Alpha zwei.", "--dry-run"]);
    assert!(o_dr.status.success(), "{}", stderr(&o_dr));
    assert!(stdout(&o_dr).contains("dry-run patch ") && stdout(&o_dr).contains("+Alpha zwei."), "{}", stdout(&o_dr));
    assert_eq!(fs::read(vault.join("Projects/Demo/Notiz.md")).unwrap(), raw0);

    let o_bad_hash = wb(
        &vault,
        &index,
        &["patch", "Projects/Demo/Notiz#Stand", "--replace", "--text", "Kaputt", "--expect-hash", "00000000deadbeef"],
    );
    assert_eq!(o_bad_hash.status.code(), Some(3), "{}", stderr(&o_bad_hash));
    assert!(stderr(&o_bad_hash).starts_with("error[conflict]: "), "{}", stderr(&o_bad_hash));
    assert_eq!(fs::read(vault.join("Projects/Demo/Notiz.md")).unwrap(), raw0);

    let o_stdin = wb_stdin(
        &vault,
        &index,
        &["patch", "Projects/Demo/Notiz#Stand", "--append", "--stdin", "--touch", "--date", "2026-12-15", "--json"],
        "Alpha zwei über stdin.\n",
    );
    assert!(o_stdin.status.success() && o_stdin.stdout.is_ascii(), "{}", stderr(&o_stdin));
    let pj: serde_json::Value = serde_json::from_slice(&o_stdin.stdout).unwrap();
    let hash_after = pj["hash_after"].as_str().unwrap().to_string();
    let raw1 = fs::read(vault.join("Projects/Demo/Notiz.md")).unwrap();
    assert!(raw1.starts_with(b"\xEF\xBB\xBF"), "BOM erhalten");
    let s1 = std::str::from_utf8(&raw1[3..]).unwrap();
    assert!(s1.contains("Alpha eins.\r\nAlpha zwei über stdin.\r\n") && s1.contains("checked_on: 2026-12-15\r\n"));
    assert!(!s1.replace("\r\n", "").contains('\n'), "reines CRLF erhalten");

    let o_sr = wb(
        &vault,
        &index,
        &["patch", "Projects/Demo/Notiz", "--str-replace", "Alpha eins.", "Alpha EINS.", "--expect-hash", &hash_after],
    );
    assert!(o_sr.status.success(), "{}", stderr(&o_sr));
    assert!(fs::read_to_string(vault.join("Projects/Demo/Notiz.md")).unwrap().contains("Alpha EINS."));

    // 2. wb fm --get / --set / --unset / --touch / --dry-run (verlustfrei für Kommentar + extra_key)
    let o_fmdr = wb(&vault, &index, &["fm", "Projects/Demo/Notiz", "--set", "status=active", "--dry-run"]);
    assert!(o_fmdr.status.success() && stdout(&o_fmdr).contains("+status: active"), "{}", stdout(&o_fmdr));
    let o_fm = wb(
        &vault,
        &index,
        &["fm", "Projects/Demo/Notiz", "--set", "status=active", "--set", "tags=[cli, rust]", "--unset", "nonexistent", "--touch", "--date", "2026-12-15"],
    );
    assert!(o_fm.status.success(), "{}", stderr(&o_fm));
    let o_get = wb(&vault, &index, &["fm", "Projects/Demo/Notiz", "--get", "tags"]);
    assert_eq!(stdout(&o_get).trim(), "[cli, rust]");
    let fm_raw = fs::read_to_string(vault.join("Projects/Demo/Notiz.md")).unwrap();
    assert!(fm_raw.contains("# Benutzerkommentar\r\nextra_key: bleibt\r\n"));

    // 3. wb new mit --stdin, --volatility, --expires-on, --tag, --aliases, --folder, --create-topics-section
    let o_new = wb_stdin(
        &vault,
        &index,
        &[
            "new",
            "OAuth Token Refresh",
            "-p",
            "Demo",
            "--stdin",
            "--volatility",
            "high",
            "--expires-on",
            "2027-02-01",
            "--tag",
            "auth",
            "--tag",
            "oauth",
            "--aliases",
            "Token Refresh",
            "--folder",
            "Arch",
            "--create-topics-section",
            "--date",
            "2026-12-15",
        ],
        "## Ablauf\n\nRefresh-Token rotiert alle 15 Minuten.\n",
    );
    assert!(o_new.status.success(), "{}", stderr(&o_new));
    assert!(stdout(&o_new).contains("created Projects/Demo/Arch/OAuth Token Refresh.md\n"));
    assert!(stdout(&o_new).contains("linked: Projects/Demo/00 Overview.md L"));
    assert!(fs::read_to_string(vault.join("Projects/Demo/00 Overview.md")).unwrap().contains("## Themen\n\n- [[Projects/Demo/Arch/OAuth Token Refresh]]\n"));

    // Near-duplicate: Warnung strikt auf stderr (stdout bleibt byte-exakt), --strict-dedup bricht mit Exit 2 ab
    let o_strict = wb(&vault, &index, &["new", "OAuth Token Refresh Guide", "-p", "Demo", "--strict-dedup"]);
    assert_eq!(o_strict.status.code(), Some(2), "{}", stderr(&o_strict));
    assert!(!vault.join("Projects/Demo/OAuth Token Refresh Guide.md").exists());

    let o_dup = wb(&vault, &index, &["new", "OAuth Token Refresh Guide", "-p", "Demo", "--date", "2026-12-15"]);
    assert!(o_dup.status.success(), "{}", stderr(&o_dup));
    assert!(stderr(&o_dup).contains("mögliche Dublette") && stderr(&o_dup).contains("OAuth Token Refresh"), "{}", stderr(&o_dup));
    assert!(!stdout(&o_dup).contains("Dublette"), "Dublettenwarnung darf NIE in stdout landen: {}", stdout(&o_dup));

    // 4. wb log mit mehrfachem -n und opt-in --agent
    let o_log = wb(
        &vault,
        &index,
        &[
            "log",
            "-n",
            "Projects/Demo/Notiz",
            "-n",
            "Projects/Demo/Arch/OAuth Token Refresh",
            "--agent",
            "codex",
            "--date",
            "2026-12-15",
            "Beide Notizen abgestimmt",
        ],
    );
    assert!(o_log.status.success(), "{}", stderr(&o_log));
    assert_eq!(
        stdout(&o_log),
        "logged Journal/2026-12.md L1\n  - 2026-12-15 [codex] [[Projects/Demo/Notiz]] [[Projects/Demo/Arch/OAuth Token Refresh]] Beide Notizen abgestimmt\n"
    );

    // 5. wb mv --dry-run (Unified Diff, keine Änderung) + echtes mv mit relativem `.md`-Link-Umschreiben
    let o_mv_dr = wb(&vault, &index, &["mv", "Projects/Demo/Notiz", "Projects/Demo/Arch/Notiz Neu", "--dry-run"]);
    assert!(o_mv_dr.status.success(), "{}", stderr(&o_mv_dr));
    assert!(stdout(&o_mv_dr).contains("dry-run mv ") && stdout(&o_mv_dr).contains("[Notiz](./Arch/Notiz%20Neu.md#Stand)"), "{}", stdout(&o_mv_dr));
    assert!(vault.join("Projects/Demo/Notiz.md").exists());

    let o_mv = wb(&vault, &index, &["mv", "Projects/Demo/Notiz", "Projects/Demo/Arch/Notiz Neu"]);
    assert!(o_mv.status.success(), "{}", stderr(&o_mv));
    assert!(vault.join("Projects/Demo/Arch/Notiz Neu.md").exists());
    let ov_after = fs::read_to_string(vault.join("Projects/Demo/00 Overview.md")).unwrap();
    assert!(ov_after.contains("[Notiz](./Arch/Notiz%20Neu.md#Stand)") && ov_after.contains("[[Projects/Demo/Arch/Notiz Neu]]"), "{ov_after}");
    let chk = wb(&vault, &index, &["check", "--json"]);
    assert!(!stdout(&chk).contains("\"link-dead\""), "{}", stdout(&chk));
}

#[test]
fn upg05_git_auto_commit_selective_locked_and_failure_warning() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    fs::create_dir_all(vault.join("Projects/Demo")).unwrap();
    fs::write(
        vault.join("Projects/Demo/00 Overview.md"),
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-01\n---\n# Demo\n\n## Themen\n\n- [[Tracked]]\n- [[Dirty]]\n",
    )
    .unwrap();
    fs::write(
        vault.join("Projects/Demo/Tracked.md"),
        "---\ntype: topic\nchecked_on: 2026-12-01\n---\n# Tracked\n\n## Stand\n\nOriginal.\n",
    )
    .unwrap();
    fs::write(
        vault.join("Projects/Demo/Dirty.md"),
        "---\ntype: topic\nchecked_on: 2026-12-01\n---\n# Dirty\n\nBasis.\n",
    )
    .unwrap();

    assert!(git_cmd(&vault, &["init"]).status.success());
    assert!(git_cmd(&vault, &["config", "user.name", "Vault Tester"]).status.success());
    assert!(git_cmd(&vault, &["config", "user.email", "tester@example.invalid"]).status.success());
    assert!(git_cmd(&vault, &["add", "--", "Projects/Demo/00 Overview.md", "Projects/Demo/Tracked.md", "Projects/Demo/Dirty.md"]).status.success());
    assert!(git_cmd(&vault, &["commit", "-m", "initial"]).status.success());

    // Unrelated dirty (modified tracked) + unrelated untracked file in Projects/
    fs::write(
        vault.join("Projects/Demo/Dirty.md"),
        "---\ntype: topic\nchecked_on: 2026-12-01\n---\n# Dirty\n\nUncommitted local edit.\n",
    )
    .unwrap();
    fs::write(
        vault.join("Projects/Demo/Scratch.md"),
        "---\ntype: topic\nchecked_on: 2026-12-01\n---\n# Scratch\n\nUntracked.\n",
    )
    .unwrap();
    assert!(wb(&vault, &index, &["sync"]).status.success());

    let assert_dirty_untouched = || {
        let st = String::from_utf8_lossy(&git_cmd(&vault, &["status", "--porcelain"]).stdout).into_owned();
        assert!(st.contains(" M Projects/Demo/Dirty.md"), "Dirty.md muss ungestaged bleiben:\n{st}");
        assert!(st.contains("?? Projects/Demo/Scratch.md"), "Scratch.md muss untracked bleiben:\n{st}");
    };

    let mut expected_commits = 1usize;

    // 1. wb new -> selektiver Commit (Notiz + geänderte Overview)
    let o = wb(&vault, &index, &["new", "Frisch", "-p", "Demo", "--date", "2026-12-15"]);
    assert!(o.status.success(), "{}", stderr(&o));
    expected_commits += 1;
    assert_eq!(git_head_count(&vault), expected_commits);
    assert_eq!(git_last_commit_files(&vault), ["Projects/Demo/00 Overview.md", "Projects/Demo/Frisch.md"]);
    assert_dirty_untouched();

    // 2. wb patch -> selektiver Commit
    let o = wb(&vault, &index, &["patch", "Projects/Demo/Tracked#Stand", "--append", "--text", "Ergaenzt."]);
    assert!(o.status.success(), "{}", stderr(&o));
    expected_commits += 1;
    assert_eq!(git_head_count(&vault), expected_commits);
    assert_eq!(git_last_commit_files(&vault), ["Projects/Demo/Tracked.md"]);
    assert_dirty_untouched();

    // 3. wb fm -> selektiver Commit
    let o = wb(&vault, &index, &["fm", "Projects/Demo/Tracked", "--set", "status=active"]);
    assert!(o.status.success(), "{}", stderr(&o));
    expected_commits += 1;
    assert_eq!(git_head_count(&vault), expected_commits);
    assert_eq!(git_last_commit_files(&vault), ["Projects/Demo/Tracked.md"]);
    assert_dirty_untouched();

    // 4. wb flag -> selektiver Commit
    let o = wb(&vault, &index, &["flag", "Projects/Demo/Tracked", "--stale", "--reason", "Pruefen", "--date", "2026-12-15"]);
    assert!(o.status.success(), "{}", stderr(&o));
    expected_commits += 1;
    assert_eq!(git_head_count(&vault), expected_commits);
    assert_eq!(git_last_commit_files(&vault), ["Projects/Demo/Tracked.md"]);
    assert_dirty_untouched();

    // 5. wb log -> selektiver Commit
    let o = wb(&vault, &index, &["log", "-n", "Projects/Demo/Tracked", "--date", "2026-12-15", "Geprueft"]);
    assert!(o.status.success(), "{}", stderr(&o));
    expected_commits += 1;
    assert_eq!(git_head_count(&vault), expected_commits);
    assert_eq!(git_last_commit_files(&vault), ["Journal/2026-12.md"]);
    assert_dirty_untouched();

    // 6. wb mv einer TRACKED-Quelle -> selektiver Commit (entfernt alt + fügt neu + geänderte Links hinzu)
    let o = wb(&vault, &index, &["mv", "Projects/Demo/Tracked", "Tracked Renamed"]);
    assert!(o.status.success(), "{}", stderr(&o));
    expected_commits += 1;
    assert_eq!(git_head_count(&vault), expected_commits);
    assert_eq!(
        git_last_commit_files(&vault),
        ["Journal/2026-12.md", "Projects/Demo/00 Overview.md", "Projects/Demo/Tracked Renamed.md", "Projects/Demo/Tracked.md"]
    );
    assert_dirty_untouched();

    // 7. wb mv einer UNTRACKED-Quelle -> git ls-files prüft vorab, KEIN Staging-Fehler!
    fs::write(
        vault.join("Projects/Demo/UntrackedSrc.md"),
        "---\ntype: topic\nchecked_on: 2026-12-15\n---\n# UntrackedSrc\n\nNeu.\n",
    )
    .unwrap();
    let o = wb(&vault, &index, &["mv", "Projects/Demo/UntrackedSrc", "Untracked Renamed"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(!stderr(&o).contains("warn:"), "Umbenennen einer untracked Datei darf keine Git-Warnung ausloesen: {}", stderr(&o));
    expected_commits += 1;
    assert_eq!(git_head_count(&vault), expected_commits);
    assert_eq!(git_last_commit_files(&vault), ["Projects/Demo/Untracked Renamed.md"]);
    assert_dirty_untouched();

    // 8. --no-git überspringt Commit
    let o = wb(&vault, &index, &["patch", "Projects/Demo/Frisch#Stand", "--append", "--text", "Ohne Git.", "--no-git"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(git_head_count(&vault), expected_commits, "--no-git darf keinen Commit erzeugen");

    // 9. Fehlgeschlagener Git-Commit (gesperrter .git/index.lock) -> warn: auf stderr, Exit 0, stdout intakt!
    fs::write(vault.join(".git/index.lock"), b"locked").unwrap();
    let o_fail = wb(&vault, &index, &["flag", "Projects/Demo/Frisch", "--stale", "--date", "2026-12-15", "--json"]);
    let _ = fs::remove_file(vault.join(".git/index.lock"));
    assert!(o_fail.status.success(), "Git-Fehler darf Schreibbefehl nicht abbrechen: {}", stderr(&o_fail));
    assert!(stderr(&o_fail).contains("warn: "), "Git-Fehler muss als warn: auf stderr erscheinen: {}", stderr(&o_fail));
    let j: serde_json::Value = serde_json::from_slice(&o_fail.stdout).expect("stdout bleibt gültiges JSON");
    assert_eq!(j["path"], "Projects/Demo/Frisch.md");
    assert_eq!(j["action"], "flagged-stale");
    assert!(j["git_warning"].is_string());
    assert_eq!(git_head_count(&vault), expected_commits);
}

#[test]
fn upg05_check_filters_deep_duplicates_json_and_more() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    fs::create_dir_all(vault.join("Projects/P")).unwrap();
    fs::create_dir_all(vault.join("Journal")).unwrap();
    let mut ov = String::from("---\ntype: overview\nstatus: active\nchecked_on: 2026-12-01\n---\n# P\n\n## Themen\n\n- [[LeerSec]] [[LangZeile]] [[Kopie A]] [[Kopie B]] [[AltNotiz]]\n");
    for i in 0..38 {
        ov.push_str(&format!("- Eintrag {i}\n"));
    }
    fs::write(vault.join("Projects/P/00 Overview.md"), &ov).unwrap();
    fs::write(vault.join("Projects/P/LeerSec.md"), "---\ntype: topic\nchecked_on: 2026-12-01\n---\n# LeerSec\n\n## Stand\n\n## Offen\n\nDa.\n").unwrap();
    let prose_long = "z".repeat(1550);
    let table_long = "t".repeat(1550);
    fs::write(
        vault.join("Projects/P/LangZeile.md"),
        format!("---\ntype: topic\nchecked_on: 2026-12-01\n---\n# LangZeile\n\n{prose_long}\n\n| A |\n|---|\n| {table_long} |\n"),
    )
    .unwrap();
    let body_shared = "Wiederholter Fachinhalt fuer den SimHash Test ueber Indexaufbau, Linkaufloesung, Frontmatter Erhalt, Journalzeilen, Pruefregeln, Budgetgrenzen und deterministische Ausgabe auf Windows und Linux.";
    fs::write(vault.join("Projects/P/Kopie A.md"), format!("---\ntype: topic\nchecked_on: 2026-12-01\n---\n# Modul Alpha\n\n{body_shared}\n")).unwrap();
    fs::write(vault.join("Projects/P/Kopie B.md"), format!("---\ntype: topic\nchecked_on: 2026-12-01\n---\n# Modul Beta\n\n{body_shared}\n")).unwrap();
    fs::write(vault.join("Projects/P/AltNotiz.md"), "---\ntype: topic\nchecked_on: 2026-11-20\n---\n# AltNotiz\n\nAelter.\n").unwrap();
    fs::write(vault.join("Journal/2026-12.md"), "- 2026-12-01 [[Projects/P/FehltImJournal]] tot\n").unwrap();

    // Standard-check ohne --deep / --duplicates mit --no-age: 0 Befunde
    let o_def = wb(&vault, &index, &["check", "--no-age", "--json"]);
    assert!(o_def.status.success(), "{}", stderr(&o_def));
    let j_def: serde_json::Value = serde_json::from_slice(&o_def.stdout).unwrap();
    assert_eq!(j_def["total"].as_u64(), Some(0), "{j_def}");

    // --deep + --duplicates in Text + JSON + --limit 2 -> ausführbares more: führt alle Schalter mit!
    let o_deep = wb(&vault, &index, &["check", "--no-age", "--deep", "--duplicates", "--limit", "2"]);
    assert!(o_deep.status.success(), "{}", stderr(&o_deep));
    let s = stdout(&o_deep);
    assert!(s.contains("overview-policy=1") && s.contains("section-empty=1") && s.contains("line-long=1") && s.contains("journal-link-dead=1") && s.contains("near-duplicate=1"), "{s}");
    let more_line = s.lines().find_map(|l| l.strip_prefix("more: ")).expect(&s);
    assert!(more_line.contains("--deep") && more_line.contains("--duplicates") && more_line.contains("--offset 2"), "{more_line}");
    let more_words = split_more_words(more_line);
    let next_args: Vec<&str> = more_words[1..].iter().map(String::as_str).collect();
    let o_page2 = wb(&vault, &index, &next_args);
    assert!(o_page2.status.success() && stdout(&o_page2) != s, "{more_line}: {}", stderr(&o_page2));

    // --rule mehrfach + --severity + --stale-days + ASCII JSON
    let o_rule = wb(&vault, &index, &["check", "--no-age", "--rule", "section-empty", "--rule", "line-long", "--json"]);
    assert!(o_rule.status.success() && o_rule.stdout.is_ascii(), "{}", stderr(&o_rule));
    let j_rule: serde_json::Value = serde_json::from_slice(&o_rule.stdout).unwrap();
    assert_eq!(j_rule["total"].as_u64(), Some(2), "{j_rule}");

    let o_sev = wb(&vault, &index, &["check", "--no-age", "--deep", "--severity", "warn", "--json"]);
    assert!(o_sev.status.success() && o_sev.stdout.is_ascii(), "{}", stderr(&o_sev));
    let j_sev: serde_json::Value = serde_json::from_slice(&o_sev.stdout).unwrap();
    let sevs: Vec<&str> = j_sev["findings"].as_array().unwrap().iter().map(|x| x["severity"].as_str().unwrap()).collect();
    assert!(!sevs.is_empty() && sevs.iter().all(|s| *s != "info"), "{j_sev}");

    let o_stale = wb(&vault, &index, &["check", "--today", "2026-12-05", "--stale-days", "10", "--rule", "stale", "--json"]);
    assert!(o_stale.status.success(), "{}", stderr(&o_stale));
    let j_stale: serde_json::Value = serde_json::from_slice(&o_stale.stdout).unwrap();
    assert_eq!(j_stale["total"].as_u64(), Some(1), "{j_stale}");
    assert_eq!(j_stale["findings"][0]["path"], "Projects/P/AltNotiz.md");

    // Ungültiger Schweregrad -> Exit 2
    assert_eq!(wb(&vault, &index, &["check", "--severity", "unsinn"]).status.code(), Some(2));
}

// ---------------- Wave 3C (UPG-06 + UPG-07 `wb stats` CLI Flags) ----------------

fn tree_with_mtimes(root: &Path) -> std::collections::BTreeMap<String, (Vec<u8>, Option<std::time::SystemTime>)> {
    let mut out = std::collections::BTreeMap::new();
    fn walk(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, (Vec<u8>, Option<std::time::SystemTime>)>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            let mtime = fs::metadata(&p).ok().and_then(|m| m.modified().ok());
            if p.is_dir() {
                out.insert(rel + "/", (Vec::new(), mtime));
                walk(root, &p, out);
            } else {
                out.insert(rel, (fs::read(&p).unwrap(), mtime));
            }
        }
    }
    walk(root, root, &mut out);
    out
}

fn assert_no_empty_section_headers(text: &str) {
    let lines: Vec<&str> = text.lines().collect();
    let is_section_header = |l: &str| {
        l.starts_with("state: ")
            || l.starts_with("open: ")
            || (l.starts_with("topics ") && l.ends_with(':'))
            || (l.starts_with("journal ") && l.ends_with(':'))
            || (l.starts_with("findings ") && l.ends_with(':'))
            || (l.starts_with("dirty ") && l.ends_with(':'))
    };
    for (i, &line) in lines.iter().enumerate() {
        if !is_section_header(line) || line.starts_with("state: - ") {
            continue;
        }
        let next = lines.get(i + 1).copied();
        assert!(
            next.is_some_and(|n| n.starts_with("  ")),
            "Leere Abschnitts-Kopfzeile `{line}` (naechste Zeile: {next:?}) in:\n{text}"
        );
    }
}

#[test]
fn upg06_batch_read_comma_sections_tail_line_count_and_conflicts() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    let w = |rel: &str, s: &str| {
        let p = vault.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    };
    w(
        "Projects/Demo/00 Overview.md",
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-15\n---\n# Demo\n\n## Themen\n\n- [[Note]]\n- [[C# Grundlagen]]\n",
    );
    let long_stand: String = (0..18)
        .map(|i| format!("Stand-Satz {i} beschreibt die Größe der Messreihe präzise und ausführlich.\n"))
        .collect();
    let long_belege: String = (0..18)
        .map(|i| format!("- Beleg {i}: Lauf {i} grün und reproduzierbar protokolliert.\n"))
        .collect();
    let note_text = format!(
        "---\ntype: topic\nchecked_on: 2026-12-15\n---\n# Note\n\n## Stand\n\n{long_stand}\n## Belege\n\n{long_belege}\n## Setup, Build\n\nKomma im echten Titel bleibt ungeteilt.\n"
    );
    let expected_lines = note_text.lines().count();
    w("Projects/Demo/Note.md", &note_text);
    w("Projects/Demo/Short.md", "---\ntype: topic\nchecked_on: 2026-12-15\n---\n# Short\n\n## Stand\n\nKurztext.\n\n## Belege\n\n- OK.\n");
    w("Projects/Demo/C# Grundlagen.md", "---\ntype: topic\nchecked_on: 2026-12-15\n---\n# C# Grundlagen\n\n## Stand\n\nKein Konflikt bei # im Dateinamen.\n");
    w("Projects/Demo/OnlyFm.md", "---\ntype: topic\nchecked_on: 2026-12-15\n---\n");
    let journal_text: String = (1..=25)
        .map(|i| format!("- 2026-12-{:02} [[Projects/Demo/Note]] Eintrag Nummer {i:02}\n", (i % 28).max(1)))
        .collect();
    w("Journal/2026-12.md", &journal_text);
    assert!(wb(&vault, &index, &["sync"]).status.success());

    // 1. Exakter L1-{meta.lines} Header (kein L1-(N+1) Off-by-one!)
    let o_single = wb(&vault, &index, &["read", "Projects/Demo/Note#Stand"]);
    assert!(o_single.status.success(), "{}", stderr(&o_single));
    let s_single = stdout(&o_single);
    let first_line = s_single.lines().next().unwrap();
    assert!(
        first_line.contains(&format!(" L1-{expected_lines} ")),
        "Erwartet L1-{expected_lines}, erhalten: {first_line}"
    );
    let o_single_j = wb(&vault, &index, &["read", "Projects/Demo/Note", "--json"]);
    assert!(o_single_j.status.success() && o_single_j.stdout.is_ascii());
    let j_single: serde_json::Value = serde_json::from_slice(&o_single_j.stdout).unwrap();
    assert_eq!(j_single["meta"]["lines"].as_u64(), Some(expected_lines as u64));
    assert_eq!(j_single["line_end"].as_u64(), Some(expected_lines as u64));
    // Frontmatter-only Note gibt nicht versehentlich schliessendes `---` als Body aus
    let o_fm_only = wb(&vault, &index, &["read", "Projects/Demo/OnlyFm"]);
    assert!(o_fm_only.status.success(), "{}", stderr(&o_fm_only));
    assert!(stdout(&o_fm_only).lines().next().unwrap().contains(" L1-4 "), "{}", stdout(&o_fm_only));
    assert!(!stdout(&o_fm_only).contains("\n---\n"), "{}", stdout(&o_fm_only));

    // 2. Batch `wb read Note#Stand Note#Belege` unter gemeinsamem `--budget` + ausführbares `more:`
    let o_batch_full = wb(&vault, &index, &["read", "Projects/Demo/Short#Stand", "Projects/Demo/Short#Belege"]);
    assert!(o_batch_full.status.success(), "{}", stderr(&o_batch_full));
    let s_bf = stdout(&o_batch_full);
    assert!(s_bf.starts_with("read batch=2 ") && s_bf.contains("Kurztext.") && s_bf.contains("- OK."), "{s_bf}");

    for budget in [1u32, 60, 120, 220, 400] {
        let b = budget.to_string();
        let o = wb(&vault, &index, &["read", "Projects/Demo/Note#Stand", "Projects/Demo/Note#Belege", "--budget", &b]);
        assert!(o.status.success(), "--budget {b}: {}", stderr(&o));
        let s = stdout(&o);
        let cap = announced_budget(&s, budget);
        assert!(price(&s) <= cap, "batch --budget {b}: price {} > cap {cap}\n{s}", price(&s));
        let mores: Vec<&str> = s.lines().filter_map(|l| l.strip_prefix("more: ")).collect();
        assert!(!mores.is_empty(), "batch --budget {b} muss more: ausgeben:\n{s}");
        for m in mores {
            let words = split_more_words(m);
            assert_eq!(words[0], "wb", "{m}");
            let next_args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
            let next = wb(&vault, &index, &next_args);
            assert!(next.status.success(), "{m}: {}", stderr(&next));
            assert_ne!(stdout(&next), s, "more: muss Fortschritt machen: {m}");
        }
    }

    // Batch `--json`: hartes Budget + ASCII + gültiges JSON
    for budget in [60u32, 180, 350, 2000] {
        let b = budget.to_string();
        let o = wb(&vault, &index, &["read", "Projects/Demo/Note#Stand", "Projects/Demo/Note#Belege", "--json", "--budget", &b]);
        assert!(o.status.success() && o.stdout.is_ascii(), "--budget {b}: {}", stderr(&o));
        let s = stdout(&o);
        let cap = announced_budget(&s, budget);
        assert!(price(&s) <= cap, "batch json --budget {b}: price {} > cap {cap}\n{s}", price(&s));
        let v: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["batch"], 2);
        assert!(!v["items"].as_array().unwrap().is_empty());
    }

    // 3. Komma-Abschnitts-Kurzform: `Note#1,2`, `Note#Stand,Belege`, echter Komma-Titel ungeteilt, Teilfehler -> Exit 1
    let o_num = wb(&vault, &index, &["read", "Projects/Demo/Short#1,2"]);
    assert!(o_num.status.success(), "{}", stderr(&o_num));
    assert!(stdout(&o_num).contains("§ Stand ") && stdout(&o_num).contains("§ Belege ") && stdout(&o_num).contains("Kurztext.") && stdout(&o_num).contains("- OK."), "{}", stdout(&o_num));

    let o_named = wb(&vault, &index, &["read", "Projects/Demo/Note#Stand,Belege", "--budget", "160"]);
    assert!(o_named.status.success(), "{}", stderr(&o_named));
    let s_named = stdout(&o_named);
    assert!(price(&s_named) <= announced_budget(&s_named, 160), "{s_named}");
    let more_named = s_named.lines().find_map(|l| l.strip_prefix("more: ")).expect(&s_named);
    let words = split_more_words(more_named);
    let next = wb(&vault, &index, &words[1..].iter().map(String::as_str).collect::<Vec<_>>());
    assert!(next.status.success() && stdout(&next) != s_named, "{more_named}: {}", stderr(&next));

    let o_literal_comma = wb(&vault, &index, &["read", "Projects/Demo/Note#Setup, Build"]);
    assert!(o_literal_comma.status.success(), "{}", stderr(&o_literal_comma));
    assert!(stdout(&o_literal_comma).contains("Komma im echten Titel bleibt ungeteilt."), "{}", stdout(&o_literal_comma));

    let o_partial_bad = wb(&vault, &index, &["read", "Projects/Demo/Note#Stand,GibtsNicht"]);
    assert_eq!(o_partial_bad.status.code(), Some(1), "{}", stderr(&o_partial_bad));

    // 4. `--tail 10` auf Journal liefert exakt die letzten 10 Zeilen (16..=25)
    let o_tail = wb(&vault, &index, &["read", "Journal/2026-12", "--tail", "10"]);
    assert!(o_tail.status.success(), "{}", stderr(&o_tail));
    let s_tail = stdout(&o_tail);
    let body_lines: Vec<&str> = s_tail.lines().skip(1).collect();
    assert_eq!(body_lines.len(), 10, "{s_tail}");
    assert!(body_lines[0].contains("Eintrag Nummer 16") && body_lines[9].contains("Eintrag Nummer 25"), "{s_tail}");
    assert!(!s_tail.contains("Eintrag Nummer 15"), "{s_tail}");
    // `--tail 0` -> Exit 2
    let o_tail0 = wb(&vault, &index, &["read", "Journal/2026-12", "--tail", "0"]);
    assert_eq!(o_tail0.status.code(), Some(2), "{}", stderr(&o_tail0));
    assert!(stderr(&o_tail0).starts_with("error[usage]: ") && stderr(&o_tail0).contains("\nhint: "), "{}", stderr(&o_tail0));

    // 5. Widersprüchliche Schalter -> Exit 2 mit `error[usage]` + `hint:`
    let conflicts: Vec<Vec<&str>> = vec![
        vec!["read", "Projects/Demo/Note#Stand", "--lines", "1-5"],
        vec!["read", "Projects/Demo/Note", "--part", "open", "--lines", "1-5"],
        vec!["read", "Projects/Demo/Note#Stand", "--outline"],
        vec!["read", "Projects/Demo/Note", "--tail", "5", "--lines", "1-5"],
        vec!["read", "Projects/Demo/Note#Stand", "--tail", "5"],
        vec!["read", "Projects/Demo/Note", "--part", "state", "--tail", "5"],
        vec!["read", "Projects/Demo/Note", "--part", "state", "--outline"],
        vec!["read", "Projects/Demo/Note", "--tail", "5", "--outline"],
        vec!["read", "Projects/Demo/Note", "--lines", "1-5", "--outline"],
        vec!["read", "Projects/Demo/Note#Stand", "--part", "state"],
    ];
    for args in &conflicts {
        let o = wb(&vault, &index, args);
        assert_eq!(o.status.code(), Some(2), "{args:?}: stdout={} stderr={}", stdout(&o), stderr(&o));
        let e = stderr(&o);
        assert!(e.starts_with("error[usage]: ") && e.contains("\nhint: "), "{args:?}: {e}");
    }
    // Dateiname mit `#` bleibt mit `--outline` / `--tail` konfliktfrei
    assert!(wb(&vault, &index, &["read", "C# Grundlagen", "--outline"]).status.success());
    assert!(wb(&vault, &index, &["read", "C# Grundlagen", "--tail", "3"]).status.success());
}

#[test]
fn upg06_ambiguity_true_total_and_read_only_no_sync_zero_touch_with_mtimes() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    fs::create_dir_all(vault.join("Projects/Demo")).unwrap();
    fs::write(
        vault.join("Projects/Demo/00 Overview.md"),
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-15\n---\n# Demo\n\n## Stand\n\nAktiv.\n\n## Offen\n\n- Punkt 1\n",
    )
    .unwrap();
    for i in 0..15 {
        let p = vault.join(format!("Projects/Demo/G{i:02}/Doppelt.md"));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, format!("---\ntype: topic\n---\n# Doppelt {i:02}\n\nText {i}.\n")).unwrap();
    }
    // Git-Repo im Vault anlegen, um auch `--read-only --no-sync handoff` ohne `.git/index`-Touch zu prüfen
    assert!(git_cmd(&vault, &["init"]).status.success());
    assert!(git_cmd(&vault, &["config", "user.name", "Test"]).status.success());
    assert!(git_cmd(&vault, &["config", "user.email", "test@example.invalid"]).status.success());
    assert!(git_cmd(&vault, &["add", "--", "Projects/Demo/00 Overview.md"]).status.success());
    assert!(git_cmd(&vault, &["commit", "-m", "init"]).status.success());

    // Vault-lokalen Index unter `<vault>/.wb/index.db` initialisieren
    let init = Command::new(env!("CARGO_BIN_EXE_wb"))
        .arg("--vault")
        .arg(&vault)
        .args(["sync", "--init"])
        .env_remove("WB_INDEX")
        .env_remove("WB_READONLY")
        .env_remove("WB_NO_SYNC")
        .output()
        .unwrap();
    assert!(init.status.success(), "{}", stderr(&init));

    // 1. Mehrdeutige Auflösung über 15 Kandidaten nennt `(8 von 15 Kandidaten angezeigt)`
    let o_amb = Command::new(env!("CARGO_BIN_EXE_wb"))
        .arg("--vault")
        .arg(&vault)
        .args(["--read-only", "--no-sync", "read", "Doppelt"])
        .env_remove("WB_INDEX")
        .output()
        .unwrap();
    assert_eq!(o_amb.status.code(), Some(2), "{}", stderr(&o_amb));
    let e_amb = stderr(&o_amb);
    assert!(e_amb.starts_with("error[ambiguous]: "), "{e_amb}");
    assert!(e_amb.contains("(8 von 15 Kandidaten angezeigt)"), "{e_amb}");
    let hint_line = e_amb.lines().find(|l| l.starts_with("hint: ")).expect(&e_amb);
    assert_eq!(hint_line.split(" | ").count(), 8, "{hint_line}");

    // 2. Vollständiger Tree-Snapshot inkl. mtimes + kein `-shm`
    let before = tree_with_mtimes(&vault);
    assert!(!vault.join(".wb/index.db-shm").exists());

    for args in [
        &["--read-only", "--no-sync", "search", "Text", "--limit", "3"][..],
        &["--read-only", "--no-sync", "read", "Projects/Demo/G00/Doppelt", "Projects/Demo/G01/Doppelt"],
        &["--read-only", "--no-sync", "context", "Demo"],
        &["--read-only", "--no-sync", "handoff", "Demo"],
        &["--read-only", "--no-sync", "check"],
        &["--read-only", "--no-sync", "stats", "--json"],
    ] {
        let o = Command::new(env!("CARGO_BIN_EXE_wb"))
            .arg("--vault")
            .arg(&vault)
            .args(args)
            .env("WB_TODAY", "2026-12-15")
            .env_remove("WB_INDEX")
            .output()
            .unwrap();
        assert!(o.status.success(), "{args:?}: {}", stderr(&o));
    }
    assert_eq!(tree_with_mtimes(&vault), before, "--read-only --no-sync darf weder Dateien noch mtimes anfassen");
    assert!(!vault.join(".wb/index.db-shm").exists(), "kein -shm unter immutable read-only");

    // 3. `--read-only` OHNE `--no-sync` -> Exit 4 + zero vault touches
    let o_ro_only = Command::new(env!("CARGO_BIN_EXE_wb"))
        .arg("--vault")
        .arg(&vault)
        .args(["--read-only", "search", "Text"])
        .env_remove("WB_INDEX")
        .env_remove("WB_NO_SYNC")
        .output()
        .unwrap();
    assert_eq!(o_ro_only.status.code(), Some(4), "{}", stderr(&o_ro_only));
    assert_eq!(tree_with_mtimes(&vault), before);

    // 4. `--read-only --no-sync` mit nicht-leerer `-wal` -> Exit 4 + zero vault touches
    fs::write(vault.join(".wb/index.db-wal"), b"active-wal-bytes").unwrap();
    let before_wal = tree_with_mtimes(&vault);
    let o_wal = Command::new(env!("CARGO_BIN_EXE_wb"))
        .arg("--vault")
        .arg(&vault)
        .args(["--read-only", "--no-sync", "search", "Text"])
        .env_remove("WB_INDEX")
        .output()
        .unwrap();
    assert_eq!(o_wal.status.code(), Some(4), "{}", stderr(&o_wal));
    assert_eq!(tree_with_mtimes(&vault), before_wal);
    assert!(!vault.join(".wb/index.db-shm").exists());
}

#[test]
fn upg06_context_transparency_pagination_findings_and_handoff() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    let w = |rel: &str, s: &str| {
        let p = vault.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    };
    let state_body: String = (0..12)
        .map(|i| format!("Stand-Absatz {i}: System läuft stabil mit allen Prüfpunkten auf grün.\n"))
        .collect();
    let open_body: String = (0..10)
        .map(|i| format!("- Offener Punkt {i}: Schnittstelle {i} abnehmen und dokumentieren.\n"))
        .collect();
    w(
        "Projects/Alpha/00 Overview.md",
        &format!(
            "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-15\npaths: [\"G:/Work/Alpha\"]\n---\n# Alpha\n\n## Stand\n\n{state_body}\n## Offene Punkte\n\n{open_body}\n## Themen\n\n- [[WarnNote]]\n- [[BrokenLink]]\n"
        ),
    );
    w(
        "Projects/Alpha/WarnNote.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-14\nflagged_stale: 2026-12-12\nflagged_reason: API-Port verschoben\n---\n# WarnNote\n\nGröße prüfen.\n",
    );
    w(
        "Projects/Alpha/BrokenLink.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-14\n---\n# BrokenLink\n\nSiehe [[FehltKomplett]].\n",
    );
    for i in 0..22 {
        w(
            &format!("Projects/Alpha/Thema {i:02}.md"),
            &format!("---\ntype: topic\nstatus: active\nchecked_on: 2026-12-{:02}\nsummary: Kurzbeschreibung Thema {i:02}\n---\n# Thema {i:02}\n\nInhalt {i}.\n", (i % 15) + 1),
        );
    }
    w(
        "Projects/Other/00 Overview.md",
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-15\n---\n# Other\n\nAnderes Projekt.\n",
    );
    w(
        "Journal/2026-12.md",
        "- 2026-12-01 09:00 [[Projects/Alpha/WarnNote]] Alter Eintrag ausserhalb 7d\n\
- 2026-12-12 10:00 [[Projects/Alpha/WarnNote]] Mittelalter Eintrag in 7d\n\
- 2026-12-14 15:30 [[Projects/Alpha/00 Overview]] Gestern am Prüfstand gearbeitet\n\
- 2026-12-15 08:00 [[Projects/Alpha/BrokenLink]] Heute Übergabe vorbereitet\n",
    );

    // Git-Repo initialisieren und gezielte Dirty-Dateien in Alpha + Other erzeugen
    assert!(git_cmd(&vault, &["init"]).status.success());
    assert!(git_cmd(&vault, &["config", "user.name", "Handoff Bot"]).status.success());
    assert!(git_cmd(&vault, &["config", "user.email", "handoff@example.invalid"]).status.success());
    assert!(git_cmd(&vault, &["add", "--", "."]).status.success());
    assert!(git_cmd(&vault, &["commit", "-m", "initial"]).status.success());
    // Tracked modify in Alpha, untracked in Alpha, dirty in Other (muss aus Alpha-Handoff draussen bleiben)
    fs::write(
        vault.join("Projects/Alpha/WarnNote.md"),
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-14\nflagged_stale: 2026-12-12\nflagged_reason: API-Port verschoben\n---\n# WarnNote\n\nGröße prüfen (lokal geändert).\n",
    )
    .unwrap();
    w("Projects/Alpha/Entwurf.md", "---\ntype: topic\nchecked_on: 2026-12-15\n---\n# Entwurf\n\nUnversioniert.\n");
    fs::write(vault.join("Projects/Other/00 Overview.md"), "---\ntype: overview\nstatus: active\n---\n# Other\n\nDirty in Other.\n").unwrap();

    let env = [("WB_TODAY", "2026-12-15")];

    // 1. `wb context`: truncated topics zeigen `topics <shown>/<total> in Projects/Alpha/` + Findings inkl. flagged-stale
    let o_ctx = wb_env(&vault, &index, &["context", "Alpha", "--budget", "600"], &env);
    assert!(o_ctx.status.success(), "{}", stderr(&o_ctx));
    let s_ctx = stdout(&o_ctx);
    assert!(price(&s_ctx) <= announced_budget(&s_ctx, 600), "{s_ctx}");
    assert!(s_ctx.contains("findings: errors=1 warn=1"), "Agent-Text muss Fehler/Warn-Zahlen nennen:\n{s_ctx}");
    assert!(s_ctx.contains("warn flagged-stale Projects/Alpha/WarnNote") && s_ctx.contains("API-Port verschoben"), "{s_ctx}");
    let topics_line = s_ctx.lines().find(|l| l.starts_with("topics ")).expect(&s_ctx);
    assert!(topics_line.contains("/25 in Projects/Alpha/"), "Gekürzte Themen müssen <shown>/<total> zeigen: {topics_line}");
    assert_no_empty_section_headers(&s_ctx);

    // 2. Enge Budgets unterdrücken leere `state:`/`open:`/`topics:`/`journal:`-Kopfzeilen + hartes Budget
    for budget in [1u32, 100, 200, 240, 320, 500] {
        let b = budget.to_string();
        let o = wb_env(&vault, &index, &["context", "Alpha", "--budget", &b], &env);
        assert!(o.status.success(), "--budget {b}: {}", stderr(&o));
        let s = stdout(&o);
        let cap = announced_budget(&s, budget);
        assert!(price(&s) <= cap, "context --budget {b}: price {} > cap {cap}\n{s}", price(&s));
        assert_no_empty_section_headers(&s);
    }

    // 3. `--topics-only`, `--topics-limit`, `--topics-offset` blättern sauber bis zum Ende mit ausführbarem `more:`
    let mut seen_topics: Vec<String> = Vec::new();
    let mut page = stdout(&wb_env(&vault, &index, &["context", "Alpha", "--topics-only", "--topics-limit", "6"], &env));
    let mut pages = 0usize;
    loop {
        pages += 1;
        assert!(pages < 20, "Endlosschleife beim Themenblättern:\n{page}");
        assert!(!page.contains("\nstate: ") && !page.contains("\njournal "), "topics-only darf nur Themen zeigen:\n{page}");
        let hdr = page.lines().find(|l| l.starts_with("topics ")).expect(&page);
        assert!(hdr.contains("/25 in Projects/Alpha/"), "{hdr}");
        for l in page.lines().filter(|l| l.starts_with("  ")) {
            let stem = l.trim_start().split(" 2026-").next().unwrap().to_string();
            seen_topics.push(stem);
        }
        let Some(m) = page.lines().find_map(|l| l.strip_prefix("more: ")).map(str::to_string) else { break };
        assert!(m.contains("--topics-only") && m.contains("--topics-offset"), "{m}");
        let words = split_more_words(&m);
        let next_args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
        let o_next = wb_env(&vault, &index, &next_args, &env);
        assert!(o_next.status.success(), "{m}: {}", stderr(&o_next));
        page = stdout(&o_next);
    }
    assert_eq!(seen_topics.len(), 25, "Alle 25 Themen genau einmal: {seen_topics:?}");
    let uniq: std::collections::BTreeSet<&String> = seen_topics.iter().collect();
    assert_eq!(uniq.len(), 25, "Keine Dubletten beim Blättern");
    assert_eq!(wb_env(&vault, &index, &["context", "Alpha", "--topics-limit", "0"], &env).status.code(), Some(2));
    // Auch `--topics-only --topics-limit 6 --json` liefert `topics_total` + funktionierendes `more`
    let o_cj1 = wb_env(&vault, &index, &["context", "Alpha", "--topics-only", "--topics-limit", "6", "--json"], &env);
    assert!(o_cj1.status.success() && o_cj1.stdout.is_ascii(), "{}", stderr(&o_cj1));
    let cj1: serde_json::Value = serde_json::from_slice(&o_cj1.stdout).unwrap();
    assert_eq!(cj1["topics_total"], 25);
    assert_eq!(cj1["topics"].as_array().unwrap().len(), 6);
    let cj1_more = cj1["more"].as_str().unwrap();
    assert!(cj1_more.contains("--topics-only") && cj1_more.contains("--topics-offset 6"), "{cj1_more}");
    let cj2_words = split_more_words(cj1_more);
    let o_cj2 = wb_env(&vault, &index, &cj2_words[1..].iter().map(String::as_str).collect::<Vec<_>>(), &env);
    assert!(o_cj2.status.success(), "{}", stderr(&o_cj2));
    let cj2: serde_json::Value = serde_json::from_slice(&o_cj2.stdout).unwrap();
    assert_eq!(cj2["topics_offset"], 6);
    assert_eq!(cj2["topics"].as_array().unwrap().len(), 6);

    // 4. `wb handoff Alpha`: state, open, findings, read-only dirty git files, recent journal, hartes Budget
    let o_ho = wb_env(&vault, &index, &["handoff", "Alpha", "--since", "24h"], &env);
    assert!(o_ho.status.success(), "{}", stderr(&o_ho));
    let s_ho = stdout(&o_ho);
    assert!(s_ho.starts_with("handoff project=Alpha since=2026-12-14 "), "{s_ho}");
    assert!(s_ho.contains("state: Projects/Alpha/00 Overview#Stand"), "{s_ho}");
    assert!(s_ho.contains("open: Projects/Alpha/00 Overview#Offene Punkte"), "{s_ho}");
    assert!(s_ho.contains("flagged-stale") && s_ho.contains("link-dead"), "{s_ho}");
    assert!(s_ho.contains("dirty ") && s_ho.contains("Projects/Alpha/WarnNote.md") && s_ho.contains("Projects/Alpha/Entwurf.md"), "{s_ho}");
    assert!(!s_ho.contains("Projects/Other/00 Overview.md"), "Dirty-Dateien fremder Projekte müssen gefiltert werden:\n{s_ho}");
    assert!(s_ho.contains("Gestern am Prüfstand") && s_ho.contains("Heute Übergabe vorbereitet"), "{s_ho}");
    assert!(!s_ho.contains("Alter Eintrag ausserhalb 7d") && !s_ho.contains("Mittelalter Eintrag in 7d"), "--since 24h muss ältere Einträge ausschließen:\n{s_ho}");
    assert_no_empty_section_headers(&s_ho);

    // `--since 7d` schließt 2026-12-12 ein, aber nicht 2026-12-01
    let s_ho7 = stdout(&wb_env(&vault, &index, &["handoff", "Alpha", "--since", "7d"], &env));
    assert!(s_ho7.contains("Mittelalter Eintrag in 7d") && !s_ho7.contains("Alter Eintrag ausserhalb 7d"), "{s_ho7}");

    // Hartes Budget für `wb handoff` in Text und `--json`
    for args_base in [vec!["handoff", "Alpha"], vec!["handoff", "Alpha", "--json"]] {
        for budget in [1u32, 120, 200, 350, 700, 1500] {
            let b = budget.to_string();
            let mut args = args_base.clone();
            args.extend(["--budget", &b]);
            let o = wb_env(&vault, &index, &args, &env);
            assert!(o.status.success(), "{args:?}: {}", stderr(&o));
            let s = stdout(&o);
            let cap = announced_budget(&s, budget);
            assert!(price(&s) <= cap, "{args:?}: price {} > cap {cap}\n{s}", price(&s));
            if args.contains(&"--json") {
                assert!(o.stdout.is_ascii(), "{args:?}");
                let j: serde_json::Value = serde_json::from_str(&s).unwrap();
                assert_eq!(j["project"], "Alpha");
                assert!(j["findings_total"].as_u64().unwrap() >= 2);
                assert!(j["dirty_total"].as_u64().unwrap() >= 2);
                assert!(j["journal_total"].as_u64().unwrap() >= 3);
            } else {
                assert_no_empty_section_headers(&s);
            }
        }
    }
    // `--cwd` und ungültiges `--since`
    let o_cwd = wb_env(&vault, &index, &["handoff", "--cwd", "G:/Work/Alpha/sub"], &env);
    assert!(o_cwd.status.success() && stdout(&o_cwd).starts_with("handoff project=Alpha "), "{}", stdout(&o_cwd));
    assert_eq!(wb_env(&vault, &index, &["handoff", "Alpha", "--since", "kaputt"], &env).status.code(), Some(2));
}

#[test]
fn upg06_formats_and_upg07_stats_cli_flags() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    let w = |rel: &str, s: &str| {
        let p = vault.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    };
    // 15 Projekte mit unterschiedlichen Status, Größen, Befunden und Umlauten
    for i in 0..15 {
        let name = format!("Proj{i:02}");
        let status = match i % 3 {
            0 => "active",
            1 => "paused",
            _ => "done",
        };
        let extra = "Größe und Prüfstand im Fokus. ".repeat((i + 1) * 4);
        let dead = if i < 4 { "\n[[ToterLinkFehlt]]\n" } else { "" };
        w(
            &format!("Projects/{name}/00 Overview.md"),
            &format!("---\ntype: overview\nstatus: {status}\nchecked_on: 2026-12-15\n---\n# {name} Übersicht\n\n## Stand\n\n{extra}{dead}\n"),
        );
    }
    w("Journal/2026-12.md", "- 2026-12-15 [[Projects/Proj00/00 Overview]] Aktivität Größe\n");
    let env = [("WB_TODAY", "2026-12-15")];
    assert!(wb_env(&vault, &index, &["sync"], &env).status.success());

    // 1. `--json` vs `--format json`: strikt ASCII und bytegleich
    let j1 = wb_env(&vault, &index, &["search", "Größe", "--json"], &env);
    let j2 = wb_env(&vault, &index, &["search", "Größe", "--format", "json"], &env);
    assert!(j1.status.success() && j1.stdout.is_ascii());
    assert_eq!(j1.stdout, j2.stdout);

    // 2. `--format json-utf8`: gültiges unkodiertes UTF-8-JSON (enthält echte Umlaute!)
    for args in [
        &["search", "Größe", "--format", "json-utf8"][..],
        &["read", "Projects/Proj00/00 Overview", "--format", "json-utf8"],
        &["context", "Proj00", "--format", "json-utf8"],
        &["handoff", "Proj00", "--format", "json-utf8"],
        &["stats", "--format", "json-utf8"],
        &["list", "--format", "json-utf8"],
        &["check", "--format", "json-utf8"],
    ] {
        let o = wb_env(&vault, &index, args, &env);
        assert!(o.status.success(), "{args:?}: {}", stderr(&o));
        let s = stdout(&o);
        let _: serde_json::Value = serde_json::from_str(&s).unwrap_or_else(|e| panic!("{args:?}: {e}\n{s}"));
        if args[0] == "search" || args[0] == "read" || args[0] == "list" {
            assert!(!o.stdout.is_ascii(), "{args:?} muss unkodiertes UTF-8 enthalten:\n{s}");
            assert!(s.contains('ö') || s.contains('Ü') || s.contains('ß'), "{args:?}:\n{s}");
        }
    }

    // 3. `--format jsonl`: genau ein gültiges JSON-Objekt pro Zeile
    for args in [
        &["search", "Größe", "--limit", "5", "--format", "jsonl"][..],
        &["read", "Projects/Proj00/00 Overview", "Projects/Proj01/00 Overview", "--format", "jsonl"],
        &["list", "--limit", "5", "--format", "jsonl"],
        &["stats", "--limit", "4", "--format", "jsonl"],
        &["check", "--limit", "4", "--format", "jsonl"],
        &["handoff", "Proj00", "--format", "jsonl"],
    ] {
        let o = wb_env(&vault, &index, args, &env);
        assert!(o.status.success(), "{args:?}: {}", stderr(&o));
        let s = stdout(&o);
        let lines: Vec<&str> = s.lines().collect();
        assert!(!lines.is_empty(), "{args:?}: leere JSONL-Ausgabe");
        for l in &lines {
            let v: serde_json::Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{args:?}: ungültige Zeile `{l}`: {e}"));
            assert!(v.is_object(), "{args:?}: Zeile muss JSON-Objekt sein: {l}");
        }
    }

    // 4. `--format paths`: reine `NotePath`-Zeilen (enden auf `.md`, keine Kopfzeile)
    for args in [
        &["search", "Größe", "--limit", "5", "--format", "paths"][..],
        &["read", "Projects/Proj00/00 Overview", "Projects/Proj01/00 Overview", "--format", "paths"],
        &["list", "--limit", "5", "--format", "paths"],
        &["stats", "--limit", "4", "--format", "paths"],
        &["handoff", "Proj00", "--format", "paths"],
    ] {
        let o = wb_env(&vault, &index, args, &env);
        assert!(o.status.success(), "{args:?}: {}", stderr(&o));
        let s = stdout(&o);
        let lines: Vec<&str> = s.lines().collect();
        assert!(!lines.is_empty(), "{args:?}: leere paths-Ausgabe");
        for l in &lines {
            assert!(l.ends_with(".md") && !l.starts_with(' ') && !l.contains('\t'), "{args:?}: ungültiger NotePath `{l}`");
        }
    }

    // 5. Konflikte `--json` + `--format`, `--human` + `--format`, unbekanntes Format -> Exit 2
    for bad in [
        &["search", "Größe", "--json", "--format", "jsonl"][..],
        &["search", "Größe", "--human", "--format", "paths"],
        &["search", "Größe", "--format", "xml"],
    ] {
        let o = wb_env(&vault, &index, bad, &env);
        assert_eq!(o.status.code(), Some(2), "{bad:?}: {}", stderr(&o));
        assert!(stderr(&o).starts_with("error[usage]: ") && stderr(&o).contains("\nhint: "), "{bad:?}: {}", stderr(&o));
    }

    // 6. `wb stats` CLI-Flags (Text + kompaktes `--json`)
    let st_def_json = wb_env(&vault, &index, &["stats", "--json"], &env);
    assert!(st_def_json.status.success() && st_def_json.stdout.is_ascii(), "{}", stderr(&st_def_json));
    let st_arr: serde_json::Value = serde_json::from_slice(&st_def_json.stdout).unwrap();
    assert_eq!(st_arr.as_array().unwrap().len(), 15);
    // Kompakt (`json_lines`): genau eine Zeile pro Projekt + `[` und `]`
    assert_eq!(stdout(&st_def_json).lines().count(), 17, "{}", stdout(&st_def_json));

    // `--limit 3` vs `--all` (Text & JSON)
    let st_lim_txt = stdout(&wb_env(&vault, &index, &["stats", "--limit", "3"], &env));
    let st_all_txt = stdout(&wb_env(&vault, &index, &["stats", "--all"], &env));
    assert!(st_all_txt.lines().count() > st_lim_txt.lines().count(), "all muss mehr Zeilen haben als limit 3");
    assert!(st_all_txt.contains("Proj14"), "{st_all_txt}");
    let st_lim_j: serde_json::Value = serde_json::from_slice(&wb_env(&vault, &index, &["stats", "--limit", "3", "--json"], &env).stdout).unwrap();
    assert_eq!(st_lim_j.as_array().unwrap().len(), 3);

    // `--sort size` & `--sort findings` & `--sort name`
    let st_size: serde_json::Value = serde_json::from_slice(&wb_env(&vault, &index, &["stats", "--sort", "size", "--json"], &env).stdout).unwrap();
    assert_eq!(st_size[0]["name"], "Proj14", "Größtes Projekt zuerst: {st_size}");
    let st_name: serde_json::Value = serde_json::from_slice(&wb_env(&vault, &index, &["stats", "--sort", "name", "--json"], &env).stdout).unwrap();
    assert_eq!(st_name[0]["name"], "Proj00");
    let st_find: serde_json::Value = serde_json::from_slice(&wb_env(&vault, &index, &["stats", "--sort", "findings", "--findings-only", "--json"], &env).stdout).unwrap();
    assert_eq!(st_find.as_array().unwrap().len(), 4, "Genau 4 Projekte haben link-dead Befund: {st_find}");
    let st_find_txt = stdout(&wb_env(&vault, &index, &["stats", "--findings-only", "--sort", "findings"], &env));
    assert!(st_find_txt.contains("Proj00") && !st_find_txt.contains("Proj14"), "{st_find_txt}");

    // `--status paused`
    let st_paused: serde_json::Value = serde_json::from_slice(&wb_env(&vault, &index, &["stats", "--status", "paused", "--json"], &env).stdout).unwrap();
    assert_eq!(st_paused.as_array().unwrap().len(), 5, "{st_paused}");
    assert!(st_paused.as_array().unwrap().iter().all(|p| p["status"] == "paused"));

    // `--project Proj03` & `--budget 300`
    let st_proj: serde_json::Value = serde_json::from_slice(&wb_env(&vault, &index, &["stats", "--project", "Proj03", "--json"], &env).stdout).unwrap();
    assert_eq!(st_proj.as_array().unwrap().len(), 1);
    assert_eq!(st_proj[0]["name"], "Proj03");
    let st_proj_txt = stdout(&wb_env(&vault, &index, &["stats", "--project", "Proj03"], &env));
    assert!(st_proj_txt.contains("Proj03") && !st_proj_txt.contains("Proj00"), "{st_proj_txt}");

    let st_bud = wb_env(&vault, &index, &["stats", "--json", "--budget", "300"], &env);
    assert!(st_bud.status.success() && st_bud.stdout.is_ascii());
    let st_bud_s = stdout(&st_bud);
    assert!(price(&st_bud_s) <= 300, "stats --json --budget 300 überschritten: {}\n{st_bud_s}", price(&st_bud_s));
    let st_bud_v: serde_json::Value = serde_json::from_str(&st_bud_s).unwrap();
    assert!(!st_bud_v.as_array().unwrap().is_empty() && st_bud_v.as_array().unwrap().len() < 15);

    // Ungültige `wb stats`-Flags -> Exit 2 / Exit 1
    assert_eq!(wb_env(&vault, &index, &["stats", "--limit", "0"], &env).status.code(), Some(2));
    assert_eq!(wb_env(&vault, &index, &["stats", "--sort", "unsinn"], &env).status.code(), Some(2));
    assert_eq!(wb_env(&vault, &index, &["stats", "--status", "unsinn"], &env).status.code(), Some(2));
    assert_eq!(wb_env(&vault, &index, &["stats", "--project", "GibtsNicht"], &env).status.code(), Some(1));
}

#[test]
fn wave5_regressions_fm_nosync_utf8_since_batch_tokens_and_stats_sort() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    let index = tmp.path().join("index");
    let env = [("WB_TODAY", "2026-12-15")];
    let w = |rel: &str, s: &str| {
        let p = vault.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    };
    let big_body = "Wort ".repeat(800);
    w(
        "Projects/Alpha/00 Overview.md",
        &format!(
            "---\ntype: overview\nstatus: active\nstate: \"Fertig: Größe\"\nchecked_on: 2026-12-01\n---\n# Alpha\n\n## Stand\n\nKurzstand.\n\n## Offene Punkte\n\n- Punkt A\n\n## Anhang\n\n{big_body}\n"
        ),
    );
    w(
        "Projects/Alpha/Flagged.md",
        "---\ntype: topic\nstatus: active\nflagged_stale: 2026-12-10\nflagged_reason: Alt\nchecked_on: 2026-12-01\n---\n# Flagged\n\nInhalt.\n",
    );
    w(
        "Projects/Beta/00 Overview.md",
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-01\n---\n# Beta\n\n- [[T1]] [[T2]] [[T3]]\n",
    );
    for t in ["T1", "T2", "T3"] {
        w(&format!("Projects/Beta/{t}.md"), &format!("---\ntype: topic\nchecked_on: 2026-12-01\n---\n# {t}\n\nKurz.\n"));
    }

    assert!(wb_env(&vault, &index, &["sync"], &env).status.success());

    // 1. Externe Änderung auf Platte -> read-only `wb --no-sync fm` darf NICHT mit nested transaction crashen und NICHT syncen!
    w(
        "Projects/Alpha/NeuExtern.md",
        "---\ntype: topic\nchecked_on: 2026-12-15\n---\n# NeuExtern\n\nUnsyncedMarkerXYZ.\n",
    );
    w(
        "Projects/Alpha/Flagged.md",
        "---\ntype: topic\nstatus: active\nflagged_stale: 2026-12-10\nflagged_reason: NeuExtern\nchecked_on: 2026-12-01\n---\n# Flagged\n\nGeändert.\n",
    );

    let fm_get = wb_env(&vault, &index, &["--no-sync", "fm", "Projects/Alpha/Flagged", "--get", "flagged_reason"], &env);
    assert!(fm_get.status.success(), "stdout={}\nstderr={}", stdout(&fm_get), stderr(&fm_get));
    assert_eq!(stdout(&fm_get).trim(), "NeuExtern");

    let fm_all = wb_env(&vault, &index, &["--no-sync", "fm", "Projects/Alpha/Flagged"], &env);
    assert!(fm_all.status.success(), "stderr={}", stderr(&fm_all));
    assert!(stdout(&fm_all).contains("flagged_reason: NeuExtern"), "{}", stdout(&fm_all));

    let fm_ro = wb_env(&vault, &index, &["--read-only", "--no-sync", "fm", "Projects/Alpha/Flagged", "--get", "status"], &env);
    assert!(fm_ro.status.success(), "stderr={}", stderr(&fm_ro));
    assert_eq!(stdout(&fm_ro).trim(), "active");

    // Verifizieren, dass `--no-sync` wirklich nicht gesynct hat: `NeuExtern` ist noch NICHT im Index
    let srch = wb_env(&vault, &index, &["--no-sync", "search", "UnsyncedMarkerXYZ"], &env);
    assert_eq!(srch.status.code(), Some(1), "darf unter --no-sync nicht gesynct worden sein: {}", stdout(&srch));

    // 2. Direkter `.db`-Pfad für `--index` funktioniert ohne Fehler
    let db_file = index.join("index.db");
    let via_db = wb_env(&vault, &db_file, &["--no-sync", "fm", "Projects/Alpha/00 Overview", "--get", "state"], &env);
    assert!(via_db.status.success(), "stderr={}", stderr(&via_db));
    assert_eq!(stdout(&via_db).trim(), "Fertig: Größe");

    // 3. UTF-8 `--since` / `--until` gibt sauber Exit 2 (`error[usage]`) statt Panic
    for args in [
        &["--no-sync", "recent", "--since", "ä"][..],
        &["--no-sync", "recent", "--since", "7ä"],
        &["--no-sync", "recent", "--until", "🔥"],
        &["--no-sync", "handoff", "Alpha", "--since", "🔥"],
    ] {
        let o = wb_env(&vault, &index, args, &env);
        assert_eq!(o.status.code(), Some(2), "{args:?}: stderr={}", stderr(&o));
        assert!(stderr(&o).starts_with("error[usage]: "), "{args:?}: stderr={}", stderr(&o));
    }

    // 4. Batch `wb read` Kopfzeile summiert Abschnitts-Tokens statt voller Notiz-Tokens
    let br = wb_env(
        &vault,
        &index,
        &["--no-sync", "read", "Projects/Alpha/00 Overview#Stand", "Projects/Alpha/00 Overview#Offene Punkte"],
        &env,
    );
    assert!(br.status.success(), "stderr={}", stderr(&br));
    let br_s = stdout(&br);
    let first_line = br_s.lines().next().unwrap();
    let tok_str = first_line
        .split_whitespace()
        .find_map(|w| w.strip_prefix('~').and_then(|x| x.strip_suffix('t')))
        .expect(first_line);
    let batch_toks: u32 = tok_str.parse().unwrap();
    assert!(batch_toks < 100, "Batch-Header muss Abschnitts-Tokens summieren, nicht 2x Vollnotiz (~{batch_toks}t): {first_line}");

    // 5. `wb stats --sort notes` & `--sort tokens` + `S`-Spalte zählt `flagged-stale`
    let st_notes: serde_json::Value =
        serde_json::from_slice(&wb_env(&vault, &index, &["--no-sync", "stats", "--sort", "notes", "--json"], &env).stdout).unwrap();
    assert_eq!(st_notes[0]["name"], "Beta", "Beta hat 4 Notizen, Alpha 2: {st_notes}");
    let st_tokens: serde_json::Value =
        serde_json::from_slice(&wb_env(&vault, &index, &["--no-sync", "stats", "--sort", "tokens", "--json"], &env).stdout).unwrap();
    assert_eq!(st_tokens[0]["name"], "Alpha", "Alpha hat mehr Tokens als Beta: {st_tokens}");

    let st_notes_txt = stdout(&wb_env(&vault, &index, &["--no-sync", "stats", "--sort", "notes"], &env));
    assert!(st_notes_txt.find("Beta").unwrap() < st_notes_txt.find("Alpha").unwrap(), "{st_notes_txt}");
    // Alpha hat 1 flagged-stale Notiz -> Spalte S muss `1` statt `·` anzeigen!
    let alpha_row = st_notes_txt.lines().find(|l| l.contains("Alpha")).expect(&st_notes_txt);
    assert!(!alpha_row.contains("· · · ·"), "flagged-stale muss in der S-Spalte von wb stats erscheinen:\n{alpha_row}");
}
