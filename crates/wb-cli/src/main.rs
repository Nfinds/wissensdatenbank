//! `wb` — Wissensbank-CLI. Standardausgabe ist das Agent-Format (deterministisch, budgetiert);
//! `--json` für strenge Parser, `--human` für Menschen.

mod fmt;
mod mcp;
mod write;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use clap::parser::ValueSource;
use clap::{ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use wb_core::{Error, OpenOptions, Vault, exit};

// Standardwerte, gemeinsam für clap und die `more:`-Zeilen (nur abweichende Werte werden mitgeführt).
pub(crate) const SEARCH_LIMIT: usize = 8;
pub(crate) const SEARCH_PER_NOTE: usize = 2;
pub(crate) const SEARCH_BUDGET: u32 = 700;
pub(crate) const READ_BUDGET: u32 = 2000;
pub(crate) const CONTEXT_BUDGET: u32 = 1500;
pub(crate) const HANDOFF_BUDGET: u32 = 1500;
pub(crate) const CONTEXT_JOURNAL: usize = 5;
pub(crate) const CONTEXT_JOURNAL_MAX: usize = 50;
pub(crate) const STATS_LIMIT: usize = 12;
pub(crate) const CHECK_LIMIT: usize = 50;
pub(crate) const LINKS_BUDGET: u32 = 900;
pub(crate) const GRAPH_LIMIT: usize = 20;
pub(crate) const GRAPH_BUDGET: u32 = 900;
pub(crate) const RELATED_LIMIT: usize = 8;
pub(crate) const RELATED_BUDGET: u32 = 800;
pub(crate) const RECENT_LIMIT: usize = 20;
pub(crate) const RECENT_BUDGET: u32 = 1000;
pub(crate) const LIST_LIMIT: usize = 50;
pub(crate) const LIST_BUDGET: u32 = 1200;

const AFTER_HELP: &str = "\
Ausgabe: Standard ist das Agent-Format (UTF-8, LF, ohne Farben, feste Feldreihenfolge,
bytegleich bei gleichem Stand). Token werden geschätzt: ~t = Zeichen / 3,5, aufgerundet.
Jede Trefferzeile trägt eine Adresse für `wb read` und den Preis in Token; was das Budget
abschneidet, nennt eine Zeile `more:` mit dem nächsten Befehl; er ist unverändert in Git-Bash
und PowerShell ausführbar und führt alle ergebnisbestimmenden Schalter mit. Erläuterungen stehen
in `note:`-Zeilen. `--budget` ist eine harte Obergrenze, auch mit `--json` und `--links`;
Kopfzeile und erster Treffer bzw. erster Textteil erscheinen immer. Mindestbudgets:
search/links/graph/related/recent/list 80, read 60, context/handoff 200; ein kleineres oder zu knappes Budget wird angehoben und in der Kopfzeile
als `budget=N(angehoben)` genannt (JSON: `budget_raised`). Lange Zeilen werden an einer
Satz- oder Zeichengrenze geteilt und mit `wb read <notiz> --lines Z:S-…` ab Zeichen S
fortgesetzt. Steuerzeichen aus Notizen erscheinen sichtbar ersetzt (ESC als ␛).
`--json` (`--format json`) ist reines ASCII (Nicht-ASCII als \\uXXXX); uncodiertes UTF-8 über
`--format json-utf8`, zeilenweise Objekte über `--format jsonl`, reine Pfade über `--format paths`.
PowerShell 5.1 liest eingefangene Ausgabe sonst in der OEM-Codepage: vorher `[Console]::OutputEncoding = [Text.Encoding]::UTF8` setzen.

Vault: --vault, sonst WB_VAULT, sonst %APPDATA%\\wb\\config.toml (vault = \"…\"),
sonst aufwärts vom Arbeitsordner der erste Ordner mit `.wb/`.
Index: <vault>/.wb/, oder --index / WB_INDEX. Nur-Lese: --read-only / WB_READONLY=1
(Index muss dann außerhalb liegen). Vor jedem Lesebefehl gleicht `wb` den Index an
(abschaltbar mit --no-sync / WB_NO_SYNC=1).

Exit-Codes: 0 ok, 1 nichts gefunden (leeres Ergebnis), 2 falscher Aufruf oder mehrdeutig,
3 Vault-/Indexfehler, 4 im Nur-Lese-Modus verweigert (auch: Index läge im Vault).
`wb check` endet mit 0, wenn die Prüfung lief (Text und JSON gleich); mit --strict 1 bei
Befunden ab Warnung. Es nennt Fehler vor Warnungen vor Hinweisen; über den ganzen Vault
stehen Hinweise (info) je Regel in einer Zeile, einzeln mit `wb check <Ordner>`, --all
oder --json. Fehler: stderr `error[<code>]: …` und `hint: …`.
`wb new` trägt eine Themennotiz selbst in die Themenliste der Übersicht ein (`linked:`
mit Zeile; --summary gibt dem Link die Beschreibung, die `wb context` zeigt). Nur wenn
das nicht geht (kein Abschnitt „Themen“, Unterabschnitte, --no-link), nennt `next:` den
Eintrag zum Nachtragen.
Suchbegriffe, die mit `-` beginnen, nach `--` angeben: wb search -- -begriff";

#[derive(Parser)]
#[command(name = "wb", version, about = "Wissensbank: lokale Wissenssuche für Agenten und Menschen", after_help = AFTER_HELP)]
struct Cli {
    #[command(flatten)]
    g: Global,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Clone)]
