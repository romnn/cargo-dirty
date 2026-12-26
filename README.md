<h1 align="center">cargo-dirty</h1>

<p align="center">
    <a href="https://github.com/romnn/cargo-dirty/actions/workflows/build.yaml"
        ><img
            alt="build status"
            src="https://img.shields.io/github/actions/workflow/status/romnn/cargo-dirty/build.yaml?branch=main&label=build"
    /></a>
    <a href="https://github.com/romnn/cargo-dirty/actions/workflows/test.yaml"
        ><img
            alt="test status"
            src="https://img.shields.io/github/actions/workflow/status/romnn/cargo-dirty/test.yaml?branch=main&label=test"
    /></a>
    <a href="https://deps.rs/repo/github/romnn/cargo-dirty"
        ><img alt="dependency status" src="https://deps.rs/repo/github/romnn/cargo-dirty/status.svg"
    /></a>
    <a href="https://crates.io/crates/cargo-dirty"
        ><img alt="crates.io" src="https://img.shields.io/crates/v/cargo-dirty"
    /></a>
</p>

A `cargo` subcommand that runs a user-provided Cargo command and prints a *minimal* summary of what was recompiled.

By default it does **not** forward Cargo's own output (no `Fresh ...` spam, no build script warnings). Instead, it:

- Streams *only* crates that actually did work (compile/check/build/document), and why
- Prints a final summary line (time + counts)

## Install

Pick one:

```bash
# With Homebrew
brew install --cask romnn/tap/cargo-dirty

# From source, which compiles it and takes a few minutes
cargo install --locked cargo-dirty
```

Prebuilt archives are also available from
[GitHub Releases](https://github.com/romnn/cargo-dirty/releases).

From a local checkout:

```bash
cargo install --locked --path crates/cargo-dirty
```

## Usage

Run your normal cargo command via `cargo dirty`:

```bash
cargo dirty check --workspace --all-targets
```

Stream in a more deterministic order (adds `--jobs=1` to Cargo unless you already set jobs):

```bash
cargo dirty --linear check --workspace --all-targets
```

Show fresh crates too:

```bash
cargo dirty --show-fresh check --workspace --all-targets
```

Explain *why* the rebuild happened — each change that started a cascade, plus every crate
downstream of it and the reason each was invalidated:

```bash
cargo dirty --explain check --workspace --all-targets
```

Enable deep fingerprint tracing (best-effort; mainly useful for debugging). On its own it only
collects Cargo's fingerprint trace; combined with `--explain` it adds per-crate `detail:` lines
explaining which fingerprint comparison failed:

```bash
cargo dirty --deep --explain check --workspace --all-targets
```

Run a different Cargo binary (defaults to `cargo` from `PATH`):

```bash
cargo dirty --cargo-path /path/to/cargo check
```

Print the version:

```bash
cargo dirty --version
```

## Flags

| Flag | Effect |
|------|--------|
| `--show-fresh` | Also list crates Cargo considered fresh |
| `--explain` | Print each culprit crate and the rebuild cascade it caused |
| `--deep` | Collect Cargo's fingerprint trace; enriches `--explain` with `detail:` lines |
| `--linear` | Add `--jobs=1` so work is streamed in a deterministic order |
| `--cargo-path <PATH>` | Cargo binary to run |
| `--version` | Print the cargo-dirty version |

Everything that is not one of these flags is forwarded to Cargo verbatim, including arguments
after a `--` separator, which reach the built binary untouched.

## Notes

- On success, output is intentionally terse.
- When a build fails, compiler **errors** are printed (from Cargo JSON messages); if Cargo failed
  without producing any, Cargo's own stderr is shown instead. `--message-format=short` prints one
  line per error.
- Invalidation reasons are best-effort from Cargo `-v` status lines (e.g. `Dirty ...: ...`).
- `--color`, `NO_COLOR` and whether the output is a terminal decide about colors.

## Limitations

- Only the first build of a command is reported, so of `cargo dirty install one two` that of `one`.
- Reasons and counts come entirely from Cargo's `-v` output. They are best-effort: Cargo may
  declare a crate dirty that then does no separately reported work, so `dirty` and `work` counts
  need not agree.
- `--quiet` / `-q` cannot be used. cargo-dirty injects `-v`, and Cargo refuses to run with both;
  cargo-dirty warns before Cargo rejects the invocation.
- Once the build is done, both streams of `cargo dirty run` and `cargo dirty test` are forwarded
  as-is, with the lines that Cargo itself prints there.
- `--explain` names *likely* root causes inferred from reason text. With two versions of the
  same crate in one build it declines to guess rather than risk misattribution.
- `--deep` `detail:` lines are Cargo's internal fingerprint diagnostics reproduced verbatim.
  Their wording is not a stable interface and changes between Cargo releases; when a release
  changes it again, details go missing rather than becoming wrong.
