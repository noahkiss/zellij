use crate::input::theme::Themes;
#[allow(unused_imports)]
use crate::{
    cli::{CliArgs, Command, SessionCommand, Sessions},
    consts::{
        FEATURES, UPSTREAM_BASE_COMMIT, UPSTREAM_BASE_TAG, VERSION, ZELLIJ_CACHE_DIR,
        ZELLIJ_DEFAULT_THEMES, ZELLIJ_SOCK_DIR,
    },
    data::LayoutInfo,
    errors::prelude::*,
    home::*,
    input::{
        config::{Config, ConfigError},
        layout::Layout,
        options::Options,
    },
};
use clap::Args;
use clap_complete::Shell;
use log::info;
use serde::{Deserialize, Serialize};
use std::{convert::TryFrom, fmt::Write as FmtWrite, fs, io::Write, path::PathBuf, process};

const CONFIG_NAME: &str = "config.kdl";
static ARROW_SEPARATOR: &str = "";

#[cfg(not(test))]
pub fn get_default_themes() -> Themes {
    let mut themes = Themes::default();
    for file in ZELLIJ_DEFAULT_THEMES.files() {
        if let Some(content) = file.contents_utf8() {
            let sourced_from_external_file = true;
            match Themes::from_string(&content.to_string(), sourced_from_external_file) {
                Ok(theme) => themes = themes.merge(theme),
                Err(_) => {},
            }
        }
    }
    themes
}

#[cfg(test)]
pub fn get_default_themes() -> Themes {
    Themes::default()
}

pub fn dump_asset(asset: &[u8]) -> std::io::Result<()> {
    std::io::stdout().write_all(asset)?;
    Ok(())
}

pub const DEFAULT_CONFIG: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/config/default.kdl"
));

pub const DEFAULT_LAYOUT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/layouts/default.kdl"
));

pub const DEFAULT_SWAP_LAYOUT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/layouts/default.swap.kdl"
));

pub const STRIDER_LAYOUT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/layouts/strider.kdl"
));

pub const STRIDER_SWAP_LAYOUT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/layouts/strider.swap.kdl"
));

pub const NO_STATUS_LAYOUT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/layouts/disable-status-bar.kdl"
));

pub const COMPACT_BAR_LAYOUT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/layouts/compact.kdl"
));

pub const COMPACT_BAR_SWAP_LAYOUT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/layouts/compact.swap.kdl"
));

pub const CLASSIC_LAYOUT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/layouts/classic.kdl"
));

pub const CLASSIC_SWAP_LAYOUT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/layouts/classic.swap.kdl"
));

pub const WELCOME_LAYOUT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/layouts/welcome.kdl"
));

pub const FISH_EXTRA_COMPLETION: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/completions/comp.fish"
));

pub const BASH_EXTRA_COMPLETION: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/completions/comp.bash"
));

pub const ZSH_EXTRA_COMPLETION: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/completions/comp.zsh"
));

pub const BASH_AUTO_START_SCRIPT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/shell/auto-start.bash"
));

pub const FISH_AUTO_START_SCRIPT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/shell/auto-start.fish"
));

pub const ZSH_AUTO_START_SCRIPT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/",
    "assets/shell/auto-start.zsh"
));

pub fn add_layout_ext(s: &str) -> String {
    match s {
        c if s.ends_with(".kdl") => c.to_owned(),
        _ => {
            let mut s = s.to_owned();
            s.push_str(".kdl");
            s
        },
    }
}

pub fn dump_default_config() -> std::io::Result<()> {
    dump_asset(DEFAULT_CONFIG)
}

pub fn dump_specified_layout(layout: &str) -> std::io::Result<()> {
    if let Some(bundled_layout) = crate::distribution::builtin_layout(layout) {
        return dump_asset(bundled_layout.layout.as_bytes());
    }
    match layout {
        "strider" => dump_asset(STRIDER_LAYOUT),
        "default" => dump_asset(DEFAULT_LAYOUT),
        "compact" => dump_asset(COMPACT_BAR_LAYOUT),
        "disable-status" => dump_asset(NO_STATUS_LAYOUT),
        "classic" => dump_asset(CLASSIC_LAYOUT),
        custom => {
            info!("Dump {custom} layout");
            let custom = add_layout_ext(custom);
            let home = default_layout_dir();
            let path = home.map(|h| h.join(&custom));
            let layout_exists = path.as_ref().map(|p| p.exists()).unwrap_or_default();

            match (path, layout_exists) {
                (Some(path), true) => {
                    let content = fs::read_to_string(path)?;
                    std::io::stdout().write_all(content.as_bytes())
                },
                _ => {
                    log::error!("No layout named {custom} found");
                    return Ok(());
                },
            }
        },
    }
}

pub fn specified_keybinds_text(name: &str) -> Option<String> {
    crate::input::keybind_presets::builtin_keybind_preset_text(name)
        .map(|text| text.to_owned())
        .or_else(|| {
            default_keybinds_dir()
                .map(|dir| dir.join(add_layout_ext(name)))
                .and_then(|path| fs::read_to_string(path).ok())
        })
}

pub fn dump_specified_keybinds(name: &str) -> std::io::Result<()> {
    match specified_keybinds_text(name) {
        Some(text) => dump_asset(text.as_bytes()),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("Keybinding preset not found: {}", name),
        )),
    }
}

pub fn dump_specified_swap_layout(swap_layout: &str) -> std::io::Result<()> {
    if let Some(bundled_layout) = crate::distribution::builtin_layout(swap_layout) {
        return match bundled_layout.swap_layout {
            Some(swap_layout) => dump_asset(swap_layout.as_bytes()),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("Swap Layout not found for: {}", bundled_layout.name),
            )),
        };
    }
    match swap_layout {
        "strider" => dump_asset(STRIDER_SWAP_LAYOUT),
        "default" => dump_asset(DEFAULT_SWAP_LAYOUT),
        "compact" => dump_asset(COMPACT_BAR_SWAP_LAYOUT),
        "classic" => dump_asset(CLASSIC_SWAP_LAYOUT),
        not_found => Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("Swap Layout not found for: {}", not_found),
        )),
    }
}

