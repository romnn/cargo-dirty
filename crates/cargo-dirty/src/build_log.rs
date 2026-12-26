//! The record of a single cargo run.
//!
//! [`BuildLog`] is both the streaming tracker and the accumulator: it decides what to show while
//! the build runs and keeps everything [`crate::explain`] and [`crate::report`] need afterwards.
//! Holding both in one place is what guarantees each stderr line is classified exactly once.

use std::collections::{HashMap, HashSet};

use crate::parse::{CrateId, StatusKind, StderrLine, WorkKind, classify};

/// How many distinct crates fell into each bucket.
///
/// The buckets overlap and need not agree: cargo can declare a unit `Dirty` and then report no
/// work for it, so `dirty` is routinely larger than `work`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Crates cargo reported as up to date.
    pub fresh: usize,
    /// Crates cargo reported as invalidated, whether or not work followed.
    pub dirty: usize,
    /// Crates cargo actually compiled, checked, or built.
    pub work: usize,
}

/// Work that cargo reported on one crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Work {
    pub kind: WorkKind,
    pub id: CrateId,
    /// Cargo's explanation, or [`FIRST_BUILD`] when it gave none.
    pub reason: String,
}

/// Why a crate is built that cargo did not call dirty.
///
/// Version, features, flags and profile are part of the name under which cargo stores a build, so a
/// new combination of them has no earlier build that could be out of date.
pub const FIRST_BUILD: &str = "first build with this version, features, flags and profile";

/// Something worth showing the user as the build unfolds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayEvent {
    /// A crate cargo skipped as up to date.
    Fresh { id: CrateId },
    /// A crate cargo started working on.
    WorkStarted(Work),
    /// What cargo waits for, in its own words.
    Waiting(String),
}

/// The single record of a cargo run; see the module docs for why it is one type.
#[derive(Debug, Default)]
pub struct BuildLog {
    fresh: HashSet<CrateId>,
    dirty: HashSet<CrateId>,
    work: Vec<Work>,
    /// Why the crates are dirty that cargo has yet to start on, which it says right before.
    reasons: HashMap<CrateId, String>,

    fingerprint_lines: Vec<String>,
    other_stderr: Vec<String>,
    is_finished: bool,
}

