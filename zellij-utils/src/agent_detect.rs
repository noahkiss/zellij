    /// What a session id of this harness looks like. A restart relaunches a restored pane only
    /// when its resume line names an id that matches; `None` means it never relaunches one, and
    /// the pane stays prefilled. How a session is resumed by id is the harness's row in
    pub session_id_pattern: Option<SessionIdPattern>,
    /// The launch flags a recorded resume line keeps, read from the live argv. Every other word
    /// is dropped: a flag not listed here, its value, and any positional word. Only a flag with no
    /// value or with a value from a fixed list is ever listed: never a path or free text.
    pub keep_flags: &'static [KeepFlag],
    /// Where the harness keeps the default that a kept flag may only repeat. A kept flag that
    /// says what this default already says is dropped from the recorded line.
    pub config_default: Option<ConfigDefault>,
    /// Words in the live argv that mean the agent runs headless (`claude -p`): such a pane is
    /// never relaunched.
    pub headless_words: &'static [&'static str],
    /// What to type at the agent's prompt to make it exit cleanly, so its own exit hooks run:
    /// `session restart --quit-agents`. `None` for a harness with no known quit command.
    pub quit_input: Option<&'static str>,
/// The shape of a harness's session id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionIdPattern {
    /// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`, hex digits of either case.
    Uuid,
    /// A fixed prefix, then between `min` and `max` ASCII letters and digits.
    Token {
        prefix: &'static str,
        min: usize,
        max: usize,
    },
}

impl SessionIdPattern {
    /// Whether `id` has this shape.
    pub fn matches(&self, id: &str) -> bool {
        match self {
            SessionIdPattern::Uuid => {
                id.len() == 36
                    && id.char_indices().all(|(i, c)| match i {
                        8 | 13 | 18 | 23 => c == '-',
                        _ => c.is_ascii_hexdigit(),
                    })
            },
            SessionIdPattern::Token { prefix, min, max } => {
                id.strip_prefix(prefix).map_or(false, |rest| {
                    (*min..=*max).contains(&rest.len())
                        && rest.chars().all(|c| c.is_ascii_alphanumeric())
                })
            },
        }
    }
}

/// One launch flag a recorded resume line keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepFlag {
    /// The long spelling, which is the one recorded.
    pub flag: &'static str,
    /// A short spelling that is read as the same flag, recorded as `flag`.
    pub short: Option<&'static str>,
    pub value: FlagValue,
    /// Whether the flag turns off the harness's permission checks. A relaunch says so.
    pub bypass: Bypass,
    /// When the flag only repeats the harness's configured default, and is dropped.
    pub repeats_default: RepeatsDefault,
}

/// The value a kept flag takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagValue {
    /// None: a boolean flag.
    None,
    /// One word, which must be one of these. A flag with any other value is dropped with it.
    OneOf(&'static [&'static str]),
    /// One word of comma-separated items, each one of these.
    ListOf(&'static [&'static str]),
}

/// Whether a kept flag turns off the harness's permission checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bypass {
    No,
    /// The flag itself does.
    Always,
    /// The flag does with this value.
    WithValue(&'static str),
}

/// When a kept flag says only what the harness's configured default already says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatsDefault {
    Never,
    /// A flag with no value, when the configured default is this value.
    WhenConfigIs(&'static str),
    /// A valued flag, when its value is the configured default.
    WhenValueIsConfig,
}

/// A harness's configured default, as one string in a JSON file under the home directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigDefault {
    /// The file, relative to the home directory.
    pub file: &'static str,
    /// The dotted path to a string in it: `permissions.defaultMode`.
    pub key: &'static str,
    /// The value under which the harness runs with no permission checks.
    pub bypass_value: Option<&'static str>,
}

const CLAUDE_KEEP_FLAGS: &[KeepFlag] = &[
    KeepFlag {
        flag: "--dangerously-skip-permissions",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::Always,
        repeats_default: RepeatsDefault::WhenConfigIs("bypassPermissions"),
    },
    KeepFlag {
        flag: "--allow-dangerously-skip-permissions",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--permission-mode",
        short: None,
        value: FlagValue::OneOf(&[
            "acceptEdits",
            "auto",
            "bypassPermissions",
            "manual",
            "dontAsk",
            "plan",
        ]),
        bypass: Bypass::WithValue("bypassPermissions"),
        repeats_default: RepeatsDefault::WhenValueIsConfig,
    },
    KeepFlag {
        flag: "--model",
        short: None,
        value: FlagValue::OneOf(&["fable", "opus", "sonnet", "haiku"]),
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--effort",
        short: None,
        value: FlagValue::OneOf(&["low", "medium", "high", "xhigh", "max"]),
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--safe-mode",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--strict-mcp-config",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--setting-sources",
        short: None,
        value: FlagValue::ListOf(&["user", "project", "local"]),
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
];

const CODEX_KEEP_FLAGS: &[KeepFlag] = &[
    KeepFlag {
        flag: "--dangerously-bypass-approvals-and-sandbox",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::Always,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--sandbox",
        short: Some("-s"),
        value: FlagValue::OneOf(&["read-only", "workspace-write", "danger-full-access"]),
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--ask-for-approval",
        short: Some("-a"),
        value: FlagValue::OneOf(&["untrusted", "on-failure", "on-request", "never"]),
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
    KeepFlag {
        flag: "--search",
        short: None,
        value: FlagValue::None,
        bypass: Bypass::No,
        repeats_default: RepeatsDefault::Never,
    },
];

        session_id_pattern: Some(SessionIdPattern::Uuid),
        keep_flags: CLAUDE_KEEP_FLAGS,
        config_default: Some(ConfigDefault {
            file: ".claude/settings.json",
            key: "permissions.defaultMode",
            bypass_value: Some("bypassPermissions"),
        }),
        headless_words: &["-p", "--print"],
        quit_input: Some("/exit"),
        session_id_pattern: Some(SessionIdPattern::Token {
            prefix: "ses_",
            min: 20,
            max: 40,
        }),
        keep_flags: &[],
        config_default: None,
        headless_words: &["run"],
        quit_input: Some("/exit"),
        session_id_pattern: Some(SessionIdPattern::Uuid),
        keep_flags: CODEX_KEEP_FLAGS,
        config_default: None,
        headless_words: &["exec", "e"],
        quit_input: Some("/quit"),
        session_id_pattern: Some(SessionIdPattern::Uuid),
        keep_flags: &[],
        config_default: None,
        headless_words: &["-p", "--print"],
        quit_input: Some("/quit"),
        session_id_pattern: Some(SessionIdPattern::Uuid),
        keep_flags: &[],
        config_default: None,
        headless_words: &["-p", "--print"],
        quit_input: Some("/exit"),
pub fn harness_of_kind(kind: &str) -> Option<&'static AgentHarness> {
}

