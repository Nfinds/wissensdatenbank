//! Statisches deutsch-englisches Synonymwörterbuch (~230 kuratierte Fachgruppen für
//! Entwicklung, PKM, Windows, KI und Hardware), optional erweiterbar über
//! `<vault>/.wb/synonyms.toml` (ohne Fremd-Crates).

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::OnceLock;

use crate::text::{fold, fold_clean};

/// Gewicht von Synonym-Treffern relativ zu exakten Treffern (Vertrag UPG-02).
pub const SYNONYM_WEIGHT: f64 = 0.65;

/// Kuratierte DE↔EN-Synonymgruppen (jeweils saubere Fachäquivalente ohne Verwechslung
/// eigenständiger Produkte/Programmiersprachen).
const STATIC_GROUPS: &[&[&str]] = &[
    // ---- Hardware, Grafik, Anzeige, Peripherie ----
    &["grafikkarte", "gpu", "rtx", "geforce", "radeon", "grafikchip", "vga"],
    &["prozessor", "cpu", "hauptprozessor"],
    &["arbeitsspeicher", "ram", "hauptspeicher", "ddr5", "ddr4"],
    &["festplatte", "ssd", "nvme", "hdd", "datentraeger", "massenspeicher"],
    &["bildschirm", "monitor", "display", "screen", "panel"],
    &["farbprofil", "icc", "icm", "lut", "farbraum", "farbkalibrierung", "farbmanagement"],
    &["bildwiederholrate", "refreshrate", "hertz", "hz", "bildrate", "fps"],
    &["aufloesung", "resolution", "pixeldichte", "dpi", "ppi", "skalierung"],
    &["helligkeit", "brightness", "leuchtdichte", "nits", "luminanz"],
    &["kontrast", "contrast", "schwarzwert", "hdr"],
    &["luefter", "fan", "kuehlung", "cooling", "waermeleitpaste", "kuehler"],
    &["temperatur", "temp", "hitze", "thermal", "throttling", "ueberhitzung"],
    &["stromverbrauch", "leistungsaufnahme", "watt", "tdp", "energieverbrauch"],
    &["netzteil", "psu", "stromversorgung", "spannungsversorgung"],
    &["mainboard", "motherboard", "hauptplatine", "platine"],
    &["bios", "uefi", "firmware"],
    &["tastatur", "keyboard", "tastenfeld"],
    &["tastenkuerzel", "tastenbelegung", "keybinding", "keybindings", "shortcut", "hotkey"],
    &["maus", "mouse", "zeigegeraet"],
    &["zeiger", "cursor", "pointer", "mauszeiger"],
    &["kopfhoerer", "headset", "ohrhoerer"],
    &["mikrofon", "mic", "microphone", "aufnahmequelle"],
    &["lautsprecher", "speaker", "audioausgabe", "tonausgabe"],
    &["lautstaerke", "volume", "pegel", "lautheit", "lufs"],
    &["geraesch", "geraeusch", "noise", "rauschen", "leise", "silent"],
    &["drucker", "printer", "druckauftrag"],
    &["kamera", "webcam", "camera"],
    &["akku", "batterie", "battery", "akkulaufzeit"],
    &["ladegeraet", "charger", "netzadapter"],
    &["kabel", "cable", "anschlusskabel", "adapter"],
    &["bildschirmanschluss", "hdmi", "displayport", "dp"],
    &["speicherkarte", "sdcard", "microsd"],
    &["usbstick", "flashdrive", "wechseldatentraeger"],
    &["handy", "smartphone", "mobiltelefon", "mobilgeraet"],
    &["laptop", "notebook"],
    &["rechner", "computer", "workstation", "desktop", "pc"],
    &["gehaeuse", "case", "tower", "chassis"],
    &["treiber", "driver", "geraetetreiber"],
    // ---- Sicherung, Speicher, Dateien, Windows, OS ----
    &["datensicherung", "backup", "sicherung", "sicherungskopie", "snapshot"],
    &["wiederherstellung", "restore", "recovery", "ruecksicherung", "rekonstruktion"],
    &["ordner", "verzeichnis", "directory", "folder"],
    &["datei", "file", "dokument"],
    &["dateiname", "filename", "basename"],
    &["dateiendung", "extension", "suffix"],
    &["dateisystem", "filesystem", "ntfs", "ext4", "fat32"],
    &["verknuepfung", "symlink", "junction", "hardlink", "link"],
    &["zwischenablage", "clipboard", "copybuffer"],
    &["eingabeaufforderung", "konsole", "terminal", "shell", "cli", "kommandozeile"],
    &["registrierung", "registry", "regedit"],
    &["aufgabenplanung", "scheduler", "zeitplan", "cron", "cronjob"],
    &["hintergrunddienst", "dienst", "service", "daemon"],
    &["aktualisierung", "update", "upgrade", "aktualisieren"],
    &["einstellungen", "konfiguration", "config", "settings", "optionen", "setup"],
    &["umgebungsvariable", "umgebungsvariablen", "env", "environment", "envvar"],
    &["berechtigung", "berechtigungen", "permission", "permissions", "zugriffsrechte"],
    &["administrator", "admin", "root", "superuser", "elevated"],
    &["anmeldung", "login", "signin", "auth", "authentifizierung", "oauth", "sso"],
    &["abmeldung", "logout", "signout"],
    &["passwort", "kennwort", "password", "passphrase"],
    &["zugangsdaten", "credentials", "geheimnis", "secret", "secrets", "apikey", "token"],
    &["verschluesselung", "encryption", "cipher", "crypto", "kryptografie"],
    &["zertifikat", "certificate", "tls", "ssl", "ca"],
    &["firewall", "paketfilter", "portfreigabe"],
    &["netzwerk", "network", "lan", "ethernet", "intranet"],
    &["wlan", "wifi", "drahtlosnetzwerk", "funknetz"],
    &["fernzugriff", "remote", "rdp", "ssh", "remotedesktop"],
    &["tunnel", "vpn", "wireguard", "tailscale", "proxy"],
    &["absturz", "crash", "bluescreen", "bsod", "panic", "segfault"],
    &["haenger", "freeze", "eingefroren", "blockiert", "hang"],
    &["neustart", "reboot", "restart", "hochfahren", "boot"],
    &["energiesparmodus", "standby", "ruhezustand", "hibernate", "sleep"],
    &["bildschirmfoto", "screenshot", "bildschirmaufnahme", "screengrab"],
    &["benachrichtigung", "notification", "toast", "alert", "meldung"],
    &["schriftart", "schrift", "font", "fonts", "typeface", "typografie", "typography"],
    &["dunkelmodus", "darkmode", "nachtmodus", "darktheme"],
    &["hellmodus", "lightmode", "lighttheme"],
    &["farbschema", "theme", "theming", "designsystem"],
    &["fenster", "window", "vollbild", "fullscreen"],
    &["taskleiste", "taskbar", "startmenue"],
    &["arbeitsflaeche", "workspace", "desktop"],
    &["speicherplatz", "diskspace", "festplattenplatz", "quota"],
    &["papierkorb", "trash", "recyclebin"],
    &["autostart", "startup", "bootstart"],
    &["prozess", "process", "pid", "taskmanager"],
    &["protokolldatei", "logfile", "ereignisanzeige", "eventlog"],
    &["zeitzone", "timezone", "utc", "ortszeit", "localtime", "sommerzeit", "dst"],
    &["zeichensatz", "encoding", "utf8", "utf16", "codepage", "bom"],
    &["zeilenende", "lineending", "crlf", "lf", "newline"],
    // ---- Software-Entwicklung, Architektur, Datenbanken, IR ----
    &["fehler", "bug", "error", "defekt", "stoerung"],
    &["warnung", "warning", "hinweis"],
    &["fehlerbehebung", "bugfix", "fix", "hotfix", "reparatur", "workaround"],
    &["loesung", "solution", "abstellung"],
    &["fehlersuche", "debugging", "debug", "diagnose", "troubleshooting", "ursachenforschung"],
    &["protokoll", "log", "logs", "logging", "verlauf"],
    &["pruefung", "test", "tests", "testing", "verifikation", "abnahme", "validierung"],
    &["regressionstest", "regression", "unitest", "integrationstest"],
    &["messung", "benchmark", "bench", "profiling", "messreihe"],
    &["latenz", "latency", "antwortzeit", "reaktionszeit", "verzoegerung"],
    &["durchsatz", "throughput", "bandbreite", "bandwidth"],
    &["geschwindigkeit", "leistung", "performance", "speed", "performanz"],
    &["optimierung", "optimization", "tuning", "beschleunigung"],
    &["speicherverbrauch", "memory", "heap", "ramverbrauch", "speicherbedarf"],
    &["speicherleck", "memleak", "leak", "memoryleak"],
    &["zwischenspeicher", "cache", "caching", "memoize", "buffer", "puffer"],
    &["datenbank", "database", "db", "datenspeicher"],
    &["abfrage", "query", "suchanfrage"],
    &["suche", "search", "volltextsuche", "retrieval", "lookup"],
    &["suchindex", "index", "fts", "fts5", "indizierung"],
    &["tabelle", "table", "relation"],
    &["spalte", "column", "feld", "field"],
    &["schema", "datenmodell", "migration", "ddl"],
    &["transaktion", "transaction", "acid", "wal", "commit"],
    &["schnittstelle", "api", "endpoint", "endpunkt", "interface"],
    &["anfrage", "request", "aufruf", "call", "invocation"],
    &["antwort", "response", "rueckgabe", "ergebnis", "result"],
    &["eingabe", "input", "stdin", "parameter", "argument"],
    &["ausgabe", "output", "stdout", "stderr"],
    &["schalter", "flag", "flags", "option", "cliarg"],
    &["abhaengigkeit", "abhaengigkeiten", "dependency", "dependencies", "crate", "paket", "package"],
    &["bibliothek", "library", "lib", "sdk", "framework"],
    &["kompilieren", "compile", "build", "bau", "kompilierung", "bundling"],
    &["bereitstellung", "deployment", "deploy", "ausrollen", "rollout", "release", "veroeffentlichung"],
    &["ruecknahme", "rollback", "revert", "undo", "zurueckrollen"],
    &["zweig", "branch", "arbeitsbaum", "worktree"],
    &["zusammenfuehrung", "merge", "rebase", "pullrequest"],
    &["aenderung", "diff", "patch", "changeset"],
    &["versionierung", "versioning", "semver", "changelog"],
    &["container", "docker", "sandbox", "isolation", "vm"],
    &["oberflaeche", "ui", "gui", "frontend", "benutzeroberflaeche"],
    &["entwurf", "design", "mockup", "wireframe", "layout"],
    &["prototyp", "prototype", "mvp", "poc", "experiment"],
    &["komponente", "component", "widget", "baustein", "modul", "module"],
    &["barrierefreiheit", "accessibility", "a11y", "wcag", "screenreader"],
    &["animation", "motion", "uebergang", "transition", "mikrointeraktion"],
    &["werkzeug", "tool", "tools", "utility", "hilfsprogramm"],
    &["skript", "script", "automatisierung", "automation", "workflow", "pipeline"],
    &["zeitueberschreitung", "timeout", "deadline", "wartezeit"],
    &["wiederholung", "retry", "backoff", "erneut"],
    &["sperre", "lock", "locking", "mutex", "deadlock", "dateisperre"],
    &["nebenlaeufigkeit", "concurrency", "parallel", "multithreading", "thread", "worker"],
    &["asynchron", "async", "hintergrund", "background", "nonblocking"],
    &["zeichenkette", "string", "textverarbeitung"],
    &["muster", "pattern", "regex", "glob", "wildcard"],
    &["zerleger", "parser", "parsing", "lexer", "tokenizer", "ast"],
    &["formatierung", "formatter", "linter", "lint", "clippy", "codequalitaet"],
    &["refaktorierung", "refactoring", "umbau", "bereinigung", "cleanup"],
    &["wartung", "maintenance", "hygiene", "aufraeumen"],
    &["dokumentation", "doku", "docs", "handbuch", "anleitung", "readme", "guide"],
    &["spezifikation", "spec", "anforderung", "requirement", "vertrag", "contract"],
    &["architektur", "architecture", "systemdesign", "struktur"],
    &["ausnahme", "exception", "sonderfall", "edgecase", "randfall"],
    &["grenzwert", "threshold", "schwelle", "limit", "cap", "obergrenze"],
    &["serialisierung", "serialize", "deserialisierung", "serde", "marshaling"],
    &["komprimierung", "compression", "zip", "gzip", "zstd", "archiv", "archive"],
    &["umzug", "migration", "import", "export", "konvertierung", "portierung"],
    &["vorlage", "template", "scaffold", "boilerplate"],
    &["synchronisation", "sync", "abgleich", "replikation"],
    &["ueberwachung", "monitoring", "observability", "healthcheck", "watchdog", "telemetrie"],
    &["ausfall", "outage", "downtime", "nichtverfuegbar"],
    &["produktion", "prod", "livebetrieb", "staging", "preview"],
    &["sicherheit", "security", "schwachstelle", "vulnerability", "haertung", "hardening"],
    &["datenschutz", "privacy", "dsgvo", "gdpr"],
    &["lizenz", "license", "urheberrecht", "copyright", "spdx", "opensource"],
    &["server", "host", "instanz", "node", "cluster", "backend"],
    &["webseite", "website", "webpage", "url", "domain"],
    &["browser", "webview", "crawler", "scraping", "scrape"],
    &["erweiterung", "extension", "plugin", "addon"],
    &["ereignis", "event", "hook", "callback", "trigger", "signal"],
    &["pfad", "path", "route", "routing", "adresse", "address"],
    &["sortierung", "sort", "reihenfolge", "ranking", "rangfolge"],
    &["gewichtung", "weight", "boost", "scoring", "bewertung"],
    &["tippfehler", "typo", "fuzzy", "rechtschreibung"],
    &["synonym", "synonyme", "thesaurus", "bedeutung"],
    &["kompositum", "zusammensetzung", "compound", "teilwort"],
    &["ausschnitt", "snippet", "vorschau", "preview", "exzerpt"],
    &["ueberschrift", "heading", "titel", "title", "kapitel", "abschnitt", "section"],
    &["gliederung", "outline", "inhaltsverzeichnis", "toc"],
    &["statistik", "stats", "kennzahl", "metrik", "metrics", "dashboard", "cockpit"],
    &["diagramm", "chart", "graph", "visualisierung", "mermaid"],
    // ---- PKM / Wissensbank ----
    &["uebersicht", "overview", "zusammenfassung", "summary", "kurzfassung"],
    &["entscheidung", "entscheidungen", "decision", "decisions", "adr", "beschluss"],
    &["erkenntnis", "erkenntnisse", "lesson", "lessons", "sackgasse", "pitfall", "gotcha", "stolperstein"],
    &["veraltet", "stale", "outdated", "abgelaufen", "expired"],
    &["ueberholt", "superseded", "deprecated", "abgeloest", "ersetzt"],
    &["verwaist", "orphan", "unverlinkt"],
    &["schlagwort", "schlagwoerter", "tag", "tags", "label", "kategorie"],
    &["verweis", "wikilink", "backlink", "referenz", "reference"],
    &["quelle", "quellen", "source", "sources"],
    &["notiz", "notizen", "note", "notes", "wissensbank", "vault", "wiki"],
    &["aufgabe", "aufgaben", "task", "tasks", "todo", "backlog"],
    &["fortschritt", "status", "state", "zustand", "lagebild"],
    &["meilenstein", "milestone", "roadmap", "planung"],
    &["regel", "regeln", "rule", "rules", "richtlinie", "policy", "guideline"],
    &["recherche", "research", "untersuchung", "vergleich", "comparison"],
    &["pruefbericht", "review", "audit", "feedback"],
    &["einstieg", "onboarding", "quickstart", "tutorial", "einfuehrung"],
    &["spickzettel", "cheatsheet", "kurzreferenz"],
    &["abkuerzung", "abbrev", "akronym", "kurzform"],
    &["umbenennen", "rename", "verschieben", "move", "mv"],
    &["loeschen", "delete", "remove", "entfernen"],
    &["kopieren", "copy", "duplizieren", "clone", "klonen"],
    &["erstellen", "create", "anlegen"],
    &["bearbeiten", "edit", "aendern", "modify"],
    &["lesen", "read", "anzeigen", "view"],
    &["schreiben", "write", "speichern", "save"],
    &["pausiert", "paused", "pausieren", "angehalten"],
    &["abgeschlossen", "done", "fertig", "erledigt", "finished", "completed"],
    &["aktiv", "active", "laufend"],
    &["installieren", "install", "installation", "einrichten"],
    &["deinstallieren", "uninstall"],
    &["verbinden", "connect", "verbindung", "connection"],
    &["trennen", "disconnect"],
    &["hochladen", "upload", "senden"],
    &["herunterladen", "download", "fetch"],
    &["uebersetzen", "translate", "uebersetzung", "translation", "i18n", "l10n"],
    // ---- KI / LLM / Medien / Video / Audio / Bild / Kommunikation ----
    &["ki", "ai", "llm", "sprachmodell", "agent", "agenten"],
    &["prompt", "systemprompt", "anweisung", "instruction"],
    &["kontext", "context", "kontextfenster", "tokens", "tokenbudget"],
    &["einbettung", "embedding", "embeddings", "vektor", "vector", "semantisch"],
    &["feinabstimmung", "finetuning", "lora", "training"],
    &["inferenz", "inference", "quantisierung", "gguf", "ollama", "vllm"],
    &["sprachausgabe", "tts", "voiceover", "stimme", "voice", "sprecher"],
    &["spracherkennung", "stt", "transkription", "whisper"],
    &["untertitel", "subtitles", "captions", "srt"],
    &["bilderzeugung", "bildgenerierung", "imagegen", "diffusion"],
    &["bildbearbeitung", "inpainting", "upscaling", "freistellen", "transparenz", "alpha"],
    &["videobearbeitung", "videoschnitt", "ffmpeg", "rendering", "render", "schnitt", "clip"],
    &["musik", "music", "soundtrack", "sounddesign", "sfx"],
    &["farbkorrektur", "grading", "colorgrading", "saettigung"],
    &["email", "mail", "postfach", "inbox", "gmail", "nachricht"],
    &["kalender", "calendar", "termin", "termine", "erinnerung", "reminder"],
    &["kosten", "preis", "preise", "cost", "pricing", "tarif", "abo", "subscription", "billing"],
    &["rechnung", "invoice", "quittung", "steuer", "tax"],
    &["konto", "account", "profil", "profile", "benutzer", "user"],
    &["spiel", "game", "gaming", "mod"],
    // ---- UI-Bausteine & Gestaltung ----
    &["farbe", "farben", "color", "colour", "palette"],
    &["abstand", "spacing", "margin", "padding", "gap"],
    &["rahmen", "border", "kante", "edge"],
    &["schatten", "shadow", "glow"],
    &["symbol", "icon", "icons", "logo", "marke", "brand"],
    &["knopf", "button", "schaltflaeche"],
    &["eingabefeld", "textbox", "formular", "form"],
    &["menue", "menu", "navigation", "nav", "sidebar", "seitenleiste"],
    &["dialog", "modal", "popup", "popover", "drawer", "tooltip"],
    &["befehlspalette", "commandpalette", "schnellsuche"],
    &["raster", "grid", "kartenansicht", "card"],
    &["dateianhang", "anhang", "attachment"],
    &["zeitstempel", "timestamp", "datum", "date"],
    &["lokal", "local", "offline"],
    &["wolke", "cloud", "online"],
];