impl BuildLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one raw line of cargo's stderr and reports what it means for the live display.
    pub fn ingest_line(&mut self, line: &str) -> Option<DisplayEvent> {
        let status = match classify(line) {
            StderrLine::Status(status) => status,
            StderrLine::FingerprintTrace(line) => {
                self.fingerprint_lines.push(line);
                return None;
            }
            StderrLine::Waiting(line) => return Some(DisplayEvent::Waiting(line)),
            StderrLine::Finished => {
                self.is_finished = true;
                return None;
            }
            StderrLine::Other(line) => {
                self.other_stderr.push(line);
                return None;
            }
        };

        let id = status.id;
        match status.kind {
            StatusKind::Fresh => {
                let is_new = self.fresh.insert(id.clone());
                is_new.then_some(DisplayEvent::Fresh { id })
            }
            StatusKind::Dirty { reason } => {
                self.dirty.insert(id.clone());
                self.reasons.insert(id, reason);
                None
            }
            StatusKind::Work(kind) => {
                let reason = self.reasons.remove(&id);
                let work = Work {
                    kind,
                    id,
                    reason: reason.unwrap_or_else(|| FIRST_BUILD.to_owned()),
                };
                self.work.push(work.clone());
                Some(DisplayEvent::WorkStarted(work))
            }
        }
    }

    pub fn counts(&self) -> Counts {
        let worked_on: HashSet<&CrateId> = self.work.iter().map(|work| &work.id).collect();
        Counts {
            fresh: self.fresh.len(),
            dirty: self.dirty.len(),
            work: worked_on.len(),
        }
    }

    /// All work, in the order cargo started it, which puts a crate after its dependencies.
    pub fn work(&self) -> &[Work] {
        &self.work
    }

    /// Whether the build is done, so that a failure is one of the program or its tests.
    pub fn is_finished(&self) -> bool {
        self.is_finished
    }

    /// The fingerprint trace lines, empty unless `--deep` was passed.
    pub fn fingerprint_lines(&self) -> &[String] {
        &self.fingerprint_lines
    }

    /// Cargo's stderr lines that carried no crate status, kept verbatim with their original
    /// indentation so a failing build can be reported in cargo's own words.
    pub fn other_stderr(&self) -> &[String] {
        &self.other_stderr
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;
    use pretty_assertions::assert_eq;

    fn ingest_all(log: &mut BuildLog, transcript: &str) -> Vec<DisplayEvent> {
        transcript
            .lines()
            .filter_map(|line| log.ingest_line(line))
            .collect()
    }

    fn started(kind: WorkKind, id: &str, reason: &str) -> DisplayEvent {
        DisplayEvent::WorkStarted(Work {
            kind,
            id: CrateId::new(id),
            reason: reason.to_string(),
        })
    }

    #[test]
    fn emits_fresh_only_once_per_crate() {
        let mut log = BuildLog::new();
        let events = ingest_all(
            &mut log,
            "Fresh bar v0.2.0 (/tmp/bar)\n       Fresh bar v0.2.0 (/tmp/bar)",
        );
        assert_eq!(
            events,
            vec![DisplayEvent::Fresh {
                id: CrateId::new("bar v0.2.0"),
            }]
        );
        assert_eq!(log.counts().fresh, 1);
    }

    /// Cargo reports a crate twice when it checks it for its dependents and documents it.
    #[test]
    fn each_kind_of_work_has_its_own_reason() {
        let mut log = BuildLog::new();
        let events = ingest_all(
            &mut log,
            indoc! {"
                    Checking foo v0.1.0 (/tmp/foo)
                       Dirty foo v0.1.0 (/tmp/foo): the precalculated components changed
                 Documenting foo v0.1.0 (/tmp/foo)
            "},
        );
        assert_eq!(
            events,
            vec![
                started(WorkKind::Checking, "foo v0.1.0", FIRST_BUILD),
                started(
                    WorkKind::Documenting,
                    "foo v0.1.0",
                    "the precalculated components changed"
                ),
            ]
        );
        assert_eq!(
            log.counts(),
            Counts {
                fresh: 0,
                dirty: 1,
                work: 1
            }
        );
    }

    #[test]
    fn shows_what_cargo_waits_for() {
        let mut log = BuildLog::new();
        let line = "    Blocking waiting for file lock on artifact directory";
        assert_eq!(
            log.ingest_line(line),
            Some(DisplayEvent::Waiting(line.trim().to_string()))
        );
    }

    /// A run of `cargo check -v` on a two-crate workspace after touching the leaf crate,
    /// abridged but otherwise verbatim. `build-only` stands in for a unit cargo declares dirty
    /// without separately announcing work for it.
    const TRANSCRIPT: &str = indoc! {"
       Fresh unicode-ident v1.0.12
       Fresh serde v1.0.200
       Dirty leaf v0.1.0 (/tmp/w/leaf): the file `leaf/src/lib.rs` has changed (1785346860.4s, 8s after last build at 1785346852.3s)
    Checking leaf v0.1.0 (/tmp/w/leaf)
     Running `rustc --crate-name leaf --edition=2021 leaf/src/lib.rs --crate-type lib`
       Fresh serde v1.0.200
       Dirty build-only v0.3.0 (/tmp/w/build-only): the profile configuration changed
       Dirty root v0.1.0 (/tmp/w/root): the dependency `leaf` was rebuilt
    Checking root v0.1.0 (/tmp/w/root)
     Running `rustc --crate-name root --edition=2021 root/src/lib.rs --crate-type lib`
TRACE cargo::compiler::fingerprint: fingerprint error for leaf v0.1.0/Unit
warning: unused manifest key: package.foo
warning: leaf@0.1.0: cc: warning: unknown option

    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.42s
"};

    #[test]
    fn reads_a_whole_transcript() {
        let mut log = BuildLog::new();
        let events = ingest_all(&mut log, TRANSCRIPT);

        assert_eq!(
            events,
            vec![
                DisplayEvent::Fresh {
                    id: CrateId::new("unicode-ident v1.0.12"),
                },
                DisplayEvent::Fresh {
                    id: CrateId::new("serde v1.0.200"),
                },
                started(
                    WorkKind::Checking,
                    "leaf v0.1.0",
                    "the file `leaf/src/lib.rs` has changed (1785346860.4s, 8s after last build at 1785346852.3s)"
                ),
                started(
                    WorkKind::Checking,
                    "root v0.1.0",
                    "the dependency `leaf` was rebuilt"
                ),
            ]
        );
        // `dirty` exceeds `work` because cargo declared `build-only` stale without reporting a
        // work unit for it.
        assert_eq!(
            log.counts(),
            Counts {
                fresh: 2,
                dirty: 3,
                work: 2
            }
        );
        assert_eq!(
            log.other_stderr(),
            [
                "     Running `rustc --crate-name leaf --edition=2021 leaf/src/lib.rs --crate-type lib`",
                "     Running `rustc --crate-name root --edition=2021 root/src/lib.rs --crate-type lib`",
                "warning: unused manifest key: package.foo",
                "warning: leaf@0.1.0: cc: warning: unknown option",
                "",
            ]
        );
        assert_eq!(
            log.fingerprint_lines(),
            ["TRACE cargo::compiler::fingerprint: fingerprint error for leaf v0.1.0/Unit"]
        );
        assert!(log.is_finished());
    }
}
