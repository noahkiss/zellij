//! Which panes are running a coding agent, and which agent each one is.
//!
//! The question this answers is "send that to the develop agent" - resolving a harness by name
//! instead of by pane number. It is deliberately the cheap half of that: a pane's argv and a
//! handful of environment variables, matched against a table. Nothing here talks to the operating
//! system, and nothing here crosses the plugin API.
//!
//! Detection is two-phase, and the split is what lets it run by default:
//!
//! * **Phase one is free.** A pane's command is already recorded for every terminal pane, whatever
//!   the configuration says. Matching its basename against [`harnesses`] costs a string compare,
//!   so "which panes run an agent" needs no work from the operating system at all.
//! * **Phase two runs only for a pane phase one already matched.** A harness's own session id
//!   lives in the environment of the pane's processes, and reading that means walking the process
//!   subtree. A session with no agent panes therefore pays nothing.
//!
//! The identity variables in the table are best effort, and a harness that does not export the
//! name written here is still detected - by its command, with no id. That is what
//! [`PaneAgent::source`] reports, so a reader can tell an id that is missing from an id that was
//! never looked for.
//!
//! This module is pure data on purpose. It is built for wasm along with the rest of
//! `zellij-utils`' ungated half, so it must never reach for a platform API; the process walk that
//! feeds it lives in the server, behind that gate.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::data::{AgentListEntry, ListAgentsResponse, PaneListEntry};

/// One coding-agent harness: how to recognise it, and where it keeps its session id.
///
/// The built-in rows are [`BUILTIN_HARNESSES`]. A `harness` block in the config changes one or
/// adds one; every reader goes through [`harnesses`], which returns the merged table
/// ([`crate::harness_config`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHarness {
    /// The name reported to a reader: `claude`, `opencode`, `pi`, `codex`, `agy`.
    pub kind: &'static str,
    /// Matched against the BASENAME of the pane's recorded command, exactly. `claude` matches a
    /// pane running `claude` and one running `/opt/homebrew/bin/claude`, and does not match
    /// `claude-code`. Same rule as a resurrect hint's `match`, for the same reason.
    pub match_commands: &'static [&'static str],
    /// Environment variables that carry this harness's own session id, most specific first. The
    /// first one set to a non-empty value in the pane's process subtree wins.
    ///
    /// Best effort: a harness absent from this list, or one that renamed its variable, is still
    /// detected by command alone.
    pub identity_env: &'static [&'static str],
    /// What a session id of this harness looks like. A restart relaunches a restored pane only
    /// when its resume line names an id that matches; `None` means it never relaunches one, and
    /// the pane stays prefilled. How a session is resumed by id is the harness's row in
    /// [`crate::resurrect_command_hints::BUILTIN_AGENT_RESUMES`].
    pub session_id_pattern: Option<SessionIdPattern>,
    /// The launch flags a recorded resume line keeps, read from the live argv. Every other word
    /// is dropped: a flag not listed here, its value, and any positional word. Only a flag with no
    /// value or with a value from a fixed list is ever listed: never a path or free text.
    pub keep_flags: &'static [KeepFlag],
    /// Where the harness keeps the default that a kept flag may only repeat. A kept flag that
    /// says what this default already says is dropped from the recorded line.
    pub config_default: Option<ConfigDefault>,
    /// Words in the live argv that mean the agent runs headless (`claude -p`): such a pane is
    /// never relaunched.
    pub headless_words: &'static [&'static str],
    /// What to type at the agent's prompt to make it exit cleanly, so its own exit hooks run:
    /// `session restart --quit-agents`. `None` for a harness with no known quit command.
    pub quit_input: Option<&'static str>,
    /// Where the server reads the session the agent is in NOW. `None` means nowhere: a restart
    /// never relaunches such a pane, and it stays prefilled.
    pub session_source: Option<HarnessSessionSource>,
    /// Where this row came from: built in, or a config `harness` block.
    pub origin: HarnessOrigin,
}

/// Where the server reads the session a harness's agent is in now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessSessionSource {
    /// An identity variable in the pane's processes ([`AgentHarness::identity_env`]).
    Env,
    /// The id the agent was started with, in its argv (the resume row's `id_words`).
    Argv,
    /// claude's per-process record, `sessions/<pid>.json`. Built in only.
    ClaudeRecord,
    /// The `rollout-*-<uuid>.jsonl` a codex process holds open. Built in only.
    CodexRollout,
    /// The one file a process of the pane holds open whose path ends in this pattern. `{}` in the
    /// pattern is the session id, `*` matches any run of characters within one path component:
    /// `presence/{}.lock`. A process holding several such files is a miss, not a guess.
    OpenFile(&'static str),
}

impl HarnessSessionSource {
    /// The source as `setup --harness-map` and the config spell it.
    pub fn describe(&self) -> String {
        match self {
            HarnessSessionSource::Env => "env".to_owned(),
            HarnessSessionSource::Argv => "argv".to_owned(),
            HarnessSessionSource::ClaudeRecord => "record".to_owned(),
            HarnessSessionSource::CodexRollout => "open-file rollout-*-{uuid}.jsonl".to_owned(),
            HarnessSessionSource::OpenFile(pattern) => format!("open-file {}", pattern),
        }
    }
}

/// The session id an open file names, by an [`HarnessSessionSource::OpenFile`] pattern: the text
/// `{}` stands for, when the last components of `path` match the pattern's components. `*` matches
/// any run of characters within one component. With `shape`, the id must have it; without, any
/// non-empty text does.
///
/// `presence/{}.lock` names `<uuid>` in `.../presence/<uuid>.lock`, and nothing in
/// `.../conversations/<uuid>.db`.
pub fn open_file_session_id(
    pattern: &str,
    path: &std::path::Path,
    shape: Option<&SessionIdPattern>,
) -> Option<String> {
    use std::path::Component;
    let globs: Vec<&str> = pattern.split('/').filter(|part| !part.is_empty()).collect();
    let mut names: Vec<&str> = path
        .components()
        .rev()
        .take(globs.len())
        .map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    if names.len() != globs.len() {
        return None;
    }
    names.reverse();
    let accept = |id: &str| !id.is_empty() && shape.map_or(true, |shape| shape.matches(id));
    let mut found = None;
    for (glob, name) in globs.iter().zip(names) {
        let tokens = glob_tokens(glob);
        if !glob_matches(&tokens, name, &accept, &mut found) {
            return None;
        }
    }
    found
}

enum GlobToken<'a> {
    Literal(&'a str),
    Any,
    Id,
}

fn glob_tokens(glob: &str) -> Vec<GlobToken<'_>> {
    let mut tokens = Vec::new();
    let mut rest = glob;
    loop {
        let star = rest.find('*');
        let id = rest.find(crate::resurrect_command_hints::HINT_PLACEHOLDER);
        let (at, token, width) = match (star, id) {
            (Some(star), Some(id)) if id < star => (id, GlobToken::Id, 2),
            (Some(star), _) => (star, GlobToken::Any, 1),
            (None, Some(id)) => (id, GlobToken::Id, 2),
            (None, None) => break,
        };
        if at > 0 {
            tokens.push(GlobToken::Literal(&rest[..at]));
        }
        tokens.push(token);
        rest = &rest[at + width..];
    }
    if !rest.is_empty() {
        tokens.push(GlobToken::Literal(rest));
    }
    tokens
}