struct Global {
    /// Vault-Ordner
    #[arg(long, global = true, env = "WB_VAULT", value_name = "ORDNER")]
    vault: Option<PathBuf>,
    /// Indexordner oder `.db`-Datei (Standard <vault>/.wb)
    #[arg(long, global = true, env = "WB_INDEX", value_name = "ORDNER")]
    index: Option<PathBuf>,
    /// Nur lesen: schreibende Befehle verweigern, Index muss außerhalb liegen
    #[arg(long, global = true, env = "WB_READONLY", value_parser = clap::builder::FalseyValueParser::new())]
    read_only: bool,
    /// Index vor dem Befehl nicht angleichen
    #[arg(long, global = true, env = "WB_NO_SYNC", value_parser = clap::builder::FalseyValueParser::new())]
    no_sync: bool,
    /// Ausgabeformat: agent | json | json-utf8 | jsonl | paths | human
    #[arg(long, global = true, value_name = "FORMAT", conflicts_with_all = ["json", "human"])]
    format: Option<String>,
    /// JSON statt Agent-Text (reines ASCII, entspricht `--format json`)
    #[arg(long, global = true, conflicts_with_all = ["human", "format"])]
    json: bool,
    /// Lesbar für Menschen (mit Farben, wenn ein Terminal angeschlossen ist)
    #[arg(long, global = true, conflicts_with_all = ["json", "format"])]
    human: bool,
    /// Laufzeiten auf stderr ausgeben (für Messungen)
    #[arg(long, global = true, env = "WB_TIMING", value_parser = clap::builder::FalseyValueParser::new(), hide = true)]
    timing: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Index an die Dateien angleichen (nur geänderte Notizen)
    Sync {
        /// Index verwerfen und neu aufbauen
        #[arg(long)]
        full: bool,
        /// <vault>/.wb anlegen, falls er fehlt
        #[arg(long)]
        init: bool,
    },
    /// Passagensuche (Abschnitte mit satzgenauem Ausschnitt)
    Search(SearchArgs),
    /// Notiz, Abschnitt, Abschnittsart oder Zeilenbereich lesen
    Read(ReadArgs),
    /// Einstieg in ein Projekt: Stand, Offenes, Themen, Journal
    Context(ContextArgs),
    /// Übergabe-Paket für eine neue Sitzung: Stand, Offenes, Befunde, Git-Änderungen, Journal
    Handoff(HandoffArgs),
    /// Prüfregeln: Frontmatter, Links, Größe, Verwaisung, Alter
    Check(CheckArgs),
    /// Eingehende, ausgehende, tote oder unverlinkte Links einer Notiz (1–3 Hops)
    Links(LinksArgs),
    /// Wissensgraph: kürzester Pfad, Hubs/Brücken (PageRank) oder isolierte Inseln
    Graph(GraphArgs),
    /// Inhaltlich und strukturell verwandte Notizen
    Related(RelatedArgs),
    /// Zeitliche Übersicht aus Journal und Notizständen (neueste zuerst)
    #[command(alias = "journal")]
    Recent(RecentArgs),
    /// Notizen nach Projekt, Art, Status, Schlagwort oder Alter listen
    #[command(alias = "ls")]
    List(ListArgs),
    /// Neue Notiz mit gültigem Frontmatter anlegen (nie überschreiben)
    New(NewArgs),
    /// Journalzeile anhängen (Text als Argument oder über stdin)
    Log(LogArgs),
    /// Notiz umbenennen/verschieben und alle eingehenden Links mitziehen
    Mv(MvArgs),
    /// Notiz schnell als veraltet oder überholt markieren (Mark-Only ohne Rewrite)
    Flag(FlagArgs),
    /// Notiz oder Abschnitt sicher patchen (--replace, --append, --prepend, --str-replace)
    Patch(PatchArgs),
    /// Frontmatter verlustfrei lesen (--get) oder ändern (--set, --unset, --touch)
    Fm(FmArgs),
    /// Terminal-Ansichten für Menschen
    Ui {
        /// Nur ASCII-Zeichen (auch in Notizinhalten), für Konsolen ohne Unicode-Schrift
        #[arg(long)]
        ascii: bool,
    },
    /// Statische Übersicht aller Projekte (ohne Interaktion)
    Stats(StatsArgs),
    /// Nativer Stdio-MCP-Server (JSON-RPC 2.0 über stdin/stdout)
    Mcp,
}

#[derive(Args)]
pub(crate) struct SearchArgs {
    /// Suchbegriffe (deutsch/englisch, Umlaute egal; bei aktiven Filtern optional)
    #[arg(num_args = 0..)]
    pub(crate) terms: Vec<String>,
    /// Nur in diesem Projekt (eindeutiger Präfix genügt)
    #[arg(short, long)]
    pub(crate) project: Option<String>,
    /// Nur Notizart: overview | topic | source | other
    #[arg(short = 't', long = "type")]
    pub(crate) note_type: Option<String>,
    /// Nur Notizen mit diesem status: active | paused | done | superseded
    #[arg(short = 's', long)]
    pub(crate) status: Option<String>,
    /// Auch überholte Notizen (`status: superseded`) einschließen
    #[arg(long)]
    pub(crate) all: bool,
    /// Nur Abschnittsart: state | open | decisions | lessons | evidence | sources | paths | topics
    #[arg(short, long)]
    pub(crate) kind: Option<String>,
    /// Nur unter diesem Pfadpräfix, z. B. Sources/Web/
    #[arg(long)]
    pub(crate) prefix: Option<String>,
    /// Nur Notizen mit diesem Schlagwort (mehrfach möglich)
    #[arg(long = "tag", value_name = "TAG")]
    pub(crate) tags: Vec<String>,
    /// Nur Notizen mit Datum ab JJJJ-MM-TT (einschließlich)
    #[arg(long, value_name = "JJJJ-MM-TT")]
    pub(crate) since: Option<String>,
    /// Nur Notizen mit Datum bis JJJJ-MM-TT (einschließlich)
    #[arg(long, value_name = "JJJJ-MM-TT")]
    pub(crate) until: Option<String>,
    /// Sortierung: score | updated | checked
    #[arg(long, default_value = "score", value_name = "ORDNUNG")]
    pub(crate) sort: String,
    /// Treffer überspringen
    #[arg(long, default_value_t = 0)]
    pub(crate) offset: usize,
    /// Höchstzahl Treffer
    #[arg(long, default_value_t = SEARCH_LIMIT)]
    pub(crate) limit: usize,
    /// Höchstens so viele Abschnitte je Notiz
    #[arg(long, default_value_t = SEARCH_PER_NOTE)]
    pub(crate) per_note: usize,
    /// Tokenbudget der Ausgabe (mindestens 80)
    #[arg(long, default_value_t = SEARCH_BUDGET)]
    pub(crate) budget: u32,
}

#[derive(Args)]
pub(crate) struct ReadArgs {
    /// Notiz[#Abschnitt] (mehrere Adressen teilen sich ein `--budget`; Komma-Abschnitte wie `#1,2` oder `#Stand,Belege`)
    #[arg(required = true, num_args = 1.., value_name = "ADRESSE")]
    pub(crate) addresses: Vec<String>,
    /// Alle Abschnitte dieser Art: state | open | decisions | lessons | evidence | sources | paths | topics
    #[arg(long)]
    pub(crate) part: Option<String>,
    /// Zeilenbereiche A-B, A, A- oder A:S-B (ab Zeichen S der Zeile A), mehrere mit Komma
    #[arg(long, value_name = "A-B")]
    pub(crate) lines: Option<String>,
    /// Letzte N Zeilen der Notiz lesen (mindestens 1)
    #[arg(long, value_name = "N")]
    pub(crate) tail: Option<usize>,
    /// Nur die Gliederung
    #[arg(long)]
    pub(crate) outline: bool,
    /// Ein- und ausgehende Links anhängen
    #[arg(long)]
    pub(crate) links: bool,
    /// Tokenbudget der Ausgabe (mindestens 60)
    #[arg(long, default_value_t = READ_BUDGET)]
    pub(crate) budget: u32,
}

