pub mod commands;
mod double_click;
#[cfg(target_os = "macos")]
mod macos_app;
mod mcp;
mod new_pane_default;
mod pane_default;
mod session_commands;
mod session_doctor_command;
mod session_doctor_grants;
#[cfg(target_os = "linux")]
mod session_doctor_linux;
#[cfg(target_os = "macos")]
mod session_doctor_macos;
mod session_doctor_probe;
mod session_relaunch;
#[cfg(test)]
mod tests;

use zellij_utils::{
    cli::{CliAction, CliArgs, Command, Sessions, TerminalArgs},
    cli_surface::parse_cli_args,
    consts::{create_config_and_cache_folders, VERSION},
    data::UnblockCondition,
    distribution::set_distribution,
    envs,
    input::config::Config,
    logging::*,
    sessions::KillWait,
    setup::Setup,
    shared::web_server_base_url_from_config,
};

pub use zellij_utils::distribution::{Distribution, DistributionLayout, DistributionPlugin};

/// Run Zellij as the given distribution.
///
/// A distribution bundles its own plugins, configuration and layouts into the executable. Its
/// plugins are referenced as `zellij:<name>`, are loaded from memory rather than from disk, and
/// are not subject to the plugin permission system, exactly as Zellij's own builtin plugins are.
///
/// Must be called at most once, before anything else in the process reads configuration.
pub fn run(distribution: Distribution) {
    if let Err(e) = set_distribution(distribution) {
        eprintln!("Failed to start: {}", e);
        std::process::exit(2);
    }
    main()
}

/// Run stock Zellij
pub fn run_zellij() {
    main()
}

