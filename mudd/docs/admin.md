# Administrator Guide

How to install, configure, run and maintain a Mudcroft server. This page is
the canonical reference for the `mudd` and `mudd_init` command-line flags and
environment variables.

Related references:

- [API.md](API.md): HTTP and WebSocket API
- [permissions.md](permissions.md): access levels and the permission model
- [SCHEMA.md](../../SCHEMA.md): database tables

## Installation

### From source

```bash
git clone <repo-url> mudcroft
cd mudcroft/mudd
cargo build --release
```

This builds three binaries:

- `target/release/mudd`: the server
- `target/release/mudd_init`: creates and upgrades the database
- `target/release/mudd_admin`: account and cluster administration

To serve the web client from `mudd`, also build it:

```bash
(cd ../client && npm ci && npm run build)  # produces client/dist
```

To install system-wide, copy the binaries and also the core Lua library
(`mudd/lib/*.lua`), because `mudd_init` must be able to read it:

```bash
sudo install -m 755 target/release/mudd target/release/mudd_init target/release/mudd_admin /usr/local/bin/
sudo mkdir -p /usr/local/share/mudcroft
sudo cp -r lib /usr/local/share/mudcroft/lib
sudo cp -r ../client/dist /usr/local/share/mudcroft/www    # optional
```

Check the install:

```bash
mudd --version
mudd_init --version
```

## Command-Line Reference

### mudd_init

