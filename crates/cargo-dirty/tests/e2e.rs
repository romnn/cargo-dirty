//! End-to-end tests that drive the built binary against throwaway fixture workspaces.
//!
//! Assertions deliberately match on substrings: cargo's exact phrasing of status lines and
//! diagnostics varies between releases, and pinning it would make this suite a version tripwire
//! instead of a regression net.

use std::path::Path;
use std::process::{Command, Output};

use anyhow::Context;
use indoc::indoc;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_cargo-dirty")
}

/// Writes a two-crate workspace with no external dependencies: `leaf` is a library and `root`
/// depends on it by path, so touching `leaf` must cascade into `root`.
fn fixture_workspace(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir.join("leaf").join("src"))?;
    std::fs::create_dir_all(dir.join("root").join("src"))?;

    // The `[workspace]` table stops cargo from walking up into whatever workspace happens to
    // contain the system temp directory.
    std::fs::write(
        dir.join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = ["leaf", "root"]
            resolver = "2"
        "#},
    )?;

    std::fs::write(
        dir.join("leaf").join("Cargo.toml"),
        indoc! {r#"
            [package]
            name = "leaf"
            version = "0.1.0"
            edition = "2021"
        "#},
    )?;
    std::fs::write(
        dir.join("leaf").join("src").join("lib.rs"),
        indoc! {"
            pub fn leaf() -> u32 {
                1
            }
        "},
    )?;

    std::fs::write(
        dir.join("root").join("Cargo.toml"),
        indoc! {r#"
            [package]
            name = "root"
            version = "0.1.0"
            edition = "2021"

            [dependencies]
            leaf = { path = "../leaf" }
        "#},
    )?;
    std::fs::write(
        dir.join("root").join("src").join("lib.rs"),
        indoc! {"
            pub fn root() -> u32 {
                leaf::leaf() + 1
            }
        "},
    )?;

    Ok(())
}

/// Adds a binary crate that echoes its own arguments, so tests can prove that injected cargo
/// flags never leak past the `--` separator.
fn add_bin_crate(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir.join("printer").join("src"))?;

    std::fs::write(
        dir.join("Cargo.toml"),
        indoc! {r#"
            [workspace]
            members = ["leaf", "root", "printer"]
            resolver = "2"
        "#},
    )?;
    std::fs::write(
        dir.join("printer").join("Cargo.toml"),
        indoc! {r#"
            [package]
            name = "printer"
            version = "0.1.0"
            edition = "2021"
        "#},
    )?;
    std::fs::write(
        dir.join("printer").join("src").join("main.rs"),
        indoc! {r#"
            fn main() {
                let args: Vec<String> = std::env::args().skip(1).collect();
                println!("ARGS: {}", args.join(" "));
            }
        "#},
    )?;

    Ok(())
}

/// Writes a single crate that reads `CARGO_TERM_COLOR` at compile time, so rustc records the
/// variable as an input and cargo rebuilds the crate whenever its value changes.
fn fixture_color_reader(dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir.join("src"))?;

    // The `[workspace]` table keeps cargo from walking up out of the system temp directory.
    std::fs::write(
        dir.join("Cargo.toml"),
        indoc! {r#"
            [package]
            name = "color-reader"
            version = "0.1.0"
            edition = "2021"

            [workspace]
        "#},
    )?;
    std::fs::write(
        dir.join("src").join("lib.rs"),
        indoc! {r#"
            pub fn color() -> Option<&'static str> {
                option_env!("CARGO_TERM_COLOR")
            }
        "#},
    )?;

    Ok(())
}

/// Runs the binary in `dir`, which builds into its own target directory.
///
/// An inherited `CARGO_TARGET_DIR` would send every fixture into one shared target
/// directory, where artifacts left by earlier fixtures can make a first build look warm.
fn run_dirty(dir: &Path, args: &[&str]) -> anyhow::Result<Output> {
    Command::new(bin())
        .args(args)
        .current_dir(dir)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .context("failed to run the cargo-dirty binary")
}

/// The binary colors its output unconditionally, so tests compare against the plain text.
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.next_if_eq(&'[').is_some() {
            // A CSI sequence runs until its final byte, which is the first one in `@`..=`~`.
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }

    out
}

fn stdout_of(output: &Output) -> String {
    strip_ansi(&String::from_utf8_lossy(&output.stdout))
}

fn stderr_of(output: &Output) -> String {
    strip_ansi(&String::from_utf8_lossy(&output.stderr))
}

#[test]
fn first_check_reports_work() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;

    let output = run_dirty(dir.path(), &["check"])?;
    let stdout = stdout_of(&output);

    assert!(output.status.success(), "cargo-dirty failed: {stdout}");
    assert!(stdout.contains("Checking leaf"), "stdout was: {stdout}");
    assert!(stdout.contains("Checking root"), "stdout was: {stdout}");
    assert!(stdout.contains("ok"), "stdout was: {stdout}");
    assert!(stdout.contains("work"), "stdout was: {stdout}");

    Ok(())
}

#[test]
fn second_check_is_all_fresh() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;

    run_dirty(dir.path(), &["check"])?;
    let output = run_dirty(dir.path(), &["check"])?;
    let stdout = stdout_of(&output);

    assert!(output.status.success(), "cargo-dirty failed: {stdout}");
    assert!(!stdout.contains("Checking"), "stdout was: {stdout}");
    assert!(stdout.contains("fresh 2"), "stdout was: {stdout}");

    Ok(())
}

/// Wrapping a build that plain cargo left fresh must not change the inputs cargo fingerprints.
///
/// Cargo passes its environment on to rustc, which records every variable a crate reads at
/// compile time, so a variable that cargo-dirty set for cargo would rebuild this fixture.
#[test]
fn wrapping_a_fresh_build_rebuilds_nothing() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_color_reader(dir.path())?;

    // Both runs see the variable unset, so only a change made by cargo-dirty itself can make the
    // second run differ.
    // Plain `cargo` from `PATH` is also what cargo-dirty spawns, so both runs share a toolchain.
    let plain = Command::new("cargo")
        .arg("check")
        .current_dir(dir.path())
        .env_remove("CARGO_TERM_COLOR")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .context("failed to run cargo")?;
    assert!(
        plain.status.success(),
        "cargo check failed: {}",
        String::from_utf8_lossy(&plain.stderr)
    );

    let output = Command::new(bin())
        .arg("check")
        .current_dir(dir.path())
        .env_remove("CARGO_TERM_COLOR")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .context("failed to run the cargo-dirty binary")?;
    let stdout = stdout_of(&output);

    // The plain build left no work behind, so cargo-dirty must find the crate fresh.
    assert!(output.status.success(), "cargo-dirty failed: {stdout}");
    assert!(!stdout.contains("Checking"), "stdout was: {stdout}");
    assert!(stdout.contains("dirty 0"), "stdout was: {stdout}");

    Ok(())
}

#[test]
fn show_fresh_lists_fresh_crates() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;

    run_dirty(dir.path(), &["check"])?;

    let shown = run_dirty(dir.path(), &["--show-fresh", "check"])?;
    let shown_stdout = stdout_of(&shown);
    assert!(shown.status.success(), "cargo-dirty failed: {shown_stdout}");
    assert!(
        shown_stdout.contains("Fresh leaf"),
        "stdout was: {shown_stdout}"
    );
    assert!(
        shown_stdout.contains("Fresh root"),
        "stdout was: {shown_stdout}"
    );

    let hidden = run_dirty(dir.path(), &["check"])?;
    let hidden_stdout = stdout_of(&hidden);
    assert!(
        hidden.status.success(),
        "cargo-dirty failed: {hidden_stdout}"
    );
    assert!(
        !hidden_stdout.contains("Fresh"),
        "stdout was: {hidden_stdout}"
    );

    Ok(())
}

