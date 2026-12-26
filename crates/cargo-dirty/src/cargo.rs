//! Runs the user's cargo command under instrumentation.
//!
//! Composes the child's arguments, spawns it, and reads both its streams at once.
//! Until the build is done, they are cargo's and are read line by line.
//! After that they belong to the program that cargo runs, and are copied through as they are.

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anstream::ColorChoice;
use anyhow::{Context, anyhow, bail};
use cargo_metadata::Message;

use crate::build_log::BuildLog;
use crate::cli::Args;
use crate::report;

/// A finished cargo run and everything observed while it ran.
pub struct CargoExecution {
    pub status: ExitStatus,
    pub duration: Duration,
    /// Everything the stderr reader made of the run.
    pub log: BuildLog,
    /// Cargo's JSON messages, as collected by the stdout reader.
    pub messages: Vec<Message>,
}

/// Copies the bytes of `from` to `to` as they arrive, until either end is closed.
///
/// Dropping `from` then closes the pipe, so a program that nobody reads finds out as it would
/// without cargo-dirty.
fn forward(mut from: impl BufRead, mut to: impl Write) {
    loop {
        let bytes = match from.fill_buf() {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return,
        };
        if bytes.is_empty() || to.write_all(bytes).and_then(|()| to.flush()).is_err() {
            return;
        }
        let count = bytes.len();
        from.consume(count);
    }
}

/// Reads cargo's status lines and prints the work they report, until the build is done.
///
/// # Errors
///
/// Returns an error when the stream cannot be read.
fn read_build_status(stderr: &mut impl BufRead, show_fresh: bool) -> anyhow::Result<BuildLog> {
    let mut log = BuildLog::new();
    let mut line_bytes = Vec::new();

    while !log.is_finished() {
        line_bytes.clear();
        // Bytes, not `read_line`: build scripts and localized toolchains write non-UTF-8, and one
        // such line must not abort the reader — dropping this end of the pipe would kill cargo
        // mid-build with a broken pipe.
        let bytes_read = stderr
            .read_until(b'\n', &mut line_bytes)
            .context("failed to read cargo stderr")?;
        if bytes_read == 0 {
            break;
        }

        let line = String::from_utf8_lossy(&line_bytes);
        if let Some(event) = log.ingest_line(line.trim_end_matches(['\r', '\n'])) {
            report::print_stream_event(&event, show_fresh);
        }
    }

    Ok(log)
}

/// Reads cargo's JSON messages until the build is done. Unreadable lines are reported and skipped
/// rather than failing the run, so this cannot fail.
///
/// Writes ignore failure: this runs while cargo does, and panicking here would drop cargo's
/// stdout pipe and kill the user's build just because our own output has no consumer left.
fn read_build_messages(stdout: &mut impl BufRead) -> Vec<Message> {
    let mut messages = Vec::new();

    for message in Message::parse_stream(stdout) {
        match message {
            Ok(Message::BuildFinished(_)) => break,
            // Such as the output of `--help`.
            Ok(Message::TextLine(text)) => {
                let _ = writeln!(std::io::stdout().lock(), "{text}");
            }
            Ok(message) => messages.push(message),
            // Cargo's exit status stays the source of truth, so one unreadable line must not
            // blind us to the rest of the stream.
            Err(err) => {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "warning: cargo-dirty: unreadable cargo output line: {err}"
                );
            }
        }
    }

    messages
}

/// The options of `cargo run` whose value can be the next argument.
const RUN_OPTIONS_WITH_VALUE: [&str; 19] = [
    "-p",
    "--package",
    "--bin",
    "--example",
    "-F",
    "--features",
    "-j",
    "--jobs",
    "--profile",
    "--target",
    "--target-dir",
    "-m",
    "--manifest-path",
    "--message-format",
    "--color",
    "--config",
    "--artifact-dir",
    "--lockfile-path",
    "-Z",
];

/// The commands that a command such as `cargo miri` or `cargo hack` runs, and which come before any
/// flag.
const WRAPPED_COMMANDS: [&str; 7] = ["bench", "build", "check", "clippy", "doc", "run", "test"];

