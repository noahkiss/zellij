//! fork addition: the Program Status Protocol, `OSC 7501`, kept per pane.
//!
//! A program tells its terminal what it is doing:
//!
//! ```text
//! ESC ] 7501 ; state=blocked:kind=permission:app=claude-code:msg=<base64> ST
//! ```
//!
//! The body is `key=value` pairs separated by `:`. `state` is `idle`, `working`, `done`, `blocked`
//! or `error`, or `clear`, which removes records rather than setting one. `id` names a record
//! (`/` makes a child of another), `kind` says why a blocked program waits, `progress` is 0-100,
//! `app` names the program, and `title` and `msg` are base64 UTF-8 text. The specification is at
//! <https://www.superlogical.com/rex/docs/build/program-status>.
//!
//! zellij is the terminal of every pane, so it answers the `OSC 7501 ; ?` feature query itself.
//! That answer is what turns the protocol on: Claude Code (2.1.295 and later) and pi (1.1) send no
//! report until a query has been answered. The pane keeps its records, and `list-panes --json` and
//! `list-agents --json` carry the most urgent one. Nothing is forwarded to the host terminal: it
//! holds one set of records per window, and a zellij client shows many panes.
//!
//! Upstream parses the sequence (`crate::attention::program_status`) and keeps its own records
//! for its attention tracker. This module reads the same parsed messages ([`read`],
//! [`from_upstream`]) into the records the fork's flat `state*` keys, `input_since_state` and the
//! guarded `send-message` draft come from.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::attention::program_status::ProgramStatusMessage;
pub use crate::attention::program_status::QUERY_REPLY_BODY;
use zellij_utils::attention::ProgramState;
use zellij_utils::data::PaneProgramStatus;

/// A terminal must keep at least 64 records, and evicts the least recently updated past its cap.
pub const MAX_RECORDS: usize = 64;

/// fork addition: how long an id'd `working` record may go without an update before it stops
/// counting as work. Claude Code reports each background task as one `working` record and clears
/// it when the task ends, but a task still running when its subagent ends is never cleared, and
/// nothing else removes it while claude runs. Claude sends no heartbeat, so a real task that runs
/// longer than this is hidden too: 6 hours sits well above the longest real background task.
pub const STALE_WORKING_AFTER: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

impl State {
    fn from_upstream(state: ProgramState) -> Self {
        match state {
            ProgramState::Idle => State::Idle,
            ProgramState::Working => State::Working,
            ProgramState::Done => State::Done,
            ProgramState::Blocked => State::Blocked,
            ProgramState::Error => State::Error,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Working => "working",
            State::Done => "done",
            State::Blocked => "blocked",
            State::Error => "error",
        }
    }

    /// Which record speaks for a pane holding several: the one that most needs a person.
    fn urgency(self) -> u8 {
        match self {
            State::Blocked => 5,
            State::Error => 4,
            State::Done => 3,
            State::Working => 2,
            State::Idle => 1,
        }
    }

    /// `done` and `error` are results. They survive a new prompt and the program exiting, so
    /// the outcome of a run is still there to be read after it.
    fn is_finished(self) -> bool {
        matches!(self, State::Done | State::Error)
    }
}

/// One report, parsed and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Empty for the root record.
    pub id: String,
    pub state: State,
    pub kind: Option<String>,
    pub progress: Option<u8>,
    pub app: Option<String>,
    pub title: Option<String>,
    pub msg: Option<String>,
}

/// What an `OSC 7501` sequence asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// `OSC 7501 ; ?`: does this terminal speak the protocol.
    Query,
    Report(Report),
    /// `state=clear`: remove the record named and its children, or every record without an id.
    Clear {
        id: String,
    },
}

