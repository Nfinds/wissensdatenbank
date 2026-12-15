//! Integrations- und Kantenfalltests für die Graph-/Entdeckungs-Engine (`UPG-03`, `wb_core::graph`).
//!
//! Prüft `NoteGraph`, `ego_graph`, `shortest_path`, deterministischen `pagerank` samt
//! Cross-Project-Brückenwert, `islands` inkl. isolierter 2-Knoten-Zyklen, `unlinked_mentions`
//! (Aho-Corasick + `pulldown-cmark` + Wikilink-Ausschlüsse + Wortgrenzen) sowie `related_notes`
//! (Top-30-IDF TF-IDF-Kosinus + Bibliographic/Co-Citation-Jaccard + 2-Hop-Nähe).

use std::fs;
use std::path::PathBuf;

use rusqlite::Connection;
use wb_core::graph::{
    DEFAULT_PAGERANK_DAMPING, DEFAULT_PAGERANK_ITERS, EdgeDir, EgoGraph, IslandComponent, LinkDir, NoteGraph,
    RELATED_HOP_WEIGHT, RELATED_LINK_WEIGHT, RELATED_TERM_WEIGHT, RankEntry, RelatedHit, UnlinkedMention,
    ego_graph, islands, note_id_by_path, pagerank, related_notes, shortest_path, unlinked_mentions,
};
use wb_core::{LinkSyntax, NotePath, NoteStatus, NoteType, OpenOptions, Vault};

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

    fn synced_conn(&self) -> (Vault, Connection) {
        let v = Vault::open(OpenOptions::new(&self.vault).index_dir(&self.index)).expect("open");
        v.sync().expect("sync");
        let conn = Connection::open(self.index.join("index.db")).expect("open index.db");
        (v, conn)
    }
}

fn nid(conn: &Connection, rel: &str) -> i64 {
    note_id_by_path(conn, &NotePath::new(rel)).unwrap_or_else(|e| panic!("note_id_by_path({rel}): {e}"))
}

// ---------------- 1. Ego-Graph ----------------

#[test]
fn ego_graph_hops_directions_edge_metadata_and_determinism() {
    let fx = Fx::new();
    fx.write(
        "Projects/Alpha/00 Overview.md",
        "---\ntype: overview\nstatus: active\n---\n# Alpha Overview\n\n## Einstieg\n\nSiehe [[Projects/Alpha/Root|Startknoten]] für Details.\n",
    );
    fx.write(
        "Projects/Alpha/Root.md",
        "---\ntype: topic\nstatus: active\n---\n# Root\n\n## Architektur\n\n### Kern\n\nIntern [[#Architektur]] und extern [[Projects/Alpha/MidB#Gültig|B-Alias]] sowie [[Projects/Alpha/MidA#Fehlt|A-Alias]].\n",
    );
    fx.write(
        "Projects/Alpha/MidA.md",
        "---\ntype: topic\nstatus: paused\nflagged_stale: 2026-12-01\n---\n# MidA\n\n## Stand\n\nWeiter zu [Ziel](./Leaf.md#Details).\n",
    );
    fx.write(
        "Projects/Alpha/MidB.md",
        "---\ntype: topic\nstatus: active\n---\n# MidB\n\n## Gültig\n\nAuch weiter zu [[Projects/Alpha/Leaf]].\n",
    );
    fx.write(
        "Projects/Alpha/Leaf.md",
        "---\ntype: topic\nstatus: done\n---\n# Leaf\n\n## Details\n\nTiefster Knoten zu [[Projects/Alpha/Deep]].\n",
    );
    fx.write(
        "Projects/Alpha/Deep.md",
        "---\ntype: topic\nstatus: active\n---\n# Deep\n\nVier Hops entfernt: [[Projects/Alpha/TooFar]].\n",
    );
    fx.write(
        "Projects/Alpha/TooFar.md",
        "---\ntype: topic\nstatus: active\n---\n# TooFar\n\nErreicht man bei Tiefe 3 nicht.\n",
    );

    let (_v, conn) = fx.synced_conn();
    let root_id = nid(&conn, "Projects/Alpha/Root.md");

    // Out depth 3 (depth 5 muss auf 3 geklemmt werden; TooFar bei Distanz 4 fehlt)
    let ego_out = ego_graph(&conn, root_id, 5, LinkDir::Out).unwrap();
    assert_eq!(ego_out.depth, 3);
    assert_eq!(ego_out.direction, LinkDir::Out);
    assert_eq!(ego_out.root.path.as_str(), "Projects/Alpha/Root.md");

    // Selbstlink `[[#Architektur]]` darf nicht auftauchen.
    assert!(!ego_out.hops.iter().any(|h| h.node.id == root_id));
    assert!(!ego_out.hops.iter().any(|h| h.node.path.as_str() == "Projects/Alpha/TooFar.md"));

    let summary: Vec<_> = ego_out
        .hops
        .iter()
        .map(|h| (h.distance, h.node.path.as_str(), h.direction, h.from.as_str()))
        .collect();
    assert_eq!(
        summary,
        [
            (1, "Projects/Alpha/MidA.md", EdgeDir::Out, "Projects/Alpha/Root.md"),
            (1, "Projects/Alpha/MidB.md", EdgeDir::Out, "Projects/Alpha/Root.md"),
            // Raute: MidA < MidB lexikografisch → Leaf wird deterministisch über MidA entdeckt.
            (2, "Projects/Alpha/Leaf.md", EdgeDir::Out, "Projects/Alpha/MidA.md"),
            (3, "Projects/Alpha/Deep.md", EdgeDir::Out, "Projects/Alpha/Leaf.md"),
        ]
    );

    // Kanten- und Knotenmetadaten exakt prüfen:
    let hop_a = &ego_out.hops[0];
    assert_eq!(hop_a.node.title, "MidA");
    assert_eq!(hop_a.node.project.as_deref(), Some("Alpha"));
    assert_eq!(hop_a.node.status, Some(NoteStatus::Paused));
    assert_eq!(hop_a.node.flagged_stale.as_deref(), Some("2026-12-01"));
    assert_eq!(hop_a.alias.as_deref(), Some("A-Alias"));
    assert_eq!(hop_a.heading.as_deref(), Some("Fehlt"));
    assert!(!hop_a.heading_ok, "fehlende Überschrift muss heading_ok=false sein");
    assert_eq!(hop_a.breadcrumb, "Root > Architektur > Kern");
    assert!(hop_a.context.contains("[[Projects/Alpha/MidA#Fehlt|A-Alias]]"), "context={}", hop_a.context);
    assert_eq!(hop_a.context, hop_a.context.trim());
    assert_eq!(hop_a.syntax, LinkSyntax::Wiki);

    let hop_b = &ego_out.hops[1];
    assert_eq!(hop_b.alias.as_deref(), Some("B-Alias"));
    assert_eq!(hop_b.heading.as_deref(), Some("Gültig"));
    assert!(hop_b.heading_ok, "vorhandene Überschrift muss heading_ok=true sein");

    let hop_leaf = &ego_out.hops[2];
    assert_eq!(hop_leaf.alias.as_deref(), Some("Ziel"));
    assert_eq!(hop_leaf.heading.as_deref(), Some("Details"));
    assert!(hop_leaf.heading_ok);
    assert_eq!(hop_leaf.breadcrumb, "MidA > Stand");
    assert_eq!(hop_leaf.syntax, LinkSyntax::Markdown);

    // In depth 1 (depth 0 wird auf 1 geklemmt): nur 00 Overview.md
    let ego_in = ego_graph(&conn, root_id, 0, LinkDir::In).unwrap();
    assert_eq!(ego_in.depth, 1);
    assert_eq!(ego_in.hops.len(), 1);
    assert_eq!(ego_in.hops[0].node.path.as_str(), "Projects/Alpha/00 Overview.md");
    assert_eq!(ego_in.hops[0].direction, EdgeDir::In);
    assert_eq!(ego_in.hops[0].alias.as_deref(), Some("Startknoten"));
    assert_eq!(ego_in.hops[0].breadcrumb, "Alpha Overview > Einstieg");

    // Both depth 1: Overview (In) + MidA (Out) + MidB (Out)
    let ego_both = ego_graph(&conn, root_id, 1, LinkDir::Both).unwrap();
    let both_paths: Vec<_> = ego_both.hops.iter().map(|h| (h.node.path.as_str(), h.direction)).collect();
    assert_eq!(
        both_paths,
        [
            ("Projects/Alpha/00 Overview.md", EdgeDir::In),
            ("Projects/Alpha/MidA.md", EdgeDir::Out),
            ("Projects/Alpha/MidB.md", EdgeDir::Out),
        ]
    );

    // Unbekannte note_id → NotFound
    let err = ego_graph(&conn, 999_999, 1, LinkDir::Both).unwrap_err();
    assert_eq!(err.code(), "not-found");

    // JSON-Serialisierung rundtripfähig
    let json = serde_json::to_string(&ego_out).unwrap();
    let back: EgoGraph = serde_json::from_str(&json).unwrap();
    assert_eq!(back, ego_out);
}