type StaticMap = HashMap<String, Vec<String>>;

fn static_map() -> &'static StaticMap {
    static MAP: OnceLock<StaticMap> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut by_key: HashMap<String, BTreeSet<String>> = HashMap::new();
        for group in STATIC_GROUPS {
            add_group(&mut by_key, group.iter().copied());
        }
        by_key.into_iter().map(|(k, v)| (k, v.into_iter().collect())).collect()
    })
}

fn add_group<'a>(map: &mut HashMap<String, BTreeSet<String>>, words: impl IntoIterator<Item = &'a str>) {
    let items: Vec<String> = words
        .into_iter()
        .map(fold_clean)
        .filter(|w| !w.is_empty())
        .collect();
    if items.len() < 2 {
        return;
    }
    for (i, w) in items.iter().enumerate() {
        let mut keys = vec![w.clone()];
        let f = fold(w);
        if !f.is_empty() && f != *w {
            keys.push(f);
        }
        for key in keys {
            let entry = map.entry(key).or_default();
            for (j, other) in items.iter().enumerate() {
                if i != j {
                    entry.insert(other.clone());
                }
            }
        }
    }
}

/// Synonym-Wörterbuch (statische Basis + optionale Vault-Erweiterungen aus `.wb/synonyms.toml`).
pub struct SynonymTable {
    extra: Option<HashMap<String, Vec<String>>>,
}

