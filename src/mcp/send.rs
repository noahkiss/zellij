//! `zellij_message_agent`: a message to a coding agent in another pane, on this machine or another.
//!
//! The tool runs `zellij action send-message` where the receiver lives - over ssh for another
//! machine - so the session that holds a message is the receiver's own, and a held message waits
//! there for the agent to be idle. This file says where a call goes and who it is from; the
//! delivery rule is `zellij_utils::agent_mail`.

use serde_json::{json, Map, Value};

use super::remote::{self, RemoteHosts, Target};

/// Where a send goes: the machine, the session on it if one was named, and the target the
/// receiving CLI resolves.
#[derive(Debug, PartialEq, Eq)]
pub struct Route {
    pub target: Target,
    pub session: Option<String>,
    pub to: String,
}

/// Reads `to` and `session` into a route.
///
/// `session` takes `host/session` like every tool. `to` may itself start with a host or its alias:
/// `boxa/develop` is the agent `develop` names on `boxa`, in whichever session it runs, and
/// `boxa/work/develop` narrows that to session `work`. A first word that names no host is left to
/// the receiving CLI, which reads `work/develop` as session and target.
pub fn route(
    to: &str,
    session: Option<&str>,
    hosts: &RemoteHosts,
    local: &str,
) -> Result<Route, String> {
    let mut arguments = Map::new();
    if let Some(session) = session {
        arguments.insert("session".to_owned(), json!(session));
    }
    let session_named_host = session.is_some_and(|s| s.contains(remote::HOST_SEPARATOR));
    let mut target = remote::route(&mut arguments, hosts, local)?;
    let mut session = arguments
        .get("session")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut to = to.to_owned();
    if !session_named_host {
        if let Some((first, rest)) = to.split_once('/') {
            let listed = hosts.find(first);
            let this_machine = remote::is_local(first, local)
                || listed.is_some_and(|host| remote::is_local(&host.name, local));
            if this_machine || listed.is_some() {
                target = if this_machine {
                    Target::Local
                } else {
                    Target::Remote(listed.cloned().unwrap_or_else(|| unreachable!()))
                };
                to = rest.to_owned();
            }
        }
    }
    if to.is_empty() {
        return Err(
            "`to` names no agent: give a handle, a tab, an agent name or a project.".into(),
        );
    }
    // `session/target` in `to` and a `session` argument would be two answers to one question
    if session.is_some() && to.contains('/') {
        session = None;
    }
    Ok(Route {
        target,
        session,
        to,
    })
}

/// Who a message is from: this machine, this server's session, and the pane it runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sender {
    pub address: String,
    pub name: Option<String>,
    /// The sender's tab, which the receiver's envelope names.
    pub tab: Option<String>,
}

