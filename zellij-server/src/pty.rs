use crate::background_jobs::write_session_state_to_disk;
use crate::background_jobs::BackgroundJob;
use crate::global_async_runtime::get_tokio_runtime as async_runtime;
use crate::os_input_output::{env_value, AsyncReader, NullAsyncReader, PaneEnv};
use crate::route::NotificationEnd;
use crate::session_suggestions::{ContextTrigger, SessionSuggestionsJob};
use crate::terminal_bytes::TerminalBytes;
use crate::{
    panes::PaneId,
    plugins::{DumpSessionLayoutResponse, PluginId, PluginInstruction},
    resurrect_hints::{claude_sessions_dir, open_files_of, process_env, LiveSession, ProcessTree},
    screen::{ScreenInstruction, TabOverrideResult},
    session_layout_metadata::SessionLayoutMetadata,
    thread_bus::{Bus, ThreadSenders},
    ClientId, ServerInstruction,
};
use std::sync::Arc;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};
use tokio::task::JoinHandle;
use zellij_utils::agent_detect::{self, AgentHarness};
use zellij_utils::{
    data::{
        CommandOrPlugin, Event, FloatingPaneCoordinates, GetPaneCwdResponse, GetPanePidResponse,
        GetPaneRunningCommandResponse, NewPanePlacement, OriginatingPlugin, SessionInfo,
    },
    errors::prelude::*,
    errors::{ContextType, PtyContext},
    input::{
        actions::ResurrectCommand,
        command::{OpenFilePayload, RunCommand, RunCommandAction, TerminalAction},
        layout::{
            FloatingPaneLayout, Layout, Run, RunPluginOrAlias, SwapFloatingLayout, SwapTiledLayout,
            TabLayoutInfo, TiledPaneLayout,
        },
    },
    pane_size::Size,
    resurrect_command_hints::{
        builtin_resume_args, command_line_for_prompt, is_resurrectable_agent,
        ResurrectCommandHints, ResurrectCommands,
    },
    session_events::CliEvent,
    session_serialization,
};

pub type VteBytes = Vec<u8>;
pub type TabIndex = u32;

const ORIGIN_PANE_ID_ENV_VAR: &str = "ZELLIJ_ORIGIN_PANE_ID";
const PANE_ID_ENV_VAR: &str = "ZELLIJ_PANE_ID";

fn pane_env_with_origin(pane_env: &PaneEnv, origin_pane_id: Option<PaneId>) -> PaneEnv {
    let mut pane_env = pane_env.clone();
    pane_env.insert(
        ORIGIN_PANE_ID_ENV_VAR.to_owned(),
        origin_pane_id.map(|id| id.to_string()),
    );
    pane_env
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClientTabIndexOrPaneId {
    ClientId(ClientId),
    ClientIdNoFocus(ClientId),
    TabIndex(usize),
    TabIndexNoFocus(usize),
    PaneId(PaneId),
}

/// Instructions related to PTYs (pseudoterminals).
#[derive(Clone, Debug)]
pub enum PtyInstruction {
    SpawnTerminal(
        Option<TerminalAction>,
        Option<String>,
        NewPanePlacement,
        bool, // start suppressed
        ClientTabIndexOrPaneId,
        Option<NotificationEnd>, // completion signal
        bool,                    // set_blocking
        Option<PaneId>,
    ), // bool (if Some) is
    // should_float, String is an optional pane name
    /// fork addition: `reopen-pane`'s shell, in the closed pane's directory, with the line to
    /// type at its prompt and the handle it takes back. Both are handed to the screen before the
    /// pane is, so neither can arrive after the pane is reported or its shell is reading.
    SpawnReopenedTerminal {
        default_shell: Option<TerminalAction>,
        cwd: Option<PathBuf>,
        placement: NewPanePlacement,
        client_or_tab_index: ClientTabIndexOrPaneId,
        completion_tx: Option<NotificationEnd>,
        prefill: Option<String>,
        handle: String,
    },
    OpenInPlaceEditor(
        PathBuf,
        Option<usize>,
        ClientTabIndexOrPaneId,
        Option<NotificationEnd>,
    ), // Option<usize> is the optional line number
    UpdateActivePane(Option<PaneId>, ClientId),
    PromptReturned(u32),
    GoToTab(TabIndex, ClientId),
    NewTab(
        Option<PathBuf>,
        Option<TerminalAction>,
        Option<TiledPaneLayout>,
        Vec<FloatingPaneLayout>,
        usize,                               // tab_index
        HashMap<RunPluginOrAlias, Vec<u32>>, // plugin_ids
        Option<Vec<CommandOrPlugin>>,        // initial_panes
        bool,                                // block_on_first_terminal
        bool,                                // should change focus to new tab
        (ClientId, bool),                    // bool -> is_web_client
        Option<NotificationEnd>,             // completion signal
    ), // the String is the tab name
    OverrideLayout(
        Option<PathBuf>,                                           // CWD
        Option<TerminalAction>,                                    // Default Shell
        Vec<(TabLayoutInfo, HashMap<RunPluginOrAlias, Vec<u32>>)>, // (layout, plugin_ids) per tab
        bool,                                                      // retain_existing_terminal_panes
        bool,                                                      // retain_existing_plugin_panes
        ClientId,
        Option<NotificationEnd>,
    ),
    ClosePane(PaneId, Option<NotificationEnd>),
    ClosePaneThatWasNotCreated(PaneId, Option<NotificationEnd>),
    /// The child of a held pane was reaped, but the pane itself stays.
    ChildProcessExited(u32), // u32 - terminal id
    CloseTab(Vec<PaneId>),
    ReRunCommandInPane(PaneId, RunCommand, Option<NotificationEnd>),
    DropToShellInPane {
        pane_id: PaneId,
        shell: Option<PathBuf>,
        working_dir: Option<PathBuf>,
        completion_tx: Option<NotificationEnd>,
    },
    SpawnInPlaceTerminal(
        Option<TerminalAction>,
        Option<String>,
        bool, // close replaced pane
        ClientTabIndexOrPaneId,
        Option<NotificationEnd>, // completion signal
        Option<PaneId>,
    ), // String is an optional pane name
    DumpLayout(SessionLayoutMetadata, ClientId, Option<NotificationEnd>),
    DumpLayoutToPlugin {
        session_layout_metadata: SessionLayoutMetadata,
        plugin_id: PluginId,
        response_channel: crossbeam::channel::Sender<DumpSessionLayoutResponse>,
    },
    LogLayoutToHd(SessionLayoutMetadata),
    SaveSessionToDisk {
        session_name: String,
        session_info: SessionInfo,
        session_layout_metadata: SessionLayoutMetadata,
        completion_tx: Option<NotificationEnd>,
    },
    FillPluginCwd(
        Option<bool>,   // should float
        bool,           // should be opened in place
        bool,           // close_replaced_pane
        Option<String>, // pane title
        RunPluginOrAlias,
        usize,          // tab index
        Option<PaneId>, // pane id to replace if this is to be opened "in-place"
        ClientId,
        Size,
        bool,            // skip cache
        Option<PathBuf>, // if Some, will not fill cwd but just forward the message
        Option<bool>,    // should focus plugin
        Option<FloatingPaneCoordinates>,
        Option<NotificationEnd>,
    ),
    ListClientsMetadata(
        SessionLayoutMetadata,
        ClientId,
        bool,
        Option<NotificationEnd>,
    ),
    Reconfigure {
        client_id: ClientId,
        default_editor: Option<PathBuf>,
        post_command_discovery_hook: Option<String>,
        pane_env: PaneEnv,
        resurrect_command_hints: Option<ResurrectCommandHints>,
        resurrect_commands: Option<ResurrectCommands>,
        detect_agents: Option<bool>,
        pane_frame_agent_name: Option<bool>,
    },
    ListClientsToPlugin(SessionLayoutMetadata, PluginId, ClientId),
    ReportPluginCwd(PluginId, PathBuf),
    SendSigintToPaneId(PaneId),
    SendSigkillToPaneId(PaneId),
    GetPanePid {
        pane_id: PaneId,
        response_channel: crossbeam::channel::Sender<GetPanePidResponse>,
    },
    GetPaneRunningCommand {
        pane_id: PaneId,
        response_channel: crossbeam::channel::Sender<GetPaneRunningCommandResponse>,
    },
    GetPaneCwd {
        pane_id: PaneId,
        response_channel: crossbeam::channel::Sender<GetPaneCwdResponse>,
    },
    UpdateAndReportCwds,
    NotifyCwdFromOsc7(u32, PathBuf),
    RunInBackground {
        command: RunCommandAction,
        client_id: ClientId,
        origin_pane_id: Option<PaneId>,
        completion_tx: Option<NotificationEnd>,
    },
    SetResurrectCommand {
        terminal_id: u32,
        resurrect: Option<ResurrectCommand>,
        completion_tx: Option<NotificationEnd>,
    },
    /// An agent in this terminal reported its own session with `OSC 1337
    /// SetUserVar=agent_session=`. An empty id clears it.
    AgentSessionFromOsc(u32, String),
    Exit,
}

impl From<&PtyInstruction> for PtyContext {
    fn from(pty_instruction: &PtyInstruction) -> Self {
        match *pty_instruction {
            PtyInstruction::SpawnTerminal(..) => PtyContext::SpawnTerminal,
            PtyInstruction::SpawnReopenedTerminal { .. } => PtyContext::SpawnReopenedTerminal,
            PtyInstruction::OpenInPlaceEditor(..) => PtyContext::OpenInPlaceEditor,
            PtyInstruction::UpdateActivePane(..) => PtyContext::UpdateActivePane,
            PtyInstruction::GoToTab(..) => PtyContext::GoToTab,
            PtyInstruction::ClosePane(..) => PtyContext::ClosePane,
            PtyInstruction::ClosePaneThatWasNotCreated(..) => {
                PtyContext::ClosePaneThatWasNotCreated
            },
            PtyInstruction::ChildProcessExited(..) => PtyContext::ChildProcessExited,
            PtyInstruction::CloseTab(_) => PtyContext::CloseTab,
            PtyInstruction::NewTab(..) => PtyContext::NewTab,
            PtyInstruction::OverrideLayout(..) => PtyContext::OverrideLayout,
            PtyInstruction::ReRunCommandInPane(..) => PtyContext::ReRunCommandInPane,
            PtyInstruction::DropToShellInPane { .. } => PtyContext::DropToShellInPane,
            PtyInstruction::SpawnInPlaceTerminal(..) => PtyContext::SpawnInPlaceTerminal,
            PtyInstruction::DumpLayout(..) => PtyContext::DumpLayout,
            PtyInstruction::DumpLayoutToPlugin { .. } => PtyContext::DumpLayoutToPlugin,
            PtyInstruction::LogLayoutToHd(..) => PtyContext::LogLayoutToHd,
            PtyInstruction::SaveSessionToDisk { .. } => PtyContext::SaveSessionToDisk,
            PtyInstruction::FillPluginCwd(..) => PtyContext::FillPluginCwd,
            PtyInstruction::ListClientsMetadata(..) => PtyContext::ListClientsMetadata,
            PtyInstruction::Reconfigure { .. } => PtyContext::Reconfigure,
            PtyInstruction::ListClientsToPlugin(..) => PtyContext::ListClientsToPlugin,
            PtyInstruction::ReportPluginCwd(..) => PtyContext::ReportPluginCwd,
            PtyInstruction::SendSigintToPaneId(..) => PtyContext::SendSigintToPaneId,
            PtyInstruction::SendSigkillToPaneId(..) => PtyContext::SendSigkillToPaneId,
            PtyInstruction::GetPanePid { .. } => PtyContext::GetPanePid,
            PtyInstruction::GetPaneRunningCommand { .. } => PtyContext::GetPaneRunningCommand,
            PtyInstruction::GetPaneCwd { .. } => PtyContext::GetPaneCwd,
            PtyInstruction::UpdateAndReportCwds => PtyContext::UpdateAndReportCwds,
            PtyInstruction::NotifyCwdFromOsc7(..) => PtyContext::NotifyCwdFromOsc7,
            PtyInstruction::RunInBackground { .. } => PtyContext::RunInBackground,
            PtyInstruction::SetResurrectCommand { .. } => PtyContext::SetResurrectCommand,
            PtyInstruction::PromptReturned(..) => PtyContext::PromptReturned,
            PtyInstruction::AgentSessionFromOsc(..) => PtyContext::AgentSessionFromOsc,
            PtyInstruction::Exit => PtyContext::Exit,
        }
    }
}

/// Whether panes are checked for a coding agent when the configuration does not say.
///
/// On, because the check that decides whether to do any work at all is a string compare, and a
/// session with no agent pane in it reads nothing.
pub const DETECT_AGENTS_DEFAULT: bool = true;

/// How many ticks a matched pane that has shown no identity yet waits before it is walked again.
///
/// A harness exports its session id when it starts, so the answer for a pane whose process has not
/// changed is almost always the answer from last time. Re-walking it once a second buys nothing and
/// costs a full process-table read. Thirty seconds is late enough to be free and early enough that
/// a harness which exports its id after a slow start-up is still picked up while the pane is young.
const AGENT_ENV_RETRY_TICKS: u32 = 30;

/// The harness whose live session is read from its own record rather than its environment.
const CLAUDE: &str = "claude";

use zellij_utils::agent_detect::AGENT_KIND;

/// The key a harness's own live session is filed under among a pane's identity variables: the
/// first one `agent_detect` asks for, so detection takes it over anything the environment said.
fn claude_identity_key(harness: &AgentHarness) -> String {
    harness
        .identity_env
        .first()
        .copied()
        .unwrap_or("CLAUDE_CODE_SESSION_ID")
        .to_owned()
}

/// The session an agent reported for itself on its own pane, with `OSC 1337
/// SetUserVar=agent_session=<base64 id>`: the first thing serialization and `list-agents` believe.
///
/// The report is pane-scoped by construction - it arrived on that pane's pty - but it outlives
/// the agent that printed it unless something clears it. It is cleared when the pane's process is
/// replaced or the pane closes, and when the pane stops running an agent after having been seen
/// running one: the agent exited and the shell came back. "Seen running one" matters because the
/// hook fires at the agent's start-up, usually before the once-a-second tick has noticed the agent
/// is the pane's command; clearing on "not an agent right now" would drop every fresh report.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OscAgentSession {
    session_id: String,
    /// The pane's child pid when the report arrived. A different one is a different program.
    child_pid: Option<u32>,
    /// Whether the pane has been seen running an agent since the report.
    seen_agent: bool,
}

impl OscAgentSession {
    /// Whether this report still describes the pane, given what the pane is now.
    fn still_holds(&mut self, child_pid: Option<u32>, runs_an_agent: bool) -> bool {
        if child_pid.is_none() || child_pid != self.child_pid {
            return false;
        }
        if runs_an_agent {
            self.seen_agent = true;
            return true;
        }
        !self.seen_agent
    }
}

/// What a held pane keeps of the agent it ran, once its process has exited.
///
/// The pid goes, because the OS may hand it to another process; the session the agent held does
/// not. Without this a held agent pane would serialize with its picker and lose the session it
/// was on. Frozen by `Pty::forget_child_pid`, dropped when the pane re-runs or closes.
#[derive(Debug, Clone, Default, PartialEq)]
struct HeldPane {
    /// The session id last resolved for the pane's agent while it ran: its `OSC 1337` report, or
    /// the id its own record, open file or identity variable gave the last tick.
    agent_session_id: Option<String>,
    /// The agent half of the pane's last [`PaneProcessInfo`], as it was.
    agent_env: BTreeMap<String, String>,
    agent_session_source: Option<String>,
    osc_agent_session: Option<String>,
}

impl HeldPane {
    /// Where `agent_session_id` came from, in `session_source`'s words.
    fn session_source(&self) -> &str {
        if self.osc_agent_session.is_some() {
            "osc"
        } else {
            self.agent_session_source.as_deref().unwrap_or("env")
        }
    }
}

/// What the last identity walk of a pane found, and what would make another one worth doing.
///
/// The walk is the expensive half of agent detection, and its answer is stable: a pane is one
/// program, and that program's environment does not change under it. So a pane is walked when it is
/// new, when its process is replaced, and - if nothing was found - once every
/// [`AGENT_ENV_RETRY_TICKS`]. A verified Claude record handle checks metadata each tick,
/// including while its record is missing. It avoids another walk until its process changes.
#[derive(Debug)]
struct AgentEnvProbe {
    /// The identity walk’s root PID: the foreground job, or the pane’s own child.
    child_pid: u32,
    /// The harness matched when this probe ran.
    kind: String,
    /// Whether the walk found an identity. Once it has, the question is answered for this pid.
    found: bool,
    /// Ticks since the walk, counted only while `found` is false.
    ticks_since_probe: u32,
    /// Where the walk found the pane's own session, if it did: claude's record, or the rollout
    /// file a codex holds open.
    ///
    /// An agent moves to another session on `/clear` or `/new` without becoming another process,
    /// so the walk's answer can change while the pid stays the same.
    /// Claude record metadata gates cached reads; Codex refreshes its open-file list.
    /// A process that exits sends the pane back to the walk.
    live_session: Option<LiveSession>,
}

/// A Claude record changes only when its file changes or its foreground process changes.
#[derive(Default)]
struct AgentRecordCache {
    key: Option<(
        u32,
        LiveSession,
        Option<std::time::SystemTime>,
        Option<String>,
    )>,
    session_id: Option<String>,
    name: Option<String>,
    env_fallback: BTreeMap<String, String>,
}

impl AgentRecordCache {
    fn refresh(&mut self, child_pid: u32, live: &LiveSession) -> Option<String> {
        let LiveSession::ClaudeRecord { pid, dir } = live else {
            *self = Self::default();
            return live.reread_live(open_files_of, crate::resurrect_hints::live_claude_process);
        };
        if !crate::resurrect_hints::live_claude_process(*pid) {
            *self = Self::default();
            return None;
        }
        let modified = std::fs::metadata(dir.join(format!("{}.json", pid)))
            .and_then(|metadata| metadata.modified())
            .ok();
        // PID reuse must invalidate a record validated for the earlier process.
        let started = crate::resurrect_hints::process_start_ticks(*pid);
        if self
            .key
            .as_ref()
            .map_or(false, |(root, previous, _, start)| {
                *root == child_pid && previous == live && start != &started
            })
        {
            // Rebuild the environment fallback for the process that reused this PID.
            *self = Self::default();
            return None;
        }
        let key = (child_pid, live.clone(), modified, started);
        if self.key.as_ref() != Some(&key) {
            (self.session_id, self.name) = if modified.is_some() {
                crate::resurrect_hints::claude_record_identity(dir, *pid)
            } else {
                (None, None)
            };
            self.key = Some(key);
        }
        self.session_id.clone()
    }
}

