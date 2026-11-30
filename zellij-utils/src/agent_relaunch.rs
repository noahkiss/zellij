//! Which launch flags a recorded resume line keeps, and whether a restored resume line is one a
//! restart may run by itself.
//!
//! A restart restores each agent pane with its resume line: typed at the prompt under
//! `resurrect_commands "prefill"`, or as a command pane waiting to run otherwise. `session restart`
//! then presses Enter in the panes whose line passes [`judge_resume_words`], and leaves every other
//! one as it came back. The rules are strict on purpose. A watchdog restart runs them with nobody
//! watching, and the line comes from a snapshot file on disk.
//!
//! The data lives on the harness rows ([`crate::agent_detect::harnesses`]) and the resume rows
//! ([`crate::resurrect_command_hints::agent_resume_of_kind`]), built in or from a config
//! `harness` block. Everything here is pure except
//! [`read_config_default`], which is not built for wasm.

use crate::agent_detect::{
    harness_for_command, AgentHarness, Bypass, FlagValue, KeepFlag, RepeatsDefault,
};
use crate::resurrect_command_hints::{agent_resume_of_kind, HINT_PLACEHOLDER};

/// The launch flags a resume line keeps from `args`, the argv after the program, in the order
/// they appear and in their long spelling, each value as its own word.
///
/// Only flags on the harness's [`AgentHarness::keep_flags`] list survive, and only with a value
/// that list allows. Every other word is dropped: an unknown flag, the value it may take, and a
/// positional word such as a launch prompt. Reading stops at `--`. A flag given twice keeps its
/// last value, as the harness itself would read it.
///
/// Idempotent: run over its own output, behind the session words, it returns the same flags.
pub fn kept_flags(harness: &AgentHarness, args: &[String]) -> Vec<String> {
    let mut kept: Vec<(&'static str, Option<String>)> = Vec::new();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word == "--" {
            break;
        }
        let Some((flag, glued)) = flag_for_word(harness, word) else {
            continue;
        };
        let value = match flag.value {
            FlagValue::None => {
                if glued.is_some() {
                    continue;
                }
                None
            },
            FlagValue::OneOf(_) | FlagValue::ListOf(_) => {
                // a valued flag always takes the next word, whatever it looks like
                let Some(value) = glued.or_else(|| words.next().cloned()) else {
                    continue;
                };
                if !value_is_allowed(&flag.value, &value) {
                    continue;
                }
                Some(value)
            },
        };
        kept.retain(|(name, _)| *name != flag.flag);
        kept.push((flag.flag, value));
    }
    kept.into_iter()
        .flat_map(|(flag, value)| std::iter::once(flag.to_owned()).chain(value))
        .collect()
}

/// The kept flag `word` spells, and its value when it is glued on with `=`.
fn flag_for_word(
    harness: &AgentHarness,
    word: &str,
) -> Option<(&'static KeepFlag, Option<String>)> {
    harness.keep_flags.iter().find_map(|flag| {
        let spellings = std::iter::once(flag.flag).chain(flag.short);
        for spelling in spellings {
            if word == spelling {
                return Some((flag, None));
            }
            if let Some(value) = word
                .strip_prefix(spelling)
                .and_then(|rest| rest.strip_prefix('='))
            {
                return Some((flag, Some(value.to_owned())));
            }
        }
        None
    })
}

fn value_is_allowed(value_rule: &FlagValue, value: &str) -> bool {
    match value_rule {
        FlagValue::None => false,
        FlagValue::OneOf(allowed) => allowed.contains(&value),
        FlagValue::ListOf(allowed) => {
            !value.is_empty() && value.split(',').all(|item| allowed.contains(&item))
        },
    }
}

/// What the harness's configured default says, as read from its config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigAnswer {
    /// The key holds this string.
    Value(String),
    /// There is no such file, or no such key in it.
    Absent,
    /// The file is there but does not parse, or the key holds something that is not a string. A
    /// kept flag is then never dropped as a repeat of it.
    Unreadable,
}

