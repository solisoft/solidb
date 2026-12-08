//! `CONNECTED_COMPONENTS`, `BETWEENNESS`, `CLOSENESS` and `TRIANGLE_COUNT`:
//! measures of the graph an edge collection draws, next to `PAGERANK` and
//! `DEGREE_CENTRALITY`.
//!
//! Each reads the whole edge collection (`_from`, `_to`), as PAGERANK does,
//! and answers one row per node. The measures themselves are in
//! [`crate::graph::analytics`].

use super::{check_options, opt_bool, opt_u64};
use crate::error::{DbError, DbResult};
use crate::graph::analytics::Adjacency;
use crate::sdbql::executor::QueryExecutor;
use serde_json::{json, Value};

/// Most steps a centrality takes — the nodes it starts from, times the
/// nodes and edges each start walks. Past it the query would hold a core
/// for minutes with nothing to stop it.
const MAX_GRAPH_WORK: u64 = 2_000_000_000;

/// What walking the graph from `sources` nodes costs.
fn work(graph: &Adjacency, sources: usize, directed: bool) -> u64 {
    let edges = if directed {
        graph.edges()
    } else {
        2 * graph.edges()
    };
    (sources as u64).saturating_mul((graph.len() + edges) as u64)
}

/// `rows` by score, highest first; equal scores in node order (the order
/// the rows come in). Then the first `limit`.
fn ranked(mut rows: Vec<(f64, Value)>, limit: Option<u64>) -> Value {
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    let limit = limit.map_or(usize::MAX, |l| usize::try_from(l).unwrap_or(usize::MAX));
    Value::Array(rows.into_iter().take(limit).map(|(_, row)| row).collect())
}

