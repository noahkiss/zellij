use dialoguer::Confirm;
use std::net::IpAddr;
use std::{path::PathBuf, process, time::Duration};

#[cfg(feature = "web_server_capability")]
use isahc::{config::RedirectPolicy, prelude::*, HttpClient, Request};

use zellij_client::session_resolution::{self, Resolved};
use zellij_client::{
    os_input_output::get_client_os_input, start_client as start_client_impl, ClientInfo,
};

use zellij_utils::sessions::{
    assert_dead_session, assert_session, assert_session_ne, delete_session as delete_session_impl,
    generate_unique_session_name, get_active_session, get_resurrectable_sessions, get_sessions,
    kill_session as kill_session_impl, this_panes_session, ActiveSession, KillWait, PaneSession,
};

use zellij_utils::session_snapshot::{
    archive_session_info, list_snapshots, prune_all, remove_snapshot, resolve_snapshot,
    ArchiveOutcome, Snapshot, SnapshotReason, SnapshotSettings,
};

#[cfg(feature = "web_server_capability")]
use zellij_client::web_client::start_web_client as start_web_client_impl;

#[cfg(feature = "web_server_capability")]
use zellij_utils::web_server_commands::shutdown_all_webserver_instances;

#[cfg(feature = "web_server_capability")]
use zellij_utils::web_authentication_tokens::{
    create_token, list_tokens, revoke_all_tokens, revoke_token,
};

use miette::{Report, Result};
use zellij_server::{os_input_output::get_server_os_input, start_server as start_server_impl};
use zellij_utils::{
    cli::{destroys, AttachArgs, CliArgs, Command, Sessions, SnapshotCli},
    data::{ConnectToSession, PaneId, PaneTarget},
    envs,
    input::{
        actions::{initial_panes_from_cli, Action},
        config::{Config, ConfigError},
        options::Options,
    },
    setup::Setup,
};

pub(crate) use zellij_utils::sessions::list_sessions;

/// Asks before something that cannot be undone, or refuses when nothing can answer.
///
/// One implementation for every such verb, so the wording and the behaviour on a pipe are the same
/// wherever you meet them. `what` completes the sentence "`<verb>` <what>, and cannot be undone".
///
/// A refusal and a declined prompt both exit 2: each is a well-formed request that changed
/// nothing, which is what a 2 means - the same code the targetless guard and a miss use.
pub(crate) fn confirm_or_exit(verb: &str, what: &str, yes: bool) {
    use std::io::IsTerminal;
    match zellij_utils::cli::confirmation_for(verb, what, yes, std::io::stdin().is_terminal()) {
        zellij_utils::cli::Confirmation::Proceed => {},
        zellij_utils::cli::Confirmation::Refuse(message) => {
            eprintln!("{}", message);
            process::exit(2);
        },
        zellij_utils::cli::Confirmation::Ask(prompt) => {
            // a prompt that cannot be read is a no, not a panic: the default is no either way
            let answered_yes = Confirm::new()
                .with_prompt(prompt)
                .default(false)
                .interact()
                .unwrap_or(false);
            if !answered_yes {
                eprintln!("Abort.");
                process::exit(2);
            }
        },
    }
}

pub(crate) fn kill_all_sessions(yes: bool, wait: KillWait) {
    match get_sessions() {
        Ok(sessions) if sessions.is_empty() => {
            eprintln!("No active zellij sessions found.");
            process::exit(1);
        },
        Ok(sessions) => {
            confirm_or_exit("kill-all-sessions", destroys::KILL_ALL_SESSIONS, yes);
            // every session is attempted before the exit code is decided: a wedged server should
            // not stop the rest of them from being killed
            let mut all_gone = true;
            for session in &sessions {
                all_gone &= kill_session_impl(&session.0, wait);
            }
            process::exit(if all_gone { 0 } else { 1 });
        },
        Err(e) => {
            eprintln!("Error occurred: {:?}", e);
            process::exit(1);
        },
    }
}

pub(crate) fn snapshot_settings(opts: &CliArgs) -> SnapshotSettings {
    SnapshotSettings::from_options(get_config_options_from_cli_args(opts).ok().as_ref())
}

fn resolve_snapshot_or_exit(
    settings: &SnapshotSettings,
    id: &str,
    session_name: Option<&str>,
) -> Snapshot {
    match resolve_snapshot(settings, id, session_name) {
        Ok(snapshot) => snapshot,
        Err(e) => {
            eprintln!("{}", e);
            process::exit(2);
        },
    }
}

pub(crate) fn snapshot_command(snapshot_cli: SnapshotCli, opts: CliArgs) {
    let settings = snapshot_settings(&opts);
    match snapshot_cli {
        SnapshotCli::List { session, json } => {
            list_snapshots_command(&settings, session.as_deref(), json);
        },
        SnapshotCli::Show { id } => {
            let snapshot = resolve_snapshot_or_exit(&settings, &id, None);
            match std::fs::read_to_string(snapshot.layout_file()) {
                Ok(raw) => print!("{}", raw),
                Err(e) => {
                    eprintln!("Failed to read {}: {}", snapshot.layout_file().display(), e);
                    process::exit(2);
                },
            }
        },
        SnapshotCli::Restore { id, session } => {
            let snapshot = resolve_snapshot_or_exit(&settings, &id, None);
            let target_session_name = session.unwrap_or_else(|| snapshot.session_name.clone());
            // a restore is an attach that takes its layout from the archive, so it goes through the
            // same path rather than a parallel one
            let mut opts = opts;
            opts.session = None;
            opts.command = Some(Command::Sessions(Sessions::Attach {
                args: AttachArgs {
                    session_name: Some(target_session_name),
                    create: true,
                    no_resurrect: false,
                    restore: Some(snapshot.id),
                    ..AttachArgs::default()
                },
                create_background: false,
            }));
            start_client(opts);
        },
        SnapshotCli::Rm { id, yes } => {
            let snapshot = resolve_snapshot_or_exit(&settings, &id, None);
            confirm_or_exit("snapshot rm", destroys::SNAPSHOT_RM, yes);
            match remove_snapshot(&snapshot) {
                Ok(()) => println!("Deleted snapshot {}", snapshot.id),
                Err(e) => {
                    eprintln!("Failed to delete snapshot {}: {}", snapshot.id, e);
                    process::exit(2);
                },
            }
        },
        SnapshotCli::Prune { keep, yes } => {
            let keep = keep.unwrap_or(settings.limit);
            confirm_or_exit("snapshot prune", destroys::SNAPSHOT_PRUNE, yes);
            let removed = prune_all(&settings, keep);
            println!(
                "Pruned {} snapshot(s), keeping {} per session.",
                removed.len(),
                keep
            );
        },
    }
    process::exit(0);
}

fn list_snapshots_command(settings: &SnapshotSettings, session: Option<&str>, json: bool) {
    let snapshots = list_snapshots(settings, session);
    if json {
        let entries: Vec<String> = snapshots
            .iter()
            .map(|snapshot| {
                // trial-parse rather than trust: a layout a newer binary rejects is still a text
                // file a human can repair, and finding that out at list time beats finding it out
                // at restore time
                let layout_error = snapshot.layout().err();
                format!(
                    r#"{{"id":{:?},"session_name":{:?},"saved_at":{},"zellij_version":{:?},"contract_version":{},"reason":{:?},"tabs":{},"panes":{},"path":{:?},"layout_error":{}}}"#,
                    snapshot.id,
                    snapshot.session_name,
                    snapshot.meta.saved_at,
                    snapshot.meta.zellij_version,
                    snapshot.meta.contract_version,
                    snapshot.meta.reason.as_str(),
                    snapshot.meta.tabs,
                    snapshot.meta.panes,
                    snapshot.path.display().to_string(),
                    match layout_error {
                        Some(e) => format!("{:?}", e),
                        None => "null".to_owned(),
                    }
                )
            })
            .collect();
        println!("[{}]", entries.join(","));
        return;
    }
    if snapshots.is_empty() {
        eprintln!("No snapshots in {}.", settings.dir.display());
        return;
    }
    println!(
        "{:<24}  {:<20}  {:<14}  {:<9}  {:>4}  {:>5}",
        "ID", "SESSION", "SAVED", "REASON", "TABS", "PANES"
    );
    for snapshot in snapshots {
        let unparseable = if snapshot.layout().is_err() {
            "  (layout does not parse)"
        } else {
            ""
        };
        println!(
            "{:<24}  {:<20}  {:<14}  {:<9}  {:>4}  {:>5}{}",
            snapshot.id,
            snapshot.session_name,
            snapshot.saved_at_description(),
            snapshot.meta.reason.as_str(),
            snapshot.meta.tabs,
            snapshot.meta.panes,
            unparseable
        );
    }
}

pub(crate) fn delete_all_sessions(yes: bool, force: bool, wait: KillWait, opts: &CliArgs) {
    use std::collections::{BTreeMap, BTreeSet};
    use zellij_server::background_jobs::scan_session_list_default_dirs;

    let active_sessions: Vec<String> = get_sessions()
        .unwrap_or_default()
        .iter()
        .map(|s| s.0.clone())
        .collect();
    let (_live_sessions, resurrectable_map) =
        scan_session_list_default_dirs(&String::new(), &[], &BTreeMap::new());
    let mut sessions_to_delete: BTreeSet<String> = resurrectable_map.into_keys().collect();
    for (name, _elapsed) in get_resurrectable_sessions() {
        sessions_to_delete.insert(name);
    }
    // a live session only becomes resurrectable once it has serialized itself, so scanning for
    // resurrectable folders does not find a young one. `--force` is what makes live sessions
    // targets, so take them from the session list directly rather than hoping they show up there.
    let live_sessions_kept: Vec<String> = if force {
        sessions_to_delete.extend(active_sessions.iter().cloned());
        Vec::new()
    } else {
        sessions_to_delete.retain(|name| !active_sessions.contains(name));
        active_sessions.clone()
    };
    confirm_or_exit("delete-all-sessions", destroys::DELETE_ALL_SESSIONS, yes);
    // every session is attempted before the exit code is decided: one wedged server should not
    // stop the rest of them from being deleted
    let mut all_gone = true;
    for session in &sessions_to_delete {
        all_gone &= delete_session_impl(session, force, &snapshot_settings(opts), wait);
    }
    for session in &live_sessions_kept {
        eprintln!(
            "Session: {:?} is still running and was not deleted. Use --force to kill it first.",
            session
        );
    }
    process::exit(if all_gone && live_sessions_kept.is_empty() {
        0
    } else {
        1
    });
}

pub(crate) fn kill_session(target_session: &Option<String>, wait: KillWait, yes: bool) {
    match target_session {
        Some(target_session) => {
            assert_session(target_session);
            confirm_or_exit("kill-session", destroys::KILL_SESSION, yes);
            let gone = kill_session_impl(target_session, wait);
            process::exit(if gone { 0 } else { 1 });
        },
        None => {
            println!("Please specify the session name to kill.");
            process::exit(1);
        },
    }
}

