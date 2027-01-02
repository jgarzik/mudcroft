//! Cluster membership: who belongs, who votes, where each node is
//!
//! The replicated membership is the only record. A node is a member before
//! it is told its id, so no node ever acts for a cluster that does not know
//! it. What then remains to be done (give a learner its vote, record a new
//! address, notice that one was removed) is read off the membership by
//! [`MembershipWatch`] on every node, so that a new leader carries on where
//! the last one stopped.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, bail};
use openraft::async_runtime::{Instant as _, WatchReceiver};
use openraft::errors::{ChangeMembershipError, ClientWriteError};
use openraft::{BasicNode, ChangeMembers, RaftMetrics};
use tokio::sync::MutexGuard;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::GameRaft;
use super::transport::{
    self, AddressRequest, ClusterSecurity, ClusterService, Found, JoinReply, JoinRequest,
    LeaderReply, PeerClient, RemoveRequest,
};
use super::types::{NodeId, Request, TypeConfig};
use super::voters::Contacts;

pub(super) type Metrics = RaftMetrics<TypeConfig>;
type Membership = openraft::alias::MembershipOf<TypeConfig>;

/// How long to wait for another membership change to finish
const CHANGE_LIMIT: Duration = Duration::from_secs(10);
/// How long to wait for the log to be purged
const PURGE_LIMIT: Duration = Duration::from_secs(30);
/// How long a peer may take to say whether a node is a member
const ASK_LIMIT: Duration = Duration::from_secs(3);
/// A node that has not heard from a leader for this long asks whether it was
/// removed
const SILENCE_LIMIT: Duration = Duration::from_secs(3);
/// How often it asks, if all answer
const ASK_AGAIN: Duration = Duration::from_secs(1);
/// A machine at a peer's address that has lost its disk listens for such
/// calls: one comes in that time, also while another peer hangs
const _: () = assert!(
    ASK_LIMIT.as_millis() + RETRY.as_millis() + ASK_AGAIN.as_millis()
        < super::setup::FOUNDING_WAIT.as_millis()
);
/// How often to call a newcomer back before it counts as out of reach, and
/// how long each call may take
const CALLS: usize = 3;
const CALL_LIMIT: Duration = Duration::from_secs(3);
/// Pause after the leader refused this node's address
const REFUSED_PAUSE: Duration = Duration::from_secs(5);
/// How often the leader looks who answers
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// Pause before trying again what did not work
const RETRY: Duration = Duration::from_millis(500);

/// A leader that has not heard from a majority for this long is no longer
/// the primary: longer than an election takes, so by then there may be
/// another
const MAJORITY_LEASE: Duration = Duration::from_secs(2);

/// How long the node these metrics are from may still count itself as the
/// leader of a majority; None if it cannot
pub(crate) fn lease_left(m: &Metrics) -> Option<Duration> {
    // (the server state too, as a leader that steps down can still name
    // itself as the current one)
    if m.state != openraft::ServerState::Leader || m.current_leader != Some(m.id) {
        return None;
    }
    if m.membership_config.membership().voter_ids().count() == 1 {
        return Some(Duration::MAX);
    }
    let heard = m.last_quorum_acked.as_ref()?.elapsed();
    MAJORITY_LEASE.checked_sub(heard).filter(|d| !d.is_zero())
}

/// Resolves once this node does not lead a majority any more
pub(crate) async fn lost_lead(raft: &GameRaft) {
    let mut metrics = raft.metrics();
    loop {
        let Some(left) = lease_left(&metrics.borrow_watched()) else {
            return;
        };
        tokio::select! {
            () = tokio::time::sleep(left) => {}
            changed = metrics.changed() => if changed.is_err() { return },
        }
    }
}

/// How long a write may still be answered after this node stopped leading
const ANSWER_LIMIT: Duration = Duration::from_secs(1);

