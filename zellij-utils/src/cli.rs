use crate::data::{Direction, InputMode, Resize, UnblockCondition};
use crate::session_events::CliEventType;
use crate::setup::Setup;
use crate::{
    consts::{ZELLIJ_CONFIG_DIR_ENV, ZELLIJ_CONFIG_FILE_ENV},
    input::{
        layout::PluginUserConfiguration,
        options::{Options, PaneFrameStyle},
    },
};
use clap::builder::styling::{AnsiColor, Color, Style, Styles};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;
use url::Url;

const fn ansi(color: AnsiColor) -> Style {
    Style::new().fg_color(Some(Color::Ansi(color)))
}

const CLI_STYLES: Styles = Styles::styled()
    .header(ansi(AnsiColor::Yellow))
    .usage(ansi(AnsiColor::Yellow))
    .literal(ansi(AnsiColor::Green))
    .placeholder(Style::new())
    .error(ansi(AnsiColor::Red))
    .valid(ansi(AnsiColor::Green))
    .invalid(ansi(AnsiColor::Yellow));

fn validate_session(name: &str) -> Result<String, String> {
    // Socket paths are named by a fixed-length session id, not the session name,
    // so the name no longer contributes to the socket-path length limit. The
    // client validates the socket directory's length at startup.
    Ok(name.to_owned())
}

#[derive(Parser, Default, Debug, Clone, Serialize, Deserialize)]
#[clap(
    version = crate::consts::version_long(),
    name = "zellij",
    about = "A terminal workspace with batteries included",
    long_about = "A terminal workspace with batteries included.

`zellij action <verb>` drives a session that is already running - reading it, moving around it, changing it - and `zellij action --help` states the conventions all of those verbs share.

`zellij setup --dump-surface` prints the whole command tree in one call: every command, its flags with their types and defaults, and what it puts on stdout.",
    styles = CLI_STYLES,
    args_override_self = true
)]
pub struct CliArgs {
    /// Maximum panes on screen, caution: opening more panes will close old ones
    #[clap(long, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    pub max_panes: Option<usize>,

    /// Change where zellij looks for plugins
    #[clap(long, value_parser, overrides_with = "data_dir")]
    pub data_dir: Option<PathBuf>,

    /// Run server listening at the specified socket path
    #[clap(long, value_parser, hide = true, overrides_with = "server")]
    pub server: Option<PathBuf>,

    /// Specify name of a new session
    #[clap(long, short, overrides_with = "session", value_parser = validate_session)]
    pub session: Option<String>,

    /// Name of a predefined layout inside the layout directory or the path to a layout file
    /// if inside a session (or using the --session flag) will be added to the session as a new tab
    /// or tabs, otherwise will start a new session
    #[clap(short, long, value_parser, overrides_with = "layout")]
    pub layout: Option<PathBuf>,

    /// Raw KDL layout string to use directly (instead of a file path)
    /// if inside a session (or using the --session flag) will be added to the session as a new tab
    /// or tabs, otherwise will start a new session
    #[clap(long, value_parser, conflicts_with_all = &["layout", "new_session_with_layout"])]
    pub layout_string: Option<String>,

    /// Name of a predefined layout inside the layout directory or the path to a layout file
    /// Will always start a new session, even if inside an existing session
    #[clap(short, long, value_parser, overrides_with = "new_session_with_layout")]
    pub new_session_with_layout: Option<PathBuf>,

    /// Change where zellij looks for the configuration file
    #[clap(short, long, overrides_with = "config", env = ZELLIJ_CONFIG_FILE_ENV, value_parser)]
    pub config: Option<PathBuf>,

    /// Change where zellij looks for the configuration directory
    #[clap(long, overrides_with = "config_dir", env = ZELLIJ_CONFIG_DIR_ENV, value_parser)]
    pub config_dir: Option<PathBuf>,

    #[clap(subcommand)]
    pub command: Option<Command>,

    /// Specify emitting additional debug information
    #[clap(short, long, value_parser)]
    pub debug: bool,

    /// Refuse, with exit code 3, to reach a session served by a different build of zellij instead
    /// of warning. Same as ZELLIJ_STRICT_VERSION=1. `ls`, `kill-session`, `delete-session` and
    /// `session ...` are never refused
    #[clap(long, value_parser)]
    pub strict_version: bool,
}

impl CliArgs {
    pub fn is_setup_clean(&self) -> bool {
        if let Some(Command::Setup(ref setup)) = &self.command {
            if setup.clean {
                return true;
            }
        }
        false
    }
    pub fn options(&self) -> Option<Options> {
        if let Some(Command::Options(options)) = &self.command {
            return Some(options.clone());
        }
        None
    }
    /// The clap command, named after the running distribution rather than after Zellij
    pub fn command_for_distribution() -> clap::Command {
        use clap::CommandFactory;
        let distribution = crate::distribution::distribution();
        let command = CliArgs::command()
            .name(distribution.name)
            .bin_name(distribution.name);
        if distribution.is_stock_zellij() {
            command
        } else {
            static VERSION_STRING: std::sync::OnceLock<String> = std::sync::OnceLock::new();
            let version = VERSION_STRING.get_or_init(|| {
                format!(
                    "{} (zellij {})",
                    distribution.version,
                    crate::consts::VERSION
                )
            });
            command.version(version.as_str())
        }
    }
    pub fn parse_for_distribution() -> Self {
        use clap::FromArgMatches;
        let matches = CliArgs::command_for_distribution().get_matches();
        match CliArgs::from_arg_matches(&matches) {
            Ok(cli_args) => cli_args,
            Err(e) => e.exit(),
        }
    }
}

#[derive(Debug, Subcommand, Clone, Serialize, Deserialize)]
pub enum Command {
    /// Change the behaviour of zellij
    #[clap(name = "options", value_parser)]
    Options(Options),

    /// Setup zellij and check its configuration
    #[clap(name = "setup", value_parser)]
    Setup(Setup),

    /// Run a web server to serve terminal sessions
    #[clap(name = "web", value_parser)]
    Web(WebCli),

    /// Drive a running session: read it, move around it, change it
    ///
    /// `zellij action --help` states the conventions every one of these verbs follows.
    #[clap(visible_alias = "ac")]
    Action {
        /// Answer in JSON instead of the shape this verb prints. It goes BEFORE the verb, because
        /// the seven verbs that were already answering in JSON own the trailing `--json`
        /// themselves - and for those `zellij action --json list-panes` and `zellij action
        /// list-panes --json` are the same call. A verb that reports a record answers one object; one
        /// that reports nothing answers `{}`; a verb that prints a payload refuses, because a
        /// payload has nothing to structure
        #[clap(long)]
        json: bool,

        /// Move the focus at once. From a coding agent, a verb that moves the person's focus
        /// (focus-pane-id, go-to-tab*, go-to-next/previous-tab, move-focus*, focus-next/previous-pane,
        /// and new-pane, new-tab, run or launch-plugin with focus) waits until their typing pauses (`focus_wait_idle`). This skips the wait. It goes
        /// before the verb, like --json; on any other verb it does nothing
        #[clap(long)]
        now: bool,

        #[clap(subcommand)]
        action: Box<CliAction>,
    },

    /// Explore existing zellij sessions
    #[clap(flatten)]
    Sessions(Sessions),

    /// Subscribe to pane render updates (viewport and scrollback)
    #[clap(override_usage(
        "zellij [--session <OTHER SESSION NAME>] subscribe [OPTIONS] --pane-id..."
    ))]
    Subscribe(SubscribeCli),

    #[clap(
        about = "Stream structured session events (pane, tab, focus, mode, client and session changes) as JSON lines",
        override_usage("zellij [--session <OTHER SESSION NAME>] events [OPTIONS]")
    )]
    Events(EventsCli),

    #[clap(
        about = "Show a UI element to the person at the terminal and print their answer (e.g. zellij prompt confirm \"Deploy?\")",
        long_about = "Show a UI element to the person at the terminal and print their answer.\n\nExit codes: 0 answered, 1 cancelled or closed, 2 error, 124 timed out without a default."
    )]
    #[clap(arg_required_else_help = true)]
    Prompt(PromptCli),
    /// Open a session in the Zellij terminal, without another terminal emulator
    #[clap(name = "terminal")]
    Terminal(TerminalArgs),
}

#[derive(Debug, Parser, Clone, Serialize, Deserialize)]
pub struct PromptCli {
    #[clap(subcommand)]
    pub element: PromptElementCli,

    #[clap(
        long,
        global = true,
        help = "Title shown at the top of the popup (e.g. --title \"Git\")"
    )]
    pub title: Option<String>,

    #[clap(
        long,
        global = true,
        help = "How long the popup stays open; an unanswered prompt then exits 124 and a notice just closes (e.g. --timeout 30s)"
    )]
    pub timeout: Option<String>,
}

#[derive(Debug, Args, Clone, Default, Serialize, Deserialize)]
pub struct PromptAnswerArgs {
    #[clap(
        long,
        allow_hyphen_values = true,
        help = "Initial value, and the answer used when --timeout runs out (e.g. --default 8080)"
    )]
    pub default: Option<String>,

    #[clap(
        long,
        help = "Print JSON with the result and why the prompt ended (e.g. {\"result\":\"cancelled\"})"
    )]
    pub json: bool,

    #[clap(
        long,
        conflicts_with_all(&["at_cursor", "at_center"]),
        help = "Open the popup where the mouse pointer last was, or at your cursor if the mouse has not moved yet (e.g. --at-mouse)"
    )]
    pub at_mouse: bool,

    #[clap(
        long,
        conflicts_with_all(&["at_mouse", "at_center"]),
        help = "Open the popup just below your cursor, in the pane you are focused on (e.g. --at-cursor)"
    )]
    pub at_cursor: bool,

    #[clap(
        long,
        conflicts_with_all(&["at_mouse", "at_cursor"]),
        help = "Open the popup in the middle of the screen instead of over the calling pane (e.g. --at-center)"
    )]
    pub at_center: bool,

    #[clap(
        long,
        help = "Send every key to the prompt, including the ones bound to Zellij actions (e.g. --capture-all-keys)"
    )]
    pub capture_all_keys: bool,

    #[clap(
        long,
        value_parser,
        help = "What a click outside the popup does: block (ignore it) or close (cancel the prompt) (e.g. --outside-click close)"
    )]
    pub outside_click: Option<crate::data::OutsideClick>,
}

impl PromptCli {
    pub fn answer_args(&self) -> PromptAnswerArgs {
        self.element.answer_args().cloned().unwrap_or_default()
    }
    pub fn takes_focus(&self) -> bool {
        !matches!(self.element, PromptElementCli::Notify { .. })
    }
    pub fn placement(&self) -> crate::data::PipePopupPlacement {
        if let PromptElementCli::Notify { at, .. } = &self.element {
            return at.unwrap_or(crate::data::PipePopupPlacement::TopRight);
        }
        let answer_args = self.answer_args();
        if answer_args.at_mouse {
            crate::data::PipePopupPlacement::Mouse
        } else if answer_args.at_cursor {
            crate::data::PipePopupPlacement::Cursor
        } else if answer_args.at_center {
            crate::data::PipePopupPlacement::Center
        } else {
            crate::data::PipePopupPlacement::Pane
        }
    }
}

#[derive(Debug, Subcommand, Clone, Serialize, Deserialize)]
pub enum PromptElementCli {
    #[clap(
        about = "Ask a yes/no question; the exit code is the answer (e.g. zellij prompt confirm \"Force push?\" --yes Push --no Cancel)",
        after_help = "Examples:\n  zellij prompt confirm \"Force push?\"
  zellij prompt confirm \"Force push?\" --yes Push --no Cancel && git push --force
  zellij prompt confirm \"Deploy?\" --title Production --timeout 10s --default no"
    )]
    Confirm {
        #[clap(help = "The question (e.g. \"Force push?\")")]
        message: Option<String>,
        #[clap(long, help = "Label of the confirming button (e.g. --yes Push)")]
        yes: Option<String>,
        #[clap(long, help = "Label of the refusing button (e.g. --no Cancel)")]
        no: Option<String>,
        #[clap(flatten)]
        answer: PromptAnswerArgs,
    },
    #[clap(
        about = "Choose one or more items from the arguments or from stdin, one per line (e.g. git branch | zellij prompt choose)",
        after_help = "Examples:\n  git branch --format='%(refname:short)' | zellij prompt choose
  zellij prompt choose main develop feature/login --title Branch
  zellij prompt choose --multi --selected b a b c d
  printf 'main\\tMain branch\\ndev\\tDevelopment\\n' | zellij prompt choose --labels
  zellij prompt choose --item \"rm=Delete file\" --item \"mv=Rename file\"
  ls | zellij prompt choose --json"
    )]
    Choose {
        #[clap(help = "The items; read from stdin when none are given (e.g. main dev)")]
        items: Vec<String>,
        #[clap(
            long = "item",
            allow_hyphen_values = true,
            help = "An item written as value=Label (e.g. --item \"rm=Delete file\")"
        )]
        item: Vec<String>,
        #[clap(
            long,
            help = "Allow ticking several items (e.g. zellij prompt choose --multi a b c)"
        )]
        multi: bool,
        #[clap(
            long,
            help = "Each stdin line is value<TAB>label (e.g. printf 'main\\tMain branch\\n' | zellij prompt choose --labels)"
        )]
        labels: bool,
        #[clap(
            short = '0',
            long = "null",
            help = "Input and output are NUL-separated (e.g. find . -print0 | zellij prompt choose -0)"
        )]
        null: bool,
        #[clap(
            long,
            allow_hyphen_values = true,
            help = "An item ticked in advance (e.g. --selected b)"
        )]
        selected: Vec<String>,
        #[clap(flatten)]
        answer: PromptAnswerArgs,
    },
    #[clap(
        about = "Ask for a line of text (e.g. zellij prompt input \"Commit message\" --required)",
        after_help = "Examples:\n  zellij prompt input \"Commit message\" --placeholder \"what changed\" --required
  zellij prompt input Branch --validate '^[a-z-]+$' --default my-branch
  zellij prompt input Name --timeout 10s --default anonymous"
    )]
    Input {
        #[clap(help = "The label (e.g. \"Commit message\")")]
        message: Option<String>,
        #[clap(
            long,
            help = "Text shown while the field is empty (e.g. --placeholder \"what changed\")"
        )]
        placeholder: Option<String>,
        #[clap(
            long,
            allow_hyphen_values = true,
            help = "A regular expression the answer must match (e.g. --validate '^[a-z-]+$')"
        )]
        validate: Option<String>,
        #[clap(long, help = "Refuse an empty answer (e.g. --required)")]
        required: bool,
        #[clap(flatten)]
        answer: PromptAnswerArgs,
    },
    #[clap(
        about = "Ask for a whole number (e.g. zellij prompt number Port --min 1 --max 65535 --default 8080)",
        after_help = "Examples:\n  zellij prompt number Port --min 1 --max 65535 --default 8080
  zellij prompt number Workers --min 1 --max 64 --step 4 --default 8"
    )]
    Number {
        #[clap(help = "The label (e.g. Port)")]
        message: Option<String>,
        #[clap(
            long,
            allow_hyphen_values = true,
            help = "Smallest allowed value (e.g. --min 1)"
        )]
        min: Option<i64>,
        #[clap(
            long,
            allow_hyphen_values = true,
            help = "Largest allowed value (e.g. --max 65535)"
        )]
        max: Option<i64>,
        #[clap(long, help = "Step used by the arrow keys (e.g. --step 10)")]
        step: Option<i64>,
        #[clap(flatten)]
        answer: PromptAnswerArgs,
    },
    #[clap(
        about = "Ask for on or off; prints true or false (e.g. zellij prompt toggle \"Enable CI\" --default on)",
        after_help = "Examples:\n  zellij prompt toggle \"Enable CI\" --default on
  zellij prompt toggle Verbose --json"
    )]
    Toggle {
        #[clap(help = "The label (e.g. \"Enable CI\")")]
        message: Option<String>,
        #[clap(flatten)]
        answer: PromptAnswerArgs,
    },
    #[clap(
        about = "Choose one value from a dropdown (e.g. zellij prompt select License MIT Apache-2.0)",
        after_help = "Examples:\n  zellij prompt select License MIT Apache-2.0 GPL-3.0
  zellij prompt select License MIT Apache-2.0 --default Apache-2.0"
    )]
    Select {
        #[clap(help = "The label (e.g. License)")]
        message: Option<String>,
        #[clap(help = "The options (e.g. MIT Apache-2.0)")]
        options: Vec<String>,
        #[clap(flatten)]
        answer: PromptAnswerArgs,
    },
    #[clap(
        about = "Show a menu and print the chosen item (e.g. zellij prompt menu Open Rename Delete)",
        after_help = "Examples:\n  zellij prompt menu Open Rename Delete
  zellij prompt menu --item \"o=Open\" --item \"r=Rename\" --item \"d=Delete\" --at-mouse\n  zellij prompt menu Copy Paste --at-cursor\n  zellij prompt menu Open Close --at-center"
    )]
    Menu {
        #[clap(help = "The menu items (e.g. Open Rename Delete)")]
        items: Vec<String>,
        #[clap(
            long = "item",
            allow_hyphen_values = true,
            help = "An item written as value=Label (e.g. --item \"rm=Delete\")"
        )]
        item: Vec<String>,
        #[clap(flatten)]
        answer: PromptAnswerArgs,
    },
    #[clap(
        about = "Show several fields described in JSON and print one JSON object (e.g. zellij prompt form --spec form.json)",
        after_help = "Examples:\n  echo '{\"title\":\"New project\",\"fields\":[{\"id\":\"name\",\"type\":\"input\",\"label\":\"Name\",\"required\":true},{\"id\":\"ci\",\"type\":\"toggle\",\"label\":\"Use CI\",\"default\":true}]}' | zellij prompt form
  zellij prompt form --spec form.json"
    )]
    Form {
        #[clap(
            long,
            help = "File with the form description; read from stdin when not given (e.g. --spec form.json)"
        )]
        spec: Option<PathBuf>,
        #[clap(flatten)]
        answer: PromptAnswerArgs,
    },
    #[clap(
        about = "Show a notice that does not take the keyboard and return at once with exit 0 (e.g. zellij prompt notify \"Build finished\" --timeout 5s)",
        after_help = "Examples:\n  zellij prompt notify \"Build finished\"
  make && zellij prompt notify \"Build finished\" --title make --timeout 5s
  zellij prompt notify \"Tests failed\" --at bottom-left
  zellij prompt notify \"Saved\" --no-tab-name --timeout 3s
  zellij prompt notify \"Saved\" --no-pane-name --no-tab-name"
    )]
    Notify {
        #[clap(help = "The text to show; long text is wrapped (e.g. \"Build finished\")")]
        message: Option<String>,
        #[clap(
            long,
            value_parser,
            help = "Where to show it: top-right, top-left, bottom-right, bottom-left, pane, center, mouse or cursor (e.g. --at bottom-right)"
        )]
        at: Option<crate::data::PipePopupPlacement>,
        #[clap(
            long,
            help = "Leave out the line with the name of the pane that sent the notice (e.g. --no-pane-name)"
        )]
        no_pane_name: bool,
        #[clap(
            long,
            help = "Leave out the line with the tab name, shown when the pane that sent the notice is in another tab (e.g. --no-tab-name)"
        )]
        no_tab_name: bool,
    },
}

impl PromptElementCli {
    pub fn answer_args(&self) -> Option<&PromptAnswerArgs> {
        match self {
            PromptElementCli::Confirm { answer, .. }
            | PromptElementCli::Choose { answer, .. }
            | PromptElementCli::Input { answer, .. }
            | PromptElementCli::Number { answer, .. }
            | PromptElementCli::Toggle { answer, .. }
            | PromptElementCli::Select { answer, .. }
            | PromptElementCli::Menu { answer, .. }
            | PromptElementCli::Form { answer, .. } => Some(answer),
            PromptElementCli::Notify { .. } => None,
        }
    }
    pub fn name(&self) -> &'static str {
        match self {
            PromptElementCli::Confirm { .. } => "confirm",
            PromptElementCli::Choose { .. } => "choose",
            PromptElementCli::Input { .. } => "input",
            PromptElementCli::Number { .. } => "number",
            PromptElementCli::Toggle { .. } => "toggle",
            PromptElementCli::Select { .. } => "select",
            PromptElementCli::Menu { .. } => "menu",
            PromptElementCli::Form { .. } => "form",
            PromptElementCli::Notify { .. } => "notify",
        }
    }
}

pub fn prompt_element_help(element: &str, color: bool) -> String {
    use clap::CommandFactory;
    let mut command = PromptCli::command()
        .name("prompt")
        .bin_name("zellij prompt")
        .styles(CLI_STYLES);
    command.build();
    let help = match command.find_subcommand_mut(element) {
        Some(subcommand) => subcommand.render_help(),
        None => command.render_help(),
    };
    if color {
        help.ansi().to_string()
    } else {
        help.to_string()
    }
}

#[derive(Debug, Args, Default, Clone, Serialize, Deserialize)]
pub struct AttachArgs {
    /// Name of the session to attach to.
    #[clap(value_parser)]
    pub session_name: Option<String>,

    /// Create a session if one does not exist.
    #[clap(short, long, value_parser)]
    pub create: bool,

    /// Number of the session index in the active sessions ordered creation date.
    #[clap(long, value_parser)]
    pub index: Option<usize>,

    /// Change the behaviour of zellij
    #[clap(subcommand, name = "options")]
    pub options: Option<Box<SessionCommand>>,

    /// If resurrecting a dead session, immediately run all its commands on startup
    #[clap(short, long)]
    pub force_run_commands: bool,

    /// Ignore any resurrection snapshot for this session and build it fresh from the layout
    #[clap(long)]
    pub no_resurrect: bool,

    /// Rebuild the session from an archived snapshot instead of resurrecting it in place.
    /// Takes a snapshot id (a unique prefix is enough) and defaults to the newest snapshot
    /// for this session name
    #[clap(
        long,
        value_name = "ID",
        value_parser,
        num_args(0..=1),
        require_equals(false),
        default_missing_value("latest")
    )]
    pub restore: Option<String>,

    /// Authentication token for remote sessions
    #[clap(short('t'), long, value_parser)]
    pub token: Option<String>,

    /// Save session for automatic re-authentication (4 weeks)
    #[clap(short('r'), long, value_parser)]
    pub remember: bool,

    /// Delete saved session before connecting
    #[clap(long, value_parser)]
    pub forget: bool,

    /// Path to a custom CA certificate (PEM format) for verifying the remote server
    #[clap(long, value_name = "FILE", value_parser)]
    pub ca_cert: Option<PathBuf>,

    /// Skip TLS certificate validation (DANGEROUS — development only)
    #[clap(long, value_parser)]
    pub insecure: bool,

    /// Command to run in the first pane of the session, if it is created
    #[clap(value_parser, last(true))]
    pub initial_command: Vec<String>,

    /// Close the initial command's pane immediately when it exits
    #[clap(long, requires("initial_command"))]
    pub close_on_exit: bool,

    /// Start the initial command suspended, only running it after you first press ENTER
    #[clap(long, requires("initial_command"))]
    pub start_suspended: bool,
}

impl AttachArgs {
    pub fn remote_url(&self) -> Option<&str> {
        self.session_name
            .as_deref()
            .filter(|name| name.starts_with("http://") || name.starts_with("https://"))
    }
}

#[derive(Debug, Args, Default, Clone, Serialize, Deserialize)]
pub struct TerminalArgs {
    #[clap(flatten)]
    pub attach: AttachArgs,

    /// Follow the screen of the session's first client, read-only
    #[clap(long, conflicts_with_all = &["create", "force_run_commands", "index", "initial_command"])]
    pub watch: bool,

    /// Render nothing and open no window; for fixture capture and debugging
    #[clap(long, hide = true)]
    pub headless: bool,

    /// Record the received message stream to a fixture file
    #[clap(long, value_name = "PATH", hide = true)]
    pub record: Option<PathBuf>,

    /// Rows to advertise while headless
    #[clap(long, hide = true)]
    pub rows: Option<usize>,

    /// Columns to advertise while headless
    #[clap(long, hide = true)]
    pub cols: Option<usize>,

    /// Character cell width in pixels to advertise while headless
    #[clap(long, default_value_t = 10, hide = true)]
    pub cell_width: usize,

    /// Character cell height in pixels to advertise while headless
    #[clap(long, default_value_t = 20, hide = true)]
    pub cell_height: usize,

    /// Detach after this many seconds
    #[clap(long, value_name = "SECONDS", hide = true)]
    pub duration_secs: Option<u64>,

    #[clap(
        long,
        value_enum,
        value_name = "MODE",
        help = "Open the window windowed, maximized, fullscreen, or the way the last one was closed (remember), overriding startup_mode in the terminal section of the configuration"
    )]
    pub startup_mode: Option<crate::input::terminal::StartupMode>,

    #[clap(
        long,
        help = "Open this window on its own instead of handing it to the running desktop app (no tray, no notifications from this process)"
    )]
    pub standalone: bool,

    #[clap(
        long,
        value_name = "PATH",
        help = "Use this folder for session sockets instead of the default, so this window, its desktop app and its sessions are separate from every other Zellij (same as setting ZELLIJ_SOCKET_DIR)"
    )]
    pub socket_dir: Option<PathBuf>,

    #[clap(
        long,
        conflicts_with_all = &["sessions", "standalone", "watch", "headless"],
        help = "Show or hide the inbox panel of the running desktop app (starting it if needed), for a desktop keyboard shortcut"
    )]
    pub inbox: bool,

    #[clap(
        long,
        conflicts_with_all = &["standalone", "watch", "headless"],
        help = "Show or hide the sessions panel of the running desktop app (starting it if needed), for a desktop keyboard shortcut"
    )]
    pub sessions: bool,

    #[clap(
        short = 'e',
        value_name = "COMMAND",
        num_args = 1..,
        allow_hyphen_values = true,
        conflicts_with_all = &["watch", "inbox", "sessions", "headless", "initial_command", "background"],
        help = "Run this command (and every argument after it) as the first pane, close the pane when it exits, and wait for it, exiting with its exit code (as terminal emulators do)"
    )]
    pub execute: Vec<String>,

    #[clap(
        long,
        value_name = "DIR",
        help = "Start in this folder instead of the current one"
    )]
    pub working_directory: Option<PathBuf>,

    #[clap(
        long,
        help = "Keep the command's pane open after the command exits, showing its output (requires a command)"
    )]
    pub hold: bool,

    #[clap(
        long,
        hide = true,
        conflicts_with_all = &["inbox", "sessions", "standalone", "watch", "headless"],
        help = "Start the desktop app without opening a window"
    )]
    pub background: bool,
}