fn glob_matches(
    tokens: &[GlobToken<'_>],
    name: &str,
    accept: &dyn Fn(&str) -> bool,
    found: &mut Option<String>,
) -> bool {
    let Some((token, rest)) = tokens.split_first() else {
        return name.is_empty();
    };
    match token {
        GlobToken::Literal(literal) => name
            .strip_prefix(literal)
            .map_or(false, |name| glob_matches(rest, name, accept, found)),
        GlobToken::Any | GlobToken::Id => {
            let ends = name
                .char_indices()
                .map(|(at, _)| at)
                .chain(std::iter::once(name.len()));
            for end in ends {
                let (head, tail) = name.split_at(end);
                let is_id = matches!(token, GlobToken::Id);
                if is_id && !accept(head) {
                    continue;
                }
                if glob_matches(rest, tail, accept, found) {
                    if is_id {
                        *found = Some(head.to_owned());
                    }
                    return true;
                }
            }
            false
        },
    }
}

/// Where a harness row came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessOrigin {
    /// This build's own row, unchanged.
    BuiltIn,
    /// A built-in row that a config `harness` block of the same kind changed.
    BuiltInChangedByConfig,
    /// A row only a config `harness` block defines.
    Config,
}

impl HarnessOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            HarnessOrigin::BuiltIn => "built in",
            HarnessOrigin::BuiltInChangedByConfig => "built in, changed by config",
            HarnessOrigin::Config => "config",
        }
    }
}

/// The shape of a harness's session id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionIdPattern {
    /// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`, hex digits of either case.
    Uuid,
    /// A fixed prefix, then between `min` and `max` ASCII letters and digits.
    Token {
        prefix: &'static str,
        min: usize,
        max: usize,
    },
}

impl SessionIdPattern {
    /// Whether `id` has this shape.
    pub fn matches(&self, id: &str) -> bool {
        match self {
            SessionIdPattern::Uuid => {
                id.len() == 36
                    && id.char_indices().all(|(i, c)| match i {
                        8 | 13 | 18 | 23 => c == '-',
                        _ => c.is_ascii_hexdigit(),
                    })
            },
            SessionIdPattern::Token { prefix, min, max } => {
                id.strip_prefix(prefix).map_or(false, |rest| {
                    (*min..=*max).contains(&rest.len())
                        && rest.chars().all(|c| c.is_ascii_alphanumeric())
                })
            },
        }
    }
}

/// One launch flag a recorded resume line keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepFlag {
    /// The long spelling, which is the one recorded.
    pub flag: &'static str,
    /// A short spelling that is read as the same flag, recorded as `flag`.
    pub short: Option<&'static str>,
    pub value: FlagValue,
    /// Whether the flag turns off the harness's permission checks. A relaunch says so.
    pub bypass: Bypass,
    /// When the flag only repeats the harness's configured default, and is dropped.
    pub repeats_default: RepeatsDefault,
}

/// The value a kept flag takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagValue {
    /// None: a boolean flag.
    None,
    /// One word, which must be one of these. A flag with any other value is dropped with it.
    OneOf(&'static [&'static str]),
    /// One word of comma-separated items, each one of these.
    ListOf(&'static [&'static str]),
}

/// Whether a kept flag turns off the harness's permission checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bypass {
    No,
    /// The flag itself does.
    Always,
    /// The flag does with this value.
    WithValue(&'static str),
}

/// When a kept flag says only what the harness's configured default already says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatsDefault {
    Never,
    /// A flag with no value, when the configured default is this value.
    WhenConfigIs(&'static str),
    /// A valued flag, when its value is the configured default.
    WhenValueIsConfig,
}

/// A harness's configured default, as one string in a JSON file under the home directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigDefault {
    /// The file, relative to the home directory.
    pub file: &'static str,
    /// The dotted path to a string in it: `permissions.defaultMode`.
    pub key: &'static str,
    /// The value under which the harness runs with no permission checks.
    pub bypass_value: Option<&'static str>,
}

const CLAUDE_KEEP_FLAGS: &[KeepFlag] = &[
    KeepFlag {
        flag: "--dangerously-skip-permissions",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::Always,
        repeats_default: RepeatsDefault::WhenConfigIs("bypassPermissions"),
    },
    KeepFlag {
        flag: "--allow-dangerously-skip-permissions",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--permission-mode",
        short: None,
        value: FlagValue::OneOf(&[
            "acceptEdits",
            "auto",
            "bypassPermissions",
            "manual",
            "dontAsk",
            "plan",
        ]),
        bypass: Bypass::WithValue("bypassPermissions"),
        repeats_default: RepeatsDefault::WhenValueIsConfig,
    },
    KeepFlag {
        flag: "--model",
        short: None,
        value: FlagValue::OneOf(&["fable", "opus", "sonnet", "haiku"]),
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--effort",
        short: None,
        value: FlagValue::OneOf(&["low", "medium", "high", "xhigh", "max"]),
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--safe-mode",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--strict-mcp-config",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--setting-sources",
        short: None,
        value: FlagValue::ListOf(&["user", "project", "local"]),
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
];

const CODEX_KEEP_FLAGS: &[KeepFlag] = &[
    KeepFlag {
        flag: "--dangerously-bypass-approvals-and-sandbox",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::Always,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--sandbox",
        short: Some("-s"),
        value: FlagValue::OneOf(&["read-only", "workspace-write", "danger-full-access"]),
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--ask-for-approval",
        short: Some("-a"),
        value: FlagValue::OneOf(&["untrusted", "on-failure", "on-request", "never"]),
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--search",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
];

/// The shared variable every harness's start hook exports, from nkmk.31: the harness's own native
/// session id. Read first, for every harness. See the agent-session contract (`zellij setup
/// --agent-hooks`).
pub const AGENT_SESSION_ID: &str = "AGENT_SESSION_ID";

/// The harness that exported [`AGENT_SESSION_ID`]: `claude`, `codex`, `pi`, `opencode` or `agy`. When it
/// names another harness than the one detected - a pane running codex whose process tree carries
/// a nested claude's variables - the shared id is not this pane's and is ignored.
pub const AGENT_KIND: &str = "AGENT_KIND";

/// Every harness this build recognises with no config: the defaults [`harnesses`] starts from.
///
/// Order matters only in that the first match wins, and the commands do not overlap.
pub const BUILTIN_HARNESSES: &[AgentHarness] = &[
    AgentHarness {
        kind: "claude",
        match_commands: &["claude"],
        identity_env: &[
            AGENT_SESSION_ID,
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_SESSION_ID",
        ],
        session_id_pattern: Some(SessionIdPattern::Uuid),
        keep_flags: CLAUDE_KEEP_FLAGS,
        config_default: Some(ConfigDefault {
            file: ".claude/settings.json",
            key: "permissions.defaultMode",
            bypass_value: Some("bypassPermissions"),
        }),
        headless_words: &["-p", "--print"],
        quit_input: Some("/exit"),
        session_source: Some(HarnessSessionSource::ClaudeRecord),
        origin: HarnessOrigin::BuiltIn,
    },
    AgentHarness {
        kind: "opencode",
        match_commands: &["opencode"],
        identity_env: &[AGENT_SESSION_ID, "OPENCODE_SESSION_ID", "OPENCODE_SESSION"],
        session_id_pattern: Some(SessionIdPattern::Token {
            prefix: "ses_",
            min: 20,
            max: 40,
        }),
        keep_flags: &[],
        config_default: None,
        headless_words: &["run"],
        quit_input: Some("/exit"),
        session_source: Some(HarnessSessionSource::Env),
        origin: HarnessOrigin::BuiltIn,
    },
    AgentHarness {
        kind: "codex",
        match_commands: &["codex"],
        identity_env: &[AGENT_SESSION_ID, "CODEX_SESSION_ID", "CODEX_THREAD_ID"],
        session_id_pattern: Some(SessionIdPattern::Uuid),
        keep_flags: CODEX_KEEP_FLAGS,
        config_default: None,
        headless_words: &["exec", "e"],
        quit_input: Some("/quit"),
        session_source: Some(HarnessSessionSource::CodexRollout),
        origin: HarnessOrigin::BuiltIn,
    },
    // `pi` is a short name that something else could plausibly own. It is matched anyway - a false
    // positive costs a wrong row in `list-agents`, which the command column makes obvious - but it
    // is the reason this table matches whole basenames and never substrings.
    AgentHarness {
        kind: "pi",
        match_commands: &["pi"],
        identity_env: &[AGENT_SESSION_ID, "PI_SESSION_ID"],
        session_id_pattern: Some(SessionIdPattern::Uuid),
        keep_flags: &[],
        config_default: None,
        headless_words: &["-p", "--print"],
        quit_input: Some("/quit"),
        session_source: Some(HarnessSessionSource::Env),
        origin: HarnessOrigin::BuiltIn,
    },
    // Antigravity's terminal agent. The Homebrew cask installs an `agy` wrapper that execs an
    // executable named `antigravity`, so a pane can record either name. It exports no session
    // variable of its own; its id is the conversation UUID, which only the shared variable or the
    // agent-sessions registry carries.
    AgentHarness {
        kind: "agy",
        match_commands: &["agy", "antigravity"],
        identity_env: &[AGENT_SESSION_ID],
        session_id_pattern: Some(SessionIdPattern::Uuid),
        keep_flags: &[],
        config_default: None,
        headless_words: &["-p", "--print"],
        quit_input: Some("/exit"),
        session_source: Some(HarnessSessionSource::OpenFile(AGY_PRESENCE_LOCK)),
        origin: HarnessOrigin::BuiltIn,
    },
];

/// The presence lock agy 1.5.20 holds open for the conversation it is in, and only that one:
/// from the first message, or from start-up on `--conversation`, and swapped on `/new` and an
/// in-app `/resume`. Its `conversations/<uuid>.db` is no such handle: it closes when the
/// conversation goes idle, and an old one stays open for a while after a `/resume`.
pub const AGY_PRESENCE_LOCK: &str = "presence/{}.lock";

/// Every harness this process recognises: [`BUILTIN_HARNESSES`] with the config's `harness`
/// blocks applied. The one accessor every reader goes through.
pub fn harnesses() -> &'static [AgentHarness] {
    &crate::harness_config::table().harnesses
}

/// The row for `kind`, if this process knows that harness.
pub fn harness_of_kind(kind: &str) -> Option<&'static AgentHarness> {
    harnesses().iter().find(|harness| harness.kind == kind)
}

