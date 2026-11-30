//! A bare word looked for on every host: "the handbook agent", wherever it runs.
//!
//! `zellij_message_agent` with no host and no session, and `send-message --all-sessions` with a
//! one-word target, ask every host that `remote_hosts` lists - this one included, and none that
//! `search_exclude` names - which agent the word reaches there (`action find-agent --json`). Each
//! host gets [`SEARCH_BUDGET`]; one that does not answer in time, or runs a build without
//! `find-agent`, is skipped, and the answer says so. The best tier wins: a handle, then a name or
//! tab, then a project, then a tab whose agent waits to be resumed, then a tab a default harness
//! would start in. Several hosts at that tier are a pick, and the others are named with the
//! address that reaches each one (`to=<host>/<handle>`). The message then goes to the pick by its
//! handle, so the host that receives it resolves nothing again.
//!
//! A command another machine asked for never searches in its turn: every remote line sets
//! [`HOP_ENV`], and so does every command this server runs locally.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use zellij_client::cli_client::FindAgentAnswer;

use super::invoke;
use super::remote::{RemoteHosts, Target};

/// Set in the environment of a command another process ran on purpose: it searches only its own
/// machine. An older build ignores it, and never searched further anyway.
pub const HOP_ENV: &str = "ZELLIJ_FLEET_HOP";

/// How long one host has to answer.
pub const SEARCH_BUDGET: Duration = Duration::from_secs(2);

/// The capability a host's build must list for its answer to be asked for.
pub const CAPABILITY: &str = "agent-project-search";

/// Whether this process was run by another one that already searched.
pub fn is_hop() -> bool {
    std::env::var_os(HOP_ENV).is_some_and(|value| !value.is_empty())
}

/// Whether `to` is one bare word: no host, no session.
pub fn is_bare_word(to: &str) -> bool {
    !to.is_empty() && !to.contains('/')
}

/// The command line each host runs.
pub fn find_argv(word: &str) -> Vec<String> {
    ["action", "find-agent", word, "--json"]
        .iter()
        .map(|w| (*w).to_owned())
        .collect()
}

/// The command line that asks a host what its build can do.
pub fn probe_argv() -> Vec<String> {
    ["setup", "--check", "--json"]
        .iter()
        .map(|w| (*w).to_owned())
        .collect()
}

/// What one host said.
#[derive(Debug, Clone)]
pub enum HostAnswer {
    Found(FindAgentAnswer),
    /// The host was not asked, or did not answer: the line says why.
    Skipped(String),
}

/// What hosts' builds can do, learned once per host for the life of an MCP server. Only a
/// definite answer is kept: a host that did not answer is asked again next time.
#[derive(Clone, Debug, Default)]
pub struct HostCapabilities {
    searchable: Arc<Mutex<HashMap<String, bool>>>,
}

impl HostCapabilities {
    pub fn known(&self, host: &str) -> Option<bool> {
        self.searchable.lock().ok()?.get(host).copied()
    }

    pub fn learn(&self, host: &str, searchable: bool) {
        if let Ok(mut known) = self.searchable.lock() {
            known.insert(host.to_owned(), searchable);
        }
    }
}

/// Whether a `setup --check --json` answer lists [`CAPABILITY`]; `None` when it is not one.
pub fn lists_capability(stdout: &str) -> Option<bool> {
    let document: Value = serde_json::from_str(stdout.trim()).ok()?;
    let listed = document.get("capabilities")?.as_array()?;
    Some(listed.iter().any(|name| name.as_str() == Some(CAPABILITY)))
}

/// Whether a refusal says the build has no `find-agent`.
pub fn verb_unknown(stderr: &str) -> bool {
    stderr.contains("find-agent")
        && (stderr.contains("unrecognized subcommand")
            || stderr.contains("unexpected argument")
            || stderr.contains("Found argument")
            || stderr.contains("wasn't expected")
            || stderr.contains("invalid subcommand"))
}

