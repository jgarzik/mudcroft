# Roadmap and known issues

Everything here is planned or broken, not built. What exists today is
described in [mudd/docs/design.md](../mudd/docs/design.md).

## Known issues

Verified limitations in the current code.

### Multi-node coherence

Clusters work as described in `docs/cluster-design.md` (joining, the
primary lifecycle, gateways, failover), with these gaps:

- **Players on the primary itself are not retried.** A player connected
  directly to the primary that dies reconnects; a command in flight then is
  lost unless the client resends it with its `id` (the web client does not).
- **Device tokens can run out.** The in-memory store holds 200,000 (10 per
  account). Registering about 20,000 accounts fills it. Live tokens are
  never evicted (expired ones are swept out when room is needed, and an
  expired token is never accepted), so new devices are then not remembered
  (they log in normally, without the fast lane during an attack on their
  name) until tokens expire: to keep the store full an attacker must log
  every account in again within each 30 days. Accepted as is
  (`mudd/src/api/devices.rs`).
- **Snapshots are held in memory whole.** A snapshot travels in 1 MiB
  chunks, but is built, sent and installed from one in-memory buffer (the
  whole game database) on each side (`mudd/src/raft/storage.rs`,
  `transport.rs`).

## Raft cluster operation

Clusters are built (see [cluster-design.md](cluster-design.md)): `--join`
membership, a TLS cluster port with a shared secret, a single primary that
runs the game, gateways that relay to it, and failover. Planned:

- **Typed log entries** instead of raw SQL (each command is one entry,
  with its id: `mudd/src/db/run.rs`, `applied_commands`):

  ```rust
  pub enum GameLogEntry {
      CreateUniverse { universe_id, name, owner_account_id, initial_config },
      DeleteUniverse { universe_id },
      Mutations { universe_id, command_id, sql_statements: Vec<String> },
      StoreCode { universe_id, hash, code, author_account_id },
  }
  ```

- **Streamed snapshots** built and installed without holding the whole
  database in memory (see [known issues](#known-issues)).
- **Node configuration file** (TOML), in addition to the CLI flags.

## Storage

- **Per-universe databases**: a shared database for accounts and the
  universe registry, plus one database per universe, under a data directory
  (`raft/`, `shared.db`, `universes/*.db`). Today everything is in one file.
- **Event log** table (event type, actor, target, room, data) for auditing
  and moderation.
- **Backups**: Raft replicates but is not an offsite backup; add periodic
  SQLite backups to object storage.

## Economy and limits

- **Credit costs for actions.** Draft prices, in US cents before conversion
  to credits:

  | Action | Cost |
  |--------|------|
  | Venice fast / smart / vision chat | 2¢ / 20¢ / 10¢ |
  | Venice image | 5¢ |
  | Room background | 7¢ |
  | Object creation | 10¢ |
  | Bot monthly fee | 50¢ |
  | Class definition | $50 |

  The proposed credit charge goes to the universe. The operator pays the
  image or chat provider. Lua Venice calls already charge the configured
  `venice_chat_cost` or `venice_image_cost`. Room art uses the operator's
  provider account and carries no in-game credit charge.
- **Execution cost model** charging per instruction block, DB read, DB write,
  LLM tier, image and object creation.
- **Credit ledger**: a `credit_transactions` table (amount, type
  spend/refund/grant, spend category) and lifetime spend, instead of a bare
  balance.
- **Rate limits for bots and AI**: 10 LLM calls a minute per account and 60
  Venice calls a minute per bot. Today commands are limited per account
  (`--command-limit`), Venice per universe and code owner, and the sandbox
  caps calls per execution.

## Game logic

- **Weapon `on_hit` handler**: weapons deal damage parts of several types
  (`damage_parts`, `Combat.attack_extended`); a weapon's own code run on a
  hit is not built.
- **High-occupancy rooms**: above about 100 occupants, send an aggregated
  view (count, notable entities, sampled chat).
- **Global commands** registered from Lua: today a custom verb belongs to
  an object or a room.

## Lua API

Candidate `game.*` functions that do not exist (the current
list is in [langref.md](../mudd/docs/langref.md)):

- Environment: `deep_inventory`, `present_living`, `get_parent` alias,
  `is_living`
- Actions and commands: `get_actions`, `register_command`,
  `unregister_command`
- Classes: `has_class`, `update_class`, `get_ancestors`, class handlers
  defined in `define_class` (only properties are kept today)
- Timers: `find_call_out`
- Status effects: `apply_status`, `remove_status`, `has_status`,
  `get_statuses`
- AI: `generate_room_image`
- Time and randomness: `random` (seeded per execution), `advance_time`
- Players: `disconnect`, `get_all_players`
- Logging: `log(level, message)` with rate limiting
- Simul-efuns loaded into every sandbox: `this_player()`, `this_object()`,
  `say`, `tell`, `shout`, `emote`

## Images and themes

- Use the universe's `theme_id` for the welcome message and image prompts
  (today always `sierra-retro`).
- Charge credits for room images.
- Sprite placement and scale controls for builders.
- Sprite health bars and alternate artwork for combat or lighting states.

## Accounts and moderation

- **Cross-universe identity**: the account as the global identity, with
  friends, and mail between universes.
- **Last login** on accounts, and bans that expire.
- **Archiving** a universe instead of deleting it.
- **Moderation views** over the event log.

## Monitoring

- Prometheus metrics: Raft state, connections, Lua execution time, Venice
  latency.
- Alerts for no leader, replication lag, slow Lua and Venice errors.

## Deployment

Today there is a single-container Docker image (`Dockerfile`, `docker/`):
one `mudd` serving the client and the API. Planned:

- Docker Compose for a three-node cluster plus the client (with
  operator-supplied cluster certificates and secret).
- A script to start a local three-node cluster.
- Performance work under load.
