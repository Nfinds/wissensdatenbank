//! Ende-zu-Ende- und Sicherheitstests für den nativen Stdio-MCP-Server (`wb mcp`, UPG-04).

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

const READ_TOOL_NAMES: &[&str] = &[
    "wb_context",
    "wb_search",
    "wb_read",
    "wb_links",
    "wb_graph",
    "wb_related",
    "wb_recent",
    "wb_list",
    "wb_check",
    "wb_handoff",
];

const WRITE_TOOL_NAMES: &[&str] = &[
    "wb_new",
    "wb_log",
    "wb_flag",
    "wb_patch",
    "wb_fm",
    "wb_mv",
];

struct Fixture {
    tmp: tempfile::TempDir,
    vault: PathBuf,
    index: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path().join("vault");
        let index = tmp.path().join("index");
        let fx = Fixture { tmp, vault, index };
        fx.write(
            "Projects/Demo/00 Overview.md",
            "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-10\npaths: [\"C:/Arbeit/Demo\"]\n---\n# Demo\n\n## Stand\n\nDer Prüfstand läuft stabil.\n\n## Offene Punkte\n\n- Messung wiederholen\n\n## Themen\n\n- [[Messung|Messreihe am Prüfstand]]\n- [[Architektur|Aufbau des Systems]]\n- [[C# Grundlagen|Sprachnotizen]]\n",
        );
        fx.write(
            "Projects/Demo/Messung.md",
            "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-10\ntags: [labor, test]\n---\n# Messung\n\n## Stand\n\nDie Größe der Messreihe wächst. Siehe [[Architektur]].\n\n## Belege\n\n- Lauf 1 ok.\n",
        );
        fx.write(
            "Projects/Demo/Architektur.md",
            "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-10\ntags: [labor]\n---\n# Architektur\n\n## Stand\n\nModularer Aufbau für den Prüfstand.\n",
        );
        fx.write(
            "Projects/Demo/C# Grundlagen.md",
            "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-10\n---\n# C# Grundlagen\n\n## Tipps\n\nNutze Records.\n",
        );
        fx.write(
            "Projects/Pausiert/00 Overview.md",
            "---\ntype: overview\nstatus: paused\nchecked_on: 2026-12-01\n---\n# Pausiert\n\n## Stand\n\nRuht.\n",
        );
        fx.write(
            "Projects/Fertig/00 Overview.md",
            "---\ntype: overview\nstatus: done\nchecked_on: 2026-12-01\n---\n# Fertig\n\n## Stand\n\nAbgeschlossen.\n",
        );
        fx.write(
            "Journal/2026-12.md",
            "- 2026-12-12 [[Projects/Demo/Messung]] Lauf 1 dokumentiert\n",
        );
        // Datei außerhalb des Vaults als reales Traversal-Ziel
        fs::write(fx.tmp.path().join("outside.md"), "TOP_SECRET_OUTSIDE_VAULT\n").unwrap();
        fx
    }

    fn write(&self, rel: &str, content: &str) {
        let p = self.vault.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    fn wb(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_wb"))
            .args(args)
            .env("WB_VAULT", &self.vault)
            .env("WB_INDEX", &self.index)
            .env("WB_TODAY", "2026-12-15")
            .env_remove("WB_READONLY")
            .env_remove("WB_NO_SYNC")
            .output()
            .expect("wb ausführen")
    }
}

struct McpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<String>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<String>>,
}

