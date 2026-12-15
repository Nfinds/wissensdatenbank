//! Wissensgraph- und Entdeckungs-Engine für `wb-core` (UPG-03).
//!
//! Baut einen deterministischen gerichteten Graphen ([`NoteGraph`], intern auf
//! `petgraph::graph::DiGraph`) über alle indizierten Notizen und aufgelösten Links
//! (`links.status = 'ok'`, ohne Selbstschleifen) und bietet darauf:
//!
//! - [`ego_graph`] / [`NoteGraph::ego_graph`]: strukturierte 1–3-Hop-Nachbarschaft
//!   mit Kantendetails (`alias`, `#heading`, `heading_ok`, `breadcrumb`, `context`).
//! - [`shortest_path`] / [`NoteGraph::shortest_path`]: deterministischer kürzester
//!   Pfad (gerichtet oder ungerichtet) mit lexikografischem Gleichstands-Abbruch.
//! - [`pagerank`] / [`NoteGraph::pagerank`]: 100 % deterministische Power-Iteration
//!   über nach [`NotePath`] sortierte Knoten samt Cross-Project-Brückenwert.
//! - [`islands`] / [`NoteGraph::islands`]: schwach zusammenhängende Komponenten
//!   nicht-Journal-, nicht-Quellen-Notizen, die von keiner `00 Overview.md`
//!   gerichtet erreichbar sind (erkennt isolierte Zyklen).
//! - [`unlinked_mentions`]: Aho-Corasick-Scan (`ascii_case_insensitive`,
//!   `LeftmostLongest`) über Notiztitel und Aliase (`>= 4` Zeichen, ohne
//!   `00 Overview`, Journale und überholte Notizen) strikt außerhalb von
//!   `pulldown-cmark`-Code-/Linkbereichen und Wikilinks per O(N)-Cursor mit
//!   Wortgrenzenprüfung.
//! - [`related_notes`]: hybride Ähnlichkeit aus Top-30-IDF-TF-IDF-Kosinus (`0.60`),
//!   bibliografischer Kopplung & Co-Citation-Jaccard (`0.25`) sowie 2-Hop-Nähe
//!   (`0.15`) mit nachvollziehbarer Aufschlüsselung.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::Path;

use aho_corasick::{AhoCorasick, MatchKind};
use petgraph::Direction;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;
use pulldown_cmark::{Event, Parser, Tag};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::frontmatter;
use crate::index::split_list;
use crate::links;
use crate::markdown;
use crate::model::{LinkSyntax, NotePath, NoteStatus, NoteType};
use crate::note;
use crate::text::{fold, is_stopword, truncate_chars};

/// Standard-Dämpfungsfaktor für [`pagerank`].
pub const DEFAULT_PAGERANK_DAMPING: f64 = 0.85;
/// Standard-Iterationszahl für [`pagerank`].
pub const DEFAULT_PAGERANK_ITERS: usize = 50;
/// Maximale Zahl der höchsten-IDF-Terme der Quellnotiz in [`related_notes`].
pub const RELATED_TOP_TERMS: usize = 30;
/// Gewicht des TF-IDF-Kosinus in [`related_notes`].
pub const RELATED_TERM_WEIGHT: f64 = 0.60;
/// Gewicht der bibliografischen Kopplung & Co-Citation-Jaccard in [`related_notes`].
pub const RELATED_LINK_WEIGHT: f64 = 0.25;
/// Gewicht der 2-Hop-Graphnähe in [`related_notes`].
pub const RELATED_HOP_WEIGHT: f64 = 0.15;
/// Mindestlänge (in Unicode-Zeichen) für Titel-/Alias-Muster in [`unlinked_mentions`].
pub const MIN_MENTION_PATTERN_LEN: usize = 4;

/// Traversierungsrichtung für [`ego_graph`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LinkDir {
    /// Nur ausgehende Links folgen.
    Out,
    /// Nur eingehende Links (Backlinks) folgen.
    In,
    /// Ausgehende und eingehende Links folgen.
    #[default]
    Both,
}

impl LinkDir {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkDir::Out => "out",
            LinkDir::In => "in",
            LinkDir::Both => "both",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "out" | "outgoing" => Some(LinkDir::Out),
            "in" | "incoming" => Some(LinkDir::In),
            "both" | "all" => Some(LinkDir::Both),
            _ => None,
        }
    }
}

impl fmt::Display for LinkDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Tatsächliche Kantenrichtung eines einzelnen Hops relativ zum Elternknoten im [`EgoGraph`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgeDir {
    /// Elternknoten verlinkt auf den Zielknoten (`from -> node`).
    Out,
    /// Zielknoten verlinkt auf den Elternknoten (`node -> from`).
    In,
}

impl EdgeDir {
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeDir::Out => "out",
            EdgeDir::In => "in",
        }
    }
}

impl fmt::Display for EdgeDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Knoten im Wissensgraph (`notes`-Tabelle).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: i64,
    pub path: NotePath,
    pub title: String,
    pub note_type: NoteType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<NoteStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flagged_stale: Option<String>,
}

/// Gerichtete, aufgelöste Linkkante im Wissensgraph (`links`-Tabelle, ohne Selbstschleifen).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphEdge {
    pub line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    pub heading_ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub breadcrumb: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
    #[serde(default)]
    pub syntax: LinkSyntax,
}

/// Ein einzelner erreichter Knoten in [`EgoGraph`] samt Kantenkontext.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgoHop {
    pub node: GraphNode,
    /// Hop-Abstand von `root` (`1..=3`).
    pub distance: u8,
    /// Kantenrichtung relativ zum Vorgänger `from`.
    pub direction: EdgeDir,
    /// Pfad des Knotens bei `distance - 1`, über den dieser Knoten entdeckt wurde.
    pub from: NotePath,
    /// 1-basierte Zeile des Links in der verlinkenden Notiz.
    pub line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,
    pub heading_ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub breadcrumb: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
    #[serde(default)]
    pub syntax: LinkSyntax,
}

/// Ergebnis von [`ego_graph`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgoGraph {
    pub root: GraphNode,
    /// Angewendete Tiefe (geklemmt auf `1..=3`).
    pub depth: u8,
    pub direction: LinkDir,
    /// Erreichte Knoten, deterministisch sortiert nach `(distance, node.path)`.
    pub hops: Vec<EgoHop>,
}

/// Ergebniszeile von [`pagerank`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RankEntry {
    pub node: GraphNode,
    /// Deterministischer PageRank-Wert (Summe über den Gesamtgraph = `1.0`).
    pub score: f64,
    /// Cross-Project-Brückenwert (`0.0`, wenn der Knoten keine >= 2 Projekte verbindet).
    pub bridge_score: f64,
    /// Zahl der verschiedenen eingehenden Nachbarn (ohne Selbstschleifen).
    pub in_degree: u32,
    /// Zahl der verschiedenen ausgehenden Nachbarn (ohne Selbstschleifen).
    pub out_degree: u32,
    /// Zahl der verschiedenen ungerichteten Nachbarn in fremden Projekten (bzw. Projekten bei projektfreien Brücken).
    pub cross_project_links: u32,
    /// Sortierte Namen der durch diesen Knoten verbundenen Projekte (leer, falls < 2 Projekte).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bridged_projects: Vec<String>,
}

/// Eine von keiner `00 Overview.md` gerichtet erreichbare Zusammenhangskomponente ([`islands`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IslandComponent {
    /// Knoten dieser Insel, sortiert nach [`NotePath`].
    pub nodes: Vec<GraphNode>,
    /// Zahl eindeutiger gerichteter Kanten innerhalb dieser Komponente.
    pub internal_edges: u32,
    /// `true`, wenn die gerichtete Komponente mindestens einen Zyklus enthält.
    pub has_cycle: bool,
}

