//! SQLite-Index (abgeleitet, löschbar): Schema, Öffnen, Sperrverhalten.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, params};

use crate::error::{Error, Result};
use crate::fsutil::{compare_key, is_within};
use crate::vault::{OpenOptions, Vault};

/// Bei Schemaänderung erhöhen: der Index wird dann automatisch neu aufgebaut.
pub(crate) const SCHEMA_VERSION: i64 = 4;
pub(crate) const DB_FILE: &str = "index.db";

pub(crate) struct Db {
    pub conn: Connection,
    #[allow(dead_code)]
    pub path: PathBuf,
    /// Schema war neu oder wurde verworfen → nächster Sync ist ein Vollaufbau.
    pub fresh: std::cell::Cell<bool>,
    /// Unveränderlich und rein lesend geöffnet (`mode=ro&immutable=1` unter `--read-only --no-sync`).
    pub immutable: bool,
    /// Befunde aller Regeln ohne Filter, gültig für den Indexstand + Bezugsdatum im Schlüssel
    /// (`PRAGMA data_version` für fremde Schreiber, `total_changes` für eigene, `today`).
    pub findings: std::cell::RefCell<Option<FindingsCache>>,
}

/// Schlüssel `(data_version, total_changes, today)` und die Befunde zu diesem Stand.
pub(crate) type FindingsCache = ((i64, u64, Option<String>), std::rc::Rc<Vec<crate::model::Finding>>);

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS notes(
  id INTEGER PRIMARY KEY,
  path TEXT NOT NULL UNIQUE,
  path_key TEXT NOT NULL,
  stem_key TEXT NOT NULL,
  fs_path TEXT NOT NULL,
  size INTEGER NOT NULL,
  mtime_ns INTEGER NOT NULL,
  hash BLOB NOT NULL,
  title TEXT NOT NULL,
  ntype TEXT NOT NULL,
  type_raw TEXT,
  project TEXT,
  status TEXT,
  state TEXT,
  checked_on TEXT,
  summary TEXT,
  aliases TEXT NOT NULL,
  paths TEXT NOT NULL,
  inferred_paths TEXT NOT NULL,
  lines INTEGER NOT NULL,
  tokens INTEGER NOT NULL,
  fm_problems TEXT NOT NULL,
  flags TEXT NOT NULL,
  is_journal INTEGER NOT NULL,
  flagged_stale TEXT,
  flagged_reason TEXT,
  superseded_by TEXT,
  volatility TEXT,
  expires_on TEXT,
  pinned INTEGER NOT NULL DEFAULT 0,
  source_url TEXT,
  published_on TEXT,
  project_status TEXT
);
CREATE INDEX IF NOT EXISTS notes_key ON notes(path_key);
CREATE INDEX IF NOT EXISTS notes_stem ON notes(stem_key);
CREATE INDEX IF NOT EXISTS notes_project ON notes(project);
CREATE INDEX IF NOT EXISTS idx_notes_ntype_status ON notes(ntype, status);
CREATE TABLE IF NOT EXISTS note_tags(
  note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
  tag TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_note_tags_tag_note ON note_tags(tag, note_id);
CREATE INDEX IF NOT EXISTS idx_note_tags_note ON note_tags(note_id);
CREATE TABLE IF NOT EXISTS sections(
  id INTEGER PRIMARY KEY,
  note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
  idx INTEGER NOT NULL,
  level INTEGER NOT NULL,
  title TEXT NOT NULL,
  kind TEXT NOT NULL,
  line_start INTEGER NOT NULL,
  line_end INTEGER NOT NULL,
  own_end INTEGER NOT NULL,
  tokens INTEGER NOT NULL,
  own_tokens INTEGER NOT NULL,
  anchor TEXT NOT NULL,
  body TEXT NOT NULL,
  list_items INTEGER NOT NULL,
  parent_id INTEGER,
  breadcrumb TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS sections_note ON sections(note_id);
CREATE INDEX IF NOT EXISTS idx_sections_kind ON sections(kind);
CREATE TABLE IF NOT EXISTS links(
  id INTEGER PRIMARY KEY,
  src INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
  line INTEGER NOT NULL,
  target TEXT NOT NULL,
  heading TEXT,
  alias TEXT,
  dst INTEGER,
  status TEXT NOT NULL,
  candidates TEXT,
  src_section_id INTEGER,
  context TEXT NOT NULL DEFAULT '',
  heading_ok INTEGER NOT NULL DEFAULT 1,
  syntax TEXT NOT NULL DEFAULT 'wiki'
);
CREATE INDEX IF NOT EXISTS links_src ON links(src);
CREATE INDEX IF NOT EXISTS links_dst ON links(dst);
CREATE INDEX IF NOT EXISTS idx_links_status ON links(status);
CREATE TABLE IF NOT EXISTS journal(
  id INTEGER PRIMARY KEY,
  note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
  line INTEGER NOT NULL,
  date TEXT NOT NULL,
  time TEXT,
  project TEXT,
  target TEXT,
  target_key TEXT,
  text TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS journal_date ON journal(date);
CREATE INDEX IF NOT EXISTS journal_project ON journal(project);
CREATE INDEX IF NOT EXISTS idx_journal_target_key ON journal(target_key);
CREATE TABLE IF NOT EXISTS secrets(
  note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
  line INTEGER NOT NULL,
  class TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS secrets_note ON secrets(note_id);
CREATE VIRTUAL TABLE IF NOT EXISTS note_fts USING fts5(title, aliases, path, summary, tags, tokenize = "unicode61 remove_diacritics 0 tokenchars '_'");
CREATE VIRTUAL TABLE IF NOT EXISTS sec_fts USING fts5(breadcrumb, heading, body_exact, body_stems, tokenize = "unicode61 remove_diacritics 0 tokenchars '_'");
CREATE VIRTUAL TABLE IF NOT EXISTS sec_tri USING fts5(text, tokenize = "trigram");
CREATE VIRTUAL TABLE IF NOT EXISTS note_vocab USING fts5vocab(note_fts, 'row');
CREATE VIRTUAL TABLE IF NOT EXISTS sec_vocab USING fts5vocab(sec_fts, 'col');
"#;

const DROP: &str = r#"
DROP TABLE IF EXISTS note_vocab; DROP TABLE IF EXISTS sec_vocab;
DROP TABLE IF EXISTS note_fts; DROP TABLE IF EXISTS sec_fts; DROP TABLE IF EXISTS sec_tri;
DROP TABLE IF EXISTS secrets; DROP TABLE IF EXISTS journal; DROP TABLE IF EXISTS links; DROP TABLE IF EXISTS sections;
DROP TABLE IF EXISTS note_tags; DROP TABLE IF EXISTS notes; DROP TABLE IF EXISTS meta;
"#;

fn db_sidecar(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn open_vault(opts: OpenOptions) -> Result<Vault> {
    let root = std::path::absolute(&opts.root).map_err(|e| Error::io(&opts.root, e))?;
    if !root.is_dir() {
        return Err(Error::Vault {
            message: format!("Vault-Ordner nicht gefunden: {}", root.display()),
            hint: Some("--vault <Ordner>, WB_VAULT oder `vault = \"…\"` in %APPDATA%\\wb\\config.toml".into()),
        });
    }
    let explicit = opts.index_dir.is_some();
    let (index_dir, db_path) = match &opts.index_dir {
        Some(d) => {
            let abs = std::path::absolute(d).map_err(|e| Error::io(d, e))?;
            if !abs.is_dir() && abs.extension().is_some_and(|e| e.eq_ignore_ascii_case("db")) {
                let parent = abs.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
                (parent, abs)
            } else {
                let db = abs.join(DB_FILE);
                (abs, db)
            }
        }
        None => {
            let dir = root.join(".wb");
            let db = dir.join(DB_FILE);
            (dir, db)
        }
    };
    if opts.read_only && (is_within(&index_dir, &root) || is_within(&db_path, &root)) {
        if !opts.no_sync {
            return Err(Error::ReadOnly {
                action: format!("Index im Vault ({})", index_dir.display()),
                hint: Some("--index <Ordner außerhalb des Vaults> angeben".into()),
            });
        }
        // `--read-only --no-sync`: strikt ohne Schreibzugriff (auch kein `-shm`) nur zulässig,
        // wenn `index.db` bereits existiert und `index.db-wal` fehlt oder 0 Bytes hat.
        if !db_path.is_file() {
            return Err(Error::ReadOnly {
                action: format!("Index im Vault ({}) fehlt", index_dir.display()),
                hint: Some("--index <Ordner außerhalb des Vaults> angeben oder vorher beschreibbar `wb sync --init` ausführen".into()),
            });
        }
        let wal_path = db_sidecar(&db_path, "-wal");
        if wal_path.exists() && std::fs::metadata(&wal_path).map(|m| m.len() > 0).unwrap_or(true) {
            return Err(Error::ReadOnly {
                action: format!("Index im Vault ({}) hat ungesicherte WAL-Daten", index_dir.display()),
                hint: Some("--index <Ordner außerhalb des Vaults> angeben oder vorher ohne --read-only `wb sync` ausführen".into()),
            });
        }
        let db = open_db_immutable(&db_path, &root)?;
        return Ok(Vault { root, index_dir, read_only: true, db, pending_problem: None });
    }
    if !index_dir.is_dir() {
        if opts.create_index || explicit {
            std::fs::create_dir_all(&index_dir).map_err(|e| Error::io(&index_dir, e))?;
        } else {
            return Err(Error::index(
                format!("kein Index unter {}", index_dir.display()),
                "`wb sync --init` legt <vault>/.wb an, oder --index <Ordner> angeben",
            ));
        }
    }
    // Unterbrochenes `wb mv` abschließen oder zurücknehmen, bevor jemand den halben Stand liest.
    // Gelingt beides nicht, laufen Lesebefehle weiter und nennen es in einer `note:`-Zeile (§19.1).
    let pending_problem = if opts.read_only { None } else { crate::write::recover_at_open(&root) };
    let db = match open_db(&db_path, &root) {
        Err(Error::Sqlite(e)) if opts.discard_broken && is_broken(&e) => {
            // Beschädigte Indexdatei verwerfen (nur unsere Dateien im Indexordner) und neu anlegen.
            for suffix in ["", "-wal", "-shm"] {
                let f = db_sidecar(&db_path, suffix);
                if f.exists() {
                    std::fs::remove_file(&f).map_err(|e| Error::io(&f, e))?;
                }
            }
            open_db(&db_path, &root)?
        }
        r => r?,
    };
    Ok(Vault { root, index_dir, read_only: opts.read_only, db, pending_problem })
}

fn is_broken(e: &rusqlite::Error) -> bool {
    matches!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::NotADatabase | rusqlite::ErrorCode::DatabaseCorrupt))
}

/// Tabellen, ohne die der Index nicht taugt; fehlt eine, wird das Schema neu angelegt.
const TABLES: [&str; 14] = [
    "meta",
    "notes",
    "note_tags",
    "sections",
    "links",
    "journal",
    "secrets",
    "note_fts",
    "note_fts_data",
    "note_vocab",
    "sec_fts",
    "sec_fts_data",
    "sec_tri",
    "sec_vocab",
];

fn needs_schema_init(conn: &Connection) -> rusqlite::Result<bool> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != SCHEMA_VERSION {
        return Ok(true);
    }
    let n: i64 = conn.query_row(
        &format!("SELECT count(*) FROM sqlite_master WHERE name IN ({})", TABLES.map(|t| format!("'{t}'")).join(",")),
        [],
        |r| r.get(0),
    )?;
    Ok(n != TABLES.len() as i64)
}

fn verify_root(conn: &Connection, root_key: &str, path: &Path) -> Result<()> {
    let stored: Option<String> = conn.query_row("SELECT value FROM meta WHERE key='root'", [], |r| r.get(0)).ok();
    if let Some(s) = stored
        && s != root_key
    {
        return Err(Error::index(
            format!("Index {} gehört zu einem anderen Vault ({s})", path.display()),
            "anderen --index wählen oder den Indexordner löschen",
        ));
    }
    Ok(())
}

fn open_db(path: &Path, root: &Path) -> Result<Db> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(30))?;
    // WAL: Leser blockieren Schreiber nicht; Schreiber warten (busy_timeout) statt zu scheitern.
    // Zwei Prozesse, die eine frische Datei gleichzeitig auf WAL umstellen, halten beide SHARED und
    // wollen EXCLUSIVE; SQLite meldet das als BUSY sofort, ohne busy_timeout. Daher selbst wiederholen.
    let t0 = std::time::Instant::now();
    loop {
        match conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy && t0.elapsed() < Duration::from_secs(30) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            r => {
                r?;
                break;
            }
        }
    }
    conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;")?;
    // Leistungs-Pragmas nur auf normalen/schreibfähigen Verbindungen (auf read-only/immutable überspringen).
    let _ = conn.execute_batch("PRAGMA cache_size=-16000; PRAGMA mmap_size=67108864;");
    let root_key = compare_key(root);
    let fresh;
    if needs_schema_init(&conn)? {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let init_res = (|| -> Result<bool> {
            // Unter der Schreibsperre erneut prüfen (Version UND Tabellenvollständigkeit),
            // damit zwei gleichzeitig startende Prozesse die Datenbank nicht doppelt verwerfen.
            if needs_schema_init(&conn)? {
                conn.execute_batch(DROP)?;
                conn.execute_batch(SCHEMA)?;
                conn.execute("INSERT OR REPLACE INTO meta(key, value) VALUES('root', ?1)", params![root_key])?;
                conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
                Ok(true)
            } else {
                Ok(false)
            }
        })();
        match init_res {
            Ok(f) => {
                conn.execute_batch("COMMIT")?;
                fresh = f;
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
        if !fresh {
            verify_root(&conn, &root_key, path)?;
        }
    } else {
        fresh = false;
        verify_root(&conn, &root_key, path)?;
    }
    Ok(Db { conn, path: path.to_path_buf(), fresh: std::cell::Cell::new(fresh), immutable: false, findings: Default::default() })
}

/// Baut eine SQLite-URI `file:...?mode=ro&immutable=1` für schreibfreie Zugriffe ohne `-shm`.
fn sqlite_ro_immutable_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let (prefix, rest) = if let Some(unc) = raw.strip_prefix("//?/UNC/") {
        ("file://", unc)
    } else if let Some(stripped) = raw.strip_prefix("//?/") {
        if stripped.starts_with('/') { ("file://", stripped) } else { ("file:///", stripped) }
    } else if let Some(unc) = raw.strip_prefix("//") {
        ("file://", unc)
    } else if raw.starts_with('/') {
        ("file://", raw.as_str())
    } else {
        ("file:///", raw.as_str())
    };
    let mut uri = String::with_capacity(prefix.len() + rest.len() + 24);
    uri.push_str(prefix);
    for ch in rest.chars() {
        match ch {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3F"),
            '#' => uri.push_str("%23"),
            ' ' => uri.push_str("%20"),
            _ => uri.push(ch),
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    uri
}

/// Öffnet einen vorhandenen Index rein lesend und unveränderlich (keine Schreib-Pragmas,
/// keine Schema-Änderung, kein `-shm`-Anlegen).
fn open_db_immutable(path: &Path, root: &Path) -> Result<Db> {
    let uri = sqlite_ro_immutable_uri(path);
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    if needs_schema_init(&conn)? {
        return Err(Error::ReadOnly {
            action: format!("Index im Vault ({}) ist veraltet oder unvollständig", path.display()),
            hint: Some("--index <Ordner außerhalb des Vaults> angeben oder vorher ohne --read-only `wb sync --full` ausführen".into()),
        });
    }
    let root_key = compare_key(root);
    verify_root(&conn, &root_key, path)?;
    Ok(Db { conn, path: path.to_path_buf(), fresh: std::cell::Cell::new(false), immutable: true, findings: Default::default() })
}

/// Listen im Index werden mit dem Steuerzeichen U+001F verbunden.
pub(crate) const SEP: char = '\u{1f}';

pub(crate) fn join_list(v: &[String]) -> String {
    v.join(&SEP.to_string())
}

pub(crate) fn split_list(s: &str) -> Vec<String> {
    if s.is_empty() { Vec::new() } else { s.split(SEP).map(str::to_string).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_opens_with_fts5_trigram_vocab() {
        let d = tempfile::tempdir().unwrap();
        let v = open_vault(OpenOptions::new(d.path()).create_index(true)).unwrap();
        v.db.conn.execute("INSERT INTO sec_tri(rowid, text) VALUES (1, 'kartenerzeugung mit gitter')", []).unwrap();
        let n: i64 = v.db.conn.query_row("SELECT count(*) FROM sec_tri WHERE sec_tri MATCH '\"erzeug\"'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        let ver: String = v.db.conn.query_row("SELECT sqlite_version()", [], |r| r.get(0)).unwrap();
        assert!(ver.starts_with('3'));
        let user_ver: i64 = v.db.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(user_ver, SCHEMA_VERSION);
        let cache_size: i64 = v.db.conn.query_row("PRAGMA cache_size", [], |r| r.get(0)).unwrap();
        assert_eq!(cache_size, -16000);
        // Schema v4 Dual-Table FTS5 + sauberes Vokabular prüfen
        v.db.conn
            .execute(
                "INSERT INTO note_fts(rowid, title, aliases, path, summary, tags) VALUES (1, 'csharp_tok quelle', '', 'projects demo', 'providers', 'rust')",
                [],
            )
            .unwrap();
        v.db.conn
            .execute(
                "INSERT INTO sec_fts(rowid, breadcrumb, heading, body_exact, body_stems) VALUES (1, 'csharp_tok', 'quelle', 'providers quelle', 'provid qulle')",
                [],
            )
            .unwrap();
        let clean_terms: Vec<String> = v
            .db
            .conn
            .prepare("SELECT term FROM sec_vocab WHERE col IN ('breadcrumb','heading','body_exact') ORDER BY term")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert!(clean_terms.contains(&"providers".to_string()) && clean_terms.contains(&"quelle".to_string()), "{clean_terms:?}");
        assert!(!clean_terms.contains(&"provid".to_string()) && !clean_terms.contains(&"qulle".to_string()), "{clean_terms:?}");
        let note_terms: Vec<String> = v
            .db
            .conn
            .prepare("SELECT term FROM note_vocab ORDER BY term")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert!(note_terms.contains(&"csharp_tok".to_string()) && note_terms.contains(&"quelle".to_string()), "{note_terms:?}");
        // Schema v3/v4 Tabellen & Indizes vorhanden
        for idx in ["idx_note_tags_tag_note", "idx_sections_kind", "idx_links_status", "idx_journal_target_key", "idx_notes_ntype_status"] {
            let exists: i64 = v.db.conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='index' AND name=?1", params![idx], |r| r.get(0)).unwrap();
            assert_eq!(exists, 1, "Index {idx} fehlt");
        }
    }

    #[test]
    fn read_only_refuses_index_inside_vault() {
        let d = tempfile::tempdir().unwrap();
        let e = open_vault(OpenOptions::new(d.path()).read_only(true).create_index(true)).err().unwrap();
        assert_eq!(e.code(), "read-only");
        assert_eq!(e.exit_code(), crate::exit::READ_ONLY);
        assert!(!d.path().join(".wb").exists());
        // ohne --init wird <vault>/.wb nicht angelegt
        let e = open_vault(OpenOptions::new(d.path())).err().unwrap();
        assert_eq!(e.code(), "index");
        assert!(!d.path().join(".wb").exists());
    }
}
