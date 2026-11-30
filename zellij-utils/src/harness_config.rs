//! The harness table as config: `harness "<kind>" { ... }` blocks over the built-in rows.
//!
//! The built-in rows ([`BUILTIN_HARNESSES`], [`BUILTIN_AGENT_RESUMES`]) are the defaults. A config
//! block whose kind is a built-in one changes that row: each child it gives replaces that one
//! field, and every field it leaves out keeps the built-in value. A block of a new kind adds a
//! row, matched BEFORE the built-in rows, so a config row can claim a command a built-in row also
//! matches.
//!
//! ```kdl
//! harness "quill" {
//!     match "quill" "quill-cli"
//!     id_env "AGENT_SESSION_ID" "QUILL_SESSION_ID"
//!     id_pattern "token" prefix="qs_" min=20 max=40
//!     session_source "open-file" pattern="sessions/{}.lock"
//!     resume_args "--session" "{}"
//!     picker_args "--pick"
//!     session_word "--session" "required"
//!     session_word "--pick"
//!     id_words "--session"
//!     keep_flag "--yolo" bypass=true
//!     keep_flag "--mode" short="-m" bypass="unsafe" repeats_default=true {
//!         one_of "safe" "fast" "unsafe"
//!     }
//!     config_default file=".quill/settings.json" key="permissions.mode" bypass_value="unsafe"
//!     headless "-p" "--print"
//!     quit "/exit"
//! }
//! ```
//!
//! Every reader reads one process-wide table through [`table`]: detection
//! ([`crate::agent_detect::harnesses`]) and resume
//! ([`crate::resurrect_command_hints::agent_resume_of_kind`]) alike. The CLI installs it from its
//! own config once it has read it, and the server on its first client and on every config
//! reload, with [`install`].
//!
//! The rows keep their `&'static` fields: a config row's strings are leaked into the table it is
//! installed in. A table is only built when the config's blocks differ from the ones installed,
//! so a reload that changes nothing leaks nothing, and each distinct config leaks a few hundred
//! bytes once.

use std::cell::Cell;
use std::sync::{OnceLock, RwLock};

use kdl::{KdlDocument, KdlEntry, KdlNode, KdlValue};
use serde::{Deserialize, Serialize};

use crate::agent_detect::{
    AgentHarness, Bypass, ConfigDefault, FlagValue, HarnessOrigin, HarnessSessionSource, KeepFlag,
    RepeatsDefault, SessionIdPattern, AGENT_SESSION_ID, BUILTIN_HARNESSES,
};
use crate::input::config::ConfigError;
use crate::kdl::unknown::note_unknown;
use crate::resurrect_command_hints::{
    AgentResume, SessionValue, BUILTIN_AGENT_RESUMES, HINT_PLACEHOLDER,
};

/// agy's built-in row, written as a config block. A config that holds it changes nothing; a
/// build without agy's row gets the same row from it. The tests hold the two to each other.
pub const AGY_AS_CONFIG: &str = r#"harness "agy" {
    match "agy" "antigravity"
    id_env "AGENT_SESSION_ID"
    id_pattern "uuid"
    session_source "open-file" pattern="presence/{}.lock"
    resume_args "--conversation" "{}"
    picker_args
    session_word "--continue"
    session_word "-c"
    session_word "--conversation" "required"
    session_word "--resume" "required"
    session_word "-r" "required"
    id_words "--conversation" "--resume" "-r"
    headless "-p" "--print"
    quit "/exit"
}"#;

