# Contributing to Mudcroft

Thank you for helping. Bug reports, worlds, documentation and code are all
welcome. For a large change, open an issue first, so that nobody builds
something that does not fit. Report security problems privately
([SECURITY.md](SECURITY.md)), not in an issue.

## Layout

| Path | Contents |
|------|----------|
| `mudd/` | The server: `mudd`, `mudd_init` and `mudd_admin`, the core Lua library (`mudd/lib/`), tests |
| `client/` | The React web client and its browser tests (`client/e2e/`) |
| `scripts/` | The sample world, the play-test server, the browser test runner |
| `docs/`, `mudd/docs/` | Plans and background; server reference |

Start with [design.md](mudd/docs/design.md) for how the server works.

## Set up

You need a current stable Rust toolchain, Node.js 22.13+ (22.x) or 24+ with
npm, and Python 3.10+ (standard library only).

```bash
(cd mudd && cargo build --release)
(cd client && npm ci && npm run build)
(cd client && npx playwright install chromium)   # once, for browser tests
```

`scripts/testsrv.py start` runs a server with the sample world loaded. To
work on the client with hot reload, leave it running on port 8080, run
`npm run dev` in `client/`, and open <http://localhost:3000>.
[playtest.md](playtest.md) is a tour to play by hand.

## Test

CI runs these, and they must pass:

```bash
cd mudd
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --profile ci         # unit, scenario and Lua suites
cd ..
(cd client && npm run lint && npm run typecheck:e2e && npm run build)
scripts/e2e.py                  # builds all, then headless Chromium
```

- `cargo test --lib` is the fast part; `cargo test --profile ci <name>` runs
  one test.
- The `ci` profile does not optimize this crate, which makes it compile much
  faster than `--release`. The tests mostly wait, so on a machine with few
  cores they finish sooner with `RUST_TEST_THREADS=16`, as in CI.
- Do not sleep for as long as something should take and then check it: wait
  for it, with a generous limit. CI machines are slow and busy.
- Scenario tests (`mudd/tests/scenarios/`) start a real `mudd` in a temp
  directory and talk to it like a client. They print the end of its log when
  they fail.
- `scripts/e2e.py e2e/gameplay.spec.ts --headed` runs one browser test where
  you can watch it. `MUDCROFT_E2E_KEEP=1` keeps its database and logs.

## What a change needs

- **A test.** For a bug, first one that fails because of it.
- **Docs in the same commit.** An engine change also updates the core library
  (`mudd/lib/`), the Lua tests and [langref.md](mudd/docs/langref.md).
- **State in the tables.** `mudd` is a specialized database server. What
  matters is in SQLite, written only through Raft, and one logical change is
  one atomic batch. Memory holds caches that can be rebuilt.
- **The security rules.** Object code runs as the object's owner, never as
  the player who set it off. User input reaches Lua as values, never as
  source. Everything is scoped to one universe.
- **Game rules that a world can choose**, as a key of the universe's config.
- **Schema upgrades in `mudd_init`**, with a test; `mudd` never changes a
  schema.
- **Dependencies by major version only** (`"1"`, `^19`), so that fixes arrive.

Write commit messages that say what changed and why: a short summary line, a
blank line, then the reasoning. Each commit builds and passes the tests.

Contributions are licensed under the project's [MIT license](LICENSE).

## Release

1. Set the version in `mudd/Cargo.toml` and `client/package.json`, update both
   lock files, and merge that to `main`.
2. Tag that commit of `main` as `v<version>` and push the tag.

`.github/workflows/release.yml` then gives the image that CI tested for that
commit its version tags and `latest`. Nothing is built again.