/// Every variable that names one agent's session: the shared contract's `AGENT_SESSION_ID` and
/// `AGENT_KIND`, and each harness's own identity variables from [`harnesses`].
///
/// A session this binary creates drops all of them, whatever the config says. Each one describes
/// the one agent whose pane created the session, and a new session hands its server's environment
/// to every pane. The detection reads these from a pane's process tree, the pane's shell first, so
/// a leaked one would name the creator's session for every agent started in the new session.
///
/// Derived from the table, so a harness added to it is dropped too. A variable detection does not
/// read, such as `CLAUDECODE`, is left to `session_restart_drop_env`.
pub fn agent_identity_env_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = std::iter::once(AGENT_KIND)
        .chain(
            harnesses()
                .iter()
                .flat_map(|harness| harness.identity_env.iter().copied()),
        )
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Whether the process asking is a coding agent, read from its own environment by `var`.
///
/// The names are [`agent_identity_env_names`]: the shared `AGENT_SESSION_ID` and `AGENT_KIND`, and
/// each harness's own session variable. An empty value does not count. A session this binary
/// creates drops every one of them, so a person's shell in a session an agent started is not taken
/// for the agent.
pub fn caller_is_agent(var: impl Fn(&str) -> Option<String>) -> bool {
    agent_identity_env_names()
        .into_iter()
        .any(|name| var(name).map_or(false, |value| !value.is_empty()))
}

/// What was found running in a pane.
///
/// Carried on the CLI-only [`crate::data::PaneListEntry`], never on `PaneInfo`: the consumer is the
/// command line and the MCP server, and the plugin contract costs too much for what it would add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneAgent {
    /// The harness: `claude`, `opencode`, `codex`, `pi` or `agy`.
    pub kind: String,
    /// The live messaging name; unknown names stay null.
    #[serde(default)]
    pub name: Option<String>,
    /// The harness's own session id, if it exports one this build knows to look for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// What the answer rests on: `command` when only the pane's argv matched, `command+env` when
    /// an identity variable was found as well.
    ///
    /// A reader that needs to know whether `agent_id: null` means "not exported" or "not looked
    /// for" reads this rather than guessing.
    pub source: String,
    /// Where `agent_id` came from, from nkmk.31: `record` (claude's own session record),
    /// `open-file` (the session file codex holds open), `env` (an identity variable), `argv` (the
    /// id the agent was started with), or `picker-fallback` when nothing named the session and a
    /// restored pane would open the agent's picker. See [`with_session_source`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_source: Option<String>,
}

/// fork addition: the last coding agent a pane ran, once the agent has left and its shell is back.
///
/// Kept by the session until another agent runs in the pane or the pane closes; a restart forgets
/// it. CLI-only, like [`PaneAgent`]: it rides on [`crate::data::PaneListEntry`] and never on
/// `PaneInfo`. `zellij action resume-line` prints `resume`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneLastAgent {
    /// The harness: `claude`, `opencode`, `codex`, `pi` or `agy`.
    pub kind: String,
    /// The session the agent last held, when one was known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// The command line that resumes that session, kept launch flags included: the line a
    /// reopened pane is prefilled with. Absent when `agent_id` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
}

/// The harness a recorded command belongs to, or `None` for a command that is not one.
///
/// `command` is argv0, path and all.
pub fn harness_for_command(command: &str) -> Option<&'static AgentHarness> {
    let name = basename(command);
    harnesses()
        .iter()
        .find(|harness| harness.match_commands.contains(&name))
}