// ---------------- 2. Shortest Path ----------------

#[test]
fn shortest_path_directed_undirected_tie_break_and_unreachable() {
    let fx = Fx::new();
    fx.write("Projects/P/A.md", "---\ntype: topic\n---\n# A\n\n[[Projects/P/C]] und [[Projects/P/B]].\n");
    fx.write("Projects/P/B.md", "---\ntype: topic\n---\n# B\n\n[[Projects/P/D]].\n");
    fx.write("Projects/P/C.md", "---\ntype: topic\n---\n# C\n\n[[Projects/P/D]].\n");
    fx.write("Projects/P/D.md", "---\ntype: topic\n---\n# D\n\nEnde der Kette.\n");
    fx.write("Projects/P/Reverse.md", "---\ntype: topic\n---\n# Reverse\n\nZeigt zurück auf [[Projects/P/D]].\n");
    fx.write("Projects/P/Lonely.md", "---\ntype: topic\n---\n# Lonely\n\nKeine Links.\n");

    let (_v, conn) = fx.synced_conn();
    let a = nid(&conn, "Projects/P/A.md");
    let d = nid(&conn, "Projects/P/D.md");
    let rev = nid(&conn, "Projects/P/Reverse.md");
    let lonely = nid(&conn, "Projects/P/Lonely.md");

    // Zwei gleich lange Pfade A->B->D und A->C->D → deterministisch A->B->D (B < C)
    let p = shortest_path(&conn, a, d, false).unwrap().expect("path A->D");
    let p_str: Vec<&str> = p.iter().map(|n| n.path.as_str()).collect();
    assert_eq!(p_str, ["Projects/P/A.md", "Projects/P/B.md", "Projects/P/D.md"]);

    // Gerichtet A -> Reverse nicht erreichbar (Reverse zeigt auf D, nicht umgekehrt)
    assert_eq!(shortest_path(&conn, a, rev, false).unwrap(), None);

    // Ungerichtet A <-> Reverse erreichbar über A -> B -> D <- Reverse
    let pu = shortest_path(&conn, a, rev, true).unwrap().expect("undirected A<->Reverse");
    let pu_str: Vec<&str> = pu.iter().map(|n| n.path.as_str()).collect();
    assert_eq!(pu_str, ["Projects/P/A.md", "Projects/P/B.md", "Projects/P/D.md", "Projects/P/Reverse.md"]);

    // Selbstpfad
    let self_p = shortest_path(&conn, a, a, false).unwrap().expect("self path");
    assert_eq!(self_p.len(), 1);
    assert_eq!(self_p[0].id, a);

    // Isolierter Knoten bleibt auch ungerichtet unerreichbar
    assert_eq!(shortest_path(&conn, a, lonely, true).unwrap(), None);

    // Unbekannte ID → NotFound
    assert_eq!(shortest_path(&conn, a, 999_999, true).unwrap_err().code(), "not-found");
}

// ---------------- 3. Deterministischer PageRank & Cross-Project-Brücke ----------------

