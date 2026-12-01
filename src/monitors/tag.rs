//! `tag` monitors: one monitor that stands for all monitors with a tag
//! (SPEC.md §4.10). Nothing is polled: the event loop sums up the states
//! of the members ([`summarize`]) whenever they change, and logs the
//! summary as the tag monitor's result.

use serde::Deserialize;

use super::{Check, CheckResult, Kind, Monitor, Status};
use crate::config::{FileProblems, is_valid_id};
use crate::state::State;

/// Member names in a message, then `...`.
const MAX_NAMES: usize = 3;
/// Characters of a message the log keeps (SPEC.md §7.1).
const MAX_MSG: usize = crate::storage::log::MAX_MSG_CHARS;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TagFile {
    tag: String,
}

pub struct TagCheck {
    pub tag: String,
}

pub fn build(file: TagFile, p: &mut FileProblems) -> Option<TagCheck> {
    if !is_valid_id(&file.tag) {
        p.error(format!(
            "tag.tag '{}' must match [a-z0-9][a-z0-9_-]*",
            file.tag
        ));
        return None;
    }
    Some(TagCheck { tag: file.tag })
}

impl Check for TagCheck {
    fn check(&self) -> CheckResult {
        CheckResult::fail(None, "tag monitors are not polled")
    }

    fn target(&self) -> String {
        format!("tag {}", self.tag)
    }
}

/// The members of tag monitor `i`: the enabled monitors with its tag,
/// except tag monitors (no nesting). Empty if `i` is not an enabled tag
/// monitor.
pub fn members(monitors: &[Monitor], i: usize) -> Vec<usize> {
    let m = &monitors[i];
    let Some(tag) = m.summary_tag.as_ref().filter(|_| m.enabled) else {
        return Vec::new();
    };
    (0..monitors.len())
        .filter(|&j| {
            let other = &monitors[j];
            other.enabled && other.kind != Kind::Tag && other.tags.contains(tag)
        })
        .collect()
}

/// A member as the summary sees it.
pub struct Member<'a> {
    pub name: &'a str,
    pub state: State,
    /// Inside one of its maintenance windows now.
    pub maintenance: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Summary {
    /// No member has a result yet: nothing to log.
    Unknown,
    /// Every member with a result is in a maintenance window.
    Maintenance,
    Result(Status, String),
}

impl Summary {
    /// The same state, whatever the message says.
    pub fn same_state(&self, other: &Summary) -> bool {
        match (self, other) {
            (Summary::Result(a, _), Summary::Result(b, _)) => a == b,
            (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b),
        }
    }
}

/// The tag monitor's result: DOWN if a member is DOWN, else WARN if one
/// is WARN, else UP. Members in maintenance or without a result yet do
/// not count; PENDING counts as up, as everywhere (SPEC.md §4.2).
pub fn summarize(members: &[Member]) -> Summary {
    let known: Vec<&Member> = members
        .iter()
        .filter(|m| m.state != State::Unknown)
        .collect();
    let in_maintenance = known.iter().filter(|m| m.maintenance).count();
    let counted: Vec<&Member> = known.iter().copied().filter(|m| !m.maintenance).collect();
    if counted.is_empty() {
        return if in_maintenance > 0 {
            Summary::Maintenance
        } else {
            Summary::Unknown
        };
    }
    let total = counted.len();
    let suffix = if in_maintenance > 0 {
        format!(", {in_maintenance} in maintenance")
    } else {
        String::new()
    };
    let with = |state: State| -> Vec<&str> {
        counted
            .iter()
            .filter(|m| m.state == state)
            .map(|m| m.name)
            .collect()
    };
    // The log keeps at most MAX_MSG characters of a message: fewer names
    // rather than a cut one.
    let message = |names: &[&str], what: &str| {
        (0..=names.len().min(MAX_NAMES))
            .rev()
            .map(|k| {
                let mut list = names[..k].join(", ");
                if k < names.len() {
                    list.push_str(if k == 0 { "..." } else { ", ..." });
                }
                format!("{} of {total} {what}: {list}{suffix}", names.len())
            })
            .find(|m| m.chars().count() <= MAX_MSG)
            .unwrap_or_else(|| format!("{} of {total} {what}{suffix}", names.len()))
    };
    let down = with(State::Down);
    if !down.is_empty() {
        return Summary::Result(Status::Fail, message(&down, "down"));
    }
    let warn = with(State::Warn);
    if !warn.is_empty() {
        return Summary::Result(Status::Warn, message(&warn, "warn"));
    }
    Summary::Result(Status::Up, format!("{total} of {total} up{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(name: &str, state: State) -> Member<'_> {
        Member {
            name,
            state,
            maintenance: false,
        }
    }

    fn result(status: Status, msg: &str) -> Summary {
        Summary::Result(status, msg.into())
    }

    #[test]
    fn worst_member_decides() {
        let up = [m("a", State::Up), m("b", State::Pending), m("c", State::Up)];
        assert_eq!(summarize(&up), result(Status::Up, "3 of 3 up"));
        let warn = [m("a", State::Up), m("API", State::Warn)];
        assert_eq!(summarize(&warn), result(Status::Warn, "1 of 2 warn: API"));
        let down = [
            m("Shop", State::Down),
            m("API", State::Warn),
            m("c", State::Up),
        ];
        assert_eq!(summarize(&down), result(Status::Fail, "1 of 3 down: Shop"));
        let many: Vec<Member> = ["a", "b", "c", "d", "e"]
            .iter()
            .map(|n| m(n, State::Down))
            .collect();
        assert_eq!(
            summarize(&many),
            result(Status::Fail, "5 of 5 down: a, b, c, ...")
        );
        // Never longer than the log keeps: fewer names.
        let long = "x".repeat(60);
        let members = [m(&long, State::Down), m(&long, State::Down)];
        assert_eq!(
            summarize(&members),
            result(Status::Fail, &format!("2 of 2 down: {long}, ..."))
        );
        let longest = "y".repeat(110);
        assert_eq!(
            summarize(&[m(&longest, State::Down)]),
            result(Status::Fail, "1 of 1 down: ...")
        );
    }

    #[test]
    fn unknown_and_maintenance_do_not_count() {
        assert_eq!(summarize(&[]), Summary::Unknown);
        assert_eq!(summarize(&[m("a", State::Unknown)]), Summary::Unknown);
        let mut a = m("a", State::Down);
        a.maintenance = true;
        assert_eq!(summarize(&[a]), Summary::Maintenance);
        let mut a = m("a", State::Down);
        a.maintenance = true;
        let members = [a, m("b", State::Up), m("c", State::Unknown)];
        assert_eq!(
            summarize(&members),
            result(Status::Up, "1 of 1 up, 1 in maintenance")
        );
    }
}
