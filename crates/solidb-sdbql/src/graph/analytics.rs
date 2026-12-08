//! Graph measures over an edge list: connected components, betweenness and
//! closeness centrality, triangles and the clustering coefficient.
//!
//! Pure functions of the edges, so the same collection gives the same
//! answer every time: nodes are numbered in the order of their names, and
//! every tie is broken by that number. A graph here is simple — an edge
//! from a node to itself is left out and an edge given twice counts once.

use std::collections::{HashMap, VecDeque};

/// The nodes of an edge list, numbered in name order, and who each one
/// points to.
pub struct Adjacency {
    /// The name of each node; sorted.
    pub names: Vec<String>,
    /// For each node, the nodes its edges go to; sorted, each once.
    out: Vec<Vec<u32>>,
    /// For each node, the nodes it shares an edge with, whichever way the
    /// edge goes; sorted, each once.
    both: Vec<Vec<u32>>,
    /// Edges, each direction of a pair counting.
    edges: usize,
}

impl Adjacency {
    /// From `(from, to)` pairs.
    pub fn new(edges: &[(String, String)]) -> Self {
        let mut names: Vec<&str> = edges
            .iter()
            .flat_map(|(from, to)| [from.as_str(), to.as_str()])
            .collect();
        names.sort_unstable();
        names.dedup();
        let ids: HashMap<&str, u32> = names
            .iter()
            .enumerate()
            .map(|(id, name)| (*name, id as u32))
            .collect();
        let mut out = vec![Vec::new(); names.len()];
        let mut both = vec![Vec::new(); names.len()];
        for (from, to) in edges {
            let (from, to) = (ids[from.as_str()], ids[to.as_str()]);
            if from != to {
                out[from as usize].push(to);
                both[from as usize].push(to);
                both[to as usize].push(from);
            }
        }
        for list in out.iter_mut().chain(both.iter_mut()) {
            list.sort_unstable();
            list.dedup();
        }
        Self {
            edges: out.iter().map(Vec::len).sum(),
            names: names.into_iter().map(str::to_string).collect(),
            out,
            both,
        }
    }

    /// How many nodes.
    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// How many edges, a pair of opposite edges counting twice.
    pub fn edges(&self) -> usize {
        self.edges
    }

    /// How many nodes a node shares an edge with.
    pub fn degree(&self, node: usize) -> usize {
        self.both[node].len()
    }

    fn neighbors(&self, directed: bool) -> &[Vec<u32>] {
        if directed {
            &self.out
        } else {
            &self.both
        }
    }

    /// The component of each node — the nodes it is joined to by edges,
    /// whichever way they go — as the number of that component's first
    /// node.
    pub fn components(&self) -> Vec<u32> {
        const NONE: u32 = u32::MAX;
        let mut component = vec![NONE; self.len()];
        let mut queue = VecDeque::new();
        for start in 0..self.len() {
            if component[start] != NONE {
                continue;
            }
            component[start] = start as u32;
            queue.push_back(start);
            while let Some(node) = queue.pop_front() {
                for &next in &self.both[node] {
                    if component[next as usize] == NONE {
                        component[next as usize] = start as u32;
                        queue.push_back(next as usize);
                    }
                }
            }
        }
        component
    }

    /// Betweenness centrality (Brandes): for each node, how many shortest
    /// paths between two others go through it — a path counting for a
    /// fraction when several are as short. Edges are followed in their
    /// direction when `directed`; otherwise both ways, and a pair of nodes
    /// counts once.
    ///
    /// `sources` are the nodes paths are counted from: all of them for the
    /// exact measure, a sample for an estimate, which is scaled up to the
    /// whole.
    pub fn betweenness(&self, directed: bool, sources: &[u32]) -> Vec<f64> {
        let n = self.len();
        let neighbors = self.neighbors(directed);
        let mut score = vec![0.0; n];
        // Per source, reset for the nodes it reached only.
        let mut paths = vec![0.0_f64; n];
        let mut distance = vec![u32::MAX; n];
        let mut dependency = vec![0.0_f64; n];
        let mut before: Vec<Vec<u32>> = vec![Vec::new(); n];
        let mut reached: Vec<u32> = Vec::with_capacity(n);
        let mut queue = VecDeque::new();
        for &source in sources {
            paths[source as usize] = 1.0;
            distance[source as usize] = 0;
            queue.push_back(source);
            while let Some(node) = queue.pop_front() {
                reached.push(node);
                let further = distance[node as usize] + 1;
                for &next in &neighbors[node as usize] {
                    if distance[next as usize] == u32::MAX {
                        distance[next as usize] = further;
                        queue.push_back(next);
                    }
                    if distance[next as usize] == further {
                        paths[next as usize] += paths[node as usize];
                        before[next as usize].push(node);
                    }
                }
            }
            // From the furthest back: what each node passes on to those
            // before it on the shortest paths.
            for &node in reached.iter().rev() {
                let share = (1.0 + dependency[node as usize]) / paths[node as usize];
                for &previous in &before[node as usize] {
                    dependency[previous as usize] += paths[previous as usize] * share;
                }
                if node != source {
                    score[node as usize] += dependency[node as usize];
                }
            }
            for node in reached.drain(..) {
                paths[node as usize] = 0.0;
                distance[node as usize] = u32::MAX;
                dependency[node as usize] = 0.0;
                before[node as usize].clear();
            }
        }
        // Undirected, each pair was counted from both ends.
        let pairs = if directed { 1.0 } else { 0.5 };
        let sampled = if sources.is_empty() {
            1.0
        } else {
            n as f64 / sources.len() as f64
        };
        for s in &mut score {
            *s *= pairs * sampled;
        }
        score
    }