/// Eine unverlinkte Text-Erwähnung einer Zielnotiz in einer Quellnotiz ([`unlinked_mentions`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnlinkedMention {
    pub source_id: i64,
    pub source_path: NotePath,
    pub source_title: String,
    pub target_id: i64,
    pub target_path: NotePath,
    pub target_title: String,
    /// 1-basierte Dateizeile.
    pub line: u32,
    /// Exakt gefundener Textausschnitt aus dem Notizkörper.
    pub matched_text: String,
    /// Getrimmte (und auf höchstens 200 Zeichen gekürzte) Kontextzeile.
    pub context: String,
}

/// Ein verwandter Treffer aus [`related_notes`] samt erklärbarer Aufschlüsselung.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RelatedHit {
    pub node: GraphNode,
    /// Gesamtscore `0.60 * term_score + 0.25 * link_score + 0.15 * hop_score`.
    pub score: f64,
    /// TF-IDF-Kosinus (`0.0..=1.0`) über die Top-30-IDF-Terme der Quellnotiz.
    pub term_score: f64,
    /// Gepoolte Jaccard-Ähnlichkeit aus bibliografischer Kopplung & Co-Citation (`0.0..=1.0`).
    pub link_score: f64,
    /// 2-Hop-Graphnähe (`1.0` bei 1 Hop, `0.5` bei 2 Hops, sonst `0.0`).
    pub hop_score: f64,
    /// Gemeinsame Top-IDF-Terme, absteigend nach TF-IDF-Beitrag sortiert.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_terms: Vec<String>,
    /// Gemeinsame verlinkte oder gemeinsam verlinkende Nachbarnotizen, nach [`NotePath`] sortiert.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_links: Vec<NotePath>,
}

/// Gerichteter Wissensgraph auf Basis von `petgraph::graph::DiGraph`.
///
/// Knoten werden deterministisch nach [`NotePath`] eingefügt; alle Kanten sind
/// aufgelöste Links (`status = 'ok'`) ohne Selbstschleifen (`src != dst`).
#[derive(Clone, Debug)]
pub struct NoteGraph {
    graph: DiGraph<GraphNode, GraphEdge>,
    id_to_idx: HashMap<i64, NodeIndex>,
    path_to_idx: HashMap<NotePath, NodeIndex>,
}

fn eq_project(a: &str, b: &str) -> bool {
    fold(a) == fold(b)
}

fn matches_project_filter(project: Option<&str>, filter: Option<&str>) -> bool {
    match filter {
        None => true,
        Some(want) => project.is_some_and(|p| eq_project(p, want)),
    }
}

fn note_not_found(note_id: i64) -> Error {
    Error::NotFound { what: "Notiz", query: note_id.to_string(), suggestions: Vec::new() }
}

/// Schlägt die interne SQLite-`notes.id` zu einem [`NotePath`] nach.
pub fn note_id_by_path(conn: &Connection, path: &NotePath) -> Result<i64> {
    conn.query_row("SELECT id FROM notes WHERE path = ?1", params![path.as_str()], |r| r.get(0))
        .optional()?
        .ok_or_else(|| Error::NotFound { what: "Notiz", query: path.to_string(), suggestions: Vec::new() })
}

impl NoteGraph {
    /// Lädt alle indizierten Notizen und aufgelösten Nicht-Selbst-Links deterministisch
    /// in einen [`DiGraph`].
    pub fn load(conn: &Connection) -> Result<Self> {
        let mut graph = DiGraph::<GraphNode, GraphEdge>::new();
        let mut id_to_idx = HashMap::new();
        let mut path_to_idx = HashMap::new();

        {
            let mut st = conn.prepare_cached(
                "SELECT id, path, title, ntype, project, status, flagged_stale, is_journal
                 FROM notes
                 ORDER BY path",
            )?;
            let rows = st.query_map([], |r| {
                let id: i64 = r.get(0)?;
                let path = NotePath::new(r.get::<_, String>(1)?);
                let title: String = r.get(2)?;
                let ntype_s: String = r.get(3)?;
                let project: Option<String> = r.get(4)?;
                let status_s: Option<String> = r.get(5)?;
                let flagged_stale: Option<String> = r.get(6)?;
                let is_journal: i64 = r.get(7)?;
                let note_type = if is_journal != 0 {
                    NoteType::Journal
                } else {
                    NoteType::parse(&ntype_s).unwrap_or(NoteType::Other)
                };
                let status = status_s.as_deref().and_then(NoteStatus::parse);
                Ok(GraphNode { id, path, title, note_type, project, status, flagged_stale })
            })?;
            for row in rows {
                let node = row?;
                let id = node.id;
                let path = node.path.clone();
                let idx = graph.add_node(node);
                id_to_idx.insert(id, idx);
                path_to_idx.insert(path, idx);
            }
        }

        {
            let mut st = conn.prepare_cached(
                "SELECT l.src, l.dst, l.line, l.alias, l.heading, l.heading_ok,
                        COALESCE(s.breadcrumb, ''), l.context, l.syntax
                 FROM links l
                 JOIN notes sn ON sn.id = l.src
                 JOIN notes dn ON dn.id = l.dst
                 LEFT JOIN sections s ON s.id = l.src_section_id
                 WHERE l.status = 'ok' AND l.dst IS NOT NULL AND l.src <> l.dst
                 ORDER BY sn.path, dn.path, l.line, l.id",
            )?;
            let rows = st.query_map([], |r| {
                let src: i64 = r.get(0)?;
                let dst: i64 = r.get(1)?;
                let line: u32 = r.get(2)?;
                let alias: Option<String> = r.get(3)?;
                let heading: Option<String> = r.get(4)?;
                let heading_ok: bool = r.get::<_, i64>(5)? != 0;
                let breadcrumb: String = r.get(6)?;
                let context_raw: String = r.get(7)?;
                let syntax_s: String = r.get(8)?;
                Ok((
                    src,
                    dst,
                    GraphEdge {
                        line,
                        alias,
                        heading,
                        heading_ok,
                        breadcrumb,
                        context: context_raw.trim().to_string(),
                        syntax: LinkSyntax::parse(&syntax_s),
                    },
                ))
            })?;
            for row in rows {
                let (src, dst, edge) = row?;
                if let (Some(&si), Some(&di)) = (id_to_idx.get(&src), id_to_idx.get(&dst)) {
                    graph.add_edge(si, di, edge);
                }
            }
        }

        Ok(NoteGraph { graph, id_to_idx, path_to_idx })
    }

    /// Direkter Lesezugriff auf den zugrunde liegenden `petgraph::graph::DiGraph`.
    pub fn graph(&self) -> &DiGraph<GraphNode, GraphEdge> {
        &self.graph
    }

    pub fn node_count(&self) -> usize {
        self.graph.node_count()
    }

    pub fn edge_count(&self) -> usize {
        self.graph.edge_count()
    }

    pub fn node(&self, note_id: i64) -> Option<&GraphNode> {
        self.id_to_idx.get(&note_id).map(|&idx| &self.graph[idx])
    }

    pub fn node_index(&self, note_id: i64) -> Option<NodeIndex> {
        self.id_to_idx.get(&note_id).copied()
    }

    pub fn node_by_path(&self, path: &NotePath) -> Option<&GraphNode> {
        self.path_to_idx.get(path).map(|&idx| &self.graph[idx])
    }