#[derive(Args)]
pub(crate) struct ContextArgs {
    /// Projektname (eindeutiger Anfang genügt)
    pub(crate) project: Option<String>,
    /// Arbeitsordner statt Projektname (Standard: aktueller Ordner)
    #[arg(long, value_name = "ORDNER")]
    pub(crate) cwd: Option<String>,
    /// Tokenbudget der Ausgabe (mindestens 200)
    #[arg(long, default_value_t = CONTEXT_BUDGET)]
    pub(crate) budget: u32,
    /// Höchstzahl Journalzeilen (höchstens 50)
    #[arg(long, default_value_t = CONTEXT_JOURNAL)]
    pub(crate) journal: usize,
    /// Themennotizen überspringen (Blättern)
    #[arg(long, default_value_t = 0)]
    pub(crate) topics_offset: usize,
    /// Höchstzahl Themennotizen je Seite
    #[arg(long, value_name = "N")]
    pub(crate) topics_limit: Option<usize>,
    /// Nur die Themenliste des Projekts ausgeben
    #[arg(long)]
    pub(crate) topics_only: bool,
}

#[derive(Args, Clone, Debug)]
pub(crate) struct HandoffArgs {
    /// Projektname (eindeutiger Anfang genügt)
    pub(crate) project: Option<String>,
    /// Arbeitsordner statt Projektname (Standard: aktueller Ordner)
    #[arg(long, value_name = "ORDNER")]
    pub(crate) cwd: Option<String>,
    /// Zeitraum für Journal-Einträge: 24h | 7d | 2w | JJJJ-MM-TT (Standard: 7d)
    #[arg(long, value_name = "24h|7d|JJJJ-MM-TT")]
    pub(crate) since: Option<String>,
    /// Tokenbudget der Ausgabe (mindestens 200)
    #[arg(long, default_value_t = HANDOFF_BUDGET)]
    pub(crate) budget: u32,
}

#[derive(Args, Clone, Debug)]
pub(crate) struct StatsArgs {
    /// Breite in Spalten, 40 bis 240 (kleinere Werte gelten als 40, größere als 240)
    #[cfg_attr(feature = "ui", arg(help = wb_tui::stats::STATS_WIDTH_HELP))]
    #[arg(long, default_value_t = 100)]
    pub(crate) width: u16,
    /// Alles als ASCII: Rahmen, Balken, Heatmap und jeder Text samt Projektnamen (Umlaute ohne Punkte)
    #[arg(long)]
    pub(crate) ascii: bool,
    /// Alle Projekte anzeigen (ignoriert `--limit`)
    #[arg(long)]
    pub(crate) all: bool,
    /// Höchstzahl angezeigter Projekte (Standard: 12 im Textmodus)
    #[arg(long, value_name = "N")]
    pub(crate) limit: Option<usize>,
    /// Sortierung: activity | size | tokens | notes | age | name | findings
    #[arg(long, value_name = "ORDNUNG")]
    pub(crate) sort: Option<String>,
    /// Nur Projekte mit diesem Status: active | paused | done | superseded
    #[arg(short = 's', long, value_name = "STATUS")]
    pub(crate) status: Option<String>,
    /// Nur Projekte mit mindestens einem Befund anzeigen
    #[arg(long)]
    pub(crate) findings_only: bool,
    /// Nur dieses Projekt anzeigen (eindeutiger Präfix genügt)
    #[arg(short, long, value_name = "PROJEKT")]
    pub(crate) project: Option<String>,
    /// Tokenbudget für strukturierte Ausgaben (`--json` / `--format`)
    #[arg(long, value_name = "N")]
    pub(crate) budget: Option<u32>,
}

#[derive(Args)]
pub(crate) struct NewArgs {
    /// Titel (H1 und Dateiname); für `-t overview` optional
    pub(crate) title: Option<String>,
    /// Projekt (Pflicht für topic und overview)
    #[arg(short, long)]
    pub(crate) project: Option<String>,
    /// Notizart: topic | overview | source
    #[arg(short = 't', long = "type", default_value = "topic")]
    pub(crate) note_type: String,
    /// status: active | paused | done | superseded
    #[arg(short = 's', long)]
    pub(crate) status: Option<String>,
    /// overview: Projektwurzel auf der Platte (mehrfach möglich)
    #[arg(long = "path", value_name = "ORDNER")]
    pub(crate) paths: Vec<String>,
    /// source: Adresse der Quelle
    #[arg(long)]
    pub(crate) url: Option<String>,
    /// checked_on (Standard: heute)
    #[arg(long, value_name = "JJJJ-MM-TT")]
    pub(crate) date: Option<String>,
    /// topic: Beschreibung für den Link in der Übersicht (ein kurzer Satz; `wb context` zeigt ihn)
    #[arg(long, value_name = "SATZ")]
    pub(crate) summary: Option<String>,
    /// topic: die Übersicht nicht ändern, nur den Link nennen
    #[arg(long)]
    pub(crate) no_link: bool,
    /// Notizinhalt direkt übergeben (statt leerer Standard-Abschnitte)
    #[arg(long, value_name = "TEXT", conflicts_with = "stdin")]
    pub(crate) body: Option<String>,
    /// Notizinhalt von stdin lesen
    #[arg(long)]
    pub(crate) stdin: bool,
    /// Flüchtigkeit: low | normal | high
    #[arg(long, value_name = "STUFE")]
    pub(crate) volatility: Option<String>,
    /// Ablaufdatum (JJJJ-MM-TT)
    #[arg(long, value_name = "JJJJ-MM-TT")]
    pub(crate) expires_on: Option<String>,
    /// Schlagwort (mehrfach möglich)
    #[arg(long = "tag", value_name = "TAG")]
    pub(crate) tags: Vec<String>,
    /// Alias (mehrfach möglich)
    #[arg(long = "aliases", visible_alias = "alias", value_name = "ALIAS")]
    pub(crate) aliases: Vec<String>,
    /// Unterordner innerhalb `Projects/<Projekt>/` bzw. `Sources/Web/`
    #[arg(long, value_name = "ORDNER")]
    pub(crate) folder: Option<String>,
    /// Fehlt in `00 Overview.md` ein `## Themen`-Abschnitt, diesen automatisch anhängen
    #[arg(long)]
    pub(crate) create_topics_section: bool,
    /// Bei möglicher Dublette im Projekt mit Exit 2 abbrechen
    #[arg(long)]
    pub(crate) strict_dedup: bool,
    /// Pre-Write-Geheimnis-Gate bewusst umgehen
    #[arg(long)]
    pub(crate) allow_secret_suspect: bool,
    /// Keinen automatischen selektiven Git-Commit im Vault ausführen
    #[arg(long)]
    pub(crate) no_git: bool,
}

#[derive(Args)]
pub(crate) struct LogArgs {
    /// Text (ohne Angabe von stdin)
    pub(crate) text: Vec<String>,
    /// Betroffene Notiz: voller Pfad oder voller Name (mehrfach möglich)
    #[arg(short, long = "note")]
    pub(crate) notes: Vec<String>,
    /// Datum (Standard: heute)
    #[arg(long, value_name = "JJJJ-MM-TT")]
    pub(crate) date: Option<String>,
    /// Uhrzeit mitschreiben (HH:MM, ohne Wert: jetzt)
    #[arg(long, value_name = "HH:MM", num_args = 0..=1, default_missing_value = "now")]
    pub(crate) time: Option<String>,
    /// Optionaler Agentenname (`[name]` in der Journalzeile)
    #[arg(long, value_name = "NAME")]
    pub(crate) agent: Option<String>,
    /// Pre-Write-Geheimnis-Gate bewusst umgehen
    #[arg(long)]
    pub(crate) allow_secret_suspect: bool,
    /// Keinen automatischen selektiven Git-Commit im Vault ausführen
    #[arg(long)]
    pub(crate) no_git: bool,
}

