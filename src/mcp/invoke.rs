//! Turning a tool call into a `zellij` command line, and running it.
//!
//! Every tool runs the CLI rather than reaching into the client code beside it, and that is a
//! decision rather than laziness. The action path prints its answer to stdout and ends the process
//! on a miss. On a stdio MCP server stdout IS the protocol stream and the process is the session,
//! so a single missed pane would corrupt one and end the other. A child process gives clean
//! capture, and it maps the fork's exit convention straight onto the protocol:
//!
//! | exit | means | becomes |
//! |---|---|---|
//! | 0 | acted or found | a result |
//! | 1 | error | `isError`, with what the CLI said |
//! | 2 | miss - a well-formed request about something that is not there | `isError`, said as a miss |
//!
//! That is what makes an honest miss possible: a pane that was not created reports the CLI's own
//! refusal, and no tool here can invent a pane id the CLI never printed.
//!
//! The binary run is this one, found with `current_exe`, so the CLI a tool calls is the build the
//! tool shipped in. After an upgrade renames a new build over it, the tool runs the new build at
//! the same path instead of failing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::remote::{self, Target};

/// How long `zellij_wait_for` waits when the caller did not say and the config's
/// `mcp_wait_timeout` does not either.
pub const WAIT_TIMEOUT_DEFAULT_S: u64 = 300;

/// What either says: the config's `mcp_wait_timeout`, read once when the server starts, or
/// [`WAIT_TIMEOUT_DEFAULT_S`].
static WAIT_TIMEOUT_S: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// The bounds of `mcp_wait_timeout`: whole seconds, as `wait --timeout` takes them, from 1 s to a
/// day. Zero is refused: to `wait` it means no bound at all.
pub const WAIT_TIMEOUT_BOUNDS: zellij_utils::config_span::SpanBounds =
    zellij_utils::config_span::SpanBounds {
        min: std::time::Duration::from_secs(1),
        max: std::time::Duration::from_secs(24 * 60 * 60),
        zero: false,
        whole_seconds: true,
    };

/// Sets the wait every `zellij_wait_for` without `timeout_s` gets, from the config's
/// `mcp_wait_timeout`. Only the first call counts: the tool's description, which a client caches,
/// names the same number the command line is given.
pub fn set_wait_timeout_s(value: Option<&str>) {
    let seconds = value
        .and_then(|value| zellij_utils::config_span::parse_span(value, WAIT_TIMEOUT_BOUNDS).ok())
        .map_or(WAIT_TIMEOUT_DEFAULT_S, |span| span.duration.as_secs());
    let _ = WAIT_TIMEOUT_S.set(seconds);
}

/// The wait a `zellij_wait_for` without `timeout_s` gets, and the one its description promises.
pub fn wait_timeout_s() -> u64 {
    *WAIT_TIMEOUT_S.get().unwrap_or(&WAIT_TIMEOUT_DEFAULT_S)
}

/// How long `zellij_create` waits for a new pane's shell to be ready, in seconds.
///
/// Well under the request deadline an MCP client keeps: a create that waits a minute is a call the
/// client has already given up on.
pub const READY_TIMEOUT_DEFAULT_S: &str = "10";

/// What the CLI said, and how it ended.
pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Outcome {
    pub fn is_miss(&self) -> bool {
        self.code == 2
    }
    pub fn is_error(&self) -> bool {
        self.code != 0
    }
}

/// The zellij binary a tool should run: this one, or the build now at its path after an upgrade.
///
/// A long-lived MCP server outlives an upgrade, and on Linux `current_exe()` then names a
/// " (deleted)" path that no spawn can run.
pub fn zellij_binary() -> Result<PathBuf, String> {
    zellij_utils::session_lifecycle::own_exe_for_spawn()
        .map_err(|e| format!("This server could not find its own binary to run: {}", e))
}

/// Run the CLI and collect what it said. Never writes to this process's stdout.
///
/// `kill_on_drop` is what makes an abandoned call cost nothing. A tool call that blocks - `wait`
/// is the whole point of one - is a child process that outlives its caller if nobody kills it, and
/// a client that times out, disconnects or restarts drops the future without saying so. Dropping
/// the future now drops the child, at client cancellation and at shutdown alike: the runtime drops
/// its pending tasks when it goes, so an EOF on stdin reaps whatever was still in flight.
pub async fn run(argv: &[String]) -> Result<Outcome, String> {
    let binary = zellij_binary()?;
    let output = tokio::process::Command::new(&binary)
        .args(argv)
        // this server searches the fleet itself; the commands it runs never search again
        .env(super::project_search::HOP_ENV, "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| {
            format!(
                "Could not run `{} {}`: {}",
                binary.display(),
                argv.join(" "),
                e
            )
        })?;
    Ok(Outcome {
        // a child killed by a signal has no code; that is a failure the caller should see rather
        // than a success with no output
        code: output.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Run the CLI where the call is going: this machine, or another over ssh.
pub async fn run_on(target: &Target, argv: &[String]) -> Result<Outcome, String> {
    match target {
        Target::Local => run(argv).await,
        Target::Remote(host) => remote::run(host, argv).await,
    }
}

/// The arguments of a tool call, read once so that a missing one is reported by name.
pub struct Args<'a> {
    values: &'a Map<String, Value>,
}

impl<'a> Args<'a> {
    pub fn new(values: &'a Map<String, Value>) -> Self {
        Args { values }
    }
    fn string(&self, name: &str) -> Option<String> {
        self.values.get(name).and_then(|value| match value {
            Value::String(text) if !text.is_empty() => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
    }
    fn required(&self, name: &str) -> Result<String, String> {
        self.string(name)
            .ok_or_else(|| format!("`{}` is required and was not given.", name))
    }
    fn flag(&self, name: &str) -> bool {
        self.flag_or(name, false)
    }
    fn flag_or(&self, name: &str, default: bool) -> bool {
        self.values
            .get(name)
            .and_then(|value| value.as_bool())
            .unwrap_or(default)
    }
    /// `keys`: one key as a string, or a list of keys pressed in order. `None` when it was not
    /// given.
    fn keys(&self) -> Result<Option<Vec<String>>, String> {
        match self.values.get("keys") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Array(list)) => {
                let keys: Option<Vec<String>> = list
                    .iter()
                    .map(|key| {
                        key.as_str()
                            .filter(|key| !key.is_empty())
                            .map(str::to_owned)
                    })
                    .collect();
                match keys {
                    Some(keys) if !keys.is_empty() => Ok(Some(keys)),
                    Some(_) => Err("`keys` is an empty list: name at least one key.".to_owned()),
                    None => Err("`keys` is a list of key names, each a non-empty string, \
                         like Down then Enter."
                        .to_owned()),
                }
            },
            Some(_) => Ok(self.string("keys").map(|key| vec![key])),
        }
    }
    fn enumerated(&self, name: &str, default: &str) -> String {
        self.string(name).unwrap_or_else(|| default.to_owned())
    }
}

/// Where `zellij_create` puts a pane when the caller does not say.
///
/// The agent's own tab, rather than beside whichever pane a person is looking at. See
/// [`agent_tab_name`] for what that tab is called.
pub const CREATE_KIND_DEFAULT: &str = "agent_tab";

/// The longest pane name a command is turned into, in characters.
const PANE_NAME_MAX: usize = 48;

/// Whether an `agent_tab` create is going into a tab that is already there, or making it.
///
/// Read off the pane list before the create runs - see [`agent_tab`] - rather than guessed at and
/// corrected afterwards.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TabPlacement {
    /// `--in-tab=<name>`: the tab exists, and nothing moves the focus.
    Existing,
    /// `--new-tab=<name>`: it does not, so this call makes it.
    Made,
}

/// What one tool call has to run, which for one tool is more than one command line.
pub enum Call {
    /// One command line, which is every tool but one - and `zellij_create` too, whenever the tab
    /// it is going into is already there.
    One(Vec<String>),
    /// `zellij_create` with `kind: agent_tab`, into a tab this call makes. One create, and the
    /// rename that create cannot do itself.
    MakingAgentTab {
        argv: Vec<String>,
        /// The name the pane takes once `argv` has made it. `--new-tab` refuses `--name`, so a
        /// pane that arrives with its tab is named in a second command instead.
        rename: Option<RenameAfter>,
    },
    /// Command lines run one after another, with a short pause between, stopping at the first
    /// that fails: `zellij_write_input` with `submit`, which pastes and then presses Enter.
    Sequence(Vec<Vec<String>>),
}

/// The pause between the steps of a [`Call::Sequence`].
///
/// A program that reads a paste as it arrives can still be taking it in when an Enter right
/// behind it lands, and some take that Enter as part of the paste: a newline in the message
/// instead of the key that sends it. A pause a person would not notice keeps the two apart.
pub const SEQUENCE_PAUSE_MS: u64 = 150;

/// A tool call, planned: what it runs, and the shell pane a create made, to read back.
pub struct Plan {
    pub call: Call,
    /// `zellij_create` without `exec`: the shell pane it made, read back for its directory.
    /// `None` for every other call.
    pub created: Option<CreatedPane>,
    /// `zellij_overview` with `scope: agents` or `my_agents`: how the agent list is shaped before
    /// it is returned. `None` for every other call.
    pub agents: Option<AgentsView>,
    /// `zellij_overview` with `scope: tabs`: the agent list joined into the pane list. `None` for
    /// every other call.
    pub tabs: Option<super::summary::TabsView>,
}

/// How much of an agent's command line `zellij_overview` returns. Enough to tell agents apart.
pub const AGENT_COMMAND_MAX: usize = 120;

/// What `zellij_overview` adds to, and takes from, the `list-agents --json` answer.
pub struct AgentsView {
    /// `my_agents`: only the agents in this tab, the caller's own `-zj` tab, where every agent it
    /// started with `zellij_create` went. `None` keeps every agent.
    pub only_tab: Option<String>,
}

impl AgentsView {
    /// The answer as the caller gets it: each row with how long ago the agent last reported and
    /// last drew anything, in whole seconds, and, for `my_agents`, only the caller's own.
    ///
    /// Ages rather than the raw epoch milliseconds alone, because a reader asked "which agent has
    /// stalled" should not have to subtract 13-digit numbers. The raw keys stay beside them.
    pub fn shape(&self, stdout: &str, now_ms: u64) -> Option<String> {
        let mut answer: Value = serde_json::from_str(stdout.trim()).ok()?;
        let rows = answer.as_array_mut()?;
        if let Some(tab) = &self.only_tab {
            rows.retain(|row| row.get("tab_name").and_then(Value::as_str) == Some(tab));
        }
        for row in rows.iter_mut() {
            let Some(row) = row.as_object_mut() else {
                continue;
            };
            // an agent started with a prompt carries the whole prompt in its command line, and a
            // supervisor polling this view would be handed every prompt on every call
            if let Some(command) = row.get("command").and_then(Value::as_str) {
                let folded = command.split_whitespace().collect::<Vec<_>>().join(" ");
                let short = if folded.chars().count() > AGENT_COMMAND_MAX {
                    let mut cut: String = folded.chars().take(AGENT_COMMAND_MAX - 1).collect();
                    cut.push('…');
                    cut
                } else {
                    folded
                };
                row.insert("command".to_owned(), Value::from(short));
            }
            for (from, to) in [
                ("state_at", "state_age_s"),
                ("last_output_at", "output_age_s"),
            ] {
                if let Some(at) = row.get(from).and_then(Value::as_u64) {
                    row.insert(to.to_owned(), Value::from(now_ms.saturating_sub(at) / 1000));
                }
            }
        }
        serde_json::to_string_pretty(&answer).ok()
    }
}

