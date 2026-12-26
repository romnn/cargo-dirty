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

/// The output is no terminal, so it comes without colors.
fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Adds a function to a library, which rebuilds it.
fn change_library(library: &Path) -> anyhow::Result<()> {
    let source = library.join("src").join("lib.rs");
    let mut changed = std::fs::read_to_string(&source)?;
    changed.push_str("/// More.\npub fn extra() {}\n");
    std::fs::write(source, changed)?;
    Ok(())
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
    change_library(&dir.path().join("leaf"))?;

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
    change_library(&dir.path().join("leaf"))?;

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

    // Cargo hands everything after a first positional argument to the program, also without `--`.
    for (args, expected) in [
        (["--", "--user-flag"], "ARGS: --user-flag"),
        (["input.txt", "--user-flag"], "ARGS: input.txt --user-flag"),
    ] {
        let mut command = vec!["--linear", "run", "-p", "printer"];
        command.extend(args);
        let output = run_dirty(dir.path(), &command)?;
        let stdout = stdout_of(&output);

        assert!(output.status.success(), "cargo-dirty failed: {stdout}");
        assert!(
            stdout.lines().any(|line| line == expected),
            "stdout was: {stdout}"
        );
    }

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

/// The target compiles twice, once more for its tests, and its error shows once.
#[test]
fn an_error_is_shown_once_in_every_format() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;
    std::fs::write(
        dir.path().join("leaf").join("src").join("lib.rs"),
        "pub fn leaf() -> u32 { nope }\n",
    )?;

    for args in [
        &["check", "-p", "leaf", "--all-targets"][..],
        &["check", "-p", "leaf", "--message-format=short"],
        &["check", "-p", "leaf", "--message-format", "human"],
    ] {
        let output = run_dirty(dir.path(), args)?;
        let stderr = stderr_of(&output);
        assert!(!output.status.success(), "expected a non-zero exit status");
        assert_eq!(
            stderr.matches("error[E0425]").count(),
            1,
            "stderr was: {stderr}"
        );
    }

    Ok(())
}

/// Once the build is done, both streams are the program's: every byte arrives, in time for a
/// prompt, and a failure of the program is not reported as one of the build.
#[test]
fn the_program_owns_its_streams() -> anyhow::Result<()> {
    use std::io::{Read as _, Write as _};
    use std::process::Stdio;

    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;
    add_bin_crate(dir.path())?;
    std::fs::write(
        dir.path().join("printer").join("src").join("main.rs"),
        indoc! {r#"
            use std::io::Write as _;

            fn main() {
                eprintln!("error: this is a log line");
                std::io::stdout().write_all(b"raw \xff byte\nName: ").unwrap();
                std::io::stdout().flush().unwrap();
                let mut name = String::new();
                std::io::stdin().read_line(&mut name).unwrap();
                eprint!("bye {}", name.trim());
                std::process::exit(3);
            }
        "#},
    )?;

    let mut child = Command::new(bin())
        .args(["run", "-p", "printer"])
        .current_dir(dir.path())
        .env_remove("CARGO_TARGET_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().context("stdout is piped")?;
    let mut stdin = child.stdin.take().context("stdin is piped")?;

    // The program waits for an answer, so this ends only if the prompt gets through.
    let prompt = b"raw \xff byte\nName: ";
    let mut seen = Vec::new();
    let mut byte = [0];
    while !seen.ends_with(prompt) {
        stdout.read_exact(&mut byte)?;
        seen.extend_from_slice(&byte);
    }
    writeln!(stdin, "Ada")?;
    drop(stdin);

    let mut rest = String::new();
    stdout.read_to_string(&mut rest)?;
    let output = child.wait_with_output()?;
    let stderr = stderr_of(&output);
    assert_eq!(output.status.code(), Some(3));
    assert!(rest.contains("failed in"), "stdout was: {rest}");
    // On Windows, cargo waits for the program and has the last word.
    assert!(stderr.contains("bye Ada"), "stderr was: {stderr}");
    assert_eq!(
        stderr.matches("error: this is a log line").count(),
        1,
        "stderr was: {stderr}"
    );

    Ok(())
}

/// `cargo clippy` is an external subcommand, which cargo keeps its own flags from.
#[test]
fn clippy_reports_the_same_as_check() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;
    run_dirty(dir.path(), &["clippy"])?;
    change_library(&dir.path().join("leaf"))?;

    let output = run_dirty(dir.path(), &["clippy"])?;
    let stdout = stdout_of(&output);
    assert!(output.status.success(), "cargo-dirty failed: {stdout}");
    assert!(stdout.contains("has changed"), "stdout was: {stdout}");
    assert!(
        stdout.contains("(fresh 0, dirty 2, work 2)"),
        "stdout was: {stdout}"
    );

    Ok(())
}

#[test]
fn doc_lists_what_it_documents() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;
    run_dirty(dir.path(), &["doc", "--no-deps"])?;
    change_library(&dir.path().join("root"))?;

    let output = run_dirty(dir.path(), &["--explain", "doc", "--no-deps"])?;
    let stdout = stdout_of(&output);
    assert!(output.status.success(), "cargo-dirty failed: {stdout}");
    assert!(
        stdout.contains("Documenting root v0.1.0"),
        "stdout was: {stdout}"
    );
    assert!(
        stdout.contains("culprit root v0.1.0"),
        "stdout was: {stdout}"
    );

    Ok(())
}

