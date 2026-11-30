//! fork addition: which agent a `send-message` target names.
//!
//! The target is one word a person would use: a pane handle, a tab name, an agent's name, or a
//! project. `session/word` keeps the search to one session. The word is matched in tiers, and a
//! lower tier is tried only when the ones above it match nothing:
//!
//! 1. a pane handle or pane id, which names one pane outright;
//! 2. an agent's name or a tab's name;
//! 3. a project: an agent whose pane is in it, or an agent in a tab whose main pane is in it.
//!
//! So a word that names one agent by its tab never turns ambiguous because another agent works in
//! a project of the same name. At tiers 1 and 2, exactly one agent must answer; none or several is
//! a miss that lists the candidates, so a caller never reaches the wrong agent by a guess. At tier
//! 3 several agents can answer, all of them in the project the caller named: the first is the
//! pick, and the rest are named so the caller can choose another by its handle.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::Path;

use zellij_utils::data::{AgentListEntry, PaneListEntry};
use zellij_utils::project::{self, PanePlace};

/// A live pane in a session, as the search sees it.
pub struct Candidate<'a> {
    pub session: &'a str,
    pub pane: &'a PaneListEntry,
    /// The agent row, when the pane runs one.
    pub agent: Option<&'a AgentListEntry>,
    /// The project of the pane's directory (`zellij_utils::project::pane_dir`), found by the
    /// caller.
    pub project: Option<String>,
}

/// An agent a project word reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMatch {
    pub session: String,
    pub terminal_id: u32,
    pub handle: String,
    /// The candidate on one line, as a miss lists it.
    pub line: String,
}

/// What a target resolved to.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolved {
    /// One agent, by handle, name or tab: its session and terminal id.
    One { session: String, terminal_id: u32 },
    /// The agents working in the project the word names, the pick first.
    Project {
        project: String,
        matches: Vec<ProjectMatch>,
    },
    /// The target names a pane that runs no agent.
    NotAgent { session: String, handle: String },
    /// Nothing answers; every agent is a candidate.
    Nothing(Vec<String>),
    /// Several agents answer.
    Several(Vec<String>),
}

/// The agent `target` names among `candidates`, by the tiers above.
///
/// Words compare without case. The caller's own agent (`is_self`) never answers to a name, a tab
/// or a project: "the other agent in my tab" is the one meant. Its handle still names it.
pub fn resolve(target: &str, candidates: &[Candidate]) -> Resolved {
    let (session_filter, word) = split_target(target);
    let in_scope: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| session_filter.map_or(true, |session| c.session == session))
        .collect();
    let pane_id = pane_id_of(word);
    let exact: Vec<&&Candidate> = in_scope
        .iter()
        .filter(|c| {
            !c.pane.pane_info.is_plugin
                && (c.pane.pane_info.handle == word || pane_id == Some(c.pane.pane_info.id))
        })
        .collect();
    if exact.len() == 1 {
        let c = exact[0];
        return match c.agent {
            Some(_) => Resolved::One {
                session: c.session.to_owned(),
                terminal_id: c.pane.pane_info.id,
            },
            None => Resolved::NotAgent {
                session: c.session.to_owned(),
                handle: c.pane.pane_info.handle.clone(),
            },
        };
    }
    let agents: Vec<&&Candidate> = in_scope.iter().filter(|c| c.agent.is_some()).collect();
    if exact.len() > 1 {
        // the same handle or id in several sessions
        let matched: Vec<&&&Candidate> = agents
            .iter()
            .filter(|c| exact.iter().any(|e| std::ptr::eq(**e, ***c)))
            .collect();
        return one_or_several(&matched, &agents);
    }
    let by_name: Vec<&&&Candidate> = agents.iter().filter(|c| answers_to(c, word)).collect();
    if !by_name.is_empty() {
        return one_or_several(&by_name, &agents);
    }
    let by_project = in_project(word, &in_scope);
    if by_project.is_empty() {
        return Resolved::Nothing(agents.iter().map(|c| describe(c)).collect());
    }
    let project = by_project[0]
        .project
        .clone()
        .unwrap_or_else(|| word.to_owned());
    Resolved::Project {
        project,
        matches: by_project
            .iter()
            .map(|c| ProjectMatch {
                session: c.session.to_owned(),
                terminal_id: c.pane.pane_info.id,
                handle: c.pane.pane_info.handle.clone(),
                line: describe(c),
            })
            .collect(),
    }
}

