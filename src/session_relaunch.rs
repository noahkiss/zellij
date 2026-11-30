//! `session restart` relaunches the agents it restores.
//!
//! A restart restores each agent pane with its resume line: typed at the prompt under
//! `resurrect_commands "prefill"`, or as a command pane waiting to run otherwise. Without this a
//! person presses Enter in each pane. Here the restart does it, for the panes whose line passes
//! [`zellij_utils::agent_relaunch::judge_resume_words`], and leaves every other pane as it came back.
//!
//! Three steps, all in the process that runs the restart:
//!
//! 1. Before the teardown, [`request_relaunch`] writes a request file in the state directory,
//!    `relaunch/<session>.json`. It names each agent pane the session holds (handle, harness,
//!    session id, and whether it runs headless). Only a restart writes one.
//! 2. The restart tears the session down and brings it back, as before.
//! 3. After the restore, with the up lock released, [`drive`] takes the file and relaunches. It
//!    starts at most two agents at a time across the whole machine (two lock files in the state
//!    directory), and starts the next once one reports idle, or after 10 s.
//!
//! A crash respawn's `session up`, the watchdog's healthy tick and an `attach` never take the file,
//! so they never relaunch anything. A request left by a restart that died is ignored once it is
//! older than [`REQUEST_TTL`], and the next restart overwrites it.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use zellij_utils::agent_detect::{harness_for_command, harness_of_kind};
use zellij_utils::agent_relaunch::{
    bypass_reason, is_headless, judge_resume_words, plain_words, read_config_default, NotRun,
    ResumeLine,
};
use zellij_utils::data::{AgentListEntry, PaneListEntry};

/// How old a request may be when the restart that wrote it comes to drive it. A teardown waits
/// `--wait-timeout` and a restore up to 30 s, so a request older than this is a restart that died.
pub(crate) const REQUEST_TTL: Duration = Duration::from_secs(10 * 60);
/// How long the restored panes have to show their resume lines. A prefill is typed only once the
/// shell's line editor is up.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long one started agent holds its slot when it reports nothing.
const STAGGER: Duration = Duration::from_secs(10);
/// How many agents start at once on this machine, across every session.
const SLOTS: usize = 2;
/// The longest the whole relaunch may take; what is not started by then is reported and left.
const DRIVE_DEADLINE: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_millis(500);
const REQUEST_VERSION: u64 = 1;

/// One agent pane the session held when the restart was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpectedPane {
    pub handle: String,
    pub kind: String,
    pub agent_id: Option<String>,
    pub headless: bool,
}

/// What a restart asks of the relaunch that follows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelaunchRequest {
    pub session: String,
    pub written_at_s: u64,
    /// `restart` for a restart someone ran, `upgrade` for the watchdog's.
    pub origin: String,
    pub panes: Vec<ExpectedPane>,
}