/// [`ConfigAnswer`] for the contents of a JSON config file, `None` when there is no file.
pub fn config_answer_from_json(contents: Option<&str>, key: &str) -> ConfigAnswer {
    let Some(contents) = contents else {
        return ConfigAnswer::Absent;
    };
    let Ok(document) = serde_json::from_str::<serde_json::Value>(contents) else {
        return ConfigAnswer::Unreadable;
    };
    let mut node = &document;
    for part in key.split('.') {
        match node.get(part) {
            Some(child) => node = child,
            None => return ConfigAnswer::Absent,
        }
    }
    match node.as_str() {
        Some(value) => ConfigAnswer::Value(value.to_owned()),
        None => ConfigAnswer::Unreadable,
    }
}

/// The harness's configured default, read from its file under `home`.
#[cfg(not(target_family = "wasm"))]
pub fn read_config_default(harness: &AgentHarness, home: Option<&std::path::Path>) -> ConfigAnswer {
    let (Some(probe), Some(home)) = (harness.config_default, home) else {
        return ConfigAnswer::Absent;
    };
    match std::fs::read_to_string(home.join(probe.file)) {
        Ok(contents) => config_answer_from_json(Some(&contents), probe.key),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ConfigAnswer::Absent,
        Err(_) => ConfigAnswer::Unreadable,
    }
}

/// `flags`, as [`kept_flags`] returns them, without the ones that only repeat what `config` says.
///
/// `claude --dangerously-skip-permissions` on a machine whose `~/.claude/settings.json` already
/// sets `permissions.defaultMode` to `bypassPermissions` resumes the same way without the flag, so
/// the line is recorded without it. A config that cannot be read drops nothing.
pub fn drop_repeated_defaults(
    harness: &AgentHarness,
    flags: &[String],
    config: &ConfigAnswer,
) -> Vec<String> {
    let ConfigAnswer::Value(configured) = config else {
        return flags.to_vec();
    };
    let mut kept = Vec::with_capacity(flags.len());
    let mut words = flags.iter().peekable();
    while let Some(word) = words.next() {
        let flag = harness.keep_flags.iter().find(|flag| flag.flag == word);
        let value = match flag.map(|flag| flag.value) {
            Some(FlagValue::OneOf(_) | FlagValue::ListOf(_)) => words.next(),
            _ => None,
        };
        let repeats = match flag.map(|flag| flag.repeats_default) {
            Some(RepeatsDefault::WhenConfigIs(when)) => configured == when,
            Some(RepeatsDefault::WhenValueIsConfig) => value == Some(configured),
            _ => false,
        };
        if !repeats {
            kept.push(word.clone());
            kept.extend(value.cloned());
        }
    }
    kept
}

/// Why a pane resumes with no permission checks, or `None` when it does not: a kept flag, or the
/// harness's configured default when no kept flag sets another mode.
pub fn bypass_reason(
    harness: &AgentHarness,
    flags: &[String],
    config: &ConfigAnswer,
) -> Option<String> {
    let mut sets_another_mode = false;
    let mut words = flags.iter();
    while let Some(word) = words.next() {
        let Some(flag) = harness.keep_flags.iter().find(|flag| flag.flag == word) else {
            continue;
        };
        let value = match flag.value {
            FlagValue::None => None,
            _ => words.next(),
        };
        match (flag.bypass, value) {
            (Bypass::Always, _) => return Some(flag.flag.to_owned()),
            (Bypass::WithValue(bypassing), Some(value)) if value == bypassing => {
                return Some(format!("{} {}", flag.flag, value));
            },
            (Bypass::WithValue(_), Some(_)) => sets_another_mode = true,
            _ => {},
        }
    }
    let probe = harness.config_default?;
    match (probe.bypass_value, config) {
        (Some(bypassing), ConfigAnswer::Value(configured))
            if !sets_another_mode && configured == bypassing =>
        {
            Some(format!(
                "{}'s configured default ({} {} in ~/{})",
                harness.kind, probe.key, configured, probe.file
            ))
        },
        _ => None,
    }
}