fn one_or_several(matched: &[&&&Candidate], agents: &[&&Candidate]) -> Resolved {
    match matched {
        [one] => Resolved::One {
            session: one.session.to_owned(),
            terminal_id: one.pane.pane_info.id,
        },
        [] => Resolved::Nothing(agents.iter().map(|c| describe(c)).collect()),
        several => Resolved::Several(several.iter().map(|c| describe(c)).collect()),
    }
}

fn split_target(target: &str) -> (Option<&str>, &str) {
    match target.split_once('/') {
        Some((session, word)) if !session.is_empty() && !word.is_empty() => (Some(session), word),
        _ => (None, target),
    }
}

/// The tabs of `in_scope`, each as its terminal panes, keyed by session and tab id.
fn tabs<'c, 'a>(
    in_scope: &[&'c Candidate<'a>],
) -> BTreeMap<(String, usize), Vec<&'c Candidate<'a>>> {
    let mut tabs: BTreeMap<(String, usize), Vec<&Candidate>> = BTreeMap::new();
    for c in in_scope {
        if c.pane.pane_info.is_plugin {
            continue;
        }
        tabs.entry((c.session.to_owned(), c.pane.pane_info.tab_id))
            .or_default()
            .push(c);
    }
    tabs
}

/// A tab's main pane (`zellij_utils::project::main_pane`).
fn main_of<'c, 'a>(tab: &[&'c Candidate<'a>]) -> Option<&'c Candidate<'a>> {
    let places: Vec<PanePlace> = tab
        .iter()
        .map(|c| PanePlace {
            is_agent: c.agent.is_some() || c.pane.agent.is_some(),
            y: c.pane.pane_info.pane_y,
            x: c.pane.pane_info.pane_x,
        })
        .collect();
    project::main_pane(&places).map(|at| tab[at])
}

fn same_project(c: &Candidate, word: &str) -> bool {
    c.project
        .as_deref()
        .is_some_and(|project| project.eq_ignore_ascii_case(word))
}

/// The agents a project word reaches, the pick first.
///
/// An agent counts when its own pane is in the project, or when it is in a tab whose main pane is.
/// The pick is an agent that is its tab's main pane, then the one in the earliest tab: a session's
/// tab order is the person's own, and it does not change from one call to the next.
fn in_project<'c, 'a>(word: &str, in_scope: &[&'c Candidate<'a>]) -> Vec<&'c Candidate<'a>> {
    let mut found: Vec<(bool, &Candidate)> = Vec::new();
    for tab in tabs(in_scope).values() {
        let main = main_of(tab);
        let tab_matches = main.is_some_and(|main| same_project(main, word));
        for c in tab {
            let Some(agent) = c.agent else { continue };
            if agent.is_self || !(tab_matches || same_project(c, word)) {
                continue;
            }
            let is_main = main.is_some_and(|main| std::ptr::eq(main, *c));
            found.push((is_main, c));
        }
    }
    found.sort_by_key(|(is_main, c)| {
        (
            Reverse(*is_main),
            c.session.to_owned(),
            c.pane.tab_position,
            c.pane.pane_info.id,
        )
    });
    found.into_iter().map(|(_, c)| c).collect()
}

/// Where a default harness is started for a target that names no agent.
#[derive(Debug, PartialEq, Eq)]
pub enum HarnessPlace {
    /// Type the harness command into this idle shell.
    TypeInto { session: String, terminal_id: u32 },
    /// Open a pane in this tab, without focus, and start the harness there.
    NewPaneIn {
        session: String,
        tab_id: usize,
        tab_name: String,
    },
    /// The tab's agent is waiting to be resumed in this pane: a second one is not started beside
    /// it.
    ResumePending {
        session: String,
        handle: String,
        prefill: String,
    },
}

