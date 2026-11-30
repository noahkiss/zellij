//! fork addition: the relaunch request a restart, an upgrade restart or a server's graceful
//! shutdown leaves for the relaunch that follows the restore.
//!
//! The file is `relaunch/<session>.json` in the state directory. It names each agent pane the
//! session held (handle, harness, session id, and whether it runs headless). The command line
//! writes it before a restart's teardown; the server writes it when a SIGTERM ends the session.
//! The relaunch itself, which reads it, lives with the command line.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::agent_detect::{harness_for_command, harness_of_kind};
use crate::agent_relaunch::is_headless;
use crate::data::PaneListEntry;

/// The origin a server's graceful shutdown writes: a SIGTERM from a reboot, a logout or a unit
/// stop. Only an `up` that creates the session takes a request with this origin.
pub const ORIGIN_SHUTDOWN: &str = "shutdown";

pub const REQUEST_VERSION: u64 = 1;

/// One agent pane the session held when the restart was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedPane {
    pub handle: String,
    pub kind: String,
    pub agent_id: Option<String>,
    pub headless: bool,
}

/// What a restart asks of the relaunch that follows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelaunchRequest {
    pub session: String,
    pub written_at_s: u64,
    /// `restart` for a restart someone ran, `upgrade` for the watchdog's.
    pub origin: String,
    pub panes: Vec<ExpectedPane>,
}

impl RelaunchRequest {
    pub fn to_json(&self) -> String {
        let panes: Vec<serde_json::Value> = self
            .panes
            .iter()
            .map(|pane| {
                serde_json::json!({
                    "handle": pane.handle,
                    "kind": pane.kind,
                    "agent_id": pane.agent_id,
                    "headless": pane.headless,
                })
            })
            .collect();
        serde_json::json!({
            "version": REQUEST_VERSION,
            "session": self.session,
            "written_at_s": self.written_at_s,
            "origin": self.origin,
            "panes": panes,
        })
        .to_string()
    }

