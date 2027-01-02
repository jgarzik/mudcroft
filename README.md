# Mudcroft

Mudcroft is a multi-user dungeon (MUD): a text world that many people play
in at once, from a browser. The world is programmable from inside. Rooms,
items and creatures carry sandboxed Lua code, in the tradition of
[LP-MUD](docs/lpmud-history.md), and the people who build it change it while
others play. The server, `mudd`, is written in Rust; the client is React.

![Fighting the Cave Troll in the sample world](docs/images/play.png)

## Try it

With Docker, one command runs a server with its web client:

```bash
docker run --rm --name mudcroft -p 127.0.0.1:8080:8080 \
    -v mudcroft-data:/data \
    -e MUDD_ADMIN_USERNAME=admin -e MUDD_ADMIN_PASSWORD='change-me-please' \
    ghcr.io/jgarzik/mudcroft:latest
```

1. Open <http://localhost:8080> and log in as `admin` with that password.
2. Choose **Create world**, give it a name, and leave **Start with the
   sample adventure** ticked.
3. Enter the world. Type `look`, then `south` and `west`, and
   `talk to elder`. `help` lists the commands.

Friends register their own accounts on the login page. Ctrl+C stops the
server; the same command starts it again with everything as it was. To let
other machines connect, use `-p 8080:8080` and put HTTPS in front (see
[Running a server](mudd/docs/admin.md)).

`latest` is the newest release. Releases are also tagged by version number,
and `edge` follows `main`.

## What it does

- **Worlds in Lua.** Objects have path ids (`/rooms/dark-cave`), classes with
  inheritance, and code: hooks such as `on_enter` and `on_death`, custom
  verbs, timers and heartbeats. Every run gets a fresh sandbox with limits on
  instructions, memory, time and database calls.
- **Code runs as its owner.** Players, builders, wizards, admins and owners
  have different rights, builders get areas of their own, and no code can
  spend a player's credits without asking.
- **A game engine to build on.** Combat in rounds, equipment, damage types,
  status effects, creatures that attack, flee, wander and respawn, corpses,
  shops and credits. Each world sets its own rules, including none of it.
- **Many worlds on one server**, each with its own libraries, rules, staff
  and balances.
- **Running it.** Create worlds, close registration, reset passwords, kick
  and ban from the browser or over HTTP.
- **Live room scenes** show who and what is in a room. With an OpenAI or
  Venice key, the server paints them.
- **One file or a cluster.** Everything is in one SQLite database, written
  through a Raft log. Start [two more servers](mudd/docs/admin.md#clusters),
  one command each, and the game survives losing one.

Mudcroft is pre-1.0: interfaces may still change between releases, and
`mudd_init` upgrades existing databases.

## Build from source

You need a current stable Rust toolchain, Node.js 22.13+ (22.x) or 24+ with
npm, and Python 3.10+ for the scripts.

```bash
(cd mudd && cargo build --release)
(cd client && npm ci && npm run build)
scripts/testsrv.py start        # prints the URL and admin login; Ctrl+C stops it
```

This serves the sample world from a throwaway database.
[CONTRIBUTING.md](CONTRIBUTING.md) covers tests and development;
[mudd/docs/admin.md](mudd/docs/admin.md) covers a lasting installation.

## Documentation

| To | Read |
|----|------|
| Build a world | [langtutor.md](mudd/docs/langtutor.md), a tutorial, and [langref.md](mudd/docs/langref.md), the Lua API. [cave_adventure.lua](scripts/cave_adventure.lua) is the sample world. |
| Run a server | [admin.md](mudd/docs/admin.md), [permissions.md](mudd/docs/permissions.md) |
| Write a client or tool | [API.md](mudd/docs/API.md), the HTTP and WebSocket API |
| Work on Mudcroft | [CONTRIBUTING.md](CONTRIBUTING.md), [design.md](mudd/docs/design.md), [SCHEMA.md](SCHEMA.md), [roadmap.md](docs/roadmap.md) |

Report security problems privately: see [SECURITY.md](SECURITY.md).

## License

MIT; see [LICENSE](LICENSE).
