# Multi-node Mudcroft: cluster design

Status: implemented. See [cluster operation](../mudd/docs/admin.md#clusters)
for setup and [known issues](roadmap.md#multi-node-coherence) for limitations.

## Goals and decisions already made

- Raft is always on; a single node is just a one-member cluster.
- One **primary** (the Raft leader) runs all Lua, timers, heartbeats and the
  effect scheduler, and executes every player command.
- Other nodes are **gateways**: they hold players' WebSocket connections and
  forward commands to the primary, and its output back.
- The cluster port is protected by **TLS plus a shared secret**.
- The tables, written only through Raft, are the source of truth; in-memory
  maps are caches (see `CLAUDE.md`).

Non-goals for now: sharding universes across primaries, multi-region,
reads served by gateways for gameplay.

## Why single-primary keeps this simple

Every write originates on the primary, and the primary applies its own writes
before `client_write` returns. So as long as a new primary has applied
everything its predecessors committed **before** it executes anything, all
game logic sees consistent state, exactly as on a single node. That gives:

- **No cache invalidation on apply.** Caches (classes, access levels, effects,
  timers, verbs) are used for gameplay on the primary. A node rebuilds them
  from the tables when it becomes primary.
  This replaces the roadmap item "invalidate per-node caches on apply".
- **No write forwarding.** `RaftWriter` on a non-primary returns a
  `NotPrimary` error; nothing on a gateway writes. (roodb makes the same
  choice: secondaries are read-only.)
- **No distributed locks.** The effect write lock, image jobs and so on stay
  process-local, because only one process runs them.

## Node roles and lifecycle

Each node watches its Raft state, current leader, and term. To *lead* is to be
the Raft leader and to have heard from a majority in the last 2 s: a leader
that is cut off does not notice otherwise, and by then there may be another.

**Becoming primary** (in order):

1. `raft.ensure_linearizable(ReadPolicy::ReadIndex)`: confirms leadership
   with a quorum and waits until this node has applied everything committed
   before its term.
2. Rebuild every cache from its table: classes, access levels, status
   effects, timers and heartbeats, custom verbs.
3. Start the timer, effect and combat schedulers and orphaned-session
   recovery. Each task restarts with backoff if it panics. Timers and effects use
   absolute deadlines, so anything due during the failover fires at once,
   and only once: the old primary's writes either committed (and the new
   primary sees them) or they did not.
4. Accept gateway streams and local game connections, in this term.

**Losing primary** (a newer leader, or no majority): stop the schedulers
(abort their tasks), close game sessions so they can reconnect to the new
primary, and clear the action registry. Without a majority, also end the
term: offer the lead to another voter (`transfer_leader`), after which Raft
accepts nothing more in it. A write still waiting is answered within a second,
with "may or may not be saved".

**A run is saved only in the term it began in** (`TermWriter`). It reads,
decides, then writes; if another node led in between, what it read may be out
of date, even if this node leads again by the time it commits. Raft checks the
term as it accepts the entry.

**Nothing makes Raft write its log while a run writes.** A run holds SQLite's
write lock from its first write until it ends, which can be seconds, and
Raft's core handles no heartbeat answers while it waits for that lock: the
leader would take itself for cut off. So logins, membership changes and log
purges wait for their turn (`db::run::write_turn`), as runs do.

**A clean stop** (SIGTERM) hands the lead to the voter with the most of the
log first, so nobody waits for an election.

**A node that returns** after being cut off asks the others whether it could
win (Raft's pre-vote) before it calls an election, so it does not unseat a
healthy leader.

## Gateways

Players may connect to any node. On a gateway:

- **WebSocket:** the gateway opens a dedicated cluster TLS connection for
  each relayed player. It sends `GameOpen` with the universe and session
  token, then relays text frames in both directions. The primary verifies
  the token and runs the same session loop as a local connection. An end
  frame distinguishes an intentional session close from a dropped primary.
- **HTTP API** (`/auth/*`, `/admin/*`, `/universe/*`): forwarded to the primary over the
  cluster port (method, path, `Authorization`, body; status, content type,
  `Retry-After` and body come back). A gateway never answers these from its own possibly stale copy.
- **Served locally:** the web client (`--static-dir`), images
  (`/images/{hash}`; one that has not arrived yet comes from the primary),
  `/health`, which checks the local database, and `/ready`, which asks the
  primary whether it is one (`api/ready.rs`).

**Failover as seen by a player:** the gateway's stream drops, or the gateway
learns that another node is the primary (a host that hangs or loses power
closes no connection). It waits for the new leader in its metrics,
reconnects, and re-opens each session. The player gets a notice, `welcome`, and a fresh `room` message.
The browser renews its scene subscription at `welcome`. Players connected
directly to the old primary reconnect themselves. The election timeout is
400–800 ms, and the gateway retries for up to 30 seconds.

**A lost machine closes nothing.** So each end that holds a connection pings
(`api/liveness.rs`): a node its players, a gateway also the primary, for every
session it relays. Who leaves two pings unanswered is gone.

**Gateways retry in-flight commands.** The gateway sends each command
with an id. The primary records that id in the command's Raft batch
(`applied_commands`) and answers `done`. After a primary change the
gateway resends unanswered commands with their original ids. The new
primary checks those ids before running the commands. The database's
primary key rejects duplicate ids in concurrent batches.

## Cluster transport

One TLS listener per node on `--cluster-listen`, carrying Raft RPCs, gateway
streams and forwarded HTTP. Following roodb, which has run this in
production-like tests:

- Raw TCP inside TLS (`tokio-rustls`), frames
  `[type u8][len u32 BE][body]`, `TCP_NODELAY`, and each frame sent
  as one write (roodb saw delayed-ACK stalls longer than the RPC timeout with
  two writes).
- One persistent connection per peer for Raft RPCs, reconnect and retry once
  on a failed reused connection; every RPC wrapped in a timeout from
  `option.soft_ttl()` (openraft leaves timeouts to the transport).
- Snapshots on a dedicated connection, streamed in 1 MiB chunks with a stall
  timeout, cancellable.
- Structured frame bodies use JSON. Snapshot chunks carry raw bytes. See
  `mudd/src/raft/transport.rs`.

**Security:**

- **By secret** (`--cluster`, `raft/keys.rs`): the first node makes up a random
  secret, and an invitation (`raft/invitation.rs`) carries it, with the members'
  addresses, to a new one. All nodes work out the same Ed25519 key from it and
  show the public half as it is (RFC 7250 raw public keys, TLS 1.3). Callers
  accept that key only. There is no certificate to make, and none expires.
- **By certificate** (`--cluster-cert`, `--cluster-key`, `--cluster-ca`,
  `--cluster-secret-file`): the operator supplies them, and callers verify the
  server against the CA.
- After the TLS handshake, the connecting side sends `Hello` with the secret (or
  a value worked out from it), compared in constant time. The listener closes
  connections that fail this.
- What a node was told about its cluster stays in its own `raft_meta`
  (`raft/setup.rs`), so it starts without cluster flags from then on. With the
  operator's certificates nothing is kept.
- The public port (players, HTTP) is unchanged.

## Snapshots

The tables are the state machine, already on disk, so a snapshot is only a
**position**: taking one syncs what was applied and lets Raft purge its log
through it. It costs the same whatever the size of the database. The data is
copied when another node needs it.

- **Take:** after 1,000 log entries, read the applied position, then commit
  once with a sync.
- **Send:** `VACUUM INTO` a private directory next to the database copies it
  while writes continue; Raft's own tables are dropped from the copy. The
  file is streamed in 1 MiB chunks. The copy carries its own position, which
  can be later than the one Raft asked for: everything in it is committed,
  and the receiver continues from there.
- **Install:** attach the received file and replace the game tables in one
  transaction with foreign keys deferred. The receiver keeps its connection
  pool and its own Raft log and vote.

A copy that fails is logged on both sides, and the next try waits 10 s: each
writes and sends all of it.

A copy never passes through memory whole. It needs as much free disk space
as the database, on both sides, until it is installed. Copies that a killed
server leaves behind are deleted when it starts.

## Membership

The replicated membership is the only record of who belongs, who votes and
where each node is. What remains to be done is read off it, by every node for
its own part (`raft/membership.rs`), so a new leader carries on where the
last one stopped.

- **Bootstrap:** `mudd_init` creates the database. On first startup `mudd`
  initializes the one-member cluster as node 1.
- **Join:** a new node starts with `--join`, and `mudd` makes its database. It claims its ports first: a node that could not
  serve must not join. Any member that is not the leader answers with the
  leader's address. The leader records a new id through the log, makes the
  node a member (a learner), and only then tells it its id, so no node acts
  for a cluster that does not know it.
- **Vote:** the leader decides who votes (`raft/voters.rs`), from who answers
  it and who has the data: an odd number, at most 5. Of two nodes one votes,
  since with two voters the loss of either would stop the game. A node left
  over stands by: it has all the data and serves players, but does not count
  toward the majority. Ticks, heartbeats and elections are switched on
  (`runtime_config()`) when the second member arrives.
- **Lost voter:** one that has not answered for 15 s loses its vote to a node
  that stands by, if there is one. Coming back, it stands by.
- **Half-done changes:** Raft changes the voters in two steps, and needs a
  majority of both the old and the new voters in between. If the leader goes
  after the first, the next one takes the second. It cannot tell a removal
  from another change, so a node is never thrown out that way: it stands by.
- **Calling back:** before the leader lets a node in, it calls the address the
  node gives, and the node answers with the random proof it sent along. So an
  address that the others cannot reach is refused at once, with the reason, and
  so is one where another server runs. Silence is not enough to take a member's
  place: that member may only hang.
- **Lost disk:** a node with no data asks to join from a member's address. The
  majority may be counting on the votes and the log it lost, so it must not go
  on under its old id. The leader removes that member, with a majority that
  does without it, and lets the machine in under a new id. Node 1 has no
  `--join` and would found a cluster, so it first listens for 5 s: a leader
  calls at every member's address, a node without a leader calls the others
  every second, and a node with a new database that is called joins the
  caller's cluster. (If node 1 led, the others need over a second to miss it.) In a cluster by secret it has made up a
  new one and cannot understand the callers, so it refuses to start and asks for
  an invitation.
- **Which node:** Raft's messages name the node they are for, and another that
  gets them refuses. An address can be out of date or wrong, and a leader that
  reached itself there would count its own log twice toward a majority.
- **Which cluster:** a cluster has a random id, replicated with its data
  (`server_settings`), and nodes name it in `Hello`. Address, CA and secret
  do not tell clusters apart: a machine can come back with another database,
  and a recovered cluster has the old one's.
- **Lost majority:** `mudd_admin recover` makes a stopped node the only member
  of a new cluster. It appends a membership of one to the node's log, in a
  later term, and gives the cluster another id. Everything in the log is kept,
  since this node cannot know which of its last entries a majority had.
- **Move:** a node restarted with another `--advertise` tells the leader,
  which records the address.
- **Remove:** `mudd_admin cluster remove <node>` (talks to the leader over
  the cluster port with the secret); refuses to remove the last voter. Ids
  are never reused. A removed node that is running finds out (without a
  leader, it asks the members it knows) and stops; it also refuses to start.
  The leader's word decides, as a node's own copy can be out of date either
  way.
- **Inspect:** `mudd_admin cluster status`: members, who votes and leads, and,
  asked at the leader, when each last answered, how much of the log it has and
  what is wrong with its connection. The leader also logs when a node stops
  answering and when it is back.
- Each node needs `--advertise` (an address peers can reach; `0.0.0.0` is
  refused).

## Durability

Appending to the Raft log syncs to disk. Applying a batch uses SQLite
`synchronous = NORMAL` and records `last_applied` in the same transaction as
the game data. A snapshot begins with a syncing commit so the log can be
purged through the snapshot's position.

## Operational notes

- Nodes' clocks must be synchronized (NTP): timers and effects use absolute
  wall-clock deadlines, and a new primary with a skewed clock fires them
  early or late.
- Give each node that can become primary the same image provider settings
  ([configuration](../mudd/docs/admin.md#mudd)).
- Losing a majority means no primary within 2 s: requests get 503 and players
  a "world unavailable" notice until a majority is back.
- Every node must have the same tables, as the log is SQL. A node sends its
  schema version in `Hello`; another one is refused
  ([upgrading](../mudd/docs/admin.md#upgrade-a-cluster)).
- Nothing writes game tables outside Raft once a node is in a cluster:
  `mudd_init` refuses to change the schema there, and the mudlib is loaded with
  `mudd_admin cluster load-mudlib`.
- Backups: Raft is not a backup. `VACUUM INTO` from any node (it is
  consistent while running) to offsite storage. A node's copy records the
  whole cluster: [restore it](../mudd/docs/admin.md#restore-a-cluster) with
  `recover`.

## Cluster tests

A cluster harness starting several `mudd` processes on random ports, by
invitation or with certificates generated at test time by the `openssl` CLI. The
suite covers:

- A 3-node cluster forms by `--join`; writes replicate.
- A player on a gateway plays normally (move, say, take, attack, verbs), and
  hears a player connected to the primary.
- Kill the primary: players on gateways continue within 2 s, see the notice
  and a room message; no committed data lost; a heartbeat and a call_out due
  during the failover each fire exactly once.
- Freeze the primary (`SIGSTOP`): the same, though its connections stay open.
- Stop all but one node: it answers that it cannot save, at once.
- Cut a node off and let it back: the leader stays.
- A late joiner receives a snapshot while writes continue, then follows the
  log; its database matches the leader's.
- A wrong secret, an unknown CA and a removed node are refused.
- The standalone server runs the same game logic.

## Decisions in the implementation

1. **Membership:** `--join` with learner-then-voter promotion; no static
   `--peers` list.
2. **Peer authentication:** shared secret over server-verified TLS. The cluster
   makes the secret, and its key from it, unless the operator supplies a CA,
   certificates and secret.
3. **In-flight commands at failover:** gateways retry commands using
   their ids. The primary checks `applied_commands` before re-executing.
4. **Custom verbs:** stored in the `actions` table and loaded by the primary.