/// The environment variable names to ask the process walk for, for a pane that matched `harness`.
///
/// One harness's names, not every harness's. The walk stops as soon as it has found everything it
/// was asked for, so asking for the union would mean a pane running `claude` could never satisfy
/// the walk - `codex`'s variables are not going to be there - and every descendant of every agent
/// pane would be read in full, every time. Asking only for the two names that could be there lets
/// the walk stop at the process that has them.
pub fn identity_env_names_for(harness: &AgentHarness) -> Vec<String> {
    let mut names: Vec<String> = harness
        .identity_env
        .iter()
        .chain(std::iter::once(&AGENT_KIND))
        .map(|name| (*name).to_owned())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The agent running in a pane, from its command and whatever identity variables were read for it.
///
/// `command` is the pane's recorded argv; an empty one is not an agent. `env` holds only the
/// identity variables - never the pane's whole environment, which is not read.
pub fn detect(command: &[String], env: &BTreeMap<String, String>) -> Option<PaneAgent> {
    let harness = harness_for_command(command.first()?)?;
    // the shared id belongs to whichever harness AGENT_KIND names; another harness's is not ours
    let kind_disowns_shared_id = env
        .get(AGENT_KIND)
        .map_or(false, |kind| !kind.is_empty() && kind != harness.kind);
    // an exported but empty variable is not an identity: it proves nothing a reader can use, and
    // reporting `agent_id: ""` would read as a real answer
    let agent_id = harness
        .identity_env
        .iter()
        .filter(|name| !(kind_disowns_shared_id && **name == AGENT_SESSION_ID))
        .find_map(|name| env.get(*name).filter(|value| !value.is_empty()))
        .cloned();
    let source = if agent_id.is_some() {
        "command+env"
    } else {
        "command"
    };
    Some(PaneAgent {
        kind: harness.kind.to_owned(),
        name: None,
        agent_id,
        source: source.to_owned(),
        session_source: None,
    })
}

/// `agent` with [`PaneAgent::session_source`] filled in, and `agent_id` taken from the argv when
/// nothing else named the session.
///
/// `live_source` is what the pty tick said about the id it found - `record` or `open-file` - and
/// is believed only when an id was found. An id with no such word came from an identity variable.
/// With no id at all, the command line that answered is asked: `--resume <id>` names the session
/// the agent was started on. Failing that the pane is `picker-fallback`, which is what a restore
/// would record for it.
pub fn with_session_source(
    mut agent: PaneAgent,
    live_source: Option<&str>,
    command_line: &str,
) -> PaneAgent {
    use crate::resurrect_command_hints::{argv_session_id, SessionSource};
    let source = if agent.agent_id.is_some() {
        live_source
            .map(|source| source.to_owned())
            .unwrap_or_else(|| SessionSource::Env.as_str().to_owned())
    } else {
        let mut words = command_line.split_whitespace().map(|word| word.to_owned());
        let argv0 = words.next().unwrap_or_default();
        let args: Vec<String> = words.collect();
        match argv_session_id(&argv0, &args) {
            Some(id) => {
                agent.agent_id = Some(id);
                SessionSource::Argv.as_str().to_owned()
            },
            None => SessionSource::PickerFallback.as_str().to_owned(),
        }
    };
    agent.session_source = Some(source);
    agent
}

/// The agent running in a pane, from the command line the pane was STARTED with.
///
/// The same answer as [`detect`], for the case where the process table has not been asked about
/// this pane yet: a command pane is probed once it produces output, so a harness that has printed
/// nothing since it was made has no live argv to match. The recorded line is split on whitespace,
/// which is enough to find argv0.
///
/// An identity found this way is still an identity - the variables are read on the same tick and
/// keyed by the same pane - but a pane detected ONLY from this line will usually report
/// `source: "command"`, because the pty tick matches on the live argv and so never looked.
pub fn detect_command_line(
    command_line: &str,
    env: &BTreeMap<String, String>,
) -> Option<PaneAgent> {
    let argv: Vec<String> = command_line
        .split_whitespace()
        .map(|word| word.to_owned())
        .collect();
    detect(&argv, env)
}

/// The agent running in a pane, and the command line that answered.
///
/// A pane can offer two lines - the live argv, which is what it is running NOW, and the line it
/// was STARTED with, which is all there is for a pane the process table has not been asked about
/// yet. The live one wins, and whichever won is returned alongside the agent.
///
/// Both readers of the question go through here, and that is the point. Screen wants the agent;
/// `agents_from_pane_list` wants the line, because the `COMMAND` column of `list-agents` exists to
/// make a wrong row obvious and can only do that if it names the line the row was decided on. Two
/// implementations of "which line answered" would eventually disagree, and the column would be
/// contradicting its own row.
pub fn detect_in_pane<'a>(
    live_command: Option<&'a str>,
    recorded_command_line: Option<&'a str>,
    env: &BTreeMap<String, String>,
) -> Option<(PaneAgent, &'a str)> {
    if let Some(live_command) = live_command {
        if let Some(agent) = detect_command_line(live_command, env) {
            return Some((agent, live_command));
        }
    }
    let recorded_command_line = recorded_command_line?;
    let agent = detect_command_line(recorded_command_line, env)?;
    Some((agent, recorded_command_line))
}

/// The agents in a pane list: `zellij action list-agents`.
///
/// A projection of `list-panes`, not a second question. The pane list already carries the answer
/// on every entry - this drops the panes that are not agents and the fields a reader addressing an
/// agent has no use for. Doing it here rather than in the server is what keeps `list-agents` off
/// the client/server contract entirely: it is one `list-panes` on the wire.
pub fn agents_from_pane_list(panes: Vec<PaneListEntry>) -> ListAgentsResponse {
    panes
        .into_iter()
        .filter_map(|entry| {
            let agent = entry.agent.clone()?;
            // the line the match was made on, which is the one the COMMAND column reports. The
            // identity is already on the entry, so this asks only which line answered
            let command = detect_in_pane(
                entry.pane_info.pane_command.as_deref(),
                entry.pane_info.terminal_command.as_deref(),
                &BTreeMap::new(),
            )
            .map(|(_, command)| command.to_owned());
            Some(AgentListEntry {
                is_self: false,
                handle: entry.pane_info.handle.clone(),
                pane_id: entry.pane_info.id,
                tab_id: entry.pane_info.tab_id,
                tab_position: entry.tab_position,
                tab_name: entry.tab_name,
                title: entry.pane_info.title.clone(),
                agent,
                command,
                cwd: entry.pane_info.pane_cwd.as_deref().map(PathBuf::from),
                pid: entry.pane_info.pane_pid,
                last_output_at: entry.pane_info.last_output_at,
                program_status: entry.program_status.clone(),
                session: None,
                queued_messages: entry.queued_messages,
            })
        })
        .collect()
}

/// The columns `list-agents` prints, in order. Append-only, like every other table in the fork.
///
/// `STATE` came last, in nkmk.33, because a column is never inserted before one a reader may
/// already count to. It is the `OSC 7501` state, with a blocked program's reason after a colon:
/// `blocked:permission`.
pub const AGENT_TABLE_KEYS: &str =
    "TAB_ID TAB_NAME PANE_ID HANDLE KIND AGENT_ID SOURCE TITLE COMMAND CWD STATE NAME";

/// The agent list as the fork's table: an UPPER_SNAKE header row and one line per agent.
///
/// An empty list prints the header alone, the way a query that found nothing says so rather than
/// printing nothing and leaving the reader to wonder whether it ran.
pub fn agent_table(agents: &ListAgentsResponse) -> Vec<String> {
    table_of(agents, false)
}

/// The agent table of `list-agents --all-sessions`: the same columns, and `SESSION` after them.
pub fn agent_table_with_sessions(agents: &ListAgentsResponse) -> Vec<String> {
    table_of(agents, true)
}