/// A shell waiting at a fresh prompt with nothing typed, by its own OSC 133 markers.
///
/// Only the markers count. A shell without them cannot say it is at a prompt, nor whether a person
/// has typed at it, so it never qualifies, and the harness goes into a new pane beside it instead.
pub fn is_idle_shell(candidate: &Candidate) -> bool {
    let pane = candidate.pane;
    candidate.agent.is_none()
        && pane.agent.is_none()
        && !pane.pane_info.is_plugin
        && !pane.pane_info.exited
        && !pane.pane_info.is_held
        && pane.command_state_from_markers() == Some(zellij_utils::data::PaneCommandState::Prompt)
        && !pane.input_since_prompt
        && pane.prefilled_command.is_none()
}

/// Where to start a default harness for `target`, when [`resolve`] found no agent for it.
///
/// The target must name one pane (a handle or a pane id), one tab by name, or else one tab by its
/// main pane's project, and the tab must run no agent, the caller's own included. A tab with a
/// restored agent still waiting at its prompt (a `resurrect_commands "prefill"` resume line) is
/// that agent, not running yet: the answer is [`HarnessPlace::ResumePending`], never a second
/// agent beside it. A named pane that is an idle shell takes the harness. Otherwise the tab takes
/// it in its one idle shell, and in a new pane when it has none or several: a pick between two
/// shells would be a guess. `None` when the target names no tab, several, or a tab that already
/// runs an agent.
pub fn harness_place(target: &str, candidates: &[Candidate]) -> Option<HarnessPlace> {
    let (session_filter, word) = split_target(target);
    let in_scope: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| session_filter.map_or(true, |session| c.session == session))
        .collect();
    let pane_id = pane_id_of(word);
    let named: Vec<&&Candidate> = in_scope
        .iter()
        .filter(|c| {
            !c.pane.pane_info.is_plugin
                && (c.pane.pane_info.handle == word || pane_id == Some(c.pane.pane_info.id))
        })
        .collect();
    let tab_key = |c: &Candidate| (c.session.to_owned(), c.pane.pane_info.tab_id);
    let (session, tab_id) = match named.as_slice() {
        [one] => tab_key(one),
        [] => {
            let mut by_name: Vec<(String, usize)> = in_scope
                .iter()
                .filter(|c| {
                    !c.pane.tab_name.is_empty() && c.pane.tab_name.eq_ignore_ascii_case(word)
                })
                .map(|c| tab_key(c))
                .collect();
            by_name.sort();
            by_name.dedup();
            match by_name.as_slice() {
                [one] => one.clone(),
                [] => {
                    let by_project: Vec<(String, usize)> = tabs(&in_scope)
                        .into_iter()
                        .filter(|(_, tab)| {
                            main_of(tab).is_some_and(|main| same_project(main, word))
                        })
                        .map(|(key, _)| key)
                        .collect();
                    match by_project.as_slice() {
                        [one] => one.clone(),
                        _ => return None,
                    }
                },
                _ => return None,
            }
        },
        _ => return None,
    };
    let tab: Vec<&&Candidate> = in_scope
        .iter()
        .filter(|c| c.session == session && c.pane.pane_info.tab_id == tab_id)
        .collect();
    if tab
        .iter()
        .any(|c| c.agent.is_some() || c.pane.agent.is_some())
    {
        return None;
    }
    if let Some(waiting) = tab
        .iter()
        .find(|c| project::is_agent_prefill(c.pane.prefilled_command.as_deref()))
    {
        return Some(HarnessPlace::ResumePending {
            session,
            handle: waiting.pane.pane_info.handle.clone(),
            prefill: waiting.pane.prefilled_command.clone().unwrap_or_default(),
        });
    }
    let tab_name = tab.first()?.pane.tab_name.clone();
    if let [one] = named.as_slice() {
        if is_idle_shell(one) {
            return Some(HarnessPlace::TypeInto {
                session,
                terminal_id: one.pane.pane_info.id,
            });
        }
    }
    let idle: Vec<&&&Candidate> = tab.iter().filter(|c| is_idle_shell(c)).collect();
    match (named.is_empty(), idle.as_slice()) {
        (true, [one]) => Some(HarnessPlace::TypeInto {
            session,
            terminal_id: one.pane.pane_info.id,
        }),
        _ => Some(HarnessPlace::NewPaneIn {
            session,
            tab_id,
            tab_name,
        }),
    }
}

fn answers_to(candidate: &Candidate, word: &str) -> bool {
    let same = |value: &str| !value.is_empty() && value.eq_ignore_ascii_case(word);
    let Some(agent) = candidate.agent.filter(|agent| !agent.is_self) else {
        return false;
    };
    same(&agent.tab_name) || agent.agent.name.as_deref().is_some_and(same)
}