impl RelaunchRequest {
    fn to_json(&self) -> String {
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

    fn from_json(text: &str) -> Option<Self> {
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

fn relaunch_dir() -> PathBuf {
    zellij_utils::consts::ZELLIJ_STATE_DIR.join("relaunch")
}

/// The request file for `session`.
pub(crate) fn request_path(session: &str) -> PathBuf {
    relaunch_dir().join(format!("{}.json", session))
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Where the session ids of agents seen running headless are kept, so the mark outlives the pane:
/// once restored, a `claude -p` pane holds a plain `claude --resume <id>` line, and only this
/// remembers that the id was headless.
fn headless_ids_path() -> PathBuf {
    relaunch_dir().join("headless.json")
}

/// How long a headless id is remembered.
const HEADLESS_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The headless ids in the file at `path` that are younger than the TTL, by when each was seen.
pub(crate) fn read_headless_ids_at(path: &Path, now_s: u64) -> HashMap<String, u64> {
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
pub(crate) fn remember_headless_ids_at(path: &Path, ids: &[String], now_s: u64) {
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
pub(crate) fn write_request_at(path: &Path, request: &RelaunchRequest) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let partial = path.with_extension("json.partial");
    std::fs::write(&partial, request.to_json())?;
    std::fs::rename(&partial, path)
}

/// What [`take_request_at`] found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Taken {
    Request(RelaunchRequest),
    Nothing,
    /// A request older than the TTL, by this many seconds.
    Stale(u64),
    /// A request for another session, or one this build cannot read.
    Unusable,
}

/// Read and remove the request at `path`. Removed whatever it holds, so a request is acted on at
/// most once.
pub(crate) fn take_request_at(path: &Path, session: &str, now_s: u64, ttl: Duration) -> Taken {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Taken::Nothing;
    };
    let _ = std::fs::remove_file(path);
    let Some(request) = RelaunchRequest::from_json(&text) else {
        return Taken::Unusable;
    };
    if request.session != session {
        return Taken::Unusable;
    }
    let age = now_s.saturating_sub(request.written_at_s);
    if age > ttl.as_secs() {
        return Taken::Stale(age);
    }
    Taken::Request(request)
}

fn harness_words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

/// The agent panes of a session about to be torn down: a running agent, a resume line still
/// prefilled from the last restore, and an agent command pane still waiting to run. Each comes
/// back as an agent pane.
pub(crate) fn expected_panes(panes: &[PaneListEntry]) -> Vec<ExpectedPane> {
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

/// How a pane came back from the restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Restored {
    /// Its resume line is typed at the prompt, untouched.
    Prefilled(String),
    /// It is a command pane waiting to run this command.
    Waiting(String),
    /// An agent already runs in it.
    Running,
    /// Not (yet) either.
    Unsettled,
}

pub(crate) fn restored_state(pane: &PaneListEntry) -> Restored {
    let info = &pane.pane_info;
    if let Some(line) = &pane.prefilled_command {
        return Restored::Prefilled(line.clone());
    }
    if info.is_held && !info.exited {
        if let Some(command) = &info.terminal_command {
            return Restored::Waiting(command.clone());
        }
    }
    if pane.agent.is_some() && !info.is_held && !info.exited {
        return Restored::Running;
    }
    Restored::Unsettled
}

/// What the relaunch does with one pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Plan {
    Run {
        line: ResumeLine,
        text: String,
        bypass: Option<String>,
    },
    Skip(String),
}

/// The plan for one expected pane, as it came back. `judge` is the trust check, `live` says
/// whether a session id is already held by a running agent, `bypass` why the line resumes with
/// no permission checks. `seen` holds the ids already planned in this relaunch.
pub(crate) fn plan_for(
    expected: &ExpectedPane,
    restored: &Restored,
    judge: &dyn Fn(&[String]) -> Result<ResumeLine, NotRun>,
    live: &dyn Fn(&str, &str) -> Option<String>,
    bypass: &dyn Fn(&ResumeLine) -> Option<String>,
    headless_ids: &HashSet<String>,
    seen: &mut HashSet<String>,
) -> Plan {
    if expected.headless {
        return Plan::Skip(format!(
            "a headless {} (-p); left as restored",
            expected.kind
        ));
    }
    let text = match restored {
        Restored::Prefilled(text) | Restored::Waiting(text) => text,
        Restored::Running => return Plan::Skip("an agent already runs in it".to_owned()),
        Restored::Unsettled => {
            return Plan::Skip(format!(
                "it did not come back with a resume line within {}s",
                SETTLE_TIMEOUT.as_secs()
            ))
        },
    };
    let left = match restored {
        Restored::Waiting(_) => "left waiting to run",
        _ => "left prefilled",
    };
    let line = match plain_words(text).and_then(|words| judge(&words)) {
        Ok(line) => line,
        Err(why) => return Plan::Skip(format!("{}; {}", why, left)),
    };
    if headless_ids.contains(&line.session_id) {
        return Plan::Skip(format!(
            "session {} ran headless (-p) before a restore; {}",
            line.session_id, left
        ));
    }
    if !seen.insert(line.session_id.clone()) {
        return Plan::Skip(format!(
            "another pane resumes session {}; {}",
            line.session_id, left
        ));
    }
    if let Some(holder) = live(line.kind, &line.session_id) {
        return Plan::Skip(format!(
            "session {} is already live ({}); {}",
            line.session_id, holder, left
        ));
    }
    let bypass = bypass(&line);
    Plan::Run {
        line,
        text: text.clone(),
        bypass,
    }
}

/// Whether one of claude's per-process records holds `session_id` for a process still running.
pub(crate) fn claude_record_holds(
    record: &serde_json::Value,
    session_id: &str,
    is_alive: &dyn Fn(u32) -> bool,
) -> Option<u32> {
    if record.get("sessionId").and_then(|id| id.as_str()) != Some(session_id) {
        return None;
    }
    let pid = record.get("pid").and_then(|pid| pid.as_u64())? as u32;
    is_alive(pid).then_some(pid)
}

/// The agent-sessions registry directory: `$AGENT_SESSIONS_DIR`, else
/// `${XDG_STATE_HOME:-~/.local/state}/agent-sessions`.
fn registry_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("AGENT_SESSIONS_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("state"))
        })?;
    Some(state.join("agent-sessions"))
}