pub(crate) fn delete_session(
    target_session: &Option<String>,
    force: bool,
    wait: KillWait,
    opts: &CliArgs,
    yes: bool,
) {
    match target_session {
        Some(target_session) => {
            assert_dead_session(target_session, force);
            confirm_or_exit("delete-session", destroys::DELETE_SESSION, yes);
            let gone = delete_session_impl(target_session, force, &snapshot_settings(opts), wait);
            process::exit(if gone { 0 } else { 1 });
        },
        None => {
            println!("Please specify the session name to delete.");
            process::exit(1);
        },
    }
}

fn get_os_input<OsInputOutput>(
    fn_get_os_input: fn() -> Result<OsInputOutput, std::io::Error>,
) -> OsInputOutput {
    match fn_get_os_input() {
        Ok(os_input) => os_input,
        Err(e) => {
            eprintln!("failed to open terminal:\n{}", e);
            process::exit(1);
        },
    }
}

pub(crate) fn start_server(path: PathBuf, debug: bool) {
    // Set instance-wide debug mode
    zellij_utils::consts::DEBUG_MODE.set(debug).unwrap();
    register_app_starter();
    let os_input = get_os_input(get_server_os_input);
    start_server_impl(Box::new(os_input), path);
}

#[cfg(feature = "terminal")]
fn register_app_starter() {
    if zellij_terminal::OPENS_WINDOWS {
        zellij_server::set_app_starter(Box::new(start_terminal_app));
    }
}

#[cfg(not(feature = "terminal"))]
fn register_app_starter() {}

#[cfg(feature = "terminal")]
fn start_terminal_app(
    request: &zellij_utils::app_control::OpenWindowRequest,
) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let program = std::env::current_exe()
        .map_err(|e| format!("Zellij could not find its own program file: {}", e))?;
    let mut command = Command::new(program);
    command.arg("terminal");
    if let Some(session) = &request.session {
        command.arg(session);
        if request.create {
            command.arg("--create");
        }
    }
    if let Some(cwd) = &request.cwd {
        command.arg("--working-directory").arg(cwd);
    }
    command
        .env_remove(zellij_utils::envs::ZELLIJ_ENV_KEY)
        .env_remove(zellij_utils::envs::SESSION_NAME_ENV_KEY)
        .env_remove(zellij_utils::envs::SESSION_ID_ENV_KEY)
        .env_remove("ZELLIJ_PANE_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|e| format!("The desktop app could not be started: {}", e))?;
    let _ = std::thread::Builder::new()
        .name("desktop_app_child".to_owned())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

#[cfg(feature = "terminal")]
pub(crate) fn start_terminal(args: zellij_utils::cli::TerminalArgs, opts: CliArgs) {
    if let Err(e) = zellij_terminal::run(args, opts) {
        eprintln!("{:?}", e);
        process::exit(1);
    }
}

#[cfg(not(feature = "terminal"))]
pub(crate) fn start_terminal(_args: zellij_utils::cli::TerminalArgs, _opts: CliArgs) {
    eprintln!("This Zellij was built without the window feature.");
    process::exit(1);
}

pub(crate) fn run_setup_actions(setup: &zellij_utils::setup::Setup, opts: &CliArgs) {
    use zellij_utils::desktop_integration::{plan_setup, platform};
    let mut failed = false;
    if let Some(preset) = &setup.keybinding_preset {
        match set_keybinding_preset(opts, preset) {
            Ok(message) => println!("✓ {}", message),
            Err(e) => {
                eprintln!("✗ {}", e);
                failed = true;
            },
        }
    }
    let actions = setup.desktop_actions();
    if actions != zellij_utils::desktop_integration::SetupActions::default() {
        let plan = plan_setup(&platform::status(), actions);
        for note in &plan.notes {
            println!("- {}", note);
        }
        for refused in &plan.refused {
            eprintln!("✗ {}", refused);
            failed = true;
        }
        if !plan.install.is_empty() || !plan.remove.is_empty() {
            for outcome in platform::apply(&plan.install, &plan.remove, setup.replace_existing) {
                let verb = if outcome.install { "" } else { "Removed: " };
                let mark = if outcome.succeeded { "✓" } else { "✗" };
                let line = format!("{} {}{}", mark, verb, outcome.item.label());
                if outcome.succeeded {
                    println!("{}", line);
                } else {
                    eprintln!("{}", line);
                    failed = true;
                }
                for message_line in outcome.message.lines() {
                    if outcome.succeeded {
                        println!("  {}", message_line);
                    } else {
                        eprintln!("  {}", message_line);
                    }
                }
                if !outcome.succeeded && outcome.message.contains("Confirm to replace it.") {
                    eprintln!("  Run again with --replace-existing to replace it.");
                }
            }
        }
        #[cfg(windows)]
        if actions.uninstall_desktop_entry {
            for line in platform::forget_app() {
                println!("  {}", line);
            }
        }
    }
    if failed {
        process::exit(1);
    }
}

fn set_keybinding_preset(opts: &CliArgs, preset: &str) -> Result<String, String> {
    let config_file = Config::config_file_path(opts)
        .ok_or_else(|| "There is no config folder to save the keybinding preset in".to_owned())?;
    let keybinds_dir = config_file.parent().map(|dir| dir.join("keybinds"));
    zellij_utils::input::keybind_presets::find_keybind_preset(
        preset,
        keybinds_dir.as_deref(),
        config_file.parent(),
    )?;
    if !config_file.exists() {
        let defaults = Config::try_from(opts).map_err(|e| e.to_string())?;
        Config::write_config_to_disk_if_it_does_not_exist(
            defaults.to_string(true),
            &Some(config_file.clone()),
        );
    }
    zellij_utils::input::config_file_edit::set_keybinding_preset_in(&config_file, preset)?;
    Ok(format!(
        "Keybinding preset \"{}\" saved to {}",
        preset,
        config_file.display()
    ))
}

#[cfg(feature = "web_server_capability")]
pub(crate) fn start_web_server(
    opts: CliArgs,
    run_daemonized: bool,
    ip: Option<IpAddr>,
    port: Option<u16>,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
    startup_timeout: Option<u64>,
) {
    // TODO: move this outside of this function
    let (config, _layout, config_options, _config_without_layout, _config_options_without_layout) =
        match Setup::from_cli_args(&opts) {
            Ok(results) => results,
            Err(e) => {
                if let ConfigError::KdlError(error) = e {
                    let report: Report = error.into();
                    eprintln!("{:?}", report);
                } else {
                    eprintln!("{}", e);
                }
                process::exit(1);
            },
        };
    start_web_client_impl(
        config,
        config_options,
        opts.config,
        run_daemonized,
        ip,
        port,
        cert,
        key,
        startup_timeout,
    );
}

#[cfg(not(feature = "web_server_capability"))]
pub(crate) fn start_web_server(
    _opts: CliArgs,
    _run_daemonized: bool,
    _ip: Option<IpAddr>,
    _port: Option<u16>,
    _cert: Option<PathBuf>,
    _key: Option<PathBuf>,
    _startup_timeout: Option<u64>,
) {
    log::error!(
        "This version of Zellij was compiled without web server support, cannot run web server!"
    );
    eprintln!(
        "This version of Zellij was compiled without web server support, cannot run web server!"
    );
    std::process::exit(2);
}

#[cfg(feature = "web_server_capability")]
pub(crate) fn stop_web_server() -> Result<(), String> {
    shutdown_all_webserver_instances().map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(not(feature = "web_server_capability"))]
pub(crate) fn stop_web_server() -> Result<(), String> {
    log::error!(
        "This version of Zellij was compiled without web server support, cannot stop web server!"
    );
    eprintln!(
        "This version of Zellij was compiled without web server support, cannot stop web server!"
    );
    std::process::exit(2);
}

#[cfg(feature = "web_server_capability")]
pub(crate) fn create_auth_token(name: Option<String>, read_only: bool) -> Result<String, String> {
    // returns the token and it's name
    create_token(name, read_only)
        .map(|(token, token_name)| {
            let access_type = if read_only { " (read-only)" } else { "" };
            format!("{}: {}{}", token_name, token, access_type)
        })
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web_server_capability"))]
pub(crate) fn create_auth_token(_name: Option<String>, _read_only: bool) -> Result<String, String> {
    log::error!(
        "This version of Zellij was compiled without web server support, cannot create auth token!"
    );
    eprintln!(
        "This version of Zellij was compiled without web server support, cannot create auth token!"
    );
    std::process::exit(2);
}

#[cfg(feature = "web_server_capability")]
pub(crate) fn revoke_auth_token(token_name: &str) -> Result<bool, String> {
    revoke_token(token_name).map_err(|e| e.to_string())
}

#[cfg(not(feature = "web_server_capability"))]
pub(crate) fn revoke_auth_token(_token_name: &str) -> Result<bool, String> {
    log::error!(
        "This version of Zellij was compiled without web server support, cannot revoke auth token!"
    );
    eprintln!(
        "This version of Zellij was compiled without web server support, cannot revoke auth token!"
    );
    std::process::exit(2);
}

#[cfg(feature = "web_server_capability")]
pub(crate) fn revoke_all_auth_tokens() -> Result<usize, String> {
    // returns the revoked count
    revoke_all_tokens().map_err(|e| e.to_string())
}

#[cfg(not(feature = "web_server_capability"))]
pub(crate) fn revoke_all_auth_tokens() -> Result<usize, String> {
    log::error!(
        "This version of Zellij was compiled without web server support, cannot revoke all tokens!"
    );
    eprintln!(
        "This version of Zellij was compiled without web server support, cannot revoke all tokens!"
    );
    std::process::exit(2);
}

#[cfg(feature = "web_server_capability")]
pub(crate) fn list_auth_tokens() -> Result<Vec<String>, String> {
    // returns the token list line by line
    list_tokens()
        .map(|tokens| {
            let mut res = vec![];
            for t in tokens {
                let access_type = if t.read_only { " [READ-ONLY]" } else { "" };
                res.push(format!(
                    "{}: created at {}{}",
                    t.name, t.created_at, access_type
                ))
            }
            res
        })
        .map_err(|e| e.to_string())
}

#[cfg(not(feature = "web_server_capability"))]
pub(crate) fn list_auth_tokens() -> Result<Vec<String>, String> {
    log::error!(
        "This version of Zellij was compiled without web server support, cannot list tokens!"
    );
    eprintln!(
        "This version of Zellij was compiled without web server support, cannot list tokens!"
    );
    std::process::exit(2);
}

/// Default timeout for web server status check (in seconds)
#[cfg(feature = "web_server_capability")]
pub const DEFAULT_WEB_SERVER_STATUS_TIMEOUT_SECS: u64 = 30;

#[cfg(feature = "web_server_capability")]
pub(crate) fn web_server_status(
    web_server_base_url: &str,
    timeout_secs: Option<u64>,
) -> Result<String, String> {
    let timeout =
        Duration::from_secs(timeout_secs.unwrap_or(DEFAULT_WEB_SERVER_STATUS_TIMEOUT_SECS));
    let http_client = HttpClient::builder()
        .timeout(timeout)
        .redirect_policy(RedirectPolicy::Follow)
        .build()
        .map_err(|e| e.to_string())?;
    let request = Request::get(format!("{}/info/version", web_server_base_url,));
    let req = request.body(()).map_err(|e| e.to_string())?;
    let mut res = http_client.send(req).map_err(|e| e.to_string())?;
    let status_code = res.status();
    if status_code == 200 {
        let body = res.bytes().map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&body).to_string())
    } else {
        Err(format!(
            "Failed to stop web server, got status code: {}",
            status_code
        ))
    }
}