#[derive(Args)]
pub(crate) struct MvArgs {
    /// Voller Pfad oder voller Name der Notiz (kein Namensanfang); Journaldateien nicht
    pub(crate) from: String,
    /// Neuer Name (gleicher Ordner), `Ordner/` (gleicher Name) oder Pfad ab Vault-Wurzel
    pub(crate) to: String,
    /// Nur Vorschau mit Unified-Diffs, nichts auf Platte oder in Git ändern
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Keinen automatischen selektiven Git-Commit im Vault ausführen
    #[arg(long)]
    pub(crate) no_git: bool,
}

#[derive(Args)]
pub(crate) struct FlagArgs {
    /// Betroffene Notiz: voller Pfad oder voller Name
    pub(crate) note: String,
    /// Als möglicherweise veraltet markieren (`flagged_stale`)
    #[arg(long)]
    pub(crate) stale: bool,
    /// Als überholt markieren (`status: superseded`)
    #[arg(long)]
    pub(crate) superseded: bool,
    /// Stale-Markierung entfernen
    #[arg(long)]
    pub(crate) clear: bool,
    /// Kurzer Grund für die Markierung
    #[arg(short, long)]
    pub(crate) reason: Option<String>,
    /// Nachfolgenotiz bei `--superseded` (schreibt `superseded_by`)
    #[arg(long, value_name = "NOTIZ")]
    pub(crate) replaced_by: Option<String>,
    /// Datum (Standard: heute)
    #[arg(long, value_name = "JJJJ-MM-TT")]
    pub(crate) date: Option<String>,
    /// Pre-Write-Geheimnis-Gate bewusst umgehen
    #[arg(long)]
    pub(crate) allow_secret_suspect: bool,
    /// Keinen automatischen selektiven Git-Commit im Vault ausführen
    #[arg(long)]
    pub(crate) no_git: bool,
}

#[derive(Args)]
pub(crate) struct PatchArgs {
    /// Zielnotiz oder `Notiz#Abschnitt` (genaue Adresse: voller Pfad oder voller Name)
    pub(crate) target: String,
    /// Abschnitt (oder Notizinhalt) vollständig ersetzen
    #[arg(long)]
    pub(crate) replace: bool,
    /// Text an das Ende des Abschnitts (oder der Notiz) anhängen
    #[arg(long)]
    pub(crate) append: bool,
    /// Text an den Anfang des Abschnitts (oder der Notiz) setzen
    #[arg(long)]
    pub(crate) prepend: bool,
    /// Eindeutiges Textvorkommen `<OLD>` durch `<NEW>` ersetzen
    #[arg(long, num_args = 2, value_names = ["OLD", "NEW"])]
    pub(crate) str_replace: Option<Vec<String>>,
    /// Einfüge-/Ersatztext für `--replace`, `--append` oder `--prepend`
    #[arg(long, value_name = "TEXT", conflicts_with = "stdin")]
    pub(crate) text: Option<String>,
    /// Einfüge-/Ersatztext von stdin lesen
    #[arg(long)]
    pub(crate) stdin: bool,
    /// Erwarteter BLAKE3-Hex-Hash (voll oder Präfix >= 8 Zeichen) vor dem Schreiben
    #[arg(long, value_name = "BLAKE3")]
    pub(crate) expect_hash: Option<String>,
    /// `checked_on` im Frontmatter auf heute (bzw. `--date`) aktualisieren
    #[arg(long)]
    pub(crate) touch: bool,
    /// Datum für `--touch` (JJJJ-MM-TT)
    #[arg(long, value_name = "JJJJ-MM-TT")]
    pub(crate) date: Option<String>,
    /// Nur Unified-Diff ausgeben, nichts auf Platte oder in Git ändern
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Pre-Write-Geheimnis-Gate bewusst umgehen
    #[arg(long)]
    pub(crate) allow_secret_suspect: bool,
    /// Keinen automatischen selektiven Git-Commit im Vault ausführen
    #[arg(long)]
    pub(crate) no_git: bool,
}

#[derive(Args)]
pub(crate) struct FmArgs {
    /// Betroffene Notiz: voller Pfad oder voller Name
    pub(crate) note: String,
    /// Einzelnen Frontmatter-Schlüssel lesen
    #[arg(long, value_name = "SCHLUESSEL")]
    pub(crate) get: Option<String>,
    /// Frontmatter-Schlüssel setzen (`k=v`, mehrfach möglich; `[...]` für Listen)
    #[arg(long = "set", value_name = "K=V")]
    pub(crate) set: Vec<String>,
    /// Frontmatter-Schlüssel entfernen (mehrfach möglich)
    #[arg(long = "unset", value_name = "SCHLUESSEL")]
    pub(crate) unset: Vec<String>,
    /// `checked_on` auf heute (bzw. `--date`) aktualisieren
    #[arg(long)]
    pub(crate) touch: bool,
    /// Datum für `--touch` (JJJJ-MM-TT)
    #[arg(long, value_name = "JJJJ-MM-TT")]
    pub(crate) date: Option<String>,
    /// Nur Unified-Diff ausgeben, nichts auf Platte oder in Git ändern
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Pre-Write-Geheimnis-Gate bewusst umgehen
    #[arg(long)]
    pub(crate) allow_secret_suspect: bool,
    /// Keinen automatischen selektiven Git-Commit im Vault ausführen
    #[arg(long)]
    pub(crate) no_git: bool,
}

impl FmArgs {
    pub(crate) fn is_write(&self) -> bool {
        !self.set.is_empty() || !self.unset.is_empty() || self.touch
    }
}