#[test]
fn pagerank_is_deterministic_conserves_mass_and_scores_cross_project_bridges() {
    let fx = Fx::new();
    // Projekt Alpha: Hub wird von Sym1, Sym2 und Overview verlinkt; Bridge verbindet Alpha <-> Beta.
    fx.write(
        "Projects/Alpha/00 Overview.md",
        "---\ntype: overview\nstatus: active\n---\n# Alpha\n\n[[Projects/Alpha/Hub]] [[Projects/Alpha/Bridge]] [[Projects/Alpha/Sym1]] [[Projects/Alpha/Sym2]]\n",
    );
    fx.write(
        "Projects/Alpha/Hub.md",
        "---\ntype: topic\nstatus: active\n---\n# Hub\n\nZentraler Alpha-Knoten (Dangling Sink ohne ausgehende Links).\n",
    );
    fx.write(
        "Projects/Alpha/Sym1.md",
        "---\ntype: topic\nstatus: active\n---\n# Sym1\n\n[[Projects/Alpha/Hub]]\n",
    );
    fx.write(
        "Projects/Alpha/Sym2.md",
        "---\ntype: topic\nstatus: active\n---\n# Sym2\n\n[[Projects/Alpha/Hub]]\n",
    );
    fx.write(
        "Projects/Alpha/Bridge.md",
        "---\ntype: topic\nstatus: active\n---\n# Bridge\n\n[[Projects/Alpha/Hub]] und [[Projects/Beta/Core]] sowie [[Projects/Gamma/Engine]]\n",
    );
    // Projekt Beta & Gamma
    fx.write(
        "Projects/Beta/00 Overview.md",
        "---\ntype: overview\nstatus: active\n---\n# Beta\n\n[[Projects/Beta/Core]]\n",
    );
    fx.write(
        "Projects/Beta/Core.md",
        "---\ntype: topic\nstatus: active\n---\n# Beta Core\n\nSiehe [[Projects/Alpha/Bridge]] und [[Sources/Web/SharedSpec]].\n",
    );
    fx.write(
        "Projects/Gamma/00 Overview.md",
        "---\ntype: overview\nstatus: active\n---\n# Gamma\n\n[[Projects/Gamma/Engine]]\n",
    );
    fx.write(
        "Projects/Gamma/Engine.md",
        "---\ntype: topic\nstatus: active\n---\n# Gamma Engine\n\nReferenziert [[Sources/Web/SharedSpec]].\n",
    );
    // Projektfreie gemeinsame Quelle (verbindet Beta & Gamma)
    fx.write(
        "Sources/Web/SharedSpec.md",
        "---\ntype: source\n---\n# SharedSpec\n\nExterne Spezifikation.\n",
    );
    // Journal darf im PageRank nicht erscheinen
    fx.write(
        "Journal/2026-12.md",
        "- 2026-12-15 [[Projects/Alpha/Hub]] geprüft\n",
    );

    let (_v, conn) = fx.synced_conn();

    let r1 = pagerank(&conn, None, DEFAULT_PAGERANK_DAMPING, DEFAULT_PAGERANK_ITERS).unwrap();
    let r2 = pagerank(&conn, None, DEFAULT_PAGERANK_DAMPING, DEFAULT_PAGERANK_ITERS).unwrap();
    assert_eq!(r1, r2, "PageRank muss 100 % deterministisch sein");

    // Kein Journal im Ergebnis
    assert!(!r1.iter().any(|e| e.node.note_type == NoteType::Journal));

    // Wahrscheinlichkeitsmasse exakt 1.0 (trotz Dangling-Sinks Hub & SharedSpec)
    let total: f64 = r1.iter().map(|e| e.score).sum();
    assert!((total - 1.0).abs() < 1e-9, "PageRank-Summe muss 1.0 sein, war {total}");

    // Hub muss in Alpha klar den höchsten PageRank haben (und Sym1/Sym2/Overview schlagen)
    let by_path = |p: &str| -> &RankEntry {
        r1.iter().find(|e| e.node.path.as_str() == p).unwrap()
    };
    assert!(
        by_path("Projects/Alpha/Hub.md").score > by_path("Projects/Alpha/Sym1.md").score
            && by_path("Projects/Alpha/Hub.md").score > by_path("Projects/Alpha/00 Overview.md").score
    );
    // SharedSpec bündelt die Ströme aus Beta und Gamma (und Bridge) → hoher globaler PageRank
    assert!(by_path("Sources/Web/SharedSpec.md").score > by_path("Projects/Beta/00 Overview.md").score);

    // Sym1 und Sym2 sind topologisch symmetrisch → bitgleicher Score, Tie-Break nach NotePath
    let sym1 = r1.iter().position(|e| e.node.path.as_str() == "Projects/Alpha/Sym1.md").unwrap();
    let sym2 = r1.iter().position(|e| e.node.path.as_str() == "Projects/Alpha/Sym2.md").unwrap();
    assert_eq!(r1[sym1].score.to_bits(), r1[sym2].score.to_bits());
    assert!(sym1 < sym2, "Gleichstand muss deterministisch nach NotePath brechen");

    // Cross-Project-Brückenwerte prüfen:
    assert_eq!(by_path("Projects/Alpha/Hub.md").bridge_score, 0.0);
    assert_eq!(by_path("Projects/Alpha/Hub.md").cross_project_links, 0);
    assert!(by_path("Projects/Alpha/Hub.md").bridged_projects.is_empty());

    let bridge = by_path("Projects/Alpha/Bridge.md");
    assert!(bridge.bridge_score > 0.0, "Bridge verbindet Alpha, Beta, Gamma");
    assert_eq!(bridge.cross_project_links, 2);
    assert_eq!(bridge.bridged_projects, ["Alpha", "Beta", "Gamma"]);

    let shared_spec = by_path("Sources/Web/SharedSpec.md");
    assert!(shared_spec.bridge_score > 0.0, "SharedSpec verbindet Beta und Gamma");
    assert_eq!(shared_spec.bridged_projects, ["Beta", "Gamma"]);

    // Projektfilter behält globalen PageRank und Cross-Project-Brückenwert bei; Hub führt Alpha an
    let alpha_only = pagerank(&conn, Some("alpha"), DEFAULT_PAGERANK_DAMPING, DEFAULT_PAGERANK_ITERS).unwrap();
    assert!(!alpha_only.is_empty());
    assert!(alpha_only.iter().all(|e| e.node.project.as_deref() == Some("Alpha")));
    assert_eq!(alpha_only[0].node.path.as_str(), "Projects/Alpha/Hub.md");
    let alpha_bridge = alpha_only.iter().find(|e| e.node.path.as_str() == "Projects/Alpha/Bridge.md").unwrap();
    assert_eq!(alpha_bridge.bridge_score.to_bits(), bridge.bridge_score.to_bits());

    // Mehrfache parallele Links Sym1 -> Hub werden im PageRank dedupliziert (out_degree == 1)
    assert_eq!(by_path("Projects/Alpha/Sym1.md").out_degree, 1);
    assert_eq!(by_path("Projects/Alpha/Hub.md").in_degree, 4);

    // iters == 0 liefert uniforme Gleichverteilung 1/N
    let r0 = pagerank(&conn, None, DEFAULT_PAGERANK_DAMPING, 0).unwrap();
    let uniform = 1.0 / (r0.len() as f64);
    assert!(r0.iter().all(|e| (e.score - uniform).abs() < 1e-12));

    // Serde-Prüfung (bytegleiche JSON-Ausgabe bei Wiederholung + struktureller Roundtrip)
    let json1 = serde_json::to_string(&alpha_only).unwrap();
    let alpha_only2 = pagerank(&conn, Some("alpha"), DEFAULT_PAGERANK_DAMPING, DEFAULT_PAGERANK_ITERS).unwrap();
    let json2 = serde_json::to_string(&alpha_only2).unwrap();
    assert_eq!(json1, json2, "PageRank-JSON muss bytegleich deterministisch sein");
    let back: Vec<RankEntry> = serde_json::from_str(&json1).unwrap();
    assert_eq!(back.len(), alpha_only.len());
    for (a, b) in back.iter().zip(&alpha_only) {
        assert_eq!(a.node, b.node);
        assert!((a.score - b.score).abs() < 1e-12);
        assert!((a.bridge_score - b.bridge_score).abs() < 1e-12);
        assert_eq!(a.bridged_projects, b.bridged_projects);
    }
}

// ---------------- 4. Islands & 2-Knoten-Zyklus ----------------