/// Who already holds `session_id`, if anyone: a live claude record, or a live entry in the
/// agent-sessions registry. The id has passed its harness's id shape, so it is safe as a file name.
fn id_is_live(kind: &str, session_id: &str) -> Option<String> {
    let alive = |pid: u32| process_is_alive(pid);
    if kind == "claude" {
        if let Some(dir) = zellij_utils::session_lifecycle::claude_sessions_dir() {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("json") {
                        continue;
                    }
                    let Some(record) = std::fs::read(&path)
                        .ok()
                        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    else {
                        continue;
                    };
                    if let Some(pid) = claude_record_holds(&record, session_id, &alive) {
                        return Some(format!("claude pid {}", pid));
                    }
                }
            }
        }
    }
    let entry = registry_dir()?.join(format!("{}.json", session_id));
    let record = std::fs::read(&entry)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())?;
    let pid = record.get("pid").and_then(|pid| pid.as_u64())? as u32;
    alive(pid).then(|| format!("agent-sessions pid {}", pid))
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
    alive || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_is_alive(_pid: u32) -> bool {
    true
}

/// `command -v name` in this process's `PATH`: the first executable file of that name.
fn command_v(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| {
        let candidate = dir.join(name);
        is_executable(&candidate).then(|| candidate.display().to_string())
    })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).map_or(false, |m| {
        m.is_file() && m.permissions().mode() & 0o111 != 0
    })
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

fn same_file(a: &str, b: &str) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The relaunch report: each line to stdout and, for the watchdog, appended to `restart.log`.
struct Report {
    log: Option<std::fs::File>,
}

impl Report {
    fn new(log_file: Option<&Path>) -> Self {
        let log = log_file.and_then(|path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
        });
        Report { log }
    }

    fn line(&mut self, text: &str) {
        println!("relaunch: {}", text);
        if let Some(log) = self.log.as_mut() {
            let _ = writeln!(log, "relaunch: {}", text);
        }
    }
}

fn make_os_input() -> Box<dyn zellij_client::os_input_output::ClientOsApi> {
    match zellij_client::os_input_output::get_cli_client_os_input() {
        Ok(os_input) => Box::new(os_input),
        Err(e) => {
            eprintln!("relaunch: could not open a client: {}", e);
            std::process::exit(1);
        },
    }
}

/// Before a restart's teardown: write the request for the agent panes `session` holds. Says how
/// many it found. Writes nothing for a session with no agent pane, or one that does not answer.
pub(crate) fn request_relaunch(session: &str, origin: &str, log_file: Option<&Path>) {
    let mut report = Report::new(log_file);
    let path = request_path(session);
    let _ = std::fs::remove_file(&path);
    let panes = match zellij_client::cli_client::session_panes(&make_os_input, session) {
        Ok(panes) => panes,
        Err(e) => {
            report.line(&format!("'{}' did not list its panes: {}", session, e));
            return;
        },
    };
    let expected = expected_panes(&panes);
    let headless: Vec<String> = expected
        .iter()
        .filter(|pane| pane.headless)
        .filter_map(|pane| pane.agent_id.clone())
        .collect();
    remember_headless_ids_at(&headless_ids_path(), &headless, now_s());
    if expected.is_empty() {
        return;
    }
    let request = RelaunchRequest {
        session: session.to_owned(),
        written_at_s: now_s(),
        origin: origin.to_owned(),
        panes: expected,
    };
    match write_request_at(&path, &request) {
        Ok(()) => report.line(&format!(
            "{} agent pane(s) to relaunch after the restore",
            request.panes.len()
        )),
        Err(e) => report.line(&format!("could not write {}: {}", path.display(), e)),
    }
}

/// Say that the restart relaunches nothing, and why, and clear any request left over.
pub(crate) fn report_off(session: &str, why: &str, log_file: Option<&Path>) {
    let _ = std::fs::remove_file(request_path(session));
    Report::new(log_file).line(&format!(
        "off ({}); restored agents stay as they come back",
        why
    ));
}

/// One of the machine's relaunch slots, held until dropped.
pub(crate) struct Slot {
    #[allow(dead_code)]
    file: std::fs::File,
}

/// Take a free slot among `count` lock files in `dir`, without waiting.
#[cfg(unix)]
pub(crate) fn try_take_slot(dir: &Path, count: usize) -> Option<Slot> {
    use std::os::unix::io::AsRawFd;
    let _ = std::fs::create_dir_all(dir);
    (0..count).find_map(|i| {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(format!("slot-{}.lock", i)))
            .ok()?;
        // SAFETY: the descriptor is owned by `file`, which outlives the call
        let taken = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        taken.then_some(Slot { file })
    })
}