#[derive(Args)]
pub(crate) struct CheckArgs {
    /// Nur Notizen unter diesem Pfadpräfix
    pub(crate) prefix: Option<String>,
    /// Bezugsdatum für „veraltet“ (JJJJ-MM-TT); Standard: heutiges Datum
    #[arg(long)]
    pub(crate) today: Option<String>,
    /// Altersregel (`stale`) überspringen
    #[arg(long)]
    pub(crate) no_age: bool,
    /// Tage, ab denen `checked_on` als veraltet gilt (Standard: 60)
    #[arg(long, value_name = "TAGE")]
    pub(crate) stale_days: Option<u32>,
    /// Nur Befunde dieser Regelcodes (mehrfach möglich)
    #[arg(long = "rule", value_name = "REGEL")]
    pub(crate) rules: Vec<String>,
    /// Mindestschweregrad: error | warn | info
    #[arg(long, value_name = "SCHWERE")]
    pub(crate) severity: Option<String>,
    /// Dublettenprüfung aktivieren (`near-duplicate`: SimHash + Titel-Jaccard >= 0,55)
    #[arg(long)]
    pub(crate) duplicates: bool,
    /// Tiefe Zusatzregeln (`section-empty`, `line-long`, `journal-link-dead`, `overview-policy`)
    #[arg(long)]
    pub(crate) deep: bool,
    /// Höchstzahl Befunde in der Ausgabe
    #[arg(long, default_value_t = CHECK_LIMIT)]
    pub(crate) limit: usize,
    /// Befunde überspringen (Fortsetzung)
    #[arg(long, default_value_t = 0)]
    pub(crate) offset: usize,
    /// Exit 1, wenn es Befunde ab Warnung gibt
    #[arg(long)]
    pub(crate) strict: bool,
    /// Auch Hinweise (info) einzeln listen; ohne PREFIX stehen sie sonst je Regel in einer Zeile
    #[arg(long)]
    pub(crate) all: bool,
}

#[derive(Args, Clone, Debug)]
pub(crate) struct LinksArgs {
    /// Zielnotiz (Pfad, Dateiname oder Titel)
    pub(crate) note: String,
    /// Nur eingehende Links (Backlinks)
    #[arg(long = "in")]
    pub(crate) incoming: bool,
    /// Nur ausgehende Links
    #[arg(long = "out")]
    pub(crate) outgoing: bool,
    /// Hop-Tiefe (1 bis 3)
    #[arg(long, default_value_t = 1)]
    pub(crate) depth: u8,
    /// Fehlerhafte, mehrdeutige oder ankerlose ausgehende Links zeigen
    #[arg(long)]
    pub(crate) dead: bool,
    /// Unverlinkte Text-Erwähnungen dieser Notiz im Vault zeigen
    #[arg(long)]
    pub(crate) unlinked: bool,
    /// Treffer überspringen (Fortsetzung)
    #[arg(long, default_value_t = 0)]
    pub(crate) offset: usize,
    /// Tokenbudget der Ausgabe (mindestens 80)
    #[arg(long, default_value_t = LINKS_BUDGET)]
    pub(crate) budget: u32,
}

#[derive(Args, Clone, Debug)]
pub(crate) struct GraphArgs {
    /// Kürzester Pfad von Notiz A nach Notiz B
    #[arg(long, num_args = 2, value_names = ["A", "B"], conflicts_with_all = ["hubs", "islands"])]
    pub(crate) path: Option<Vec<String>>,
    /// Zentrale Knoten und Cross-Project-Brücken (PageRank)
    #[arg(long, conflicts_with_all = ["path", "islands"])]
    pub(crate) hubs: bool,
    /// Von keiner 00 Overview.md erreichbare Komponenten (Inseln / Zyklen)
    #[arg(long, conflicts_with_all = ["path", "hubs"])]
    pub(crate) islands: bool,
    /// Nur in diesem Projekt (eindeutiger Präfix genügt)
    #[arg(short, long)]
    pub(crate) project: Option<String>,
    /// Für `--path`: Links in beide Richtungen folgen
    #[arg(long)]
    pub(crate) undirected: bool,
    /// Höchstzahl Einträge je Seite
    #[arg(long, default_value_t = GRAPH_LIMIT)]
    pub(crate) limit: usize,
    /// Einträge überspringen (Fortsetzung)
    #[arg(long, default_value_t = 0)]
    pub(crate) offset: usize,
    /// Tokenbudget der Ausgabe (mindestens 80)
    #[arg(long, default_value_t = GRAPH_BUDGET)]
    pub(crate) budget: u32,
}

#[derive(Args, Clone, Debug)]
pub(crate) struct RelatedArgs {
    /// Ausgangsnotiz (Pfad, Dateiname oder Titel)
    pub(crate) note: String,
    /// Höchstzahl Treffer je Seite
    #[arg(long, default_value_t = RELATED_LIMIT)]
    pub(crate) limit: usize,
    /// Treffer überspringen (Fortsetzung)
    #[arg(long, default_value_t = 0)]
    pub(crate) offset: usize,
    /// Tokenbudget der Ausgabe (mindestens 80)
    #[arg(long, default_value_t = RELATED_BUDGET)]
    pub(crate) budget: u32,
}

#[derive(Args, Clone, Debug)]
pub(crate) struct RecentArgs {
    /// Einträge ab Datum oder Zeitspanne (z. B. 7d, 2w, 2026-12-01)
    #[arg(long, value_name = "7d|JJJJ-MM-TT")]
    pub(crate) since: Option<String>,
    /// Einträge bis Datum (z. B. 2026-12-15, today)
    #[arg(long, value_name = "JJJJ-MM-TT")]
    pub(crate) until: Option<String>,
    /// Nur in diesem Projekt (eindeutiger Präfix genügt)
    #[arg(short, long)]
    pub(crate) project: Option<String>,
    /// Nur Journaleinträge zeigen
    #[arg(long, conflicts_with = "notes_only")]
    pub(crate) journal_only: bool,
    /// Nur Notizen zeigen
    #[arg(long, conflicts_with = "journal_only")]
    pub(crate) notes_only: bool,
    /// Textfilter (gefaltet, Wort-UND)
    #[arg(long = "q", value_name = "FILTER")]
    pub(crate) query: Option<String>,
    /// Höchstzahl Einträge je Seite
    #[arg(long, default_value_t = RECENT_LIMIT)]
    pub(crate) limit: usize,
    /// Einträge überspringen (Fortsetzung)
    #[arg(long, default_value_t = 0)]
    pub(crate) offset: usize,
    /// Tokenbudget der Ausgabe (mindestens 80)
    #[arg(long, default_value_t = RECENT_BUDGET)]
    pub(crate) budget: u32,
}

#[derive(Args, Clone, Debug)]
pub(crate) struct ListArgs {
    /// Nur in diesem Projekt (eindeutiger Präfix genügt)
    #[arg(short, long)]
    pub(crate) project: Option<String>,
    /// Nur Notizart: overview | topic | source | journal | other
    #[arg(short = 't', long = "type")]
    pub(crate) note_type: Option<String>,
    /// Nur Notizen mit diesem status: active | paused | done | superseded
    #[arg(short = 's', long)]
    pub(crate) status: Option<String>,
    /// Nur Notizen mit diesem Schlagwort (mehrfach möglich)
    #[arg(long = "tag", value_name = "TAG")]
    pub(crate) tags: Vec<String>,
    /// Nur veraltete oder abgelaufene Notizen
    #[arg(long)]
    pub(crate) stale: bool,
    /// Nur als veraltet markierte Notizen (`flagged_stale`)
    #[arg(long)]
    pub(crate) flagged: bool,
    /// Sortierung: path | updated | checked | tokens
    #[arg(long, default_value = "path", value_name = "ORDNUNG")]
    pub(crate) sort: String,
    /// Höchstzahl Notizen je Seite
    #[arg(long, default_value_t = LIST_LIMIT)]
    pub(crate) limit: usize,
    /// Notizen überspringen (Fortsetzung)
    #[arg(long, default_value_t = 0)]
    pub(crate) offset: usize,
    /// Tokenbudget der Ausgabe (mindestens 80)
    #[arg(long, default_value_t = LIST_BUDGET)]
    pub(crate) budget: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Agent,
    Json,
    JsonUtf8,
    Jsonl,
    Paths,
    Human,
}