fn table_of(agents: &ListAgentsResponse, with_session: bool) -> Vec<String> {
    let mut header: Vec<&str> = AGENT_TABLE_KEYS.split(' ').collect();
    if with_session {
        header.push("SESSION");
    }
    let mut rows: Vec<Vec<String>> = vec![header.iter().map(|h| (*h).to_owned()).collect()];
    for agent in agents {
        let mut row = vec![
            agent.tab_id.to_string(),
            dashed(Some(agent.tab_name.clone())),
            agent.pane_id.to_string(),
            dashed(Some(agent.handle.clone())),
            agent.agent.kind.clone(),
            dashed(agent.agent.agent_id.clone()),
            agent.agent.source.clone(),
            dashed(Some(agent.title.clone())),
            dashed(agent.command.clone()),
            dashed(agent.cwd.as_ref().map(|cwd| cwd.display().to_string())),
            dashed(agent.program_status.as_ref().map(state_cell)),
            if agent.is_self {
                format!("{} (you)", dashed(agent.agent.name.clone()))
            } else {
                dashed(agent.agent.name.clone())
            },
        ];
        if with_session {
            row.push(dashed(agent.session.clone()));
        }
        rows.push(row);
    }
    let widths: Vec<usize> = (0..header.len())
        .map(|column| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    rows.iter()
        .map(|row| {
            row.iter()
                .enumerate()
                .map(|(column, cell)| {
                    if column + 1 == row.len() {
                        cell.clone()
                    } else {
                        format!("{:width$}", cell, width = widths[column])
                    }
                })
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_owned()
        })
        .collect()
}

/// A semantic agent transition. Missing state means no OSC state has been reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentChange {
    pub pane_id: u32,
    pub handle: String,
    pub tab_id: usize,
    pub tab_name: String,
    pub kind: String,
    pub name: Option<String>,
    pub session: Option<String>,
    pub old_state: Option<String>,
    pub new_state: Option<String>,
    pub event: String,
    pub last_reply: Option<String>,
}

fn agent_state(agent: &AgentListEntry) -> Option<String> {
    agent.program_status.as_ref().map(|s| s.state.clone())
}

/// Compare identity, name and state, ignoring timestamps and animated titles.
pub fn agent_changes(previous: &[AgentListEntry], current: &[AgentListEntry]) -> Vec<AgentChange> {
    let mut changes = Vec::new();
    for agent in current.iter().chain(previous.iter().filter(|old| {
        !current
            .iter()
            .any(|new| new.pane_id == old.pane_id && new.session == old.session)
    })) {
        let old = previous
            .iter()
            .find(|old| old.pane_id == agent.pane_id && old.session == agent.session);
        let new = current
            .iter()
            .find(|new| new.pane_id == agent.pane_id && new.session == agent.session);
        if let (Some(old), Some(new)) = (old, new) {
            if old.agent.kind == new.agent.kind
                && old.agent.agent_id == new.agent.agent_id
                && old.agent.name == new.agent.name
                && agent_state(old) == agent_state(new)
            {
                continue;
            }
        }
        changes.push(AgentChange {
            pane_id: agent.pane_id,
            handle: agent.handle.clone(),
            tab_id: agent.tab_id,
            tab_name: agent.tab_name.clone(),
            kind: agent.agent.kind.clone(),
            name: agent.agent.name.clone(),
            session: agent.session.clone(),
            old_state: old.and_then(agent_state),
            new_state: new.and_then(agent_state),
            event: if new.is_none() {
                "gone"
            } else if old.is_none() {
                "appeared"
            } else {
                "changed"
            }
            .into(),
            last_reply: None,
        });
    }
    changes
}

/// Small fallback for harness gates and question menus without OSC 7501.
/// TODO: replace with the harness-map screen evaluator.
pub fn screen_agent_blocked(screen: &str) -> bool {
    let text = screen
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let words: Vec<_> = text.split_whitespace().collect();
    let selected_number = words.windows(2).any(|pair| {
        ["❯", ">", "›"].contains(&pair[0])
            && pair[1]
                .trim_end_matches(['.', ')'])
                .chars()
                .all(|ch| ch.is_ascii_digit())
            && pair[1]
                .chars()
                .next()
                .map(|ch| ch.is_ascii_digit())
                .unwrap_or(false)
    });
    text.contains("do you trust")
        || text.contains("trust this folder")
        || text.contains("trust the authors")
        || text.contains("trust these hooks")
        || text.contains("trust the hooks")
        || (text.contains("approaching rate limits") && text.contains("switch to"))
        || (text.contains('?')
            && (selected_number || (text.contains("1)") && text.contains("enter to select"))))
}

/// What `action watch` compares of one agent: the parts whose change is worth an `agent` line.
///
/// The identity and the state, not the whole row. The title is left out on purpose: several
/// harnesses animate it, and a watch that printed every spinner frame would bury the change a
/// reader is waiting for.
pub(crate) fn watched_part(agent: &AgentListEntry) -> String {
    serde_json::to_string(&(
        &agent.handle,
        &agent.agent.kind,
        &agent.agent.agent_id,
        &agent.agent.name,
        agent.program_status.as_ref().map(|status| {
            (
                &status.state,
                &status.kind,
                &status.app,
                &status.title,
                &status.msg,
                status.progress,
            )
        }),
    ))
    .unwrap_or_default()
}

/// The `STATE` cell: the state, and a blocked program's reason after a colon.
fn state_cell(status: &crate::data::PaneProgramStatus) -> String {
    match &status.kind {
        Some(kind) => format!("{}:{}", status.state, kind),
        None => status.state.clone(),
    }
}

/// `-` is how the fork's output says a field has no value, rather than printing an empty column.
fn dashed(value: Option<String>) -> String {
    match value {
        // a table row is one line: an agent started with a multi-line prompt has newlines in its
        // command, and they would break the row in two
        Some(value) if !value.is_empty() => value.replace(['\n', '\r', '\t'], " "),
        _ => "-".to_owned(),
    }
}