fn is_run(command: &OsStr) -> bool {
    command == "run" || command == "r"
}

/// Splits the arguments of the cargo command `command` into those for cargo and those for the
/// built program, which begin with the first `--`.
///
/// For `cargo run`, they also begin with the first argument that is not about an option.
fn split_program_args<'a>(
    command: &OsStr,
    args: &'a [OsString],
) -> (&'a [OsString], &'a [OsString]) {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        let is_option = arg.as_encoded_bytes().starts_with(b"-");
        if arg == "--" || (is_run(command) && !is_option) {
            break;
        }
        let has_value = is_run(command) && RUN_OPTIONS_WITH_VALUE.iter().any(|name| arg == name);
        index += if has_value { 2 } else { 1 };
    }
    args.split_at(index.min(args.len()))
}

/// Removes the option `name` from `args` and returns its value, as in `--color always` and
/// `--color=always`.
fn take_option(args: &mut Vec<OsString>, name: &str) -> Option<OsString> {
    let attached = format!("{name}=");
    let index = args
        .iter()
        .position(|arg| arg == name || arg.to_string_lossy().starts_with(&attached))?;
    let option = args.remove(index);
    match option.to_string_lossy().strip_prefix(&attached) {
        Some(value) => Some(value.into()),
        None => (index < args.len()).then(|| args.remove(index)),
    }
}

/// Every count this tool reports is derived from cargo's `-v` status lines, and cargo refuses
/// to run with both `-v` and `--quiet`, so the flag is a dead end rather than a degraded mode.
fn has_quiet_flag(args: &[OsString]) -> bool {
    args.iter().any(|a| a == "--quiet" || a == "-q")
}

/// How cargo is run, and how cargo-dirty reports it.
#[derive(Debug)]
pub struct Invocation {
    pub cargo_args: Vec<OsString>,
    /// Whether to color what cargo-dirty prints, which is what the user's `--color` is about.
    pub color: ColorChoice,
}

/// Builds the child's argument list: the user's own arguments plus the flags this tool needs to
/// see staleness (`-v`), parse status lines free of ANSI codes (`--color=never`), read
/// diagnostics (`--message-format=json`), and — under `--linear` — keep the stream ordered
/// (`--jobs=1`).
///
/// They go directly after the command.
/// Before it, cargo would keep them from an external one such as `clippy`, and after the user's
/// arguments, `cargo run` could hand them to the program.
///
/// # Errors
///
/// Returns an error when no cargo command was given, or when cargo has no such color choice.
pub fn invocation(args: &Args) -> anyhow::Result<Invocation> {
    let command = args
        .cargo_cmd()
        .context("cargo-dirty requires a cargo command")?;
    let mut rest = args.cargo_args();
    let mut cargo_args = vec![command.clone()];
    // The arguments of `cargo run` are those of a program, whatever they are called.
    if !is_run(command)
        && let Some((wrapped, others)) = rest.split_first()
        && WRAPPED_COMMANDS.iter().any(|name| wrapped == name)
    {
        cargo_args.push(wrapped.clone());
        rest = others;
    }

    // What the program gets must neither be scanned for flags we would otherwise skip injecting,
    // nor receive our injected flags.
    let (cargo_side, passthrough) = split_program_args(cargo_args.last().unwrap_or(command), rest);
    if has_quiet_flag(cargo_side) {
        eprintln!(
            "warning: cargo-dirty needs cargo's verbose output; cargo rejects --quiet alongside the -v it injects"
        );
    }
    let mut cargo_side = cargo_side.to_vec();

    let has_verbose = cargo_side
        .iter()
        .any(|a| a == "--verbose" || a.to_string_lossy().starts_with("-v"));
    if !has_verbose {
        cargo_args.push(OsString::from("-v"));
    }

    // Cargo's status lines are parsed as plain text, so they must not carry ANSI codes.
    // The choice is a flag and not `CARGO_TERM_COLOR` because cargo passes its environment to
    // rustc, which records every variable a crate reads through `env!` or `option_env!` as an
    // input of that crate.
    // Setting the variable would therefore rebuild such crates, and this tool would report
    // rebuilds it caused itself.
    cargo_args.push(OsString::from("--color=never"));
    let color = match take_option(&mut cargo_side, "--color") {
        None => ColorChoice::Auto,
        Some(choice) if choice == "auto" => ColorChoice::Auto,
        Some(choice) if choice == "always" => ColorChoice::Always,
        Some(choice) if choice == "never" => ColorChoice::Never,
        Some(choice) => bail!(
            "argument for --color must be auto, always, or never, but found `{}`",
            choice.display()
        ),
    };

    // Errors are read from the messages, so a format for people only decides how they look.
    let mut message_format = OsString::from("--message-format=");
    message_format.push(match take_option(&mut cargo_side, "--message-format") {
        None => "json".into(),
        Some(format) if format.eq_ignore_ascii_case("human") => "json".into(),
        Some(format) if format.eq_ignore_ascii_case("short") => "json-diagnostic-short".into(),
        Some(format) => format,
    });
    cargo_args.push(message_format);

    if args.linear {
        let has_jobs = cargo_side.iter().any(|a| {
            let s = a.to_string_lossy();
            s == "--jobs" || s.starts_with("--jobs=") || s.starts_with("-j")
        });
        if !has_jobs {
            cargo_args.push(OsString::from("--jobs=1"));
        }
    }

    cargo_args.extend(cargo_side);
    cargo_args.extend_from_slice(passthrough);
    Ok(Invocation { cargo_args, color })
}

