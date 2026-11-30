//! What a bare-word fleet search remembers between sends: each host's `find-agent --index`, and
//! which hosts did not answer lately.
//!
//! - The index sits in the cache directory, one file per host (`fleet-index/<host>.json`), with
//!   the time it was fetched. It holds what `find-agent --index --json` printed on that host and
//!   nothing else. An index younger than [`INDEX_FRESH`] answers for its host without ssh.
//! - A host that ran out of time is written down in the state directory, one file per host
//!   (`fleet-timeouts/<host>`). For [`TIMEOUT_SKIP`] after that, a search skips it and says so.
//!
//! Both are files, not memory, because `send-message --all-sessions` is a new process each time.
//! A file that cannot be read is no file: the search then asks the host, as it would without one.

use std::path::{Path, PathBuf};
use std::time::Duration;

use zellij_client::cli_client::{FindAgentAnswer, FindAgentIndex};

/// How long a fetched index answers for its host.
pub const INDEX_FRESH: Duration = Duration::from_secs(10 * 60);

/// How long a host that timed out is skipped.
pub const TIMEOUT_SKIP: Duration = Duration::from_secs(5 * 60);

/// Where the index and the timeouts are kept.
#[derive(Clone, Debug)]
pub struct Store {
    index_dir: PathBuf,
    timeout_dir: PathBuf,
}

impl Store {
    pub fn new(index_dir: PathBuf, timeout_dir: PathBuf) -> Self {
        Store {
            index_dir,
            timeout_dir,
        }
    }

    /// The cache and state directories of this user.
    pub fn user_dirs() -> Self {
        Store::new(
            zellij_utils::consts::ZELLIJ_CACHE_DIR.join("fleet-index"),
            zellij_utils::consts::ZELLIJ_STATE_DIR.join("fleet-timeouts"),
        )
    }

    /// The host's index and when it was fetched, in milliseconds since the epoch.
    pub fn index(&self, host: &str) -> Option<(FindAgentIndex, u64)> {
        let text = std::fs::read_to_string(self.index_path(host)).ok()?;
        let mut file: serde_json::Value = serde_json::from_str(&text).ok()?;
        let fetched_at_ms = file.get("fetched_at_ms")?.as_u64()?;
        let index = serde_json::from_value(file.get_mut("index")?.take()).ok()?;
        Some((index, fetched_at_ms))
    }

    pub fn save_index(&self, host: &str, index: &FindAgentIndex, now_ms: u64) {
        let file = serde_json::json!({"fetched_at_ms": now_ms, "index": index});
        write_private(&self.index_path(host), file.to_string().as_bytes());
    }

    /// Drop the host's index, so the next search asks it.
    pub fn forget_index(&self, host: &str) {
        let _ = std::fs::remove_file(self.index_path(host));
    }

    /// When the host last ran out of time, in milliseconds since the epoch.
    pub fn timed_out_at(&self, host: &str) -> Option<u64> {
        std::fs::read_to_string(self.timeout_path(host))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    pub fn note_timeout(&self, host: &str, now_ms: u64) {
        write_private(&self.timeout_path(host), now_ms.to_string().as_bytes());
    }

    pub fn clear_timeout(&self, host: &str) {
        let _ = std::fs::remove_file(self.timeout_path(host));
    }

    fn index_path(&self, host: &str) -> PathBuf {
        self.index_dir.join(format!("{}.json", file_name(host)))
    }

    fn timeout_path(&self, host: &str) -> PathBuf {
        self.timeout_dir.join(file_name(host))
    }
}

/// The answer the index gives for `word`, `age_s` seconds after it was fetched. A word the index
/// does not hold reached nothing there.
pub fn answer_from(index: &FindAgentIndex, word: &str, age_s: u64) -> FindAgentAnswer {
    match index.words.get(&word.to_ascii_lowercase()) {
        Some(found) => {
            let mut answer = found.clone();
            answer.word = word.to_owned();
            if let Some(usage) = answer.usage.as_mut() {
                // the score decays over a week; minutes of cache age do not move it
                usage.age_s = usage.age_s.saturating_add(age_s);
            }
            answer
        },
        None => FindAgentAnswer {
            word: word.to_owned(),
            tier: "none".to_owned(),
            ..Default::default()
        },
    }
}

/// A host name as one path component.
fn file_name(host: &str) -> String {
    host.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_start_matches('.')
        .to_owned()
}

/// Write `bytes` to `path` whole, readable by this user only. A failure leaves the old file.
fn write_private(path: &Path, bytes: &[u8]) {
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let temporary = dir.join(format!(
        ".{}.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("tmp"),
        std::process::id()
    ));
    let written = {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&temporary)
            .and_then(|mut file| std::io::Write::write_all(&mut file, bytes))
    };
    if written.is_err() || std::fs::rename(&temporary, path).is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> Store {
        Store::new(dir.join("cache"), dir.join("state"))
    }

    #[test]
    fn an_index_is_kept_whole_and_private_and_can_be_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        assert!(store.index("boxb").is_none());
        let mut index = FindAgentIndex::default();
        index.words.insert(
            "docs".into(),
            FindAgentAnswer {
                word: "docs".into(),
                tier: "name".into(),
                ..Default::default()
            },
        );
        store.save_index("boxb", &index, 1_000);
        assert_eq!(store.index("boxb"), Some((index, 1_000)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("cache/boxb.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        store.forget_index("boxb");
        assert!(store.index("boxb").is_none());
        // a torn or foreign file is no index
        std::fs::write(dir.path().join("cache/boxb.json"), "{\"index\":").unwrap();
        assert!(store.index("boxb").is_none());
    }

    #[test]
    fn a_timeout_is_written_down_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        assert_eq!(store.timed_out_at("boxc"), None);
        store.note_timeout("boxc", 42);
        assert_eq!(store.timed_out_at("boxc"), Some(42));
        store.clear_timeout("boxc");
        assert_eq!(store.timed_out_at("boxc"), None);
    }

    #[test]
    fn a_host_name_is_one_path_component() {
        assert_eq!(file_name("boxa.example.net"), "boxa.example.net");
        assert_eq!(file_name("../etc/x"), "_etc_x");
        assert!(!file_name("../../x").contains('/'));
    }

    #[test]
    fn the_index_answers_in_any_case_and_ages_its_usage() {
        let mut index = FindAgentIndex::default();
        index.words.insert(
            "handbook".into(),
            FindAgentAnswer {
                word: "handbook".into(),
                tier: "project".into(),
                usage: Some(zellij_utils::project_usage::Usage {
                    score: 2.0,
                    age_s: 60,
                }),
                ..Default::default()
            },
        );
        let answer = answer_from(&index, "Handbook", 120);
        assert_eq!(answer.word, "Handbook");
        assert_eq!(answer.tier, "project");
        assert_eq!(answer.usage.unwrap().age_s, 180);
        assert_eq!(answer_from(&index, "api", 0).tier, "none");
    }
}