#[cfg(not(unix))]
pub(crate) fn try_take_slot(dir: &Path, _count: usize) -> Option<Slot> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .open(dir.join("slot-0.lock"))
        .ok()?;
    Some(Slot { file })
}

/// An agent started and still holding its slot.
struct Started {
    _slot: Slot,
    handle: String,
    at: Instant,
    what: String,
}

/// What a started agent's row says, or `None` while it says nothing final.
fn started_outcome(agent: Option<&AgentListEntry>) -> Option<&'static str> {
    let state = agent?.program_status.as_ref()?.state.as_str();
    match state {
        "idle" | "done" => Some("resumed, idle"),
        "blocked" => Some("resumed, waiting at a prompt"),
        "error" => Some("resumed, and reports an error"),
        _ => None,
    }
}

/// Release the slots of the started agents that have reported idle or a prompt, or run past the
/// stagger, and report each.
fn settle(session: &str, started: &mut Vec<Started>, report: &mut Report, ran: &mut usize) {
    if started.is_empty() {
        return;
    }
    let agents: HashMap<String, AgentListEntry> =
        zellij_client::cli_client::agents_before_teardown(&make_os_input, session)
            .unwrap_or_default()
            .into_iter()
            .map(|agent| (agent.handle.clone(), agent))
            .collect();
    started.retain(|one| {
        let agent = agents.get(&one.handle);
        let outcome = started_outcome(agent).map(str::to_owned).or_else(|| {
            (one.at.elapsed() >= STAGGER).then(|| match agent {
                Some(_) => format!("started; no idle report within {}s", STAGGER.as_secs()),
                None => format!("started; no agent seen within {}s", STAGGER.as_secs()),
            })
        });
        match outcome {
            Some(outcome) => {
                report.line(&format!(
                    "ran     {}: {} ({})",
                    one.handle, one.what, outcome
                ));
                *ran += 1;
                false
            },
            None => true,
        }
    });
}