#[test]
fn touching_leaf_rebuilds_both() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;

    run_dirty(dir.path(), &["check"])?;
    std::fs::write(
        dir.path().join("leaf").join("src").join("lib.rs"),
        indoc! {"
            pub fn leaf() -> u32 {
                1
            }

            pub fn extra() -> u32 {
                2
            }
        "},
    )?;

    let output = run_dirty(dir.path(), &["check"])?;
    let stdout = stdout_of(&output);

    assert!(output.status.success(), "cargo-dirty failed: {stdout}");
    assert!(stdout.contains("Checking leaf"), "stdout was: {stdout}");
    assert!(stdout.contains("Checking root"), "stdout was: {stdout}");
    assert!(stdout.contains("reason"), "stdout was: {stdout}");

    Ok(())
}

#[test]
fn explain_names_the_culprit() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;

    run_dirty(dir.path(), &["check"])?;
    std::fs::write(
        dir.path().join("leaf").join("src").join("lib.rs"),
        indoc! {"
            pub fn leaf() -> u32 {
                1
            }

            pub fn extra() -> u32 {
                2
            }
        "},
    )?;

    let output = run_dirty(dir.path(), &["--explain", "check"])?;
    let stdout = stdout_of(&output);

    assert!(output.status.success(), "cargo-dirty failed: {stdout}");

    // The cascade below the culprit line depends on cargo's reason phrasing, so only the
    // culprit itself is pinned: the touched crate, not the one it invalidated downstream.
    let culprit = stdout
        .lines()
        .find(|line| line.starts_with("culprit"))
        .with_context(|| format!("no culprit line in: {stdout}"))?;
    assert!(
        culprit.contains("leaf v0.1.0"),
        "culprit line was: {culprit}"
    );

    Ok(())
}

