//! fork addition: the parts of `zellij action agent-restart` that decide rather than ask.
//!
//! The restart itself is a sequence of requests to the session (`cli_client`): paste, wait, paste
//! the exit, wait for the shell, type the new command. What each step decides from a `list-panes`
//! row is here, apart from the machine, and so is the marker that keeps the watchdog from
//! restarting the session while a pane is between two agents.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zellij_utils::agent_mail::{self, Decision, GuardFacts};
use zellij_utils::data::{PaneCommandState, PaneListEntry};
use zellij_utils::resurrect_command_hints::{args_for_session, command_line_for_prompt};

/// The exit status when the target was refused and nothing was typed.
pub const EXIT_REFUSED: i32 = 2;
/// The agent never became idle, or the expected file never came. It still runs.
pub const EXIT_NOT_IDLE: i32 = 4;
/// The exit command went in and the agent did not exit.
pub const EXIT_DID_NOT_EXIT: i32 = 5;
/// The agent exited and the new one did not start.
pub const EXIT_RELAUNCH_FAILED: i32 = 6;

/// The name the runner's floating pane carries.
pub const RUNNER_PANE_NAME: &str = "agent-restart";

/// Which agent comes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A new session of the same harness.
    Fresh,
    /// The same session, by the harness's resume form.
    Resume,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Fresh => "fresh",
            Mode::Resume => "resume",
        }
    }

    pub fn flag(self) -> &'static str {
        match self {
            Mode::Fresh => "--fresh",
            Mode::Resume => "--resume",
        }
    }
}

/// The command a harness exits on, typed at its prompt: the harness table's `quit_input`, the
/// same one `session restart --quit-agents` types. `None` for a harness whose exit this build does
/// not know: it is refused rather than guessed at.
pub fn exit_command(kind: &str) -> Option<&'static str> {
    zellij_utils::agent_detect::harness_of_kind(kind).and_then(|harness| harness.quit_input)
}

/// The arguments that start `kind` with `seed` as its first prompt, interactive.
pub fn seed_args(kind: &str, seed: &str) -> Option<Vec<String>> {
    match kind {
        "claude" | "codex" | "pi" => Some(vec![seed.to_owned()]),
        "opencode" => Some(vec!["--prompt".to_owned(), seed.to_owned()]),
        "agy" => Some(vec!["-i".to_owned(), seed.to_owned()]),
        _ => None,
    }
}

/// The program the pane ran its agent with: the first word of its live command when that word is
/// the same harness, else the harness's own name.
pub fn program_of(pane_command: Option<&str>, kind: &str) -> String {
    pane_command
        .and_then(|command| command.split_whitespace().next())
        .filter(|word| {
            zellij_utils::agent_detect::harness_for_command(word)
                .is_some_and(|harness| harness.kind == kind)
        })
        .unwrap_or(kind)
        .to_owned()
}

/// The command line typed into the shell once the old agent is gone.
///
/// `launch` is typed as given; the session or seed words go after it, quoted for a POSIX shell.
/// Without it the line starts with `program`, alone: no flag of the old command is carried over.
pub fn launch_line(
    mode: Mode,
    kind: &str,
    program: &str,
    launch: Option<&str>,
    agent_id: Option<&str>,
    seed: Option<&str>,
) -> Result<String, String> {
    let args = match (mode, seed) {
        (Mode::Resume, _) => {
            let id = agent_id.ok_or_else(|| {
                format!(
                    "no {} session id is known for this pane, so there is nothing to resume. \
                     Use --fresh, or wait until the agent reports one.",
                    kind
                )
            })?;
            args_for_session(program, id)
                .ok_or_else(|| format!("this build knows no resume form for {}.", kind))?
        },
        (Mode::Fresh, Some(seed)) if !seed.trim().is_empty() => seed_args(kind, seed)
            .ok_or_else(|| format!("this build knows no first-prompt form for {}.", kind))?,
        (Mode::Fresh, _) => Vec::new(),
    };
    let launch = launch.map(str::trim).filter(|launch| !launch.is_empty());
    Ok(match (launch, args.split_first()) {
        (Some(launch), None) => launch.to_owned(),
        (Some(launch), Some((first, rest))) => {
            format!("{} {}", launch, command_line_for_prompt(first, rest))
        },
        (None, _) => command_line_for_prompt(program, &args),
    })
}