#[cfg(not(feature = "web_server_capability"))]
pub(crate) fn web_server_status(
    _web_server_base_url: &str,
    _timeout_secs: Option<u64>,
) -> Result<String, String> {
    log::error!(
        "This version of Zellij was compiled without web server support, cannot get web server status!"
    );
    eprintln!(
        "This version of Zellij was compiled without web server support, cannot get web server status!"
    );
    std::process::exit(2);
}

pub(crate) fn toggle_tray_icon_at(socket: &std::path::Path) -> Result<(), String> {
    match zellij_utils::app_control::send_app_request_to(
        socket,
        &zellij_utils::app_control::AppRequest::ToggleTrayIcon,
    ) {
        Ok(zellij_utils::app_control::AppReply::Refused(reason)) => Err(reason),
        Ok(_) => Ok(()),
        Err(_) => Err("The Zellij desktop app is not running.".to_owned()),
    }
}

/// A session nothing answers to, said the way every other miss is said.
///
/// The sentence and the names of the sessions that DO exist go to stderr, and the exit is 2. Both
/// halves matter and neither was true before: these paths called `list_sessions`, which prints the
/// `ls` table to **stdout** and ends in `process::exit(0)` - so the `exit(1)` written after it was
/// unreachable, and `zellij -s no-such-session action list-panes --json` answered a caller parsing
/// stdout with a session table and a success. A miss changed nothing the caller can address, which
/// is exit 2; see the CLI output convention in FORK.md.
///
/// This never returns.
fn no_session_answers_to(sentence: String) -> ! {
    eprintln!("{}", sentence);
    for (name, _) in get_sessions().unwrap_or_default() {
        eprintln!("{}", name);
    }
    // fork addition: and why there may be none here, when this shell resolved the wrong place
    if let Some(note) = zellij_utils::sessions::socket_dir_misresolved() {
        eprintln!("{}", note);
    }
    process::exit(2);
}

/// Client entrypoint for all [`zellij_utils::cli::CliAction`]
///
/// Checks session to send the action to and attaches with client
pub(crate) fn send_action_to_session(
    cli_action: zellij_utils::cli::CliAction,
    requested_session_name: Option<String>,
    config: Option<Config>,
    output_json: bool,
) {
    if matches!(cli_action, zellij_utils::cli::CliAction::ToggleTrayIcon) {
        match toggle_tray_icon_at(&zellij_utils::consts::app_control_socket()) {
            Ok(()) => std::process::exit(0),
            Err(reason) => {
                eprintln!("{}", reason);
                std::process::exit(1);
            },
        }
    }
    // `list-agents --all-sessions` is a question about the machine rather than about one session,
    // so it is answered before a session is chosen - and with none running, it is an empty list
    // rather than a miss
    // `send-message --all-sessions` looks for its target on the whole machine, so it too is
    // answered before a session is chosen
    // `send-message --host` runs on another machine, which has its own sessions; a `--host` that
    // names this machine is an ordinary send
    if let zellij_utils::cli::CliAction::SendMessage {
        host: Some(host), ..
    } = &cli_action
    {
        if !crate::mcp::remote::is_local(host, zellij_utils::shared::short_hostname()) {
            process::exit(send_message_on_host(
                &cli_action,
                requested_session_name.as_deref(),
                host,
                output_json,
            ));
        }
    }
    // `find-agent` answers for the whole machine, as `send-message --all-sessions` searches it
    if let zellij_utils::cli::CliAction::FindAgent { word, index, json } = &cli_action {
        let mut names: Vec<String> = get_sessions()
            .unwrap_or_default()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        names.sort();
        let markers = zellij_utils::project::ProjectMarkers::load(
            CONFIG_PATH.get().cloned().flatten().as_deref(),
        );
        let default_harness = CONFIG_PATH
            .get()
            .cloned()
            .flatten()
            .and_then(default_harness)
            .is_some();
        let make_os_input = || -> Box<dyn zellij_client::os_input_output::ClientOsApi> {
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            ))
        };
        let word = match (word, index) {
            (_, true) | (None, _) => {
                process::exit(zellij_client::cli_client::start_find_agent_index_client(
                    &make_os_input,
                    &names,
                    &markers,
                    default_harness,
                ))
            },
            (Some(word), false) => word,
        };
        process::exit(zellij_client::cli_client::start_find_agent_client(
            &make_os_input,
            &names,
            word,
            &markers,
            default_harness,
            *json || output_json,
        ));
    }
    if let zellij_utils::cli::CliAction::SendMessage {
        all_sessions: true, ..
    } = &cli_action
    {
        let mut names: Vec<String> = get_sessions()
            .unwrap_or_default()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        names.sort();
        let own = requested_session_name
            .clone()
            .or_else(zellij_utils::sessions::own_session_name);
        let mut cli_action = cli_action;
        // a bare word is looked for on the other hosts too; the pick is sent to by its handle
        match search_the_fleet(&cli_action, &names) {
            Ok(None) => {},
            Ok(Some((host, address))) => {
                if let zellij_utils::cli::CliAction::SendMessage { to, .. } = &mut cli_action {
                    *to = Some(address);
                }
                if let Some(host) = host {
                    process::exit(send_message_on_host(&cli_action, None, &host, output_json));
                }
            },
            Err(code) => process::exit(code),
        }
        let exit_status = send_message(
            &cli_action,
            own.as_deref(),
            &names,
            config.as_ref(),
            output_json,
        );
        process::exit(exit_status);
    }
    // a reply looks its message up only in the session the replying pane is in: `--session`, or
    // the pane's own session, by its current name. Never the one session that happens to be
    // running, which the choice below would fall back to: ids repeat from session to session
    if let zellij_utils::cli::CliAction::SendMessage {
        reply_to: Some(_),
        to: None,
        ..
    } = &cli_action
    {
        let own = requested_session_name
            .clone()
            .or_else(zellij_utils::sessions::own_session_name);
        let exit_status = send_message(
            &cli_action,
            own.as_deref(),
            &[],
            config.as_ref(),
            output_json,
        );
        process::exit(exit_status);
    }
    if let zellij_utils::cli::CliAction::ListAgents {
        json,
        all_sessions: true,
        ..
    } = &cli_action
    {
        let live_sessions = || {
            let mut names: Vec<String> = get_sessions()
                .unwrap_or_default()
                .into_iter()
                .map(|(name, _)| name)
                .collect();
            names.sort();
            names
        };
        // fork addition: an empty answer has to mean "no session on this machine". A socket dir
        // that cannot be read, or one this shell resolved wrongly while sessions answer in
        // another, is exit 2 with one line on stderr and nothing on stdout. A machine with no
        // session yet - no socket dir at all - is still `[]` and 0
        if let Err(kind) = get_sessions() {
            eprintln!(
                "could not read the socket dir {}: {:?}",
                zellij_utils::consts::ZELLIJ_SOCK_DIR.display(),
                kind
            );
            process::exit(2);
        }
        if live_sessions().is_empty() {
            if let Some(note) = zellij_utils::sessions::socket_dir_misresolved() {
                eprintln!("{}", note);
                process::exit(2);
            }
        }
        let make_os_input = || -> Box<dyn zellij_client::os_input_output::ClientOsApi> {
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            ))
        };
        // every session it asks is a server it reaches. Strict mode refuses on the first one
        // proven to be another build; without it, at most one warning for the whole call.
        for name in live_sessions() {
            zellij_utils::session_lifecycle::check_server_build(&name);
        }
        let exit_status = zellij_client::cli_client::start_list_agents_all_sessions_client(
            &make_os_input,
            &live_sessions(),
            *json || output_json,
        );
        process::exit(exit_status);
    }
    // a pane's own session wins over the one session that happens to be running. A pane whose
    // session has ended is a miss (exit 2), like every other session nothing answers to
    if requested_session_name.is_none() {
        if let Some(session_name) = session_of_this_pane(PANE_SESSION_ENDED_EXIT_CODE) {
            attach_with_cli_client(cli_action, &session_name, config, output_json);
            return;
        }
    }
    match get_active_session() {
        ActiveSession::None => {
            no_session_answers_to("There is no active session!".to_owned());
        },
        ActiveSession::One(session_name) => {
            if let Some(requested_session_name) = requested_session_name {
                if requested_session_name != session_name {
                    no_session_answers_to(format!(
                        "Session '{}' not found. The following sessions are active:",
                        requested_session_name
                    ));
                }
            }
            attach_with_cli_client(cli_action, &session_name, config, output_json);
        },
        ActiveSession::Many => {
            let existing_sessions: Vec<String> = get_sessions()
                .unwrap_or_default()
                .iter()
                .map(|s| s.0.clone())
                .collect();
            if let Some(session_name) = requested_session_name {
                if existing_sessions.contains(&session_name) {
                    attach_with_cli_client(cli_action, &session_name, config, output_json);
                } else {
                    no_session_answers_to(format!(
                        "Session '{}' not found. The following sessions are active:",
                        session_name
                    ));
                }
            } else if let Ok(session_name) = envs::get_session_name() {
                attach_with_cli_client(cli_action, &session_name, config, output_json);
            } else {
                no_session_answers_to(
                    "Please specify the session name to send actions to. The following sessions \
                     are active:"
                        .to_owned(),
                );
            }
        },
    };
}
pub(crate) fn subscribe_to_session(
    subscribe_cli: zellij_utils::cli::SubscribeCli,
    requested_session_name: Option<String>,
    _config: Option<Config>,
) {
    let session_name = session_to_subscribe_from_here(requested_session_name);
    let mut subscribe_cli = subscribe_cli;
    resolve_pane_targets(&mut subscribe_cli.pane_id, &session_name);
    // a subscription reads a session for as long as it runs, so a stale server is said here too
    zellij_utils::session_lifecycle::check_server_build(&session_name);
    let os_input = get_os_input(zellij_client::os_input_output::get_cli_client_os_input);
    zellij_client::cli_client::start_subscribe_client(
        Box::new(os_input),
        &session_name,
        subscribe_cli,
    );
}

