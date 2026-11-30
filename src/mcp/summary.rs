//! `zellij_overview scope=tabs`: one short summary per tab, with a few fields per pane.
//!
//! `list-panes --json` carries about fifty keys a pane, most of them geometry. A caller choosing a
//! tab or an agent wants a dozen: what runs, what state it is in, where it is, and how long ago it
//! drew anything. This view is built here, in the server, by joining `list-panes` and
//! `list-agents` on the pane handle. Nothing on the CLI changes, so a program that polls the CLI
//! pays nothing for it.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Map, Value};

/// The longest a free-text field (a title, a state message, a note, a command) runs, in chars.
pub const TEXT_MAX: usize = 100;

/// The most panes one answer lists. The rest are counted in `omitted_panes`, never silently lost.
pub const PANES_MAX: usize = 120;

/// What `zellij_overview scope=tabs` runs after `list-panes`: the agent list it joins in.
pub struct TabsView {
    pub agents_argv: Vec<String>,
}

/// The repo a directory belongs to: the folder name of its nearest ancestor that holds `.git`.
///
/// A `.git` file counts as well as a directory, so a pane in a worktree reports the worktree's
/// folder. A directory in no repo has no project.
pub fn git_project(cwd: &str) -> Option<String> {
    let start = Path::new(cwd);
    if !start.is_absolute() {
        return None;
    }
    start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .and_then(|root| root.file_name())
        .map(|name| name.to_string_lossy().into_owned())
}

/// The answer as the caller gets it: tabs in order, each with its main pane and its panes.
///
/// `agents` is the `list-agents --json` answer, or `None` when it could not be read: the summary
/// is then built from the pane rows alone. `project_of` names the project of a directory, and is
/// asked once per distinct directory.
pub fn shape(
    panes: &str,
    agents: Option<&str>,
    now_ms: u64,
    project_of: &mut dyn FnMut(&str) -> Option<String>,
) -> Option<String> {
    let rows: Vec<Value> = serde_json::from_str(panes.trim()).ok()?;
    let agent_rows: Option<Vec<Value>> =
        agents.and_then(|agents| serde_json::from_str(agents.trim()).ok());
    let agents_read = agent_rows.is_some();
    let agent_rows = agent_rows.unwrap_or_default();
    let agent_of = |handle: &str| {
        agent_rows
            .iter()
            .find(|agent| agent.get("handle").and_then(Value::as_str) == Some(handle))
    };
    let mut projects: BTreeMap<String, Option<String>> = BTreeMap::new();

    // tab_id, not tab_name: two tabs can share a name
    let mut tabs: Vec<(u64, u64, String, Vec<(Value, Map<String, Value>)>)> = Vec::new();
    let mut listed = 0usize;
    let mut omitted = 0usize;
    for row in &rows {
        let Some(fields) = row.as_object() else {
            continue;
        };
        if fields.get("is_plugin").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if listed >= PANES_MAX {
            omitted += 1;
            continue;
        }
        listed += 1;
        let handle = text(fields, "handle").unwrap_or_default();
        let agent = agent_of(&handle);
        let pane = pane_summary(fields, agent, now_ms, &mut |cwd| {
            projects
                .entry(cwd.to_owned())
                .or_insert_with(|| project_of(cwd))
                .clone()
        });
        let tab_id = fields.get("tab_id").and_then(Value::as_u64).unwrap_or(0);
        let position = fields
            .get("tab_position")
            .and_then(Value::as_u64)
            .unwrap_or(tab_id);
        let name = text(fields, "tab_name").unwrap_or_default();
        let at = match tabs.iter().position(|(id, ..)| *id == tab_id) {
            Some(at) => at,
            None => {
                tabs.push((tab_id, position, name, Vec::new()));
                tabs.len() - 1
            },
        };
        tabs[at].3.push((row.clone(), pane));
    }
    tabs.sort_by_key(|(_, position, ..)| *position);

    let tabs: Vec<Value> = tabs
        .into_iter()
        .map(|(tab_id, _, name, panes)| {
            let mut tab = Map::new();
            tab.insert("tab".to_owned(), json!(name));
            tab.insert("tab_id".to_owned(), json!(tab_id));
            if let Some(main) = main_pane(&panes) {
                for key in ["handle", "cwd", "host", "project"] {
                    if let Some(value) = main.get(key) {
                        let key = if key == "handle" { "main" } else { key };
                        tab.insert(key.to_owned(), value.clone());
                    }
                }
            }
            let panes: Vec<Value> = panes
                .into_iter()
                .map(|(_, pane)| Value::Object(pane))
                .collect();
            tab.insert("panes".to_owned(), Value::Array(panes));
            Value::Object(tab)
        })
        .collect();
    let mut answer = Map::new();
    answer.insert("tabs".to_owned(), Value::Array(tabs));
    if omitted > 0 {
        answer.insert("omitted_panes".to_owned(), json!(omitted));
    }
    if !agents_read {
        // the agent list could not be read; the pane rows still answered
        answer.insert("agents_unread".to_owned(), json!(true));
    }
    serde_json::to_string_pretty(&Value::Object(answer)).ok()
}