impl Mode {
    pub(crate) fn parse_format(s: &str) -> Result<Mode, Error> {
        match s.trim().to_ascii_lowercase().as_str() {
            "agent" => Ok(Mode::Agent),
            "json" => Ok(Mode::Json),
            "json-utf8" => Ok(Mode::JsonUtf8),
            "jsonl" => Ok(Mode::Jsonl),
            "paths" => Ok(Mode::Paths),
            "human" => Ok(Mode::Human),
            _ => Err(Error::Usage {
                message: format!("unbekanntes Ausgabeformat: {s}"),
                hint: Some("agent | json | json-utf8 | jsonl | paths | human".into()),
            }),
        }
    }

    pub(crate) fn is_json_obj(self) -> bool {
        matches!(self, Mode::Json | Mode::JsonUtf8)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) enum StatsSortKind {
    #[default]
    Activity,
    Size,
    Tokens,
    Notes,
    Age,
    Name,
    Findings,
}

impl StatsSortKind {
    pub(crate) fn parse(s: &str) -> Option<StatsSortKind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "activity" | "aktivitaet" | "aktivität" => Some(StatsSortKind::Activity),
            "size" | "groesse" | "größe" | "bytes" => Some(StatsSortKind::Size),
            "tokens" => Some(StatsSortKind::Tokens),
            "notes" | "notizen" => Some(StatsSortKind::Notes),
            "age" | "alter" => Some(StatsSortKind::Age),
            "name" => Some(StatsSortKind::Name),
            "findings" | "befunde" => Some(StatsSortKind::Findings),
            _ => None,
        }
    }
}

/// Fehler von clap im Format `error[usage]: …` mit `hint:` (§15.6); Hilfe und Version normal.
type Globals = Vec<(String, Option<String>)>;

fn parse_cli() -> Result<(Cli, Globals), ExitCode> {
    let matches = match Cli::command().try_get_matches() {
        Ok(m) => m,
        Err(e) => return Err(clap_error(e)),
    };
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(c) => c,
        Err(e) => return Err(clap_error(e)),
    };
    // Globale Schalter, die auf der Kommandozeile standen, für `more:`-Zeilen.
    let sub = matches.subcommand().map(|(_, m)| m);
    let from_cli = |id: &str| {
        let src = |m: &ArgMatches| m.try_get_raw(id).ok().flatten().is_some() && m.value_source(id) == Some(ValueSource::CommandLine);
        src(&matches) || sub.is_some_and(src)
    };
    let mut global = Vec::new();
    if from_cli("vault")
        && let Some(v) = &cli.g.vault
    {
        global.push(("--vault".to_string(), Some(v.display().to_string())));
    }
    if from_cli("index")
        && let Some(v) = &cli.g.index
    {
        global.push(("--index".to_string(), Some(v.display().to_string())));
    }
    if from_cli("read_only") && cli.g.read_only {
        global.push(("--read-only".to_string(), None));
    }
    if from_cli("no_sync") && cli.g.no_sync {
        global.push(("--no-sync".to_string(), None));
    }
    Ok((cli, global))
}

fn clap_error(e: clap::Error) -> ExitCode {
    use clap::error::ErrorKind;
    match e.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
            let _ = e.print();
            return ExitCode::from(exit::OK as u8);
        }
        _ => {}
    }
    let text = e.render().to_string();
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("falscher Aufruf");
    let first = first.trim().strip_prefix("error:").unwrap_or(first).trim();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let sub = args.iter().find(|a| !a.starts_with('-')).cloned();
    let leading_dash = args.iter().any(|a| a.starts_with('-') && a.len() > 1 && !a.starts_with("--"))
        || matches!(e.kind(), ErrorKind::UnknownArgument);
    let hint = if sub.as_deref() == Some("search") && leading_dash && e.kind() == ErrorKind::UnknownArgument {
        "Suchbegriffe mit führendem `-` nach `--` angeben: wb search -- -begriff".to_string()
    } else if let Some(tip) = text.lines().find_map(|l| l.trim().strip_prefix("tip:")) {
        tip.trim().to_string()
    } else {
        match &sub {
            Some(s) if Cli::command().find_subcommand(s).is_some() => format!("wb {s} --help"),
            _ => "wb --help".to_string(),
        }
    };
    let mut se = std::io::stderr().lock();
    let _ = writeln!(se, "error[usage]: {}", fmt::clean(first));
    let _ = writeln!(se, "hint: {}", fmt::clean(&hint));
    ExitCode::from(exit::USAGE as u8)
}

fn main() -> ExitCode {
    let (cli, global) = match parse_cli() {
        Ok(x) => x,
        Err(code) => return code,
    };
    let mode = if cli.g.json {
        Mode::Json
    } else if cli.g.human {
        Mode::Human
    } else if let Some(fmt_s) = &cli.g.format {
        match Mode::parse_format(fmt_s) {
            Ok(m) => m,
            Err(e) => {
                report_error(&e);
                return ExitCode::from(e.exit_code() as u8);
            }
        }
    } else {
        Mode::Agent
    };
    let color = mode == Mode::Human && {
        use std::io::IsTerminal;
        std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
    };
    let ctx = fmt::Ctx { mode, color, global };
    let mut out = Vec::<u8>::new();
    let code = match run(&cli, &ctx, &mut out) {
        Ok(c) => c,
        Err(e) => {
            let _ = std::io::stdout().write_all(&out);
            report_error(&e);
            return ExitCode::from(e.exit_code() as u8);
        }
    };
    let mut so = std::io::stdout().lock();
    let _ = so.write_all(&out);
    let _ = so.flush();
    ExitCode::from(code as u8)
}

fn report_error(e: &Error) {
    let mut se = std::io::stderr().lock();
    let _ = writeln!(se, "error[{}]: {}", e.code(), fmt::clean(&e.to_string()));
    let hint = e.hint().unwrap_or_else(|| "wb --help".to_string());
    let _ = writeln!(se, "hint: {}", fmt::clean(&hint));
}

struct Config {
    vault: Option<PathBuf>,
    index: Option<PathBuf>,
    read_only: bool,
}

/// `%APPDATA%\wb\config.toml`: nur `schlüssel = "wert"`-Zeilen (vault, index, read_only).
fn user_config() -> Option<Config> {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    let text = std::fs::read_to_string(base.join("wb").join("config.toml")).ok()?;
    let mut c = Config { vault: None, index: None, read_only: false };
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim().trim_matches('"').trim_matches('\'');
        match k.trim() {
            "vault" => c.vault = Some(PathBuf::from(v)),
            "index" => c.index = Some(PathBuf::from(v)),
            "read_only" => c.read_only = v == "true",
            _ => {}
        }
    }
    Some(c)
}