    /// What divides a betweenness to bring it between 0 and 1: the pairs of
    /// other nodes a node could be between.
    pub fn betweenness_scale(&self, directed: bool) -> f64 {
        let n = self.len() as f64;
        let pairs = (n - 1.0) * (n - 2.0);
        if pairs <= 0.0 {
            1.0
        } else if directed {
            pairs
        } else {
            pairs / 2.0
        }
    }

    /// Closeness centrality: for each node, how near the others are — the
    /// inverse of its average distance to the nodes it reaches, times the
    /// share of the graph it reaches (Wasserman and Faust), so that a node
    /// close to the two others of a small island does not outrank the
    /// centre of the mainland. 0 for a node that reaches nothing; 1 for one
    /// a step away from every other.
    pub fn closeness(&self, directed: bool) -> Vec<f64> {
        let n = self.len();
        let neighbors = self.neighbors(directed);
        let mut score = vec![0.0; n];
        let mut distance = vec![u32::MAX; n];
        let mut reached: Vec<u32> = Vec::with_capacity(n);
        let mut queue = VecDeque::new();
        for source in 0..n {
            distance[source] = 0;
            queue.push_back(source as u32);
            let mut total = 0_u64;
            while let Some(node) = queue.pop_front() {
                reached.push(node);
                total += u64::from(distance[node as usize]);
                for &next in &neighbors[node as usize] {
                    if distance[next as usize] == u32::MAX {
                        distance[next as usize] = distance[node as usize] + 1;
                        queue.push_back(next);
                    }
                }
            }
            let others = (reached.len() - 1) as f64;
            if total > 0 {
                score[source] = others / (n - 1) as f64 * (others / total as f64);
            }
            for node in reached.drain(..) {
                distance[node as usize] = u32::MAX;
            }
        }
        score
    }

    /// For each node, the triangles it is a corner of: pairs of its
    /// neighbours that are neighbours themselves, the direction of edges
    /// ignored.
    pub fn triangles(&self) -> Vec<u64> {
        let n = self.len();
        // Each edge kept once, from the node of lower degree to the other:
        // a triangle is then found once, from its lowest corner, and no
        // node has many edges to look through.
        let rank = |node: u32| (self.both[node as usize].len(), node);
        let forward: Vec<Vec<u32>> = (0..n as u32)
            .map(|node| {
                self.both[node as usize]
                    .iter()
                    .copied()
                    .filter(|other| rank(*other) > rank(node))
                    .collect()
            })
            .collect();
        let mut count = vec![0_u64; n];
        for (a, list) in forward.iter().enumerate() {
            for &b in list {
                // The nodes after both: both lists are sorted.
                let (mut i, mut j) = (0, 0);
                let other = &forward[b as usize];
                while i < list.len() && j < other.len() {
                    match list[i].cmp(&other[j]) {
                        std::cmp::Ordering::Less => i += 1,
                        std::cmp::Ordering::Greater => j += 1,
                        std::cmp::Ordering::Equal => {
                            count[a] += 1;
                            count[b as usize] += 1;
                            count[list[i] as usize] += 1;
                            i += 1;
                            j += 1;
                        }
                    }
                }
            }
        }
        count
    }