/// Whether the live argv of a harness says it runs headless, like `claude -p`.
pub fn is_headless(harness: &AgentHarness, args: &[String]) -> bool {
    args.iter()
        .take_while(|word| *word != "--")
        .any(|word| harness.headless_words.contains(&word.as_str()))
}

/// A resume line a restart may run: the harness, the session it resumes, and its kept flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeLine {
    pub kind: &'static str,
    pub session_id: String,
    pub flags: Vec<String>,
}

/// Why a restored line is left alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotRun {
    /// The line holds a character a resume line never does: a quote, a shell operator.
    NotPlain,
    /// The program is not a harness this build knows.
    NotAHarness(String),
    /// The program is a path, and not the one `command -v <name>` finds.
    UntrustedPath {
        program: String,
        found: Option<String>,
    },
    /// The line opens the harness's picker: it names no session.
    NoSessionId,
    /// This build knows no id shape for the harness.
    NoIdPattern(&'static str),
    /// The harness row names no session source, so nothing says the id is the pane's own.
    NoSessionSource(&'static str),
    /// The id is not the shape the harness's ids have.
    IdShape(String),
    /// A word after the session words that is not a kept flag with an allowed value.
    UnexpectedWord(String),
}

impl std::fmt::Display for NotRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotRun::NotPlain => write!(f, "the line holds a quote or a shell operator"),
            NotRun::NotAHarness(program) => write!(f, "{} is not a known agent", program),
            NotRun::UntrustedPath { program, found } => match found {
                Some(found) => write!(f, "{} is not `command -v`'s {}", program, found),
                None => write!(
                    f,
                    "{} is a path, and `command -v` finds no such program",
                    program
                ),
            },
            NotRun::NoSessionId => write!(f, "the line names no session (picker form)"),
            NotRun::NoIdPattern(kind) => write!(f, "no session id shape is known for {}", kind),
            NotRun::NoSessionSource(kind) => {
                write!(f, "the {} harness row names no session_source", kind)
            },
            NotRun::IdShape(id) => write!(f, "{:?} is not a session id", id),
            NotRun::UnexpectedWord(word) => write!(f, "{:?} is not a kept flag", word),
        }
    }
}

/// The words of a restored resume line: a prefill as the server typed it, or a waiting command
/// pane's command. `Err` for a line holding anything a line this build records never holds - a
/// quote, a backslash, a shell operator or a control character - so nothing is unquoted here.
pub fn plain_words(line: &str) -> Result<Vec<String>, NotRun> {
    let forbidden = |c: char| c.is_control() || "'\"\\$`;|&<>(){}*?!#~".contains(c);
    if line.chars().any(forbidden) {
        return Err(NotRun::NotPlain);
    }
    Ok(line.split_whitespace().map(str::to_owned).collect())
}