impl McpClient {
    fn spawn(vault: &Path, index: Option<&Path>, extra_args: &[&str]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wb"));
        cmd.arg("--vault").arg(vault);
        if let Some(idx) = index {
            cmd.arg("--index").arg(idx);
        }
        cmd.args(extra_args);
        cmd.arg("mcp");
        cmd.env("WB_TODAY", "2026-12-15")
            .env_remove("WB_VAULT")
            .env_remove("WB_INDEX")
            .env_remove("WB_READONLY")
            .env_remove("WB_NO_SYNC")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("wb mcp starten");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        let (tx, rx) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let _ = tx.send(line.clone());
                    }
                }
            }
        });
        let stderr_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut all = String::new();
            let _ = std::io::Read::read_to_string(&mut reader, &mut all);
            all
        });

        McpClient {
            child,
            stdin: Some(stdin),
            rx,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
        }
    }

    fn send_raw(&mut self, raw: &str) {
        let stdin = self.stdin.as_mut().expect("stdin offen");
        stdin.write_all(raw.as_bytes()).expect("stdin schreiben");
        stdin.flush().expect("stdin flushen");
    }

    fn send_json(&mut self, msg: &Value) {
        let mut line = serde_json::to_string(msg).unwrap();
        line.push('\n');
        self.send_raw(&line);
    }

    fn send_json_crlf(&mut self, msg: &Value) {
        let mut line = serde_json::to_string(msg).unwrap();
        line.push_str("\r\n");
        self.send_raw(&line);
    }

    fn recv_line(&self, timeout: Duration) -> Result<String, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    fn recv_json(&self) -> Value {
        let raw = self.recv_line(Duration::from_secs(10)).expect("Antwort von wb mcp erwartet");
        assert!(raw.ends_with('\n'), "Antwort muss mit LF enden: {raw:?}");
        let trimmed = raw.trim_end_matches('\n');
        assert!(!trimmed.contains('\n') && !trimmed.contains('\r'), "einzeiliges JSON erwartet: {raw:?}");
        serde_json::from_str(trimmed).unwrap_or_else(|e| panic!("ungültiges JSON-RPC auf stdout: {e}\n{raw}"))
    }

    fn request(&mut self, id: i64, method: &str, params: Value) -> Value {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        self.recv_json()
    }

    fn call_tool(&mut self, id: i64, name: &str, arguments: Value) -> Value {
        self.request(id, "tools/call", json!({ "name": name, "arguments": arguments }))
    }

    fn initialize(&mut self, version: &str) -> Value {
        let resp = self.request(
            1,
            "initialize",
            json!({
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": { "name": "wb-mcp-test", "version": "1.0" },
            }),
        );
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        }));
        resp
    }

    fn close(mut self) -> (i32, String) {
        drop(self.stdin.take());
        let status = self.child.wait().expect("wb mcp warten");
        if let Some(t) = self.stdout_thread.take() {
            let _ = t.join();
        }
        let stderr = self
            .stderr_thread
            .take()
            .and_then(|t| t.join().ok())
            .unwrap_or_default();
        (status.code().unwrap_or(-1), stderr)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn snapshot_tree(root: &Path) -> BTreeMap<String, (Vec<u8>, Option<SystemTime>)> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, (Vec<u8>, Option<SystemTime>)>) {
        if let Ok(rd) = fs::read_dir(dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    walk(base, &p, out);
                } else {
                    let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
                    let bytes = fs::read(&p).unwrap_or_default();
                    let mtime = fs::metadata(&p).ok().and_then(|m| m.modified().ok());
                    out.insert(rel, (bytes, mtime));
                }
            }
        }
    }
    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