/// Wait for a write while this node leads, and a moment longer. Without a
/// majority it would wait for as long as that lasts, and whatever waits for
/// its turn to write with it.
pub(crate) async fn while_leading<T>(
    raft: &GameRaft,
    write: impl Future<Output = Result<T>>,
) -> Result<T> {
    let given_up = async {
        lost_lead(raft).await;
        tokio::time::sleep(ANSWER_LIMIT).await;
    };
    tokio::select! {
        biased;
        written = write => written,
        () = given_up => bail!(
            "this server lost touch with the cluster; the change may or may not be saved"
        ),
    }
}

/// Another voter to lead in this node's place: the one that has most of the
/// log
fn successor(m: &Metrics) -> Option<NodeId> {
    let replicated = m.replication.as_ref()?;
    let voters = m.membership_config.membership().voter_ids();
    let others = voters.filter(|id| *id != m.id);
    others.max_by_key(|id| replicated.get(id).cloned().flatten())
}

/// As the leader in `term`, offer the lead to another voter. From here on
/// nothing more is accepted in this term: if nobody takes over, this node
/// leads again only after an election. False if it does not lead in that
/// term, or is alone.
pub(crate) async fn give_up_lead(raft: &GameRaft, term: u64) -> bool {
    let m = raft.metrics().borrow_watched().clone();
    if m.state != openraft::ServerState::Leader || m.current_term != term {
        return false;
    }
    match successor(&m) {
        Some(to) => raft.trigger().transfer_leader(to).await.is_ok(),
        None => false,
    }
}

/// Turn on ticks, heartbeats and elections (off while the cluster has a
/// single member)
fn enable_cluster_timers(raft: &GameRaft) {
    let config = raft.runtime_config();
    config.tick(true);
    config.heartbeat(true);
    config.elect(true);
}

/// Change the membership, after any change in progress has finished
async fn change(raft: &GameRaft, change: ChangeMembers<NodeId, BasicNode>) -> Result<()> {
    change_to(raft, change, Former::Leave).await
}

/// What becomes of a voter that is one no more
#[derive(Clone, Copy, PartialEq, Eq)]
enum Former {
    Leave,
    StandBy,
}