    /// Strukturierte 1–3-Hop-Nachbarschaft um `note_id` in Richtung `dir`.
    ///
    /// `depth` wird auf `1..=3` geklemmt. Jeder erreichte Nachbar erscheint höchstens
    /// einmal bei seinem minimalen Hop-Abstand; bei mehreren Wegen gewinnt deterministisch
    /// der lexikografisch kleinste Vorgängerpfad, `EdgeDir::Out` vor `EdgeDir::In` und
    /// die kleinste Zeilennummer.
    pub fn ego_graph(&self, note_id: i64, depth: u8, dir: LinkDir) -> Result<EgoGraph> {
        let root_idx = self.node_index(note_id).ok_or_else(|| note_not_found(note_id))?;
        let max_depth = depth.clamp(1, 3);
        let root = self.graph[root_idx].clone();

        let mut visited: HashSet<NodeIndex> = HashSet::new();
        visited.insert(root_idx);

        let mut frontier: Vec<NodeIndex> = vec![root_idx];
        let mut hops: Vec<EgoHop> = Vec::new();

        for dist in 1..=max_depth {
            if frontier.is_empty() {
                break;
            }
            frontier.sort_by(|&a, &b| self.graph[a].path.cmp(&self.graph[b].path));
            let mut next_frontier: Vec<NodeIndex> = Vec::new();

            for u in frontier {
                let from_path = &self.graph[u].path;
                let mut candidates: Vec<(NodeIndex, EdgeDir, &GraphEdge)> = Vec::new();

                if matches!(dir, LinkDir::Out | LinkDir::Both) {
                    for e in self.graph.edges_directed(u, Direction::Outgoing) {
                        let v = e.target();
                        if !visited.contains(&v) {
                            candidates.push((v, EdgeDir::Out, e.weight()));
                        }
                    }
                }
                if matches!(dir, LinkDir::In | LinkDir::Both) {
                    for e in self.graph.edges_directed(u, Direction::Incoming) {
                        let v = e.source();
                        if !visited.contains(&v) {
                            candidates.push((v, EdgeDir::In, e.weight()));
                        }
                    }
                }

                candidates.sort_by(|(va, da, ea), (vb, db, eb)| {
                    self.graph[*va]
                        .path
                        .cmp(&self.graph[*vb].path)
                        .then_with(|| da.cmp(db))
                        .then_with(|| ea.line.cmp(&eb.line))
                        .then_with(|| ea.heading.cmp(&eb.heading))
                        .then_with(|| ea.alias.cmp(&eb.alias))
                });

                for (v, edge_dir, edge) in candidates {
                    if !visited.insert(v) {
                        continue;
                    }
                    hops.push(EgoHop {
                        node: self.graph[v].clone(),
                        distance: dist,
                        direction: edge_dir,
                        from: from_path.clone(),
                        line: edge.line,
                        alias: edge.alias.clone(),
                        heading: edge.heading.clone(),
                        heading_ok: edge.heading_ok,
                        breadcrumb: edge.breadcrumb.clone(),
                        context: edge.context.clone(),
                        syntax: edge.syntax,
                    });
                    next_frontier.push(v);
                }
            }

            frontier = next_frontier;
        }

        hops.sort_by(|a, b| a.distance.cmp(&b.distance).then_with(|| a.node.path.cmp(&b.node.path)));
        Ok(EgoGraph { root, depth: max_depth, direction: dir, hops })
    }

    /// Deterministischer kürzester Pfad zwischen `src_id` und `dst_id` (gerichtet oder ungerichtet).
    ///
    /// Bei mehreren gleich langen Pfaden wird immer die lexikografisch kleinste Folge von
    /// [`NotePath`]s zurückgegeben. `src_id == dst_id` liefert `Ok(Some(vec![src]))`.
    pub fn shortest_path(&self, src_id: i64, dst_id: i64, undirected: bool) -> Result<Option<Vec<GraphNode>>> {
        let src_idx = self.node_index(src_id).ok_or_else(|| note_not_found(src_id))?;
        let dst_idx = self.node_index(dst_id).ok_or_else(|| note_not_found(dst_id))?;

        if src_idx == dst_idx {
            return Ok(Some(vec![self.graph[src_idx].clone()]));
        }

        let mut visited: HashSet<NodeIndex> = HashSet::new();
        let mut parent: HashMap<NodeIndex, NodeIndex> = HashMap::new();
        let mut queue: VecDeque<NodeIndex> = VecDeque::new();

        visited.insert(src_idx);
        queue.push_back(src_idx);

        let mut found = false;
        while let Some(u) = queue.pop_front() {
            let mut nbrs: Vec<NodeIndex> = self.graph.neighbors_directed(u, Direction::Outgoing).collect();
            if undirected {
                nbrs.extend(self.graph.neighbors_directed(u, Direction::Incoming));
            }
            nbrs.sort_by(|&a, &b| self.graph[a].path.cmp(&self.graph[b].path));
            nbrs.dedup();

            for v in nbrs {
                if !visited.insert(v) {
                    continue;
                }
                parent.insert(v, u);
                if v == dst_idx {
                    found = true;
                    break;
                }
                queue.push_back(v);
            }
            if found {
                break;
            }
        }

        if !found {
            return Ok(None);
        }

        let mut path_indices = Vec::new();
        let mut cur = dst_idx;
        path_indices.push(cur);
        while let Some(&prev) = parent.get(&cur) {
            path_indices.push(prev);
            if prev == src_idx {
                break;
            }
            cur = prev;
        }
        path_indices.reverse();

        Ok(Some(path_indices.into_iter().map(|i| self.graph[i].clone()).collect()))
    }