/// An interactive shell remains a shell pane even when config supplies it as an explicit command.
fn command_runs_interactive_shell(command: &RunCommand) -> bool {
    command.use_terminal_title
        && command.args.is_empty()
        && command
            .command
            .file_name()
            .and_then(|name| name.to_str())
            .map_or(false, |name| {
                matches!(
                    name,
                    "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" | "nu" | "nushell"
                )
            })
}

/// Match the identity walk to the foreground job instead of older background jobs.
fn agent_identity_root(child_pid: u32, foreground_pid: Option<u32>) -> u32 {
    foreground_pid
        .filter(|pid| *pid > 0 && *pid != child_pid)
        .unwrap_or(child_pid)
}

impl AgentEnvProbe {
    /// Whether this record is worth replacing with another walk.
    ///
    /// The whole cost policy, in one place so it can be read and tested without a process table.
    fn needs_another_walk(&self, child_pid: u32) -> bool {
        self.child_pid != child_pid
            || (!self.found && self.ticks_since_probe >= AGENT_ENV_RETRY_TICKS)
    }

    /// Rewalk changed processes and missing identities without a verified record handle.
    fn needs_identity_walk(&self, child_pid: u32, kind: &str) -> bool {
        self.kind != kind
            || self.child_pid != child_pid
            || (self.live_session.is_none()
                && (kind == CLAUDE || self.needs_another_walk(child_pid)))
    }

    /// The session the agent this walk found holds now, re-read from where the walk found it.
    /// `None` when the walk found none, or that agent has since exited or moved on.
    #[cfg(test)]
    fn live_session_id(&self) -> Option<String> {
        self.live_session_id_with(crate::resurrect_hints::live_claude_process)
    }

    #[cfg(test)]
    fn live_session_id_with<C: Fn(u32) -> bool>(&self, live_claude: C) -> Option<String> {
        self.live_session
            .as_ref()?
            .reread_live(open_files_of, live_claude)
    }
}

/// What the pty thread knows about the process it started in a terminal pane.
///
/// The detection tick refreshes command and agent caches even without pane output.
/// CWD and ordinary environment caches retain their existing policies.
/// Reporting the caches to Screen costs a message, not another probe. This is the
/// snapshot half of the pair whose push half is `Event::CwdChanged` / `Event::CommandChanged`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PaneProcessInfo {
    /// The pid of the pane's own child - the shell, not what the shell is running.
    pub pid: Option<u32>,
    pub cwd: Option<PathBuf>,
    /// The foreground command if there is one, otherwise the pane's shell.
    pub command: Option<Vec<String>>,
    /// The session-id variables a coding harness exports, found in the pane's processes. Read only
    /// for a pane whose own command already matched a harness, and only for the fixed names in
    /// `agent_detect`.
    ///
    /// This map goes no further than the CLI-only pane list.
    pub agent_env: BTreeMap<String, String>,
    /// Claude’s current messaging name from its live process record.
    pub agent_name: Option<String>,
    /// Where the harness's own session id in `agent_env` was found, when the pty found it itself:
    /// `record` or `open-file`. `None` when the id, if any, came from the environment.
    pub agent_session_source: Option<String>,
    /// The session the pane's agent reported itself with `OSC 1337`, which beats both. Carried
    /// apart from `agent_env` because the pane may be detected as an agent from the line it was
    /// STARTED with while its live argv is something else, and the report belongs to the pane.
    pub osc_agent_session: Option<String>,
    /// fork addition: where the pane's claude keeps its per-process record, as the identity walk
    /// found it: the claude's pid and the sessions directory. `send-message`'s guard reads the
    /// record's `status` at each try; carried as a place, not a status, so it stays unchanged
    /// from tick to tick.
    pub claude_record: Option<(u32, PathBuf)>,
}

pub(crate) struct Pty {
    pub active_panes: HashMap<ClientId, PaneId>,
    /// fork: the pane each client was last seen on, for counting a client's moves as use of a
    /// project (`zellij_utils::project_usage`). A client is forgotten when it leaves, so its first
    /// focus after attaching is never a move.
    focus_seen: HashMap<ClientId, PaneId>,
    pub bus: Bus<PtyInstruction>,
    pub id_to_child_pid: HashMap<u32, u32>, // terminal_id => child pid
    originating_plugins: HashMap<u32, OriginatingPlugin>,
    origin_pane_ids: HashMap<u32, PaneId>,
    debug_to_file: bool,
    task_handles: HashMap<u32, JoinHandle<()>>, // terminal_id to join-handle
    default_editor: Option<PathBuf>,
    post_command_discovery_hook: Option<String>,
    pane_env: PaneEnv,
    resurrect_command_hints: Option<ResurrectCommandHints>,
    /// `resurrect_commands`: which recorded commands a serialized session keeps, and how a
    /// restored agent pane offers its command.
    /// fork: renamed from `resurrect_commands`, which upstream's per-pane override map now holds
    resurrect_mode: ResurrectCommands,
    /// terminal_id -> command line, set aside by `prefill_for_resurrected` until the layout that
    /// opens those panes has reached the screen
    pending_prefills: Vec<(u32, String)>,
    /// fork: terminal_id -> the agent command `prefill_for_resurrected` typed into that pane. While
    /// the screen reports the prefill still pending, serialization records the pane as this
    /// command and not as the shell it runs, so a second restart before any input keeps it.
    prefilled_runs: HashMap<u32, RunCommand>,
    /// Whether to work out which panes run a coding agent at all. `detect_agents`, default true.
    detect_agents: bool,
    pub pane_frame_agent_name: bool,
    last_reported_pane_frame_agent_name: Option<bool>,
    /// terminal_id -> the harness session-id variables last found in that pane's processes. Only
    /// panes whose command matched a harness appear here.
    terminal_agent_envs: HashMap<u32, BTreeMap<String, String>>,
    /// terminal_id -> when that pane was last walked for an identity, and what came of it. This is
    /// what keeps the walk off the tick for a pane whose answer is already known.
    agent_env_probes: HashMap<u32, AgentEnvProbe>,
    agent_record_cache: HashMap<u32, AgentRecordCache>,
    /// terminal_id -> the session the pane's agent reported itself with `OSC 1337`.
    osc_agent_sessions: HashMap<u32, OscAgentSession>,
    /// terminal_id -> what a held pane kept of its agent when its pid was forgotten. See
    /// [`HeldPane`].
    held_panes: HashMap<u32, HeldPane>,
    /// terminal_id -> why the last serialization found no session id for that agent pane. Kept so
    /// the reason is logged when it changes, not every serialization.
    resume_misses: HashMap<u32, String>,
    plugin_cwds: HashMap<u32, PathBuf>,   // plugin_id -> cwd
    terminal_cwds: HashMap<u32, PathBuf>, // terminal_id -> cwd
    pane_activity_flags: HashMap<u32, std::sync::Arc<std::sync::atomic::AtomicBool>>,
    terminal_cmds: HashMap<u32, Vec<String>>,
    terminal_foreground_cmds: HashMap<u32, Vec<String>>,
    session_context_pane: Option<PaneId>,
    terminals_with_prompt_markers: HashSet<u32>,
    terminals_with_shell_cwd: HashSet<u32>,
    resurrect_commands: HashMap<u32, ResurrectCommand>,
    /// The terminal panes whose own process is the command they were opened with - a command
    /// pane or an editor - rather than a shell. Discovery asks these about their own process, not
    /// about the newest of their children, which are the command's helpers.
    command_terminal_ids: HashSet<u32>,
    /// The `detect_agents` value last sent to Screen, so a config flip reaches it even on a
    /// session whose process info has not changed. `None` until the first report.
    last_reported_detect_agents: Option<bool>,
    /// The last map `report_pane_process_info` sent, so an unchanged tick sends nothing.
    last_reported_process_info: HashMap<u32, PaneProcessInfo>,
    /// Whether the next serialization tick must write the resurrection cache even though the
    /// session is clean.
    ///
    /// A clean session does not write, so without this the cache on disk keeps whatever the last
    /// dirty tick put there. A session that opens a pane and closes it again is clean and
    /// diverged at once, and the next resurrection hands back the pane that was closed. Writing
    /// once on the dirty -> clean transition makes the cache match the shape the session returned
    /// to.
    ///
    /// It starts `true` for the same reason: a session that never diverges from its layout would
    /// otherwise never write a cache at all and could not be resurrected. The first tick writes
    /// the base shape, and every clean tick after it is silent.
    pending_layout_serialization: bool,
    /// The digest of the metadata at the last tick that serialized, so a tick can tell whether
    /// anything it would write has changed. `None` until the first one.
    ///
    /// It is what keeps a clean session's cache honest: `pending_layout_serialization` above only
    /// knows whether the session diverges from its layout, and a session can be clean and still
    /// have renamed a pane, moved one, changed a cwd or pinned a floating pane.
    last_serialized_layout_fingerprint: Option<u64>,
    session_id: Option<String>,
}