impl<'a> QueryExecutor<'a> {
    /// The graph of the edge collection a measure is called on, and the
    /// options it was given (only `allowed` ones).
    fn measured_graph<'v>(
        &self,
        name: &str,
        args: &'v [Value],
        allowed: &[&str],
    ) -> DbResult<(Adjacency, Option<&'v Value>)> {
        if args.is_empty() || args.len() > 2 {
            return Err(DbError::BadRequest(format!(
                "{name} requires 1-2 args: edge_collection, [options]"
            )));
        }
        let edge_name = args[0].as_str().ok_or_else(|| {
            DbError::BadRequest(format!("{name}: edge_collection must be string"))
        })?;
        let opts = args.get(1);
        check_options(opts, &[allowed], name)?;
        let edge_coll = self.get_collection(edge_name)?;
        let mut edges = Vec::new();
        for edge in self.scan_bounded(&edge_coll)? {
            if let (Some(from), Some(to)) = (
                edge.get("_from").and_then(Value::as_str),
                edge.get("_to").and_then(Value::as_str),
            ) {
                edges.push((from.to_string(), to.to_string()));
            }
        }
        Ok((Adjacency::new(&edges), opts))
    }

    /// `CONNECTED_COMPONENTS(edge_collection, [options])`: the groups of
    /// nodes joined by edges, whichever way the edges go — `[{node,
    /// component, size}]`, the largest component first. A component is
    /// named after the first of its nodes in `_id` order. Option: `limit`.
    pub fn eval_connected_components(&self, args: &[Value]) -> DbResult<Value> {
        const NAME: &str = "CONNECTED_COMPONENTS";
        let (graph, opts) = self.measured_graph(NAME, args, &["limit"])?;
        let limit = opt_u64(opts, "limit", NAME)?;
        let component = graph.components();
        let mut size = vec![0_u64; graph.len()];
        for label in &component {
            size[*label as usize] += 1;
        }
        // Largest first, then by the component's name; nodes in order.
        let mut nodes: Vec<usize> = (0..graph.len()).collect();
        nodes.sort_by_key(|node| {
            let label = component[*node];
            (std::cmp::Reverse(size[label as usize]), label, *node)
        });
        let limit = limit.map_or(usize::MAX, |l| usize::try_from(l).unwrap_or(usize::MAX));
        Ok(Value::Array(
            nodes
                .into_iter()
                .take(limit)
                .map(|node| {
                    let label = component[node] as usize;
                    json!({
                        "node": graph.names[node],
                        "component": graph.names[label],
                        "size": size[label],
                    })
                })
                .collect(),
        ))
    }

    /// `BETWEENNESS(edge_collection, [options])`: for each node, how many
    /// shortest paths between two other nodes pass through it — the
    /// brokers and bottlenecks of a graph. `[{node, score}]`, highest
    /// first.
    ///
    /// Options: `directed` (true by default: paths follow the edges; false
    /// to walk them both ways), `normalized` (false by default: true
    /// divides by the number of pairs, for a score from 0 to 1), `sample`
    /// (count paths from that many nodes only, for an estimate on a large
    /// graph: the same nodes on every call, and an estimate may pass 1
    /// when normalized), `limit`.
    pub fn eval_betweenness(&self, args: &[Value]) -> DbResult<Value> {
        const NAME: &str = "BETWEENNESS";
        let (graph, opts) =
            self.measured_graph(NAME, args, &["directed", "normalized", "sample", "limit"])?;
        let directed = opt_bool(opts, "directed", NAME)?.unwrap_or(true);
        let normalized = opt_bool(opts, "normalized", NAME)?.unwrap_or(false);
        let limit = opt_u64(opts, "limit", NAME)?;
        let sample = match opt_u64(opts, "sample", NAME)? {
            Some(0) => {
                return Err(DbError::BadRequest(format!(
                    "{NAME}: option 'sample' must be at least 1"
                )))
            }
            Some(sample) => usize::try_from(sample)
                .unwrap_or(usize::MAX)
                .min(graph.len()),
            None => graph.len(),
        };
        if work(&graph, sample, directed) > MAX_GRAPH_WORK {
            let most = MAX_GRAPH_WORK / work(&graph, 1, directed).max(1);
            return Err(DbError::BadRequest(format!(
                "{NAME}: counting the paths from {sample} nodes of a graph of {} nodes and {} \
                 edges is too much work: pass {{sample: n}}, {most} at most here",
                graph.len(),
                graph.edges()
            )));
        }
        let scores = graph.betweenness(directed, &graph.sample(sample));
        let scale = if normalized {
            graph.betweenness_scale(directed)
        } else {
            1.0
        };
        let rows = scores
            .into_iter()
            .zip(&graph.names)
            .map(|(score, node)| {
                let score = score / scale;
                (score, json!({"node": node, "score": score}))
            })
            .collect();
        Ok(ranked(rows, limit))
    }

    /// `CLOSENESS(edge_collection, [options])`: for each node, how near
    /// the rest of the graph is — the inverse of its average distance to
    /// the nodes it reaches, times the share of the graph it reaches; from
    /// 0 (reaches nothing) to 1 (one step from every other). `[{node,
    /// score}]`, highest first.
    ///
    /// Options: `directed` (true by default: distances follow the edges
    /// out of the node; false to walk them both ways), `limit`.
    pub fn eval_closeness(&self, args: &[Value]) -> DbResult<Value> {
        const NAME: &str = "CLOSENESS";
        let (graph, opts) = self.measured_graph(NAME, args, &["directed", "limit"])?;
        let directed = opt_bool(opts, "directed", NAME)?.unwrap_or(true);
        let limit = opt_u64(opts, "limit", NAME)?;
        if work(&graph, graph.len(), directed) > MAX_GRAPH_WORK {
            return Err(DbError::BadRequest(format!(
                "{NAME}: a graph of {} nodes and {} edges is too large: the distances from \
                 every node are more work than a query may do",
                graph.len(),
                graph.edges()
            )));
        }
        let rows = graph
            .closeness(directed)
            .into_iter()
            .zip(&graph.names)
            .map(|(score, node)| (score, json!({"node": node, "score": score})))
            .collect();
        Ok(ranked(rows, limit))
    }

    /// `TRIANGLE_COUNT(edge_collection, [options])`: for each node, the
    /// triangles it is a corner of, and its clustering coefficient — the
    /// share of the pairs of its neighbours that are neighbours themselves
    /// (1: they all know each other; 0: none do, or it has fewer than two).
    /// The direction of edges is ignored. `[{node, triangles,
    /// coefficient}]`, most triangles first. Option: `limit`.
    pub fn eval_triangle_count(&self, args: &[Value]) -> DbResult<Value> {
        const NAME: &str = "TRIANGLE_COUNT";
        let (graph, opts) = self.measured_graph(NAME, args, &["limit"])?;
        let limit = opt_u64(opts, "limit", NAME)?;
        let rows = graph
            .triangles()
            .into_iter()
            .enumerate()
            .map(|(node, triangles)| {
                let degree = graph.degree(node) as f64;
                let coefficient = if degree >= 2.0 {
                    2.0 * triangles as f64 / (degree * (degree - 1.0))
                } else {
                    0.0
                };
                (
                    triangles as f64,
                    json!({
                        "node": graph.names[node],
                        "triangles": triangles,
                        "coefficient": coefficient,
                    }),
                )
            })
            .collect();
        Ok(ranked(rows, limit))
    }
}