/// Whether a restart may run the restored line `words` by itself.
///
/// It may when the line is exactly a resume this build records:
///
/// * the program is a harness's bare name, or a path that is the file `command_v(name)` finds;
/// * then the harness's session words, with an id of the harness's id shape;
/// * then only kept flags with allowed values.
///
/// `command_v` answers `command -v <name>` in the caller's `PATH`. `same_file` says whether two
/// paths name one file, so a symlink to the found binary is accepted.
pub fn judge_resume_words(
    words: &[String],
    command_v: &dyn Fn(&str) -> Option<String>,
    same_file: &dyn Fn(&str, &str) -> bool,
) -> Result<ResumeLine, NotRun> {
    let Some((program, rest)) = words.split_first() else {
        return Err(NotRun::NotAHarness(String::new()));
    };
    let harness =
        harness_for_command(program).ok_or_else(|| NotRun::NotAHarness(program.clone()))?;
    let is_bare = harness.match_commands.contains(&program.as_str());
    if !is_bare {
        let name = program
            .rsplit(std::path::MAIN_SEPARATOR)
            .next()
            .unwrap_or(program);
        let found = command_v(name);
        let trusted = found
            .as_deref()
            .map_or(false, |found| found == program || same_file(found, program));
        if !trusted {
            return Err(NotRun::UntrustedPath {
                program: program.clone(),
                found,
            });
        }
    }
    let resume =
        agent_resume_of_kind(harness.kind).ok_or_else(|| NotRun::NotAHarness(program.clone()))?;
    // a row runs a resume only when it says where the live session is read: every built-in row
    // does, and a config row without `session_source` stays prefilled
    if harness.session_source.is_none() {
        return Err(NotRun::NoSessionSource(harness.kind));
    }
    let template = resume.session_args;
    if rest.len() < template.len() {
        return Err(NotRun::NoSessionId);
    }
    let mut session_id = None;
    for (expected, word) in template.iter().zip(rest) {
        if *expected == HINT_PLACEHOLDER {
            session_id = Some(word.clone());
        } else if expected != word {
            return Err(NotRun::NoSessionId);
        }
    }
    let session_id = session_id.ok_or(NotRun::NoSessionId)?;
    if session_id.starts_with('-') {
        return Err(NotRun::NoSessionId);
    }
    let pattern = harness
        .session_id_pattern
        .ok_or(NotRun::NoIdPattern(harness.kind))?;
    if !pattern.matches(&session_id) {
        return Err(NotRun::IdShape(session_id));
    }
    let flags = &rest[template.len()..];
    let kept = kept_flags(harness, flags);
    if kept.as_slice() != flags {
        let stray = flags
            .iter()
            .find(|word| !kept.contains(word))
            .cloned()
            .unwrap_or_else(|| flags.join(" "));
        return Err(NotRun::UnexpectedWord(stray));
    }
    Ok(ResumeLine {
        kind: harness.kind,
        session_id,
        flags: kept,
    })
}

