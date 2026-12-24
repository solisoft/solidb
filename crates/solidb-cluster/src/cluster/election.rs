//! Which node is the cluster's writer (cards #1079, #1080, #1081).
//!
//! Every transaction runs on one node, the writer, and unique values are
//! claimed there (cards #1074, #1075). The writer used to be "the live node
//! with the lowest id": a node that had just started and knew no peer took
//! itself for alone and ran everything locally; a writer that came back
//! took the place again before it had the commits made without it; and one
//! paused for longer than the 30 s window carried on next to the node
//! elected meanwhile. Two writers, and the data was wrong for good
//! (`faults cluster`).
//!
//! Now the writer holds a **lease granted by a majority** of the cluster:
//!
//! - A node grants its vote for one term to one candidate and **promises**
//!   not to grant another for [`PROMISE`]. The leader renews the promise
//!   every [`TICK`].
//! - The leader counts its lease from the moment it *asked*, for [`LEASE`],
//!   shorter than the promise: the lease is over before any voter is free
//!   to vote for someone else, whatever happened to the leader in between
//!   (a pause, a slow network). Its commits check the lease
//!   ([`Election::writer`]); a paused writer that wakes up no longer has one.
//! - A follower looks for a new leader only once its promise has run out and
//!   it has not heard from the leader for [`DEAD`]. A live leader is never
//!   replaced: a node coming back does not take the place again.
//! - A new leader first **catches up**: until it has applied, from every
//!   origin, what the voters that elected it had applied, and each voter's
//!   own log, it is not the writer yet. The commits the previous writer had
//!   replicated are then in its data before it checks anything.
//! - A node that belongs to a cluster (peers configured or known) is never
//!   alone: until it knows the writer, there is none ([`Writer::Unknown`]),
//!   and transactions and unique values wait rather than run on it.
//!
//! This module is the state machine; `server::writer_election` carries the
//! requests between nodes.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// How often the leader renews its lease, and a follower looks.
pub const TICK: Duration = Duration::from_millis(500);
/// How long a lease lasts, counted from the moment the leader asked.
pub const LEASE: Duration = Duration::from_secs(2);
/// How long a vote binds a voter. Longer than [`LEASE`] by more than any
/// clock-rate difference between two nodes.
pub const PROMISE: Duration = Duration::from_secs(4);
/// How long a follower goes without word from the leader before it looks
/// for another, once its promise has run out.
pub const DEAD: Duration = Duration::from_secs(3);
/// How long a candidate further down the order waits per node before it.
pub const RANK_DELAY: Duration = Duration::from_millis(1500);
/// How long a writer that stepped down neither leads nor stands: past a
/// promise and the time the others take to see it gone and elect.
pub const STAND_DOWN: Duration = Duration::from_secs(8);
/// The most a new leader waits to catch up before it takes the writes
/// anyway (an origin whose writes no live node can give it).
pub const CATCH_UP: Duration = Duration::from_secs(15);

/// Who takes the transactions and unique values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Writer {
    /// Not part of a cluster: this node, with no one to ask.
    Alone,
    /// Part of a cluster with no writer known right now: wait.
    Unknown,
    /// This node (`== local id`) or another.
    Node(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRequest {
    pub term: u64,
    pub candidate: String,
    /// The candidate already leads this term and renews its lease.
    pub renew: bool,
    /// What the writers before this one committed and no majority had
    /// (card #1086), carried by every renewal.
    #[serde(default)]
    pub fences: Vec<Fence>,
}

/// Sent when a writer gives up its lease (commits no longer reach a
/// majority) so peers release its promise right away instead of waiting
/// for [`PROMISE`] to expire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRelease {
    pub term: u64,
    pub candidate: String,
}

/// The commits of `origin` as the writer of `term` past its own sequence
/// `through` never reached the majority that elected the next writer: the
/// origin acknowledged none of them (a commit waits for a majority), and
/// the next writer wrote without them. Nobody applies them; the origin
/// takes back, from the writer, the documents they wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fence {
    pub origin: String,
    pub term: u64,
    pub through: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseAnswer {
    pub node: String,
    pub granted: bool,
    pub term: u64,
    /// The leader of `term` as far as the voter knows.
    pub leader: Option<String>,
    /// How far the voter has applied each origin's log, its own head under
    /// its own id: what a new leader must have before it writes.
    pub applied: HashMap<String, u64>,
}

struct Inner {
    term: u64,
    voted_for: Option<String>,
    promise_to: Option<String>,
    promise_until: Instant,
    leader: Option<String>,
    /// The last sign the leader is there: a request from it, a grant to it.
    leader_seen: Instant,
    /// The lease, when `leader` is this node.
    lease_until: Option<Instant>,
    ready: bool,
    catch_up: HashMap<String, u64>,
    catch_up_since: Instant,
    /// Since when no leader is known (for the candidate's wait).
    leaderless_since: Option<Instant>,
    /// The last leader this node knew and its term: the one a new leader
    /// elected by this node replaces.
    last_leader: Option<(String, u64)>,
    fences: Vec<Fence>,
    /// A renewal was heard since this node started: it knows the fences.
    heard_renewal: bool,
    /// Until when this node, having stepped down, neither leads nor stands
    /// (card #1231).
    stood_down_until: Option<Instant>,
    /// The highest term this node stood in, and what it had before its
    /// current candidacy (card #1231).
    stood_term: u64,
    /// Highest term whose writer voluntarily released its lease: reject
    /// delayed renewals of this term or older so they cannot resurrect it.
    released_term: u64,
    before_candidacy: Option<(u64, Option<String>, Option<String>, Instant)>,
}