/// One `harness` block, as the config wrote it. `None` is a field the block left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessConfig {
    pub kind: String,
    pub match_commands: Option<Vec<String>>,
    pub identity_env: Option<Vec<String>>,
    pub id_pattern: Option<IdPatternConfig>,
    pub session_source: Option<SessionSourceConfig>,
    pub resume_args: Option<Vec<String>>,
    pub picker_args: Option<Vec<String>>,
    pub session_words: Option<Vec<(String, SessionValueConfig)>>,
    pub id_words: Option<Vec<String>>,
    pub keep_flags: Option<Vec<KeepFlagConfig>>,
    pub config_default: Option<ConfigDefaultConfig>,
    pub headless_words: Option<Vec<String>>,
    pub quit_input: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdPatternConfig {
    Uuid,
    Token {
        prefix: String,
        min: usize,
        max: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionSourceConfig {
    Env,
    Argv,
    OpenFile { pattern: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionValueConfig {
    None,
    Optional,
    Required,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeepFlagConfig {
    pub flag: String,
    pub short: Option<String>,
    pub value: FlagValueConfig,
    pub bypass: BypassConfig,
    pub repeats_default: RepeatsDefaultConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlagValueConfig {
    None,
    OneOf(Vec<String>),
    ListOf(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BypassConfig {
    No,
    Always,
    WithValue(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepeatsDefaultConfig {
    Never,
    WhenConfigIs(String),
    WhenValueIsConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigDefaultConfig {
    pub file: String,
    pub key: String,
    pub bypass_value: Option<String>,
}

/// The merged table: every harness row, and every resume row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessTable {
    pub harnesses: Vec<AgentHarness>,
    pub resumes: Vec<AgentResume>,
}

struct Installed {
    table: &'static HarnessTable,
    rows: Vec<HarnessConfig>,
}

static INSTALLED: RwLock<Option<Installed>> = RwLock::new(None);
static BUILTIN: OnceLock<&'static HarnessTable> = OnceLock::new();

thread_local! {
    static OVERRIDE: Cell<Option<&'static HarnessTable>> = const { Cell::new(None) };
}

/// The table every reader reads: the one [`install`]ed last, or the built-in rows.
pub fn table() -> &'static HarnessTable {
    if let Some(table) = OVERRIDE.with(Cell::get) {
        return table;
    }
    if let Some(table) = INSTALLED
        .read()
        .ok()
        .and_then(|installed| installed.as_ref().map(|installed| installed.table))
    {
        return table;
    }
    builtin_table()
}

/// The built-in rows with no config applied.
pub fn builtin_table() -> &'static HarnessTable {
    BUILTIN.get_or_init(|| leak_table(build(BUILTIN_HARNESSES, BUILTIN_AGENT_RESUMES, &[])))
}

/// Make `rows` the config every reader in this process sees. A call with the rows already
/// installed does nothing.
pub fn install(rows: &[HarnessConfig]) {
    let Ok(mut installed) = INSTALLED.write() else {
        return;
    };
    let unchanged = match installed.as_ref() {
        Some(installed) => installed.rows == rows,
        None => rows.is_empty(),
    };
    if unchanged {
        return;
    }
    let table = if rows.is_empty() {
        builtin_table()
    } else {
        leak_table(build(BUILTIN_HARNESSES, BUILTIN_AGENT_RESUMES, rows))
    };
    *installed = Some(Installed {
        table,
        rows: rows.to_vec(),
    });
}

/// Run `f` with `table` as this thread's table. For tests: [`install`] is process-wide, and
/// tests on other threads read the same table.
pub fn with_table<R>(table: &'static HarnessTable, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<&'static HarnessTable>);
    impl Drop for Restore {
        fn drop(&mut self) {
            OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(OVERRIDE.with(|cell| cell.replace(Some(table))));
    f()
}

/// `table`, kept for the life of the process.
pub fn leak_table(table: HarnessTable) -> &'static HarnessTable {
    Box::leak(Box::new(table))
}

/// Each row of `table` and where it came from, in match order: `setup --harness-map` and
/// `setup --check` print it.
pub fn origins(table: &HarnessTable) -> Vec<(&'static str, HarnessOrigin)> {
    table
        .harnesses
        .iter()
        .map(|harness| (harness.kind, harness.origin))
        .collect()
}

/// `rows` applied over `builtins` and `builtin_resumes`. Pure, so a test can build a table from
/// any set of built-in rows.
pub fn build(
    builtins: &[AgentHarness],
    builtin_resumes: &[AgentResume],
    rows: &[HarnessConfig],
) -> HarnessTable {
    let mut harnesses: Vec<AgentHarness> = builtins.to_vec();
    let mut resumes: Vec<AgentResume> = builtin_resumes.to_vec();
    let mut added: Vec<AgentHarness> = Vec::new();
    let mut added_resumes: Vec<AgentResume> = Vec::new();
    for row in rows {
        if let Some(position) = harnesses.iter().position(|h| h.kind == row.kind) {
            let changed = apply(row, &harnesses[position]);
            harnesses[position] = AgentHarness {
                origin: HarnessOrigin::BuiltInChangedByConfig,
                ..changed
            };
            let kind = harnesses[position].kind;
            let resume_position = resumes.iter().position(|r| r.kind == kind);
            match (
                resume_position,
                merged_resume(row, kind, resume_position.map(|p| &resumes[p])),
            ) {
                (Some(position), Some(resume)) => resumes[position] = resume,
                (None, Some(resume)) => resumes.push(resume),
                _ => {},
            }
        } else {
            let base = new_row(&row.kind);
            let harness = AgentHarness {
                origin: HarnessOrigin::Config,
                ..apply(row, &base)
            };
            if let Some(resume) = merged_resume(row, harness.kind, None) {
                added_resumes.push(resume);
            }
            added.push(harness);
        }
    }
    added.extend(harnesses);
    added_resumes.extend(resumes);
    HarnessTable {
        harnesses: added,
        resumes: added_resumes,
    }
}

/// The row a new kind starts from: matched by its own name, its id read from the shared variable.
fn new_row(kind: &str) -> AgentHarness {
    let kind = leak(kind);
    AgentHarness {
        kind,
        match_commands: Box::leak(vec![kind].into_boxed_slice()),
        identity_env: &[AGENT_SESSION_ID],
        session_id_pattern: None,
        keep_flags: &[],
        config_default: None,
        headless_words: &[],
        quit_input: None,
        session_source: None,
        origin: HarnessOrigin::Config,
    }
}

/// `base` with every field `row` gives replaced.
fn apply(row: &HarnessConfig, base: &AgentHarness) -> AgentHarness {
    let mut harness = base.clone();
    if let Some(words) = &row.match_commands {
        harness.match_commands = leak_list(words);
    }
    if let Some(names) = &row.identity_env {
        harness.identity_env = leak_list(names);
    }
    if let Some(pattern) = &row.id_pattern {
        harness.session_id_pattern = Some(match pattern {
            IdPatternConfig::Uuid => SessionIdPattern::Uuid,
            IdPatternConfig::Token { prefix, min, max } => SessionIdPattern::Token {
                prefix: leak(prefix),
                min: *min,
                max: *max,
            },
        });
    }
    if let Some(source) = &row.session_source {
        harness.session_source = Some(match source {
            SessionSourceConfig::Env => HarnessSessionSource::Env,
            SessionSourceConfig::Argv => HarnessSessionSource::Argv,
            SessionSourceConfig::OpenFile { pattern } => {
                HarnessSessionSource::OpenFile(leak(pattern))
            },
        });
    }
    if let Some(flags) = &row.keep_flags {
        let flags: Vec<KeepFlag> = flags.iter().map(keep_flag).collect();
        harness.keep_flags = Box::leak(flags.into_boxed_slice());
    }
    if let Some(probe) = &row.config_default {
        harness.config_default = Some(ConfigDefault {
            file: leak(&probe.file),
            key: leak(&probe.key),
            bypass_value: probe.bypass_value.as_deref().map(leak),
        });
    }
    if let Some(words) = &row.headless_words {
        harness.headless_words = leak_list(words);
    }
    if let Some(quit) = &row.quit_input {
        harness.quit_input = Some(leak(quit));
    }
    harness
}

fn keep_flag(flag: &KeepFlagConfig) -> KeepFlag {
    KeepFlag {
        flag: leak(&flag.flag),
        short: flag.short.as_deref().map(leak),
        value: match &flag.value {
            FlagValueConfig::None => FlagValue::None,
            FlagValueConfig::OneOf(values) => FlagValue::OneOf(leak_list(values)),
            FlagValueConfig::ListOf(values) => FlagValue::ListOf(leak_list(values)),
        },
        bypass: match &flag.bypass {
            BypassConfig::No => Bypass::No,
            BypassConfig::Always => Bypass::Always,
            BypassConfig::WithValue(value) => Bypass::WithValue(leak(value)),
        },
        repeats_default: match &flag.repeats_default {
            RepeatsDefaultConfig::Never => RepeatsDefault::Never,
            RepeatsDefaultConfig::WhenConfigIs(value) => RepeatsDefault::WhenConfigIs(leak(value)),
            RepeatsDefaultConfig::WhenValueIsConfig => RepeatsDefault::WhenValueIsConfig,
        },
    }
}

/// The resume row of `kind`: `base` with every resume field `row` gives replaced. `None` when
/// neither names `resume_args`: such a harness is detected and never resumed by id.
///
/// A row of a new kind that leaves out `session_word` or `id_words` gets them from its
/// `resume_args` and `picker_args`: the word before `{}` is the id word, and it takes a value,
/// optional when the picker is that same word bare.
fn merged_resume(
    row: &HarnessConfig,
    kind: &'static str,
    base: Option<&AgentResume>,
) -> Option<AgentResume> {
    let session_args: &'static [&'static str] = match (&row.resume_args, base) {
        (Some(args), _) => leak_list(args),
        (None, Some(base)) => base.session_args,
        (None, None) => return None,
    };
    let picker_args: &'static [&'static str] = match (&row.picker_args, base) {
        (Some(args), _) => leak_list(args),
        (None, Some(base)) => base.picker_args,
        (None, None) => &[],
    };
    let id_word = session_args
        .iter()
        .position(|word| *word == HINT_PLACEHOLDER)
        .and_then(|position| position.checked_sub(1))
        .map(|position| session_args[position]);
    let id_words: &'static [&'static str] = match (&row.id_words, base) {
        (Some(words), _) => leak_list(words),
        (None, Some(base)) => base.id_words,
        (None, None) => Box::leak(id_word.into_iter().collect::<Vec<_>>().into_boxed_slice()),
    };
    let session_words: &'static [(&'static str, SessionValue)] = match (&row.session_words, base) {
        (Some(words), _) => Box::leak(
            words
                .iter()
                .map(|(word, value)| (leak(word), session_value(*value)))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        ),
        (None, Some(base)) => base.session_words,
        (None, None) => {
            let picker = picker_args.first().copied();
            let mut words = Vec::new();
            if let Some(id_word) = id_word {
                let value = if picker == Some(id_word) {
                    SessionValue::Optional
                } else {
                    SessionValue::Required
                };
                words.push((id_word, value));
            }
            if let Some(picker) = picker.filter(|picker| Some(*picker) != id_word) {
                words.push((picker, SessionValue::None));
            }
            Box::leak(words.into_boxed_slice())
        },
    };
    Some(AgentResume {
        kind,
        picker_args,
        session_args,
        session_words,
        id_words,
    })
}

fn session_value(value: SessionValueConfig) -> SessionValue {
    match value {
        SessionValueConfig::None => SessionValue::None,
        SessionValueConfig::Optional => SessionValue::Optional,
        SessionValueConfig::Required => SessionValue::Required,
    }
}

fn leak(text: &str) -> &'static str {
    Box::leak(text.to_owned().into_boxed_str())
}

fn leak_list(words: &[String]) -> &'static [&'static str] {
    Box::leak(
        words
            .iter()
            .map(|word| leak(word))
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    )
}

/// Every child a `harness` block may hold.
const KNOWN_ENTRIES: &[&str] = &[
    "match",
    "id_env",
    "id_pattern",
    "session_source",
    "resume_args",
    "picker_args",
    "session_word",
    "id_words",
    "keep_flag",
    "config_default",
    "headless",
    "quit",
];

/// Every `harness` block in `document`, in order. A later block of the same kind replaces an
/// earlier one. `None` when the document holds none.
///
/// A child this build does not know, and a value of `id_pattern`, `session_source` or
/// `session_word` it does not know, is noted and skipped, like every other config surface. A
/// known child with the wrong type of value fails the config.
pub fn harnesses_from_kdl(
    document: &KdlDocument,
) -> Result<Option<Vec<HarnessConfig>>, ConfigError> {
    let mut rows: Vec<HarnessConfig> = Vec::new();
    let mut any = false;
    for node in document
        .nodes()
        .iter()
        .filter(|node| node.name().value() == "harness")
    {
        any = true;
        let row = harness_from_kdl(node)?;
        rows.retain(|earlier| earlier.kind != row.kind);
        rows.push(row);
    }
    Ok(any.then_some(rows))
}

fn error(node: &KdlNode, message: String) -> ConfigError {
    ConfigError::new_kdl_error(message, node.span().offset(), node.span().len())
}

/// The positional string arguments of `node`; any other positional value is an error.
fn strings(node: &KdlNode, kind: &str) -> Result<Vec<String>, ConfigError> {
    node.entries()
        .iter()
        .filter(|entry| entry.name().is_none())
        .map(|entry| {
            entry.value().as_string().map(str::to_owned).ok_or_else(|| {
                error(
                    node,
                    format!(
                        "harness {:?}: {} takes only strings",
                        kind,
                        node.name().value()
                    ),
                )
            })
        })
        .collect()
}

fn property<'a>(node: &'a KdlNode, name: &str) -> Option<&'a KdlEntry> {
    node.entries()
        .iter()
        .find(|entry| entry.name().map_or(false, |n| n.value() == name))
}

