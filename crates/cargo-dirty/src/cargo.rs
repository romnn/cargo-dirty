//! Runs the user's cargo command under instrumentation.
//!
//! Composes the child's arguments, spawns it, and reads both its streams concurrently. Three
//! threads are involved: one per output stream, plus a printer that owns stdout so live status
//! lines are not interleaved mid-line with each other.
//!
//! Until the build is done, both streams are cargo's and are read line by line. After that they
//! belong to the program that cargo runs, and are copied through as they are.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anstream::ColorChoice;
use anyhow::{Context, anyhow, bail};
use cargo_metadata::Message;

use crate::build_log::{BuildLog, DisplayEvent};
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

fn print_stream_events(events: mpsc::Receiver<DisplayEvent>, show_fresh: bool) {
    for event in events {
        report::print_stream_event(&event, show_fresh);
    }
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

fn ingest_stderr(
    stderr: impl Read,
    events: &mpsc::Sender<DisplayEvent>,
) -> anyhow::Result<BuildLog> {
    let mut log = BuildLog::new();
    let mut stderr = BufReader::new(stderr);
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
            return Ok(log);
        }

        let line = String::from_utf8_lossy(&line_bytes);
        if let Some(event) = log.ingest_line(line.trim_end_matches(['\r', '\n'])) {
            // A failed send means the printer is gone and nothing displays events anymore.
            // Keep reading regardless: the record must stay complete for the final report, and
            // cargo must never see this end of its stderr pipe close mid-build.
            let _ = events.send(event);
        }
    }

    forward(stderr, std::io::stderr());
    Ok(log)
}

/// Reads cargo's JSON message stream. Unreadable lines are reported and skipped rather than
/// failing the run, so this cannot fail.
///
/// Writes ignore failure: this runs while cargo does, and panicking here would drop cargo's
/// stdout pipe and kill the user's build just because our own output has no consumer left.
fn ingest_stdout(stdout: impl Read) -> Vec<Message> {
    let mut messages = Vec::new();
    let mut stdout = BufReader::new(stdout);

    for message in Message::parse_stream(&mut stdout) {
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

    forward(stdout, std::io::stdout());
    messages
}

fn join_worker<T>(worker: JoinHandle<T>, description: &str) -> anyhow::Result<T> {
    worker
        .join()
        .map_err(|_| anyhow!("{description} thread panicked"))
}

/// Splits user arguments at the first literal `--` into the cargo-side arguments and the rest,
/// which begins with the `--` and is meant for the built binary.
fn split_at_separator(args: &[OsString]) -> (&[OsString], &[OsString]) {
    let separator = args.iter().position(|arg| arg == "--");
    args.split_at(separator.unwrap_or(args.len()))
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
/// They go directly after the subcommand.
/// Before it, cargo would keep them from an external subcommand such as `clippy`, and after the
/// user's arguments, `cargo run` could hand them to the program.
///
/// # Errors
///
/// Returns an error when no cargo subcommand was given, or when cargo has no such color choice.
pub fn invocation(args: &Args) -> anyhow::Result<Invocation> {
    let subcommand = args
        .cargo_cmd()
        .context("cargo-dirty requires a cargo command")?;
    // Everything after `--` belongs to the user's binary, so it must neither be scanned for
    // flags we would otherwise skip injecting, nor receive our injected flags.
    let (cargo_side, passthrough) = split_at_separator(args.cargo_args());
    if has_quiet_flag(cargo_side) {
        eprintln!(
            "warning: cargo-dirty needs cargo's verbose output; cargo rejects --quiet alongside the -v it injects"
        );
    }
    let mut cargo_side = cargo_side.to_vec();

    let mut cargo_args = vec![subcommand.clone()];
    // `cargo miri` has subcommands of its own, which come before any flag.
    if subcommand == "miri" && !cargo_side.is_empty() {
        cargo_args.push(cargo_side.remove(0));
    }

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
        Some(format) if format == "human" => "json".into(),
        Some(format) if format == "short" => "json-diagnostic-short".into(),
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
/// or when one of the reader threads panics.
pub fn run_cargo(args: &Args, cargo_args: &[OsString]) -> anyhow::Result<CargoExecution> {
    let started_at = Instant::now();
    let mut cmd = Command::new(
        args.cargo_path
            .as_deref()
            .unwrap_or_else(|| "cargo".as_ref()),
    );
    cmd.args(cargo_args);

    let (tx, rx) = mpsc::channel::<DisplayEvent>();
    let show_fresh = args.show_fresh;
    let printer = thread::spawn(move || print_stream_events(rx, show_fresh));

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

    let stdout = child
        .stdout
        .take()
        .context("failed to capture cargo stdout")?;
    let stderr = child
        .stderr
        .take()
        .context("failed to capture cargo stderr")?;

    // Each reader owns its half of the record outright: the threads touch disjoint data, so
    // there is nothing to share and no lock to poison. The stderr reader owns the only sender,
    // so the printer stops once that reader is done.
    let stderr_thread = thread::spawn(move || ingest_stderr(stderr, &tx));
    let stdout_thread = thread::spawn(move || ingest_stdout(stdout));

    let status = child.wait().context("failed to wait for cargo")?;
    let duration = started_at.elapsed();

    // Every worker is joined before any failure is propagated, so an error in one never leaves
    // another thread unjoined.
    let stderr_result = join_worker(stderr_thread, "cargo stderr reader");
    let stdout_result = join_worker(stdout_thread, "cargo stdout reader");
    let printer_result = join_worker(printer, "cargo progress printer");

    let log = stderr_result??;
    let messages = stdout_result?;
    printer_result?;

    Ok(CargoExecution {
        status,
        duration,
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
        assert_eq!(
            composed("miri test --lib")?,
            "miri test -v --color=never --message-format=json --lib"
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

    /// What follows `--` belongs to the program, whatever it looks like.
    #[test]
    fn arguments_of_the_program_are_not_read() -> anyhow::Result<()> {
        let mut args = mk_args("run -- -v -q -j4 --color=always --message-format=short");
        args.linear = true;
        assert_eq!(
            joined(&args)?,
            "run -v --color=never --message-format=json --jobs=1 -- -v -q -j4 --color=always --message-format=short"
        );
        assert!(!has_quiet_flag(split_at_separator(args.cargo_args()).0));
        assert!(has_quiet_flag(mk_args("check -q").cargo_args()));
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