impl SynonymTable {
    /// Lädt das statische Wörterbuch und – falls vorhanden – `<vault>/.wb/synonyms.toml`.
    /// Schreibt niemals ins Vault.
    pub fn load(vault_root: &Path) -> Self {
        let path = vault_root.join(".wb").join("synonyms.toml");
        let extra = std::fs::read_to_string(&path).ok().map(|s| parse_toml_synonyms(&s));
        SynonymTable { extra }
    }

    /// Nur das statische Wörterbuch (für Tests ohne Dateisystem).
    pub fn builtin() -> Self {
        SynonymTable { extra: None }
    }

    /// Liefert alle Synonyme (verlustfrei gefaltet, ohne den Ausgangsbegriff selbst),
    /// deterministisch sortiert.
    pub fn lookup(&self, term: &str) -> Vec<String> {
        let clean = fold_clean(term);
        let folded = fold(term);
        let mut out = BTreeSet::new();
        let base = static_map();
        for k in [&clean, &folded] {
            if let Some(v) = base.get(k) {
                for s in v {
                    if *s != clean && *s != folded {
                        out.insert(s.clone());
                    }
                }
            }
            if let Some(extra) = &self.extra
                && let Some(v) = extra.get(k)
            {
                for s in v {
                    if *s != clean && *s != folded {
                        out.insert(s.clone());
                    }
                }
            }
        }
        out.into_iter().collect()
    }
}