#[cfg(not(target_family = "wasm"))]
pub fn dump_builtin_plugins(path: &PathBuf) -> Result<()> {
    for (name, bytes) in crate::distribution::embedded_plugins() {
        let asset_path = PathBuf::from("plugins").join(format!("{}.wasm", name));
        let plugin_path = path.join(&asset_path);
        plugin_path
            .parent()
            .with_context(|| {
                format!(
                    "failed to acquire parent path of '{}'",
                    plugin_path.display()
                )
            })
            .and_then(|parent_path| {
                std::fs::create_dir_all(parent_path).context("failed to create parent path")
            })
            .with_context(|| {
                format!(
                    "failed to create folder '{}' to dump plugin '{}' to",
                    path.display(),
                    plugin_path.display()
                )
            })?;

        std::fs::write(plugin_path, bytes)
            .with_context(|| format!("failed to dump builtin plugin '{}'", asset_path.display()))?;
    }

    Ok(())
}

#[cfg(target_family = "wasm")]
pub fn dump_builtin_plugins(_path: &PathBuf) -> Result<()> {
    Ok(())
}

#[derive(Debug, Default, Clone, Args, Serialize, Deserialize)]
pub struct Setup {
    /// Dump the default configuration file to stdout
    #[clap(long, value_parser)]
    pub dump_config: bool,

    /// Disables loading of configuration file at default location,
    /// loads the defaults that zellij ships with
    #[clap(long, value_parser)]
    pub clean: bool,

    /// Checks the configuration of zellij and displays
    /// currently used directories
    #[clap(long, value_parser)]
    pub check: bool,

    /// Print the whole CLI surface - every command, its flags with their types and defaults, and
    /// what it prints - so an agent can read the lot in one call instead of one --help at a time
    #[clap(long, value_parser)]
    pub dump_surface: bool,

    /// Print, for each coding agent, the hook that tells zellij which session its pane holds,
    /// and the file it goes in. Prints only; writes nothing unless `--write` is given
    #[clap(long, value_parser)]
    pub agent_hooks: bool,

    /// With `--agent-hooks`, also write the shared hook script to
    /// ~/.config/zellij/agent-session.sh, replacing an older or edited copy. No harness settings
    /// file is touched: those snippets are still only printed
    #[clap(long, value_parser, requires = "agent_hooks")]
    pub write: bool,

    /// Print coding-agent harness facts and screen detection manifests
    #[clap(long, value_parser)]
    pub harness_map: bool,

    /// With `--check`, report the version and this build's capabilities as JSON on stdout, and
    /// nothing else. Gate on the capability names: the fork counter resets when the upstream
    /// version moves, so it cannot be compared across an upgrade. With `--dump-surface`, print the
    /// surface as JSON. With `--harness-map`, print harness facts and detection manifests as JSON
    #[clap(long, value_parser)]
    pub json: bool,

    /// Dump specified layout to stdout
    #[clap(long, value_parser)]
    pub dump_layout: Option<String>,

    /// Dump the specified swap layout file to stdout
    #[clap(long, value_parser)]
    pub dump_swap_layout: Option<String>,

    #[clap(
        long,
        value_name = "PRESET",
        value_parser,
        help = "Dump the specified keybinding preset to stdout"
    )]
    #[serde(default)]
    pub dump_keybinds: Option<String>,

    /// Dump the builtin plugins to DIR or "DATA DIR" if unspecified
    #[clap(
        long,
        value_name = "DIR",
        value_parser,
        exclusive = true,
        num_args(0..=1)
    )]
    pub dump_plugins: Option<Option<PathBuf>>,

    /// Generates completion for the specified shell
    #[clap(long, value_name = "SHELL", value_parser)]
    pub generate_completion: Option<String>,

    /// Generates auto-start script for the specified shell
    #[clap(long, value_name = "SHELL", value_parser)]
    pub generate_auto_start: Option<String>,

    /// Install the desktop entry, as the setup screen does: a launcher and icons on Linux, a
    /// Start menu shortcut and an "Open Zellij here" Explorer item on Windows
    #[clap(long, value_parser, conflicts_with_all = SETUP_ONLY_FLAGS)]
    #[serde(default)]
    pub install_desktop_entry: bool,

    /// Remove the desktop entry Zellij installed, as the setup screen's Uninstall button does
    #[clap(long, value_parser, conflicts_with_all = SETUP_ONLY_FLAGS)]
    #[serde(default)]
    pub uninstall_desktop_entry: bool,

    /// Copy this Zellij to a permanent folder, or update an older Zellij that is already
    /// installed, as the setup screen does
    #[clap(long, value_parser, conflicts_with_all = SETUP_ONLY_FLAGS)]
    #[serde(default)]
    pub copy_to_permanent_folder: bool,

    /// Replace a different file that is in the way of --copy-to-permanent-folder
    #[clap(long, value_parser, requires = "copy_to_permanent_folder")]
    #[serde(default)]
    pub replace_existing: bool,

    /// Make Zellij the default terminal, installing the desktop entry if it is missing, as the
    /// setup screen does
    #[clap(long, value_parser, conflicts_with_all = SETUP_ONLY_FLAGS)]
    #[serde(default)]
    pub make_default_terminal: bool,

    /// Choose the keybinding preset (for example "unlock-first") and save it to the config file
    #[clap(long, value_name = "PRESET", value_parser, conflicts_with_all = SETUP_ONLY_FLAGS)]
    #[serde(default)]
    pub keybinding_preset: Option<String>,

    /// Generates an init-system unit that keeps a session up, for `systemd` or `launchd`. The
    /// session is named by `zellij --session <name> setup ...`, or by the `session_name` config
    /// option
    #[clap(long, value_name = "INIT", value_parser)]
    pub generate_service: Option<String>,

    /// The binary path the generated unit should run. Defaults to the stable name on PATH that
    /// leads to this binary, which is what survives an upgrade; name a path here if the
    /// installation is unusual enough that it cannot be found
    #[clap(long, value_name = "PATH", value_parser)]
    pub exe: Option<PathBuf>,
}

const SETUP_ONLY_FLAGS: [&str; 9] = [
    "dump_config",
    "clean",
    "check",
    "dump_layout",
    "dump_swap_layout",
    "dump_keybinds",
    "dump_plugins",
    "generate_completion",
    "generate_auto_start",
];

impl Setup {
    pub fn desktop_actions(&self) -> crate::desktop_integration::SetupActions {
        crate::desktop_integration::SetupActions {
            copy_to_permanent_folder: self.copy_to_permanent_folder,
            install_desktop_entry: self.install_desktop_entry,
            uninstall_desktop_entry: self.uninstall_desktop_entry,
            make_default_terminal: self.make_default_terminal,
        }
    }
    pub fn runs_setup_actions(&self) -> bool {
        let actions = self.desktop_actions();
        actions != crate::desktop_integration::SetupActions::default()
            || self.keybinding_preset.is_some()
    }
}