impl TerminalArgs {
    pub const DEFAULT_ROWS: usize = 40;
    pub const DEFAULT_COLS: usize = 120;

    pub fn command(&self) -> &[String] {
        if self.execute.is_empty() {
            &self.attach.initial_command
        } else {
            &self.execute
        }
    }

    pub fn waits_for_command(&self) -> bool {
        !self.execute.is_empty()
    }

    pub fn closes_command_on_exit(&self) -> bool {
        if self.hold {
            false
        } else {
            self.waits_for_command() || self.attach.close_on_exit
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.hold && self.command().is_empty() {
            return Err("--hold needs a command to keep open: give one with -e".to_owned());
        }
        Ok(())
    }
}

#[derive(Debug, Parser, Clone, Serialize, Deserialize)]
pub struct SubscribeCli {
    /// The pane(s) to subscribe to: terminal_1, plugin_2, a bare integer (3 means terminal_3), a
    /// handle like sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of
    /// them in its PANE_ID and HANDLE columns
    #[clap(
        short,
        long,
        required = true,
        num_args(1..)
    )]
    pub pane_id: Vec<String>,

    /// Include scrollback lines in initial delivery.
    /// Bare --scrollback = all scrollback, --scrollback N = last N lines.
    #[clap(
        short,
        long,
        default_missing_value = "0",
        num_args(0..=1)
    )]
    pub scrollback: Option<usize>,

    /// Output format
    #[clap(short, long, default_value = "raw", value_enum)]
    pub format: SubscribeFormat,

    /// Preserve ANSI styling in the output
    #[clap(long)]
    pub ansi: bool,

    /// Stamp every line with the UTC time it was printed: `2026-08-14T18:03:12.345Z ` before each
    /// raw line, a `ts` key in each json object. It is when this client printed the line, not when
    /// the pane produced it
    #[clap(long)]
    pub timestamps: bool,
}

/// The stamp `subscribe --timestamps` puts on a line: RFC3339, UTC, to the millisecond.
///
/// It is taken once per update, so every line of one render shares it - the lines were printed in
/// one go and a stamp that drifted across them would say otherwise. It is a *print* time: the
/// client's clock when the line left it, which is later than the pane's output by however long the
/// render and the socket took, and is the only time this side of the connection can honestly claim.
// `humantime` is a native-only dependency; plugins compile this crate for wasm and never
// stamp events, so the helper does not exist there
#[cfg(not(target_family = "wasm"))]
pub fn event_timestamp(at: std::time::SystemTime) -> String {
    humantime::format_rfc3339_millis(at).to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, ValueEnum)]
pub enum SubscribeFormat {
    Raw,
    Json,
}

#[derive(Debug, Parser, Clone, Serialize, Deserialize)]
pub struct EventsCli {
    #[clap(
        short = 't',
        long = "type",
        value_enum,
        num_args(1..),
        help = "Only emit events of these types (e.g. --type pane_focused tab_created)"
    )]
    pub event_types: Vec<CliEventType>,

    #[clap(
        short,
        long,
        num_args(1..),
        help = "Only emit events about these panes (e.g. terminal_1, plugin_2, or a bare number like 1)"
    )]
    pub pane_id: Vec<String>,

    #[clap(
        long,
        num_args(1..),
        help = "Only emit events about these tabs or panes in them (stable tab ids, as shown by list-tabs)"
    )]
    pub tab_id: Vec<usize>,

    #[clap(
        long,
        help = "Do not emit the initial_state event describing the session when listening starts"
    )]
    pub no_initial_state: bool,
}

#[derive(Debug, Clone, Args, Serialize, Deserialize)]
pub struct WebCli {
    /// Start the server (default unless other arguments are specified)
    #[clap(long, value_parser, display_order = 1)]
    pub start: bool,

    /// Stop the server
    #[clap(long, value_parser, exclusive(true), display_order = 2)]
    pub stop: bool,

    /// Get the server status
    #[clap(long, value_parser, conflicts_with("start"), display_order = 3)]
    pub status: bool,

    /// Timeout in seconds for the status check (default: 30)
    #[clap(long, value_parser, requires = "status", display_order = 4)]
    pub timeout: Option<u64>,

    /// Run the server in the background
    #[clap(
        short,
        long,
        value_parser,
        conflicts_with_all(&["stop", "status", "create_token", "revoke_token", "revoke_all_tokens"]),
        display_order = 5
    )]
    pub daemonize: bool,
    /// Timeout in seconds waiting for the server to start (default: 10).
    /// Only used on Windows where the daemonized server is polled via TCP.
    /// On Unix, startup signaling uses pipes and this option is ignored.
    #[clap(long, value_parser, display_order = 6)]
    pub server_startup_timeout: Option<u64>,
    /// Create a login token for the web interface, will only be displayed once and cannot later be
    /// retrieved. Returns the token name and the token.
    #[clap(long, value_parser, exclusive(true), display_order = 7)]
    pub create_token: bool,
    /// Optional name for the token
    #[clap(long, value_parser, value_name = "TOKEN_NAME", display_order = 8)]
    pub token_name: Option<String>,
    /// Create a read-only login token (can only attach to existing sessions as watcher)
    #[clap(long, value_parser, exclusive(true), display_order = 9)]
    pub create_read_only_token: bool,
    /// Revoke a login token by its name
    #[clap(
        long,
        value_parser,
        exclusive(true),
        value_name = "TOKEN NAME",
        display_order = 10
    )]
    pub revoke_token: Option<String>,
    /// Revoke all login tokens
    #[clap(long, value_parser, exclusive(true), display_order = 11)]
    pub revoke_all_tokens: bool,
    /// List token names and their creation dates (cannot show actual tokens)
    #[clap(long, value_parser, exclusive(true), display_order = 12)]
    pub list_tokens: bool,
    /// The ip address to listen on locally for connections (defaults to 127.0.0.1)
    #[clap(
        long,
        value_parser,
        conflicts_with_all(&["stop", "create_token", "revoke_token", "revoke_all_tokens"]),
        display_order = 13
    )]
    pub ip: Option<IpAddr>,
    /// The port to listen on locally for connections (defaults to 8082)
    #[clap(
        long,
        value_parser,
        conflicts_with_all(&["stop", "create_token", "revoke_token", "revoke_all_tokens"]),
        display_order = 14
    )]
    pub port: Option<u16>,
    /// The path to the SSL certificate (required if not listening on 127.0.0.1)
    #[clap(
        long,
        value_parser,
        conflicts_with_all(&["stop", "status", "create_token", "revoke_token", "revoke_all_tokens"]),
        display_order = 15
    )]
    pub cert: Option<PathBuf>,
    /// The path to the SSL key (required if not listening on 127.0.0.1)
    #[clap(
        long,
        value_parser,
        conflicts_with_all(&["stop", "status", "create_token", "revoke_token", "revoke_all_tokens"]),
        display_order = 16
    )]
    pub key: Option<PathBuf>,
}

impl WebCli {
    pub fn get_start(&self) -> bool {
        self.start
            || !(self.stop
                || self.status
                || self.create_token
                || self.create_read_only_token
                || self.revoke_token.is_some()
                || self.revoke_all_tokens
                || self.list_tokens)
    }
}

#[derive(Debug, Subcommand, Clone, Serialize, Deserialize)]
pub enum SessionCommand {
    /// Change the behaviour of zellij
    #[clap(name = "options")]
    Options(Options),
}

#[derive(Debug, Subcommand, Clone, Serialize, Deserialize)]
pub enum Sessions {
    /// List active sessions
    ///
    /// Returns: one row per session - NAME, STATUS (live or exited), CURRENT, CLIENTS, CREATED.
    /// CREATED is last because it is the only column that holds spaces.
    #[clap(visible_alias = "ls")]
    ListSessions {
        /// Do not add colors to the table
        #[clap(short, long)]
        no_formatting: bool,

        /// Print just the session name, with ` (EXITED)` after a resurrectable one
        #[clap(short, long)]
        short: bool,

        /// List the sessions in reverse order (default is ascending order)
        #[clap(short, long)]
        reverse: bool,

        /// Output as JSON (overrides --short and --no-formatting)
        #[clap(short, long)]
        json: bool,
    },
    /// List live coding agents with names and pane handles
    ListAgents {
        /// Output as JSON
        #[clap(short, long)]
        json: bool,
        /// Accepted and ignored: a retired flag that older callers still pass
        #[clap(long, hide = true)]
        report_withheld: bool,
        /// List agents in every live session
        #[clap(long)]
        all_sessions: bool,
    },
    /// List existing plugin aliases
    #[clap(visible_alias = "la")]
    ListAliases,
    /// Attach to a session
    #[clap(visible_alias = "a")]
    Attach {
        #[clap(flatten)]
        args: AttachArgs,

        /// Create a detached session in the background if one does not exist
        #[clap(short('b'), long, value_parser)]
        create_background: bool,
    },

    /// Attach to a session read-only, seeing what it shows without being able to type into it
    #[clap(visible_alias = "w")]
    Watch {
        /// Name of the session to watch
        #[clap(value_parser)]
        session_name: Option<String>,
    },

    /// Stop a session's server, keeping the session resurrectable
    ///
    /// Returns once the server process is gone, so a caller that rebuilds the session next gets a
    /// true answer. `delete-session` is what removes it for good.
    #[clap(visible_alias = "k")]
    KillSession {
        /// Name of target session
        #[clap(value_parser)]
        target_session: Option<String>,
        /// Return as soon as the kill has been acknowledged, without waiting for the server to exit
        #[clap(long)]
        no_wait: bool,
        /// Seconds to wait for the server to exit before giving up (exits 1 on timeout)
        #[clap(long, value_parser, default_value("10"))]
        wait_timeout: u64,
        /// Skip the confirmation. A script that means this says so here; without it, and with
        /// nothing to answer a prompt, the command refuses rather than hanging
        #[clap(long)]
        yes: bool,
    },

    /// Delete a session's saved state, so it can no longer be resurrected
    ///
    /// A running session has to be killed first; --force does both.
    #[clap(visible_alias = "d")]
    DeleteSession {
        /// Name of target session
        #[clap(value_parser)]
        target_session: Option<String>,
        /// Kill the session if it's running before deleting it
        #[clap(short, long)]
        force: bool,
        /// Return as soon as the kill has been acknowledged, without waiting for the server to exit
        #[clap(long)]
        no_wait: bool,
        /// Seconds to wait for the server to exit before giving up (exits 1 on timeout)
        #[clap(long, value_parser, default_value("10"))]
        wait_timeout: u64,
        /// Skip the confirmation. A script that means this says so here; without it, and with
        /// nothing to answer a prompt, the command refuses rather than hanging
        #[clap(long)]
        yes: bool,
    },

    /// Inspect and restore archived session snapshots
    #[clap(subcommand)]
    Snapshot(SnapshotCli),

    /// Create, tear down and restart a named session, asserting the result
    #[clap(subcommand)]
    Session(SessionLifecycleCli),

    /// Serve this CLI to an agent over the Model Context Protocol, on stdin and stdout
    ///
    /// A few tools shaped around jobs rather than one per verb, each running the zellij binary at
    /// this one's path, so a tool behaves exactly as the command line does. The client reads the
    /// list from the server itself. Session lifecycle is deliberately not among them.
    ///
    /// Speaks the protocol on stdout, so nothing else may be printed there. Run it from an MCP
    /// client's server configuration, not from a terminal.
    Mcp {
        /// The session an unqualified tool call is about. Defaults to ZELLIJ_SESSION_NAME
        #[clap(short, long, value_parser)]
        session: Option<String>,
    },

    /// Stop every session's server, keeping the sessions resurrectable
    ///
    /// Attempts every session and exits non-zero if any server did not go.
    #[clap(visible_alias = "ka")]
    KillAllSessions {
        /// Automatic yes to prompts
        #[clap(short, long, value_parser)]
        yes: bool,
        /// Return as soon as each kill has been acknowledged, without waiting for servers to exit
        #[clap(long)]
        no_wait: bool,
        /// Seconds to wait for each server to exit before giving up (exits 1 on timeout)
        #[clap(long, value_parser, default_value("10"))]
        wait_timeout: u64,
    },

    /// Delete every session's saved state, so none of them can be resurrected
    ///
    /// Attempts every session and exits non-zero if any of them did not go.
    #[clap(visible_alias = "da")]
    DeleteAllSessions {
        /// Automatic yes to prompts
        #[clap(short, long, value_parser)]
        yes: bool,
        /// Kill the sessions if they're running before deleting them
        #[clap(short, long)]
        force: bool,
        /// Return as soon as each kill has been acknowledged, without waiting for servers to exit
        #[clap(long)]
        no_wait: bool,
        /// Seconds to wait for each server to exit before giving up (exits 1 on timeout)
        #[clap(long, value_parser, default_value("10"))]
        wait_timeout: u64,
    },

    /// Run a command in a new pane
    ///
    /// Returns: `pane_id: terminal_<id>` and `handle: <two-word handle>`
    #[clap(visible_alias = "r")]
    Run {
        /// Command to run
        #[clap(last(true), required(true))]
        command: Vec<String>,

        /// Direction to open the new pane in
        #[clap(short, long, value_parser, conflicts_with("floating"))]
        direction: Option<Direction>,

        /// Change the working directory of the new pane
        #[clap(long, value_parser)]
        cwd: Option<PathBuf>,

        /// Open the new pane in floating mode
        #[clap(short, long)]
        floating: bool,

        /// Open the new pane in place of the current pane, temporarily suspending it
        #[clap(short, long, conflicts_with("floating"), conflicts_with("direction"))]
        in_place: bool,

        /// Close the replaced pane instead of suspending it (only effective with --in-place)
        #[clap(long, requires("in_place"))]
        close_replaced_pane: bool,

        /// Name of the new pane
        #[clap(short, long, value_parser)]
        name: Option<String>,

        /// Close the pane immediately when its command exits
        #[clap(short, long)]
        close_on_exit: bool,

        /// Start the command suspended, only running after you first presses ENTER
        #[clap(short, long)]
        start_suspended: bool,

        #[clap(
            long,
            help = "Watch the pane: notify each time its command finishes or its output goes quiet, until the watch is turned off"
        )]
        notify: bool,

        /// The x coordinates if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(short, long, requires("floating"))]
        x: Option<String>,
        /// The y coordinates if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(short, long, requires("floating"))]
        y: Option<String>,
        /// The width if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(long, requires("floating"))]
        width: Option<String>,
        /// The height if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(long, requires("floating"))]
        height: Option<String>,
        /// Whether to pin a floating pane so that it is always on top
        #[clap(long, requires("floating"))]
        pinned: Option<bool>,
        /// Open the pane into a stack with the pane it opens beside. Fails if that pane cannot be
        /// stacked, rather than opening the pane somewhere else
        #[clap(long, conflicts_with("floating"), conflicts_with("direction"))]
        stacked: bool,
        /// Wait until the pane closes, then exit with the command's exit status. Waiting replaces
        /// the report: a blocking run prints no `pane_id:`, because the status is the answer
        #[clap(long)]
        blocking: bool,

        /// Wait until the command exits 0 or its pane closes, then exit with its status. Prints no
        /// `pane_id:`, as above
        #[clap(
            long,
            conflicts_with("blocking"),
            conflicts_with("block_until_exit_failure"),
            conflicts_with("block_until_exit")
        )]
        block_until_exit_success: bool,

        /// Wait until the command exits non-zero or its pane closes, then exit with its status.
        /// Prints no `pane_id:`, as above
        #[clap(
            long,
            conflicts_with("blocking"),
            conflicts_with("block_until_exit_success"),
            conflicts_with("block_until_exit")
        )]
        block_until_exit_failure: bool,

        /// Wait until the command exits either way or its pane closes, then exit with its status.
        /// Prints no `pane_id:`, as above
        #[clap(
            long,
            conflicts_with("blocking"),
            conflicts_with("block_until_exit_success"),
            conflicts_with("block_until_exit_failure")
        )]
        block_until_exit: bool,
        /// Open the pane beside the pane this command was run from, rather than beside whichever
        /// pane the user is focused on
        #[clap(long)]
        near_current_pane: bool,
        /// Open the pane beside the pane this command was run from and leave every client's focus
        /// where it is. The default when an agent runs this
        #[clap(long)]
        no_focus: bool,
        /// Take the focus even when an agent runs this. An agent's new pane leaves the person's
        /// focus alone by default: the caller is an agent when AGENT_SESSION_ID, AGENT_KIND or a
        /// harness's own session variable is set
        #[clap(long, conflicts_with("no_focus"))]
        focus: bool,
        /// With --focus from an agent: take the focus at once, rather than when the person's
        /// typing pauses (`focus_wait_idle`). The pane is made at once either way
        #[clap(long, requires("focus"))]
        now: bool,
        /// Draw the pane without a frame (warning: a borderless pane cannot be moved with the
        /// mouse)
        #[clap(short, long, value_parser)]
        borderless: Option<bool>,
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(
            long,
            value_parser,
            conflicts_with("near_current_pane"),
            conflicts_with("in_place")
        )]
        tab_id: Option<usize>,
        /// Border line style, eg. "double" or "top:double,left:single,rounded"
        #[clap(long, value_parser)]
        border_style: Option<String>,

        #[clap(flatten)]
        ready: ReadyFlags,
    },
    /// Load a plugin in a new pane
    ///
    /// Returns: `pane_id: plugin_<id>` and `handle: <two-word handle>`
    #[clap(visible_alias = "p")]
    Plugin {
        /// Plugin URL, can either start with http(s), file: or zellij:
        #[clap(last(true), required(true))]
        url: String,

        /// Plugin configuration
        #[clap(short, long, value_parser)]
        configuration: Option<PluginUserConfiguration>,

        /// Open the new pane in floating mode
        #[clap(short, long)]
        floating: bool,

        /// Open the new pane in place of the current pane, temporarily suspending it
        #[clap(short, long, conflicts_with("floating"))]
        in_place: bool,

        /// Close the replaced pane instead of suspending it (only effective with --in-place)
        #[clap(long, requires("in_place"))]
        close_replaced_pane: bool,

        /// Skip the memory and HD cache and force recompile of the plugin (good for development)
        #[clap(short, long)]
        skip_plugin_cache: bool,
        /// The x coordinates if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(short, long, requires("floating"))]
        x: Option<String>,
        /// The y coordinates if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(short, long, requires("floating"))]
        y: Option<String>,
        /// The width if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(long, requires("floating"))]
        width: Option<String>,
        /// The height if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(long, requires("floating"))]
        height: Option<String>,
        /// Whether to pin a floating pane so that it is always on top
        #[clap(long, requires("floating"))]
        pinned: Option<bool>,
        #[clap(
            long,
            help = "if set, will open the plugin pane without changing the focus of any client, placing it relative to the pane the command was issued from"
        )]
        no_focus: bool,
        /// Take the focus even when an agent runs this. An agent's new pane leaves the person's
        /// focus alone by default: the caller is an agent when AGENT_SESSION_ID, AGENT_KIND or a
        /// harness's own session variable is set
        #[clap(long, conflicts_with("no_focus"))]
        focus: bool,
        /// With --focus from an agent: take the focus at once, rather than when the person's
        /// typing pauses (`focus_wait_idle`). The pane is made at once either way
        #[clap(long, requires("focus"))]
        now: bool,
        /// Draw the pane without a frame (warning: a borderless pane cannot be moved with the
        /// mouse)
        #[clap(short, long, value_parser)]
        borderless: Option<bool>,
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(long, value_parser, conflicts_with("in_place"))]
        tab_id: Option<usize>,
        /// Border line style, eg. "double" or "top:double,left:single,rounded"
        #[clap(long, value_parser)]
        border_style: Option<String>,
    },
    /// Open a file in a new pane running your $EDITOR
    ///
    /// Returns: `pane_id: terminal_<id>` and `handle: <two-word handle>`
    #[clap(visible_alias = "e")]
    Edit {
        file: PathBuf,

        /// Open the file in the specified line number
        #[clap(short, long, value_parser)]
        line_number: Option<usize>,

        /// Direction to open the new pane in
        #[clap(short, long, value_parser, conflicts_with("floating"))]
        direction: Option<Direction>,

        /// Open the new pane in place of the current pane, temporarily suspending it
        #[clap(short, long, conflicts_with("floating"), conflicts_with("direction"))]
        in_place: bool,

        /// Close the replaced pane instead of suspending it (only effective with --in-place)
        #[clap(long, requires("in_place"))]
        close_replaced_pane: bool,

        /// Open the new pane in floating mode
        #[clap(short, long)]
        floating: bool,

        /// Change the working directory of the editor
        #[clap(long, value_parser)]
        cwd: Option<PathBuf>,
        /// The x coordinates if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(short, long, requires("floating"))]
        x: Option<String>,
        /// The y coordinates if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(short, long, requires("floating"))]
        y: Option<String>,
        /// The width if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(long, requires("floating"))]
        width: Option<String>,
        /// The height if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(long, requires("floating"))]
        height: Option<String>,
        /// Whether to pin a floating pane so that it is always on top
        #[clap(long, requires("floating"))]
        pinned: Option<bool>,
        /// Open the pane beside the pane this command was run from, rather than beside whichever
        /// pane the user is focused on
        #[clap(long)]
        near_current_pane: bool,
        /// Open the pane beside the pane this command was run from and leave every client's focus
        /// where it is
        #[clap(long)]
        no_focus: bool,
        /// Draw the pane without a frame (warning: a borderless pane cannot be moved with the
        /// mouse)
        #[clap(short, long, value_parser)]
        borderless: Option<bool>,
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(
            long,
            value_parser,
            conflicts_with("near_current_pane"),
            conflicts_with("in_place")
        )]
        tab_id: Option<usize>,
        /// Border line style, eg. "double" or "top:double,left:single,rounded"
        #[clap(long, value_parser)]
        border_style: Option<String>,

        #[clap(flatten)]
        ready: ReadyFlags,
    },
    /// Send data to one or more plugins, launch them if they are not running.
    #[clap(override_usage(
r#"
zellij pipe [OPTIONS] [--] <PAYLOAD>

* Send data to a specific plugin:

zellij pipe --plugin file:/path/to/my/plugin.wasm --name my_pipe_name -- my_arbitrary_data

* To all running plugins (that are listening):

zellij pipe --name my_pipe_name -- my_arbitrary_data

* Pipe data into this command's STDIN and get output from the plugin on this command's STDOUT

tail -f /tmp/my-live-logfile | zellij pipe --name logs --plugin https://example.com/my-plugin.wasm | wc -l
"#))]
    Pipe {
        /// The name of the pipe
        #[clap(short, long, value_parser, display_order(1))]
        name: Option<String>,
        /// The data to send down this pipe. Given here it is the WHOLE pipe and STDIN is never read;
        /// leave it blank to send what arrives on STDIN instead
        payload: Option<String>,

        #[clap(short, long, value_parser, display_order(2))]
        /// The args of the pipe
        args: Option<PluginUserConfiguration>, // TODO: we might want to not re-use
        // PluginUserConfiguration
        /// The plugin url (eg. file:/tmp/my-plugin.wasm) to direct this pipe to, if not specified,
        /// will be sent to all plugins, if specified and is not running, the plugin will be launched
        #[clap(short, long, value_parser, display_order(3))]
        plugin: Option<String>,
        /// The plugin configuration (note: the same plugin with different configuration is
        /// considered a different plugin for the purposes of determining the pipe destination)
        #[clap(short('c'), long, value_parser, display_order(4))]
        plugin_configuration: Option<PluginUserConfiguration>,
        /// Seconds the session may say NOTHING before this gives up and exits 2. The window is
        /// idle time, not a budget for the call: every answer restarts it, and time spent
        /// waiting on STDIN is outside it, so a `tail -f | zellij pipe` is unaffected. `0` waits
        /// forever, which only a plugin that received the message can end
        #[clap(long, value_parser, default_value = "30", display_order(5))]
        timeout: u64,
    },
}