/// The last path component of a command. `/usr/bin/claude` -> `claude`.
///
/// The same string surgery a resurrect hint does, and for the same reason: the command is whatever
/// the process table reported, so a trailing separator should simply not match.
fn basename(command: &str) -> &str {
    command
        .rsplit(std::path::MAIN_SEPARATOR)
        .next()
        .unwrap_or(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::PaneInfo;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// The names a new session drops: the contract's two and every identity variable detection
    /// reads, each once, and nothing detection does not read.
    #[test]
    fn a_new_session_drops_every_identity_detection_reads() {
        let names = agent_identity_env_names();
        for name in [
            "AGENT_SESSION_ID",
            "AGENT_KIND",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_SESSION_ID",
            "OPENCODE_SESSION_ID",
            "OPENCODE_SESSION",
            "CODEX_SESSION_ID",
            "CODEX_THREAD_ID",
            "PI_SESSION_ID",
        ] {
            assert!(names.contains(&name), "{} is not dropped", name);
        }
        for harness in harnesses() {
            for name in identity_env_names_for(harness) {
                assert!(names.contains(&name.as_str()), "{} is not dropped", name);
            }
        }
        assert_eq!(names.len(), 9, "{:?}", names);
        assert!(!names.contains(&"CLAUDECODE"));
    }

    #[test]
    fn matches_a_harness_on_the_basename() {
        assert_eq!(
            harness_for_command("claude").map(|h| h.kind),
            Some("claude")
        );
        assert_eq!(
            harness_for_command("/opt/homebrew/bin/claude").map(|h| h.kind),
            Some("claude")
        );
        assert_eq!(
            harness_for_command("/usr/local/bin/opencode").map(|h| h.kind),
            Some("opencode")
        );
    }

    #[test]
    fn agy_matches_its_wrapper_and_the_executable_it_runs() {
        assert_eq!(harness_for_command("agy").map(|h| h.kind), Some("agy"));
        assert_eq!(
            harness_for_command("/home/u/.local/bin/agy").map(|h| h.kind),
            Some("agy")
        );
        assert_eq!(
            harness_for_command("/opt/homebrew/Caskroom/antigravity-cli/1.5.20/antigravity")
                .map(|h| h.kind),
            Some("agy")
        );
        assert!(harness_for_command("agyx").is_none());
        assert!(harness_for_command("antigravity-ide").is_none());
    }

    #[test]
    fn agy_takes_its_id_from_the_shared_variable_only() {
        let agent = detect(
            &argv(&["agy", "--conversation", "c-1"]),
            &env(&[(AGENT_SESSION_ID, "c-2"), (AGENT_KIND, "agy")]),
        )
        .unwrap();
        assert_eq!(agent.kind, "agy");
        assert_eq!(agent.agent_id.as_deref(), Some("c-2"));
        let nested = detect(
            &argv(&["agy"]),
            &env(&[(AGENT_SESSION_ID, "claude-1"), (AGENT_KIND, "claude")]),
        )
        .unwrap();
        assert_eq!(nested.agent_id, None);
        assert_eq!(nested.source, "command");
    }

    #[test]
    fn a_command_that_merely_contains_a_harness_name_is_not_one() {
        assert!(harness_for_command("claude-code").is_none());
        assert!(harness_for_command("myclaude").is_none());
        assert!(harness_for_command("/opt/bin/pipenv").is_none());
        assert!(harness_for_command("zsh").is_none());
    }

    #[test]
    fn a_plain_shell_is_not_an_agent() {
        assert_eq!(detect(&argv(&["zsh"]), &env(&[])), None);
        assert_eq!(detect(&argv(&["/bin/bash", "-l"]), &env(&[])), None);
        assert_eq!(detect(&[], &env(&[])), None);
    }

    #[test]
    fn a_shell_with_an_agents_variable_set_is_still_not_an_agent() {
        // the variable can be inherited by anything the pane starts; the command is what decides
        assert_eq!(
            detect(&argv(&["zsh"]), &env(&[("CLAUDE_CODE_SESSION_ID", "abc")])),
            None
        );
    }

    #[test]
    fn the_command_alone_is_enough_to_report_the_harness() {
        let found = detect(&argv(&["claude"]), &env(&[])).expect("claude is a harness");
        assert_eq!(found.kind, "claude");
        assert_eq!(found.agent_id, None);
        assert_eq!(found.source, "command");
    }

    #[test]
    fn an_identity_variable_upgrades_the_source_and_carries_the_id() {
        let found = detect(
            &argv(&["/opt/homebrew/bin/claude", "--continue"]),
            &env(&[("CLAUDE_CODE_SESSION_ID", "9f3c")]),
        )
        .expect("claude is a harness");
        assert_eq!(found.kind, "claude");
        assert_eq!(found.agent_id.as_deref(), Some("9f3c"));
        assert_eq!(found.source, "command+env");
    }

    #[test]
    fn an_empty_identity_variable_is_not_an_identity() {
        let found =
            detect(&argv(&["claude"]), &env(&[("CLAUDE_CODE_SESSION_ID", "")])).expect("a harness");
        assert_eq!(found.agent_id, None);
        assert_eq!(found.source, "command");
    }

    #[test]
    fn the_first_name_in_the_table_wins_when_a_harness_exports_both() {
        let found = detect(
            &argv(&["claude"]),
            &env(&[
                ("CLAUDE_SESSION_ID", "second"),
                ("CLAUDE_CODE_SESSION_ID", "first"),
            ]),
        )
        .expect("a harness");
        assert_eq!(found.agent_id.as_deref(), Some("first"));
    }

    #[test]
    fn another_harnesss_variable_does_not_identify_this_one() {
        let found = detect(
            &argv(&["opencode"]),
            &env(&[("CLAUDE_CODE_SESSION_ID", "9f3c")]),
        )
        .expect("opencode is a harness");
        assert_eq!(found.kind, "opencode");
        assert_eq!(found.agent_id, None);
        assert_eq!(found.source, "command");
    }

    #[test]
    fn a_recorded_command_line_is_matched_on_its_first_word() {
        let found = detect_command_line("/tmp/bin/opencode --resume 4", &env(&[]))
            .expect("opencode is a harness");
        assert_eq!(found.kind, "opencode");
        assert_eq!(found.source, "command");
    }

    #[test]
    fn the_line_that_answered_is_the_one_reported() {
        // a pane whose live argv is not a harness, detected from the line it was started with:
        // the COMMAND column has to name that line, not the argv that did not match
        let (agent, command) = detect_in_pane(
            Some("sleep 900"),
            Some("/opt/bin/claude --continue"),
            &env(&[]),
        )
        .expect("the recorded line is a harness");
        assert_eq!(agent.kind, "claude");
        assert_eq!(command, "/opt/bin/claude --continue");

        // and when the live argv is the one that matched, it wins over the recorded line
        let (_, command) = detect_in_pane(Some("/usr/bin/claude"), Some("zsh"), &env(&[]))
            .expect("the live argv is a harness");
        assert_eq!(command, "/usr/bin/claude");

        assert_eq!(
            detect_in_pane(Some("zsh"), Some("vim claude.md"), &env(&[])),
            None
        );
        assert_eq!(detect_in_pane(None, None, &env(&[])), None);
    }

    #[test]
    fn the_command_column_names_the_line_the_row_was_decided_on() {
        let entry = PaneListEntry {
            pane_info: PaneInfo {
                id: 3,
                handle: "sunny-otter".to_owned(),
                pane_command: Some("sleep 900".to_owned()),
                terminal_command: Some("/opt/bin/claude".to_owned()),
                tab_id: 1,
                ..Default::default()
            },
            tab_position: 0,
            tab_name: "develop".to_owned(),
            last_agent: None,
            agent: detect_command_line("/opt/bin/claude", &env(&[])),
            command_state: None,
            last_command_exit_code: None,
            program_status: None,
            input_since_prompt: false,
            input_since_state: false,
            prefilled_command: None,
            queued_messages: 0,
        };
        let agents = agents_from_pane_list(vec![entry]);
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].command.as_deref(), Some("/opt/bin/claude"));
    }

    /// The OSC 7501 state rides on both rows flattened, under `state` and `state_*` keys, and is
    /// absent - not null - when nothing was reported.
    #[test]
    fn program_status_is_flattened_onto_both_rows_and_the_table() {
        use crate::data::PaneProgramStatus;
        let status = PaneProgramStatus {
            state: "blocked".to_owned(),
            kind: Some("permission".to_owned()),
            app: Some("claude-code".to_owned()),
            title: None,
            msg: Some("Allow Bash?".to_owned()),
            progress: None,
            at: 1_760_000_000_000,
            working: 0,
        };
        let entry = PaneListEntry {
            pane_info: PaneInfo {
                id: 3,
                handle: "sunny-otter".to_owned(),
                pane_command: Some("claude".to_owned()),
                ..Default::default()
            },
            tab_position: 0,
            tab_name: "develop".to_owned(),
            last_agent: None,
            agent: detect_command_line("claude", &env(&[])),
            command_state: None,
            last_command_exit_code: None,
            input_since_prompt: false,
            input_since_state: false,
            prefilled_command: None,
            queued_messages: 0,
            program_status: Some(status.clone()),
        };
        let pane_json = serde_json::to_value(&entry).unwrap();
        assert_eq!(pane_json["state"], "blocked");
        assert_eq!(pane_json["state_kind"], "permission");
        assert_eq!(pane_json["state_msg"], "Allow Bash?");
        assert_eq!(pane_json["state_at"], 1_760_000_000_000u64);
        assert!(pane_json.get("state_title").is_none());
        let back: PaneListEntry = serde_json::from_value(pane_json).unwrap();
        assert_eq!(back.program_status, Some(status));

        let agents = agents_from_pane_list(vec![entry.clone()]);
        let agent_json = serde_json::to_value(&agents[0]).unwrap();
        assert_eq!(agent_json["state"], "blocked");
        assert_eq!(agent_json["state_app"], "claude-code");
        assert_eq!(
            agent_json["kind"], "claude",
            "the harness keeps its own key"
        );
        let table = agent_table(&agents);
        assert!(table[0]
            .split_whitespace()
            .collect::<Vec<_>>()
            .ends_with(&["STATE", "NAME"]));
        assert!(table[1].contains("blocked:permission"));

        let quiet = PaneListEntry {
            program_status: None,
            ..entry
        };
        let quiet_json = serde_json::to_value(&quiet).unwrap();
        assert!(quiet_json.get("state").is_none());
        let back: PaneListEntry = serde_json::from_value(quiet_json).unwrap();
        assert_eq!(back.program_status, None);
        assert!(agent_table(&agents_from_pane_list(vec![quiet]))[1].ends_with('-'));
    }

    fn watched(pane_id: u32, session: Option<&str>, state: Option<&str>) -> AgentListEntry {
        AgentListEntry {
            is_self: false,
            handle: format!("pane-{pane_id}"),
            pane_id,
            tab_id: 0,
            tab_position: 0,
            tab_name: "t".to_owned(),
            title: "spinner 1".to_owned(),
            agent: detect_command_line("claude", &env(&[])).unwrap(),
            command: None,
            cwd: None,
            pid: None,
            last_output_at: Some(pane_id as u64),
            program_status: state.map(|state| crate::data::PaneProgramStatus {
                state: state.to_owned(),
                at: 1,
                ..Default::default()
            }),
            session: session.map(str::to_owned),
            queued_messages: 0,
        }
    }

    #[test]
    fn agent_change_detects_each_transition_and_identity_change() {
        let old = watched(1, None, Some("working"));
        for state in ["blocked", "idle", "done", "error"] {
            let new = watched(1, None, Some(state));
            let changes = agent_changes(&[old.clone()], &[new]);
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].old_state.as_deref(), Some("working"));
            assert_eq!(changes[0].new_state.as_deref(), Some(state));
        }
        for from in ["working", "blocked", "idle", "done", "error"] {
            for to in ["working", "blocked", "idle", "done", "error"] {
                let changes = agent_changes(
                    &[watched(1, None, Some(from))],
                    &[watched(1, None, Some(to))],
                );
                assert_eq!(changes.len(), usize::from(from != to), "{from} -> {to}");
            }
        }
        let mut new = old.clone();
        new.agent.name = Some("child".into());
        assert_eq!(agent_changes(&[old.clone()], &[new]).len(), 1);
        let mut new = old.clone();
        new.agent.agent_id = Some("new-turn".into());
        assert_eq!(agent_changes(&[old.clone()], &[new]).len(), 1);
        let mut new = old.clone();
        new.agent.kind = "codex".into();
        assert_eq!(agent_changes(&[old.clone()], &[new]).len(), 1);
        assert_eq!(agent_changes(&[], &[old.clone()])[0].event, "appeared");
        assert_eq!(agent_changes(&[old.clone()], &[])[0].event, "gone");
        let mut new = old.clone();
        new.program_status.as_mut().unwrap().at += 1;
        new.last_output_at = Some(999);
        new.title = "spinner".into();
        assert!(agent_changes(&[old], &[new]).is_empty());
    }

    #[test]
    fn agent_change_screen_fallback_recognizes_gates_and_ignores_reply_lists() {
        for screen in [
            include_str!("fixtures/agent-change/folder-trust.txt"),
            include_str!("fixtures/agent-change/hooks-trust.txt"),
            include_str!("fixtures/agent-change/codex-rate-limit.txt"),
            include_str!("fixtures/agent-change/question.txt"),
            include_str!("fixtures/agent-change/question-second.txt"),
        ] {
            assert!(screen_agent_blocked(screen), "{}", screen);
        }
        assert!(!screen_agent_blocked(include_str!(
            "fixtures/agent-change/reply.txt"
        )));
        assert!(!screen_agent_blocked("Working on the patch..."));
        assert!(screen_agent_blocked(
            "Choose a build?\n› 1. Quick\n  2. Release"
        ));
    }

    #[test]
    fn a_multi_line_command_stays_on_its_own_row() {
        let mut agent = watched(1, None, None);
        agent.command = Some("claude -- line one\nline two".to_owned());
        let table = agent_table(&vec![agent]);
        assert_eq!(table.len(), 2);
        assert!(
            table[1].contains("claude -- line one line two"),
            "{}",
            table[1]
        );
    }

    #[test]
    fn the_watched_part_ignores_timestamps_and_titles_and_sees_names() {
        let mut quiet = watched(1, None, Some("working"));
        let before = watched_part(&quiet);
        // a spinner frame moves last_output_at and the title; it is not a change worth a line
        quiet.last_output_at = Some(99);
        quiet.program_status.as_mut().unwrap().at = 99;
        quiet.title = "spinner 2".to_owned();
        assert_eq!(watched_part(&quiet), before);
        quiet.agent.name = Some("child".into());
        assert_ne!(watched_part(&quiet), before);
    }

    #[test]
    fn the_all_sessions_table_puts_session_last() {
        let table = agent_table_with_sessions(&vec![watched(1, Some("work"), Some("idle"))]);
        assert!(table[0].ends_with("NAME  SESSION"));
        assert!(table[1].ends_with("work"));
        assert!(agent_table_with_sessions(&vec![])[0].ends_with("SESSION"));
    }

    #[test]
    fn a_harness_named_later_in_a_recorded_line_is_not_what_the_pane_runs() {
        // the pane was started as `env`, which is what it is: the line's first word decides
        assert_eq!(
            detect_command_line("/usr/bin/env FOO=1 /tmp/bin/claude", &env(&[])),
            None
        );
    }

    #[test]
    fn every_harnesss_identity_variables_are_asked_for() {
        for harness in harnesses() {
            let asked = identity_env_names_for(harness);
            for name in harness.identity_env {
                assert!(
                    asked.contains(&(*name).to_owned()),
                    "{} is in the table but never read",
                    name
                );
            }
        }
    }

    #[test]
    fn a_pane_is_only_asked_about_the_harness_it_matched() {
        // the walk stops when it has everything it asked for, so asking a claude pane about
        // codex's variables would mean never stopping
        let claude = harness_for_command("claude").expect("claude is a harness");
        let asked = identity_env_names_for(claude);
        // its own names, and AGENT_KIND to check the shared id against
        assert_eq!(asked.len(), claude.identity_env.len() + 1);
        assert!(asked.contains(&AGENT_KIND.to_owned()));
        assert!(!asked.iter().any(|name| name.starts_with("CODEX_")));
    }

    #[test]
    fn no_two_harnesses_answer_to_the_same_command() {
        let mut seen: Vec<&str> = Vec::new();
        for harness in harnesses() {
            for command in harness.match_commands {
                assert!(
                    !seen.contains(command),
                    "{} is claimed by two harnesses",
                    command
                );
                seen.push(command);
            }
        }
    }

    #[test]
    fn a_found_id_keeps_the_source_the_tick_named() {
        let agent = detect(
            &argv(&["claude"]),
            &env(&[("CLAUDE_CODE_SESSION_ID", "from-record")]),
        )
        .unwrap();
        let agent = with_session_source(agent, Some("record"), "claude");
        assert_eq!(agent.agent_id.as_deref(), Some("from-record"));
        assert_eq!(agent.session_source.as_deref(), Some("record"));
    }

    #[test]
    fn an_id_with_no_named_source_came_from_the_environment() {
        let agent = detect(&argv(&["pi"]), &env(&[("PI_SESSION_ID", "p-1")])).unwrap();
        let agent = with_session_source(agent, None, "pi");
        assert_eq!(agent.session_source.as_deref(), Some("env"));
    }

    #[test]
    fn with_no_live_id_the_argv_names_the_session() {
        let agent = detect(&argv(&["claude"]), &BTreeMap::new()).unwrap();
        let agent = with_session_source(agent, None, "claude --resume abc --model m");
        assert_eq!(agent.agent_id.as_deref(), Some("abc"));
        assert_eq!(agent.session_source.as_deref(), Some("argv"));
    }

    #[test]
    fn with_nothing_naming_the_session_the_pane_falls_back_to_the_picker() {
        for line in [
            "claude --resume",
            "claude --continue",
            "codex",
            "codex resume --last",
        ] {
            let argv0 = line.split_whitespace().next().unwrap();
            let agent = detect(&argv(&[argv0]), &BTreeMap::new()).unwrap();
            let agent = with_session_source(agent, Some("record"), line);
            assert_eq!(agent.agent_id, None, "{}", line);
            assert_eq!(
                agent.session_source.as_deref(),
                Some("picker-fallback"),
                "{}",
                line
            );
        }
    }

    #[test]
    fn a_pane_agent_without_a_session_source_omits_the_key() {
        let agent = detect(&argv(&["claude"]), &BTreeMap::new()).unwrap();
        let json = serde_json::to_string(&agent).unwrap();
        assert!(!json.contains("session_source"), "{}", json);
        let json = serde_json::to_string(&with_session_source(agent, None, "claude")).unwrap();
        assert!(
            json.contains(r#""session_source":"picker-fallback""#),
            "{}",
            json
        );
    }

    #[test]
    fn the_shared_variable_is_read_first_for_every_harness() {
        for harness in harnesses() {
            assert_eq!(harness.identity_env.first(), Some(&AGENT_SESSION_ID));
            let argv0 = harness.match_commands[0];
            // agy has no native variable: the shared one is all there is
            let mut pairs = vec![(AGENT_SESSION_ID, "shared")];
            pairs.extend(harness.identity_env.get(1).map(|name| (*name, "native")));
            let found = detect(&argv(&[argv0]), &env(&pairs)).unwrap();
            assert_eq!(
                found.agent_id.as_deref(),
                Some("shared"),
                "{}",
                harness.kind
            );
        }
    }

    #[test]
    fn a_matching_agent_kind_keeps_the_shared_id() {
        let found = detect(
            &argv(&["codex"]),
            &env(&[(AGENT_SESSION_ID, "thread-1"), (AGENT_KIND, "codex")]),
        )
        .unwrap();
        assert_eq!(found.agent_id.as_deref(), Some("thread-1"));
    }

    /// A codex pane whose process tree carries a nested claude's variables: the shared id is
    /// claude's, not this pane's. codex's own name still answers.
    #[test]
    fn another_harnesss_agent_kind_disowns_the_shared_id() {
        let found = detect(
            &argv(&["codex"]),
            &env(&[(AGENT_SESSION_ID, "claude-id"), (AGENT_KIND, "claude")]),
        )
        .unwrap();
        assert_eq!(found.agent_id, None);
        let found = detect(
            &argv(&["codex"]),
            &env(&[
                (AGENT_SESSION_ID, "claude-id"),
                (AGENT_KIND, "claude"),
                ("CODEX_THREAD_ID", "own"),
            ]),
        )
        .unwrap();
        assert_eq!(found.agent_id.as_deref(), Some("own"));
    }

    #[test]
    fn a_caller_is_an_agent_by_its_identity_variables() {
        let caller = |pairs: &[(&str, &str)]| {
            let vars = env(pairs);
            caller_is_agent(|name| vars.get(name).cloned())
        };
        assert!(!caller(&[]));
        assert!(!caller(&[("HOME", "/home/user"), ("TERM", "xterm")]));
        assert!(caller(&[(AGENT_SESSION_ID, "abc")]));
        assert!(caller(&[(AGENT_KIND, "codex")]));
        // a harness with no start hook still names itself
        assert!(caller(&[("CLAUDE_CODE_SESSION_ID", "abc")]));
        assert!(caller(&[("CODEX_THREAD_ID", "abc")]));
        // an exported but empty variable proves nothing
        assert!(!caller(&[(AGENT_SESSION_ID, "")]));
    }

    /// opencode's bash tool passes on its parent claude's variables when nested. A pane detected
    /// as opencode never takes claude's: neither its native name nor a shared id claude exported.
    #[test]
    fn an_inherited_claude_identity_never_names_an_opencode_pane() {
        let inherited = env(&[
            ("CLAUDE_CODE_SESSION_ID", "parent-claude"),
            (AGENT_SESSION_ID, "parent-claude"),
            (AGENT_KIND, "claude"),
        ]);
        let found = detect(&argv(&["opencode"]), &inherited).unwrap();
        assert_eq!(found.agent_id, None);
        let mut own = inherited.clone();
        own.insert("OPENCODE_SESSION_ID".to_owned(), "ses_own".to_owned());
        let found = detect(&argv(&["opencode"]), &own).unwrap();
        assert_eq!(found.agent_id.as_deref(), Some("ses_own"));
        // once opencode's own hook has run, the shared pair is its own
        own.insert(AGENT_SESSION_ID.to_owned(), "ses_own".to_owned());
        own.insert(AGENT_KIND.to_owned(), "opencode".to_owned());
        let found = detect(&argv(&["opencode"]), &own).unwrap();
        assert_eq!(found.agent_id.as_deref(), Some("ses_own"));
    }
}