/// Write the version pair into a capabilities document.
///
/// Absent means absent: an upstream build carries no `fork` keys at all, rather than the nulls a
/// `json!` macro emits for a `None`. A consumer testing `has("fork")` reads that as "not a fork".
fn insert_version_keys(
    document: &mut serde_json::Map<String, serde_json::Value>,
    version: &crate::capabilities::VersionInfo,
) {
    document.insert("version".to_owned(), serde_json::json!(version.version));
    document.insert("base_version".to_owned(), serde_json::json!(version.base));
    if let Some(fork) = &version.fork {
        document.insert("fork".to_owned(), serde_json::json!(fork));
    }
    if let Some(fork_counter) = version.fork_counter {
        document.insert("fork_counter".to_owned(), serde_json::json!(fork_counter));
    }
}

impl Setup {
    /// Entrypoint from main
    /// Merges options from the config file and the command line options
    /// into `[Options]`, the command line options superseding the layout
    /// file options, superseding the config file options:
    /// 1. command line options (`zellij options`)
    /// 2. layout options
    ///    (`layout.kdl` / `zellij --layout`)
    /// 3. config options (`config.kdl`)
    pub fn from_cli_args(
        cli_args: &CliArgs,
    ) -> Result<(Config, Option<LayoutInfo>, Options, Config, Options), ConfigError> {
        // note that this can potentially exit the process
        Setup::handle_setup_commands(cli_args);
        let config = Config::try_from(cli_args)?;
        if let Some(rows) = config.options.harnesses.as_deref() {
            crate::harness_config::install(rows);
        }
        let cli_config_options: Option<Options> =
            if let Some(Command::Options(options)) = cli_args.command.clone() {
                Some(options.into())
            } else {
                None
            };

        // the attach CLI command can also have its own Options, we need to merge them if they
        // exist
        let mut cli_config_options = merge_attach_command_options(cli_config_options, &cli_args);
        if let (Some(options), Ok(cwd)) = (cli_config_options.as_mut(), std::env::current_dir()) {
            crate::input::keybind_presets::command_line_preset_relative_to(options, &cwd);
        }

        let mut config_without_layout = config.clone();
        let (layout_info, mut config) =
            Setup::parse_layout_and_override_config(cli_config_options.as_ref(), config, cli_args)?;
        if let Some(keybinds_dir) = cli_config_options
            .as_ref()
            .and_then(|options| options.keybinds_dir.clone())
        {
            for config in [&mut config, &mut config_without_layout] {
                config.keybinds_layers.keybinds_dir_override = Some(keybinds_dir.clone());
                config.resolve_keybinds();
            }
        }

        let config_options =
            apply_themes_to_config(&mut config, cli_config_options.clone(), cli_args)?;
        let config_options_without_layout = apply_themes_to_config(
            &mut config_without_layout,
            cli_config_options.clone(),
            cli_args,
        )?;
        if let Some(cli_config_options) = cli_config_options.as_ref() {
            for config in [&mut config, &mut config_without_layout] {
                config.apply_command_line_keybinds(cli_config_options);
            }
        }
        fn apply_themes_to_config(
            config: &mut Config,
            cli_config_options: Option<Options>,
            cli_args: &CliArgs,
        ) -> Result<Options, ConfigError> {
            let config_options = match cli_config_options {
                Some(cli_config_options) => config.options.merge(cli_config_options),
                None => config.options.clone(),
            };

            config.themes = config.themes.merge(get_default_themes());

            let user_theme_dir = config_options.theme_dir.clone().or_else(|| {
                get_theme_dir(cli_args.config_dir.clone().or_else(find_default_config_dir))
                    .filter(|dir| dir.exists())
            });
            if let Some(user_theme_dir) = user_theme_dir {
                config.themes = config.themes.merge(Themes::from_dir(user_theme_dir)?);
            }
            Ok(config_options)
        }

        if let Some(Command::Setup(ref setup)) = &cli_args.command {
            setup
                .from_cli_with_options(cli_args, &config_options)
                .map_or_else(
                    |e| {
                        eprintln!("{:?}", e);
                        process::exit(1);
                    },
                    |_| {},
                );
        };
        Ok((
            config,
            layout_info,
            config_options,
            config_without_layout,
            config_options_without_layout,
        ))
    }

    /// General setup helpers
    pub fn from_cli(&self) -> Result<()> {
        if self.clean {
            return Ok(());
        }

        if self.dump_config {
            dump_default_config()?;
            std::process::exit(0);
        }

        if self.agent_hooks {
            if self.write {
                match crate::agent_hooks::write_home_session_script() {
                    Ok(said) => {
                        let _ = std::io::stdout().write_all(format!("# {}\n\n", said).as_bytes());
                    },
                    Err(error) => {
                        eprintln!("{}", error);
                        std::process::exit(1);
                    },
                }
            }
            let _ = std::io::stdout().write_all(crate::agent_hooks::agent_hooks_text().as_bytes());
            std::process::exit(0);
        }

        if self.harness_map {
            let map = crate::harness_map::inventory()?;
            let output = if self.json {
                serde_json::to_string_pretty(&map)?
            } else {
                map.to_text()
            };
            let _ = std::io::stdout().write_all(format!("{output}\n").as_bytes());
            std::process::exit(0);
        }

        if self.dump_surface {
            // before the config is read, like the other dumps: what the CLI accepts does not
            // depend on a config file, and a broken one must not take the map away
            // `| head` is how a map this size gets read, and a closed pipe is not a crash
            let surface = if self.json {
                crate::cli_surface::dump_surface_json()
            } else {
                crate::cli_surface::dump_surface_text()
            };
            let _ = std::io::stdout().write_all(surface.as_bytes());
            std::process::exit(0);
        }

        // a call that names no question is a usage error, and a usage error exits 2 here for the
        // same reason clap's own do: the command was refused before it ran, and nothing changed
        if self.json && !self.check {
            eprintln!(
                "--json says how to print an answer and needs a question: pass it with --check or \
                 with --dump-surface or --harness-map"
            );
            std::process::exit(2);
        }

        if let Some(shell) = &self.generate_completion {
            Self::generate_completion(shell);
            std::process::exit(0);
        }

        if let Some(shell) = &self.generate_auto_start {
            Self::generate_auto_start(shell);
            std::process::exit(0);
        }

        if let Some(layout) = &self.dump_layout {
            dump_specified_layout(&layout)?;
            std::process::exit(0);
        }

        if let Some(swap_layout) = &self.dump_swap_layout {
            dump_specified_swap_layout(swap_layout)?;
            std::process::exit(0);
        }

        if let Some(keybinds) = &self.dump_keybinds {
            dump_specified_keybinds(keybinds)?;
            std::process::exit(0);
        }

        Ok(())
    }