/// After the restore, with the up lock released: take the request and relaunch.
pub(crate) fn drive(session: &str, log_file: Option<&Path>) {
    let mut report = Report::new(log_file);
    let request = match take_request_at(&request_path(session), session, now_s(), REQUEST_TTL) {
        Taken::Request(request) => request,
        Taken::Nothing => return,
        Taken::Stale(age) => {
            report.line(&format!(
                "ignoring a request left {}s ago by a restart that never came back",
                age
            ));
            return;
        },
        Taken::Unusable => {
            report.line("ignoring a request this build cannot read");
            return;
        },
    };
    let started_at = Instant::now();
    // the restored panes, once every expected one shows how it came back
    let settled = loop {
        let panes =
            zellij_client::cli_client::session_panes(&make_os_input, session).unwrap_or_default();
        let by_handle: HashMap<String, PaneListEntry> = panes
            .into_iter()
            .map(|pane| (pane.pane_info.handle.clone(), pane))
            .collect();
        let all_settled = request.panes.iter().all(|expected| {
            by_handle
                .get(&expected.handle)
                .map_or(false, |pane| restored_state(pane) != Restored::Unsettled)
        });
        if all_settled || started_at.elapsed() >= SETTLE_TIMEOUT {
            break by_handle;
        }
        std::thread::sleep(POLL);
    };

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let judge = |words: &[String]| judge_resume_words(words, &command_v, &same_file);
    let bypass = |line: &ResumeLine| {
        let harness = harness_of_kind(line.kind)?;
        bypass_reason(
            harness,
            &line.flags,
            &read_config_default(harness, home.as_deref()),
        )
    };
    let headless_ids: HashSet<String> = read_headless_ids_at(&headless_ids_path(), now_s())
        .into_keys()
        .collect();
    let mut seen = HashSet::new();
    let mut plans = Vec::new();
    for expected in &request.panes {
        let restored = settled
            .get(&expected.handle)
            .map_or(Restored::Unsettled, restored_state);
        let plan = plan_for(
            expected,
            &restored,
            &judge,
            &id_is_live,
            &bypass,
            &headless_ids,
            &mut seen,
        );
        let pane_id = settled.get(&expected.handle).map(|pane| pane.pane_info.id);
        plans.push((expected, restored, plan, pane_id));
    }
    let to_run = plans
        .iter()
        .filter(|(_, _, plan, _)| matches!(plan, Plan::Run { .. }))
        .count();
    report.line(&format!(
        "{} of {} restored agent pane(s) to relaunch, at most {} at a time",
        to_run,
        plans.len(),
        SLOTS
    ));

    let slots = relaunch_dir();
    let mut started: Vec<Started> = Vec::new();
    let mut ran = 0;
    let mut left = 0;
    for (expected, restored, plan, pane_id) in plans {
        let (text, bypass) = match plan {
            Plan::Skip(why) => {
                report.line(&format!("skipped {}: {}", expected.handle, why));
                left += 1;
                continue;
            },
            Plan::Run { text, bypass, .. } => (text, bypass),
        };
        let Some(pane_id) = pane_id else {
            left += 1;
            continue;
        };
        // a slot, once one is free: this restart's own agents or another session's
        let slot = loop {
            settle(session, &mut started, &mut report, &mut ran);
            if let Some(slot) = try_take_slot(&slots, SLOTS) {
                break Some(slot);
            }
            if started_at.elapsed() >= DRIVE_DEADLINE {
                break None;
            }
            std::thread::sleep(POLL);
        };
        let Some(slot) = slot else {
            report.line(&format!(
                "skipped {}: no relaunch slot came free within {}s",
                expected.handle,
                DRIVE_DEADLINE.as_secs()
            ));
            left += 1;
            continue;
        };
        // the line is read again just before Enter: what runs is what was judged
        let now = zellij_client::cli_client::session_panes(&make_os_input, session)
            .unwrap_or_default()
            .into_iter()
            .find(|pane| pane.pane_info.id == pane_id && pane.pane_info.handle == expected.handle)
            .map(|pane| restored_state(&pane));
        if now.as_ref() != Some(&restored) {
            report.line(&format!(
                "skipped {}: the pane changed since the restore; left as it is",
                expected.handle
            ));
            left += 1;
            continue;
        }
        if let Err(e) = zellij_client::cli_client::write_to_terminal_pane(
            &make_os_input,
            session,
            pane_id,
            b"\r".to_vec(),
        ) {
            report.line(&format!("skipped {}: {}", expected.handle, e));
            left += 1;
            continue;
        }
        let mut what = text;
        if let Some(bypass) = bypass {
            what.push_str(&format!("; resumes in bypass: {}", bypass));
        }
        started.push(Started {
            _slot: slot,
            handle: expected.handle.clone(),
            at: Instant::now(),
            what,
        });
    }
    while !started.is_empty() {
        settle(session, &mut started, &mut report, &mut ran);
        if !started.is_empty() {
            std::thread::sleep(POLL);
        }
    }
    report.line(&format!(
        "{} relaunched, {} left as restored (origin: {})",
        ran, left, request.origin
    ));
}