fn string_property(node: &KdlNode, name: &str, kind: &str) -> Result<Option<String>, ConfigError> {
    match property(node, name) {
        None => Ok(None),
        Some(entry) => entry
            .value()
            .as_string()
            .map(|value| Some(value.to_owned()))
            .ok_or_else(|| {
                error(
                    node,
                    format!(
                        "harness {:?}: {} {}= takes a string",
                        kind,
                        node.name().value(),
                        name
                    ),
                )
            }),
    }
}

fn count_property(node: &KdlNode, name: &str, kind: &str) -> Result<usize, ConfigError> {
    property(node, name)
        .and_then(|entry| entry.value().as_i64())
        .and_then(|value| usize::try_from(value).ok())
        .ok_or_else(|| {
            error(
                node,
                format!(
                    "harness {:?}: {} needs {}= as a number",
                    kind,
                    node.name().value(),
                    name
                ),
            )
        })
}

fn harness_from_kdl(node: &KdlNode) -> Result<HarnessConfig, ConfigError> {
    let kind = node
        .entries()
        .iter()
        .find(|entry| entry.name().is_none())
        .and_then(|entry| entry.value().as_string())
        .filter(|kind| !kind.is_empty())
        .ok_or_else(|| {
            error(
                node,
                "harness needs a kind: harness \"<kind>\" { ... }".into(),
            )
        })?
        .to_owned();
    let mut row = HarnessConfig {
        kind: kind.clone(),
        ..Default::default()
    };
    let Some(children) = node.children() else {
        return Ok(row);
    };
    for child in children.nodes() {
        let name = child.name().value();
        if !KNOWN_ENTRIES.contains(&name) {
            note_unknown(
                child.span().offset(),
                format!(
                    "unknown harness entry {:?} in harness {:?}, ignored",
                    name, kind
                ),
            );
            continue;
        }
        match name {
            "match" => row.match_commands = Some(non_empty(child, &kind)?),
            "id_env" => row.identity_env = Some(non_empty(child, &kind)?),
            "resume_args" => {
                let args = non_empty(child, &kind)?;
                if args
                    .iter()
                    .filter(|arg| arg.contains(HINT_PLACEHOLDER))
                    .count()
                    > 1
                {
                    return Err(error(
                        child,
                        format!("harness {:?}: resume_args holds {{}} more than once", kind),
                    ));
                }
                row.resume_args = Some(args);
            },
            "picker_args" => row.picker_args = Some(strings(child, &kind)?),
            "id_words" => row.id_words = Some(strings(child, &kind)?),
            "headless" => row.headless_words = Some(strings(child, &kind)?),
            "quit" => {
                row.quit_input =
                    Some(strings(child, &kind)?.into_iter().next().ok_or_else(|| {
                        error(child, format!("harness {:?}: quit needs a string", kind))
                    })?)
            },
            "id_pattern" => {
                let words = strings(child, &kind)?;
                match words.first().map(String::as_str) {
                    Some("uuid") => row.id_pattern = Some(IdPatternConfig::Uuid),
                    Some("token") => {
                        row.id_pattern = Some(IdPatternConfig::Token {
                            prefix: string_property(child, "prefix", &kind)?.unwrap_or_default(),
                            min: count_property(child, "min", &kind)?,
                            max: count_property(child, "max", &kind)?,
                        })
                    },
                    other => note_unknown(
                        child.span().offset(),
                        format!(
                            "unknown id_pattern {:?} in harness {:?}, ignored (expected uuid or token)",
                            other.unwrap_or(""),
                            kind
                        ),
                    ),
                }
            },
            "session_source" => {
                let words = strings(child, &kind)?;
                match words.first().map(String::as_str) {
                    Some("env") => row.session_source = Some(SessionSourceConfig::Env),
                    Some("argv") => row.session_source = Some(SessionSourceConfig::Argv),
                    Some("open-file") => {
                        let pattern =
                            string_property(child, "pattern", &kind)?.ok_or_else(|| {
                                error(
                                    child,
                                    format!(
                                        "harness {:?}: session_source \"open-file\" needs pattern=",
                                        kind
                                    ),
                                )
                            })?;
                        if pattern.matches(HINT_PLACEHOLDER).count() != 1 {
                            return Err(error(
                                child,
                                format!(
                                    "harness {:?}: an open-file pattern holds {{}} exactly once, \
                                     where the session id is: \"presence/{{}}.lock\"",
                                    kind
                                ),
                            ));
                        }
                        row.session_source = Some(SessionSourceConfig::OpenFile { pattern });
                    },
                    other => note_unknown(
                        child.span().offset(),
                        format!(
                            "unknown session_source {:?} in harness {:?}, ignored (expected env, \
                             argv or open-file)",
                            other.unwrap_or(""),
                            kind
                        ),
                    ),
                }
            },
            "session_word" => {
                let words = strings(child, &kind)?;
                let Some(word) = words.first() else {
                    return Err(error(
                        child,
                        format!("harness {:?}: session_word needs a word", kind),
                    ));
                };
                let value = match words.get(1).map(String::as_str) {
                    None | Some("none") => SessionValueConfig::None,
                    Some("optional") => SessionValueConfig::Optional,
                    Some("required") => SessionValueConfig::Required,
                    Some(other) => {
                        note_unknown(
                            child.span().offset(),
                            format!(
                                "unknown session_word value {:?} in harness {:?}, ignored \
                                 (expected none, optional or required)",
                                other, kind
                            ),
                        );
                        continue;
                    },
                };
                row.session_words
                    .get_or_insert_with(Vec::new)
                    .push((word.clone(), value));
            },
            "keep_flag" => {
                let flag = keep_flag_from_kdl(child, &kind)?;
                row.keep_flags.get_or_insert_with(Vec::new).push(flag);
            },
            "config_default" => {
                let missing = |name: &str| {
                    error(
                        child,
                        format!("harness {:?}: config_default needs {}=", kind, name),
                    )
                };
                row.config_default = Some(ConfigDefaultConfig {
                    file: string_property(child, "file", &kind)?.ok_or_else(|| missing("file"))?,
                    key: string_property(child, "key", &kind)?.ok_or_else(|| missing("key"))?,
                    bypass_value: string_property(child, "bypass_value", &kind)?,
                });
            },
            // unreachable: KNOWN_ENTRIES above lists exactly these names
            _ => {},
        }
    }
    Ok(row)
}

