# mudd

`mudd` is the Mudcroft game server: a multi-user dungeon with sandboxed Lua
scripting, persisted in SQLite and written through a Raft log.

## Features

- **Sandboxed Lua:** per-execution limits on instructions, memory, wall time,
  database calls and Venice calls.
- **LPC-style objects:** path ids such as `/rooms/cave-entrance`, built-in base
  classes plus `game.define_class`.
- **Object code:** attach Lua to objects (`code_hash`). It runs as the object's
  owner:
  - room and NPC hooks: `on_enter`, `on_leave`, `on_damage`, `on_death`
  - custom verbs registered with `game.add_action`
  - `game.use_object`
- **Timers:** one-shot `game.call_out` and recurring `game.set_heart_beat`
  survive restarts.
- **Messaging:** `say`, `tell`, `shout` and `emote`, plus `game.send`,
  `game.broadcast` and `game.broadcast_region` from Lua.
- **Combat:** fights in rounds, equipment, damage types, status effects, and
  creatures that attack, flee, wander and respawn.
- **Moderation:** kicks, bans and password resets, per universe and for the
  whole server.
- **Permissions:** five access levels (player, builder, wizard, admin, owner),
  per-universe path grants and object ownership. See
  [docs/permissions.md](docs/permissions.md).
- **Multiplayer over WebSocket.** Authentication uses opaque random session
  tokens and salted Argon2id password hashes.
- **Web client:** `--static-dir` serves the built React client (`client/dist`)
  on the same origin.
- **Image generation** (optional) uses OpenAI or Venice for room backgrounds
  and OpenAI for transparent sprites. Venice also powers the Lua chat and
  image functions.
- **SQLite storage** in WAL mode. Live game writes go through OpenRaft.
  The server runs on one node by default and supports
  [TLS-connected clusters](docs/admin.md#clusters).

## Quick start

Run these commands from the `mudd/` directory:

```bash
# 1. Build the server, and the web client if you want it
cargo build --release
(cd ../client && npm ci && npm run build)

# 2. Create the database and load the core Lua library from lib/
DB="$(mktemp -d)/mudcroft.db"
MUDD_ADMIN_USERNAME=admin MUDD_ADMIN_PASSWORD=secretpass123 \
    ./target/release/mudd_init --database "$DB" --lib-dir lib

# 3. Start the server (stop and restart it on the same "$DB" at any time)
./target/release/mudd --database "$DB" --bind 127.0.0.1:8080 \
    --static-dir ../client/dist
```

Without `--lib-dir`, `mudd_init` looks for `./lib` and logs when it skips the core
library if it is not there. Universes created afterwards then lack `get`,
`drop` and `inventory`.

Open <http://127.0.0.1:8080/> and log in as `admin`. A new database has no
universes: choose **Create world**. Over HTTP, use
[`POST /universe/create`](docs/API.md#post-universecreate).

To get a server with a world already loaded, run `scripts/testsrv.py start`
from the repository root (see [../playtest.md](../playtest.md)).

All flags and environment variables for `mudd` and `mudd_init`, plus Docker
and systemd setups, are in [docs/admin.md](docs/admin.md).

## Tests

```bash
cargo test --lib             # unit tests (fast)
cargo test --release         # all tests, including integration tests that spawn mudd
cargo clippy --all-targets   # lint
```

For browser end-to-end tests (Playwright, headless Chromium), run
`scripts/e2e.py` from the repository root.

## Documentation

- [docs/API.md](docs/API.md): HTTP and WebSocket API
- [docs/admin.md](docs/admin.md): installation, CLI reference, Docker, operations
- [docs/permissions.md](docs/permissions.md): access levels and permission checks
- [docs/langtutor.md](docs/langtutor.md): building content in Lua
- [docs/langref.md](docs/langref.md): Lua `game.*` API reference
- [../SCHEMA.md](../SCHEMA.md): database schema

## License

MIT; see [LICENSE](../LICENSE).