pub(crate) fn pty_thread_main(mut pty: Pty, layout: Box<Layout>, session_id: String) -> Result<()> {
    pty.set_session_id(&session_id);
    loop {
        let (event, mut err_ctx) = pty.bus.recv().expect("failed to receive event on channel");
        err_ctx.add_call(ContextType::Pty((&event).into()));
        match event {
            PtyInstruction::SpawnTerminal(
                terminal_action,
                name,
                new_pane_placement,
                start_suppressed,
                client_or_tab_index,
                completion_tx,
                set_blocking,
                origin_pane_id,
            ) => {
                let err_context =
                    || format!("failed to spawn terminal for {:?}", client_or_tab_index);
                let (terminal_action, default_shell_cwd) = take_default_shell_cwd(terminal_action);

                let (hold_on_close, run_command, pane_title, open_file_payload) =
                    match &terminal_action {
                        Some(TerminalAction::RunCommand(run_command)) => (
                            run_command.hold_on_close,
                            Some(run_command.clone()),
                            if name.is_some() {
                                // User explicitly provided a name — use it regardless
                                // of use_terminal_title
                                name
                            } else if run_command.use_terminal_title {
                                None
                            } else {
                                Some(run_command.to_string())
                            },
                            None,
                        ),
                        Some(TerminalAction::OpenFile(open_file_payload)) => {
                            (false, None, name, Some(open_file_payload.clone()))
                        },
                        _ => (false, None, name, None),
                    };
                let invoked_with = match &terminal_action {
                    Some(TerminalAction::RunCommand(run_command)) => {
                        Some(Run::Command(run_command.clone()))
                    },
                    Some(TerminalAction::OpenFile(payload)) => Some(Run::EditFile(
                        payload.path.clone(),
                        payload.line_number.clone(),
                        payload.cwd.clone(),
                    )),
                    _ => None,
                };
                let terminal_action =
                    pty.with_default_shell_cwd(terminal_action, default_shell_cwd);
                match pty
                    .spawn_terminal(terminal_action, client_or_tab_index, origin_pane_id)
                    .with_context(err_context)
                {
                    Ok((pid, starts_held)) => {
                        let hold_for_command = if starts_held {
                            run_command.clone()
                        } else {
                            None
                        };

                        // if this command originated in a plugin, we send the plugin back an event
                        // to let it know the command started and which pane_id it has
                        if let Some(originating_plugin) =
                            run_command.and_then(|r| r.originating_plugin)
                        {
                            pty.originating_plugins
                                .insert(pid, originating_plugin.clone());
                            let update_event =
                                Event::CommandPaneOpened(pid, originating_plugin.context.clone());
                            pty.bus
                                .senders
                                .send_to_plugin(PluginInstruction::Update(vec![(
                                    Some(originating_plugin.plugin_id),
                                    Some(originating_plugin.client_id),
                                    update_event,
                                )]))
                                .with_context(err_context)?;
                        }
                        if let Some(originating_plugin) =
                            open_file_payload.and_then(|o| o.originating_plugin)
                        {
                            let update_event =
                                Event::EditPaneOpened(pid, originating_plugin.context.clone());
                            pty.bus
                                .senders
                                .send_to_plugin(PluginInstruction::Update(vec![(
                                    Some(originating_plugin.plugin_id),
                                    Some(originating_plugin.client_id),
                                    update_event,
                                )]))
                                .with_context(err_context)?;
                        }

                        pty.bus
                            .senders
                            .send_to_screen(ScreenInstruction::NewPane(
                                PaneId::Terminal(pid),
                                pane_title,
                                hold_for_command,
                                invoked_with,
                                new_pane_placement,
                                start_suppressed,
                                client_or_tab_index,
                                completion_tx,
                                set_blocking,
                            ))
                            .with_context(err_context)?;
                    },
                    Err(err) => match err.downcast_ref::<ZellijError>() {
                        Some(ZellijError::CommandNotFound { terminal_id, .. }) => {
                            if hold_on_close {
                                let hold_for_command = None; // we do not hold an "error" pane
                                pty.bus
                                    .senders
                                    .send_to_screen(ScreenInstruction::NewPane(
                                        PaneId::Terminal(*terminal_id),
                                        pane_title,
                                        hold_for_command,
                                        invoked_with,
                                        new_pane_placement,
                                        start_suppressed,
                                        client_or_tab_index,
                                        completion_tx,
                                        set_blocking,
                                    ))
                                    .with_context(err_context)?;
                                if let Some(run_command) = run_command {
                                    send_command_not_found_to_screen(
                                        pty.bus.senders.clone(),
                                        *terminal_id,
                                        run_command.clone(),
                                    )
                                    .with_context(err_context)?;
                                }
                            } else {
                                log::error!("Failed to spawn terminal: {:?}", err);
                                pty.close_pane(PaneId::Terminal(*terminal_id))
                                    .with_context(err_context)?;
                            }
                        },
                        _ => Err::<(), _>(err).non_fatal(),
                    },
                }
            },
            PtyInstruction::SpawnReopenedTerminal {
                default_shell,
                cwd,
                placement,
                client_or_tab_index,
                mut completion_tx,
                prefill,
                handle,
            } => {
                let shell = pty.get_default_terminal(cwd, default_shell);
                match pty.spawn_terminal(Some(shell), client_or_tab_index, None) {
                    Ok((pid, _starts_held)) => {
                        if let Some(prefill) = prefill {
                            let _ = pty
                                .bus
                                .senders
                                .send_to_screen(ScreenInstruction::PrefillPane(pid, prefill));
                        }
                        let _ =
                            pty.bus
                                .senders
                                .send_to_screen(ScreenInstruction::ExpectReopenedPane {
                                    terminal_id: pid,
                                    handle,
                                });
                        // a plain shell, so no command and no title of its own: the pane is told
                        // what an ordinary shell pane is told
                        pty.bus
                            .senders
                            .send_to_screen(ScreenInstruction::NewPane(
                                PaneId::Terminal(pid),
                                None,
                                None,
                                None,
                                placement,
                                false,
                                client_or_tab_index,
                                completion_tx,
                                false,
                            ))
                            .context("failed to hand a reopened pane to the screen")?;
                    },
                    Err(err) => {
                        log::error!("Failed to reopen a pane: {:?}", err);
                        if let Some(c) = completion_tx.as_mut() {
                            c.set_error_message(format!("Failed to reopen the pane: {}", err));
                        }
                    },
                }
            },
            PtyInstruction::SpawnInPlaceTerminal(
                terminal_action,
                name,
                close_replaced_pane,
                client_id_tab_index_or_pane_id,
                completion_tx,
                origin_pane_id,
            ) => {
                let err_context = || {
                    format!(
                        "failed to spawn terminal for {:?}",
                        client_id_tab_index_or_pane_id
                    )
                };
                let (terminal_action, default_shell_cwd) = take_default_shell_cwd(terminal_action);
                let (hold_on_close, run_command, pane_title) = match &terminal_action {
                    Some(TerminalAction::RunCommand(run_command)) => (
                        run_command.hold_on_close,
                        Some(run_command.clone()),
                        if run_command.use_terminal_title {
                            None
                        } else {
                            Some(name.unwrap_or_else(|| run_command.to_string()))
                        },
                    ),
                    _ => (false, None, name),
                };
                let invoked_with = match &terminal_action {
                    Some(TerminalAction::RunCommand(run_command)) => {
                        Some(Run::Command(run_command.clone()))
                    },
                    Some(TerminalAction::OpenFile(payload)) => Some(Run::EditFile(
                        payload.path.clone(),
                        payload.line_number.clone(),
                        payload.cwd.clone(),
                    )),
                    _ => None,
                };
                let terminal_action =
                    pty.with_default_shell_cwd(terminal_action, default_shell_cwd);
                match pty
                    .spawn_terminal(
                        terminal_action,
                        client_id_tab_index_or_pane_id,
                        origin_pane_id,
                    )
                    .with_context(err_context)
                {
                    Ok((pid, starts_held)) => {
                        let hold_for_command = if starts_held { run_command } else { None };
                        pty.bus
                            .senders
                            .send_to_screen(ScreenInstruction::ReplacePane(
                                PaneId::Terminal(pid),
                                hold_for_command,
                                pane_title,
                                invoked_with,
                                close_replaced_pane,
                                client_id_tab_index_or_pane_id,
                                completion_tx,
                            ))
                            .with_context(err_context)?;
                    },
                    Err(err) => match err.downcast_ref::<ZellijError>() {
                        Some(ZellijError::CommandNotFound { terminal_id, .. }) => {
                            if hold_on_close {
                                let hold_for_command = None; // we do not hold an "error" pane
                                pty.bus
                                    .senders
                                    .send_to_screen(ScreenInstruction::ReplacePane(
                                        PaneId::Terminal(*terminal_id),
                                        hold_for_command,
                                        pane_title,
                                        invoked_with,
                                        close_replaced_pane,
                                        client_id_tab_index_or_pane_id,
                                        completion_tx,
                                    ))
                                    .with_context(err_context)?;
                                if let Some(run_command) = run_command {
                                    send_command_not_found_to_screen(
                                        pty.bus.senders.clone(),
                                        *terminal_id,
                                        run_command.clone(),
                                    )
                                    .with_context(err_context)?;
                                }
                            } else {
                                log::error!("Failed to spawn terminal: {:?}", err);
                                pty.close_pane(PaneId::Terminal(*terminal_id))
                                    .with_context(err_context)?;
                            }
                        },
                        _ => Err::<(), _>(err).non_fatal(),
                    },
                }
            },
            PtyInstruction::OpenInPlaceEditor(
                temp_file,
                line_number,
                client_tab_index_or_pane_id,
                _completion_tx,
            ) => {
                let err_context = || format!("failed to open in-place editor for client");

                match pty.spawn_terminal(
                    Some(TerminalAction::OpenFile(OpenFilePayload::new(
                        temp_file,
                        line_number,
                        None,
                    ))),
                    client_tab_index_or_pane_id,
                    None,
                ) {
                    Ok((pid, _starts_held)) => {
                        pty.bus
                            .senders
                            .send_to_screen(ScreenInstruction::OpenInPlaceEditor(
                                PaneId::Terminal(pid),
                                client_tab_index_or_pane_id,
                            ))
                            .with_context(err_context)?;
                    },
                    Err(e) => {
                        Err::<(), _>(e).with_context(err_context).non_fatal();
                    },
                }
            },
            PtyInstruction::UpdateActivePane(pane_id, client_id) => {
                pty.set_active_pane(pane_id, client_id);
            },
            PtyInstruction::GoToTab(tab_index, client_id) => {
                pty.bus
                    .senders
                    .send_to_screen(ScreenInstruction::GoToTab(tab_index, Some(client_id), None))
                    .with_context(|| {
                        format!("failed to move client {} to tab {}", client_id, tab_index)
                    })?;
            },
            PtyInstruction::NewTab(
                cwd,
                terminal_action,
                tab_layout,
                floating_panes_layout,
                tab_index,
                plugin_ids,
                initial_panes,
                block_on_first_terminal,
                should_change_focus_to_new_tab,
                client_id_and_is_web_client,
                completion_tx,
            ) => {
                let err_context = || "failed to open new tab";
                log::info!(
                    "PtyInstruction::NewTab: spawning terminals for tab {}",
                    tab_index
                );

                let floating_panes_layout = if floating_panes_layout.is_empty() {
                    layout.new_tab().1
                } else {
                    floating_panes_layout
                };
                pty.spawn_terminals_for_layout(
                    cwd,
                    tab_layout.unwrap_or_else(|| layout.new_tab().0),
                    floating_panes_layout,
                    terminal_action.clone(),
                    plugin_ids,
                    initial_panes,
                    tab_index,
                    block_on_first_terminal,
                    should_change_focus_to_new_tab,
                    client_id_and_is_web_client,
                    completion_tx,
                )
                .with_context(err_context)?;
            },
            PtyInstruction::OverrideLayout(
                cwd,
                default_shell,
                tab_layouts_with_plugin_ids,
                retain_existing_terminal_panes,
                retain_existing_plugin_panes,
                client_id,
                completion_tx,
            ) => {
                let err_context = || "failed to override layout";

                let mut all_tab_results = Vec::new();

                // Process each tab
                for (tab_layout_info, plugin_ids) in tab_layouts_with_plugin_ids {
                    match pty.spawn_terminals_for_layout_override(
                        cwd.clone(),
                        tab_layout_info.tiled_layout,
                        tab_layout_info.floating_layouts,
                        default_shell.clone(),
                        plugin_ids,
                        tab_layout_info.tab_index,
                        tab_layout_info.tab_name,
                        client_id,
                        tab_layout_info.swap_tiled_layouts,
                        tab_layout_info.swap_floating_layouts,
                        retain_existing_terminal_panes,
                        retain_existing_plugin_panes,
                    ) {
                        Ok(tab_result) => all_tab_results.push(tab_result),
                        Err(e) => {
                            log::error!(
                                "Failed to spawn terminals for tab {}: {:?}",
                                tab_layout_info.tab_index,
                                e
                            );
                            // Continue with other tabs (best-effort approach)
                        },
                    }
                }

                // Send all results back to screen in one message
                pty.bus
                    .senders
                    .send_to_screen(ScreenInstruction::OverrideLayoutComplete(
                        all_tab_results,
                        retain_existing_terminal_panes,
                        retain_existing_plugin_panes,
                        client_id,
                        completion_tx,
                    ))
                    .with_context(err_context)?;
            },
            PtyInstruction::ChildProcessExited(terminal_id) => {
                pty.forget_child_pid(terminal_id);
            },
            PtyInstruction::ClosePane(id, completion_tx) => {
                let close_result = pty.close_pane(id);
                let action_unblocks_its_own_client = completion_tx.is_some();
                drop(completion_tx);
                close_result
                    .and_then(|_| {
                        if action_unblocks_its_own_client {
                            Ok(())
                        } else {
                            pty.bus
                                .senders
                                .send_to_server(ServerInstruction::UnblockInputThread)
                        }
                    })
                    .with_context(|| format!("failed to close pane {:?}", id))?;
            },
            PtyInstruction::ClosePaneThatWasNotCreated(id, completion_tx) => {
                let close_result = pty.close_pane(id);
                drop(completion_tx);
                close_result.with_context(|| format!("failed to close pane {:?}", id))?;
            },
            PtyInstruction::CloseTab(ids) => {
                pty.close_tab(ids)
                    .and_then(|_| {
                        pty.bus
                            .senders
                            .send_to_server(ServerInstruction::UnblockInputThread)
                    })
                    .context("failed to close tabs")?;
            },
            PtyInstruction::ReRunCommandInPane(pane_id, run_command, _completion_tx) => {
                let err_context = || format!("failed to rerun command in pane {:?}", pane_id);

                match pty
                    .rerun_command_in_pane(pane_id, run_command.clone())
                    .with_context(err_context)
                {
                    Ok(..) => {},
                    Err(err) => match err.downcast_ref::<ZellijError>() {
                        Some(ZellijError::CommandNotFound { terminal_id, .. }) => {
                            if run_command.hold_on_close {
                                pty.bus
                                    .senders
                                    .send_to_screen(ScreenInstruction::PtyBytes(
                                        *terminal_id,
                                        format!(
                                            "Command not found: {}",
                                            run_command.command.display()
                                        )
                                        .as_bytes()
                                        .to_vec(),
                                    ))
                                    .with_context(err_context)?;
                                pty.bus
                                    .senders
                                    .send_to_screen(ScreenInstruction::HoldPane(
                                        PaneId::Terminal(*terminal_id),
                                        Some(2), // exit status
                                        run_command,
                                    ))
                                    .with_context(err_context)?;
                            }
                        },
                        _ => Err::<(), _>(err).non_fatal(),
                    },
                }
            },
            PtyInstruction::DropToShellInPane {
                pane_id,
                shell,
                working_dir,
                completion_tx: _completion_tx,
            } => {
                let err_context = || format!("failed to rerun command in pane {:?}", pane_id);

                // TODO: get configured default_shell from screen/tab as an option and default to
                // this otherwise (also look for a place that turns get_default_shell into a
                // RunCommand, we might have done this before)
                let run_command = RunCommand {
                    command: shell.unwrap_or_else(|| default_shell_from(&pty.pane_env)),
                    hold_on_close: false,
                    hold_on_start: false,
                    cwd: working_dir,
                    ..Default::default()
                };
                match pty
                    .rerun_command_in_pane(pane_id, run_command.clone())
                    .with_context(err_context)
                {
                    Ok(..) => {},
                    Err(err) => match err.downcast_ref::<ZellijError>() {
                        Some(ZellijError::CommandNotFound { terminal_id, .. }) => {
                            if run_command.hold_on_close {
                                pty.bus
                                    .senders
                                    .send_to_screen(ScreenInstruction::PtyBytes(
                                        *terminal_id,
                                        format!(
                                            "Command not found: {}",
                                            run_command.command.display()
                                        )
                                        .as_bytes()
                                        .to_vec(),
                                    ))
                                    .with_context(err_context)?;
                                pty.bus
                                    .senders
                                    .send_to_screen(ScreenInstruction::HoldPane(
                                        PaneId::Terminal(*terminal_id),
                                        Some(2), // exit status
                                        run_command,
                                    ))
                                    .with_context(err_context)?;
                            }
                        },
                        _ => Err::<(), _>(err).non_fatal(),
                    },
                }
            },
            PtyInstruction::DumpLayout(mut session_layout_metadata, client_id, completion_tx) => {
                let err_context = || format!("Failed to dump layout");
                pty.populate_session_layout_metadata(&mut session_layout_metadata);
                match session_serialization::serialize_session_layout(
                    session_layout_metadata.into(),
                ) {
                    Ok((kdl_layout, _pane_contents)) => {
                        pty.bus
                            .senders
                            .send_to_server(ServerInstruction::Log(
                                vec![kdl_layout],
                                client_id,
                                completion_tx,
                            ))
                            .with_context(err_context)
                            .non_fatal();
                    },
                    Err(e) => {
                        pty.bus
                            .senders
                            .send_to_server(ServerInstruction::Log(
                                vec![e.to_owned()],
                                client_id,
                                completion_tx,
                            ))
                            .with_context(err_context)
                            .non_fatal();
                    },
                }
            },
            PtyInstruction::ListClientsMetadata(
                mut session_layout_metadata,
                client_id,
                output_json,
                completion_tx,
            ) => {
                let err_context = || format!("Failed to dump layout");
                pty.populate_session_layout_metadata(&mut session_layout_metadata);
                let rendered = if output_json {
                    session_layout_metadata.list_clients_metadata_json(client_id)
                } else {
                    session_layout_metadata.list_clients_metadata(client_id)
                };
                pty.bus
                    .senders
                    .send_to_server(ServerInstruction::Log(
                        vec![rendered],
                        client_id,
                        completion_tx,
                    ))
                    .with_context(err_context)
                    .non_fatal();
            },
            PtyInstruction::DumpLayoutToPlugin {
                mut session_layout_metadata,
                plugin_id,
                response_channel,
            } => {
                let err_context = || format!("Failed to dump layout");
                pty.populate_session_layout_metadata(&mut session_layout_metadata);
                pty.bus
                    .senders
                    .send_to_plugin(PluginInstruction::DumpLayoutToPlugin {
                        session_layout_metadata,
                        plugin_id,
                        response_channel,
                    })
                    .with_context(err_context)
                    .non_fatal();
            },
            PtyInstruction::ListClientsToPlugin(
                mut session_layout_metadata,
                plugin_id,
                client_id,
            ) => {
                let err_context = || format!("Failed to dump layout");
                pty.populate_session_layout_metadata(&mut session_layout_metadata);
                pty.bus
                    .senders
                    .send_to_plugin(PluginInstruction::ListClientsToPlugin(
                        session_layout_metadata,
                        plugin_id,
                        client_id,
                    ))
                    .with_context(err_context)
                    .non_fatal();
            },
            PtyInstruction::ReportPluginCwd(plugin_id, cwd) => {
                pty.plugin_cwds.insert(plugin_id, cwd);
            },
            PtyInstruction::LogLayoutToHd(mut session_layout_metadata) => {
                let err_context = || format!("Failed to dump layout");
                pty.populate_session_layout_metadata(&mut session_layout_metadata);
                let fingerprint = session_layout_metadata.serialization_fingerprint();
                if pty.should_serialize_layout(session_layout_metadata.is_dirty(), fingerprint) {
                    match session_serialization::serialize_session_layout(
                        session_layout_metadata.into(),
                    ) {
                        Ok(kdl_layout_and_pane_contents) => {
                            pty.bus
                                .senders
                                .send_to_background_jobs(BackgroundJob::ReportLayoutInfo(
                                    kdl_layout_and_pane_contents,
                                ))
                                .with_context(err_context)?;
                        },
                        Err(e) => {
                            log::error!("Failed to log layout to HD: {}", e);
                        },
                    }
                }
            },
            PtyInstruction::SaveSessionToDisk {
                // The cache is keyed by the server's own session id; the name in
                // the instruction is no longer needed.
                session_name: _,
                session_info,
                mut session_layout_metadata,
                completion_tx: _completion_tx, // Dropped at end to signal completion
            } => {
                pty.populate_session_layout_metadata(&mut session_layout_metadata);
                match session_serialization::serialize_session_layout(
                    session_layout_metadata.into(),
                ) {
                    Ok(kdl_and_files) => {
                        // Cache is keyed by the stable session id, not the name.
                        write_session_state_to_disk(
                            session_id.clone(),
                            session_info,
                            kdl_and_files.clone(),
                        );

                        // Update session save time for plugin query
                        let timestamp_millis = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64;
                        let _ = pty.bus.senders.send_to_plugin(
                            PluginInstruction::UpdateSessionSaveTime(timestamp_millis),
                        );

                        let _ = pty.bus.senders.send_to_background_jobs(
                            BackgroundJob::ReportLayoutInfo(kdl_and_files),
                        );
                    },
                    Err(e) => {
                        log::error!("Failed to serialize layout: {}", e);
                    },
                };
            },
            PtyInstruction::FillPluginCwd(
                should_float,
                should_be_open_in_place,
                close_replaced_pane,
                pane_title,
                run,
                tab_index,
                pane_id_to_replace,
                client_id,
                size,
                skip_cache,
                cwd,
                should_focus_plugin,
                floating_pane_coordinates,
                completion_tx,
            ) => {
                pty.fill_plugin_cwd(
                    should_float,
                    should_be_open_in_place,
                    close_replaced_pane,
                    pane_title,
                    run,
                    tab_index,
                    pane_id_to_replace,
                    client_id,
                    size,
                    skip_cache,
                    cwd,
                    should_focus_plugin,
                    floating_pane_coordinates,
                    completion_tx,
                )?;
            },
            PtyInstruction::Reconfigure {
                default_editor,
                post_command_discovery_hook,
                pane_env,
                resurrect_command_hints,
                resurrect_commands,
                detect_agents,
                pane_frame_agent_name,
                client_id: _,
            } => {
                pty.pane_frame_agent_name = pane_frame_agent_name.unwrap_or(false);
                pty.reconfigure(
                    default_editor,
                    post_command_discovery_hook,
                    pane_env,
                    resurrect_command_hints,
                    resurrect_commands,
                    detect_agents,
                );
            },
            PtyInstruction::SendSigintToPaneId(pane_id) => {
                pty.send_sigint_to_pane(pane_id);
            },
            PtyInstruction::SendSigkillToPaneId(pane_id) => {
                pty.send_sigkill_to_pane(pane_id);
            },
            PtyInstruction::GetPanePid {
                pane_id,
                response_channel,
            } => {
                let response = pty.get_pane_pid(pane_id);
                let _ = response_channel.send(response);
            },
            PtyInstruction::GetPaneRunningCommand {
                pane_id,
                response_channel,
            } => {
                let response = pty.get_pane_running_command(pane_id);
                let _ = response_channel.send(response);
            },
            PtyInstruction::GetPaneCwd {
                pane_id,
                response_channel,
            } => {
                let response = pty.get_pane_cwd(pane_id);
                let _ = response_channel.send(response);
            },
            PtyInstruction::UpdateAndReportCwds => {
                pty.update_and_report_cwds();
            },
            PtyInstruction::NotifyCwdFromOsc7(terminal_id, path) => {
                pty.notify_cwd_from_osc7(terminal_id, path);
            },
            PtyInstruction::RunInBackground {
                command,
                client_id,
                origin_pane_id,
                completion_tx,
            } => {
                pty.run_in_background(command, client_id, origin_pane_id)
                    .non_fatal();
                drop(completion_tx);
            },
            PtyInstruction::SetResurrectCommand {
                terminal_id,
                resurrect,
                completion_tx,
            } => {
                if let Err(message) = pty.set_resurrect_command(terminal_id, resurrect) {
                    if let Some(mut completion_tx) = completion_tx {
                        completion_tx.set_error_message(message);
                    }
                }
            },
            PtyInstruction::PromptReturned(terminal_id) => {
                pty.terminals_with_prompt_markers.insert(terminal_id);
                if pty.session_context_pane == Some(PaneId::Terminal(terminal_id)) {
                    pty.report_session_context(ContextTrigger::PromptReturned);
                }
            },
            PtyInstruction::AgentSessionFromOsc(terminal_id, session_id) => {
                pty.note_agent_session_from_osc(terminal_id, session_id);
            },
            PtyInstruction::Exit => break,
        }
    }
    Ok(())
}