/// The sender, from this server's own pane row in `list-panes --json`.
pub fn sender(host: &str, session: Option<&str>, pane_id: Option<u32>, panes: &str) -> Sender {
    let session = session.unwrap_or("-");
    let row = pane_id.and_then(|id| {
        serde_json::from_str::<Value>(panes)
            .ok()?
            .as_array()?
            .iter()
            .find(|row| {
                row.get("id").and_then(Value::as_u64) == Some(id as u64)
                    && row.get("is_plugin").and_then(Value::as_bool) != Some(true)
            })
            .cloned()
    });
    let handle = row
        .as_ref()
        .and_then(|row| row.get("handle"))
        .and_then(Value::as_str)
        .filter(|handle| !handle.is_empty())
        .map(str::to_owned)
        .or_else(|| pane_id.map(|id| format!("terminal_{}", id)))
        .unwrap_or_else(|| "mcp".to_owned());
    let name = row
        .as_ref()
        .and_then(|row| row.get("agent"))
        .and_then(|agent| agent.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let tab = row
        .as_ref()
        .and_then(|row| row.get("tab_name"))
        .and_then(Value::as_str)
        .filter(|tab| !tab.is_empty())
        .map(str::to_owned);
    Sender {
        address: format!("{}/{}/{}", host, session, handle),
        name,
        tab,
    }
}

/// The command line the receiving machine runs.
pub fn argv(
    route: &Route,
    sender: &Sender,
    args: &Map<String, Value>,
) -> Result<Vec<String>, String> {
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or("`text` is required and was not given.")?;
    let mut argv = Vec::new();
    if let Some(session) = &route.session {
        argv.extend(["-s".to_owned(), session.clone()]);
    }
    argv.extend([
        "action".to_owned(),
        "send-message".to_owned(),
        "--to".to_owned(),
        route.to.clone(),
    ]);
    // no session named: the target is looked for in every session on that machine
    if route.session.is_none() {
        argv.push("--all-sessions".to_owned());
    }
    if let Some(expire_s) = number(args, "expire_s") {
        argv.extend(["--expire-s".to_owned(), expire_s.to_string()]);
    }
    if let Some(wait_s) = number(args, "wait_s") {
        argv.extend(["--wait".to_owned(), wait_s.to_string()]);
    }
    argv.extend(["--from".to_owned(), sender.address.clone()]);
    if let Some(name) = &sender.name {
        argv.extend(["--from-name".to_owned(), name.clone()]);
    }
    if let Some(tab) = &sender.tab {
        argv.extend([FROM_TAB.to_owned(), tab.clone()]);
    }
    if flag(args, "from_person") {
        argv.push(FROM_PERSON.to_owned());
    }
    if flag(args, "receipt") {
        argv.push(RECEIPT.to_owned());
    }
    if let Some(reply_to) = args.get("reply_to").and_then(Value::as_str) {
        argv.extend(["--reply-to".to_owned(), reply_to.to_owned()]);
    }
    argv.extend(["--json".to_owned(), "--".to_owned(), text.to_owned()]);
    Ok(argv)
}

/// The session a `cancel` acts in: the `session` argument, `host/session` or bare. A cancel
/// carries nothing else: a `to`, `text` or `reply_to` with it is two requests in one call.
pub fn cancel_session(args: &Map<String, Value>) -> Result<&str, String> {
    if let Some(other) = ["to", "text", "reply_to"]
        .iter()
        .find(|name| args.contains_key(**name))
    {
        return Err(format!(
            "`cancel` takes back a queued message and sends nothing: pass it without `{}`.",
            other
        ));
    }
    args.get("session")
        .and_then(Value::as_str)
        .filter(|session| !session.is_empty())
        .ok_or_else(|| {
            "`cancel` needs `session`: the host/session from the message's record (its `session`, \
             and `host` for another machine). Ids are counted per receiving session, so the \
             session is never guessed."
                .to_owned()
        })
}

/// The command line that cancels message `id` in `session`, on the machine that holds it.
pub fn cancel_argv(id: &str, session: &str) -> Vec<String> {
    ["-s", session, "action", "message-cancel", id, "--json"]
        .iter()
        .map(|word| word.to_string())
        .collect()
}

/// The flag that names the sender's tab. A receiving build from before it refuses the flag; the
/// message is then sent again without it, and the envelope there names no tab.
pub const FROM_TAB: &str = "--from-tab";

/// The flag that says the text relays the person's own words. A receiving build from before it
/// refuses the flag; the message is then sent again without it, and the envelope there says it is
/// not from the person.
pub const FROM_PERSON: &str = "--from-person";

/// The flag that asks for a receipt when a held message is delivered. A receiving build from
/// before it refuses the flag; the message is then sent again without it, and no receipt comes.
pub const RECEIPT: &str = "--receipt";

/// The flags a receiving build may not know yet, each with whether it takes a value. clap names
/// one unknown flag per refusal, so a build that knows none of them refuses once for each.
pub const NEWER_FLAGS: &[(&str, bool)] =
    &[(FROM_TAB, true), (FROM_PERSON, false), (RECEIPT, false)];

/// The command line without the one flag of [`NEWER_FLAGS`] the receiving build refused, when it
/// refused that flag and nothing else. `None` when the refusal was about something else, or the
/// line has no such flag.
pub fn without_refused_flag(argv: &[String], stderr: &str) -> Option<Vec<String>> {
    // clap names the word it refused first, `unexpected argument '--x' found` (clap 4) or
    // `Found argument '--x' which wasn't expected` (clap 3); a tip after it may name another flag
    let refused = ["unexpected argument '", "Found argument '"]
        .iter()
        .find_map(|lead| {
            let rest = &stderr[stderr.find(lead)? + lead.len()..];
            Some(&rest[..rest.find('\'')?])
        })?;
    let (flag, takes_value) = NEWER_FLAGS.iter().find(|(flag, _)| *flag == refused)?;
    // only a flag before the `--` that ends the options is the flag; after it, it is the text
    let end = argv
        .iter()
        .position(|word| word == "--")
        .unwrap_or(argv.len());
    let at = argv[..end].iter().position(|word| word == flag)?;
    let mut argv = argv.to_vec();
    let width = if *takes_value { 2 } else { 1 };
    argv.drain(at..(at + width).min(end));
    Some(argv)
}

/// A boolean argument: `true`, or the string `"true"`.
fn flag(args: &Map<String, Value>, name: &str) -> bool {
    match args.get(name) {
        Some(Value::Bool(set)) => *set,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn number(args: &Map<String, Value>, name: &str) -> Option<u64> {
    match args.get(name)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Whether the receiving machine's zellij is a build without `send-message`.
///
/// clap names the word it did not know. Such a build gets no fallback to typing the message in:
/// an unguarded paste into a person's half-written prompt is the very failure this tool exists to
/// prevent, so the call is refused and says which machine needs the newer build.
pub fn verb_unknown(stderr: &str) -> bool {
    stderr.contains("send-message")
        && (stderr.contains("unrecognized subcommand")
            || stderr.contains("unexpected argument")
            || stderr.contains("Found argument")
            || stderr.contains("wasn't expected")
            || stderr.contains("invalid subcommand"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> RemoteHosts {
        RemoteHosts::parse(
            "remote_hosts {\n  host \"boxa.example.net\" alias=\"a\"\n  host \"boxb\"\n}\n",
        )
    }

    fn remote(name: &str) -> Target {
        Target::Remote(hosts().find(name).unwrap().clone())
    }

    #[test]
    fn a_host_or_its_alias_at_the_front_of_to_picks_the_machine() {
        let hosts = hosts();
        let r = route("a/develop", None, &hosts, "here").unwrap();
        assert_eq!(r.target, remote("a"));
        assert_eq!((r.session, r.to.as_str()), (None, "develop"));
        let r = route("boxb/work/develop", None, &hosts, "here").unwrap();
        assert_eq!(r.target, remote("boxb"));
        assert_eq!(r.to, "work/develop");
        // this machine by name stays local
        let r = route("here/develop", None, &hosts, "here").unwrap();
        assert_eq!((r.target, r.to.as_str()), (Target::Local, "develop"));
        // a first word that is no host is the receiving CLI's session/target
        let r = route("work/develop", None, &hosts, "here").unwrap();
        assert_eq!((r.target, r.to.as_str()), (Target::Local, "work/develop"));
    }

    #[test]
    fn the_session_argument_routes_as_it_does_for_every_tool() {
        let hosts = hosts();
        let r = route("develop", Some("a/work"), &hosts, "here").unwrap();
        assert_eq!(r.target, remote("a"));
        assert_eq!(r.session.as_deref(), Some("work"));
        let r = route("develop", Some("work"), &hosts, "here").unwrap();
        assert_eq!(
            (r.target, r.session.as_deref()),
            (Target::Local, Some("work"))
        );
        assert!(route("develop", Some("nowhere/work"), &hosts, "here").is_err());
        assert!(route("a/", None, &hosts, "here").is_err());
    }

    #[test]
    fn the_command_line_carries_the_sender_and_searches_every_session_when_none_is_named() {
        let r = route("a/develop", None, &hosts(), "here").unwrap();
        let sender = Sender {
            address: "here/main/brisk-heron".into(),
            name: Some("builder".into()),
            tab: Some("develop".into()),
        };
        let args: Map<String, Value> = serde_json::from_value(json!({
            "to": "a/develop", "text": "--looks like a flag", "expire_s": 600, "wait_s": "20",
            "reply_to": "3"
        }))
        .unwrap();
        assert_eq!(
            argv(&r, &sender, &args).unwrap().join(" "),
            "action send-message --to develop --all-sessions --expire-s 600 --wait 20 \
             --from here/main/brisk-heron --from-name builder --from-tab develop --reply-to 3 \
             --json -- \
             --looks like a flag"
        );
        // the person's own words, relayed
        let args: Map<String, Value> = serde_json::from_value(json!({
            "to": "a/develop", "text": "Ship it.", "from_person": true
        }))
        .unwrap();
        assert_eq!(
            argv(&r, &sender, &args).unwrap().join(" "),
            "action send-message --to develop --all-sessions \
             --from here/main/brisk-heron --from-name builder --from-tab develop --from-person \
             --json -- Ship it."
        );
        let args: Map<String, Value> =
            serde_json::from_value(json!({"text": "hi", "from_person": false})).unwrap();
        assert!(!argv(&r, &sender, &args)
            .unwrap()
            .contains(&FROM_PERSON.to_owned()));
        // a receipt, asked for
        let args: Map<String, Value> =
            serde_json::from_value(json!({"text": "hi", "receipt": true})).unwrap();
        assert!(argv(&r, &sender, &args)
            .unwrap()
            .contains(&RECEIPT.to_owned()));
        let args: Map<String, Value> = serde_json::from_value(json!({"text": "hi"})).unwrap();
        assert!(!argv(&r, &sender, &args)
            .unwrap()
            .contains(&RECEIPT.to_owned()));
        let r = route("develop", Some("work"), &hosts(), "here").unwrap();
        let args: Map<String, Value> = serde_json::from_value(json!({"text": "hi"})).unwrap();
        assert_eq!(
            argv(&r, &sender, &args).unwrap()[..5].join(" "),
            "-s work action send-message --to"
        );
    }

    #[test]
    fn a_cancel_names_its_session_and_carries_nothing_else() {
        let args: Map<String, Value> =
            serde_json::from_value(json!({"cancel": "3", "session": "boxa/work"})).unwrap();
        assert_eq!(cancel_session(&args).unwrap(), "boxa/work");
        assert_eq!(
            cancel_argv("3", "work").join(" "),
            "-s work action message-cancel 3 --json"
        );
        // no session: refused, never this server's own session by default
        let args: Map<String, Value> = serde_json::from_value(json!({"cancel": "3"})).unwrap();
        assert!(cancel_session(&args)
            .unwrap_err()
            .contains("needs `session`"));
        let args: Map<String, Value> =
            serde_json::from_value(json!({"cancel": "3", "session": "work", "text": "hi"}))
                .unwrap();
        assert!(cancel_session(&args)
            .unwrap_err()
            .contains("without `text`"));
    }

    #[test]
    fn the_sender_is_this_servers_own_pane() {
        let panes = r#"[{"id":3,"is_plugin":true,"handle":"plug"},
                        {"id":3,"is_plugin":false,"handle":"brisk-heron","tab_name":"develop","agent":{"kind":"claude","name":"builder"}}]"#;
        assert_eq!(
            sender("here", Some("main"), Some(3), panes),
            Sender {
                address: "here/main/brisk-heron".into(),
                name: Some("builder".into()),
                tab: Some("develop".into()),
            }
        );
        assert_eq!(sender("here", None, None, "[]").address, "here/-/mcp");
        assert_eq!(
            sender("here", Some("main"), Some(9), "[]").address,
            "here/main/terminal_9"
        );
    }

    #[test]
    fn an_older_build_is_told_apart_from_a_miss() {
        assert!(verb_unknown(
            "error: unrecognized subcommand 'send-message'\n\nUsage: zellij action <COMMAND>"
        ));
        assert!(!verb_unknown("No agent answers to 'develop'. The agents:"));
    }

    #[test]
    fn a_build_that_refuses_from_tab_is_asked_again_without_it() {
        let argv: Vec<String> = "action send-message --to develop --from a/b/c --from-tab dev \
                                 --json -- say --from-tab x"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let refused = "error: unexpected argument '--from-tab' found\n\nUsage: zellij action \
                       send-message [OPTIONS] <TEXT>";
        assert_eq!(
            without_refused_flag(&argv, refused).unwrap().join(" "),
            "action send-message --to develop --from a/b/c --json -- say --from-tab x"
        );
        // any other refusal stands
        assert!(without_refused_flag(&argv, "No agent answers to 'develop'.").is_none());
        // and the retry is not refused again: it has no flag to drop
        let again = without_refused_flag(&argv, refused).unwrap();
        assert!(without_refused_flag(&again, refused).is_none());
    }

    #[test]
    fn a_build_that_refuses_from_person_is_asked_again_without_it_and_then_without_the_tab() {
        let argv: Vec<String> = "action send-message --to develop --from a/b/c --from-tab dev \
                                 --from-person --json -- say --from-person"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let refused = "error: unexpected argument '--from-person' found\n\n  tip: a similar \
                       argument exists: '--from-tab'";
        let without_person = without_refused_flag(&argv, refused).unwrap();
        assert_eq!(
            without_person.join(" "),
            "action send-message --to develop --from a/b/c --from-tab dev --json -- say \
             --from-person"
        );
        assert!(without_refused_flag(&without_person, refused).is_none());
        // a build older still refuses the tab first, then the person
        let tab_refused = "error: unexpected argument '--from-tab' found";
        let without_tab = without_refused_flag(&argv, tab_refused).unwrap();
        assert_eq!(
            without_refused_flag(&without_tab, refused)
                .unwrap()
                .join(" "),
            "action send-message --to develop --from a/b/c --json -- say --from-person"
        );
    }
}
