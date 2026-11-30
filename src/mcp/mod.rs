//! `zellij mcp`: the CLI's surface, served to an agent over the Model Context Protocol.
//!
//! Why this exists when `zellij setup --dump-surface` already describes the whole command tree in
//! one call: a harness that cannot shell out cannot use the CLI at all, and one that can still has
//! to be told, per call, whether a verb is allowed. MCP answers both - the tools ARE the surface,
//! and a client gates them one by one.
//!
//! Three things keep it honest, and each is enforced somewhere rather than promised here:
//!
//! * **Eight tools, not eighty-seven.** The table in [`tools`] is the whole surface, and a test
//!   fails if it grows past eight or if a tool asks for more than nine parameters.
//! * **The descriptions are generated.** What a tool returns, and what each of its parameters
//!   means, come out of the same map `--dump-surface` reads. A renamed flag fails the build.
//! * **The tools run the CLI.** Every call is a child process of the binary at this one's path, so
//!   a tool behaves exactly as the command line does, misses included. See [`invoke`].
//!
//! Session lifecycle - `session up`, `down`, `restart`, `enable` - is deliberately absent. Those
//! start and stop the thing this server is talking to, and they stay where a person runs them.

mod fleet;
pub mod host_index;
pub mod invoke;
pub mod project_search;
pub mod remote;
pub mod send;
mod summary;
pub mod tools;

use std::future::Future;
use std::path::PathBuf;

use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    GetPromptRequestParams, GetPromptResponse, GetPromptResult, Implementation, ListPromptsResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, Prompt, PromptMessage,
    ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, Role, ServerCapabilities, ServerInfo,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler, ServiceExt};
use serde_json::{json, Map, Value};
use tools::reason;
use zellij_utils::consts::VERSION;

/// What a client is told this server is, before it asks for anything.
///
/// Line 1 is the routing rule, one sentence with no newline in it: Codex shows only the first line
/// of a server's instructions, cut at 250 characters, and pi shows only the first line. The `\`
/// continuations below keep it one line in the string.
const INSTRUCTIONS: &str = "\
Drive a running zellij session and message the coding agents in its panes: \
\"the X agent\" or \"X on boxa\" is an agent in a pane, reached with zellij_message_agent to=X, \
never a subagent.

Read what is on a pane, wait for something to happen in one, type into one, and make or close
panes and tabs.

Start with zellij_overview. Panes are addressed by their two-word handle - `sunny-otter` - which is
the pane's address, survives a session restore, and is what every other tool wants. An integer id
works too.

Which session a call is about: the tool's own `session` argument, or the session this server was
started inside. Nothing here starts or stops a session; that is the command line's job.

Wait rather than poll. After you start something, call zellij_wait_for instead of reading the pane
again and again. To watch other agents, use zellij_wait_for with until=agent_change: it returns
when an agent changes state, identity or name. A wait holds the call open until it returns or
times out; nothing runs in the background, so keep timeout_s under your client's request deadline
and wait again.

Work in ONE pane. Before you create anything, call zellij_overview and look for a pane you already
own - its handle is in that answer. Have one? Use zellij_write_input, not zellij_create. Did a
command fail? Reuse that pane, or close it with zellij_close. Do not answer a failure by making
another pane. A person is watching this terminal, and a session that grows a pane per command is
one they cannot read.

zellij_create makes a shell pane in the directory you name, and runs nothing in it. Type each
command into that pane with zellij_write_input; the pane outlives every command you run there.

zellij_create puts your pane in your own tab: the tab you are in with `-zj` on the end, made the
first time and reused after. It does not take the person's focus. That keeps your work in one
place and out of the pane they are looking at.

Use kind=stacked to stack onto your own pane, or kind=tab for a new tab.
zellij_create never splits or floats.

zellij_overview with scope=agents answers which panes are running a coding agent, and which agent
each one is, including its live messaging name. Refresh the list before addressing another agent.
To message another agent, on this machine or another, use zellij_message_agent: it finds the agent by host,
tab, handle, name or project, and types the message in only when that agent is idle and nobody is
typing there (an OpenCode agent gets it through its own server instead). Do not wait for the answer: it arrives typed into your own prompt as a new message
once you are idle, so end your turn or carry on. Use zellij_write_input for a pane that runs no
agent.
The agents prompt and zellij://agents resource return the same live list; the prompt opens
with the first line of these instructions.

Sessions on other machines: write `session` as `host/session` - `boxa/work` - and every tool acts
on that session over ssh, the same as on a local one. Only hosts listed in remote_hosts in
config.kdl are reachable. zellij_overview with scope=fleet lists the coding agents in every
session on every listed host, one row per agent, with its host and session. `develop on boxa`
is zellij_message_agent to=boxa/develop.";

/// The server itself. It holds nothing: every answer comes from a child process.
#[derive(Clone, Debug, Default)]
pub struct ZellijMcp {
    /// The session the server was started for (`--session`). Without it, an unqualified call is
    /// about the pane's own session, read at each call so a `rename-session` is followed.
    session: Option<String>,
    /// The config file whose `remote_hosts` block says which other machines a call may reach.
    /// Read on every call that names a host, so an edit needs no restart.
    config_path: Option<PathBuf>,
    /// Which hosts' builds can answer a bare-word search, learned once per host.
    host_capabilities: project_search::HostCapabilities,
}

impl ZellijMcp {
    /// The session an unqualified call is about: the one the server was started for, else the
    /// pane's own session by its current name.
    fn ambient_session(&self) -> Option<String> {
        self.session.clone().or_else(invoke::ambient_session)
    }

    pub fn new(session: Option<String>, config_path: Option<PathBuf>) -> Self {
        // `mcp_wait_timeout`, read once: the tool list a client caches names it. A config that
        // does not parse leaves the default, and the server starts all the same
        invoke::set_wait_timeout_s(
            config_path
                .as_deref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .and_then(|text| zellij_utils::input::config::Config::from_kdl(&text, None).ok())
                .and_then(|config| config.options.mcp_wait_timeout)
                .as_deref(),
        );
        let server = ZellijMcp {
            session,
            config_path,
            host_capabilities: project_search::HostCapabilities::default(),
        };
        for warning in server.remote_hosts().warnings {
            eprintln!("zellij mcp: {}", warning);
        }
        server
    }

    fn remote_hosts(&self) -> remote::RemoteHosts {
        remote::RemoteHosts::load(self.config_path.as_deref())
    }

    /// One tool call, and the parameters it was given that its tool does not take. An old tool
    /// name runs as the tool it now names.
    async fn call(&self, name: &str, arguments: Map<String, Value>) -> CallToolResult {
        let name = tools::canonical(name);
        let ignored = tools::ignored_parameters(name, &arguments);
        let mut result = self.run_call(name, arguments).await;
        note_ignored(&mut result, name, &ignored);
        result
    }