#[test]
fn cargo_level_error_is_visible() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;

    let output = run_dirty(dir.path(), &["check"])?;
    let stderr = stderr_of(&output);

    assert!(!output.status.success(), "expected a non-zero exit status");
    assert!(stderr.contains("could not find"), "stderr was: {stderr}");

    Ok(())
}

#[test]
fn passthrough_args_reach_binary_unpolluted() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;
    add_bin_crate(dir.path())?;

    let output = run_dirty(dir.path(), &["run", "-p", "printer", "--", "--user-flag"])?;
    let stdout = stdout_of(&output);

    assert!(output.status.success(), "cargo-dirty failed: {stdout}");

    let echoed = stdout
        .lines()
        .find(|line| line.starts_with("ARGS:"))
        .context("the fixture binary printed no argument line")?;

    assert!(echoed.contains("--user-flag"), "echoed args were: {echoed}");
    assert!(
        !echoed.contains("--message-format"),
        "echoed args were: {echoed}"
    );
    assert!(!echoed.contains("--jobs"), "echoed args were: {echoed}");

    Ok(())
}

#[test]
fn test_output_is_visible() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;

    std::fs::write(
        dir.path().join("leaf").join("src").join("lib.rs"),
        indoc! {"
            pub fn leaf() -> u32 {
                1
            }

            #[cfg(test)]
            mod tests {
                #[test]
                fn ok() {
                    assert_eq!(super::leaf(), 1);
                }
            }
        "},
    )?;

    let output = run_dirty(dir.path(), &["test", "-p", "leaf"])?;
    let stdout = stdout_of(&output);

    assert!(output.status.success(), "cargo-dirty failed: {stdout}");
    assert!(stdout.contains("1 passed"), "stdout was: {stdout}");

    Ok(())
}

#[test]
fn compile_error_prints_compiler_error() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;

    std::fs::write(
        dir.path().join("leaf").join("src").join("lib.rs"),
        "pub fn leaf( -> {\n",
    )?;

    let output = run_dirty(dir.path(), &["check"])?;
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);

    assert!(!output.status.success(), "expected a non-zero exit status");
    assert!(stderr.contains("error"), "stderr was: {stderr}");
    assert!(stdout.contains("failed"), "stdout was: {stdout}");

    Ok(())
}