/// Ask one host, within [`SEARCH_BUDGET`]. With `capabilities`, a host whose build is known not
/// to search is skipped without ssh, and a host not yet known is probed beside the question.
pub async fn ask(
    name: &str,
    target: &Target,
    word: &str,
    capabilities: Option<&HostCapabilities>,
) -> HostAnswer {
    let older = || {
        HostAnswer::Skipped(format!(
            "{} runs an older zellij without find-agent; skipped",
            name
        ))
    };
    if target.is_remote() {
        if let Some(false) = capabilities.and_then(|known| known.known(name)) {
            return older();
        }
    }
    let probe = async {
        match capabilities {
            Some(known) if target.is_remote() && known.known(name).is_none() => {
                if let Ok(Ok(said)) =
                    tokio::time::timeout(SEARCH_BUDGET, invoke::run_on(target, &probe_argv())).await
                {
                    if let Some(listed) = lists_capability(&said.stdout) {
                        known.learn(name, listed);
                    }
                }
            },
            _ => {},
        }
    };
    let argv = find_argv(word);
    let question = tokio::time::timeout(SEARCH_BUDGET, invoke::run_on(target, &argv));
    let ((), said) = tokio::join!(probe, question);
    let said = match said {
        Err(_) => {
            return HostAnswer::Skipped(format!(
                "{} did not answer within {} s; skipped",
                name,
                SEARCH_BUDGET.as_secs()
            ))
        },
        Ok(Err(message)) => return HostAnswer::Skipped(format!("{}: {}; skipped", name, message)),
        Ok(Ok(said)) => said,
    };
    if said.is_error() {
        if verb_unknown(&said.stderr) {
            if let Some(known) = capabilities {
                known.learn(name, false);
            }
            return older();
        }
        let line = said
            .stderr
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("no answer")
            .trim()
            .to_owned();
        return HostAnswer::Skipped(format!("{}: {}; skipped", name, line));
    }
    match serde_json::from_str::<FindAgentAnswer>(said.stdout.trim()) {
        Ok(answer) => HostAnswer::Found(answer),
        Err(_) => HostAnswer::Skipped(format!(
            "{} gave an answer this build cannot read; skipped",
            name
        )),
    }
}

/// Ask every target at once; the answers come back in target order.
pub async fn ask_all(
    targets: Vec<(String, Target)>,
    word: &str,
    capabilities: Option<&HostCapabilities>,
) -> Vec<(String, Target, HostAnswer)> {
    let mut asking = tokio::task::JoinSet::new();
    for (index, (name, target)) in targets.into_iter().enumerate() {
        let word = word.to_owned();
        let capabilities = capabilities.cloned();
        asking.spawn(async move {
            let answer = ask(&name, &target, &word, capabilities.as_ref()).await;
            (index, name, target, answer)
        });
    }
    let mut answers = Vec::new();
    while let Some(joined) = asking.join_next().await {
        if let Ok(answer) = joined {
            answers.push(answer);
        }
    }
    answers.sort_by_key(|(index, ..)| *index);
    answers
        .into_iter()
        .map(|(_, name, target, answer)| (name, target, answer))
        .collect()
}

/// The hosts a bare word is looked for on besides this one, as (name, target).
pub fn remote_targets(hosts: &RemoteHosts, local: &str) -> Vec<(String, Target)> {
    hosts
        .searchable(local)
        .into_iter()
        .map(|host| (host.name.clone(), Target::Remote(host.clone())))
        .collect()
}

/// Where a bare word goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Send to `to` on this host. `to` is `session/handle` for an agent, and `session/word` for a
    /// tab a default harness starts in.
    Send {
        host: String,
        to: String,
        /// What was picked, on one line.
        picked: String,
        /// The others at the same tier, each as `to=<host>/<handle>  <line>`.
        others: Vec<String>,
    },
    /// Refused, with the reason: several agents answer to a name, or the agent waits to be
    /// resumed.
    Refuse(String),
    /// Nothing anywhere. The local send then refuses with its own candidates; these lines say
    /// what the other hosts had.
    Nothing(Vec<String>),
}

/// A host's use of the project its answer names: 0 without a record.
fn score(answer: &FindAgentAnswer) -> f64 {
    answer.usage.as_ref().map_or(0.0, |usage| usage.score)
}

/// How a host's use reads in a line: `  (used 3.2, last 2h ago)`.
fn used(answer: &FindAgentAnswer) -> String {
    match &answer.usage {
        Some(usage) => format!("  (used {:.1}, last {} ago)", usage.score, age(usage.age_s)),
        None => String::new(),
    }
}