impl From<Call> for Plan {
    fn from(call: Call) -> Self {
        Plan {
            call,
            created: None,
            agents: None,
            tabs: None,
        }
    }
}

/// The shell pane a create made, read back from the session once the create reports its id.
///
/// Like [`RenameAfter`], it is finished with the pane id the create reported, and never with one
/// it guessed.
pub struct CreatedPane {
    session: Option<String>,
}

impl CreatedPane {
    /// The command line that lists the session's panes, where the created pane's row is.
    pub fn list_argv(&self) -> Vec<String> {
        let mut argv = Vec::new();
        if let Some(session) = &self.session {
            argv.push("-s".to_owned());
            argv.push(session.clone());
        }
        argv.extend(["action", "list-panes", "--json"].map(str::to_owned));
        argv
    }
}

/// The rename that follows a pane made together with its tab.
///
/// `new-pane --new-tab` conflicts with `--name`, because one flag cannot mean the tab and the pane
/// in it. The name is applied afterwards, and only the create's own answer says which pane to
/// apply it to - so the command line is built here and finished with the id it reported.
pub struct RenameAfter {
    session: Option<String>,
    name: String,
}

impl RenameAfter {
    pub fn argv(&self, pane: &str) -> Vec<String> {
        let mut argv = Vec::new();
        if let Some(session) = &self.session {
            argv.push("-s".to_owned());
            argv.push(session.clone());
        }
        argv.extend([
            "action".to_owned(),
            "rename-pane".to_owned(),
            flag_value("--pane-id", pane),
            // the name is positional, so `--` is what keeps a name beginning with a dash a name
            "--".to_owned(),
            self.name.clone(),
        ]);
        argv
    }
}

/// A long flag and its value as one argv word: `--name=<value>`.
///
/// clap reads `--flag=value` whatever the value looks like, while `--flag value` refuses a value
/// that begins with a dash and exits 2 - the same code a miss uses. So a pane called `--force`, or
/// a pane named after a command that starts with a flag, would otherwise be a usage error nothing
/// downstream could tell from a tab that is not there. Every value-taking long flag this module
/// builds goes through here.
fn flag_value(flag: &str, value: &str) -> String {
    format!("{}={}", flag, value)
}

/// The pane a create reported, read back out of its own answer.
///
/// `new-pane` prints `pane_id: terminal_3` on a line of its own, above `handle:` and below the
/// `tab_id:` a `--new-tab` run adds. Nothing else here invents a pane id: a create that printed
/// none leaves the pane unnamed rather than renaming a pane nobody named.
pub fn reported_pane_id(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("pane_id:"))
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
}

/// What the agent's own tab is called, from the tab the server's own pane sits in.
///
/// `-zj` on the end of the tab the agent is in, so a person reading the tab bar knows whose tab it
/// is and that closing it costs them nothing. An agent already working inside one of these does
/// not nest a second: a name that ends in `-zj` is the answer as it stands. A server that was not
/// started inside a pane has no tab to be named after, and gets `zj`.
pub fn agent_tab_name(current_tab: Option<&str>) -> String {
    match current_tab.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) if name.ends_with("-zj") => name.to_owned(),
        Some(name) => format!("{}-zj", name),
        None => "zj".to_owned(),
    }
}

/// The name a pane running a command takes when the caller did not name it.
///
/// A command reaches the server as `<shell> -c <command>`, so a pane with no name of its own is
/// titled `/bin/zsh -c ...` - the shell, not the work. The command itself is the name a person
/// reading the tab wants. Whitespace is collapsed because a name is drawn on one line, and a long
/// one is cut rather than left to fill the frame.
fn default_pane_name(command: &str) -> String {
    let collapsed = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= PANE_NAME_MAX {
        return collapsed;
    }
    let mut name: String = collapsed.chars().take(PANE_NAME_MAX - 1).collect();
    name.push('…');
    name
}

/// What the agent's own tab is called, and whether the session has it yet.
///
/// One child call answers both, because one payload holds both: `action list-panes --json` lists
/// every pane with the name of the tab it is in, so the tab this create is named after and the
/// tabs that already exist are two reads of the same answer.
///
/// Asking is what keeps an `agent_tab` create to a single command line. Assuming the tab is there
/// and treating the refusal as the signal to make it cannot work: the CLI exits 2 for a tab
/// nothing answers to *and* for a command line clap would not parse, so a pane named `--force`
/// looked exactly like a first call of the session and made a second tab of the same name.
///
/// Every way the question can fail is the same answer - the tab named after nothing, and `Made`.
/// A server started outside a pane has no `$ZELLIJ_PANE_ID` to look up, and a session that is not
/// there answers nothing; neither is worth failing a create over, and a session that cannot be
/// listed is one the create will fail against too, with the session's own words.
///
/// A call to another machine names the tab after the same pane on this one, so a caller has one
/// tab name everywhere, and asks the remote session whether it has that tab yet.
async fn agent_tab(
    env: &CallEnv,
    ambient_session: Option<&str>,
    target: &Target,
    target_session: Option<&str>,
) -> (String, TabPlacement) {
    if target.is_remote() {
        let own_tab = match pane_list(&Target::Local, ambient_session).await {
            Some(panes) => env
                .pane
                .as_deref()
                .and_then(|pane| tab_of_pane(&panes, pane)),
            None => None,
        };
        let tab = agent_tab_name(own_tab.as_deref());
        let placement = match pane_list(target, target_session).await {
            Some(panes) if tab_exists(&panes, &tab) => TabPlacement::Existing,
            _ => TabPlacement::Made,
        };
        return (tab, placement);
    }
    let Some(panes) = pane_list(&Target::Local, ambient_session).await else {
        return (agent_tab_name(None), TabPlacement::Made);
    };
    let tab = agent_tab_name(
        env.pane
            .as_deref()
            .and_then(|pane| tab_of_pane(&panes, pane))
            .as_deref(),
    );
    let placement = if tab_exists(&panes, &tab) {
        TabPlacement::Existing
    } else {
        TabPlacement::Made
    };
    (tab, placement)
}

/// Every pane of a session as `list-panes --json` prints them, or `None` if it would not answer.
async fn pane_list(target: &Target, session: Option<&str>) -> Option<String> {
    let mut argv = Vec::new();
    if let Some(session) = session {
        argv.push("-s".to_owned());
        argv.push(session.to_owned());
    }
    argv.extend([
        "action".to_owned(),
        "list-panes".to_owned(),
        "--json".to_owned(),
    ]);
    let outcome = run_on(target, &argv).await.ok()?;
    if outcome.is_error() {
        return None;
    }
    Some(outcome.stdout)
}