#[test]
fn islands_detects_isolated_two_node_cycle_and_excludes_sources_and_journals() {
    let fx = Fx::new();
    // Projekt Alpha mit 00 Overview -> Reachable1 -> Reachable2
    fx.write(
        "Projects/Alpha/00 Overview.md",
        "---\ntype: overview\nstatus: active\n---\n# Alpha\n\n- [[Projects/Alpha/Reachable1]]\n- [[Projects/Beta/CrossReachable]]\n",
    );
    fx.write(
        "Projects/Alpha/Reachable1.md",
        "---\ntype: topic\n---\n# Reachable1\n\nSiehe [[Projects/Alpha/Reachable2]].\n",
    );
    fx.write("Projects/Alpha/Reachable2.md", "---\ntype: topic\n---\n# Reachable2\n\nErreichbar in 2 Hops.\n");

    // Isolierter 2-Knoten-Zyklus (beide haben links_in = 1, werden aber von keinem Overview erreicht!)
    fx.write(
        "Projects/Alpha/CycleA.md",
        "---\ntype: topic\n---\n# CycleA\n\nVerweist auf [[Projects/Alpha/CycleB]].\n",
    );
    fx.write(
        "Projects/Alpha/CycleB.md",
        "---\ntype: topic\n---\n# CycleB\n\nVerweist zurück auf [[Projects/Alpha/CycleA]].\n",
    );

    // Zyklus, der nur aufwärts auf 00 Overview zeigt, aber von 00 Overview nie verlinkt wird
    fx.write(
        "Projects/Alpha/UpCycle1.md",
        "---\ntype: topic\n---\n# UpCycle1\n\nZurück zu [[Projects/Alpha/00 Overview]] und [[Projects/Alpha/UpCycle2]].\n",
    );
    fx.write(
        "Projects/Alpha/UpCycle2.md",
        "---\ntype: topic\n---\n# UpCycle2\n\nZurück zu [[Projects/Alpha/UpCycle1]].\n",
    );

    // Einzelne verwaiste Notiz in Beta + eine von Alpha's Overview erreichte Beta-Notiz
    fx.write("Projects/Beta/00 Overview.md", "---\ntype: overview\nstatus: active\n---\n# Beta\n\nNoch leer.\n");
    fx.write("Projects/Beta/CrossReachable.md", "---\ntype: topic\n---\n# CrossReachable\n\nÜber Alpha erreichbar.\n");
    fx.write("Projects/Beta/SoloOrphan.md", "---\ntype: topic\n---\n# SoloOrphan\n\nGanz allein.\n");

    // Nicht verlinkte Quelle & Journal dürfen NICHT als Island auftauchen
    fx.write("Sources/Web/UnlinkedSource.md", "---\ntype: source\n---\n# UnlinkedSource\n\nQuellennotiz.\n");
    fx.write("Journal/2026-12.md", "- 2026-12-15 [[Projects/Alpha/CycleA]] notiert\n");

    let (_v, conn) = fx.synced_conn();
    let g = NoteGraph::load(&conn).unwrap();
    assert!(g.node_count() >= 11);

    let all_islands = islands(&conn, None).unwrap();
    let shapes: Vec<(Vec<&str>, u32, bool)> = all_islands
        .iter()
        .map(|c| (c.nodes.iter().map(|n| n.path.as_str()).collect(), c.internal_edges, c.has_cycle))
        .collect();
    assert_eq!(
        shapes,
        vec![
            (vec!["Projects/Alpha/CycleA.md", "Projects/Alpha/CycleB.md"], 2, true),
            (vec!["Projects/Alpha/UpCycle1.md", "Projects/Alpha/UpCycle2.md"], 2, true),
            (vec!["Projects/Beta/SoloOrphan.md"], 0, false),
        ]
    );

    // Keine Quellen, keine Journale, keine erreichbaren Notizen (auch nicht CrossReachable!)
    for comp in &all_islands {
        for n in &comp.nodes {
            assert_ne!(n.note_type, NoteType::Source);
            assert_ne!(n.note_type, NoteType::Journal);
            assert_ne!(n.path.as_str(), "Projects/Beta/CrossReachable.md");
        }
    }

    // Projektfilter auf Beta → nur SoloOrphan
    let beta_islands = islands(&conn, Some("Beta")).unwrap();
    assert_eq!(beta_islands.len(), 1);
    assert_eq!(beta_islands[0].nodes[0].path.as_str(), "Projects/Beta/SoloOrphan.md");
    assert!(!beta_islands[0].has_cycle);

    // Serde-Prüfung
    let json = serde_json::to_string(&all_islands).unwrap();
    let back: Vec<IslandComponent> = serde_json::from_str(&json).unwrap();
    assert_eq!(back, all_islands);
}

// ---------------- 5. Unlinked Mentions ----------------

#[test]
fn unlinked_mentions_respects_boundaries_code_links_exclusions_and_longest_match() {
    let fx = Fx::new();
    // Zielnotizen
    fx.write(
        "Projects/Alpha/00 Overview.md",
        "---\ntype: overview\nstatus: active\n---\n# 00 Overview\n\nIm Überblick wird Graph Engine erwähnt.\n",
    );
    fx.write(
        "Projects/Alpha/Graph.md",
        "---\ntype: topic\nstatus: active\n---\n# Graph\n\nBasisnotiz für Graphen.\n",
    );
    fx.write(
        "Projects/Alpha/Graph Engine.md",
        "---\ntype: topic\nstatus: active\naliases: [Wissensgraph, Übersichtskarte, API, Bär]\n---\n# Graph Engine\n\nSelbstnennung Graph Engine zählt nicht.\n",
    );
    fx.write(
        "Projects/Alpha/OldSpec.md",
        "---\ntype: topic\nstatus: superseded\n---\n# OldSpec\n\nÜberholtes Ziel darf nie vorgeschlagen werden.\n",
    );
    // Doppelter Titel in zwei Projekten (beide Ziele müssen deterministisch erscheinen)
    fx.write("Projects/Alpha/Architektur.md", "---\ntype: topic\n---\n# Architektur\n\nAlpha Architektur.\n");
    fx.write("Projects/Beta/Architektur.md", "---\ntype: topic\n---\n# Architektur\n\nBeta Architektur.\n");

    // Quellnotiz ohne Link auf Graph Engine, aber mit Code (Inline, Fenced, 4-Space, List-Fenced),
    // Wikilink-Alias, Markdown-Link, Wortgrenzen und echten Treffern (inkl. Umlaut-Kleinschreibung).
    fx.write(
        "Projects/Alpha/Notes.md",
        concat!(
            "---\n",
            "type: topic\n",
            "summary: Graph Engine im Frontmatter darf nicht zählen\n",
            "---\n",
            "# Notizen\n",
            "\n",
            "Inline-Code `Graph Engine` und `Wissensgraph` ignorieren.\n",
            "\n",
            "```rust\n",
            "// Fenced Code: Graph Engine und Architektur\n",
            "```\n",
            "\n",
            "    Graph Engine im 4-Leerzeichen-Codeblock ignorieren.\n",
            "\n",
            "- Listenpunkt:\n",
            "\n",
            "  ```\n",
            "  Graph Engine im listen-eingerückten Codeblock ignorieren.\n",
            "  ```\n",
            "\n",
            "Bestehender Wikilink-Alias [[Projects/Alpha/Graph|Graph Engine]] und Markdown-Link [Graph Engine](other.md) ignorieren.\n",
            "Wortgrenzen: SuperGraphEngine, Graph EngineX, my_graph_engine, API, Bär, OldSpec und 00 Overview ignorieren.\n",
            "Echter Treffer 1: Die graph engine (case-insensitive) nutzt LeftmostLongest statt nur Graph.\n",
            "Echter Treffer 2: Der Wissensgraph ist hilfreich, ebenso (Architektur).\n",
            "Echter Treffer 3: Die übersichtskarte hilft bei Umlauten.\n",
        ),
    );

    // Quellnotiz, die Graph Engine bereits verlinkt hat → zweite Erwähnung zählt nicht mehr als unverlinkt
    fx.write(
        "Projects/Beta/AlreadyLinked.md",
        "---\ntype: topic\n---\n# AlreadyLinked\n\nVerlinkt [[Projects/Alpha/Graph Engine]] direkt.\nSpäter steht Graph Engine noch einmal ohne Klammern.\n",
    );

    // Journal darf weder Ziel noch Quelle sein
    fx.write("Journal/2026-12.md", "- 2026-12-15 Graph Engine im Journal erwähnt\n");

    let (_v, conn) = fx.synced_conn();

    let all = unlinked_mentions(&conn, &fx.vault, None, None).unwrap();

    // Sortierung nach (source_path, line, target_path) prüfen
    let mut sorted = all.clone();
    sorted.sort_by(|a, b| {
        a.source_path
            .cmp(&b.source_path)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.target_path.cmp(&b.target_path))
    });
    assert_eq!(all, sorted, "Ergebnis muss nach (src_path, line, target_path) sortiert sein");

    // Keine Treffer aus Journal, kein OldSpec, kein 00 Overview als Ziel, kein AlreadyLinked->Graph Engine
    assert!(!all.iter().any(|m| m.source_path.as_str().starts_with("Journal/")));
    assert!(!all.iter().any(|m| m.target_path.as_str() == "Projects/Alpha/OldSpec.md"));
    assert!(!all.iter().any(|m| m.target_path.is_overview()));
    assert!(!all.iter().any(|m| {
        m.source_path.as_str() == "Projects/Beta/AlreadyLinked.md"
            && m.target_path.as_str() == "Projects/Alpha/Graph Engine.md"
    }));
    assert!(!all.iter().any(|m| m.source_id == m.target_id));

    // Konkrete Treffer in Projects/Alpha/Notes.md prüfen:
    let notes_hits: Vec<_> = all
        .iter()
        .filter(|m| m.source_path.as_str() == "Projects/Alpha/Notes.md")
        .map(|m| (m.line, m.target_path.as_str(), m.matched_text.as_str()))
        .collect();
    // Zeile 23: "Echter Treffer 1: Die graph engine (case-insensitive) nutzt LeftmostLongest statt nur Graph."
    //   Da Notes.md in Zeile 21 bereits `[[Projects/Alpha/Graph|Graph Engine]]` enthält, existiert der Link
    //   Notes -> Graph bereits; deshalb erscheinen nur Graph Engine (Zeilen 23, 24, 25) + beide Architektur (Zeile 24).
    assert_eq!(
        notes_hits,
        vec![
            (23, "Projects/Alpha/Graph Engine.md", "graph engine"),
            (24, "Projects/Alpha/Architektur.md", "Architektur"),
            (24, "Projects/Alpha/Graph Engine.md", "Wissensgraph"),
            (24, "Projects/Beta/Architektur.md", "Architektur"),
            (25, "Projects/Alpha/Graph Engine.md", "übersichtskarte"),
        ],
        "notes_hits={notes_hits:?}"
    );

    // 00 Overview als Quelle findet die unverlinkte Erwähnung von Graph Engine
    let ov_hits: Vec<_> = all
        .iter()
        .filter(|m| m.source_path.as_str() == "Projects/Alpha/00 Overview.md")
        .collect();
    assert_eq!(ov_hits.len(), 1);
    assert_eq!(ov_hits[0].target_path.as_str(), "Projects/Alpha/Graph Engine.md");
    assert_eq!(ov_hits[0].matched_text, "Graph Engine");

    // LeftmostLongest gezielt testen (ohne bestehenden Link auf Graph.md)
    fx.write(
        "Projects/Beta/LongestTest.md",
        "---\ntype: topic\n---\n# LongestTest\n\nNur Graph Engine steht hier.\n",
    );
    let (_v2, conn2) = fx.synced_conn();
    let ge_id = nid(&conn2, "Projects/Alpha/Graph Engine.md");
    let beta_only = unlinked_mentions(&conn2, &fx.vault, None, Some("Beta")).unwrap();
    let longest_hits: Vec<_> = beta_only
        .iter()
        .filter(|m| m.source_path.as_str() == "Projects/Beta/LongestTest.md")
        .map(|m| (m.target_path.as_str(), m.matched_text.as_str()))
        .collect();
    assert_eq!(
        longest_hits,
        vec![("Projects/Alpha/Graph Engine.md", "Graph Engine")],
        "LeftmostLongest darf nicht zusätzlich das kürzere Präfix `Graph` matchen"
    );

    // target_note_id-Filter prüfen
    let only_ge = unlinked_mentions(&conn2, &fx.vault, Some(ge_id), None).unwrap();
    assert!(!only_ge.is_empty());
    assert!(only_ge.iter().all(|m| m.target_id == ge_id));

    // BOM + CRLF + kleingeschriebener Umlaut-Alias am Satzanfang
    fx.write(
        "Projects/Beta/CrlfBom.md",
        b"\xEF\xBB\xBF---\r\ntype: topic\r\n---\r\n# CrlfBom\r\n\r\nGraph Engine in Zeile 6 mit BOM und CRLF.\r\n",
    );
    let (_v3, conn3) = fx.synced_conn();
    let crlf_hits: Vec<_> = unlinked_mentions(&conn3, &fx.vault, Some(ge_id), Some("Beta"))
        .unwrap()
        .into_iter()
        .filter(|m| m.source_path.as_str() == "Projects/Beta/CrlfBom.md")
        .collect();
    assert_eq!(crlf_hits.len(), 1);
    assert_eq!(crlf_hits[0].line, 6);
    assert_eq!(crlf_hits[0].matched_text, "Graph Engine");

    // Unbekannte target_note_id → NotFound
    assert_eq!(unlinked_mentions(&conn3, &fx.vault, Some(999_999), None).unwrap_err().code(), "not-found");

    // Serde-Prüfung
    let json = serde_json::to_string(&only_ge).unwrap();
    let back: Vec<UnlinkedMention> = serde_json::from_str(&json).unwrap();
    assert_eq!(back, only_ge);
}