pub(crate) fn stream_session_events(
    events_cli: zellij_utils::cli::EventsCli,
    requested_session_name: Option<String>,
) {
    let session_name = session_to_subscribe_from_here(requested_session_name);
    // fork: the same pane targets and stale-server check as `subscribe`
    let mut events_cli = events_cli;
    resolve_pane_targets(&mut events_cli.pane_id, &session_name);
    zellij_utils::session_lifecycle::check_server_build(&session_name);
    let os_input = get_os_input(zellij_client::os_input_output::get_cli_client_os_input);
    zellij_client::cli_client::start_events_client(Box::new(os_input), &session_name, events_cli);
}

/// fork: turn every `--pane-id` of a stream into an id form, or exit: a malformed target exits 1,
/// a target no live pane answers to exits 2.
fn resolve_pane_targets(targets: &mut [String], session_name: &str) {
    // `--pane-id` takes every form a pane answers to, here as everywhere else. The two id forms
    // mean the same thing without asking anyone; a handle or a uuid names a pane only against the
    // session's live panes, so it is resolved before the subscription goes out and the stream is
    // opened on a pane id like it always was.
    for target in targets.iter_mut() {
        match target.parse::<PaneTarget>() {
            // a string that names no pane in any form is malformed input: an error, exit 1
            Err(malformed) => {
                eprintln!("{}", malformed);
                std::process::exit(1);
            },
            // an id form is the same pane in any session, so nothing is asked
            Ok(PaneTarget::Id(_)) => continue,
            Ok(_) => match zellij_client::cli_client::resolve_pane_target(
                Box::new(get_os_input(
                    zellij_client::os_input_output::get_cli_client_os_input,
                )),
                session_name,
                target,
            ) {
                Ok(pane_id) => *target = pane_id.to_string(),
                // a well-formed target no live pane answers to is a miss, exit 2
                Err(message) => {
                    eprintln!("{}", message);
                    std::process::exit(2);
                },
            },
        }
    }
}

fn session_to_subscribe_from_here(requested_session_name: Option<String>) -> String {
    match requested_session_name
        .is_none()
        .then(|| session_of_this_pane(PANE_SESSION_ENDED_EXIT_CODE))
        .flatten()
    {
        Some(session_name) => session_name,
        None => session_to_subscribe_to(requested_session_name),
    }
}

/// fork: a call from a pane whose session has ended exits 2, the fork's code for a miss, on every
/// entry point (upstream exits 1). `prompt`'s own error code is the same 2.
pub(crate) const PANE_SESSION_ENDED_EXIT_CODE: i32 = 2;

pub(crate) fn session_of_this_pane(exit_code: i32) -> Option<String> {
    match this_panes_session() {
        PaneSession::Running(session_name) => Some(session_name),
        PaneSession::Ended(session_name) => {
            eprintln!("{}", PaneSession::ended_message(&session_name));
            process::exit(exit_code);
        },
        PaneSession::Unknown => None,
    }
}

fn session_to_subscribe_to(requested_session_name: Option<String>) -> String {
    match get_active_session() {
        ActiveSession::None => {
            no_session_answers_to("There is no active session!".to_owned());
        },
        ActiveSession::One(session_name) => {
            if let Some(ref requested) = requested_session_name {
                if *requested != session_name {
                    no_session_answers_to(format!(
                        "Session '{}' not found. The following sessions are active:",
                        requested
                    ));
                }
            }
            session_name
        },
        ActiveSession::Many => {
            let existing_sessions: Vec<String> = get_sessions()
                .unwrap_or_default()
                .iter()
                .map(|s| s.0.clone())
                .collect();
            if let Some(session_name) = requested_session_name {
                if existing_sessions.contains(&session_name) {
                    session_name
                } else {
                    no_session_answers_to(format!(
                        "Session '{}' not found. The following sessions are active:",
                        session_name
                    ));
                }
            } else if let Ok(session_name) = envs::get_session_name() {
                session_name
            } else {
                no_session_answers_to(
                    "Please specify the session name to subscribe to. The following sessions are \
                     active:"
                        .to_owned(),
                );
            }
        },
    }
}

pub(crate) fn prompt_in_session(
    prompt_cli: zellij_utils::cli::PromptCli,
    requested_session_name: Option<String>,
    config: Option<Config>,
) -> ! {
    let session_name = match requested_session_name
        .or_else(|| session_of_this_pane(zellij_utils::prompt::EXIT_ERROR))
        .or_else(|| envs::get_session_name().ok())
    {
        Some(session_name) => session_name,
        None => {
            eprintln!("zellij prompt must be run inside a Zellij session");
            process::exit(zellij_utils::prompt::EXIT_ERROR);
        },
    };
    let existing_sessions: Vec<String> = get_sessions()
        .unwrap_or_default()
        .iter()
        .map(|s| s.0.clone())
        .collect();
    if !existing_sessions.contains(&session_name) {
        eprintln!("Session '{}' not found", session_name);
        process::exit(zellij_utils::prompt::EXIT_ERROR);
    }
    let plugin_url = match &config {
        Some(config)
            if config
                .plugins
                .aliases
                .contains_key(zellij_utils::prompt::PROMPT_PLUGIN_ALIAS) =>
        {
            zellij_utils::prompt::PROMPT_PLUGIN_ALIAS.to_owned()
        },
        _ => zellij_utils::prompt::PROMPT_PLUGIN_URL.to_owned(),
    };
    let os_input = get_os_input(zellij_client::os_input_output::get_cli_client_os_input);
    let exit_status = zellij_client::cli_client::start_prompt_client(
        Box::new(os_input),
        &session_name,
        prompt_cli,
        plugin_url,
    );
    process::exit(exit_status);
}

/// The text for a `write-chars` or a `paste` that was not given any on the command line.
///
/// Piping is the way multi-line text gets into a pane without being escaped twice - once for this
/// shell and once for the pane's. So no positional means stdin, and an explicit `-` means stdin
/// even from a terminal, where reading it would otherwise be a hang nobody asked for.
///
/// Every exit here is the command's own: 1 for text that cannot be sent, 2 for a stdin that carried
/// nothing, which is a request that would change nothing.
fn text_for(chars: Option<String>, verb: &str) -> String {
    use std::io::IsTerminal;
    match chars {
        Some(chars) if chars != "-" => chars,
        given => {
            if given.is_none() && std::io::stdin().is_terminal() {
                eprintln!(
                    "`{}` needs text: pass it as an argument, or pipe it in. \
                     `{} -` reads this terminal.",
                    verb, verb
                );
                std::process::exit(1);
            }
            match zellij_utils::cli::text_from_stdin(std::io::stdin().lock(), verb) {
                Ok(text) if text.is_empty() => {
                    eprintln!("Nothing arrived on stdin, so `{}` wrote nothing.", verb);
                    std::process::exit(2);
                },
                Ok(text) => text,
                Err(message) => {
                    eprintln!("{}", message);
                    std::process::exit(1);
                },
            }
        },
    }
}

