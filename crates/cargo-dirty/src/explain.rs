//! Infers which changes started a rebuild.
//!
//! Cargo says *that* a crate was invalidated and, in prose, roughly why. This module reads those
//! reasons as causes: a crate that was rebuilt because of a dependency belongs to the cascade of
//! that dependency, and any other one is a culprit with a cascade of its own. It is inference over
//! free text, so it is best-effort by nature and declines to guess when the text is ambiguous.

use std::collections::HashMap;

use crate::build_log::{BuildLog, Work};
use crate::parse::{CrateId, fingerprint};

/// A crate that was rebuilt for a reason of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Culprit {
    pub id: CrateId,
    /// The work on the crate itself, and on every crate that followed from it.
    pub cascade: Vec<CascadeEntry>,
}

/// One step of a cascade, in the order cargo reported them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CascadeEntry {
    pub work: Work,
    /// The crate this one was invalidated by; absent for the culprit and whenever the reason was
    /// too ambiguous to attribute.
    pub caused_by: Option<CrateId>,
    /// Fingerprint-trace details, non-empty only under `--deep`.
    pub details: Vec<String>,
}

/// Assigns every piece of work to the culprit that caused it.
pub fn analyze(log: &BuildLog) -> Vec<Culprit> {
    let details = fingerprint::parse_details(log.fingerprint_lines());
    let mut culprits: Vec<Culprit> = Vec::new();
    // Cargo starts on a crate after its dependencies, so a cause is always one of those before it.
    let mut culprit_of: HashMap<&CrateId, usize> = HashMap::new();
    let mut ids_by_name: HashMap<&str, Vec<&CrateId>> = HashMap::new();

    for work in log.work() {
        // Cargo names the dependency but not its version. With two versions of one crate in the
        // same build, picking either would misattribute the cause, so decline to guess.
        let caused_by = dependency_name(&work.reason)
            .and_then(|name| match ids_by_name.get(name)?.as_slice() {
                [id] => Some(*id),
                _ => None,
            })
            .filter(|id| **id != work.id);
        let known = caused_by
            .and_then(|id| culprit_of.get(id))
            .or_else(|| culprit_of.get(&work.id))
            .copied();
        let index = known.unwrap_or(culprits.len());
        if known.is_none() {
            culprits.push(Culprit {
                id: work.id.clone(),
                cascade: Vec::new(),
            });
        }
        if let Some(culprit) = culprits.get_mut(index) {
            culprit.cascade.push(CascadeEntry {
                work: work.clone(),
                caused_by: caused_by.cloned(),
                details: details.get(&work.id).cloned().unwrap_or_default(),
            });
        }

        if culprit_of.insert(&work.id, index).is_none() {
            ids_by_name
                .entry(work.id.name())
                .or_default()
                .push(&work.id);
        }
    }

    culprits
}

