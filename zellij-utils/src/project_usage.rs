//! fork addition: how much each project on this machine has been used lately (frecency).
//!
//! When a bare word reaches agents on several hosts, the host where its project is used most
//! wins. Use is counted twice over: a client moving its focus to a pane (the server, off the screen
//! thread) and a message delivered to an agent (`send-message`, on the receiving machine). A
//! client's first focus after it attaches is not a move, and does not count; nor does a restore.
//!
//! The record is one decayed score per project, not a log of events: each use adds its weight to
//! the score after the score has decayed by [`HALF_LIFE_MS`] since the last use. It lives in the
//! state directory, beside the snapshots, as `project-usage.json`. Its times are this machine's
//! clock and never leave it: a host reports a score already decayed to its own now and an age in
//! seconds, so two hosts whose clocks disagree still compare fairly.
//!
//! A message's `--from-person` (an `origin`) is the sender's own claim. It weighs a little more,
//! [`PERSON_WEIGHT`], and never more than that.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The time a score takes to halve.
pub const HALF_LIFE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// A focus move, or a message an agent sent.
pub const USE_WEIGHT: f64 = 1.0;

/// A message that says it relays the person's own words.
pub const PERSON_WEIGHT: f64 = 1.5;

/// Focus moves to one project closer together than this count once.
pub const FOCUS_COALESCE_MS: u64 = 60 * 1000;

/// A score below this is dropped.
const FORGET_BELOW: f64 = 0.01;

/// The most projects kept; the least used go first.
const KEEP_MOST: usize = 500;

/// The file's name in the state directory.
pub const FILE_NAME: &str = "project-usage.json";

/// One use.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Use {
    Focus,
    Message { from_person: bool },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Entry {
    score: f64,
    /// When `score` was last updated, on this machine's clock.
    at_ms: u64,
    /// The last focus move that counted.
    #[serde(default)]
    focus_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    projects: BTreeMap<String, Entry>,
}

/// A project's use, as another machine is told it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// The score, decayed to now.
    pub score: f64,
    /// Seconds since the last use.
    pub age_s: u64,
}

fn decayed(score: f64, elapsed_ms: u64) -> f64 {
    score * 0.5f64.powf(elapsed_ms as f64 / HALF_LIFE_MS as f64)
}

impl Record {
    fn read(path: &Path) -> Record {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Count one use of `project` at `now_ms`. `false` when a focus move came too soon after the
    /// last one to count.
    fn count(&mut self, project: &str, kind: Use, now_ms: u64) -> bool {
        let entry = self.projects.entry(project.to_owned()).or_default();
        if kind == Use::Focus
            && entry.focus_at_ms > 0
            && now_ms.saturating_sub(entry.focus_at_ms) < FOCUS_COALESCE_MS
        {
            return false;
        }
        let weight = match kind {
            Use::Focus | Use::Message { from_person: false } => USE_WEIGHT,
            Use::Message { from_person: true } => PERSON_WEIGHT,
        };
        entry.score = decayed(entry.score, now_ms.saturating_sub(entry.at_ms)) + weight;
        entry.at_ms = now_ms;
        if kind == Use::Focus {
            entry.focus_at_ms = now_ms;
        }
        self.forget(now_ms);
        true
    }

    fn forget(&mut self, now_ms: u64) {
        self.projects.retain(|_, entry| {
            decayed(entry.score, now_ms.saturating_sub(entry.at_ms)) >= FORGET_BELOW
        });
        if self.projects.len() > KEEP_MOST {
            let mut scored: Vec<(f64, String)> = self
                .projects
                .iter()
                .map(|(name, entry)| {
                    (
                        decayed(entry.score, now_ms.saturating_sub(entry.at_ms)),
                        name.clone(),
                    )
                })
                .collect();
            scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            for (_, name) in scored.into_iter().skip(KEEP_MOST) {
                self.projects.remove(&name);
            }
        }
    }

    fn usage(&self, project: &str, now_ms: u64) -> Option<Usage> {
        let (_, entry) = self
            .projects
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(project))?;
        let elapsed = now_ms.saturating_sub(entry.at_ms);
        Some(Usage {
            score: decayed(entry.score, elapsed),
            age_s: elapsed / 1000,
        })
    }
}