/// Whether the caller is the agent in the target pane: its own `ZELLIJ_PANE_ID` and session.
pub fn is_own_pane(
    target_terminal_id: u32,
    session: &str,
    pane_env: Option<&str>,
    session_env: Option<&str>,
) -> bool {
    session_env == Some(session)
        && pane_env
            .map(|pane| pane.trim().trim_start_matches("terminal_"))
            .and_then(|pane| pane.parse::<u32>().ok())
            == Some(target_terminal_id)
}

/// What one restart was asked to do, as the runner pane is told it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub mode: Mode,
    pub before: Option<String>,
    pub expect_file: Option<PathBuf>,
    pub seed: Option<String>,
    pub launch: Option<String>,
    pub timeout: String,
    pub json: bool,
}

/// The argv the floating runner pane runs, after the binary: the same restart, without
/// `--detach`, aimed at the pane by its id, which the session cannot hand to another pane.
///
/// Every value is glued to its flag (`--seed=...`): a value given as a word of its own that starts
/// with a dash is a clap usage error, and the runner's pane would close on it before it logged a
/// word.
pub fn runner_args(session: &str, terminal_id: u32, request: &Request) -> Vec<String> {
    let mut args = vec![
        format!("--session={}", session),
        "action".to_owned(),
        "agent-restart".to_owned(),
        format!("--pane=terminal_{}", terminal_id),
        request.mode.flag().to_owned(),
        "--runner".to_owned(),
        format!("--timeout={}", request.timeout),
    ];
    let values = [
        ("--before", request.before.clone()),
        (
            "--expect-file",
            request
                .expect_file
                .as_ref()
                .map(|path| path.display().to_string()),
        ),
        ("--seed", request.seed.clone()),
        ("--launch", request.launch.clone()),
    ];
    for (flag, value) in values {
        if let Some(value) = value {
            args.push(format!("{}={}", flag, value));
        }
    }
    if request.json {
        args.push("--json".to_owned());
    }
    args
}

/// The pane a runner was aimed at, read back from its own `--pane terminal_<id>`.
pub fn runner_target(target: &str) -> Option<u32> {
    target.strip_prefix("terminal_")?.parse().ok()
}

/// Why a pane cannot be restarted at all, read before anything is typed into it.
pub fn refusal(row: &PaneListEntry) -> Option<String> {
    let Some(agent) = row.agent.as_ref() else {
        return Some("it is not running a coding agent (`list-agents` does not list it).".into());
    };
    if exit_command(&agent.kind).is_none() {
        return Some(format!(
            "this build does not know how {} exits, so it is not told to.",
            agent.kind
        ));
    }
    if row.pane_info.terminal_command.is_some() {
        return Some(
            "the agent is the pane's own command, so the pane would close or hold when it \
             exits. Restart an agent that runs in a shell."
                .into(),
        );
    }
    if row.command_state_from_markers().is_none() {
        return Some(
            "its shell writes no OSC 133 prompt markers, so the exit and the shell's return \
             cannot be seen. A shell integration script that marks the prompt adds them."
                .into(),
        );
    }
    None
}

/// The guard's answer for typing into the agent in `row`, by what a `list-panes` row says.
///
/// The session's own guard also knows the agent's hooks and how long since the last key; a row
/// carries neither. Input typed since the agent's last report stands in for both: it holds as a
/// draft. `waited_ms` is how long this restart has waited, for an agent that has not reported yet.
///
/// Background work still running under an ended turn (`state_working`) holds as well, as it holds
/// a teardown: it would die with the agent at the exit.
pub fn may_type(row: &PaneListEntry, waited_ms: u64) -> Decision {
    let state = row
        .program_status
        .as_ref()
        .map(|status| status.state.as_str());
    if row
        .program_status
        .as_ref()
        .is_some_and(|status| status.working > 0)
        && matches!(state, Some("idle" | "done" | "error"))
    {
        return Decision::Hold(agent_mail::Reason::Working);
    }
    agent_mail::guard(&GuardFacts {
        agent_kind: row.agent.as_ref().map(|agent| agent.kind.as_str()),
        state,
        agent_age_ms: Some(waited_ms),
        reported_before: false,
        draft_pending: row.input_since_state,
        since_input_ms: None,
        quiet_ms: 0,
        startup_ms: agent_mail::STARTUP_MS,
        harness_free: None,
        turn_ended: None,
    })
}

