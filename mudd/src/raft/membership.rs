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
use openraft::async_runtime::WatchReceiver;
use openraft::errors::{ChangeMembershipError, ClientWriteError};
use openraft::{BasicNode, ChangeMembers, RaftMetrics};
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::GameRaft;
use super::transport::{
    AddressReply, AddressRequest, ClusterSecurity, ClusterService, JoinReply, JoinRequest,
    PeerClient, RemoveReply, RemoveRequest,
};
use super::types::{NodeId, Request, TypeConfig};

type Metrics = RaftMetrics<TypeConfig>;
type Membership = openraft::alias::MembershipOf<TypeConfig>;

/// How long to wait for another membership change to finish
const CHANGE_LIMIT: Duration = Duration::from_secs(10);
/// How long to wait for the log to be purged
const PURGE_LIMIT: Duration = Duration::from_secs(30);
/// How long a peer may take to say whether a node is a member
const ASK_LIMIT: Duration = Duration::from_secs(5);
/// A node that has had no leader for this long asks whether it was removed
const LEADERLESS_LIMIT: Duration = Duration::from_secs(3);
/// Pause before trying again what did not work
const RETRY: Duration = Duration::from_millis(500);

/// Whether the node these metrics are from leads: its server state too, as a
/// leader that steps down can still name itself as the current one
pub(crate) fn leads(m: &Metrics) -> bool {
    m.state == openraft::ServerState::Leader && m.current_leader == Some(m.id)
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
    let deadline = Instant::now() + CHANGE_LIMIT;
    loop {
        let Err(e) = raft.change_membership(change.clone(), false).await else {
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
    fn membership(&self) -> Membership {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        metrics.membership_config.membership().clone()
    }

    /// Let a new node in, as a learner: it votes once it has the data
    pub(super) async fn handle_join(&self, request: JoinRequest) -> JoinReply {
        if let Some(leader) = self.not_leader() {
            return JoinReply::NotLeader { leader };
        }
        let addr = request.advertise;
        if addr.is_empty() || addr.starts_with("0.0.0.0") {
            return JoinReply::Refused(format!("peers cannot reach a node at '{}'", addr));
        }
        let _one_at_a_time = self.changing.lock().await;
        let membership = self.membership();
        if let Some((id, _)) = membership.nodes().find(|(_, n)| n.addr == addr) {
            return self.join_again(*id, &addr, &membership).await;
        }
        match self.admit(&addr, &membership).await {
            Ok(node_id) => JoinReply::Joined { node_id },
            // Perhaps another node leads by now: it is to ask again
            Err(e) => {
                warn!("cluster: letting in the node at {} failed: {}", addr, e);
                JoinReply::NotLeader { leader: None }
            }
        }
    }

    /// A node that has nothing asks from a member's address. A learner may
    /// (it crashed while joining, or the answer got lost). A voter had data,
    /// and a majority may count on the votes and the log it has lost.
    async fn join_again(&self, id: NodeId, addr: &str, membership: &Membership) -> JoinReply {
        if membership.voter_ids().any(|voter| voter == id) {
            return JoinReply::Refused(format!(
                "{} is node {}, which had data; if that is lost for good, remove the node first \
                 (mudd_admin cluster remove {})",
                addr, id, id
            ));
        }
        match self.raft.trigger().allow_next_revert(&id, true).await {
            Ok(_) => JoinReply::Joined { node_id: id },
            Err(_) => JoinReply::NotLeader { leader: None },
        }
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
        let recorded = self.raft.client_write(record).await?.data;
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

    pub(super) async fn handle_remove(&self, request: RemoveRequest) -> RemoveReply {
        if let Some(leader) = self.not_leader() {
            return RemoveReply::NotLeader { leader };
        }
        let _one_at_a_time = self.changing.lock().await;
        let id = request.node_id;
        let membership = self.membership();
        if membership.get_node(&id).is_none() {
            return RemoveReply::Refused(format!("node {} is not a member", id));
        }
        let voters: BTreeSet<NodeId> = membership.voter_ids().collect();
        let removal = if !voters.contains(&id) {
            ChangeMembers::RemoveNodes([id].into())
        } else if voters.len() > 1 {
            ChangeMembers::RemoveVoters([id].into())
        } else {
            return RemoveReply::Refused("cannot remove the last voter".to_string());
        };
        match change(&self.raft, removal).await {
            Ok(()) => {
                info!("cluster: node {} removed", id);
                RemoveReply::Removed
            }
            Err(e) => RemoveReply::Refused(e.to_string()),
        }
    }

    /// Record that a member is now at another address
    pub(super) async fn handle_address(&self, request: AddressRequest) -> AddressReply {
        if let Some(leader) = self.not_leader() {
            return AddressReply::NotLeader { leader };
        }
        let _one_at_a_time = self.changing.lock().await;
        let AddressRequest { node_id, addr } = request;
        let membership = self.membership();
        if membership.get_node(&node_id).is_none() {
            return AddressReply::Refused(format!("node {} is not a member", node_id));
        }
        if let Some((other, _)) = membership.nodes().find(|(_, n)| n.addr == addr) {
            return if *other == node_id {
                AddressReply::Done
            } else {
                AddressReply::Refused(format!("node {} is at {}", other, addr))
            };
        }
        let moved = ChangeMembers::SetNodes(one_node(node_id, &addr));
        match change(&self.raft, moved).await {
            Ok(()) => {
                info!("cluster: node {} is now at {}", node_id, addr);
                AddressReply::Done
            }
            Err(e) => AddressReply::Refused(e.to_string()),
        }
    }
}

/// A learner that has everything up to its own admission: the copy of the
/// tables has arrived, and the log since
fn ready_learner(m: &Metrics) -> Option<NodeId> {
    let admitted = m.membership_config.log_id().as_ref()?;
    let replicated = m.replication.as_ref()?;
    let mut learners = m.membership_config.membership().non_write_voter_ids();
    learners.find(|id| matches!(replicated.get(id), Some(Some(upto)) if upto >= admitted))
}

// ---------------------------------------------------------------------------
// Every node's side
// ---------------------------------------------------------------------------

/// Whether all is as it should be, or something is to be tried again
enum Outcome {
    Settled,
    Retry,
}

/// Keeps this node's part of the membership right for as long as it runs
pub(super) struct MembershipWatch {
    pub raft: GameRaft,
    pub node_id: NodeId,
    /// The address peers reach this node at
    pub advertise: String,
    pub security: Arc<ClusterSecurity>,
    /// Set (before Raft is stopped) once this node finds it was removed
    pub removed: Arc<OnceLock<String>>,
}

impl MembershipWatch {
    pub async fn run(self) {
        let mut metrics = self.raft.metrics();
        let mut timers_on = false;
        let mut leaderless_since: Option<Instant> = None;
        loop {
            let m = metrics.borrow_watched().clone();
            let members = m.membership_config.membership();
            if !timers_on && members.nodes().count() > 1 {
                enable_cluster_timers(&self.raft);
                timers_on = true;
            }
            // (a learner does not campaign, so it can go on naming a leader
            // that no longer knows it)
            let is_voter = members.voter_ids().any(|id| id == self.node_id);
            if is_voter && m.current_leader.is_some() {
                leaderless_since = None;
            } else {
                leaderless_since.get_or_insert_with(Instant::now);
            }

            let outcome = if leads(&m) {
                self.lead(&m).await
            } else {
                self.follow(&m, &mut leaderless_since).await
            };
            match outcome {
                Outcome::Retry => tokio::time::sleep(RETRY).await,
                Outcome::Settled if metrics.changed().await.is_err() => return,
                Outcome::Settled => {}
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
    /// node has none until it is given cluster flags), and give learners
    /// that are ready their vote
    async fn lead(&self, m: &Metrics) -> Outcome {
        let recorded = self.recorded_address(m.membership_config.membership());
        let (todo, done) = if recorded.is_some_and(|addr| addr != self.advertise) {
            (
                ChangeMembers::SetNodes(one_node(self.node_id, &self.advertise)),
                format!("node {} is now at {}", self.node_id, self.advertise),
            )
        } else if let Some(id) = ready_learner(m) {
            (
                ChangeMembers::AddVoterIds([id].into()),
                format!("node {} is a voter", id),
            )
        } else {
            return Outcome::Settled;
        };
        match change(&self.raft, todo).await {
            Ok(()) => info!("cluster: {}", done),
            Err(e) => debug!("cluster: not yet: {}: {}", done, e),
        }
        Outcome::Retry
    }

    /// Otherwise: tell the leader if this node has moved, and find out if it
    /// was removed, which the leader does not tell a removed node
    async fn follow(&self, m: &Metrics, leaderless_since: &mut Option<Instant>) -> Outcome {
        let members = m.membership_config.membership();
        let peers = peer_addresses(members, self.node_id);
        let recorded = self.recorded_address(members);
        if recorded.is_some_and(|addr| addr != self.advertise) {
            self.announce_address(peers).await;
            return Outcome::Retry;
        }
        let Some(since) = *leaderless_since else {
            return Outcome::Settled;
        };
        if since.elapsed() < LEADERLESS_LIMIT || peers.is_empty() {
            return Outcome::Retry;
        }
        *leaderless_since = None;
        let view = ask_peers_about(self.node_id, &peers, &self.security).await;
        if matches!(view, Some(v) if v.from_leader && !v.member) {
            let _ = self.removed.set(removed_message(self.node_id));
            let _ = self.raft.shutdown().await;
        }
        Outcome::Retry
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
                Ok(AddressReply::Done) => return,
                Ok(AddressReply::NotLeader { leader }) => targets.extend(leader),
                Ok(AddressReply::Refused(why)) => {
                    warn!("cluster: recording this node's address: {}", why);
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
        "node {} was removed from the cluster; to rejoin, start from an empty database \
         (mudd_init --empty) with --join",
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
    security: Arc<ClusterSecurity>,
    limit: Duration,
) -> Result<NodeId> {
    let deadline = Instant::now() + limit;
    let mut targets: Vec<String> = seeds.to_vec();
    loop {
        let mut next: Vec<String> = Vec::new();
        for target in &targets {
            let client = PeerClient::new(target.clone(), security.clone());
            match client.join(advertise).await {
                Ok(JoinReply::Joined { node_id }) => {
                    info!("cluster: joined via {} as node {}", target, node_id);
                    return Ok(node_id);
                }
                Ok(JoinReply::NotLeader { leader }) => next.extend(leader),
                Ok(JoinReply::Refused(why)) => bail!("the cluster refused this node: {}", why),
                // What does not heal with time
                Err(e) if e.contains("authentication") || e.contains("schema version") => {
                    bail!("the cluster refused this node: {}", e)
                }
                Err(e) if e.contains("certificate") => {
                    bail!(
                        "cannot verify the cluster's certificate (another CA?): {}",
                        e
                    )
                }
                Err(e) => debug!("cluster: join via {}: {}", target, e),
            }
        }
        if Instant::now() >= deadline {
            bail!("could not join the cluster via {:?}", seeds);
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