    pub fn from_json(text: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        if value.get("version")?.as_u64()? != REQUEST_VERSION {
            return None;
        }
        let string = |value: &serde_json::Value, key: &str| {
            value.get(key).and_then(|v| v.as_str()).map(str::to_owned)
        };
        let panes = value
            .get("panes")?
            .as_array()?
            .iter()
            .map(|pane| {
                Some(ExpectedPane {
                    handle: string(pane, "handle")?,
                    kind: string(pane, "kind")?,
                    agent_id: string(pane, "agent_id"),
                    headless: pane
                        .get("headless")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(RelaunchRequest {
            session: string(&value, "session")?,
            written_at_s: value.get("written_at_s")?.as_u64()?,
            origin: string(&value, "origin")?,
            panes,
        })
    }
}

pub fn relaunch_dir() -> PathBuf {
    crate::consts::ZELLIJ_STATE_DIR.join("relaunch")
}

/// The request file for `session`.
pub fn request_path(session: &str) -> PathBuf {
    relaunch_dir().join(format!("{}.json", session))
}

pub fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Where the session ids of agents seen running headless are kept, so the mark outlives the pane:
/// once restored, a `claude -p` pane holds a plain `claude --resume <id>` line, and only this
/// remembers that the id was headless.
pub fn headless_ids_path() -> PathBuf {
    relaunch_dir().join("headless.json")
}

/// How long a headless id is remembered.
pub const HEADLESS_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The headless ids in the file at `path` that are younger than the TTL, by when each was seen.
pub fn read_headless_ids_at(path: &Path, now_s: u64) -> HashMap<String, u64> {
    let Some(value) = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    else {
        return HashMap::new();
    };
    value
        .as_object()
        .map(|ids| {
            ids.iter()
                .filter_map(|(id, seen)| Some((id.clone(), seen.as_u64()?)))
                .filter(|(_, seen)| now_s.saturating_sub(*seen) <= HEADLESS_TTL.as_secs())
                .collect()
        })
        .unwrap_or_default()
}

/// Add `ids`, seen now, to the file at `path`, dropping the ones past the TTL.
pub fn remember_headless_ids_at(path: &Path, ids: &[String], now_s: u64) {
    if ids.is_empty() {
        return;
    }
    let mut known = read_headless_ids_at(path, now_s);
    for id in ids {
        known.insert(id.clone(), now_s);
    }
    let object: serde_json::Map<String, serde_json::Value> = known
        .into_iter()
        .map(|(id, seen)| (id, serde_json::Value::from(seen)))
        .collect();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let partial = path.with_extension("json.partial");
    if std::fs::write(&partial, serde_json::Value::Object(object).to_string()).is_ok() {
        let _ = std::fs::rename(&partial, path);
    }
}

/// Write `request` to `path`, whole or not at all.
pub fn write_request_at(path: &Path, request: &RelaunchRequest) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let partial = path.with_extension("json.partial");
    std::fs::write(&partial, request.to_json())?;
    std::fs::rename(&partial, path)
}

fn harness_words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

/// The agent panes of a session about to be torn down: a running agent, a resume line still
/// prefilled from the last restore, and an agent command pane still waiting to run. Each comes
/// back as an agent pane.
pub fn expected_panes(panes: &[PaneListEntry]) -> Vec<ExpectedPane> {
    let mut expected = Vec::new();
    for pane in panes {
        let info = &pane.pane_info;
        if info.is_plugin || info.handle.is_empty() {
            continue;
        }
        let live = pane
            .agent
            .as_ref()
            .filter(|_| !info.exited && !info.is_held);
        if let Some(agent) = live {
            let words = info
                .pane_command
                .as_deref()
                .or(info.terminal_command.as_deref())
                .map(harness_words)
                .unwrap_or_default();
            let headless = harness_of_kind(&agent.kind).map_or(false, |harness| {
                is_headless(harness, words.get(1..).unwrap_or_default())
            });
            expected.push(ExpectedPane {
                handle: info.handle.clone(),
                kind: agent.kind.clone(),
                agent_id: agent.agent_id.clone(),
                headless,
            });
            continue;
        }
        let waiting = pane.prefilled_command.clone().or_else(|| {
            info.terminal_command
                .clone()
                .filter(|_| info.is_held && !info.exited)
        });
        if let Some(line) = waiting {
            let words = harness_words(&line);
            if let Some(harness) = words.first().and_then(|w| harness_for_command(w)) {
                expected.push(ExpectedPane {
                    handle: info.handle.clone(),
                    kind: harness.kind.to_owned(),
                    agent_id: None,
                    headless: false,
                });
            }
        }
    }
    expected
}

/// How long a request a graceful shutdown wrote stays good. A reboot can leave a machine off
/// overnight or over a weekend, so this is days, not the minutes a restart's request gets. A
/// server that starts without taking the request discards it (see [`discard_shutdown_request_at`]),
/// so the length matters only for a machine that stays off.
pub const SHUTDOWN_REQUEST_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The origin of the request at `path`, without taking it. `None` when there is none, or it
/// cannot be read.
pub fn request_origin_at(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    RelaunchRequest::from_json(&text).map(|request| request.origin)
}

/// On a graceful shutdown: write a [`ORIGIN_SHUTDOWN`] request at `path` for the agent panes in
/// `panes`, and remember the headless ids at `headless_path`. A session with no agent pane
/// leaves no request, and removes one left over. Returns how many panes the request names.
pub fn write_shutdown_request_at(
    path: &Path,
    headless_path: &Path,
    session: &str,
    panes: &[PaneListEntry],
    now_s: u64,
) -> std::io::Result<usize> {
    let expected = expected_panes(panes);
    let headless: Vec<String> = expected
        .iter()
        .filter(|pane| pane.headless)
        .filter_map(|pane| pane.agent_id.clone())
        .collect();
    remember_headless_ids_at(headless_path, &headless, now_s);
    if expected.is_empty() {
        let _ = std::fs::remove_file(path);
        return Ok(0);
    }
    let request = RelaunchRequest {
        session: session.to_owned(),
        written_at_s: now_s,
        origin: ORIGIN_SHUTDOWN.to_owned(),
        panes: expected,
    };
    write_request_at(path, &request)?;
    Ok(request.panes.len())
}

/// [`write_shutdown_request_at`] at the state directory's paths, for the server.
pub fn write_shutdown_request(session: &str, panes: &[PaneListEntry]) -> std::io::Result<usize> {
    write_shutdown_request_at(
        &request_path(session),
        &headless_ids_path(),
        session,
        panes,
        now_s(),
    )
}

/// When a server starts: remove a [`ORIGIN_SHUTDOWN`] request left at `path`. The `up` that
/// restores after a shutdown takes the request before it creates the server, so a request still
/// here belongs to a shutdown that something else came back from (an `attach --create`, say). Left
/// in place, it would relaunch the agents after a later crash. A restart's own request is not
/// touched: its server starts while the request waits for the restart's relaunch.
pub fn discard_shutdown_request_at(path: &Path) {
    if request_origin_at(path).as_deref() == Some(ORIGIN_SHUTDOWN) {
        let _ = std::fs::remove_file(path);
    }
}

/// [`discard_shutdown_request_at`] for `session`'s request in the state directory.
pub fn discard_shutdown_request(session: &str) {
    discard_shutdown_request_at(&request_path(session));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_detect::PaneAgent;
    use crate::data::PaneInfo;

    fn agent_pane(handle: &str) -> PaneListEntry {
        PaneListEntry {
            pane_info: PaneInfo {
                handle: handle.to_owned(),
                pane_command: Some("claude".to_owned()),
                ..Default::default()
            },
            tab_position: 0,
            tab_name: "t".to_owned(),
            agent: Some(PaneAgent {
                kind: "claude".to_owned(),
                name: None,
                agent_id: Some("0b8c3c2e-5d3f-4a63-9a57-1f2e3d4c5b6a".to_owned()),
                source: "command".to_owned(),
                session_source: None,
            }),
            command_state: None,
            last_command_exit_code: None,
            input_since_prompt: false,
            input_since_state: false,
            prefilled_command: None,
            queued_messages: 0,
            program_status: None,
            last_agent: None,
        }
    }

    #[test]
    fn a_shutdown_writes_a_request_naming_the_agent_panes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let headless = dir.path().join("headless.json");
        let mut shell = agent_pane("plain-shell");
        shell.agent = None;
        let panes = vec![agent_pane("calm-heron"), shell];
        let named = write_shutdown_request_at(&path, &headless, "s", &panes, 1000).unwrap();
        assert_eq!(named, 1);
        let request = RelaunchRequest::from_json(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(request.origin, ORIGIN_SHUTDOWN);
        assert_eq!(request.session, "s");
        assert_eq!(request.written_at_s, 1000);
        assert_eq!(request.panes.len(), 1);
        assert_eq!(request.panes[0].handle, "calm-heron");
    }

    #[test]
    fn a_shutdown_with_no_agent_removes_a_leftover_request() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let headless = dir.path().join("headless.json");
        write_shutdown_request_at(&path, &headless, "s", &[agent_pane("calm-heron")], 1).unwrap();
        assert!(path.exists());
        let named = write_shutdown_request_at(&path, &headless, "s", &[], 2).unwrap();
        assert_eq!(named, 0);
        assert!(!path.exists());
    }

    #[test]
    fn a_starting_server_discards_a_shutdown_request_and_keeps_a_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let headless = dir.path().join("headless.json");
        write_shutdown_request_at(&path, &headless, "s", &[agent_pane("calm-heron")], 1).unwrap();
        assert_eq!(request_origin_at(&path).as_deref(), Some(ORIGIN_SHUTDOWN));
        discard_shutdown_request_at(&path);
        assert!(!path.exists());

        let restart = RelaunchRequest {
            session: "s".to_owned(),
            written_at_s: 1,
            origin: "restart".to_owned(),
            panes: expected_panes(&[agent_pane("calm-heron")]),
        };
        write_request_at(&path, &restart).unwrap();
        discard_shutdown_request_at(&path);
        assert_eq!(request_origin_at(&path).as_deref(), Some("restart"));
    }
}