// ---------------- 6. Related Notes ----------------

#[test]
fn related_notes_combines_tfidf_links_and_hops_with_exclusions_and_top30_guard() {
    let fx = Fx::new();
    // Gemeinsame Referenzen (für bibliografische Kopplung & Co-Citation)
    fx.write(
        "Projects/Core/00 Overview.md",
        "---\ntype: overview\nstatus: active\n---\n# Core\n\n[[Projects/Core/Source]] [[Projects/Core/LinkSibling]] [[Projects/Core/CoCiteOnly]] [[Projects/Core/BothStrong]]\n",
    );
    fx.write("Projects/Core/RefA.md", "---\ntype: topic\n---\n# RefA\n\nReferenz Alpha.\n");
    fx.write("Projects/Core/RefB.md", "---\ntype: topic\n---\n# RefB\n\nReferenz Beta.\n");

    // Quellnotiz mit > 30 eindeutigen Termen (35 einmalige Tokens + seltene geteilte Fachtermini)
    let unique_noise: String = (1..=35).map(|i| format!("einmalwort{i:02}x")).collect::<Vec<_>>().join(" ");
    fx.write(
        "Projects/Core/Source.md",
        format!(
            "---\ntype: topic\nstatus: active\ntags: [graph, sqlite]\n---\n\
             # Wissensgraph Motor\n\n\
             Implementiert petgraph pagerank ahocorasick kosinus bibliografisch.\n\
             Einmalige Begriffe: {unique_noise}.\n\
             Verlinkt [[Projects/Core/RefA]] und [[Projects/Core/RefB]].\n"
        ),
    );

    // Kandidat 1: teilt sowohl seltene Fachtermini ALS AUCH dieselben Links + direkter Nachbar → Platz 1
    fx.write(
        "Projects/Core/BothStrong.md",
        "---\ntype: topic\nstatus: active\ntags: [graph, sqlite]\n---\n\
         # Graph Engine Analyse\n\n\
         Verwendet petgraph pagerank ahocorasick kosinus bibliografisch.\n\
         Verlinkt [[Projects/Core/RefA]], [[Projects/Core/RefB]] und [[Projects/Core/Source]].\n",
    );

    // Kandidat 2: nur geteilte seltene Terme, gar keine Link-Verbindung (hop_score = 0, link_score = 0)
    fx.write(
        "Projects/Other/LexicalOnly.md",
        "---\ntype: topic\nstatus: active\n---\n\
         # Lexikalischer Zwilling\n\n\
         Dokumentiert petgraph pagerank ahocorasick kosinus bibliografisch ohne Links.\n",
    );

    // Kandidat 3a: Bibliographic Coupling + Co-Citation + 2-Hop über RefA, RefB und Overview
    fx.write(
        "Projects/Core/LinkSibling.md",
        "---\ntype: topic\nstatus: active\n---\n\
         # Geschwisterknoten\n\n\
         Völlig eigenes Vokabular Kochen Pasta Tomate Basilikum.\n\
         Verweist auf [[Projects/Core/RefA]] und [[Projects/Core/RefB]].\n",
    );

    // Kandidat 3b: Reine Co-Citation über 00 Overview mit garantiert 0 gemeinsamen Text-Tokens
    fx.write(
        "Projects/Core/CoCiteOnly.md",
        "---\ntype: topic\nstatus: active\n---\n\
         # Rezeptbuch\n\n\
         Kochen Pasta Tomate Basilikum Oregano Knoblauch.\n",
    );

    // Kandidat 4: überholte Notiz mit identischen Termen → standardmäßig ausgeschlossen
    fx.write(
        "Projects/Core/SupersededTwin.md",
        "---\ntype: topic\nstatus: superseded\n---\n\
         # Veraltet\n\n\
         Identisch: petgraph pagerank ahocorasick kosinus bibliografisch.\n",
    );
    fx.write(
        "Projects/Core/SupersededOther.md",
        "---\ntype: topic\nstatus: superseded\n---\n\
         # Veraltet Zwei\n\n\
         Ebenfalls: petgraph pagerank ahocorasick kosinus.\n",
    );

    // Journal darf niemals auftauchen
    fx.write("Journal/2026-12.md", "- 2026-12-15 petgraph pagerank ahocorasick\n");

    let (_v, conn) = fx.synced_conn();
    let src_id = nid(&conn, "Projects/Core/Source.md");

    let hits = related_notes(&conn, src_id, 20).unwrap();
    assert!(!hits.is_empty());

    // Ausschlüsse prüfen: kein self, kein Journal, kein Superseded (da Source aktiv ist)
    assert!(!hits.iter().any(|h| h.node.id == src_id));
    assert!(!hits.iter().any(|h| h.node.note_type == NoteType::Journal));
    assert!(!hits.iter().any(|h| h.node.status == Some(NoteStatus::Superseded)));

    // Exakte Gewichtsformel und Wertebereiche für jeden Treffer prüfen
    for h in &hits {
        let expected = RELATED_TERM_WEIGHT * h.term_score
            + RELATED_LINK_WEIGHT * h.link_score
            + RELATED_HOP_WEIGHT * h.hop_score;
        assert!(
            (h.score - expected).abs() < 1e-12,
            "Score-Abweichung bei {}: {} != {}",
            h.node.path,
            h.score,
            expected
        );
        assert!((0.0..=1.0).contains(&h.term_score));
        assert!((0.0..=1.0).contains(&h.link_score));
        assert!((0.0..=1.0).contains(&h.hop_score));
    }

    // BothStrong muss Platz 1 sein (alle drei Signale > 0, direkter Nachbar hop_score == 1.0)
    assert_eq!(hits[0].node.path.as_str(), "Projects/Core/BothStrong.md");
    assert!(hits[0].term_score > 0.0, "Top-30-Guard muss geteilte Fachtermini behalten");
    assert!(hits[0].link_score > 0.0);
    assert_eq!(hits[0].hop_score, 1.0);
    assert!(hits[0].shared_terms.iter().any(|t| t == "petgraph"));
    assert!(hits[0].shared_links.iter().any(|p| p.as_str() == "Projects/Core/RefA.md"));
    assert!(hits[0].shared_links.iter().any(|p| p.as_str() == "Projects/Core/RefB.md"));
    assert!(hits[0].shared_links.iter().any(|p| p.as_str() == "Projects/Core/00 Overview.md"));

    // LexicalOnly: reiner TF-IDF-Treffer ohne Graphnähe
    let lex = hits.iter().find(|h| h.node.path.as_str() == "Projects/Other/LexicalOnly.md").expect("LexicalOnly");
    assert!(lex.term_score > 0.0);
    assert_eq!(lex.link_score, 0.0);
    assert_eq!(lex.hop_score, 0.0);
    assert!(lex.shared_terms.iter().any(|t| t == "ahocorasick"));
    assert!(lex.shared_links.is_empty());

    // LinkSibling: Bibliographic Coupling + Co-Citation + 2-Hop über RefA/RefB/Overview
    let sib = hits.iter().find(|h| h.node.path.as_str() == "Projects/Core/LinkSibling.md").expect("LinkSibling");
    assert!(sib.link_score > 0.0, "Bibliographic Coupling + Co-Citation müssen > 0 sein");
    assert_eq!(sib.hop_score, 0.5, "2-Hop-Nachbar über RefA/RefB/Overview");
    assert_eq!(
        sib.shared_links.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
        ["Projects/Core/00 Overview.md", "Projects/Core/RefA.md", "Projects/Core/RefB.md"]
    );

    // CoCiteOnly: garantiert 0 geteilte Terme, rein über Co-Citation + 2-Hop gefunden
    let cocite = hits.iter().find(|h| h.node.path.as_str() == "Projects/Core/CoCiteOnly.md").expect("CoCiteOnly");
    assert_eq!(cocite.term_score, 0.0);
    assert!(cocite.shared_terms.is_empty());
    assert!(cocite.link_score > 0.0, "Co-Citation über 00 Overview muss > 0 sein");
    assert_eq!(cocite.hop_score, 0.5);
    assert_eq!(
        cocite.shared_links.iter().map(|p| p.as_str()).collect::<Vec<_>>(),
        ["Projects/Core/00 Overview.md"]
    );

    // Ist die Quellnotiz selbst `superseded`, dürfen andere überholte Notizen erscheinen
    let sup_id = nid(&conn, "Projects/Core/SupersededTwin.md");
    let sup_hits = related_notes(&conn, sup_id, 10).unwrap();
    assert!(
        sup_hits.iter().any(|h| h.node.path.as_str() == "Projects/Core/SupersededOther.md"),
        "überholte Quelle muss überholte Kandidaten einschließen: {sup_hits:?}"
    );

    // Limit-Kappung + bitgleicher Determinismus + Serde-Roundtrip (auf unverändertem Indexstand)
    let limited = related_notes(&conn, src_id, 2).unwrap();
    assert_eq!(limited.len(), 2);
    assert_eq!(limited, hits[..2]);
    let limited2 = related_notes(&conn, src_id, 2).unwrap();
    assert_eq!(limited, limited2, "related_notes muss bitgleich deterministisch sein");
    let json1 = serde_json::to_string(&limited).unwrap();
    let json2 = serde_json::to_string(&limited2).unwrap();
    assert_eq!(json1, json2, "related_notes-JSON muss bytegleich deterministisch sein");
    let back: Vec<RelatedHit> = serde_json::from_str(&json1).unwrap();
    assert_eq!(back.len(), limited.len());
    for (a, b) in back.iter().zip(&limited) {
        assert_eq!(a.node, b.node);
        assert!((a.score - b.score).abs() < 1e-12);
        assert!((a.term_score - b.term_score).abs() < 1e-12);
        assert!((a.link_score - b.link_score).abs() < 1e-12);
        assert!((a.hop_score - b.hop_score).abs() < 1e-12);
        assert_eq!(a.shared_terms, b.shared_terms);
        assert_eq!(a.shared_links, b.shared_links);
    }
    assert!(related_notes(&conn, src_id, 0).unwrap().is_empty());

    // Deterministischer Tie-Break bei identischen Kandidaten
    fx.write("Projects/Tie/Base.md", "---\ntype: topic\n---\n# Base\n\nEinzigartiger Begriff quantengraph.\n");
    fx.write("Projects/Tie/Zeta.md", "---\ntype: topic\n---\n# Gleich\n\nEinzigartiger Begriff quantengraph.\n");
    fx.write("Projects/Tie/Alpha.md", "---\ntype: topic\n---\n# Gleich\n\nEinzigartiger Begriff quantengraph.\n");
    let (_v2, conn2) = fx.synced_conn();
    let tie_base = nid(&conn2, "Projects/Tie/Base.md");
    let tie_hits = related_notes(&conn2, tie_base, 5).unwrap();
    let tie_paths: Vec<&str> = tie_hits.iter().map(|h| h.node.path.as_str()).collect();
    assert_eq!(tie_paths, ["Projects/Tie/Alpha.md", "Projects/Tie/Zeta.md"]);
    assert_eq!(tie_hits[0].score.to_bits(), tie_hits[1].score.to_bits());

    // Journal als Quelle liefert sauber leere Liste ohne Fehler
    let j_id = nid(&conn2, "Journal/2026-12.md");
    assert!(related_notes(&conn2, j_id, 5).unwrap().is_empty());

    // Unbekannte note_id → NotFound
    assert_eq!(related_notes(&conn2, 999_999, 5).unwrap_err().code(), "not-found");
}