    /// One tool call: build the command line, run it, and report what the CLI said.
    async fn run_call(&self, name: &str, mut arguments: Map<String, Value>) -> CallToolResult {
        let local = zellij_utils::shared::short_hostname();
        if name == "zellij_overview"
            && arguments.get("scope").and_then(Value::as_str) == Some("fleet")
        {
            if arguments.contains_key("session") {
                return failed(
                    "scope=fleet lists every session on every host: pass it without `session`."
                        .to_owned(),
                    json!({"reason": reason::BAD_ARGUMENTS}),
                );
            }
            return fleet::overview(&self.remote_hosts(), local).await;
        }
        if name == "zellij_message_agent" {
            return self.send(&arguments, local).await;
        }
        // `host/session` picks the machine and leaves the bare session for the command line
        let hosts = if arguments
            .get("session")
            .and_then(Value::as_str)
            .is_some_and(|session| session.contains(remote::HOST_SEPARATOR))
        {
            self.remote_hosts()
        } else {
            remote::RemoteHosts::default()
        };
        let target = match remote::route(&mut arguments, &hosts, local) {
            Ok(target) => target,
            Err(message) => return failed(message, json!({"reason": reason::BAD_ARGUMENTS})),
        };
        let ambient = self.ambient_session();
        let plan = match invoke::plan(name, &arguments, ambient.as_deref(), &target).await {
            Ok(plan) => plan,
            // a call that could not be turned into a command line never ran, and the caller is
            // told what was missing rather than being handed an empty result
            Err(message) => {
                return with_host(
                    failed(message, json!({"reason": reason::BAD_ARGUMENTS})),
                    &target,
                )
            },
        };
        // `zellij_write_input` with `then`: refused here, before anything is typed, when the wait
        // it asks for cannot be built
        let then = if name == "zellij_write_input" {
            match invoke::then_wait(&arguments, ambient.as_deref(), &target) {
                Ok(then) => then,
                Err(message) => {
                    return with_host(
                        failed(message, json!({"reason": reason::BAD_ARGUMENTS})),
                        &target,
                    )
                },
            }
        } else {
            None
        };
        let created = plan.created;
        let (ran, early_wait) = match then.as_ref().filter(|then| then.before_write) {
            Some(then) => self.write_while_waiting(plan.call, then, &target).await,
            None => (self.run_plan(plan.call, &target).await, None),
        };
        let (argv, mut outcome) = match ran {
            Ok(ran) => ran,
            Err(message) => {
                return with_host(failed(message, json!({"reason": reason::NOT_RUN})), &target)
            },
        };
        if let (Some(view), false) = (&plan.agents, outcome.is_error()) {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as u64);
            if let Some(shaped) = view.shape(&outcome.stdout, now_ms) {
                outcome.stdout = shaped;
            }
        }
        if let (Some(view), false) = (&plan.tabs, outcome.is_error()) {
            let agents = match invoke::run_on(&target, &view.agents_argv).await {
                Ok(agents) if !agents.is_error() => Some(agents.stdout),
                _ => None,
            };
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as u64);
            // this server can look for project markers only on its own machine
            let local = !target.is_remote();
            let markers = zellij_utils::project::ProjectMarkers::load(self.config_path.as_deref());
            let mut project_of = |cwd: &str| {
                local
                    .then(|| markers.project_of(std::path::Path::new(cwd)))
                    .flatten()
                    .map(|project| project.name)
            };
            if let Some(shaped) =
                summary::shape(&outcome.stdout, agents.as_deref(), now_ms, &mut project_of)
            {
                outcome.stdout = shaped;
            }
        }
        let checked = match created {
            Some(created) => read_back_created(&created, &argv, &outcome, &target).await,
            None => Map::new(),
        };
        let hint = if name == "zellij_write_input" && !outcome.is_error() {
            self.input_hint(&arguments, &target).await
        } else {
            None
        };
        let listed_agents = plan.agents.is_some() && !outcome.is_error();
        let mut result = self.report(&argv, outcome);
        if listed_agents {
            self.group_agents(&mut result, &arguments, &target, local);
        }
        if let Some(note) = checked.get("note").and_then(Value::as_str) {
            result.content.push(ContentBlock::text(note));
        }
        if let Some(Value::Object(structure)) = result.structured_content.as_mut() {
            structure.extend(checked);
        }
        if let Some(hint) = hint {
            result.content.push(ContentBlock::text(&hint));
            if let Some(Value::Object(structure)) = result.structured_content.as_mut() {
                structure.insert("hint".to_owned(), json!(hint));
            }
        }
        if let (Some(then), false) = (&then, result.is_error == Some(true)) {
            let waited = match early_wait {
                Some(waited) => waited,
                None => invoke::run_on(&target, &then.wait).await,
            };
            let screen = match invoke::run_on(&target, &then.read).await {
                Ok(read) if !read.is_error() => Some(read.stdout),
                _ => None,
            };
            let waited = match waited {
                Ok(waited) => self.report(&then.wait, waited),
                Err(message) => failed(message, json!({"reason": reason::NOT_RUN})),
            };
            then_answer(&mut result, &then.until, waited, screen);
        }
        with_host(result, &target)
    }

    /// A `then=match` write: the wait starts first and is listening when the input goes in, so a
    /// line the input brings back at once is not missed.
    ///
    /// Returns what the write said, and the wait's answer once the write succeeded. A write that
    /// failed drops the wait, which kills its child: there is nothing to wait for.
    async fn write_while_waiting(
        &self,
        call: invoke::Call,
        then: &invoke::ThenWait,
        target: &remote::Target,
    ) -> (
        Result<(Vec<String>, invoke::Outcome), String>,
        Option<Result<invoke::Outcome, String>>,
    ) {
        let wait = invoke::run_on(target, &then.wait);
        tokio::pin!(wait);
        let write = async {
            tokio::time::sleep(std::time::Duration::from_millis(
                invoke::wait_head_start_ms(target.is_remote()),
            ))
            .await;
            self.run_plan(call, target).await
        };
        tokio::pin!(write);
        let mut early = None;
        let wrote = tokio::select! {
            wrote = write.as_mut() => wrote,
            waited = wait.as_mut() => {
                early = Some(waited);
                write.as_mut().await
            },
        };
        if !matches!(&wrote, Ok((_, outcome)) if !outcome.is_error()) {
            return (wrote, None);
        }
        let waited = match early {
            Some(waited) => waited,
            None => wait.as_mut().await,
        };
        (wrote, Some(waited))
    }

    /// `zellij_message_agent`: resolve where the message goes, then run `action send-message` there.
    async fn send(&self, arguments: &Map<String, Value>, local: &str) -> CallToolResult {
        let hosts = self.remote_hosts();
        let local_name = hosts.local_name(local);
        let ambient = self.ambient_session();
        let bad = |message: String| failed(message, json!({"reason": reason::BAD_ARGUMENTS}));
        if let Some(id) = arguments.get("cancel").and_then(Value::as_str) {
            return self.cancel(arguments, id, local).await;
        }
        // a reply finds its way back from the message it answers, which this session delivered
        let to = match (
            arguments.get("to").and_then(Value::as_str),
            arguments.get("reply_to").and_then(Value::as_str),
        ) {
            (Some(to), _) if !to.is_empty() => to.to_owned(),
            (_, Some(id)) => {
                // the caller's session: the pane this server runs in, then the one it was started
                // for; never a default picked from the sessions that happen to be running
                let caller = invoke::ambient_session().or_else(|| self.session.clone());
                let argv = match reply_lookup_argv(id, caller.as_deref()) {
                    Ok(argv) => argv,
                    Err(message) => return failed(message, json!({"reason": reason::MISS})),
                };
                let record = match invoke::run_on(&remote::Target::Local, &argv).await {
                    Ok(outcome) if !outcome.is_error() => {
                        serde_json::from_str::<zellij_utils::agent_mail::MessageRecord>(
                            outcome.stdout.trim(),
                        )
                        .ok()
                    },
                    _ => None,
                };
                let Some(address) = record
                    .as_ref()
                    .and_then(|record| zellij_utils::agent_mail::Address::parse(&record.from))
                else {
                    return failed(
                        format!(
                            "No message '{}' was delivered in this session ({}), so there is no sender to reply to. Pass `to` instead.",
                            id,
                            caller.as_deref().unwrap_or_default()
                        ),
                        json!({"reason": reason::MISS}),
                    );
                };
                if address.host.is_empty() || remote::is_local(&address.host, local) {
                    format!("{}/{}/{}", local_name, address.session, address.handle)
                } else if hosts.find(&address.host).is_none() {
                    return failed(
                        format!(
                            "Message {} came from {}, which is not listed in remote_hosts in config.kdl, so a reply cannot reach it. Its sender is {}.",
                            id, address.host, address
                        ),
                        json!({"reason": reason::BAD_ARGUMENTS, "from": address.to_string()}),
                    );
                } else {
                    address.to_string()
                }
            },
            _ => {
                return bad("Pass `to` (who gets the message) or `reply_to` (a message id).".into())
            },
        };
        let session = arguments.get("session").and_then(Value::as_str);
        let mut route = match send::route(&to, session, &hosts, local) {
            Ok(route) => route,
            Err(message) => return bad(message),
        };
        // a bare word, with no host and no session: this host first, then the searchable hosts
        let mut notes: Vec<String> = Vec::new();
        let mut search = Map::new();
        let searched = session.is_none()
            && arguments.get("reply_to").is_none()
            && project_search::is_bare_word(&to)
            && route.target == remote::Target::Local
            && !project_search::remote_targets(&hosts, local).is_empty();
        // the host a cached index picked, forgotten if the send there fails
        let mut cached_pick: Option<String> = None;
        let store = host_index::Store::user_dirs();
        // an exact handle, name or tab here is sent here at once: nothing elsewhere is asked
        let here = if searched {
            project_search::ask(&local_name, &remote::Target::Local, &to, None).await
        } else {
            project_search::HostAnswer::Skipped(String::new())
        };
        if searched && !project_search::settled_here(&here) {
            let asker: std::sync::Arc<dyn project_search::Asker> =
                std::sync::Arc::new(project_search::Ssh {
                    capabilities: Some(self.host_capabilities.clone()),
                });
            let searched = project_search::search(
                (local_name.clone(), remote::Target::Local, here),
                project_search::remote_targets(&hosts, local),
                &to,
                asker.clone(),
                &store,
                project_search::now_ms(),
            )
            .await;
            project_search::refresh_in_background(searched.aging.clone(), asker, store.clone());
            let answers = searched.answers;
            let skipped = project_search::skipped(&answers);
            if !skipped.is_empty() {
                search.insert("skipped".to_owned(), json!(skipped));
            }
            notes.extend(skipped);
            match project_search::decide(&answers, &local_name) {
                project_search::Decision::Send {
                    host,
                    to: address,
                    picked,
                    others,
                } => {
                    route.target = if host == local_name {
                        remote::Target::Local
                    } else {
                        match hosts.find(&host) {
                            Some(found) => remote::Target::Remote(found.clone()),
                            None => remote::Target::Local,
                        }
                    };
                    if searched.from_cache.contains(&host) {
                        cached_pick = Some(host.clone());
                    }
                    route.to = address;
                    route.session = None;
                    notes.insert(0, format!("picked {}", picked));
                    if !others.is_empty() {
                        notes.push(format!(
                            "also answers to '{}' (pass one as `to` to reach it instead):",
                            to
                        ));
                        notes.extend(others.iter().map(|other| format!("  {}", other)));
                        search.insert("runner_up".to_owned(), json!(others));
                    }
                    search.insert("picked".to_owned(), json!(picked));
                },
                project_search::Decision::Refuse(message) => {
                    let mut result = failed(message, json!({"reason": reason::MISS}));
                    for note in &notes {
                        result.content.push(ContentBlock::text(note));
                    }
                    return result;
                },
                project_search::Decision::Nothing(lines) => notes.extend(lines),
            }
        }
        // who this is from: this server's own pane, read on this machine
        let pane_id = std::env::var("ZELLIJ_PANE_ID")
            .ok()
            .and_then(|id| id.parse().ok());
        let panes = match (&ambient, pane_id) {
            (Some(session), Some(_)) => invoke::run_on(
                &remote::Target::Local,
                &[
                    "-s".to_owned(),
                    session.clone(),
                    "action".to_owned(),
                    "list-panes".to_owned(),
                    "--json".to_owned(),
                ],
            )
            .await
            .map(|outcome| outcome.stdout)
            .unwrap_or_default(),
            _ => String::new(),
        };
        let sender = send::sender(&local_name, ambient.as_deref(), pane_id, &panes);
        let argv = match send::argv(&route, &sender, arguments) {
            Ok(argv) => argv,
            Err(message) => return bad(message),
        };
        let mut argv = argv;
        let mut outcome = match invoke::run_on(&route.target, &argv).await {
            Ok(outcome) => outcome,
            Err(message) => {
                return with_host(
                    failed(message, json!({"reason": reason::NOT_RUN})),
                    &route.target,
                )
            },
        };
        // a receiving build from before `--from-tab` or `--from-person`: the same message, without
        // the flag it refused, once for each flag it may not know
        for _ in send::NEWER_FLAGS {
            if !outcome.is_error() {
                break;
            }
            if let Some(older) = send::without_refused_flag(&argv, &outcome.stderr) {
                argv = older;
                outcome = match invoke::run_on(&route.target, &argv).await {
                    Ok(outcome) => outcome,
                    Err(message) => {
                        return with_host(
                            failed(message, json!({"reason": reason::NOT_RUN})),
                            &route.target,
                        )
                    },
                };
            } else {
                break;
            }
        }
        if outcome.is_error() && send::verb_unknown(&outcome.stderr) {
            let host = route.target.host().unwrap_or(&local_name).to_owned();
            return with_host(
                failed(
                    format!(
                        "{} runs a zellij without send-message, so the message was not sent. Nothing was typed: a message pasted without the guard can land in a person's half-written prompt. Upgrade zellij there, or type it yourself with zellij_write_input after checking the pane with zellij_read_pane.",
                        host
                    ),
                    json!({"reason": reason::REMOTE_TOO_OLD}),
                ),
                &route.target,
            );
        }
        if let (true, Some(host)) = (outcome.is_error(), &cached_pick) {
            store.forget_index(host);
        }
        let record =
            serde_json::from_str::<zellij_utils::agent_mail::MessageRecord>(outcome.stdout.trim())
                .ok();
        let mut result = self.report(&argv, outcome);
        record_on_top(&mut result, record);
        if !notes.is_empty() {
            result.content.push(ContentBlock::text(notes.join("\n")));
        }
        if !search.is_empty() {
            if let Some(Value::Object(structure)) = result.structured_content.as_mut() {
                structure.insert("search".to_owned(), Value::Object(search));
            }
        }
        with_host(result, &route.target)
    }

    /// `zellij_message_agent cancel=<id>`: run `action message-cancel` in the session that holds the
    /// message. Ids are counted per receiving session, so the session is named, never guessed: a
    /// fall-back to this server's own session could cancel another sender's message there.
    async fn cancel(
        &self,
        arguments: &Map<String, Value>,
        id: &str,
        local: &str,
    ) -> CallToolResult {
        let bad = |message: String| failed(message, json!({"reason": reason::BAD_ARGUMENTS}));
        let session = match send::cancel_session(arguments) {
            Ok(session) => session,
            Err(message) => return bad(message),
        };
        let mut routed = Map::new();
        routed.insert("session".to_owned(), json!(session));
        let target = match remote::route(&mut routed, &self.remote_hosts(), local) {
            Ok(target) => target,
            Err(message) => return bad(message),
        };
        let session = routed
            .get("session")
            .and_then(Value::as_str)
            .unwrap_or(session);
        let argv = send::cancel_argv(id, session);
        let outcome = match invoke::run_on(&target, &argv).await {
            Ok(outcome) => outcome,
            Err(message) => {
                return with_host(failed(message, json!({"reason": reason::NOT_RUN})), &target)
            },
        };
        // a failed cancel keeps the CLI's own line, which says why
        let record = (!outcome.is_error())
            .then(|| {
                serde_json::from_str::<zellij_utils::agent_mail::MessageRecord>(
                    outcome.stdout.trim(),
                )
                .ok()
            })
            .flatten();
        let mut result = self.report(&argv, outcome);
        record_on_top(&mut result, record);
        with_host(result, &target)
    }

    /// `scope=agents` and `my_agents`: the rows grouped by host, tab and pane, as `scope=fleet`
    /// answers, with the one instruction on how to message a row.
    fn group_agents(
        &self,
        result: &mut CallToolResult,
        arguments: &Map<String, Value>,
        target: &remote::Target,
        local: &str,
    ) {
        let Some(rows) = result
            .structured_content
            .as_ref()
            .and_then(|structured| structured.get("result"))
            .and_then(Value::as_array)
            .cloned()
        else {
            return;
        };
        let (host, alias, local_host) = match target {
            remote::Target::Remote(host) => (host.name.clone(), host.alias.clone(), None),
            remote::Target::Local => {
                let hosts = self.remote_hosts();
                let name = hosts.local_name(local);
                let alias = hosts.alias_of(&name).map(str::to_owned);
                (name.clone(), alias, Some(name))
            },
        };
        let session = arguments
            .get("session")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                if target.is_remote() {
                    None
                } else {
                    self.ambient_session()
                }
            });
        let rows: Vec<Value> = rows
            .into_iter()
            .map(|mut row| {
                if let Some(fields) = row.as_object_mut() {
                    fields.insert("host".to_owned(), json!(host));
                    if let Some(alias) = &alias {
                        fields.insert("host_alias".to_owned(), json!(alias));
                    }
                }
                row
            })
            .collect();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        let view = fleet::grouped(
            &[],
            &rows,
            now_ms,
            local_host.as_deref(),
            session.as_deref(),
        );
        fleet::with_grouped(result, view);
    }

    async fn input_hint(
        &self,
        arguments: &Map<String, Value>,
        target: &remote::Target,
    ) -> Option<String> {
        let pane = arguments.get("pane")?.as_str()?;
        let ambient = self.ambient_session();
        let session = arguments
            .get("session")
            .and_then(Value::as_str)
            .or_else(|| {
                if target.is_remote() {
                    None
                } else {
                    ambient.as_deref()
                }
            });
        let ask = |verb: &str| {
            let mut argv = Vec::new();
            if let Some(session) = session {
                argv.extend(["-s".to_owned(), session.to_owned()]);
            }
            argv.extend(["action".to_owned(), verb.to_owned(), "--json".to_owned()]);
            argv
        };
        let answer = |argv: Vec<String>| async move {
            let outcome = invoke::run_on(target, &argv).await.ok()?;
            (!outcome.is_error()).then_some(outcome.stdout)
        };
        let agents = answer(ask("list-agents")).await?;
        let mut pane = pane.to_owned();
        // an agent row has no uuid: a pane named by one is looked up by its handle
        if terminal_pane_row(&agents, &pane).is_none() && looks_like_uuid(&pane) {
            let panes = answer(ask("list-panes")).await?;
            pane = terminal_pane_row(&panes, &pane)?
                .get("handle")?
                .as_str()?
                .to_owned();
        }
        agent_hint(&agents, &pane, target.is_remote())
    }

    async fn live_agents(&self) -> Result<String, ErrorData> {
        let arguments = Map::from_iter([("scope".to_owned(), json!("agents"))]);
        let answer = self.call("zellij_overview", arguments).await;
        if answer.is_error == Some(true) {
            return Err(ErrorData::internal_error(
                "Could not read the live agent list",
                answer.structured_content,
            ));
        }
        let result = answer
            .structured_content
            .as_ref()
            .and_then(|value| value.get("result"))
            .ok_or_else(|| ErrorData::internal_error("The agent list returned no JSON", None))?;
        serde_json::to_string_pretty(result)
            .map_err(|error| ErrorData::internal_error(error.to_string(), None))
    }

    /// Run whatever the plan turned out to be, and say which command line answered.
    ///
    /// One create, always: whether the agent's tab is there was answered from the pane list before
    /// the command line was built, so nothing here reads an exit code to decide what to run next.
    /// The second command line a create can carry is the rename, which `--new-tab` cannot do
    /// itself.
    async fn run_plan(
        &self,
        plan: invoke::Call,
        target: &remote::Target,
    ) -> Result<(Vec<String>, invoke::Outcome), String> {
        let (argv, rename) = match plan {
            invoke::Call::One(argv) => {
                let outcome = invoke::run_on(target, &argv).await?;
                return Ok((argv, outcome));
            },
            invoke::Call::Sequence(argvs) => {
                let mut ran = None;
                for (step, argv) in argvs.into_iter().enumerate() {
                    if step > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(
                            invoke::SEQUENCE_PAUSE_MS,
                        ))
                        .await;
                    }
                    let outcome = invoke::run_on(target, &argv).await?;
                    let failed = outcome.is_error();
                    ran = Some((argv, outcome));
                    if failed {
                        break;
                    }
                }
                return ran.ok_or_else(|| "Nothing to run.".to_owned());
            },
            invoke::Call::MakingAgentTab { argv, rename } => (argv, rename),
        };
        let mut outcome = invoke::run_on(target, &argv).await?;
        // `--new-tab` refuses `--name`, so the pane that arrived with the tab is named now. A
        // rename that fails is a pane with the wrong title, not a create that did not happen: it
        // is reported beside the create rather than instead of it, and a rename that could not be
        // run at all says so rather than vanishing
        if let (Some(rename), Some(pane)) = (rename, invoke::reported_pane_id(&outcome.stdout)) {
            match invoke::run_on(target, &rename.argv(&pane)).await {
                Ok(renamed) if renamed.is_error() => {
                    also_said(&mut outcome.stderr, &renamed.stderr)
                },
                Ok(_) => {},
                Err(message) => also_said(&mut outcome.stderr, &message),
            }
        }
        Ok((argv, outcome))
    }

    /// What the CLI said, as the protocol carries it.
    fn report(&self, argv: &[String], outcome: invoke::Outcome) -> CallToolResult {
        let mut structured = Map::new();
        structured.insert("exit_code".to_owned(), json!(outcome.code));
        for (key, value) in invoke::call_context(argv) {
            structured.insert(key, json!(value));
        }
        // a create that waited for its pane says how it ended, whichever way that was: the two
        // lines the CLI added, and `ready` itself, since a pane that never got them is not ready
        let waited = argv.iter().any(|word| word == "--wait-ready");
        if waited {
            let ready_by = report_value(&outcome.stdout, "ready_by");
            structured.insert("ready".to_owned(), json!(ready_by.is_some()));
            if let Some(ready_by) = ready_by {
                structured.insert("ready_by".to_owned(), json!(ready_by));
            }
            if let Some(ready_ms) = report_value(&outcome.stdout, "ready_ms")
                .and_then(|ready_ms| ready_ms.parse::<u64>().ok())
            {
                structured.insert("ready_ms".to_owned(), json!(ready_ms));
            }
        }
        // a create that waited, missed, and still named its pane made a pane whose shell was not
        // ready in time. That is not the "nothing matched" every other miss is: the pane is there,
        // and the caller made it and has to close it
        if waited && outcome.is_miss() && invoke::reported_pane_id(&outcome.stdout).is_some() {
            structured.insert("reason".to_owned(), json!(reason::NOT_READY));
            if let Some(pane_id) = report_value(&outcome.stdout, "pane_id") {
                structured.insert("pane_id".to_owned(), json!(pane_id));
            }
            if let Some(handle) = report_value(&outcome.stdout, "handle") {
                structured.insert("handle".to_owned(), json!(handle));
            }
            structured.insert("output".to_owned(), json!(outcome.stdout));
            if !outcome.stderr.trim().is_empty() {
                structured.insert("diagnostics".to_owned(), json!(outcome.stderr.trim()));
            }
            let message = format!(
                "The pane was made, but its shell was not ready within {} seconds. {} Write to \
                 the pane once it is ready, or close it.\n{}",
                invoke::READY_TIMEOUT_DEFAULT_S,
                first_words(&outcome.stderr, ""),
                outcome.stdout.trim()
            );
            return with_structure(
                CallToolResult::error(vec![ContentBlock::text(message)]),
                structured,
            );
        }
        // the CLI's JSON answers are parsed back so that a client gets structure rather than a
        // string holding structure; anything else is carried as the lines it printed
        match serde_json::from_str::<Value>(outcome.stdout.trim()) {
            Ok(value) if outcome.stdout.trim_start().starts_with(['{', '[']) => {
                structured.insert("result".to_owned(), value);
            },
            _ => {
                structured.insert("output".to_owned(), json!(outcome.stdout));
            },
        }
        if !outcome.stderr.trim().is_empty() {
            structured.insert("diagnostics".to_owned(), json!(outcome.stderr.trim()));
        }
        // a wait that ran out of time answered the question it was asked: nothing happened in
        // time. That is an outcome to act on - read the pane, or wait again - not a failure, so
        // it is not an error. A pane that is gone or a session that cannot be reached still is
        if let Some(waited_s) = timed_out_wait(argv, &outcome) {
            structured.insert("reason".to_owned(), json!(reason::MISS));
            structured.insert("timed_out".to_owned(), json!(true));
            let message = format!(
                "Timed out after {} s: {}",
                waited_s,
                first_words(&outcome.stderr, &outcome.stdout)
            );
            return with_structure(
                CallToolResult::success(vec![ContentBlock::text(message)]),
                structured,
            );
        }
        if outcome.is_error() {
            // exit 2 is the fork's "well-formed request about something that is not there". It is
            // the reason a create tool can be honest: a pane that was not made says so, and there
            // is no id here to invent
            structured.insert(
                "reason".to_owned(),
                json!(if outcome.is_miss() {
                    reason::MISS
                } else {
                    reason::ERROR
                }),
            );
            let said = first_words(&outcome.stderr, &outcome.stdout);
            let message = if outcome.is_miss() {
                format!("Nothing matched: {}", said)
            } else {
                said
            };
            return with_structure(
                CallToolResult::error(vec![ContentBlock::text(message)]),
                structured,
            );
        }
        let text = if outcome.stdout.trim().is_empty() {
            format!("`zellij {}` succeeded and printed nothing.", argv.join(" "))
        } else {
            outcome.stdout.clone()
        };
        with_structure(
            CallToolResult::success(vec![ContentBlock::text(text)]),
            structured,
        )
    }
}