/// Mark the caller only within its own session.
pub fn mark_self(agents: &mut ListAgentsResponse, pane_id: Option<u32>, same_session: bool) {
    for agent in agents {
        agent.is_self = same_session && pane_id == Some(agent.pane_id);
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;
    #[test]
    fn names_are_null_until_a_live_record_supplies_them() {
        for kind in ["claude", "codex", "opencode", "pi", "agy"] {
            let agent = detect_command_line(kind, &BTreeMap::new()).unwrap();
            assert!(serde_json::to_value(agent).unwrap()["name"].is_null());
        }
    }
    #[test]
    fn caller_marker_requires_the_same_pane_and_session() {
        let mut agent = crate::data::AgentListEntry {
            is_self: false,
            handle: "test-pane".into(),
            pane_id: 7,
            tab_id: 0,
            tab_position: 0,
            tab_name: "tab".into(),
            title: "title".into(),
            agent: detect_command_line("claude", &BTreeMap::new()).unwrap(),
            command: None,
            cwd: None,
            pid: None,
            last_output_at: None,
            program_status: None,
            session: None,
            queued_messages: 0,
        };
        agent.agent.name = Some("project-7".into());
        let mut agents = vec![agent];
        mark_self(&mut agents, Some(7), true);
        assert_eq!(serde_json::to_value(&agents[0]).unwrap()["self"], true);
        assert!(agent_table(&agents)[1].contains("project-7 (you)"));
        mark_self(&mut agents, Some(7), false);
        assert!(!agents[0].is_self);
        mark_self(&mut agents, Some(8), true);
        assert!(!agents[0].is_self);
    }
}