impl Pty {
    pub fn new(
        bus: Bus<PtyInstruction>,
        debug_to_file: bool,
        default_editor: Option<PathBuf>,
        post_command_discovery_hook: Option<String>,
        pane_env: PaneEnv,
        resurrect_command_hints: Option<ResurrectCommandHints>,
        resurrect_commands: Option<ResurrectCommands>,
        detect_agents: Option<bool>,
    ) -> Self {
        Pty {
            active_panes: HashMap::new(),
            focus_seen: HashMap::new(),
            bus,
            id_to_child_pid: HashMap::new(),
            debug_to_file,
            task_handles: HashMap::new(),
            default_editor,
            originating_plugins: HashMap::new(),
            origin_pane_ids: HashMap::new(),
            post_command_discovery_hook,
            pane_env,
            resurrect_command_hints,
            resurrect_mode: resurrect_commands.unwrap_or(ResurrectCommands::All),
            pending_prefills: Vec::new(),
            prefilled_runs: HashMap::new(),
            detect_agents: detect_agents.unwrap_or(DETECT_AGENTS_DEFAULT),
            pane_frame_agent_name: false,
            last_reported_pane_frame_agent_name: None,
            terminal_agent_envs: HashMap::new(),
            agent_env_probes: HashMap::new(),
            agent_record_cache: HashMap::new(),
            resume_misses: HashMap::new(),
            osc_agent_sessions: HashMap::new(),
            held_panes: HashMap::new(),
            last_reported_detect_agents: None,
            last_reported_process_info: HashMap::new(),
            plugin_cwds: HashMap::new(),
            terminal_cwds: HashMap::new(),
            pane_activity_flags: HashMap::new(),
            terminal_cmds: HashMap::new(),
            terminal_foreground_cmds: HashMap::new(),
            session_context_pane: None,
            terminals_with_prompt_markers: HashSet::new(),
            terminals_with_shell_cwd: HashSet::new(),
            resurrect_commands: HashMap::new(),
            command_terminal_ids: HashSet::new(),
            pending_layout_serialization: true,
            last_serialized_layout_fingerprint: None,
            session_id: None,
        }
    }
    /// Whether this serialization tick writes the resurrection cache.
    ///
    /// Three things make a tick write, and the third is the one that makes the cache trustworthy:
    ///
    /// 1. The session has diverged from the layout that built it (`is_dirty`).
    /// 2. The tick before it had, even though this one has not: the session has returned to its
    ///    base shape and the cache still holds the diverged one, so it has to be overwritten once.
    /// 3. Anything that gets serialized has changed since the last write (`fingerprint`).
    ///
    /// Without (3) a session that is clean and stays clean never writes again, and every
    /// serialized attribute `is_dirty` does not look at - a pane title, a cwd, geometry, pinning,
    /// focus - is lost to the next resurrection. `is_dirty` cannot answer that question: it
    /// compares the session against its base layout, and the cache is a copy of the session, not
    /// of the layout.
    ///
    /// A clean, unchanging session still writes nothing, which is the whole point of (1) and (2):
    /// its fingerprint is the one already on disk.
    fn should_serialize_layout(&mut self, is_dirty: bool, fingerprint: u64) -> bool {
        let fingerprint_changed = self.last_serialized_layout_fingerprint != Some(fingerprint);
        let should_serialize = is_dirty || self.pending_layout_serialization || fingerprint_changed;
        self.pending_layout_serialization = is_dirty;
        self.last_serialized_layout_fingerprint = Some(fingerprint);
        should_serialize
    }
    pub fn get_default_terminal(
        &self,
        cwd: Option<PathBuf>,
        default_shell: Option<TerminalAction>,
    ) -> TerminalAction {
        match default_shell {
            Some(mut default_shell) => {
                if let Some(cwd) = cwd {
                    match default_shell {
                        TerminalAction::RunCommand(ref mut command) => {
                            command.cwd = Some(cwd);
                        },
                        TerminalAction::OpenFile(ref mut payload) => {
                            match payload.cwd.as_mut() {
                                Some(edit_cwd) => {
                                    *edit_cwd = cwd.join(&edit_cwd);
                                },
                                None => {
                                    let _ = payload.cwd.insert(cwd.clone());
                                },
                            };
                        },
                    }
                }
                default_shell
            },
            None => {
                let shell = default_shell_from(&self.pane_env);
                TerminalAction::RunCommand(RunCommand {
                    args: vec![],
                    command: shell,
                    cwd, // note: this might also be filled by the calling function, eg. spawn_terminal
                    hold_on_close: false,
                    hold_on_start: false,
                    ..Default::default()
                })
            },
        }
    }
    /// Puts back a default shell request split off by [`take_default_shell_cwd`], once the pane's
    /// title and record of what it runs have been worked out as for any new pane.
    fn with_default_shell_cwd(
        &self,
        terminal_action: Option<TerminalAction>,
        default_shell_cwd: Option<PathBuf>,
    ) -> Option<TerminalAction> {
        terminal_action
            .or_else(|| default_shell_cwd.map(|cwd| self.get_default_terminal(Some(cwd), None)))
    }
    fn cwd_of_pane(&self, pane_id: &PaneId) -> Option<PathBuf> {
        match pane_id {
            PaneId::Terminal(terminal_id) => self
                .id_to_child_pid
                .get(terminal_id)
                .and_then(|&pid| {
                    self.bus
                        .os_input
                        .as_ref()
                        .and_then(|input| input.get_cwd(pid))
                })
                .or_else(|| self.terminal_cwds.get(terminal_id).cloned()),
            PaneId::Plugin(plugin_id) => self.plugin_cwds.get(plugin_id).cloned(),
        }
    }
    fn run_in_background(
        &self,
        command: RunCommandAction,
        client_id: ClientId,
        origin_pane_id: Option<PaneId>,
    ) -> Result<()> {
        let base_cwd = origin_pane_id
            .or_else(|| self.active_panes.get(&client_id).copied())
            .and_then(|pane_id| self.cwd_of_pane(&pane_id));
        let cwd = match (command.cwd, base_cwd) {
            (Some(cwd), Some(base_cwd)) if cwd.is_relative() => Some(base_cwd.join(cwd)),
            (Some(cwd), _) => Some(cwd),
            (None, base_cwd) => base_cwd,
        };
        let mut env = pane_env_with_origin(&self.pane_env, origin_pane_id);
        let pane_id = match origin_pane_id {
            Some(PaneId::Terminal(terminal_id)) => Some(terminal_id.to_string()),
            _ => None,
        };
        env.insert(PANE_ID_ENV_VAR.to_owned(), pane_id);
        self.bus
            .senders
            .send_to_background_jobs(BackgroundJob::RunInBackground {
                command: command.command,
                args: command.args,
                cwd,
                env,
            })
            .with_context(|| format!("failed to run command in background for client {client_id}"))
    }
    fn fill_cwd(&self, terminal_action: &mut TerminalAction, client_id: ClientId) {
        let cwd = match terminal_action {
            TerminalAction::RunCommand(run_command) => &mut run_command.cwd,
            TerminalAction::OpenFile(payload) => &mut payload.cwd,
        };
        if cwd.is_none() {
            *cwd = self
                .active_panes
                .get(&client_id)
                .and_then(|pane| match pane {
                    PaneId::Plugin(plugin_id) => self.plugin_cwds.get(plugin_id).cloned(),
                    PaneId::Terminal(id) => {
                        // Try to get CWD from OS, fall back to cached value
                        self.id_to_child_pid
                            .get(id)
                            .and_then(|&pid| {
                                self.bus
                                    .os_input
                                    .as_ref()
                                    .and_then(|input| input.get_cwd(pid))
                            })
                            .or_else(|| self.terminal_cwds.get(id).cloned())
                    },
                })
        };
    }
    fn fill_cwd_from_pane_id(&self, terminal_action: &mut TerminalAction, pane_id: &PaneId) {
        let cwd = match terminal_action {
            TerminalAction::RunCommand(run_command) => &mut run_command.cwd,
            TerminalAction::OpenFile(payload) => &mut payload.cwd,
        };
        if cwd.is_none() {
            *cwd = match pane_id {
                PaneId::Terminal(terminal_pane_id) => {
                    // Try to get CWD from OS, fall back to cached value
                    self.id_to_child_pid
                        .get(terminal_pane_id)
                        .and_then(|&pid| {
                            self.bus
                                .os_input
                                .as_ref()
                                .and_then(|input| input.get_cwd(pid))
                        })
                        .or_else(|| self.terminal_cwds.get(terminal_pane_id).cloned())
                },
                PaneId::Plugin(plugin_id) => self.plugin_cwds.get(plugin_id).cloned(),
            };
        };
    }
    pub fn spawn_terminal(
        &mut self,
        terminal_action: Option<TerminalAction>,
        client_or_tab_index: ClientTabIndexOrPaneId,
        origin_pane_id: Option<PaneId>,
    ) -> Result<(u32, bool)> {
        // bool is starts_held
        let err_context = || format!("failed to spawn terminal for {:?}", client_or_tab_index);

        // Configured default shells arrive as explicit actions, but their children are still jobs.
        let runs_its_own_command = match terminal_action.as_ref() {
            Some(TerminalAction::RunCommand(command)) => !command_runs_interactive_shell(command),
            Some(TerminalAction::OpenFile(_)) => true,
            None => false,
        };
        // returns the terminal id
        let terminal_action = match client_or_tab_index {
            ClientTabIndexOrPaneId::ClientId(client_id)
            | ClientTabIndexOrPaneId::ClientIdNoFocus(client_id) => {
                let mut terminal_action =
                    terminal_action.unwrap_or_else(|| self.get_default_terminal(None, None));
                self.fill_cwd(&mut terminal_action, client_id);
                terminal_action
            },
            ClientTabIndexOrPaneId::TabIndex(_) | ClientTabIndexOrPaneId::TabIndexNoFocus(_) => {
                terminal_action.unwrap_or_else(|| self.get_default_terminal(None, None))
            },
            ClientTabIndexOrPaneId::PaneId(pane_id) => {
                let mut terminal_action =
                    terminal_action.unwrap_or_else(|| self.get_default_terminal(None, None));
                self.fill_cwd_from_pane_id(&mut terminal_action, &pane_id);
                terminal_action
            },
        };
        let (hold_on_start, hold_on_close, originating_command_plugin, originating_edit_plugin) =
            match &terminal_action {
                TerminalAction::RunCommand(run_command) => (
                    run_command.hold_on_start,
                    run_command.hold_on_close,
                    run_command.originating_plugin.clone(),
                    None,
                ),
                TerminalAction::OpenFile(open_file_payload) => (
                    false,
                    false,
                    None,
                    open_file_payload.originating_plugin.clone(),
                ),
            };

        if hold_on_start {
            // we don't actually open a terminal in this case, just wait for the user to run it
            let starts_held = hold_on_start;
            let terminal_id = self
                .bus
                .os_input
                .as_mut()
                .context("couldn't get mutable reference to OS interface")
                .and_then(|os_input| os_input.reserve_terminal_id())
                .with_context(err_context)?;
            if let Some(origin_pane_id) = origin_pane_id {
                self.origin_pane_ids.insert(terminal_id, origin_pane_id);
            }
            return Ok((terminal_id, starts_held));
        }

        let originating_command_plugin = Arc::new(originating_command_plugin.clone());
        let originating_edit_plugin = Arc::new(originating_edit_plugin.clone());
        let quit_cb = Box::new({
            let senders = self.bus.senders.clone();
            move |pane_id, exit_status, command| {
                // if this command originated in a plugin, we send the plugin an event letting it
                // know the command exited and some other useful information
                if let PaneId::Terminal(pane_id) = pane_id {
                    if let Some(originating_command_plugin) = originating_command_plugin.as_ref() {
                        let update_event = Event::CommandPaneExited(
                            pane_id,
                            exit_status,
                            originating_command_plugin.context.clone(),
                        );
                        let _ = senders.send_to_plugin(PluginInstruction::Update(vec![(
                            Some(originating_command_plugin.plugin_id),
                            Some(originating_command_plugin.client_id),
                            update_event,
                        )]));
                    }
                    if let Some(originating_edit_plugin) = originating_edit_plugin.as_ref() {
                        let update_event = Event::EditPaneExited(
                            pane_id,
                            exit_status,
                            originating_edit_plugin.context.clone(),
                        );
                        let _ = senders.send_to_plugin(PluginInstruction::Update(vec![(
                            Some(originating_edit_plugin.plugin_id),
                            Some(originating_edit_plugin.client_id),
                            update_event,
                        )]));
                    }
                }

                if hold_on_close {
                    forget_reaped_child(&senders, pane_id);
                    let _ = senders.send_to_screen(ScreenInstruction::HoldPane(
                        pane_id,
                        exit_status,
                        command,
                    ));
                } else {
                    let _ = senders.send_to_screen(ScreenInstruction::ClosePane(
                        pane_id,
                        None,
                        None,
                        exit_status,
                    ));
                }
            }
        });
        let pane_env = pane_env_with_origin(&self.pane_env, origin_pane_id);
        let spawn_result = self
            .bus
            .os_input
            .as_mut()
            .context("no OS I/O interface found")
            .and_then(|os_input| {
                os_input.spawn_terminal(
                    terminal_action,
                    quit_cb,
                    self.default_editor.clone(),
                    &pane_env,
                )
            });
        if let Some(origin_pane_id) = origin_pane_id {
            let spawned_terminal_id = match &spawn_result {
                Ok((terminal_id, ..)) => Some(*terminal_id),
                Err(err) => match err.downcast_ref::<ZellijError>() {
                    Some(ZellijError::CommandNotFound { terminal_id, .. }) => Some(*terminal_id),
                    _ => None,
                },
            };
            if let Some(spawned_terminal_id) = spawned_terminal_id {
                self.origin_pane_ids
                    .insert(spawned_terminal_id, origin_pane_id);
            }
        }
        let (terminal_id, reader, child_pid): (u32, Box<dyn AsyncReader>, Option<u32>) =
            spawn_result.with_context(err_context)?;
        let activity_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let terminal_bytes = async_runtime().spawn({
            let err_context =
                |terminal_id: u32| format!("failed to run async task for terminal {terminal_id}");
            let senders = self.bus.senders.clone();
            let debug_to_file = self.debug_to_file;
            let activity_flag = activity_flag.clone();
            async move {
                TerminalBytes::new(terminal_id, reader, senders, debug_to_file, activity_flag)
                    .listen()
                    .await
                    .with_context(|| err_context(terminal_id))
                    .fatal();
            }
        });

        self.task_handles.insert(terminal_id, terminal_bytes);
        self.pane_activity_flags.insert(terminal_id, activity_flag);
        if runs_its_own_command {
            self.command_terminal_ids.insert(terminal_id);
        }
        if let Some(child_pid) = child_pid {
            self.id_to_child_pid.insert(terminal_id, child_pid);
            self.capture_initial_cwd(terminal_id, child_pid);
        }

        let starts_held = false;
        Ok((terminal_id, starts_held))
    }
    pub fn spawn_terminals_for_layout(
        &mut self,
        cwd: Option<PathBuf>,
        layout: TiledPaneLayout,
        floating_panes_layout: Vec<FloatingPaneLayout>,
        default_shell: Option<TerminalAction>,
        plugin_ids: HashMap<RunPluginOrAlias, Vec<u32>>,
        initial_panes: Option<Vec<CommandOrPlugin>>,
        tab_index: usize,
        block_on_first_terminal: bool,
        should_change_focus_to_new_tab: bool,
        client_id_and_is_web_client: (ClientId, bool),
        completion_tx: Option<NotificationEnd>,
    ) -> Result<()> {
        let err_context = || format!("failed to spawn terminals for layout for");

        let mut default_shell =
            default_shell.unwrap_or_else(|| self.get_default_terminal(cwd, None));
        let (client_id, is_web_client) = client_id_and_is_web_client;
        self.fill_cwd(&mut default_shell, client_id);

        // Match initial_panes commands to empty slots in the layout
        let mut layout = layout;
        if let Some(ref initial_panes_vec) = initial_panes {
            for initial_pane in initial_panes_vec.iter() {
                if let CommandOrPlugin::Command(run_command_action) = initial_pane {
                    let run_command: RunCommand = run_command_action.clone().into();
                    if !layout.replace_next_empty_slot_with_run(Run::Command(run_command)) {
                        log::warn!("More initial_panes provided than empty slots available");
                        break;
                    }
                } else if let CommandOrPlugin::File(file_to_open) = initial_pane {
                    if !layout.replace_next_empty_slot_with_run(Run::EditFile(
                        file_to_open.path.clone(),
                        file_to_open.line_number,
                        file_to_open.cwd.clone(),
                    )) {
                        log::warn!("More initial_panes provided than empty slots available");
                        break;
                    }
                }
                // Skip CommandOrPlugin::Plugin entries (already handled by plugin thread)
            }
        }

        let extracted_run_instructions = layout.extract_run_instructions();
        let extracted_floating_run_instructions: Vec<Option<Run>> = floating_panes_layout
            .iter()
            .filter(|f| !f.already_running)
            .map(|f| f.run.clone())
            .collect();
        // `resurrect_commands "prefill"`: the instructions above still name the commands, which
        // is what `prefill_for_resurrected` types; the layout the screen builds panes from names
        // a shell, so a pane is not titled or listed as running a command it is not running
        let mut floating_panes_layout = floating_panes_layout;
        if self.resurrect_mode == ResurrectCommands::Prefill {
            layout.recursively_open_resurrected_as_shells();
            for floating_pane_layout in floating_panes_layout.iter_mut() {
                floating_pane_layout.open_resurrected_as_shell();
            }
        }
        let mut new_pane_pids: Vec<(u32, bool, Option<RunCommand>, Result<Box<dyn AsyncReader>>)> =
            vec![]; // (terminal_id,
                    // starts_held,
                    // run_command,
                    // file_descriptor)

        let mut new_floating_panes_pids: Vec<(
            u32,
            bool,
            Option<RunCommand>,
            Result<Box<dyn AsyncReader>>,
        )> = vec![]; // same
                     // as
                     // new_pane_pids

        let mut originating_plugins_to_inform = vec![];

        for run_instruction in extracted_run_instructions {
            let originating_plugin = run_instruction.as_ref().and_then(|r| {
                if let Run::Command(run_command) = r {
                    run_command.originating_plugin.clone()
                } else {
                    None
                }
            });
            let mut terminal_id = None;
            if let Some(new_pane_data) =
                self.apply_run_instruction(run_instruction, default_shell.clone())?
            {
                terminal_id = Some(new_pane_data.0);
                new_pane_pids.push(new_pane_data);
            }
            if let (Some(originating_plugin), Some(terminal_id)) = (originating_plugin, terminal_id)
            {
                originating_plugins_to_inform.push((terminal_id, originating_plugin));
            }
        }
        for run_instruction in extracted_floating_run_instructions {
            let originating_plugin = run_instruction.as_ref().and_then(|r| {
                if let Run::Command(run_command) = r {
                    run_command.originating_plugin.clone()
                } else {
                    None
                }
            });
            let mut terminal_id = None;
            if let Some(new_pane_data) =
                self.apply_run_instruction(run_instruction, default_shell.clone())?
            {
                terminal_id = Some(new_pane_data.0);
                new_floating_panes_pids.push(new_pane_data);
            }
            if let (Some(originating_plugin), Some(terminal_id)) = (originating_plugin, terminal_id)
            {
                originating_plugins_to_inform.push((terminal_id, originating_plugin));
            }
        }

        // Option<RunCommand> should only be Some if the pane starts held
        let new_tab_pane_ids: Vec<(u32, Option<RunCommand>)> = new_pane_pids
            .iter()
            .map(|(terminal_id, starts_held, run_command, _)| {
                if *starts_held {
                    (*terminal_id, run_command.clone())
                } else {
                    (*terminal_id, None)
                }
            })
            .collect();
        let new_tab_floating_pane_ids: Vec<(u32, Option<RunCommand>)> = new_floating_panes_pids
            .iter()
            .map(|(terminal_id, starts_held, run_command, _)| {
                if *starts_held {
                    (*terminal_id, run_command.clone())
                } else {
                    (*terminal_id, None)
                }
            })
            .collect();

        // Track the first terminal_id if blocking is requested
        let first_initial_pane_terminal_id = if block_on_first_terminal && !new_pane_pids.is_empty()
        {
            Some(new_pane_pids[0].0)
        } else {
            None
        };

        // Prepare blocking_terminal for ApplyLayout
        let (direct_completion_tx, blocking_terminal) =
            if let Some(terminal_id) = first_initial_pane_terminal_id {
                (None, completion_tx.map(|tx| (terminal_id, tx)))
            } else {
                (completion_tx, None)
            };

        log::info!(
            "spawn_terminals_for_layout: {} tiled + {} floating panes created, sending ApplyLayout",
            new_tab_pane_ids.len(),
            new_tab_floating_pane_ids.len()
        );
        self.bus
            .senders
            .send_to_screen(ScreenInstruction::ApplyLayout(
                layout,
                floating_panes_layout,
                new_tab_pane_ids.clone(),
                new_tab_floating_pane_ids.clone(),
                plugin_ids,
                tab_index,
                should_change_focus_to_new_tab,
                (client_id, is_web_client),
                direct_completion_tx,
                blocking_terminal,
            ))
            .with_context(err_context)?;
        self.send_pending_prefills()?;
        let mut terminals_to_start = vec![];

        terminals_to_start.append(&mut new_pane_pids);
        terminals_to_start.append(&mut new_floating_panes_pids);
        for (terminal_id, starts_held, run_command, reader_result) in terminals_to_start {
            if starts_held {
                // we do not run a command or start listening for bytes on held panes
                continue;
            }
            match reader_result {
                Ok(reader) => {
                    let activity_flag =
                        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let terminal_bytes = async_runtime().spawn({
                        let senders = self.bus.senders.clone();
                        let debug_to_file = self.debug_to_file;
                        let activity_flag = activity_flag.clone();
                        async move {
                            TerminalBytes::new(
                                terminal_id,
                                reader,
                                senders,
                                debug_to_file,
                                activity_flag,
                            )
                            .listen()
                            .await
                            .context("failed to spawn terminals for layout")
                            .fatal();
                        }
                    });
                    self.task_handles.insert(terminal_id, terminal_bytes);
                    self.pane_activity_flags.insert(terminal_id, activity_flag);
                },
                _ => match run_command {
                    Some(run_command) => {
                        if run_command.hold_on_close {
                            send_command_not_found_to_screen(
                                self.bus.senders.clone(),
                                terminal_id,
                                run_command.clone(),
                            )
                            .with_context(err_context)?;
                        } else {
                            self.close_pane(PaneId::Terminal(terminal_id))
                                .with_context(err_context)?;
                        }
                    },
                    None => {
                        self.close_pane(PaneId::Terminal(terminal_id))
                            .with_context(err_context)?;
                    },
                },
            }
        }
        for (terminal_id, originating_plugin) in originating_plugins_to_inform {
            self.inform_originating_plugin_of_open(terminal_id, originating_plugin);
        }
        Ok(())
    }
    pub fn spawn_terminals_for_layout_override(
        &mut self,
        cwd: Option<PathBuf>,
        layout: TiledPaneLayout,
        floating_panes_layout: Vec<FloatingPaneLayout>,
        default_shell: Option<TerminalAction>,
        plugin_ids: HashMap<RunPluginOrAlias, Vec<u32>>,
        tab_index: usize,
        tab_name: Option<String>,
        client_id: ClientId,
        swap_tiled_layouts: Option<Vec<SwapTiledLayout>>,
        swap_floating_layouts: Option<Vec<SwapFloatingLayout>>,
        _retain_existing_terminal_panes: bool,
        _retain_existing_plugin_panes: bool,
    ) -> Result<TabOverrideResult> {
        let err_context = || format!("failed to spawn terminals for layout for");

        let mut default_shell =
            default_shell.unwrap_or_else(|| self.get_default_terminal(cwd, None));
        self.fill_cwd(&mut default_shell, client_id);

        let extracted_run_instructions = layout.extract_run_instructions();
        let extracted_floating_run_instructions = floating_panes_layout
            .iter()
            .filter(|f| !f.already_running)
            .map(|f| f.run.clone());
        let mut new_pane_pids: Vec<(u32, bool, Option<RunCommand>, Result<Box<dyn AsyncReader>>)> =
            vec![]; // (terminal_id,
                    // starts_held,
                    // run_command,
                    // file_descriptor)

        let mut new_floating_panes_pids: Vec<(
            u32,
            bool,
            Option<RunCommand>,
            Result<Box<dyn AsyncReader>>,
        )> = vec![]; // same
                     // as
                     // new_pane_pids

        let mut originating_plugins_to_inform = vec![];

        for run_instruction in extracted_run_instructions {
            let originating_plugin = run_instruction.as_ref().and_then(|r| {
                if let Run::Command(run_command) = r {
                    run_command.originating_plugin.clone()
                } else {
                    None
                }
            });
            let mut terminal_id = None;
            if let Some(new_pane_data) =
                self.apply_run_instruction(run_instruction, default_shell.clone())?
            {
                terminal_id = Some(new_pane_data.0);
                new_pane_pids.push(new_pane_data);
            }
            if let (Some(originating_plugin), Some(terminal_id)) = (originating_plugin, terminal_id)
            {
                originating_plugins_to_inform.push((terminal_id, originating_plugin));
            }
        }
        for run_instruction in extracted_floating_run_instructions {
            let originating_plugin = run_instruction.as_ref().and_then(|r| {
                if let Run::Command(run_command) = r {
                    run_command.originating_plugin.clone()
                } else {
                    None
                }
            });
            let mut terminal_id = None;
            if let Some(new_pane_data) =
                self.apply_run_instruction(run_instruction, default_shell.clone())?
            {
                terminal_id = Some(new_pane_data.0);
                new_floating_panes_pids.push(new_pane_data);
            }
            if let (Some(originating_plugin), Some(terminal_id)) = (originating_plugin, terminal_id)
            {
                originating_plugins_to_inform.push((terminal_id, originating_plugin));
            }
        }

        // Option<RunCommand> should only be Some if the pane starts held
        let new_tab_pane_ids: Vec<(u32, Option<RunCommand>)> = new_pane_pids
            .iter()
            .map(|(terminal_id, starts_held, run_command, _)| {
                if *starts_held {
                    (*terminal_id, run_command.clone())
                } else {
                    (*terminal_id, None)
                }
            })
            .collect();
        let new_tab_floating_pane_ids: Vec<(u32, Option<RunCommand>)> = new_floating_panes_pids
            .iter()
            .map(|(terminal_id, starts_held, run_command, _)| {
                if *starts_held {
                    (*terminal_id, run_command.clone())
                } else {
                    (*terminal_id, None)
                }
            })
            .collect();

        let tab_result = TabOverrideResult {
            tab_index,
            tab_name,
            tiled_layout: layout,
            floating_layouts: floating_panes_layout,
            swap_tiled_layouts,
            swap_floating_layouts,
            new_terminal_pids: new_tab_pane_ids,
            new_floating_pane_pids: new_tab_floating_pane_ids,
            plugin_ids,
        };
        // an override reaches the screen batched with others, later, so there is no point at
        // which a prefill is known to arrive before its pane's bytes; the panes stay plain shells
        for (terminal_id, _) in self.pending_prefills.drain(..) {
            self.prefilled_runs.remove(&terminal_id);
        }

        let mut terminals_to_start = vec![];

        terminals_to_start.append(&mut new_pane_pids);
        terminals_to_start.append(&mut new_floating_panes_pids);
        for (terminal_id, starts_held, run_command, reader_result) in terminals_to_start {
            if starts_held {
                // we do not run a command or start listening for bytes on held panes
                continue;
            }
            match reader_result {
                Ok(reader) => {
                    let activity_flag =
                        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let terminal_bytes = async_runtime().spawn({
                        let senders = self.bus.senders.clone();
                        let debug_to_file = self.debug_to_file;
                        let activity_flag = activity_flag.clone();
                        async move {
                            TerminalBytes::new(
                                terminal_id,
                                reader,
                                senders,
                                debug_to_file,
                                activity_flag,
                            )
                            .listen()
                            .await
                            .context("failed to spawn terminals for layout")
                            .fatal();
                        }
                    });
                    self.task_handles.insert(terminal_id, terminal_bytes);
                    self.pane_activity_flags.insert(terminal_id, activity_flag);
                },
                _ => match run_command {
                    Some(run_command) => {
                        if run_command.hold_on_close {
                            send_command_not_found_to_screen(
                                self.bus.senders.clone(),
                                terminal_id,
                                run_command.clone(),
                            )
                            .with_context(err_context)?;
                        } else {
                            self.close_pane(PaneId::Terminal(terminal_id))
                                .with_context(err_context)?;
                        }
                    },
                    None => {
                        self.close_pane(PaneId::Terminal(terminal_id))
                            .with_context(err_context)?;
                    },
                },
            }
        }
        for (terminal_id, originating_plugin) in originating_plugins_to_inform {
            self.inform_originating_plugin_of_open(terminal_id, originating_plugin);
        }
        Ok(tab_result)
    }
    fn inform_originating_plugin_of_open(
        &mut self,
        terminal_id: u32,
        originating_plugin: OriginatingPlugin,
    ) {
        self.originating_plugins
            .insert(terminal_id, originating_plugin.clone());
        let update_event = Event::CommandPaneOpened(terminal_id, originating_plugin.context);
        let _ = self
            .bus
            .senders
            .send_to_plugin(PluginInstruction::Update(vec![(
                Some(originating_plugin.plugin_id),
                Some(originating_plugin.client_id),
                update_event,
            )]));
    }