fn open_vault(g: &Global, create: bool, discard_broken: bool, allow_no_sync: bool) -> Result<Vault, Error> {
    let cfg = user_config();
    let (root, index, ro) = if let Some(v) = &g.vault {
        (v.clone(), g.index.clone(), g.read_only)
    } else if let Some(c) = cfg.as_ref().filter(|c| c.vault.is_some()) {
        (c.vault.clone().unwrap(), g.index.clone().or(c.index.clone()), g.read_only || c.read_only)
    } else {
        let mut dir = std::env::current_dir().map_err(|e| Error::Io { path: ".".into(), source: e })?;
        loop {
            if dir.join(".wb").is_dir() {
                break (dir, g.index.clone(), g.read_only);
            }
            if !dir.pop() {
                return Err(Error::Vault {
                    message: "kein Vault gefunden".into(),
                    hint: Some("--vault <Ordner> oder WB_VAULT setzen, oder im Vault `wb sync --init` ausführen".into()),
                });
            }
        }
    };
    let mut o = OpenOptions::new(root)
        .read_only(ro)
        .no_sync(allow_no_sync && g.no_sync)
        .create_index(create)
        .discard_broken(discard_broken);
    if let Some(i) = index {
        o = o.index_dir(i);
    }
    Vault::open(o)
}

#[cfg(feature = "ui")]
fn ui(v: &Vault, ascii: bool) -> Result<i32, Error> {
    use std::io::IsTerminal;
    if !std::io::stdout().is_terminal() {
        return Err(Error::Usage {
            message: "`wb ui` braucht ein Terminal".into(),
            hint: Some("für Agenten und Pipes `wb context`, `wb search` oder `wb check`".into()),
        });
    }
    wb_tui::run_vault_with(v, ascii).map_err(|e| Error::Io { path: v.root().to_path_buf(), source: e })?;
    Ok(exit::OK)
}

/// `wb stats`: Bs statische Übersicht; Farbe nur mit `--human` am Terminal ohne `NO_COLOR`,
/// `--json` / `--format` liefert kompakte Projektliste. Die Breite klemmt `wb_tui::stats` (§16.4).
fn stats(out: &mut Vec<u8>, ctx: &fmt::Ctx, v: &Vault, a: &StatsArgs) -> Result<i32, Error> {
    if a.limit == Some(0) {
        return Err(Error::Usage {
            message: "--limit muss mindestens 1 sein".into(),
            hint: Some(format!("--limit {STATS_LIMIT} (Standard) oder --all")),
        });
    }
    let sort_kind = match &a.sort {
        None => None,
        Some(s) => Some(StatsSortKind::parse(s).ok_or_else(|| Error::Usage {
            message: format!("unbekannte Sortierung: {s}"),
            hint: Some("activity | size | tokens | notes | age | name | findings".into()),
        })?),
    };
    let status_kind = match &a.status {
        None => None,
        Some(s) => Some(wb_core::NoteStatus::parse(s).ok_or_else(|| Error::Usage {
            message: format!("unbekannter status: {s}"),
            hint: Some("active | paused | done | superseded".into()),
        })?),
    };
    let resolved_project = match &a.project {
        None => None,
        Some(p) => Some(v.resolve_project(p)?),
    };
    if matches!(ctx.mode, Mode::Json | Mode::JsonUtf8 | Mode::Jsonl | Mode::Paths) {
        return fmt::stats(out, ctx, v, a, sort_kind, status_kind, resolved_project.as_deref());
    }
    stats_text(out, ctx.mode, v, a, sort_kind.unwrap_or_default(), status_kind, resolved_project.as_deref())
}

#[cfg(feature = "ui")]
struct SingleProjectSource<'a, S: wb_tui::DataSource> {
    inner: &'a S,
    project: &'a str,
}

#[cfg(feature = "ui")]
impl<S: wb_tui::DataSource> wb_tui::DataSource for SingleProjectSource<'_, S> {
    fn today(&self) -> wb_tui::model::Date {
        self.inner.today()
    }
    fn label(&self) -> String {
        self.inner.label()
    }
    fn projects(&self) -> Vec<wb_tui::model::ProjectInfo> {
        self.inner.projects().into_iter().filter(|p| p.name.eq_ignore_ascii_case(self.project)).collect()
    }
    fn notes(&self, project: &str) -> Vec<wb_tui::model::NoteInfo> {
        self.inner.notes(project)
    }
    fn note(&self, path: &str) -> Option<wb_tui::model::NoteDoc> {
        self.inner.note(path)
    }
    fn search(&self, query: &str, limit: usize) -> Vec<wb_tui::model::SearchHit> {
        self.inner.search(query, limit)
    }
    fn links(&self, path: &str) -> wb_tui::model::NoteLinks {
        self.inner.links(path)
    }
    fn activity(&self, days: u32) -> Vec<u16> {
        self.inner.activity(days)
    }
    fn project_edges(&self) -> Vec<wb_tui::model::ProjectEdge> {
        self.inner.project_edges()
    }
    fn sources(&self) -> u32 {
        self.inner.sources()
    }
    fn refresh(&self) {
        self.inner.refresh()
    }
    fn file_path(&self, path: &str) -> Option<PathBuf> {
        self.inner.file_path(path)
    }
    fn findings_list(&self) -> Vec<wb_tui::model::FindingRow> {
        self.inner.findings_list()
    }
    fn journal_entries(&self) -> Vec<wb_tui::model::JournalRow> {
        self.inner.journal_entries()
    }
    fn resolve_note(&self, raw: &str) -> Option<(String, Option<String>)> {
        self.inner.resolve_note(raw)
    }
    fn has_extended_views(&self) -> bool {
        self.inner.has_extended_views()
    }
}

#[cfg(feature = "ui")]
fn stats_text(
    out: &mut Vec<u8>,
    mode: Mode,
    v: &Vault,
    a: &StatsArgs,
    sort_kind: StatsSortKind,
    status_kind: Option<wb_core::NoteStatus>,
    resolved_project: Option<&str>,
) -> Result<i32, Error> {
    use std::io::IsTerminal;
    // Agent-Format bleibt ohne Farbe; `render_stats_with_options` beachtet zusätzlich `NO_COLOR` (§16.7).
    let tty = mode == Mode::Human && std::io::stdout().is_terminal();
    let sort = match sort_kind {
        StatsSortKind::Activity => wb_tui::StatsSort::Activity,
        StatsSortKind::Size => wb_tui::StatsSort::Size,
        StatsSortKind::Tokens => wb_tui::StatsSort::Tokens,
        StatsSortKind::Notes => wb_tui::StatsSort::Notes,
        StatsSortKind::Age => wb_tui::StatsSort::Age,
        StatsSortKind::Name => wb_tui::StatsSort::Name,
        StatsSortKind::Findings => wb_tui::StatsSort::Findings,
    };
    let opts = wb_tui::StatsOptions {
        limit: if a.all { None } else { Some(a.limit.unwrap_or(STATS_LIMIT)) },
        all: a.all,
        sort,
        status: status_kind.map(|s| s.as_str().to_string()),
        findings_only: a.findings_only,
    };
    let core_src = wb_tui::core_source::CoreSource::new(v);
    let mut s = match resolved_project {
        Some(proj) => {
            let filtered = SingleProjectSource { inner: &core_src, project: proj };
            wb_tui::stats::render_stats_with_options(&filtered, a.width, a.ascii, tty, &opts)
        }
        None => wb_tui::stats::render_stats_with_options(&core_src, a.width, a.ascii, tty, &opts),
    };
    if !s.ends_with('\n') {
        s.push('\n');
    }
    out.extend_from_slice(s.as_bytes());
    Ok(exit::OK)
}

