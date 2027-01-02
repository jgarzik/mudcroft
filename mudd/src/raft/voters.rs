//! Who votes, kept right by the leader without anybody's help.
//!
//! Every server has all the data, but only voters count toward the majority
//! that a change needs. So their number is odd: an even one has to have one
//! more server running, and can do without no more of them. Two voters are
//! the worst case, as both must run. A server left over stands by: it has a
//! full copy, serves players, and takes the place of a voter that is lost.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use openraft::async_runtime::Instant as _;
use tokio::time::Instant;
use tracing::{info, warn};

use super::membership::Metrics;
use super::types::NodeId;

/// More voters make every change slower, and do not make the game safer
const MAX_VOTERS: usize = 5;
/// A server not heard from for this long is not counted on
const QUIET: Duration = Duration::from_secs(2);
/// The log says so after this long
const REPORTED: Duration = Duration::from_secs(5);
/// And a server standing by gets its vote after this long. Nothing is lost if
/// it comes back after all: it then stands by itself.
const LOST: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Health {
    /// Running, with all the data
    Ready,
    /// Running, and still receiving the data
    Behind,
    /// Not heard from lately
    Quiet,
    /// Not heard from for so long that another should take its place
    Lost,
}

/// Since when the leader has not heard from which servers
#[derive(Debug, Default)]
pub(super) struct Contacts {
    quiet: BTreeMap<NodeId, Instant>,
    reported: BTreeSet<NodeId>,
}

/// How long ago a server answered the leader
pub(super) fn last_contact(m: &Metrics, id: NodeId) -> Option<Duration> {
    let answered = m.heartbeat.as_ref()?.get(&id)?.as_ref()?;
    Some(answered.elapsed())
}

impl Contacts {
    /// Look at who answers, and log who stops or starts to. `problem` is
    /// what went wrong last with the server at an address.
    pub fn update(&mut self, m: &Metrics, problem: impl Fn(&str) -> Option<String>) {
        let members = m.membership_config.membership();
        self.quiet.retain(|id, _| members.get_node(id).is_some());
        self.reported.retain(|id| members.get_node(id).is_some());
        for (id, node) in members.nodes().filter(|(id, _)| **id != m.id) {
            if last_contact(m, *id).is_some_and(|ago| ago < QUIET) {
                self.quiet.remove(id);
                if self.reported.remove(id) {
                    info!("cluster: server {} ({}) is back", id, node.addr);
                }
                continue;
            }
            let since = self.quiet.entry(*id).or_insert_with(Instant::now);
            if since.elapsed() >= REPORTED && self.reported.insert(*id) {
                warn!(
                    "cluster: server {} ({}) does not answer: {}",
                    id,
                    node.addr,
                    problem(&node.addr).unwrap_or_else(|| "no connection".to_string())
                );
            }
        }
    }

    fn health(&self, m: &Metrics, id: NodeId) -> Health {
        if id == m.id {
            return Health::Ready;
        }
        match self.quiet.get(&id) {
            Some(since) if since.elapsed() >= LOST => Health::Lost,
            Some(_) => Health::Quiet,
            None if has_the_data(m, id) => Health::Ready,
            None => Health::Behind,
        }
    }

    /// Who should vote, if not those who do
    pub fn better_voters(&self, m: &Metrics) -> Option<BTreeSet<NodeId>> {
        let members = m.membership_config.membership();
        let voters: BTreeSet<NodeId> = members.voter_ids().collect();
        let health = members
            .nodes()
            .map(|(id, _)| (*id, self.health(m, *id)))
            .collect();
        better_voters(m.id, &voters, &health)
    }
}

/// Whether a server has everything up to the last change of the membership,
/// and so to its own admission: the copy of the tables has arrived, and the
/// log since
fn has_the_data(m: &Metrics, id: NodeId) -> bool {
    let admitted = m.membership_config.log_id().as_ref();
    let replicated = m.replication.as_ref().and_then(|r| r.get(&id)?.as_ref());
    matches!((admitted, replicated), (Some(admitted), Some(upto)) if upto >= admitted)
}