fn attach_with_cli_client(
    cli_action: zellij_utils::cli::CliAction,
    session_name: &str,
    config: Option<Config>,
    output_json: bool,
) {
    // `action --json` is answered in one of two places, and which one is a question about the verb.
    // A verb that already prints JSON owns the flag, so it is simply turned on and nothing else
    // changes; every other reporting verb prints a record, which the client structures. A payload
    // has no keys to structure, so it is refused here rather than answered with something wrong.
    let mut cli_action = cli_action;
    let default_anchor = crate::pane_default::caller_anchor(
        session_name,
        zellij_utils::sessions::own_session_name().as_deref(),
        std::env::var("ZELLIJ_PANE_ID").ok().as_deref(),
    );
    let stacked_edit = crate::pane_default::apply(
        &mut cli_action,
        config.as_ref().and_then(|config| config.new_pane_default),
        default_anchor,
        &mut std::io::stderr(),
    );
    let mut structure_report = false;
    if output_json && !cli_action.set_output_json() {
        let verb = cli_action.verb();
        match zellij_utils::cli_surface::output_shape(&format!("action {}", verb)) {
            Some(shape) if shape != "record" => {
                eprintln!(
                    "`{}` prints a {}, which has no keys to answer with. `--json` is for the \
                     verbs that report a record.",
                    verb, shape
                );
                std::process::exit(2);
            },
            _ => structure_report = true,
        }
    }
    let cli_action = cli_action;
    // an action is the usual way a script meets a session, so it is where a stale server is usually
    // met too - the warning costs one process scan and changes nothing about the action. In
    // strict mode a proven mismatch refuses here instead, before anything is sent.
    zellij_utils::session_lifecycle::check_server_build(session_name);
    let os_input = get_os_input(zellij_client::os_input_output::get_cli_client_os_input);
    let get_current_dir = || std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // `save-session --archive` is a client-side addition to the existing action: the action itself
    // is unchanged and synchronous, so the archive copy is taken once it has returned. Nothing
    // about it crosses the client/server contract.
    let should_archive = matches!(
        cli_action,
        zellij_utils::cli::CliAction::SaveSession { archive: true }
    );
    let snapshot_settings =
        SnapshotSettings::from_options(config.as_ref().map(|config| &config.options));
    // A handle or a uuid names a pane only against the session's live panes, so those forms are
    // resolved by asking the running server before the action is built. An id form needs no
    // lookup, and pays for nothing: the connection is only opened when there is a question.
    let resolve_pane_target = |target: &str| -> Result<PaneId, String> {
        match target.parse::<PaneTarget>() {
            // a string that names no pane in any form is malformed input, which is an error and
            // exits 1. Only a well-formed target that no live pane answers to is a miss, and the
            // miss is what the caller below turns into exit 2
            Err(malformed) => {
                eprintln!("{}", malformed);
                std::process::exit(1);
            },
            Ok(PaneTarget::Id(pane_id)) => Ok(pane_id),
            Ok(_) => zellij_client::cli_client::resolve_pane_target(
                Box::new(get_os_input(
                    zellij_client::os_input_output::get_cli_client_os_input,
                )),
                session_name,
                target,
            ),
        }
    };
    // a command that acts on "the focused thing" is only meaningful from inside the session that
    // has the focus. From a script it resolves to a pane the caller has never seen
    let inside_the_session = zellij_utils::sessions::own_session_name()
        .map(|own| own == session_name)
        .unwrap_or(false);
    // a refusal exits 2 like the confirm layer beside it: a well-formed request that changed
    // nothing is what this fork's exit codes call a miss, and a guard that stops a call before it
    // is sent has changed nothing
    if let Some(message) = zellij_utils::cli::missing_target(&cli_action, inside_the_session) {
        eprintln!("{}", message);
        std::process::exit(2);
    }
    // a pane in another session cannot be named by a handle or a uuid from here, and guessing is
    // worse than refusing: the id it would resolve to belongs to a pane in this session
    if let Some(message) = zellij_utils::cli::cross_session_pane_target_needs_an_id(&cli_action) {
        eprintln!("{}", message);
        std::process::exit(1);
    }
    // what cannot be undone is confirmed last of the guards and before anything is sent: a call
    // that was never going to reach a pane should not ask about closing one
    if let Some((verb, what, yes)) = zellij_utils::cli::confirmation_needed(&cli_action) {
        // and the target is looked up FIRST, which is the whole of that sentence. The prompt is
        // ours and the pane list is the server's, so without this `close-pane --pane-id
        // terminal_99` asked whether to close a pane that does not exist and reported the miss
        // after the answer. An id form is asked about like any other here - it needs no lookup to
        // be UNDERSTOOD, which is a different question from whether a pane answers to it
        if let Some(target) = zellij_utils::cli::pane_target_to_confirm(&cli_action) {
            if let Err(message) = zellij_client::cli_client::resolve_pane_target(
                Box::new(get_os_input(
                    zellij_client::os_input_output::get_cli_client_os_input,
                )),
                session_name,
                target,
            ) {
                eprintln!("{}", message);
                std::process::exit(2);
            }
        }
        confirm_or_exit(verb, what, yes);
    }
    // `wait` never becomes an action the server runs. It is a question asked over and over, or a
    // subscription read until something happens, and both of those are the client's to hold: the
    // server would have to keep a caller alive across an unbounded stretch of time to do it here
    if let zellij_utils::cli::CliAction::Wait {
        pane_id,
        panes,
        wait_for,
        pattern,
        quiet_ms,
        timeout,
    } = &cli_action
    {
        if *wait_for == zellij_utils::cli::WaitFor::AgentChange {
            let mut targets = panes.clone();
            if !pane_id.is_empty() {
                targets.push(pane_id.clone());
            }
            let make_input = || -> Box<dyn zellij_client::os_input_output::ClientOsApi> {
                Box::new(get_os_input(
                    zellij_client::os_input_output::get_cli_client_os_input,
                ))
            };
            let mut ids = Vec::new();
            for target in targets {
                match zellij_client::cli_client::resolve_pane_target(
                    make_input(),
                    session_name,
                    &target,
                ) {
                    Ok(PaneId::Terminal(id)) => ids.push(id),
                    Ok(_) => {
                        eprintln!("Agent-change requires terminal panes");
                        std::process::exit(2);
                    },
                    Err(message) => {
                        eprintln!("{}", message);
                        std::process::exit(2);
                    },
                }
            }
            std::process::exit(zellij_client::cli_client::start_agent_change_client(
                &make_input,
                session_name,
                &ids,
                (*timeout > 0).then(|| Duration::from_secs(*timeout)),
                structure_report,
            ));
        }
        if pane_id.is_empty() || !panes.is_empty() {
            eprintln!("This wait requires one positional pane; --pane requires --for agent-change");
            std::process::exit(2);
        }
        // an id form is asked about too: a wait on an id no pane holds would poll a list the pane
        // is not in and call that an exit
        let pane = match zellij_client::cli_client::resolve_pane_target(
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            )),
            session_name,
            pane_id,
        ) {
            Ok(pane) => pane,
            Err(message) => {
                eprintln!("{}", message);
                std::process::exit(2);
            },
        };
        let condition = match wait_for {
            zellij_utils::cli::WaitFor::AgentChange => unreachable!(),
            zellij_utils::cli::WaitFor::Exit => zellij_client::cli_client::WaitCondition::Exit,
            zellij_utils::cli::WaitFor::Quiet => {
                zellij_client::cli_client::WaitCondition::Quiet(Duration::from_millis(*quiet_ms))
            },
            // clap requires `--match` for this mode, so an absent pattern here is unreachable
            // rather than a case with a sensible answer. The wait compiles it and refuses one that
            // is not a regex
            zellij_utils::cli::WaitFor::Match => {
                zellij_client::cli_client::WaitCondition::Match(pattern.clone().unwrap_or_default())
            },
            zellij_utils::cli::WaitFor::Ready => {
                zellij_client::cli_client::WaitCondition::Ready(Duration::from_millis(*quiet_ms))
            },
            zellij_utils::cli::WaitFor::AgentIdle => {
                zellij_client::cli_client::WaitCondition::Agent {
                    waiting: false,
                    quiet: Duration::from_millis(*quiet_ms),
                }
            },
            zellij_utils::cli::WaitFor::AgentWaiting => {
                zellij_client::cli_client::WaitCondition::Agent {
                    waiting: true,
                    quiet: Duration::from_millis(*quiet_ms),
                }
            },
        };
        let exit_status = zellij_client::cli_client::start_wait_client(
            &|| {
                Box::new(get_os_input(
                    zellij_client::os_input_output::get_cli_client_os_input,
                ))
            },
            session_name,
            pane,
            condition,
            // `--timeout 0` is the caller asking, by name, for a wait that can hang
            (*timeout > 0).then(|| Duration::from_secs(*timeout)),
            structure_report,
        );
        std::process::exit(exit_status);
    }
    // `watch` never becomes an action: it is a stream the server pushes down its own connection
    if let zellij_utils::cli::CliAction::Watch { .. } = &cli_action {
        let exit_status = zellij_client::cli_client::start_watch_client(
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            )),
            session_name,
        );
        std::process::exit(exit_status);
    }
    if let zellij_utils::cli::CliAction::Whoami { json } = &cli_action {
        let exit_status = zellij_client::cli_client::start_whoami_client(
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            )),
            session_name,
            *json || output_json,
        );
        std::process::exit(exit_status);
    }
    // `list-agents` never becomes an action either. It is `list-panes` with a filter and a
    // different table, and doing that in the client is what keeps a whole verb off the
    // client/server contract
    if let zellij_utils::cli::CliAction::ListAgents { json, .. } = &cli_action {
        let exit_status = zellij_client::cli_client::start_list_agents_client(
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            )),
            session_name,
            *json,
        );
        std::process::exit(exit_status);
    }
    // `send-message` resolves its target from the agent list first, then sends the action itself;
    // `message-status` is one question, printed by the client
    if let zellij_utils::cli::CliAction::SendMessage { .. } = &cli_action {
        let exit_status = send_message(
            &cli_action,
            Some(session_name),
            &[session_name.to_owned()],
            config.as_ref(),
            output_json,
        );
        std::process::exit(exit_status);
    }
    if let zellij_utils::cli::CliAction::MessageStatus { id, json } = &cli_action {
        let exit_status = zellij_client::cli_client::start_message_status_client(
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            )),
            session_name,
            id.as_deref(),
            *json || output_json,
        );
        std::process::exit(exit_status);
    }
    // `message-show` and `message-cancel` answer one JSON line; the client prints it and picks
    // the exit status. They resolve the session as `message-status` does
    if let zellij_utils::cli::CliAction::MessageShow { id, json } = &cli_action {
        let exit_status = zellij_client::cli_client::start_message_show_client(
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            )),
            session_name,
            id,
            *json || output_json,
        );
        std::process::exit(exit_status);
    }
    if let zellij_utils::cli::CliAction::MessageCancel { id, json } = &cli_action {
        let exit_status = zellij_client::cli_client::start_message_cancel_client(
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            )),
            session_name,
            id,
            *json || output_json,
        );
        std::process::exit(exit_status);
    }
    // `agent-restart` never becomes an action: it is pastes and waits on the pane list, each a
    // request of its own
    if let zellij_utils::cli::CliAction::AgentRestart {
        pane,
        fresh: _,
        resume,
        before,
        expect_file,
        seed,
        launch,
        timeout,
        detach,
        runner,
        json,
    } = &cli_action
    {
        let request = zellij_client::agent_restart::Request {
            mode: if *resume {
                zellij_client::agent_restart::Mode::Resume
            } else {
                zellij_client::agent_restart::Mode::Fresh
            },
            before: before.clone(),
            expect_file: expect_file.clone(),
            seed: seed.clone(),
            launch: launch.clone(),
            timeout: timeout.clone(),
            json: *json || output_json,
        };
        let exit_status = zellij_client::cli_client::start_agent_restart_client(
            &|| {
                Box::new(get_os_input(
                    zellij_client::os_input_output::get_cli_client_os_input,
                ))
            },
            session_name,
            pane,
            request,
            *detach,
            *runner,
        );
        std::process::exit(exit_status);
    }
    // `resume-line` never becomes an action: it reads the pane's row of the pane list
    if let zellij_utils::cli::CliAction::ResumeLine { pane } = &cli_action {
        let exit_status = zellij_client::cli_client::start_resume_line_client(
            &|| {
                Box::new(get_os_input(
                    zellij_client::os_input_output::get_cli_client_os_input,
                ))
            },
            session_name,
            pane.as_deref(),
        );
        std::process::exit(exit_status);
    }
    // `last-reply` never becomes an action: it reads the agent's transcript on this machine,
    // found from the pane list
    if let zellij_utils::cli::CliAction::LastReply { pane_id, json } = &cli_action {
        let exit_status = zellij_client::cli_client::start_last_reply_client(
            &|| {
                Box::new(get_os_input(
                    zellij_client::os_input_output::get_cli_client_os_input,
                ))
            },
            session_name,
            pane_id,
            *json || output_json,
        );
        std::process::exit(exit_status);
    }
    // a `dump-screen` of several panes never becomes several actions either. It is the same per-pane
    // request, asked N times down one connection, and holding that in the client is what keeps a
    // sweep off the client/server contract. One `--pane-id` is not a sweep and does not come here:
    // it keeps printing the bare content it always did
    if let zellij_utils::cli::CliAction::DumpScreen {
        file,
        path,
        full,
        pane_id,
        all,
        ansi,
    } = &cli_action
    {
        if *all || pane_id.len() > 1 {
            let exit_status = zellij_client::cli_client::start_dump_screen_client(
                Box::new(get_os_input(
                    zellij_client::os_input_output::get_cli_client_os_input,
                )),
                session_name,
                pane_id.clone(),
                *all,
                *full,
                *ansi,
                path.clone().or_else(|| file.clone()),
            );
            std::process::exit(exit_status);
        }
    }
    let mut cli_action = cli_action;
    // an agent's new pane or tab leaves the person's focus alone unless it passed `--focus`
    cli_action.settle_focus_for_caller(zellij_utils::agent_detect::caller_is_agent(|name| {
        std::env::var(name).ok()
    }));
    // `pipe --timeout` is the client's to hold: the session has nothing to time out, and keeping it
    // here is what keeps the flag off `Action::CliPipe` and off the client/server contract
    let pipe_timeout = cli_action.take_pipe_timeout();
    // `--wait-ready` is the client's to hold too: it waits once the report names the pane
    let ready_timeout = match cli_action.take_wait_ready() {
        Ok(ready_timeout) => ready_timeout,
        Err(message) => {
            eprintln!("{}", message);
            std::process::exit(2);
        },
    };
    // a `--cwd` that names no directory would open the pane in the session's own cwd, silently:
    // a miss, refused before anything is made
    if let Some(missing) =
        cli_action.missing_cwd(&std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    {
        eprintln!(
            "--cwd {} is not a directory. Nothing was created.",
            missing.display()
        );
        std::process::exit(2);
    }
    // `--near` names the pane the new one opens beside. It is resolved here, like every other pane
    // target, and travels as the pane this command came from - the channel `--near-current-pane`
    // reads out of the environment
    let mut anchor_pane: Option<u32> = None;
    if let Some(wanted) = cli_action.near_target().map(|t| t.to_owned()) {
        match resolve_pane_target(&wanted) {
            Ok(PaneId::Terminal(id)) => {
                anchor_pane = Some(id);
                cli_action.anchor_near();
            },
            Ok(PaneId::Plugin(_)) => {
                eprintln!(
                    "'{}' is a plugin pane, and `--near` anchors a new pane to a terminal one. \
                     Name a terminal pane, or use `--in-tab` to put the pane in the same tab.",
                    wanted
                );
                std::process::exit(1);
            },
            Err(message) => {
                eprintln!("{}", message);
                std::process::exit(2);
            },
        }
    }
    // `--in-tab` names a tab the way a person does, and the action carries a stable id. The session
    // is the only thing that knows which is which, so it is asked before the pane is made: a tab
    // nothing answers to is a miss, and nothing is created
    if let Some(wanted) = cli_action.in_tab_target().map(|t| t.to_owned()) {
        let found = zellij_client::cli_client::resolve_tab_target(
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            )),
            session_name,
            &wanted,
        );
        match found {
            Ok(Some(tab_id)) => cli_action.place_in_tab(tab_id),
            Ok(None) => {
                eprintln!(
                    "No tab answers to '{}'. `zellij action list-tabs` lists them by TAB_ID and \
                     NAME.",
                    wanted
                );
                std::process::exit(2);
            },
            Err(message) => {
                eprintln!("{}", message);
                std::process::exit(1);
            },
        }
    }
    // `move-tab --to-index` is upstream's `MoveTabToPosition`, which names its tab. Without
    // `--tab-id` it moves the focused tab, as it always has, so that tab is asked for here
    if let zellij_utils::cli::CliAction::MoveTab {
        to_index: Some(_),
        tab_id: tab_id @ None,
        ..
    } = &mut cli_action
    {
        match zellij_client::cli_client::resolve_focused_tab(
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            )),
            session_name,
        ) {
            Ok(Some(focused)) => *tab_id = Some(focused),
            Ok(None) => {
                eprintln!("The session has no tab to move.");
                std::process::exit(2);
            },
            Err(message) => {
                eprintln!("{}", message);
                std::process::exit(1);
            },
        }
    }
    // the text these two write can come from stdin. It is read here, after the refusals above, so a
    // call that was never going to reach a pane does not drain the pipe on its way out
    let cli_action = match cli_action {
        zellij_utils::cli::CliAction::WriteChars {
            chars,
            pane_id,
            focused,
        } => zellij_utils::cli::CliAction::WriteChars {
            chars: Some(text_for(chars, "write-chars")),
            pane_id,
            focused,
        },
        zellij_utils::cli::CliAction::Paste {
            chars,
            pane_id,
            focused,
        } => zellij_utils::cli::CliAction::Paste {
            chars: Some(text_for(chars, "paste")),
            pane_id,
            focused,
        },
        other => other,
    };
    let actions = if stacked_edit {
        crate::new_pane_default::stacked_edit(cli_action, config.as_ref(), get_current_dir())
            .map(|action| vec![action])
    } else {
        Action::actions_from_cli(
            cli_action,
            Box::new(get_current_dir),
            config,
            &resolve_pane_target,
        )
    };
    match actions {
        Ok(actions) => {
            let exit_status = zellij_client::cli_client::start_cli_client(
                Box::new(os_input),
                session_name,
                actions,
                anchor_pane,
                pipe_timeout,
                structure_report,
                ready_timeout.map(|timeout| zellij_client::cli_client::WaitReady {
                    timeout,
                    make_os_input: &|| {
                        Box::new(get_os_input(
                            zellij_client::os_input_output::get_cli_client_os_input,
                        ))
                    },
                }),
            );
            if should_archive {
                match archive_session_info(session_name, SnapshotReason::Manual, &snapshot_settings)
                {
                    Ok(ArchiveOutcome::Archived(snapshot)) => {
                        println!("Archived snapshot {}", snapshot.id)
                    },
                    Ok(ArchiveOutcome::AlreadyArchived) => println!("Nothing new to archive."),
                    Ok(ArchiveOutcome::Disabled) => {
                        eprintln!(
                            "Archiving is off (`session_snapshot_limit 0`); nothing was archived."
                        );
                        std::process::exit(2);
                    },
                    Ok(ArchiveOutcome::NothingToArchive) => {
                        eprintln!("There is no serialized layout for this session to archive.");
                        std::process::exit(2);
                    },
                    Err(e) => {
                        eprintln!("Failed to archive the session: {}", e);
                        std::process::exit(2);
                    },
                }
            }
            std::process::exit(exit_status);
        },
        Err(e) => {
            eprintln!("{}", e);
            log::error!("Error sending action: {}", e);
            std::process::exit(2);
        },
    }
}