/// The lifecycle of one named session: create it, remove it, replace it.
///
/// Each of these states a post-condition and checks it, rather than reporting what it asked for.
/// The session name is the positional name, else the global `--session`, else the current session,
/// else the `session_name` config option, so a machine that runs a single named session can say
/// `zellij session up` and mean it. A positional name and a different `--session` refuse.
#[derive(Debug, Subcommand, Clone, Serialize, Deserialize)]
pub enum SessionLifecycleCli {
    /// Create the session in the background if it is not already up, then assert that it is
    Up {
        /// Name of the session, defaults to --session, then the current session, then the
        /// `session_name` config option
        #[clap(value_parser)]
        session_name: Option<String>,

        /// Build the session from a NAMED archived snapshot. Takes a snapshot id (a unique prefix
        /// is enough) and defaults to the newest snapshot for this session name. Without it the
        /// session still comes back with the shape it had - see --fresh for the layout
        #[clap(
            long,
            value_name = "ID",
            value_parser,
            num_args(0..=1),
            require_equals(false),
            default_missing_value("latest")
        )]
        restore: Option<String>,

        /// Build the session from the default layout, discarding the shape it had. This is how a
        /// layout edit is applied, and the only way past the resume that is otherwise the default
        #[clap(long, conflicts_with("restore"))]
        fresh: bool,
    },

    /// Remove the session, archiving a snapshot of its shape first, then assert that it is gone
    Down {
        /// Name of the session, defaults to --session, then the current session, then the
        /// `session_name` config option
        #[clap(value_parser)]
        session_name: Option<String>,

        /// Seconds to wait for the server to exit before giving up (exits 1 on timeout)
        #[clap(long, value_parser, default_value("10"))]
        wait_timeout: u64,

        /// Remove the session even when an agent in it is working. Without it, a working agent
        /// makes the command refuse with exit code 4
        #[clap(long)]
        force: bool,
    },

    /// Take the session down and bring it back, from inside it or from anywhere else
    Restart {
        /// Name of the session, defaults to --session, then the current session, then the
        /// `session_name` config option
        #[clap(value_parser)]
        session_name: Option<String>,

        /// Come back from the default layout instead of from the pre-restart shape. This is how a
        /// layout edit is applied
        #[clap(long, conflicts_with("restore"))]
        fresh: bool,

        /// Come back from a specific snapshot rather than the one the teardown archives
        #[clap(long, value_name = "ID", value_parser)]
        restore: Option<String>,

        /// Seconds to wait for the server to exit before giving up (exits 1 on timeout)
        #[clap(long, value_parser, default_value("10"))]
        wait_timeout: u64,

        /// Restart even when an agent in the session is working. Without it, a working agent
        /// makes the command refuse with exit code 4
        #[clap(long, conflicts_with("when_idle"))]
        force: bool,

        /// Wait until no agent in the session is working, then restart. Gives up at the deadline
        /// with exit code 4 and changes nothing
        #[clap(long)]
        when_idle: bool,

        /// How long --when-idle waits, e.g. 30m or 2h (default 1h)
        #[clap(long, value_name = "DURATION", requires("when_idle"))]
        deadline: Option<String>,

        /// Say whether a restart is needed, whether an agent would stop it, and whether the build
        /// that would serve the session passes its pre-flight. Changes nothing
        #[clap(short('n'), long)]
        dry_run: bool,

        /// Relaunch the agents the restart restores: press Enter on each pane whose resume line
        /// names its session, two at a time. This is the default unless the config sets
        /// `session_service { restart_resume_agents false }`
        #[clap(long, conflicts_with("no_resume_agents"))]
        resume_agents: bool,

        /// Leave every restored agent pane as it comes back, prefilled or waiting to run
        #[clap(long)]
        no_resume_agents: bool,

        /// Before the teardown, save the session's shape and ask each agent to exit, so its own
        /// exit hooks run. The restart then restores the saved shape
        #[clap(long, conflicts_with("fresh"))]
        quit_agents: bool,
    },

    /// Install the init-system unit that keeps the session up, and load it. systemd on Linux,
    /// launchd on macOS, both in the user's own domain. Running it again over an unchanged
    /// install changes nothing and says so
    Enable {
        /// Name of the session, defaults to --session, then the current session, then the
        /// `session_name` config option
        #[clap(value_parser)]
        session_name: Option<String>,

        /// The binary path the unit should run. Defaults to the stable name on PATH that leads to
        /// this binary, which is what survives an upgrade
        #[clap(long, value_name = "PATH", value_parser)]
        exe: Option<PathBuf>,

        /// Install even when another job already runs `session up` for this session. Two
        /// launchers race at login and one of them ends up failed, so this is refused by default
        #[clap(long)]
        force: bool,

        /// Print the unit, where it would go, and the binary, pin and PATH decisions, and change
        /// nothing: no file is written, no job is loaded and the pin is not refreshed
        #[clap(short('n'), long)]
        dry_run: bool,
    },

    /// Unload the init-system unit and remove it. Removing the file without unloading the job
    /// first is the mistake this exists to prevent
    Disable {
        /// Name of the session, defaults to --session, then the current session, then the
        /// `session_name` config option
        #[clap(value_parser)]
        session_name: Option<String>,
    },

    /// Report the unit: whether the file is installed, whether the init system has loaded it, and
    /// whether the session is actually running. The three come apart, and which one is missing is
    /// the diagnosis
    Status {
        /// Name of the session, defaults to --session, then the current session, then the
        /// `session_name` config option
        #[clap(value_parser)]
        session_name: Option<String>,

        /// The binary path to compare the installed unit against, as `enable` takes it
        #[clap(long, value_name = "PATH", value_parser)]
        exe: Option<PathBuf>,
    },

    /// Check everything that has to hold for this session to come up and stay up, fix what a
    /// program is allowed to fix, and name what only a person can. Reports in three sections -
    /// what changed, what was already correct, and what needs you - and exits non-zero only when
    /// something is waiting on you
    Doctor {
        /// Name of the session, defaults to --session, then the current session, then the
        /// `session_name` config option
        #[clap(value_parser)]
        session_name: Option<String>,

        /// Report every finding and change nothing. Each fix says what it would have done
        #[clap(short('n'), long)]
        dry_run: bool,

        /// Whether to repair what can be repaired. `--dry-run` implies `--no-fix`
        #[clap(long, overrides_with("no_fix"))]
        fix: bool,

        /// Only report; make no change
        #[clap(long)]
        no_fix: bool,

        /// Whether a release build may replace a signed pinned copy. The default. macOS only, and
        /// nothing on any other platform
        #[clap(long, overrides_with("no_sign"))]
        sign: bool,

        /// Leave a signed pinned copy exactly as it is, even for a release build
        #[clap(long)]
        no_sign: bool,

        /// Say that Full Disk Access, Accessibility and Screen Recording were granted again for
        /// the pinned copy's current signature, so doctor stops reporting the re-grant as owed.
        /// macOS only
        #[clap(long)]
        regranted: bool,

        /// The binary path to compare the installed unit against, as `status` takes it
        #[clap(long, value_name = "PATH", value_parser)]
        exe: Option<PathBuf>,

        /// Internal: the macOS privacy grant probe doctor runs in one of the server's panes.
        /// `check` prints the grants' states; a `request-*` value asks macOS for one grant
        #[clap(long, value_name = "WHAT", hide = true)]
        grant_probe: Option<String>,
    },
}

#[derive(Debug, Subcommand, Clone, Serialize, Deserialize)]
pub enum SnapshotCli {
    /// List archived snapshots, newest first
    #[clap(visible_alias = "ls")]
    List {
        /// Only snapshots of this session name
        #[clap(long, value_parser)]
        session: Option<String>,

        /// Print the list as JSON
        #[clap(long)]
        json: bool,
    },
    /// Print a snapshot's layout
    Show {
        /// The snapshot id, or a unique prefix of one
        #[clap(value_parser)]
        id: String,
    },
    /// Rebuild a session from a snapshot
    Restore {
        /// The snapshot id, a unique prefix of one, or `latest`
        #[clap(value_parser)]
        id: String,

        /// Restore under this session name instead of the one the snapshot was taken from
        #[clap(long, value_parser)]
        session: Option<String>,
    },
    /// Delete a snapshot
    Rm {
        /// The snapshot id, or a unique prefix of one
        #[clap(value_parser)]
        id: String,
        /// Skip the confirmation. A script that means this says so here; without it, and with
        /// nothing to answer a prompt, the command refuses rather than hanging
        #[clap(long)]
        yes: bool,
    },
    /// Delete all but the newest snapshots of each session
    Prune {
        /// How many snapshots to keep per session name, defaults to session_snapshot_limit
        #[clap(long, value_parser)]
        keep: Option<usize>,
        /// Skip the confirmation. A script that means this says so here; without it, and with
        /// nothing to answer a prompt, the command refuses rather than hanging
        #[clap(long)]
        yes: bool,
    },
}

/// The condition a `zellij action wait` blocks on.
#[derive(ValueEnum, Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum WaitFor {
    /// The pane's command ends, or the pane goes away.
    Exit,
    /// The pane stops producing output for `--quiet-ms`.
    Quiet,
    /// A line the pane delivers matches `--match`.
    Match,
    /// The pane's shell is ready for input: it drew a prompt (OSC 133), or it drew something and
    /// then fell quiet for `--quiet-ms`.
    Ready,
    /// The coding agent in the pane stopped working: it reported `idle`, `done`, `error` or
    /// `blocked` over `OSC 7501` after the last input typed into the pane. A pane whose program
    /// reports no state is judged by `--quiet-ms` of silence instead.
    AgentIdle,
    /// The coding agent in the pane is blocked on a person: it reported `blocked` (a permission,
    /// a question, a sign-in) after the last input typed into the pane.
    AgentWaiting,
    /// Start the child, then wait for agent-change in the background; never poll the screen.
    AgentChange,
}

impl Default for WaitFor {
    fn default() -> Self {
        WaitFor::Exit
    }
}

/// `--wait-ready` and `--ready-timeout`, on every verb that makes a pane for a caller to type into.
///
/// Held by the client: it waits once the report names the pane, so nothing about it reaches the
/// action or the client/server contract.
#[derive(Args, Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadyFlags {
    /// Wait until the new pane's shell is ready for input before answering, as `zellij action
    /// wait --for ready` does, and add `ready_by:` and `ready_ms:` to the report. A pane that is
    /// not ready in time is still reported, and the exit is 2
    #[clap(long)]
    pub wait_ready: bool,

    /// Seconds `--wait-ready` waits before giving up
    #[clap(
        long,
        value_name = "SECONDS",
        requires("wait_ready"),
        default_value = "10"
    )]
    pub ready_timeout: u64,
}

impl Default for ReadyFlags {
    fn default() -> Self {
        ReadyFlags {
            wait_ready: false,
            ready_timeout: 10,
        }
    }
}