/// The record's file: `project-usage.json` in the state directory.
pub fn default_path() -> PathBuf {
    crate::consts::ZELLIJ_STATE_DIR.join(FILE_NAME)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// Count one use of `project` in the record at `path`, now. A record that cannot be read starts
/// over; one that cannot be written is left as it was. Two writers take turns on a lock file
/// beside it, and a reader never sees half a file.
pub fn record_at(path: &Path, project: &str, kind: Use, now_ms: u64) -> std::io::Result<bool> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _lock = Lock::take(&path.with_extension("lock"))?;
    let mut record = Record::read(path);
    if !record.count(project, kind, now_ms) {
        return Ok(false);
    }
    let text = serde_json::to_string(&record).map_err(std::io::Error::other)?;
    let partial = path.with_extension(format!("json.{}", std::process::id()));
    std::fs::write(&partial, text)?;
    std::fs::rename(&partial, path)?;
    Ok(true)
}

/// [`record_at`] in the default record.
pub fn record(project: &str, kind: Use) -> std::io::Result<bool> {
    record_at(&default_path(), project, kind, now_ms())
}

/// The use of `project` in the record at `path`, as of `now_ms`.
pub fn usage_at(path: &Path, project: &str, now_ms: u64) -> Option<Usage> {
    Record::read(path).usage(project, now_ms)
}

/// [`usage_at`] in the default record, now.
pub fn usage(project: &str) -> Option<Usage> {
    usage_at(&default_path(), project, now_ms())
}

/// An `flock` on a file, held until dropped.
struct Lock(#[allow(dead_code)] std::fs::File);

impl Lock {
    fn take(path: &Path) -> std::io::Result<Lock> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: the descriptor is owned by `file`, which the lock keeps open; closing it
            // releases the lock
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(Lock(file))
    }
}

/// The config file the server's focus counting reads `project_markers` from, set once when the
/// session starts.
static CONFIG_PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

pub fn set_config_path(path: Option<PathBuf>) {
    let _ = CONFIG_PATH.set(path);
}

/// The project markers, read again from the config file each time they are asked for.
pub fn markers() -> crate::project::ProjectMarkers {
    crate::project::ProjectMarkers::load(CONFIG_PATH.get().cloned().flatten().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    const T0: u64 = 1_800_000_000_000;

    #[test]
    fn a_use_adds_to_a_score_that_halves_each_week() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join(FILE_NAME);
        assert!(record_at(&path, "handbook", Use::Message { from_person: false }, T0).unwrap());
        assert_eq!(usage_at(&path, "handbook", T0).unwrap().score, 1.0);
        let week_later = usage_at(&path, "HANDBOOK", T0 + 7 * DAY_MS).unwrap();
        assert!((week_later.score - 0.5).abs() < 1e-9);
        assert_eq!(week_later.age_s, 7 * DAY_MS / 1000);
        assert!(record_at(
            &path,
            "handbook",
            Use::Message { from_person: true },
            T0 + 7 * DAY_MS
        )
        .unwrap());
        let now = usage_at(&path, "handbook", T0 + 7 * DAY_MS).unwrap();
        assert!((now.score - 2.0).abs() < 1e-9, "{}", now.score);
        assert_eq!(now.age_s, 0);
        assert_eq!(usage_at(&path, "api", T0), None);
    }

    #[test]
    fn recent_use_outweighs_old_use_of_the_same_count() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        for day in 0..3 {
            record_at(
                &path,
                "old",
                Use::Message { from_person: false },
                T0 + day * DAY_MS,
            )
            .unwrap();
            record_at(
                &path,
                "new",
                Use::Message { from_person: false },
                T0 + (20 + day) * DAY_MS,
            )
            .unwrap();
        }
        let at = T0 + 23 * DAY_MS;
        assert!(
            usage_at(&path, "new", at).unwrap().score > usage_at(&path, "old", at).unwrap().score
        );
    }

    #[test]
    fn focus_moves_close_together_count_once_and_a_message_always_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        assert!(record_at(&path, "handbook", Use::Focus, T0).unwrap());
        assert!(!record_at(&path, "handbook", Use::Focus, T0 + 10_000).unwrap());
        assert!(record_at(
            &path,
            "handbook",
            Use::Message { from_person: false },
            T0 + 20_000
        )
        .unwrap());
        assert!(record_at(&path, "handbook", Use::Focus, T0 + FOCUS_COALESCE_MS + 1).unwrap());
        let score = usage_at(&path, "handbook", T0 + FOCUS_COALESCE_MS + 1)
            .unwrap()
            .score;
        assert!((score - 3.0).abs() < 0.01, "{}", score);
    }

    #[test]
    fn a_broken_record_starts_over_and_a_faded_project_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, "not json").unwrap();
        assert!(record_at(&path, "handbook", Use::Focus, T0).unwrap());
        // ten half-lives later the score is under the floor, and the next write drops it
        record_at(&path, "api", Use::Focus, T0 + 70 * DAY_MS).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("handbook"), "{}", text);
        assert!(text.contains("api"));
        // the record holds scores and times, never an event list
        assert!(!text.contains('['), "{}", text);
    }
}