/// Whether the agent took up what was typed at `typed_at_ms` and finished: it reported since then,
/// and the guard would type into it again.
pub fn turn_over_since(row: &PaneListEntry, typed_at_ms: u64, waited_ms: u64) -> bool {
    row.program_status
        .as_ref()
        .is_some_and(|status| status.at > typed_at_ms)
        && may_type(row, waited_ms) == Decision::Deliver
}

/// Whether the agent is gone from the pane and its shell waits at a fresh prompt.
pub fn back_at_shell(row: &PaneListEntry) -> bool {
    row.agent.is_none()
        && !row.pane_info.exited
        && !row.pane_info.is_held
        && row.command_state_from_markers() == Some(PaneCommandState::Prompt)
        && !row.input_since_prompt
        && row.prefilled_command.is_none()
}

/// Whether `path` was written at or after `since`.
pub fn written_since(path: &Path, since: SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .is_ok_and(|modified| modified >= since)
}

/// `text` as one bracketed paste, its control characters dropped so nothing ends it early.
pub fn as_paste(text: &str) -> String {
    let text = agent_mail::sanitize(text).replace('\n', "\r");
    format!("\x1b[200~{}\x1b[201~", text)
}

/// Where a session's restart markers and runner logs live.
pub fn restart_dir(session: &str) -> PathBuf {
    zellij_utils::consts::ZELLIJ_STATE_DIR
        .join("agent-restart")
        .join(session)
}

/// The marker of one pane: it holds the second it expires at.
pub fn marker_path(dir: &Path, terminal_id: u32) -> PathBuf {
    dir.join(format!("terminal_{}.busy", terminal_id))
}

/// The runner's log of one pane's last restart.
pub fn log_path(dir: &Path, terminal_id: u32) -> PathBuf {
    dir.join(format!("terminal_{}.log", terminal_id))
}

/// How long a marker lasts: each of the four waits may take the whole timeout, and a minute more
/// covers the pastes and the new agent's first report. A runner that dies leaves a marker that
/// still expires.
pub fn marker_ttl(timeout: Duration) -> Duration {
    timeout * 4 + Duration::from_secs(60)
}

pub fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The marker for one pane, removed when dropped: on every way out of a restart.
pub struct Marker {
    path: PathBuf,
}

impl Marker {
    pub fn write(dir: &Path, terminal_id: u32, ttl: Duration, now_s: u64) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = marker_path(dir, terminal_id);
        // written aside and renamed in: a reader that met a half-written marker would remove it
        let partial = path.with_extension("busy.partial");
        std::fs::write(&partial, format!("{}\n", now_s + ttl.as_secs()))?;
        std::fs::rename(&partial, &path)?;
        Ok(Marker { path })
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The panes of the session in `dir` that a restart holds now. An expired or unreadable marker is
/// removed and not counted.
pub fn live_markers_in(dir: &Path, now_s: u64) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut panes: Vec<u32> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let id = path
                .file_name()?
                .to_str()?
                .strip_prefix("terminal_")?
                .strip_suffix(".busy")?
                .parse::<u32>()
                .ok()?;
            let expires = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| text.trim().parse::<u64>().ok());
            match expires {
                Some(expires) if expires > now_s => Some(id),
                _ => {
                    let _ = std::fs::remove_file(&path);
                    None
                },
            }
        })
        .collect();
    panes.sort_unstable();
    panes
}