Creates a new database, or upgrades an existing one in place. Running it again
on the same database is safe. Schema upgrades live here, never in `mudd`:
the database records its schema version, `mudd` refuses a mismatch, and
`mudd_init` upgrades any schema since version 6 (see
[SCHEMA.md](../../SCHEMA.md)). A re-run at the current
version creates any missing tables and refreshes the core mudlib (except on
a member of a cluster: see [Upgrade a cluster](#upgrade-a-cluster)).

```
mudd_init --database <PATH> [--lib-dir <DIR>] [--lib <FILE.lua>]... [--force]
mudd_init --database <PATH> --empty
```

| Flag | Description |
|------|-------------|
| `-d`, `--database <PATH>` | SQLite database file. Created if missing, upgraded if present. Required. |
| `--lib-dir <DIR>` | Core mudlib directory. Every `*.lua` file in it is stored and becomes a default library for new universes. Default: `lib` **relative to the current directory**. |
| `--lib <FILE>` | Extra Lua file to store in `code_store` (repeatable). It is stored by hash only. It is not attached to any universe. |
| `-f`, `--force` | Replace an existing database by a new one. The old one stays until the new one is complete. |
| `--empty` | Create an empty database (schema only: no admin account, no mudlib) for a node that will join a cluster with `mudd --join`; its data arrives from the cluster. Refuses an existing file. |
| `-V`, `--version` | Print the version |

| Environment variable | Description |
|----------------------|-------------|
| `MUDD_ADMIN_USERNAME` | Username of the first account, created at the `admin` level. Required for a new database, ignored on upgrade. |
| `MUDD_ADMIN_PASSWORD` | Its password, at least 8 characters. Required for a new database, ignored on upgrade. |
| `RUST_LOG` | Log filter. Default `mudd=info`. |

> **Important: core library location.** The core commands (`get`, `drop`,
> `inventory`) and the combat helpers live in `mudd/lib/*.lua`. Without
> `--lib-dir`, `mudd_init` looks for `./lib`. If that directory does not exist,
> it logs `No core mudlib directory found at lib (skipping)` and continues.
> Universes created afterwards then have no core library, and those commands
> fail with Lua errors. Either run `mudd_init` from the `mudd/` directory or
> pass `--lib-dir` explicitly:
>
> ```bash
> mudd_init --database /var/lib/mudd/game.db --lib-dir /path/to/mudcroft/mudd/lib
> ```

Each universe records the library hashes current **when it is created**, in
`universes.config.lib_hashes`. Re-running `mudd_init` with newer library files
affects only universes created after that.

A database has one user at a time: `mudd`, `mudd_init` and the offline
`mudd_admin` commands take a lock on `<database>.lock` and exit if another
process holds it. The file stays there; leave it.

A new database is made as `<database>.new` and takes its place once complete,
so an interrupted `mudd_init` can simply be run again.

### mudd_admin

Administration. `set-level` and `reset-password` are offline and for a
single node: like `mudd_init` they write the database directly (outside Raft and the server's
caches), so **stop `mudd` first**: they refuse a database that a server is
using. They also refuse a cluster member's database
(changing one copy would leave the others different). `cluster` talks to a
running cluster (see [Clusters](#clusters)), including `cluster set-level`,
which goes through the leader so every node gets the change.

`recover` is offline too, and makes a cluster member's database a cluster of
its own: see [Clusters](#clusters).

`reset-password` is for an admin who is locked out. It asks for the new
password, or reads it from the `MUDD_NEW_PASSWORD` environment variable, and
ends the account's login. Anyone who knows their password changes it with
[`POST /auth/password`](API.md#post-authpassword).
In a cluster, make another account an `owner` with `cluster set-level` and
[reset the password](API.md#post-adminaccountsidpassword) as that account.

```
mudd_admin --database <PATH> set-level <USERNAME> <admin|owner|none>
mudd_admin --database <PATH> reset-password <USERNAME>
mudd_admin cluster --node <HOST:PORT> --cluster-ca <PEM> --cluster-secret-file <FILE> status
mudd_admin cluster --node <HOST:PORT> --cluster-ca <PEM> --cluster-secret-file <FILE> remove <NODE_ID>
mudd_admin cluster --node <HOST:PORT> --cluster-ca <PEM> --cluster-secret-file <FILE> set-level <USERNAME> <admin|owner|none>
mudd_admin cluster --node <HOST:PORT> --cluster-ca <PEM> --cluster-secret-file <FILE> load-mudlib <DIR>
```

`set-level` sets an account's global level: `admin` or `owner` apply in
every universe; `none` removes the global level (per-universe levels, set
with `game.set_access_level`, are unaffected). It refuses to remove the last
global admin or owner, and exits non-zero on an unknown account.

### mudd

Runs the server. The database must already exist (see `mudd_init`).

```
mudd --database <PATH> [--bind <ADDR>] [--static-dir <DIR>] [--auth-limit <N>]
     [--command-limit <N>]
     [--advertise <HOST:PORT> --cluster-cert <PEM> --cluster-key <PEM>
      --cluster-ca <PEM> --cluster-secret-file <FILE>
      [--cluster-listen <ADDR>] [--join <HOST:PORT,...>]]
```

| Flag | Default | Description |
|------|---------|-------------|
| `-d`, `--database <PATH>` | (required) | Database created by `mudd_init` |
| `-b`, `--bind <ADDR>` | `127.0.0.1:8080` | HTTP and WebSocket listen address. Use `0.0.0.0:8080` to accept remote connections. |
| `--static-dir <DIR>` | (none) | Serve the built web client (for example `client/dist`) on the same origin as the API. Requests no API route claims get the matching file, falling back to `index.html` for client-side routes. Startup fails if `DIR/index.html` is missing. Without this flag, `GET /` returns `{"name":"mudd","version":"..."}`. |
| `--auth-limit <N>` | `30` | Failed logins a minute per username and client, and twice that many login and registration requests per client; beyond ten times the rate of failures for one username across all clients, attempts for it go one at a time a second apart, except those from a device that logged in to the account before (a device token, kept in memory for 30 days), and beyond a hundred times they are refused; over it, `429` with `Retry-After`, before any password hashing. A client is an IPv4 address or an IPv6 /64. `0` turns the limits off. Behind a proxy every client shares the proxy's address. |
| `--command-limit <N>` | `300` | Commands a minute per account, in all universes together; over it, an `error` message and the command does not run. `0` turns the limit off. |
| `--advertise <HOST:PORT>` | (none) | Run as a cluster member, reachable by peers at this cluster-port address (not `0.0.0.0`). Requires the four `--cluster-*` files. Omit for a single node. See [Clusters](#clusters). |
| `--cluster-listen <ADDR>` | `0.0.0.0` and the `--advertise` port | Address the cluster port listens on |
| `--join <HOST:PORT,...>` | (none) | For a new node (database from `mudd_init --empty`): join through these members' cluster ports. Ignored once the node has joined (it remembers its id). |
| `--cluster-cert <PEM>` | | This node's certificate, signed by the cluster CA, with subjectAltName `DNS:mudd-cluster` |
| `--cluster-key <PEM>` | | The certificate's private key |
| `--cluster-ca <PEM>` | | The cluster CA certificate |
| `--cluster-secret-file <FILE>` | | The cluster's shared secret (at least 16 bytes) |
| `-V`, `--version` | | Print the version |

SIGTERM (as sent by `docker stop` or systemd) or SIGINT (Ctrl-C) stops
`mudd` gracefully: it stops accepting connections, lets in-flight HTTP
requests finish, and exits with status 0. Signals are handled from the
moment `mudd` starts, so one during startup stops it too; a second signal
exits at once without waiting.

> **Clusters.** Players may connect to any node: the leader (the primary)
> runs the game, and the other nodes relay to it. Known gaps are in
> docs/roadmap.md. See
> [Clusters](#clusters) and [docs/cluster-design.md](../../docs/cluster-design.md).

| Environment variable | Description |
|----------------------|-------------|
| `RUST_LOG` | Log filter. Default `mudd=info,tower_http=debug`. |
| `VENICE_API_KEY` | Enables the Lua `game.llm_chat` and `game.llm_image` calls. Supplies room backgrounds when OpenAI Images is disabled. |
| `VENICE_API_URL` | Venice API base URL. Default `https://api.venice.ai/api/v1`. |
| `OPENAI_API_KEY` | Enables OpenAI Images for room backgrounds, transparent sprites and reference edits. Takes precedence over Venice for room backgrounds. |
| `OPENAI_IMAGE_MODEL` | OpenAI image model. Defaults to `gpt-image-2.6-flare`. |
| `OPENAI_IMAGE_API_URL` | OpenAI Images base URL. Defaults to `https://api.openai.com/v1`. |
| `MUDD_AUTO_ROOM_ART` | Defaults to on when an image provider is configured. Set to `0` to make generation builder-initiated. |

When automatic room art is enabled, a logged-in visit to a room with no
background queues a generation. These requests use the server's API account.
Builders can open **Art studio** in the room panel or type
`roomart [--reference] [art direction]` and
`spriteart <object path> [--reference] [art direction]`.
Builders need modify permission on the subject. Sprite subjects must be in
the current room. With OpenAI, **Use current art as a reference** sends the
subject's existing artwork from Mudcroft's image store.
Configure the provider on each node that may become primary.

#### Working directory

`POST /universe/{id}/run_script` reads files from `scripts/` **relative to the
directory `mudd` was started in**. Start `mudd` from the directory that
contains your `scripts/` folder (the repository root, for the bundled
`scripts/cave_adventure.lua`), or set `WorkingDirectory=` under systemd.

### Logging

```bash
RUST_LOG=mudd=debug mudd --database /var/lib/mudd/game.db
RUST_LOG=mudd=warn  mudd --database /var/lib/mudd/game.db
RUST_LOG=mudd::api=debug,mudd::lua=trace mudd --database /var/lib/mudd/game.db
```

## Running Directly

```bash
cd mudcroft/mudd
export MUDD_ADMIN_USERNAME=admin
export MUDD_ADMIN_PASSWORD='choose-a-long-password'
./target/release/mudd_init --database /var/lib/mudd/game.db --lib-dir lib

cd ..   # repository root, so run_script finds scripts/
./mudd/target/release/mudd --database /var/lib/mudd/game.db \
    --bind 0.0.0.0:8080 --static-dir client/dist
```

Open `http://<host>:8080/` for the web client.

For a throwaway local server with a world already loaded, use
`scripts/testsrv.py start` (see [playtest.md](../../playtest.md)).

### systemd

```ini
# /etc/systemd/system/mudd.service
[Unit]
Description=Mudcroft server
After=network.target

[Service]
Type=simple
User=mudd
WorkingDirectory=/usr/local/share/mudcroft
ExecStart=/usr/local/bin/mudd --database /var/lib/mudd/game.db --bind 0.0.0.0:8080 --static-dir /usr/local/share/mudcroft/www
Restart=on-failure
Environment=RUST_LOG=mudd=info
# Environment=VENICE_API_KEY=...

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now mudd
```

## Docker

The `Dockerfile` builds a single image in which `mudd` serves everything
itself (web client, API, WebSocket, gzip and security headers), with no proxy
or process supervisor:

- `mudd`, `mudd_init` and `mudd_admin` in `/app`, the core library in
  `/app/lib`, `scripts/*.lua` in `/app/scripts` (for `run_script`) and the
  built web client in `/app/static`
- `mudd --static-dir /app/static` on port 8080, as the unprivileged user
  `appuser` (uid 1000), as the container's main process

```bash
docker run -d --name mudcroft --restart unless-stopped \
    -p 127.0.0.1:8080:8080 \
    -v mudcroft-data:/data \
    -e MUDD_ADMIN_USERNAME=admin \
    -e MUDD_ADMIN_PASSWORD='choose-a-long-password' \
    ghcr.io/jgarzik/mudcroft:latest
```

Then open `http://localhost:8080/`. Anything after the image name is passed
to `mudd` as further flags, such as `--command-limit 600`.

Images for amd64 and arm64 are published for each release as `latest` and
under its version (`0.6.0`, and `0.6` for the newest `0.6.x`). `edge` is the
newest commit on `main`. To build your own, run `docker build -t mudcroft .` and use
`mudcroft` as the image name.

On every start, `docker/entrypoint.sh` makes `/data` (and an existing
database) owned by `appuser`, since a bind mount may be root-owned. It then
runs `mudd_init --database "$MUDD_DATABASE_PATH" --lib-dir "$MUDD_LIB_DIR"` as
`appuser`: on the first start this creates the database, and on later starts
it upgrades it, so the admin variables are no longer needed. Finally it
replaces itself with `mudd` (via `setpriv`), so `docker stop`'s SIGTERM
reaches `mudd`, which shuts down gracefully. A new database without the admin
variables makes the container exit with status 1.

| Variable | Default | Used by |
|----------|---------|---------|
| `MUDD_DATABASE_PATH` | `/data/mudcroft.db` | `mudd_init` and `mudd --database` |
| `MUDD_BIND_ADDR` | `0.0.0.0:8080` | `mudd --bind` |
| `MUDD_LIB_DIR` | `/app/lib` | `mudd_init --lib-dir` |
| `MUDD_ADMIN_USERNAME`, `MUDD_ADMIN_PASSWORD` | (none) | `mudd_init`. Required on first start. |
| `RUST_LOG` | `mudd=info` | `mudd` |
| `VENICE_API_KEY`, `VENICE_API_URL` | (none) | `mudd` |
| `OPENAI_API_KEY`, `OPENAI_IMAGE_MODEL`, `OPENAI_IMAGE_API_URL`, `MUDD_AUTO_ROOM_ART` | See [mudd](#mudd) | `mudd` |

- **Volume:** `/data` holds the database. Mount it to keep data across
  containers.
- **Ports:** 8080 (`EXPOSE 8080`).
- **Health check:** the image's `HEALTHCHECK` runs
  `curl -fsS http://localhost:8080/health`.
- **Global levels:** with the container stopped, run `mudd_admin` against the
  volume, for example
  `docker run --rm -v mudcroft-data:/data --entrypoint /app/mudd_admin ghcr.io/jgarzik/mudcroft:latest --database /data/mudcroft.db set-level alice admin`
  (files it leaves root-owned are handed back to `appuser` on the next start).

## HTTPS

`mudd` speaks plain HTTP. Before letting people in from the internet, put a
reverse proxy with TLS in front of it: passwords and login tokens travel over
the connection. With [Caddy](https://caddyserver.com/), which gets the
certificate by itself and passes WebSockets through, this is the whole
`Caddyfile`:

```text
mud.example.org {
    reverse_proxy 127.0.0.1:8080
}
```

- Bind `mudd` to `127.0.0.1`, so that nobody goes around the proxy.
- The login limits count per address, and behind a proxy everyone has the
  proxy's. Raise `--auth-limit` for a busy server, and limit logins per
  address in the proxy.
- Game connections carry the login token in the URL (`/ws?...&token=`).
  `mudd` does not log it; keep it out of the proxy's access log too.

## Clusters

Several `mudd` nodes form one Raft cluster (design:
[docs/cluster-design.md](../../docs/cluster-design.md)). Nodes talk over a
separate **cluster port** with TLS, after which each connection presents a
**shared secret**. You supply the CA, the certificates and the secret; for
example with `openssl`:

```bash
# Cluster CA (keep ca.key offline)
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
    -keyout ca.key -out ca.pem -days 3650 -subj /CN=mudcroft-cluster-ca \
    -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign

# A node certificate; every node's must carry the name mudd-cluster
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
    -keyout node.key -out node.csr -subj /CN=mudd-cluster
printf 'subjectAltName=DNS:mudd-cluster\nextendedKeyUsage=serverAuth,clientAuth\n' > node.ext
openssl x509 -req -in node.csr -CA ca.pem -CAkey ca.key -CAcreateserial \
    -out node.pem -days 825 -extfile node.ext

# The shared secret
openssl rand -hex 32 > cluster.secret && chmod 600 cluster.secret
```

Peers verify a node's certificate against the CA under the name
`mudd-cluster`, whatever address they reach it at.

**Start the first node** from a normal database:

```bash
mudd_init --database node1.db --lib-dir lib      # with MUDD_ADMIN_* set
mudd --database node1.db --bind 0.0.0.0:8080 \
    --advertise 10.0.0.1:9000 \
    --cluster-cert node.pem --cluster-key node.key \
    --cluster-ca ca.pem --cluster-secret-file cluster.secret
```

An existing single-node database works too: it keeps its data and becomes
node 1.

**Add a node** from an empty database, joining any member:

```bash
mudd_init --database node2.db --empty
mudd --database node2.db --bind 0.0.0.0:8080 \
    --advertise 10.0.0.2:9000 --join 10.0.0.1:9000 \
    --cluster-cert node.pem --cluster-key node.key \
    --cluster-ca ca.pem --cluster-secret-file cluster.secret
```

The leader gives it an id, makes it a learner, sends it a copy of the game
data and gives it a vote if one is needed: see below. A member that is not the leader points the newcomer at
the leader. Once it has data the node remembers its id, so a restart needs
no `--join` (it is ignored); keep it on the command line until then, naming
more than one member if you can. A database that holds data is refused: one
that runs as a server of its own, or one with universes or accounts in it.
The database that the container makes by itself may join. Only node 1 ever
starts a cluster of its own, after listening for 3 s whether a running
cluster has a node at its address, which it then joins. Ids are never reused. A node with the wrong secret, another CA or
another database schema version is refused and exits at once.

**How many nodes:** the cluster sees to it by itself who counts.

| Nodes | The game goes on without |
|-------|--------------------------|
| 2 | the second one. If the first is lost, its data is safe on the second: see `recover` below. |
| 3 or 4 | any one of them |
| 5 or more | any two of them |

With four, the one left over stands by, and takes over the part of one that is
gone for 15 s.

**To move a node** to another address, restart it with a new `--advertise`
(and `--cluster-listen`, if you set it). It tells the others.

**If a node's disk is lost**, start the machine again with an empty database
and the same arguments. It joins again by itself and gets all the data, node 1
too.

**If most of the nodes are lost for good**, there is no majority to elect a
primary or to remove anybody. Make one that is left a cluster of its own:

1. Stop every node that still runs. If there are two, compare
   `last_log_index` in `cluster status` first, and take the higher one.
2. On that node: `mudd_admin --database node2.db recover`. It keeps its data
   and its id.
3. Start it, without `--join`, and add new nodes from empty databases.

Never do this while the others may still run or come back: the world would go
on twice. Nodes of the old cluster are refused by the new one.

**Inspect and remove nodes** through any member's cluster port (the tool
needs the CA and the secret, no certificate of its own):

```bash
mudd_admin cluster --node 10.0.0.1:9000 --cluster-ca ca.pem \
    --cluster-secret-file cluster.secret status       # JSON: members, leader, positions
mudd_admin cluster --node 10.0.0.1:9000 --cluster-ca ca.pem \
    --cluster-secret-file cluster.secret remove 3
```

`set-level` sets a global level on every node (through the leader, with the
same last-admin rule as the offline command). `load-mudlib` replaces the core
mudlib on every node, for worlds created from then on. `remove` goes to the leader
(a member that is not the leader names it),
and refuses to remove the last voter. Remove a machine that will not come
back. A removed node stops within
seconds, and refuses to start again with its old id, even if it was down
during the removal (it asks the members it knows); to bring the machine back, start it from an
empty database (`mudd_init --empty`) with `--join`, as a new node.

**Players and API clients may use any node.** The Raft leader is the
primary: it runs Lua, timers and status effects. Every other node is a
gateway: it serves the web client and images itself, forwards `/auth/*`, `/admin/*` and
`/universe/*` to the primary, and relays each game connection to a session
on the primary. When the primary fails (or steps down), a new one is
elected, rebuilds its caches from the tables and takes over timers and
effects; players on gateways see "The world shimmers as the servers change
hands" and land back in the world within about a second; players connected
to the old primary itself reconnect. A command in flight at that moment is
sent again by the gateway to the new primary, which runs it unless it was
already saved: it takes effect exactly once. Put a load balancer in
front of all nodes' HTTP ports.

Raft timing: heartbeat 100 ms, election timeout 400-800 ms once the cluster
has more than one member. Stopping the primary with SIGTERM (`docker stop`,
systemd) hands over first, without an election. With too few nodes for a
majority there is no primary: API requests get 503.

## The web client's admin screens

Most of what follows needs no command line. After login, the list of worlds
offers:

| Button | Who | What for |
|--------|-----|----------|
| **Create world** | global admins | A new universe, empty or with the sample adventure |
| **Server** | global admins | Open or close registration; find accounts, reset passwords, ban |
| **Manage** | a universe's admins and owner | See who is playing, kick, ban, lift bans; delete the universe (owner or global admin) |
| **Change password** | everyone | Also in the game's header |

The sections below give the same over HTTP, for scripts.

## Creating Universes

Universe creation requires an **admin** (or owner) bearer token. Log in first.
These examples use `jq`:

```bash
SERVER=http://127.0.0.1:8080
LOGIN=$(curl -s -X POST $SERVER/auth/login \
    -H 'Content-Type: application/json' \
    -d '{"username":"admin","password":"choose-a-long-password"}')
TOKEN=$(echo "$LOGIN" | jq -r .token)
ADMIN_ID=$(echo "$LOGIN" | jq -r .account_id)
```

Each account has one session token. Logging in again, for example in the web
client, replaces it and invalidates the token above.

Universe ids are DNS-style: 3-64 characters, lowercase letters, digits and
hyphens, starting and ending with an alphanumeric character, with no `--`.
Uppercase input is lowercased. Examples: `my-game`, `test123`, `rpg-world-2`.

### From JSON

```bash
curl -s -X POST $SERVER/universe/create \
    -H "Authorization: Bearer $TOKEN" \
    -H 'Content-Type: application/json' \
    -d '{"id":"my-game","name":"My World"}'
```

Response (201):

```json
{"id":"my-game","name":"My World","libs_loaded":["combat","commands","utils"]}
```

You own it; `owner_id` names another account instead. To start from the
sample world, add `"script":"cave_adventure.lua"` and
`"portal":"/rooms/cave-entrance"`: then it is ready to play.

The universe gets every core library from `mudd_init`. An optional `libs`
object (`{"name": "<lua source>"}`) adds libraries or overrides core ones by
name. An optional `config` object is stored as-is, plus the `lib_hashes` key
the server adds.

### From a ZIP file

```
universe.zip
├── universe.json        # the same fields as above, e.g. {"id": "...", "name": "..."}
└── lib/
    └── quests.lua       # every *.lua file becomes a library: this one is "quests"
```

```bash
curl -s -X POST $SERVER/universe/upload \
    -H "Authorization: Bearer $TOKEN" \
    -H 'Content-Type: application/octet-stream' \
    --data-binary @universe.zip
```

### Listing universes

```bash
curl -s $SERVER/universe/list -H "Authorization: Bearer $TOKEN"
```

Any logged-in account may list universes.

### Deleting a universe

Its owner or a global admin can delete it, with everything in it, for good.
Naming it again in the body guards against slips:

```bash
curl -s -X DELETE $SERVER/universe/my-game \
    -H "Authorization: Bearer $TOKEN" \
    -H 'Content-Type: application/json' -d '{"id":"my-game"}'
```

## Building and Opening a Universe

A new universe made without a script has no rooms. Until a spawn portal is set, players who connect
see `Universe not initialized. Wizards: use 'setportal' command.`

1. **Create rooms.** Either run a script file from `scripts/` (admin, or the
   universe's owner):

   ```bash
   curl -s -X POST $SERVER/universe/my-game/run_script \
       -H "Authorization: Bearer $TOKEN" \
       -H 'Content-Type: application/json' \
       -d '{"script":"cave_adventure.lua"}'
   # {"result":"Cave adventure created! Enter from: /rooms/cave-entrance"}
   ```

   Or connect as a wizard+ and build with `eval`, for example
   `eval return game.create_object("/rooms/hall", "room", nil, {name="Hall"}).id`.
   See [langtutor.md](langtutor.md).

2. **Set the portal.** As a universe admin+, over HTTP:

   ```bash
   curl -s -X POST $SERVER/universe/my-game/portal \
        -H "Authorization: Bearer $TOKEN" \
        -H 'Content-Type: application/json' \
        -d '{"room_id":"/rooms/cave-entrance"}'
   ```

   Or connect to the universe as a wizard+ and run
   `setportal /rooms/cave-entrance`. With no argument, `setportal` uses the
   room you are standing in; use `goto <room_id>` to get there first.

Wizard commands:

| Command | Description |
|---------|-------------|
| `goto <room_id>` | Teleport to a room in this universe (your player object moves too) |
| `setportal [room_id]` | Set the universe's spawn room: the given room, or the current one |
| `eval <lua>` | Run Lua as yourself, with the larger eval budget |

Both `goto` and `setportal` only see rooms in the current universe.

The portal is stored in `universe_settings` under the key `portal_room_id`:

```sql
SELECT value FROM universe_settings WHERE universe_id = 'my-game' AND key = 'portal_room_id';
```

## Accounts and Access Levels

Anyone can register:

```bash
curl -s -X POST $SERVER/auth/register \
    -H 'Content-Type: application/json' \
    -d '{"username":"player1","password":"password123"}'
```

Usernames must be 3-32 ASCII letters, digits, `_` or `-`, and passwords at
least 6 characters; anything else gets HTTP 400. New accounts are `player`.
For what each level may do, and how to change
levels (including creating the first `owner`, and how levels are cached), see
[permissions.md](permissions.md). The short version: as an admin, connect
and run

```
eval return game.set_access_level("<account_id>", "wizard")
```

The promotion applies at once, also to a player who is in the game.

### Closing registration

```bash
curl -s -X PUT $SERVER/admin/settings -H "Authorization: Bearer $TOKEN" \
    -H 'Content-Type: application/json' -d '{"registration":"closed"}'
```

Existing players can still log in. Send `open` to reopen it.

### Lost passwords, kicks and bans

Global admins act on the whole server, through
[`/admin/accounts`](API.md#get-adminaccounts): find an account, set a new
password for it, ban it or lift its ban.

The admins and the owner of a universe look after their own. In the game:

```
kick <player> [reason]
ban <player> [reason]
unban <player>
```

or [over HTTP](API.md#moderating-a-universe). A kicked player can come right
back; a ban lasts until it is lifted. Nobody can do any of this to someone at
their own level or above.

## Lua Execution Limits

| Execution | Instructions | Wall time | DB calls | Venice calls | Memory |
|-----------|--------------|-----------|----------|--------------|--------|
| `eval`, `run_script`, `get`/`drop`/`inventory` | 10,000,000 | 5 s | 10,000 | 5 | 64 MB |
| Object code: hooks, verbs, timers, `use_object` | 1,000,000 | 500 ms | 100 | 5 | 64 MB |

Exceeding a limit aborts the script with an error such as
`instruction limit exceeded (1000001 > 1000000)`.

## Monitoring

```bash
curl -s http://127.0.0.1:8080/health
# {"status":"healthy","database":"ok"}       HTTP 200
# {"status":"unhealthy","database":"error"}  HTTP 503
```

`GET /` returns `{"name":"mudd","version":"0.6.0"}`, but only when
`--static-dir` is not set. With it, `/` serves the client.

## Backup and Restore

The database uses WAL mode. Either use SQLite's online backup:

```bash
sqlite3 /var/lib/mudd/game.db ".backup /backup/game.db"
```

Or stop the server and copy all three files:

```bash
sudo systemctl stop mudd
cp /var/lib/mudd/game.db /var/lib/mudd/game.db-wal /var/lib/mudd/game.db-shm /backup/ 2>/dev/null
sudo systemctl start mudd
```

To restore a `.backup` copy:

```bash
sudo systemctl stop mudd
cp /backup/game.db /var/lib/mudd/game.db
rm -f /var/lib/mudd/game.db-wal /var/lib/mudd/game.db-shm
sudo systemctl start mudd
```

### Restore a cluster

Back up any one node, as above; a running one with `.backup`. A node's backup
records the whole cluster, so by itself it would wait for the others:

1. Stop every node.
2. Restore the copy on one machine and run
   `mudd_admin --database game.db recover`.
3. Start it without `--join` (as a single server, or with the cluster flags).
4. Start the other machines from empty databases with `--join`.

## Upgrading

```bash
sudo systemctl stop mudd
# install the new binaries and lib/ files, then:
mudd_init --database /var/lib/mudd/game.db --lib-dir /usr/local/share/mudcroft/lib
sudo systemctl start mudd
```

`mudd_init` runs the schema migrations and refreshes `core_lib_hashes`.
Accounts and game data are kept. `mudd` itself can be stopped and started
again on the same database at any time: it resumes the persisted Raft state
(vote, log, membership) instead of initializing a new cluster, and adds newer
Raft columns to older databases on startup. Existing universes keep their library
versions (see [mudd_init](#mudd_init)).

### Upgrade a cluster

**The same schema version** (if it is another, `mudd_init` on a stopped node
refuses, and changes nothing): one node at a time, stop it, install the new
version, start it, and wait until `cluster status` shows it caught up. Then load the new mudlib, once, through
any node:

```bash
mudd_admin cluster --node 10.0.0.1:9000 --cluster-ca ca.pem \
    --cluster-secret-file cluster.secret \
    load-mudlib /usr/local/share/mudcroft/lib
```

**Another schema version**: the nodes share a log of SQL, so their tables must
change at the same point in it. Upgrade one node, and start the others from it:

1. Remove every node but the primary (`cluster remove`). They stop; keep their
   databases until you are done.
2. Upgrade the remaining node [like a single server](#upgrading): stop, install,
   `mudd_init`, start. Players are offline only for this step.
3. On every other node, install the new version and join from an empty
   database (`mudd_init --empty`, `mudd --join`), as a new node.

`mudd_init` refuses to change the schema of a cluster member, and nodes with
different schema versions refuse to talk to each other.

`mudd_init` leaves the mudlib of a cluster member alone, as its copy of the
game data would then differ from the others.

## Troubleshooting

| Message | Cause and fix |
|---------|---------------|
| `Database file not found: <path>. Run mudd_init to create it.` | `mudd` never creates a database. Run `mudd_init` first, or check the path. |
| `MUDD_ADMIN_USERNAME environment variable required for new database` | Set `MUDD_ADMIN_USERNAME` and `MUDD_ADMIN_PASSWORD` when creating a database. They are not needed for upgrades. |
| `Admin password must be at least 8 characters` | Use a longer `MUDD_ADMIN_PASSWORD`. |
| `Database is missing required table '<name>'` | Run `mudd_init` on the database to migrate it. |
| `Database schema version N does not match this mudd (M). Run mudd_init to upgrade it.` | The database was made by a different version. Run `mudd_init` on it. |
| `Database schema version N predates version M and there is no upgrade from it; create a new database` | (from `mudd_init`) No upgrade path exists from that version. Create a new database. |
| `Database has no admin account. Run mudd_init to create a valid database.` | No account has `access_level` `admin` or `owner`. `mudd_init` will not add one to an existing database. Run `mudd_admin --database <PATH> set-level <USERNAME> admin`. |
| `--static-dir <dir> has no index.html (build the client first)` | Run `npm run build` in `client/`, or fix the path. |
| `Address already in use` | Another process holds the `--bind` port. Pick another address or stop that process. |
| `get`/`drop`/`inventory` reply with a Lua error about `Commands` | The universe has no core library. It was created after a `mudd_init` that did not find `lib/`. Re-run `mudd_init` with `--lib-dir`, then create a new universe. |
| `Universe not initialized. Wizards: use 'setportal' command.` | No portal is set. See [Building and Opening a Universe](#building-and-opening-a-universe). |
| `Script not found: <name> (...)` from `run_script` | `mudd` was started outside the directory that contains `scripts/`. See [Working directory](#working-directory). |
| `Permission denied: wizard+ required for eval` | Promote the account. |
| `instruction limit exceeded (...)` | The script hit its budget. See [Lua Execution Limits](#lua-execution-limits). |

## Useful SQL

```sql
-- Accounts
SELECT id, username, access_level, created_at FROM accounts;

-- Universes
SELECT id, name, owner_id, created_at FROM universes;

-- Objects per universe
SELECT universe_id, COUNT(*) FROM objects GROUP BY universe_id;

-- Path grants
SELECT universe_id, grantee_id, path_prefix, can_delegate FROM path_grants;

-- Pending call_out timers
SELECT id, object_id, method, fire_at FROM timers ORDER BY fire_at;

-- Credit balances
SELECT player_id, balance FROM credits WHERE universe_id = 'my-game';

-- Universe settings, including the portal
SELECT * FROM universe_settings WHERE universe_id = 'my-game';
```

Changes made with SQL bypass Raft and the server's in-memory caches. Make them
with the server stopped.