/// `session restart --quit-agents`, before the teardown: save the session's shape and archive it,
/// then ask each running agent to exit and wait for it. Returns the snapshot to restore, which
/// still records every agent with its resume line.
pub(crate) fn quit_agents_keeping_shape(
    session: &str,
    snapshot_settings: &zellij_utils::session_snapshot::SnapshotSettings,
) -> Result<String, String> {
    use zellij_utils::session_snapshot::{
        archive_session_info, snapshots_for_session, ArchiveOutcome, SnapshotReason,
    };
    zellij_client::cli_client::save_session_now(&make_os_input, session)?;
    let id = match archive_session_info(session, SnapshotReason::Manual, snapshot_settings)? {
        ArchiveOutcome::Archived(snapshot) => snapshot.id,
        ArchiveOutcome::AlreadyArchived => snapshots_for_session(snapshot_settings, session)
            .last()
            .map(|snapshot| snapshot.id.clone())
            .ok_or_else(|| "the archive lists no snapshot".to_owned())?,
        ArchiveOutcome::Disabled => {
            return Err(
                "archiving is off (`session_snapshot_limit 0`), so the agents' resume \
                 lines could not be kept"
                    .to_owned(),
            )
        },
        ArchiveOutcome::NothingToArchive => {
            return Err("the session wrote no layout to archive".to_owned())
        },
    };
    println!("quit-agents: saved the session's shape as snapshot {}", id);
    let panes = zellij_client::cli_client::session_panes(&make_os_input, session)?;
    let mut asked = Vec::new();
    for pane in &panes {
        let info = &pane.pane_info;
        let Some(agent) = pane
            .agent
            .as_ref()
            .filter(|_| !info.exited && !info.is_held)
        else {
            continue;
        };
        let Some(quit) = harness_of_kind(&agent.kind).and_then(|h| h.quit_input) else {
            println!(
                "quit-agents: {} ({}) has no quit command; the teardown stops it",
                info.handle, agent.kind
            );
            continue;
        };
        let typed = zellij_client::cli_client::write_to_terminal_pane(
            &make_os_input,
            session,
            info.id,
            quit.as_bytes().to_vec(),
        );
        std::thread::sleep(Duration::from_millis(300));
        let entered = typed.and_then(|()| {
            zellij_client::cli_client::write_to_terminal_pane(
                &make_os_input,
                session,
                info.id,
                b"\r".to_vec(),
            )
        });
        match entered {
            Ok(()) => asked.push(info.handle.clone()),
            Err(e) => println!("quit-agents: {}: {}", info.handle, e),
        }
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let running: Vec<String> =
            zellij_client::cli_client::agents_before_teardown(&make_os_input, session)
                .unwrap_or_default()
                .into_iter()
                .map(|agent| agent.handle)
                .filter(|handle| asked.contains(handle))
                .collect();
        if running.is_empty() {
            println!("quit-agents: {} agent(s) exited", asked.len());
            break;
        }
        if Instant::now() >= deadline {
            println!(
                "quit-agents: still running after 30s, the teardown stops them: {}",
                running.join(", ")
            );
            break;
        }
        std::thread::sleep(POLL);
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zellij_utils::agent_detect::PaneAgent;
    use zellij_utils::data::PaneInfo;

    const ID: &str = "0b8c3c2e-5d3f-4a63-9a57-1f2e3d4c5b6a";
    const ID2: &str = "7d1e2f3a-4b5c-4d6e-8f70-112233445566";

    fn pane(handle: &str) -> PaneListEntry {
        PaneListEntry {
            pane_info: PaneInfo {
                handle: handle.to_owned(),
                ..Default::default()
            },
            tab_position: 0,
            tab_name: "t".to_owned(),
            last_agent: None,
            agent: None,
            command_state: None,
            last_command_exit_code: None,
            input_since_prompt: false,
            input_since_state: false,
            prefilled_command: None,
            queued_messages: 0,
            program_status: None,
        }
    }

    fn running(handle: &str, kind: &str, argv: &str) -> PaneListEntry {
        let mut pane = pane(handle);
        pane.pane_info.pane_command = Some(argv.to_owned());
        pane.agent = Some(PaneAgent {
            kind: kind.to_owned(),
            name: None,
            agent_id: Some(ID.to_owned()),
            source: "command".to_owned(),
            session_source: None,
        });
        pane
    }

    fn expected(handle: &str) -> ExpectedPane {
        ExpectedPane {
            handle: handle.to_owned(),
            kind: "claude".to_owned(),
            agent_id: None,
            headless: false,
        }
    }

    fn plan(restored: Restored, live: Option<&str>) -> Plan {
        let judge = |words: &[String]| {
            judge_resume_words(words, &|_| Some("/usr/bin/claude".to_owned()), &|_, _| {
                false
            })
        };
        let live = live.map(str::to_owned);
        plan_for(
            &expected("sunny-otter"),
            &restored,
            &judge,
            &|_, _| live.clone(),
            &|_| None,
            &HashSet::new(),
            &mut HashSet::new(),
        )
    }

    fn skipped(plan: Plan) -> String {
        match plan {
            Plan::Skip(why) => why,
            other => panic!("expected a skip, got {:?}", other),
        }
    }

    #[test]
    fn the_request_round_trips_and_is_taken_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("relaunch").join("s.json");
        let request = RelaunchRequest {
            session: "s".into(),
            written_at_s: 1000,
            origin: "restart".into(),
            panes: vec![ExpectedPane {
                agent_id: Some(ID.into()),
                headless: true,
                ..expected("sunny-otter")
            }],
        };
        write_request_at(&path, &request).unwrap();
        assert_eq!(
            take_request_at(&path, "s", 1010, REQUEST_TTL),
            Taken::Request(request)
        );
        assert!(!path.exists());
        assert_eq!(
            take_request_at(&path, "s", 1010, REQUEST_TTL),
            Taken::Nothing
        );
    }

    #[test]
    fn a_stale_request_or_another_sessions_is_not_acted_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let request = RelaunchRequest {
            session: "s".into(),
            written_at_s: 1000,
            origin: "upgrade".into(),
            panes: vec![],
        };
        write_request_at(&path, &request).unwrap();
        assert_eq!(
            take_request_at(&path, "s", 1000 + 3600, REQUEST_TTL),
            Taken::Stale(3600)
        );
        assert!(!path.exists());
        write_request_at(&path, &request).unwrap();
        assert_eq!(
            take_request_at(&path, "other", 1001, REQUEST_TTL),
            Taken::Unusable
        );
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(
            take_request_at(&path, "s", 1001, REQUEST_TTL),
            Taken::Unusable
        );
    }

    /// The relaunch acts only on a request a restart wrote: no file, as after a crash respawn's
    /// `up` or an attach, which never write one, is nothing to do.
    #[test]
    fn with_no_request_written_nothing_is_relaunched() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            take_request_at(&dir.path().join("s.json"), "s", 1, REQUEST_TTL),
            Taken::Nothing
        );
    }

    #[test]
    fn the_expected_panes_are_running_agents_pending_prefills_and_waiting_agent_panes() {
        let mut prefilled = pane("brave-fox");
        prefilled.prefilled_command = Some(format!("claude --resume {}", ID));
        let mut waiting = pane("quiet-owl");
        waiting.pane_info.is_held = true;
        waiting.pane_info.terminal_command = Some(format!("codex resume {}", ID));
        let mut exited = pane("old-elk");
        exited.pane_info.is_held = true;
        exited.pane_info.exited = true;
        exited.pane_info.terminal_command = Some(format!("codex resume {}", ID));
        let mut shell_prefill = pane("calm-bee");
        shell_prefill.prefilled_command = Some("make test".into());
        let panes = vec![
            running("sunny-otter", "claude", "claude --model opus"),
            running("lazy-cat", "claude", "claude -p summarise"),
            prefilled,
            waiting,
            exited,
            shell_prefill,
            pane("plain-dog"),
        ];
        let found = expected_panes(&panes);
        let handles: Vec<(&str, &str, bool)> = found
            .iter()
            .map(|p| (p.handle.as_str(), p.kind.as_str(), p.headless))
            .collect();
        assert_eq!(
            handles,
            vec![
                ("sunny-otter", "claude", false),
                ("lazy-cat", "claude", true),
                ("brave-fox", "claude", false),
                ("quiet-owl", "codex", false),
            ]
        );
    }

    #[test]
    fn both_restore_modes_run_a_trusted_line() {
        let line = format!("claude --resume {}", ID);
        for restored in [
            Restored::Prefilled(line.clone()),
            Restored::Waiting(line.clone()),
        ] {
            match plan(restored, None) {
                Plan::Run {
                    line: resume, text, ..
                } => {
                    assert_eq!(resume.session_id, ID);
                    assert_eq!(text, line);
                },
                other => panic!("expected a run, got {:?}", other),
            }
        }
    }

    #[test]
    fn a_held_pane_reads_as_waiting_and_a_prefill_as_prefilled() {
        let mut held = pane("a");
        held.pane_info.is_held = true;
        held.pane_info.terminal_command = Some("claude --resume x".into());
        assert_eq!(
            restored_state(&held),
            Restored::Waiting("claude --resume x".into())
        );
        let mut prefilled = pane("b");
        prefilled.prefilled_command = Some("claude --resume x".into());
        assert_eq!(
            restored_state(&prefilled),
            Restored::Prefilled("claude --resume x".into())
        );
        assert_eq!(restored_state(&pane("c")), Restored::Unsettled);
        assert_eq!(
            restored_state(&running("d", "claude", "claude")),
            Restored::Running
        );
    }

    #[test]
    fn a_recorded_path_that_is_not_command_v_stays_prefilled() {
        let why = skipped(plan(
            Restored::Prefilled(format!("/any/dir/claude --resume {}", ID)),
            None,
        ));
        assert!(
            why.contains("/any/dir/claude") && why.ends_with("left prefilled"),
            "{}",
            why
        );
    }

    #[test]
    fn the_picker_form_and_a_bad_id_stay_prefilled() {
        let why = skipped(plan(Restored::Prefilled("claude --resume".into()), None));
        assert!(why.contains("picker form"), "{}", why);
        let why = skipped(plan(Restored::Waiting("claude --resume abc".into()), None));
        assert!(
            why.contains("not a session id") && why.ends_with("waiting to run"),
            "{}",
            why
        );
    }

    #[test]
    fn a_live_id_is_not_resumed_a_second_time() {
        let why = skipped(plan(
            Restored::Prefilled(format!("claude --resume {}", ID)),
            Some("claude pid 4242"),
        ));
        assert!(why.contains("already live (claude pid 4242)"), "{}", why);
        // and two panes restored with one id: only the first runs
        let judge = |words: &[String]| judge_resume_words(words, &|_| None, &|_, _| false);
        let mut seen = HashSet::new();
        let line = Restored::Prefilled(format!("claude --resume {}", ID));
        let first = plan_for(
            &expected("a"),
            &line,
            &judge,
            &|_, _| None,
            &|_| None,
            &HashSet::new(),
            &mut seen,
        );
        let second = plan_for(
            &expected("b"),
            &line,
            &judge,
            &|_, _| None,
            &|_| None,
            &HashSet::new(),
            &mut seen,
        );
        assert!(matches!(first, Plan::Run { .. }));
        assert!(skipped(second).contains("another pane resumes"));
        let other = Restored::Prefilled(format!("claude --resume {}", ID2));
        let third = plan_for(
            &expected("c"),
            &other,
            &judge,
            &|_, _| None,
            &|_| None,
            &HashSet::new(),
            &mut seen,
        );
        assert!(matches!(third, Plan::Run { .. }));
    }

    #[test]
    fn a_headless_claude_is_never_relaunched() {
        let headless = ExpectedPane {
            headless: true,
            ..expected("lazy-cat")
        };
        let judge = |words: &[String]| judge_resume_words(words, &|_| None, &|_, _| false);
        let why = skipped(plan_for(
            &headless,
            &Restored::Prefilled(format!("claude --resume {}", ID)),
            &judge,
            &|_, _| None,
            &|_| None,
            &HashSet::new(),
            &mut HashSet::new(),
        ));
        assert!(why.contains("headless"), "{}", why);
    }

    /// Restored once, a `claude -p` pane holds a plain resume line. The id it was seen with
    /// headless is remembered, so the next restart still leaves it.
    #[test]
    fn a_headless_session_stays_skipped_after_a_restore() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("headless.json");
        remember_headless_ids_at(&path, &[ID.to_owned()], 1000);
        let known: HashSet<String> = read_headless_ids_at(&path, 2000).into_keys().collect();
        assert!(known.contains(ID));
        let judge = |words: &[String]| judge_resume_words(words, &|_| None, &|_, _| false);
        let restored = Restored::Prefilled(format!("claude --resume {}", ID));
        // the second restart's request no longer knows the pane ran headless
        let why = skipped(plan_for(
            &expected("lazy-cat"),
            &restored,
            &judge,
            &|_, _| None,
            &|_| None,
            &known,
            &mut HashSet::new(),
        ));
        assert!(why.contains("ran headless"), "{}", why);
        // a month later it is forgotten
        assert!(read_headless_ids_at(&path, 1000 + HEADLESS_TTL.as_secs() + 1).is_empty());
    }

    #[test]
    fn a_pane_that_never_settles_or_already_runs_is_left() {
        assert!(skipped(plan(Restored::Unsettled, None)).contains("did not come back"));
        assert!(skipped(plan(Restored::Running, None)).contains("already runs"));
    }

    #[test]
    fn a_live_claude_record_holds_its_id_only_while_its_process_runs() {
        let record = serde_json::json!({"pid": 4100, "sessionId": ID});
        assert_eq!(claude_record_holds(&record, ID, &|_| true), Some(4100));
        assert_eq!(claude_record_holds(&record, ID, &|_| false), None);
        assert_eq!(claude_record_holds(&record, ID2, &|_| true), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_machine_has_two_slots_and_a_dropped_one_comes_free() {
        let dir = tempfile::tempdir().unwrap();
        let first = try_take_slot(dir.path(), SLOTS).expect("a first slot");
        let second = try_take_slot(dir.path(), SLOTS).expect("a second slot");
        assert!(try_take_slot(dir.path(), SLOTS).is_none(), "a third slot");
        drop(first);
        let third = try_take_slot(dir.path(), SLOTS).expect("the freed slot");
        drop((second, third));
    }

    #[test]
    fn a_started_agent_reports_idle_or_a_prompt() {
        let mut agent = zellij_utils::agent_detect::agents_from_pane_list(vec![running(
            "a", "claude", "claude",
        )])
        .remove(0);
        assert_eq!(started_outcome(Some(&agent)), None);
        agent.program_status = Some(zellij_utils::data::PaneProgramStatus {
            state: "blocked".into(),
            ..Default::default()
        });
        assert_eq!(
            started_outcome(Some(&agent)),
            Some("resumed, waiting at a prompt")
        );
        agent.program_status.as_mut().unwrap().state = "idle".into();
        assert_eq!(started_outcome(Some(&agent)), Some("resumed, idle"));
        assert_eq!(started_outcome(None), None);
    }
}