/// The session this invocation names, where it names one.
///
/// Two spellings, because `session up` uses the second: it clears `opts.session` and puts the name
/// in the `Attach` command it hands to `start_client`. `None` is a session with no name yet, which
/// has no launcher installed for it and so nothing to disagree with.
fn session_name_in_opts(opts: &CliArgs) -> Option<String> {
    if let Some(session) = opts.session.clone() {
        return Some(session);
    }
    match &opts.command {
        Some(Command::Sessions(Sessions::Attach { args, .. })) => args.session_name.clone(),
        _ => None,
    }
}

pub(crate) fn start_client(opts: CliArgs) {
    start_client_with_context(opts, None)
}

/// fork: `start_client` with a context for the first connection only. `session up` uses it to tell
/// the server that the lifecycle commands, not a person, created the session. A reconnect carries
/// its own context and never sees this one.
pub(crate) fn start_client_with_context(
    opts: CliArgs,
    mut initial_switch_context: Option<zellij_utils::session_history::SwitchContext>,
) {
    let (
        config,
        client_layout_info,
        config_options,
        mut config_without_layout,
        mut config_options_without_layout,
    ) = match Setup::from_cli_args(&opts) {
        Ok(results) => results,
        Err(e) => {
            if let ConfigError::KdlError(error) = e {
                let report: Report = error.into();
                eprintln!("{:?}", report);
            } else {
                eprintln!("{}", e);
            }
            process::exit(1);
        },
    };

    // `pin_exe` covered only the generated service unit until now, so a session started by typing
    // `zellij` ran a server from the package manager's versioned path - a new TCC subject after
    // every upgrade, which is exactly what the pin exists to prevent. Decided once here, where the
    // config is, and only for the server: the client stays the binary the user typed.
    #[cfg(unix)]
    zellij_client::record_pinned_server_exe(
        zellij_utils::session_service::server_exe_for_interactive_launch(
            config_options.session_service.as_ref(),
            session_name_in_opts(&opts).as_deref(),
        ),
    );

    let mut reconnect_to_session: Option<ConnectToSession> = None;
    let os_input = get_os_input(get_client_os_input);
    loop {
        let os_input = os_input.clone();
        let mut config = config.clone();
        let mut config_options = config_options.clone();
        let mut opts = opts.clone();
        let mut is_a_reconnect = false;
        let mut should_create_detached = false;
        let mut layout_info = client_layout_info.clone();
        let mut new_session_cwd = None;

        if let Some(reconnect_to_session) = &reconnect_to_session {
            // this is integration code to make session reconnects work with this existing,
            // untested and pretty involved function
            //
            // ideally, we should write tests for this whole function and refctor it
            reload_config_from_disk(
                &mut config_without_layout,
                &mut config_options_without_layout,
                &opts,
            );
            if reconnect_to_session.name.is_some() {
                opts.command = Some(Command::Sessions(Sessions::Attach {
                    args: AttachArgs {
                        session_name: reconnect_to_session.name.clone(),
                        create: true,
                        ..AttachArgs::default()
                    },
                    create_background: false,
                }));
            } else {
                opts.command = None;
                opts.session = None;
                config_options.attach_to_session = None;
            }

            if let Some(reconnect_layout) = &reconnect_to_session.layout {
                layout_info = Some(reconnect_layout.clone());
            }
            if let Some(cwd) = &reconnect_to_session.cwd {
                new_session_cwd = Some(cwd.clone());
            }
            config = config_without_layout.clone();
            config_options = config_options_without_layout.clone();
            is_a_reconnect = true;
        }
        let switch_context = match &reconnect_to_session {
            Some(r) => r.switch_context.clone(),
            None => initial_switch_context.take(),
        };

        let start_client_plan = |session_name: std::string::String| {
            assert_session_ne(&session_name);
        };

        #[cfg_attr(not(feature = "web_server_capability"), allow(unused_variables))]
        if let Some(Command::Sessions(Sessions::Attach {
            args,
            create_background,
        })) = opts.command.clone()
        {
            // fork: `attach`'s own positional wins when given - `zellij -s foo attach bar` means
            // bar. But the top-level `-s`/`--session` already names which session every other verb
            // here targets (`send_action_to_session`, `subscribe_to_session`), so `attach` on its
            // own dropped it silently: `zellij -s myname attach -c` ignored `-s` entirely and, with
            // no active session to fall back to, generated a fresh random name instead.
            let mut args = args;
            if args.session_name.is_none() {
                args.session_name = opts.session.clone();
            }
            if let Some(remote_session_url) = args.remote_url() {
                if !cfg!(feature = "web_server_capability") {
                    eprintln!("This version of Zellij was compiled without web/remote-attach capabilities.");
                    std::process::exit(2);
                }

                if args.options.is_some()
                    || args.create
                    || create_background
                    || args.force_run_commands
                {
                    eprintln!("Cannot attach to remote session with options.");
                    std::process::exit(2);
                }

                if !args.initial_command.is_empty() {
                    eprintln!("Cannot run an initial command on a remote session.");
                    std::process::exit(2);
                }

                #[cfg(feature = "web_server_capability")]
                if let Err(e) = zellij_client::start_remote_client(
                    Box::new(os_input.clone()),
                    remote_session_url,
                    args.token.clone(),
                    args.remember,
                    args.forget,
                    args.ca_cert.clone(),
                    args.insecure,
                    config_options.client_async_worker_tasks,
                ) {
                    eprintln!("{}", e);
                    std::process::exit(2);
                }
            } else {
                should_create_detached = create_background;

                let Resolved {
                    mut client,
                    config_options,
                } = match session_resolution::resolve_attach(
                    &args,
                    config_options,
                    should_create_detached,
                    new_session_cwd.clone(),
                ) {
                    Ok(resolved) => resolved,
                    Err(failure) => failure.report_and_exit(),
                };

                if let Err(failure) = session_resolution::refuse_self_attach(&client) {
                    panic!("{}", failure.message);
                }

                // an attach joins a server that may predate this binary. Said once per client, and
                // only for a session that already exists - a new one is this build by definition.
                if let ClientInfo::Attach(session_name, _) = &client {
                    zellij_utils::session_lifecycle::check_server_build(session_name);
                }

                if let Some(layout_info) = layout_info {
                    client.set_layout_info(layout_info);
                }

                if let Some(new_session_cwd) = new_session_cwd {
                    client.set_cwd(new_session_cwd);
                }

                let current_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                if let Some(initial_panes) = initial_panes_from_cli(
                    args.initial_command.clone(),
                    None,
                    Some(current_dir.clone()),
                    current_dir,
                    args.close_on_exit,
                    args.start_suspended,
                ) {
                    client.set_initial_panes(initial_panes);
                }

                let tab_position_to_focus = reconnect_to_session
                    .as_ref()
                    .and_then(|r| r.tab_position.clone());
                let pane_id_to_focus = reconnect_to_session
                    .as_ref()
                    .and_then(|r| r.pane_id.clone());
                reconnect_to_session = start_client_impl(
                    Box::new(os_input),
                    opts,
                    config,
                    config_options,
                    client,
                    tab_position_to_focus,
                    pane_id_to_focus,
                    is_a_reconnect,
                    should_create_detached,
                    switch_context.clone(),
                );
            }
        } else {
            if let Some(session_name) = opts.session.clone() {
                start_client_plan(session_name.clone());
                reconnect_to_session = start_client_impl(
                    Box::new(os_input),
                    opts,
                    config,
                    config_options,
                    ClientInfo::New(session_name, layout_info, new_session_cwd, None),
                    None,
                    None,
                    is_a_reconnect,
                    should_create_detached,
                    switch_context.clone(),
                );
            } else {
                if let Some(session_name) = config_options.session_name.as_ref() {
                    // fork: the pane's own session by its current name, as a rename leaves it
                    if let Some(val) = zellij_utils::sessions::own_session_name() {
                        // This prevents the same type of recursion as above, only that here we
                        // don't get the command to "attach", but to start a new session instead.
                        // This occurs for example when declaring the session name inside a layout
                        // file and then, from within this session, trying to open a new zellij
                        // session with the same layout. This causes an infinite recursion in the
                        // `zellij_server::terminal_bytes::listen` task, flooding the server and
                        // clients with infinite `Render` requests.
                        if *session_name == val {
                            eprintln!("You are trying to attach to the current session (\"{}\"). Zellij does not support nesting a session in itself.", session_name);
                            process::exit(1);
                        }
                    }
                    match config_options.attach_to_session {
                        Some(true) => {
                            let client = match session_resolution::attach_by_name(
                                Some(session_name.clone()),
                                config_options.clone(),
                                true,
                            ) {
                                Ok(client) => client,
                                Err(failure) => failure.report_and_exit(),
                            };
                            reconnect_to_session = start_client_impl(
                                Box::new(os_input),
                                opts,
                                config,
                                config_options,
                                client,
                                None,
                                None,
                                is_a_reconnect,
                                should_create_detached,
                                switch_context.clone(),
                            );
                        },
                        _ => {
                            start_client_plan(session_name.clone());
                            reconnect_to_session = start_client_impl(
                                Box::new(os_input),
                                opts,
                                config,
                                config_options.clone(),
                                ClientInfo::New(
                                    session_name.clone(),
                                    layout_info,
                                    new_session_cwd,
                                    None,
                                ),
                                None,
                                None,
                                is_a_reconnect,
                                should_create_detached,
                                switch_context.clone(),
                            );
                        },
                    }
                    if reconnect_to_session.is_some() {
                        continue;
                    }
                    // after we detach, this happens and so we need to exit before the rest of the
                    // function happens
                    process::exit(0);
                }

                let session_name = generate_unique_session_name_or_exit();
                start_client_plan(session_name.clone());
                reconnect_to_session = start_client_impl(
                    Box::new(os_input),
                    opts,
                    config,
                    config_options,
                    ClientInfo::New(session_name, layout_info, new_session_cwd, None),
                    None,
                    None,
                    is_a_reconnect,
                    should_create_detached,
                    switch_context.clone(),
                );
            }
        }
        if reconnect_to_session.is_none() {
            break;
        }
    }
}