    /// Checks the merged configuration
    pub fn from_cli_with_options(&self, opts: &CliArgs, config_options: &Options) -> Result<()> {
        if self.check {
            if self.json {
                Setup::check_defaults_config_json(opts, config_options)?;
            } else {
                Setup::check_defaults_config(opts, config_options)?;
            }
            std::process::exit(0);
        }

        // this one lives here rather than beside the other generators because it needs the merged
        // options: the session it schedules can come from the config file
        if let Some(init) = &self.generate_service {
            Setup::generate_service(init, self.exe.clone(), opts, config_options);
            std::process::exit(0);
        }

        if let Some(maybe_path) = &self.dump_plugins {
            if crate::distribution::embedded_plugins().is_empty() {
                return Err(anyhow!(
                    "This zellij was built without bundled plugins (feature \
                     'disable_automatic_asset_installation'). Builtin plugins are provided by the \
                     distributor of this build and must be placed in the plugin directory, \
                     visible in the output of `zellij setup --check`."
                ))
                .context("failed to dump plugins");
            }
            let data_dir = &opts.data_dir.clone().unwrap_or_else(get_default_data_dir);
            let dir = match maybe_path {
                Some(path) => path,
                None => data_dir,
            };

            println!("Dumping plugins to '{}'", dir.display());
            dump_builtin_plugins(&dir)?;
            std::process::exit(0);
        }

        Ok(())
    }

    /// `setup --check --json`: the same facts a consumer can act on, and nothing a human would
    /// have to parse out of prose.
    ///
    /// The version arrives split into the pair that can be compared - the upstream base and the
    /// fork counter, which restarts at 1 whenever the base moves - and the capability list is what
    /// a consumer should gate on. Valid JSON is the whole point of the flag, so this writes one
    /// document to stdout and puts every diagnostic elsewhere.
    pub fn check_defaults_config_json(
        opts: &CliArgs,
        config_options: &Options,
    ) -> std::io::Result<()> {
        let document = Setup::capabilities_document(opts, config_options);
        let mut rendered = serde_json::to_string_pretty(&document)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        rendered.push('\n');
        std::io::stdout().write_all(rendered.as_bytes())?;

        Ok(())
    }

    /// The document `setup --check --json` prints.
    ///
    /// It describes the BINARY that runs it - hence `"scope": "binary"`. Most capability names are
    /// server-side surfaces, and a session that started before this binary was installed still
    /// runs the older server, so a consumer gating per session must treat this list as an upper
    /// bound until that session restarts.
    pub fn capabilities_document(opts: &CliArgs, config_options: &Options) -> serde_json::Value {
        let data_dir = opts.data_dir.clone().unwrap_or_else(get_default_data_dir);
        let config_dir = opts.config_dir.clone().or_else(find_default_config_dir);
        let plugin_dir = data_dir.join("plugins");
        let layout_dir = config_options
            .layout_dir
            .clone()
            .or_else(|| get_layout_dir(config_dir.clone()));
        let config_file = opts
            .config
            .clone()
            .or_else(|| config_dir.clone().map(|p| p.join(CONFIG_NAME)));

        let path = |p: &Option<PathBuf>| {
            p.as_ref()
                .map(|p| serde_json::Value::String(p.display().to_string()))
                .unwrap_or(serde_json::Value::Null)
        };

        let capabilities = crate::capabilities::BuildCapabilities::default();
        let mut document = serde_json::Map::new();
        // the binary answers for itself. A session started before this binary was installed still
        // runs the older server, which may not have these capabilities yet
        document.insert("scope".to_owned(), serde_json::json!("binary"));
        insert_version_keys(&mut document, &capabilities.version);
        document.insert(
            "capabilities".to_owned(),
            serde_json::json!(capabilities.capabilities),
        );
        document.insert("features".to_owned(), serde_json::json!(FEATURES));
        document.insert(
            "directories".to_owned(),
            serde_json::json!({
                "config_dir": path(&config_dir),
                "config_file": path(&config_file),
                "cache_dir": ZELLIJ_CACHE_DIR.display().to_string(),
                "socket_dir": ZELLIJ_SOCK_DIR.display().to_string(),
                "data_dir": data_dir.display().to_string(),
                "plugin_dir": plugin_dir.display().to_string(),
                "layout_dir": path(&layout_dir),
                "system_data_dir": system_data_dir().display().to_string(),
            }),
        );
        serde_json::Value::Object(document)
    }