    /// 100 % deterministischer PageRank über alle Nicht-Journal-Notizen (Power-Iteration)
    /// plus Cross-Project-Brückenwert.
    ///
    /// Läuft immer auf dem vollständigen Nicht-Journal-Graph (damit projektübergreifende
    /// Autorität und Brückenwerte korrekt erhalten bleiben) und filtert die Ausgabe optional
    /// auf `project_filter`. Sortiert absteigend nach `score`, bei Gleichstand nach [`NotePath`].
    pub fn pagerank(&self, project_filter: Option<&str>, damping: f64, iters: usize) -> Vec<RankEntry> {
        let mut node_indices: Vec<NodeIndex> = self
            .graph
            .node_indices()
            .filter(|&idx| self.graph[idx].note_type != NoteType::Journal)
            .collect();
        node_indices.sort_by(|&a, &b| self.graph[a].path.cmp(&self.graph[b].path));

        let n = node_indices.len();
        if n == 0 {
            return Vec::new();
        }

        let d = if damping.is_nan() { DEFAULT_PAGERANK_DAMPING } else { damping.clamp(0.0, 1.0) };

        let mut pos_of: HashMap<NodeIndex, usize> = HashMap::with_capacity(n);
        for (pos, &idx) in node_indices.iter().enumerate() {
            pos_of.insert(idx, pos);
        }

        // Deduplizierte, aufsteigend nach NotePath-Position sortierte Adjazenzlisten
        // für bit-deterministische Fließkomma-Summation.
        let mut out_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut in_adj: Vec<Vec<usize>> = vec![Vec::new(); n];

        for (u_pos, &u_idx) in node_indices.iter().enumerate() {
            let mut outs: Vec<usize> = self
                .graph
                .neighbors_directed(u_idx, Direction::Outgoing)
                .filter_map(|v_idx| pos_of.get(&v_idx).copied())
                .filter(|&v_pos| v_pos != u_pos)
                .collect();
            outs.sort_unstable();
            outs.dedup();
            for &v_pos in &outs {
                in_adj[v_pos].push(u_pos);
            }
            out_adj[u_pos] = outs;
        }
        // `u_pos` wurde aufsteigend durchlaufen, `in_adj[v]` ist bereits streng aufsteigend sortiert.

        let nf = n as f64;
        let mut rank = vec![1.0 / nf; n];
        let mut next_rank = vec![0.0_f64; n];

        for _ in 0..iters {
            let mut dangling_sum = 0.0_f64;
            for (u_pos, outs) in out_adj.iter().enumerate() {
                if outs.is_empty() {
                    dangling_sum += rank[u_pos];
                }
            }
            let base = (1.0 - d) / nf + d * (dangling_sum / nf);
            for v_pos in 0..n {
                let mut acc = 0.0_f64;
                for &u_pos in &in_adj[v_pos] {
                    acc += rank[u_pos] / (out_adj[u_pos].len() as f64);
                }
                next_rank[v_pos] = base + d * acc;
            }
            std::mem::swap(&mut rank, &mut next_rank);
        }

        let mut entries = Vec::new();
        for (pos, &idx) in node_indices.iter().enumerate() {
            let node = &self.graph[idx];
            if !matches_project_filter(node.project.as_deref(), project_filter) {
                continue;
            }

            // Ungerichtete Nachbarn (dedupliziert) für den Cross-Project-Brückenwert.
            let mut undir: Vec<usize> = Vec::with_capacity(out_adj[pos].len() + in_adj[pos].len());
            undir.extend_from_slice(&out_adj[pos]);
            undir.extend_from_slice(&in_adj[pos]);
            undir.sort_unstable();
            undir.dedup();

            // Projekt-Set über `{self} ∪ neighbors(self)` (gefoldete Schlüssel für Eindeutigkeit).
            let mut proj_map: BTreeMap<String, String> = BTreeMap::new();
            if let Some(p) = node.project.as_deref() {
                proj_map.entry(fold(p)).or_insert_with(|| p.to_string());
            }
            for &nb in &undir {
                if let Some(p) = self.graph[node_indices[nb]].project.as_deref() {
                    proj_map.entry(fold(p)).or_insert_with(|| p.to_string());
                }
            }

            let score = rank[pos];
            let (bridge_score, cross_project_links, bridged_projects) = if proj_map.len() < 2 {
                (0.0, 0u32, Vec::new())
            } else {
                let cross_cnt = match node.project.as_deref() {
                    Some(own) => undir
                        .iter()
                        .filter(|&&nb| {
                            self.graph[node_indices[nb]]
                                .project
                                .as_deref()
                                .is_some_and(|op| !eq_project(op, own))
                        })
                        .count(),
                    None => undir
                        .iter()
                        .filter(|&&nb| self.graph[node_indices[nb]].project.is_some())
                        .count(),
                };
                let cross_ratio = (cross_cnt as f64) / (undir.len().max(1) as f64);
                let span_factor = 1.0 + ((proj_map.len() - 1) as f64).ln();
                let mut projs: Vec<String> = proj_map.into_values().collect();
                projs.sort();
                (score * cross_ratio * span_factor, cross_cnt as u32, projs)
            };

            entries.push(RankEntry {
                node: node.clone(),
                score,
                bridge_score,
                in_degree: in_adj[pos].len() as u32,
                out_degree: out_adj[pos].len() as u32,
                cross_project_links,
                bridged_projects,
            });
        }

        entries.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.node.path.cmp(&b.node.path)));
        entries
    }

    /// Schwach zusammenhängende Komponenten aus Nicht-Journal-, Nicht-Quellen-Notizen,
    /// die über gerichtete Kanten von keiner `00 Overview.md` aus erreichbar sind
    /// (erkennt isolierte Einzelnotizen, Teilbäume und isolierte Zyklen).
    ///
    /// Sortiert deterministisch nach `(nodes.len() DESC, nodes[0].path ASC)`.
    pub fn islands(&self, project_filter: Option<&str>) -> Vec<IslandComponent> {
        // 1. Gerichtete Erreichbarkeit ab allen `00 Overview.md` / `NoteType::Overview`
        //    über den gesamten Nicht-Journal-Graph bestimmen.
        let mut reachable: HashSet<NodeIndex> = HashSet::new();
        let mut queue: VecDeque<NodeIndex> = VecDeque::new();

        for idx in self.graph.node_indices() {
            let node = &self.graph[idx];
            if (node.path.is_overview() || node.note_type == NoteType::Overview) && reachable.insert(idx) {
                queue.push_back(idx);
            }
        }

        while let Some(u) = queue.pop_front() {
            for v in self.graph.neighbors_directed(u, Direction::Outgoing) {
                if self.graph[v].note_type == NoteType::Journal {
                    continue;
                }
                if reachable.insert(v) {
                    queue.push_back(v);
                }
            }
        }

        // 2. Unreachable Nicht-Journal-, Nicht-Quellen-Kandidaten (optional nach Projekt gefiltert).
        let mut candidates: Vec<NodeIndex> = self
            .graph
            .node_indices()
            .filter(|&idx| {
                let node = &self.graph[idx];
                !reachable.contains(&idx)
                    && !matches!(node.note_type, NoteType::Journal | NoteType::Source | NoteType::Overview)
                    && !node.path.is_overview()
                    && matches_project_filter(node.project.as_deref(), project_filter)
            })
            .collect();
        candidates.sort_by(|&a, &b| self.graph[a].path.cmp(&self.graph[b].path));

        let cand_set: HashSet<NodeIndex> = candidates.iter().copied().collect();

        // 3. Schwach zusammenhängende Komponenten im induzierten Teilgraphen von `cand_set`.
        let mut seen: HashSet<NodeIndex> = HashSet::new();
        let mut components: Vec<IslandComponent> = Vec::new();

        for start in candidates {
            if !seen.insert(start) {
                continue;
            }
            let mut comp_indices: Vec<NodeIndex> = Vec::new();
            let mut bfs: VecDeque<NodeIndex> = VecDeque::new();
            bfs.push_back(start);

            while let Some(u) = bfs.pop_front() {
                comp_indices.push(u);
                for v in self
                    .graph
                    .neighbors_directed(u, Direction::Outgoing)
                    .chain(self.graph.neighbors_directed(u, Direction::Incoming))
                {
                    if cand_set.contains(&v) && seen.insert(v) {
                        bfs.push_back(v);
                    }
                }
            }

            comp_indices.sort_by(|&a, &b| self.graph[a].path.cmp(&self.graph[b].path));
            let comp_set: HashSet<NodeIndex> = comp_indices.iter().copied().collect();

            // Eindeutige gerichtete Kanten innerhalb der Komponente + Zyklenerkennung (Kahn).
            let mut pos_in_comp: HashMap<NodeIndex, usize> = HashMap::with_capacity(comp_indices.len());
            for (p, &idx) in comp_indices.iter().enumerate() {
                pos_in_comp.insert(idx, p);
            }
            let m = comp_indices.len();
            let mut adj: Vec<Vec<usize>> = vec![Vec::new(); m];
            let mut indeg: Vec<usize> = vec![0; m];
            let mut internal_edges: u32 = 0;

            for (u_p, &u_idx) in comp_indices.iter().enumerate() {
                let mut outs: Vec<usize> = self
                    .graph
                    .neighbors_directed(u_idx, Direction::Outgoing)
                    .filter(|v_idx| comp_set.contains(v_idx))
                    .filter_map(|v_idx| pos_in_comp.get(&v_idx).copied())
                    .filter(|&v_p| v_p != u_p)
                    .collect();
                outs.sort_unstable();
                outs.dedup();
                internal_edges += outs.len() as u32;
                for &v_p in &outs {
                    indeg[v_p] += 1;
                }
                adj[u_p] = outs;
            }

            let mut kahn_q: VecDeque<usize> = indeg
                .iter()
                .enumerate()
                .filter_map(|(i, &d)| (d == 0).then_some(i))
                .collect();
            let mut topo_count = 0usize;
            while let Some(u) = kahn_q.pop_front() {
                topo_count += 1;
                for &v in &adj[u] {
                    indeg[v] -= 1;
                    if indeg[v] == 0 {
                        kahn_q.push_back(v);
                    }
                }
            }
            let has_cycle = topo_count < m;

            let nodes = comp_indices.into_iter().map(|idx| self.graph[idx].clone()).collect();
            components.push(IslandComponent { nodes, internal_edges, has_cycle });
        }

        components.sort_by(|a, b| {
            b.nodes
                .len()
                .cmp(&a.nodes.len())
                .then_with(|| a.nodes[0].path.cmp(&b.nodes[0].path))
        });
        components
    }
}