/// Two crates change that do not depend on each other, and a build script runs, which is none of
/// the summary's business.
#[test]
fn explain_names_every_culprit_and_deep_its_details() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;
    add_bin_crate(dir.path())?;
    std::fs::write(
        dir.path().join("printer").join("build.rs"),
        indoc! {r#"
            fn main() {
                println!("cargo:rerun-if-changed=in.txt");
            }
        "#},
    )?;
    let input = dir.path().join("printer").join("in.txt");
    std::fs::write(&input, "1")?;
    run_dirty(dir.path(), &["check"])?;
    change_library(&dir.path().join("leaf"))?;
    // Not before the clock of the file system has moved on.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    std::fs::write(&input, "2")?;

    let output = run_dirty(dir.path(), &["--deep", "--explain", "check"])?;
    let stdout = stdout_of(&output);
    assert!(output.status.success(), "cargo-dirty failed: {stdout}");
    for expected in [
        "culprit leaf v0.1.0",
        "culprit printer v0.1.0",
        "caused by: leaf v0.1.0",
        "detail:",
    ] {
        assert!(stdout.contains(expected), "stdout was: {stdout}");
    }
    assert!(!stdout.contains("cargo:rerun"), "stdout was: {stdout}");

    Ok(())
}

/// Cargo has no earlier build to compare with, so it gives no reason itself.
#[test]
fn another_configuration_has_a_reason() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;
    run_dirty(dir.path(), &["check"])?;

    let output = run_dirty(dir.path(), &["check", "--release"])?;
    let stdout = stdout_of(&output);
    assert!(
        stdout.contains("reason: first build with this version, features, flags and profile"),
        "stdout was: {stdout}"
    );

    Ok(())
}

/// The user's choice is about cargo-dirty's own lines, and cargo stays readable.
#[test]
fn color_is_the_choice_of_the_user() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;

    let plain = stdout_of(&run_dirty(dir.path(), &["check"])?);
    assert!(!plain.contains('\u{1b}'), "stdout was: {plain}");

    change_library(&dir.path().join("leaf"))?;
    let colored = stdout_of(&run_dirty(dir.path(), &["check", "--color=always"])?);
    assert!(colored.contains("\u{1b}["), "stdout was: {colored}");
    assert!(colored.contains("dirty 2, work 2"), "stdout was: {colored}");

    Ok(())
}

/// Another cargo holds the build directory, as rust-analyzer often does.
#[test]
fn a_wait_for_another_build_is_shown() -> anyhow::Result<()> {
    use std::io::{BufRead as _, BufReader};
    use std::process::Stdio;

    let dir = tempfile::tempdir()?;
    fixture_workspace(dir.path())?;
    let release = dir.path().join("release");
    std::fs::write(
        dir.path().join("leaf").join("build.rs"),
        indoc! {r#"
            fn main() {
                std::fs::write("../started", "").unwrap();
                while !std::path::Path::new("../release").exists() {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        "#},
    )?;
    let mut holder = Command::new("cargo")
        .arg("check")
        .current_dir(dir.path())
        .env_remove("CARGO_TARGET_DIR")
        .stderr(Stdio::null())
        .spawn()?;
    while !dir.path().join("started").exists() {
        anyhow::ensure!(holder.try_wait()?.is_none(), "the other build is over");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let mut waiting = Command::new(bin())
        .arg("check")
        .current_dir(dir.path())
        .env_remove("CARGO_TARGET_DIR")
        .stdout(Stdio::piped())
        .spawn()?;
    let mut first_line = String::new();
    BufReader::new(waiting.stdout.take().context("stdout is piped")?).read_line(&mut first_line)?;
    std::fs::write(release, "")?;
    holder.wait()?;
    waiting.wait()?;
    assert!(
        first_line.starts_with("Blocking waiting for file lock"),
        "the first line was: {first_line}"
    );

    Ok(())
}