fn better_voters(
    leader: NodeId,
    voters: &BTreeSet<NodeId>,
    health: &BTreeMap<NodeId, Health>,
) -> Option<BTreeSet<NodeId>> {
    let of = |id: &NodeId| health.get(id).copied().unwrap_or(Health::Lost);
    let mut better = voters.clone();
    let standing_by = |wanted| {
        let all = health.iter();
        all.filter(move |(id, h)| !voters.contains(id) && **h == wanted)
            .map(|(id, _)| *id)
    };
    let mut ready = standing_by(Health::Ready);

    if let Some(lost) = voters.iter().find(|id| of(id) == Health::Lost)
        && let Some(replacement) = ready.next()
    {
        better.remove(lost);
        better.insert(replacement);
        return Some(better);
    }
    let missing = if voters.len().is_multiple_of(2) { 1 } else { 2 };
    if voters.len() + missing <= MAX_VOTERS {
        let more: Vec<NodeId> = ready.take(missing).collect();
        if more.len() == missing {
            better.extend(more);
            return Some(better);
        }
    }
    // One too many, and nobody about to make it odd: the least useful goes
    if missing == 1 && standing_by(Health::Behind).next().is_none() {
        let others = voters.iter().filter(|id| **id != leader);
        let spare = others.max_by_key(|id| (of(id) != Health::Ready, **id))?;
        better.remove(spare);
        return Some(better);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::Health::{Behind, Lost, Quiet, Ready};
    use super::*;

    fn better(voters: &[NodeId], health: &[Health]) -> Option<Vec<NodeId>> {
        let health = (1..).zip(health.iter().copied()).collect();
        let voters = voters.iter().copied().collect();
        better_voters(1, &voters, &health).map(|v| v.into_iter().collect())
    }

    /// An odd number of voters, as many as there are servers for
    #[test]
    fn test_number_of_voters() {
        assert_eq!(better(&[1], &[Ready]), None);
        assert_eq!(better(&[1], &[Ready, Ready]), None, "two: one stands by");
        assert_eq!(better(&[1], &[Ready; 3]), Some(vec![1, 2, 3]));
        assert_eq!(better(&[1], &[Ready, Ready, Behind]), None, "not yet");
        assert_eq!(better(&[1], &[Ready, Ready, Quiet]), None);
        assert_eq!(better(&[1, 2, 3], &[Ready; 4]), None);
        assert_eq!(better(&[1, 2, 3], &[Ready; 5]), Some(vec![1, 2, 3, 4, 5]));
        assert_eq!(better(&[1, 2, 3, 4, 5], &[Ready; 7]), None, "enough");
    }

    /// An even number (a voter was removed, or an older version made it so)
    /// becomes odd: one more if there is one, else one fewer, never the leader
    #[test]
    fn test_even_number_of_voters() {
        assert_eq!(better(&[1, 2], &[Ready; 3]), Some(vec![1, 2, 3]));
        assert_eq!(better(&[1, 2], &[Ready; 2]), Some(vec![1]));
        assert_eq!(better(&[1, 2], &[Ready, Ready, Behind]), None, "soon");
        assert_eq!(
            better(&[1, 2, 3, 4], &[Ready, Quiet, Ready, Ready]),
            Some(vec![1, 3, 4])
        );
    }

    /// A lost voter is replaced, if anybody can take its place
    #[test]
    fn test_lost_voter() {
        let voters = [1, 2, 3];
        assert_eq!(better(&voters, &[Ready, Lost, Ready]), None);
        assert_eq!(
            better(&voters, &[Ready, Lost, Ready, Ready]),
            Some(vec![1, 3, 4])
        );
        assert_eq!(better(&voters, &[Ready, Lost, Ready, Behind]), None);
        assert_eq!(better(&voters, &[Ready, Quiet, Ready, Ready]), None);
        assert_eq!(better(&[1, 3, 4], &[Ready; 4]), None, "back: it stands by");
    }
}