#[test]
fn mcp_lifecycle_tools_batch_read_live_sync_and_resources() {
    let fx = Fixture::new();
    let mut mcp = McpClient::spawn(&fx.vault, Some(&fx.index), &[]);

    // 1. initialize über CRLF
    mcp.send_json_crlf(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "0.1" },
        }
    }));
    let init = mcp.recv_json();
    assert_eq!(init["jsonrpc"], "2.0");
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(init["result"]["capabilities"], json!({ "tools": {}, "resources": {} }));
    assert_eq!(init["result"]["serverInfo"]["name"], "wb");
    assert!(init["result"]["serverInfo"]["version"].as_str().is_some_and(|v| !v.is_empty()));

    // 2. notifications/initialized -> NULL stdout-Ausgabe!
    mcp.send_json_crlf(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized",
    }));
    assert!(
        matches!(mcp.recv_line(Duration::from_millis(150)), Err(RecvTimeoutError::Timeout)),
        "notifications/initialized darf NICHTS auf stdout ausgeben"
    );

    // 3. ping -> direkt nächste Antwort mit id 2
    let ping = mcp.request(2, "ping", json!({}));
    assert_eq!(ping["id"], 2);
    assert_eq!(ping["result"], json!({}));

    // 4. tools/list -> alle 16 Tools samt Schemata und MCP-Annotations
    let list_resp = mcp.request(3, "tools/list", json!({}));
    let tools = list_resp["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for &r in READ_TOOL_NAMES {
        assert!(names.contains(&r), "Lesetool fehlt: {r}");
    }
    for &w in WRITE_TOOL_NAMES {
        assert!(names.contains(&w), "Schreibtool fehlt: {w}");
    }
    assert_eq!(tools.len(), READ_TOOL_NAMES.len() + WRITE_TOOL_NAMES.len());
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert!(tool["description"].as_str().is_some_and(|d| !d.is_empty()), "{name}");
        assert_eq!(tool["inputSchema"]["type"], "object", "{name}");
        assert!(tool["inputSchema"]["properties"].is_object(), "{name}");
        let ann = &tool["annotations"];
        assert_eq!(ann["openWorldHint"], false, "{name}");
        assert!(ann["idempotentHint"].is_boolean(), "{name}");
        assert!(ann["destructiveHint"].is_boolean(), "{name}");
        let expect_ro = READ_TOOL_NAMES.contains(&name);
        assert_eq!(ann["readOnlyHint"], expect_ro, "{name}");
    }

    // 5. wb_search (Agent-Text + JSON-Format mit Budget)
    let sr = mcp.call_tool(4, "wb_search", json!({ "query": "Prüfstand Größe", "budget": 500 }));
    assert_eq!(sr["result"]["isError"], false);
    let sr_text = sr["result"]["content"][0]["text"].as_str().unwrap();
    assert!(sr_text.contains("Projects/Demo/Messung"), "{sr_text}");

    let sr_json = mcp.call_tool(5, "wb_search", json!({ "query": "Messreihe", "format": "json", "budget": 600 }));
    assert_eq!(sr_json["result"]["isError"], false);
    let parsed_sr: Value = serde_json::from_str(sr_json["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(parsed_sr["total"].as_u64().unwrap() >= 1, "{parsed_sr}");
    assert_eq!(parsed_sr["hits"][0]["address"], "Projects/Demo/Messung#Stand");

    // 6. Batch wb_read (mehrere Adressen + Komma-Abschnitte + JSON)
    let br = mcp.call_tool(
        6,
        "wb_read",
        json!({
            "addresses": ["Projects/Demo/Messung#Stand,Belege", "Projects/Demo/00 Overview#Stand"],
            "budget": 1200,
        }),
    );
    assert_eq!(br["result"]["isError"], false);
    let br_text = br["result"]["content"][0]["text"].as_str().unwrap();
    assert!(br_text.contains("Die Größe der Messreihe wächst"), "{br_text}");
    assert!(br_text.contains("Lauf 1 ok."), "{br_text}");
    assert!(br_text.contains("Der Prüfstand läuft stabil."), "{br_text}");

    // 7. Externe Dateimodifikation auf Platte -> In-Process Auto-Sync sieht Änderung sofort!
    fx.write(
        "Projects/Demo/Messung.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-14\ntags: [labor, test]\n---\n# Messung\n\n## Stand\n\nXylophonLiveUpdate99 wurde extern auf Platte geschrieben.\n\n## Belege\n\n- Lauf 2 erfolgreich.\n",
    );
    fx.write(
        "Projects/Demo/ExternNeu.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-14\n---\n# ExternNeu\n\n## Stand\n\nQuasarFrisch77 existiert jetzt im Vault.\n",
    );

    let live_read = mcp.call_tool(7, "wb_read", json!({ "addresses": ["Projects/Demo/Messung#Stand"] }));
    assert_eq!(live_read["result"]["isError"], false);
    assert!(
        live_read["result"]["content"][0]["text"].as_str().unwrap().contains("XylophonLiveUpdate99"),
        "{live_read}"
    );

    let live_search = mcp.call_tool(8, "wb_search", json!({ "query": "XylophonLiveUpdate99" }));
    assert_eq!(live_search["result"]["isError"], false);
    assert!(
        live_search["result"]["content"][0]["text"].as_str().unwrap().contains("Projects/Demo/Messung"),
        "{live_search}"
    );

    let live_new = mcp.call_tool(9, "wb_search", json!({ "query": "QuasarFrisch77" }));
    assert_eq!(live_new["result"]["isError"], false);
    assert!(
        live_new["result"]["content"][0]["text"].as_str().unwrap().contains("Projects/Demo/ExternNeu"),
        "{live_new}"
    );

    // 8. resources/list -> nur aktive Projektübersichten (`status: active`)
    let res_list = mcp.request(10, "resources/list", json!({}));
    let resources = res_list["result"]["resources"].as_array().expect("resources array");
    assert_eq!(resources.len(), 1, "nur aktive Projekte: {resources:?}");
    assert_eq!(resources[0]["uri"], "wb://Projects/Demo/00 Overview.md");
    assert_eq!(resources[0]["mimeType"], "text/markdown");

    // 9. resources/read (ganze Notiz, Abschnitt, `#` im Dateinamen)
    let res_full = mcp.request(11, "resources/read", json!({ "uri": "wb://Projects/Demo/00 Overview.md" }));
    assert_eq!(res_full["result"]["contents"][0]["uri"], "wb://Projects/Demo/00 Overview.md");
    assert_eq!(res_full["result"]["contents"][0]["mimeType"], "text/markdown");
    assert!(res_full["result"]["contents"][0]["text"].as_str().unwrap().contains("Der Prüfstand läuft stabil."));

    let res_sec = mcp.request(12, "resources/read", json!({ "uri": "wb://Projects/Demo/00 Overview.md#Stand" }));
    let sec_text = res_sec["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(sec_text.contains("## Stand") && sec_text.contains("Der Prüfstand läuft stabil."), "{sec_text}");
    assert!(!sec_text.contains("## Themen"), "nur der angeforderte Abschnitt: {sec_text}");

    let res_hash = mcp.request(13, "resources/read", json!({ "uri": "wb://Projects/Demo/C# Grundlagen.md#Tipps" }));
    assert!(res_hash["result"]["contents"][0]["text"].as_str().unwrap().contains("Nutze Records."));

    let res_pct20 = mcp.request(14, "resources/read", json!({ "uri": "wb://Projects/Demo/00%20Overview.md#Stand" }));
    assert!(res_pct20["result"]["contents"][0]["text"].as_str().unwrap().contains("Der Prüfstand läuft stabil."));

    let templates = mcp.request(15, "resources/templates/list", json!({}));
    assert_eq!(templates["result"]["resourceTemplates"][0]["uriTemplate"], "wb://{path}");

    // String-ID in JSON-RPC 2.0 wird exakt zurückgegeben
    mcp.send_json(&json!({ "jsonrpc": "2.0", "id": "req-str-42", "method": "ping" }));
    let str_ping = mcp.recv_json();
    assert_eq!(str_ping["id"], "req-str-42");
    assert_eq!(str_ping["result"], json!({}));

    // 10. Path-Traversal & ungültige URIs über `fsutil::is_within` abweisen!
    for (idx, bad_uri) in [
        "wb://../outside.md",
        "wb://Projects/../../outside.md",
        "wb://..\\outside.md",
        "wb://%2e%2e/outside.md",
        "wb:///etc/passwd",
        "wb://C:/Windows/win.ini",
        "file:///outside.md",
    ]
    .iter()
    .enumerate()
    {
        let resp = mcp.request(20 + idx as i64, "resources/read", json!({ "uri": bad_uri }));
        assert_eq!(resp["error"]["code"], -32602, "Traversal muss -32602 liefern für {bad_uri}: {resp}");
        assert!(!resp.to_string().contains("TOP_SECRET_OUTSIDE_VAULT"), "Leck bei {bad_uri}");
    }

    // Fehlende Ressource im Vault -> -32002
    let missing = mcp.request(30, "resources/read", json!({ "uri": "wb://Projects/Demo/GibtEsNicht.md" }));
    assert_eq!(missing["error"]["code"], -32002, "{missing}");

    let (code, _stderr) = mcp.close();
    assert_eq!(code, 0);
}

#[test]
fn mcp_read_only_hides_and_blocks_write_tools_without_touching_disk() {
    let fx = Fixture::new();
    // 1. Mit externem Index + `--read-only`
    let before = snapshot_tree(&fx.vault);
    let mut mcp = McpClient::spawn(&fx.vault, Some(&fx.index), &["--read-only"]);
    let _ = mcp.initialize("2025-11-25");

    let list_resp = mcp.request(2, "tools/list", json!({}));
    let names: Vec<&str> = list_resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for &r in READ_TOOL_NAMES {
        assert!(names.contains(&r), "Lesetool fehlt im Read-Only-Modus: {r}");
    }
    for &w in WRITE_TOOL_NAMES {
        assert!(!names.contains(&w), "Schreibtool darf im Read-Only-Modus NICHT gelistet sein: {w}");
    }

    // Alle 6 Schreibtools direkt aufrufen -> isError: true, kein Plattenzugriff
    let calls: Vec<(&str, Value)> = vec![
        ("wb_new", json!({ "title": "Verboten", "project": "Demo", "no_git": true })),
        ("wb_log", json!({ "text": "Verbotener Eintrag", "no_git": true })),
        ("wb_flag", json!({ "note": "Projects/Demo/Messung", "stale": true, "no_git": true })),
        ("wb_patch", json!({ "target": "Projects/Demo/Messung#Stand", "append": true, "text": "x", "no_git": true })),
        ("wb_fm", json!({ "note": "Projects/Demo/Messung", "set": ["status=done"], "no_git": true })),
        ("wb_mv", json!({ "from": "Projects/Demo/Messung", "to": "MessungNeu", "no_git": true })),
    ];
    for (i, (tool, args)) in calls.into_iter().enumerate() {
        let resp = mcp.call_tool(10 + i as i64, tool, args);
        assert!(resp.get("error").is_none(), "{tool} muss CallToolResult mit isError liefern: {resp}");
        assert_eq!(resp["result"]["isError"], true, "{tool}: {resp}");
        let txt = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(txt.contains("error[read-only]"), "{tool}: {txt}");
    }

    // Lesen funktioniert weiter einwandfrei
    let rd = mcp.call_tool(30, "wb_read", json!({ "addresses": ["Projects/Demo/Messung#Stand"] }));
    assert_eq!(rd["result"]["isError"], false, "{rd}");

    let (code, _) = mcp.close();
    assert_eq!(code, 0);
    assert_eq!(snapshot_tree(&fx.vault), before, "Vault darf im Read-Only-Modus nicht berührt werden");

    // 2. `--read-only --no-sync` auf abgeglichenem Vault-Index (<vault>/.wb): kein `-shm`, keine Änderung
    let init_sync = Command::new(env!("CARGO_BIN_EXE_wb"))
        .arg("--vault")
        .arg(&fx.vault)
        .args(["sync", "--init"])
        .output()
        .unwrap();
    assert!(init_sync.status.success(), "{}", String::from_utf8_lossy(&init_sync.stderr));
    // WAL leer checkpointen, damit immutable open greift
    {
        let conn = rusqlite::Connection::open(fx.vault.join(".wb/index.db")).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    }
    let _ = fs::remove_file(fx.vault.join(".wb/index.db-shm"));
    let vault_before = snapshot_tree(&fx.vault);

    let mut ro_nosync = McpClient::spawn(&fx.vault, None, &["--read-only", "--no-sync"]);
    let _ = ro_nosync.initialize("2025-11-25");
    let sr = ro_nosync.call_tool(2, "wb_search", json!({ "query": "Prüfstand" }));
    assert_eq!(sr["result"]["isError"], false, "{sr}");
    let blocked = ro_nosync.call_tool(3, "wb_patch", json!({ "target": "Projects/Demo/Messung", "append": true, "text": "nope" }));
    assert_eq!(blocked["result"]["isError"], true, "{blocked}");
    let (code2, _) = ro_nosync.close();
    assert_eq!(code2, 0);
    assert!(!fx.vault.join(".wb/index.db-shm").exists(), "kein -shm unter --read-only --no-sync");
    assert_eq!(snapshot_tree(&fx.vault), vault_before, "keine einzige Datei verändert");
}

#[test]
fn mcp_secret_blocker_rejects_api_keys_and_never_echoes_value() {
    let fx = Fixture::new();
    let secret = format!("{}{}", "ghp_", "Zq9xW8vU7tS6rR5qP4oN3mL2kJ1iH0gF9eD8");
    let before = snapshot_tree(&fx.vault);

    let mut mcp = McpClient::spawn(&fx.vault, Some(&fx.index), &[]);
    let _ = mcp.initialize("2025-11-25");

    let cases: Vec<(&str, Value)> = vec![
        ("wb_new", json!({ "title": "SecretNote", "project": "Demo", "body": format!("API={secret}\n"), "no_git": true })),
        ("wb_log", json!({ "text": format!("Leaked token {secret}"), "date": "2026-12-15", "no_git": true })),
        ("wb_patch", json!({ "target": "Projects/Demo/Messung#Stand", "append": true, "text": format!("KEY={secret}"), "no_git": true })),
        ("wb_flag", json!({ "note": "Projects/Demo/Messung", "stale": true, "reason": format!("k={secret}"), "no_git": true })),
        ("wb_fm", json!({ "note": "Projects/Demo/Messung", "set": [format!("token={secret}")], "no_git": true })),
    ];

    for (i, (tool, args)) in cases.into_iter().enumerate() {
        let resp = mcp.call_tool(10 + i as i64, tool, args);
        assert!(resp.get("error").is_none(), "{tool} muss CallToolResult mit isError liefern: {resp}");
        assert_eq!(resp["result"]["isError"], true, "{tool}: {resp}");
        let txt = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(txt.contains("error[secret-suspect]"), "{tool}: {txt}");
        assert!(txt.contains("api-key"), "{tool}: {txt}");
        assert!(!txt.contains(&secret) && !txt.contains("Zq9xW8"), "Geheimnis darf NIE im Output erscheinen: {txt}");
    }

    let (code, stderr) = mcp.close();
    assert_eq!(code, 0);
    assert!(!stderr.contains(&secret) && !stderr.contains("Zq9xW8"), "Geheimnis darf NIE auf stderr erscheinen: {stderr}");
    assert_eq!(snapshot_tree(&fx.vault), before, "keine Datei darf bei Geheimnis-Block geschrieben werden");
}

#[test]
fn mcp_protocol_errors_version_negotiation_and_recovery() {
    let fx = Fixture::new();
    let mut mcp = McpClient::spawn(&fx.vault, Some(&fx.index), &[]);

    // Version 2024-11-05 wird verhandelt
    let init_old = mcp.initialize("2024-11-05");
    assert_eq!(init_old["result"]["protocolVersion"], "2024-11-05");

    // Unbekannte Version fällt auf 2025-11-25 zurück
    let init_future = mcp.request(2, "initialize", json!({ "protocolVersion": "2099-01-01" }));
    assert_eq!(init_future["result"]["protocolVersion"], "2025-11-25");

    // 1. Malformed JSON -> -32700
    mcp.send_raw("{broken json line\n");
    let parse_err = mcp.recv_json();
    assert_eq!(parse_err["error"]["code"], -32700, "{parse_err}");
    assert_eq!(parse_err["id"], Value::Null);

    // 2. Unbekannte Methode -> -32601
    let method_err = mcp.request(3, "unknown/method", json!({}));
    assert_eq!(method_err["id"], 3);
    assert_eq!(method_err["error"]["code"], -32601, "{method_err}");

    // 3. Ungültige Parameter -> -32602
    let no_name = mcp.request(4, "tools/call", json!({}));
    assert_eq!(no_name["error"]["code"], -32602, "{no_name}");

    let unknown_tool = mcp.request(5, "tools/call", json!({ "name": "wb_nonexistent", "arguments": {} }));
    assert_eq!(unknown_tool["error"]["code"], -32602, "{unknown_tool}");

    let bad_arg_type = mcp.request(6, "tools/call", json!({ "name": "wb_read", "arguments": { "addresses": 123 } }));
    assert_eq!(bad_arg_type["error"]["code"], -32602, "{bad_arg_type}");

    let missing_uri = mcp.request(7, "resources/read", json!({}));
    assert_eq!(missing_uri["error"]["code"], -32602, "{missing_uri}");

    // 4. Server bedient Folgeanfragen ohne Unterbrechung weiter!
    let ping = mcp.request(8, "ping", json!({}));
    assert_eq!(ping["id"], 8);
    assert_eq!(ping["result"], json!({}));

    let search = mcp.call_tool(9, "wb_search", json!({ "query": "Prüfstand" }));
    assert_eq!(search["id"], 9);
    assert_eq!(search["result"]["isError"], false, "{search}");
    assert!(search["result"]["content"][0]["text"].as_str().unwrap().contains("Demo"));

    let (code, _) = mcp.close();
    assert_eq!(code, 0);
}

#[test]
fn mcp_cli_rejects_format_flags_with_exit_2() {
    let fx = Fixture::new();
    for args in [
        &["mcp", "--json"][..],
        &["--json", "mcp"],
        &["mcp", "--human"],
        &["mcp", "--format", "json"],
        &["mcp", "--format", "agent"],
    ] {
        let o = fx.wb(args);
        assert_eq!(o.status.code(), Some(2), "{args:?}: stderr={}", String::from_utf8_lossy(&o.stderr));
        assert!(o.stdout.is_empty(), "{args:?}: stdout muss leer sein");
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(err.starts_with("error[usage]:"), "{args:?}: {err}");
        assert!(err.contains("\nhint:"), "{args:?}: {err}");
    }
}

#[test]
fn mcp_idle_does_not_block_concurrent_external_wb_log_or_wal_checkpoint() {
    let fx = Fixture::new();
    let mut mcp = McpClient::spawn(&fx.vault, Some(&fx.index), &[]);
    let _ = mcp.initialize("2025-11-25");

    // Erst lesen, damit Index & SQLite-Verbindung warm und aktiv sind
    let s1 = mcp.call_tool(2, "wb_search", json!({ "query": "Prüfstand" }));
    assert_eq!(s1["result"]["isError"], false);
    let r1 = mcp.call_tool(3, "wb_read", json!({ "addresses": ["Projects/Demo/Messung"] }));
    assert_eq!(r1["result"]["isError"], false);
    let rl = mcp.request(4, "resources/list", json!({}));
    assert!(rl["result"]["resources"].as_array().is_some());

    // `wb mcp` sitzt jetzt im Leerlauf an stdin; `ReadView` MUSS verworfen sein!
    // Externe `wb log`-Prozesse müssen ohne Lock/Busy-Fehler durchlaufen.
    for msg in ["Externer Log Eintrag Alpha", "Externer Log Eintrag Beta"] {
        let o = fx.wb(&["log", "--no-git", "--date", "2026-12-15", "-n", "Projects/Demo/Messung", msg]);
        assert!(
            o.status.success(),
            "externes `wb log` gescheitert während `wb mcp` idle ist: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }

    // Beweis gegen WAL-Checkpoint-Starvation: `PRAGMA wal_checkpoint(TRUNCATE)` darf `busy == 0` melden!
    {
        let conn = rusqlite::Connection::open(fx.index.join("index.db")).unwrap();
        let (busy, _log, _checkpointed): (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        assert_eq!(busy, 0, "idle `wb mcp` darf keinen WAL-Checkpoint blockieren (ReadView nicht verworfen?)");
    }

    // Laufender `wb mcp` sieht die extern geloggten Zeilen sofort beim nächsten Lese-Tool
    let rec = mcp.call_tool(5, "wb_recent", json!({ "journal_only": true, "format": "json" }));
    assert_eq!(rec["result"]["isError"], false, "{rec}");
    let txt = rec["result"]["content"][0]["text"].as_str().unwrap();
    assert!(txt.contains("Externer Log Eintrag Alpha"), "{txt}");
    assert!(txt.contains("Externer Log Eintrag Beta"), "{txt}");

    let (code, _) = mcp.close();
    assert_eq!(code, 0);
}

#[test]
fn mcp_all_read_and_write_tools_end_to_end() {
    let fx = Fixture::new();
    let mut mcp = McpClient::spawn(&fx.vault, Some(&fx.index), &[]);
    let _ = mcp.initialize("2025-11-25");

    // Alle restlichen Lesetools
    let ctx = mcp.call_tool(2, "wb_context", json!({ "project": "Demo", "budget": 1000 }));
    assert_eq!(ctx["result"]["isError"], false, "{ctx}");
    assert!(ctx["result"]["content"][0]["text"].as_str().unwrap().contains("project=Demo"));

    let links = mcp.call_tool(3, "wb_links", json!({ "note": "Projects/Demo/Messung", "format": "json" }));
    assert_eq!(links["result"]["isError"], false, "{links}");
    let _: Value = serde_json::from_str(links["result"]["content"][0]["text"].as_str().unwrap()).unwrap();

    let graph_hubs = mcp.call_tool(4, "wb_graph", json!({ "hubs": true, "project": "Demo" }));
    assert_eq!(graph_hubs["result"]["isError"], false, "{graph_hubs}");

    let graph_path = mcp.call_tool(5, "wb_graph", json!({ "path": ["Projects/Demo/00 Overview", "Projects/Demo/Architektur"] }));
    assert_eq!(graph_path["result"]["isError"], false, "{graph_path}");

    let related = mcp.call_tool(6, "wb_related", json!({ "note": "Projects/Demo/Messung" }));
    assert_eq!(related["result"]["isError"], false, "{related}");

    let list = mcp.call_tool(7, "wb_list", json!({ "project": "Demo", "format": "json" }));
    assert_eq!(list["result"]["isError"], false, "{list}");
    let list_json: Value = serde_json::from_str(list["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert!(list_json["total"].as_u64().unwrap() >= 4);

    let check = mcp.call_tool(8, "wb_check", json!({ "prefix": "Projects/Demo/", "no_age": true, "budget": 300, "format": "json" }));
    assert_eq!(check["result"]["isError"], false, "{check}");
    let _: Value = serde_json::from_str(check["result"]["content"][0]["text"].as_str().unwrap()).unwrap();

    let handoff = mcp.call_tool(9, "wb_handoff", json!({ "project": "Demo", "since": "7d", "budget": 900 }));
    assert_eq!(handoff["result"]["isError"], false, "{handoff}");
    assert!(handoff["result"]["content"][0]["text"].as_str().unwrap().contains("handoff project=Demo"));

    // Alle 6 Schreibtools
    let new_r = mcp.call_tool(
        10,
        "wb_new",
        json!({
            "title": "McpTestNotiz",
            "project": "Demo",
            "body": "## Stand\n\nÜber MCP angelegt.\n",
            "tags": ["mcp"],
            "date": "2026-12-15",
            "no_git": true,
            "format": "json",
        }),
    );
    assert_eq!(new_r["result"]["isError"], false, "{new_r}");
    assert!(fx.vault.join("Projects/Demo/McpTestNotiz.md").exists());

    let log_r = mcp.call_tool(
        11,
        "wb_log",
        json!({
            "text": "MCP Logzeile geschrieben",
            "notes": ["Projects/Demo/McpTestNotiz"],
            "date": "2026-12-15",
            "no_git": true,
        }),
    );
    assert_eq!(log_r["result"]["isError"], false, "{log_r}");

    let patch_r = mcp.call_tool(
        12,
        "wb_patch",
        json!({
            "target": "Projects/Demo/McpTestNotiz#Stand",
            "append": true,
            "text": "Zweite Zeile via wb_patch.",
            "no_git": true,
        }),
    );
    assert_eq!(patch_r["result"]["isError"], false, "{patch_r}");
    assert!(fs::read_to_string(fx.vault.join("Projects/Demo/McpTestNotiz.md")).unwrap().contains("Zweite Zeile via wb_patch."));

    let fm_r = mcp.call_tool(
        13,
        "wb_fm",
        json!({
            "note": "Projects/Demo/McpTestNotiz",
            "set": ["volatility=high"],
            "get": "volatility",
            "no_git": true,
        }),
    );
    assert_eq!(fm_r["result"]["isError"], false, "{fm_r}");
    assert!(fm_r["result"]["content"][0]["text"].as_str().unwrap().contains("high"));

    let flag_r = mcp.call_tool(
        14,
        "wb_flag",
        json!({
            "note": "Projects/Demo/McpTestNotiz",
            "stale": true,
            "reason": "Prüfung offen",
            "date": "2026-12-15",
            "no_git": true,
        }),
    );
    assert_eq!(flag_r["result"]["isError"], false, "{flag_r}");
    assert!(fs::read_to_string(fx.vault.join("Projects/Demo/McpTestNotiz.md")).unwrap().contains("flagged_stale: 2026-12-15"));

    let mv_r = mcp.call_tool(
        15,
        "wb_mv",
        json!({
            "from": "Projects/Demo/McpTestNotiz",
            "to": "McpUmbenannt",
            "no_git": true,
        }),
    );
    assert_eq!(mv_r["result"]["isError"], false, "{mv_r}");
    assert!(!fx.vault.join("Projects/Demo/McpTestNotiz.md").exists());
    assert!(fx.vault.join("Projects/Demo/McpUmbenannt.md").exists());

    // Tool-level Fehler -> isError: true (kein Crash)
    let bad_read = mcp.call_tool(16, "wb_read", json!({ "addresses": ["Projects/Demo/GibtEsNicht"] }));
    assert_eq!(bad_read["result"]["isError"], true, "{bad_read}");
    assert!(bad_read["result"]["content"][0]["text"].as_str().unwrap().contains("error[not-found]"));

    let bad_patch = mcp.call_tool(17, "wb_patch", json!({ "target": "Projects/Demo/Messung", "str_replace": ["only_one"] }));
    assert_eq!(bad_patch["result"]["isError"], true, "{bad_patch}");
    assert!(bad_patch["result"]["content"][0]["text"].as_str().unwrap().contains("error[usage]"));

    let bad_log = mcp.call_tool(18, "wb_log", json!({ "text": "   " }));
    assert_eq!(bad_log["result"]["isError"], true, "{bad_log}");

    let (code, _) = mcp.close();
    assert_eq!(code, 0);
}

#[test]
fn mcp_nosync_readonly_fm_and_utf8_since_no_panic() {
    let fx = Fixture::new();
    assert!(fx.wb(&["sync"]).status.success());
    let mut mcp = McpClient::spawn(&fx.vault, Some(&fx.index), &["--no-sync"]);
    let _ = mcp.initialize("2025-11-25");

    // Externe Änderung auf Platte nach Start von `wb mcp --no-sync`
    fs::write(
        fx.vault.join("Projects/Demo/ExternUnsynced.md"),
        "---\ntype: topic\nstatus: active\n---\n# ExternUnsynced\n\nMcpUnsyncedMarker77.\n",
    )
    .unwrap();
    let m_path = fx.vault.join("Projects/Demo/Messung.md");
    let orig = fs::read_to_string(&m_path).unwrap();
    fs::write(&m_path, orig.replace("status: active", "status: paused")).unwrap();

    // Read-only `wb_fm` über `run_read_scoped`: kein nested-transaction-Crash, respektiert `--no-sync`
    let fm_get = mcp.call_tool(2, "wb_fm", json!({ "note": "Projects/Demo/Messung", "get": "status" }));
    assert_eq!(fm_get["result"]["isError"], false, "{fm_get}");
    assert_eq!(fm_get["result"]["content"][0]["text"].as_str().unwrap().trim(), "paused");

    let fm_all = mcp.call_tool(3, "wb_fm", json!({ "note": "Projects/Demo/Messung" }));
    assert_eq!(fm_all["result"]["isError"], false, "{fm_all}");
    assert!(fm_all["result"]["content"][0]["text"].as_str().unwrap().contains("status: paused"));

    // `--no-sync` wurde eingehalten: ExternUnsynced ist nicht im Index
    let srch = mcp.call_tool(4, "wb_search", json!({ "query": "McpUnsyncedMarker77" }));
    assert_eq!(srch["result"]["isError"], false, "{srch}");
    assert!(srch["result"]["content"][0]["text"].as_str().unwrap().contains("hits=0/0"), "{srch}");

    // Nicht-ASCII `--since` darf den MCP-Server nicht abstürzen lassen
    let bad_recent = mcp.call_tool(5, "wb_recent", json!({ "since": "7ä" }));
    assert_eq!(bad_recent["result"]["isError"], true, "{bad_recent}");
    assert!(bad_recent["result"]["content"][0]["text"].as_str().unwrap().contains("error[usage]"), "{bad_recent}");

    let bad_handoff = mcp.call_tool(6, "wb_handoff", json!({ "project": "Demo", "since": "🔥" }));
    assert_eq!(bad_handoff["result"]["isError"], true, "{bad_handoff}");
    assert!(bad_handoff["result"]["content"][0]["text"].as_str().unwrap().contains("error[usage]"), "{bad_handoff}");

    // Server lebt weiter
    let ping = mcp.request(7, "ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    let (code, _) = mcp.close();
    assert_eq!(code, 0);
}