pub(crate) fn socket_dir_override(opts: &CliArgs) -> Option<&std::path::Path> {
    match opts.command.as_ref() {
        Some(Command::Terminal(TerminalArgs {
            socket_dir: Some(socket_dir),
            ..
        })) => Some(socket_dir.as_path()),
        _ => None,
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    let login_environment_problem = macos_app::adopt_login_environment();
    configure_logger();
    create_config_and_cache_folders();
    #[cfg(target_os = "macos")]
    if let Some(problem) = login_environment_problem {
        log::warn!("{}", problem);
    }
    let opts = double_click::reroute(parse_cli_args());
    // the flag is the variable for this process, so one check reads both, and every zellij this
    // process runs - `zellij mcp`'s children, local or over ssh - inherits it
    if opts.strict_version {
        std::env::set_var(zellij_utils::session_lifecycle::STRICT_VERSION_ENV, "1");
    }
    if let Some(socket_dir) = socket_dir_override(&opts) {
        std::env::set_var(zellij_utils::envs::SOCKET_DIR_ENV_KEY, socket_dir);
    }

    if let Some(Command::Setup(ref setup)) = opts.command {
        if setup.runs_setup_actions() {
            commands::run_setup_actions(setup, &opts);
            std::process::exit(0);
        }
    }

    if let Some(Command::Terminal(terminal_args)) = opts.command.clone() {
        commands::start_terminal(terminal_args, opts);
        std::process::exit(0);
    }

    {
        let config = Config::try_from(&opts).ok();
        // every reader of the harness table in this process - list-agents, agent-restart, a
        // restart's relaunch - reads the config's `harness` blocks over the built-in rows
        if let Some(rows) = config.as_ref().and_then(|c| c.options.harnesses.as_deref()) {
            zellij_utils::harness_config::install(rows);
        }
        // `send-message` reads `default_harness` from the config file by name
        commands::record_config_path(Config::config_file_path(&opts));
        if let Some(Command::Sessions(Sessions::ListAgents {
            json,
            report_withheld: _,
            all_sessions,
        })) = opts.command
        {
            commands::send_action_to_session(
                CliAction::ListAgents {
                    json,
                    report_withheld: false,
                    all_sessions,
                },
                opts.session,
                config,
                json,
            );
            std::process::exit(0);
        }
        if let Some(Command::Action {
            json,
            now,
            action: cli_action,
        }) = opts.command
        {
            // fork addition: `action --now` rides on every action this process sends
            zellij_utils::ipc::set_focus_now(now);
            commands::send_action_to_session(*cli_action, opts.session, config, json);
            std::process::exit(0);
        }
        if let Some(Command::Subscribe(subscribe_cli)) = opts.command {
            commands::subscribe_to_session(subscribe_cli, opts.session, config);
            std::process::exit(0);
        }
        if let Some(Command::Events(events_cli)) = opts.command {
            commands::stream_session_events(events_cli, opts.session);
            std::process::exit(0);
        }
        if let Some(Command::Prompt(prompt_cli)) = opts.command {
            commands::prompt_in_session(prompt_cli, opts.session, config);
        }
        if let Some(Command::Sessions(Sessions::Run {
            command,
            direction,
            cwd,
            floating,
            in_place,
            close_replaced_pane,
            name,
            close_on_exit,
            start_suspended,
            notify,
            x,
            y,
            width,
            height,
            pinned,
            stacked,
            blocking,
            block_until_exit_success,
            block_until_exit_failure,
            block_until_exit,
            near_current_pane,
            no_focus,
            focus,
            now,
            borderless,
            border_style,
            tab_id,
            ready,
        })) = opts.command
        {
            // fork addition: `--now` rides on the action this sends
            zellij_utils::ipc::set_focus_now(now);
            let cwd = cwd.or_else(|| std::env::current_dir().ok());
            let skip_plugin_cache = false; // N/A for this action

            // Compute the unblock condition
            let unblock_condition = if block_until_exit_success {
                Some(UnblockCondition::OnExitSuccess)
            } else if block_until_exit_failure {
                Some(UnblockCondition::OnExitFailure)
            } else if block_until_exit {
                Some(UnblockCondition::OnAnyExit)
            } else {
                None
            };

            let command_cli_action = CliAction::NewPane {
                command,
                plugin: None,
                direction,
                cwd,
                floating,
                in_place,
                close_replaced_pane,
                pane_id: None,
                name,
                close_on_exit,
                start_suspended,
                notify,
                configuration: None,
                skip_plugin_cache,
                x,
                y,
                width,
                height,
                pinned,
                stacked,
                blocking,
                block_until_exit_success: false,
                block_until_exit_failure: false,
                block_until_exit: false,
                unblock_condition,
                new_tab: None,
                in_tab: None,
                near: None,
                ready,
                near_current_pane,
                no_focus,
                focus,
                borderless,
                border_style,
                tab_id,
            };
            commands::send_action_to_session(command_cli_action, opts.session, config, false);
            std::process::exit(0);
        }
        if let Some(Command::Sessions(Sessions::Plugin {
            url,
            floating,
            in_place,
            close_replaced_pane,
            configuration,
            skip_plugin_cache,
            x,
            y,
            width,
            height,
            pinned,
            no_focus,
            focus,
            now,
            borderless,
            border_style,
            tab_id,
        })) = opts.command
        {
            // fork addition: `--now` rides on the action this sends
            zellij_utils::ipc::set_focus_now(now);
            let cwd = None;
            let stacked = false;
            let blocking = false;
            let unblock_condition = None;
            let command_cli_action = CliAction::NewPane {
                command: vec![],
                plugin: Some(url),
                direction: None,
                cwd,
                floating,
                in_place,
                close_replaced_pane,
                pane_id: None,
                name: None,
                close_on_exit: false,
                start_suspended: false,
                notify: false,
                configuration,
                skip_plugin_cache,
                x,
                y,
                width,
                height,
                pinned,
                stacked,
                blocking,
                block_until_exit_success: false,
                block_until_exit_failure: false,
                block_until_exit: false,
                unblock_condition,
                new_tab: None,
                in_tab: None,
                near: None,
                near_current_pane: false,
                no_focus,
                focus,
                ready: Default::default(),
                borderless,
                border_style,
                tab_id,
            };
            commands::send_action_to_session(command_cli_action, opts.session, config, false);
            std::process::exit(0);
        }
        if let Some(Command::Sessions(Sessions::Edit {
            file,
            direction,
            line_number,
            floating,
            in_place,
            close_replaced_pane,
            cwd,
            x,
            y,
            width,
            height,
            pinned,
            near_current_pane,
            no_focus,
            borderless,
            border_style,
            tab_id,
            ready,
        })) = opts.command
        {
            let mut file = file;
            let cwd = cwd.or_else(|| std::env::current_dir().ok());
            if file.is_relative() {
                if let Some(cwd) = cwd.as_ref() {
                    file = cwd.join(file);
                }
            }
            let command_cli_action = CliAction::Edit {
                file,
                direction,
                line_number,
                floating,
                in_place,
                close_replaced_pane,
                cwd,
                x,
                y,
                width,
                height,
                pinned,
                near_current_pane,
                no_focus,
                borderless,
                border_style,
                tab_id,
                ready,
            };
            commands::send_action_to_session(command_cli_action, opts.session, config, false);
            std::process::exit(0);
        }
        if let Some(Command::Sessions(Sessions::Pipe {
            name,
            payload,
            args,
            plugin,
            plugin_configuration,
            timeout,
        })) = opts.command
        {
            let command_cli_action = CliAction::Pipe {
                name,
                payload,
                args,
                plugin,
                plugin_configuration,
                timeout,

                force_launch_plugin: false,
                skip_plugin_cache: false,
                floating_plugin: None,
                in_place_plugin: None,
                plugin_cwd: None,
                plugin_title: None,
                popup: None,
                popup_no_focus: false,
                popup_capture_all_keys: false,
                popup_outside_click: None,
            };
            commands::send_action_to_session(command_cli_action, opts.session, config, false);
            std::process::exit(0);
        }
    }

    if let Some(Command::Sessions(Sessions::ListSessions {
        no_formatting,
        short,
        reverse,
        json,
    })) = opts.command
    {
        commands::list_sessions(no_formatting, short, reverse, json);
    } else if let Some(Command::Sessions(Sessions::ListAliases)) = opts.command {
        commands::list_aliases(opts);
    } else if let Some(Command::Sessions(Sessions::Watch { ref session_name })) = opts.command {
        commands::watch_session(session_name.clone(), opts);
    } else if let Some(Command::Sessions(Sessions::Snapshot(snapshot_cli))) = opts.command.clone() {
        commands::snapshot_command(snapshot_cli, opts);
    } else if let Some(Command::Sessions(Sessions::Mcp { session })) = opts.command.clone() {
        // the protocol owns stdout from here on, and the server never returns until the client
        // goes away
        // the config file is read by the server for its `remote_hosts` block, and nothing else
        let config_path = Config::config_file_path(&opts);
        std::process::exit(mcp::start(session, config_path));
    } else if let Some(Command::Sessions(Sessions::Session(session_cli))) = opts.command.clone() {
        session_commands::session_lifecycle_command(session_cli, opts);
    } else if let Some(Command::Sessions(Sessions::KillAllSessions {
        yes,
        no_wait,
        wait_timeout,
    })) = opts.command
    {
        commands::kill_all_sessions(yes, KillWait::from_cli(no_wait, wait_timeout));
    } else if let Some(Command::Sessions(Sessions::KillSession {
        ref target_session,
        no_wait,
        wait_timeout,
        yes,
    })) = opts.command
    {
        commands::kill_session(
            target_session,
            KillWait::from_cli(no_wait, wait_timeout),
            yes,
        );
    } else if let Some(Command::Sessions(Sessions::DeleteAllSessions {
        yes,
        force,
        no_wait,
        wait_timeout,
    })) = opts.command
    {
        commands::delete_all_sessions(yes, force, KillWait::from_cli(no_wait, wait_timeout), &opts);
    } else if let Some(Command::Sessions(Sessions::DeleteSession {
        ref target_session,
        force,
        no_wait,
        wait_timeout,
        yes,
    })) = opts.command
    {
        commands::delete_session(
            target_session,
            force,
            KillWait::from_cli(no_wait, wait_timeout),
            &opts,
            yes,
        );
    } else if let Some(path) = opts.server {
        commands::start_server(path, opts.debug);
    } else if opts.layout.is_some() || opts.layout_string.is_some() {
        if let Some(session_name) = opts
            .session
            .as_ref()
            .cloned()
            .or_else(|| commands::session_of_this_pane(commands::PANE_SESSION_ENDED_EXIT_CODE))
            .or_else(|| envs::get_session_name().ok())
        {
            let config = Config::try_from(&opts).ok();
            let options = Setup::from_cli_args(&opts).ok().map(|r| r.2);
            let new_layout_cli_action = CliAction::NewTab {
                layout: opts.layout.clone(),
                layout_string: opts.layout_string.clone(),
                layout_dir: options.as_ref().and_then(|o| o.layout_dir.clone()),
                name: None,
                cwd: options.as_ref().and_then(|o| o.default_cwd.clone()),
                initial_command: vec![],
                initial_plugin: None,
                close_on_exit: Default::default(),
                start_suspended: Default::default(),
                block_until_exit_success: false,
                block_until_exit_failure: false,
                block_until_exit: false,
                no_focus: false,
                focus: false,
                ready: Default::default(),
            };
            commands::send_action_to_session(
                new_layout_cli_action,
                Some(session_name),
                config,
                false,
            );
        } else {
            commands::start_client(opts);
        }
    } else if let Some(layout_for_new_session) = &opts.new_session_with_layout {
        let mut opts = opts.clone();
        opts.new_session_with_layout = None;
        opts.layout = Some(layout_for_new_session.clone());
        commands::start_client(opts);
    } else if let Some(Command::Web(web_opts)) = &opts.command {
        if web_opts.get_start() {
            let daemonize = web_opts.daemonize;
            commands::start_web_server(
                opts.clone(),
                daemonize,
                web_opts.ip,
                web_opts.port,
                web_opts.cert.clone(),
                web_opts.key.clone(),
                web_opts.server_startup_timeout,
            );
        } else if web_opts.stop {
            match commands::stop_web_server() {
                Ok(()) => {
                    println!("Stopped web server.");
                },
                Err(e) => {
                    eprintln!("Failed to stop web server: {}", e);
                    std::process::exit(2)
                },
            }
        } else if web_opts.status {
            let mut config_options = commands::get_config_options_from_cli_args(&opts)
                .expect("Can't find config options");
            if let Some(ip) = web_opts.ip {
                config_options.web_server_ip = Some(ip);
            }
            if let Some(port) = web_opts.port {
                config_options.web_server_port = Some(port);
            }
            let web_server_base_url = web_server_base_url_from_config(config_options);
            match commands::web_server_status(&web_server_base_url, web_opts.timeout) {
                Ok(version) => {
                    let version = version.trim();
                    println!(
                        "Web server online with version: {}. Checked: {}",
                        version, web_server_base_url
                    );
                    if version != VERSION {
                        println!("");
                        println!(
                            "Note: this version differs from the current Zellij version: {}.",
                            VERSION
                        );
                        println!("Consider stopping the server with: zellij web --stop");
                        println!("And then restarting it with: zellij web --start");
                    }
                },
                Err(_e) => {
                    println!("Web server is offline, checked: {}", web_server_base_url);
                },
            }
        } else if web_opts.create_token {
            let read_only = false;
            match commands::create_auth_token(web_opts.token_name.clone(), read_only) {
                Ok(token_and_name) => {
                    println!("Created token successfully");
                    println!("");
                    println!("{}", token_and_name);
                },
                Err(e) => {
                    eprintln!("Failed to create token: {}", e);
                    std::process::exit(2)
                },
            }
        } else if web_opts.create_read_only_token {
            let read_only = true;
            match commands::create_auth_token(web_opts.token_name.clone(), read_only) {
                Ok(token_and_name) => {
                    println!("Created token successfully");
                    println!("");
                    println!("{}", token_and_name);
                },
                Err(e) => {
                    eprintln!("Failed to create token: {}", e);
                    std::process::exit(2)
                },
            }
        } else if let Some(token_name_to_revoke) = &web_opts.revoke_token {
            match commands::revoke_auth_token(token_name_to_revoke) {
                Ok(revoked) => {
                    if revoked {
                        println!("Successfully revoked token.");
                    } else {
                        eprintln!("Token by that name does not exist.");
                        std::process::exit(2)
                    }
                },
                Err(e) => {
                    eprintln!("Failed to revoke token: {}", e);
                    std::process::exit(2)
                },
            }
        } else if web_opts.revoke_all_tokens {
            match commands::revoke_all_auth_tokens() {
                Ok(_) => {
                    println!("Successfully revoked all auth tokens");
                },
                Err(e) => {
                    eprintln!("Failed to revoke all auth tokens: {}", e);
                    std::process::exit(2)
                },
            }
        } else if web_opts.list_tokens {
            match commands::list_auth_tokens() {
                Ok(token_list) => {
                    for item in token_list {
                        println!("{}", item);
                    }
                },
                Err(e) => {
                    eprintln!("Failed to list tokens: {}", e);
                    std::process::exit(2)
                },
            }
        }
    } else {
        commands::start_client(opts);
    }
}