    fn apply_run_instruction(
        &mut self,
        run_instruction: Option<Run>,
        default_shell: TerminalAction,
    ) -> Result<Option<(u32, bool, Option<RunCommand>, Result<Box<dyn AsyncReader>>)>> {
        // terminal_id,
        // starts_held,
        // command
        // successfully opened
        if let Some((shell_run, prefill)) = self.prefill_for_resurrected(&run_instruction) {
            let spawned = self.apply_run_instruction(shell_run, default_shell)?;
            if let (Some(prefill), Some((terminal_id, ..))) = (prefill, spawned.as_ref()) {
                let command_line =
                    command_line_for_prompt(&prefill.command.display().to_string(), &prefill.args);
                self.pending_prefills.push((*terminal_id, command_line));
                self.prefilled_runs.insert(*terminal_id, prefill);
            }
            return Ok(spawned);
        }
        let err_context = || format!("failed to apply run instruction");
        let quit_cb = Box::new({
            let senders = self.bus.senders.clone();
            move |pane_id, exit_status, _command| {
                let _ = senders.send_to_screen(ScreenInstruction::ClosePane(
                    pane_id,
                    None,
                    None,
                    exit_status,
                ));
            }
        });

        let originating_plugin = run_instruction.as_ref().and_then(|r| {
            if let Run::Command(run_command) = r {
                run_command.originating_plugin.clone()
            } else {
                None
            }
        });

        match run_instruction {
            Some(Run::Command(mut command)) => {
                let starts_held = command.hold_on_start;
                let hold_on_close = command.hold_on_close;
                let quit_cb = Box::new({
                    let senders = self.bus.senders.clone();
                    move |pane_id, exit_status, command| {
                        if let PaneId::Terminal(terminal_pane_id) = pane_id {
                            if let Some(originating_plugin) = originating_plugin.as_ref() {
                                let update_event = Event::CommandPaneExited(
                                    terminal_pane_id,
                                    exit_status,
                                    originating_plugin.context.clone(),
                                );
                                let _ = senders.send_to_plugin(PluginInstruction::Update(vec![(
                                    Some(originating_plugin.plugin_id),
                                    Some(originating_plugin.client_id),
                                    update_event,
                                )]));
                            }
                        }

                        if hold_on_close {
                            forget_reaped_child(&senders, pane_id);
                            let _ = senders.send_to_screen(ScreenInstruction::HoldPane(
                                pane_id,
                                exit_status,
                                command,
                            ));
                        } else {
                            let _ = senders.send_to_screen(ScreenInstruction::ClosePane(
                                pane_id,
                                None,
                                None,
                                exit_status,
                            ));
                        }
                    }
                });
                if command.cwd.is_none() {
                    if let TerminalAction::RunCommand(cmd) = default_shell {
                        command.cwd = cmd.cwd;
                    }
                }
                let cmd = TerminalAction::RunCommand(command.clone());
                if starts_held {
                    // we don't actually open a terminal in this case, just wait for the user to run it
                    match self
                        .bus
                        .os_input
                        .as_mut()
                        .context("no OS I/O interface found")
                        .with_context(err_context)?
                        .reserve_terminal_id()
                    {
                        Ok(terminal_id) => {
                            Ok(Some((
                                terminal_id,
                                starts_held,
                                Some(command.clone()),
                                Ok(Box::new(NullAsyncReader) as Box<dyn AsyncReader>), // placeholder, never used for held panes
                            )))
                        },
                        Err(e) => Err(e),
                    }
                } else {
                    match self
                        .bus
                        .os_input
                        .as_mut()
                        .context("no OS I/O interface found")
                        .with_context(err_context)?
                        .spawn_terminal(
                            cmd,
                            quit_cb,
                            self.default_editor.clone(),
                            &pane_env_with_origin(&self.pane_env, None),
                        )
                        .with_context(err_context)
                    {
                        Ok((terminal_id, reader, child_pid)) => {
                            if !command_runs_interactive_shell(&command) {
                                self.command_terminal_ids.insert(terminal_id);
                            }
                            if let Some(child_pid) = child_pid {
                                self.id_to_child_pid.insert(terminal_id, child_pid);
                                self.capture_initial_cwd(terminal_id, child_pid);
                            }
                            Ok(Some((
                                terminal_id,
                                starts_held,
                                Some(command.clone()),
                                Ok(reader),
                            )))
                        },
                        Err(err) => {
                            match err.downcast_ref::<ZellijError>() {
                                Some(ZellijError::CommandNotFound { terminal_id, .. }) => Ok(Some(
                                    (*terminal_id, starts_held, Some(command.clone()), Err(err)),
                                )),
                                _ => Err(err),
                            }
                        },
                    }
                }
            },
            Some(Run::Cwd(cwd)) => {
                let starts_held = false; // we do not hold Cwd panes
                let shell = self.get_default_terminal(Some(cwd), Some(default_shell.clone()));
                match self
                    .bus
                    .os_input
                    .as_mut()
                    .context("no OS I/O interface found")
                    .with_context(err_context)?
                    .spawn_terminal(
                        shell,
                        quit_cb,
                        self.default_editor.clone(),
                        &pane_env_with_origin(&self.pane_env, None),
                    )
                    .with_context(err_context)
                {
                    Ok((terminal_id, reader, child_pid)) => {
                        if let Some(child_pid) = child_pid {
                            self.id_to_child_pid.insert(terminal_id, child_pid);
                            self.capture_initial_cwd(terminal_id, child_pid);
                        }
                        Ok(Some((terminal_id, starts_held, None, Ok(reader))))
                    },
                    Err(err) => match err.downcast_ref::<ZellijError>() {
                        Some(ZellijError::CommandNotFound { terminal_id, .. }) => {
                            Ok(Some((*terminal_id, starts_held, None, Err(err))))
                        },
                        _ => Err(err),
                    },
                }
            },
            Some(Run::EditFile(path_to_file, line_number, cwd)) => {
                let starts_held = false; // we do not hold edit panes (for now?)
                match self
                    .bus
                    .os_input
                    .as_mut()
                    .context("no OS I/O interface found")
                    .with_context(err_context)?
                    .spawn_terminal(
                        TerminalAction::OpenFile(OpenFilePayload::new(
                            path_to_file,
                            line_number,
                            cwd,
                        )),
                        quit_cb,
                        self.default_editor.clone(),
                        &pane_env_with_origin(&self.pane_env, None),
                    )
                    .with_context(err_context)
                {
                    Ok((terminal_id, reader, child_pid)) => {
                        self.command_terminal_ids.insert(terminal_id);
                        if let Some(child_pid) = child_pid {
                            self.id_to_child_pid.insert(terminal_id, child_pid);
                            self.capture_initial_cwd(terminal_id, child_pid);
                        }
                        Ok(Some((terminal_id, starts_held, None, Ok(reader))))
                    },
                    Err(err) => match err.downcast_ref::<ZellijError>() {
                        Some(ZellijError::CommandNotFound { terminal_id, .. }) => {
                            Ok(Some((*terminal_id, starts_held, None, Err(err))))
                        },
                        _ => Err(err),
                    },
                }
            },
            None => {
                let starts_held = false;
                match self
                    .bus
                    .os_input
                    .as_mut()
                    .context("no OS I/O interface found")
                    .with_context(err_context)?
                    .spawn_terminal(
                        default_shell.clone(),
                        quit_cb,
                        self.default_editor.clone(),
                        &pane_env_with_origin(&self.pane_env, None),
                    )
                    .with_context(err_context)
                {
                    Ok((terminal_id, reader, child_pid)) => {
                        if let Some(child_pid) = child_pid {
                            self.id_to_child_pid.insert(terminal_id, child_pid);
                            self.capture_initial_cwd(terminal_id, child_pid);
                        }
                        Ok(Some((terminal_id, starts_held, None, Ok(reader))))
                    },
                    Err(err) => match err.downcast_ref::<ZellijError>() {
                        Some(ZellijError::CommandNotFound { terminal_id, .. }) => {
                            Ok(Some((*terminal_id, starts_held, None, Err(err))))
                        },
                        _ => Err(err),
                    },
                }
            },
            // Investigate moving plugin loading to here.
            Some(Run::Plugin(_)) => Ok(None),
        }
    }
    /// `resurrect_commands "prefill"`: the plain shell a resurrected command pane is opened as
    /// instead, and the command line to type at that shell's prompt.
    ///
    /// `None` for anything else - another mode, a command a person's layout names, a pane that is
    /// not a command - which is opened exactly as before. A resurrected command is opened as the
    /// default shell in the command's directory; only an agent's command is typed, so any other
    /// command a snapshot recorded comes back as a shell with nothing typed.
    ///
    /// A known harness is typed as its bare resume, whatever the snapshot recorded: a snapshot
    /// written before nkmk.32 can still hold a launch prompt, which Enter would send again.
    ///
    /// No pane is ever held, so nothing here goes near the held-pane exit path.
    fn prefill_for_resurrected(
        &self,
        run_instruction: &Option<Run>,
    ) -> Option<(Option<Run>, Option<RunCommand>)> {
        if self.resurrect_mode != ResurrectCommands::Prefill {
            return None;
        }
        let Some(Run::Command(command)) = run_instruction else {
            return None;
        };
        if !command.resurrected {
            return None;
        }
        let program = command.command.display().to_string();
        let prefill =
            is_resurrectable_agent(&program, self.resurrect_command_hints.as_ref()).then(|| {
                let mut resume = RunCommand::new(command.command.clone());
                resume.args = builtin_resume_args(&program, &command.args)
                    .unwrap_or_else(|| command.args.clone());
                resume
            });
        Some((command.cwd.clone().map(Run::Cwd), prefill))
    }
    /// The commands `prefill_for_resurrected` set aside, handed to the screen once the panes
    /// they belong to exist. Called right after `ApplyLayout` is sent, which is before any byte
    /// from those panes is read, so the screen holds the text before the shell can draw a prompt.
    fn send_pending_prefills(&mut self) -> Result<()> {
        for (terminal_id, prefill) in self.pending_prefills.drain(..) {
            self.bus
                .senders
                .send_to_screen(ScreenInstruction::PrefillPane(terminal_id, prefill))
                .context("failed to hand a prefill to the screen")?;
        }
        Ok(())
    }
    /// Forget the pid of a child that has been reaped while its pane stays open.
    ///
    /// Only a `hold_on_close` pane gets here: its process exits and the pane waits to be re-run.
    /// The OS is free to hand that pid number to an unrelated process the moment it is reaped, so
    /// a held pane must neither report it as `pane_pid` nor let a signal be delivered to it. A
    /// re-run spawns a fresh process and records the new pid.
    ///
    /// The session its agent held is kept, so the held pane still serializes and lists with it:
    /// see [`HeldPane`]. The pane's pty fd is forgotten too. It closed with the process, and the
    /// next pane opened may be handed the same number - asking it for a foreground process group
    /// would then answer for that pane. A re-run records a fresh fd.
    pub fn forget_child_pid(&mut self, terminal_id: u32) {
        let held = self.freeze_held_pane(terminal_id);
        self.held_panes.insert(terminal_id, held);
        self.id_to_child_pid.remove(&terminal_id);
        self.terminal_foreground_cmds.remove(&terminal_id);
        if let Some(os_input) = self.bus.os_input.as_ref() {
            os_input
                .clear_terminal_id(terminal_id)
                .with_context(|| format!("failed to forget the pty fd of held pane {terminal_id}"))
                .non_fatal();
        }
        // `command_terminal_ids` keeps the pane: it is still a command pane, waiting to re-run
    }
    /// What a pane's agent was last known to hold, taken out of the maps that only describe a
    /// live process.
    fn freeze_held_pane(&mut self, terminal_id: u32) -> HeldPane {
        let osc_agent_session = self
            .osc_agent_sessions
            .remove(&terminal_id)
            .map(|report| report.session_id);
        let agent_env = self
            .terminal_agent_envs
            .remove(&terminal_id)
            .unwrap_or_default();
        let agent_session_source = self
            .agent_env_probes
            .remove(&terminal_id)
            .and_then(|probe| probe.live_session)
            .map(|live| live.source().as_str().to_owned());
        // the id the last tick wrote down, read the way detection reads it - not re-read from the
        // record or the open file, which went with the process
        let env_session_id = self
            .reported_command_for(terminal_id)
            .and_then(|command| agent_detect::detect(command, &agent_env))
            .and_then(|agent| agent.agent_id);
        HeldPane {
            agent_session_id: osc_agent_session.clone().or(env_session_id),
            agent_env,
            agent_session_source,
            osc_agent_session,
        }
    }
    pub fn close_pane(&mut self, id: PaneId) -> Result<()> {
        let err_context = || format!("failed to close for pane {id:?}");
        match id {
            PaneId::Terminal(id) => {
                if let Some(handle) = self.task_handles.remove(&id) {
                    handle.abort();
                }
                if let Some(child_pid) = self.id_to_child_pid.remove(&id) {
                    let err_context = || format!("failed to kill child processes for pane {id}");
                    self.bus
                        .os_input
                        .as_mut()
                        .with_context(err_context)
                        .fatal()
                        .kill(child_pid)
                        .with_context(err_context)
                        .non_fatal();
                }
                self.pane_activity_flags.remove(&id);
                self.held_panes.remove(&id);
                self.terminal_cwds.remove(&id);
                self.terminal_cmds.remove(&id);
                self.terminal_foreground_cmds.remove(&id);
                self.terminals_with_shell_cwd.remove(&id);
                self.resurrect_commands.remove(&id);
                self.prefilled_runs.remove(&id);
                self.origin_pane_ids.remove(&id);
                self.command_terminal_ids.remove(&id);
                self.bus
                    .os_input
                    .as_ref()
                    .context("no OS I/O interface found")
                    .and_then(|os_input| os_input.clear_terminal_id(id))
                    .with_context(err_context)?;
            },
            PaneId::Plugin(pid) => drop(
                self.bus
                    .senders
                    .send_to_plugin(PluginInstruction::Unload(pid)),
            ),
        }
        let _ = self
            .bus
            .senders
            .send_to_background_jobs(BackgroundJob::TrimAllocator);
        Ok(())
    }
    pub fn close_tab(&mut self, ids: Vec<PaneId>) -> Result<()> {
        for id in ids {
            self.close_pane(id)
                .with_context(|| format!("failed to close tab for pane {id:?}"))?;
        }
        Ok(())
    }
    pub fn set_active_pane(&mut self, pane_id: Option<PaneId>, client_id: ClientId) {
        let Some(pane_id) = pane_id else {
            // fork: the client has no pane (it left): its next focus is a first look, not a move
            self.focus_seen.remove(&client_id);
            return;
        };
        let previous = self.active_panes.insert(client_id, pane_id);
        if previous != Some(pane_id) && matches!(pane_id, PaneId::Terminal(_)) {
            self.session_context_pane = Some(pane_id);
            self.report_session_context(ContextTrigger::FocusChanged);
        }
        let seen = self.focus_seen.insert(client_id, pane_id);
        if let (Some(seen), PaneId::Terminal(terminal_id)) = (seen, pane_id) {
            if seen != pane_id {
                self.count_project_focus(terminal_id);
            }
        }
    }
    /// fork: a client moved to `terminal_id`; its project's use is counted on the suggestions
    /// thread, which reads the markers and writes the record, never this one or the screen's.
    fn count_project_focus(&self, terminal_id: u32) {
        let folder = self.terminal_cwds.get(&terminal_id).cloned().or_else(|| {
            self.id_to_child_pid.get(&terminal_id).and_then(|pid| {
                self.bus
                    .os_input
                    .as_ref()
                    .and_then(|os_input| os_input.get_cwd(*pid))
            })
        });
        if let Some(folder) = folder {
            let _ = self
                .bus
                .senders
                .send_to_background_jobs(BackgroundJob::SessionSuggestions(
                    SessionSuggestionsJob::ProjectFocus { folder },
                ));
        }
    }
    fn report_session_context(&self, trigger: ContextTrigger) {
        let Some(PaneId::Terminal(terminal_id)) = self.session_context_pane else {
            return;
        };
        let folder = self.terminal_cwds.get(&terminal_id).cloned().or_else(|| {
            self.id_to_child_pid.get(&terminal_id).and_then(|pid| {
                self.bus
                    .os_input
                    .as_ref()
                    .and_then(|os_input| os_input.get_cwd(*pid))
            })
        });
        let _ = self
            .bus
            .senders
            .send_to_background_jobs(BackgroundJob::SessionSuggestions(
                SessionSuggestionsJob::FocusedPaneContext { folder, trigger },
            ));
    }
    pub fn rerun_command_in_pane(
        &mut self,
        pane_id: PaneId,
        mut run_command: RunCommand,
    ) -> Result<()> {
        let err_context = || format!("failed to rerun command in pane {:?}", pane_id);

        match pane_id {
            PaneId::Terminal(id) => {
                if let Some(originating_plugins) = self.originating_plugins.get(&id) {
                    run_command.originating_plugin = Some(originating_plugins.clone());
                }
                let _ = self.task_handles.remove(&id); // if all is well, this shouldn't be here
                let _ = self.id_to_child_pid.remove(&id); // if all is wlel, this shouldn't be here
                                                          // a re-run is a new process with a session of its own
                self.held_panes.remove(&id);

                let hold_on_close = run_command.hold_on_close;
                let command_text = run_command.to_string();
                let originating_plugin = Arc::new(run_command.originating_plugin.clone());
                let quit_cb = Box::new({
                    let senders = self.bus.senders.clone();
                    move |pane_id, exit_status, command| {
                        if let PaneId::Terminal(pane_id) = pane_id {
                            if let Some(originating_plugin) = originating_plugin.as_ref() {
                                let update_event = Event::CommandPaneExited(
                                    pane_id,
                                    exit_status,
                                    originating_plugin.context.clone(),
                                );
                                let _ = senders.send_to_plugin(PluginInstruction::Update(vec![(
                                    Some(originating_plugin.plugin_id),
                                    Some(originating_plugin.client_id),
                                    update_event,
                                )]));
                            }
                        }
                        if hold_on_close {
                            forget_reaped_child(&senders, pane_id);
                            let _ = senders.send_to_screen(ScreenInstruction::HoldPane(
                                pane_id,
                                exit_status,
                                command,
                            ));
                        } else {
                            let _ = senders.send_to_screen(ScreenInstruction::ClosePane(
                                pane_id,
                                None,
                                None,
                                exit_status,
                            ));
                        }
                    }
                });
                let pane_env =
                    pane_env_with_origin(&self.pane_env, self.origin_pane_ids.get(&id).copied());
                let (reader, child_pid): (Box<dyn AsyncReader>, Option<u32>) = self
                    .bus
                    .os_input
                    .as_mut()
                    .context("no OS I/O interface found")
                    .and_then(|os_input| {
                        os_input.re_run_command_in_terminal(id, run_command, quit_cb, &pane_env)
                    })
                    .with_context(err_context)?;
                let activity_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let terminal_bytes = async_runtime().spawn({
                    let err_context =
                        |pane_id| format!("failed to run async task for pane {pane_id:?}");
                    let senders = self.bus.senders.clone();
                    let debug_to_file = self.debug_to_file;
                    let activity_flag = activity_flag.clone();
                    async move {
                        TerminalBytes::new(id, reader, senders, debug_to_file, activity_flag)
                            .listen()
                            .await
                            .with_context(|| err_context(pane_id))
                            .fatal();
                    }
                });

                self.task_handles.insert(id, terminal_bytes);
                self.pane_activity_flags.insert(id, activity_flag);
                // a re-run is always a command, including one that started held and never ran
                self.command_terminal_ids.insert(id);
                if let Some(child_pid) = child_pid {
                    self.id_to_child_pid.insert(id, child_pid);
                    self.capture_initial_cwd(id, child_pid);
                }
                let _ = self.bus.senders.send_to_screen(
                    ScreenInstruction::AttentionCommandPaneStarted(
                        PaneId::Terminal(id),
                        Some(command_text),
                    ),
                );
                if let Some(originating_plugin) = self.originating_plugins.get(&id) {
                    self.bus
                        .senders
                        .send_to_plugin(PluginInstruction::Update(vec![(
                            Some(originating_plugin.plugin_id),
                            Some(originating_plugin.client_id),
                            Event::CommandPaneReRun(id, originating_plugin.context.clone()),
                        )]))
                        .with_context(err_context)?;
                }
                Ok(())
            },
            _ => Err(anyhow!("cannot respawn plugin panes")).with_context(err_context),
        }
    }
    pub fn set_resurrect_command(
        &mut self,
        terminal_id: u32,
        resurrect: Option<ResurrectCommand>,
    ) -> std::result::Result<(), String> {
        if !self.id_to_child_pid.contains_key(&terminal_id) {
            return Err(format!("Terminal pane terminal_{} not found", terminal_id));
        }
        match resurrect {
            Some(resurrect) => {
                self.resurrect_commands.insert(terminal_id, resurrect);
            },
            None => {
                self.resurrect_commands.remove(&terminal_id);
            },
        }
        Ok(())
    }
    pub fn populate_session_layout_metadata(
        &mut self,
        session_layout_metadata: &mut SessionLayoutMetadata,
    ) {
        let terminal_ids = session_layout_metadata.all_terminal_ids();
        let mut terminal_ids_to_commands: HashMap<u32, Vec<String>> = HashMap::new();
        let mut terminal_ids_to_cwds: HashMap<u32, PathBuf> = HashMap::new();

        let pids: Vec<_> = terminal_ids
            .iter()
            .filter_map(|id| self.id_to_child_pid.get(&id))
            .copied()
            .collect();
        let (pids_to_cwds, pids_to_cmds) = self
            .bus
            .os_input
            .as_ref()
            .map(|os_input| os_input.get_cwds(pids))
            .unwrap_or_default();
        let panes: Vec<(u32, u32)> = terminal_ids
            .iter()
            .filter_map(|id| self.id_to_child_pid.get(id).map(|pid| (*id, *pid)))
            .collect();
        // a pane whose process is its own command is asked about that process, not about the
        // newest of its children: an agent run as a command pane would otherwise be recorded as
        // one of its MCP servers or tool shells
        let command_terminal_ids = session_layout_metadata.command_terminal_ids();
        let (command_panes, shell_panes): (Vec<(u32, u32)>, Vec<(u32, u32)>) = panes
            .iter()
            .partition(|(id, _)| command_terminal_ids.contains(id));
        let foreground_cmds = self
            .bus
            .os_input
            .as_ref()
            .map(|os_input| {
                let post_hook = &self.post_command_discovery_hook;
                let mut cmds = os_input.get_foreground_cmds(&shell_panes, post_hook);
                cmds.extend(os_input.get_foreground_cmds_of_commands(&command_panes, post_hook));
                cmds
            })
            .unwrap_or_default();

        let mut explicit_overrides: HashMap<u32, Vec<String>> = HashMap::new();
        for terminal_id in terminal_ids {
            let process_id = self.id_to_child_pid.get(&terminal_id);
            let cwd = process_id.and_then(|pid| pids_to_cwds.get(pid));
            let cmd_sysinfo = process_id.and_then(|pid| pids_to_cmds.get(pid));
            let cmd_foreground = foreground_cmds.get(&terminal_id);
            if let Some(cmd) = cmd_foreground {
                terminal_ids_to_commands.insert(terminal_id, cmd.clone());
            } else if let Some(cmd) = cmd_sysinfo {
                terminal_ids_to_commands.insert(terminal_id, cmd.clone());
            }
            if let Some(cwd) = cwd {
                terminal_ids_to_cwds.insert(terminal_id, cwd.clone());
            }
            if let Some(resurrect) = self.resurrect_commands.get(&terminal_id) {
                let mut command_line = vec![resurrect.command.to_string_lossy().into_owned()];
                command_line.extend(resurrect.args.iter().cloned());
                explicit_overrides.insert(terminal_id, command_line.clone());
                terminal_ids_to_commands.insert(terminal_id, command_line);
                if let Some(cwd) = &resurrect.cwd {
                    terminal_ids_to_cwds.insert(terminal_id, cwd.clone());
                }
            }
        }
        session_layout_metadata.update_default_shell(default_shell_from(&self.pane_env));
        session_layout_metadata.update_terminal_commands(terminal_ids_to_commands);
        session_layout_metadata.update_terminal_cwds(terminal_ids_to_cwds);
        session_layout_metadata.update_default_editor(&self.default_editor);
        session_layout_metadata.detect_editor_panes();
        self.apply_resurrect_command_hints(session_layout_metadata, &panes);
        // fork: a restored pane whose resume line is still waiting at its prompt is recorded as
        // that agent command, not as the idle shell it runs
        session_layout_metadata.record_pending_prefills(&self.prefilled_runs);
        // fork: an explicit `set-resurrect-command` wins over the fork's hints, agent pinning and
        // `resurrect_commands` mode, so it is written again after them
        if !explicit_overrides.is_empty() {
            session_layout_metadata.update_terminal_commands(explicit_overrides);
        }
    }
    /// Rewrites the commands `resurrect_command_hints` applies to, once the commands themselves
    /// have been discovered, records every known agent as its bare resume, and in an agents-only
    /// `resurrect_commands` mode drops every command that is not an agent's.
    ///
    /// It runs here, in the pty thread, because this is the thread that knows a pane's pid - and
    /// last, after the rest of discovery, so that it decides against the command that would
    /// otherwise have been recorded.
    ///
    /// Three passes, in this order. The configured hints run first, as they always have. Every
    /// known agent is then pinned to its live session and recorded as its bare resume, in every
    /// mode, so the live id replaces whatever the hint read from a stale environment and a launch
    /// prompt is never recorded. The agents-only filter runs last, on the commands the first two
    /// produced.
    fn apply_resurrect_command_hints(
        &mut self,
        session_layout_metadata: &mut SessionLayoutMetadata,
        panes: &[(u32, u32)],
    ) {
        let hints = self
            .resurrect_command_hints
            .as_ref()
            .filter(|hints| !hints.is_empty());
        let agents_only = self.resurrect_mode.agents_only();
        // a known agent is recorded as its bare resume in every mode, `"all"` included: its argv
        // can carry a launch prompt, which a restore would send again as a new turn
        if hints.is_none() && !agents_only && !session_layout_metadata.runs_a_known_agent() {
            return;
        }
        let terminal_ids_to_pids: HashMap<u32, u32> = panes.iter().copied().collect();
        // one process-table read for the whole session, not one per pane
        let process_tree = ProcessTree::read();
        if let Some(hints) = hints {
            session_layout_metadata.apply_resurrect_command_hints(hints, |terminal_id, var| {
                terminal_ids_to_pids
                    .get(&terminal_id)
                    .and_then(|pid| process_tree.find_env(*pid, var))
            });
        }
        // every known agent is pinned to the session it holds now, in every mode; one with no
        // session found is recorded with the bare resume of the id its argv names, or its
        // picker - never its newest session
        let claude_dir = claude_sessions_dir();
        let osc_sessions: HashMap<u32, String> = self
            .osc_agent_sessions
            .iter()
            .map(|(terminal_id, report)| (*terminal_id, report.session_id.clone()))
            .collect();
        // a held pane has no process to ask, but keeps the session its agent held
        let held_sessions: HashMap<u32, (String, String)> = self
            .held_panes
            .iter()
            .filter_map(|(terminal_id, held)| {
                let session_id = held.agent_session_id.clone()?;
                Some((*terminal_id, (session_id, held.session_source().to_owned())))
            })
            .collect();
        let mut misses: HashMap<u32, String> = HashMap::new();
        session_layout_metadata.pin_live_agent_sessions(|terminal_id, kind, _command| {
            if let Some(session_id) = osc_sessions.get(&terminal_id) {
                log::debug!(
                    "resurrect: terminal {} records {}'s session {} (session_source: osc)",
                    terminal_id,
                    kind,
                    session_id
                );
                return Some(Some(session_id.clone()));
            }
            let Some(pid) = terminal_ids_to_pids.get(&terminal_id) else {
                if let Some((session_id, source)) = held_sessions.get(&terminal_id) {
                    log::debug!(
                        "resurrect: held terminal {} records {}'s session {} (session_source: {})",
                        terminal_id,
                        kind,
                        session_id,
                        source
                    );
                    return Some(Some(session_id.clone()));
                }
                misses.insert(terminal_id, format!("the pane has no process ({})", kind));
                return Some(None);
            };
            match process_tree.own_session(
                *pid,
                kind,
                claude_dir.as_deref(),
                open_files_of,
                process_env,
            ) {
                Ok(own) => {
                    log::debug!(
                        "resurrect: terminal {} records {}'s session {} (session_source: {})",
                        terminal_id,
                        kind,
                        own.id,
                        own.live.source().as_str()
                    );
                    Some(Some(own.id))
                },
                Err(miss) => {
                    misses.insert(terminal_id, format!("{} ({})", miss, kind));
                    Some(None)
                },
            }
        });
        for (terminal_id, miss) in &misses {
            if self.resume_misses.get(terminal_id) != Some(miss) {
                log::warn!(
                    "resurrect: terminal {} has no session id: {}; it is recorded with its \
                     picker unless its argv names a session by id (session_source: \
                     picker-fallback)",
                    terminal_id,
                    miss
                );
            }
        }
        self.resume_misses = misses;
        if agents_only {
            session_layout_metadata.keep_only_agent_commands(hints);
        }
        // fork: a kept launch flag that only repeats the harness's configured default is not
        // recorded, so a resume line does not carry a machine's house flags
        // never the developer's own settings under test
        let home = if cfg!(test) {
            None
        } else {
            std::env::var_os("HOME").map(PathBuf::from)
        };
        session_layout_metadata.drop_flags_repeating_defaults(|harness| {
            zellij_utils::agent_relaunch::read_config_default(harness, home.as_deref())
        });
    }
    pub fn fill_plugin_cwd(
        &self,
        should_float: Option<bool>,
        should_open_in_place: bool, // should be opened in place
        close_replaced_pane: bool,  // close_replaced_pane
        pane_title: Option<String>, // pane title
        mut run: RunPluginOrAlias,
        tab_index: usize,                   // tab index
        pane_id_to_replace: Option<PaneId>, // pane id to replace if this is to be opened "in-place"
        client_id: ClientId,
        size: Size,
        skip_cache: bool,
        cwd: Option<PathBuf>,
        should_focus_plugin: Option<bool>,
        floating_pane_coordinates: Option<FloatingPaneCoordinates>,
        completion_tx: Option<NotificationEnd>,
    ) -> Result<()> {
        let get_focused_cwd = || {
            self.active_panes
                .get(&client_id)
                .and_then(|pane| match pane {
                    PaneId::Plugin(plugin_id) => self.plugin_cwds.get(plugin_id).cloned(),
                    PaneId::Terminal(id) => {
                        // Try to get CWD from OS, fall back to cached value
                        self.id_to_child_pid
                            .get(id)
                            .and_then(|&pid| {
                                self.bus
                                    .os_input
                                    .as_ref()
                                    .and_then(|input| input.get_cwd(pid))
                            })
                            .or_else(|| self.terminal_cwds.get(id).cloned())
                    },
                })
        };

        let cwd = cwd.or_else(get_focused_cwd);
        let focused_plugin_id = self
            .active_panes
            .get(&client_id)
            .and_then(|pane| match pane {
                PaneId::Plugin(plugin_id) => Some(*plugin_id),
                _ => None,
            });

        if let RunPluginOrAlias::Alias(alias) = &mut run {
            let cwd = get_focused_cwd();
            alias.set_caller_cwd_if_not_set(cwd);
        }
        self.bus.senders.send_to_plugin(PluginInstruction::Load(
            should_float,
            should_open_in_place,
            close_replaced_pane,
            pane_title,
            run,
            Some(tab_index),
            pane_id_to_replace,
            client_id,
            size,
            cwd,
            focused_plugin_id,
            skip_cache,
            should_focus_plugin,
            floating_pane_coordinates,
            completion_tx,
        ))?;
        Ok(())
    }
    fn capture_initial_cwd(&mut self, terminal_id: u32, child_pid: u32) {
        if let Some(os_input) = self.bus.os_input.as_ref() {
            if let Some(cwd) = os_input.get_cwd(child_pid) {
                self.terminal_cwds.insert(terminal_id, cwd);
            }
        }
    }