fn generate_unique_session_name_or_exit() -> String {
    let Some(unique_session_name) = generate_unique_session_name() else {
        eprintln!("Failed to generate a unique session name, giving up");
        process::exit(1);
    };
    unique_session_name
}

pub(crate) fn list_aliases(opts: CliArgs) {
    let (config, _layout, _config_options, _config_without_layout, _config_options_without_layout) =
        match Setup::from_cli_args(&opts) {
            Ok(results) => results,
            Err(e) => {
                if let ConfigError::KdlError(error) = e {
                    let report: Report = error.into();
                    eprintln!("{:?}", report);
                } else {
                    eprintln!("{}", e);
                }
                process::exit(1);
            },
        };
    for alias in config.plugins.list() {
        println!("{}", alias);
    }
    process::exit(0);
}

pub(crate) fn watch_session(session_name: Option<String>, opts: CliArgs) {
    let (config, _, config_options, _, _) = match Setup::from_cli_args(&opts) {
        Ok(results) => results,
        Err(e) => {
            if let ConfigError::KdlError(error) = e {
                let report: Report = error.into();
                eprintln!("{:?}", report);
            } else {
                eprintln!("{}", e);
            }
            process::exit(1);
        },
    };

    let client_info = match session_resolution::resolve_watch(session_name, config_options.clone())
    {
        Ok(client_info) => client_info,
        Err(failure) => failure.report_and_exit(),
    };

    // a watcher is an attach that cannot type, so it meets a stale server the way an attach does
    zellij_utils::session_lifecycle::check_server_build(client_info.get_session_name());

    let mut opts = opts.clone();
    opts.session = Some(client_info.get_session_name().to_string());

    let os_input = get_os_input(get_client_os_input);

    // Start the watcher client
    start_client_impl(
        Box::new(os_input),
        opts,
        config,
        config_options,
        client_info,
        None,  // tab_position_to_focus
        None,  // pane_id_to_focus
        false, // is_a_reconnect
        false, // should_create_detached
        None,
    );
}

fn reload_config_from_disk(
    config_without_layout: &mut Config,
    config_options_without_layout: &mut Options,
    opts: &CliArgs,
) {
    match Setup::from_cli_args(&opts) {
        Ok((_, _, _, reloaded_config_without_layout, reloaded_config_options_without_layout)) => {
            *config_without_layout = reloaded_config_without_layout;
            *config_options_without_layout = reloaded_config_options_without_layout;
        },
        Err(e) => {
            log::error!("Failed to reload config: {}", e);
        },
    };
}

pub fn get_config_options_from_cli_args(opts: &CliArgs) -> Result<Options, String> {
    Setup::from_cli_args(&opts)
        .map(|(_, _, config_options, _, _)| config_options)
        .map_err(|e| e.to_string())
}

/// The config file this process was pointed at, for the commands that read a key from it by name.
static CONFIG_PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// Record the config file path. Only the first call counts.
pub(crate) fn record_config_path(path: Option<PathBuf>) {
    let _ = CONFIG_PATH.set(path);
}

/// fork addition: `zellij action send-message`, run by the client.
fn send_message(
    cli_action: &zellij_utils::cli::CliAction,
    own_session: Option<&str>,
    sessions: &[String],
    config: Option<&Config>,
    output_json: bool,
) -> i32 {
    let zellij_utils::cli::CliAction::SendMessage {
        to,
        reply_to,
        text,
        expire_s,
        wait,
        from,
        from_name,
        from_tab,
        from_person,
        receipt,
        json,
        ..
    } = cli_action
    else {
        return 1;
    };
    zellij_client::cli_client::start_send_message_client(
        &|| {
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            ))
        },
        own_session,
        sessions,
        zellij_client::cli_client::SendMessageRequest {
            to: to.clone(),
            reply_to: reply_to.clone(),
            text: text.clone(),
            expire_s: expire_s.unwrap_or_else(|| default_expire_s(config)),
            wait_s: *wait,
            from: from.clone(),
            from_name: from_name.clone(),
            from_tab: from_tab.clone(),
            from_person: from_person.then(|| {
                person_name(config.and_then(|config| config.options.person_name.as_deref()))
            }),
            // a session's own notice never asks for a receipt
            receipt: *receipt
                && !from
                    .as_deref()
                    .is_some_and(zellij_utils::agent_mail::is_session_sender),
            json: *json || output_json,
            // a session's own notice goes to an agent's pane, and never starts one where none runs
            default_harness: CONFIG_PATH
                .get()
                .cloned()
                .flatten()
                .and_then(default_harness)
                .filter(|_| {
                    !from
                        .as_deref()
                        .is_some_and(zellij_utils::agent_mail::is_session_sender)
                }),
            project_markers: zellij_utils::project::ProjectMarkers::load(
                CONFIG_PATH.get().cloned().flatten().as_deref(),
            ),
        },
    )
}

/// How long `send-message` holds a message that names no `--expire-s`: the config's
/// `agent_message_expire`, or `agent_mail::DEFAULT_EXPIRE_S`. This CLI runs on the receiving
/// machine, so that machine's config decides.
fn default_expire_s(config: Option<&Config>) -> u64 {
    config
        .and_then(|config| config.options.agent_message_expire.as_deref())
        .and_then(|value| zellij_utils::agent_mail::parse_expire(value).ok())
        .unwrap_or(zellij_utils::agent_mail::DEFAULT_EXPIRE_S)
}