    /// `count` nodes to count paths from, the same for the same graph:
    /// those whose names scramble lowest, which spreads them over the names
    /// whatever these look like (numbered ids included).
    pub fn sample(&self, count: usize) -> Vec<u32> {
        let mut nodes: Vec<u32> = (0..self.len() as u32).collect();
        if count < nodes.len() {
            nodes.sort_by_cached_key(|node| (scramble(&self.names[*node as usize]), *node));
            nodes.truncate(count);
            nodes.sort_unstable();
        }
        nodes
    }
}

/// A fixed scramble of a name, the same on every machine and in every run:
/// FNV-1a over its bytes, then MurmurHash3's finalizer. FNV alone moves the
/// hash very little for a change in the last bytes, so `n/840` to `n/879`
/// would sort side by side and a sample would be a few runs of neighbours;
/// the finalizer lets every bit of the hash change every other.
fn scramble(text: &str) -> u64 {
    let mut hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    hash ^ (hash >> 33)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(edges: &[(&str, &str)]) -> Adjacency {
        let edges: Vec<(String, String)> = edges
            .iter()
            .map(|(from, to)| (from.to_string(), to.to_string()))
            .collect();
        Adjacency::new(&edges)
    }

    fn all(g: &Adjacency) -> Vec<u32> {
        (0..g.len() as u32).collect()
    }

    fn close(got: &[f64], want: &[f64]) {
        assert_eq!(got.len(), want.len(), "{got:?}");
        for (g, w) in got.iter().zip(want) {
            assert!((g - w).abs() < 1e-9, "{got:?} is not {want:?}");
        }
    }

    #[test]
    fn nodes_are_numbered_by_name_and_edges_cleaned() {
        // Given out of order, twice, and with a loop.
        let g = graph(&[("c", "a"), ("a", "b"), ("a", "b"), ("b", "b"), ("b", "a")]);
        assert_eq!(g.names, ["a", "b", "c"]);
        assert_eq!(g.len(), 3);
        // a→b, b→a, c→a.
        assert_eq!(g.edges(), 3);
        assert_eq!(g.degree(0), 2);
        assert_eq!(g.degree(1), 1);
        assert!(graph(&[]).is_empty());
        // A graph of loops has nodes and no edge.
        let loops = graph(&[("x", "x")]);
        assert_eq!((loops.len(), loops.edges()), (1, 0));
    }

    #[test]
    fn components_ignore_direction() {
        let g = graph(&[("a", "b"), ("c", "b"), ("d", "e"), ("f", "f")]);
        // a, b, c together; d, e together; f alone.
        assert_eq!(g.components(), [0, 0, 0, 3, 3, 5]);
        assert_eq!(graph(&[]).components(), [] as [u32; 0]);
    }

    #[test]
    fn betweenness_of_a_path_and_a_star() {
        // a - b - c - d - e, undirected: 0, 3, 4, 3, 0.
        let path = graph(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "e")]);
        close(
            &path.betweenness(false, &all(&path)),
            &[0.0, 3.0, 4.0, 3.0, 0.0],
        );
        // Directed, the same path: b is between a and c, d, e, and so on.
        close(
            &path.betweenness(true, &all(&path)),
            &[0.0, 3.0, 4.0, 3.0, 0.0],
        );
        // A star: every pair of leaves goes through the centre.
        let star = graph(&[("hub", "a"), ("hub", "b"), ("hub", "c"), ("hub", "d")]);
        close(
            &star.betweenness(false, &all(&star)),
            &[0.0, 0.0, 0.0, 0.0, 6.0],
        );
        // Directed, nothing goes through it: the edges all leave the hub.
        close(&star.betweenness(true, &all(&star)), &[0.0; 5]);
        assert_eq!(star.betweenness_scale(false), 6.0);
        assert_eq!(star.betweenness_scale(true), 12.0);
        assert_eq!(graph(&[("a", "b")]).betweenness_scale(false), 1.0);
    }

    #[test]
    fn betweenness_splits_between_equal_paths() {
        // A square a - b - d, a - c - d: b and c share the one pair (a, d),
        // a and d the pair (b, c).
        let square = graph(&[("a", "b"), ("b", "d"), ("a", "c"), ("c", "d")]);
        close(
            &square.betweenness(false, &all(&square)),
            &[0.5, 0.5, 0.5, 0.5],
        );
        // Directed: only a→d has anything between, half through each.
        close(
            &square.betweenness(true, &all(&square)),
            &[0.0, 0.5, 0.5, 0.0],
        );
        // Two clusters joined by one node.
        let bridge = graph(&[
            ("a1", "a2"),
            ("a2", "a3"),
            ("a3", "a1"),
            ("a3", "m"),
            ("m", "b1"),
            ("b1", "b2"),
            ("b2", "b3"),
            ("b3", "b1"),
        ]);
        let scores = bridge.betweenness(false, &all(&bridge));
        let of = |name: &str| scores[bridge.names.iter().position(|n| n == name).unwrap()];
        // m is between the 3 on one side and the 3 on the other.
        assert!((of("m") - 9.0).abs() < 1e-9);
        // a3 is between a1, a2 and the 4 on the other side.
        assert!((of("a3") - 8.0).abs() < 1e-9);
        assert_eq!(of("a1"), 0.0);
    }

    #[test]
    fn a_sample_estimates_the_whole() {
        // A ring: every node has the same betweenness, so any sample of
        // sources scaled up gives the same total.
        let ring: Vec<(String, String)> = (0..40)
            .map(|i| (format!("n{i:02}"), format!("n{:02}", (i + 1) % 40)))
            .collect();
        let g = Adjacency::new(&ring);
        let exact: f64 = g.betweenness(false, &all(&g)).iter().sum();
        let sample = g.sample(10);
        assert_eq!(sample.len(), 10);
        assert_eq!(sample, g.sample(10));
        assert!(sample.windows(2).all(|pair| pair[0] < pair[1]));
        let estimated: f64 = g.betweenness(false, &sample).iter().sum();
        assert!(
            (exact - estimated).abs() < 1e-6 * exact,
            "{exact} {estimated}"
        );
        // Asking for more than there is gives them all.
        assert_eq!(g.sample(100), all(&g));
    }

    #[test]
    fn a_sample_is_spread_over_numbered_names() {
        // Names that differ at their end only, as numbered ids do: the
        // sample must not be a few runs of neighbours, or the estimate of a
        // node depends on whether a run sits just before it.
        let count: usize = 10_000;
        let ring: Vec<(String, String)> = (0..count)
            .map(|i| (format!("n/{i:05}"), format!("n/{:05}", (i + 1) % count)))
            .collect();
        let g = Adjacency::new(&ring);
        let sample = g.sample(100);
        assert_eq!(sample.len(), 100);
        let neighbours = sample
            .windows(2)
            .filter(|pair| pair[1] - pair[0] == 1)
            .count();
        assert!(
            neighbours <= 10,
            "{neighbours} pairs of neighbours in {sample:?}"
        );
        let widest = sample
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .max()
            .unwrap_or(0);
        assert!(widest < 1_500, "a gap of {widest} in {sample:?}");
        // On the directed ring every node scores the same, and the estimate
        // of a node is off by how unevenly the sources lie before it: runs
        // of neighbours gave from a third to nearly twice the score.
        let exact = g.betweenness(true, &all(&g))[0];
        for (node, estimate) in g.betweenness(true, &sample).iter().enumerate() {
            assert!(
                (estimate - exact).abs() < 0.5 * exact,
                "node {node}: {estimate} for {exact}"
            );
        }
    }

    #[test]
    fn closeness() {
        // a - b - c: b is one step from both.
        let path = graph(&[("a", "b"), ("b", "c")]);
        close(&path.closeness(false), &[2.0 / 3.0, 1.0, 2.0 / 3.0]);
        // Directed a→b→c: a reaches both, c nothing.
        close(&path.closeness(true), &[2.0 / 3.0, 0.5, 0.0]);
        // Two islands: a pair is close to its one neighbour, and to a
        // third of the graph only.
        let islands = graph(&[("a", "b"), ("c", "d")]);
        close(&islands.closeness(false), &[1.0 / 3.0; 4]);
        assert_eq!(graph(&[]).closeness(false), [] as [f64; 0]);
    }

    #[test]
    fn triangles() {
        // A triangle with a tail: a, b, c and c - d.
        let g = graph(&[("a", "b"), ("b", "c"), ("c", "a"), ("c", "d")]);
        assert_eq!(g.triangles(), [1, 1, 1, 0]);
        // The four nodes of a complete graph are each in three of its
        // four triangles, however the edges are directed or repeated.
        let k4 = graph(&[
            ("a", "b"),
            ("b", "a"),
            ("a", "c"),
            ("d", "a"),
            ("b", "c"),
            ("b", "d"),
            ("c", "d"),
        ]);
        assert_eq!(k4.triangles(), [3, 3, 3, 3]);
        assert_eq!(graph(&[("a", "b"), ("b", "c")]).triangles(), [0, 0, 0]);
        // Two triangles sharing an edge.
        let two = graph(&[("a", "b"), ("b", "c"), ("c", "a"), ("b", "d"), ("d", "c")]);
        assert_eq!(two.triangles(), [1, 2, 2, 1]);
    }
}