    /// The once-a-second tick: refresh what the active panes are doing, then tell Screen.
    pub fn update_and_report_cwds(&mut self) {
        self.refresh_cwds_and_commands();
        self.expire_osc_agent_sessions();
        self.refresh_agent_identities();
        self.drop_osc_reports_agy_has_left();
        self.report_pane_process_info();
    }

    /// Read any coding agent's session id out of the panes' processes.
    ///
    /// Agent detection asks only about panes whose OWN command already matched a harness - which
    /// is a string compare against a cache this tick already filled, not a probe - and then only
    /// for the session-id variable names of the harness that matched. A session with no agent
    /// pane in it therefore reads nothing, and the process table is not touched at all.
    ///
    /// A known live record avoids another walk until its process exits.
    /// Claude checks cached record metadata each tick; other missing identities retry every
    /// [`AGENT_ENV_RETRY_TICKS`]. Record changes refresh names without another process walk.
    ///
    /// The variable lives on a process the shell started, not on the shell, so this walks down
    /// from the pane's own child - the same problem `resurrect_command_hints` solves, and the same
    /// code solving it.
    fn refresh_agent_identities(&mut self) {
        let mut agent_panes: Vec<(u32, u32, &'static AgentHarness)> = if self.detect_agents {
            self.id_to_child_pid
                .iter()
                .filter_map(|(terminal_id, child_pid)| {
                    let harness = self
                        .reported_command_for(*terminal_id)
                        .and_then(|command| command.first())
                        .and_then(|argv0| agent_detect::harness_for_command(argv0))?;
                    Some((*terminal_id, *child_pid, harness))
                })
                .collect()
        } else {
            Vec::new()
        };
        let panes: Vec<(u32, u32, bool)> = agent_panes
            .iter()
            .map(|(id, pid, _)| (*id, *pid, self.command_terminal_ids.contains(id)))
            .collect();
        let roots = self
            .bus
            .os_input
            .as_ref()
            .map(|input| input.get_foreground_pids(&panes))
            .unwrap_or_default();
        for (terminal_id, child_pid, _) in &mut agent_panes {
            *child_pid = agent_identity_root(*child_pid, roots.get(terminal_id).copied());
        }
        // a pane that closed, or stopped running a harness, keeps neither an answer nor a record of
        // having been asked - and detection being turned off empties both, which is the same thing
        let is_agent_pane =
            |terminal_id: &u32| agent_panes.iter().any(|(id, _, _)| id == terminal_id);
        self.terminal_agent_envs
            .retain(|terminal_id, _| is_agent_pane(terminal_id));
        self.agent_env_probes
            .retain(|terminal_id, _| is_agent_pane(terminal_id));

        self.agent_record_cache
            .retain(|terminal_id, _| is_agent_pane(terminal_id));

        let sessions_dir = agent_panes
            .iter()
            .any(|(_, _, harness)| harness.kind == CLAUDE)
            .then(claude_sessions_dir)
            .flatten();

        // the panes worth a walk this tick, and a tick counted against the ones that are not
        let mut to_probe: Vec<(u32, u32, &'static AgentHarness)> = Vec::new();
        for (terminal_id, child_pid, harness) in &agent_panes {
            if let Some(probe) = self.agent_env_probes.get_mut(terminal_id) {
                if !probe.needs_identity_walk(*child_pid, harness.kind) {
                    probe.ticks_since_probe = probe.ticks_since_probe.saturating_add(1);
                    if probe.live_session.is_none() {
                        continue;
                    }
                    let session_id = self
                        .agent_record_cache
                        .entry(*terminal_id)
                        .or_default()
                        .refresh(*child_pid, probe.live_session.as_ref().unwrap());
                    if let Some(session_id) = session_id {
                        let envs = self.terminal_agent_envs.entry(*terminal_id).or_default();
                        envs.insert(claude_identity_key(harness), session_id);
                        envs.insert(AGENT_KIND.to_owned(), harness.kind.to_owned());
                        continue;
                    }
                    if harness.kind == CLAUDE
                        && self
                            .agent_record_cache
                            .get(terminal_id)
                            .map_or(false, |cache| cache.key.is_some())
                    {
                        // Keep the verified process handle while a missing record waits for a rewrite.
                        let fallback = self.agent_record_cache[terminal_id].env_fallback.clone();
                        if fallback.is_empty() {
                            self.terminal_agent_envs.remove(terminal_id);
                        } else {
                            self.terminal_agent_envs.insert(*terminal_id, fallback);
                        }
                        continue;
                    }
                    // that agent has exited or moved on: what the pane runs now is a new question
                }
            }
            to_probe.push((*terminal_id, *child_pid, *harness));
        }

        if to_probe.is_empty() {
            return;
        }
        let process_tree = ProcessTree::read();
        for (terminal_id, child_pid, harness) in to_probe {
            let identity_vars = agent_detect::identity_env_names_for(harness);
            let mut found = process_tree.find_all_envs(child_pid, &identity_vars);
            let env_fallback = found.clone();
            // an identity variable is frozen in each child at its spawn, so after a `/clear` it
            // names the first session; the agent's own record or open session file names the one
            // it holds now, and wins
            let live_session = match process_tree.own_session_checked(
                child_pid,
                harness.kind,
                sessions_dir.as_deref(),
                open_files_of,
                process_env,
                crate::resurrect_hints::live_claude_process,
            ) {
                Ok(own) => {
                    found.insert(claude_identity_key(harness), own.id);
                    // the id is this harness's: a nested agent's AGENT_KIND must not disown it
                    found.insert(AGENT_KIND.to_owned(), harness.kind.to_owned());
                    Some(own.live)
                },
                Err(miss) => {
                    log::debug!(
                        "agents: no {} session for terminal {} (pid {}): {}",
                        harness.kind,
                        terminal_id,
                        child_pid,
                        miss
                    );
                    if harness.kind == CLAUDE
                        && crate::resurrect_hints::live_claude_process(child_pid)
                    {
                        // Track a verified foreground Claude before its SessionStart record appears.
                        let process_dir = crate::resurrect_hints::claude_sessions_dir_for(
                            process_env(child_pid, "CLAUDE_CONFIG_DIR").map(Into::into),
                            process_env(child_pid, "HOME").map(Into::into),
                        );
                        let dir = sessions_dir
                            .as_ref()
                            .filter(|_| {
                                std::env::var_os("ZELLIJ_CLAUDE_SESSIONS_DIR")
                                    .map_or(false, |override_dir| !override_dir.is_empty())
                            })
                            .cloned()
                            .or(process_dir)
                            .or_else(|| sessions_dir.clone());
                        dir.map(|dir| LiveSession::ClaudeRecord {
                            pid: child_pid,
                            dir,
                        })
                    } else {
                        None
                    }
                },
            };
            if let Some(live) = live_session.as_ref() {
                let cached_id = self
                    .agent_record_cache
                    .entry(terminal_id)
                    .or_default()
                    .refresh(child_pid, live);
                if matches!(live, LiveSession::ClaudeRecord { .. }) {
                    self.agent_record_cache
                        .get_mut(&terminal_id)
                        .unwrap()
                        .env_fallback = env_fallback.clone();
                    found = env_fallback;
                    if let Some(id) = cached_id {
                        found.insert(claude_identity_key(harness), id);
                        found.insert(AGENT_KIND.to_owned(), harness.kind.to_owned());
                    }
                }
            } else {
                self.agent_record_cache.remove(&terminal_id);
            }
            self.agent_env_probes.insert(
                terminal_id,
                AgentEnvProbe {
                    child_pid,
                    kind: harness.kind.to_owned(),
                    found: !found.is_empty() && (harness.kind != CLAUDE || live_session.is_some()),
                    ticks_since_probe: 0,
                    live_session,
                },
            );
            if found.is_empty() {
                self.terminal_agent_envs.remove(&terminal_id);
            } else {
                self.terminal_agent_envs.insert(terminal_id, found);
            }
        }
    }

    /// The command this tick would report for a pane: its foreground process, or its shell.
    ///
    /// The one place that rule is written down, so agent detection and the report below cannot
    /// disagree about what a pane is running.
    fn reported_command_for(&self, terminal_id: u32) -> Option<&Vec<String>> {
        self.terminal_foreground_cmds
            .get(&terminal_id)
            .filter(|cmd| !cmd.is_empty())
            .or_else(|| self.terminal_cmds.get(&terminal_id))
            .filter(|cmd| !cmd.is_empty())
    }

    /// Screen holds no pid, cwd or command of its own - it is told, from these caches, every tick.
    ///
    /// The whole map goes every time rather than only the panes that were active, because Screen
    /// stamps every `PaneInfo` it builds and a pane that has been quiet for an hour still has a
    /// pid. Claude names also read their live process records on this tick.
    ///
    /// A map equal to the last one sent is dropped instead: an idle session would otherwise wake
    /// the screen thread once a second forever to tell it nothing. `detect_agents` is compared
    /// alongside it, because a config reload that flips the option changes nothing in the map and
    /// would otherwise never reach Screen on an idle session.
    fn report_pane_process_info(&mut self) {
        let mut process_info: HashMap<u32, PaneProcessInfo> = self
            .id_to_child_pid
            .keys()
            .copied()
            .map(|terminal_id| {
                let command = self.reported_command_for(terminal_id).cloned();
                let agent_env = self
                    .terminal_agent_envs
                    .get(&terminal_id)
                    .cloned()
                    .unwrap_or_default();
                let agent_session_source = self
                    .agent_env_probes
                    .get(&terminal_id)
                    .and_then(|probe| probe.live_session.as_ref())
                    .filter(|live| {
                        !matches!(live, LiveSession::ClaudeRecord { .. })
                            || self
                                .agent_record_cache
                                .get(&terminal_id)
                                .and_then(|cache| cache.session_id.as_ref())
                                .is_some()
                    })
                    .map(|live| live.source().as_str().to_owned());
                let osc_agent_session = self.osc_agent_session(terminal_id).map(str::to_owned);
                let claude_record = self.agent_env_probes.get(&terminal_id).and_then(|probe| {
                    match probe.live_session.as_ref() {
                        Some(LiveSession::ClaudeRecord { pid, dir }) => Some((*pid, dir.clone())),
                        _ => None,
                    }
                });
                (
                    terminal_id,
                    PaneProcessInfo {
                        pid: self.id_to_child_pid.get(&terminal_id).copied(),
                        cwd: self.terminal_cwds.get(&terminal_id).cloned(),
                        command,
                        agent_env,
                        agent_name: self
                            .agent_record_cache
                            .get(&terminal_id)
                            .and_then(|cache| cache.name.clone()),
                        agent_session_source,
                        osc_agent_session,
                        claude_record,
                    },
                )
            })
            .collect();
        // a held pane has no process: no pid and no command, but its cwd and its agent's session
        for (terminal_id, held) in &self.held_panes {
            if self.id_to_child_pid.contains_key(terminal_id) {
                continue;
            }
            process_info.insert(
                *terminal_id,
                PaneProcessInfo {
                    pid: None,
                    cwd: self.terminal_cwds.get(terminal_id).cloned(),
                    command: None,
                    agent_env: held.agent_env.clone(),
                    agent_name: None,
                    agent_session_source: held.agent_session_source.clone(),
                    osc_agent_session: held.osc_agent_session.clone(),
                    claude_record: None,
                },
            );
        }
        if process_info == self.last_reported_process_info
            && self.last_reported_detect_agents == Some(self.detect_agents)
            && self.last_reported_pane_frame_agent_name == Some(self.pane_frame_agent_name)
        {
            return;
        }
        self.last_reported_process_info = process_info.clone();
        self.last_reported_detect_agents = Some(self.detect_agents);
        self.last_reported_pane_frame_agent_name = Some(self.pane_frame_agent_name);
        let _ = self
            .bus
            .senders
            .send_to_screen(ScreenInstruction::UpdatePaneProcessInfo {
                process_info,
                detect_agents: self.detect_agents,
                pane_frame_agent_name: self.pane_frame_agent_name,
            });
    }

    fn refresh_cwds_and_commands(&mut self) {
        use std::sync::atomic::Ordering;

        let active_terminal_ids: Vec<u32> = self
            .id_to_child_pid
            .keys()
            .copied()
            .filter(|id| {
                self.pane_activity_flags
                    .get(id)
                    .map(|f| f.swap(false, Ordering::Relaxed))
                    .unwrap_or(false)
            })
            .collect();

        if active_terminal_ids.is_empty() && !self.detect_agents {
            return;
        }

        let pids: Vec<_> = active_terminal_ids
            .iter()
            .filter_map(|id| self.id_to_child_pid.get(id))
            .copied()
            .collect();

        let (pids_to_cwds, pids_to_cmds) = self
            .bus
            .os_input
            .as_ref()
            .map(|os_input| os_input.get_cwds(pids))
            .unwrap_or_default();

        for terminal_id in &active_terminal_ids {
            let process_id = self.id_to_child_pid.get(terminal_id);
            let cwd = process_id.and_then(|pid| pids_to_cwds.get(pid));

            let cwd = cwd.filter(|_| !self.terminals_with_shell_cwd.contains(terminal_id));
            if let Some(cwd) = cwd {
                if self.terminal_cwds.get(terminal_id) != Some(cwd) {
                    let pane_id = PaneId::Terminal(*terminal_id);
                    let focused_client_ids: Vec<ClientId> = self
                        .active_panes
                        .iter()
                        .filter(|(_, active_pane)| *active_pane == &pane_id)
                        .map(|(client_id, _)| *client_id)
                        .collect();
                    let _ = self
                        .bus
                        .senders
                        .send_to_plugin(PluginInstruction::Update(vec![(
                            None,
                            None,
                            Event::CwdChanged(pane_id.into(), cwd.clone(), focused_client_ids),
                        )]));
                    self.notify_event_subscribers_of_cwd(pane_id, cwd);
                    self.terminal_cwds.insert(*terminal_id, cwd.clone());
                    if self.session_context_pane == Some(pane_id) {
                        self.report_session_context(ContextTrigger::FolderChanged);
                    }
                }
                self.terminal_cwds.insert(*terminal_id, cwd.clone());
            }

            let cmd = process_id.and_then(|pid| pids_to_cmds.get(pid));
            if let Some(cmd) = cmd {
                self.terminal_cmds.insert(*terminal_id, cmd.clone());
            }
        }

        // Detection discovers silent foreground jobs on every tick. CWD stays activity-driven.
        let command_terminal_ids: Vec<u32> = if self.detect_agents {
            self.id_to_child_pid.keys().copied().collect()
        } else {
            active_terminal_ids.clone()
        };
        let panes: Vec<(u32, u32)> = command_terminal_ids
            .iter()
            .filter_map(|id| self.id_to_child_pid.get(id).map(|pid| (*id, *pid)))
            .collect();
        // the same split serialization makes: a command pane is asked about its own process, so
        // an agent run as one is reported as itself, not as one of its MCP servers or tool shells
        let (command_panes, shell_panes): (Vec<(u32, u32)>, Vec<(u32, u32)>) = panes
            .iter()
            .partition(|(id, _)| self.command_terminal_ids.contains(id));
        let foreground_cmds = self
            .bus
            .os_input
            .as_ref()
            .map(|os_input| {
                let post_hook = &self.post_command_discovery_hook;
                let mut cmds = os_input.get_foreground_cmds(&shell_panes, post_hook);
                cmds.extend(os_input.get_foreground_cmds_of_commands(&command_panes, post_hook));
                cmds
            })
            .unwrap_or_default();

        for terminal_id in &command_terminal_ids {
            let foreground_cmd: Vec<String> = foreground_cmds
                .get(terminal_id)
                .cloned()
                .unwrap_or_default();
            if !active_terminal_ids.contains(terminal_id) {
                let is_agent = |command: Option<&Vec<String>>| {
                    command
                        .and_then(|argv| argv.first())
                        .and_then(|argv0| agent_detect::harness_for_command(argv0))
                        .is_some()
                };
                // Preserve output-driven updates for quiet non-agent commands.
                if !is_agent(Some(&foreground_cmd))
                    && !is_agent(self.reported_command_for(*terminal_id))
                {
                    continue;
                }
            }

            if self.terminal_foreground_cmds.get(terminal_id) != Some(&foreground_cmd) {
                let pane_id = PaneId::Terminal(*terminal_id);
                let focused_client_ids: Vec<ClientId> = self
                    .active_panes
                    .iter()
                    .filter(|(_, active_pane)| *active_pane == &pane_id)
                    .map(|(client_id, _)| *client_id)
                    .collect();
                if foreground_cmd.is_empty()
                    && self.session_context_pane == Some(pane_id)
                    && !self.terminals_with_prompt_markers.contains(terminal_id)
                {
                    self.report_session_context(ContextTrigger::PromptReturned);
                }
                let (command, is_foreground) = if foreground_cmd.is_empty() {
                    let shell_cmd = self
                        .terminal_cmds
                        .get(terminal_id)
                        .cloned()
                        .unwrap_or_default();
                    (shell_cmd, false)
                } else {
                    (foreground_cmd.clone(), true)
                };
                let _ =
                    self.bus
                        .senders
                        .send_to_screen(ScreenInstruction::AttentionForegroundChanged(
                            pane_id,
                            if foreground_cmd.is_empty() {
                                None
                            } else {
                                Some(foreground_cmd.join(" "))
                            },
                        ));
                let _ = self
                    .bus
                    .senders
                    .send_to_screen(ScreenInstruction::NotifyEventSubscribers(
                        CliEvent::PaneCommandChanged {
                            pane_id: pane_id.into(),
                            tab_id: None,
                            command: command.clone(),
                            is_foreground,
                        },
                    ));
                let _ = self
                    .bus
                    .senders
                    .send_to_plugin(PluginInstruction::Update(vec![(
                        None,
                        None,
                        Event::CommandChanged(
                            pane_id.into(),
                            command,
                            is_foreground,
                            focused_client_ids,
                        ),
                    )]));
                self.terminal_foreground_cmds
                    .insert(*terminal_id, foreground_cmd);
            }
        }
    }

    pub fn reconfigure(
        &mut self,
        default_editor: Option<PathBuf>,
        post_command_discovery_hook: Option<String>,
        pane_env: PaneEnv,
        resurrect_command_hints: Option<ResurrectCommandHints>,
        resurrect_commands: Option<ResurrectCommands>,
        detect_agents: Option<bool>,
    ) {
        self.default_editor = default_editor;
        self.post_command_discovery_hook = post_command_discovery_hook;
        self.pane_env = pane_env;
        self.resurrect_command_hints = resurrect_command_hints;
        self.resurrect_mode = resurrect_commands.unwrap_or(ResurrectCommands::All);
        self.detect_agents = detect_agents.unwrap_or(DETECT_AGENTS_DEFAULT);
        self.add_session_id_to_pane_env();
    }

    pub fn set_session_id(&mut self, session_id: &str) {
        self.session_id = (!session_id.is_empty()).then(|| session_id.to_owned());
        self.add_session_id_to_pane_env();
    }

    fn add_session_id_to_pane_env(&mut self) {
        if let Some(session_id) = &self.session_id {
            self.pane_env.insert(
                zellij_utils::envs::SESSION_ID_ENV_KEY.to_owned(),
                Some(session_id.clone()),
            );
        }
    }

    fn notify_event_subscribers_of_cwd(&self, pane_id: PaneId, cwd: &Path) {
        let _ = self
            .bus
            .senders
            .send_to_screen(ScreenInstruction::NotifyEventSubscribers(
                CliEvent::PaneCwdChanged {
                    pane_id: pane_id.into(),
                    tab_id: None,
                    cwd: cwd.display().to_string(),
                },
            ));
    }

    /// An agent told us its session directly, on its own pane. An empty id clears the report.
    pub fn note_agent_session_from_osc(&mut self, terminal_id: u32, session_id: String) {
        if session_id.is_empty() {
            self.osc_agent_sessions.remove(&terminal_id);
            return;
        }
        log::debug!(
            "agents: terminal {} reported its agent session {} (session_source: osc)",
            terminal_id,
            session_id
        );
        self.osc_agent_sessions.insert(
            terminal_id,
            OscAgentSession {
                session_id,
                child_pid: self.id_to_child_pid.get(&terminal_id).copied(),
                seen_agent: false,
            },
        );
    }

    /// Drops every `OSC 1337` report whose pane closed, was respawned, or went back to its shell
    /// after running an agent. See [`OscAgentSession`].
    fn expire_osc_agent_sessions(&mut self) {
        let mut sessions = std::mem::take(&mut self.osc_agent_sessions);
        sessions.retain(|terminal_id, report| {
            let runs_an_agent = self
                .reported_command_for(*terminal_id)
                .and_then(|command| command.first())
                .map_or(false, |argv0| {
                    agent_detect::harness_for_command(argv0).is_some()
                });
            let holds = report.still_holds(
                self.id_to_child_pid.get(terminal_id).copied(),
                runs_an_agent,
            );
            if !holds {
                log::debug!(
                    "agents: terminal {} no longer runs the agent that reported session {}",
                    terminal_id,
                    report.session_id
                );
            }
            holds
        });
        self.osc_agent_sessions = sessions;
    }

    /// agy fires `SessionStart` only for a new conversation: not on `--conversation`, and not on
    /// an in-app `/resume`. So its `OSC 1337` report can name a conversation it has since left,
    /// while the presence lock it holds names the one it is in now. A report that differs from
    /// that lock is dropped, so `list-agents` and serialization read the lock. The same holds for
    /// every harness whose session source is an open file, a config row's included.
    fn drop_osc_reports_agy_has_left(&mut self) {
        let left: Vec<u32> = self
            .osc_agent_sessions
            .iter()
            .filter_map(|(terminal_id, report)| {
                let probe = self.agent_env_probes.get(terminal_id)?;
                if !matches!(probe.live_session, Some(LiveSession::OpenFile { .. })) {
                    return None;
                }
                let held = self
                    .terminal_agent_envs
                    .get(terminal_id)?
                    .get(agent_detect::AGENT_SESSION_ID)?;
                (held != &report.session_id).then_some(*terminal_id)
            })
            .collect();
        for terminal_id in left {
            if let Some(report) = self.osc_agent_sessions.remove(&terminal_id) {
                log::debug!(
                    "agents: terminal {}'s agy left the session it reported ({}); its presence \
                     lock names the one it holds",
                    terminal_id,
                    report.session_id
                );
            }
        }
    }

    /// The session the pane's agent reported over `OSC 1337`, if that report still holds.
    fn osc_agent_session(&self, terminal_id: u32) -> Option<&str> {
        self.osc_agent_sessions
            .get(&terminal_id)
            .map(|report| report.session_id.as_str())
    }

    /// A shell told us its cwd directly, so we do not have to read it off the process.
    ///
    /// This used to clear the pane's activity flag, on the reasoning that the cwd was now known and
    /// needed no probing. But that flag gates the whole tick for the pane, command discovery
    /// included - so a shell emitting OSC 7 at every prompt could starve its own `pane_command` of
    /// refreshes. The flag says "this pane produced output", which is still true, and the cost of
    /// leaving it set is one cwd read the tick would have done for any active pane anyway.
    pub fn notify_cwd_from_osc7(&mut self, terminal_id: u32, path: PathBuf) {
        self.terminals_with_shell_cwd.insert(terminal_id);

        if self.terminal_cwds.get(&terminal_id) != Some(&path) {
            let pane_id = PaneId::Terminal(terminal_id);
            let focused_client_ids: Vec<ClientId> = self
                .active_panes
                .iter()
                .filter(|(_, active_pane)| *active_pane == &pane_id)
                .map(|(client_id, _)| *client_id)
                .collect();
            let _ = self
                .bus
                .senders
                .send_to_plugin(PluginInstruction::Update(vec![(
                    None,
                    None,
                    Event::CwdChanged(pane_id.into(), path.clone(), focused_client_ids),
                )]));
            self.notify_event_subscribers_of_cwd(pane_id, &path);
            self.terminal_cwds.insert(terminal_id, path);
            if self.session_context_pane == Some(pane_id) {
                self.report_session_context(ContextTrigger::FolderChanged);
            }
        }
    }

    pub fn send_sigint_to_pane(&self, pane_id: PaneId) {
        let err_context = || format!("failed to send SIGINT to pane {:?}", pane_id);

        match pane_id {
            PaneId::Terminal(terminal_id) => {
                if let Some(&child_pid) = self.id_to_child_pid.get(&terminal_id) {
                    self.bus
                        .os_input
                        .as_ref()
                        .context("no OS I/O interface found")
                        .and_then(|os_input| os_input.send_sigint(child_pid))
                        .with_context(err_context)
                        .non_fatal();
                } else {
                    log::warn!("Terminal pane {} not found or not running", terminal_id);
                }
            },
            PaneId::Plugin(plugin_id) => {
                log::warn!("Cannot send SIGINT to plugin pane {}", plugin_id);
            },
        }
    }

    pub fn send_sigkill_to_pane(&self, pane_id: PaneId) {
        let err_context = || format!("failed to send SIGKILL to pane {:?}", pane_id);

        match pane_id {
            PaneId::Terminal(terminal_id) => {
                if let Some(&child_pid) = self.id_to_child_pid.get(&terminal_id) {
                    self.bus
                        .os_input
                        .as_ref()
                        .context("no OS I/O interface found")
                        .and_then(|os_input| os_input.force_kill(child_pid))
                        .with_context(err_context)
                        .non_fatal();
                } else {
                    log::warn!("Terminal pane {} not found or not running", terminal_id);
                }
            },
            PaneId::Plugin(plugin_id) => {
                log::warn!("Cannot send SIGKILL to plugin pane {}", plugin_id);
            },
        }
    }

    pub fn get_pane_pid(&self, pane_id: PaneId) -> GetPanePidResponse {
        match pane_id {
            PaneId::Terminal(terminal_id) => {
                if let Some(&child_pid) = self.id_to_child_pid.get(&terminal_id) {
                    GetPanePidResponse::Ok(child_pid as i32)
                } else {
                    GetPanePidResponse::Err(format!(
                        "Terminal pane {} not found or not running",
                        terminal_id
                    ))
                }
            },
            PaneId::Plugin(plugin_id) => {
                GetPanePidResponse::Err(format!("Cannot get PID for plugin pane {}", plugin_id))
            },
        }
    }
    pub fn get_pane_running_command(&self, pane_id: PaneId) -> GetPaneRunningCommandResponse {
        match pane_id {
            PaneId::Terminal(terminal_id) => {
                if let Some(&child_pid) = self.id_to_child_pid.get(&terminal_id) {
                    // Query OS for current running command
                    if let Some(os_input) = self.bus.os_input.as_ref() {
                        // First, try to get the foreground command (e.g., nvim running in bash)
                        let foreground_cmds = os_input.get_foreground_cmds(
                            &[(terminal_id, child_pid)],
                            &self.post_command_discovery_hook,
                        );
                        let cmd_foreground = foreground_cmds.get(&terminal_id);

                        // If no foreground command, fall back to the shell itself
                        let (_cwds, cmds) = os_input.get_cwds(vec![child_pid]);
                        let cmd_sysinfo = cmds.get(&child_pid);

                        if let Some(command_args) = cmd_foreground {
                            GetPaneRunningCommandResponse::Ok(command_args.clone())
                        } else if let Some(command_args) = cmd_sysinfo {
                            GetPaneRunningCommandResponse::Ok(command_args.clone())
                        } else {
                            GetPaneRunningCommandResponse::Err(format!(
                                "Could not retrieve running command for terminal pane {}",
                                terminal_id
                            ))
                        }
                    } else {
                        GetPaneRunningCommandResponse::Err("OS input not available".to_string())
                    }
                } else {
                    GetPaneRunningCommandResponse::Err(format!(
                        "Terminal pane {} not found or not running",
                        terminal_id
                    ))
                }
            },
            PaneId::Plugin(plugin_id) => GetPaneRunningCommandResponse::Err(format!(
                "Cannot get running command for plugin pane {}",
                plugin_id
            )),
        }
    }
    pub fn get_pane_cwd(&self, pane_id: PaneId) -> GetPaneCwdResponse {
        match pane_id {
            PaneId::Terminal(terminal_id) => {
                if let Some(&child_pid) = self.id_to_child_pid.get(&terminal_id) {
                    // Query OS for current working directory
                    if let Some(os_input) = self.bus.os_input.as_ref() {
                        let (cwds, _cmds) = os_input.get_cwds(vec![child_pid]);
                        if let Some(cwd) = cwds.get(&child_pid) {
                            GetPaneCwdResponse::Ok(cwd.clone())
                        } else {
                            GetPaneCwdResponse::Err(format!(
                                "Could not retrieve CWD for terminal pane {}",
                                terminal_id
                            ))
                        }
                    } else {
                        GetPaneCwdResponse::Err("OS input not available".to_string())
                    }
                } else {
                    GetPaneCwdResponse::Err(format!(
                        "Terminal pane {} not found or not running",
                        terminal_id
                    ))
                }
            },
            PaneId::Plugin(plugin_id) => {
                GetPaneCwdResponse::Err(format!("Cannot get CWD for plugin pane {}", plugin_id))
            },
        }
    }
}

/// How long the session teardown waits for hung-up pane shells before it resorts to SIGKILL.
const PANE_KILL_ESCALATION: std::time::Duration = std::time::Duration::from_millis(200);
const PANE_KILL_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);