fn pane_id_of(word: &str) -> Option<u32> {
    word.strip_prefix("terminal_").unwrap_or(word).parse().ok()
}

/// One candidate, on one line: where it is and the words it answers to.
pub fn describe(candidate: &Candidate) -> String {
    let Some(agent) = candidate.agent else {
        return format!("{}/{}", candidate.session, candidate.pane.pane_info.handle);
    };
    let mut line = format!(
        "{}/{}  tab={}  kind={}",
        candidate.session, agent.handle, agent.tab_name, agent.agent.kind
    );
    if let Some(name) = &agent.agent.name {
        line.push_str(&format!("  name={}", name));
    }
    if let Some(project) = &candidate.project {
        line.push_str(&format!("  project={}", project));
    }
    if let Some(dir) = agent.cwd.as_deref().and_then(Path::file_name) {
        line.push_str(&format!("  dir={}", dir.to_string_lossy()));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use zellij_utils::agent_detect::PaneAgent;
    use zellij_utils::data::PaneInfo;

    struct Fixture {
        session: &'static str,
        pane: PaneListEntry,
        agent: Option<AgentListEntry>,
        project: Option<String>,
    }

    fn pane(
        session: &'static str,
        id: u32,
        handle: &str,
        tab: &str,
        agent: Option<(&str, Option<&str>, &str)>,
    ) -> Fixture {
        let pane = PaneListEntry {
            pane_info: PaneInfo {
                id,
                handle: handle.to_owned(),
                // one tab id per tab name, as a session gives each tab its own
                tab_id: tab.bytes().map(usize::from).sum(),
                ..Default::default()
            },
            tab_position: 0,
            tab_name: tab.to_owned(),
            last_agent: None,
            agent: None,
            command_state: None,
            last_command_exit_code: None,
            program_status: None,
            input_since_prompt: false,
            input_since_state: false,
            prefilled_command: None,
            queued_messages: 0,
        };
        // an agent's directory is a repository of the same name
        let project = agent.map(|(_, _, cwd)| {
            Path::new(cwd)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        });
        let agent = agent.map(|(kind, name, cwd)| AgentListEntry {
            is_self: false,
            handle: handle.to_owned(),
            pane_id: id,
            tab_id: 0,
            tab_position: 0,
            tab_name: tab.to_owned(),
            title: String::new(),
            agent: PaneAgent {
                kind: kind.to_owned(),
                name: name.map(str::to_owned),
                agent_id: None,
                source: "command".to_owned(),
                session_source: None,
            },
            command: None,
            cwd: Some(cwd.into()),
            pid: None,
            last_output_at: None,
            program_status: None,
            session: None,
            queued_messages: 0,
        });
        Fixture {
            session,
            pane,
            agent,
            project,
        }
    }

    fn fleet() -> Vec<Fixture> {
        vec![
            pane(
                "work",
                1,
                "sunny-otter",
                "develop",
                Some(("claude", Some("builder"), "/src/app")),
            ),
            pane(
                "work",
                2,
                "brisk-heron",
                "review",
                Some(("codex", None, "/src/develop")),
            ),
            pane("work", 3, "quiet-shell", "develop", None),
            pane(
                "play",
                4,
                "calm-lynx",
                "notes",
                Some(("claude", Some("scribe"), "/src/notes")),
            ),
            pane(
                "play",
                5,
                "sunny-otter",
                "notes",
                Some(("pi", None, "/src/pi")),
            ),
        ]
    }

    fn resolve_in(target: &str, fixtures: &[Fixture]) -> Resolved {
        let candidates: Vec<Candidate> = fixtures
            .iter()
            .map(|f| Candidate {
                session: f.session,
                pane: &f.pane,
                agent: f.agent.as_ref(),
                project: f.project.clone(),
            })
            .collect();
        resolve(target, &candidates)
    }

    fn one(session: &str, terminal_id: u32) -> Resolved {
        Resolved::One {
            session: session.to_owned(),
            terminal_id,
        }
    }

    /// The pick of a project word, and the handles named after it.
    fn picked(resolved: Resolved) -> (String, u32, Vec<String>) {
        match resolved {
            Resolved::Project { matches, .. } => (
                matches[0].session.clone(),
                matches[0].terminal_id,
                matches[1..].iter().map(|m| m.handle.clone()).collect(),
            ),
            other => panic!("not a project pick: {other:?}"),
        }
    }

    #[test]
    fn a_name_a_tab_or_a_project_names_one_agent() {
        let fleet = fleet();
        assert_eq!(resolve_in("builder", &fleet), one("work", 1));
        assert_eq!(resolve_in("BUILDER", &fleet), one("work", 1));
        assert_eq!(resolve_in("review", &fleet), one("work", 2));
        assert_eq!(resolve_in("scribe", &fleet), one("play", 4));
        assert_eq!(
            picked(resolve_in("app", &fleet)),
            ("work".into(), 1, vec![])
        );
        assert_eq!(resolve_in("brisk-heron", &fleet), one("work", 2));
        assert_eq!(resolve_in("terminal_4", &fleet), one("play", 4));
    }

    #[test]
    fn a_tab_name_outranks_a_project_of_the_same_name() {
        // `develop` is sunny-otter's tab and brisk-heron's project: the tab wins, no ambiguity
        assert_eq!(resolve_in("develop", &fleet()), one("work", 1));
        // with no tab of that name, the project answers
        let mut fleet = fleet();
        fleet[0].pane.tab_name = "main".into();
        fleet[0].agent.as_mut().unwrap().tab_name = "main".into();
        let (session, id, others) = picked(resolve_in("develop", &fleet));
        assert_eq!((session.as_str(), id, others.len()), ("work", 2, 0));
        match resolve_in("nobody", &fleet) {
            Resolved::Nothing(lines) => {
                assert!(lines
                    .iter()
                    .any(|l| l.contains("project=develop  dir=develop")))
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_worktree_answers_to_its_repository_and_not_to_its_folder() {
        let mut fleet = fleet();
        // brisk-heron works in a worktree of `api`, in a folder called `api-wt`
        fleet[1].agent.as_mut().unwrap().cwd = Some("/src/api-wt".into());
        fleet[1].project = Some("api".into());
        assert_eq!(picked(resolve_in("api", &fleet)).1, 2);
        assert!(matches!(resolve_in("api-wt", &fleet), Resolved::Nothing(_)));
    }

    #[test]
    fn a_pane_in_no_project_answers_only_to_its_handle_name_and_tab() {
        let mut fleet = fleet();
        fleet[0].pane.tab_name = "main".into();
        fleet[0].agent.as_mut().unwrap().tab_name = "main".into();
        fleet[1].project = None;
        // its folder is called `develop`, and that is not a project
        assert!(matches!(
            resolve_in("develop", &fleet),
            Resolved::Nothing(_)
        ));
        assert_eq!(resolve_in("review", &fleet), one("work", 2));
        assert_eq!(resolve_in("brisk-heron", &fleet), one("work", 2));
    }

    #[test]
    fn several_agents_in_one_project_are_a_pick_and_the_others_are_named() {
        // two tabs work in `handbook`: tab 7 has one agent, tab 8 has two, the lower first
        let mut lone = pane(
            "work",
            11,
            "lone-wren",
            "docs",
            Some(("claude", None, "/w/handbook")),
        );
        lone.pane.tab_position = 3;
        lone.pane.pane_info.tab_id = 7;
        let mut upper = pane(
            "work",
            12,
            "upper-wren",
            "pair",
            Some(("codex", None, "/w/handbook")),
        );
        upper.pane.tab_position = 1;
        upper.pane.pane_info.tab_id = 8;
        let mut lower = pane(
            "work",
            13,
            "lower-wren",
            "pair",
            Some(("pi", None, "/w/other")),
        );
        lower.pane.tab_position = 1;
        lower.pane.pane_info.tab_id = 8;
        lower.pane.pane_info.pane_y = 20;
        let panes = vec![lone, lower, upper];
        let (session, id, others) = picked(resolve_in("handbook", &panes));
        // each tab's main pane comes before an agent that is not one, then tab order decides;
        // lower-wren works elsewhere, but its tab's main pane is in `handbook`
        assert_eq!((session.as_str(), id), ("work", 12));
        assert_eq!(others, vec!["lone-wren", "lower-wren"]);
        // the same answer every time
        assert_eq!(picked(resolve_in("HANDBOOK", &panes)).1, 12);
    }

    #[test]
    fn several_or_none_is_a_miss_with_the_candidates() {
        let fleet = fleet();
        assert!(matches!(resolve_in("notes", &fleet), Resolved::Several(l) if l.len() == 2));
        // one handle in two sessions
        assert!(matches!(resolve_in("sunny-otter", &fleet), Resolved::Several(l) if l.len() == 2));
        match resolve_in("nobody", &fleet) {
            Resolved::Nothing(lines) => assert_eq!(lines.len(), 4, "every agent, no shell"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_session_prefix_narrows_the_search() {
        let fleet = fleet();
        assert_eq!(
            resolve_in("play/notes", &fleet),
            resolve_in("notes", &fleet)
        );
        assert_eq!(resolve_in("work/sunny-otter", &fleet), one("work", 1));
        assert_eq!(resolve_in("play/sunny-otter", &fleet), one("play", 5));
        assert!(matches!(
            resolve_in("play/builder", &fleet),
            Resolved::Nothing(_)
        ));
    }

    #[test]
    fn the_caller_never_answers_to_a_word() {
        // the sender shares the tab `notes` with one other agent: that one is meant
        let mut fleet = fleet();
        fleet[3].agent.as_mut().unwrap().is_self = true;
        assert_eq!(resolve_in("notes", &fleet), one("play", 5));
        assert!(matches!(resolve_in("scribe", &fleet), Resolved::Nothing(_)));
        // its own handle still names it
        assert_eq!(resolve_in("calm-lynx", &fleet), one("play", 4));
    }

    fn place_in(target: &str, fixtures: &[Fixture]) -> Option<HarnessPlace> {
        let candidates: Vec<Candidate> = fixtures
            .iter()
            .map(|f| Candidate {
                session: f.session,
                pane: &f.pane,
                agent: f.agent.as_ref(),
                project: f.project.clone(),
            })
            .collect();
        harness_place(target, &candidates)
    }

    /// A shell pane in `tab` (tab id `tab_id`), at a fresh marked prompt when `idle`.
    fn shell(id: u32, handle: &str, tab: &str, tab_id: usize, idle: bool) -> Fixture {
        let mut fixture = pane("work", id, handle, tab, None);
        fixture.pane.pane_info.tab_id = tab_id;
        if idle {
            fixture.pane.command_state = Some(zellij_utils::data::PaneCommandState::Prompt);
        }
        fixture
    }

    fn type_into(terminal_id: u32) -> Option<HarnessPlace> {
        Some(HarnessPlace::TypeInto {
            session: "work".into(),
            terminal_id,
        })
    }

    fn new_pane_in(tab_id: usize, tab_name: &str) -> Option<HarnessPlace> {
        Some(HarnessPlace::NewPaneIn {
            session: "work".into(),
            tab_id,
            tab_name: tab_name.into(),
        })
    }

    #[test]
    fn a_tab_with_one_idle_shell_takes_the_harness_there() {
        let panes = vec![shell(7, "idle-shell", "notes", 3, true)];
        assert_eq!(place_in("notes", &panes), type_into(7));
        assert_eq!(place_in("NOTES", &panes), type_into(7));
        assert_eq!(place_in("idle-shell", &panes), type_into(7));
        assert_eq!(place_in("work/notes", &panes), type_into(7));
    }

    #[test]
    fn a_shell_with_typed_text_or_a_prefill_or_no_markers_is_not_idle() {
        let mut typed = shell(7, "typed-shell", "notes", 3, true);
        typed.pane.input_since_prompt = true;
        assert_eq!(place_in("notes", &[typed]), new_pane_in(3, "notes"));
        let mut prefilled = shell(7, "prefill-shell", "notes", 3, true);
        prefilled.pane.prefilled_command = Some("make".into());
        assert_eq!(place_in("notes", &[prefilled]), new_pane_in(3, "notes"));
        let unmarked = shell(7, "plain-shell", "notes", 3, false);
        assert_eq!(place_in("notes", &[unmarked]), new_pane_in(3, "notes"));
        // a prompt the foreground-process tracker inferred, without markers, is not enough
        let mut tracked = shell(7, "tracked-shell", "notes", 3, false);
        tracked.pane.pane_info.command_state.phase =
            zellij_utils::attention::CommandPhase::AtPrompt;
        tracked.pane.command_state = Some(zellij_utils::data::PaneCommandState::Prompt);
        assert_eq!(place_in("notes", &[tracked]), new_pane_in(3, "notes"));
    }

    #[test]
    fn two_idle_shells_are_not_a_pick_unless_one_is_named() {
        let panes = vec![
            shell(7, "first-shell", "notes", 3, true),
            shell(8, "second-shell", "notes", 3, true),
        ];
        assert_eq!(place_in("notes", &panes), new_pane_in(3, "notes"));
        assert_eq!(place_in("second-shell", &panes), type_into(8));
        // a named pane that is busy puts the harness in a new pane in its tab, not in a neighbour
        let mut busy = shell(9, "busy-shell", "notes", 3, false);
        busy.pane.command_state = Some(zellij_utils::data::PaneCommandState::Running);
        let panes = vec![busy, shell(7, "idle-shell", "notes", 3, true)];
        assert_eq!(place_in("busy-shell", &panes), new_pane_in(3, "notes"));
    }

    #[test]
    fn a_tab_with_an_agent_or_no_such_tab_starts_nothing() {
        // `develop` holds sunny-otter's claude; `review` holds a codex
        assert_eq!(place_in("develop", &fleet()), None);
        assert_eq!(place_in("quiet-shell", &fleet()), None);
        assert_eq!(place_in("nowhere", &fleet()), None);
        // the caller's own agent counts: a harness is never started beside the sender
        let mut fleet = fleet();
        fleet[3].agent.as_mut().unwrap().is_self = true;
        assert_eq!(place_in("calm-lynx", &fleet), None);
        // one tab name in two tabs is two places
        let panes = vec![
            shell(7, "one-shell", "notes", 3, true),
            shell(8, "two-shell", "notes", 4, true),
        ];
        assert_eq!(place_in("notes", &panes), None);
    }

    #[test]
    fn a_tab_is_found_by_its_main_panes_project() {
        // the tab `prm` works in project `orchard`: its main pane is the upper shell
        let mut upper = shell(7, "upper-shell", "prm", 3, true);
        upper.project = Some("orchard".into());
        let mut lower = shell(8, "lower-shell", "prm", 3, false);
        lower.pane.pane_info.pane_y = 20;
        lower.project = Some("elsewhere".into());
        let panes = vec![lower, upper];
        assert_eq!(place_in("orchard", &panes), type_into(7));
        assert_eq!(place_in("elsewhere", &panes), None, "not the main pane");
        // a tab name still wins over a project
        let mut named = shell(9, "named-shell", "orchard", 4, true);
        named.project = Some("other".into());
        let mut panes = panes;
        panes.push(named);
        assert_eq!(place_in("orchard", &panes), type_into(9));
    }

    #[test]
    fn a_waiting_resume_line_blocks_a_second_agent() {
        let mut waiting = shell(7, "resume-shell", "docs", 3, true);
        waiting.pane.prefilled_command = Some("claude --resume 0b1c".into());
        waiting.project = Some("handbook".into());
        let other = shell(8, "idle-shell", "docs", 3, true);
        let panes = vec![waiting, other];
        let pending = Some(HarnessPlace::ResumePending {
            session: "work".into(),
            handle: "resume-shell".into(),
            prefill: "claude --resume 0b1c".into(),
        });
        assert_eq!(place_in("docs", &panes), pending);
        assert_eq!(place_in("handbook", &panes), pending);
        assert_eq!(place_in("idle-shell", &panes), pending);
        // any other prefill is not an agent, and the tab takes the harness as before
        let mut make = shell(7, "make-shell", "docs", 3, true);
        make.pane.prefilled_command = Some("make test".into());
        assert_eq!(
            place_in("docs", &[make, shell(8, "idle-shell", "docs", 3, true)]),
            type_into(8)
        );
    }

    #[test]
    fn a_shell_pane_is_refused_by_name() {
        assert_eq!(
            resolve_in("quiet-shell", &fleet()),
            Resolved::NotAgent {
                session: "work".into(),
                handle: "quiet-shell".into()
            }
        );
    }
}