/// The panes of `session` that a restart holds now: the watchdog counts each one as a working
/// agent, because the pane has none between the exit and the new start.
pub fn live_markers(session: &str) -> Vec<u32> {
    live_markers_in(&restart_dir(session), now_s())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zellij_utils::agent_detect::PaneAgent;
    use zellij_utils::data::{PaneInfo, PaneProgramStatus};

    fn row(agent: Option<&str>, state: Option<(&str, u64)>) -> PaneListEntry {
        PaneListEntry {
            pane_info: PaneInfo {
                id: 3,
                handle: "sunny-otter".to_owned(),
                ..Default::default()
            },
            tab_position: 0,
            tab_name: "work".to_owned(),
            last_agent: None,
            agent: agent.map(|kind| PaneAgent {
                kind: kind.to_owned(),
                name: None,
                agent_id: Some("abc-123".to_owned()),
                source: "command".to_owned(),
                session_source: None,
            }),
            command_state: Some(PaneCommandState::Running),
            last_command_exit_code: None,
            program_status: state.map(|(state, at)| PaneProgramStatus {
                state: state.to_owned(),
                at,
                ..Default::default()
            }),
            input_since_prompt: true,
            input_since_state: false,
            prefilled_command: None,
            queued_messages: 0,
        }
    }

    #[test]
    fn fresh_starts_the_program_alone_and_resume_names_the_session() {
        assert_eq!(
            launch_line(Mode::Fresh, "claude", "claude", None, Some("abc"), None).unwrap(),
            "claude"
        );
        assert_eq!(
            launch_line(
                Mode::Fresh,
                "claude",
                "/opt/bin/claude",
                None,
                Some("abc"),
                Some("Read NOTES.md, then go on.")
            )
            .unwrap(),
            "/opt/bin/claude 'Read NOTES.md, then go on.'"
        );
        assert_eq!(
            launch_line(Mode::Resume, "claude", "claude", None, Some("abc-1"), None).unwrap(),
            "claude --resume abc-1"
        );
        assert_eq!(
            launch_line(Mode::Resume, "codex", "codex", None, Some("t1"), None).unwrap(),
            "codex resume t1"
        );
        assert_eq!(
            launch_line(Mode::Fresh, "opencode", "opencode", None, None, Some("go")).unwrap(),
            "opencode --prompt go"
        );
        // a resume needs the id; a fresh start does not
        assert!(launch_line(Mode::Resume, "claude", "claude", None, None, None).is_err());
        assert!(launch_line(Mode::Fresh, "claude", "claude", None, None, None).is_ok());
    }

    #[test]
    fn launch_is_typed_as_given_with_the_session_words_after_it() {
        assert_eq!(
            launch_line(
                Mode::Resume,
                "claude",
                "claude",
                Some("claude --model opus"),
                Some("abc"),
                None
            )
            .unwrap(),
            "claude --model opus --resume abc"
        );
        assert_eq!(
            launch_line(
                Mode::Fresh,
                "claude",
                "claude",
                Some("claude --model opus"),
                None,
                Some("it's yours")
            )
            .unwrap(),
            "claude --model opus 'it'\\''s yours'"
        );
        assert_eq!(
            launch_line(Mode::Fresh, "claude", "claude", Some("  "), None, None).unwrap(),
            "claude"
        );
    }

    #[test]
    fn the_program_is_the_live_one_only_when_it_is_the_same_harness() {
        assert_eq!(
            program_of(
                Some("/opt/bin/claude --dangerously-skip-permissions"),
                "claude"
            ),
            "/opt/bin/claude"
        );
        assert_eq!(program_of(Some("node /x/cli.js"), "claude"), "claude");
        assert_eq!(program_of(None, "codex"), "codex");
    }

    #[test]
    fn an_exit_this_build_does_not_know_is_refused() {
        assert_eq!(exit_command("claude"), Some("/exit"));
        assert_eq!(exit_command("codex"), Some("/quit"));
        assert_eq!(exit_command("opencode"), Some("/exit"));
        assert_eq!(exit_command("pi"), Some("/quit"));
        assert_eq!(exit_command("agy"), Some("/exit"));
        assert_eq!(exit_command("quill"), None);
        let quill = row(Some("quill"), Some(("idle", 1)));
        assert!(refusal(&quill).unwrap().contains("quill exits"));
        assert!(refusal(&row(None, None)).unwrap().contains("not running"));
        let mut command_pane = row(Some("claude"), Some(("idle", 1)));
        command_pane.pane_info.terminal_command = Some("claude".to_owned());
        assert!(refusal(&command_pane).unwrap().contains("own command"));
        let mut unmarked = row(Some("claude"), Some(("idle", 1)));
        unmarked.command_state = None;
        assert!(refusal(&unmarked).unwrap().contains("OSC 133"));
        assert_eq!(refusal(&row(Some("claude"), Some(("idle", 1)))), None);
    }

    #[test]
    fn the_agents_own_pane_runs_the_restart_elsewhere() {
        assert!(is_own_pane(3, "work", Some("3"), Some("work")));
        assert!(is_own_pane(3, "work", Some("terminal_3"), Some("work")));
        assert!(!is_own_pane(3, "work", Some("4"), Some("work")));
        assert!(!is_own_pane(3, "work", Some("3"), Some("other")));
        assert!(!is_own_pane(3, "work", None, None));
    }

    #[test]
    #[cfg(unix)]
    fn the_agents_own_pane_is_recognised_after_a_rename() {
        use zellij_utils::sessions::{own_session_name_from, pane_session_in};
        // "work" was renamed "renamed": the pane's id names the new session, its
        // ZELLIJ_SESSION_NAME still says "work", and the call is routed to "renamed"
        let dir = tempfile::tempdir().unwrap();
        let _server = zellij_utils::consts::ipc_bind(&dir.path().join("a1")).unwrap();
        let session = pane_session_in(
            dir.path(),
            "a1".to_owned(),
            Some("work".to_owned()),
            |id| (id == "a1").then(|| "renamed".to_owned()),
            |name| (name == "renamed").then(|| "a1".to_owned()),
        );
        let own = own_session_name_from(session, Some("work".to_owned()));
        assert!(is_own_pane(3, "renamed", Some("3"), own.as_deref()));
    }

    #[test]
    fn the_runner_gets_the_same_restart_without_detach() {
        let request = Request {
            mode: Mode::Fresh,
            before: Some("write a hand-off".to_owned()),
            expect_file: Some(PathBuf::from("/x/handoff.md")),
            seed: Some("Read /x/handoff.md".to_owned()),
            launch: None,
            timeout: "5m".to_owned(),
            json: true,
        };
        let args = runner_args("work", 3, &request);
        assert_eq!(
            args,
            [
                "--session=work",
                "action",
                "agent-restart",
                "--pane=terminal_3",
                "--fresh",
                "--runner",
                "--timeout=5m",
                "--before=write a hand-off",
                "--expect-file=/x/handoff.md",
                "--seed=Read /x/handoff.md",
                "--json"
            ]
        );
        assert!(!args.iter().any(|arg| arg == "--detach"));
        let resume = runner_args(
            "work",
            7,
            &Request {
                mode: Mode::Resume,
                before: None,
                expect_file: None,
                seed: None,
                launch: None,
                timeout: "10m".to_owned(),
                json: false,
            },
        );
        assert!(resume.contains(&"--resume".to_owned()));
        assert!(!resume.contains(&"--fresh".to_owned()));
    }

    #[test]
    fn the_runner_argv_parses_whatever_the_text_starts_with() {
        use clap::Parser;
        let request = Request {
            mode: Mode::Fresh,
            before: Some("--- write a hand-off".to_owned()),
            expect_file: None,
            seed: Some("- continue the list".to_owned()),
            launch: Some("claude --model opus".to_owned()),
            timeout: "5m".to_owned(),
            json: false,
        };
        let argv: Vec<String> = std::iter::once("zellij".to_owned())
            .chain(runner_args("work", 3, &request))
            .collect();
        // clap's derive for the whole CLI overflows the default test-thread stack in a debug build
        let parsed = zellij_utils::cli::on_big_stack(move || {
            zellij_utils::cli::CliArgs::try_parse_from(argv).expect("the runner's argv")
        });
        assert_eq!(parsed.session.as_deref(), Some("work"));
        let Some(zellij_utils::cli::Command::Action { action, .. }) = parsed.command else {
            panic!("not an action");
        };
        let zellij_utils::cli::CliAction::AgentRestart {
            pane,
            fresh,
            before,
            seed,
            launch,
            runner,
            detach,
            ..
        } = *action
        else {
            panic!("not an agent-restart");
        };
        assert_eq!(pane, "terminal_3");
        assert!(fresh && runner && !detach);
        assert_eq!(before.as_deref(), Some("--- write a hand-off"));
        assert_eq!(seed.as_deref(), Some("- continue the list"));
        assert_eq!(launch.as_deref(), Some("claude --model opus"));
        assert_eq!(runner_target(&pane), Some(3));
        assert_eq!(runner_target("sunny-otter"), None);
    }

    #[test]
    fn the_guard_types_only_into_an_idle_agent_with_nothing_typed() {
        assert_eq!(
            may_type(&row(Some("claude"), Some(("idle", 5))), 0),
            Decision::Deliver
        );
        assert_eq!(
            may_type(&row(Some("claude"), Some(("done", 5))), 0),
            Decision::Deliver
        );
        assert!(matches!(
            may_type(&row(Some("claude"), Some(("working", 5))), 0),
            Decision::Hold(_)
        ));
        assert!(matches!(
            may_type(&row(Some("claude"), Some(("blocked", 5))), 0),
            Decision::Hold(_)
        ));
        // a turn that ended with background work still running: the exit would end that work
        let mut background = row(Some("claude"), Some(("done", 5)));
        background.program_status.as_mut().unwrap().working = 2;
        assert!(matches!(may_type(&background, 0), Decision::Hold(_)));
        let mut draft = row(Some("claude"), Some(("idle", 5)));
        draft.input_since_state = true;
        assert!(matches!(may_type(&draft, 0), Decision::Hold(_)));
        // no state: held while it may still be starting, then refused
        assert!(matches!(
            may_type(&row(Some("claude"), None), 1_000),
            Decision::Hold(_)
        ));
        assert!(matches!(
            may_type(&row(Some("claude"), None), agent_mail::STARTUP_MS + 1),
            Decision::Refuse(_)
        ));
    }

    #[test]
    fn a_turn_is_over_only_once_the_agent_reported_after_the_paste() {
        // still the report from before the paste: not taken up yet
        assert!(!turn_over_since(
            &row(Some("claude"), Some(("idle", 100))),
            100,
            0
        ));
        assert!(!turn_over_since(
            &row(Some("claude"), Some(("working", 200))),
            100,
            0
        ));
        assert!(turn_over_since(
            &row(Some("claude"), Some(("done", 200))),
            100,
            0
        ));
    }

    #[test]
    fn the_shell_is_back_only_at_a_fresh_prompt() {
        let mut shell = row(None, None);
        shell.command_state = Some(PaneCommandState::Prompt);
        shell.input_since_prompt = false;
        assert!(back_at_shell(&shell));
        // the prompt from before `/exit` was typed
        shell.input_since_prompt = true;
        assert!(!back_at_shell(&shell));
        shell.input_since_prompt = false;
        let mut still_agent = shell.clone();
        still_agent.agent = row(Some("claude"), None).agent;
        assert!(!back_at_shell(&still_agent));
        let mut running = shell.clone();
        running.command_state = Some(PaneCommandState::Running);
        assert!(!back_at_shell(&running));
    }

    #[test]
    fn a_paste_cannot_be_ended_early_by_its_text() {
        assert_eq!(as_paste("/exit"), "\x1b[200~/exit\x1b[201~");
        assert_eq!(as_paste("a\x1b[201~b"), "\x1b[200~a[201~b\x1b[201~");
    }

    #[test]
    fn a_marker_counts_until_it_expires_and_goes_when_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("work");
        let marker = Marker::write(&dir, 3, Duration::from_secs(100), 1_000).unwrap();
        assert_eq!(live_markers_in(&dir, 1_050), vec![3]);
        // expired: not counted, and removed
        assert_eq!(live_markers_in(&dir, 1_100), Vec::<u32>::new());
        assert!(!marker_path(&dir, 3).exists());
        drop(marker);
        let marker = Marker::write(&dir, 4, Duration::from_secs(100), now_s()).unwrap();
        assert_eq!(live_markers_in(&dir, now_s()), vec![4]);
        drop(marker);
        assert_eq!(live_markers_in(&dir, now_s()), Vec::<u32>::new());
        // a stray file and a log are not markers
        std::fs::write(dir.join("terminal_9.log"), "x").unwrap();
        std::fs::write(dir.join("terminal_8.busy"), "not a number").unwrap();
        assert_eq!(live_markers_in(&dir, now_s()), Vec::<u32>::new());
        assert!(live_markers_in(&dir.join("absent"), now_s()).is_empty());
    }

    #[test]
    fn the_marker_outlives_every_wait() {
        assert!(marker_ttl(Duration::from_secs(600)) > Duration::from_secs(4 * 600));
    }
}