impl Drop for Pty {
    fn drop(&mut self) {
        // The session is going away, so every pane goes with it. `close_pane` SIGHUPs the shell
        // alone; signal the process group first so the shell's own children are hung up too, and
        // escalate to SIGKILL for whatever ignores it. Without this the server can outlive its
        // own teardown by minutes, still parenting the shells it was told to kill.
        let child_pids: Vec<u32> = self.id_to_child_pid.values().copied().collect();
        if let Some(os_input) = self.bus.os_input.as_ref() {
            for pid in &child_pids {
                let _ = os_input.kill_group(*pid, false);
            }
        }

        let child_ids: Vec<u32> = self.id_to_child_pid.keys().copied().collect();
        for id in child_ids {
            self.close_pane(PaneId::Terminal(id))
                .with_context(|| format!("failed to close pane for pid {id}"))
                .fatal();
        }

        if let Some(os_input) = self.bus.os_input.as_ref() {
            let deadline = std::time::Instant::now() + PANE_KILL_ESCALATION;
            while std::time::Instant::now() < deadline {
                if !child_pids.iter().any(|pid| os_input.is_process_alive(*pid)) {
                    return;
                }
                std::thread::sleep(PANE_KILL_POLL_INTERVAL);
            }
            for pid in child_pids {
                if os_input.is_process_alive(pid) {
                    let _ = os_input.kill_group(pid, true);
                    let _ = os_input.force_kill(pid);
                }
            }
        }
    }
}