/// Reads the name out of a reason such as "the dependency `leaf` was rebuilt".
///
/// Older versions of cargo write it without backticks, or "dependency on `leaf`".
fn dependency_name(reason: &str) -> Option<&str> {
    let (_, rest) = reason.split_once("dependency ")?;
    let name = rest.strip_prefix("on ").unwrap_or(rest);
    Some(name.split_whitespace().next()?.trim_matches('`'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_log::FIRST_BUILD;
    use pretty_assertions::assert_eq;

    /// Returns each culprit with its cascade, whose entries name their cause after a `<`.
    fn analyzed(lines: &[&str]) -> Vec<(String, Vec<String>)> {
        let mut log = BuildLog::new();
        for line in lines {
            let _ = log.ingest_line(line);
        }
        let cascade = |culprit: &Culprit| {
            let entries = culprit.cascade.iter().map(|entry| match &entry.caused_by {
                Some(cause) => format!("{} < {cause}", entry.work.id),
                None => entry.work.id.to_string(),
            });
            entries.collect()
        };
        analyze(&log)
            .iter()
            .map(|culprit| (culprit.id.to_string(), cascade(culprit)))
            .collect()
    }

    fn culprit(id: &str, cascade: &[&str]) -> (String, Vec<String>) {
        (
            id.to_string(),
            cascade.iter().map(ToString::to_string).collect(),
        )
    }

    /// Two crates changed, and one other depends on each of them.
    #[test]
    fn every_changed_crate_is_a_culprit_with_its_own_cascade() {
        let analysis = analyzed(&[
            "Dirty beta v0.1.0 (/w/beta): the file `beta/src/lib.rs` has changed",
            "Checking beta v0.1.0 (/w/beta)",
            "Dirty alpha v0.1.0 (/w/alpha): the file `alpha/src/lib.rs` has changed",
            "Checking alpha v0.1.0 (/w/alpha)",
            "Dirty usesbeta v0.1.0 (/w/usesbeta): the dependency `beta` was rebuilt",
            "Checking usesbeta v0.1.0 (/w/usesbeta)",
            // Cargo 1.92 writes no backticks, and versions before it another sentence.
            "Dirty usesalpha v0.1.0 (/w/usesalpha): the dependency alpha was rebuilt",
            "Checking usesalpha v0.1.0 (/w/usesalpha)",
            "Dirty top v0.1.0 (/w/top): dependency on `usesbeta` is newer than we are",
            "Checking top v0.1.0 (/w/top)",
        ]);
        assert_eq!(
            analysis,
            vec![
                culprit(
                    "beta v0.1.0",
                    &[
                        "beta v0.1.0",
                        "usesbeta v0.1.0 < beta v0.1.0",
                        "top v0.1.0 < usesbeta v0.1.0"
                    ]
                ),
                culprit(
                    "alpha v0.1.0",
                    &["alpha v0.1.0", "usesalpha v0.1.0 < alpha v0.1.0"]
                ),
            ]
        );
    }

    #[test]
    fn a_first_build_has_a_reason() {
        let mut log = BuildLog::new();
        let _ = log.ingest_line("Checking a v0.1.0 (/tmp/a)");
        let analysis = analyze(&log);
        assert_eq!(analysis[0].cascade[0].work.reason, FIRST_BUILD);
    }

    /// `cargo doc` checks a crate for its dependents and documents it, for the same change.
    #[test]
    fn a_crate_with_two_kinds_of_work_is_one_culprit() {
        let changed = "Dirty a v0.1.0 (/w/a): the file `a/src/lib.rs` has changed";
        let analysis = analyzed(&[
            changed,
            "Checking a v0.1.0 (/w/a)",
            changed,
            "Documenting a v0.1.0 (/w/a)",
        ]);
        assert_eq!(
            analysis,
            vec![culprit("a v0.1.0", &["a v0.1.0", "a v0.1.0"])]
        );
    }

    /// The build script of `app` changed, and so did a library that only its docs show.
    #[test]
    fn each_work_follows_from_its_own_cause() {
        let analysis = analyzed(&[
            "Dirty app v0.1.0 (/w/app): the file `app/build.rs` has changed",
            "Compiling app v0.1.0 (/w/app)",
            "Dirty lib v0.1.0 (/w/lib): the file `lib/src/lib.rs` has changed",
            "Checking lib v0.1.0 (/w/lib)",
            "Dirty app v0.1.0 (/w/app): the dependency `lib` was rebuilt",
            "Documenting app v0.1.0 (/w/app)",
        ]);
        assert_eq!(
            analysis,
            vec![
                culprit("app v0.1.0", &["app v0.1.0"]),
                culprit("lib v0.1.0", &["lib v0.1.0", "app v0.1.0 < lib v0.1.0"]),
            ]
        );
    }

    #[test]
    fn has_nothing_to_explain_when_no_crate_did_work() {
        assert_eq!(analyzed(&["Fresh a v0.1.0 (/tmp/a)"]), vec![]);
    }

    #[test]
    fn declines_to_infer_a_cause_when_the_dependency_name_is_ambiguous() {
        let analysis = analyzed(&[
            "Compiling syn v1.0.0",
            "Compiling syn v2.0.0",
            "Dirty c v0.1.0 (/w/c): the dependency `syn` was rebuilt",
            "Compiling c v0.1.0 (/w/c)",
        ]);
        assert_eq!(
            analysis,
            vec![
                culprit("syn v1.0.0", &["syn v1.0.0"]),
                culprit("syn v2.0.0", &["syn v2.0.0"]),
                culprit("c v0.1.0", &["c v0.1.0"]),
            ]
        );
    }
}