#[derive(Debug, Subcommand, Clone, Serialize, Deserialize, strum_macros::Display)]
pub enum CliAction {
    /// Block until a pane does something, then say what it did
    ///
    /// Start the child, then wait for agent-change in the background; never poll the screen.
    /// Use --for agent-change with repeated --pane targets, or omit them to watch other agents.
    /// The record carries the pane handle, tab, kind, name, old/new states and last reply line.
    ///
    /// This is the one command that replaces a poll loop. Instead of `send-keys`, `sleep 2`,
    /// `dump-screen`, look, `sleep 2` again, a script says what it is waiting for and gets woken
    /// when it happens.
    ///
    ///   zellij action wait build --for exit
    ///
    ///   zellij action wait build --for quiet --quiet-ms 2000
    ///
    ///   zellij action wait build --for match --match 'test result:'
    ///
    ///   zellij action wait build --for ready
    ///
    ///   zellij action wait sunny-otter --for agent-idle
    ///
    /// `--for ready` is met when the pane's shell says it drew a prompt - an OSC 133 prompt
    /// marker, read as `command_state: prompt` in `list-panes` - or, for a shell that writes no
    /// markers, when the pane has drawn something and then produced nothing for `--quiet-ms`
    /// (300 by default here). The report's `ready_by:` line names which: `prompt` or `quiet`. A
    /// pane whose shell says a command is running is not ready, however long it is silent. Only a
    /// prompt drawn after the last input typed into the pane counts, so a wait started right after
    /// typing a command answers once that command has finished. Its timeout defaults to 10
    /// seconds.
    ///
    /// `--for agent-idle` and `--for agent-waiting` read the state the agent in the pane reports
    /// over `OSC 7501` - the `state` key of `list-agents --json`. `agent-idle` is met when the
    /// agent stops working: `idle`, `done`, `error`, or `blocked` on a person. `agent-waiting` is
    /// met only by `blocked`, and misses when the agent ends its turn without asking anything.
    /// Only a state reported after the last input typed into the pane counts, so a wait started
    /// right after sending a message does not answer with the turn before it. Both print
    /// `state:`, with `state_kind:` and `state_msg:` when the agent gave them. A pane whose
    /// program reports no state (opencode; codex without the hooks `zellij setup --agent-hooks`
    /// prints) is judged by silence for `agent-idle` - `--quiet-ms`, 3000 by default here - and
    /// says `idle_by: quiet`; `agent-waiting` cannot be judged there, and misses.
    ///
    /// Exit 0 means the condition was met, and the report says how long it took. Exit 2 means it
    /// was not - the timeout ran out, or the pane closed while waiting for something else - and
    /// nothing is printed on stdout. Exit 1 is a malformed call, such as a regex that does not
    /// compile.
    ///
    /// `--for exit` prints `exit_status:`, and the wait's OWN exit code stays 0 whatever that
    /// status is. This is deliberately unlike `new-pane --block-until-exit`, which exits with the
    /// command's status: that one owns the pane it made, while `wait` is a question about someone
    /// else's pane, and a script has to be able to tell "the test failed" from "I never saw it
    /// finish".
    ///
    /// What `--for match` sees is the rendered viewport, line by line, as the pane draws it - not
    /// the byte stream. A line the terminal wrapped arrives as two lines, so a pattern spanning
    /// the wrap never matches; anchor on a short distinctive string. Lines already on screen when
    /// the wait began are the baseline and do not match: only a line the pane delivers afterwards
    /// does. A line identical to one already on screen is not new, and is not matched either - so
    /// wait for output that differs from what the pane has already shown. A timed-out match says
    /// so, and names the pattern.
    Wait {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Optional only for agent-change.
        #[clap(value_parser)]
        #[clap(default_value = "")]
        pane_id: String,

        /// Watch these panes for agent-change. Omit to watch every agent except the caller.
        #[clap(long = "pane", requires = "wait_for")]
        panes: Vec<String>,

        /// What to wait for: the pane's command to end, the pane to fall quiet, a line to
        /// match, the pane's shell to be ready for input, or the coding agent in the pane to
        /// stop working, be blocked on a person, or change state, identity or name
        #[clap(long = "for", value_enum, value_parser, default_value = "exit")]
        wait_for: WaitFor,

        /// The regex a new line must match, for `--for match`. Rust regex syntax, unanchored, tested
        /// one screen line at a time, so `^` and `$` anchor to that line. Text already on screen
        /// when the wait begins never matches
        #[clap(long = "match", value_parser, required_if_eq("wait_for", "match"))]
        pattern: Option<String>,

        /// How long a pane must produce nothing to count as quiet, for `--for quiet` (default
        /// 500), for the fallback of `--for ready` (default 300), and for `--for agent-idle` on
        /// a pane that reports no state (default 3000)
        #[clap(
            long,
            value_parser,
            default_value = "500",
            default_value_if("wait_for", "ready", "300"),
            default_value_if("wait_for", "agent-idle", "3000"),
            default_value_if("wait_for", "agent-waiting", "3000")
        )]
        quiet_ms: u64,

        /// Seconds to wait before giving up and exiting 2. `0` waits forever, which is a hang a
        /// script has to ask for by name. 300 by default, and 10 for `--for ready`
        #[clap(
            short,
            long,
            value_parser,
            default_value = "300",
            default_value_if("wait_for", "ready", "10")
        )]
        timeout: u64,
    },
    /// Keep running, and print one JSON line for every change the session makes
    ///
    /// The server pushes the lines as the changes happen. Every line carries `event`, `seq`
    /// (counted from 0 with no gaps), `epoch` (new for every server start) and `ts` (ms since the
    /// Unix epoch). The first line is `hello` (server_version, server_build, session), then one
    /// `agent` line per agent, one `pane_opened` per pane and one `tab_opened` per tab, then
    /// `synced`. After that: agent, gone, pane_opened, pane_exited, pane_closed, pane_output,
    /// tab_opened, tab_closed and tab_renamed. Every pane line carries `pane_id` and `handle`.
    ///
    /// Returns: JSON lines until the reader closes the pipe (exit 0) or the session goes away
    /// (exit 2). Exit 2 at once, with the reason on stderr, when the session's server predates
    /// this command.
    Watch {
        /// Output as JSON. The only format: accepted so that `--json` is never an error
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// Bring back a pane that was closed lately
    ///
    /// The session remembers its last 10 closed terminal panes, in memory only - a restart
    /// forgets them. A pane comes back stacked in the tab it left, or in a new tab when that tab
    /// is gone, in the same directory and under its old handle when that handle is free.
    ///
    /// What comes back is a shell. A pane that ran a coding agent gets the agent's bare resume
    /// typed at the prompt - `claude --resume <id>` for the session it held when it closed - and
    /// a pane that ran a command gets that command typed. Nothing runs until Enter. A plain shell
    /// gets nothing typed.
    ///
    /// A pane leaves the list once it is reopened. A shell or a plugin pane whose own process
    /// exited is not remembered; an agent or a command pane that exited is.
    ///
    /// No flag means `--last`. `--handle` and `--last` need no focused pane, so they work in a
    /// session nobody is attached to.
    ReopenPane {
        /// Reopen the pane that closed most recently (the default)
        #[clap(long, conflicts_with_all = &["handle", "list"])]
        last: bool,
        /// Reopen the closed pane that had this handle
        #[clap(long, value_parser, conflicts_with = "list")]
        handle: Option<String>,
        /// List the closed panes the session remembers, newest first, and reopen nothing
        #[clap(long)]
        list: bool,
        /// With --list, output as JSON
        #[clap(long, requires = "list")]
        json: bool,
    },
    /// Write raw bytes into a pane, as if they had been typed
    Write {
        /// The bytes, as space-separated decimal values (27 91 65 is Escape [ A)
        bytes: Vec<u8>,
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Required: this verb never guesses, so pass --focused for the pane you are in
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
        /// Act on the focused pane, saying so. This verb never guesses a target, so this is how
        /// you name the pane your hands are on. Only valid from inside the session, which is the
        /// only place a focus exists
        #[clap(long, visible_alias = "current", conflicts_with = "pane_id")]
        focused: bool,
    },
    /// Write text into a pane, as if it had been typed
    ///
    /// No newline is added: `send-keys Enter` is how you submit what you wrote.
    ///
    /// With no text and something piped in, the text is read from stdin to EOF - so a multi-line
    /// prompt goes in without shell escaping. Exits 2 if what arrives is empty.
    WriteChars {
        /// The text to write. Leave it out, or pass `-`, to read it from stdin instead (1 MiB max)
        chars: Option<String>,
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Required: this verb never guesses, so pass --focused for the pane you are in
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
        /// Act on the focused pane, saying so. This verb never guesses a target, so this is how
        /// you name the pane your hands are on. Only valid from inside the session, which is the
        /// only place a focus exists
        #[clap(long, visible_alias = "current", conflicts_with = "pane_id")]
        focused: bool,
    },
    /// Paste text into a pane in bracketed paste mode
    ///
    /// The pane's program is told the text was pasted rather than typed, which is what keeps an
    /// editor from auto-indenting it and a shell from running each line as it arrives.
    ///
    /// With no text and something piped in, the text is read from stdin to EOF - so a file goes in
    /// without shell escaping. Exits 2 if what arrives is empty.
    Paste {
        /// The text to paste. Leave it out, or pass `-`, to read it from stdin instead (1 MiB max)
        chars: Option<String>,
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Required: this verb never guesses, so pass --focused for the pane you are in
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
        /// Act on the focused pane, saying so. This verb never guesses a target, so this is how
        /// you name the pane your hands are on. Only valid from inside the session, which is the
        /// only place a focus exists
        #[clap(long, visible_alias = "current", conflicts_with = "pane_id")]
        focused: bool,
    },
    /// Send named keys to a pane
    ///
    /// Keys by name, not by character: `Enter`, `Esc`, `Tab`, `F1`, `Ctrl a`, `Alt Shift b`. Use
    /// `write-chars` for literal text.
    SendKeys {
        /// One key per argument, each a space-separated modifier chain ("Ctrl a", "F1")
        #[clap(value_parser, required = true)]
        keys: Vec<String>,

        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Required: this verb never guesses, so pass --focused for the pane you are in
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
        /// Act on the focused pane, saying so. This verb never guesses a target, so this is how
        /// you name the pane your hands are on. Only valid from inside the session, which is the
        /// only place a focus exists
        #[clap(long, visible_alias = "current", conflicts_with = "pane_id")]
        focused: bool,
    },
    /// Grow or shrink a pane at one of its borders
    Resize {
        /// increase or decrease
        resize: Resize,
        /// The border to move: left, down, up or right. Without it, the pane grows or shrinks on
        /// every side that can move
        direction: Option<Direction>,
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Move focus to the next pane in the tab, wrapping at the end
    FocusNextPane,
    /// Move focus to the previous pane in the tab, wrapping at the start
    FocusPreviousPane,
    /// Focus a pane, and the tab it lives in
    ///
    /// Returns: `from:` and `to:` lines, each `<pane_id> <handle>`. A jump that landed where it
    /// started prints only `to:`. A target no live pane answers to exits 2
    ///
    /// With --no-focus this is an existence probe instead, the same one `go-to-tab-name` has: the
    /// exit code is 0 either way, and stdout is the answer - `id:` and `handle:` if the pane is
    /// there, nothing at all if it is not
    ///
    /// To type into a pane, name it (write-chars --pane-id); no focus is needed first.
    #[clap(visible_alias = "go-to-pane")]
    FocusPaneId {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns
        pane_id: String,
        /// Leave focus where it is and only report what the target names. Read stdout for the
        /// answer: `id:` and `handle:` mean the pane is there, empty means it is not. The exit
        /// code stays 0 for both
        #[clap(long, value_parser)]
        no_focus: bool,
    },
    /// Move focus back to the pane it was on before the current one
    FocusLastPane,
    /// Move focus to the neighbouring pane in a direction, stopping at the edge of the tab
    MoveFocus {
        /// right, left, up or down
        direction: Direction,
    },
    /// Move focus to the neighbouring pane in a direction, or to the neighbouring tab at the edge
    MoveFocusOrTab {
        /// right, left, up or down
        direction: Direction,
    },
    /// Move a pane to a different place in its tab's layout
    MovePane {
        /// right, left, up or down. Without it, the pane rotates forwards through the layout
        direction: Option<Direction>,
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Rotate a pane backwards through its tab's layout
    MovePaneBackwards {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Clear a pane's screen and its scrollback
    Clear {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
        /// Act on the focused pane, saying so. This verb never guesses a target, so this is how
        /// you name the pane your hands are on. Only valid from inside the session, which is the
        /// only place a focus exists
        #[clap(long, visible_alias = "current", conflicts_with = "pane_id")]
        focused: bool,
        /// Skip the confirmation. A script that means this says so here; without it, and with
        /// nothing to answer a prompt, the command refuses rather than hanging
        #[clap(long)]
        yes: bool,
    },
    /// Print what a pane is showing
    ///
    /// The pane is not optional: without --pane-id this prints the panes you could have asked for,
    /// grouped by tab, on stderr and exits 2. "The focused pane" is not a thing a command run from
    /// outside a pane can mean.
    ///
    /// One pane prints its content and nothing else - no header, no trailing summary. Several
    /// panes, or --all, print one JSON object per line instead: {"pane_id","handle","content"}.
    /// The shape follows what was asked for, so a sweep of one pane is still the bare content.
    DumpScreen {
        /// Write the content to this file instead of stdout. An existing file is overwritten,
        /// like any other command that takes an output path
        #[clap(value_parser, conflicts_with = "path")]
        file: Option<PathBuf>,

        /// The same file, spelled as a flag. Give it one way or the other, not both
        #[clap(long, value_parser)]
        path: Option<PathBuf>,

        /// Include the whole scrollback, not just the visible screen. A long-lived pane's
        /// scrollback can be megabytes
        #[clap(short, long)]
        full: bool,

        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Required: see above. Repeat it to dump several
        /// panes in one call, which is one JSON line each and one connection rather than N
        #[clap(short, long, value_parser)]
        pane_id: Vec<String>,

        /// Every pane in the session, in list-panes order, as the same JSON lines. A session with
        /// no panes to dump prints nothing and exits 0
        #[clap(long, conflicts_with = "pane_id")]
        all: bool,

        /// Keep the ANSI escape sequences, so colour and styling survive the dump
        #[clap(short, long)]
        ansi: bool,
    },
    /// Print the session's current layout, as the KDL a `--layout` would take
    ///
    /// Prints the layout and nothing else.
    DumpLayout,
    /// Write the session's resurrection state to disk now, rather than waiting for the next tick
    SaveSession {
        /// Also copy the saved state into the snapshot archive, as a manual snapshot
        #[clap(long)]
        archive: bool,
    },
    /// Open a pane's scrollback in a new pane running your $EDITOR
    EditScrollback {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,

        /// Preserve ANSI styling in the scrollback dump
        #[clap(short, long)]
        ansi: bool,
    },
    /// Scroll a pane up one line
    ScrollUp {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Scroll a pane down one line
    ScrollDown {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Scroll a pane to the bottom of its scrollback, where new output arrives
    ScrollToBottom {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Scroll a pane to the top of its scrollback
    ScrollToTop {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Scroll a pane up one screenful
    PageScrollUp {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Scroll a pane down one screenful
    PageScrollDown {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Scroll a pane up half a screenful
    HalfPageScrollUp {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Scroll a pane down half a screenful
    HalfPageScrollDown {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Toggle a pane between filling its tab and the tab's normal layout
    ToggleFullscreen {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Toggle a pane between filling the whole terminal - status and tab bars included - and the
    /// tab's normal layout
    ToggleNoUiFullscreen {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Toggle every pane frame in the session between the configured style and none
    TogglePaneFrames,
    /// Switch the focused stack between showing its titles in a column (vertical) and in a row
    /// (horizontal)
    ToggleStackListOrientation {
        #[clap(
            short,
            long,
            value_parser,
            help = "Target the stack holding a specific pane by ID (eg. terminal_1, plugin_2, or 3)"
        )]
        pane_id: Option<String>,
    },
    /// Set the frame style for the whole session, rather than toggling it
    ///
    /// Lasts for the life of the session; `pane_frame_style` in the config is the persistent form.
    SetPaneFrameStyle {
        /// full (a box around each pane), titles (a title row only), top_only (a title row with a
        /// rule and no separators between panes), or none
        #[clap(value_enum, value_parser)]
        style: PaneFrameStyle,
    },
    #[clap(
        about = "Show all bars if any are hidden, otherwise hide the named bars (all bars if none are named)"
    )]
    ToggleBars {
        #[clap(
            value_parser,
            help = "Bars to hide, eg. tab-bar, status-bar, compact-bar, a plugin alias or location, or all"
        )]
        bars: Vec<String>,
    },
    #[clap(about = "Hide the named bars (all bars if none are named) in every tab")]
    HideBars {
        #[clap(
            value_parser,
            help = "Bars to hide, eg. tab-bar, status-bar, compact-bar, a plugin alias or location, or all"
        )]
        bars: Vec<String>,
    },
    #[clap(about = "Show all hidden bars")]
    ShowBars,
    /// Toggle whether typing into one pane of a tab types into all of them
    ToggleActiveSyncTab {
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Open a pane, running a command or your shell
    ///
    /// Returns: `pane_id: terminal_<id>` or `pane_id: plugin_<id>`, and `handle: <two-word
    /// handle>`. Without placement flags, new_pane_default selects split or stacked.
    ///
    /// Where it lands: beside the focused pane by default, beside the pane --near names, in the tab
    /// --in-tab or --tab-id names, or in a tab of its own with --new-tab, which reports `tab_id:`.
    NewPane {
        /// Split towards right or down, overriding new_pane_default
        #[clap(short, long, value_parser, conflicts_with("floating"))]
        direction: Option<Direction>,

        /// The command to run in the pane, after a `--`. Without one the pane runs your shell
        #[clap(last(true))]
        command: Vec<String>,

        /// Open a plugin pane instead of a terminal, by plugin url (file:/path/to.wasm, an alias
        /// from the config, or https://...)
        #[clap(short, long, conflicts_with("command"), conflicts_with("direction"))]
        plugin: Option<String>,

        /// Change the working directory of the new pane
        #[clap(long, value_parser)]
        cwd: Option<PathBuf>,

        /// Open the new pane in floating mode
        #[clap(short, long)]
        floating: bool,

        /// Open the new pane on top of an existing one, suspending that pane until this one closes
        #[clap(short, long, conflicts_with("floating"), conflicts_with("direction"))]
        in_place: bool,

        /// With --in-place, close the pane that was replaced instead of suspending it
        #[clap(long, requires("in_place"))]
        close_replaced_pane: bool,

        /// With --in-place, the pane to open on top of: terminal_1, plugin_2, a bare integer,
        /// a handle like sunny-otter, or a pane uuid. Without this, the focused pane
        #[clap(
            long,
            value_parser,
            requires("in_place"),
            conflicts_with("near_current_pane")
        )]
        pane_id: Option<String>,

        /// Name of the new pane
        #[clap(short, long, value_parser)]
        name: Option<String>,

        /// Close the pane immediately when its command exits
        #[clap(short, long, requires("command"))]
        close_on_exit: bool,
        /// Start the command suspended, only running it once someone presses ENTER in the pane
        #[clap(short, long, requires("command"))]
        start_suspended: bool,
        #[clap(
            long,
            requires("command"),
            help = "Watch the pane: notify each time its command finishes or its output goes quiet, until the watch is turned off"
        )]
        notify: bool,
        /// With --plugin, the plugin's configuration as key=value pairs, comma separated
        #[clap(long, value_parser)]
        configuration: Option<PluginUserConfiguration>,
        /// With --plugin, recompile the plugin instead of loading it from the wasm cache
        #[clap(long, value_parser)]
        skip_plugin_cache: bool,
        /// The x coordinates if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(short, long, requires("floating"))]
        x: Option<String>,
        /// The y coordinates if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(short, long, requires("floating"))]
        y: Option<String>,
        /// The width if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(long, requires("floating"))]
        width: Option<String>,
        /// The height if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(long, requires("floating"))]
        height: Option<String>,
        /// Whether to pin a floating pane so that it is always on top
        #[clap(long, requires("floating"))]
        pinned: Option<bool>,
        /// Open the pane into a stack with the pane it opens beside. Fails if that pane cannot be
        /// stacked, rather than opening the pane somewhere else
        #[clap(long, conflicts_with("floating"), conflicts_with("direction"))]
        stacked: bool,
        /// Wait until the pane closes, then exit with the command's exit status. Waiting replaces
        /// the report: a blocking run prints no `pane_id:`, because the status is the answer
        #[clap(short, long)]
        blocking: bool,

        /// Wait until the command exits 0 or its pane closes, then exit with its status. Prints no
        /// `pane_id:`, as above
        #[clap(
            long,
            conflicts_with("blocking"),
            conflicts_with("block_until_exit_failure"),
            conflicts_with("block_until_exit")
        )]
        block_until_exit_success: bool,

        /// Wait until the command exits non-zero or its pane closes, then exit with its status.
        /// Prints no `pane_id:`, as above
        #[clap(
            long,
            conflicts_with("blocking"),
            conflicts_with("block_until_exit_success"),
            conflicts_with("block_until_exit")
        )]
        block_until_exit_failure: bool,

        /// Wait until the command exits either way or its pane closes, then exit with its status.
        /// Prints no `pane_id:`, as above
        #[clap(
            long,
            conflicts_with("blocking"),
            conflicts_with("block_until_exit_success"),
            conflicts_with("block_until_exit_failure")
        )]
        block_until_exit: bool,

        #[clap(skip)]
        unblock_condition: Option<UnblockCondition>,

        /// Put the pane in a tab of its own, made now, and report `tab_id:` as well as the pane.
        /// With a NAME the tab is called that; bare, zellij names it as it names any new tab. The
        /// pane in it cannot be named with --name or drawn with --borderless: rename it once it
        /// is there
        #[clap(
            long,
            value_name = "NAME",
            num_args(0..=1),
            conflicts_with("direction"),
            conflicts_with("stacked"),
            conflicts_with("in_place"),
            conflicts_with("floating"),
            conflicts_with("tab_id"),
            conflicts_with("near_current_pane"),
            conflicts_with("blocking"),
            conflicts_with("name"),
            conflicts_with("borderless")
        )]
        new_tab: Option<Option<String>>,

        /// Open the pane beside the pane this command was run from, rather than beside whichever
        /// pane the user is focused on
        #[clap(long)]
        near_current_pane: bool,
        /// Open the pane beside this one, in whatever tab it lives in: terminal_1, a bare integer
        /// (3 means terminal_3), a handle like sunny-otter, or a pane uuid. It must name a terminal
        /// pane - a plugin pane cannot anchor one
        #[clap(
            long,
            value_name = "PANE",
            value_parser,
            conflicts_with("near_current_pane"),
            conflicts_with("in_place"),
            conflicts_with("tab_id"),
            conflicts_with("in_tab"),
            conflicts_with("new_tab")
        )]
        near: Option<String>,
        /// Open the pane beside the pane this command was run from and leave every client's focus
        /// where it is. The default when an agent runs this
        #[clap(long)]
        no_focus: bool,
        /// Take the focus even when an agent runs this. An agent's new pane leaves the person's
        /// focus alone by default: the caller is an agent when AGENT_SESSION_ID, AGENT_KIND or a
        /// harness's own session variable is set
        #[clap(long, conflicts_with("no_focus"), conflicts_with("in_tab"))]
        focus: bool,
        /// Draw the pane without a frame (warning: a borderless pane cannot be moved with the
        /// mouse)
        #[clap(long, value_parser)]
        borderless: Option<bool>,
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(
            long,
            value_parser,
            conflicts_with("near_current_pane"),
            conflicts_with("in_place")
        )]
        tab_id: Option<usize>,
        /// Border line style, eg. "double" or "top:double,left:single,rounded"
        #[clap(long, value_parser)]
        border_style: Option<String>,
        /// A tab that already exists, by name or by stable id, without going there: nothing moves
        /// the focus. A tab nothing answers to is a miss and nothing is created
        #[clap(
            long,
            value_name = "NAME_OR_ID",
            value_parser,
            conflicts_with("tab_id"),
            conflicts_with("new_tab"),
            conflicts_with("near_current_pane"),
            conflicts_with("in_place")
        )]
        in_tab: Option<String>,

        #[clap(flatten)]
        ready: ReadyFlags,
    },
    /// Open a file in a new pane running your $EDITOR
    ///
    /// Returns: `pane_id: terminal_<id>` and `handle: <two-word handle>`
    Edit {
        /// The file to open. A relative path is resolved against --cwd, or the current directory
        file: PathBuf,

        /// Split towards right or down, overriding new_pane_default
        #[clap(short, long, value_parser, conflicts_with("floating"))]
        direction: Option<Direction>,

        /// Put the cursor on this line when the editor opens
        #[clap(short, long, value_parser)]
        line_number: Option<usize>,

        /// Open the new pane in floating mode
        #[clap(short, long)]
        floating: bool,

        /// Open the new pane in place of the current pane, temporarily suspending it
        #[clap(short, long, conflicts_with("floating"), conflicts_with("direction"))]
        in_place: bool,

        /// Close the replaced pane instead of suspending it (only effective with --in-place)
        #[clap(long, requires("in_place"))]
        close_replaced_pane: bool,

        /// Change the working directory of the editor
        #[clap(long, value_parser)]
        cwd: Option<PathBuf>,
        /// The x coordinates if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(short, long, requires("floating"))]
        x: Option<String>,
        /// The y coordinates if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(short, long, requires("floating"))]
        y: Option<String>,
        /// The width if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(long, requires("floating"))]
        width: Option<String>,
        /// The height if the pane is floating as a bare integer (eg. 1) or percent (eg. 10%)
        #[clap(long, requires("floating"))]
        height: Option<String>,
        /// Whether to pin a floating pane so that it is always on top
        #[clap(long, requires("floating"))]
        pinned: Option<bool>,
        /// Open the pane beside the pane this command was run from, rather than beside whichever
        /// pane the user is focused on
        #[clap(long)]
        near_current_pane: bool,
        /// Open the pane beside the pane this command was run from and leave every client's focus
        /// where it is
        #[clap(long)]
        no_focus: bool,
        /// Draw the pane without a frame (warning: a borderless pane cannot be moved with the
        /// mouse)
        #[clap(short, long, value_parser)]
        borderless: Option<bool>,
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(
            long,
            value_parser,
            conflicts_with("near_current_pane"),
            conflicts_with("in_place")
        )]
        tab_id: Option<usize>,
        /// Border line style, eg. "double" or "top:double,left:single,rounded"
        #[clap(long, value_parser)]
        border_style: Option<String>,

        #[clap(flatten)]
        ready: ReadyFlags,
    },
    /// Put every client of this session into an input mode
    SwitchMode {
        /// locked, normal, pane, tab, resize, move, search, session, scroll, prompt, tmux or enter
        input_mode: InputMode,
    },
    /// Toggle a pane between floating and embedded in its tab's layout
    TogglePaneEmbedOrFloating {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Toggle whether a tab's floating panes are shown, opening one if the tab has none
    ///
    /// Use `show-floating-panes` or `hide-floating-panes` to say which state you want rather than
    /// flipping whichever one the tab is in.
    ToggleFloatingPanes {
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Show a tab's floating panes, rather than toggling them
    ///
    /// Exits 0 if they were hidden and are now shown, 2 if they were already shown, 1 if there is
    /// no such tab.
    ShowFloatingPanes {
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Hide a tab's floating panes, rather than toggling them
    ///
    /// Exits 0 if they were shown and are now hidden, 2 if they were already hidden, 1 if there is
    /// no such tab.
    HideFloatingPanes {
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Ask whether a tab's floating panes are shown
    ///
    /// Prints `visible: true` or `visible: false`, and exits 0 either way: both are answers, and
    /// only a tab nothing answers to is a miss. A tab that is not there exits 2.
    AreFloatingPanesVisible {
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Close a pane, killing whatever runs in it
    ///
    /// Prints `closed: <pane id>`. A pane that is not there is a miss: a message on stderr and
    /// exit 2. Without --pane-id this closes the focused pane, which is only meaningful from
    /// inside a pane.
    ClosePane {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Required: this verb never guesses, so pass --focused for the pane you are in
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
        /// Act on the focused pane, saying so. This verb never guesses a target, so this is how
        /// you name the pane your hands are on. Only valid from inside the session, which is the
        /// only place a focus exists
        #[clap(long, visible_alias = "current", conflicts_with = "pane_id")]
        focused: bool,
        /// Skip the confirmation. A script that means this says so here; without it, and with
        /// nothing to answer a prompt, the command refuses rather than hanging
        #[clap(long)]
        yes: bool,
    },
    /// Give a pane a name, which is what its frame and the TITLE column then show
    RenamePane {
        /// The new name
        name: String,
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Drop a name set by `rename-pane`, so the pane goes back to naming itself after its command
    UndoRenamePane {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    /// Move focus to the next tab by display position, wrapping at the end
    GoToNextTab,
    /// Move focus to the previous tab by display position, wrapping at the start
    GoToPreviousTab,
    /// Close a tab and every pane in it
    ///
    /// Prints `closed: <tab id> <tab name>`. A tab that is not there is a miss: a message on
    /// stderr and exit 2. Without --tab-id this closes the current tab, which is only meaningful
    /// from inside a pane.
    CloseTab {
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Required: this verb never guesses, so pass --focused for the tab you are in
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
        /// Act on the focused tab, saying so. This verb never guesses a target, so this is how
        /// you name the tab your hands are on. Only valid from inside the session, which is the
        /// only place a focus exists
        #[clap(long, visible_alias = "current", conflicts_with = "tab_id")]
        focused: bool,
        /// Skip the confirmation. A script that means this says so here; without it, and with
        /// nothing to answer a prompt, the command refuses rather than hanging
        #[clap(long)]
        yes: bool,
    },
    /// Focus the tab at a display position
    ///
    /// Prints `from:` and `to:` lines, each `<tab id> <tab name>`, for the tab focus left and the
    /// tab it landed on. A switch that did not move prints only `to:`. A position no tab sits at
    /// is a miss: a message on stderr and exit 2.
    GoToTab {
        /// The 1-based display position: 1 is the leftmost tab. This is the POSITION column of
        /// `list-tabs` plus one, not the TAB_ID column
        index: u32,
    },
    /// Focus the tab with a given name
    ///
    /// Prints `from:` and `to:` lines, each `<tab id> <tab name>`, for a real switch. When
    /// --create makes the tab it prints `id: <tab id>` instead, then `pane_id:` and `handle:` for
    /// the pane the new tab opened on. A name no tab answers to is a miss: a message on stderr and
    /// exit 2.
    ///
    /// With --no-focus and without --create this is an existence probe instead: the exit code is 0
    /// either way, and stdout is the answer - `id: <tab id>` if the tab is there, nothing at all
    /// if it is not.
    ///
    /// To type into a pane, name it (write-chars --pane-id); no focus is needed first.
    GoToTabName {
        /// The tab name, matched exactly - the NAME column of `list-tabs`
        name: String,
        /// Create the tab if no tab answers to that name
        #[clap(short, long, value_parser)]
        create: bool,
        /// Leave focus where it is, whether the tab already existed or was just created.
        /// Without --create, read stdout for the answer: a tab ID means it exists, empty means it
        /// does not. The exit code stays 0 for both.
        #[clap(long, value_parser)]
        no_focus: bool,
    },
    /// Give a tab a name, which is what the tab bar and the NAME column then show
    RenameTab {
        /// The new name
        name: String,
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Drop a name set by `rename-tab`, so the tab goes back to its numbered default
    UndoRenameTab {
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Focus a tab by its stable id
    ///
    /// Prints `from:` and `to:` lines, each `<tab id> <tab name>`. An id no tab answers to is a
    /// miss: a message on stderr and exit 2.
    GoToTabById {
        /// The stable id, from the TAB_ID column of `list-tabs`
        id: u64,
    },
    /// Close a tab by its stable id
    ///
    /// Prints `closed: <tab id> <tab name>`. An id no tab answers to is a miss: a message on
    /// stderr and exit 2.
    CloseTabById {
        /// The stable id, from the TAB_ID column of `list-tabs`
        id: u64,
    },
    /// Rename a tab by its stable id
    RenameTabById {
        /// The stable id, from the TAB_ID column of `list-tabs`
        id: u64,
        /// The new name
        name: String,
    },
    /// Create a tab, optionally from a layout
    ///
    /// Returns: `tab_id: <id>`, then `pane_id:` and `handle:` for the pane the tab opened on. A
    /// tab made from a layout gets whatever panes the layout names; otherwise it opens one pane
    /// running your shell or --initial-command.
    NewTab {
        /// A layout to build the tab from: a name in the layout directory, or a path to a file
        #[clap(short, long, value_parser, conflicts_with = "layout_string")]
        layout: Option<PathBuf>,

        /// A KDL layout as a string, instead of a file to read it from
        #[clap(long, value_parser, conflicts_with = "layout")]
        layout_string: Option<String>,

        /// Where to look for the --layout name, overriding the configured layout directory
        #[clap(long, value_parser, requires("layout"))]
        layout_dir: Option<PathBuf>,

        /// Name of the new tab. Without one the tab is numbered
        #[clap(short, long, value_parser)]
        name: Option<String>,

        /// The working directory the tab's panes start in
        #[clap(short, long, value_parser)]
        cwd: Option<PathBuf>,

        /// The command to run in the tab's first pane, after a `--`. Without one it runs your shell
        #[clap(value_parser, conflicts_with("initial_plugin"), last(true))]
        initial_command: Vec<String>,

        /// Load a plugin in the tab's first pane instead of a terminal, by plugin url
        #[clap(long, value_parser, conflicts_with("initial_command"))]
        initial_plugin: Option<String>,

        /// Close the pane immediately when its command exits
        #[clap(long, requires("initial_command"))]
        close_on_exit: bool,

        /// Start the command suspended, only running it after you first press ENTER
        #[clap(long, requires("initial_command"))]
        start_suspended: bool,

        /// Wait until the command exits 0 or its pane closes, then exit with its status. Prints no
        /// `pane_id:`, as above
        #[clap(
            long,
            requires("initial_command"),
            conflicts_with("block_until_exit_failure"),
            conflicts_with("block_until_exit")
        )]
        block_until_exit_success: bool,

        /// Wait until the command exits non-zero or its pane closes, then exit with its status.
        /// Prints no `pane_id:`, as above
        #[clap(
            long,
            requires("initial_command"),
            conflicts_with("block_until_exit_success"),
            conflicts_with("block_until_exit")
        )]
        block_until_exit_failure: bool,

        /// Wait until the command exits either way or its pane closes, then exit with its status.
        /// Prints no `pane_id:`, as above
        #[clap(
            long,
            requires("initial_command"),
            conflicts_with("block_until_exit_success"),
            conflicts_with("block_until_exit_failure")
        )]
        block_until_exit: bool,

        /// Create the tab and leave every client's focus where it is. The default when an agent
        /// runs this
        #[clap(long)]
        no_focus: bool,

        /// Go to the new tab even when an agent runs this. An agent's new tab leaves the person's
        /// focus alone by default: the caller is an agent when AGENT_SESSION_ID, AGENT_KIND or a
        /// harness's own session variable is set
        #[clap(long, conflicts_with("no_focus"))]
        focus: bool,

        #[clap(flatten)]
        ready: ReadyFlags,
    },
    /// Move a tab in the specified direction. [right|left]
    ///
    /// Prints `from:` and `to:` lines, each a 0-based display position - the same numbers
    /// list-tabs prints in its POSITION column. A tab that is not there is a miss: a message on
    /// stderr and exit 2. Without --tab-id this moves the current tab, which is only meaningful
    /// from inside a pane.
    MoveTab {
        /// right or left: swap the tab with its neighbour on that side
        #[clap(
            value_parser,
            required_unless_present = "to_index",
            conflicts_with = "to_index"
        )]
        direction: Option<Direction>,
        /// Move the tab to this 0-based display position, shifting the tabs in between rather
        /// than swapping. Past the last position it lands at the end
        #[clap(long, value_parser)]
        to_index: Option<usize>,
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Apply the previous swap layout to a tab
    ///
    /// Swap layouts are the alternative arrangements a layout file declares; this walks backwards
    /// through them.
    PreviousSwapLayout {
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Apply the next swap layout to a tab
    ///
    /// Swap layouts are the alternative arrangements a layout file declares; this walks forwards
    /// through them.
    NextSwapLayout {
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Apply the tiled swap layout with the given name, leaving floating pane visibility and focus
    /// untouched
    ///
    /// Exits with status 1 if no tiled swap layout with that name fits the current pane count
    ApplyTiledSwapLayout {
        /// The name of the tiled swap layout, as declared in the layout file
        #[clap(value_parser)]
        name: String,
        /// Target a specific tab by ID
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Apply the floating swap layout with the given name, leaving floating pane visibility and
    /// focus untouched
    ///
    /// Exits with status 1 if no floating swap layout with that name fits the current pane count
    ApplyFloatingSwapLayout {
        /// The name of the floating swap layout, as declared in the layout file
        #[clap(value_parser)]
        name: String,
        /// Target a specific tab by ID
        #[clap(short, long, value_parser)]
        tab_id: Option<usize>,
    },
    /// Rearrange the panes of a tab into a layout
    ///
    /// The tab's existing panes are placed into the layout's slots. Panes the layout has no room
    /// for are closed, unless --retain-existing-terminal-panes or its plugin twin is passed.
    OverrideLayout {
        /// A path to a layout file
        #[clap(
            value_parser,
            required_unless_present = "layout_string",
            conflicts_with = "layout_string"
        )]
        layout: Option<PathBuf>,

        /// A KDL layout as a string, instead of a file to read it from
        #[clap(long, value_parser, conflicts_with = "layout")]
        layout_string: Option<String>,

        /// Where to look for the layout by name, overriding the configured layout directory
        #[clap(long, value_parser)]
        layout_dir: Option<PathBuf>,

        /// Keep terminal panes the layout has no room for, instead of closing them
        #[clap(long)]
        retain_existing_terminal_panes: bool,

        /// Keep plugin panes the layout has no room for, instead of closing them
        #[clap(long)]
        retain_existing_plugin_panes: bool,

        /// Apply only the layout's first tab, to the focused tab, instead of every tab it declares
        #[clap(long)]
        apply_only_to_active_tab: bool,
    },
    /// Reload a running plugin's wasm, or start it if it is not running
    ///
    /// The reload is how a plugin under development picks up a rebuild without its pane moving.
    StartOrReloadPlugin {
        /// The plugin url: file:/path/to.wasm, an alias from the config, or https://...
        url: String,
        /// The plugin's configuration as key=value pairs, comma separated
        #[clap(short, long, value_parser)]
        configuration: Option<PluginUserConfiguration>,
    },
    /// Focus a plugin's pane if it is already running, otherwise open it
    ///
    /// Prints nothing: the plugin's pane is built on the plugin thread after this has been
    /// answered, so there is no id to report. `list-panes` is how you find the pane afterwards.
    LaunchOrFocusPlugin {
        /// Open it as a floating pane
        #[clap(short, long, value_parser)]
        floating: bool,
        /// Open it on top of the focused pane, suspending that pane until this one closes
        #[clap(short, long, value_parser)]
        in_place: bool,
        /// With --in-place, close the pane that was replaced instead of suspending it
        #[clap(long, requires("in_place"))]
        close_replaced_pane: bool,
        /// If the plugin is already running in another tab, move its pane here rather than
        /// focusing the tab it is in
        #[clap(short, long, value_parser)]
        move_to_focused_tab: bool,
        /// The plugin url: file:/path/to.wasm, an alias from the config, or https://...
        url: String,
        /// The plugin's configuration as key=value pairs, comma separated. A plugin running under
        /// a different configuration counts as a different plugin
        #[clap(short, long, value_parser)]
        configuration: Option<PluginUserConfiguration>,
        /// Recompile the plugin instead of loading it from the wasm cache
        #[clap(short, long, value_parser)]
        skip_plugin_cache: bool,
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(long, value_parser, conflicts_with("in_place"))]
        tab_id: Option<usize>,
    },
    /// Open a plugin in a new pane, even if it is already running elsewhere
    ///
    /// Prints nothing - see `launch-or-focus-plugin`. `zellij plugin` makes a plugin pane through
    /// the pane-creating path instead, and that one does report what it made.
    LaunchPlugin {
        /// Open it as a floating pane
        #[clap(short, long, value_parser)]
        floating: bool,
        /// Open it on top of the focused pane, suspending that pane until this one closes
        #[clap(short, long, value_parser)]
        in_place: bool,
        /// With --in-place, close the pane that was replaced instead of suspending it
        #[clap(long, requires("in_place"))]
        close_replaced_pane: bool,
        /// The plugin url: file:/path/to.wasm or https://...
        url: Url,
        /// The plugin's configuration as key=value pairs, comma separated
        #[clap(short, long, value_parser)]
        configuration: Option<PluginUserConfiguration>,
        /// Recompile the plugin instead of loading it from the wasm cache
        #[clap(short, long, value_parser)]
        skip_plugin_cache: bool,
        /// Open the pane and leave every client's focus where it is
        #[clap(long)]
        no_focus: bool,
        /// The tab, by the stable id in the TAB_ID column of `zellij action list-tabs` - not
        /// the 1-based display position `go-to-tab` takes. Without this, the focused tab
        #[clap(long, value_parser, conflicts_with("in_place"))]
        tab_id: Option<usize>,
    },
    /// Rename this session
    ///
    /// The name is what `zellij ls` lists and `zellij attach` takes. Panes that predate the rename
    /// keep the old name in their $ZELLIJ_SESSION_NAME until they are replaced.
    RenameSession {
        /// The new session name
        name: String,
    },
    /// Send data to one or more plugins, launch them if they are not running.
    #[clap(override_usage(
r#"
zellij action pipe [OPTIONS] [--] <PAYLOAD>

* Send data to a specific plugin:

zellij action pipe --plugin file:/path/to/my/plugin.wasm --name my_pipe_name -- my_arbitrary_data

* To all running plugins (that are listening):

zellij action pipe --name my_pipe_name -- my_arbitrary_data

* Pipe data into this command's STDIN and get output from the plugin on this command's STDOUT

tail -f /tmp/my-live-logfile | zellij action pipe --name logs --plugin https://example.com/my-plugin.wasm | wc -l
"#))]
    Pipe {
        /// The name of the pipe
        #[clap(short, long, value_parser, display_order(1))]
        name: Option<String>,
        /// The data to send down this pipe. Given here it is the WHOLE pipe and STDIN is never read;
        /// leave it blank to send what arrives on STDIN instead
        payload: Option<String>,

        #[clap(short, long, value_parser, display_order(2))]
        /// The args of the pipe
        args: Option<PluginUserConfiguration>, // TODO: we might want to not re-use
        // PluginUserConfiguration
        /// The plugin url (eg. file:/tmp/my-plugin.wasm) to direct this pipe to, if not specified,
        /// will be sent to all plugins, if specified and is not running, the plugin will be launched
        #[clap(short, long, value_parser, display_order(3))]
        plugin: Option<String>,
        /// The plugin configuration (note: the same plugin with different configuration is
        /// considered a different plugin for the purposes of determining the pipe destination)
        #[clap(short('c'), long, value_parser, display_order(4))]
        plugin_configuration: Option<PluginUserConfiguration>,
        /// Launch a new plugin even if one is already running
        #[clap(short('l'), long, display_order(5))]
        force_launch_plugin: bool,
        /// If launching a new plugin, skip cache and force-compile the plugin
        #[clap(short('s'), long, display_order(6))]
        skip_plugin_cache: bool,
        /// If launching a plugin, should it be floating or not, defaults to floating
        #[clap(short('f'), long, value_parser, display_order(7))]
        floating_plugin: Option<bool>,
        /// If launching a plugin, launch it in-place (on top of the current pane)
        #[clap(
            short('i'),
            long,
            value_parser,
            conflicts_with("floating_plugin"),
            display_order(8)
        )]
        in_place_plugin: Option<bool>,
        /// If launching a plugin, specify its working directory
        #[clap(short('w'), long, value_parser, display_order(9))]
        plugin_cwd: Option<PathBuf>,
        /// If launching a plugin, specify its pane title
        #[clap(short('t'), long, value_parser, display_order(10))]
        plugin_title: Option<String>,
        #[clap(
            long,
            value_parser,
            display_order(11),
            conflicts_with_all(&["floating_plugin", "in_place_plugin"]),
            help = "If launching a plugin, open it as a popup for the user looking at the calling pane (pane, center, mouse, cursor, top-left, top-right, bottom-left or bottom-right)"
        )]
        popup: Option<crate::data::PipePopupPlacement>,
        #[clap(
            long,
            value_parser,
            display_order(12),
            requires("popup"),
            help = "Open the --popup as an information popup that does not take key focus (e.g. --popup top-right --popup-no-focus)"
        )]
        popup_no_focus: bool,
        #[clap(
            long,
            value_parser,
            display_order(13),
            requires("popup"),
            conflicts_with("popup_no_focus"),
            help = "Send every key to the --popup, including the ones bound to Zellij actions (e.g. --popup center --popup-capture-all-keys)"
        )]
        popup_capture_all_keys: bool,
        #[clap(
            long,
            value_parser,
            display_order(14),
            requires("popup"),
            conflicts_with("popup_no_focus"),
            help = "What a click outside the --popup does: block (ignore it) or close (close the popup) (e.g. --popup mouse --popup-outside-click close)"
        )]
        popup_outside_click: Option<crate::data::OutsideClick>,
        /// Seconds the session may say NOTHING before this gives up and exits 2. The window is
        /// idle time, not a budget for the call: every answer restarts it, and time spent
        /// waiting on STDIN is outside it, so a `tail -f | zellij pipe` is unaffected. `0` waits
        /// forever, which only a plugin that received the message can end
        #[clap(long, value_parser, default_value = "30", display_order(11))]
        timeout: u64,
    },
    /// List the clients attached to this session
    ///
    /// Returns: one row per client - id, focused pane, running command, tty, terminal size, and
    /// whether the row is the client asking - or the ClientInfo array with --json
    ListClients {
        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// List all panes in the current session
    ///
    /// Returns: one row per pane, every column - tab, handle, command, state, geometry - or the
    /// same information as JSON with --json
    ListPanes {
        /// Accepted and ignored: tab columns are always printed
        #[clap(short, long, value_parser)]
        tab: bool,

        /// Accepted and ignored: command columns are always printed
        #[clap(short, long, value_parser)]
        command: bool,

        /// Accepted and ignored: state columns are always printed
        #[clap(short, long, value_parser)]
        state: bool,

        /// Accepted and ignored: geometry columns are always printed
        #[clap(short, long, value_parser)]
        geometry: bool,

        /// Also list the panes you cannot select - plugin panes the UI hides, suppressed panes
        #[clap(short, long, value_parser)]
        all: bool,

        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,

        /// Accepted and ignored: a retired flag that older callers still pass
        #[clap(long, value_parser, hide = true)]
        report_withheld: bool,
    },
    /// List all tabs with their information
    ///
    /// Returns: one row per tab, every column - state, dimensions, pane counts, layout - or the
    /// same information as JSON with --json
    ListTabs {
        /// Accepted and ignored: state columns are always printed
        #[clap(short, long, value_parser)]
        state: bool,

        /// Accepted and ignored: dimension columns are always printed
        #[clap(short, long, value_parser)]
        dimensions: bool,

        /// Accepted and ignored: pane-count columns are always printed
        #[clap(short, long, value_parser)]
        panes: bool,

        /// Accepted and ignored: layout columns are always printed
        #[clap(short, long, value_parser)]
        layout: bool,

        /// Accepted and ignored: every column is always printed
        #[clap(short, long, value_parser)]
        all: bool,

        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// List every tab with its panes nested beneath it
    ///
    /// Returns: one line per tab, then its panes indented below it, each line `key: value` pairs
    /// two spaces apart - or the same tree structured with --json
    ListTree {
        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// Show this pane and the agents in its session
    Whoami {
        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// List the panes running a coding agent, and which agent each one is
    ///
    /// A filtered `list-panes`: the panes whose command is a harness this build recognises -
    /// claude, opencode, codex, pi, agy - with the harness's own session id where it exports one.
    /// `SOURCE` says what the row rests on: `command` when only the pane's command matched,
    /// `command+env` when an identity variable was found in the pane's processes as well.
    /// `STATE` is what the agent last reported over OSC 7501 (`state`, `state_msg`, `state_at`
    /// and the other `state_*` keys in --json): working, blocked, done, idle or error.
    ///
    /// Returns: a table, or the same rows with --json. No agents prints the header alone.
    ListAgents {
        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,

        /// Accepted and ignored: a retired flag that older callers still pass
        #[clap(long, value_parser, hide = true)]
        report_withheld: bool,

        /// Ask every live session, not one. Each row gains `session` (a SESSION column, last).
        /// A session that does not answer is named on stderr and skipped
        #[clap(long, value_parser)]
        all_sessions: bool,
    },
    /// Print the last reply of the coding agent in a pane, from its harness's transcript
    ///
    /// The text the agent wrote after the last prompt, tool call or tool result - the answer at
    /// the end of a turn, without the narration between tool calls and without thinking. It is
    /// read from the transcript file the harness writes, found by the session id `list-agents`
    /// shows: claude (`~/.claude/projects`), codex (`~/.codex/sessions`) and pi
    /// (`~/.pi/agent/sessions`), honouring CLAUDE_CONFIG_DIR, CODEX_HOME and PI_CODING_AGENT_DIR
    /// in this command's environment. opencode is not read.
    ///
    ///   zellij action last-reply --pane-id sunny-otter
    ///
    /// Returns: the reply text alone, or with --json a record of pane_id, handle, kind,
    /// agent_id, transcript, state and reply. Exit 2, with the reason on stderr, when the pane
    /// runs no agent, its session id is not known yet, its harness is not read, no transcript is
    /// found, or the agent has written nothing since its last prompt.
    LastReply {
        /// The pane: terminal_1, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-agents` prints the handles of the
        /// panes running an agent
        #[clap(short, long, value_parser)]
        pane_id: String,

        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// Print the command that resumes the last coding agent a pane ran
    ///
    /// After an agent exits back to the shell in a pane, the pane keeps its kind and session id
    /// until another agent runs there or the pane closes (`last_agent` in `list-panes --json`).
    /// This prints the line that resumes that session, kept launch flags included: the line a
    /// reopened pane is prefilled with. A restart of the session forgets it.
    ///
    ///   eval "$(zellij action resume-line)"
    ///   zellij action resume-line --pane sunny-otter
    ///
    /// Returns: the command line alone. Exit 2, with the reason on stderr and nothing on stdout,
    /// when an agent runs in the pane now, the pane has run none, or its session id was never
    /// known. Exit 1 when the session could not be asked.
    ResumeLine {
        /// The pane: terminal_1, a bare integer, a handle like sunny-otter, or a pane uuid.
        /// Default: the pane this command runs in ($ZELLIJ_PANE_ID)
        #[clap(long, value_parser)]
        pane: Option<String>,
    },
    /// Restart the coding agent in a pane: exit it, then start it again in the same pane
    ///
    /// --fresh starts a new session of the same harness. Before the exit it can type --before
    /// into the agent (a hand-off request) and wait for --expect-file to be written, and after
    /// it the new agent gets --seed as its first prompt. --resume starts the same session again
    /// with the harness's resume form (`claude --resume <id>`, `codex resume <id>`).
    ///
    /// Every write goes in as one bracketed paste and an Enter, and only while the agent is idle
    /// (it reported idle, done or error) and nothing is typed into its prompt. The exit is the
    /// harness's own command (`/exit`, `/quit` for pi). The exit is seen when the pane's agent
    /// row is gone and its shell draws a fresh OSC 133 prompt; the new command is typed there.
    /// The command is --launch, else the program the pane ran, with no flags carried over.
    ///
    /// The agent's own pane, and --detach, run the restart in a floating pane that closes when
    /// it succeeds, and answer at once with that pane and the log it writes. While a restart
    /// runs, a marker in the state directory keeps the watchdog from restarting the session.
    ///
    ///   zellij action agent-restart --pane sunny-otter --resume
    ///   zellij action agent-restart --pane sunny-otter --fresh --seed 'Read NOTES.md first.'
    ///
    /// Returns: a record of pane, handle, kind, mode, agent_id (the new agent's, when it
    /// reported one) and command; with --detach, a record of pane, runner and log. Exit 2 when
    /// nothing was done (no agent, a command pane, no session id for --resume), 4 when the agent
    /// never became idle or the --expect-file never came (it still runs), 5 when it did not exit,
    /// 6 when it exited and the relaunch failed (stderr names the command to type).
    #[clap(group(
        clap::ArgGroup::new("agent_restart_mode")
            .required(true)
            .args(&["fresh", "resume"]),
    ))]
    AgentRestart {
        /// The pane: a handle like sunny-otter, terminal_1, a bare integer or a pane uuid
        #[clap(long, value_parser)]
        pane: String,

        /// Start a new session of the same harness
        #[clap(long, value_parser)]
        fresh: bool,

        /// Start the same session again
        #[clap(long, value_parser)]
        resume: bool,

        /// Text to type into the agent before it exits, such as a request to write a hand-off
        #[clap(long, value_parser)]
        before: Option<String>,

        /// A file that must be written after the restart began before the agent is told to exit
        #[clap(long, value_parser)]
        expect_file: Option<PathBuf>,

        /// The new agent's first prompt. With --fresh only
        #[clap(long, value_parser, conflicts_with = "resume")]
        seed: Option<String>,

        /// The command line to start the agent with, typed as given: `claude --model opus`.
        /// Default: the program the pane ran, with none of its flags
        #[clap(long, value_parser)]
        launch: Option<String>,

        /// How long each wait may take: for idle, for the file, for the exit, for the new agent.
        /// A span such as 90s or 10m
        #[clap(long, value_parser, default_value = "10m")]
        timeout: String,

        /// Run the restart in a floating pane that closes when it succeeds, and answer at once.
        /// Implied when the pane is the caller's own
        #[clap(long, value_parser)]
        detach: bool,

        /// Set by --detach on the floating pane it starts: this run is that pane's, so a failure
        /// holds the pane open
        #[clap(long, value_parser, hide = true, conflicts_with = "detach")]
        runner: bool,

        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// Send the coding agent in another pane a message, typed in only when it is safe
    ///
    /// The target is one word, matched against `list-agents` in tiers: a pane handle, then an
    /// agent name or a tab name, then a project (`project_markers`). A handle, name or tab must
    /// match exactly one agent; none or several is a miss, exit 2, with the candidates on stderr.
    /// Several agents in one project are a pick, and stderr names the others. With
    /// --all-sessions and no session in the target, a word that is not a handle, agent name or
    /// tab here is looked for on every host in `remote_hosts` too, except those it lists in
    /// `search_exclude`. A host's cached `find-agent --index` answers for it for 10 minutes, and
    /// a host that timed out is skipped for 5.
    ///
    /// The session types the message in - one bracketed paste, then Enter - only when the agent
    /// reported `idle`, `done` or `error`, nothing typed into its prompt is waiting there, and no
    /// key reached the pane in the last 5 seconds. The check and the typing happen in one step on
    /// the server, and a key that arrives meanwhile waits behind the Enter. Otherwise the session
    /// holds the message, tries again every second, and drops it when it expires. A held message
    /// survives a restart of the session. The message goes in with an envelope that names the
    /// sender, says whether it relays the person's own words (--from-person), and says how to
    /// reply. A Claude Code agent gets the text inside a `<cross-session-message>` wrapper whose
    /// attributes carry the envelope; its UI collapses a short one-line message and shows a longer
    /// one as the raw wrapper. Every other agent gets a one-line envelope above the text. A
    /// message whose paste would pass 600 characters goes in as a one-line stub that names
    /// `zellij action message-show <id>`, which prints the whole text.
    ///
    ///   zellij action send-message --to develop -- 'The build is green; go ahead.'
    ///   zellij action send-message --reply-to 3 -- 'Done.'
    ///
    /// Returns: one record of id, status (delivered, queued, refused or expired), reason, pane,
    /// handle, session, agent and the times; with --wait, the record once the message went in or
    /// the wait ran out. Exit 0 for delivered and queued, 2 for refused, expired or a target that
    /// matched no agent or several.
    SendMessage {
        /// Who gets it: a pane handle, then an agent or tab name, then a project (the repository a
        /// pane works in, by `project_markers`); a lower kind is tried only when a higher names none
        #[clap(long, value_parser, required_unless_present = "reply_to")]
        to: Option<String>,

        /// Answer a message this session delivered: its sender is the target. With --to, the
        /// target is --to's and this only names the message answered
        #[clap(long, value_parser)]
        reply_to: Option<String>,

        /// The message. `-` reads it from stdin
        #[clap(value_parser)]
        text: String,

        /// Seconds a held message waits before it expires. 0 delivers now or refuses. Unset, the
        /// config's `agent_message_expire` decides, and 1800 without it
        #[clap(long, value_parser)]
        expire_s: Option<u64>,

        /// Block until the message is delivered, for at most this many seconds. It waits for
        /// delivery only, never for an answer: a reply arrives in the sender's own prompt
        #[clap(long, value_parser)]
        wait: Option<u64>,

        /// The sender, as host/session/handle. Defaults to this pane on this machine
        #[clap(long, value_parser)]
        from: Option<String>,

        /// The sender's agent name, for the envelope
        #[clap(long, value_parser)]
        from_name: Option<String>,

        /// The sender's tab name, for the envelope. Defaults to this pane's tab
        #[clap(long, value_parser)]
        from_tab: Option<String>,

        /// The text is the person's own words or request, relayed by the sending agent. The
        /// envelope names that person, by `person_name` in this config (`user` when unset), and
        /// says the message comes directly from them. Never set it for an agent's own message
        #[clap(long, value_parser)]
        from_person: bool,

        /// Tell the sender when a held message is delivered: a one-line notice from zellij, as an
        /// expiry notice comes. A message delivered at once gets none; its record already says so.
        /// It costs the sender a turn, so ask only when the timing matters; `message-status <id>`
        /// polls instead
        #[clap(long, value_parser)]
        receipt: bool,

        /// Look for the target in every live session on this machine, not one
        #[clap(long, value_parser)]
        all_sessions: bool,

        /// Run this command on another machine, over ssh: a host listed in `remote_hosts` in this
        /// config. The rest of the command line runs there as given, so that machine's config
        /// decides an unset --expire-s. A host that names this machine sends here
        #[clap(long, value_parser)]
        host: Option<String>,

        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// Say which agent a `send-message` target would reach on this machine, and send nothing
    ///
    /// Every live session is searched, by the same tiers as `send-message`. Another machine's
    /// `zellij_message_agent` and `send-message --all-sessions` ask this of each host before they
    /// pick one; a build without it is skipped.
    ///
    ///   zellij action find-agent handbook --json
    ///
    /// Returns: the tier the word matched at (handle, name, project, pending, place, several,
    /// not_agent or none), the agents it reached with their sessions and handles, the tab a
    /// default harness would start in, a waiting resume line, or a folder of that name, and the
    /// project's recent use on this machine (usage: score, age_s). Exit 0 whatever it found.
    ///
    /// With --index and no word: the answer for every agent handle, agent name, tab name and
    /// project here, keyed by the word in lower case, as JSON. Another machine caches it, so its
    /// next bare-word send reads the cache instead of asking again.
    FindAgent {
        /// The word, as `send-message --to` takes it
        #[clap(
            value_parser,
            required_unless_present = "index",
            conflicts_with = "index"
        )]
        word: Option<String>,

        /// Answer for every word that reaches something here, as JSON
        #[clap(long, value_parser)]
        index: bool,

        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// Show the messages this session holds for its agents, or one message by id
    ///
    /// Returns: the records `send-message` prints, held ones first, then the ones delivered lately.
    /// Exit 2 when an id names no message this session knows.
    MessageStatus {
        /// One message id
        #[clap(value_parser)]
        id: Option<String>,

        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// Print the whole text of a message this session holds or delivered
    ///
    /// A message longer than a short paste goes into the agent's prompt as a one-line stub that
    /// names this command; this prints the rest. The id is the one in the message's envelope, and
    /// it is looked up in this session: ids are counted per receiving session.
    ///
    ///   zellij action message-show 7
    ///
    /// Returns: the text as sent; with --json, the record `message-status` prints plus `text`.
    /// Exit 1 when the id names no message this session knows.
    MessageShow {
        /// The message id
        #[clap(value_parser)]
        id: String,

        /// Output as JSON: the record plus `text`
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// Cancel a message this session still holds, so it is never typed in
    ///
    /// Only a held (queued) message can be cancelled. Its record becomes `cancelled` and stays
    /// listed by `message-status`. The id is looked up in the session that holds the message,
    /// the receiver's: pass `--session` from another one.
    ///
    ///   zellij --session work action message-cancel 7
    ///
    /// Returns: the record, now cancelled. Exit 1 when the message was already delivered, expired
    /// or refused, or when the id names no message this session knows.
    MessageCancel {
        /// The message id
        #[clap(value_parser)]
        id: String,

        /// Output as JSON
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// Get information about the currently active tab
    ///
    /// Returns: `name:`, `id:` and `position:` lines, or the full TabInfo with --json
    CurrentTabInfo {
        /// Output as JSON with full TabInfo
        #[clap(short, long, value_parser)]
        json: bool,
    },
    /// Toggle whether a floating pane stays on top of the other floating panes
    TogglePanePinned {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns. Without this, the focused pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
    },
    #[clap(
        about = "Toggle whether the live view in the focused plugin pane resizes the program of the pane it shows"
    )]
    ToggleMirrorResize,
    #[clap(about = "Mute or unmute the attention status of a pane (the focused pane by default)")]
    MutePane {
        #[clap(
            short,
            long,
            value_parser,
            help = "Target a specific pane by ID (eg. terminal_1 or 3)"
        )]
        pane_id: Option<String>,
    },
    #[clap(about = "Stop or start reporting new output of a pane (the focused pane by default)")]
    IgnorePaneOutput {
        #[clap(
            short,
            long,
            value_parser,
            help = "Target a specific pane by ID (eg. terminal_1 or 3)"
        )]
        pane_id: Option<String>,
    },
    #[clap(
        about = "Watch a pane: notify each time its command finishes or its output goes quiet, until turned off again (toggles; the focused pane by default)"
    )]
    WatchPane {
        #[clap(
            short,
            long,
            value_parser,
            help = "Target a specific pane by ID (eg. terminal_1 or 3)"
        )]
        pane_id: Option<String>,
    },
    #[clap(
        about = "Mute or unmute the attention status of all panes in a tab (the active tab by default)"
    )]
    MuteTab {
        #[clap(short, long, value_parser, help = "Target a specific tab by its ID")]
        tab_id: Option<u64>,
    },
    #[clap(about = "Mute or unmute the attention status of the whole session")]
    MuteSession,
    #[clap(
        about = "Switch to the session this client was in before (run again to return), or to the next running session if there is none"
    )]
    ToggleSession,
    #[clap(about = "Go back to the previous session in this client's history")]
    GoToPreviousSession,
    #[clap(about = "Go forward in this client's session history")]
    GoToNextSession,
    #[clap(
        about = "Jump to the next pane that needs attention in any session, switching session if needed"
    )]
    GoToNextAttention,
    #[clap(
        about = "Show or hide the desktop app's tray / menu-bar icon until the app restarts (sessions and notifications continue)"
    )]
    ToggleTrayIcon,
    #[clap(about = "Mark a pane as seen, clearing past events (the focused pane by default)")]
    MarkPaneSeen {
        #[clap(
            short,
            long,
            value_parser,
            help = "Target a specific pane by ID (eg. terminal_1 or 3)"
        )]
        pane_id: Option<String>,
    },
    #[clap(about = "Mark every pane of every running session as seen")]
    MarkAllSeen {
        #[clap(long, help = "Only mark the panes of the current session")]
        this_session: bool,
    },
    /// Gather panes into one stack, in the order given
    ///
    /// Example: zellij action stack-panes -- terminal_1 plugin_2 3
    StackPanes {
        /// The panes, after a `--`: terminal_1, plugin_2, a bare integer (3 means terminal_3), a
        /// handle like sunny-otter, or a pane uuid
        #[clap(last(true), required(true))]
        pane_ids: Vec<String>,
    },
    /// Move, resize or re-dress a floating pane
    ///
    /// Every field is optional and the ones you leave out are left alone.
    ChangeFloatingPaneCoordinates {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. It must be floating already -
        /// `toggle-pane-embed-or-floating --pane-id` makes it so
        #[clap(short, long, value_parser)]
        pane_id: String,
        /// Distance from the left edge, in columns (eg. 1) or percent of the screen (eg. 10%)
        #[clap(short, long)]
        x: Option<String>,
        /// Distance from the top edge, in rows (eg. 1) or percent of the screen (eg. 10%)
        #[clap(short, long)]
        y: Option<String>,
        /// Width in columns (eg. 80) or percent of the screen (eg. 50%)
        #[clap(long)]
        width: Option<String>,
        /// Height in rows (eg. 24) or percent of the screen (eg. 50%)
        #[clap(long)]
        height: Option<String>,
        /// Whether the pane stays on top of the other floating panes
        #[clap(long)]
        pinned: Option<bool>,
        /// Whether the pane is drawn with a frame (warning: a borderless pane cannot be moved with
        /// the mouse)
        #[clap(short, long, value_parser)]
        borderless: Option<bool>,
        /// Border line style, eg. "double" or "top:double,left:single,rounded"
        #[clap(long, value_parser)]
        border_style: Option<String>,
    },
    /// Toggle whether a pane is drawn with a frame
    ///
    /// Use `set-pane-borderless` to say which state you want rather than flipping whichever one
    /// the pane is in.
    TogglePaneBorderless {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns
        #[clap(short, long, value_parser)]
        pane_id: String,
    },
    /// Set whether a pane is drawn with a frame, rather than toggling it
    SetPaneBorderless {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. `zellij action list-panes` prints every one of them
        /// in its PANE_ID and HANDLE columns
        #[clap(short, long, value_parser)]
        pane_id: String,
        /// Whether the pane should be borderless (flag present) or bordered (flag absent)
        #[clap(short, long, value_parser)]
        borderless: bool,
    },
    /// Change the border line style of an existing pane
    SetPaneBorderStyle {
        /// The pane_id of the pane, eg. terminal_1, plugin_2 or 3 (equivalent to terminal_3)
        #[clap(short, long, value_parser)]
        pane_id: String,
        /// Border line style, eg. "double" or "top:double,left:single,rounded"
        #[clap(long, value_parser)]
        border_style: Option<String>,
    },
    /// Detach every client from this session, leaving the session running
    Detach,
    /// Switch every client to the configured `theme_dark`
    SetDarkTheme,
    /// Switch every client to the configured `theme_light`
    SetLightTheme,
    /// Switch every client between the configured `theme_dark` and `theme_light`
    ToggleTheme,
    #[clap(about = "Close the information popups (such as `zellij prompt notify`) shown to you")]
    DismissInfoPopups,
    #[clap(about = "Open the right-click menu for the focused pane, at that pane's position")]
    OpenContextMenu,
    /// Move the clients of this session to another session, creating it if it is not running
    SwitchSession {
        /// The session to switch to, as `zellij ls` names it
        name: String,
        /// A 1-based tab position to focus in the session being switched to
        #[clap(long)]
        tab_position: Option<usize>,
        /// A pane to focus in the session being switched to: terminal_1, plugin_2, or a bare
        /// integer. A handle or a uuid is refused here - it names a pane against this session, not
        /// that one, and there is no way to ask that one
        #[clap(long)]
        pane_id: Option<String>,
        /// A layout to build the session from, if it is not already running: a name in the layout
        /// directory, or a path to a file
        #[clap(short, long, value_parser, conflicts_with = "layout_string")]
        layout: Option<PathBuf>,
        /// A KDL layout as a string, instead of a file to read it from
        #[clap(long, value_parser, conflicts_with = "layout")]
        layout_string: Option<String>,
        /// Where to look for the --layout name, overriding the configured layout directory
        #[clap(long, value_parser, requires("layout"))]
        layout_dir: Option<PathBuf>,
        /// The working directory the session's panes start in, if it is not already running
        #[clap(short, long, value_parser)]
        cwd: Option<PathBuf>,
        #[clap(
            long,
            help = "Close the current session after switching, if no command has been run in it and no other client is attached"
        )]
        close_current: bool,
    },
    /// Set a pane's default foreground and background colour
    ///
    /// The colours a program in the pane sets for itself still win; this is the ground it draws on.
    SetPaneColor {
        /// The pane: terminal_1, plugin_2, a bare integer (3 means terminal_3), a handle like
        /// sunny-otter, or a pane uuid. Without this, the pane named by $ZELLIJ_PANE_ID - which
        /// is the pane the command runs in, and unset outside a pane
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
        /// Foreground colour (e.g. "#00e000", "rgb:00/e0/00")
        #[clap(long, value_parser)]
        fg: Option<String>,
        /// Background colour (e.g. "#001a3a", "rgb:00/1a/3a")
        #[clap(long, value_parser)]
        bg: Option<String>,
        /// Drop both colours, so the pane draws on the terminal's own defaults
        #[clap(long, value_parser, conflicts_with_all(&["fg", "bg"]))]
        reset: bool,
    },
    /// Set the command a terminal pane will be resurrected with, instead of the detected one.
    /// The command stays in effect until cleared with --clear or until the pane is closed.
    SetResurrectCommand {
        /// The pane_id of the terminal pane, eg. terminal_1 or 3 (equivalent to terminal_3).
        /// Defaults to $ZELLIJ_PANE_ID if not provided.
        #[clap(short, long, value_parser)]
        pane_id: Option<String>,
        /// Working directory to resurrect the pane in
        #[clap(long, value_parser, conflicts_with("clear"))]
        cwd: Option<PathBuf>,
        /// Remove a previously set resurrect command
        #[clap(long, value_parser, conflicts_with("command"))]
        clear: bool,
        /// The command and its arguments
        #[clap(last(true), required_unless_present("clear"))]
        command: Vec<String>,
    },
}