fn non_empty(node: &KdlNode, kind: &str) -> Result<Vec<String>, ConfigError> {
    let words = strings(node, kind)?;
    if words.is_empty() {
        return Err(error(
            node,
            format!("harness {:?}: {} needs a value", kind, node.name().value()),
        ));
    }
    Ok(words)
}

fn keep_flag_from_kdl(node: &KdlNode, kind: &str) -> Result<KeepFlagConfig, ConfigError> {
    let flag = strings(node, kind)?
        .into_iter()
        .next()
        .ok_or_else(|| error(node, format!("harness {:?}: keep_flag needs a flag", kind)))?;
    let bypass = match property(node, "bypass").map(|entry| entry.value()) {
        None | Some(KdlValue::Bool(false)) => BypassConfig::No,
        Some(KdlValue::Bool(true)) => BypassConfig::Always,
        Some(value) => match value.as_string() {
            Some(value) => BypassConfig::WithValue(value.to_owned()),
            None => {
                return Err(error(
                    node,
                    format!(
                        "harness {:?}: keep_flag bypass= is true or the value that bypasses",
                        kind
                    ),
                ))
            },
        },
    };
    let repeats_default = match property(node, "repeats_default").map(|entry| entry.value()) {
        None | Some(KdlValue::Bool(false)) => RepeatsDefaultConfig::Never,
        Some(KdlValue::Bool(true)) => RepeatsDefaultConfig::WhenValueIsConfig,
        Some(value) => match value.as_string() {
            Some(value) => RepeatsDefaultConfig::WhenConfigIs(value.to_owned()),
            None => {
                return Err(error(
                    node,
                    format!(
                        "harness {:?}: keep_flag repeats_default= is true or a config value",
                        kind
                    ),
                ))
            },
        },
    };
    let mut value = FlagValueConfig::None;
    if let Some(children) = node.children() {
        for child in children.nodes() {
            match child.name().value() {
                "one_of" => value = FlagValueConfig::OneOf(non_empty(child, kind)?),
                "list_of" => value = FlagValueConfig::ListOf(non_empty(child, kind)?),
                other => note_unknown(
                    child.span().offset(),
                    format!(
                        "unknown keep_flag entry {:?} in harness {:?}, ignored (expected one_of \
                         or list_of)",
                        other, kind
                    ),
                ),
            }
        }
    }
    Ok(KeepFlagConfig {
        flag,
        short: string_property(node, "short", kind)?,
        value,
        bypass,
        repeats_default,
    })
}