/// Lädt den [`NoteGraph`] aus `conn` und berechnet [`NoteGraph::ego_graph`].
pub fn ego_graph(conn: &Connection, note_id: i64, depth: u8, dir: LinkDir) -> Result<EgoGraph> {
    NoteGraph::load(conn)?.ego_graph(note_id, depth, dir)
}

/// Lädt den [`NoteGraph`] aus `conn` und berechnet [`NoteGraph::shortest_path`].
pub fn shortest_path(conn: &Connection, src_id: i64, dst_id: i64, undirected: bool) -> Result<Option<Vec<GraphNode>>> {
    NoteGraph::load(conn)?.shortest_path(src_id, dst_id, undirected)
}

/// Lädt den [`NoteGraph`] aus `conn` und berechnet [`NoteGraph::pagerank`].
pub fn pagerank(conn: &Connection, project_filter: Option<&str>, damping: f64, iters: usize) -> Result<Vec<RankEntry>> {
    Ok(NoteGraph::load(conn)?.pagerank(project_filter, damping, iters))
}

/// Lädt den [`NoteGraph`] aus `conn` und berechnet [`NoteGraph::islands`].
pub fn islands(conn: &Connection, project_filter: Option<&str>) -> Result<Vec<IslandComponent>> {
    Ok(NoteGraph::load(conn)?.islands(project_filter))
}

// ---------------- Unlinked Mentions ----------------

struct MentionNote {
    id: i64,
    path: NotePath,
    fs_path: String,
    title: String,
    note_type: NoteType,
    project: Option<String>,
    status: Option<NoteStatus>,
    aliases: Vec<String>,
}

fn normalize_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_unstable_by_key(|&(a, b)| (a, b));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        if a >= b {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && a <= last.1
        {
            last.1 = last.1.max(b);
            continue;
        }
        merged.push((a, b));
    }
    merged
}

type ByteRanges = Vec<(usize, usize)>;

/// Sammelt in einem `pulldown-cmark`-Durchlauf alle Code-Ausschlussbereiche (separat
/// für die Wikilink-Erkennung) sowie alle Markdown-Link-/Bildbereiche.
fn collect_markdown_exclusions(body: &str) -> (ByteRanges, ByteRanges) {
    let mut code_raw = Vec::new();
    let mut link_raw = Vec::new();
    for (ev, range) in Parser::new_ext(body, markdown::parser_options()).into_offset_iter() {
        if range.start >= range.end {
            continue;
        }
        match ev {
            Event::Start(Tag::CodeBlock(_)) | Event::Code(_) => {
                code_raw.push((range.start, range.end));
            }
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => {
                link_raw.push((range.start, range.end));
            }
            _ => {}
        }
    }
    (normalize_ranges(code_raw), normalize_ranges(link_raw))
}

fn body_line_starts(body: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, &b) in body.as_bytes().iter().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