/// Read a created shell pane back: the directory its shell started in, and whether that is the
/// `cwd` the create asked for.
///
/// Only a pane the create reported, and only when the create succeeded. A shell that is not in the
/// requested directory says so in `pane_cwd`, `cwd_honoured` and a note. Nothing is added when the
/// pane could not be read.
async fn read_back_created(
    created: &invoke::CreatedPane,
    argv: &[String],
    outcome: &invoke::Outcome,
    target: &remote::Target,
) -> Map<String, Value> {
    let mut checked = Map::new();
    let Some(pane) = invoke::reported_pane_id(&outcome.stdout).filter(|_| !outcome.is_error())
    else {
        return checked;
    };
    // a pane's directory is measured after the pane is made, so a fresh pane's row can come back
    // without one: read again for a moment before saying nothing
    let mut cwd = None;
    for attempt in 0..=CWD_READ_RETRIES {
        cwd = created_pane_row(created, &pane, target)
            .await
            .and_then(|row| {
                row.get("pane_cwd")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        if cwd.is_some() || attempt == CWD_READ_RETRIES {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(CWD_READ_STEP_MS)).await;
    }
    let Some(cwd) = cwd else {
        return checked;
    };
    checked.insert("pane_cwd".to_owned(), json!(cwd));
    if let Some(asked) = requested_cwd(argv) {
        let honoured = same_dir(&cwd, asked, target);
        checked.insert("cwd_honoured".to_owned(), json!(honoured));
        if !honoured {
            checked.insert(
                "note".to_owned(),
                json!(format!(
                    "The pane's shell started in {}, not in the requested cwd {}.",
                    cwd, asked
                )),
            );
        }
    }
    checked
}

/// How many more times a create reads its pane's row for a directory not yet measured.
const CWD_READ_RETRIES: u32 = 10;

/// The pause between two reads of a created pane's row.
const CWD_READ_STEP_MS: u64 = 100;

/// The created pane's row in the session's pane list, or `None` when it could not be read.
async fn created_pane_row(
    created: &invoke::CreatedPane,
    pane: &str,
    target: &remote::Target,
) -> Option<Value> {
    let said = invoke::run_on(target, &created.list_argv()).await.ok()?;
    if said.is_error() {
        return None;
    }
    terminal_pane_row(&said.stdout, pane)
}

/// The directory a create asked for, as it went onto the command line.
fn requested_cwd(argv: &[String]) -> Option<&str> {
    argv.iter().find_map(|word| word.strip_prefix("--cwd="))
}

/// Whether two directories are the same one. On this machine through the filesystem, so a symlink
/// such as macOS's `/tmp` is not a difference; on another, as text.
fn same_dir(a: &str, b: &str, target: &remote::Target) -> bool {
    let trimmed = |dir: &str| dir.trim_end_matches('/').to_owned();
    if trimmed(a) == trimmed(b) {
        return true;
    }
    if target.is_remote() {
        return false;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Add a `then` wait and the screen after it to a write's answer: `waited` and `screen` in the
/// structure, and the wait's line and the screen in the text.
///
/// The write went in whatever the wait says, so a wait that failed does not make the call an
/// error: a caller told the write failed would send it a second time.
fn then_answer(
    result: &mut CallToolResult,
    until: &str,
    waited: CallToolResult,
    screen: Option<String>,
) {
    let said = waited
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|text| text.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    let line = if waited.is_error == Some(true) {
        format!(
            "then={}: the input went in, but the wait failed - do not send it again. {}",
            until,
            said.trim()
        )
    } else {
        format!("then={}: {}", until, said.trim())
    };
    result.content.push(ContentBlock::text(line));
    match &screen {
        Some(screen) => result
            .content
            .push(ContentBlock::text(format!("screen:\n{}", screen))),
        None => result.content.push(ContentBlock::text(
            "screen: the pane could not be read after the wait.",
        )),
    }
    if let Some(Value::Object(structure)) = result.structured_content.as_mut() {
        if let Some(waited) = waited.structured_content {
            structure.insert("waited".to_owned(), waited);
        }
        if let Some(screen) = screen {
            structure.insert("screen".to_owned(), json!(screen));
        }
    }
}

/// The seconds an `action wait` was given, when it missed because they ran out.
///
/// Read from the CLI's own words: every way `action wait` gives up on its deadline says "timed
/// out", and a wait that missed for any other reason - the pane closed, the agent ended its turn
/// without asking - does not.
fn timed_out_wait(argv: &[String], outcome: &invoke::Outcome) -> Option<String> {
    let waiting = argv
        .windows(2)
        .any(|pair| pair[0] == "action" && pair[1] == "wait");
    if !waiting || !outcome.is_miss() || !outcome.stderr.contains("timed out") {
        return None;
    }
    let seconds = argv
        .windows(2)
        .find(|pair| pair[0] == "--timeout")
        .map(|pair| pair[1].clone())
        .or_else(|| {
            argv.iter()
                .find_map(|word| word.strip_prefix("--timeout="))
                .map(str::to_owned)
        });
    Some(seconds.unwrap_or_else(|| "its timeout".to_owned()))
}

/// The value of one `key: value` line of a CLI report.
fn report_value(stdout: &str, key: &str) -> Option<String> {
    stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix(key)?.strip_prefix(':'))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Name the parameters a call was given and did not use: `ignored` in the answer, and one line
/// in front of its text, so a caller that believed a key took effect learns that it did not.
///
/// A pane's handle is generated, never chosen, and agents keep passing one. The line for it names
/// the handle the pane did get, because that is the one every later call has to use.
fn note_ignored(result: &mut CallToolResult, tool: &str, ignored: &[String]) {
    if ignored.is_empty() {
        return;
    }
    let structured = match result.structured_content.as_mut() {
        Some(Value::Object(structured)) => structured,
        _ => {
            result.structured_content = Some(Value::Object(Map::new()));
            match result.structured_content.as_mut() {
                Some(Value::Object(structured)) => structured,
                _ => return,
            }
        },
    };
    structured.insert("ignored".to_owned(), json!(ignored));
    let mut parts = Vec::new();
    let (named, others): (Vec<&String>, Vec<&String>) = ignored
        .iter()
        .partition(|name| tool == "zellij_create" && matches!(name.as_str(), "handle" | "name"));
    if !named.is_empty() {
        let made = structured
            .get("handle")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                structured
                    .get("output")
                    .and_then(Value::as_str)
                    .and_then(|output| report_value(output, "handle"))
            })
            .or_else(|| {
                structured
                    .get("result")
                    .and_then(|result| result.get("handle"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let which = match made {
            Some(handle) => format!("this pane's is {}", handle),
            None => "this call made no pane".to_owned(),
        };
        for name in named {
            parts.push(if name == "name" {
                format!(
                    "`name` (only kind=tab takes a name; pane handles are generated; {})",
                    which
                )
            } else {
                format!("`handle` (handles are generated; {})", which)
            });
        }
    }
    if !others.is_empty() {
        let names = others
            .iter()
            .map(|name| format!("`{}`", name))
            .collect::<Vec<_>>()
            .join(", ");
        let what = if others.len() == 1 {
            "not a parameter"
        } else {
            "not parameters"
        };
        parts.push(format!("{} ({} of {})", names, what, tool));
    }
    result.content.insert(
        0,
        ContentBlock::text(format!("ignored: {}", parts.join("; "))),
    );
}

/// How long a client may treat the tool list as fresh, in milliseconds.
///
/// The list is compiled in - see [`tools::TOOLS`] - so it cannot change while this process is
/// alive, and a client that reaches a new list has by definition reconnected to a new process. An
/// hour is therefore not a guess about staleness; it is a bound on how long a client will hold a
/// list it would get back unchanged anyway.
const TOOL_LIST_TTL_MS: u64 = 60 * 60 * 1000;

/// The tool list, with the cache metadata protocol version `2026-07-28` requires.
///
/// `ttlMs` and `cacheScope` (SEP-2549) are optional in rmcp's `ListToolsResult` because that one
/// type also models results from older protocol versions - so a server that never sets them emits
/// a result the 2026-07-28 schema rejects. Claude Code takes that era through `server/discover`
/// and then refuses the whole list ("ttlMs expected number"), leaving the client connected with no
/// tools at all. Setting the pair is what makes this server conform, rather than opting out of the
/// era by narrowing `supported_protocol_versions`.
fn tool_list_result() -> ListToolsResult {
    ListToolsResult::with_all_items(tools::tool_list())
        .with_ttl_ms(TOOL_LIST_TTL_MS)
        // the narrower of the two scopes: nothing in the list is user-specific today, but a
        // shared cache is worth nothing to a server a client spawns for itself over stdio
        .with_cache_scope(CacheScope::Private)
}

/// A call that failed before, or instead of, reaching the CLI.
fn failed(message: String, structured: Value) -> CallToolResult {
    let structured = structured.as_object().cloned().unwrap_or_default();
    with_structure(
        CallToolResult::error(vec![ContentBlock::text(message)]),
        structured,
    )
}

/// A result from another machine says which: `host` beside `command`, which is the command line
/// as that machine's zellij ran it.
fn with_host(mut result: CallToolResult, target: &remote::Target) -> CallToolResult {
    if let (Some(host), Some(Value::Object(structured))) =
        (target.host(), result.structured_content.as_mut())
    {
        structured.insert("host".to_owned(), json!(host));
        if let remote::Target::Remote(remote::RemoteHost {
            alias: Some(alias), ..
        }) = target
        {
            structured.insert("host_alias".to_owned(), json!(alias));
        }
    }
    result
}

fn with_structure(mut result: CallToolResult, structured: Map<String, Value>) -> CallToolResult {
    result.structured_content = Some(Value::Object(structured));
    result
}

/// Add what a follow-up command said to what the first one said, on a line of its own.
///
/// Two diagnostics run together read as one sentence that neither command wrote, and the caller
/// gets them as a single `diagnostics` string with no way to split them again.
fn also_said(said: &mut String, line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    let kept = said.trim_end().len();
    said.truncate(kept);
    if !said.is_empty() {
        said.push('\n');
    }
    said.push_str(line);
}

/// What the CLI said, preferring its diagnostics: an error's explanation goes to stderr.
fn first_words(stderr: &str, stdout: &str) -> String {
    let said = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if said.is_empty() {
        "The command failed and said nothing.".to_owned()
    } else {
        said.to_owned()
    }
}

fn agents_prompt_list() -> ListPromptsResult {
    let mut result = ListPromptsResult::default();
    result.prompts = vec![Prompt::new(
        "agents",
        Some("List live agents with names, tabs and pane handles."),
        None,
    )];
    result
}

/// The `agents` prompt: the routing rule, then the live list. The resource is the list alone,
/// since it is JSON.
fn agents_prompt_text(agents: &str) -> String {
    format!("{}\n\n{}", routing_rule(), agents)
}

/// The instructions' first line, which says what "the X agent" means and how to reach one.
fn routing_rule() -> &'static str {
    INSTRUCTIONS.lines().next().unwrap_or(INSTRUCTIONS)
}

fn agents_resource_list() -> ListResourcesResult {
    let mut result = ListResourcesResult::default();
    result.resources = vec![Resource::new("zellij://agents", "agents")
        .with_description("Live agents with names, tabs and pane handles.")
        .with_mime_type("application/json")];
    result
}

/// The terminal pane `pane` names - a handle, a uuid, `7` or `terminal_7` - in a `list-panes
/// --json` answer.
fn terminal_pane_row(panes: &str, pane: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(panes).ok()?;
    let rows = value.as_array()?;
    rows.iter()
        .find(|row| {
            if row.get("is_plugin").and_then(Value::as_bool) == Some(true) {
                return false;
            }
            let id = row
                .get("id")
                .or_else(|| row.get("pane_id"))
                .and_then(Value::as_u64);
            row.get("handle").and_then(Value::as_str) == Some(pane)
                || row.get("uuid").and_then(Value::as_str) == Some(pane)
                || id.is_some_and(|id| pane == id.to_string() || pane == format!("terminal_{}", id))
        })
        .cloned()
}

/// Whether a pane address is a uuid, `8-4-4-4-12` hex digits, rather than a handle or an id.
fn looks_like_uuid(pane: &str) -> bool {
    let groups: Vec<&str> = pane.split('-').collect();
    groups.iter().map(|group| group.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|group| group.chars().all(|c| c.is_ascii_hexdigit()))
}

/// What `zellij_write_input` adds when the pane it typed into runs a coding agent.
///
/// `agents` is the session's `list-agents --json`. Any agent row points at `zellij_message_agent`, which
/// waits for the agent to be idle and its prompt clear. A row with `message_to` names that address
/// too, as the harness's own route. A pane with no agent gets no hint.
fn agent_hint(agents: &str, pane: &str, remote: bool) -> Option<String> {
    let row = terminal_pane_row(agents, pane)?;
    let kind = row.get("kind")?.as_str()?;
    let handle = row.get("handle").and_then(Value::as_str).unwrap_or(pane);
    let name = row
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let message_to = row
        .get("message_to")
        .and_then(Value::as_str)
        .filter(|to| !to.is_empty());
    let runs = match name {
        Some(name) => format!("this pane runs {} `{}`", kind, name),
        None => format!("this pane runs {}", kind),
    };
    let same_session = if remote { " with the same session" } else { "" };
    let mut hint = format!(
        "{}; to message it, use zellij_message_agent to={}{}: it waits until the agent is idle and \
         nobody is typing there",
        runs, handle, same_session
    );
    if let Some(to) = message_to {
        hint.push_str(&format!(", or your harness's messaging tool at `{}`", to));
    }
    Some(hint)
}

impl ServerHandler for ZellijMcp {
    fn get_info(&self) -> ServerInfo {
        let mut info = ServerInfo::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .enable_resources()
                .build(),
        );
        info.server_info = Implementation::new("zellij", VERSION);
        info.instructions = Some(INSTRUCTIONS.to_owned());
        info
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + Send + '_ {
        async move { Ok(tool_list_result()) }
    }

    fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListPromptsResult, ErrorData>> + Send + '_ {
        async move { Ok(agents_prompt_list()) }
    }

    fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<GetPromptResponse, ErrorData>> + Send + '_ {
        async move {
            if request.name != "agents" {
                return Err(ErrorData::invalid_params("Unknown prompt", None));
            }
            Ok(GetPromptResult::new(vec![PromptMessage::new_text(
                Role::User,
                agents_prompt_text(&self.live_agents().await?),
            )])
            .into())
        }
    }

    fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourcesResult, ErrorData>> + Send + '_ {
        async move { Ok(agents_resource_list()) }
    }

    fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ReadResourceResponse, ErrorData>> + Send + '_ {
        async move {
            if request.uri != "zellij://agents" {
                return Err(ErrorData::invalid_params("Unknown resource", None));
            }
            let mut contents = ResourceContents::text(self.live_agents().await?, "zellij://agents");
            if let ResourceContents::TextResourceContents { mime_type, .. } = &mut contents {
                *mime_type = Some("application/json".to_owned());
            }
            Ok(ReadResourceResult::new(vec![contents]).into())
        }
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, ErrorData>> + Send + '_ {
        async move {
            let name = request.name.to_string();
            // an unknown tool is a protocol error rather than a failed call: the client asked for
            // something this server never offered
            if tools::tool_spec(&name).is_none() {
                return Err(ErrorData::invalid_params(
                    format!("`{}` is not a tool of this server", name),
                    None,
                ));
            }
            let arguments = request.arguments.unwrap_or_default();
            Ok(CallToolResponse::from(self.call(&name, arguments).await))
        }
    }
}