/// Reads the params of an `OSC 7501` sequence with upstream's parser
/// (`crate::attention::program_status::parse`). The one fork difference: a body that starts with
/// `?` is the feature query, pairs after it or not, where upstream's parser takes only a bare `?`.
pub fn read(params: &[&[u8]], bell_terminated: bool) -> Option<ProgramStatusMessage> {
    if params.get(1).is_some_and(|body| body.starts_with(b"?")) {
        return Some(ProgramStatusMessage::Query);
    }
    crate::attention::program_status::parse(params, bell_terminated)
}

/// The fork's view of a message upstream's parser read: the records here keep the flat `state*`
/// keys and the guarded send's draft, so they take the same reports upstream's tracker does.
pub fn from_upstream(message: &ProgramStatusMessage) -> Option<Message> {
    match message {
        ProgramStatusMessage::Query => Some(Message::Query),
        ProgramStatusMessage::Clear { id } => Some(Message::Clear {
            id: id.clone().unwrap_or_default(),
        }),
        ProgramStatusMessage::Set(record) => Some(Message::Report(Report {
            id: record.id.clone().unwrap_or_default(),
            state: State::from_upstream(record.state?),
            kind: record.kind.map(|kind| kind.as_str().to_owned()),
            progress: record.progress,
            app: record.app.clone(),
            title: record.title.clone(),
            msg: record.msg.clone(),
        })),
    }
}

/// One record, as the pane keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub state: State,
    pub kind: Option<String>,
    pub progress: Option<u8>,
    pub app: Option<String>,
    pub title: Option<String>,
    pub msg: Option<String>,
    /// Wall-clock milliseconds when the record was reported.
    pub at: u64,
    /// Report order, which breaks ties `at` cannot: two reports in one millisecond.
    seq: u64,
}

/// A pane's records, by id. The terminal keeps them; the specification leaves that to it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProgramStatusRecords {
    records: BTreeMap<String, Record>,
    seq: u64,
    /// `seq` at the last new prompt (`OSC 133;A`). A record at or below it was reported before
    /// that prompt, so by a program that ran earlier. 0 until a prompt is seen.
    prompt_seq: u64,
    /// Input was typed into the pane after the last report. See [`Self::input_since_report`].
    input_since_report: bool,
    /// fork addition: what a person typed into the program's prompt since it last took one up,
    /// and when a key last reached the pane. What `send-message`'s guard reads.
    draft: crate::agent_mail::Draft,
    last_input_at: Option<std::time::Instant>,
    /// fork addition: how many times a program asked `OSC 7501 ; ?` here. Each ask is a program
    /// starting, which starts `send-message`'s startup window again.
    queries: u64,
    /// fork addition: the agent's main turn, from its own hooks (`SetUserVar=agent_turn`):
    /// `Some(true)` ended, `Some(false)` started, `None` not reported since the program started or
    /// a message was delivered. See [`Self::turn_ended`].
    turn_ended: Option<bool>,
}

impl ProgramStatusRecords {
    /// Applies a report or a clear. A report replaces its record whole, so keys it omits are gone.
    pub fn apply(&mut self, message: Message, now_ms: u64) {
        match message {
            Message::Query => {},
            Message::Clear { id } => {
                self.input_since_report = false;
                self.clear(&id)
            },
            Message::Report(report) => {
                self.input_since_report = false;
                // a program that starts working took up whatever its prompt held. Only the start
                // counts: a harness that reports `working` again mid-turn (codex after every
                // tool call) took nothing up, and text typed meanwhile still waits in its prompt
                let was_working = self
                    .summary_at(now_ms)
                    .is_some_and(|summary| summary.state == State::Working.as_str());
                if report.state == State::Working && !was_working {
                    self.draft.taken_up();
                }
                self.seq += 1;
                self.records.insert(
                    report.id,
                    Record {
                        state: report.state,
                        kind: report.kind,
                        progress: report.progress,
                        app: report.app,
                        title: report.title,
                        msg: report.msg,
                        at: now_ms,
                        seq: self.seq,
                    },
                );
                if self.records.len() > MAX_RECORDS {
                    let oldest = self
                        .records
                        .iter()
                        .min_by_key(|(_, record)| record.seq)
                        .map(|(id, _)| id.clone());
                    if let Some(oldest) = oldest {
                        self.records.remove(&oldest);
                    }
                }
            },
        }
    }