    pub fn check_defaults_config(opts: &CliArgs, config_options: &Options) -> std::io::Result<()> {
        let data_dir = opts.data_dir.clone().unwrap_or_else(get_default_data_dir);
        let config_dir = opts.config_dir.clone().or_else(find_default_config_dir);
        let plugin_dir = data_dir.join("plugins");
        let layout_dir = config_options
            .layout_dir
            .clone()
            .or_else(|| get_layout_dir(config_dir.clone()));
        let system_data_dir = system_data_dir();
        let config_file = opts
            .config
            .clone()
            .or_else(|| config_dir.clone().map(|p| p.join(CONFIG_NAME)));

        // according to
        // https://gist.github.com/egmontkob/eb114294efbcd5adb1944c9f3cb5feda
        let hyperlink_start = "\u{1b}]8;;";
        let hyperlink_mid = "\u{1b}\\";
        let hyperlink_end = "\u{1b}]8;;\u{1b}\\";

        let mut message = String::new();

        writeln!(&mut message, "[Version]: {:?}", VERSION).unwrap();
        let distribution = crate::distribution::distribution();
        if !distribution.is_stock_zellij() {
            writeln!(
                &mut message,
                "[DISTRIBUTION]: {} {} (paths and command name: '{}')",
                distribution.display_name, distribution.version, distribution.name
            )
            .unwrap();
            let bundled_plugins = crate::distribution::own_plugin_names();
            if !bundled_plugins.is_empty() {
                writeln!(
                    &mut message,
                    "[DISTRIBUTION PLUGINS]: {}",
                    bundled_plugins.join(", ")
                )
                .unwrap();
            }
            let removed_plugins = crate::distribution::removed_builtin_plugin_names();
            if !removed_plugins.is_empty() {
                writeln!(
                    &mut message,
                    "[REMOVED BUILTIN PLUGINS]: {}",
                    removed_plugins.join(", ")
                )
                .unwrap();
            }
            let bundled_layouts: Vec<&str> = distribution
                .layouts
                .iter()
                .map(|layout| layout.name)
                .collect();
            if !bundled_layouts.is_empty() {
                writeln!(
                    &mut message,
                    "[DISTRIBUTION LAYOUTS]: {}",
                    bundled_layouts.join(", ")
                )
                .unwrap();
            }
        }
        writeln!(
            &mut message,
            "[Upstream base]: {:?}",
            format!("{} @ {}", UPSTREAM_BASE_TAG, UPSTREAM_BASE_COMMIT)
        )
        .unwrap();
        if let Some(config_dir) = config_dir.clone() {
            writeln!(&mut message, "[CONFIG DIR]: \"{}\"", config_dir.display()).unwrap();
        } else {
            message.push_str("[CONFIG DIR]: Not Found\n");
            let mut default_config_dirs = default_config_dirs()
                .iter()
                .filter_map(|p| p.clone())
                .collect::<Vec<PathBuf>>();
            default_config_dirs.dedup();
            message.push_str(
                " On your system zellij looks in the following config directories by default:\n",
            );
            for dir in default_config_dirs {
                writeln!(&mut message, " \"{}\"", dir.display()).unwrap();
            }
        }
        if let Some(config_file) = config_file {
            writeln!(
                &mut message,
                "[LOOKING FOR CONFIG FILE FROM]: \"{}\"",
                config_file.display()
            )
            .unwrap();
            match Config::from_path(&config_file, None) {
                Ok(config) => {
                    message.push_str("[CONFIG FILE]: Well defined.\n");
                    // A key this build does not know is ignored rather than refused, so the config
                    // is well defined and the key still does nothing. This is the only place a
                    // person is told which one - the parse also logs it, and a log is not where
                    // someone looks when a setting appears to have no effect.
                    // Every block that parses its own children keeps its own list, and they are
                    // printed as one run: a person reading this wants the keys this build ignored,
                    // not which block each came from - the warning itself names that.
                    // `config.warnings` holds everything else the parse did not know, each naming
                    // its file and line.
                    let unknown_entries = config
                        .warnings
                        .iter()
                        .chain(
                            config
                                .options
                                .session_service
                                .as_ref()
                                .map(|session_service| session_service.unknown_entries.as_slice())
                                .unwrap_or_default(),
                        )
                        .chain(
                            config
                                .options
                                .resurrect_command_hints
                                .as_ref()
                                .map(|hints| hints.unknown_entries.as_slice())
                                .unwrap_or_default(),
                        );
                    for warning in unknown_entries {
                        writeln!(&mut message, "[CONFIG WARNING]: {}", warning).unwrap();
                    }
                    let table = crate::harness_config::build(
                        crate::agent_detect::BUILTIN_HARNESSES,
                        crate::resurrect_command_hints::BUILTIN_AGENT_RESUMES,
                        config.options.harnesses.as_deref().unwrap_or_default(),
                    );
                    let rows: Vec<String> = crate::harness_config::origins(&table)
                        .into_iter()
                        .map(|(kind, origin)| format!("{} ({})", kind, origin.as_str()))
                        .collect();
                    writeln!(&mut message, "[HARNESSES]: {}", rows.join(", ")).unwrap();
                },
                Err(e) => writeln!(
                    &mut message,
                    "[CONFIG ERROR]: {}. \n By default, zellij loads default configuration",
                    e
                )
                .unwrap(),
            }
        } else {
            message.push_str("[CONFIG FILE]: Not Found\n");
            writeln!(
                &mut message,
                " By default zellij looks for a file called [{}] in the configuration directory",
                CONFIG_NAME
            )
            .unwrap();
        }
        writeln!(&mut message, "[CACHE DIR]: {}", ZELLIJ_CACHE_DIR.display()).unwrap();
        writeln!(&mut message, "[SOCKET DIR]: {}", ZELLIJ_SOCK_DIR.display()).unwrap();
        writeln!(&mut message, "[DATA DIR]: \"{}\"", data_dir.display()).unwrap();
        writeln!(&mut message, "[PLUGIN DIR]: \"{}\"", plugin_dir.display()).unwrap();
        if !crate::distribution::embedded_plugins().is_empty() {
            writeln!(
                &mut message,
                " Builtin, default plugins will not be loaded from disk."
            )
            .unwrap();
            writeln!(
                &mut message,
                " Create a custom layout if you require this behavior."
            )
            .unwrap();
        } else {
            writeln!(
                &mut message,
                " This zellij was built without bundled plugins."
            )
            .unwrap();
            writeln!(
                &mut message,
                " Builtin plugins are loaded from the 'PLUGIN DIR' above, or from '{}'.",
                system_data_dir.join("plugins").display()
            )
            .unwrap();
        }
        let keybinds_dir = config_options
            .keybinds_dir
            .clone()
            .or_else(|| get_keybinds_dir(config_dir.clone()));
        if let Some(keybinds_dir) = keybinds_dir {
            writeln!(
                &mut message,
                "[KEYBINDS DIR]: \"{}\"",
                keybinds_dir.display()
            )
            .unwrap();
        } else {
            message.push_str("[KEYBINDS DIR]: Not Found\n");
        }
        if let Some(layout_dir) = layout_dir {
            writeln!(&mut message, "[LAYOUT DIR]: \"{}\"", layout_dir.display()).unwrap();
        } else {
            message.push_str("[LAYOUT DIR]: Not Found\n");
        }
        writeln!(
            &mut message,
            "[SYSTEM DATA DIR]: \"{}\"",
            system_data_dir.display()
        )
        .unwrap();

        writeln!(&mut message, "[ARROW SEPARATOR]: {}", ARROW_SEPARATOR).unwrap();
        message.push_str(" Is the [ARROW_SEPARATOR] displayed correctly?\n");
        message.push_str(" If not you may want to either start zellij with a compatible mode: 'zellij options --simplified-ui true'\n");
        let mut hyperlink_compat = String::new();
        hyperlink_compat.push_str(hyperlink_start);
        hyperlink_compat.push_str("https://zellij.dev/documentation/compatibility.html#the-status-bar-fonts-dont-render-correctly");
        hyperlink_compat.push_str(hyperlink_mid);
        hyperlink_compat.push_str("https://zellij.dev/documentation/compatibility.html#the-status-bar-fonts-dont-render-correctly");
        hyperlink_compat.push_str(hyperlink_end);
        write!(
            &mut message,
            " Or check the font that is in use:\n {}\n",
            hyperlink_compat
        )
        .unwrap();
        message.push_str("[MOUSE INTERACTION]: \n");
        message.push_str(" Can be temporarily disabled through pressing the [SHIFT] key.\n");
        message.push_str(" If that doesn't fix any issues consider to disable the mouse handling of zellij: 'zellij options --disable-mouse-mode'\n");

        let default_editor = std::env::var("EDITOR")
            .or_else(|_| std::env::var("VISUAL"))
            .unwrap_or_else(|_| String::from("Not set, checked $EDITOR and $VISUAL"));
        writeln!(&mut message, "[DEFAULT EDITOR]: {}", default_editor).unwrap();
        writeln!(&mut message, "[FEATURES]: {:?}", FEATURES).unwrap();
        let mut hyperlink = String::new();
        hyperlink.push_str(hyperlink_start);
        hyperlink.push_str("https://www.zellij.dev/documentation/");
        hyperlink.push_str(hyperlink_mid);
        hyperlink.push_str("zellij.dev/documentation");
        hyperlink.push_str(hyperlink_end);
        writeln!(&mut message, "[DOCUMENTATION]: {}", hyperlink).unwrap();
        //printf '\e]8;;http://example.com\e\\This is a link\e]8;;\e\\\n'

        std::io::stdout().write_all(message.as_bytes())?;

        Ok(())
    }
    fn generate_completion(shell: &str) {
        let shell: Shell = match shell.to_lowercase().parse() {
            Ok(shell) => shell,
            _ => {
                eprintln!("Unsupported shell: {}", shell);
                std::process::exit(1);
            },
        };
        let mut out = std::io::stdout();
        clap_complete::generate(
            shell,
            &mut CliArgs::command_for_distribution(),
            crate::distribution::name(),
            &mut out,
        );
        // add shell dependent extra completion
        match shell {
            Shell::Bash => {
                let _ = out.write_all(BASH_EXTRA_COMPLETION);
            },
            Shell::Elvish => {},
            Shell::Fish => {
                let _ = out.write_all(FISH_EXTRA_COMPLETION);
            },
            Shell::PowerShell => {},
            Shell::Zsh => {
                let _ = out.write_all(ZSH_EXTRA_COMPLETION);
            },
            _ => {},
        };
    }