/// The `harness` blocks of `rows`, as the config writes them.
pub fn harnesses_to_kdl(rows: &[HarnessConfig]) -> Vec<KdlNode> {
    fn words(name: &str, words: &[String]) -> KdlNode {
        let mut node = KdlNode::new(name);
        for word in words {
            node.push(KdlValue::String(word.clone()));
        }
        node
    }
    rows.iter()
        .map(|row| {
            let mut node = KdlNode::new("harness");
            node.push(KdlValue::String(row.kind.clone()));
            let mut children = KdlDocument::new();
            let nodes = children.nodes_mut();
            if let Some(list) = &row.match_commands {
                nodes.push(words("match", list));
            }
            if let Some(list) = &row.identity_env {
                nodes.push(words("id_env", list));
            }
            match &row.id_pattern {
                Some(IdPatternConfig::Uuid) => nodes.push(words("id_pattern", &["uuid".into()])),
                Some(IdPatternConfig::Token { prefix, min, max }) => {
                    let mut child = words("id_pattern", &["token".into()]);
                    child.push(("prefix", KdlValue::String(prefix.clone())));
                    child.push(("min", KdlValue::Base10(*min as i64)));
                    child.push(("max", KdlValue::Base10(*max as i64)));
                    nodes.push(child);
                },
                None => {},
            }
            match &row.session_source {
                Some(SessionSourceConfig::Env) => {
                    nodes.push(words("session_source", &["env".into()]))
                },
                Some(SessionSourceConfig::Argv) => {
                    nodes.push(words("session_source", &["argv".into()]))
                },
                Some(SessionSourceConfig::OpenFile { pattern }) => {
                    let mut child = words("session_source", &["open-file".into()]);
                    child.push(("pattern", KdlValue::String(pattern.clone())));
                    nodes.push(child);
                },
                None => {},
            }
            if let Some(list) = &row.resume_args {
                nodes.push(words("resume_args", list));
            }
            if let Some(list) = &row.picker_args {
                nodes.push(words("picker_args", list));
            }
            for (word, value) in row.session_words.iter().flatten() {
                let value = match value {
                    SessionValueConfig::None => "none",
                    SessionValueConfig::Optional => "optional",
                    SessionValueConfig::Required => "required",
                };
                nodes.push(words("session_word", &[word.clone(), value.into()]));
            }
            if let Some(list) = &row.id_words {
                nodes.push(words("id_words", list));
            }
            for flag in row.keep_flags.iter().flatten() {
                let mut child = words("keep_flag", &[flag.flag.clone()]);
                if let Some(short) = &flag.short {
                    child.push(("short", KdlValue::String(short.clone())));
                }
                match &flag.bypass {
                    BypassConfig::No => {},
                    BypassConfig::Always => child.push(("bypass", KdlValue::Bool(true))),
                    BypassConfig::WithValue(value) => {
                        child.push(("bypass", KdlValue::String(value.clone())))
                    },
                }
                match &flag.repeats_default {
                    RepeatsDefaultConfig::Never => {},
                    RepeatsDefaultConfig::WhenValueIsConfig => {
                        child.push(("repeats_default", KdlValue::Bool(true)))
                    },
                    RepeatsDefaultConfig::WhenConfigIs(value) => {
                        child.push(("repeats_default", KdlValue::String(value.clone())))
                    },
                }
                let values = match &flag.value {
                    FlagValueConfig::None => None,
                    FlagValueConfig::OneOf(values) => Some(words("one_of", values)),
                    FlagValueConfig::ListOf(values) => Some(words("list_of", values)),
                };
                if let Some(values) = values {
                    let mut grandchildren = KdlDocument::new();
                    grandchildren.nodes_mut().push(values);
                    child.set_children(grandchildren);
                }
                nodes.push(child);
            }
            if let Some(probe) = &row.config_default {
                let mut child = KdlNode::new("config_default");
                child.push(("file", KdlValue::String(probe.file.clone())));
                child.push(("key", KdlValue::String(probe.key.clone())));
                if let Some(bypass_value) = &probe.bypass_value {
                    child.push(("bypass_value", KdlValue::String(bypass_value.clone())));
                }
                nodes.push(child);
            }
            if let Some(list) = &row.headless_words {
                nodes.push(words("headless", list));
            }
            if let Some(quit) = &row.quit_input {
                nodes.push(words("quit", &[quit.clone()]));
            }
            node.set_children(children);
            node
        })
        .collect()
}

#[cfg(test)]
#[path = "./unit/harness_config_tests.rs"]
mod harness_config_tests;