/// fork addition: `send-message --host <host>`: the same command line, run by that machine's
/// zellij over ssh, as `zellij_message_agent` reaches another machine. Only a host in `remote_hosts` is
/// tried, and only once; ssh never asks for a password or a host key.
fn send_message_on_host(
    cli_action: &zellij_utils::cli::CliAction,
    session: Option<&str>,
    host: &str,
    output_json: bool,
) -> i32 {
    let path = CONFIG_PATH.get().cloned().flatten();
    let hosts = crate::mcp::remote::RemoteHosts::load(path.as_deref());
    let Some(remote) = hosts.find(host) else {
        eprintln!(
            "{} is not listed in remote_hosts in the config, so a message cannot be sent there.",
            host
        );
        return 2;
    };
    let mut text = None;
    if let zellij_utils::cli::CliAction::SendMessage { text: given, .. } = cli_action {
        if given == "-" {
            let mut read = String::new();
            if let Err(e) = std::io::Read::read_to_string(&mut std::io::stdin(), &mut read) {
                eprintln!("Could not read the message from stdin: {}", e);
                return 1;
            }
            text = Some(read);
        }
    }
    let Some(argv) = send_message_argv_for_host(cli_action, session, text, output_json) else {
        return 1;
    };
    let wait_s = match cli_action {
        zellij_utils::cli::CliAction::SendMessage { wait, .. } => wait.unwrap_or(0),
        _ => 0,
    };
    // ssh's connect timeout plus 15 s for that machine's `send-message`, which answers at once
    // unless `--wait` asks it to wait: 20 s at the defaults (`remote_hosts { connect_timeout }`)
    let timeout_s = hosts.timeouts.send_on_host_s().saturating_add(wait_s);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("Could not start the runtime that reaches {}: {}", host, e);
            return 1;
        },
    };
    let outcome = runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(timeout_s),
            crate::mcp::remote::run(remote, &argv),
        )
        .await
    });
    match outcome {
        Ok(Ok(outcome)) => {
            print!("{}", outcome.stdout);
            eprint!("{}", outcome.stderr);
            outcome.code
        },
        Ok(Err(message)) => {
            eprintln!("{}", message);
            1
        },
        Err(_) => {
            eprintln!(
                "{} did not answer within {} s; the message may or may not have been sent.",
                host, timeout_s
            );
            1
        },
    }
}

/// fork addition: `send-message --all-sessions --to <word>` with a bare word looks for it on every
/// searchable host as well as here (`crate::mcp::project_search`). `Ok(None)`: send here as asked.
/// `Ok(Some((host, to)))`: send to `to`, on `host` when it is another machine. `Err(code)`: refused,
/// and stderr says why.
///
/// A command another machine ran (`ZELLIJ_FLEET_HOP`) never searches, nor does a config with no
/// other searchable host.
fn search_the_fleet(
    cli_action: &zellij_utils::cli::CliAction,
    sessions: &[String],
) -> Result<Option<(Option<String>, String)>, i32> {
    use crate::mcp::project_search::{self, Decision, HostAnswer};
    use crate::mcp::remote::Target;
    let zellij_utils::cli::CliAction::SendMessage {
        to: Some(word),
        reply_to: None,
        host: None,
        from,
        ..
    } = cli_action
    else {
        return Ok(None);
    };
    // a session's own notice goes back to the pane it is about, on this machine
    let notice = from
        .as_deref()
        .is_some_and(zellij_utils::agent_mail::is_session_sender);
    if notice || project_search::is_hop() || !project_search::is_bare_word(word) {
        return Ok(None);
    }
    let path = CONFIG_PATH.get().cloned().flatten();
    let hosts = crate::mcp::remote::RemoteHosts::load(path.as_deref());
    let local = zellij_utils::shared::short_hostname();
    let remote = project_search::remote_targets(&hosts, local);
    if remote.is_empty() {
        return Ok(None);
    }
    let markers = zellij_utils::project::ProjectMarkers::load(path.as_deref());
    let here = zellij_client::cli_client::find_agent(
        &|| {
            Box::new(get_os_input(
                zellij_client::os_input_output::get_cli_client_os_input,
            ))
        },
        sessions,
        word,
        &markers,
        path.clone().and_then(default_harness).is_some(),
    );
    let here = match here {
        Ok(here) => here,
        // the local send says the same, and says it better
        Err(_) => return Ok(None),
    };
    // an exact handle, name or tab here is sent here at once: nothing elsewhere is asked
    let here = HostAnswer::Found(here);
    if project_search::settled_here(&here) {
        return Ok(None);
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => return Ok(None),
    };
    let local_name = hosts.local_name(local);
    let answers = runtime
        .block_on(project_search::search(
            (local_name.clone(), Target::Local, here),
            remote,
            word,
            std::sync::Arc::new(project_search::Ssh::default()),
            &crate::mcp::host_index::Store::user_dirs(),
            project_search::now_ms(),
        ))
        .answers;
    for line in project_search::skipped(&answers) {
        eprintln!("{}", line);
    }
    match project_search::decide(&answers, &local_name) {
        Decision::Send {
            host,
            to,
            picked,
            others,
        } => {
            eprintln!("picked {}", picked);
            if !others.is_empty() {
                eprintln!(
                    "also answers to '{}' (send to one with --to <session>/<handle> --host <host>):",
                    word
                );
                others.iter().for_each(|other| eprintln!("  {}", other));
            }
            let host = (host != local_name).then_some(host);
            Ok(Some((host, to)))
        },
        Decision::Refuse(message) => {
            eprintln!("{}", message);
            Err(2)
        },
        Decision::Nothing(lines) => {
            lines.iter().for_each(|line| eprintln!("{}", line));
            Ok(None)
        },
    }
}

/// The command line `send-message --host` runs on the other machine: the same flags, without
/// `--host`. A `--to` with no `--session` looks for the target in every session there, as
/// `zellij_message_agent` does. `text` replaces a `-` that was read from stdin here.
fn send_message_argv_for_host(
    cli_action: &zellij_utils::cli::CliAction,
    session: Option<&str>,
    text: Option<String>,
    output_json: bool,
) -> Option<Vec<String>> {
    let zellij_utils::cli::CliAction::SendMessage {
        to,
        reply_to,
        text: given,
        expire_s,
        wait,
        from,
        from_name,
        from_tab,
        from_person,
        receipt,
        all_sessions,
        json,
        ..
    } = cli_action
    else {
        return None;
    };
    let mut argv: Vec<String> = Vec::new();
    if let Some(session) = session {
        argv.extend(["--session".to_owned(), session.to_owned()]);
    }
    argv.extend(["action".to_owned(), "send-message".to_owned()]);
    let pairs = [
        ("--to", to.clone()),
        ("--reply-to", reply_to.clone()),
        ("--expire-s", expire_s.map(|s| s.to_string())),
        ("--wait", wait.map(|s| s.to_string())),
        ("--from", from.clone()),
        ("--from-name", from_name.clone()),
        ("--from-tab", from_tab.clone()),
    ];
    for (flag, value) in pairs {
        if let Some(value) = value {
            argv.extend([flag.to_owned(), value]);
        }
    }
    if *from_person {
        argv.push("--from-person".to_owned());
    }
    if *receipt {
        argv.push("--receipt".to_owned());
    }
    if *all_sessions || (session.is_none() && to.is_some()) {
        argv.push("--all-sessions".to_owned());
    }
    if *json || output_json {
        argv.push("--json".to_owned());
    }
    argv.push("--".to_owned());
    argv.push(text.unwrap_or_else(|| given.clone()));
    Some(argv)
}

/// The name `send-message --from-person` gives the person: the config's `person_name`, or `user`.
fn person_name(configured: Option<&str>) -> String {
    configured
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("user")
        .to_owned()
}

/// The config's `default_harness "<name>"`: the coding agent `send-message` starts in a target tab
/// or pane that runs none. Read from the file by name, as the MCP server reads `remote_hosts`, so
/// the client needs no option of its own for it. Absent, unreadable or not one string: `None`, and
/// `send-message` refuses an agentless target as before.
fn default_harness(config_path: PathBuf) -> Option<String> {
    let text = std::fs::read_to_string(config_path).ok()?;
    default_harness_in(&text)
}

pub(crate) fn default_harness_in(config: &str) -> Option<String> {
    let document: kdl::KdlDocument = config.parse().ok()?;
    let value = document.get("default_harness")?.entries().first()?.value();
    value
        .as_string()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod send_message_on_host_tests {
    use super::send_message_argv_for_host;
    use zellij_utils::cli::CliAction;

    fn send(to: &str, text: &str) -> CliAction {
        CliAction::SendMessage {
            to: Some(to.to_owned()),
            reply_to: None,
            text: text.to_owned(),
            expire_s: None,
            wait: None,
            from: Some("boxb/-/zellij".to_owned()),
            from_name: Some("zellij".to_owned()),
            from_tab: None,
            from_person: false,
            receipt: false,
            all_sessions: false,
            host: Some("boxa".to_owned()),
            json: true,
        }
    }

    #[test]
    fn the_other_machine_runs_the_same_flags_without_host() {
        assert_eq!(
            send_message_argv_for_host(
                &send("brisk-heron", "--looks like a flag"),
                Some("work"),
                None,
                false
            )
            .unwrap(),
            [
                "--session",
                "work",
                "action",
                "send-message",
                "--to",
                "brisk-heron",
                "--from",
                "boxb/-/zellij",
                "--from-name",
                "zellij",
                "--json",
                "--",
                "--looks like a flag",
            ]
        );
        // no session: the target is looked for in every session there. An unset --expire-s stays
        // unset, so that machine's config decides it; a set one goes along
        let mut action = send("develop", "-");
        if let CliAction::SendMessage { expire_s, .. } = &mut action {
            *expire_s = Some(0);
        }
        assert_eq!(
            send_message_argv_for_host(&action, None, Some("read".into()), false).unwrap(),
            [
                "action",
                "send-message",
                "--to",
                "develop",
                "--expire-s",
                "0",
                "--from",
                "boxb/-/zellij",
                "--from-name",
                "zellij",
                "--all-sessions",
                "--json",
                "--",
                "read",
            ]
        );
    }
}

#[cfg(test)]
mod default_harness_tests {
    use super::default_harness_in;

    #[test]
    fn the_key_is_one_string_and_anything_else_is_none() {
        assert_eq!(
            default_harness_in("default_harness \"claude\"\n"),
            Some("claude".to_owned())
        );
        assert_eq!(default_harness_in("default_shell \"zsh\"\n"), None);
        assert_eq!(default_harness_in("default_harness \"\"\n"), None);
        assert_eq!(default_harness_in("default_harness 3\n"), None);
        assert_eq!(default_harness_in("default_harness {\n"), None);
    }
}

#[cfg(test)]
mod person_name_tests {
    use super::person_name;

    #[test]
    fn the_person_is_the_configured_name_or_user() {
        assert_eq!(person_name(Some("Sam")), "Sam");
        assert_eq!(person_name(Some("  ")), "user");
        assert_eq!(person_name(None), "user");
    }
}
