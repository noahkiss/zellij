//! fork addition: the last coding agent each terminal pane ran, for a pane whose agent has
//! exited back to its shell.
//!
//! While an agent runs, the pane's `agent` row names it. When it exits, every live record of it
//! goes with the process, so the pane forgets which session it was on. This keeps the last one
//! seen: its kind, its session id and the line that resumes it. A new agent in the pane replaces
//! it, and the pane's close drops it. In memory only: a restart forgets it.

use std::collections::HashMap;

use zellij_utils::agent_detect::PaneLastAgent;

/// One look at a pane's running agent, as the screen saw it on a process-info tick.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentReading {
    pub kind: String,
    pub agent_id: Option<String>,
    /// Where `agent_id` came from, in `PaneAgent::session_source`'s words.
    pub session_source: Option<String>,
    /// The resume line for `agent_id`, built the way a reopened pane's prefill is.
    pub resume: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
struct Kept {
    reading: AgentReading,
    /// Whether the agent ran at the last look. A reading after a look without one is a new run.
    running: bool,
}

/// A source the agent itself keeps current. `env` and `argv` name the session the process
/// STARTED on, which a `/clear` leaves behind.
fn is_live_source(source: Option<&str>) -> bool {
    matches!(source, Some("osc" | "record" | "open-file"))
}

#[derive(Debug, Default)]
pub struct LastAgents {
    panes: HashMap<u32, Kept>,
}

impl LastAgents {
    /// Takes one look at `terminal_id`: `Some` while an agent runs in it, `None` while none does.
    ///
    /// A new run - the first look, a look after the agent left, or another harness - replaces the
    /// pane's record whole, even with no session id: the earlier agent is no longer the pane's
    /// last. Within one run a look never loses what an earlier look knew. A look with no id keeps
    /// the known one, and an id from `env` or `argv` does not replace one the agent reported
    /// live: an agent on its way out can drop its own record a tick before its process ends.
    pub fn observe(&mut self, terminal_id: u32, now: Option<AgentReading>) {
        let Some(reading) = now else {
            if let Some(kept) = self.panes.get_mut(&terminal_id) {
                kept.running = false;
            }
            return;
        };
        match self.panes.get_mut(&terminal_id) {
            Some(kept) if kept.running && kept.reading.kind == reading.kind => {
                let known = &kept.reading;
                let keeps_known = known.agent_id.is_some()
                    && (reading.agent_id.is_none()
                        || (is_live_source(known.session_source.as_deref())
                            && !is_live_source(reading.session_source.as_deref())));
                if !keeps_known {
                    kept.reading = reading;
                }
            },
            _ => {
                self.panes.insert(
                    terminal_id,
                    Kept {
                        reading,
                        running: true,
                    },
                );
            },
        }
    }

    /// Drops every pane `is_open` does not hold.
    pub fn retain_open(&mut self, is_open: impl Fn(u32) -> bool) {
        self.panes.retain(|terminal_id, _| is_open(*terminal_id));
    }

    pub fn clear(&mut self) {
        self.panes.clear();
    }

    /// The last agent `terminal_id` ran, for its `list-panes` row. The caller asks only for a
    /// pane that runs no agent now.
    pub fn last_agent(&self, terminal_id: u32) -> Option<PaneLastAgent> {
        self.panes.get(&terminal_id).map(|kept| PaneLastAgent {
            kind: kept.reading.kind.clone(),
            agent_id: kept.reading.agent_id.clone(),
            resume: kept
                .reading
                .agent_id
                .as_ref()
                .and(kept.reading.resume.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(kind: &str, id: Option<&str>, source: &str) -> Option<AgentReading> {
        Some(AgentReading {
            kind: kind.to_owned(),
            agent_id: id.map(str::to_owned),
            session_source: Some(source.to_owned()),
            resume: id.map(|id| format!("{} --resume {}", kind, id)),
        })
    }

    fn id_of(last: &LastAgents, terminal_id: u32) -> Option<String> {
        last.last_agent(terminal_id)
            .and_then(|agent| agent.agent_id)
    }

    #[test]
    fn the_agent_is_kept_after_it_exits_to_the_shell() {
        let mut last = LastAgents::default();
        last.observe(1, reading("claude", Some("aaa"), "record"));
        last.observe(1, None);
        last.observe(1, None);
        assert_eq!(
            last.last_agent(1),
            Some(PaneLastAgent {
                kind: "claude".to_owned(),
                agent_id: Some("aaa".to_owned()),
                resume: Some("claude --resume aaa".to_owned()),
            })
        );
        assert_eq!(last.last_agent(2), None);
    }

    #[test]
    fn a_new_agent_replaces_the_last_even_before_it_has_an_id() {
        let mut last = LastAgents::default();
        last.observe(1, reading("claude", Some("aaa"), "record"));
        last.observe(1, None);
        last.observe(1, reading("claude", None, "picker-fallback"));
        last.observe(1, None);
        let agent = last.last_agent(1).unwrap();
        assert_eq!(agent.kind, "claude");
        assert_eq!(agent.agent_id, None);
        assert_eq!(agent.resume, None);
        // another harness replaces it too
        last.observe(1, reading("codex", Some("ccc"), "open-file"));
        last.observe(1, None);
        assert_eq!(last.last_agent(1).unwrap().kind, "codex");
    }

    #[test]
    fn within_one_run_a_known_id_is_not_lost() {
        let mut last = LastAgents::default();
        last.observe(1, reading("claude", None, "picker-fallback"));
        last.observe(1, reading("claude", Some("aaa"), "record"));
        // the record went before the process: no id, then the spawn-time variable
        last.observe(1, reading("claude", None, "picker-fallback"));
        last.observe(1, reading("claude", Some("old"), "env"));
        last.observe(1, None);
        assert_eq!(id_of(&last, 1).as_deref(), Some("aaa"));
    }

    #[test]
    fn within_one_run_a_live_id_moves_with_the_agent() {
        let mut last = LastAgents::default();
        last.observe(1, reading("claude", Some("aaa"), "env"));
        // `/clear`: the record names the new session
        last.observe(1, reading("claude", Some("bbb"), "record"));
        last.observe(1, reading("claude", Some("ccc"), "osc"));
        last.observe(1, None);
        assert_eq!(id_of(&last, 1).as_deref(), Some("ccc"));
        // an env id replaces an env id
        let mut last = LastAgents::default();
        last.observe(2, reading("pi", Some("p1"), "env"));
        last.observe(2, reading("pi", Some("p2"), "env"));
        assert_eq!(id_of(&last, 2).as_deref(), Some("p2"));
    }

    #[test]
    fn a_closed_pane_and_a_cleared_store_forget() {
        let mut last = LastAgents::default();
        last.observe(1, reading("claude", Some("aaa"), "record"));
        last.observe(2, reading("codex", Some("ccc"), "open-file"));
        last.retain_open(|terminal_id| terminal_id == 2);
        assert_eq!(last.last_agent(1), None);
        assert!(last.last_agent(2).is_some());
        last.clear();
        assert_eq!(last.last_agent(2), None);
    }
}