/// Serve MCP over stdin and stdout until the client goes away.
///
/// Returns the process exit status. Nothing in here may write to stdout: that is the protocol
/// stream, and a stray line would end the session. Diagnostics go to stderr, which is why the
/// tools capture their child process's output rather than letting it through.
pub fn start(session: Option<String>, config_path: Option<PathBuf>) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("Could not start the MCP server's runtime: {}", e);
            return 1;
        },
    };
    runtime.block_on(async move {
        let service = match ZellijMcp::new(session, config_path)
            .serve(rmcp::transport::io::stdio())
            .await
        {
            Ok(service) => service,
            Err(e) => {
                eprintln!(
                    "The MCP client and this server could not agree on a session: {}",
                    e
                );
                return 1;
            },
        };
        match service.waiting().await {
            Ok(_) => 0,
            Err(e) => {
                eprintln!("The MCP session ended: {}", e);
                1
            },
        }
    })
}

/// A message record is the answer whatever its status: its keys at the top, where a caller looks
/// for `status`, and its one line as the text.
fn record_on_top(
    result: &mut CallToolResult,
    record: Option<zellij_utils::agent_mail::MessageRecord>,
) {
    if let (Some(record), Some(Value::Object(structured))) =
        (record, result.structured_content.as_mut())
    {
        structured.remove("reason");
        if let Ok(Value::Object(keys)) = serde_json::to_value(&record) {
            structured.extend(keys);
        }
        result.content = vec![ContentBlock::text(record.line())];
    }
}