    fn generate_auto_start(shell: &str) {
        let shell: Shell = match shell.to_lowercase().parse() {
            Ok(shell) => shell,
            _ => {
                eprintln!("Unsupported shell: {}", shell);
                std::process::exit(1);
            },
        };

        let mut out = std::io::stdout();
        match shell {
            Shell::Bash => {
                let _ = out.write_all(BASH_AUTO_START_SCRIPT);
            },
            Shell::Fish => {
                let _ = out.write_all(FISH_AUTO_START_SCRIPT);
            },
            Shell::Zsh => {
                let _ = out.write_all(ZSH_AUTO_START_SCRIPT);
            },
            _ => {},
        }
    }
    /// Write an init-system unit for `zellij session up <session>` to stdout.
    ///
    /// The unit is a scheduler and nothing else - see [`crate::session_service`] for why it carries
    /// no environment of its own.
    fn generate_service(
        init: &str,
        exe: Option<PathBuf>,
        opts: &CliArgs,
        config_options: &Options,
    ) {
        use crate::session_service::{
            configured_pinned_exe, path_dirs, resolve_service_exe, service_unit,
            state_home_for_unit, ServiceExe, ServiceKind,
        };

        let Some(kind) = ServiceKind::from_name(init) else {
            eprintln!("Unsupported init system: {} (try systemd or launchd)", init);
            std::process::exit(1);
        };
        let session = opts
            .session
            .clone()
            .or_else(|| config_options.session_name.clone());
        let Some(session) = session else {
            // --session belongs to zellij itself rather than to `setup`, so it goes before the
            // subcommand; say so, because the other order is the one people try first
            eprintln!(
                "No session to schedule. Name one with:\n    \
                 zellij --session <name> setup --generate-service {}\n\
                 or set `session_name` in the config.",
                init
            );
            std::process::exit(1);
        };
        let current_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("zellij"));
        let pinned = configured_pinned_exe(config_options.session_service.as_ref());
        let exe = resolve_service_exe(exe, pinned, &current_exe, &path_dirs());
        if let ServiceExe::Resolved(path) = &exe {
            // the failure this warns about is silent otherwise: the unit keeps working until the
            // day the package is upgraded and the path it names stops existing
            eprintln!(
                "warning: no `zellij` on PATH resolves to this binary, so the unit will run\n  \
                 {}\nwhich is where this binary actually is. If that is inside a version-specific\n\
                 directory, the unit will break the next time zellij is upgraded. Name a stable\n\
                 path with `--exe <PATH>` if it is.",
                path.display()
            );
        }
        let mut out = std::io::stdout();
        // the same generator `zellij session enable` uses, so what is printed here is what would
        // be installed - including whatever `session_service` in the config adds
        // the state root an already-installed unit records, so what is printed is what `session
        // enable` would install rather than what this shell's environment happens to resolve
        let state_home = state_home_for_unit(kind, &session);
        let unit = service_unit(
            kind,
            exe.path(),
            &session,
            config_options.session_service.as_ref(),
            state_home.as_deref(),
        );
        let _ = out.write_all(unit.as_bytes());
    }

    fn parse_layout_and_override_config(
        cli_config_options: Option<&Options>,
        config: Config,
        cli_args: &CliArgs,
    ) -> Result<(Option<LayoutInfo>, Config), ConfigError> {
        // find the layout folder relative to which we'll look for our layout
        let layout_dir = cli_config_options
            .as_ref()
            .and_then(|cli_options| cli_options.layout_dir.clone())
            .or_else(|| config.options.layout_dir.clone())
            .or_else(|| get_layout_dir(cli_args.config_dir.clone()))
            .or_else(|| get_layout_dir(find_default_config_dir()))
            // Try to get an absolute path, else let the resolution code figure this out.
            .map(|d| d.canonicalize().unwrap_or(d));
        // the chosen layout can either be a path relative to the layout_dir or a name of one
        // of our assets, this distinction is made when parsing the layout - TODO: ideally, this
        // logic should not be split up and all the decisions should happen here
        let (layout_info, chosen_layout) = if let Some(ref layout_string) = cli_args.layout_string {
            (Some(LayoutInfo::Stringified(layout_string.clone())), None)
        } else if let Some(chosen_layout) = cli_args.layout.clone() {
            let layout_info = LayoutInfo::from_cli(
                &layout_dir,
                &Some(chosen_layout.clone()),
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            );
            (layout_info, Some(chosen_layout))
        } else {
            let chosen_layout = cli_config_options
                .as_ref()
                .and_then(|cli_options| cli_options.default_layout.clone())
                .or_else(|| config.options.default_layout.clone());
            let layout_info = LayoutInfo::from_config(&layout_dir, &chosen_layout);
            (layout_info, chosen_layout)
        };
        match layout_info {
            Some(LayoutInfo::Url(ref layout_url)) => {
                Layout::from_url(layout_url, config).map(|(_layout, config)| (layout_info, config))
            },
            Some(LayoutInfo::Stringified(ref raw_layout)) => {
                Layout::from_stringified_layout(raw_layout, config)
                    .map(|(_layout, config)| (layout_info, config))
            },
            _ => Layout::from_path_or_default(chosen_layout.as_ref(), layout_dir.clone(), config)
                .map(|(_layout, config)| (layout_info, config)),
        }
    }
    fn handle_setup_commands(cli_args: &CliArgs) {
        if let Some(Command::Setup(ref setup)) = &cli_args.command {
            // the map says where each harness row came from, so it reads the config; a config
            // that does not parse leaves the built-in rows, and says so
            if setup.harness_map {
                match Config::try_from(cli_args) {
                    Ok(config) => {
                        if let Some(rows) = config.options.harnesses.as_deref() {
                            crate::harness_config::install(rows);
                        }
                    },
                    Err(e) => eprintln!(
                        "the config did not parse, so the harness table is the built-in one: {}",
                        e
                    ),
                }
            }
            setup.from_cli().map_or_else(
                |e| {
                    eprintln!("{:?}", e);
                    process::exit(1);
                },
                |_| {},
            );
        };
    }
}