/// Run `f` on a thread with a stack big enough to build the clap tree.
///
/// `CliAction` has hundreds of variants and clap builds the whole subcommand tree recursively,
/// which overflows the 2MB stack the test harness gives a spawned test in a debug build. Every test
/// that builds or parses `CliArgs` must go through here, in this crate and in the `zellij` crate
/// (`src/tests/cli.rs`) alike: the next `CliAction` subcommand will silently re-break any module
/// that does not. The binary itself parses on the main thread and never sees this.
pub fn on_big_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

impl CliAction {
    /// The deadline `--wait-ready` set, taken out of the request for the client to hold.
    /// `Ok(None)` is a request that did not ask.
    ///
    /// Refused alongside a blocking wait: that one replaces the report with the command's exit
    /// status, and a pane that is ready is one a caller is about to type into, not one it waits
    /// out. The refusal is here rather than in clap because the blocking flags differ by verb, and
    /// `run` arrives with them already folded into `unblock_condition`.
    pub fn take_wait_ready(&mut self) -> Result<Option<Duration>, String> {
        let (ready, blocks) = match self {
            CliAction::NewPane {
                ready,
                blocking,
                block_until_exit_success,
                block_until_exit_failure,
                block_until_exit,
                unblock_condition,
                ..
            } => (
                ready,
                *blocking
                    || *block_until_exit_success
                    || *block_until_exit_failure
                    || *block_until_exit
                    || unblock_condition.is_some(),
            ),
            CliAction::NewTab {
                ready,
                block_until_exit_success,
                block_until_exit_failure,
                block_until_exit,
                ..
            } => (
                ready,
                *block_until_exit_success || *block_until_exit_failure || *block_until_exit,
            ),
            CliAction::Edit { ready, .. } => (ready, false),
            _ => return Ok(None),
        };
        let taken = std::mem::take(ready);
        if !taken.wait_ready {
            return Ok(None);
        }
        if blocks {
            return Err("`--wait-ready` cannot be used with `--blocking` or \
                 `--block-until-exit*`: those wait for the command to end and answer with its \
                 status, and a ready pane is one you type into."
                .to_owned());
        }
        Ok(Some(Duration::from_secs(taken.ready_timeout)))
    }