pub struct Election {
    local: String,
    started: Instant,
    inner: Mutex<Inner>,
}

impl Election {
    pub fn new(local: String, now: Instant) -> Self {
        Election {
            local,
            started: now,
            inner: Mutex::new(Inner {
                term: 0,
                voted_for: None,
                promise_to: None,
                promise_until: now,
                leader: None,
                leader_seen: now,
                lease_until: None,
                ready: false,
                catch_up: HashMap::new(),
                catch_up_since: now,
                leaderless_since: None,
                last_leader: None,
                fences: Vec::new(),
                heard_renewal: false,
                stood_down_until: None,
                stood_term: 0,
                released_term: 0,
                before_candidacy: None,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A node that may have promised its vote before it restarted keeps
    /// its word: it grants nothing for a promise's length after starting.
    fn in_startup(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) < PROMISE
    }

    /// The writer, for a cluster of `size` nodes.
    pub fn writer(&self, size: usize, now: Instant) -> Writer {
        if size <= 1 {
            return Writer::Alone;
        }
        let s = self.lock();
        match &s.leader {
            Some(l) if *l == self.local => {
                if s.ready && s.lease_until.is_some_and(|until| now < until) {
                    Writer::Node(l.clone())
                } else {
                    Writer::Unknown
                }
            }
            Some(l) if now.saturating_duration_since(s.leader_seen) < DEAD => {
                Writer::Node(l.clone())
            }
            _ => Writer::Unknown,
        }
    }

    pub fn term(&self) -> u64 {
        self.lock().term
    }

    /// A candidate or the leader asks for this node's vote.
    pub fn on_request(
        &self,
        req: &LeaseRequest,
        now: Instant,
        applied: HashMap<String, u64>,
    ) -> LeaseAnswer {
        let mut s = self.lock();
        let answer = |s: &Inner, granted: bool| LeaseAnswer {
            node: self.local.clone(),
            granted,
            term: s.term,
            leader: s.leader.clone(),
            applied: applied.clone(),
        };
        if req.term < s.term {
            return answer(&s, false);
        }
        // Bound by a promise to another node: its lease may still run. A
        // promise this node made to itself binds only once it leads (its own
        // vote is part of its lease); as a mere candidate, no node counts on
        // it (two candidates of one term each kept the other waiting 4 s,
        // `faults cluster` writer-freeze).
        let leads = s.leader.as_deref() == Some(self.local.as_str());
        let bound_elsewhere = s
            .promise_to
            .as_deref()
            .is_some_and(|p| p != req.candidate && (p != self.local || leads))
            && now < s.promise_until;
        // A node that still hears a live leader votes for no one else, and
        // does not even take the candidate's term (card #1231, as Raft's
        // pre-vote): a node that cannot hear the leader, though the others
        // can, used to get itself elected, and the writer it replaced lost
        // its lease while nobody could pull the new one's commits.
        let hears_another_leader = s.leader.as_deref().is_some_and(|l| {
            l != req.candidate
                && l != self.local
                && now.saturating_duration_since(s.leader_seen) < DEAD
        });
        // Nor does a leader whose lease still runs: its promise to itself
        // is made once, when it is elected, and lapsed after PROMISE, after
        // which the leader voted for the first candidate of a higher term,
        // giving up a lease the others still honoured. A node nobody could
        // reach, though it reached the leader, was elected that way
        // (`faults cluster` replica-cut, card #1231).
        let leads_with_lease = leads && s.lease_until.is_some_and(|until| now < until);
        if req.term > s.term && !req.renew && (hears_another_leader || leads_with_lease) {
            return answer(&s, false);
        }
        if req.term > s.term {
            if bound_elsewhere {
                return answer(&s, false);
            }
            s.term = req.term;
            s.voted_for = None;
            if s.leader.as_deref() != Some(req.candidate.as_str()) {
                s.leader = None;
                s.lease_until = None;
            }
        }
        // The same term from here.
        if req.renew {
            if req.term <= s.released_term {
                return answer(&s, false);
            }
            let silence = now.saturating_duration_since(s.leader_seen);
            if silence > TICK * 4 {
                tracing::info!(
                    "writer election: renewal from {} after {:?} without one",
                    req.candidate,
                    silence
                );
            }
            // Only the node a majority elected renews a term.
            s.leader = Some(req.candidate.clone());
            s.leader_seen = now;
            s.leaderless_since = None;
            s.last_leader = Some((req.candidate.clone(), req.term));
            s.heard_renewal = true;
            for fence in &req.fences {
                if !s.fences.contains(fence) {
                    s.fences.push(fence.clone());
                }
            }
        }
        let voted_elsewhere = s.voted_for.as_deref().is_some_and(|v| v != req.candidate);
        if bound_elsewhere || voted_elsewhere || self.in_startup(now) {
            return answer(&s, false);
        }
        if !req.renew && s.leader.as_deref() != Some(req.candidate.as_str()) {
            tracing::info!(
                "writer election: voting for {} in term {}; the leader known was {:?}, last heard {:?} ago; promise to {:?} {}",
                req.candidate,
                req.term,
                s.leader,
                now.saturating_duration_since(s.leader_seen),
                s.promise_to,
                if now < s.promise_until { "still running" } else { "run out" },
            );
        }
        s.voted_for = Some(req.candidate.clone());
        s.promise_to = Some(req.candidate.clone());
        s.promise_until = now + PROMISE;
        if s.leader.as_deref() != Some(req.candidate.as_str()) {
            s.leader = Some(req.candidate.clone());
            s.lease_until = None;
        }
        s.leader_seen = now;
        s.leaderless_since = None;
        answer(&s, true)
    }

    /// What this node asks the others this tick, if anything: a renewal
    /// when it leads, a vote for itself when the leader is gone and its
    /// turn has come (`rank`: how many live nodes have a lower id).
    pub fn plan(&self, size: usize, rank: usize, now: Instant) -> Option<LeaseRequest> {
        if size <= 1 {
            return None;
        }
        let mut s = self.lock();
        if s.stood_down_until.is_some_and(|until| now < until) {
            return None;
        }
        if s.leader.as_deref() == Some(self.local.as_str()) {
            return Some(LeaseRequest {
                term: s.term,
                candidate: self.local.clone(),
                renew: true,
                fences: s.fences.clone(),
            });
        }
        let leader_heard =
            s.leader.is_some() && now.saturating_duration_since(s.leader_seen) < DEAD;
        let bound = now < s.promise_until && s.promise_to.as_deref() != Some(self.local.as_str());
        if leader_heard || bound || self.in_startup(now) {
            s.leaderless_since = None;
            return None;
        }
        let since = *s.leaderless_since.get_or_insert(now);
        if now.saturating_duration_since(since) < RANK_DELAY * rank as u32 {
            return None;
        }
        // A candidacy takes a term of its own, above any it stood in
        // before, and gives it back if it fails (card #1231, Raft's
        // pre-vote): a node nobody could reach stood again and again, its
        // term climbed to 62, and the first answer it gave the writer once
        // the link came back made the writer step down for that term.
        s.before_candidacy = Some((
            s.term,
            s.voted_for.clone(),
            s.promise_to.clone(),
            s.promise_until,
        ));
        s.term = s.term.max(s.stood_term) + 1;
        s.stood_term = s.term;
        s.voted_for = Some(self.local.clone());
        s.promise_to = Some(self.local.clone());
        s.promise_until = now + PROMISE;
        if let Some(previous) = s.leader.take() {
            if previous != self.local {
                s.last_leader = Some((previous, s.term - 1));
            }
        }
        // The next attempt, if this one fails, waits its turn again.
        s.leaderless_since = Some(now);
        Some(LeaseRequest {
            term: s.term,
            candidate: self.local.clone(),
            renew: false,
            fences: Vec::new(),
        })
    }

    /// The answers to `req`, sent at `asked`. This node's own vote counts.
    pub fn on_answers(
        &self,
        req: &LeaseRequest,
        asked: Instant,
        answers: &[LeaseAnswer],
        size: usize,
        own_applied: &HashMap<String, u64>,
        now: Instant,
    ) {
        let mut s = self.lock();
        if s.term != req.term {
            return;
        }
        if let Some(higher) = answers
            .iter()
            .filter(|a| a.term > s.term)
            .max_by_key(|a| a.term)
        {
            s.term = higher.term;
            s.before_candidacy = None;
            s.voted_for = None;
            s.lease_until = None;
            s.leader = higher.leader.clone().filter(|l| *l != self.local);
            if let Some(l) = s.leader.clone() {
                s.leader_seen = now;
                s.last_leader = Some((l, higher.term));
            }
            return;
        }
        // The answers to a renewal sent before this node stopped leading:
        // they renew a lease that is no longer there. Taken for an election,
        // they gave the place back to a writer that had just stepped down,
        // whose commits still reached nobody (32 s without a commit,
        // `faults cluster` writer-cut, 2026-12-20).
        let leads = s.leader.as_deref() == Some(self.local.as_str());
        if s.stood_down_until.is_some_and(|until| now < until) || (req.renew && !leads) {
            return;
        }
        let grants = 1 + answers.iter().filter(|a| a.granted).count();
        if grants > size / 2 {
            s.before_candidacy = None;
            if s.leader.as_deref() != Some(self.local.as_str()) {
                // Elected: catch up with what the voters have first.
                s.leader = Some(self.local.clone());
                s.ready = false;
                let mut target: HashMap<String, u64> = HashMap::new();
                for a in answers.iter().filter(|a| a.granted) {
                    for (origin, seq) in &a.applied {
                        if *origin == self.local {
                            continue;
                        }
                        let t = target.entry(origin.clone()).or_default();
                        *t = (*t).max(*seq);
                    }
                }
                // The writer replaced: what no voter had of it is set aside.
                if let Some((previous, term)) = s.last_leader.clone() {
                    if previous != self.local {
                        let through = target
                            .get(&previous)
                            .copied()
                            .unwrap_or(0)
                            .max(own_applied.get(&previous).copied().unwrap_or(0));
                        let fence = Fence {
                            origin: previous,
                            term,
                            through,
                        };
                        tracing::info!("writer node: fencing {:?}", fence);
                        if !s.fences.contains(&fence) {
                            s.fences.push(fence);
                        }
                    }
                }
                s.heard_renewal = true;
                target.retain(|origin, seq| own_applied.get(origin).copied().unwrap_or(0) < *seq);
                s.ready = target.is_empty();
                tracing::info!(
                    "writer node: elected for term {} by {} of {} node(s){}",
                    req.term,
                    grants,
                    size,
                    if s.ready { "" } else { ", catching up first" }
                );
                s.catch_up = target;
                s.catch_up_since = now;
            }
            s.lease_until = Some(asked + LEASE);
            s.leader_seen = now;
            s.leaderless_since = None;
            return;
        }
        // No majority. A leader that has not renewed within its lease steps
        // down; a denial that names another leader of this term is heard.
        if s.leader.as_deref() == Some(self.local.as_str()) {
            if s.lease_until.is_none_or(|until| now >= until) {
                s.leader = None;
                s.lease_until = None;
            }
            return;
        }
        // A failed candidacy gives its term back, with the vote and the
        // promise this node had before it.
        if !req.renew {
            if let Some((term, voted_for, promise_to, promise_until)) = s.before_candidacy.take() {
                s.term = term;
                s.voted_for = voted_for;
                s.promise_to = promise_to;
                s.promise_until = promise_until;
            }
        }
        if let Some(other) = answers
            .iter()
            .filter(|a| a.term == s.term)
            .find_map(|a| a.leader.clone().filter(|l| *l != self.local))
        {
            s.leader = Some(other);
            s.leader_seen = now;
        }
    }

    /// The writer gives up its lease: its commits no longer reach a
    /// majority (card #1231). The others pull from it, and in a partition
    /// where nobody reaches it, though it reaches them, it renewed its
    /// lease while no commit could be acknowledged. It stops renewing and
    /// does not stand for [`STAND_DOWN`], so that the others, no longer
    /// hearing it, elect one of them. Returns the term stepped down from.
    pub fn step_down(&self, now: Instant) -> Option<u64> {
        let mut s = self.lock();
        if s.leader.as_deref() != Some(self.local.as_str()) {
            return None;
        }
        let term = s.term;
        tracing::warn!(
            "writer node: stepping down from term {}: commits no longer reach a majority",
            term
        );
        s.leader = None;
        s.lease_until = None;
        s.ready = false;
        s.stood_down_until = Some(now + STAND_DOWN);
        Some(term)
    }

    /// Like [`step_down`], but only if this node still leads `expected`
    /// (so a late timeout never steps down a newer leadership term).
    pub fn step_down_if_term(&self, expected: Option<u64>, now: Instant) -> Option<u64> {
        let mut s = self.lock();
        if s.leader.as_deref() != Some(self.local.as_str()) {
            return None;
        }
        if let Some(exp) = expected {
            if s.term != exp {
                return None;
            }
        }
        let term = s.term;
        tracing::warn!(
            "writer node: stepping down from term {}: commits no longer reach a majority",
            term
        );
        s.leader = None;
        s.lease_until = None;
        s.ready = false;
        s.stood_down_until = Some(now + STAND_DOWN);
        Some(term)
    }

    /// A writer stepped down voluntarily from `req.term`: release its
    /// promise so a peer can stand right away for a higher term.
    /// `voted_for` stays set so nobody else can win the same term, and
    /// `released_term` rejects delayed renewals of that term.
    pub fn on_release(&self, req: &LeaseRelease, now: Instant) {
        let mut s = self.lock();
        if s.term != req.term {
            return;
        }
        s.released_term = s.released_term.max(req.term);
        if s.promise_to.as_deref() == Some(req.candidate.as_str()) {
            s.promise_to = None;
            s.promise_until = now;
        }
        if s.leader.as_deref() == Some(req.candidate.as_str()) {
            s.last_leader = Some((req.candidate.clone(), req.term));
            s.leader = None;
            s.lease_until = None;
            s.leaderless_since.get_or_insert(now);
            tracing::info!(
                "writer election: {} released term {}; ready to elect a successor",
                req.candidate,
                req.term
            );
        }
    }

    /// The term this node writes under, while it is the writer. The lease
    /// and the term are read at once: a term read after the lease could be
    /// another's.
    pub fn term_if_writer(&self, size: usize, now: Instant) -> Option<u64> {
        let s = self.lock();
        let writes = size > 1
            && s.leader.as_deref() == Some(self.local.as_str())
            && s.ready
            && s.lease_until.is_some_and(|until| now < until);
        writes.then_some(s.term)
    }

    /// Whether the commit of `origin` as the writer of `term`, whose
    /// marker has the origin sequence `seq`, is set aside (card #1086).
    pub fn is_fenced(&self, origin: &str, term: u64, seq: u64) -> bool {
        self.lock()
            .fences
            .iter()
            .any(|f| f.origin == origin && term <= f.term && seq > f.through)
    }

    /// Whether this node knows the fences: it heard a renewal since it
    /// started, or leads. Until then it cannot tell an origin's set-aside
    /// commits from the others, and does not apply any.
    pub fn knows_fences(&self) -> bool {
        self.lock().heard_renewal
    }

    /// The fences set on this node's own commits.
    pub fn own_fences(&self) -> Vec<Fence> {
        self.lock()
            .fences
            .iter()
            .filter(|f| f.origin == self.local)
            .cloned()
            .collect()
    }

    /// The writer as last known, whatever its lease: where to read back
    /// documents.
    pub fn known_leader(&self) -> Option<String> {
        self.lock().leader.clone()
    }

    /// For a leader still catching up: whether it now has what it waits
    /// for, given how far this node has applied each origin. Returns the
    /// origins still behind, empty once ready.
    pub fn catch_up(&self, applied: &HashMap<String, u64>, now: Instant) -> Vec<(String, u64)> {
        let mut s = self.lock();
        if s.ready || s.leader.as_deref() != Some(self.local.as_str()) {
            return Vec::new();
        }
        s.catch_up
            .retain(|origin, seq| applied.get(origin).copied().unwrap_or(0) < *seq);
        if s.catch_up.is_empty() {
            s.ready = true;
            tracing::info!(
                "writer node: caught up after {:?}, taking the writes",
                now.saturating_duration_since(s.catch_up_since)
            );
            return Vec::new();
        }
        if now.saturating_duration_since(s.catch_up_since) >= CATCH_UP {
            tracing::error!(
                "writer node: took the writes without having caught up with {:?} after {:?}: \
                 no live node gave those writes",
                s.catch_up,
                CATCH_UP
            );
            s.catch_up.clear();
            s.ready = true;
            return Vec::new();
        }
        s.catch_up.iter().map(|(o, q)| (o.clone(), *q)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    fn elect(e: &Election, size: usize, rank: usize, voters: &[&Election], now: Instant) -> bool {
        let Some(req) = e.plan(size, rank, now) else {
            return false;
        };
        let answers: Vec<LeaseAnswer> = voters
            .iter()
            .map(|v| v.on_request(&req, now, HashMap::new()))
            .collect();
        e.on_answers(&req, now, &answers, size, &HashMap::new(), now);
        e.catch_up(&HashMap::new(), now);
        e.writer(size, now) == Writer::Node(e.local.clone())
    }

    #[test]
    fn alone_without_peers_unknown_with_them() {
        let t = Instant::now();
        let e = Election::new("n1".into(), t);
        assert_eq!(e.writer(1, t), Writer::Alone);
        assert_eq!(
            e.writer(3, t),
            Writer::Unknown,
            "a node of a cluster is never alone"
        );
        assert_eq!(
            e.plan(3, 0, t),
            None,
            "no campaign while it may still be bound"
        );
    }

    #[test]
    fn the_lowest_is_elected_and_a_returning_node_does_not_take_over() {
        let t = Instant::now();
        let (n1, n2, n3) = (
            Election::new("n1".into(), t),
            Election::new("n2".into(), t),
            Election::new("n3".into(), t),
        );
        let after = at(t, 5_000);
        assert!(elect(&n1, 3, 0, &[&n2, &n3], after));
        assert_eq!(n2.writer(3, after), Writer::Node("n1".into()));

        // n1 dies; n2 waits for its promise and the leader's silence.
        let mut now = after;
        let mut elected = false;
        for _ in 0..40 {
            now += TICK;
            if elect(&n2, 3, 0, &[&n3], now) {
                elected = true;
                break;
            }
        }
        assert!(elected, "n2 takes over once n1's promise has run out");
        assert!(now.saturating_duration_since(after) >= PROMISE);

        // n1 comes back: it hears n2's renewal and does not campaign.
        let n1 = Election::new("n1".into(), now);
        let renew = n2.plan(3, 0, now).unwrap();
        assert!(renew.renew);
        let a = n1.on_request(&renew, now, HashMap::new());
        assert!(!a.granted, "a node just started grants nothing");
        assert_eq!(n1.writer(3, now), Writer::Node("n2".into()));
        for i in 1..20 {
            let later = now + TICK * i;
            let renew = n2.plan(3, 0, later).unwrap();
            n1.on_request(&renew, later, HashMap::new());
            assert_eq!(n1.plan(3, 0, later), None);
        }
    }

    #[test]
    fn a_paused_leader_has_no_lease_when_it_wakes() {
        let t = Instant::now();
        let (n1, n2, n3) = (
            Election::new("n1".into(), t),
            Election::new("n2".into(), t),
            Election::new("n3".into(), t),
        );
        let start = at(t, 5_000);
        assert!(elect(&n1, 3, 0, &[&n2, &n3], start));
        // Paused 45 s: n2 is elected meanwhile.
        let mut now = start;
        for _ in 0..20 {
            now += TICK;
            if elect(&n2, 3, 0, &[&n3], now) {
                break;
            }
        }
        assert_eq!(n3.writer(3, now), Writer::Node("n2".into()));
        let woke = at(start, 45_000);
        assert_eq!(
            n1.writer(3, woke),
            Writer::Unknown,
            "its lease ran out while it slept"
        );
        // Its renewal is refused, and it learns the new term and leader.
        let renew = n1.plan(3, 0, woke).unwrap();
        let answers = vec![
            n2.on_request(&renew, woke, HashMap::new()),
            n3.on_request(&renew, woke, HashMap::new()),
        ];
        assert!(answers.iter().all(|a| !a.granted));
        n1.on_answers(&renew, woke, &answers, 3, &HashMap::new(), woke);
        assert_eq!(n1.writer(3, woke), Writer::Node("n2".into()));
    }

    #[test]
    fn a_voter_bound_to_a_leader_refuses_another() {
        let t = Instant::now();
        let (n1, n2, n3) = (
            Election::new("n1".into(), t),
            Election::new("n2".into(), t),
            Election::new("n3".into(), t),
        );
        let now = at(t, 5_000);
        assert!(elect(&n1, 3, 0, &[&n2, &n3], now));
        // n3 believes n1 dead (a partition between them) and campaigns.
        let req = LeaseRequest {
            term: n3.term() + 1,
            candidate: "n3".into(),
            renew: false,
            fences: Vec::new(),
        };
        let a = n2.on_request(&req, at(now, 1_000), HashMap::new());
        assert!(!a.granted, "n2 promised n1");
        assert_eq!(n2.writer(3, at(now, 1_000)), Writer::Node("n1".into()));
    }

    /// Card #1086: the writer elected after another sets aside what no
    /// voter had of it, and every node learns it from the renewals.
    #[test]
    fn a_new_leader_fences_what_the_previous_one_left_unreplicated() {
        let t = Instant::now();
        let (n1, n2, n3) = (
            Election::new("n1".into(), t),
            Election::new("n2".into(), t),
            Election::new("n3".into(), t),
        );
        let start = at(t, 5_000);
        assert!(elect(&n2, 3, 0, &[&n1, &n3], start));
        let term = n2.term();
        let renew = n2.plan(3, 0, start).unwrap();
        n1.on_request(&renew, start, HashMap::new());
        n3.on_request(&renew, start, HashMap::new());
        assert!(n1.knows_fences());
        // n2 dies; n1 is elected by n3, which had n2's log up to 70.
        let mut now = start;
        let req = loop {
            now += TICK;
            if let Some(req) = n1.plan(3, 0, now) {
                break req;
            }
        };
        let mut applied = HashMap::new();
        applied.insert("n2".to_string(), 70);
        let answer = n3.on_request(&req, now, applied.clone());
        assert!(answer.granted);
        n1.on_answers(&req, now, &[answer], 3, &applied, now);
        assert!(n1.is_fenced("n2", term, 71));
        assert!(!n1.is_fenced("n2", term, 70), "what a voter had stays");
        assert!(
            !n1.is_fenced("n2", term + 5, 90),
            "a later term of n2 is its own"
        );
        // The renewals carry it to n3, and to n2 when it is back.
        let renew = n1.plan(3, 0, now).unwrap();
        let n2 = Election::new("n2".into(), now);
        n2.on_request(&renew, now, HashMap::new());
        assert_eq!(n2.own_fences().len(), 1);
        assert_eq!(n2.own_fences()[0].through, 70);
    }

    /// Two candidates of one term split the vote; the next one is not held
    /// back by the promise each made to itself, and a candidate grants a
    /// higher term. A leader's own promise still binds it.
    #[test]
    fn a_split_vote_is_retried_at_once() {
        let t = Instant::now();
        let (n1, n3) = (Election::new("n1".into(), t), Election::new("n3".into(), t));
        let now = at(t, 5_000);
        let r1 = n1.plan(3, 0, now).unwrap();
        let r3 = n3.plan(3, 0, now).unwrap();
        assert!(
            !n3.on_request(&r1, now, HashMap::new()).granted,
            "voted for itself this term"
        );
        assert!(!n1.on_request(&r3, now, HashMap::new()).granted);
        let next = at(now, 600);
        let again = n1
            .plan(3, 0, next)
            .expect("not held back by its own promise");
        assert!(again.term > r1.term);
        assert!(
            n3.on_request(&again, next, HashMap::new()).granted,
            "a higher term from another"
        );

        // A leader's own vote is part of its lease: it grants no rival.
        let (a, b, c) = (
            Election::new("a".into(), t),
            Election::new("b".into(), t),
            Election::new("c".into(), t),
        );
        assert!(elect(&a, 3, 0, &[&b], now));
        let rival = LeaseRequest {
            term: a.term() + 1,
            candidate: "c".into(),
            renew: false,
            fences: Vec::new(),
        };
        assert!(!a.on_request(&rival, at(now, 100), HashMap::new()).granted);
        let _ = c;
    }

    #[test]
    fn a_new_leader_writes_only_once_caught_up() {
        let t = Instant::now();
        let (n2, n3) = (Election::new("n2".into(), t), Election::new("n3".into(), t));
        let now = at(t, 5_000);
        let req = n2.plan(3, 0, now).unwrap();
        let mut applied = HashMap::new();
        applied.insert("n1".to_string(), 120);
        applied.insert("n3".to_string(), 40);
        let answer = n3.on_request(&req, now, applied);
        let mut own = HashMap::new();
        own.insert("n1".to_string(), 100);
        n2.on_answers(&req, now, &[answer], 3, &own, now);
        assert_eq!(n2.writer(3, now), Writer::Unknown, "behind on n1 and n3");
        let mut later = HashMap::new();
        later.insert("n1".to_string(), 120);
        later.insert("n3".to_string(), 39);
        assert_eq!(n2.catch_up(&later, now), vec![("n3".to_string(), 40)]);
        later.insert("n3".to_string(), 40);
        assert!(n2.catch_up(&later, now).is_empty());
        // Its lease is still the one it got when elected.
        assert_eq!(n2.writer(3, now), Writer::Node("n2".into()));
        assert_eq!(n2.writer(3, now + LEASE), Writer::Unknown, "until renewed");
    }

    /// A node that cannot hear the leader, though the others can, is not
    /// elected: they still hear a live leader and refuse, without taking
    /// its term (card #1231).
    #[test]
    fn a_node_that_cannot_hear_the_leader_is_not_elected() {
        let t = Instant::now();
        let after_startup = at(t, PROMISE.as_millis() as u64 + 10);
        let (n1, n2, n3) = (
            Election::new("n1".into(), t),
            Election::new("n2".into(), t),
            Election::new("n3".into(), t),
        );
        assert!(elect(&n1, 3, 0, &[&n2, &n3], after_startup));
        let term = n1.term();
        // n1 renews with n2 only; n3 hears nothing more.
        let mut now = after_startup;
        let mut n3_stood = false;
        for _ in 0..40 {
            now += TICK;
            let renew = n1.plan(3, 0, now).unwrap();
            let answer = n2.on_request(&renew, now, HashMap::new());
            assert!(answer.granted);
            n1.on_answers(&renew, now, &[answer], 3, &HashMap::new(), now);
            if let Some(req) = n3.plan(3, 2, now) {
                n3_stood = true;
                // n3 reaches both: neither votes for it.
                let from_n2 = n2.on_request(&req, now, HashMap::new());
                assert!(!from_n2.granted, "n2 voted for n3 while it hears n1");
                assert_eq!(n2.term(), term, "n2 took the candidate's term");
                let from_n1 = n1.on_request(&req, now, HashMap::new());
                assert!(
                    !from_n1.granted,
                    "the leader voted for n3 while its lease runs"
                );
                assert_eq!(n1.term(), term, "the leader took the candidate's term");
                n3.on_answers(&req, now, &[from_n2, from_n1], 3, &HashMap::new(), now);
            }
        }
        assert!(n3_stood, "n3 never stood: the case is not exercised");
        assert_eq!(n1.writer(3, now), Writer::Node("n1".into()));
        assert_ne!(n3.writer(3, now), Writer::Node("n3".into()));
    }

    /// A writer that steps down neither renews nor stands for a while; the
    /// others, no longer hearing it, elect one of them, and it cannot take
    /// the place back while they hear their new leader (card #1231).
    #[test]
    fn a_writer_that_steps_down_is_replaced() {
        let t = Instant::now();
        let start = at(t, PROMISE.as_millis() as u64 + 10);
        let (n1, n2, n3) = (
            Election::new("n1".into(), t),
            Election::new("n2".into(), t),
            Election::new("n3".into(), t),
        );
        assert!(elect(&n1, 3, 0, &[&n2, &n3], start));
        n1.step_down(start);
        assert_ne!(n1.writer(3, start), Writer::Node("n1".into()));
        assert_eq!(n1.plan(3, 0, at(start, 1000)), None, "it renews nothing");
        // Past the promise and DEAD, n2 stands and n3 votes for it.
        let later = start + PROMISE + DEAD + Duration::from_millis(10);
        assert!(elect(&n2, 3, 0, &[&n3], later));
        // n1, back after STAND_DOWN, is refused by a node hearing n2.
        let back = start + STAND_DOWN + Duration::from_millis(10);
        let renew = n2.plan(3, 0, back).unwrap();
        n3.on_request(&renew, back, HashMap::new());
        if let Some(req) = n1.plan(3, 0, back) {
            assert!(!n3.on_request(&req, back, HashMap::new()).granted);
        }
        // Stepping down is for the writer only.
        n3.step_down(back);
        assert_eq!(n2.writer(3, back), Writer::Node("n2".into()));
    }

    /// The answers to a renewal already sent when the writer steps down do
    /// not elect it again (nightly, 2026-12-20: back 0.8 s later, and no
    /// commit for 32 s).
    #[test]
    fn a_renewal_in_flight_does_not_undo_a_step_down() {
        let t = Instant::now();
        let start = at(t, PROMISE.as_millis() as u64 + 10);
        let (n1, n2, n3) = (
            Election::new("n1".into(), t),
            Election::new("n2".into(), t),
            Election::new("n3".into(), t),
        );
        assert!(elect(&n1, 3, 0, &[&n2, &n3], start));
        let renew = n1.plan(3, 0, start).unwrap();
        assert!(renew.renew);
        n1.step_down(start);
        let answers = vec![
            n2.on_request(&renew, start, HashMap::new()),
            n3.on_request(&renew, start, HashMap::new()),
        ];
        assert!(answers.iter().all(|a| a.granted));
        let now = at(start, 100);
        n1.on_answers(&renew, start, &answers, 3, &HashMap::new(), now);
        assert_eq!(n1.writer(3, now), Writer::Unknown);
        assert_eq!(n1.term_if_writer(3, now), None);
        // Nor once it may stand again: a renewal elects nobody.
        let back = start + STAND_DOWN + Duration::from_millis(10);
        n1.on_answers(&renew, back, &answers, 3, &HashMap::new(), back);
        assert_ne!(n1.writer(3, back), Writer::Node("n1".into()));
    }

    #[test]
    fn a_release_lets_a_peer_stand_without_waiting_for_the_promise() {
        let t = Instant::now();
        let start = at(t, PROMISE.as_millis() as u64 + 10);
        let (n1, n2, n3) = (
            Election::new("n1".into(), t),
            Election::new("n2".into(), t),
            Election::new("n3".into(), t),
        );
        assert!(elect(&n1, 3, 0, &[&n2, &n3], start));
        let term = n1.step_down(start).expect("n1 was writer");
        // Without a release, n2 must still wait for PROMISE.
        let soon = at(start, 100);
        assert!(n2.plan(3, 0, soon).is_none());
        let rel = LeaseRelease {
            term,
            candidate: "n1".into(),
        };
        // A release for the wrong term is ignored.
        n2.on_release(
            &LeaseRelease {
                term: term + 1,
                candidate: "n1".into(),
            },
            soon,
        );
        assert!(n2.plan(3, 0, soon).is_none());
        n2.on_release(&rel, soon);
        n3.on_release(&rel, soon);
        // Now n2 stands immediately for term + 1 and wins.
        let req = n2.plan(3, 0, soon).expect("n2 stands right away");
        assert!(!req.renew);
        assert_eq!(req.term, term + 1);
        assert!(elect(&n2, 3, 0, &[&n3], soon));
        assert_eq!(n2.writer(3, soon), Writer::Node("n2".into()));
    }

    #[test]
    fn delayed_renewal_after_release_is_rejected_and_stale_step_down_ignored() {
        let t = Instant::now();
        let start = at(t, PROMISE.as_millis() as u64 + 10);
        let (n1, n2, n3) = (
            Election::new("n1".into(), t),
            Election::new("n2".into(), t),
            Election::new("n3".into(), t),
        );
        assert!(elect(&n1, 3, 0, &[&n2, &n3], start));
        let renew = n1.plan(3, 0, start).unwrap();
        assert!(renew.renew);
        let term = renew.term;
        // Stale term does not step down n1.
        assert_eq!(n1.step_down_if_term(Some(term + 99), start), None);
        assert_eq!(n1.term_if_writer(3, start), Some(term));
        // Matching term does.
        assert_eq!(n1.step_down_if_term(Some(term), start), Some(term));
        let rel = LeaseRelease {
            term,
            candidate: "n1".into(),
        };
        let soon = at(start, 100);
        n2.on_release(&rel, soon);
        // Delayed renewal for the released term must be rejected and must not
        // resurrect n1 as leader on n2.
        let ans = n2.on_request(&renew, soon, HashMap::new());
        assert!(!ans.granted);
        assert_eq!(n2.writer(3, soon), Writer::Unknown);
    }

    /// A node that cannot win stands again and again without its term
    /// climbing: when the link comes back, its answers do not make the
    /// writer step down (card #1231).
    #[test]
    fn a_failed_candidacy_gives_its_term_back() {
        let t = Instant::now();
        let start = at(t, PROMISE.as_millis() as u64 + 10);
        let (n1, n2, n3) = (
            Election::new("n1".into(), t),
            Election::new("n2".into(), t),
            Election::new("n3".into(), t),
        );
        assert!(elect(&n1, 3, 0, &[&n2, &n3], start));
        let term = n1.term();
        let mut now = start;
        let mut stood = 0;
        for _ in 0..60 {
            now += TICK;
            // n1 renews with n2 only; n3 hears nothing and stands.
            let renew = n1.plan(3, 0, now).unwrap();
            let answer = n2.on_request(&renew, now, HashMap::new());
            n1.on_answers(&renew, now, &[answer], 3, &HashMap::new(), now);
            if let Some(req) = n3.plan(3, 2, now) {
                stood += 1;
                let answers = vec![
                    n2.on_request(&req, now, HashMap::new()),
                    n1.on_request(&req, now, HashMap::new()),
                ];
                n3.on_answers(&req, now, &answers, 3, &HashMap::new(), now);
                assert!(n3.term() <= term, "n3's term climbed to {}", n3.term());
            }
        }
        assert!(stood >= 2, "n3 stood {stood} time(s)");
        // The link back: n1's renewal reaches n3, whose answer leaves n1
        // the writer.
        now += TICK;
        let renew = n1.plan(3, 0, now).unwrap();
        let answers = vec![
            n2.on_request(&renew, now, HashMap::new()),
            n3.on_request(&renew, now, HashMap::new()),
        ];
        n1.on_answers(&renew, now, &answers, 3, &HashMap::new(), now);
        assert_eq!(n1.writer(3, now), Writer::Node("n1".into()));
        assert_eq!(n1.term(), term);
    }
}