fn merge_attach_command_options(
    cli_config_options: Option<Options>,
    cli_args: &CliArgs,
) -> Option<Options> {
    let attach_options = match cli_args.command.clone() {
        Some(Command::Sessions(Sessions::Attach { args, .. })) => args.options,
        Some(Command::Terminal(terminal_args)) => terminal_args.attach.options,
        _ => None,
    };
    match attach_options.as_deref() {
        Some(SessionCommand::Options(options)) => match cli_config_options {
            Some(cli_config_options) => {
                Some(cli_config_options.merge_from_cli(options.to_owned().into()))
            },
            None => Some(options.to_owned().into()),
        },
        _ => cli_config_options,
    }
}

#[cfg(test)]
mod setup_test {
    use super::{insert_version_keys, Setup};
    use crate::cli::{CliArgs, Command};
    use crate::data::LayoutInfo;
    use crate::input::options::Options;
    use insta::assert_snapshot;
    use std::path::PathBuf;

    #[test]
    fn default_config_with_no_cli_arguments() {
        let cli_args = CliArgs::default();
        let (config, layout_info, options, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        assert_snapshot!(format!("{:#?}", config));
        assert_snapshot!(format!("{:#?}", layout_info));
        assert_snapshot!(format!("{:#?}", options));
    }
    #[test]
    fn cli_arguments_override_config_options() {
        let mut cli_args = CliArgs::default();
        cli_args.command = Some(Command::Options(Options {
            simplified_ui: Some(true),
            ..Default::default()
        }));
        let (_config, _layout_info, options, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        assert_snapshot!(format!("{:#?}", options));
    }
    #[test]
    fn layout_options_override_config_options() {
        let mut cli_args = CliArgs::default();
        cli_args.layout = Some(PathBuf::from(format!(
            "{}/src/test-fixtures/layout-with-options.kdl",
            env!("CARGO_MANIFEST_DIR")
        )));
        let (_config, layout_info, options, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        assert_snapshot!(format!("{:#?}", options));
        let Some(LayoutInfo::File(layout_path, _)) = layout_info else {
            panic!("layout info doesn't have expected format");
        };
        assert_eq!(
            layout_path,
            format!(
                "{}/src/test-fixtures/layout-with-options.kdl",
                env!("CARGO_MANIFEST_DIR")
            )
        );
    }
    #[test]
    fn cli_arguments_override_layout_options() {
        let mut cli_args = CliArgs::default();
        cli_args.layout = Some(PathBuf::from(format!(
            "{}/src/test-fixtures/layout-with-options.kdl",
            env!("CARGO_MANIFEST_DIR")
        )));
        cli_args.command = Some(Command::Options(Options {
            pane_frames: Some(true),
            ..Default::default()
        }));
        let (_config, layout_info, options, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        assert_snapshot!(format!("{:#?}", options));
        let Some(LayoutInfo::File(layout_path, _)) = layout_info else {
            panic!("layout info doesn't have expected format");
        };
        assert_eq!(
            layout_path,
            format!(
                "{}/src/test-fixtures/layout-with-options.kdl",
                env!("CARGO_MANIFEST_DIR")
            )
        );
    }
    #[test]
    fn layout_env_vars_override_config_env_vars() {
        let mut cli_args = CliArgs::default();
        cli_args.config = Some(PathBuf::from(format!(
            "{}/src/test-fixtures/config-with-env-vars.kdl",
            env!("CARGO_MANIFEST_DIR")
        )));
        cli_args.layout = Some(PathBuf::from(format!(
            "{}/src/test-fixtures/layout-with-env-vars.kdl",
            env!("CARGO_MANIFEST_DIR")
        )));
        let (config, _layout_info, _options, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        assert_snapshot!(format!("{:#?}", config));
    }
    #[test]
    fn layout_ui_config_overrides_config_ui_config() {
        let mut cli_args = CliArgs::default();
        cli_args.config = Some(PathBuf::from(format!(
            "{}/src/test-fixtures/config-with-ui-config.kdl",
            env!("CARGO_MANIFEST_DIR")
        )));
        cli_args.layout = Some(PathBuf::from(format!(
            "{}/src/test-fixtures/layout-with-ui-config.kdl",
            env!("CARGO_MANIFEST_DIR")
        )));
        let (config, _layout_info, _options, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        assert_snapshot!(format!("{:#?}", config));
    }
    #[test]
    fn layout_themes_override_config_themes() {
        let mut cli_args = CliArgs::default();
        cli_args.config = Some(PathBuf::from(format!(
            "{}/src/test-fixtures/config-with-themes-config.kdl",
            env!("CARGO_MANIFEST_DIR")
        )));
        cli_args.layout = Some(PathBuf::from(format!(
            "{}/src/test-fixtures/layout-with-themes-config.kdl",
            env!("CARGO_MANIFEST_DIR")
        )));
        let (config, _layout_info, _options, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        assert_snapshot!(format!("{:#?}", config));
    }
    #[test]
    fn layout_keybinds_override_config_keybinds() {
        let mut cli_args = CliArgs::default();
        cli_args.config = Some(PathBuf::from(format!(
            "{}/src/test-fixtures/config-with-keybindings-config.kdl",
            env!("CARGO_MANIFEST_DIR")
        )));
        cli_args.layout = Some(PathBuf::from(format!(
            "{}/src/test-fixtures/layout-with-keybindings-config.kdl",
            env!("CARGO_MANIFEST_DIR")
        )));
        let (config, _layout_info, _options, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        assert_snapshot!(format!("{:#?}", config));
    }
    #[test]
    fn cli_config_dir_overrides_defaults() {
        let config_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("test-fixtures")
            .join("config-dirs")
            .join("layout-upside-down");
        let cli_args = CliArgs {
            config_dir: Some(config_dir.clone()),
            ..Default::default()
        };
        let (_, layout_info, _, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        let Some(LayoutInfo::File(layout_path, _)) = layout_info else {
            panic!("layout info has unexpected format");
        };
        let expected = config_dir
            .join("layouts")
            .join("upside-down.kdl")
            .canonicalize()
            .unwrap();
        assert_eq!(layout_path, expected.display().to_string());
    }
    #[test]
    fn cli_config_dir_finds_custom_default() {
        let config_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("test-fixtures")
            .join("config-dirs")
            .join("custom-default-layout");
        let cli_args = CliArgs {
            config_dir: Some(config_dir.clone()),
            ..Default::default()
        };
        let (_, layout_info, _, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        let Some(LayoutInfo::File(layout_path, _)) = layout_info else {
            panic!("layout info has unexpected format");
        };
        let expected = config_dir
            .join("layouts")
            .join("default.kdl")
            .canonicalize()
            .unwrap();
        assert_eq!(layout_path, expected.display().to_string());
    }

    #[test]
    fn cli_with_relative_layout_and_extension() {
        // NOTE: We assume to be in `zellij-utils` root directory. If this doesn't hold, path
        // resolution cannot work (as it actually reads path to ensure they exist).
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(cwd, PathBuf::from(env!("CARGO_MANIFEST_DIR")));

        let cli_args = CliArgs {
            layout: Some(PathBuf::from("assets/layouts/compact.kdl")),
            ..Default::default()
        };
        let (_, layout_info, _, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        let Some(LayoutInfo::File(layout_path, _)) = layout_info else {
            panic!("layout info has unexpected format: {:?}", &layout_info);
        };
        let expected = cwd.join("assets/layouts/compact.kdl");
        assert_eq!(layout_path, expected.display().to_string());
    }

    #[test]
    fn cli_with_relative_layout_and_separator() {
        // NOTE: We assume to be in `zellij-utils` root directory. If this doesn't hold, path
        // resolution cannot work (as it actually reads path to ensure they exist).
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(cwd, PathBuf::from(env!("CARGO_MANIFEST_DIR")));

        let cli_args = CliArgs {
            layout: Some(PathBuf::from("assets/layouts/compact")),
            ..Default::default()
        };
        let (_, layout_info, _, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        let Some(LayoutInfo::File(layout_path, _)) = layout_info else {
            panic!("layout info has unexpected format");
        };
        let expected = cwd.join("assets/layouts/compact");
        assert_eq!(layout_path, expected.display().to_string());
    }

    #[test]
    fn layout_string_cli_argument() {
        let layout_kdl = "layout {\n    pane\n    pane\n}\n".to_string();
        let cli_args = CliArgs {
            layout_string: Some(layout_kdl.clone()),
            ..Default::default()
        };
        let (_, layout_info, _, _, _) = Setup::from_cli_args(&cli_args).unwrap();
        let Some(LayoutInfo::Stringified(content)) = layout_info else {
            panic!(
                "layout info should be Stringified variant, got: {:#?}",
                layout_info
            );
        };
        assert_eq!(content, layout_kdl);
    }

    #[test]
    fn capabilities_json_is_json_and_carries_the_version_pair() {
        let cli_args = CliArgs::default();
        let options = Options::default();
        let document = Setup::capabilities_document(&cli_args, &options);
        // round-trip through a string, so this tests what a consumer would pipe into `jq` rather
        // than the value it was built from
        let rendered = serde_json::to_string(&document).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&rendered).unwrap();

        assert_eq!(
            parsed["scope"].as_str(),
            Some("binary"),
            "the document says what it describes: this binary, not a running server"
        );
        assert_eq!(
            parsed["version"].as_str(),
            Some(crate::consts::VERSION),
            "the whole version string is reported"
        );
        assert!(
            parsed["base_version"].as_str().is_some(),
            "the upstream base version is reported on its own"
        );
        assert!(
            crate::consts::VERSION.starts_with(parsed["base_version"].as_str().unwrap()),
            "the base version is the front of the version string"
        );
        if crate::consts::VERSION.contains("-nkmk.") {
            assert_eq!(parsed["fork"].as_str(), Some("nkmk"));
            assert!(
                parsed["fork_counter"].as_u64().is_some(),
                "a fork build reports its counter as a number, so it can be compared within one \
                 base version"
            );
        }

        let capabilities = parsed["capabilities"].as_array().unwrap();
        assert!(
            capabilities
                .iter()
                .any(|c| c.as_str() == Some("capabilities-json")),
            "the capability list names itself"
        );
        assert!(
            capabilities.iter().any(|c| c.as_str() == Some("pane-uuid")),
            "a known fork capability is listed"
        );
        assert!(
            parsed["directories"]["socket_dir"].as_str().is_some(),
            "the directories a consumer needs are machine-readable too"
        );
    }

    #[test]
    fn an_upstream_build_omits_the_fork_keys_rather_than_nulling_them() {
        // this binary is always a fork build, so exercise the writer directly
        let mut document = serde_json::Map::new();
        insert_version_keys(
            &mut document,
            &crate::capabilities::VersionInfo::from_version_string("0.45.0"),
        );
        assert_eq!(
            document.get("base_version").and_then(|v| v.as_str()),
            Some("0.45.0")
        );
        assert!(!document.contains_key("fork"), "document: {:?}", document);
        assert!(
            !document.contains_key("fork_counter"),
            "document: {:?}",
            document
        );

        let mut document = serde_json::Map::new();
        insert_version_keys(
            &mut document,
            &crate::capabilities::VersionInfo::from_version_string("0.45.0-nkmk.4"),
        );
        assert_eq!(document.get("fork").and_then(|v| v.as_str()), Some("nkmk"));
        assert_eq!(
            document.get("fork_counter").and_then(|v| v.as_u64()),
            Some(4)
        );
    }
}