    /// The deadline `pipe --timeout` set, taken out of the request for the client to hold.
    ///
    /// A pipe is unblocked by the plugin that received it, so the wait belongs to the client that
    /// is holding the connection and not to the session, which has nothing to time out. Taking it
    /// here keeps the flag off `Action::CliPipe` and therefore off the client/server contract.
    ///
    /// `None` is a pipe that waits forever, which is what `--timeout 0` means. It is not the
    /// default: a pipe nothing answers has no other end, and a hook that shells out to one would
    /// hang with it.
    pub fn take_pipe_timeout(&mut self) -> Option<Duration> {
        match self {
            CliAction::Pipe { timeout, .. } => {
                let seconds = std::mem::take(timeout);
                (seconds > 0).then(|| Duration::from_secs(seconds))
            },
            _ => None,
        }
    }

    /// The verb this action is, spelled the way it is typed: `NewPane` is `new-pane`.
    ///
    /// The variant name is the one clap derives the verb from, so the two cannot drift; the
    /// kebab-casing is the same rule clap's derive applies. It is how a caller looks the verb up
    /// in [`crate::cli_surface`], which is keyed by the typed name.
    pub fn verb(&self) -> String {
        let name = self.to_string();
        let mut verb = String::with_capacity(name.len() + 4);
        for (index, character) in name.chars().enumerate() {
            if character.is_uppercase() && index > 0 {
                verb.push('-');
            }
            verb.extend(character.to_lowercase());
        }
        verb
    }

    /// Turns on the verb's OWN `--json`, and says whether it had one.
    ///
    /// The seven verbs that already answer in JSON own the flag, and `zellij action --json
    /// list-panes` is meant to be the same call as `zellij action list-panes --json` rather than a
    /// second JSON shape for the same command. `false` means the verb has no JSON of its own, and
    /// the report it prints is structured by the client instead.
    pub fn set_output_json(&mut self) -> bool {
        match self {
            CliAction::ListPanes { json, .. }
            | CliAction::ListTabs { json, .. }
            | CliAction::ListTree { json, .. }
            | CliAction::ListClients { json, .. }
            | CliAction::Watch { json }
            | CliAction::ListAgents { json, .. }
            | CliAction::Whoami { json, .. }
            | CliAction::LastReply { json, .. }
            | CliAction::AgentRestart { json, .. }
            | CliAction::SendMessage { json, .. }
            | CliAction::FindAgent { json, .. }
            | CliAction::MessageStatus { json, .. }
            | CliAction::MessageShow { json, .. }
            | CliAction::MessageCancel { json, .. }
            | CliAction::CurrentTabInfo { json, .. } => {
                *json = true;
                true
            },
            CliAction::ReopenPane {
                json, list: true, ..
            } => {
                *json = true;
                true
            },
            _ => false,
        }
    }

    /// The tab `--in-tab` named, for the caller that can ask the session which tab that is.
    ///
    /// The flag takes a name or a stable id, and neither can be turned into the `--tab-id` the
    /// action carries without the session's own list of tabs. So the CLI asks first and rewrites
    /// the request with [`CliAction::place_in_tab`]; nothing downstream knows the flag existed.
    pub fn in_tab_target(&self) -> Option<&str> {
        match self {
            CliAction::NewPane { in_tab, .. } => in_tab.as_deref(),
            _ => None,
        }
    }

    /// The pane `--near` named, for the caller that can ask the session which pane that is.
    ///
    /// Same shape as [`CliAction::in_tab_target`], for the same reason: a handle names a pane only
    /// against the session's live panes, and the anchor has to be a pane id by the time the action
    /// goes out.
    pub fn near_target(&self) -> Option<&str> {
        match self {
            CliAction::NewPane { near, .. } => near.as_deref(),
            _ => None,
        }
    }

    /// Anchors the new pane to the pane `--near` turned out to name.
    ///
    /// The anchor travels as the pane the command came from - the same channel
    /// `--near-current-pane` reads out of `$ZELLIJ_PANE_ID` - so what is left here is to say that
    /// there is one. The id itself is carried by the client, which is what talks to the server.
    pub fn anchor_near(&mut self) {
        if let CliAction::NewPane {
            near,
            near_current_pane,
            ..
        } = self
        {
            *near = None;
            *near_current_pane = true;
        }
    }

    /// Settles `--focus` against `--no-focus` for `new-pane` and `new-tab`, so that the action
    /// carries `no_focus` alone. See [`leaves_focus_alone`].
    ///
    /// Decided here, on the caller's side, so the client/server contract carries no new field.
    pub fn settle_focus_for_caller(&mut self, caller_is_agent: bool) {
        if let CliAction::NewPane {
            no_focus, focus, ..
        }
        | CliAction::NewTab {
            no_focus, focus, ..
        } = self
        {
            *no_focus = leaves_focus_alone(*no_focus, *focus, caller_is_agent);
            *focus = false;
        }
    }

    /// Puts the pane in the tab `--in-tab` turned out to name, and leaves every focus alone.
    ///
    /// `no_focus` is the flag's whole point rather than a default it happens to take: a script that
    /// puts a pane in another tab has not asked to be taken there, and a `zellij action` client
    /// that "focuses" something is moving a focus that belongs to whoever is attached. `--tab-id`
    /// is the spelling for a caller that does want the view to follow.
    pub fn place_in_tab(&mut self, tab: usize) {
        if let CliAction::NewPane {
            in_tab,
            tab_id,
            no_focus,
            ..
        } = self
        {
            *in_tab = None;
            *tab_id = Some(tab);
            *no_focus = true;
        }
    }

    /// fork addition: the `--cwd` of `new-pane` or `new-tab`, joined to `current_dir` the way the
    /// action joins it, when it names no directory. The session would start the pane in its own
    /// cwd instead and say nothing, so the caller refuses it before anything is made.
    pub fn missing_cwd(&self, current_dir: &std::path::Path) -> Option<PathBuf> {
        let cwd = match self {
            CliAction::NewPane { cwd, .. } | CliAction::NewTab { cwd, .. } => cwd.as_ref()?,
            _ => return None,
        };
        let resolved = current_dir.join(cwd);
        (!resolved.is_dir()).then_some(resolved)
    }
}

/// Whether a new pane or tab leaves every client's focus where it is.
///
/// `--no-focus` always does, and `--focus` never does. Without either, an agent's does: an agent
/// that makes a pane is working beside the person, not asking for their screen. A person's own
/// command keeps the upstream default and takes the focus.
pub fn leaves_focus_alone(no_focus: bool, focus: bool, caller_is_agent: bool) -> bool {
    no_focus || (caller_is_agent && !focus)
}

/// The most text `write-chars` and `paste` will take from stdin, in bytes.
///
/// A megabyte is far more than anyone types and far less than a file that was piped in by mistake.
/// The text is delivered to the pane as keystrokes, so the pane's program reads all of it: a bound
/// here is what keeps `zellij action paste < some.iso` from being a way to wedge a shell.
pub const MAX_STDIN_TEXT_BYTES: usize = 1024 * 1024;

/// The text a `write-chars` or a `paste` was given on stdin, bounded and checked.
///
/// `Ok("")` is not an error here - an empty stdin is a well-formed request that writes nothing, and
/// the caller is what turns it into the miss it is. Both errors are the caller's exit 1: text that
/// is not text, and text past the bound.
pub fn text_from_stdin<R: std::io::Read>(reader: R, verb: &str) -> Result<String, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    // one byte past the bound, so a file exactly at it still passes and anything longer is caught
    // without reading the rest of it
    std::io::Read::take(reader, MAX_STDIN_TEXT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("`{}` could not read stdin: {}", verb, e))?;
    if bytes.len() > MAX_STDIN_TEXT_BYTES {
        return Err(format!(
            "`{}` reads at most {} bytes from stdin, and this is more than that. \
             Send it in pieces, or write the file into the pane's program another way.",
            verb, MAX_STDIN_TEXT_BYTES
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        format!(
            "`{}` writes text, and what arrived on stdin is not valid UTF-8. \
             `zellij action write` takes raw bytes.",
            verb
        )
    })
}

/// What a confirmation should do, worked out before anything is printed.
///
/// The rule the fork applies: **a verb whose effect cannot be undone confirms first.** On a
/// terminal it asks; anywhere else it refuses and names `--yes`. A script must never meet a prompt
/// it cannot answer - a command that blocks forever waiting for a keypress nobody is there to
/// press is worse than either answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Confirmation {
    /// Ask, and do it if the answer is yes.
    Ask(String),
    /// Go ahead: the caller said `--yes`, which is how a script says it meant this.
    Proceed,
    /// Refuse, exit 2, and say what would have allowed it.
    Refuse(String),
}

/// Whether this call may go ahead with something it cannot take back.
///
/// `on_a_terminal` is the seam: it is `stdin().is_terminal()` at the call site, and a plain
/// argument here so the whole matrix can be tested without a tty.
pub fn confirmation_for(verb: &str, what: &str, yes: bool, on_a_terminal: bool) -> Confirmation {
    if yes {
        return Confirmation::Proceed;
    }
    if on_a_terminal {
        return Confirmation::Ask(format!("{} {}. Are you sure?", verb, what));
    }
    Confirmation::Refuse(format!(
        "`{verb}` {what}, and cannot be undone. Nothing here can answer a prompt, so pass `--yes` \
         to say you meant it."
    ))
}

/// What each verb destroys, in its own words.
///
/// One home for the wording, because the same sentence is read twice: in the question on a
/// terminal, and in the refusal off one.
pub mod destroys {
    pub const CLOSE_PANE: &str = "kills whatever is running in that pane";
    pub const CLOSE_TAB: &str = "kills every pane in that tab and everything running in them";
    pub const CLEAR: &str = "throws away that pane's screen and its whole scrollback";
    pub const KILL_SESSION: &str = "kills that session and everything running in it";
    pub const DELETE_SESSION: &str = "deletes that session's saved layout";
    pub const KILL_ALL_SESSIONS: &str = "kills every session and everything running in them";
    pub const DELETE_ALL_SESSIONS: &str = "deletes every resurrectable session's saved layout";
    pub const SNAPSHOT_RM: &str = "deletes that snapshot's saved layout";
    pub const SNAPSHOT_PRUNE: &str =
        "deletes every snapshot past the newest few of each session name";
}

/// Which `zellij action` verbs confirm, and what each of them says it destroys.
///
/// The table is here rather than at the call site so that what confirms - and, just as much, what
/// does not - can be read and tested without a session to run it against.
pub fn confirmation_needed(action: &CliAction) -> Option<(&'static str, &'static str, bool)> {
    match action {
        CliAction::ClosePane { yes, .. } => Some(("close-pane", destroys::CLOSE_PANE, *yes)),
        CliAction::CloseTab { yes, .. } => Some(("close-tab", destroys::CLOSE_TAB, *yes)),
        CliAction::Clear { yes, .. } => Some(("clear", destroys::CLEAR, *yes)),
        _ => None,
    }
}

/// How a `zellij action` verb behaves when it is not told what to act on.
///
/// Three classes, and the difference between them is what "the focused thing" would mean:
///
/// * [`Anywhere`](TargetClass::Anywhere) - moving focus, scrolling, switching mode, and every verb
///   that CREATES something. Placement relative to wherever you are is the whole point of these,
///   and a script that calls one is asking for exactly that.
/// * [`InsideOnly`](TargetClass::InsideOnly) - recoverable mutations: renaming, resizing, moving a
///   pane or a tab. Inside a pane, "focused" is the pane your hands are on. From a script it is a
///   pane the caller has never seen, so a target is required there.
/// * [`AlwaysExplicit`](TargetClass::AlwaysExplicit) - closing something, and writing into
///   something. These are refused without a target from ANYWHERE, inside included: run from inside
///   a pane, "the focused pane" is the shell that ran the command, and nobody means to close or
///   type into that. `--focused` is how you say you did.
///
/// Keybindings are not governed by any of this. A key is pressed by a person who is looking at the
/// thing it acts on, which is the case all three classes are reasoning about the absence of.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum TargetClass {
    Anywhere,
    InsideOnly,
    AlwaysExplicit,
}

/// The class a verb belongs to. Everything not named here is [`TargetClass::Anywhere`].
///
/// A verb that takes no target at all is `Anywhere` by definition - there is nothing to leave out,
/// and so is one whose target is required, like `toggle-pane-borderless`: clap has already refused
/// the call this would be reasoning about.
///
/// A verb named `InsideOnly` or `AlwaysExplicit` here must also have an arm in [`missing_target`],
/// or the class it is in says one thing and the command does another.
pub fn target_class(action: &CliAction) -> TargetClass {
    match action {
        // destroys, or types into something that will run what it is told
        CliAction::ClosePane { .. }
        | CliAction::CloseTab { .. }
        | CliAction::Write { .. }
        | CliAction::WriteChars { .. }
        | CliAction::SendKeys { .. }
        | CliAction::Paste { .. } => TargetClass::AlwaysExplicit,
        // changes something a person can put back
        CliAction::Clear { .. }
        | CliAction::EditScrollback { .. }
        | CliAction::RenamePane { .. }
        | CliAction::RenameTab { .. }
        | CliAction::UndoRenamePane { .. }
        | CliAction::UndoRenameTab { .. }
        | CliAction::Resize { .. }
        | CliAction::MovePane { .. }
        | CliAction::MovePaneBackwards { .. }
        | CliAction::MoveTab { .. }
        | CliAction::TogglePaneEmbedOrFloating { .. }
        | CliAction::TogglePanePinned { .. } => TargetClass::InsideOnly,
        _ => TargetClass::Anywhere,
    }
}

/// What this call named to act on: a target, the focus, or nothing.
enum Named {
    Target,
    Focus,
    Nothing,
}

/// Whether a command that acts on "the focused thing" has been given something to act on.
///
/// A `zellij action` client is not attached to anything. It has no focus of its own, so the server
/// resolves "focused" against whichever client it can find - which, from a script, is a pane the
/// caller has never seen. For a mutation that is not a wrong answer, it is a wrong tab getting
/// closed or moved.
///
/// `inside_the_session` is the test for "there is a focus here": the ambient session is this
/// session, so the command was typed in a pane somebody is looking at.
///
/// Returns the sentence to print, naming the flag that would have made the command unambiguous.
pub fn missing_target(action: &CliAction, inside_the_session: bool) -> Option<String> {
    let class = target_class(action);
    let (verb, flag, lister, named) = match action {
        CliAction::ClosePane {
            pane_id, focused, ..
        } => (
            "close-pane",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), *focused),
        ),
        CliAction::Write {
            pane_id, focused, ..
        } => (
            "write",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), *focused),
        ),
        CliAction::WriteChars {
            pane_id, focused, ..
        } => (
            "write-chars",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), *focused),
        ),
        CliAction::SendKeys {
            pane_id, focused, ..
        } => (
            "send-keys",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), *focused),
        ),
        CliAction::Paste {
            pane_id, focused, ..
        } => (
            "paste",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), *focused),
        ),
        CliAction::Clear {
            pane_id, focused, ..
        } => (
            "clear",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), *focused),
        ),
        CliAction::CloseTab {
            tab_id, focused, ..
        } => (
            "close-tab",
            "--tab-id",
            "list-tabs",
            named(tab_id.is_some(), *focused),
        ),
        CliAction::EditScrollback { pane_id, .. } => (
            "edit-scrollback",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), false),
        ),
        CliAction::RenamePane { pane_id, .. } => (
            "rename-pane",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), false),
        ),
        CliAction::MoveTab { tab_id, .. } => (
            "move-tab",
            "--tab-id",
            "list-tabs",
            named(tab_id.is_some(), false),
        ),
        CliAction::Resize { pane_id, .. } => (
            "resize",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), false),
        ),
        CliAction::MovePane { pane_id, .. } => (
            "move-pane",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), false),
        ),
        CliAction::MovePaneBackwards { pane_id, .. } => (
            "move-pane-backwards",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), false),
        ),
        CliAction::UndoRenamePane { pane_id, .. } => (
            "undo-rename-pane",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), false),
        ),
        CliAction::TogglePaneEmbedOrFloating { pane_id, .. } => (
            "toggle-pane-embed-or-floating",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), false),
        ),
        CliAction::TogglePanePinned { pane_id, .. } => (
            "toggle-pane-pinned",
            "--pane-id",
            "list-panes",
            named(pane_id.is_some(), false),
        ),
        CliAction::RenameTab { tab_id, .. } => (
            "rename-tab",
            "--tab-id",
            "list-tabs",
            named(tab_id.is_some(), false),
        ),
        CliAction::UndoRenameTab { tab_id, .. } => (
            "undo-rename-tab",
            "--tab-id",
            "list-tabs",
            named(tab_id.is_some(), false),
        ),
        _ => return None,
    };
    let thing = if flag == "--pane-id" { "pane" } else { "tab" };
    match named {
        // a target was named: nothing to complain about, wherever the call came from
        Named::Target => None,
        // `--focused` is only a target where a focus exists
        Named::Focus if !inside_the_session => Some(format!(
            "`{verb} --focused` names the {thing} your hands are on, and this call was made from \
             outside the session, where there are no hands. Pass {flag}. \
             `zellij action {lister}` lists them."
        )),
        Named::Focus => None,
        Named::Nothing => match class {
            TargetClass::Anywhere => None,
            TargetClass::InsideOnly if inside_the_session => None,
            TargetClass::InsideOnly => Some(format!(
                "`{verb}` run from outside a pane has no focused {thing} to act on. \
                 Pass {flag}, or run it from inside the session. \
                 `zellij action {lister}` lists them."
            )),
            TargetClass::AlwaysExplicit => Some(format!(
                "`{verb}` always names what it acts on. Pass {flag}, or `--focused` for the \
                 {thing} your hands are on. `zellij action {lister}` lists them."
            )),
        },
    }
}

fn named(has_target: bool, focused: bool) -> Named {
    if has_target {
        Named::Target
    } else if focused {
        Named::Focus
    } else {
        Named::Nothing
    }
}

/// The pane a confirming verb was aimed at, when it names one.
///
/// The prompt is put by the client and a pane's existence is known only to the server, so
/// `close-pane --pane-id terminal_99` on a TTY asked "close it?" and reported the miss afterwards -
/// the question put first and answered last. This is what lets the caller resolve the target
/// against the session BEFORE it prompts, so a target nothing answers to is a miss rather than a
/// question about a pane that is not there.
///
/// `close-tab` is not here. Its `--tab-id` is a stable id rather than a name to look up, and the
/// verbs that resolve one do it against a `list-tabs` answer - a different query from this one, for
/// no change in what the prompt is about. `--focused` is not here either: it names no pane, and the
/// session that holds the focus is the only thing that could resolve it.
pub fn pane_target_to_confirm(action: &CliAction) -> Option<&str> {
    match action {
        CliAction::ClosePane {
            pane_id: Some(pane_id),
            ..
        }
        | CliAction::Clear {
            pane_id: Some(pane_id),
            ..
        } => Some(pane_id),
        _ => None,
    }
}

