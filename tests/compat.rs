//! Upgrades: the current version must read the log and state files that
//! earlier releases wrote (SPEC.md §16). testdata/compat/<version>/ holds
//! them, made by testdata/compat/generate.sh with the real release.

use std::collections::HashMap;
use std::path::Path;

use uptime_kinomi::history::History;
use uptime_kinomi::state::State;
use uptime_kinomi::storage::{replay, statefile};

/// Made by generate.sh; `secure` and `flaky` exist from 0.2.0 on, `job`
/// and `maint` (and the notifiers of `closed`) from 0.3.0 on. Data made
/// before the generator knew them lacks them: their state is then UNKNOWN.
const MONITORS: [&str; 8] = [
    "web", "port", "closed", "old", "job", "secure", "flaky", "maint",
];

fn histories() -> HashMap<String, History> {
    MONITORS
        .iter()
        .map(|id| (id.to_string(), History::new(50, 400)))
        .collect()
}

#[test]
fn data_of_earlier_releases_is_read() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/compat");
    let mut versions: Vec<_> = std::fs::read_dir(&root)
        .expect("testdata/compat")
        .map(|e| e.expect("directory entry").path())
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    assert!(versions.len() >= 5, "testdata/compat has too few releases");

    for dir in versions {
        let name = dir.display();
        // As at startup: state files, then the log after them.
        let mut restored = histories();
        for (id, history) in restored.iter_mut() {
            let warning = statefile::load(&dir, id, history);
            assert_eq!(warning, None, "{name}: state file of {id}");
        }
        replay::replay(&dir.join("log"), &mut restored).expect("replay");
        // As rebuild-state: the log alone.
        let mut rebuilt = histories();
        replay::replay(&dir.join("log"), &mut rebuilt).expect("replay");

        let has = |id: &str| dir.join(format!("state/{id}.toml")).exists();
        for id in MONITORS {
            let (a, b) = (&restored[id], &rebuilt[id]);
            let expected = match id {
                "web" | "port" => State::Up,
                "closed" => State::Down,
                "job" if has("job") => State::Down,
                "secure" if has("secure") => State::Warn,
                "flaky" if has("flaky") => State::Pending,
                // Only MAINT results: they leave the state alone.
                _ => State::Unknown,
            };
            assert_eq!(a.state, expected, "{name}: {id}");
            assert_eq!(b.state, expected, "{name}: {id} rebuilt");
            assert_eq!(a.last_check, b.last_check, "{name}: {id}");
            assert_eq!(a.last_msg, b.last_msg, "{name}: {id}");
            assert_eq!(a.recent.len(), b.recent.len(), "{name}: {id}");
            // The log has the day of the expiry, the state file the time.
            let day = |t: Option<i64>| t.map(|t| t.div_euclid(86400));
            assert_eq!(day(a.cert_expires), day(b.cert_expires), "{name}: {id}");
            // Which notifier delivered the down message: from the log's
            // NOTIFY lines; state files before 1.6 do not know it.
            if a.down_delivered.is_some() {
                assert_eq!(a.down_delivered, b.down_delivered, "{name}: {id}");
            }
            // State files before 0.3.0 had no `changes`: the feed starts
            // empty after such an upgrade, nothing else is lost.
            let state_file =
                std::fs::read_to_string(dir.join(format!("state/{id}.toml"))).unwrap_or_default();
            // 0.3.0 and 0.4.0 also kept changes to MAINTENANCE, which is no
            // state any more (a rebuild does not have them).
            if state_file.contains("\nchanges = [") {
                let kept: Vec<_> = a
                    .changes
                    .iter()
                    .filter(|(_, s)| *s != State::Maintenance)
                    .collect();
                assert_eq!(kept, b.changes.iter().collect::<Vec<_>>(), "{name}: {id}");
            }
            // Likewise last_error, kept in state files since 0.5.0: before,
            // it is known again with the next failure.
            if state_file.contains("\nlast_error = ") || a.last_error.is_some() {
                assert_eq!(a.last_error, b.last_error, "{name}: {id}");
            }
            if expected != State::Unknown {
                assert!(a.recent.len() >= 2, "{name}: {id} has too few results");
                assert!(!a.daily.is_empty(), "{name}: {id} has no daily totals");
            }
        }
        if has("secure") {
            assert!(restored["secure"].cert_expires.is_some(), "{name}: secure");
            assert!(rebuilt["flaky"].last_error.is_some(), "{name}: flaky");
        }
        if has("maint") {
            assert!(
                restored["maint"].recent.len() >= 2,
                "{name}: maint has too few results"
            );
            assert_eq!(
                rebuilt["closed"].down_delivered,
                Some(vec!["hook-ok".to_string()]),
                "{name}: closed rebuilt"
            );
        }
    }
}