/// The pane a tab is about: its one agent pane, or else its first pane by position.
///
/// Not the focused pane, which only a connected client has, and not the largest, which flips when
/// someone switches a stack.
fn main_pane<'a>(panes: &'a [(Value, Map<String, Value>)]) -> Option<&'a Map<String, Value>> {
    let agents: Vec<_> = panes
        .iter()
        .filter(|(_, pane)| pane.contains_key("agent"))
        .collect();
    if let [(_, only)] = agents.as_slice() {
        return Some(only);
    }
    panes
        .iter()
        .min_by_key(|(row, _)| {
            let at = |key: &str| row.get(key).and_then(Value::as_u64).unwrap_or(u64::MAX);
            (at("pane_y"), at("pane_x"))
        })
        .map(|(_, pane)| pane)
}

/// One pane, in about ten short fields. An empty field is left out.
fn pane_summary(
    row: &Map<String, Value>,
    agent: Option<&Value>,
    now_ms: u64,
    project_of: &mut dyn FnMut(&str) -> Option<String>,
) -> Map<String, Value> {
    let agent = agent.and_then(Value::as_object);
    let pane_agent = row.get("agent").and_then(Value::as_object);
    let mut out = Map::new();
    let put = |out: &mut Map<String, Value>, key: &str, value: Option<String>| {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            out.insert(key.to_owned(), json!(clip(&value, TEXT_MAX)));
        }
    };
    put(&mut out, "handle", text(row, "handle"));
    let kind = agent
        .and_then(|agent| text(agent, "kind"))
        .or_else(|| pane_agent.and_then(|agent| text(agent, "kind")));
    put(&mut out, "runs", kind.clone().or_else(|| running(row)));
    if kind.is_some() {
        let name = agent
            .and_then(|agent| text(agent, "name"))
            .or_else(|| pane_agent.and_then(|agent| text(agent, "name")));
        // `agent` marks an agent pane even when the agent has no name yet
        let name = name.map_or_else(String::new, |name| clip(&name, TEXT_MAX));
        out.insert("agent".to_owned(), json!(name));
    }
    // the agent list is the agent's own report; the pane row carries the same keys, and answers
    // for a pane the agent list does not know
    let either = |key: &str| {
        agent
            .and_then(|agent| text(agent, key))
            .or_else(|| text(row, key))
    };
    put(&mut out, "state", either("state"));
    put(&mut out, "state_msg", either("state_msg"));
    // an address is not cut either: a cut address reaches nobody
    if let Some(to) = agent
        .and_then(|agent| text(agent, "message_to"))
        .filter(|to| !to.is_empty())
    {
        out.insert("message_to".to_owned(), json!(to));
    }
    put(&mut out, "title", text(row, "title"));
    put(&mut out, "command_state", text(row, "command_state"));
    let detail = row
        .get("command_state_detail")
        .and_then(|detail| detail.get("cwd"));
    let cwd = detail
        .and_then(|cwd| cwd.get("path"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| text(row, "pane_cwd"));
    let is_local = detail
        .and_then(|cwd| cwd.get("is_local"))
        .and_then(Value::as_bool)
        != Some(false);
    let project = cwd
        .as_deref()
        .filter(|_| is_local)
        .and_then(|cwd| project_of(cwd));
    // a path is not cut: a cut path names a directory that is not there
    if let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty()) {
        out.insert("cwd".to_owned(), json!(cwd));
    }
    put(
        &mut out,
        "host",
        detail
            .and_then(|cwd| cwd.get("host"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    );
    put(&mut out, "project", project);
    let last_output = row
        .get("last_output_at")
        .and_then(Value::as_u64)
        .or_else(|| agent.and_then(|agent| agent.get("last_output_at")?.as_u64()));
    if let Some(at) = last_output {
        out.insert(
            "output_age_s".to_owned(),
            json!(now_ms.saturating_sub(at) / 1000),
        );
    }
    put(&mut out, "note", text(row, "note"));
    out
}

/// What a pane without an agent runs: the command a shell is running, or the pane's own command
/// with the directory taken off its program.
fn running(row: &Map<String, Value>) -> Option<String> {
    let started = row
        .get("command_state_detail")
        .and_then(|detail| detail.get("running"))
        .and_then(|running| running.get("command"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let command = started
        .or_else(|| text(row, "terminal_command"))
        .or_else(|| text(row, "pane_command"))?;
    let mut words = command.split_whitespace();
    let program = words.next()?;
    let program = program.rsplit('/').next().unwrap_or(program);
    Some(
        std::iter::once(program)
            .chain(words)
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn text(fields: &Map<String, Value>, key: &str) -> Option<String> {
    fields.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Whitespace folded to single spaces, and cut to `max` chars with an ellipsis.
fn clip(value: &str, max: usize) -> String {
    let folded = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.chars().count() <= max {
        return folded;
    }
    let mut cut: String = folded.chars().take(max - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW_MS: u64 = 1_800_000_000_000;

    fn projects(cwd: &str) -> Option<String> {
        if cwd.starts_with("/srv/work/handbook") {
            Some("handbook".to_owned())
        } else {
            None
        }
    }

    fn shaped(panes: Value, agents: Option<Value>) -> Value {
        let agents = agents.map(|agents| agents.to_string());
        let said =
            shape(&panes.to_string(), agents.as_deref(), NOW_MS, &mut projects).expect("a summary");
        serde_json::from_str(&said).expect("json")
    }

    fn pane(handle: &str, tab_id: u64, tab: &str, y: u64, cwd: &str) -> Value {
        json!({
            "id": 1, "handle": handle, "tab_id": tab_id, "tab_name": tab,
            "tab_position": tab_id, "is_plugin": false, "pane_x": 0, "pane_y": y,
            "pane_rows": 20, "pane_columns": 80, "title": format!("{} title", handle),
            "pane_command": "/usr/bin/zsh", "pane_cwd": cwd, "note": "",
            "command_state": "prompt", "last_output_at": NOW_MS - 7_000,
            "command_state_detail": {"cwd": {"path": cwd, "host": "boxa", "is_local": true}},
        })
    }

    #[test]
    fn a_tab_names_its_project_its_agent_and_the_fields_of_each_pane() {
        let mut agent_pane = pane("sunny-otter", 1, "docs", 0, "/srv/work/handbook/guides");
        agent_pane["agent"] = json!({"kind": "claude", "name": "docs-a", "agent_id": "x"});
        agent_pane["pane_command"] = json!("claude --resume");
        agent_pane["note"] = json!("reviewing the style guide");
        agent_pane.as_object_mut().unwrap().remove("command_state");
        let shell = pane("quiet-heron", 1, "docs", 30, "/srv/work/handbook");
        let agents = json!([{
            "handle": "sunny-otter", "kind": "claude", "name": "docs-a", "state": "working",
            "state_msg": "Editing chapter 3", "message_to": "docs-a",
        }]);
        let said = shaped(json!([shell, agent_pane]), Some(agents));
        println!("{}", serde_json::to_string_pretty(&said).unwrap());
        let tab = &said["tabs"][0];
        assert_eq!(tab["tab"], "docs");
        // the one agent pane is the main pane, though the shell sits above it in the row order
        assert_eq!(tab["main"], "sunny-otter");
        assert_eq!(tab["project"], "handbook");
        assert_eq!(tab["cwd"], "/srv/work/handbook/guides");
        assert_eq!(tab["host"], "boxa");
        let agent = &tab["panes"][1];
        assert_eq!(agent["handle"], "sunny-otter");
        assert_eq!(agent["runs"], "claude");
        assert_eq!(agent["agent"], "docs-a");
        assert_eq!(agent["state"], "working");
        assert_eq!(agent["state_msg"], "Editing chapter 3");
        assert_eq!(agent["message_to"], "docs-a");
        assert_eq!(agent["title"], "sunny-otter title");
        assert_eq!(agent["project"], "handbook");
        assert_eq!(agent["output_age_s"], 7);
        assert_eq!(agent["note"], "reviewing the style guide");
        assert!(agent.get("command_state").is_none());
        let shell = &tab["panes"][0];
        assert_eq!(shell["runs"], "zsh");
        assert_eq!(shell["command_state"], "prompt");
        assert!(shell.get("agent").is_none());
        assert!(shell.get("note").is_none(), "an empty note is left out");
    }

    #[test]
    fn a_pane_in_no_repo_has_no_project_and_a_pane_with_no_agent_has_no_state() {
        let mut runner = pane("brisk-finch", 2, "build", 0, "/var/scratch");
        runner["command_state"] = json!("running");
        runner["command_state_detail"]["running"] = json!({"command": "make  -j4  all"});
        let said = shaped(json!([runner]), Some(json!([])));
        let tab = &said["tabs"][0];
        assert_eq!(tab["main"], "brisk-finch");
        assert!(tab.get("project").is_none());
        let pane = &tab["panes"][0];
        assert!(pane.get("project").is_none());
        assert_eq!(pane["runs"], "make -j4 all");
        assert_eq!(pane["command_state"], "running");
        for key in ["agent", "state", "state_msg", "message_to"] {
            assert!(pane.get(key).is_none(), "{} on a pane with no agent", key);
        }
        assert!(said.get("agents_unread").is_none());
    }

    #[test]
    fn the_main_pane_is_the_first_by_position_when_a_tab_has_no_single_agent() {
        let lower = pane("lower-wren", 3, "two", 12, "/srv/a");
        let upper = pane("upper-wren", 3, "two", 0, "/srv/b");
        let said = shaped(json!([lower, upper]), None);
        assert_eq!(said["tabs"][0]["main"], "upper-wren");
        // with no agent list the pane rows still answer, and the answer says so
        assert_eq!(said["agents_unread"], true);
    }

    #[test]
    fn plugin_panes_are_left_out_and_tabs_keep_their_order() {
        let mut bar = pane("bar-plugin", 1, "first", 0, "/srv/a");
        bar["is_plugin"] = json!(true);
        let second = pane("second-pane", 2, "second", 0, "/srv/b");
        let first = pane("first-pane", 1, "first", 1, "/srv/a");
        let said = shaped(json!([second, bar, first]), Some(json!([])));
        let tabs = said["tabs"].as_array().unwrap();
        assert_eq!(tabs[0]["tab"], "first");
        assert_eq!(tabs[0]["panes"].as_array().unwrap().len(), 1);
        assert_eq!(tabs[1]["tab"], "second");
    }

    #[test]
    fn a_remote_cwd_is_not_looked_up_as_a_local_project() {
        let mut far = pane("far-otter", 1, "docs", 0, "/srv/work/handbook");
        far["command_state_detail"]["cwd"]["is_local"] = json!(false);
        let said = shaped(json!([far]), None);
        assert!(said["tabs"][0]["panes"][0].get("project").is_none());
    }

    #[test]
    fn the_answer_stays_bounded_however_many_panes_and_however_long_their_text() {
        let long = "word ".repeat(2_000);
        let panes: Vec<Value> = (0..500)
            .map(|n| {
                let mut row = pane(&format!("pane-{}", n), n / 10, "tab", n % 10, "/srv/x");
                row["title"] = json!(long);
                row["note"] = json!(long);
                row["state_msg"] = json!(long);
                row
            })
            .collect();
        let said = shape(&json!(panes).to_string(), None, NOW_MS, &mut projects).unwrap();
        let value: Value = serde_json::from_str(&said).unwrap();
        let listed: usize = value["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tab| tab["panes"].as_array().unwrap().len())
            .sum();
        assert_eq!(listed, PANES_MAX);
        assert_eq!(value["omitted_panes"], 500 - PANES_MAX);
        // each pane costs under 1 KB whatever its rows held
        assert!(said.len() < PANES_MAX * 1_024, "{} bytes", said.len());
        let title = value["tabs"][0]["panes"][0]["title"].as_str().unwrap();
        assert_eq!(title.chars().count(), TEXT_MAX);
    }

    #[test]
    fn a_project_is_the_folder_holding_the_nearest_git() {
        let root = tempfile::tempdir().expect("a temp dir");
        let repo = root.path().join("handbook");
        let deep = repo.join("guides").join("style");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();
        assert_eq!(
            git_project(&deep.to_string_lossy()).as_deref(),
            Some("handbook")
        );
        // a worktree's `.git` is a file, and the worktree is its own project
        let tree = root.path().join("handbook-wt");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join(".git"), "gitdir: elsewhere\n").unwrap();
        assert_eq!(
            git_project(&tree.to_string_lossy()).as_deref(),
            Some("handbook-wt")
        );
        assert_eq!(git_project("relative/path"), None);
    }
}