#[cfg(not(feature = "ui"))]
fn stats_text(
    _: &mut Vec<u8>,
    _: Mode,
    _: &Vault,
    _: &StatsArgs,
    _: StatsSortKind,
    _: Option<wb_core::NoteStatus>,
    _: Option<&str>,
) -> Result<i32, Error> {
    Err(Error::Usage { message: "`wb stats` ist in diesem Build nicht enthalten".into(), hint: Some("mit dem Feature `ui` bauen".into()) })
}

#[cfg(not(feature = "ui"))]
fn ui(_: &Vault, _: bool) -> Result<i32, Error> {
    Err(Error::Usage { message: "`wb ui` ist in diesem Build nicht enthalten".into(), hint: Some("mit dem Feature `ui` bauen".into()) })
}

fn timing(g: &Global, what: &str, t: Instant) {
    if g.timing {
        eprintln!("timing {what} {:.1}ms", t.elapsed().as_secs_f64() * 1000.0);
    }
}

fn run(cli: &Cli, ctx: &fmt::Ctx, out: &mut Vec<u8>) -> Result<i32, Error> {
    let g = &cli.g;
    let mode = ctx.mode;
    if matches!(cli.cmd, Cmd::Ui { .. }) && (g.json || g.human || g.format.is_some()) {
        let flag = if g.json { "--json" } else if g.human { "--human" } else { "--format" };
        return Err(Error::Usage {
            message: format!("`wb ui` kennt kein {flag}"),
            hint: Some("`wb ui` ist interaktiv; für JSON `wb stats --json`, Text `wb stats`".into()),
        });
    }
    if matches!(cli.cmd, Cmd::Mcp) && (g.json || g.human || g.format.is_some()) {
        let flag = if g.json { "--json" } else if g.human { "--human" } else { "--format" };
        return Err(Error::Usage {
            message: format!("`wb mcp` kennt kein {flag}"),
            hint: Some("`wb mcp` spricht JSON-RPC 2.0 (MCP) über stdin/stdout; Format je Tool-Aufruf über das Feld `format` wählen".into()),
        });
    }
    let t0 = Instant::now();
    let init = matches!(cli.cmd, Cmd::Sync { init: true, .. });
    let full = matches!(cli.cmd, Cmd::Sync { full: true, .. });
    let allow_no_sync = !matches!(cli.cmd, Cmd::Sync { .. });
    let v = open_vault(g, init, full, allow_no_sync)?;
    timing(g, "open", t0);
    let writes = matches!(cli.cmd, Cmd::New(_) | Cmd::Log(_) | Cmd::Mv(_) | Cmd::Flag(_) | Cmd::Patch(_))
        || matches!(&cli.cmd, Cmd::Fm(a) if a.is_write());
    // Hängt ein unterbrochenes `wb mv`, laufen Lesebefehle weiter und sagen es (§19.1);
    // Schreibbefehle verweigern mit einem Fehler, der Datei und heilenden Befehl nennt.
    if let Some(p) = v.pending_problem()
        && !writes
    {
        eprintln!("note: {p}");
    }
    if matches!(cli.cmd, Cmd::Mcp) {
        return mcp::serve(&v, g.no_sync, &ctx.global);
    }
    if let Cmd::Ui { ascii } = cli.cmd {
        if !g.no_sync {
            v.sync()?;
        }
        return ui(&v, ascii);
    }
    if let Cmd::Sync { full, .. } = cli.cmd {
        let t = Instant::now();
        let r = if full { v.rebuild()? } else { v.sync()? };
        timing(g, "sync", t);
        fmt::sync(out, mode, &r);
        for (p, e) in &r.errors {
            eprintln!("warn: {p}: {e}");
        }
        return Ok(exit::OK);
    }
    if !g.no_sync && !writes {
        let t = Instant::now();
        let r = v.sync()?;
        timing(g, "autosync", t);
        if g.timing {
            eprintln!("timing autosync-report added={} changed={} removed={} touched={}", r.added, r.changed, r.removed, r.touched);
        }
    }
    let t = Instant::now();
    // Lesebefehle sehen von der ersten Abfrage bis zur fertigen Ausgabe einen Indexstand (§15.1).
    let _view = if writes { None } else { Some(v.read_view()?) };
    let code = match &cli.cmd {
        Cmd::Search(a) => fmt::search(out, ctx, &v, a)?,
        Cmd::Read(a) => fmt::read(out, ctx, &v, a)?,
        Cmd::Context(a) => fmt::context(out, ctx, &v, a)?,
        Cmd::Handoff(a) => fmt::handoff(out, ctx, &v, a)?,
        Cmd::Check(a) => fmt::check(out, ctx, &v, a)?,
        Cmd::Links(a) => emit(out, fmt::links(ctx, &v, a)?),
        Cmd::Graph(a) => emit(out, fmt::graph(ctx, &v, a)?),
        Cmd::Related(a) => emit(out, fmt::related(ctx, &v, a)?),
        Cmd::Recent(a) => emit(out, fmt::recent(ctx, &v, a)?),
        Cmd::List(a) => emit(out, fmt::list(ctx, &v, a)?),
        Cmd::Stats(a) => stats(out, ctx, &v, a)?,
        Cmd::New(a) => write::new(out, ctx, &v, a)?,
        Cmd::Log(a) => write::log(out, ctx, &v, a)?,
        Cmd::Mv(a) => write::mv(out, ctx, &v, a)?,
        Cmd::Flag(a) => write::flag(out, ctx, &v, a)?,
        Cmd::Patch(a) => write::patch(out, ctx, &v, a)?,
        Cmd::Fm(a) => write::fm(out, ctx, &v, a)?,
        Cmd::Sync { .. } | Cmd::Ui { .. } | Cmd::Mcp => unreachable!(),
    };
    timing(g, "command", t);
    timing(g, "total", t0);
    Ok(code)
}

fn emit(out: &mut Vec<u8>, (text, code): (String, i32)) -> i32 {
    out.extend_from_slice(text.as_bytes());
    code
}