/// Whether any pane in a `list-panes --json` answer sits in the tab named.
///
/// A tab with no panes is not a tab - closing the last pane of one closes it - so the pane list
/// names every tab there is. An answer that will not parse counts as no tab, which makes the tab:
/// that leaves an agent with somewhere to work rather than with a miss it cannot act on.
pub fn tab_exists(json: &str, tab: &str) -> bool {
    let Ok(panes) = serde_json::from_str::<Value>(json.trim()) else {
        return false;
    };
    let Some(panes) = panes.as_array() else {
        return false;
    };
    let tab = tab.trim();
    panes.iter().any(|entry| {
        entry
            .get("tab_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|name| name == tab)
    })
}

/// The tab a pane is in, out of a `list-panes --json` answer.
///
/// `$ZELLIJ_PANE_ID` is the bare terminal id the server exports, but the same variable is written
/// as `terminal_3` by hand often enough that both are read here, along with `plugin_3` and a
/// handle. A pane nothing answers to is `None`, like a session that was not there.
pub fn tab_of_pane(json: &str, pane: &str) -> Option<String> {
    let panes: Value = serde_json::from_str(json.trim()).ok()?;
    let panes = panes.as_array()?;
    let pane = pane.trim();
    let (want_plugin, want_id) = match pane.split_once('_') {
        Some(("terminal", id)) => (false, id.parse::<u64>().ok()),
        Some(("plugin", id)) => (true, id.parse::<u64>().ok()),
        _ => (false, pane.parse::<u64>().ok()),
    };
    panes
        .iter()
        .find(|entry| match want_id {
            Some(id) => {
                entry.get("id").and_then(Value::as_u64) == Some(id)
                    && entry.get("is_plugin").and_then(Value::as_bool) == Some(want_plugin)
            },
            None => entry.get("handle").and_then(Value::as_str) == Some(pane),
        })
        .and_then(|entry| entry.get("tab_name"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// What a tool call has to run, after anything only the session can answer has been asked.
///
/// Every tool but one is a pure build from the call itself. `zellij_create` with `kind: agent_tab`
/// is the exception: the tab it is named after is a fact about the session, so it is looked up
/// here rather than guessed at in the builder.
pub async fn plan(
    tool: &str,
    args: &Map<String, Value>,
    ambient_session: Option<&str>,
    target: &Target,
) -> Result<Plan, String> {
    let mut env = CallEnv::from_process();
    env.remote = target.is_remote();
    plan_in(tool, args, ambient_session, &env, target).await
}

/// `ambient_session` is this machine's, and is what the agent's tab is named from wherever the call
/// goes. A call to another machine never falls back to it: a session there is named in the call or
/// left to the remote CLI.
async fn plan_in(
    tool: &str,
    args: &Map<String, Value>,
    ambient_session: Option<&str>,
    env: &CallEnv,
    target: &Target,
) -> Result<Plan, String> {
    let own_session = ambient_session;
    let ambient_session = if target.is_remote() {
        None
    } else {
        ambient_session
    };
    let read = Args::new(args);
    let target_session = read
        .string("session")
        .or_else(|| ambient_session.map(String::from));
    if tool == "zellij_write_input" {
        if let Some(call) = write_input_call(&read, ambient_session)? {
            return Ok(call.into());
        }
    }
    if tool == "zellij_overview" {
        let scope = read.enumerated("scope", "panes");
        if scope == "agents" || scope == "my_agents" {
            let only_tab = if scope == "my_agents" {
                Some(
                    agent_tab(env, own_session, target, target_session.as_deref())
                        .await
                        .0,
                )
            } else {
                None
            };
            let call = Call::One(argv_in(tool, args, ambient_session, env, None)?);
            return Ok(Plan {
                call,
                created: None,
                agents: Some(AgentsView { only_tab }),
                tabs: None,
            });
        }
        if scope == "tabs" {
            let mut agents = args.clone();
            agents.insert("scope".to_owned(), Value::from("agents"));
            let agents_argv = argv_in(tool, &agents, ambient_session, env, None)?;
            let call = Call::One(argv_in(tool, args, ambient_session, env, None)?);
            return Ok(Plan {
                call,
                created: None,
                agents: None,
                tabs: Some(super::summary::TabsView { agents_argv }),
            });
        }
    }
    // a reopen brings a closed pane back where it was, so there is no tab to resolve
    if tool != "zellij_create" || read.string("reopen").is_some() {
        return Ok(Call::One(argv_in(tool, args, ambient_session, env, None)?).into());
    }
    create_kind_allowed(&read)?;
    let session = target_session.clone();
    let created = read.string("exec").is_none().then(|| CreatedPane {
        session: session.clone(),
    });
    if read.enumerated("kind", CREATE_KIND_DEFAULT) != CREATE_KIND_DEFAULT {
        let call = Call::One(argv_in(tool, args, ambient_session, env, None)?);
        return Ok(Plan {
            call,
            created,
            agents: None,
            tabs: None,
        });
    }
    let (tab, placement) = agent_tab(env, own_session, target, target_session.as_deref()).await;
    let argv = argv_in(tool, args, ambient_session, env, Some((&tab, placement)))?;
    if placement == TabPlacement::Existing {
        let call = Call::One(argv);
        return Ok(Plan {
            call,
            created,
            agents: None,
            tabs: None,
        });
    }
    let rename = pane_name(&read).map(|name| RenameAfter {
        session: session.clone(),
        name,
    });
    let call = Call::MakingAgentTab { argv, rename };
    Ok(Plan {
        call,
        created,
        agents: None,
        tabs: None,
    })
}

/// Refuse removed placement options before querying a session.
fn create_kind_allowed(args: &Args) -> Result<(), String> {
    if args.values.contains_key("floating") {
        return Err("`floating` is unsupported; use stacked, agent_tab or tab.".to_owned());
    }
    // a create used to type a command into the pane it made. An agent then read that pane as
    // spent once the command failed, and made another: the pane comes first, the command second
    if let Some(param) = ["command", "run_in"]
        .into_iter()
        .find(|param| args.values.contains_key(*param))
    {
        return Err(format!(
            "zellij_create takes no `{}`: it makes a shell pane and runs nothing in it. Make the \
             pane, then type the command with zellij_write_input (`pane` = the handle this \
             returns, `text`, `submit: true`), and keep using that pane. Only for a one-shot \
             whose exit status you want, pass `exec`: that pane ends with its command.",
            param
        ));
    }
    let kind = args.enumerated("kind", CREATE_KIND_DEFAULT);
    // `name` names a new tab. A pane keeps its generated handle and its command's name, and a
    // `name` given for one is reported as ignored, with the handle the pane got - see
    // `tools::ignored_parameters`
    match kind.as_str() {
        "agent_tab" | "stacked" | "tab" => Ok(()),
        other => Err(format!(
            "`kind` must be agent_tab, stacked or tab, not `{}`.",
            other
        )),
    }
}

/// A stack needs the caller's pane, which is not on another machine.
fn remote_kind_allowed(args: &Args) -> Result<(), String> {
    match args.enumerated("kind", CREATE_KIND_DEFAULT).as_str() {
        "stacked" => Err(
            "`kind: stacked` needs your own pane, which is not in a session on \
             another machine. Use agent_tab, the default, or tab."
                .to_owned(),
        ),
        _ => Ok(()),
    }
}

/// `zellij_write_input` when it is more than one keystroke or one write: a message to submit.
/// `None` for a plain `keys` or `text` call, which [`argv_in`] builds.
fn write_input_call(
    args: &Args<'_>,
    ambient_session: Option<&str>,
) -> Result<Option<Call>, String> {
    if !args.flag("submit") {
        return Ok(None);
    }
    let pane = args.required("pane")?;
    let session = args
        .string("session")
        .or_else(|| ambient_session.map(String::from));
    let scoped = |rest: Vec<String>| -> Vec<String> {
        let mut argv = Vec::new();
        if let Some(session) = &session {
            argv.push("-s".to_owned());
            argv.push(session.clone());
        }
        argv.extend(rest);
        argv
    };
    let press = |key: &str| {
        scoped(vec![
            "action".to_owned(),
            "send-keys".to_owned(),
            flag_value("--pane-id", &pane),
            "--".to_owned(),
            key.to_owned(),
        ])
    };
    if args.keys()?.is_some() {
        return Err("`submit` sends text: pass text, not keys.".to_owned());
    }
    let text = args
        .required("text")
        .map_err(|_| "`submit` needs the `text` to send.".to_owned())?;
    Ok(Some(Call::Sequence(vec![
        scoped(vec![
            "action".to_owned(),
            "paste".to_owned(),
            flag_value("--pane-id", &pane),
            "--".to_owned(),
            text,
        ]),
        press("Enter"),
    ])))
}

/// What `zellij_write_input` with `then` runs once its input went in: the wait, as
/// `zellij_wait_for` builds it, and the read, as `zellij_read_pane` builds it.
pub struct ThenWait {
    /// What the wait is for: `quiet`, `agent_idle` or `match`.
    pub until: String,
    pub wait: Vec<String>,
    pub read: Vec<String>,
    /// Start the wait before the input goes in. `until=match` sees only lines drawn after the wait
    /// began, and a fast command's output can beat a wait started after it. `quiet` and
    /// `agent_idle` count from the input, so they start after it.
    pub before_write: bool,
}

/// The values `then` takes.
pub const THEN_VALUES: &[&str] = &["quiet", "agent_idle", "match"];

/// How long a `then=match` wait runs before the input goes in, so it is listening when the first
/// line comes back. Longer for another machine, where the wait goes over ssh first.
pub fn wait_head_start_ms(remote: bool) -> u64 {
    if remote {
        1500
    } else {
        300
    }
}

/// `zellij_write_input`'s `then`: the wait and the read that follow the input, built by the same
/// code that builds `zellij_wait_for` and `zellij_read_pane`. `None` when the call has no `then`.
pub fn then_wait(
    args: &Map<String, Value>,
    ambient_session: Option<&str>,
    target: &Target,
) -> Result<Option<ThenWait>, String> {
    let mut env = CallEnv::from_process();
    env.remote = target.is_remote();
    let ambient_session = if target.is_remote() {
        None
    } else {
        ambient_session
    };
    then_wait_in(args, ambient_session, &env)
}

fn then_wait_in(
    args: &Map<String, Value>,
    ambient_session: Option<&str>,
    env: &CallEnv,
) -> Result<Option<ThenWait>, String> {
    let read = Args::new(args);
    let Some(until) = read.string("then") else {
        if let Some(param) = ["pattern", "quiet_ms", "timeout_s"]
            .into_iter()
            .find(|param| args.contains_key(*param))
        {
            return Err(format!(
                "`{}` belongs to the wait after the input: pass `then` too.",
                param
            ));
        }
        return Ok(None);
    };
    if !THEN_VALUES.contains(&until.as_str()) {
        return Err(format!(
            "`then` must be quiet, agent_idle or match, not `{}`.",
            until
        ));
    }
    let mut wait = Map::new();
    let mut screen = Map::new();
    for (key, value) in args {
        match key.as_str() {
            "session" | "pane" => {
                wait.insert(key.clone(), value.clone());
                screen.insert(key.clone(), value.clone());
            },
            "pattern" | "quiet_ms" | "timeout_s" => {
                wait.insert(key.clone(), value.clone());
            },
            _ => {},
        }
    }
    wait.insert("until".to_owned(), Value::String(until.clone()));
    if until != "match" && wait.contains_key("pattern") {
        return Err("`pattern` goes with then=match.".to_owned());
    }
    let wait_argv = argv_in("zellij_wait_for", &wait, ambient_session, env, None)
        .map_err(|said| said.replace("`until: match`", "`then: match`"))?;
    let read_argv = argv_in("zellij_read_pane", &screen, ambient_session, env, None)?;
    Ok(Some(ThenWait {
        before_write: until == "match",
        until,
        wait: wait_argv,
        read: read_argv,
    }))
}

/// What `zellij_close` closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseOperation {
    Pane,
    Tab,
}

/// What a `zellij_close` call closes: `operation` when it names one, otherwise the one target the
/// call gave.
///
/// The tool cannot be undone, so it infers only what the call settles: `pane` alone closes that
/// pane, `tab` alone that tab, and `close` is read the same way. Both, or neither, is refused
/// rather than guessed at.
fn close_operation(args: &Args) -> Result<CloseOperation, String> {
    let pane = args.string("pane").is_some();
    let tab = args.string("tab").is_some();
    match args.string("operation").as_deref() {
        Some("close_pane") => Ok(CloseOperation::Pane),
        Some("close_tab") => Ok(CloseOperation::Tab),
        None | Some("close") => match (pane, tab) {
            (true, false) => Ok(CloseOperation::Pane),
            (false, true) => Ok(CloseOperation::Tab),
            (true, true) => Err(
                "Pass `pane` or `tab`, not both: closing cannot be undone, so \
                 this tool does not pick one."
                    .to_owned(),
            ),
            (false, false) => Err("Nothing to close: pass `pane` (a handle) or `tab` (an id \
                 from zellij_overview)."
                .to_owned()),
        },
        Some(other) => Err(format!(
            "`operation` must be close_pane or close_tab, not `{}`. Or leave it out: `pane` or \
             `tab` says what to close.",
            other
        )),
    }
}

/// The name a created pane is given: the `exec` command it runs. The caller does not choose it.
/// A shell pane takes no name, so its title is whatever its shell sets: the directory at the
/// prompt, the running command while one runs.
fn pane_name(args: &Args) -> Option<String> {
    args.string("exec").as_deref().map(default_pane_name)
}

/// The command line a tool call becomes, after the binary's own name.
///
/// Pure: it reads the call and returns argv, so what every tool runs can be tested without a
/// session. `Err` is a call that could not be turned into one - a missing target, an operation
/// without the argument it needs - and is reported to the caller as a failed tool call rather than
/// guessed at.
///
/// A test's way in. The server goes through [`plan`], which asks the session the one question a
/// command line cannot be built without.
#[cfg(test)]
pub fn argv(
    tool: &str,
    args: &Map<String, Value>,
    ambient_session: Option<&str>,
) -> Result<Vec<String>, String> {
    argv_in(tool, args, ambient_session, &CallEnv::from_process(), None)
}

/// The same, told what the process around it looks like.
///
/// Two arguments of `zellij_create` are about the caller's own environment rather than the
/// session's - the shell a `command` runs in, and what `~`, `$VAR` and a relative path mean in a
/// `cwd`. Reading those once, here, keeps the building itself a function of its inputs, so a test
/// can say what `$SHELL` was without changing the environment every other test runs in.
/// `agent_tab` is the tab an `agent_tab` create is going into and whether it is there yet, which
/// [`plan_in`] asked the session about. `None` for every other call.
fn argv_in(
    tool: &str,
    args: &Map<String, Value>,
    ambient_session: Option<&str>,
    env: &CallEnv,
    agent_tab: Option<(&str, TabPlacement)>,
) -> Result<Vec<String>, String> {
    let args = Args::new(args);
    let session = args.string("session");
    // the session is named on the command line where the CLI takes it there, and passed as the
    // global `-s` everywhere else
    let scoped = |rest: Vec<String>| -> Vec<String> {
        let mut argv = Vec::new();
        if let Some(session) = session
            .clone()
            .or_else(|| ambient_session.map(String::from))
        {
            argv.push("-s".to_owned());
            argv.push(session);
        }
        argv.extend(rest);
        argv
    };

    match tool {
        "zellij_overview" => match args.enumerated("scope", "panes").as_str() {
            "sessions" => Ok(vec!["ls".to_owned(), "--json".to_owned()]),
            "agents" | "my_agents" => Ok(scoped(vec![
                "action".to_owned(),
                "list-agents".to_owned(),
                "--json".to_owned(),
            ])),
            "panes" | "tabs" => {
                let mut rest = vec![
                    "action".to_owned(),
                    "list-panes".to_owned(),
                    "--json".to_owned(),
                ];
                if args.flag("include_hidden") {
                    rest.push("--all".to_owned());
                }
                Ok(scoped(rest))
            },
            other => Err(format!(
                "`scope` must be panes, tabs, agents, my_agents, sessions or fleet, not `{}`.",
                other
            )),
        },
        "zellij_read_pane" if args.flag("last_reply") => {
            if args.flag("full") || args.flag("ansi") {
                return Err(
                    "`last_reply` reads the agent's transcript, not the screen: pass it \
                            without full or ansi."
                        .to_owned(),
                );
            }
            Ok(scoped(vec![
                "action".to_owned(),
                "last-reply".to_owned(),
                "--pane-id".to_owned(),
                args.required("pane")?,
                "--json".to_owned(),
            ]))
        },
        "zellij_read_pane" => {
            let mut rest = vec![
                "action".to_owned(),
                "dump-screen".to_owned(),
                "--pane-id".to_owned(),
                args.required("pane")?,
            ];
            if args.flag("full") {
                rest.push("--full".to_owned());
            }
            if args.flag("ansi") {
                rest.push("--ansi".to_owned());
            }
            Ok(scoped(rest))
        },
        "zellij_wait_for" => {
            let until = args.enumerated("until", "exit");
            if ![
                "exit",
                "match",
                "quiet",
                "ready",
                "agent_idle",
                "agent_waiting",
                "agent_change",
            ]
            .contains(&until.as_str())
            {
                return Err(format!(
                    "`until` must be exit, match, quiet, ready, agent_idle, agent_waiting or agent_change, \
                     not `{}`.",
                    until
                ));
            }
            let mut rest = vec![
                "action".to_owned(),
                "wait".to_owned(),
                if until == "agent_change" {
                    args.string("pane").unwrap_or_default()
                } else {
                    args.required("pane")?
                },
                "--for".to_owned(),
                // the tool's enum spells its values the way its other enums do; the CLI's are
                // kebab-case
                until.replace('_', "-"),
            ];
            if rest[2].is_empty() {
                rest.remove(2);
            }
            if until == "match" {
                rest.push("--match".to_owned());
                rest.push(args.required("pattern").map_err(|_| {
                    "`until: match` needs a `pattern` to match against.".to_owned()
                })?);
            }
            if let Some(quiet_ms) = args.string("quiet_ms") {
                rest.push("--quiet-ms".to_owned());
                rest.push(quiet_ms);
            }
            // a wait with no timeout blocks until the pane does something, which for a pane that
            // never will is forever. The tool's own description has always named this default;
            // applying it here is what makes the two agree, and it is what stops an abandoned
            // call from holding a client connection to the session for the life of the pane
            rest.push("--timeout".to_owned());
            rest.push(
                args.string("timeout_s")
                    .unwrap_or_else(|| env.wait_timeout_s.to_string()),
            );
            Ok(scoped(rest))
        },
        "zellij_write_input" => {
            let pane = args.required("pane")?;
            match (args.keys()?, args.string("text")) {
                (Some(_), Some(_)) => Err(
                    "Pass `keys` or `text`, not both: one presses keys and the other writes \
                     characters."
                        .to_owned(),
                ),
                // `send-keys` takes one key per argument and presses them in order
                (Some(keys), None) => {
                    let mut rest = vec![
                        "action".to_owned(),
                        "send-keys".to_owned(),
                        "--pane-id".to_owned(),
                        pane,
                        "--".to_owned(),
                    ];
                    rest.extend(keys);
                    Ok(scoped(rest))
                },
                (None, Some(text)) => Ok(scoped(vec![
                    "action".to_owned(),
                    "write-chars".to_owned(),
                    "--pane-id".to_owned(),
                    pane,
                    "--".to_owned(),
                    text,
                ])),
                (None, None) => Err("Nothing to send: pass `keys` or `text`.".to_owned()),
            }
        },
        "zellij_create" if args.string("reopen").is_some() => {
            let reopen = args.string("reopen").unwrap_or_default();
            // the pane comes back as it was: its tab, its directory, its handle, its line
            if let Some(param) = ["kind", "exec", "cwd", "name"]
                .into_iter()
                .find(|param| args.values.contains_key(*param))
            {
                return Err(format!(
                    "`reopen` brings a closed pane back as it was, and takes no `{}`.",
                    param
                ));
            }
            let mut rest = vec!["action".to_owned(), "reopen-pane".to_owned()];
            match reopen.as_str() {
                "" => return Err("`reopen` is `last` or the handle of a closed pane.".to_owned()),
                "last" => rest.push("--last".to_owned()),
                handle => rest.push(flag_value("--handle", handle)),
            }
            Ok(scoped(rest))
        },
        "zellij_create" => {
            create_kind_allowed(&args)?;
            let kind = args.enumerated("kind", CREATE_KIND_DEFAULT);
            let command = args.string("exec");
            // without `exec` the pane is a plain shell, made ready for the caller to type into.
            // `exec` hands its command to the server as `$SHELL -c`, and waits for nothing
            let shell_mode = command.is_none();
            let wait_ready = shell_mode && args.flag_or("wait_ready", true);
            // the end of every create's command line: the readiness wait, or the command after
            // `--`, which has to come last because everything after it is the command's own argv
            let finish = |rest: &mut Vec<String>| {
                if wait_ready {
                    rest.push("--wait-ready".to_owned());
                    rest.push(flag_value("--ready-timeout", READY_TIMEOUT_DEFAULT_S));
                }
                if let (false, Some(command)) = (shell_mode, &command) {
                    rest.push("--".to_owned());
                    // this machine's `$SHELL` names a path on this machine
                    let shell = if env.remote { None } else { env.shell.clone() };
                    rest.extend(shell_command(command.clone(), shell));
                }
            };
            if env.remote {
                remote_kind_allowed(&args)?;
            }
            let mut rest = vec!["action".to_owned()];
            match kind.as_str() {
                "agent_tab" => {
                    let Some((tab, placement)) = agent_tab else {
                        return Err(
                            "`kind: agent_tab` puts the pane in the agent's own tab, which this \
                             call did not resolve before building a command line."
                                .to_owned(),
                        );
                    };
                    rest.push("new-pane".to_owned());
                    rest.push(match placement {
                        TabPlacement::Existing => flag_value("--in-tab", tab),
                        TabPlacement::Made => flag_value("--new-tab", tab),
                    });
                    // the agent's tab is not the person's, so neither form takes their focus.
                    // `--in-tab` already leaves it alone; `--new-tab` switches to what it made
                    // unless it is told this
                    rest.push("--no-focus".to_owned());
                    if let Some(cwd) = args.string("cwd") {
                        rest.push(flag_value("--cwd", &create_cwd(&cwd, env)?));
                    }
                    // a pane that arrives with its tab is named afterwards, by `RenameAfter`:
                    // `--new-tab` and `--name` conflict, because one flag cannot mean both
                    if placement == TabPlacement::Existing {
                        if let Some(name) = pane_name(&args) {
                            rest.push(flag_value("--name", &name));
                        }
                    }
                    finish(&mut rest);
                },
                "stacked" => {
                    rest.push("new-pane".to_owned());
                    // Stack onto the caller's pane. The CLI requires ZELLIJ_PANE_ID.
                    rest.push("--near-current-pane".to_owned());
                    rest.push("--stacked".to_owned());
                    if let Some(cwd) = args.string("cwd") {
                        rest.push(flag_value("--cwd", &create_cwd(&cwd, env)?));
                    }
                    if let Some(name) = pane_name(&args) {
                        rest.push(flag_value("--name", &name));
                    }
                    finish(&mut rest);
                },
                "tab" => {
                    rest.push("new-tab".to_owned());
                    // an agent's tab leaves the person's focus alone, whatever the CLI would
                    // conclude from this server's own environment
                    rest.push("--no-focus".to_owned());
                    if let Some(cwd) = args.string("cwd") {
                        rest.push(flag_value("--cwd", &create_cwd(&cwd, env)?));
                    }
                    if let Some(name) = args.string("name") {
                        rest.push(flag_value("--name", &name));
                    }
                    finish(&mut rest);
                },
                other => {
                    return Err(format!(
                        "`kind` must be agent_tab, stacked or tab, not `{}`.",
                        other
                    ));
                },
            }
            Ok(scoped(rest))
        },
        // the two that cannot be undone, in their own tool. The CLI confirms them
        // for a person and refuses off a terminal; a tool call has already been approved by
        // whatever gates tool calls, so it answers the confirmation here rather than hanging on a
        // prompt nobody can see
        "zellij_close" => {
            let rest = match close_operation(&args)? {
                CloseOperation::Pane => vec![
                    "action".to_owned(),
                    "close-pane".to_owned(),
                    "--pane-id".to_owned(),
                    args.required("pane")?,
                    "--yes".to_owned(),
                ],
                // `close-tab-by-id` takes its id as an argument rather than behind `--tab-id`, and
                // it has no confirmation to answer: the flags the pane verb takes were a clap
                // error here, on every call, from the day this tool was written
                CloseOperation::Tab => vec![
                    "action".to_owned(),
                    "close-tab-by-id".to_owned(),
                    args.required("tab")?,
                ],
            };
            Ok(scoped(rest))
        },
        // a restart outlives any request deadline, and this server dies with the agent it may be
        // restarting: it always runs detached, in a floating pane of its own
        "zellij_restart_agent" => {
            let mode = match args.required("mode")?.as_str() {
                "fresh" => "--fresh",
                "resume" => "--resume",
                other => {
                    return Err(format!("`mode` must be fresh or resume, not `{}`.", other));
                },
            };
            if mode == "--resume" && args.string("seed").is_some() {
                return Err(
                    "`seed` is the first prompt of a new session: pass it with mode=fresh."
                        .to_owned(),
                );
            }
            let mut rest = vec![
                "action".to_owned(),
                "agent-restart".to_owned(),
                flag_value("--pane", &args.required("pane")?),
                mode.to_owned(),
                "--detach".to_owned(),
                "--json".to_owned(),
            ];
            for (param, flag) in [
                ("before", "--before"),
                ("expect_file", "--expect-file"),
                ("seed", "--seed"),
                ("launch", "--launch"),
                ("timeout", "--timeout"),
            ] {
                if let Some(value) = args.string(param) {
                    rest.push(flag_value(flag, &value));
                }
            }
            Ok(scoped(rest))
        },
        // `zellij_message_agent` is routed and given its sender in `ZellijMcp::send`; this is its command
        // line on this machine, from a caller with no pane of its own
        "zellij_message_agent" => {
            let route = super::send::Route {
                target: Target::Local,
                session: args.string("session"),
                to: args.required("to")?,
            };
            let sender = super::send::Sender {
                address: "-/-/mcp".to_owned(),
                name: None,
                tab: None,
            };
            super::send::argv(&route, &sender, args.values)
        },
        other => Err(format!("`{}` is not a tool of this server.", other)),
    }
}

/// What the process around a call looks like, read once at the top of it.
///
/// Every field answers a question about the caller rather than about the session, and none of them
/// can be answered from the tool call alone. Holding them in one struct is what lets `argv_in`
/// stay pure and a test be told what it is pretending to be.
struct CallEnv {
    /// `$SHELL`: the shell a `command` is handed to.
    shell: Option<String>,
    /// `$HOME`: what a leading `~` in a `cwd` means.
    home: Option<String>,
    /// Where a relative `cwd` starts from: this process's own directory.
    base: PathBuf,
    /// `$ZELLIJ_PANE_ID`: the pane this server is running in, and so which tab the agent is in.
    /// Absent when the server was not started inside a pane.
    pane: Option<String>,
    /// How a `$VAR` in a `cwd` is looked up. `Send + Sync` because a call holds this across the
    /// child process it runs to find the agent's own tab.
    var: Box<dyn Fn(&str) -> Option<String> + Send + Sync>,
    /// The call goes to a session on another machine, where this one's `$SHELL`, paths and
    /// files mean nothing.
    remote: bool,
    /// How long a `zellij_wait_for` without `timeout_s` waits: [`wait_timeout_s`].
    wait_timeout_s: u64,
}

impl CallEnv {
    /// The real one: this server's own environment and directory.
    fn from_process() -> Self {
        CallEnv {
            shell: std::env::var("SHELL").ok(),
            home: std::env::var("HOME").ok(),
            base: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            pane: std::env::var("ZELLIJ_PANE_ID")
                .ok()
                .filter(|pane| !pane.trim().is_empty()),
            var: Box::new(|name| std::env::var(name).ok()),
            remote: false,
            wait_timeout_s: wait_timeout_s(),
        }
    }
}

/// The shell a `command` is run through: the caller's own, or `/bin/sh` when it has none.
///
/// `$SHELL` is what the operator chose, so `-c` in it behaves the way their own scripts do. A
/// variable set to nothing is not a shell, so an empty value counts as absent rather than as a
/// command line that would fail to exec.
fn shell_for_command(env_shell: Option<String>) -> String {
    env_shell
        .filter(|shell| !shell.trim().is_empty())
        .unwrap_or_else(|| "/bin/sh".to_owned())
}

/// A command given as one string, handed to a shell as one word.
///
/// The server execs the argv after `--` itself, with no shell in between, so a whitespace split
/// made `&&`, a pipe, a quote and a `$VAR` into literal arguments of the first word - `cd x && y`
/// reported `Command not found: cd`. `<shell> -c <command>` is what makes them mean what the
/// caller wrote. Nothing here parses the command; the shell does, and it is not interactive, so no
/// rc file or line editor rewrites it on the way.
fn shell_command(command: String, env_shell: Option<String>) -> Vec<String> {
    vec![shell_for_command(env_shell), "-c".to_owned(), command]
}

/// A create's `cwd`: resolved here for this machine, and passed through for another, where only
/// an absolute path means one thing.
fn create_cwd(cwd: &str, env: &CallEnv) -> Result<String, String> {
    if !env.remote {
        return resolve_cwd(cwd, env);
    }
    if !cwd.starts_with('/') {
        return Err(format!(
            "`cwd` {} is not an absolute path. On another machine `~`, `$VAR` and a relative \
             path have no meaning this server can resolve: write the whole path.",
            cwd
        ));
    }
    Ok(cwd.to_owned())
}

/// A `cwd` as the server will take it: expanded, absolute, and known to be a directory.
///
/// `--cwd` reaches the server as a path and nothing expands it there, so `~/x`, `$HOME/x` and a
/// relative path were dropped without a word and the pane opened in the session's own directory
/// instead. Expanding here, against this process's environment, is the only place that can mean
/// what the caller meant. Refusing a path that is not a directory turns the rest of that silence
/// into an answer: a wrong `cwd` is a failed call, not a pane in the wrong place.
fn resolve_cwd(cwd: &str, env: &CallEnv) -> Result<String, String> {
    let expanded = shellexpand::full_with_context(
        cwd,
        || env.home.clone(),
        |name| Ok::<Option<String>, std::convert::Infallible>((env.var)(name)),
    )
    .map_err(|e| format!("`cwd` {} could not be expanded: {}", cwd, e))?;
    let path = Path::new(expanded.as_ref());
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env.base.join(path)
    };
    if !resolved.is_dir() {
        return Err(format!("`cwd` {} is not a directory.", resolved.display()));
    }
    Ok(resolved.to_string_lossy().into_owned())
}

/// The session an unqualified tool call is about: whatever this server was started inside, by its
/// current name, so a `rename-session` is followed.
pub fn ambient_session() -> Option<String> {
    zellij_utils::sessions::own_session_name().filter(|name| !name.is_empty())
}

/// The environment a tool call reports about itself, for the structured result.
pub fn call_context(argv: &[String]) -> BTreeMap<String, String> {
    let mut context = BTreeMap::new();
    context.insert("command".to_owned(), format!("zellij {}", argv.join(" ")));
    context
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().expect("an object").clone()
    }

    /// A process for a test to pretend to be, so a built command line does not change with
    /// whoever's shell and home directory the suite happens to run under.
    fn call_env(
        shell: Option<&str>,
        home: Option<&str>,
        base: &Path,
        vars: &[(&str, &str)],
    ) -> CallEnv {
        let vars: BTreeMap<String, String> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        CallEnv {
            shell: shell.map(str::to_owned),
            home: home.map(str::to_owned),
            base: base.to_path_buf(),
            pane: None,
            var: Box::new(move |name| vars.get(name).cloned()),
            remote: false,
            wait_timeout_s: WAIT_TIMEOUT_DEFAULT_S,
        }
    }

    /// The env every call in this suite is built in unless it says otherwise.
    fn a_shell_env() -> CallEnv {
        call_env(Some("/bin/zsh"), Some("/home/user"), Path::new("/"), &[])
    }

    fn built(tool: &str, value: Value, session: Option<&str>, env: &CallEnv) -> Vec<String> {
        argv_in(tool, &args(value), session, env, None).expect("a call that builds")
    }

    fn line(tool: &str, value: Value, session: Option<&str>) -> String {
        built(tool, value, session, &a_shell_env()).join(" ")
    }

    /// A `kind: agent_tab` create, told which tab it is going into and whether that tab is there.
    fn in_agent_tab(
        value: Value,
        session: Option<&str>,
        tab: &str,
        placement: TabPlacement,
    ) -> String {
        argv_in(
            "zellij_create",
            &args(value),
            session,
            &a_shell_env(),
            Some((tab, placement)),
        )
        .expect("a call that builds")
        .join(" ")
    }

    fn refusal(tool: &str, value: Value) -> String {
        argv_in(tool, &args(value), None, &a_shell_env(), None)
            .expect_err("a call that cannot be built")
    }

    #[test]
    fn the_ambient_session_is_used_when_the_call_does_not_name_one() {
        assert_eq!(
            line("zellij_overview", json!({}), Some("work")),
            "-s work action list-panes --json"
        );
    }

    #[test]
    fn a_named_session_beats_the_ambient_one() {
        assert_eq!(
            line("zellij_overview", json!({"session": "other"}), Some("work")),
            "-s other action list-panes --json"
        );
    }

    #[test]
    fn a_call_with_no_session_anywhere_lets_the_cli_resolve_it() {
        assert_eq!(
            line("zellij_overview", json!({}), None),
            "action list-panes --json"
        );
    }

    #[test]
    fn the_agent_scope_is_the_association_verb() {
        assert_eq!(
            line("zellij_overview", json!({"scope": "agents"}), Some("work")),
            "-s work action list-agents --json"
        );
    }

    #[test]
    fn the_session_scope_asks_about_the_machine_and_not_about_a_session() {
        // `-s` would be asking one session to list them all
        assert_eq!(
            line(
                "zellij_overview",
                json!({"scope": "sessions"}),
                Some("work")
            ),
            "ls --json"
        );
    }

    #[test]
    fn reading_a_pane_names_the_pane() {
        assert_eq!(
            line(
                "zellij_read_pane",
                json!({"pane": "sunny-otter", "full": true}),
                Some("work")
            ),
            "-s work action dump-screen --pane-id sunny-otter --full"
        );
    }

    #[test]
    fn a_pane_is_never_implied() {
        assert!(refusal("zellij_read_pane", json!({})).contains("`pane` is required"));
        assert!(refusal("zellij_write_input", json!({"keys": "Enter"})).contains("`pane`"));
    }

    #[test]
    fn keys_and_text_are_different_verbs() {
        assert_eq!(
            line(
                "zellij_write_input",
                json!({"pane": "3", "keys": "Ctrl c"}),
                None
            ),
            "action send-keys --pane-id 3 -- Ctrl c"
        );
        assert_eq!(
            line(
                "zellij_write_input",
                json!({"pane": "3", "text": "hello"}),
                None
            ),
            "action write-chars --pane-id 3 -- hello"
        );
    }

    #[test]
    fn sending_neither_or_both_is_refused_rather_than_guessed() {
        assert!(refusal("zellij_write_input", json!({"pane": "3"})).contains("Nothing to send"));
        assert!(refusal(
            "zellij_write_input",
            json!({"pane": "3", "keys": "Enter", "text": "hi"})
        )
        .contains("not both"));
    }

    #[test]
    fn a_matched_wait_needs_something_to_match() {
        assert_eq!(
            line(
                "zellij_wait_for",
                json!({"pane": "3", "until": "match", "pattern": "done"}),
                None
            ),
            "action wait 3 --for match --match done --timeout 300"
        );
        assert!(
            refusal("zellij_wait_for", json!({"pane": "3", "until": "match"}))
                .contains("needs a `pattern`")
        );
    }

    #[test]
    fn a_ready_wait_is_the_cli_ready_wait() {
        assert_eq!(
            line(
                "zellij_wait_for",
                json!({"pane": "sunny-otter", "until": "ready"}),
                None
            ),
            "action wait sunny-otter --for ready --timeout 300"
        );
        assert_eq!(
            line(
                "zellij_wait_for",
                json!({"pane": "3", "until": "ready", "quiet_ms": 800, "timeout_s": 20}),
                None
            ),
            "action wait 3 --for ready --quiet-ms 800 --timeout 20"
        );
        assert!(
            refusal("zellij_wait_for", json!({"pane": "3", "until": "soon"}))
                .contains("exit, match, quiet, ready, agent_idle, agent_waiting or agent_change")
        );
    }

    #[test]
    fn an_agent_wait_is_the_cli_agent_wait() {
        assert_eq!(
            line(
                "zellij_wait_for",
                json!({"pane": "sunny-otter", "until": "agent_idle"}),
                None
            ),
            "action wait sunny-otter --for agent-idle --timeout 300"
        );
        assert_eq!(
            line(
                "zellij_wait_for",
                json!({"pane": "3", "until": "agent_waiting", "timeout_s": 60}),
                None
            ),
            "action wait 3 --for agent-waiting --timeout 60"
        );
    }

    #[test]
    fn agent_change_wait_reuses_the_optional_pane_parameter() {
        assert_eq!(
            line("zellij_wait_for", json!({"until": "agent_change"}), None),
            "action wait --for agent-change --timeout 300"
        );
        assert_eq!(
            line(
                "zellij_wait_for",
                json!({"until": "agent_change", "pane": "sunny-otter"}),
                None
            ),
            "action wait sunny-otter --for agent-change --timeout 300"
        );
        assert!(refusal("zellij_wait_for", json!({"until": "exit"})).contains("pane"));
    }

    #[test]
    fn a_last_reply_reads_the_transcript_and_not_the_screen() {
        assert_eq!(
            line(
                "zellij_read_pane",
                json!({"pane": "sunny-otter", "last_reply": true}),
                None
            ),
            "action last-reply --pane-id sunny-otter --json"
        );
        assert!(refusal(
            "zellij_read_pane",
            json!({"pane": "3", "last_reply": true, "full": true})
        )
        .contains("without full or ansi"));
    }

    #[tokio::test]
    async fn the_tab_summary_lists_the_panes_and_joins_the_agents_of_the_same_session() {
        let plan = plan_in(
            "zellij_overview",
            &args(json!({"scope": "tabs", "include_hidden": true})),
            Some("work"),
            &a_shell_env(),
            &Target::Local,
        )
        .await
        .ok()
        .unwrap();
        let Call::One(argv) = plan.call else {
            panic!("not one command");
        };
        assert_eq!(argv.join(" "), "-s work action list-panes --json --all");
        assert!(
            plan.agents.is_none(),
            "the agent view would regroup the answer"
        );
        assert_eq!(
            plan.tabs.expect("a tab view").agents_argv.join(" "),
            "-s work action list-agents --json"
        );
    }

    #[tokio::test]
    async fn a_submitted_message_is_a_paste_then_enter() {
        let plan = plan_in(
            "zellij_write_input",
            &args(json!({"pane": "sunny-otter", "text": "line one\nline two", "submit": true})),
            Some("work"),
            &a_shell_env(),
            &Target::Local,
        )
        .await
        .ok()
        .unwrap();
        let Call::Sequence(argvs) = plan.call else {
            panic!("not a sequence");
        };
        assert_eq!(
            argvs,
            vec![
                vec![
                    "-s",
                    "work",
                    "action",
                    "paste",
                    "--pane-id=sunny-otter",
                    "--",
                    "line one\nline two"
                ],
                vec![
                    "-s",
                    "work",
                    "action",
                    "send-keys",
                    "--pane-id=sunny-otter",
                    "--",
                    "Enter"
                ],
            ]
        );
        for refused in [
            json!({"pane": "3", "submit": true}),
            json!({"pane": "3", "keys": "Enter", "submit": true}),
        ] {
            assert!(
                plan_in(
                    "zellij_write_input",
                    &args(refused.clone()),
                    None,
                    &a_shell_env(),
                    &Target::Local,
                )
                .await
                .is_err(),
                "{}",
                refused
            );
        }
    }

    #[test]
    fn my_agents_is_the_agent_walk_filtered_to_my_tab_with_ages() {
        assert_eq!(
            line(
                "zellij_overview",
                json!({"scope": "my_agents"}),
                Some("work")
            ),
            "-s work action list-agents --json"
        );
        let answer = r#"[
            {"handle": "a", "name": "project-1", "self": true, "tab_name": "dev-zj", "state": "working", "state_at": 1000000,
             "last_output_at": 1055000},
            {"handle": "b", "tab_name": "dev", "state": "done", "state_at": 1000000}
        ]"#;
        let mine = AgentsView {
            only_tab: Some("dev-zj".to_owned()),
        }
        .shape(answer, 1_060_000)
        .unwrap();
        let mine: Value = serde_json::from_str(&mine).unwrap();
        let rows = mine.as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["handle"], "a");
        assert_eq!(rows[0]["name"], "project-1");
        assert_eq!(rows[0]["self"], true);
        assert_eq!(rows[0]["state_age_s"], 60);
        assert_eq!(rows[0]["output_age_s"], 5);
        // every agent; a row with no output keeps no output age
        let long = format!("claude -- {}\nmore", "x".repeat(300));
        let all = AgentsView { only_tab: None }
            .shape(
                &json!([{"handle": "b", "state_at": 1000000, "command": long}]).to_string(),
                1_002_500,
            )
            .unwrap();
        let all: Value = serde_json::from_str(&all).unwrap();
        assert_eq!(all[0]["state_age_s"], 2);
        assert!(all[0].get("output_age_s").is_none());
        let command = all[0]["command"].as_str().unwrap();
        assert_eq!(command.chars().count(), AGENT_COMMAND_MAX);
        assert!(
            command.ends_with('…') && !command.contains('\n'),
            "{}",
            command
        );
        assert!(AgentsView { only_tab: None }.shape("not json", 0).is_none());
    }

    #[test]
    fn a_wait_defaults_to_the_panes_command_exiting() {
        assert_eq!(
            line("zellij_wait_for", json!({"pane": "3"}), None),
            "action wait 3 --for exit --timeout 300"
        );
    }

    #[test]
    fn a_wait_is_always_bounded_and_the_bound_is_the_one_advertised() {
        // an unbounded wait is a child process that outlives the client that asked for it. The
        // default is the one the tool's own parameter description promises
        let spec = crate::mcp::tools::tool_spec("zellij_wait_for").unwrap();
        let advertised = |seconds: u64| {
            crate::mcp::tools::input_schema_with(spec, seconds)["properties"]["timeout_s"]
                ["default"]
                .clone()
        };
        assert_eq!(advertised(WAIT_TIMEOUT_DEFAULT_S), json!(300));
        assert!(line("zellij_wait_for", json!({"pane": "3"}), None).contains("--timeout 300"));
        // the config's mcp_wait_timeout moves both: what is advertised, and what is applied
        let mut env = a_shell_env();
        env.wait_timeout_s = 50;
        assert!(built("zellij_wait_for", json!({"pane": "3"}), None, &env)
            .join(" ")
            .contains("--timeout 50"));
        assert_eq!(advertised(50), json!(50));
        let described = crate::mcp::tools::description_with(spec, 50);
        assert!(
            described.contains("gives up after 50 seconds"),
            "{}",
            described
        );
        assert!(!described.contains("300"), "{}", described);
        assert!(line(
            "zellij_wait_for",
            json!({"pane": "3", "timeout_s": 5}),
            None
        )
        .contains("--timeout 5"));
    }

    #[test]
    fn a_create_makes_a_shell_pane_and_waits_for_it_by_default() {
        // a shell pane has no name of its own: its title is what its shell sets
        assert_eq!(
            line("zellij_create", json!({"kind": "stacked"}), Some("work")),
            "-s work action new-pane --near-current-pane --stacked --wait-ready --ready-timeout=10"
        );
        assert_eq!(
            line("zellij_create", json!({"kind": "tab"}), None),
            "action new-tab --no-focus --wait-ready --ready-timeout=10"
        );
        assert_eq!(
            in_agent_tab(json!({}), Some("work"), "work-zj", TabPlacement::Made),
            "-s work action new-pane --new-tab=work-zj --no-focus --wait-ready --ready-timeout=10"
        );
        // and the one bound is the one the CLI applies by default
        assert_eq!(READY_TIMEOUT_DEFAULT_S, "10");
    }

    #[test]
    fn a_create_refuses_a_command_and_says_to_type_it_into_the_pane() {
        for given in [
            json!({"kind": "stacked", "command": "cargo test"}),
            json!({"command": "make", "run_in": "shell"}),
            json!({"kind": "tab", "run_in": "exec"}),
        ] {
            let refused = refusal("zellij_create", given.clone());
            assert!(refused.contains("zellij_write_input"), "{}", refused);
            assert!(refused.contains("`exec`"), "{}", refused);
        }
    }

    #[test]
    fn reopen_runs_reopen_pane_and_takes_nothing_else() {
        assert_eq!(
            line("zellij_create", json!({"reopen": "last"}), Some("work")),
            "-s work action reopen-pane --last"
        );
        assert_eq!(
            line("zellij_create", json!({"reopen": "sunny-otter"}), None),
            "action reopen-pane --handle=sunny-otter"
        );
        let refused = argv_in(
            "zellij_create",
            &args(json!({"reopen": "last", "exec": "ls"})),
            None,
            &a_shell_env(),
            None,
        )
        .unwrap_err();
        assert!(refused.contains("`exec`"), "{}", refused);
    }

    #[test]
    fn exec_hands_the_command_to_the_server_and_waits_for_nothing() {
        // a one-shot command whose exit status the caller wants: the pane is named after it
        for wait_ready in [true, false] {
            assert_eq!(
                line(
                    "zellij_create",
                    json!({"kind": "stacked", "exec": "make",
                           "wait_ready": wait_ready}),
                    None
                ),
                "action new-pane --near-current-pane --stacked --name=make -- /bin/zsh -c make"
            );
        }
        // the negative control: a shell pane that is told not to wait answers at once
        assert_eq!(
            line(
                "zellij_create",
                json!({"kind": "stacked", "wait_ready": false}),
                None
            ),
            "action new-pane --near-current-pane --stacked"
        );
    }

    #[tokio::test]
    async fn a_shell_create_reads_its_pane_back_and_an_exec_one_does_not() {
        let plan = plan_in(
            "zellij_create",
            &args(json!({"kind": "stacked", "cwd": "/"})),
            Some("work"),
            &a_shell_env(),
            &Target::Local,
        )
        .await
        .expect("a plan");
        let created = plan.created.expect("a shell pane to read back");
        assert_eq!(
            created.list_argv().join(" "),
            "-s work action list-panes --json"
        );
        let plan = plan_in(
            "zellij_create",
            &args(json!({"kind": "stacked", "exec": "ls"})),
            None,
            &a_shell_env(),
            &Target::Local,
        )
        .await
        .expect("a plan");
        assert!(plan.created.is_none());
        // and no other tool reads a pane back
        let plan = plan_in(
            "zellij_read_pane",
            &args(json!({"pane": "3"})),
            None,
            &a_shell_env(),
            &Target::Local,
        )
        .await
        .expect("a plan");
        assert!(plan.created.is_none());
    }

    #[test]
    fn create_only_accepts_stacks_and_tabs() {
        let stacked = line("zellij_create", json!({"kind": "stacked"}), None);
        assert!(stacked.contains("--near-current-pane"));
        assert!(stacked.contains("--stacked"));
        assert!(!stacked.contains("--floating"));
        for kind in ["pane", "floating"] {
            assert!(refusal("zellij_create", json!({"kind": kind}))
                .contains("must be agent_tab, stacked or tab"));
        }
    }

    #[test]
    fn a_created_panes_command_comes_after_the_double_dash() {
        assert_eq!(
            line(
                "zellij_create",
                json!({"kind": "stacked", "exec": "cargo test"}),
                Some("work")
            ),
            "-s work action new-pane --near-current-pane --stacked --name=cargo test -- \
             /bin/zsh -c cargo test"
        );
    }

    #[test]
    fn a_pane_opens_beside_the_agents_own_pane_and_not_beside_the_persons() {
        // bare `new-pane` lands beside whichever pane a person is focused on, so identical calls
        // used to land in different places and shrink whatever the person was reading
        assert!(line("zellij_create", json!({"kind": "stacked"}), None)
            .starts_with("action new-pane --near-current-pane"));
    }

    #[test]
    fn the_agents_tab_is_named_after_the_tab_the_agent_is_in() {
        assert_eq!(agent_tab_name(Some("work")), "work-zj");
        // an agent working inside one of these does not nest a second
        assert_eq!(agent_tab_name(Some("work-zj")), "work-zj");
        // no pane means no tab to be named after
        assert_eq!(agent_tab_name(None), "zj");
        assert_eq!(agent_tab_name(Some("")), "zj");
        assert_eq!(agent_tab_name(Some("  ")), "zj");
    }

    #[test]
    fn a_create_asks_for_the_agents_tab_by_name_and_makes_it_only_when_it_is_not_there() {
        // the tab that exists: nothing moves the focus, and the pane carries its name
        assert_eq!(
            in_agent_tab(
                json!({"exec": "cargo test"}),
                Some("work"),
                "work-zj",
                TabPlacement::Existing
            ),
            "-s work action new-pane --in-tab=work-zj --no-focus --name=cargo test -- /bin/zsh -c \
             cargo test"
        );
        // and the tab that does not: `--new-tab` takes no `--name`, and would take the person's
        // focus with it without `--no-focus`
        assert_eq!(
            in_agent_tab(
                json!({"exec": "cargo test"}),
                Some("work"),
                "work-zj",
                TabPlacement::Made
            ),
            "-s work action new-pane --new-tab=work-zj --no-focus -- /bin/zsh -c cargo test"
        );
    }

    #[test]
    fn the_pane_list_says_whether_the_agents_tab_is_there_yet() {
        // the decision the create used to make by running a command line and reading its exit
        // code: one payload, one answer, before anything runs
        let panes = r#"[
            {"id": 0, "is_plugin": false, "handle": "sunny-otter", "tab_name": "work"},
            {"id": 1, "is_plugin": false, "handle": "brave-lynx", "tab_name": "work-zj"}
        ]"#;
        assert!(tab_exists(panes, "work-zj"));
        assert!(tab_exists(panes, "work"));
        assert!(!tab_exists(panes, "notes-zj"));
        // an answer that is not a pane list
        assert!(!tab_exists("not json", "work-zj"));
        // a tab is made when nothing says it is there, and reused when something does
        for (panes, tab, placement) in [
            (panes, "work-zj", TabPlacement::Existing),
            (panes, "notes-zj", TabPlacement::Made),
        ] {
            let decided = if tab_exists(panes, tab) {
                TabPlacement::Existing
            } else {
                TabPlacement::Made
            };
            assert_eq!(decided, placement, "{}", tab);
        }
    }

    #[test]
    fn a_value_that_begins_with_a_dash_still_reaches_the_cli_as_a_value() {
        // `--name --force` is a clap usage error, and clap exits 2 for that exactly as it does for
        // a tab nothing answers to. `--name=--force` is the form that cannot be read as a flag
        assert_eq!(
            in_agent_tab(
                json!({"exec": "--force"}),
                Some("work"),
                "work-zj",
                TabPlacement::Existing
            ),
            "-s work action new-pane --in-tab=work-zj --no-focus --name=--force -- /bin/zsh -c \
             --force"
        );
        // and the same for a pane named after a command that starts with a flag
        assert_eq!(
            line(
                "zellij_create",
                json!({"kind": "stacked", "exec": "--force --now"}),
                None
            ),
            "action new-pane --near-current-pane --stacked --name=--force --now -- /bin/zsh -c --force --now"
        );
        // a tab that begins with a dash is a tab name, not a flag, on both forms
        assert!(
            in_agent_tab(json!({}), None, "-zj", TabPlacement::Existing).contains("--in-tab=-zj")
        );
        assert!(in_agent_tab(json!({}), None, "-zj", TabPlacement::Made).contains("--new-tab=-zj"));
    }

    #[test]
    fn a_pane_that_arrives_with_its_tab_is_named_in_a_second_command() {
        let rename = RenameAfter {
            session: Some("work".to_owned()),
            name: "cargo test".to_owned(),
        };
        assert_eq!(
            rename.argv("terminal_3").join(" "),
            "-s work action rename-pane --pane-id=terminal_3 -- cargo test"
        );
        assert_eq!(
            reported_pane_id("tab_id: 2\npane_id: terminal_3\nhandle: sunny-otter\n"),
            Some("terminal_3".to_owned())
        );
        // a create that printed no pane leaves the pane unnamed rather than renaming one it guessed
        assert_eq!(reported_pane_id("handle: sunny-otter\n"), None);
    }

    #[test]
    fn a_command_pane_is_titled_with_the_command_and_not_with_the_shell_that_runs_it() {
        // the command reaches the server as `<shell> -c <command>`, which is what an unnamed pane
        // would otherwise show
        assert_eq!(default_pane_name("cargo test"), "cargo test");
        assert_eq!(default_pane_name("  cargo   test \n"), "cargo test");
        let long = "cargo test --workspace --all-features -- --nocapture --test-threads 1";
        let cut = default_pane_name(long);
        assert_eq!(cut.chars().count(), PANE_NAME_MAX);
        assert!(cut.ends_with('…'), "{}", cut);
        assert!(
            long.starts_with(&cut[..cut.len() - '…'.len_utf8()]),
            "{}",
            cut
        );
        // the caller does not choose the name: the command does
        assert!(line(
            "zellij_create",
            json!({"kind": "stacked", "exec": "cargo test"}),
            None
        )
        .contains("--name=cargo test --"));
        // and a pane with no command is not given one
        assert!(!line("zellij_create", json!({"kind": "stacked"}), None).contains("--name"));
    }

    #[test]
    fn create_refuses_the_removed_floating_parameter() {
        // Removed parameters fail before the create reaches the CLI.
        let said = argv_in(
            "zellij_create",
            &args(json!({"floating": true})),
            None,
            &a_shell_env(),
            Some(("work-zj", TabPlacement::Existing)),
        )
        .expect_err("a floating pane in the agent's tab");
        assert!(said.contains("`floating` is unsupported"), "{}", said);
    }

    #[test]
    fn the_tab_a_pane_is_in_is_read_out_of_the_pane_list() {
        let panes = r#"[
            {"id": 0, "is_plugin": false, "handle": "sunny-otter", "tab_name": "work"},
            {"id": 1, "is_plugin": false, "handle": "brave-lynx", "tab_name": "notes"},
            {"id": 1, "is_plugin": true, "handle": "tab-bar", "tab_name": "work"}
        ]"#;
        // the server exports the bare id; the same variable is written as `terminal_1` by hand
        assert_eq!(tab_of_pane(panes, "1"), Some("notes".to_owned()));
        assert_eq!(tab_of_pane(panes, "terminal_1"), Some("notes".to_owned()));
        assert_eq!(tab_of_pane(panes, "plugin_1"), Some("work".to_owned()));
        assert_eq!(tab_of_pane(panes, "sunny-otter"), Some("work".to_owned()));
        // a pane nothing answers to, and an answer that is not a pane list
        assert_eq!(tab_of_pane(panes, "terminal_9"), None);
        assert_eq!(tab_of_pane("not json", "1"), None);
    }

    #[test]
    fn a_command_runs_in_the_callers_shell_and_in_sh_when_it_has_none() {
        assert_eq!(shell_for_command(Some("/bin/zsh".to_owned())), "/bin/zsh");
        assert_eq!(shell_for_command(None), "/bin/sh");
        assert_eq!(shell_for_command(Some(String::new())), "/bin/sh");
        assert_eq!(shell_for_command(Some("   ".to_owned())), "/bin/sh");
        let no_shell = call_env(None, Some("/home/user"), Path::new("/"), &[]);
        assert_eq!(
            built(
                "zellij_create",
                json!({"kind": "stacked", "exec": "pwd"}),
                None,
                &no_shell
            )
            .join(" "),
            "action new-pane --near-current-pane --stacked --name=pwd -- /bin/sh -c pwd"
        );
    }

    #[test]
    fn a_command_reaches_the_shell_as_one_word_whatever_is_in_it() {
        // the whole point: `&&`, the quotes, the pipe and the `$HOME` are the shell's to read, and
        // a split here would hand them to the first word as arguments
        let command = "cd /tmp && echo \"hello world\" $HOME | cat";
        let argv = built(
            "zellij_create",
            json!({"kind": "stacked", "exec": command}),
            None,
            &a_shell_env(),
        );
        assert_eq!(
            argv,
            vec![
                "action",
                "new-pane",
                "--near-current-pane",
                "--stacked",
                &format!("--name={}", default_pane_name(command)),
                "--",
                "/bin/zsh",
                "-c",
                command
            ]
        );
        // and the same for a tab, which builds its command line separately
        let argv = built(
            "zellij_create",
            json!({"kind": "tab", "exec": command}),
            None,
            &a_shell_env(),
        );
        assert_eq!(
            argv,
            vec![
                "action",
                "new-tab",
                "--no-focus",
                "--",
                "/bin/zsh",
                "-c",
                command
            ]
        );
    }

    #[test]
    fn a_cwd_is_expanded_the_way_a_shell_would_expand_it() {
        let home = tempfile::tempdir().expect("a temp dir");
        let inside = home.path().join("work");
        std::fs::create_dir(&inside).expect("a directory to point at");
        let home_path = home.path().to_string_lossy().into_owned();
        let env = call_env(
            Some("/bin/zsh"),
            Some(&home_path),
            Path::new("/"),
            &[("HOME", &home_path)],
        );
        let expected = inside.to_string_lossy().into_owned();
        for cwd in ["~/work", "$HOME/work", "${HOME}/work"] {
            assert_eq!(
                built(
                    "zellij_create",
                    json!({"kind": "stacked", "cwd": cwd, "wait_ready": false}),
                    None,
                    &env
                )
                .join(" "),
                format!(
                    "action new-pane --near-current-pane --stacked --cwd={}",
                    expected
                )
            );
            assert_eq!(
                built(
                    "zellij_create",
                    json!({"kind": "tab", "cwd": cwd, "wait_ready": false}),
                    None,
                    &env
                )
                .join(" "),
                format!("action new-tab --no-focus --cwd={}", expected)
            );
        }
    }

    #[test]
    fn a_relative_cwd_starts_from_the_directory_this_server_is_in() {
        let base = tempfile::tempdir().expect("a temp dir");
        let inside = base.path().join("work");
        std::fs::create_dir(&inside).expect("a directory to point at");
        let env = call_env(Some("/bin/zsh"), None, base.path(), &[]);
        assert_eq!(
            built(
                "zellij_create",
                json!({"kind": "stacked", "cwd": "work", "wait_ready": false}),
                None,
                &env
            )
            .join(" "),
            format!(
                "action new-pane --near-current-pane --stacked --cwd={}",
                inside.to_string_lossy()
            )
        );
    }

    #[test]
    fn a_cwd_that_is_not_a_directory_is_refused_rather_than_quietly_dropped() {
        let home = tempfile::tempdir().expect("a temp dir");
        let home_path = home.path().to_string_lossy().into_owned();
        let env = call_env(
            Some("/bin/zsh"),
            Some(&home_path),
            Path::new("/"),
            &[("HOME", &home_path)],
        );
        let missing = home.path().join("nope");
        for cwd in ["~/nope", "$HOME/nope"] {
            let said = argv_in(
                "zellij_create",
                &args(json!({"kind": "stacked", "cwd": cwd, "wait_ready": false})),
                None,
                &env,
                None,
            )
            .expect_err("a cwd that is not there");
            // the message names what it resolved to, not what was typed, because the two differ
            assert!(
                said.contains(&missing.to_string_lossy().into_owned()),
                "{}",
                said
            );
            assert!(said.contains("is not a directory"), "{}", said);
        }
        assert!(argv_in(
            "zellij_create",
            &args(json!({"kind": "tab", "cwd": "/nonexistent-dir"})),
            None,
            &env,
            None
        )
        .expect_err("a cwd that is not there")
        .contains("/nonexistent-dir is not a directory"));
    }

    #[test]
    fn a_tab_takes_a_name_and_a_pane_does_not() {
        assert_eq!(
            line(
                "zellij_create",
                json!({"kind": "tab", "name": "build"}),
                Some("work")
            ),
            "-s work action new-tab --no-focus --name=build --wait-ready --ready-timeout=10"
        );
        // a name that begins with a dash is a name, not a flag
        assert!(
            line("zellij_create", json!({"kind": "tab", "name": "-x"}), None).contains("--name=-x")
        );
        // a pane keeps its generated handle: the name is not passed on, and the answer says it
        // was ignored
        for kind in ["stacked", "agent_tab"] {
            let built = argv_in(
                "zellij_create",
                &args(json!({"kind": kind, "name": "build"})),
                None,
                &a_shell_env(),
                Some(("work-zj", TabPlacement::Existing)),
            )
            .expect("a create that builds");
            assert!(
                !built.iter().any(|word| word.contains("build")),
                "{:?}",
                built
            );
        }
        assert!(
            refusal("zellij_create", json!({"reopen": "last", "name": "build"}))
                .contains("takes no `name`")
        );
    }

    #[test]
    fn a_tab_is_not_given_a_panes_arguments() {
        assert!(
            refusal("zellij_create", json!({"kind": "tab", "floating": true}))
                .contains("`floating` is unsupported")
        );
    }

    #[test]
    fn what_cannot_be_undone_answers_the_confirmation_it_would_otherwise_hang_on() {
        assert_eq!(
            line(
                "zellij_close",
                json!({"operation": "close_pane", "pane": "sunny-otter"}),
                None
            ),
            "action close-pane --pane-id sunny-otter --yes"
        );
        assert_eq!(
            line(
                "zellij_close",
                json!({"operation": "close_tab", "tab": 2}),
                None
            ),
            "action close-tab-by-id 2"
        );
    }

    #[test]
    fn a_restart_always_runs_detached_and_passes_only_what_was_given() {
        assert_eq!(
            line(
                "zellij_restart_agent",
                json!({"pane": "sunny-otter", "mode": "resume"}),
                Some("work")
            ),
            "-s work action agent-restart --pane=sunny-otter --resume --detach --json"
        );
        assert_eq!(
            line(
                "zellij_restart_agent",
                json!({
                    "pane": "sunny-otter",
                    "mode": "fresh",
                    "before": "write a hand-off",
                    "expect_file": "/notes/handoff.md",
                    "seed": "Read /notes/handoff.md",
                    "timeout": "5m",
                }),
                None
            ),
            "action agent-restart --pane=sunny-otter --fresh --detach --json \
             --before=write a hand-off --expect-file=/notes/handoff.md \
             --seed=Read /notes/handoff.md --timeout=5m"
        );
        assert!(
            refusal("zellij_restart_agent", json!({"pane": "sunny-otter"}))
                .contains("`mode` is required")
        );
        assert!(refusal(
            "zellij_restart_agent",
            json!({"pane": "x", "mode": "refresh"})
        )
        .contains("fresh or resume"));
        assert!(refusal("zellij_restart_agent", json!({"mode": "fresh"}))
            .contains("`pane` is required"));
        assert!(refusal(
            "zellij_restart_agent",
            json!({"pane": "x", "mode": "resume", "seed": "hi"})
        )
        .contains("mode=fresh"));
    }

    #[test]
    fn keys_presses_one_key_or_a_list_in_order() {
        assert_eq!(
            line(
                "zellij_write_input",
                json!({"pane": "3", "keys": "Ctrl c"}),
                None
            ),
            "action send-keys --pane-id 3 -- Ctrl c"
        );
        let built = built(
            "zellij_write_input",
            json!({"pane": "3", "keys": ["Down", "Enter"]}),
            None,
            &a_shell_env(),
        );
        assert_eq!(&built[built.len() - 3..], ["--", "Down", "Enter"]);
        assert!(
            refusal("zellij_write_input", json!({"pane": "3", "keys": []})).contains("empty list")
        );
        assert!(refusal(
            "zellij_write_input",
            json!({"pane": "3", "keys": ["Down", 3]})
        )
        .contains("non-empty string"));
        // a list is still keys, and submit still refuses keys
        let submitted = args(json!({"pane": "3", "keys": ["Enter"], "submit": true, "text": "x"}));
        assert!(matches!(
            write_input_call(&Args::new(&submitted), None),
            Err(said) if said.contains("pass text, not keys")
        ));
        assert!(refusal(
            "zellij_write_input",
            json!({"pane": "3", "keys": ["Enter"], "text": "x"})
        )
        .contains("not both"));
    }

    fn then_line(value: Value, session: Option<&str>) -> Option<(String, String, bool)> {
        then_wait_in(&args(value), session, &a_shell_env())
            .expect("a then that builds")
            .map(|then| (then.wait.join(" "), then.read.join(" "), then.before_write))
    }

    #[test]
    fn then_waits_and_reads_as_the_wait_and_read_tools_do() {
        assert!(then_line(json!({"pane": "3", "keys": "Enter"}), None).is_none());
        let (wait, read, before) = then_line(
            json!({"pane": "sunny-otter", "text": "hi", "submit": true, "then": "agent_idle",
                   "timeout_s": 50}),
            Some("work"),
        )
        .unwrap();
        assert_eq!(
            wait,
            "-s work action wait sunny-otter --for agent-idle --timeout 50"
        );
        assert_eq!(read, "-s work action dump-screen --pane-id sunny-otter");
        assert!(
            !before,
            "agent_idle counts from the input, so it starts after it"
        );
        // the default timeout is the wait tool's own
        let (wait, _, _) = then_line(
            json!({"pane": "3", "keys": "Enter", "then": "quiet",
                                            "quiet_ms": 800}),
            None,
        )
        .unwrap();
        assert_eq!(
            wait,
            "action wait 3 --for quiet --quiet-ms 800 --timeout 300"
        );
        // a match has to be listening before the line it waits for can arrive
        let (wait, _, before) = then_line(
            json!({"pane": "3", "text": "make", "then": "match", "pattern": "^done"}),
            None,
        )
        .unwrap();
        assert!(wait.contains("--for match --match ^done"), "{}", wait);
        assert!(before);
    }

    #[test]
    fn then_refuses_what_it_cannot_wait_for() {
        let refused = |value: Value| {
            then_wait_in(&args(value), None, &a_shell_env())
                .err()
                .expect("a refusal")
        };
        assert!(
            refused(json!({"pane": "3", "then": "exit"})).contains("quiet, agent_idle or match")
        );
        assert!(refused(json!({"pane": "3", "then": "match"})).contains("`then: match`"));
        assert!(refused(json!({"pane": "3", "pattern": "x"})).contains("pass `then` too"));
        assert!(refused(json!({"pane": "3", "timeout_s": 5})).contains("pass `then` too"));
        assert!(
            refused(json!({"pane": "3", "then": "quiet", "pattern": "x"})).contains("then=match")
        );
    }

    #[test]
    fn the_target_alone_says_what_to_close() {
        // `operation` was required, and agents left it out or wrote `close`: five refusals in
        // sixty-two calls, each for a call whose target already settled it
        for value in [
            json!({"pane": "sunny-otter"}),
            json!({"operation": "close", "pane": "sunny-otter"}),
        ] {
            assert_eq!(
                line("zellij_close", value, None),
                "action close-pane --pane-id sunny-otter --yes"
            );
        }
        for value in [json!({"tab": 2}), json!({"operation": "close", "tab": 2})] {
            assert_eq!(
                line("zellij_close", value, None),
                "action close-tab-by-id 2"
            );
        }
    }

    #[test]
    fn a_close_the_target_does_not_settle_is_refused_not_guessed() {
        for operation in [None, Some("close")] {
            let mut both = json!({"pane": "sunny-otter", "tab": 2});
            let mut neither = json!({});
            if let Some(operation) = operation {
                both["operation"] = json!(operation);
                neither["operation"] = json!(operation);
            }
            assert!(refusal("zellij_close", both).contains("not both"));
            assert!(refusal("zellij_close", neither).contains("Nothing to close"));
        }
        // a named operation still wants its own target
        assert!(refusal(
            "zellij_close",
            json!({"operation": "close_tab", "pane": "sunny-otter"})
        )
        .contains("`tab` is required"));
    }

    #[test]
    fn closing_takes_only_the_two_closes() {
        for operation in ["move_pane", "stack_panes"] {
            let said = refusal("zellij_close", json!({ "operation": operation }));
            assert!(said.contains("close_pane or close_tab"), "{}", said);
        }
    }

    #[test]
    fn a_tool_this_server_does_not_have_is_refused_by_name() {
        assert!(refusal("zellij_kill_session", json!({})).contains("is not a tool of this server"));
    }

    #[test]
    fn every_tool_in_the_table_can_be_called() {
        for tool in crate::mcp::tools::TOOLS {
            let refused = argv(tool.name, &Map::new(), None);
            // either it builds with no arguments, or it says which argument it wanted - never
            // "not a tool of this server", which would mean the table and this dispatch disagree
            if let Err(message) = refused {
                assert!(
                    !message.contains("is not a tool of this server"),
                    "{} is in the tool table and not in the dispatch",
                    tool.name
                );
            }
        }
    }

    /// The process a call to another machine is built in.
    fn a_remote_env() -> CallEnv {
        let mut env = a_shell_env();
        env.remote = true;
        env
    }

    #[test]
    fn a_remote_create_takes_only_an_absolute_cwd_and_runs_exec_through_sh() {
        let line = built(
            "zellij_create",
            json!({"kind": "tab", "cwd": "/srv/app", "exec": "make"}),
            Some("work"),
            &a_remote_env(),
        )
        .join(" ");
        assert_eq!(
            line, "-s work action new-tab --no-focus --cwd=/srv/app -- /bin/sh -c make",
            "this machine's $SHELL is not a path there"
        );
        for cwd in ["~/app", "$HOME/app", "app"] {
            let refused = argv_in(
                "zellij_create",
                &args(json!({"kind": "tab", "cwd": cwd})),
                None,
                &a_remote_env(),
                None,
            )
            .expect_err("refused");
            assert!(refused.contains("not an absolute path"), "{}", refused);
        }
    }

    #[test]
    fn a_remote_create_does_not_go_beside_a_pane_it_cannot_see() {
        for value in [json!({"kind": "stacked"})] {
            let refused =
                argv_in("zellij_create", &args(value), None, &a_remote_env(), None).unwrap_err();
            assert!(
                refused.contains("agent_tab, the default, or tab"),
                "{}",
                refused
            );
        }
    }

    #[tokio::test]
    async fn removed_create_placements_are_refused_on_another_machine() {
        let host = remote::RemoteHost {
            name: "boxa".into(),
            bin: None,
            alias: None,
            connect_timeout_s: zellij_utils::remote_timeouts::DEFAULT_CONNECT_TIMEOUT_S,
        };
        for (placement, expected) in [
            (json!({"kind": "pane"}), "must be agent_tab, stacked or tab"),
            (
                json!({"kind": "floating"}),
                "must be agent_tab, stacked or tab",
            ),
            (
                json!({"kind": "other"}),
                "must be agent_tab, stacked or tab",
            ),
            (json!({"floating": true}), "`floating` is unsupported"),
            (json!({"floating": false}), "`floating` is unsupported"),
        ] {
            let mut request = args(placement);
            request.insert("exec".into(), json!("claude"));
            let result = plan_in(
                "zellij_create",
                &request,
                None,
                &a_remote_env(),
                &Target::Remote(host.clone()),
            )
            .await;
            assert!(matches!(result, Err(reason) if reason.contains(expected)));
        }
    }
}