// ---------------- 7. Leeres Vault / Randfälle ----------------

#[test]
fn empty_vault_returns_empty_results_and_clean_not_found() {
    let fx = Fx::new();
    let (_v, conn) = fx.synced_conn();

    let g = NoteGraph::load(&conn).unwrap();
    assert_eq!(g.node_count(), 0);
    assert_eq!(g.edge_count(), 0);
    assert!(pagerank(&conn, None, DEFAULT_PAGERANK_DAMPING, DEFAULT_PAGERANK_ITERS).unwrap().is_empty());
    assert!(islands(&conn, None).unwrap().is_empty());
    assert!(unlinked_mentions(&conn, &fx.vault, None, None).unwrap().is_empty());
    assert_eq!(ego_graph(&conn, 1, 2, LinkDir::Both).unwrap_err().code(), "not-found");
    assert_eq!(shortest_path(&conn, 1, 2, true).unwrap_err().code(), "not-found");
    assert_eq!(related_notes(&conn, 1, 5).unwrap_err().code(), "not-found");
}

// ---------------- 8. Wave 3A: Vault-Wiring, Dead Links, Temporal, List & Journal ----------------

#[test]
fn vault_wiring_graph_dead_links_recent_list_and_relative_dates() {
    use wb_core::{ListFilter, NoteSort, RecentFilter, RecentItemKind, parse_date_or_relative};

    // Relative Datumsangaben
    assert_eq!(parse_date_or_relative("2026-12-01", "2026-12-15").unwrap(), "2026-12-01");
    assert_eq!(parse_date_or_relative("7d", "2026-12-15").unwrap(), "2026-12-08");
    assert_eq!(parse_date_or_relative("2w", "2026-12-15").unwrap(), "2026-12-01");
    assert_eq!(parse_date_or_relative("1m", "2026-12-15").unwrap(), "2026-11-15");
    assert_eq!(parse_date_or_relative("today", "2026-12-15").unwrap(), "2026-12-15");
    assert_eq!(parse_date_or_relative("gestern", "2026-12-15").unwrap(), "2026-12-14");
    assert_eq!(parse_date_or_relative("unsinn", "2026-12-15").unwrap_err().code(), "usage");
    assert_eq!(parse_date_or_relative("2026-02-30", "2026-12-15").unwrap_err().code(), "usage");

    let fx = Fx::new();
    fx.write(
        "Projects/Alpha/00 Overview.md",
        "---\ntype: overview\nstatus: active\nchecked_on: 2026-12-14\ntags: [rust, core]\n---\n# Alpha\n\n[[Projects/Alpha/Hub]] [[Projects/Alpha/Broken]]\n",
    );
    fx.write(
        "Projects/Alpha/Hub.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-10\ntags: [rust]\naliases: [Zentralknoten]\n---\n# Hub\n\n## Stand\n\nZentraler Graph-Knoten mit Petgraph.\n",
    );
    fx.write(
        "Projects/Alpha/Broken.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-09-01\nflagged_stale: 2026-12-05\nflagged_reason: Alt\ntags: [rust]\n---\n# Broken\n\n## Links\n\nTot [[GibtsNicht]], mehrdeutig [[Dup]] und falscher Anker [[Projects/Alpha/Hub#Fehlt]] sowie Text Zentralknoten.\n",
    );
    fx.write(
        "Projects/Alpha/A/Dup.md",
        "---\ntype: topic\nstatus: paused\nchecked_on: 2026-01-01\n---\n# Dup A\n\nPausiert.\n",
    );
    fx.write(
        "Projects/Alpha/B/Dup.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-11-01\nvolatility: high\n---\n# Dup B\n\nFlüchtig und nach 30 Tagen veraltet.\n",
    );
    fx.write(
        "Projects/Alpha/LowVol.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2025-01-01\nvolatility: low\n---\n# LowVol\n\nWird nie stale.\n",
    );
    fx.write(
        "Projects/Alpha/Expired.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-12\nexpires_on: 2026-12-10\n---\n# Expired\n\nBereits abgelaufen; erwähnt den Zentralknoten ohne Link.\n",
    );
    fx.write(
        "Projects/Alpha/Cycle1.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-01\n---\n# Cycle1\n\n[[Projects/Alpha/Cycle2]]\n",
    );
    fx.write(
        "Projects/Alpha/Cycle2.md",
        "---\ntype: topic\nstatus: active\nchecked_on: 2026-12-01\n---\n# Cycle2\n\n[[Projects/Alpha/Cycle1]]\n",
    );
    fx.write(
        "Journal/2026-12.md",
        "- 2026-12-08 09:00 [[Projects/Alpha/Hub]] Messung gestartet\n- 2026-12-15 14:30 [[Projects/Alpha/Broken]] Prüfung der Größe abgeschlossen\n",
    );

    let (v, _conn) = fx.synced_conn();

    // Vault::ego_graph, shortest_path, pagerank, islands, unlinked_mentions, related_notes
    let ov = NotePath::new("Projects/Alpha/00 Overview.md");
    let hub = NotePath::new("Projects/Alpha/Hub.md");
    let broken = NotePath::new("Projects/Alpha/Broken.md");

    let ego = v.ego_graph(&ov, 2, LinkDir::Out).unwrap();
    assert!(ego.hops.iter().any(|h| h.node.path == hub && h.distance == 1));
    assert!(ego.hops.iter().any(|h| h.node.path == broken && h.distance == 1));

    let sp = v.shortest_path(&ov, &hub, false).unwrap().expect("path ov -> hub");
    assert_eq!(sp.len(), 2);

    let pr = v.pagerank(Some("Alpha"), DEFAULT_PAGERANK_DAMPING, DEFAULT_PAGERANK_ITERS).unwrap();
    assert!(!pr.is_empty());

    let isl = v.islands(Some("Alpha")).unwrap();
    assert!(isl.iter().any(|c| c.has_cycle && c.nodes.len() == 2));

    let expired = NotePath::new("Projects/Alpha/Expired.md");
    let unl = v.unlinked_mentions(Some(&hub), None).unwrap();
    assert!(unl.iter().any(|m| m.source_path == expired && m.matched_text == "Zentralknoten"), "{unl:?}");
    // Broken.md hat bereits einen aufgelösten Link auf Hub (`[[Projects/Alpha/Hub#Fehlt]]`) und wird übersprungen.
    assert!(!unl.iter().any(|m| m.source_path == broken), "{unl:?}");

    let rel = v.related_notes(&hub, 5).unwrap();
    assert!(!rel.is_empty());

    // Vault::dead_links_for_note: dead + ambiguous + dead heading anchor
    let dead = v.dead_links_for_note(&broken).unwrap();
    assert_eq!(dead.len(), 3, "dead={dead:?}");
    assert!(matches!(dead[0].status, wb_core::LinkStatus::Dead));
    assert!(matches!(dead[1].status, wb_core::LinkStatus::Ambiguous(_)));
    assert!(matches!(dead[2].status, wb_core::LinkStatus::Ok(_)) && !dead[2].heading_ok);
    assert_eq!(dead[2].heading.as_deref(), Some("Fehlt"));
    assert_eq!(dead[2].breadcrumb, "Broken > Links");

    // Vault::recent_activity
    let rec = v
        .recent_activity(&RecentFilter {
            since: Some("2026-12-08".into()),
            until: Some("2026-12-15".into()),
            project: Some("Alp".into()), // Präfixauflösung!
            ..Default::default()
        })
        .unwrap();
    assert!(rec.total >= 4, "{rec:?}");
    assert_eq!(rec.items[0].kind, RecentItemKind::Journal);
    assert_eq!(rec.items[0].date, "2026-12-15");
    assert_eq!(rec.items[0].address, "Journal/2026-12#2026-12-15");

    let rec_q = v
        .recent_activity(&RecentFilter {
            journal_only: true,
            query: Some("groesse pruefung".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rec_q.total, 1);
    assert_eq!(rec_q.items[0].date, "2026-12-15");

    assert_eq!(
        v.recent_activity(&RecentFilter { journal_only: true, notes_only: true, ..Default::default() })
            .unwrap_err()
            .code(),
        "usage"
    );

    // Vault::list_notes: --stale, --flagged, --tag, --sort
    let stale = v
        .list_notes(&ListFilter {
            stale: true,
            today: Some("2026-12-15".into()),
            ..Default::default()
        })
        .unwrap();
    let stale_paths: Vec<&str> = stale.notes.iter().map(|m| m.path.as_str()).collect();
    assert!(stale_paths.contains(&"Projects/Alpha/Broken.md"), "60d stale: {stale_paths:?}");
    assert!(stale_paths.contains(&"Projects/Alpha/B/Dup.md"), "30d high-volatility stale: {stale_paths:?}");
    assert!(stale_paths.contains(&"Projects/Alpha/Expired.md"), "expired: {stale_paths:?}");
    assert!(!stale_paths.contains(&"Projects/Alpha/LowVol.md"), "low volatility never stale");
    assert!(!stale_paths.contains(&"Projects/Alpha/A/Dup.md"), "paused note never stale");

    let flagged = v
        .list_notes(&ListFilter { flagged: true, ..Default::default() })
        .unwrap();
    assert_eq!(flagged.notes.len(), 1);
    assert_eq!(flagged.notes[0].path, broken);

    let by_tokens = v
        .list_notes(&ListFilter { tags: vec!["#Rust".into()], sort: NoteSort::Tokens, ..Default::default() })
        .unwrap();
    assert_eq!(by_tokens.total, 3);
    assert!(by_tokens.notes.windows(2).all(|w| w[0].tokens >= w[1].tokens));
}

#[test]
fn journal_virtual_date_sections_and_suppressed_fm_missing() {
    let fx = Fx::new();
    fx.write(
        "Journal/2026-12.md",
        "- 2026-12-01 09:00 Erster Eintrag\n- 2026-12-01 11:00 Zweiter Eintrag\n- 2026-12-15 10:15 Tagespunkt A\n- 2026-12-15 16:45 Tagespunkt B\n",
    );
    fx.write(
        "Journal/2026-11.md",
        "# Journal November\n\n- 2026-11-05 Eintrag eins\n- 2026-11-20 Eintrag zwei\n",
    );

    let (v, _conn) = fx.synced_conn();

    // 1. Reines Bullet-Journal (wie von `wb log` erzeugt)
    let p12 = NotePath::new("Journal/2026-12.md");
    let meta12 = v.meta(&p12).unwrap();
    assert!(meta12.frontmatter_problems.is_empty(), "Journal darf kein fm-missing haben: {:?}", meta12.frontmatter_problems);

    let note12 = v.note(&p12).unwrap();
    assert!(note12.meta.frontmatter_problems.is_empty());
    let sec_summary: Vec<_> = note12
        .sections
        .iter()
        .map(|s| (s.index, s.level, s.title.as_str(), s.line_start, s.line_end))
        .collect();
    assert_eq!(
        sec_summary,
        [
            (0, 2, "2026-12-01", 1, 2),
            (1, 2, "2026-12-15", 3, 4),
        ]
    );

    let s15 = v.find_section(&note12, "2026-12-15").unwrap();
    let all_lines = wb_core::markdown::lines(&note12.text);
    let body15 = wb_core::markdown::section_body(&all_lines, s15, true);
    assert!(body15.contains("Tagespunkt A") && body15.contains("Tagespunkt B"), "{body15:?}");
    assert!(!body15.contains("Erster Eintrag"), "{body15:?}");

    // 2. Journal mit H1-Kopfzeile erhält H1 + verschachtelte Tagesabschnitte mit Breadcrumb
    let p11 = NotePath::new("Journal/2026-11.md");
    let note11 = v.note(&p11).unwrap();
    assert!(note11.meta.frontmatter_problems.is_empty());
    let sec11: Vec<_> = note11
        .sections
        .iter()
        .map(|s| (s.level, s.title.as_str(), s.parent_id, s.breadcrumb.as_str()))
        .collect();
    assert_eq!(
        sec11,
        [
            (1, "Journal November", None, "Journal November"),
            (2, "2026-11-05", Some(0), "Journal November > 2026-11-05"),
            (2, "2026-11-20", Some(0), "Journal November > 2026-11-20"),
        ]
    );
}

#[test]
fn unlinked_mentions_finds_explicit_overview_target_while_skipping_in_vault_wide_scan() {
    let fx = Fx::new();
    fx.write(
        "Projects/Wissensbank/00 Overview.md",
        "---\ntype: overview\nstatus: active\n---\n# Wissensbank\n\nProjektübersicht.\n",
    );
    fx.write(
        "Projects/Generic/00 Overview.md",
        "---\ntype: overview\nstatus: active\n---\n# 00 Overview\n\nGenerischer Titel.\n",
    );
    fx.write(
        "Projects/Other/Note.md",
        "---\ntype: topic\nstatus: active\n---\n# Notiz\n\nDie Wissensbank wird hier ohne Link erwähnt, ebenso 00 Overview.\n",
    );
    let (_v, conn) = fx.synced_conn();

    // Vault-weiter Scan überspringt Übersichten weiterhin (kein Rauschen)
    let vault_wide = unlinked_mentions(&conn, &fx.vault, None, None).unwrap();
    assert!(!vault_wide.iter().any(|m| m.target_path.is_overview()), "{vault_wide:?}");

    // Gezielter Aufruf für eine Übersicht mit echtem Projekttitel findet die unverlinkte Erwähnung
    let wb_ov = nid(&conn, "Projects/Wissensbank/00 Overview.md");
    let targeted = unlinked_mentions(&conn, &fx.vault, Some(wb_ov), None).unwrap();
    assert_eq!(targeted.len(), 1, "{targeted:?}");
    assert_eq!(targeted[0].source_path.as_str(), "Projects/Other/Note.md");
    assert_eq!(targeted[0].matched_text, "Wissensbank");

    // Übersicht mit reinem Titel "00 Overview" erzeugt weiter keinen Treffer
    let gen_ov = nid(&conn, "Projects/Generic/00 Overview.md");
    let gen_hits = unlinked_mentions(&conn, &fx.vault, Some(gen_ov), None).unwrap();
    assert!(gen_hits.is_empty(), "{gen_hits:?}");
}