/// Einfacher TOML-Leser ohne Fremd-Crates für `<vault>/.wb/synonyms.toml`:
/// unterstützt sowohl `groups = [["a", "b"], ["c", "d"]]` als auch `wort = ["syn1", "syn2"]`.
fn parse_toml_synonyms(text: &str) -> HashMap<String, Vec<String>> {
    // Kommentare außerhalb von Strings entfernen und in zusammenhängenden Text falten.
    let mut cleaned = String::with_capacity(text.len());
    for line in text.lines() {
        let mut in_str = false;
        let mut quote = '"';
        let mut esc = false;
        for c in line.chars() {
            if in_str {
                cleaned.push(c);
                if esc {
                    esc = false;
                } else if c == '\\' && quote == '"' {
                    esc = true;
                } else if c == quote {
                    in_str = false;
                }
            } else if c == '#' {
                break;
            } else {
                if c == '"' || c == '\'' {
                    in_str = true;
                    quote = c;
                }
                cleaned.push(c);
            }
        }
        cleaned.push('\n');
    }
    let mut by_key: HashMap<String, BTreeSet<String>> = HashMap::new();
    let bytes = cleaned.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Leerzeichen / Zeilenumbrüche / Sektionsköpfe `[synonyms]` überspringen
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'[' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let kstart = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b'\n' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        let key = cleaned[kstart..i].trim().trim_matches(['"', '\'']).to_string();
        i += 1; // `=`
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'[' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Ausgewogenes `[ ... ]` lesen (auch mehrzeilig und verschachtelt)
        let vstart = i;
        let mut depth = 0usize;
        let mut in_str = false;
        let mut quote = b'"';
        let mut esc = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_str {
                if esc {
                    esc = false;
                } else if b == b'\\' && quote == b'"' {
                    esc = true;
                } else if b == quote {
                    in_str = false;
                }
            } else {
                match b {
                    b'"' | b'\'' => {
                        in_str = true;
                        quote = b;
                    }
                    b'[' => depth += 1,
                    b']' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        let val = &cleaned[vstart..i];
        if key.eq_ignore_ascii_case("groups") {
            for inner in extract_nested_arrays(val) {
                let items = extract_strings(inner);
                add_group(&mut by_key, items.iter().map(String::as_str));
            }
        } else if !key.is_empty() {
            let mut items = vec![key];
            items.extend(extract_strings(val));
            add_group(&mut by_key, items.iter().map(String::as_str));
        }
    }
    by_key.into_iter().map(|(k, v)| (k, v.into_iter().collect())).collect()
}

fn extract_nested_arrays(arr: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = arr.as_bytes();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut in_str = false;
    let mut quote = b'"';
    let mut esc = false;
    for (i, &b) in bytes.iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' && quote == b'"' {
                esc = true;
            } else if b == quote {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => {
                in_str = true;
                quote = b;
            }
            b'[' => {
                depth += 1;
                if depth == 2 {
                    start = i;
                }
            }
            b']' => {
                if depth == 2 {
                    out.push(&arr[start..=i]);
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    out
}

fn extract_strings(arr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = arr.chars();
    while let Some(c) = chars.next() {
        if c == '"' || c == '\'' {
            let q = c;
            let mut s = String::new();
            let mut esc = false;
            for c2 in chars.by_ref() {
                if esc {
                    s.push(c2);
                    esc = false;
                } else if c2 == '\\' && q == '"' {
                    esc = true;
                } else if c2 == q {
                    break;
                } else {
                    s.push(c2);
                }
            }
            let t = s.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_bilingual_synonyms_work() {
        let t = SynonymTable::builtin();
        assert!(STATIC_GROUPS.len() >= 200, "erwartet >=200 Gruppen, hat {}", STATIC_GROUPS.len());
        let gpu = t.lookup("Grafikkarte");
        assert!(gpu.contains(&"gpu".to_string()) && gpu.contains(&"rtx".to_string()), "{gpu:?}");
        let bak = t.lookup("Datensicherung");
        assert!(bak.contains(&"backup".to_string()), "{bak:?}");
        let fp = t.lookup("Farbprofil");
        assert!(fp.contains(&"icc".to_string()) && fp.contains(&"lut".to_string()), "{fp:?}");
        // Umlaut-Lookup (`Auflösung` findet `resolution`)
        assert!(t.lookup("Auflösung").contains(&"resolution".to_string()));
        assert!(t.lookup("Aufloesung").contains(&"resolution".to_string()));
        // Eigenständige Sprachen/Tools werden nicht vermischt
        assert!(!t.lookup("rust").contains(&"tui".to_string()));
        assert!(!t.lookup("claude").contains(&"codex".to_string()));
    }

    #[test]
    fn custom_toml_synonyms_parse() {
        let toml = r#"
# Eigene Synonyme
groups = [
  ["Kranich", "Grus"],
  ["FlowPatch", "NanoBanana"],
]
mytool = ["Spezialwerkzeug", "Helper"]
"#;
        let m = parse_toml_synonyms(toml);
        assert!(m.get("kranich").unwrap().contains(&"grus".to_string()));
        assert!(m.get("mytool").unwrap().contains(&"spezialwerkzeug".to_string()));
        assert!(m.get("helper").unwrap().contains(&"mytool".to_string()));
    }
}