    /// Removes the record `id` and its children. An empty id removes every record.
    pub fn clear(&mut self, id: &str) {
        if id.is_empty() {
            self.records.clear();
            return;
        }
        let prefix = format!("{}/", id);
        self.records
            .retain(|key, _| key != id && !key.starts_with(&prefix));
    }

    /// A new prompt, or the program exiting: the work it described is over. `working`, `blocked`
    /// and `idle` go; a `done` or `error` result stays until something replaces or clears it.
    pub fn drop_unfinished(&mut self) {
        self.records.retain(|_, record| record.state.is_finished());
    }

    /// A new prompt (`OSC 133;A`). The work reported so far is over, as in `drop_unfinished`, and
    /// every record left is marked as reported before this prompt.
    pub fn prompt(&mut self) {
        self.drop_unfinished();
        self.prompt_seq = self.seq;
    }

    /// A command starts (`OSC 133;C`). A result reported before the last prompt belongs to a
    /// program that ran earlier, not to the one starting now, so it goes. A record reported after
    /// that prompt stays: an agent that writes its own marks reports after its own `133;A`, and
    /// claude ends each turn with `133;C`. Nothing goes before the first prompt is seen.
    pub fn command_started(&mut self) {
        let prompt_seq = self.prompt_seq;
        if prompt_seq > 0 {
            self.records.retain(|_, record| record.seq > prompt_seq);
        }
    }

    /// A program asked `OSC 7501 ; ?`. Claude and pi ask once, as they start, so a program is
    /// starting to report here, and every record in the pane belongs to one that came before it.
    pub fn program_started(&mut self) {
        self.records.clear();
        self.draft.taken_up();
        self.queries += 1;
        self.turn_ended = None;
    }

    /// fork addition: the agent's hook said its main turn started (`false`) or ended (`true`). A
    /// started turn took up whatever its prompt held, a message the session typed in included.
    pub fn note_turn(&mut self, ended: bool) {
        if !ended {
            self.draft.taken_up();
        }
        self.turn_ended = Some(ended);
    }

    /// fork addition: whether the agent's main turn is over by its own hooks' word. Its `OSC 7501`
    /// state and Claude Code's per-process record both stay `working` and `busy` while background
    /// subagents run after the main turn ended; this does not. `None` before the first hook since
    /// the program started, and after a message was delivered until the hook reports again.
    pub fn turn_ended(&self) -> Option<bool> {
        self.turn_ended
    }

    /// fork addition: how many reports the pane has taken, ever. A clear, a query or a reset
    /// removes records but never lowers this, so it says whether a program here has reported.
    pub fn reports(&self) -> u64 {
        self.seq
    }