async fn change_to(
    raft: &GameRaft,
    change: ChangeMembers<NodeId, BasicNode>,
    former: Former,
) -> Result<()> {
    let deadline = Instant::now() + CHANGE_LIMIT;
    loop {
        let changed = {
            let _turn = crate::db::run::write_turn().await?;
            let changed = raft.change_membership(change.clone(), former == Former::StandBy);
            let term = raft.metrics().borrow_watched().current_term;
            match while_leading(raft, async { Ok(changed.await) }).await {
                Ok(changed) => changed,
                Err(e) => {
                    // Perhaps half done: the leader in the next term
                    // finishes it (`abandoned_change`), so there must be one
                    give_up_lead(raft, term).await;
                    return Err(e);
                }
            }
        };
        let Err(e) = changed else {
            return Ok(());
        };
        let in_progress = matches!(
            e.api_error(),
            Some(ClientWriteError::ChangeMembershipError(
                ChangeMembershipError::InProgress(_)
            ))
        );
        if !in_progress || Instant::now() >= deadline {
            return Err(e.into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn one_node(id: NodeId, addr: &str) -> BTreeMap<NodeId, BasicNode> {
    BTreeMap::from([(id, BasicNode::new(addr))])
}

// ---------------------------------------------------------------------------
// The leader's side
// ---------------------------------------------------------------------------

impl ClusterService {
    /// Wait for this request's turn to change the membership. This node must
    /// lead then, and not only when the request came; if it does not: who
    /// does, if known.
    async fn turn(&self) -> Result<MutexGuard<'_, ()>, Option<String>> {
        if let Some(leader) = self.not_leader() {
            return Err(leader);
        }
        let turn = self.changing.lock().await;
        self.not_leader().map_or(Ok(turn), Err)
    }

    fn membership(&self) -> Membership {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        metrics.membership_config.membership().clone()
    }

    /// Let a new node in, as a learner: it votes once it has the data
    pub(super) async fn handle_join(&self, request: JoinRequest) -> JoinReply {
        let _turn = match self.turn().await {
            Ok(turn) => turn,
            Err(leader) => return JoinReply::NotLeader { leader },
        };
        let addr = request.advertise;
        if addr.is_empty() || addr.starts_with("0.0.0.0") {
            return JoinReply::Refused(format!("peers cannot reach a node at '{}'", addr));
        }
        let membership = self.membership();
        let here = membership.nodes().find(|(_, n)| n.addr == addr);
        let here = here.map(|(id, _)| *id);
        if let Err(why) = self.verify_newcomer(&addr, request.proof, here).await {
            return JoinReply::Refused(why);
        }
        if let Some(id) = here
            && let Err(e) = self.replace(id, &addr).await
        {
            warn!("cluster: replacing server {} failed: {}", id, e);
            return JoinReply::NotLeader { leader: None };
        }
        let membership = self.membership();
        match self.admit(&addr, &membership).await {
            Ok(node_id) => JoinReply::Joined { node_id },
            // Perhaps another node leads by now: it is to ask again
            Err(e) => {
                warn!("cluster: letting in the node at {} failed: {}", addr, e);
                JoinReply::NotLeader { leader: None }
            }
        }
    }

    /// Call the newcomer back at the address it gives: the others have to
    /// reach it there, and no running server may lose its place (`here`) to a
    /// machine that was given the same address
    async fn verify_newcomer(
        &self,
        addr: &str,
        proof: Option<String>,
        here: Option<NodeId>,
    ) -> Result<(), String> {
        let (Some(security), Some(proof)) = (&self.security, proof) else {
            // (an older version cannot prove anything)
            return match here {
                Some(id) => Err(format!("server {} is at {}", id, addr)),
                None => Ok(()),
            };
        };
        let mut found = Found::Another;
        for _ in 0..CALLS {
            let call = transport::find(addr, &proof, security);
            found = match tokio::time::timeout(CALL_LIMIT, call).await {
                Ok(found) => found,
                Err(_) => Found::Nobody("no answer".to_string()),
            };
            if !matches!(found, Found::Nobody(_)) {
                break;
            }
            tokio::time::sleep(RETRY).await;
        }
        match found {
            Found::TheNewNode => Ok(()),
            Found::Another => Err(format!(
                "another server is running at {addr}: give this one an address of its own \
                 (--advertise)"
            )),
            Found::Nobody(why) => Err(format!(
                "the cluster cannot reach this server at {addr} ({why}): open that port in its \
                 firewall, or say where it can be reached with --advertise"
            )),
        }
    }

    /// A machine that has lost its data asks from a member's address. A
    /// majority may count on the votes and the log that are gone, so it
    /// cannot go on as the same node: that one is removed, by a majority
    /// without it, and the machine joins as a new one.
    async fn replace(&self, id: NodeId, addr: &str) -> Result<()> {
        info!("cluster: server {} ({}) starts over", id, addr);
        let removal = if self.membership().voter_ids().any(|voter| voter == id) {
            ChangeMembers::RemoveVoters([id].into())
        } else {
            ChangeMembers::RemoveNodes([id].into())
        };
        change(&self.raft, removal).await
    }

    async fn admit(&self, addr: &str, membership: &Membership) -> Result<NodeId> {
        let node_id = self.record_new_id(addr, membership).await?;
        self.purge_start_of_log().await?;
        enable_cluster_timers(&self.raft);
        change(&self.raft, ChangeMembers::AddNodes(one_node(node_id, addr))).await?;
        info!("cluster: admitted node {} at {}", node_id, addr);
        Ok(node_id)
    }

    /// A new node's id: above every id ever handed out, and recorded through
    /// Raft first, so even after a failover nobody hands it out again
    async fn record_new_id(&self, addr: &str, membership: &Membership) -> Result<NodeId> {
        let recorded: Option<i64> = sqlx::query_scalar("SELECT MAX(node_id) FROM cluster_nodes")
            .fetch_one(&self.pool)
            .await?;
        let members = membership.nodes().map(|(id, _)| *id);
        let highest = members.chain(recorded.map(|id| id as NodeId)).max();
        let id = highest.unwrap_or(0) + 1;
        let record = Request::new(
            "INSERT INTO cluster_nodes (node_id, addr, added_at) VALUES (?, ?, ?)",
            vec![
                serde_json::json!(id),
                serde_json::json!(addr),
                serde_json::json!(crate::clock::rfc3339_now()),
            ],
        );
        let recorded = {
            let _turn = crate::db::run::write_turn().await?;
            let saved = self.raft.client_write(record);
            while_leading(&self.raft, async { Ok(saved.await?.data) }).await?
        };
        if !recorded.success {
            bail!("recording node {}: {:?}", id, recorded.error);
        }
        Ok(id)
    }

    /// What mudd_init wrote came before the log. So a newcomer must start
    /// from a copy of the tables, which it gets once the log does not reach
    /// back to its start.
    async fn purge_start_of_log(&self) -> Result<()> {
        let applied = {
            let metrics = self.raft.metrics();
            let metrics = metrics.borrow_watched();
            if metrics.purged.is_some() {
                return Ok(());
            }
            metrics.last_applied
        };
        self.raft.trigger().snapshot().await?;
        let taken = self
            .raft
            .wait(Some(PURGE_LIMIT))
            .metrics(
                |m| m.snapshot.is_some() && m.snapshot >= applied,
                "snapshot",
            )
            .await?;
        if let Some(snapshot) = taken.snapshot {
            self.raft.trigger().purge_log(snapshot.index).await?;
        }
        let purged = self.raft.wait(Some(PURGE_LIMIT));
        purged.metrics(|m| m.purged.is_some(), "purged").await?;
        Ok(())
    }

    pub(super) async fn handle_remove(&self, request: RemoveRequest) -> LeaderReply {
        let _turn = match self.turn().await {
            Ok(turn) => turn,
            Err(leader) => return LeaderReply::NotLeader { leader },
        };
        let id = request.node_id;
        let membership = self.membership();
        if membership.get_node(&id).is_none() {
            return LeaderReply::Refused(format!("node {} is not a member", id));
        }
        let voters: BTreeSet<NodeId> = membership.voter_ids().collect();
        let removal = if !voters.contains(&id) {
            ChangeMembers::RemoveNodes([id].into())
        } else if voters.len() > 1 {
            ChangeMembers::RemoveVoters([id].into())
        } else {
            return LeaderReply::Refused("cannot remove the last voter".to_string());
        };
        match change(&self.raft, removal).await {
            Ok(()) => {
                info!("cluster: node {} removed", id);
                LeaderReply::Done
            }
            Err(e) => LeaderReply::Refused(e.to_string()),
        }
    }

    /// Record that a member is now at another address
    pub(super) async fn handle_address(&self, request: AddressRequest) -> LeaderReply {
        let _turn = match self.turn().await {
            Ok(turn) => turn,
            Err(leader) => return LeaderReply::NotLeader { leader },
        };
        let AddressRequest { node_id, addr } = request;
        let membership = self.membership();
        if membership.get_node(&node_id).is_none() {
            return LeaderReply::Refused(format!("node {} is not a member", node_id));
        }
        if let Some((other, _)) = membership.nodes().find(|(_, n)| n.addr == addr) {
            return if *other == node_id {
                LeaderReply::Done
            } else {
                LeaderReply::Refused(format!("node {} is at {}", other, addr))
            };
        }
        let moved = ChangeMembers::SetNodes(one_node(node_id, &addr));
        match change(&self.raft, moved).await {
            Ok(()) => {
                info!("cluster: node {} is now at {}", node_id, addr);
                LeaderReply::Done
            }
            Err(e) => LeaderReply::Refused(e.to_string()),
        }
    }
}

/// Whether a change of the voters stands between its two steps, begun in an
/// earlier term: whoever asked for it is not there to take the second. Until
/// then both the old and the new voters need a majority.
fn abandoned_change(m: &Metrics) -> bool {
    let members = &m.membership_config;
    let joint = members.membership().get_joint_config().len() > 1;
    let begun = members.log_id().as_ref().map(|id| id.leader_id.term);
    joint && begun.is_some_and(|term| term < m.current_term)
}

// ---------------------------------------------------------------------------
// Every node's side
// ---------------------------------------------------------------------------

/// When to look again
enum Next {
    /// When something changes, or after this long
    Change(Duration),
    /// After a pause: something is to be tried again
    Retry,
}

/// Keeps this node's part of the membership right for as long as it runs
pub(super) struct MembershipWatch {
    pub raft: GameRaft,
    pub node_id: NodeId,
    /// The address peers reach this node at
    pub advertise: String,
    /// Members this node joined through: whom to ask until it knows others
    pub seeds: Vec<String>,
    pub security: Arc<ClusterSecurity>,
    /// This node's database
    pub pool: sqlx::SqlitePool,
    /// Set (before Raft is stopped) once this node finds it was removed
    pub removed: Arc<OnceLock<String>>,
}

impl MembershipWatch {
    pub async fn run(self) {
        let mut metrics = self.raft.metrics();
        let mut timers_on = false;
        let mut contacts = Contacts::default();
        let mut asked = Instant::now();
        loop {
            let m = metrics.borrow_watched().clone();
            if !timers_on && m.membership_config.membership().nodes().count() > 1 {
                enable_cluster_timers(&self.raft);
                timers_on = true;
            }
            if m.last_applied.is_some()
                && let Err(e) = self.security.learn_cluster_id(&self.pool).await
            {
                warn!("cluster: reading the cluster's id: {}", e);
            }
            let next = if lease_left(&m).is_some() {
                contacts.update(&m, |addr| self.security.problem(addr));
                self.lead(&m, &contacts).await
            } else {
                contacts = Contacts::default();
                self.follow(&m, &mut asked).await
            };
            match next {
                Next::Retry => tokio::time::sleep(RETRY).await,
                Next::Change(limit) => tokio::select! {
                    () = tokio::time::sleep(limit) => {}
                    changed = metrics.changed() => if changed.is_err() { return },
                },
            }
            if metrics.borrow_watched().running_state.is_err() {
                return;
            }
        }
    }

    fn recorded_address<'a>(&self, members: &'a Membership) -> Option<&'a str> {
        members.get_node(&self.node_id).map(|n| n.addr.as_str())
    }

    /// As the leader: record this node's own address if it changed (a single
    /// node has none until it is given cluster flags), finish what the last
    /// leader left, and see to it that the right servers vote
    async fn lead(&self, m: &Metrics, contacts: &Contacts) -> Next {
        let recorded = self.recorded_address(m.membership_config.membership());
        let (todo, done) = if recorded.is_some_and(|addr| addr != self.advertise) {
            (
                ChangeMembers::SetNodes(one_node(self.node_id, &self.advertise)),
                format!("node {} is now at {}", self.node_id, self.advertise),
            )
        } else if abandoned_change(m) {
            (
                ChangeMembers::AddVoterIds(BTreeSet::new()),
                "finished a change of the voters that the last leader began".to_string(),
            )
        } else if let Some(voters) = contacts.better_voters(m) {
            let done = format!("voting: {:?}", voters);
            (ChangeMembers::ReplaceAllVoters(voters), done)
        } else {
            return Next::Change(LOOK_AGAIN);
        };
        match change_to(&self.raft, todo, Former::StandBy).await {
            Ok(()) => info!("cluster: {}", done),
            Err(e) => debug!("cluster: not yet: {}: {}", done, e),
        }
        Next::Retry
    }

    /// Otherwise: tell the leader if this node has moved, and find out if it
    /// was removed. Nobody tells a removed node: it just hears no more from
    /// the leader. `asked` is when it last looked into that.
    async fn follow(&self, m: &Metrics, asked: &mut Instant) -> Next {
        let members = m.membership_config.membership();
        let recorded = self.recorded_address(members);
        // (let in, but without the data that says by whom)
        let unknown = members.nodes().next().is_none();
        let peers = match unknown {
            true => self.seeds.clone(),
            false => peer_addresses(members, self.node_id),
        };
        if peers.is_empty() {
            return Next::Change(Duration::MAX);
        }
        let moved = recorded.is_some_and(|addr| addr != self.advertise);
        if moved {
            self.announce_address(peers.clone()).await;
        }
        let silence = m.last_leader_contact.as_ref().map(|at| at.elapsed());
        let quiet_for = silence.map_or(Duration::ZERO, |s| SILENCE_LIMIT.saturating_sub(s));
        let left = quiet_for.max(ASK_AGAIN.saturating_sub(asked.elapsed()));
        if !left.is_zero() {
            return if moved {
                Next::Retry
            } else {
                Next::Change(left)
            };
        }
        *asked = Instant::now();
        if unknown {
            // The leader does not get through: perhaps this node has moved
            self.announce_address(peers.clone()).await;
        }
        let view = ask_peers_about(self.node_id, &peers, &self.security).await;
        if matches!(view, Some(v) if v.from_leader && !v.member) {
            let _ = self.removed.set(removed_message(self.node_id));
            let _ = self.raft.shutdown().await;
        }
        Next::Retry
    }

    /// Tell the leader, through any peer, where this node is now
    async fn announce_address(&self, mut targets: Vec<String>) {
        let mut asked = BTreeSet::new();
        while let Some(target) = targets.pop() {
            if !asked.insert(target.clone()) {
                continue;
            }
            let client = PeerClient::new(target, self.security.clone());
            match client.set_address(self.node_id, &self.advertise).await {
                Ok(LeaderReply::Done) => return,
                Ok(LeaderReply::NotLeader { leader }) => targets.extend(leader),
                Ok(LeaderReply::Refused(why)) => {
                    warn!("cluster: recording this node's address: {}", why);
                    tokio::time::sleep(REFUSED_PAUSE).await;
                    return;
                }
                Err(e) => debug!("cluster: announcing this node's address: {}", e),
            }
        }
    }
}

fn peer_addresses(members: &Membership, node_id: NodeId) -> Vec<String> {
    members
        .nodes()
        .filter(|(id, n)| **id != node_id && !n.addr.is_empty())
        .map(|(_, n)| n.addr.clone())
        .collect()
}

/// What a peer says about a node
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PeerView {
    /// The peer counts it as a member
    member: bool,
    /// The peer is the leader, whose membership is never behind
    from_leader: bool,
}

/// Ask all the peers whether `node_id` is a member: the leader's answer if
/// it can be reached, else that of a node that follows one. Best effort:
/// None if no such peer answers.
async fn ask_peers_about(
    node_id: NodeId,
    peers: &[String],
    security: &Arc<ClusterSecurity>,
) -> Option<PeerView> {
    let ask = |peer: &String| {
        let client = PeerClient::new(peer.clone(), security.clone());
        async move {
            let status = tokio::time::timeout(ASK_LIMIT, client.status()).await;
            let status = status.ok()?.ok()?;
            Some(PeerView {
                member: status.members.iter().any(|m| m.node_id == node_id),
                from_leader: status.leader? == status.node_id,
            })
        }
    };
    let views = futures_util::future::join_all(peers.iter().map(ask)).await;
    views.into_iter().flatten().max_by_key(|v| v.from_leader)
}

/// Whether a node was removed from its cluster while it was away.
/// `known_here` is whether its own copy of the membership lists it (None: it
/// has no copy). That copy can be out of date both ways: the leader stops
/// replicating to a node once it is removed, and a node that stopped while
/// joining may have only tables from before it was admitted. So the leader
/// decides if it can be asked.
fn was_removed(known_here: Option<bool>, peers: Option<PeerView>) -> bool {
    match (known_here, peers) {
        (_, Some(view)) if view.from_leader => !view.member,
        (Some(false), _) => true,
        (_, Some(view)) => !view.member,
        (_, None) => false,
    }
}

fn removed_message(node_id: NodeId) -> String {
    format!(
        "node {} was removed from the cluster; to rejoin, give --database a new file \
         and start with --join",
        node_id
    )
}

/// Fail if this node was removed while it was down: it may not come back
/// under its old id. `known` is the membership in its own database, `seeds`
/// more addresses to ask at.
pub(super) async fn refuse_if_removed(
    node_id: NodeId,
    known: Option<Membership>,
    seeds: &[String],
    security: Option<&Arc<ClusterSecurity>>,
) -> Result<()> {
    let known_here = known.as_ref().map(|m| m.get_node(&node_id).is_some());
    let mut peers = known.map_or_else(Vec::new, |m| peer_addresses(&m, node_id));
    peers.extend_from_slice(seeds);
    let view = match security {
        Some(security) => ask_peers_about(node_id, &peers, security).await,
        None => None,
    };
    if was_removed(known_here, view) {
        bail!(removed_message(node_id));
    }
    Ok(())
}

/// Ask the cluster to let this node in, trying the given members (and the
/// leader they name) until one does or `limit` passes: the node's new id
pub(super) async fn join_cluster(
    seeds: &[String],
    advertise: &str,
    proof: &str,
    security: Arc<ClusterSecurity>,
    limit: Duration,
) -> Result<NodeId> {
    let deadline = Instant::now() + limit;
    let mut targets: Vec<String> = seeds.to_vec();
    let mut problem = String::new();
    loop {
        let mut next: Vec<String> = Vec::new();
        for target in &targets {
            let client = PeerClient::new(target.clone(), security.clone());
            match client.join(advertise, proof).await {
                Ok(JoinReply::Joined { node_id }) => {
                    info!("cluster: joined via {} as node {}", target, node_id);
                    return Ok(node_id);
                }
                Ok(JoinReply::NotLeader { leader }) => {
                    if leader.is_none() {
                        problem = format!(
                            "The server at {target} is up, but the cluster has too few servers \
                             to let another in. If the others are lost for good, run `mudd_admin \
                             --database <DATABASE> recover` there"
                        );
                    }
                    next.extend(leader);
                }
                Ok(JoinReply::Refused(why)) => bail!("the cluster refused this node: {}", why),
                // What does not heal with time
                Err(e) if e.contains("authentication") || e.contains("schema version") => {
                    bail!("the cluster refused this node: {}", e)
                }
                Err(e) if e.contains("certificate") => {
                    bail!(
                        "the server at {} belongs to another cluster: get a new invitation (or, \
                         with --cluster-ca, check that file): {}",
                        target,
                        e
                    )
                }
                Err(e) => {
                    let now = format!("cannot reach the server at {target}: {e}");
                    if now != problem {
                        warn!("cluster: {}; trying again", now);
                        problem = now;
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            bail!(
                "could not join the cluster within {} s. {}. Is that server running, and its \
                 cluster port open in its firewall?",
                limit.as_secs(),
                problem
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        next.extend(seeds.iter().cloned());
        next.dedup();
        targets = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_was_removed() {
        let view = |from_leader, member| {
            Some(PeerView {
                member,
                from_leader,
            })
        };
        // The leader knows, whatever this node's copy says
        for known_here in [None, Some(true), Some(false)] {
            assert!(was_removed(known_here, view(true, false)));
            assert!(!was_removed(known_here, view(true, true)));
        }
        // A follower may be behind: believed unless this node knows of its
        // own removal
        assert!(was_removed(Some(true), view(false, false)));
        assert!(!was_removed(Some(true), view(false, true)));
        assert!(was_removed(Some(false), view(false, true)));
        // Nobody to ask
        assert!(was_removed(Some(false), None));
        assert!(!was_removed(Some(true), None));
        assert!(!was_removed(None, None));
    }
}