/// Whether `switch-session --pane-id` was handed a target only the other session could resolve.
///
/// A handle or a uuid names a pane against one session's live panes, and the only registry this
/// process can reach is the session it is standing in. Resolving one here and sending the number on
/// would land the switch on whichever pane happens to wear that id in the target session - a pane
/// the caller never named. Asking the target session instead would need a query across sessions
/// that the protocol does not carry.
///
/// So the id forms, which mean the same thing in every session, pass through untouched, and the
/// rest are refused. A string that names a pane in no form at all is refused here too, in the
/// parser's own words: it is malformed input like any other, and every other `--pane-id` reports it
/// and exits 1, so this one does the same rather than turning it into a miss.
///
/// Returns the sentence to print, before exiting 1.
pub fn cross_session_pane_target_needs_an_id(action: &CliAction) -> Option<String> {
    let (name, pane_id) = match action {
        CliAction::SwitchSession {
            name,
            pane_id: Some(pane_id),
            ..
        } => (name, pane_id),
        _ => return None,
    };
    match pane_id.parse::<crate::data::PaneTarget>() {
        Ok(crate::data::PaneTarget::Id(_)) => None,
        Err(malformed) => Some(malformed),
        Ok(_) => Some(format!(
            "`switch-session --pane-id {pane_id}` reads '{pane_id}' against this session, not \
             against '{name}', so it cannot mean a pane there. A --pane-id for another session \
             must be an id form: terminal_1, plugin_2, or a bare integer.",
            pane_id = pane_id,
            name = name,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::PaneId;
    use crate::input::actions::{pane_ids_only, Action};
    use clap::Parser;

    const CLI_PARSE_TEST_STACK_SIZE: usize = 16 * 1024 * 1024;

    fn on_large_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(CLI_PARSE_TEST_STACK_SIZE)
            .spawn(f)
            .expect("failed to spawn cli parse test thread")
            .join()
            .expect("cli parse test thread panicked")
    }

    fn try_parse(args: &[&str]) -> Result<CliArgs, clap::Error> {
        let mut full_args = vec!["zellij".to_owned()];
        full_args.extend(args.iter().map(|arg| arg.to_string()));
        on_large_stack(move || CliArgs::try_parse_from(full_args))
    }

    /// Parse a command line on a thread with a real stack. See [`on_big_stack`].
    fn parse_cli(args: Vec<String>) -> Result<CliArgs, clap::Error> {
        on_big_stack(move || CliArgs::try_parse_from(args))
    }

    #[test]
    fn top_level_list_agents_accepts_the_action_options() {
        let cli = parse_cli(
            [
                "zellij",
                "list-agents",
                "--json",
                "--all-sessions",
                "--report-withheld",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        )
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Sessions(Sessions::ListAgents {
                json: true,
                all_sessions: true,
                report_withheld: true,
            }))
        ));
    }

    fn parse_action(args: &[&str]) -> CliAction {
        let mut full_args = vec!["zellij".to_string(), "action".to_string()];
        full_args.extend(args.iter().map(|a| a.to_string()));
        let cli = parse_cli(full_args).unwrap();
        match cli.command {
            Some(Command::Action { action, .. }) => *action,
            other => panic!("Expected Action, got {:?}", other),
        }
    }

    #[test]
    fn find_agent_takes_a_word_or_the_index_but_not_both() {
        assert!(matches!(
            parse_action(&["find-agent", "handbook", "--json"]),
            CliAction::FindAgent { word: Some(word), index: false, json: true } if word == "handbook"
        ));
        assert!(matches!(
            parse_action(&["find-agent", "--index", "--json"]),
            CliAction::FindAgent {
                word: None,
                index: true,
                json: true,
            }
        ));
        assert!(try_parse(&["action", "find-agent"]).is_err());
        assert!(try_parse(&["action", "find-agent", "handbook", "--index"]).is_err());
    }

    #[test]
    fn send_message_leaves_an_unset_expiry_to_the_config_and_takes_a_host() {
        match parse_action(&["send-message", "--to", "develop", "--", "Done."]) {
            CliAction::SendMessage { expire_s, host, .. } => {
                assert_eq!(expire_s, None);
                assert_eq!(host, None);
            },
            other => panic!("expected send-message, got {:?}", other),
        }
        match parse_action(&[
            "send-message",
            "--to",
            "develop",
            "--expire-s",
            "0",
            "--host",
            "boxa",
            "--",
            "Done.",
        ]) {
            CliAction::SendMessage { expire_s, host, .. } => {
                assert_eq!(expire_s, Some(0));
                assert_eq!(host.as_deref(), Some("boxa"));
            },
            other => panic!("expected send-message, got {:?}", other),
        }
    }

    #[test]
    fn send_message_takes_reply_to_alone_and_needs_one_of_the_two() {
        match parse_action(&["send-message", "--reply-to", "3", "--", "Done."]) {
            CliAction::SendMessage { to, reply_to, .. } => {
                assert_eq!(to, None);
                assert_eq!(reply_to.as_deref(), Some("3"));
            },
            other => panic!("expected send-message, got {:?}", other),
        }
        assert!(parse_cli(
            ["zellij", "action", "send-message", "--", "Done."]
                .iter()
                .map(|word| word.to_string())
                .collect()
        )
        .is_err());
    }

    #[test]
    fn a_cwd_that_names_no_directory_is_found_before_anything_is_made() {
        let here = std::env::temp_dir();
        let missing = here.join("zellij-cwd-test-no-such-dir");
        assert!(!missing.exists());
        for verb in ["new-pane", "new-tab"] {
            // absolute, and relative to the caller's directory, as the action joins it
            let absolute = parse_action(&[verb, "--cwd", missing.to_str().unwrap()]);
            assert_eq!(absolute.missing_cwd(&here), Some(missing.clone()), "{verb}");
            let relative = parse_action(&[verb, "--cwd", "zellij-cwd-test-no-such-dir"]);
            assert_eq!(relative.missing_cwd(&here), Some(missing.clone()), "{verb}");
            // a directory that exists, `.`, and no --cwd at all pass
            for ok in [vec![verb, "--cwd", "."], vec![verb]] {
                assert_eq!(parse_action(&ok).missing_cwd(&here), None, "{ok:?}");
            }
            let absolute_ok = parse_action(&[verb, "--cwd", here.to_str().unwrap()]);
            assert_eq!(absolute_ok.missing_cwd(&missing), None, "{verb}");
        }
        // a file is not a directory
        let file = here.join(format!("zellij-cwd-test-file-{}", std::process::id()));
        std::fs::write(&file, b"").unwrap();
        let named_file = parse_action(&["new-tab", "--cwd", file.to_str().unwrap()]);
        assert_eq!(named_file.missing_cwd(&here), Some(file.clone()));
        let _ = std::fs::remove_file(&file);
        // other verbs carry no --cwd to check
        assert_eq!(parse_action(&["go-to-tab", "1"]).missing_cwd(&here), None);
    }

    /// `--version` and `-V` share one string in clap, so rendering it once covers both.
    #[test]
    fn the_rendered_version_leads_with_the_bare_version_then_names_the_base() {
        use clap::CommandFactory;
        // Building the command tree needs the big stack for the same reason parsing does.
        let rendered = on_big_stack(|| CliArgs::command().render_version());
        let mut lines = rendered.lines();
        assert_eq!(
            lines.next().unwrap(),
            format!("zellij {}", crate::consts::VERSION),
            "the first line is what scripts parse and must not grow a suffix"
        );
        let base_line = lines.next().unwrap();
        assert!(
            base_line.contains(crate::consts::UPSTREAM_BASE_TAG)
                && base_line.contains(crate::consts::UPSTREAM_BASE_COMMIT),
            "expected the upstream base on the second line, got {:?}",
            base_line
        );
    }

    fn action_parse_fails(args: &[&str]) -> bool {
        let mut full_args = vec!["zellij".to_string(), "action".to_string()];
        full_args.extend(args.iter().map(|a| a.to_string()));
        parse_cli(full_args).is_err()
    }

    fn parse_subscribe(args: &[&str]) -> SubscribeCli {
        let mut full_args = vec!["zellij".to_string()];
        full_args.extend(args.iter().map(|a| a.to_string()));
        let cli = parse_cli(full_args).unwrap();
        match cli.command {
            Some(Command::Subscribe(s)) => s,
            other => panic!("Expected Subscribe, got {:?}", other),
        }
    }

    #[test]
    fn max_panes_must_be_at_least_one() {
        assert!(try_parse(&["--max-panes", "0"]).is_err());
        assert_eq!(try_parse(&["--max-panes", "1"]).unwrap().max_panes, Some(1));
    }

    #[test]
    fn subscribe_scrollback_bare_flag() {
        let s = parse_subscribe(&["subscribe", "--pane-id", "terminal_1", "--scrollback"]);
        assert_eq!(s.scrollback, Some(0));
    }

    #[test]
    fn subscribe_scrollback_with_value() {
        let s = parse_subscribe(&[
            "subscribe",
            "--pane-id",
            "terminal_1",
            "--scrollback",
            "100",
        ]);
        assert_eq!(s.scrollback, Some(100));
    }

    #[test]
    fn subscribe_scrollback_absent() {
        let s = parse_subscribe(&["subscribe", "--pane-id", "terminal_1"]);
        assert_eq!(s.scrollback, None);
    }

    #[test]
    fn subscribe_format_json() {
        let s = parse_subscribe(&["subscribe", "--pane-id", "terminal_1", "--format", "json"]);
        assert!(matches!(s.format, SubscribeFormat::Json));
    }

    #[test]
    fn subscribe_format_default_raw() {
        let s = parse_subscribe(&["subscribe", "--pane-id", "terminal_1"]);
        assert!(matches!(s.format, SubscribeFormat::Raw));
    }

    #[test]
    fn subscribe_timestamps_are_off_until_asked_for() {
        let bare = parse_subscribe(&["subscribe", "--pane-id", "terminal_1"]);
        assert!(!bare.timestamps);
        let stamped = parse_subscribe(&["subscribe", "--pane-id", "terminal_1", "--timestamps"]);
        assert!(stamped.timestamps);
    }

    #[test]
    fn an_event_timestamp_is_rfc3339_utc_to_the_millisecond() {
        let epoch = event_timestamp(std::time::UNIX_EPOCH);
        assert_eq!(epoch, "1970-01-01T00:00:00.000Z");
        let later =
            event_timestamp(std::time::UNIX_EPOCH + std::time::Duration::from_millis(1_234_567));
        assert_eq!(later, "1970-01-01T00:20:34.567Z");
    }

    #[test]
    fn subscribe_multiple_pane_ids() {
        let s = parse_subscribe(&[
            "subscribe",
            "--pane-id",
            "terminal_1",
            "--pane-id",
            "plugin_2",
        ]);
        assert_eq!(
            s.pane_id,
            vec!["terminal_1".to_string(), "plugin_2".to_string()]
        );
    }

    #[test]
    fn subscribe_requires_pane_id() {
        let result = parse_cli(vec!["zellij".to_string(), "subscribe".to_string()]);
        assert!(result.is_err());
    }

    fn parse_events(args: &[&str]) -> EventsCli {
        let cli = try_parse(args).unwrap();
        match cli.command {
            Some(Command::Events(e)) => e,
            other => panic!("Expected Events, got {:?}", other),
        }
    }

    #[test]
    fn events_defaults() {
        let e = parse_events(&["events"]);
        assert!(e.event_types.is_empty());
        assert!(e.pane_id.is_empty());
        assert!(e.tab_id.is_empty());
        assert!(!e.no_initial_state);
    }

    #[test]
    fn events_with_filters() {
        let e = parse_events(&[
            "events",
            "--type",
            "pane_focused",
            "tab_created",
            "-t",
            "mode_changed",
            "--pane-id",
            "terminal_1",
            "--tab-id",
            "2",
            "--no-initial-state",
        ]);
        assert_eq!(
            e.event_types,
            vec![
                CliEventType::PaneFocused,
                CliEventType::TabCreated,
                CliEventType::ModeChanged
            ]
        );
        assert_eq!(e.pane_id, vec!["terminal_1".to_string()]);
        assert_eq!(e.tab_id, vec![2]);
        assert!(e.no_initial_state);
    }

    #[test]
    fn events_rejects_unknown_type() {
        assert!(try_parse(&["events", "--type", "not_an_event"]).is_err());
    }

    fn parse_set_resurrect_command(args: &[&str]) -> Result<CliAction, clap::Error> {
        let mut full_args = vec!["action", "set-resurrect-command"];
        full_args.extend_from_slice(args);
        let cli = try_parse(&full_args)?;
        match cli.command {
            Some(Command::Action { action, .. }) => Ok(*action),
            other => panic!("Expected Action, got {:?}", other),
        }
    }

    #[test]
    fn set_resurrect_command_parses_command() {
        let action = parse_set_resurrect_command(&[
            "--pane-id",
            "terminal_1",
            "--cwd",
            "/tmp",
            "--",
            "opencode",
            "-s",
            "ses_abc",
        ])
        .unwrap();
        match action {
            CliAction::SetResurrectCommand {
                pane_id,
                cwd,
                clear,
                command,
            } => {
                assert_eq!(pane_id, Some("terminal_1".to_string()));
                assert_eq!(cwd, Some(PathBuf::from("/tmp")));
                assert!(!clear);
                assert_eq!(command, vec!["opencode", "-s", "ses_abc"]);
            },
            other => panic!("Expected SetResurrectCommand, got {:?}", other),
        }
    }

    #[test]
    fn set_resurrect_command_parses_clear() {
        let action = parse_set_resurrect_command(&["--clear"]).unwrap();
        assert!(matches!(
            action,
            CliAction::SetResurrectCommand { clear: true, ref command, .. } if command.is_empty()
        ));
    }

    #[test]
    fn set_resurrect_command_rejects_clear_with_command() {
        assert!(parse_set_resurrect_command(&["--clear", "--", "opencode"]).is_err());
    }

    #[test]
    fn set_resurrect_command_rejects_clear_with_cwd() {
        assert!(parse_set_resurrect_command(&["--clear", "--cwd", "/tmp"]).is_err());
    }

    #[test]
    fn set_resurrect_command_requires_command_or_clear() {
        assert!(parse_set_resurrect_command(&[]).is_err());
    }

    #[test]
    fn close_pane_with_a_pane_id_sends_close_focus_by_pane_id() {
        // the action this maps to decides which ScreenInstruction reports a missing pane;
        // `CloseTerminalPane` is a different path and fixing that one does not fix this one
        let actions = Action::actions_from_cli(
            parse_action(&["close-pane", "--pane-id", "terminal_9"]),
            Box::new(PathBuf::new),
            None,
            &pane_ids_only,
        )
        .expect("TEST");
        assert_eq!(
            actions,
            vec![Action::CloseFocusByPaneId {
                pane_id: PaneId::Terminal(9)
            }]
        );
    }

    #[test]
    fn go_to_pane_takes_no_focus() {
        // the same probe flag `go-to-tab-name` has, on the alias people reach for
        let action = parse_action(&["go-to-pane", "sunny-otter", "--no-focus"]);
        match action {
            CliAction::FocusPaneId { pane_id, no_focus } => {
                assert_eq!(pane_id, "sunny-otter");
                assert!(no_focus);
            },
            other => panic!("Expected FocusPaneId, got {:?}", other),
        }
        // and the negative control: without the flag it is the jump it always was
        match parse_action(&["go-to-pane", "sunny-otter"]) {
            CliAction::FocusPaneId { no_focus, .. } => assert!(!no_focus),
            other => panic!("Expected FocusPaneId, got {:?}", other),
        }
    }

    #[test]
    fn go_to_tab_name_no_focus() {
        let action = parse_action(&["go-to-tab-name", "build", "--create", "--no-focus"]);
        match action {
            CliAction::GoToTabName {
                name,
                create,
                no_focus,
            } => {
                assert_eq!(name, "build");
                assert!(create);
                assert!(no_focus);
            },
            other => panic!("Expected GoToTabName, got {:?}", other),
        }
    }

    #[test]
    fn a_targetless_close_from_outside_a_pane_is_refused() {
        for args in [
            vec!["close-pane"],
            vec!["close-tab"],
            vec!["move-tab", "left"],
            vec!["write", "27"],
            vec!["write-chars", "hello"],
            vec!["clear"],
            vec!["edit-scrollback"],
            vec!["rename-pane", "build"],
        ] {
            let action = parse_action(&args);
            assert!(
                missing_target(&action, false).is_some(),
                "expected `{}` to need a target",
                args.join(" ")
            );
        }
    }

    #[test]
    fn the_refusal_names_the_verb_and_the_flag_that_answers_it() {
        for (args, verb) in [
            (vec!["write", "27"], "write"),
            (vec!["write-chars", "hello"], "write-chars"),
            (vec!["clear"], "clear"),
            (vec!["edit-scrollback"], "edit-scrollback"),
            (vec!["rename-pane", "build"], "rename-pane"),
        ] {
            let action = parse_action(&args);
            let message = missing_target(&action, false)
                .unwrap_or_else(|| panic!("expected `{}` to be refused", args.join(" ")));
            assert!(message.contains(verb), "got: {}", message);
            assert!(message.contains("--pane-id"), "got: {}", message);
            assert!(message.contains("list-panes"), "got: {}", message);
        }
    }

    #[test]
    fn the_same_commands_are_untouched_from_inside_a_pane() {
        // class 2 inside the session: "focused" is the pane the hands are on, which is what the
        // caller meant. Class 3 is NOT here - it names its target from inside too, because there
        // "the focused pane" is the shell that ran the command
        for args in [
            vec!["move-tab", "left"],
            vec!["clear"],
            vec!["edit-scrollback"],
            vec!["rename-pane", "build"],
        ] {
            let action = parse_action(&args);
            assert_eq!(
                missing_target(&action, true),
                None,
                "`{}` should be untouched from inside a pane",
                args.join(" ")
            );
        }
    }

    #[test]
    fn a_command_that_names_its_target_is_never_refused() {
        for args in [
            vec!["close-pane", "--pane-id", "terminal_1"],
            vec!["close-tab", "--tab-id", "2"],
            vec!["move-tab", "left", "--tab-id", "2"],
            vec!["write", "27", "--pane-id", "terminal_1"],
            vec!["write-chars", "hello", "--pane-id", "sunny-otter"],
            vec!["clear", "--pane-id", "terminal_1"],
            vec!["edit-scrollback", "--pane-id", "terminal_1"],
            vec!["rename-pane", "build", "--pane-id", "terminal_1"],
        ] {
            let action = parse_action(&args);
            assert_eq!(
                missing_target(&action, false),
                None,
                "`{}` names its target",
                args.join(" ")
            );
        }
    }

    #[test]
    fn a_command_that_mutates_nothing_is_never_refused() {
        // reading and creating are not the footgun: a query has no target to get wrong, and a new
        // pane in the wrong tab is visible and undoable in a way a closed one is not
        for args in [
            vec!["list-panes"],
            vec!["list-tabs"],
            vec!["new-pane"],
            vec!["new-tab"],
        ] {
            let action = parse_action(&args);
            assert_eq!(missing_target(&action, false), None);
        }
    }

    /// The actions a `zellij action` command line turns into, with no session to ask.
    fn actions_of(args: &[&str]) -> Result<Vec<Action>, String> {
        Action::actions_from_cli(
            parse_action(args),
            Box::new(|| std::path::PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        )
    }

    #[test]
    fn new_tab_takes_a_name_or_none_at_all() {
        let named = parse_action(&["new-pane", "--new-tab", "build"]);
        let bare = parse_action(&["new-pane", "--new-tab"]);
        let without = parse_action(&["new-pane"]);
        let new_tab = |action: &CliAction| match action {
            CliAction::NewPane { new_tab, .. } => new_tab.clone(),
            other => panic!("Expected NewPane, got {:?}", other),
        };
        assert_eq!(new_tab(&named), Some(Some("build".to_owned())));
        assert_eq!(new_tab(&bare), Some(None));
        assert_eq!(new_tab(&without), None);
    }

    #[test]
    fn a_pane_in_a_new_tab_is_one_tab_carrying_one_pane() {
        // the point of the flag: one action, so the tab and the pane it holds are made together
        // and reported together, rather than a tab that opens a shell and a pane beside it
        let actions = actions_of(&["new-pane", "--new-tab", "build", "--", "cargo", "test"])
            .expect("a new tab with a command in it");
        assert_eq!(actions.len(), 1, "got: {:?}", actions);
        match &actions[0] {
            Action::NewTab {
                tiled_layout,
                tab_name,
                initial_panes,
                should_change_focus_to_new_tab,
                ..
            } => {
                assert_eq!(tab_name.as_deref(), Some("build"));
                assert!(should_change_focus_to_new_tab);
                // no layout of our own: the tab is built from the session's new-tab template, so it
                // keeps its status bars and its panes are serialized like any other tab's
                assert!(tiled_layout.is_none(), "got: {:?}", tiled_layout);
                let panes = initial_panes.as_ref().expect("the command");
                assert_eq!(panes.len(), 1);
                match &panes[0] {
                    crate::data::CommandOrPlugin::Command(command) => {
                        assert_eq!(command.command, std::path::PathBuf::from("cargo"));
                        assert_eq!(command.args, vec!["test".to_owned()]);
                    },
                    other => panic!("Expected a command, got {:?}", other),
                }
            },
            other => panic!("Expected NewTab, got {:?}", other),
        }
    }

    #[test]
    fn a_new_tab_that_names_nothing_still_makes_the_tab() {
        let actions = actions_of(&["new-pane", "--new-tab"]).expect("a new tab");
        match &actions[0] {
            Action::NewTab {
                tab_name,
                initial_panes,
                ..
            } => {
                assert_eq!(tab_name, &None, "zellij names it");
                // no command: the tab opens the shell, which is what a bare `new-pane` opens
                assert!(initial_panes.is_none());
            },
            other => panic!("Expected NewTab, got {:?}", other),
        }
    }

    #[test]
    fn a_new_tab_keeps_the_focus_where_it_is_when_asked() {
        let actions = actions_of(&["new-pane", "--new-tab", "--no-focus"]).expect("a new tab");
        match &actions[0] {
            Action::NewTab {
                should_change_focus_to_new_tab,
                ..
            } => assert!(!should_change_focus_to_new_tab),
            other => panic!("Expected NewTab, got {:?}", other),
        }
    }

    #[test]
    fn an_agents_new_pane_or_tab_leaves_the_focus_alone_unless_it_asks() {
        // (no_focus, focus, caller_is_agent) -> leaves the focus alone
        let table = [
            ((false, false, false), false), // a person, no flag: the upstream default
            ((true, false, false), true),   // a person who asked
            ((false, true, false), false),  // `--focus` from a person is the default anyway
            ((false, false, true), true),   // an agent, no flag: the person keeps their focus
            ((true, false, true), true),
            ((false, true, true), false), // an agent that asked for the focus gets it
        ];
        for ((no_focus, focus, agent), leaves) in table {
            assert_eq!(
                leaves_focus_alone(no_focus, focus, agent),
                leaves,
                "no_focus: {no_focus}, focus: {focus}, agent: {agent}"
            );
        }
    }

    #[test]
    fn settling_the_focus_reaches_new_pane_and_new_tab_and_nothing_else() {
        let settled = |args: &[&str], agent: bool| {
            let mut action = parse_action(args);
            action.settle_focus_for_caller(agent);
            action
        };
        for args in [
            &["new-pane"][..],
            &["new-tab"][..],
            &["new-pane", "--stacked"][..],
        ] {
            match settled(args, true) {
                CliAction::NewPane {
                    no_focus, focus, ..
                }
                | CliAction::NewTab {
                    no_focus, focus, ..
                } => {
                    assert!(no_focus, "{:?} from an agent", args);
                    assert!(!focus);
                },
                other => panic!("Expected NewPane or NewTab, got {:?}", other),
            }
            match settled(args, false) {
                CliAction::NewPane { no_focus, .. } | CliAction::NewTab { no_focus, .. } => {
                    assert!(!no_focus, "{:?} from a person", args)
                },
                other => panic!("Expected NewPane or NewTab, got {:?}", other),
            }
        }
        match settled(&["new-tab", "--focus"], true) {
            CliAction::NewTab { no_focus, .. } => assert!(!no_focus),
            other => panic!("Expected NewTab, got {:?}", other),
        }
        // and an agent's `new-tab` reaches the server as a tab that does not take the focus
        let actions = Action::actions_from_cli(
            settled(&["new-tab"], true),
            Box::new(|| std::path::PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        )
        .expect("a new tab");
        match &actions[0] {
            Action::NewTab {
                should_change_focus_to_new_tab,
                ..
            } => assert!(!should_change_focus_to_new_tab),
            other => panic!("Expected NewTab, got {:?}", other),
        }
        // a verb that does not make a pane is not touched
        assert_eq!(
            format!("{:?}", settled(&["go-to-pane", "sunny-otter"], true)),
            format!("{:?}", parse_action(&["go-to-pane", "sunny-otter"]))
        );
    }

    #[test]
    fn focus_and_no_focus_cannot_both_be_asked_for() {
        assert!(action_parse_fails(&["new-pane", "--focus", "--no-focus"]));
        assert!(action_parse_fails(&["new-tab", "--focus", "--no-focus"]));
        // `--in-tab` never goes there, so it cannot be told to
        assert!(action_parse_fails(&[
            "new-pane", "--in-tab", "build", "--focus"
        ]));
        assert!(!action_parse_fails(&["new-pane", "--focus"]));
        let run = |extra: &[&str]| {
            let mut args = vec!["zellij".to_owned(), "run".to_owned()];
            args.extend(extra.iter().map(|a| a.to_string()));
            args.extend(["--".to_owned(), "true".to_owned()]);
            parse_cli(args)
        };
        assert!(run(&["--focus", "--no-focus"]).is_err());
        assert!(matches!(
            run(&["--focus"]).unwrap().command,
            Some(Command::Sessions(Sessions::Run { focus: true, .. }))
        ));
        let plugin = |extra: &[&str]| {
            let mut args = vec!["zellij".to_owned(), "plugin".to_owned()];
            args.extend(extra.iter().map(|a| a.to_string()));
            args.extend(["--".to_owned(), "zellij:strider".to_owned()]);
            parse_cli(args)
        };
        assert!(plugin(&["--focus", "--no-focus"]).is_err());
        assert!(matches!(
            plugin(&["--focus"]).unwrap().command,
            Some(Command::Sessions(Sessions::Plugin { focus: true, .. }))
        ));
    }

    #[test]
    fn a_new_tab_refuses_the_flags_that_place_a_pane_in_an_existing_one() {
        // each of these says where the pane goes, and `--new-tab` has already answered that
        for args in [
            vec!["new-pane", "--new-tab", "--stacked"],
            vec!["new-pane", "--new-tab", "-d", "right"],
            vec!["new-pane", "--new-tab", "--floating"],
            vec!["new-pane", "--new-tab", "--in-place"],
            vec!["new-pane", "--new-tab", "--tab-id", "2"],
            vec!["new-pane", "--new-tab", "--near-current-pane"],
            // the pane in a new tab cannot carry a name, so the flag is refused rather than dropped
            vec!["new-pane", "--new-tab", "--name", "shell"],
            // and neither can it carry a frame setting, for the same reason: the first pane of a
            // new tab is described by its command and nothing else
            vec!["new-pane", "--new-tab", "--borderless", "true"],
        ] {
            assert!(
                action_parse_fails(&args),
                "expected `{}` to be refused",
                args.join(" ")
            );
        }
    }

    #[test]
    fn a_new_tab_says_which_waiting_flag_it_can_honour() {
        // `--blocking` waits for a pane to close and has no pane to name in a tab that does not
        // exist yet; the conditional ones ride on the tab's first pane
        assert!(action_parse_fails(&["new-pane", "--new-tab", "--blocking"]));
        let actions = actions_of(&["new-pane", "--new-tab", "--block-until-exit", "--", "true"])
            .expect("a new tab that waits for its command");
        match &actions[0] {
            Action::NewTab {
                first_pane_unblock_condition,
                ..
            } => assert_eq!(
                first_pane_unblock_condition,
                &Some(UnblockCondition::OnAnyExit)
            ),
            other => panic!("Expected NewTab, got {:?}", other),
        }
    }

    #[test]
    fn a_verb_that_cannot_be_undone_asks_first_and_never_hangs() {
        // the whole matrix, once, because one helper answers it for every such verb
        assert_eq!(
            confirmation_for("close-pane", "kills what is running in it", false, true),
            Confirmation::Ask("close-pane kills what is running in it. Are you sure?".to_owned())
        );
        // `--yes` is how a script says it meant this, and it works either way
        assert_eq!(
            confirmation_for("close-pane", "kills what is running in it", true, true),
            Confirmation::Proceed
        );
        assert_eq!(
            confirmation_for("close-pane", "kills what is running in it", true, false),
            Confirmation::Proceed
        );
        // the case that matters most: no terminal and no `--yes` REFUSES rather than prompting.
        // A script that met a prompt here would wait forever for a keypress nobody is there to
        // press, which is worse than either answer
        match confirmation_for("close-pane", "kills what is running in it", false, false) {
            Confirmation::Refuse(message) => {
                assert!(message.contains("--yes"), "the way out is named: {message}");
                assert!(message.contains("close-pane"), "{message}");
            },
            other => panic!("expected a refusal, got {:?}", other),
        }
    }

    /// Every confirming verb that names a pane hands one back, so the caller can ask the session
    /// about it before it asks the user about it. An id form is included on purpose: it needs no
    /// lookup to be understood, which is not the same as a pane answering to it.
    #[test]
    fn a_confirming_verb_gives_up_the_pane_it_would_ask_about() {
        let target = |args: &[&str]| pane_target_to_confirm(&parse_action(args)).map(str::to_owned);
        for named in ["terminal_99", "7", "sunny-otter"] {
            assert_eq!(
                target(&["close-pane", "--pane-id", named]).as_deref(),
                Some(named)
            );
            assert_eq!(
                target(&["clear", "--pane-id", named]).as_deref(),
                Some(named)
            );
        }
        // nothing to look up: `--focused` names no pane, `close-tab` names no pane at all, and a
        // verb that does not confirm never reaches this
        assert_eq!(target(&["close-pane", "--focused"]), None);
        assert_eq!(target(&["clear", "--focused"]), None);
        assert_eq!(target(&["close-tab", "--tab-id", "2"]), None);
        assert_eq!(
            target(&["rename-pane", "x", "--pane-id", "terminal_1"]),
            None
        );
    }

    #[test]
    fn only_the_action_verbs_that_destroy_something_confirm() {
        let asks = |args: &[&str]| confirmation_needed(&parse_action(args)).map(|(v, _, y)| (v, y));
        // one representative per confirming verb, each parsed from a real command line, so this
        // also proves `--yes` reached the verb rather than only the helper
        assert_eq!(
            asks(&["close-pane", "--pane-id", "terminal_1"]),
            Some(("close-pane", false))
        );
        assert_eq!(
            asks(&["close-pane", "--pane-id", "terminal_1", "--yes"]),
            Some(("close-pane", true))
        );
        assert_eq!(
            asks(&["close-tab", "--tab-id", "2"]),
            Some(("close-tab", false))
        );
        assert_eq!(
            asks(&["close-tab", "--tab-id", "2", "--yes"]),
            Some(("close-tab", true))
        );
        assert_eq!(
            asks(&["clear", "--pane-id", "terminal_1"]),
            Some(("clear", false))
        );
        assert_eq!(
            asks(&["clear", "--pane-id", "terminal_1", "--yes"]),
            Some(("clear", true))
        );
        // the negative control, and the point of the table being here: the exempt verbs. Each is
        // exempt for its own reason - the write family destroys nothing of its own, and
        // `dump-screen` is a read-band verb
        assert_eq!(
            asks(&["write-chars", "hi", "--pane-id", "terminal_1"]),
            None
        );
        assert_eq!(
            asks(&["send-keys", "Enter", "--pane-id", "terminal_1"]),
            None
        );
        assert_eq!(asks(&["paste", "hi", "--pane-id", "terminal_1"]), None);
        assert_eq!(
            asks(&["dump-screen", "/tmp/s", "--pane-id", "terminal_1"]),
            None
        );
        assert_eq!(asks(&["rename-pane", "notes"]), None);
        assert_eq!(asks(&["new-pane"]), None);
    }

    #[test]
    fn every_confirming_verb_says_what_it_destroys() {
        // the sentence is read twice - as the question and as the refusal - so it has to complete
        // "`<verb>` <what>, and cannot be undone" in both. One home for it, checked once
        for what in [
            destroys::CLOSE_PANE,
            destroys::CLOSE_TAB,
            destroys::CLEAR,
            destroys::KILL_SESSION,
            destroys::DELETE_SESSION,
            destroys::KILL_ALL_SESSIONS,
            destroys::DELETE_ALL_SESSIONS,
            destroys::SNAPSHOT_RM,
            destroys::SNAPSHOT_PRUNE,
        ] {
            assert!(
                !what.is_empty() && !what.ends_with('.'),
                "it is a clause, not a sentence: {what}"
            );
            assert!(
                what.starts_with("kills ")
                    || what.starts_with("deletes ")
                    || what.starts_with("throws away "),
                "it names the destruction in the present tense: {what}"
            );
        }
    }

    #[test]
    fn the_three_classes_say_what_each_verb_does_without_a_target() {
        // one representative of each class, and the negative controls are each other
        let optionless = |args: &[&str]| target_class(&parse_action(args));
        // class 1: placement relative to where you are is the point
        assert_eq!(optionless(&["move-focus", "left"]), TargetClass::Anywhere);
        assert_eq!(optionless(&["go-to-next-tab"]), TargetClass::Anywhere);
        assert_eq!(optionless(&["scroll-up"]), TargetClass::Anywhere);
        assert_eq!(optionless(&["new-pane"]), TargetClass::Anywhere);
        assert_eq!(
            optionless(&["switch-mode", "locked"]),
            TargetClass::Anywhere
        );
        // class 2: recoverable, and "focused" means something when you are looking at it
        assert_eq!(
            optionless(&["rename-pane", "notes"]),
            TargetClass::InsideOnly
        );
        assert_eq!(optionless(&["resize", "increase"]), TargetClass::InsideOnly);
        assert_eq!(optionless(&["move-tab", "left"]), TargetClass::InsideOnly);
        // class 3: destroys, or types into something that runs what it is told
        assert_eq!(optionless(&["close-pane"]), TargetClass::AlwaysExplicit);
        assert_eq!(optionless(&["close-tab"]), TargetClass::AlwaysExplicit);
        assert_eq!(
            optionless(&["send-keys", "Enter"]),
            TargetClass::AlwaysExplicit
        );
        assert_eq!(
            optionless(&["write-chars", "hello"]),
            TargetClass::AlwaysExplicit
        );
    }

    #[test]
    fn class_three_names_its_target_from_inside_the_session_too() {
        // the point of the class: run from inside a pane, "the focused pane" is the shell that ran
        // the command, and nobody means to close or type into that
        for args in [
            vec!["close-pane"],
            vec!["send-keys", "Enter"],
            vec!["write-chars", "hello"],
        ] {
            let action = parse_action(&args);
            let inside = missing_target(&action, true);
            assert!(
                inside.is_some(),
                "`{}` should name its target even from inside",
                args.join(" ")
            );
            assert!(
                inside.unwrap().contains("--focused"),
                "the way out is named"
            );
            assert!(missing_target(&action, false).is_some(), "and from outside");
        }
    }

    #[test]
    fn focused_is_a_target_where_a_focus_exists_and_nowhere_else() {
        let action = parse_action(&["close-pane", "--focused"]);
        assert!(
            missing_target(&action, true).is_none(),
            "inside the session there are hands to name"
        );
        let outside = missing_target(&action, false).expect("outside there are none");
        assert!(outside.contains("--pane-id"), "{outside}");
        // `--current` is the same token by another name
        assert!(missing_target(&parse_action(&["close-pane", "--current"]), true).is_none());
        // the negative control: a named target is fine from anywhere, and needs no focus
        let targeted = parse_action(&["close-pane", "--pane-id", "terminal_1"]);
        assert!(missing_target(&targeted, false).is_none());
        assert!(missing_target(&targeted, true).is_none());
    }

    #[test]
    fn every_verb_in_class_two_is_actually_refused_from_a_script() {
        // the class table and the refusal are two lists that have to agree: a verb put in
        // `InsideOnly` with no arm in `missing_target` is documented as refused from a script and
        // is not, so `resize` from a cron job resized whichever pane somebody was looking at
        for args in [
            vec!["resize", "increase"],
            vec!["move-pane"],
            vec!["move-pane-backwards"],
            vec!["undo-rename-pane"],
            vec!["rename-tab", "logs"],
            vec!["undo-rename-tab"],
            vec!["toggle-pane-pinned"],
            vec!["toggle-pane-embed-or-floating"],
        ] {
            let action = parse_action(&args);
            assert_eq!(
                target_class(&action),
                TargetClass::InsideOnly,
                "`{}` is a recoverable mutation",
                args.join(" ")
            );
            assert!(
                missing_target(&action, false).is_some(),
                "`{}` is in a class that is refused from a script, and is not",
                args.join(" ")
            );
            // the negative controls: inside the session "focused" is what the caller meant, and a
            // named target is fine from anywhere
            assert_eq!(
                missing_target(&action, true),
                None,
                "`{}` means the focused thing from inside",
                args.join(" ")
            );
        }
        // a verb whose target is required is in no class: clap refused the call first
        assert_eq!(
            target_class(&parse_action(&[
                "toggle-pane-borderless",
                "--pane-id",
                "terminal_1"
            ])),
            TargetClass::Anywhere
        );
    }

    #[test]
    fn a_class_two_verb_that_names_its_target_is_let_through() {
        for args in [
            vec!["resize", "increase", "--pane-id", "terminal_1"],
            vec!["move-pane", "--pane-id", "sunny-otter"],
            vec!["rename-tab", "logs", "--tab-id", "2"],
        ] {
            let action = parse_action(&args);
            assert_eq!(
                missing_target(&action, false),
                None,
                "`{}` names its target",
                args.join(" ")
            );
        }
    }

    #[test]
    fn class_two_still_means_the_focused_thing_from_inside() {
        // the class that did not move: optionless is fine inside a pane, refused from a script
        let action = parse_action(&["rename-pane", "notes"]);
        assert!(missing_target(&action, true).is_none());
        assert!(missing_target(&action, false).is_some());
    }

    #[test]
    fn a_pipe_deadline_is_taken_out_of_the_request() {
        let mut action = parse_action(&["pipe", "--timeout", "5", "--name", "logs"]);
        assert_eq!(
            action.take_pipe_timeout(),
            Some(Duration::from_secs(5)),
            "the client holds the idle window; the action never carries it"
        );
        // taken once: the client waits on it, and it must not also travel with the action
        assert_eq!(action.take_pipe_timeout(), None);
    }

    #[test]
    fn a_pipe_gives_up_by_default_and_hangs_only_when_told_to() {
        // a pipe nothing answers has no other end, so the window is on by default and a caller
        // who wants the old unbounded wait asks for it by name
        let mut default = parse_action(&["pipe", "--name", "logs"]);
        assert_eq!(default.take_pipe_timeout(), Some(Duration::from_secs(30)));
        let mut asked_for = parse_action(&["pipe", "--timeout", "0", "--name", "logs"]);
        assert_eq!(asked_for.take_pipe_timeout(), None);
        // the negative control: no other verb has a pipe deadline to give up
        let mut other = parse_action(&["new-pane"]);
        assert_eq!(other.take_pipe_timeout(), None);
    }

    #[test]
    fn agent_change_wait_accepts_no_target_and_repeated_targets() {
        assert!(
            matches!(parse_action(&["wait", "--for", "agent-change"]), CliAction::Wait { wait_for: WaitFor::AgentChange, panes, pane_id, .. } if panes.is_empty() && pane_id.is_empty())
        );
        assert!(
            matches!(parse_action(&["wait", "--for", "agent-change", "--pane", "sunny-otter", "--pane", "quiet-fox"]), CliAction::Wait { panes, .. } if panes == ["sunny-otter", "quiet-fox"])
        );
    }

    fn wait_bounds(args: &[&str]) -> (WaitFor, u64, u64) {
        match parse_action(args) {
            CliAction::Wait {
                wait_for,
                quiet_ms,
                timeout,
                ..
            } => (wait_for, quiet_ms, timeout),
            other => panic!("not a wait: {:?}", other),
        }
    }

    #[test]
    fn a_wait_for_ready_has_its_own_short_defaults() {
        // a shell that has not drawn a prompt in 10 seconds is a failure to report, not a wait
        assert_eq!(
            wait_bounds(&["wait", "build", "--for", "ready"]),
            (WaitFor::Ready, 300, 10)
        );
        // both stay the caller's to set
        assert_eq!(
            wait_bounds(&[
                "wait",
                "build",
                "--for",
                "ready",
                "--timeout",
                "3",
                "--quiet-ms",
                "50"
            ]),
            (WaitFor::Ready, 50, 3)
        );
        // the negative control: every other wait keeps the defaults it had
        assert_eq!(
            wait_bounds(&["wait", "build", "--for", "quiet"]),
            (WaitFor::Quiet, 500, 300)
        );
        assert_eq!(wait_bounds(&["wait", "build"]), (WaitFor::Exit, 500, 300));
        // an agent's turn is minutes, and its spinner pauses: the silence that says it stopped
        // is longer than a shell's
        assert_eq!(
            wait_bounds(&["wait", "build", "--for", "agent-idle"]),
            (WaitFor::AgentIdle, 3000, 300)
        );
        assert_eq!(
            wait_bounds(&["wait", "build", "--for", "agent-waiting"]),
            (WaitFor::AgentWaiting, 3000, 300)
        );
    }

    #[test]
    fn a_verb_names_itself_the_way_it_is_typed() {
        // the name the surface table is keyed by, derived from the same variant clap derives the
        // verb from, so a renamed verb cannot keep an old shape entry alive
        assert_eq!(parse_action(&["new-pane"]).verb(), "new-pane");
        assert_eq!(
            parse_action(&["go-to-tab-name", "logs"]).verb(),
            "go-to-tab-name"
        );
        assert_eq!(parse_action(&["detach"]).verb(), "detach");
        // and every verb it names is one the shape table or the band list knows, which is what
        // stops `--json` from asking about a command spelled a way nothing answers to
        for args in [vec!["dump-screen"], vec!["close-pane"], vec!["list-panes"]] {
            let verb = parse_action(&args).verb();
            assert!(
                crate::cli_surface::band_of(&verb).is_some(),
                "`{}` is not in any band",
                verb
            );
        }
    }

    #[test]
    fn the_verbs_that_already_print_json_own_the_flag() {
        // `zellij action --json list-panes` is the same call as `zellij action list-panes --json`,
        // rather than a second JSON shape for one command
        for args in [
            vec!["list-panes"],
            vec!["list-tabs"],
            vec!["list-tree"],
            vec!["list-clients"],
            vec!["list-agents"],
            vec!["current-tab-info"],
        ] {
            let mut action = parse_action(&args);
            assert!(
                action.set_output_json(),
                "`{}` prints JSON of its own and did not take the flag",
                args[0]
            );
        }
        // the negative control: a mutation has no JSON of its own, and its record is structured by
        // the client instead
        assert!(!parse_action(&["close-pane", "--pane-id", "terminal_1"]).set_output_json());
        assert!(!parse_action(&["dump-screen"]).set_output_json());
    }

    #[test]
    fn a_json_answer_is_offered_for_a_record_and_refused_for_a_payload() {
        // the two sides of the refusal in `attach_with_cli_client`, read off the shape table so
        // the flag and the printer cannot disagree about what a verb answers with
        for verb in ["close-pane", "new-pane", "move-tab", "wait"] {
            assert_eq!(
                crate::cli_surface::output_shape(&format!("action {}", verb)),
                Some("record"),
                "`{}` is answered as a record",
                verb
            );
        }
        for verb in ["dump-screen", "dump-layout"] {
            assert_eq!(
                crate::cli_surface::output_shape(&format!("action {}", verb)),
                Some("payload"),
                "`{}` has no keys to answer with",
                verb
            );
        }
        // a verb that prints nothing has no entry at all, and answers `{}`
        assert_eq!(
            crate::cli_surface::output_shape("action toggle-floating-panes"),
            None
        );
    }

    #[test]
    fn wait_ready_is_taken_out_of_every_creating_verb() {
        for args in [
            vec!["new-pane", "--wait-ready"],
            vec!["new-pane", "--wait-ready", "--", "htop"],
            vec!["new-pane", "--wait-ready", "--new-tab"],
            vec!["edit", "--wait-ready", "notes.md"],
            vec!["new-tab", "--wait-ready"],
        ] {
            let mut action = parse_action(&args);
            assert_eq!(
                action.take_wait_ready(),
                Ok(Some(Duration::from_secs(10))),
                "{:?}",
                args
            );
            // taken once: the client waits, and the flag does not travel with the action
            assert_eq!(action.take_wait_ready(), Ok(None), "{:?}", args);
        }
        let mut action = parse_action(&["new-pane", "--wait-ready", "--ready-timeout", "3"]);
        assert_eq!(action.take_wait_ready(), Ok(Some(Duration::from_secs(3))));
        // the negative controls: a verb that did not ask, and one that makes no pane
        assert_eq!(parse_action(&["new-pane"]).take_wait_ready(), Ok(None));
        assert_eq!(parse_action(&["list-panes"]).take_wait_ready(), Ok(None));
        // a timeout is only something `--wait-ready` has
        assert!(parse_cli(
            ["zellij", "action", "new-pane", "--ready-timeout", "3"]
                .iter()
                .map(|a| a.to_string())
                .collect()
        )
        .is_err());
    }

    #[test]
    fn wait_ready_is_refused_beside_a_blocking_wait() {
        for args in [
            vec!["new-pane", "--wait-ready", "--blocking", "--", "make"],
            vec![
                "new-pane",
                "--wait-ready",
                "--block-until-exit",
                "--",
                "make",
            ],
            vec![
                "new-pane",
                "--wait-ready",
                "--block-until-exit-success",
                "--",
                "make",
            ],
            vec![
                "new-pane",
                "--wait-ready",
                "--block-until-exit-failure",
                "--",
                "make",
            ],
            vec![
                "new-tab",
                "--wait-ready",
                "--block-until-exit",
                "--",
                "make",
            ],
        ] {
            let refusal = parse_action(&args).take_wait_ready();
            assert!(
                refusal
                    .as_ref()
                    .is_err_and(|message| message.contains("--wait-ready")),
                "{:?}: {:?}",
                args,
                refusal
            );
        }
        // `zellij run` arrives with its blocking flags already folded into `unblock_condition`
        let mut run = parse_action(&["new-pane", "--wait-ready", "--", "make"]);
        if let CliAction::NewPane {
            unblock_condition, ..
        } = &mut run
        {
            *unblock_condition = Some(UnblockCondition::OnAnyExit);
        }
        assert!(run.take_wait_ready().is_err());
    }

    #[test]
    fn the_top_level_creating_commands_take_wait_ready_too() {
        for args in [
            vec!["zellij", "run", "--wait-ready", "--", "htop"],
            vec![
                "zellij",
                "edit",
                "--wait-ready",
                "--ready-timeout",
                "4",
                "notes.md",
            ],
        ] {
            let cli = parse_cli(args.iter().map(|a| a.to_string()).collect())
                .unwrap_or_else(|e| panic!("{:?}: {}", args, e));
            let ready = match cli.command {
                Some(Command::Sessions(Sessions::Run { ready, .. }))
                | Some(Command::Sessions(Sessions::Edit { ready, .. })) => ready,
                other => panic!("{:?}", other),
            };
            assert!(ready.wait_ready, "{:?}", args);
        }
    }

    #[test]
    fn near_takes_every_form_a_pane_answers_to() {
        for target in [
            "terminal_1",
            "3",
            "sunny-otter",
            "e9b82dbd-0000-4000-8000-0000000000aa",
        ] {
            let action = parse_action(&["new-pane", "--near", target]);
            assert_eq!(action.near_target(), Some(target));
        }
    }

    #[test]
    fn an_anchored_pane_asks_for_the_pane_the_command_came_from() {
        // the anchor rides on the channel `--near-current-pane` uses, so what is left in the action
        // is that there is one; the id itself is the client's to carry
        let mut action = parse_action(&["new-pane", "--near", "sunny-otter"]);
        action.anchor_near();
        match &action {
            CliAction::NewPane {
                near,
                near_current_pane,
                ..
            } => {
                assert_eq!(near, &None, "the name is spent once it is resolved");
                assert!(near_current_pane);
            },
            other => panic!("Expected NewPane, got {:?}", other),
        }
    }

    #[test]
    fn an_unresolved_near_never_reaches_the_session() {
        // without the lookup the pane would open beside whichever pane the server found, which is
        // the pane `--near` was passed to avoid
        let error = actions_of(&["new-pane", "--near", "sunny-otter"])
            .expect_err("an unresolved --near is not an action");
        assert!(error.contains("--near"), "got: {}", error);
    }

    #[test]
    fn near_refuses_the_flags_that_place_the_pane_somewhere_else() {
        for args in [
            vec!["new-pane", "--near", "terminal_1", "--near-current-pane"],
            vec!["new-pane", "--near", "terminal_1", "--tab-id", "2"],
            vec!["new-pane", "--near", "terminal_1", "--in-tab", "logs"],
            vec!["new-pane", "--near", "terminal_1", "--new-tab"],
            vec!["new-pane", "--near", "terminal_1", "--in-place"],
        ] {
            assert!(
                action_parse_fails(&args),
                "expected `{}` to be refused",
                args.join(" ")
            );
        }
    }

    #[test]
    fn in_tab_becomes_a_tab_id_and_takes_nobodys_focus() {
        let mut action = parse_action(&["new-pane", "--in-tab", "logs"]);
        assert_eq!(action.in_tab_target(), Some("logs"));
        action.place_in_tab(4);
        match &action {
            CliAction::NewPane {
                in_tab,
                tab_id,
                no_focus,
                ..
            } => {
                assert_eq!(in_tab, &None, "the name is spent once it is resolved");
                assert_eq!(tab_id, &Some(4));
                assert!(no_focus, "putting a pane somewhere is not going there");
            },
            other => panic!("Expected NewPane, got {:?}", other),
        }
    }

    #[test]
    fn an_unresolved_in_tab_never_reaches_the_session() {
        // the guard: a caller that skipped the lookup would open the pane in the focused tab, which
        // is the one tab `--in-tab` was passed to avoid
        let error = actions_of(&["new-pane", "--in-tab", "logs"])
            .expect_err("an unresolved --in-tab is not an action");
        assert!(error.contains("--in-tab"), "got: {}", error);
    }

    #[test]
    fn in_tab_refuses_the_other_ways_of_naming_a_tab() {
        for args in [
            vec!["new-pane", "--in-tab", "logs", "--tab-id", "2"],
            vec!["new-pane", "--in-tab", "logs", "--new-tab"],
            vec!["new-pane", "--in-tab", "logs", "--in-place"],
            vec!["new-pane", "--in-tab", "logs", "--near-current-pane"],
        ] {
            assert!(
                action_parse_fails(&args),
                "expected `{}` to be refused",
                args.join(" ")
            );
        }
        // the negative control: the flags that say how the pane is drawn, not where it goes, are
        // still free to travel with it
        assert_eq!(
            parse_action(&["new-pane", "--in-tab", "logs", "-d", "right"]).in_tab_target(),
            Some("logs")
        );
    }

    #[test]
    fn write_chars_and_paste_take_their_text_or_leave_it_to_stdin() {
        for verb in ["write-chars", "paste"] {
            let with_text = parse_action(&[verb, "hello"]);
            let from_stdin = parse_action(&[verb]);
            let explicit = parse_action(&[verb, "-"]);
            let text = |action: &CliAction| match action {
                CliAction::WriteChars { chars, .. } | CliAction::Paste { chars, .. } => {
                    chars.clone()
                },
                other => panic!("Expected {}, got {:?}", verb, other),
            };
            assert_eq!(text(&with_text), Some("hello".to_owned()));
            assert_eq!(text(&from_stdin), None);
            assert_eq!(text(&explicit), Some("-".to_owned()));
        }
    }

    #[test]
    fn stdin_text_arrives_whole() {
        // multi-line, and nothing added or trimmed: what was piped is what the pane is typed
        let piped = "first line\nsecond line\n";
        assert_eq!(
            text_from_stdin(piped.as_bytes(), "write-chars"),
            Ok(piped.to_owned())
        );
        // the negative control: an empty pipe is not an error here, it is the caller's miss
        assert_eq!(text_from_stdin(&b""[..], "write-chars"), Ok(String::new()));
    }

    #[test]
    fn stdin_text_stops_at_the_bound() {
        let at_the_bound = vec![b'x'; MAX_STDIN_TEXT_BYTES];
        assert!(text_from_stdin(&at_the_bound[..], "paste").is_ok());
        let one_past = vec![b'x'; MAX_STDIN_TEXT_BYTES + 1];
        let message = text_from_stdin(&one_past[..], "paste").expect_err("past the bound");
        assert!(
            message.contains(&MAX_STDIN_TEXT_BYTES.to_string()),
            "{}",
            message
        );
    }

    #[test]
    fn stdin_that_is_not_text_says_which_command_takes_bytes() {
        let message = text_from_stdin(&[0xff, 0xfe][..], "write-chars").expect_err("not utf-8");
        assert!(message.contains("write"), "{}", message);
    }

    #[test]
    fn a_cross_session_pane_target_that_needs_a_registry_is_refused() {
        // the registry a handle or a uuid would be read against is this session's, and the pane is
        // in the other one - so the id it resolves to names a pane the caller never asked for
        for target in ["sunny-otter", "e9b82dbd-0000-4000-8000-0000000000aa"] {
            let action = parse_action(&["switch-session", "other", "--pane-id", target]);
            let message = cross_session_pane_target_needs_an_id(&action)
                .unwrap_or_else(|| panic!("expected `{}` to be refused", target));
            assert!(message.contains(target), "got: {}", message);
            assert!(message.contains("terminal_1"), "got: {}", message);
        }
    }

    #[test]
    fn a_cross_session_id_form_passes_through() {
        // the negative control: an id means the same thing in every session, so nothing is resolved
        // and nothing is refused
        for target in ["terminal_7", "plugin_2", "3"] {
            let action = parse_action(&["switch-session", "other", "--pane-id", target]);
            assert_eq!(
                cross_session_pane_target_needs_an_id(&action),
                None,
                "`{}` is an id form",
                target
            );
        }
        // and a switch that names no pane has nothing to refuse
        let action = parse_action(&["switch-session", "other"]);
        assert_eq!(cross_session_pane_target_needs_an_id(&action), None);
    }

    #[test]
    fn a_malformed_cross_session_target_keeps_the_parsers_own_words() {
        // malformed input exits 1 wherever it appears, and the sentence that names the four forms
        // is more use than one about the session boundary, which is not what went wrong
        let action = parse_action(&["switch-session", "other", "--pane-id", "not a pane"]);
        let message = cross_session_pane_target_needs_an_id(&action)
            .expect("a malformed target is refused, not passed on");
        assert!(message.contains("does not name a pane"), "got: {}", message);
        assert!(
            !message.contains("switch-session"),
            "the session boundary is not what went wrong: {}",
            message
        );
    }

    #[test]
    fn switch_session_never_reaches_the_local_registry() {
        // the structural half: even handed a resolver that would answer, `switch-session` does not
        // ask it - the answer would be about the wrong session's panes
        let asked = std::cell::RefCell::new(Vec::new());
        let resolver = |target: &str| -> Result<PaneId, String> {
            asked.borrow_mut().push(target.to_owned());
            Ok(PaneId::Terminal(99))
        };
        let action = parse_action(&["switch-session", "other", "--pane-id", "sunny-otter"]);
        let built =
            Action::actions_from_cli(action, Box::new(|| PathBuf::from("/")), None, &resolver);
        assert!(
            built.is_err(),
            "a handle cannot be resolved for another session"
        );
        assert!(
            asked.borrow().is_empty(),
            "switch-session asked this session about {:?}",
            asked.borrow()
        );

        // and an id form is carried across untouched, still without asking
        let action = parse_action(&["switch-session", "other", "--pane-id", "terminal_7"]);
        let built =
            Action::actions_from_cli(action, Box::new(|| PathBuf::from("/")), None, &resolver)
                .expect("an id form needs no registry");
        assert_eq!(
            built,
            vec![Action::SwitchSession {
                name: "other".to_owned(),
                tab_position: None,
                pane_id: Some((7, false)),
                layout: None,
                cwd: None,
                close_current: false,
            }]
        );
        assert!(asked.borrow().is_empty(), "an id form needs no lookup");
    }

    #[test]
    fn dump_screen_takes_its_path_as_an_argument() {
        match parse_action(&["dump-screen", "--pane-id", "terminal_1", "/tmp/dump"]) {
            CliAction::DumpScreen { file, path, .. } => {
                assert_eq!(file, Some(PathBuf::from("/tmp/dump")));
                assert_eq!(path, None);
            },
            other => panic!("Expected DumpScreen, got {:?}", other),
        }
    }

    #[test]
    fn dump_screen_still_takes_its_path_as_a_flag() {
        match parse_action(&[
            "dump-screen",
            "--pane-id",
            "terminal_1",
            "--path",
            "/tmp/dump",
        ]) {
            CliAction::DumpScreen { file, path, .. } => {
                assert_eq!(file, None);
                assert_eq!(path, Some(PathBuf::from("/tmp/dump")));
            },
            other => panic!("Expected DumpScreen, got {:?}", other),
        }
    }

    #[test]
    fn dump_screen_refuses_both_spellings_of_the_path() {
        assert!(action_parse_fails(&[
            "dump-screen",
            "/tmp/dump",
            "--path",
            "/tmp/other"
        ]));
    }

    #[test]
    fn dump_screen_takes_one_pane_as_it_always_did() {
        match parse_action(&["dump-screen", "--pane-id", "sunny-otter"]) {
            CliAction::DumpScreen { pane_id, all, .. } => {
                assert_eq!(pane_id, vec!["sunny-otter".to_owned()]);
                assert!(!all);
            },
            other => panic!("Expected DumpScreen, got {:?}", other),
        }
    }

    #[test]
    fn dump_screen_takes_a_pane_at_a_time_and_keeps_the_order() {
        match parse_action(&[
            "dump-screen",
            "--pane-id",
            "sunny-otter",
            "--pane-id",
            "terminal_3",
            "-p",
            "4",
        ]) {
            CliAction::DumpScreen { pane_id, all, .. } => {
                assert_eq!(
                    pane_id,
                    vec![
                        "sunny-otter".to_owned(),
                        "terminal_3".to_owned(),
                        "4".to_owned()
                    ]
                );
                assert!(!all);
            },
            other => panic!("Expected DumpScreen, got {:?}", other),
        }
    }

    #[test]
    fn dump_screen_all_is_the_whole_session() {
        match parse_action(&["dump-screen", "--all", "--full", "--ansi"]) {
            CliAction::DumpScreen {
                pane_id,
                all,
                full,
                ansi,
                ..
            } => {
                assert!(pane_id.is_empty());
                assert!(all);
                // the two flags that shape a dump shape every dump in the sweep
                assert!(full);
                assert!(ansi);
            },
            other => panic!("Expected DumpScreen, got {:?}", other),
        }
    }

    #[test]
    fn dump_screen_refuses_all_beside_a_named_pane() {
        assert!(action_parse_fails(&[
            "dump-screen",
            "--all",
            "--pane-id",
            "sunny-otter"
        ]));
    }

    #[test]
    fn go_to_tab_name_focuses_by_default() {
        let action = parse_action(&["go-to-tab-name", "build"]);
        match action {
            CliAction::GoToTabName {
                create, no_focus, ..
            } => {
                assert!(!create);
                assert!(!no_focus);
            },
            other => panic!("Expected GoToTabName, got {:?}", other),
        }
    }
}