    /// fork addition: how many times a program asked `OSC 7501 ; ?` here.
    pub fn queries(&self) -> u64 {
        self.queries
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Input was typed into the pane: a key, a paste, `write-chars`.
    pub fn note_input(&mut self) {
        self.input_since_report = true;
    }

    /// fork addition: the bytes of that input, which the draft follows, and when they came.
    pub fn note_typed(&mut self, bytes: &[u8], now: std::time::Instant) {
        let working = self
            .summary()
            .is_some_and(|summary| summary.state == State::Working.as_str());
        self.draft.note(bytes, working, now);
        self.last_input_at = Some(now);
    }

    /// fork addition: whether text a person typed into the prompt is waiting there unsent.
    pub fn draft_pending(&self, now: std::time::Instant) -> bool {
        self.draft.pending(now)
    }

    /// fork addition: whether a message the session typed in waits for the program to take it up.
    pub fn message_pending(&self, now: std::time::Instant) -> bool {
        self.draft.sent_by_session(now)
    }

    /// fork addition: how long since a key last reached the pane.
    pub fn since_input(&self, now: std::time::Instant) -> Option<std::time::Duration> {
        self.last_input_at
            .map(|at| now.saturating_duration_since(at))
    }

    /// fork addition: the session typed a message in and pressed Enter. The state the program
    /// reported is from before it, as after any input, and its prompt holds a submitted line until
    /// it says it took it up. A key's time is left alone: this was no person typing.
    pub fn note_delivered(&mut self, now: std::time::Instant) {
        self.input_since_report = true;
        self.draft.delivered(now);
        // an ended turn is from before the message: the message starts the next one
        self.turn_ended = None;
    }

    /// Whether input was typed into the pane after the program last reported or cleared.
    ///
    /// This is what tells a fresh state from a stale one. Right after a message is typed into an
    /// agent that reported `done`, the pane still holds that `done` until the agent reports
    /// `working`. A wait for the agent to be idle again would answer at once, for the turn
    /// before. With this, a state counts only once it was reported after the last input.
    pub fn input_since_report(&self) -> bool {
        self.input_since_report
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// The record that speaks for the pane: the most urgent, then the newest.
    pub fn summary(&self) -> Option<PaneProgramStatus> {
        self.summary_at(now_ms())
    }

    /// fork: [`Self::summary`] as of `now_ms`. A stale record (see [`is_stale`]) neither speaks
    /// for the pane nor counts in `working`, so the summary changes when one ages out, and the
    /// event stream, which compares summaries on every look, reports that as a change.
    pub fn summary_at(&self, now_ms: u64) -> Option<PaneProgramStatus> {
        let live = || {
            self.records
                .iter()
                .filter(move |(id, record)| !is_stale(id, record, now_ms))
        };
        let (id, record) = live().max_by_key(|(_, record)| (record.state.urgency(), record.seq))?;
        Some(PaneProgramStatus {
            state: record.state.as_str().to_owned(),
            kind: record.kind.clone(),
            app: record.app.clone().or_else(|| self.inherited_app(id)),
            title: record.title.clone(),
            msg: record.msg.clone(),
            progress: record.progress,
            at: record.at,
            working: live()
                .filter(|(_, record)| record.state == State::Working)
                .count() as u32,
        })
    }

    /// A child record without an `app` takes its nearest ancestor's.
    fn inherited_app(&self, id: &str) -> Option<String> {
        let mut id = id;
        while let Some((parent, _)) = id.rsplit_once('/') {
            if let Some(app) = self.records.get(parent).and_then(|r| r.app.clone()) {
                return Some(app);
            }
            id = parent;
        }
        if id.is_empty() {
            return None;
        }
        self.records.get("").and_then(|root| root.app.clone())
    }
}

/// fork addition: an id'd `working` record with no update for [`STALE_WORKING_AFTER`]. The root
/// record (no id) never goes stale: it is the program's own state, and a new prompt or the program
/// exiting removes it.
fn is_stale(id: &str, record: &Record, now_ms: u64) -> bool {
    !id.is_empty()
        && record.state == State::Working
        && now_ms.saturating_sub(record.at) >= STALE_WORKING_AFTER.as_millis() as u64
}

/// Milliseconds since the Unix epoch, now.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    // fork: the fork's own parser is gone; reports go through upstream's parser and the adapter
    fn osc(body: &str) -> Option<Message> {
        let parts: Vec<&[u8]> = std::iter::once(&b"7501"[..])
            .chain(body.split(';').map(str::as_bytes))
            .collect();
        read(&parts, false).and_then(|message| from_upstream(&message))
    }

    fn b64(text: &str) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    fn report(body: &str) -> Report {
        match osc(body) {
            Some(Message::Report(report)) => report,
            other => panic!("{body:?} is not a report: {other:?}"),
        }
    }

    #[test]
    fn the_main_turn_follows_the_hooks_and_a_delivery_or_a_new_program_forgets_it() {
        let now = std::time::Instant::now();
        let mut records = ProgramStatusRecords::default();
        assert_eq!(records.turn_ended(), None);
        records.note_turn(true);
        assert_eq!(records.turn_ended(), Some(true));
        // the message is the next turn: the ended mark is from before it
        records.note_delivered(now);
        assert!(records.message_pending(now));
        assert_eq!(records.turn_ended(), None);
        // UserPromptSubmit took the message up
        records.note_turn(false);
        assert!(!records.message_pending(now));
        assert_eq!(records.turn_ended(), Some(false));
        records.note_turn(true);
        records.program_started();
        assert_eq!(records.turn_ended(), None);
    }

    #[test]
    fn the_turn_user_var_is_read_from_its_base64_value() {
        use crate::panes::grid::parse_agent_turn_user_var;
        let var = |value: &str| format!("SetUserVar=agent_turn={}", b64(value));
        assert_eq!(parse_agent_turn_user_var(var("end").as_bytes()), Some(true));
        assert_eq!(
            parse_agent_turn_user_var(var("start").as_bytes()),
            Some(false)
        );
        assert_eq!(parse_agent_turn_user_var(var("maybe").as_bytes()), None);
        assert_eq!(
            parse_agent_turn_user_var(b"SetUserVar=agent_turn=end"),
            None
        );
        assert_eq!(
            parse_agent_turn_user_var(
                format!("SetUserVar=agent_session={}", b64("end")).as_bytes()
            ),
            None
        );
    }

    #[test]
    fn the_query_is_recognised_with_or_without_pairs_after_it() {
        assert_eq!(osc("?"), Some(Message::Query));
        assert_eq!(osc("?:states=idle"), Some(Message::Query));
    }

    #[test]
    fn the_reply_starts_with_the_question_mark_both_agents_look_for() {
        // claude: `e.data.startsWith("?")`; pi: /^\x1b\]7501;\?[^\x07\x1b]*(?:\x07|\x1b\\)$/
        assert!(QUERY_REPLY_BODY.starts_with('?'));
        assert!(!QUERY_REPLY_BODY.contains('\u{1b}') && !QUERY_REPLY_BODY.contains('\u{7}'));
    }

    #[test]
    fn a_claude_report_is_read_whole() {
        let r = report(&format!(
            "state=blocked:app=claude-code:kind=permission:progress=40:title={}:msg={}",
            b64("Edit main.rs"),
            b64("Allow Bash: cargo test?")
        ));
        assert_eq!(r.id, "");
        assert_eq!(r.state, State::Blocked);
        assert_eq!(r.kind.as_deref(), Some("permission"));
        assert_eq!(r.progress, Some(40));
        assert_eq!(r.app.as_deref(), Some("claude-code"));
        assert_eq!(r.title.as_deref(), Some("Edit main.rs"));
        assert_eq!(r.msg.as_deref(), Some("Allow Bash: cargo test?"));
    }

    #[test]
    fn kind_belongs_to_blocked_and_progress_to_working_and_blocked() {
        let r = report("state=done:kind=permission:progress=50");
        assert_eq!(r.kind, None);
        assert_eq!(r.progress, None);
        let r = report("state=working:progress=101");
        assert_eq!(
            r.progress, None,
            "out of range is indeterminate, not an error"
        );
        let r = report("state=working:progress=7");
        assert_eq!(r.progress, Some(7));
    }

    #[test]
    fn what_the_specification_discards_is_discarded() {
        assert_eq!(osc("app=x"), None, "no state");
        assert_eq!(osc("state=sleeping"), None, "unknown state");
        // upstream's parser skips a pair whose value holds a byte the spec does not allow,
        // rather than dropping the whole report: the report stays, without that field
        assert_eq!(report("state=done:msg=not base64!").msg, None);
        assert_eq!(osc(&format!("state=done:msg={}", b64("a\nb"))), None);
        assert_eq!(
            osc(&format!("state=done:title={}", b64(&"t".repeat(193)))),
            None
        );
        assert_eq!(osc(&format!("state=done:app={}", "a".repeat(33))), None);
        assert_eq!(osc("state=done:id=a//b"), None);
        assert_eq!(
            osc(&format!("state=done:id={}", "a/".repeat(8) + "a")),
            None
        );
        assert_eq!(osc(&format!("state=done:x={}", "a".repeat(4096))), None);
    }

    #[test]
    fn malformed_pairs_are_skipped_and_the_last_repeat_wins() {
        let r = report("junk:state=idle:state=working:other=1");
        assert_eq!(r.state, State::Working);
    }

    #[test]
    fn clear_is_not_a_state() {
        assert_eq!(
            osc("state=clear"),
            Some(Message::Clear { id: String::new() })
        );
        assert_eq!(
            osc("state=clear:id=build"),
            Some(Message::Clear {
                id: "build".to_owned()
            })
        );
    }

    #[test]
    fn a_report_replaces_its_record_and_the_most_urgent_speaks_for_the_pane() {
        let mut records = ProgramStatusRecords::default();
        records.apply(osc("state=working:app=claude-code").unwrap(), 10);
        let summary = records.summary().unwrap();
        assert_eq!(summary.state, "working");
        assert_eq!(summary.at, 10);
        records.apply(osc("state=working:id=tests:progress=5").unwrap(), 11);
        // two working records: the newer speaks
        assert_eq!(records.summary_at(11).unwrap().progress, Some(5));
        assert_eq!(
            records.summary_at(11).unwrap().app.as_deref(),
            Some("claude-code"),
            "a child takes the root's app"
        );
        records.apply(
            osc(&format!(
                "state=blocked:kind=question:msg={}",
                b64("Which branch?")
            ))
            .unwrap(),
            12,
        );
        let summary = records.summary().unwrap();
        assert_eq!(summary.state, "blocked");
        assert_eq!(summary.kind.as_deref(), Some("question"));
        assert_eq!(summary.msg.as_deref(), Some("Which branch?"));
        assert_eq!(
            summary.app, None,
            "the replaced root record kept nothing it omitted"
        );
    }

    /// What Claude Code sends when a turn ends with two background subagents running: a `done`
    /// root above two `working` records of their own. `done` speaks for the pane; the count keeps
    /// the subagents visible.
    #[test]
    fn the_summary_counts_working_records_under_a_more_urgent_one() {
        let mut records = ProgramStatusRecords::default();
        records.apply(osc("state=working:app=claude-code").unwrap(), 1);
        assert_eq!(records.summary().unwrap().working, 1);
        records.apply(osc("state=working:app=claude-code:id=a1").unwrap(), 2);
        records.apply(osc("state=working:app=claude-code:id=a2").unwrap(), 3);
        records.apply(osc("state=done:app=claude-code").unwrap(), 4);
        let summary = records.summary_at(4).unwrap();
        assert_eq!(summary.state, "done");
        assert_eq!(summary.working, 2);
        records.apply(osc("state=clear:id=a1").unwrap(), 5);
        records.apply(osc("state=clear:id=a2").unwrap(), 6);
        assert_eq!(records.summary().unwrap().working, 0);
    }

    /// fork: a background-task record that nothing cleared stops counting once it has had no
    /// update for `STALE_WORKING_AFTER`, and the summary changes then, which is the update.
    #[test]
    fn a_working_record_with_no_update_for_six_hours_stops_counting() {
        let stale_ms = STALE_WORKING_AFTER.as_millis() as u64;
        let start = 1_000_000;
        let mut records = ProgramStatusRecords::default();
        records.apply(osc("state=working:app=claude-code").unwrap(), start);
        records.apply(osc("state=working:id=bg1").unwrap(), start + 1);
        records.apply(osc("state=done:app=claude-code").unwrap(), start + 2);
        // fresh: the background task counts under the `done` root
        let fresh = records.summary_at(start + 3).unwrap();
        assert_eq!((fresh.state.as_str(), fresh.working), ("done", 1));
        // still counts a moment before the bound
        let before = records.summary_at(start + stale_ms).unwrap();
        assert_eq!(before.working, 1);
        // past it, it does not, and the summary differs: the event stream reports the change
        let after = records.summary_at(start + 1 + stale_ms).unwrap();
        assert_eq!((after.state.as_str(), after.working), ("done", 0));
        assert_ne!(before, after);
        // an update makes it fresh again
        records.apply(osc("state=working:id=bg1").unwrap(), start + 2 * stale_ms);
        assert_eq!(records.summary_at(start + 2 * stale_ms).unwrap().working, 1);
    }

    /// fork: a stale record does not speak for the pane over a less urgent live one, and the root
    /// record is the program's own state, which never goes stale.
    #[test]
    fn a_stale_record_does_not_speak_for_the_pane_and_the_root_never_goes_stale() {
        let stale_ms = STALE_WORKING_AFTER.as_millis() as u64;
        let mut records = ProgramStatusRecords::default();
        records.apply(osc("state=working:id=bg1").unwrap(), 1);
        records.apply(osc("state=idle:app=pi").unwrap(), 2);
        assert_eq!(records.summary_at(3).unwrap().state, "working");
        let later = records.summary_at(2 + stale_ms).unwrap();
        assert_eq!((later.state.as_str(), later.working), ("idle", 0));
        // only stale records left: nothing speaks for the pane
        records.clear("");
        records.apply(osc("state=working:id=bg1").unwrap(), 1);
        assert_eq!(records.summary_at(1 + stale_ms), None);
        // a root `working` record keeps counting however old it is
        records.clear("");
        records.apply(osc("state=working:app=claude-code").unwrap(), 1);
        let root = records.summary_at(1 + 10 * stale_ms).unwrap();
        assert_eq!((root.state.as_str(), root.working), ("working", 1));
    }

    #[test]
    fn clear_takes_a_record_and_its_children() {
        let mut records = ProgramStatusRecords::default();
        records.apply(osc("state=working:id=a").unwrap(), 1);
        records.apply(osc("state=working:id=a/b").unwrap(), 2);
        records.apply(osc("state=working:id=ab").unwrap(), 3);
        records.apply(osc("state=clear:id=a").unwrap(), 4);
        assert_eq!(records.len(), 1, "`ab` is not a child of `a`");
        records.apply(osc("state=clear").unwrap(), 5);
        assert!(records.is_empty());
    }

    #[test]
    fn a_new_prompt_keeps_only_results() {
        let mut records = ProgramStatusRecords::default();
        records.apply(osc("state=working:id=w").unwrap(), 1);
        records.apply(osc("state=blocked:id=b").unwrap(), 2);
        records.apply(osc("state=idle:id=i").unwrap(), 3);
        records.apply(osc("state=done:id=d").unwrap(), 4);
        records.apply(osc("state=error:id=e").unwrap(), 5);
        records.drop_unfinished();
        assert_eq!(records.len(), 2);
        assert_eq!(records.summary().unwrap().state, "error");
    }

    #[test]
    fn a_new_program_after_the_prompt_does_not_inherit_the_last_ones_result() {
        // claude finishes, exits to the shell prompt, then the shell runs the next agent
        let mut records = ProgramStatusRecords::default();
        records.apply(osc("state=working:app=claude-code").unwrap(), 1);
        records.apply(osc("state=done:app=claude-code").unwrap(), 2);
        records.drop_unfinished(); // claude exits
        records.prompt(); // the shell draws its prompt
        assert_eq!(
            records.summary().unwrap().state,
            "done",
            "the result stays while the prompt after it is in the pane"
        );
        records.command_started(); // the shell runs the next agent
        assert_eq!(
            records.summary(),
            None,
            "nothing until the new agent reports"
        );
        records.apply(osc("?").unwrap(), 3); // and it asks, which changes nothing
        assert_eq!(records.summary(), None);
        records.apply(osc("state=working:app=pi").unwrap(), 4);
        let summary = records.summary().unwrap();
        assert_eq!(summary.state, "working");
        assert_eq!(summary.app.as_deref(), Some("pi"));
    }

    #[test]
    fn a_command_start_keeps_what_was_reported_after_the_prompt() {
        // claude writes its own marks: `133;A` as a turn starts, `133;C` and `133;D` as it ends
        let mut records = ProgramStatusRecords::default();
        records.prompt();
        records.apply(osc("state=working:app=claude-code").unwrap(), 1);
        records.apply(osc("state=done:app=claude-code:id=sub").unwrap(), 2);
        records.apply(osc("state=done:app=claude-code").unwrap(), 3);
        records.command_started();
        assert_eq!(records.len(), 2, "the turn's own results stay");
        assert_eq!(records.summary().unwrap().state, "done");
        // the next turn: its prompt marks the results as before it, and they go at its end
        records.prompt();
        records.apply(osc("state=working:app=claude-code").unwrap(), 4);
        records.command_started();
        assert_eq!(records.len(), 1, "the earlier turn's child result went");
        assert_eq!(records.summary().unwrap().state, "working");
    }

    #[test]
    fn a_command_start_before_any_prompt_keeps_everything() {
        let mut records = ProgramStatusRecords::default();
        records.apply(osc("state=done").unwrap(), 1);
        records.command_started();
        assert_eq!(records.summary().unwrap().state, "done");
    }

    #[test]
    fn a_program_that_asks_starts_from_nothing() {
        // a shell without marks: only the new program's query says it started
        let mut records = ProgramStatusRecords::default();
        records.apply(osc("state=done:app=claude-code").unwrap(), 1);
        records.apply(osc("state=error:id=build").unwrap(), 2);
        records.program_started();
        assert!(records.is_empty());
    }

    #[test]
    fn the_least_recently_updated_record_goes_past_the_cap() {
        let mut records = ProgramStatusRecords::default();
        for n in 0..=MAX_RECORDS {
            records.apply(osc(&format!("state=idle:id=r{n}")).unwrap(), n as u64);
        }
        assert_eq!(records.len(), MAX_RECORDS);
        assert!(!records.records.contains_key("r0"));
        assert!(records.records.contains_key(&format!("r{MAX_RECORDS}")));
    }

    #[test]
    fn input_makes_the_state_stale_until_the_program_reports_again() {
        let mut records = ProgramStatusRecords::default();
        assert!(!records.input_since_report());
        records.apply(Message::Report(report("state=done")), 1);
        records.note_input();
        // the `done` is still there, and now it is the turn before
        assert!(records.input_since_report());
        assert_eq!(records.summary().unwrap().state, "done");
        records.apply(Message::Report(report("state=working")), 2);
        assert!(!records.input_since_report());
        records.note_input();
        records.apply(Message::Clear { id: String::new() }, 3);
        assert!(!records.input_since_report());
    }

    #[test]
    fn a_draft_typed_mid_turn_outlives_a_repeated_working_report() {
        let now = std::time::Instant::now();
        let mut records = ProgramStatusRecords::default();
        records.apply(Message::Report(report("state=idle")), 1);
        records.note_typed(b"run it\r", now);
        assert!(records.draft_pending(now));
        // the start of the turn takes the submitted line up
        records.apply(Message::Report(report("state=working")), 2);
        assert!(!records.draft_pending(now));
        // the person types while the agent works; the harness reports `working` again
        records.note_typed(b"next", now);
        records.apply(Message::Report(report("state=working")), 3);
        assert!(records.draft_pending(now), "a repeat took nothing up");
        // the turn ends with the text still in the prompt
        records.apply(Message::Report(report("state=done")), 4);
        assert!(records.draft_pending(now));
    }
}