#[inline]
fn is_boundary_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Sucht unverlinkte Text-Erwähnungen von Notiztiteln und Aliasen (`>= 4` Zeichen, ohne
/// `00 Overview`, Journale und überholte Notizen) in Notizkörpern unter `root`.
///
/// - Verwendet `aho_corasick::AhoCorasick` (`ascii_case_insensitive(true)`,
///   `MatchKind::LeftmostLongest`).
/// - Überspringt Frontmatter, `pulldown-cmark`-Codeblöcke/Inline-Code, bestehende
///   Markdown-Links/Bilder und Wikilinks per monoton vorrückendem O(N)-Cursor.
/// - Prüft Unicode-Wortgrenzen links und rechts jedes Treffers.
/// - Überspringt Selbsterwähnungen (`src == target`) sowie Paare `(src, target)`,
///   zwischen denen bereits ein aufgelöster Link in `links` existiert.
/// - Sortiert deterministisch nach `(source_path, line, target_path)`.
pub fn unlinked_mentions(
    conn: &Connection,
    root: &Path,
    target_note_id: Option<i64>,
    project_filter: Option<&str>,
) -> Result<Vec<UnlinkedMention>> {
    let notes: Vec<MentionNote> = {
        let mut st = conn.prepare_cached(
            "SELECT id, path, fs_path, title, ntype, project, status, aliases, is_journal
             FROM notes
             ORDER BY path",
        )?;
        let rows = st.query_map([], |r| {
            let is_journal: i64 = r.get(8)?;
            let ntype_s: String = r.get(4)?;
            let note_type = if is_journal != 0 {
                NoteType::Journal
            } else {
                NoteType::parse(&ntype_s).unwrap_or(NoteType::Other)
            };
            let status_s: Option<String> = r.get(6)?;
            Ok(MentionNote {
                id: r.get(0)?,
                path: NotePath::new(r.get::<_, String>(1)?),
                fs_path: r.get(2)?,
                title: r.get(3)?,
                note_type,
                project: r.get(5)?,
                status: status_s.as_deref().and_then(NoteStatus::parse),
                aliases: split_list(&r.get::<_, String>(7)?),
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };

    if let Some(tid) = target_note_id
        && !notes.iter().any(|n| n.id == tid)
    {
        return Err(note_not_found(tid));
    }

    // Muster aus Zielnotizen sammeln (dedupliziert nach ASCII-Kleinschreibung, damit
    // mehrdeutige Titel über verschiedene Notizen beide Ziele erhalten).
    let mut pattern_map: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, n) in notes.iter().enumerate() {
        let explicit_target = target_note_id == Some(n.id);
        if target_note_id.is_some() && !explicit_target {
            continue;
        }
        if n.note_type == NoteType::Journal
            || (!explicit_target && (n.note_type == NoteType::Overview || n.path.is_overview()))
            || n.status == Some(NoteStatus::Superseded)
        {
            continue;
        }
        let mut terms: Vec<&str> = Vec::with_capacity(1 + n.aliases.len());
        terms.push(n.title.as_str());
        for a in &n.aliases {
            terms.push(a.as_str());
        }
        for raw in terms {
            let t = raw.trim();
            if t.chars().count() < MIN_MENTION_PATTERN_LEN {
                continue;
            }
            if t.eq_ignore_ascii_case("00 overview") {
                continue;
            }
            let key = t.to_ascii_lowercase();
            let list = pattern_map.entry(key.clone()).or_default();
            if !list.contains(&idx) {
                list.push(idx);
            }
            // Auch Unicode-Kleinschreibung und Satzanfang-Großschreibung bei Umlauten aufnehmen
            // (z. B. `Übersichtskarte` ↔ `übersichtskarte`), da `ascii_case_insensitive` nur ASCII faltet.
            let uni = t.to_lowercase();
            if uni != key {
                let ulist = pattern_map.entry(uni).or_default();
                if !ulist.contains(&idx) {
                    ulist.push(idx);
                }
            }
            if let Some(first) = t.chars().next()
                && !first.is_ascii()
                && first.is_lowercase()
            {
                let mut cap: String = first.to_uppercase().collect();
                cap.push_str(&t[first.len_utf8()..].to_ascii_lowercase());
                let clist = pattern_map.entry(cap).or_default();
                if !clist.contains(&idx) {
                    clist.push(idx);
                }
            }
        }
    }

    if pattern_map.is_empty() {
        return Ok(Vec::new());
    }

    let mut patterns: Vec<String> = Vec::with_capacity(pattern_map.len());
    let mut pattern_targets: Vec<Vec<usize>> = Vec::with_capacity(pattern_map.len());
    for (pat, targets) in pattern_map {
        patterns.push(pat);
        pattern_targets.push(targets);
    }

    let ac = AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .match_kind(MatchKind::LeftmostLongest)
        .build(&patterns)
        .map_err(|e| Error::Usage { message: format!("Aho-Corasick-Automaton fehlgeschlagen: {e}"), hint: None })?;

    // Bereits existierende aufgelöste Links `(src, dst)` laden.
    let existing_links: HashSet<(i64, i64)> = {
        let mut st = conn.prepare_cached(
            "SELECT DISTINCT src, dst FROM links WHERE status = 'ok' AND dst IS NOT NULL AND src <> dst",
        )?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        let mut set = HashSet::new();
        for row in rows {
            set.insert(row?);
        }
        set
    };

    let mut mentions: Vec<UnlinkedMention> = Vec::new();

    for src in &notes {
        if src.note_type == NoteType::Journal || src.status == Some(NoteStatus::Superseded) {
            continue;
        }
        if !matches_project_filter(src.project.as_deref(), project_filter) {
            continue;
        }

        let full_path = root.join(&src.fs_path);
        let bytes = match std::fs::read(&full_path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(Error::io(&full_path, e)),
        };
        let (text, _, _) = note::decode(&bytes);
        let sp = frontmatter::split(&text);
        let body = &text[sp.body_offset..];
        if body.is_empty() {
            continue;
        }

        let (code_ranges, md_link_ranges) = collect_markdown_exclusions(body);
        let wikilinks = links::parse_wikilinks_with_ranges(body, 0, sp.body_line, &code_ranges);

        let mut excl_raw: Vec<(usize, usize)> =
            Vec::with_capacity(code_ranges.len() + md_link_ranges.len() + wikilinks.len());
        excl_raw.extend_from_slice(&code_ranges);
        excl_raw.extend_from_slice(&md_link_ranges);
        for wl in &wikilinks {
            excl_raw.push((wl.start, wl.end));
        }
        let excl = normalize_ranges(excl_raw);
        let line_starts = body_line_starts(body);

        let mut excl_idx = 0usize;
        let mut line_idx = 0usize;
        let mut seen_in_src: HashSet<(u32, i64)> = HashSet::new();

        for m in ac.find_iter(body) {
            let ms = m.start();
            let me = m.end();

            while excl_idx < excl.len() && excl[excl_idx].1 <= ms {
                excl_idx += 1;
            }
            if excl_idx < excl.len() && excl[excl_idx].0 < me {
                continue;
            }

            if !body.is_char_boundary(ms) || !body.is_char_boundary(me) {
                continue;
            }
            if ms > 0 && body[..ms].chars().next_back().is_some_and(is_boundary_word_char) {
                continue;
            }
            if me < body.len() && body[me..].chars().next().is_some_and(is_boundary_word_char) {
                continue;
            }

            while line_idx + 1 < line_starts.len() && line_starts[line_idx + 1] <= ms {
                line_idx += 1;
            }
            let line_no = sp.body_line + line_idx as u32;
            let lstart = line_starts[line_idx];
            let lend = line_starts.get(line_idx + 1).copied().unwrap_or(body.len());
            let raw_line = body[lstart..lend].trim_end_matches(['\n', '\r']).trim();
            let context = truncate_chars(raw_line, 200);
            let matched_text = body[ms..me].to_string();

            for &t_idx in &pattern_targets[m.pattern().as_usize()] {
                let target = &notes[t_idx];
                if target.id == src.id {
                    continue;
                }
                if existing_links.contains(&(src.id, target.id)) {
                    continue;
                }
                if !seen_in_src.insert((line_no, target.id)) {
                    continue;
                }
                mentions.push(UnlinkedMention {
                    source_id: src.id,
                    source_path: src.path.clone(),
                    source_title: src.title.clone(),
                    target_id: target.id,
                    target_path: target.path.clone(),
                    target_title: target.title.clone(),
                    line: line_no,
                    matched_text: matched_text.clone(),
                    context: context.clone(),
                });
            }
        }
    }

    mentions.sort_by(|a, b| {
        a.source_path
            .cmp(&b.source_path)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.target_path.cmp(&b.target_path))
    });
    Ok(mentions)
}

// ---------------- Related Notes ----------------

#[inline]
fn is_valid_related_term(tok: &str) -> bool {
    tok.chars().count() >= 2 && tok.chars().any(|c| c.is_alphabetic()) && !is_stopword(tok)
}

fn accumulate_tokens(target: &mut BTreeMap<String, f64>, text: &str, weight: f64) {
    for tok in text.split_whitespace() {
        if is_valid_related_term(tok) {
            *target.entry(tok.to_string()).or_insert(0.0) += weight;
        }
    }
}

fn fts_quote_term(term: &str) -> String {
    let cleaned: String = term.chars().filter(|&c| c != '"' && !c.is_control()).collect();
    format!("\"{cleaned}\"")
}

#[derive(Default, Clone, Copy)]
struct VocabCounts {
    note_doc: i64,
    heading_doc: i64,
    body_doc: i64,
}

impl VocabCounts {
    fn combined_df(self) -> i64 {
        (self.note_doc + self.heading_doc.max(self.body_doc)).max(1)
    }
}

fn load_vocab_counts(conn: &Connection, terms: &[String]) -> Result<HashMap<String, VocabCounts>> {
    let mut out: HashMap<String, VocabCounts> = HashMap::with_capacity(terms.len());
    if terms.is_empty() {
        return Ok(out);
    }

    for chunk in terms.chunks(400) {
        let qs = vec!["?"; chunk.len()].join(",");
        {
            let sql = format!("SELECT term, doc FROM note_vocab WHERE term IN ({qs})");
            let mut st = conn.prepare(&sql)?;
            let rows = st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (term, doc) = row?;
                out.entry(term).or_default().note_doc = doc;
            }
        }
        {
            let sql = format!(
                "SELECT term, col, doc FROM sec_vocab
                 WHERE col IN ('heading', 'body_exact') AND term IN ({qs})"
            );
            let mut st = conn.prepare(&sql)?;
            let rows = st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
            })?;
            for row in rows {
                let (term, col, doc) = row?;
                let e = out.entry(term).or_default();
                if col == "heading" {
                    e.heading_doc = doc;
                } else if col == "body_exact" {
                    e.body_doc = doc;
                }
            }
        }
    }
    Ok(out)
}

#[inline]
fn smooth_idf(n_total: f64, df: i64) -> f64 {
    ((n_total + 1.0) / (df.max(1) as f64 + 1.0)).ln() + 1.0
}

#[inline]
fn sublinear_tf_idf(tf: f64, idf: f64) -> f64 {
    if tf <= 0.0 { 0.0 } else { (1.0 + tf.ln()) * idf }
}

