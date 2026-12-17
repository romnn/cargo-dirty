# Repository guidelines

Conventions for `cargo-dirty`.
They apply on top of the personal agent guidelines (`~/CLAUDE.md` / `~/.codex/AGENTS.md`); where
this file is silent, those still hold.

## Layout

The workspace has one crate, `crates/cargo-dirty`, a binary.

- `src/cli.rs` parses cargo-dirty's own flags and captures the cargo command verbatim.
- `src/cargo.rs` runs that command with `-vv` and JSON diagnostics and reads both of its streams.
- `src/parse/` is the only place that interprets a line of cargo's stderr.
- `src/build_log.rs` records one run, `src/explain.rs` infers the rebuild cascade, and
  `src/report.rs` prints everything the tool shows.
- `tests/e2e.rs` drives the built binary against fixture workspaces written to temporary
  directories; it runs a real `cargo` but needs no network.

## Task runner

The repo drives everything through [Task](https://taskfile.dev) (`taskfile.yaml`).
Run a `task …` command exactly as written; do not substitute a hand-rolled `cargo …` equivalent.

| Task                    | Purpose                                                    |
| ----------------------- | ---------------------------------------------------------- |
| `task format`           | format the workspace                                       |
| `task check`            | fast type-check on the host                                |
| `task test`             | run the tests with nextest                                 |
| `task test:fc`          | run the tests for every feature combination (the CI gate)  |
| `task lint:fc`          | clippy on every target and feature combination (the gate)  |
| `task lint:ast`         | ast-grep rules, which every lint task also runs            |
| `task cooldown:check`   | fail on a dependency younger than the cooldown (CI gate)   |
| `task typos`            | spellcheck                                                 |
| `task audit`            | security advisories                                        |
| `task unused`           | unused dependencies                                        |
| `task outdated`         | dependency updates, respecting the cooldown window         |
| `task build:goreleaser` | cross-build every release target in the zigbuild container |

The crate has no library target, so there are no doctests.

## Errors and lints

- Errors are `anyhow` errors; the crate is a binary.
- `unwrap`, `expect`, `panic!` and indexing are denied outside tests.
- Fix clippy and ast-grep findings rather than silencing them; an `#[allow]` must carry a `reason`.

## Releases

- The user-facing surfaces are the `cargo dirty` command line, what it prints and its exit status,
  which mirrors cargo's; a patch release keeps all three working.
- A pull request with a change users notice adds one bullet under `## Unreleased` in
  `CHANGELOG.md`, and a breaking change leads with `**Breaking:**`.
  CI, tooling, tests, refactors and dependency bumps get no entry.