/// Runs cargo to completion, printing live status as it goes.
///
/// A non-zero cargo exit status is not an error here: it is reported through
/// [`CargoExecution::status`] so callers can render the failure and mirror the code.
///
/// # Errors
///
/// Returns an error when cargo cannot be spawned or waited on, when its stderr cannot be read,
/// or when the thread that reads it panics.
pub fn run_cargo(args: &Args, cargo_args: &[OsString]) -> anyhow::Result<CargoExecution> {
    let started_at = Instant::now();
    let mut cmd = Command::new(
        args.cargo_path
            .as_deref()
            .unwrap_or_else(|| "cargo".as_ref()),
    );
    cmd.args(cargo_args);

    if args.deep {
        // Cargo's logging has no command-line switch, so this has to be an environment variable.
        // Rustc inherits it with the rest of cargo's environment, so under `--deep` a crate that
        // reads `CARGO_LOG` at compile time is rebuilt.
        // Cargo moved the module between 1.97 and 1.100.
        cmd.env(
            "CARGO_LOG",
            "cargo::compiler::fingerprint=trace,cargo::core::compiler::fingerprint=trace",
        );
    }

    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd.spawn().context("failed to spawn cargo")?;

    let mut stdout = BufReader::new(
        child
            .stdout
            .take()
            .context("failed to capture cargo stdout")?,
    );
    let mut stderr = BufReader::new(
        child
            .stderr
            .take()
            .context("failed to capture cargo stderr")?,
    );

    let show_fresh = args.show_fresh;
    let (messages, log) = thread::scope(|scope| {
        let log = scope.spawn(|| read_build_status(&mut stderr, show_fresh));
        (read_build_messages(&mut stdout), log.join())
    });
    let log = log.map_err(|_| anyhow!("cargo stderr reader thread panicked"))??;

    // Only now, so that nothing of the build is printed after what the program prints.
    thread::scope(|scope| {
        scope.spawn(|| forward(stderr, std::io::stderr()));
        forward(stdout, std::io::stdout());
    });

    let status = child.wait().context("failed to wait for cargo")?;
    Ok(CargoExecution {
        status,
        duration: started_at.elapsed(),
        log,
        messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::CargoSubcommand;
    use pretty_assertions::assert_eq;

    fn mk_args(command: &str) -> Args {
        Args {
            show_fresh: false,
            deep: false,
            explain: false,
            linear: false,
            cargo_path: None,
            cargo: CargoSubcommand::Cargo(command.split(' ').map(OsString::from).collect()),
        }
    }

    /// Returns the command line that cargo gets for `command`.
    fn composed(command: &str) -> anyhow::Result<String> {
        joined(&mk_args(command))
    }

    fn joined(args: &Args) -> anyhow::Result<String> {
        let cargo_args = invocation(args)?.cargo_args;
        Ok(cargo_args.join(" ".as_ref()).to_string_lossy().into_owned())
    }

    #[test]
    fn injected_flags_follow_the_subcommand() -> anyhow::Result<()> {
        assert_eq!(
            composed("check --workspace")?,
            "check -v --color=never --message-format=json --workspace"
        );
        assert_eq!(
            composed("run input.txt -- --marker")?,
            "run -v --color=never --message-format=json input.txt -- --marker"
        );
        // A command inside another one, but not the name of a test or an argument of a program.
        assert_eq!(
            composed("miri test --lib")?,
            "miri test -v --color=never --message-format=json --lib"
        );
        assert_eq!(
            composed("run build --lib")?,
            "run -v --color=never --message-format=json build --lib"
        );
        Ok(())
    }

    #[test]
    fn verbosity_of_the_user_wins() -> anyhow::Result<()> {
        assert_eq!(
            composed("build -vv")?,
            "build --color=never --message-format=json -vv"
        );
        Ok(())
    }

    #[test]
    fn a_format_for_people_decides_how_errors_are_rendered() -> anyhow::Result<()> {
        assert_eq!(
            composed("check --message-format short --lib")?,
            "check -v --color=never --message-format=json-diagnostic-short --lib"
        );
        assert_eq!(
            composed("check --message-format=human")?,
            "check -v --color=never --message-format=json"
        );
        assert_eq!(
            composed("check --message-format=json-render-diagnostics")?,
            "check -v --color=never --message-format=json-render-diagnostics"
        );
        Ok(())
    }

    #[test]
    fn color_is_about_the_output_of_cargo_dirty() -> anyhow::Result<()> {
        for (command, color) in [
            ("check", ColorChoice::Auto),
            ("check --color always", ColorChoice::Always),
            ("check --color=never", ColorChoice::Never),
        ] {
            let invocation = invocation(&mk_args(command))?;
            assert_eq!(invocation.color, color);
            assert_eq!(
                composed(command)?,
                "check -v --color=never --message-format=json"
            );
        }
        assert!(invocation(&mk_args("check --color=blue")).is_err());
        Ok(())
    }

    #[test]
    fn linear_limits_the_jobs_unless_the_user_did() -> anyhow::Result<()> {
        for (command, expected) in [
            (
                "build",
                "build -v --color=never --message-format=json --jobs=1",
            ),
            (
                "build -j4",
                "build -v --color=never --message-format=json -j4",
            ),
        ] {
            let mut args = mk_args(command);
            args.linear = true;
            assert_eq!(joined(&args)?, expected);
        }
        Ok(())
    }

    /// What follows `--` belongs to the program, whatever it looks like, and after `cargo run` also
    /// what follows the first argument without a dash.
    #[test]
    fn arguments_of_the_program_are_not_read() -> anyhow::Result<()> {
        let program_args = "-v -q -j4 --color=always --message-format=short";
        for cargo_side in ["--bin app --", "--bin app sync", "-Z script -r sync"] {
            let mut args = mk_args(&format!("run {cargo_side} {program_args}"));
            args.linear = true;
            assert_eq!(
                joined(&args)?,
                format!(
                    "run -v --color=never --message-format=json --jobs=1 {cargo_side} {program_args}"
                )
            );
        }
        // Other commands read options after the name of a test.
        assert_eq!(
            composed("test some_name --color=always")?,
            "test -v --color=never --message-format=json some_name"
        );
        Ok(())
    }

    #[test]
    fn rejects_a_missing_cargo_command() {
        let mut args = mk_args("check");
        args.cargo = CargoSubcommand::Cargo(Vec::new());
        assert!(invocation(&args).is_err());
    }

    #[test]
    fn forward_copies_bytes_that_are_no_text() {
        let bytes = b"Name: \xff\r\n\x1b[1m";
        let mut copied = Vec::new();
        forward(bytes.as_slice(), &mut copied);
        assert_eq!(copied, bytes);
    }
}