/// Tell the pty thread that a held pane's child was reaped, so it stops holding the pid.
///
/// This runs on the thread that reaped the child, which owns none of the pty thread's state, so
/// it goes back as an instruction. See `Pty::forget_child_pid` for why it matters.
fn forget_reaped_child(senders: &ThreadSenders, pane_id: PaneId) {
    if let PaneId::Terminal(terminal_id) = pane_id {
        let _ = senders.send_to_pty(PtyInstruction::ChildProcessExited(terminal_id));
    }
}

fn send_command_not_found_to_screen(
    senders: ThreadSenders,
    terminal_id: u32,
    run_command: RunCommand,
) -> Result<()> {
    let err_context = || format!("failed to send command_not_fount for terminal {terminal_id}");
    senders
        .send_to_screen(ScreenInstruction::PtyBytes(
            terminal_id,
            format!("Command not found: {}\n\rIf you were including arguments as part of the command, try including them as 'args' instead.", run_command.command.display())
                .as_bytes()
                .to_vec(),
        ))
        .with_context(err_context)?;
    senders
        .send_to_screen(ScreenInstruction::HoldPane(
            PaneId::Terminal(terminal_id),
            Some(2),
            run_command.clone(),
        ))
        .with_context(err_context)?;
    Ok(())
}

/// Splits a request for the default shell in a given folder (`new-pane --cwd` without a
/// command, when no default shell is configured) into no action and that folder.
///
/// The pane then gets the title and the record of what it runs that any new pane gets, rather
/// than those of a command pane with an empty command.
fn take_default_shell_cwd(
    terminal_action: Option<TerminalAction>,
) -> (Option<TerminalAction>, Option<PathBuf>) {
    match terminal_action {
        Some(TerminalAction::RunCommand(command)) if command.requests_default_shell() => {
            (None, command.cwd)
        },
        terminal_action => (terminal_action, None),
    }
}

pub fn get_default_shell() -> PathBuf {
    default_shell_from(&PaneEnv::new())
}

#[cfg(not(windows))]
pub fn default_shell_from(pane_env: &PaneEnv) -> PathBuf {
    shell_from_env_or_passwd(
        env_value(pane_env, "SHELL").as_deref(),
        shell_from_passwd_entry,
    )
}

/// Which shell a pane gets: what the environment says, else what the passwd database says, else
/// `/bin/sh`.
///
/// The middle step is the one that matters here. A launcher - a launch agent, a systemd user unit -
/// is not a login shell and hands the server no SHELL, and the server hands its own environment to
/// every pane it spawns. Falling straight to `/bin/sh` there gives EVERY pane of a
/// launcher-created session a bare `sh`: no prompt, no aliases, none of the rc chain, while the
/// session itself looks perfectly up. The passwd entry is where the user's shell is written down,
/// and it is right whether or not anything exported it. Only reached when the config sets no
/// `default_shell`, which already answers this for anyone who has set one.
#[cfg(not(windows))]
fn shell_from_env_or_passwd(
    env_shell: Option<&str>,
    from_passwd: impl Fn() -> Option<PathBuf>,
) -> PathBuf {
    if let Some(shell) = env_shell.filter(|shell| !shell.is_empty()) {
        return PathBuf::from(shell);
    }
    if let Some(shell) = from_passwd() {
        log::info!("Cannot read SHELL env, using the shell from this user's passwd entry");
        return shell;
    }
    log::warn!("Cannot read SHELL env, falling back to use /bin/sh");
    PathBuf::from("/bin/sh")
}

/// The login shell recorded for this uid, if the passwd database has one.
///
/// `libc::getpwuid_r` rather than `nix`: this crate builds nix without the feature flags that would
/// expose the passwd functions, the same reason `zellij_utils::shared::short_hostname` calls
/// `libc::gethostname` directly. Deliberately quiet - every failure here is answered by the
/// /bin/sh the caller already had.
#[cfg(not(windows))]
fn shell_from_passwd_entry() -> Option<PathBuf> {
    use std::ffi::CStr;

    let mut passwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let mut buffer = vec![0u8; 1024];
    let found = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut passwd,
            buffer.as_mut_ptr() as *mut libc::c_char,
            buffer.len(),
            &mut result,
        )
    };
    // a zero return with a null result is "no such user", which is not an error and not a shell
    if found != 0 || result.is_null() || passwd.pw_shell.is_null() {
        return None;
    }
    let shell = unsafe { CStr::from_ptr(passwd.pw_shell) }.to_str().ok()?;
    // an empty pw_shell means "the system default", which is the /bin/sh the caller falls back to
    (!shell.is_empty()).then(|| PathBuf::from(shell))
}

#[cfg(windows)]
pub fn default_shell_from(pane_env: &PaneEnv) -> PathBuf {
    if let Some(shell) = env_value(pane_env, "SHELL") {
        return PathBuf::from(shell);
    }
    PathBuf::from(env_value(pane_env, "COMSPEC").unwrap_or_else(|| {
        log::warn!("Cannot read SHELL or COMSPEC env, falling back to use cmd.exe");
        "cmd.exe".to_string()
    }))
}

#[cfg(test)]
#[path = "./unit/pty_tests.rs"]
mod pty_tests;