/// `zellij_message_agent reply_to`: the command that looks message `id` up, in `caller_session` only - the
/// session of the pane this server runs in, from its own environment. Ids repeat from session to
/// session, so the lookup never falls back to another one; with no session of its own, a reply
/// cannot be resolved here at all.
fn reply_lookup_argv(id: &str, caller_session: Option<&str>) -> Result<Vec<String>, String> {
    let Some(session) = caller_session else {
        return Err(format!(
            "reply_to={} is looked up in the session of the pane this server runs in, and it runs \
             in none (no ZELLIJ_SESSION_NAME). Pass `to` instead.",
            id
        ));
    };
    Ok(["-s", session, "action", "message-status", id, "--json"]
        .iter()
        .map(|word| word.to_string())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_is_looked_up_in_the_callers_session_only() {
        assert_eq!(
            reply_lookup_argv("3", Some("alpha")).unwrap(),
            ["-s", "alpha", "action", "message-status", "3", "--json"]
        );
        // no session of its own: no lookup at all, rather than whichever session answers
        let miss = reply_lookup_argv("3", None).unwrap_err();
        assert!(miss.contains("Pass `to` instead"), "{}", miss);
    }

    #[test]
    fn dynamic_agents_surfaces_are_advertised_without_tools() {
        let server = ZellijMcp::default();
        let capabilities = server.get_info().capabilities;
        assert!(capabilities.prompts.is_some());
        assert!(capabilities.resources.is_some());
        let prompts = agents_prompt_list();
        assert_eq!(prompts.prompts.len(), 1);
        assert_eq!(prompts.prompts[0].name, "agents");
        assert!(prompts.prompts[0].arguments.is_none());
        let resources = agents_resource_list();
        assert_eq!(resources.resources[0].uri, "zellij://agents");
        assert_eq!(
            resources.resources[0].mime_type.as_deref(),
            Some("application/json")
        );
    }

    #[test]
    fn input_hint_points_every_agent_at_zellij_message_agent() {
        let rows = r#"[{"handle":"sunny-otter","pane_id":3,"kind":"claude","name":"proj-45"},
            {"handle":"quiet-fox","pane_id":4,"kind":"codex","name":null}]"#;
        let expected = "this pane runs claude `proj-45`; to message it, use zellij_message_agent \
                        to=sunny-otter: it waits until the agent is idle and nobody is typing there";
        for target in ["sunny-otter", "3", "terminal_3"] {
            assert_eq!(agent_hint(rows, target, false).as_deref(), Some(expected));
        }
        assert_eq!(
            agent_hint(rows, "quiet-fox", true).as_deref(),
            Some(
                "this pane runs codex; to message it, use zellij_message_agent to=quiet-fox with the \
                 same session: it waits until the agent is idle and nobody is typing there"
            )
        );
        assert!(agent_hint(rows, "missing", false).is_none());
        assert!(agent_hint("invalid", "3", false).is_none());
    }

    #[test]
    fn input_hint_gives_the_message_address_when_the_row_has_one() {
        let rows = r#"[{"handle":"sunny-otter","pane_id":3,"kind":"claude","name":"proj-45",
              "message_to":"bridge:session_01A","message_route":"harness"}]"#;
        assert!(agent_hint(rows, "sunny-otter", false).unwrap().ends_with(
            "nobody is typing there, or your harness's messaging tool at `bridge:session_01A`"
        ));
        assert!(looks_like_uuid("0f3c1a2b-aaaa-bbbb-cccc-1234567890ab"));
        assert!(!looks_like_uuid("sunny-otter"));
        assert!(!looks_like_uuid("terminal_3"));
    }

    #[test]
    fn the_server_offers_exactly_the_tools_in_the_table_and_their_old_names() {
        let listed = tools::tool_list();
        assert_eq!(listed.len(), tools::TOOLS.len() + tools::ALIASES.len());
        for tool in &listed {
            assert!(
                tools::tool_spec(&tool.name).is_some(),
                "{} is listed and cannot be called",
                tool.name
            );
            assert!(
                tool.description.as_ref().is_some_and(|d| !d.is_empty()),
                "{} has no description to route on",
                tool.name
            );
            let annotations = tool.annotations.as_ref().expect("annotations");
            assert!(annotations.read_only_hint.is_some(), "{}", tool.name);
        }
    }

    #[test]
    fn the_tool_list_carries_the_cache_metadata_the_2026_schema_requires() {
        // a client that negotiates 2026-07-28 rejects the whole list when either field is absent,
        // and reports a connected server with no tools rather than a protocol error
        let result = tool_list_result();
        assert_eq!(result.ttl_ms, Some(TOOL_LIST_TTL_MS));
        assert_eq!(result.cache_scope, Some(CacheScope::Private));
        assert_eq!(
            result.tools.len(),
            tools::TOOLS.len() + tools::ALIASES.len()
        );

        // and on the wire, where the client actually reads them
        let wire = serde_json::to_value(&result).expect("the tool list serializes");
        assert!(wire["ttlMs"].is_number(), "ttlMs missing: {}", wire);
        assert_eq!(wire["cacheScope"], json!("private"), "{}", wire);
    }

    fn outcome(code: i32, stdout: &str, stderr: &str) -> invoke::Outcome {
        invoke::Outcome {
            code,
            stdout: stdout.to_owned(),
            stderr: stderr.to_owned(),
        }
    }

    fn create_argv() -> Vec<String> {
        "action new-pane --near-current-pane --stacked --wait-ready --ready-timeout=10"
            .split(' ')
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    async fn nothing_is_read_back_from_a_pane_whose_shell_was_not_ready() {
        // the create named its pane and exited 2: the shell never said it was listening. Nothing
        // runs here - a read would spawn a child, and this returns before one could
        let plan = invoke::plan(
            "zellij_create",
            json!({"kind": "stacked"}).as_object().unwrap(),
            None,
            &remote::Target::Local,
        )
        .await
        .expect("a plan");
        let missed = outcome(
            2,
            "pane_id: terminal_7\nhandle: sunny-otter\n",
            "terminal_7 was not ready when the wait timed out.\n",
        );
        let created = plan.created.expect("a shell pane");
        let checked =
            read_back_created(&created, &create_argv(), &missed, &remote::Target::Local).await;
        assert!(checked.is_empty(), "{:?}", checked);
    }

    #[test]
    fn the_requested_cwd_is_read_off_the_create_and_compared_as_a_directory() {
        let argv: Vec<String> = "action new-tab --cwd=/srv/app --name=app --wait-ready"
            .split(' ')
            .map(str::to_owned)
            .collect();
        assert_eq!(requested_cwd(&argv), Some("/srv/app"));
        assert_eq!(requested_cwd(&create_argv()), None);
        let remote = remote::Target::Remote(remote::RemoteHost {
            name: "boxa".into(),
            bin: None,
            alias: None,
            connect_timeout_s: zellij_utils::remote_timeouts::DEFAULT_CONNECT_TIMEOUT_S,
        });
        assert!(same_dir("/srv/app/", "/srv/app", &remote));
        assert!(!same_dir("/srv", "/srv/app", &remote));
        // on this machine a symlink to the same directory is the same directory
        let dir = tempfile::tempdir().expect("a temp dir");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(same_dir(
            link.to_str().unwrap(),
            real.to_str().unwrap(),
            &remote::Target::Local
        ));
        assert!(!same_dir(
            dir.path().to_str().unwrap(),
            real.to_str().unwrap(),
            &remote::Target::Local
        ));
    }

    #[test]
    fn the_created_pane_is_found_by_the_id_the_create_reported() {
        let panes = r#"[{"id": 2, "is_plugin": true, "handle": "a"},
                        {"id": 2, "is_plugin": false, "handle": "b", "pane_cwd": "/x"}]"#;
        let row = terminal_pane_row(panes, "terminal_2").expect("the terminal pane");
        assert_eq!(row["pane_cwd"], json!("/x"));
        assert!(terminal_pane_row(panes, "terminal_3").is_none());
    }

    #[test]
    fn a_pane_that_was_not_ready_is_reported_by_handle_and_as_not_ready() {
        let server = ZellijMcp::default();
        let result = server.report(
            &create_argv(),
            outcome(
                2,
                "pane_id: terminal_7\nhandle: sunny-otter\n",
                "terminal_7 was not ready when the wait timed out.\n",
            ),
        );
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["reason"], json!("not_ready"));
        assert_eq!(structured["ready"], json!(false));
        assert_eq!(structured["handle"], json!("sunny-otter"));
        assert_eq!(structured["pane_id"], json!("terminal_7"));
        let text = serde_json::to_string(&result.content).unwrap();
        assert!(
            text.contains("Write to the pane once it is ready"),
            "{}",
            text
        );
        assert!(text.contains("sunny-otter"), "{}", text);
        // the negative control: a miss that made no pane is still the ordinary miss
        let result = server.report(&create_argv(), outcome(2, "", "No tab answers to 'x'.\n"));
        assert_eq!(result.structured_content.unwrap()["reason"], json!("miss"));
    }

    #[test]
    fn a_parameter_the_tool_does_not_take_is_named_and_the_call_still_answers() {
        let server = ZellijMcp::default();
        let mut result = server.report(
            &create_argv(),
            outcome(
                0,
                "pane_id: terminal_7\nhandle: sunny-otter\nready_by: prompt\n",
                "",
            ),
        );
        note_ignored(
            &mut result,
            "zellij_create",
            &["handle".to_owned(), "brief".to_owned()],
        );
        assert_eq!(result.is_error, Some(false));
        let structured = result.structured_content.clone().unwrap();
        assert_eq!(structured["ignored"], json!(["handle", "brief"]));
        let first = serde_json::to_value(&result.content[0]).unwrap();
        assert_eq!(
            first["text"],
            json!(
                "ignored: `handle` (handles are generated; this pane's is sunny-otter); \
                 `brief` (not a parameter of zellij_create)"
            )
        );
        let mut named = server.report(
            &create_argv(),
            outcome(0, "pane_id: terminal_7\nhandle: sunny-otter\n", ""),
        );
        note_ignored(&mut named, "zellij_create", &["name".to_owned()]);
        let first = serde_json::to_value(&named.content[0]).unwrap();
        assert_eq!(
            first["text"],
            json!(
                "ignored: `name` (only kind=tab takes a name; pane handles are generated; \
                 this pane's is sunny-otter)"
            )
        );
        // nothing ignored, nothing added
        let mut plain = server.report(&create_argv(), outcome(0, "handle: a-b\n", ""));
        let before = plain.content.len();
        note_ignored(&mut plain, "zellij_create", &[]);
        assert_eq!(plain.content.len(), before);
        assert!(plain.structured_content.unwrap().get("ignored").is_none());
    }

    #[test]
    fn a_wait_that_times_out_is_an_outcome_and_says_how_long_it_waited() {
        let wait: Vec<String> = "-s work action wait sunny-otter --for match --match done \
                                 --timeout 50"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let result = ZellijMcp::default().report(
            &wait,
            outcome(
                2,
                "",
                "The wait on terminal_3 timed out: no new line matched the regex `done`.\n",
            ),
        );
        assert_eq!(result.is_error, Some(false));
        let structured = result.structured_content.clone().unwrap();
        assert_eq!(structured["reason"], json!("miss"));
        assert_eq!(structured["timed_out"], json!(true));
        let text = serde_json::to_value(&result.content[0]).unwrap();
        let text = text["text"].as_str().unwrap();
        assert!(text.starts_with("Timed out after 50 s: "), "{}", text);
        // a wait that missed for another reason is still a failure, and says nothing matched
        let gone = ZellijMcp::default().report(&wait, outcome(2, "", "terminal_3 is gone.\n"));
        assert_eq!(gone.is_error, Some(true));
        let structured = gone.structured_content.unwrap();
        assert!(structured.get("timed_out").is_none());
        assert_eq!(structured["reason"], json!("miss"));
        // and only a wait is read this way
        let send: Vec<String> = "action send-message --to a --wait 5 -- hi"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let held = ZellijMcp::default().report(&send, outcome(2, "", "the wait timed out\n"));
        assert_eq!(held.is_error, Some(true));
    }

    #[test]
    fn the_instructions_promise_only_what_a_tool_call_can_do() {
        // a line written for the CLI opened the instructions: an MCP call cannot run in the
        // background, and `agent-change` is the CLI's spelling, not the tool's
        assert!(INSTRUCTIONS.starts_with("Drive a running zellij session"));
        let wait_tips = tools::tool_spec("zellij_wait_for").unwrap().tips;
        for said in [INSTRUCTIONS, wait_tips] {
            assert!(!said.contains("in the background;"), "{}", said);
            assert!(!said.contains("agent-change"), "{}", said);
        }
        assert!(INSTRUCTIONS.contains("until=agent_change"));
    }

    #[test]
    fn the_first_line_of_the_instructions_is_the_routing_rule() {
        // Codex shows only line 1, cut at 250 characters, and pi only line 1: the rule has to be
        // whole there, and line 1 has to be the whole sentence
        let mut lines = INSTRUCTIONS.split('\n');
        let first = lines.next().unwrap();
        assert!(first.chars().count() <= 250, "{} chars", first.len());
        assert_eq!(lines.next(), Some(""), "line 1 runs on into line 2");
        assert!(first.ends_with('.'), "{}", first);
        for words in [
            "\"the X agent\"",
            "zellij_message_agent",
            "never a subagent",
        ] {
            assert!(first.contains(words), "line 1 lacks {}: {}", words, first);
        }
        assert_eq!(routing_rule(), first);
        // Claude Code cuts the instructions at 4,096 characters
        assert!(INSTRUCTIONS.chars().count() <= 4096);
        assert!(!INSTRUCTIONS.contains("zellij_send"));
    }

    #[test]
    fn the_agents_prompt_opens_with_the_routing_rule() {
        let text = agents_prompt_text("[]");
        assert!(text.starts_with(routing_rule()));
        assert!(text.ends_with("\n\n[]"));
    }

    #[tokio::test]
    async fn the_old_send_name_answers_as_the_new_one() {
        let server = ZellijMcp::default();
        let arguments = Map::from_iter([("bogus".to_owned(), json!(1))]);
        let old = server.call("zellij_send", arguments.clone()).await;
        let new = server.call("zellij_message_agent", arguments).await;
        assert_eq!(old.is_error, Some(true));
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            serde_json::to_value(&new).unwrap()
        );
        let text = serde_json::to_string(&old.content).unwrap();
        assert!(text.contains("Pass `to`"), "{}", text);
        assert!(text.contains("zellij_message_agent"), "{}", text);
    }

    #[test]
    fn a_write_with_then_carries_the_wait_and_the_screen() {
        let server = ZellijMcp::default();
        let write: Vec<String> = "action send-keys --pane-id 3 -- Enter"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let wait: Vec<String> = "action wait 3 --for quiet --timeout 50"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let mut result = server.report(&write, outcome(0, "", ""));
        let waited = server.report(&wait, outcome(0, "quiet_by: quiet\n", ""));
        then_answer(
            &mut result,
            "quiet",
            waited,
            Some("$ ls\nfile\n$ ".to_owned()),
        );
        assert_eq!(result.is_error, Some(false));
        let structured = result.structured_content.clone().unwrap();
        assert_eq!(structured["screen"], json!("$ ls\nfile\n$ "));
        assert_eq!(structured["waited"]["exit_code"], json!(0));
        let text = serde_json::to_string(&result.content).unwrap();
        assert!(text.contains("then=quiet: quiet_by: quiet"), "{}", text);
        assert!(text.contains("screen:\\n$ ls"), "{}", text);

        // a timed-out wait is an outcome, and the screen still comes back
        let mut result = server.report(&write, outcome(0, "", ""));
        let waited = server.report(&wait, outcome(2, "", "The wait on terminal_3 timed out.\n"));
        then_answer(&mut result, "quiet", waited, Some("$ ".to_owned()));
        let structured = result.structured_content.clone().unwrap();
        assert_eq!(structured["waited"]["timed_out"], json!(true));
        assert_eq!(result.is_error, Some(false));

        // a wait that failed leaves the write a success, and says not to send it again
        let mut result = server.report(&write, outcome(0, "", ""));
        let waited = server.report(&wait, outcome(2, "", "terminal_3 is gone.\n"));
        then_answer(&mut result, "quiet", waited, None);
        assert_eq!(result.is_error, Some(false));
        let text = serde_json::to_string(&result.content).unwrap();
        assert!(text.contains("do not send it again"), "{}", text);
        assert!(text.contains("could not be read"), "{}", text);
        assert!(result.structured_content.unwrap().get("screen").is_none());
    }

    #[test]
    fn a_ready_pane_says_how_and_how_long() {
        let result = ZellijMcp::default().report(
            &create_argv(),
            outcome(
                0,
                "pane_id: terminal_7\nhandle: sunny-otter\nready_by: prompt\nready_ms: 212\n",
                "",
            ),
        );
        assert_eq!(result.is_error, Some(false));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["ready"], json!(true));
        assert_eq!(structured["ready_by"], json!("prompt"));
        assert_eq!(structured["ready_ms"], json!(212));
    }

    #[test]
    fn the_instructions_send_a_reader_to_the_tool_that_starts_a_task() {
        assert!(INSTRUCTIONS.contains("zellij_overview"));
        assert!(tools::tool_spec("zellij_overview").is_some());
    }

    #[test]
    fn session_lifecycle_is_not_reachable() {
        // `zellij_restart_agent` restarts one agent in its pane; the session stays up
        for verb in [
            "session_up",
            "session_down",
            "session_restart",
            "restart_session",
            "kill",
            "delete",
        ] {
            assert!(
                !tools::TOOLS.iter().any(|tool| tool.name.contains(verb)),
                "{} became a tool; lifecycle stays on the command line",
                verb
            );
        }
    }
}