/// Whether a restart relaunches the agents it restores: the command line's
/// `--resume-agents`/`--no-resume-agents` first, then `session_service { restart_resume_agents }`,
/// then on.
pub fn relaunch_wanted(command_line: Option<bool>, config: Option<bool>) -> bool {
    command_line.or(config).unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_detect::harness_of_kind;

    const ID: &str = "0b8c3c2e-5d3f-4a63-9a57-1f2e3d4c5b6a";

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn claude() -> &'static AgentHarness {
        harness_of_kind("claude").unwrap()
    }

    fn found_at(path: &'static str) -> impl Fn(&str) -> Option<String> {
        move |_| Some(path.to_owned())
    }

    fn never_same(_: &str, _: &str) -> bool {
        false
    }

    fn judge(line: &str) -> Result<ResumeLine, NotRun> {
        judge_resume_words(&words(line), &found_at("/usr/bin/claude"), &never_same)
    }

    #[test]
    fn keeps_allowlisted_flags_and_drops_every_other_word() {
        let argv = words(
            "--model opus --settings /x/s.json --dangerously-skip-permissions --add-dir /y \
             --append-system-prompt hi fix-the-bug --effort high",
        );
        assert_eq!(
            kept_flags(claude(), &argv),
            words("--model opus --dangerously-skip-permissions --effort high")
        );
    }

    #[test]
    fn a_value_outside_the_list_drops_the_flag_and_its_value() {
        let argv = words("--model claude-custom-9 --permission-mode yolo --effort high");
        assert_eq!(kept_flags(claude(), &argv), words("--effort high"));
    }

    #[test]
    fn a_never_kept_path_or_free_text_flag_is_dropped() {
        for flag in [
            "--settings",
            "--mcp-config",
            "--append-system-prompt",
            "--add-dir",
        ] {
            let argv = vec![flag.to_owned(), "value".to_owned()];
            assert!(kept_flags(claude(), &argv).is_empty(), "{} was kept", flag);
        }
    }

    #[test]
    fn glued_and_short_spellings_are_recorded_long_and_reading_stops_at_dashdash() {
        let codex = harness_of_kind("codex").unwrap();
        let argv = words("-s workspace-write --ask-for-approval=never -- --search");
        assert_eq!(
            kept_flags(codex, &argv),
            words("--sandbox workspace-write --ask-for-approval never")
        );
    }

    #[test]
    fn setting_sources_takes_a_list_of_known_sources_only() {
        assert_eq!(
            kept_flags(claude(), &words("--setting-sources user,project")),
            words("--setting-sources user,project")
        );
        assert!(kept_flags(claude(), &words("--setting-sources user,/etc")).is_empty());
    }

    #[test]
    fn kept_flags_is_idempotent_and_keeps_the_last_of_a_repeated_flag() {
        let once = kept_flags(claude(), &words("--model opus --model sonnet --safe-mode"));
        assert_eq!(once, words("--model sonnet --safe-mode"));
        assert_eq!(kept_flags(claude(), &once), once);
    }

    #[test]
    fn a_flag_that_repeats_the_configured_default_is_dropped() {
        let flags = words("--dangerously-skip-permissions --model opus");
        let bypassing = ConfigAnswer::Value("bypassPermissions".into());
        assert_eq!(
            drop_repeated_defaults(claude(), &flags, &bypassing),
            words("--model opus")
        );
        let plan = ConfigAnswer::Value("plan".into());
        assert_eq!(
            drop_repeated_defaults(
                claude(),
                &words("--permission-mode plan --safe-mode"),
                &plan
            ),
            words("--safe-mode")
        );
        // another mode, no config and an unreadable config drop nothing
        assert_eq!(drop_repeated_defaults(claude(), &flags, &plan), flags);
        assert_eq!(
            drop_repeated_defaults(claude(), &flags, &ConfigAnswer::Absent),
            flags
        );
        assert_eq!(
            drop_repeated_defaults(claude(), &flags, &ConfigAnswer::Unreadable),
            flags
        );
    }

    #[test]
    fn the_config_default_is_read_by_its_dotted_key_and_a_bad_file_is_unreadable() {
        let key = "permissions.defaultMode";
        assert_eq!(
            config_answer_from_json(
                Some(r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#),
                key
            ),
            ConfigAnswer::Value("bypassPermissions".into())
        );
        assert_eq!(
            config_answer_from_json(Some(r#"{"permissions":{}}"#), key),
            ConfigAnswer::Absent
        );
        assert_eq!(config_answer_from_json(None, key), ConfigAnswer::Absent);
        assert_eq!(
            config_answer_from_json(Some("{ not json"), key),
            ConfigAnswer::Unreadable
        );
        assert_eq!(
            config_answer_from_json(Some(r#"{"permissions":{"defaultMode":3}}"#), key),
            ConfigAnswer::Unreadable
        );
    }

    #[test]
    fn the_report_says_when_a_pane_resumes_in_bypass() {
        let none = ConfigAnswer::Absent;
        assert_eq!(
            bypass_reason(claude(), &words("--dangerously-skip-permissions"), &none),
            Some("--dangerously-skip-permissions".into())
        );
        assert_eq!(
            bypass_reason(
                claude(),
                &words("--permission-mode bypassPermissions"),
                &none
            ),
            Some("--permission-mode bypassPermissions".into())
        );
        let bypassing = ConfigAnswer::Value("bypassPermissions".into());
        assert!(bypass_reason(claude(), &[], &bypassing)
            .unwrap()
            .contains("configured default"));
        // a kept flag that sets another mode wins over the default
        assert_eq!(
            bypass_reason(claude(), &words("--permission-mode plan"), &bypassing),
            None
        );
        assert_eq!(bypass_reason(claude(), &[], &none), None);
    }

    #[test]
    fn a_headless_claude_is_recognised() {
        assert!(is_headless(claude(), &words("-p hello")));
        assert!(is_headless(claude(), &words("--model opus --print")));
        assert!(!is_headless(claude(), &words("--resume x")));
        assert!(!is_headless(claude(), &words("-- -p")));
    }

    #[test]
    fn a_bare_name_resume_line_with_an_id_runs() {
        assert_eq!(
            judge(&format!("claude --resume {}", ID)),
            Ok(ResumeLine {
                kind: "claude",
                session_id: ID.into(),
                flags: vec![],
            })
        );
        let with_flags = judge(&format!("claude --resume {} --permission-mode plan", ID)).unwrap();
        assert_eq!(with_flags.flags, words("--permission-mode plan"));
    }

    #[test]
    fn a_recorded_path_runs_only_when_it_is_command_v() {
        assert!(judge(&format!("/usr/bin/claude --resume {}", ID)).is_ok());
        assert_eq!(
            judge(&format!("/any/dir/claude --resume {}", ID)),
            Err(NotRun::UntrustedPath {
                program: "/any/dir/claude".into(),
                found: Some("/usr/bin/claude".into()),
            })
        );
        let not_found = judge_resume_words(
            &words(&format!("./bin/claude --resume {}", ID)),
            &|_| None,
            &never_same,
        );
        assert!(matches!(
            not_found,
            Err(NotRun::UntrustedPath { found: None, .. })
        ));
        // a path naming the same file as the one found is the same program
        let symlinked = judge_resume_words(
            &words(&format!("/home/u/bin/claude --resume {}", ID)),
            &found_at("/usr/bin/claude"),
            &|a, b| a == "/usr/bin/claude" && b == "/home/u/bin/claude",
        );
        assert!(symlinked.is_ok());
    }

    #[test]
    fn an_id_of_the_wrong_shape_is_not_run() {
        assert_eq!(
            judge("claude --resume not-a-uuid"),
            Err(NotRun::IdShape("not-a-uuid".into()))
        );
        assert!(judge("codex resume 0b8c3c2e-5d3f-4a63-9a57-1f2e3d4c5b6a").is_ok());
        assert!(matches!(
            judge("codex resume ../../etc"),
            Err(NotRun::IdShape(_))
        ));
    }

    #[test]
    fn the_picker_form_stays_prefilled() {
        assert_eq!(judge("claude --resume"), Err(NotRun::NoSessionId));
        assert_eq!(judge("claude"), Err(NotRun::NoSessionId));
        assert_eq!(judge("codex resume"), Err(NotRun::NoSessionId));
        assert_eq!(
            judge("claude --resume --dangerously-skip-permissions"),
            Err(NotRun::NoSessionId)
        );
        assert_eq!(judge("opencode"), Err(NotRun::NoSessionId));
    }

    #[test]
    fn any_word_beyond_the_kept_flags_is_not_run() {
        assert_eq!(
            judge(&format!("claude --resume {} --settings x.json", ID)),
            Err(NotRun::UnexpectedWord("--settings".into()))
        );
        assert_eq!(
            judge(&format!("claude --resume {} fix", ID)),
            Err(NotRun::UnexpectedWord("fix".into()))
        );
        assert!(matches!(
            judge(&format!("claude --continue {}", ID)),
            Err(NotRun::NoSessionId)
        ));
        assert!(matches!(judge("bash -c x"), Err(NotRun::NotAHarness(_))));
    }

    #[test]
    fn a_line_with_a_quote_or_operator_is_not_plain() {
        assert_eq!(
            plain_words(&format!("claude --resume {}", ID)).unwrap(),
            words(&format!("claude --resume {}", ID))
        );
        for line in [
            "claude --resume 'x'",
            "claude --resume x; rm -rf y",
            "claude --resume $(id)",
            "claude --resume x\n",
        ] {
            assert_eq!(plain_words(line), Err(NotRun::NotPlain), "{:?}", line);
        }
    }

    #[test]
    fn opencode_ids_have_their_own_shape() {
        let opencode = harness_of_kind("opencode").unwrap();
        let pattern = opencode.session_id_pattern.unwrap();
        assert!(pattern.matches("ses_3f9a8b7c6d5e4f3a2b1c0dXy"));
        assert!(!pattern.matches("ses_short"));
        assert!(!pattern.matches("ses_3f9a8b7c6d5e4f3a2b1c/../x"));
    }

    #[test]
    fn the_command_line_beats_the_config_and_the_default_is_on() {
        assert!(relaunch_wanted(None, None));
        assert!(!relaunch_wanted(None, Some(false)));
        assert!(relaunch_wanted(Some(true), Some(false)));
        assert!(!relaunch_wanted(Some(false), Some(true)));
    }
}
