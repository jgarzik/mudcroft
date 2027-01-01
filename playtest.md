# Play-testing by hand

How to start a server with the sample world and what to try in it. Automated
tests are in [CONTRIBUTING.md](CONTRIBUTING.md#test).

## Start

Build once, then run the server from the repository root:

```bash
(cd mudd && cargo build --release)
(cd client && npm ci && npm run build)
scripts/testsrv.py start
```

It creates a throwaway database, starts `mudd` with the web client, creates
the universe `test-world` and loads `scripts/cave_adventure.lua`. When it
prints `READY FOR PLAY-TESTING`, open <http://127.0.0.1:8080> and log in as
`admin` / `testpass123`, or register a player. Ctrl+C, or
`scripts/testsrv.py stop` from another terminal, stops it and deletes its
files.

| Environment variable | Default | Effect |
|----------------------|---------|--------|
| `PORT` | `8080` | Listen port. The Vite dev server proxies to 8080. |
| `ADMIN_USERNAME` | `admin` | Admin account name |
| `ADMIN_PASSWORD` | `testpass123` | Admin password |

Other settings for `mudd` may be in a `.env` file in the repository root.
With `OPENAI_API_KEY` there, the server paints rooms, creatures and items;
with `VENICE_API_KEY`, rooms.

## The world

```text
                     Treasure Chamber (troll)
                            |
                     Narrow Passage (bat) --- Underground Pool
                            |                 (mushrooms)
                     Cave Entrance (start)
                            |
     Elder's Hut --- Village Lane --- Village Shop
```

North is up. What is taken comes back after a few minutes, and so do the bat
and the troll.

## Things to try

**The quest.** `talk to elder`. Collect the three mushrooms, `sell mushroom`
in the shop, `buy slayer` and answer the payment prompt, `wield slayer`. The
troll attacks when you enter its chamber, and fights in rounds until one of
you falls or you `flee`. `get crown from corpse`, then `give crown to elder`.
The status bar follows your health, experience and credits all along.

**Dying.** Let the troll win. You wake at the cave entrance with full health;
what you carried lies in your corpse for five minutes.

**Looking.** `look troll`, `examine sword`, `score`, `inventory`,
`equipment`, `who`, `help`.

**Two players.** Register a second account in a private window and enter the
same world. Try `say`, `tell <name> <text>`, `shout`, `emote waves`, and watch
the room scene as the other arrives, takes something and leaves. Players
cannot attack each other here (`pvp_policy` is `arena`).

**Two tabs.** Open the same world twice as one player: the older tab is told
that it was replaced, and stays quiet.

**Losing the connection.** Close the tab away from the entrance while
carrying something. Within five seconds you can come back as if nothing
happened; after that, your things are on the floor and you start at the
entrance.

**As a wizard** (`admin` is one):

```text
goto /rooms/treasure-chamber
eval return game.get_object("/npcs/cave-troll").metadata.hp
create item /items/rope "Coil of Rope" "Thirty feet of hemp." parent=/rooms/cave-entrance
setportal /rooms/village-lane
```

**As an admin.** From the list of worlds: create a second world; under
**Server**, close registration and see the login page change, reset a
player's password, ban them and lift it; under **Manage**, kick a player who
is in the game and see what they are told. In the game, `kick <name>` and
`ban <name> <reason>` do the same.

**Art**, with a provider configured. Enter a room without a picture and wait
for **Painting the room…**. In **Art studio** (admins and builders), describe
a change and generate a new one. `MUDD_AUTO_ROOM_ART=0` leaves only what you
ask for.

## Troubleshooting

| Symptom | Fix |
|---------|-----|
| `[ERROR] .../mudd not found` or `client not built` | Build first, as above |
| `[ERROR] Something is already listening on port 8080` | `PORT=8081 scripts/testsrv.py start` |
| `[ERROR] A test server is already running` | `scripts/testsrv.py stop` |
| No generated art | Put a provider key in `.env` and restart |

The server's log is `server.log` in the directory that `start` prints.
[Known issues](docs/roadmap.md#known-issues) are in the roadmap.