fn age(seconds: u64) -> String {
    match seconds {
        s if s < 120 => format!("{}s", s),
        s if s < 2 * 3600 => format!("{}m", s / 60),
        s if s < 2 * 86400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

fn rank(tier: &str) -> Option<u8> {
    match tier {
        "handle" | "not_agent" => Some(0),
        "name" | "several" => Some(1),
        "project" => Some(2),
        "pending" => Some(3),
        "place" => Some(4),
        _ => None,
    }
}

/// The pick among `answers`. `local` is this host's name in them. Hosts at one tier are ordered
/// by how much each has used the project lately (its `usage`, decayed on its own clock), the most
/// first. A host with no record, or a build that reports none, scores 0. Equal scores keep this
/// host first, then the order of `answers`.
pub fn decide(answers: &[(String, Target, HostAnswer)], local: &str) -> Decision {
    let found: Vec<(&String, &FindAgentAnswer)> = answers
        .iter()
        .filter_map(|(name, _, answer)| match answer {
            HostAnswer::Found(found) => Some((name, found)),
            HostAnswer::Skipped(_) => None,
        })
        .collect();
    let Some(best) = found.iter().filter_map(|(_, a)| rank(&a.tier)).min() else {
        let lines = found
            .iter()
            .filter_map(|(name, answer)| {
                answer.folder.as_ref().map(|folder| {
                    format!("{}: no tab works in it, and its folder is {}", name, folder)
                })
            })
            .collect();
        return Decision::Nothing(lines);
    };
    let mut at_best: Vec<(&String, &FindAgentAnswer)> = found
        .into_iter()
        .filter(|(_, answer)| rank(&answer.tier) == Some(best))
        .collect();
    // a clean name match on one host beats a host where the name is ambiguous; those are named
    let mut ambiguous: Vec<String> = Vec::new();
    if best == 1 && at_best.iter().any(|(_, answer)| answer.tier == "name") {
        for (name, answer) in at_best.iter().filter(|(_, a)| a.tier == "several") {
            ambiguous.extend(
                answer
                    .lines
                    .iter()
                    .map(|line| format!("to={}/<handle>  {}/{}", name, name, line)),
            );
        }
        at_best.retain(|(_, answer)| answer.tier != "several");
    }
    if best == 1 && at_best.iter().any(|(_, answer)| answer.tier == "several") {
        let lines: Vec<String> = at_best
            .iter()
            .flat_map(|(name, answer)| {
                let rows: Vec<String> = if answer.agents.is_empty() {
                    answer.lines.clone()
                } else {
                    answer
                        .agents
                        .iter()
                        .map(|agent| agent.line.clone())
                        .collect()
                };
                rows.into_iter()
                    .map(move |row| format!("  {}/{}", name, row))
            })
            .collect();
        return Decision::Refuse(format!(
            "'{}' names {} agents; pass host/handle:\n{}",
            at_best[0].1.word,
            lines.len(),
            lines.join("\n")
        ));
    }
    // more use first; a tie keeps this host first, then the order the hosts were listed in
    let position = |name: &str| {
        answers
            .iter()
            .position(|(n, ..)| n == name)
            .unwrap_or(usize::MAX)
    };
    at_best.sort_by(|(a, x), (b, y)| {
        let (sa, sb) = (score(x), score(y));
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| (a.as_str() != local).cmp(&(b.as_str() != local)))
            .then_with(|| position(a).cmp(&position(b)))
    });
    let (host, pick) = at_best[0];
    if pick.tier == "pending" {
        let pane = pick.pane.as_ref();
        return Decision::Refuse(format!(
            "{}/{}/{} holds the agent for '{}', waiting to be resumed: `{}` is typed at its \
             prompt and has not run. Nothing was sent, and no second agent was started. Press \
             Enter there (zellij_write_input session={}/{} pane={} submit=true) to resume it, \
             then send again.",
            host,
            pane.map_or("", |p| p.session.as_str()),
            pane.map_or("", |p| p.name.as_str()),
            pick.word,
            pane.and_then(|p| p.prefill.as_deref()).unwrap_or_default(),
            host,
            pane.map_or("", |p| p.session.as_str()),
            pane.map_or("", |p| p.name.as_str()),
        ));
    }
    let address = |name: &str, answer: &FindAgentAnswer| -> Option<(String, String)> {
        match answer.agents.first() {
            Some(agent) => Some((
                format!("{}/{}", name, agent.handle),
                format!("{}/{}", agent.session, agent.handle),
            )),
            None => answer.pane.as_ref().map(|pane| {
                (
                    format!("{}/{}/{}", name, pane.session, answer.word),
                    format!("{}/{}", pane.session, answer.word),
                )
            }),
        }
    };
    let Some((picked, to)) = address(host, pick) else {
        return Decision::Nothing(Vec::new());
    };
    let picked_line = match (pick.agents.first(), &pick.pane) {
        (Some(agent), _) if at_best.len() > 1 => {
            format!("{}/{}{}", host, agent.line, used(pick))
        },
        (Some(agent), _) => format!("{}/{}", host, agent.line),
        (None, Some(pane)) => format!(
            "{} (tab {} in session {}, where a default harness starts)",
            picked, pane.name, pane.session
        ),
        (None, None) => picked.clone(),
    };
    let mut others: Vec<String> = pick
        .agents
        .iter()
        .skip(1)
        .map(|agent| format!("to={}/{}  {}/{}", host, agent.handle, host, agent.line))
        .collect();
    for (name, answer) in at_best.iter().skip(1) {
        if let Some((address, _)) = address(name, answer) {
            let line = answer
                .agents
                .first()
                .map(|agent| format!("{}/{}", name, agent.line))
                .unwrap_or_else(|| address.clone());
            others.push(format!("to={}  {}{}", address, line, used(answer)));
        }
    }
    others.extend(ambiguous);
    Decision::Send {
        host: host.clone(),
        to,
        picked: picked_line,
        others,
    }
}

/// The skipped hosts' lines.
pub fn skipped(answers: &[(String, Target, HostAnswer)]) -> Vec<String> {
    answers
        .iter()
        .filter_map(|(_, _, answer)| match answer {
            HostAnswer::Skipped(line) => Some(line.clone()),
            HostAnswer::Found(_) => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use zellij_client::cli_client::{FoundAgent, FoundPane};

    fn agent(session: &str, handle: &str) -> FoundAgent {
        FoundAgent {
            session: session.into(),
            handle: handle.into(),
            terminal_id: 1,
            line: format!(
                "{}/{}  tab=docs  kind=claude  project=handbook",
                session, handle
            ),
        }
    }

    fn found(tier: &str, agents: Vec<FoundAgent>) -> HostAnswer {
        HostAnswer::Found(FindAgentAnswer {
            word: "handbook".into(),
            tier: tier.into(),
            agents,
            project: Some("handbook".into()),
            ..Default::default()
        })
    }

    fn host(name: &str, answer: HostAnswer) -> (String, Target, HostAnswer) {
        let target = if name == "boxa" {
            Target::Local
        } else {
            Target::Remote(
                RemoteHosts::parse(&format!("remote_hosts {{\n host \"{}\"\n}}\n", name)).hosts[0]
                    .clone(),
            )
        };
        (name.to_owned(), target, answer)
    }

    #[test]
    fn the_best_tier_wins_whichever_host_has_it() {
        let answers = vec![
            host("boxa", found("project", vec![agent("work", "sunny-otter")])),
            host("boxb", found("name", vec![agent("main", "brisk-heron")])),
        ];
        match decide(&answers, "boxa") {
            Decision::Send {
                host, to, others, ..
            } => {
                assert_eq!((host.as_str(), to.as_str()), ("boxb", "main/brisk-heron"));
                assert!(others.is_empty(), "a lower tier is not a runner-up");
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn several_hosts_at_one_tier_are_a_pick_that_names_the_others_by_handle() {
        let answers = vec![
            host("boxa", found("project", vec![agent("work", "sunny-otter")])),
            host(
                "boxb",
                found(
                    "project",
                    vec![agent("main", "brisk-heron"), agent("main", "calm-lynx")],
                ),
            ),
        ];
        // no use recorded: this host first
        match decide(&answers, "boxa") {
            Decision::Send {
                host, to, others, ..
            } => {
                assert_eq!((host.as_str(), to.as_str()), ("boxa", "work/sunny-otter"));
                assert_eq!(others.len(), 1);
                assert!(
                    others[0].starts_with("to=boxb/brisk-heron  "),
                    "{:?}",
                    others
                );
            },
            other => panic!("{other:?}"),
        }
        // more use on boxb: boxb, and its second agent and this host are the others
        let with_use = |answer: &HostAnswer, score: f64| match answer {
            HostAnswer::Found(found) => HostAnswer::Found(FindAgentAnswer {
                usage: Some(zellij_utils::project_usage::Usage { score, age_s: 7200 }),
                ..found.clone()
            }),
            other => other.clone(),
        };
        let answers = vec![
            host("boxa", with_use(&answers[0].2, 1.0)),
            host("boxb", with_use(&answers[1].2, 3.0)),
        ];
        match decide(&answers, "boxa") {
            Decision::Send {
                host,
                to,
                others,
                picked,
            } => {
                assert_eq!((host.as_str(), to.as_str()), ("boxb", "main/brisk-heron"));
                assert!(picked.starts_with("boxb/main/brisk-heron"), "{}", picked);
                assert!(picked.ends_with("(used 3.0, last 2h ago)"), "{}", picked);
                assert_eq!(
                    others
                        .iter()
                        .map(|o| o.split("  ").next().unwrap())
                        .collect::<Vec<_>>(),
                    vec!["to=boxb/calm-lynx", "to=boxa/sunny-otter"]
                );
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_name_several_agents_answer_to_loses_to_a_clean_match_or_is_refused() {
        let mut several = FindAgentAnswer {
            word: "docs".into(),
            tier: "several".into(),
            ..Default::default()
        };
        several.lines = vec!["work/a  tab=docs".into(), "work/b  tab=docs".into()];
        // a clean match elsewhere wins, and the ambiguous host's candidates are named
        let answers = vec![
            host("boxa", HostAnswer::Found(several.clone())),
            host("boxb", found("name", vec![agent("main", "brisk-heron")])),
        ];
        match decide(&answers, "boxa") {
            Decision::Send { host, others, .. } => {
                assert_eq!(host, "boxb");
                assert!(
                    others.iter().any(|o| o.contains("boxa/work/a")),
                    "{:?}",
                    others
                );
            },
            other => panic!("{other:?}"),
        }
        // only ambiguous hosts: refused, with every candidate
        let answers = vec![
            host("boxa", HostAnswer::Found(several.clone())),
            host("boxb", HostAnswer::Found(several)),
        ];
        match decide(&answers, "boxa") {
            Decision::Refuse(message) => {
                assert!(message.contains("boxa/work/a"), "{}", message);
                assert!(message.contains("boxb/work/b"), "{}", message);
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_waiting_resume_is_refused_and_a_tab_with_no_agent_is_a_place() {
        let mut pending = FindAgentAnswer {
            word: "handbook".into(),
            tier: "pending".into(),
            ..Default::default()
        };
        pending.pane = Some(FoundPane {
            session: "work".into(),
            name: "quiet-heron".into(),
            prefill: Some("claude --resume 1a".into()),
        });
        let mut place = FindAgentAnswer {
            word: "handbook".into(),
            tier: "place".into(),
            ..Default::default()
        };
        place.pane = Some(FoundPane {
            session: "main".into(),
            name: "docs".into(),
            prefill: None,
        });
        let answers = vec![
            host("boxa", HostAnswer::Found(place.clone())),
            host("boxb", HostAnswer::Found(pending)),
        ];
        match decide(&answers, "boxa") {
            Decision::Refuse(message) => {
                assert!(message.contains("boxb/work/quiet-heron"), "{}", message)
            },
            other => panic!("{other:?}"),
        }
        let answers = vec![host("boxa", HostAnswer::Found(place))];
        match decide(&answers, "boxa") {
            Decision::Send { to, .. } => assert_eq!(to, "main/handbook"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn nothing_anywhere_names_a_folder_and_a_skipped_host_is_said() {
        let mut none = FindAgentAnswer {
            word: "api".into(),
            tier: "none".into(),
            ..Default::default()
        };
        none.folder = Some("/srv/work/api".into());
        let answers = vec![
            host("boxa", found("none", vec![])),
            host("boxb", HostAnswer::Found(none)),
            host(
                "boxc",
                HostAnswer::Skipped("boxc did not answer within 2 s; skipped".into()),
            ),
        ];
        assert_eq!(
            decide(&answers, "boxa"),
            Decision::Nothing(vec![
                "boxb: no tab works in it, and its folder is /srv/work/api".into()
            ])
        );
        assert_eq!(
            skipped(&answers),
            vec!["boxc did not answer within 2 s; skipped"]
        );
    }

    #[test]
    fn an_older_build_and_a_capability_list_are_read() {
        assert!(verb_unknown(
            "error: unrecognized subcommand 'find-agent'\n\nUsage: zellij action <COMMAND>"
        ));
        assert!(!verb_unknown("session 'x': not found"));
        assert_eq!(
            lists_capability(r#"{"capabilities": ["capabilities-json", "agent-project-search"]}"#),
            Some(true)
        );
        assert_eq!(lists_capability(r#"{"capabilities": []}"#), Some(false));
        assert_eq!(lists_capability("not json"), None);
        let known = HostCapabilities::default();
        assert_eq!(known.known("boxb"), None);
        known.learn("boxb", false);
        assert_eq!(known.clone().known("boxb"), Some(false));
    }

    #[test]
    fn only_a_bare_word_is_searched_for() {
        assert!(is_bare_word("handbook"));
        assert!(!is_bare_word("boxa/handbook"));
        assert!(!is_bare_word("work/handbook"));
        assert!(!is_bare_word(""));
    }

    /// The whole path with a stand-in ssh that runs the remote line through `sh`: one host
    /// answers, one runs a build without `find-agent`, and one never answers.
    #[tokio::test]
    async fn each_host_answers_is_skipped_as_older_or_is_skipped_for_time() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let answer = r#"{"word":"handbook","tier":"project","agents":[{"session":"work","handle":"sunny-otter","terminal_id":3,"line":"work/sunny-otter"}],"project":"handbook"}"#;
        let write = |name: &str, body: String| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let up = write(
            "zellij-up",
            format!(
                "#!/bin/sh\n[ \"$ZELLIJ_FLEET_HOP\" = 1 ] || exit 9\ncase \"$*\" in\n  'setup --check --json') printf '%s' '{{\"capabilities\":[\"{}\"]}}';;\n  *) printf '%s' '{}';;\nesac\n",
                CAPABILITY, answer
            ),
        );
        let old = write(
            "zellij-old",
            "#!/bin/sh\necho \"error: unrecognized subcommand 'find-agent'\" >&2\nexit 2\n".into(),
        );
        let slow = write("zellij-slow", "#!/bin/sh\nexec sleep 30\n".into());
        let ssh = write(
            "ssh",
            "#!/bin/sh\nfor last in \"$@\"; do :; done\nexec sh -c \"$last\"\n".into(),
        );
        // the one test that sets the variable; nextest runs it in its own process
        std::env::set_var(super::super::remote::SSH_PROGRAM_ENV, &ssh);
        let remote = |name: &str, bin: &std::path::Path| {
            Target::Remote(super::super::remote::RemoteHost {
                name: name.into(),
                bin: Some(bin.display().to_string()),
                alias: None,
                connect_timeout_s: zellij_utils::remote_timeouts::DEFAULT_CONNECT_TIMEOUT_S,
            })
        };
        let known = HostCapabilities::default();
        let started = std::time::Instant::now();
        let answers = ask_all(
            vec![
                ("boxb".into(), remote("boxb", &up)),
                ("boxc".into(), remote("boxc", &old)),
                ("boxd".into(), remote("boxd", &slow)),
            ],
            "handbook",
            Some(&known),
        )
        .await;
        std::env::remove_var(super::super::remote::SSH_PROGRAM_ENV);
        assert!(started.elapsed() < SEARCH_BUDGET + Duration::from_secs(3));
        match &answers[0].2 {
            HostAnswer::Found(found) => assert_eq!(found.agents[0].handle, "sunny-otter"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(&answers[1].2, HostAnswer::Skipped(l) if l.contains("older zellij")));
        assert!(matches!(&answers[2].2, HostAnswer::Skipped(l) if l.contains("did not answer")));
        assert_eq!(known.known("boxb"), Some(true));
        assert_eq!(known.known("boxc"), Some(false));
        assert_eq!(known.known("boxd"), None, "a timeout is not an answer");
        // known older: skipped without asking
        let again = ask("boxc", &remote("boxc", &slow), "handbook", Some(&known)).await;
        assert!(matches!(again, HostAnswer::Skipped(l) if l.contains("older zellij")));
    }
}