/// Berechnet verwandte Notizen zu `note_id` über eine deterministische Hybrid-Formel:
///
/// `score = 0.60 * term_score + 0.25 * link_score + 0.15 * hop_score`
///
/// - `term_score`: TF-IDF-Kosinus über die Top-30-IDF-Terme der Quellnotiz (saubere
///   Index-Tokens aus `note_fts` und `sec_fts`, ohne Füllwörter).
/// - `link_score`: gepoolte Jaccard-Ähnlichkeit aus bibliografischer Kopplung
///   (gemeinsame ausgehende Ziele) und Co-Citation (gemeinsame eingehende Quellen).
/// - `hop_score`: ungerichtete 2-Hop-Graphnähe (`1.0` für 1 Hop, `0.5` für 2 Hops, sonst `0.0`).
///
/// Schließt `note_id` selbst, [`NoteType::Journal`] sowie überholte Notizen
/// (`status: superseded`) aus — außer die Quellnotiz selbst ist überholt.
/// Sortiert absteigend nach `score` mit deterministischem Gleichstands-Abbruch nach [`NotePath`].
pub fn related_notes(conn: &Connection, note_id: i64, limit: usize) -> Result<Vec<RelatedHit>> {
    // 1. Alle Notizen (als GraphNode) laden und Quellnotiz validieren.
    let mut nodes_by_id: HashMap<i64, GraphNode> = HashMap::new();
    {
        let mut st = conn.prepare_cached(
            "SELECT id, path, title, ntype, project, status, flagged_stale, is_journal
             FROM notes
             ORDER BY path",
        )?;
        let rows = st.query_map([], |r| {
            let is_journal: i64 = r.get(7)?;
            let ntype_s: String = r.get(3)?;
            let note_type = if is_journal != 0 {
                NoteType::Journal
            } else {
                NoteType::parse(&ntype_s).unwrap_or(NoteType::Other)
            };
            let status_s: Option<String> = r.get(5)?;
            Ok(GraphNode {
                id: r.get(0)?,
                path: NotePath::new(r.get::<_, String>(1)?),
                title: r.get(2)?,
                note_type,
                project: r.get(4)?,
                status: status_s.as_deref().and_then(NoteStatus::parse),
                flagged_stale: r.get(6)?,
            })
        })?;
        for row in rows {
            let n = row?;
            nodes_by_id.insert(n.id, n);
        }
    }

    let Some(src_node) = nodes_by_id.get(&note_id).cloned() else {
        return Err(note_not_found(note_id));
    };
    if limit == 0 {
        return Ok(Vec::new());
    }

    let src_is_superseded = src_node.status == Some(NoteStatus::Superseded);
    let is_eligible_candidate = |cand: &GraphNode| -> bool {
        cand.id != note_id
            && cand.note_type != NoteType::Journal
            && (src_is_superseded || cand.status != Some(NoteStatus::Superseded))
    };

    // 2. Linkgraph für bibliografische Kopplung, Co-Citation und 2-Hop-Nähe laden.
    let mut out_links: HashMap<i64, HashSet<i64>> = HashMap::new();
    let mut in_links: HashMap<i64, HashSet<i64>> = HashMap::new();
    {
        let mut st = conn.prepare_cached(
            "SELECT DISTINCT src, dst FROM links WHERE status = 'ok' AND dst IS NOT NULL AND src <> dst",
        )?;
        let rows = st.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (s, d) = row?;
            if nodes_by_id.get(&s).is_some_and(|n| n.note_type != NoteType::Journal)
                && nodes_by_id.get(&d).is_some_and(|n| n.note_type != NoteType::Journal)
            {
                out_links.entry(s).or_default().insert(d);
                in_links.entry(d).or_default().insert(s);
            }
        }
    }

    // 1-Hop- und 2-Hop-ungerichtete Nachbarschaft von `note_id`.
    let empty_set: HashSet<i64> = HashSet::new();
    let src_out = out_links.get(&note_id).unwrap_or(&empty_set);
    let src_in = in_links.get(&note_id).unwrap_or(&empty_set);

    let mut hop1: HashSet<i64> = HashSet::new();
    hop1.extend(src_out.iter().copied());
    hop1.extend(src_in.iter().copied());
    hop1.remove(&note_id);

    let mut hop2: HashSet<i64> = HashSet::new();
    for &mid in &hop1 {
        if let Some(outs) = out_links.get(&mid) {
            for &v in outs {
                if v != note_id && !hop1.contains(&v) {
                    hop2.insert(v);
                }
            }
        }
        if let Some(ins) = in_links.get(&mid) {
            for &v in ins {
                if v != note_id && !hop1.contains(&v) {
                    hop2.insert(v);
                }
            }
        }
    }

    // 3. Saubere Index-Tokens der Quellnotiz aus `note_fts` und `sec_fts` extrahieren.
    let mut src_tf: BTreeMap<String, f64> = BTreeMap::new();
    let mut src_in_note_fts: HashSet<String> = HashSet::new();
    let mut src_heading_sec_df: HashMap<String, i64> = HashMap::new();
    let mut src_body_sec_df: HashMap<String, i64> = HashMap::new();

    if src_node.note_type != NoteType::Journal {
        if let Some((title, aliases, path_col, summary, tags)) = conn
            .query_row(
                "SELECT title, aliases, path, summary, tags FROM note_fts WHERE rowid = ?1",
                params![note_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                },
            )
            .optional()?
        {
            accumulate_tokens(&mut src_tf, &title, 2.0);
            accumulate_tokens(&mut src_tf, &aliases, 2.0);
            accumulate_tokens(&mut src_tf, &tags, 2.0);
            accumulate_tokens(&mut src_tf, &summary, 1.0);
            for col in [&title, &aliases, &path_col, &summary, &tags] {
                for tok in col.split_whitespace() {
                    if is_valid_related_term(tok) {
                        src_in_note_fts.insert(tok.to_string());
                    }
                }
            }
        }

        let mut st = conn.prepare_cached(
            "SELECT f.heading, f.body_exact
             FROM sec_fts f
             JOIN sections s ON s.id = f.rowid
             WHERE s.note_id = ?1",
        )?;
        let rows = st.query_map(params![note_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (heading, body_exact) = row?;
            accumulate_tokens(&mut src_tf, &heading, 2.0);
            accumulate_tokens(&mut src_tf, &body_exact, 1.0);

            let mut h_seen: HashSet<&str> = HashSet::new();
            for tok in heading.split_whitespace() {
                if is_valid_related_term(tok) && h_seen.insert(tok) {
                    *src_heading_sec_df.entry(tok.to_string()).or_insert(0) += 1;
                }
            }
            let mut b_seen: HashSet<&str> = HashSet::new();
            for tok in body_exact.split_whitespace() {
                if is_valid_related_term(tok) && b_seen.insert(tok) {
                    *src_body_sec_df.entry(tok.to_string()).or_insert(0) += 1;
                }
            }
        }
    }

    let n_note: i64 = conn.query_row("SELECT count(*) FROM note_fts", [], |r| r.get(0))?;
    let n_sec: i64 = conn.query_row("SELECT count(*) FROM sec_fts", [], |r| r.get(0))?;
    let n_total = (n_note + n_sec).max(1) as f64;

    // Top-30 höchste-IDF-Terme der Quellnotiz auswählen (Terme, die in mindestens einer
    // anderen Notiz vorkommen, haben bei > 30 Termen Vorrang, damit Einzel-IDs die 30 Slots
    // nicht verdrängen).
    let src_terms_list: Vec<String> = src_tf.keys().cloned().collect();
    let mut vocab = load_vocab_counts(conn, &src_terms_list)?;

    let mut ranked_src_terms: Vec<(String, bool, f64, f64)> = src_tf
        .iter()
        .map(|(term, &tf)| {
            let vc = vocab.get(term).copied().unwrap_or_default();
            let idf = smooth_idf(n_total, vc.combined_df());
            let own_note_df = i64::from(src_in_note_fts.contains(term));
            let own_h_df = src_heading_sec_df.get(term).copied().unwrap_or(0);
            let own_b_df = src_body_sec_df.get(term).copied().unwrap_or(0);
            let exists_elsewhere = vc.note_doc > own_note_df || vc.heading_doc > own_h_df || vc.body_doc > own_b_df;
            (term.clone(), exists_elsewhere, idf, tf)
        })
        .collect();

    if ranked_src_terms.len() > RELATED_TOP_TERMS {
        ranked_src_terms.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.total_cmp(&a.2))
                .then_with(|| b.3.total_cmp(&a.3))
                .then_with(|| a.0.cmp(&b.0))
        });
        ranked_src_terms.truncate(RELATED_TOP_TERMS);
    } else {
        ranked_src_terms.sort_by(|a, b| {
            b.2.total_cmp(&a.2)
                .then_with(|| b.3.total_cmp(&a.3))
                .then_with(|| a.0.cmp(&b.0))
        });
    }

    let mut src_weights: HashMap<String, f64> = HashMap::with_capacity(ranked_src_terms.len());
    let mut src_norm_sq = 0.0_f64;
    for (term, _, idf, tf) in &ranked_src_terms {
        let w = sublinear_tf_idf(*tf, *idf);
        src_norm_sq += w * w;
        src_weights.insert(term.clone(), w);
    }
    let src_norm = src_norm_sq.sqrt();

    // 4. Kandidatenmenge: FTS5-Treffer der Top-30-Terme ∪ 1-/2-Hop-Nachbarn.
    let mut candidate_ids: BTreeSet<i64> = BTreeSet::new();
    for &id in hop1.iter().chain(hop2.iter()) {
        if nodes_by_id.get(&id).is_some_and(is_eligible_candidate) {
            candidate_ids.insert(id);
        }
    }

    if !ranked_src_terms.is_empty() {
        let or_expr = ranked_src_terms
            .iter()
            .map(|(t, _, _, _)| fts_quote_term(t))
            .collect::<Vec<_>>()
            .join(" OR ");

        let sec_match = format!("{{heading body_exact}} : ({or_expr})");
        {
            let mut st = conn.prepare_cached(
                "SELECT DISTINCT s.note_id
                 FROM sec_fts f
                 JOIN sections s ON s.id = f.rowid
                 WHERE sec_fts MATCH ?1",
            )?;
            let rows = st.query_map(params![sec_match], |r| r.get::<_, i64>(0))?;
            for row in rows {
                let cid = row?;
                if nodes_by_id.get(&cid).is_some_and(is_eligible_candidate) {
                    candidate_ids.insert(cid);
                }
            }
        }

        let note_match = format!("{{title aliases summary tags}} : ({or_expr})");
        {
            let mut st = conn.prepare_cached("SELECT rowid FROM note_fts WHERE note_fts MATCH ?1")?;
            let rows = st.query_map(params![note_match], |r| r.get::<_, i64>(0))?;
            for row in rows {
                let cid = row?;
                if nodes_by_id.get(&cid).is_some_and(is_eligible_candidate) {
                    candidate_ids.insert(cid);
                }
            }
        }
    }

    if candidate_ids.is_empty() {
        return Ok(Vec::new());
    }

    // 5. Tokenfrequenzen aller Kandidaten aus `note_fts` und `sec_fts` in Batches laden.
    let cand_id_vec: Vec<i64> = candidate_ids.iter().copied().collect();
    let mut cand_tfs: HashMap<i64, BTreeMap<String, f64>> = HashMap::with_capacity(cand_id_vec.len());

    if !ranked_src_terms.is_empty() {
        for chunk in cand_id_vec.chunks(400) {
            let qs = vec!["?"; chunk.len()].join(",");
            {
                let sql = format!("SELECT rowid, title, aliases, summary, tags FROM note_fts WHERE rowid IN ({qs})");
                let mut st = conn.prepare(&sql)?;
                let rows = st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })?;
                for row in rows {
                    let (cid, title, aliases, summary, tags) = row?;
                    let tf = cand_tfs.entry(cid).or_default();
                    accumulate_tokens(tf, &title, 2.0);
                    accumulate_tokens(tf, &aliases, 2.0);
                    accumulate_tokens(tf, &tags, 2.0);
                    accumulate_tokens(tf, &summary, 1.0);
                }
            }
            {
                let sql = format!(
                    "SELECT s.note_id, f.heading, f.body_exact
                     FROM sec_fts f
                     JOIN sections s ON s.id = f.rowid
                     WHERE s.note_id IN ({qs})"
                );
                let mut st = conn.prepare(&sql)?;
                let rows = st.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                })?;
                for row in rows {
                    let (cid, heading, body_exact) = row?;
                    let tf = cand_tfs.entry(cid).or_default();
                    accumulate_tokens(tf, &heading, 2.0);
                    accumulate_tokens(tf, &body_exact, 1.0);
                }
            }
        }

        // Fehlende Vokabular-DFs für die Normierung `||vec(cand)||` nachladen.
        let mut missing_terms: Vec<String> = Vec::new();
        let mut seen_missing: HashSet<String> = HashSet::new();
        for tf_map in cand_tfs.values() {
            for term in tf_map.keys() {
                if !vocab.contains_key(term) && seen_missing.insert(term.clone()) {
                    missing_terms.push(term.clone());
                }
            }
        }
        if !missing_terms.is_empty() {
            let extra = load_vocab_counts(conn, &missing_terms)?;
            vocab.extend(extra);
        }
    }

    // 6. Hybrid-Score je Kandidat berechnen.
    let mut hits: Vec<RelatedHit> = Vec::with_capacity(cand_id_vec.len());

    for cid in cand_id_vec {
        let Some(cand_node) = nodes_by_id.get(&cid) else { continue };

        // (a) TF-IDF-Kosinus (0.60)
        let mut term_score = 0.0_f64;
        let mut shared_term_contrib: Vec<(String, f64)> = Vec::new();
        if src_norm > 0.0
            && let Some(ctf) = cand_tfs.get(&cid)
        {
            let mut dot = 0.0_f64;
            let mut cand_norm_sq = 0.0_f64;
            for (term, &tf) in ctf {
                let df = vocab.get(term).copied().unwrap_or_default().combined_df();
                let idf = smooth_idf(n_total, df);
                let cw = sublinear_tf_idf(tf, idf);
                cand_norm_sq += cw * cw;
                if let Some(&sw) = src_weights.get(term) {
                    let contrib = sw * cw;
                    dot += contrib;
                    shared_term_contrib.push((term.clone(), contrib));
                }
            }
            let cand_norm = cand_norm_sq.sqrt();
            if cand_norm > 0.0 && dot > 0.0 {
                term_score = (dot / (src_norm * cand_norm)).clamp(0.0, 1.0);
            }
        }
        shared_term_contrib.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let shared_terms: Vec<String> = shared_term_contrib.into_iter().map(|(t, _)| t).collect();

        // (b) Bibliografische Kopplung & Co-Citation-Jaccard (0.25)
        let cand_out = out_links.get(&cid).unwrap_or(&empty_set);
        let cand_in = in_links.get(&cid).unwrap_or(&empty_set);

        let mut shared_link_ids: BTreeSet<i64> = BTreeSet::new();

        let mut bib_shared = 0usize;
        let mut bib_union_set: HashSet<i64> = HashSet::new();
        for &z in src_out {
            if z != cid {
                bib_union_set.insert(z);
                if cand_out.contains(&z) {
                    bib_shared += 1;
                    shared_link_ids.insert(z);
                }
            }
        }
        for &z in cand_out {
            if z != note_id {
                bib_union_set.insert(z);
            }
        }
        let bib_union = bib_union_set.len();

        let mut cocite_shared = 0usize;
        let mut cocite_union_set: HashSet<i64> = HashSet::new();
        for &z in src_in {
            if z != cid {
                cocite_union_set.insert(z);
                if cand_in.contains(&z) {
                    cocite_shared += 1;
                    shared_link_ids.insert(z);
                }
            }
        }
        for &z in cand_in {
            if z != note_id {
                cocite_union_set.insert(z);
            }
        }
        let cocite_union = cocite_union_set.len();

        let total_union = bib_union + cocite_union;
        let link_score = if total_union > 0 {
            ((bib_shared + cocite_shared) as f64 / total_union as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let mut shared_links: Vec<NotePath> = shared_link_ids
            .into_iter()
            .filter_map(|id| nodes_by_id.get(&id).map(|n| n.path.clone()))
            .collect();
        shared_links.sort();

        // (c) 2-Hop-Graphnähe (0.15)
        let hop_score = if hop1.contains(&cid) {
            1.0
        } else if hop2.contains(&cid) {
            0.5
        } else {
            0.0
        };

        let score = RELATED_TERM_WEIGHT * term_score
            + RELATED_LINK_WEIGHT * link_score
            + RELATED_HOP_WEIGHT * hop_score;
        if score <= 0.0 {
            continue;
        }

        hits.push(RelatedHit {
            node: cand_node.clone(),
            score,
            term_score,
            link_score,
            hop_score,
            shared_terms,
            shared_links,
        });
    }

    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.node.path.cmp(&b.node.path)));
    hits.truncate(limit);
    Ok(hits)
}
