            resume_agents,
            no_resume_agents,
            quit_agents,
            let relaunch = RestartRelaunch {
                relaunch: relaunch_choice(resume_agents, no_resume_agents, fresh, &opts),
                quit_agents,
                restore_named: restore.is_some(),
            };
                relaunch,
    let log_file = zellij_utils::consts::ZELLIJ_STATE_DIR.join("restart.log");
    let relaunch = zellij_utils::agent_relaunch::relaunch_wanted(
        None,
        session_service::configured_restart_resume_agents(configured_extras(opts).as_ref()),
    );
    if relaunch {
        crate::session_relaunch::request_relaunch(name, "upgrade", Some(&log_file));
    } else {
        crate::session_relaunch::report_off(
            name,
            "session_service { restart_resume_agents false }",
            Some(&log_file),
        );
    }
    if restored.is_ok() {
        // This tick's `up` holds the up lock further up the stack, and is about to exit. The
        // relaunch runs outside it: given up here, it is not held across a minute of relaunching.
        #[cfg(unix)]
        zellij_utils::session_lifecycle::hand_over_up_lock(name);
        crate::session_relaunch::drive(name, Some(&log_file));
    } else {
        let _ = std::fs::remove_file(crate::session_relaunch::request_path(name));
    }
    let up_lock = lock_up(name);
    // A graceful shutdown (a reboot, a logout, a unit stop) left the agents it ended to be
    // relaunched. Taken before the server starts, because a server that starts with the request
    // still in place discards it. A `--fresh` session restores no agent, so it leaves the request
    // for that server to discard.
    let shutdown_request = match shape {
        UpShape::Fresh => None,
        UpShape::Resume | UpShape::Snapshot(_) => {
            crate::session_relaunch::take_shutdown_request(name)
        },
    };
    let relaunch_wanted = zellij_utils::agent_relaunch::relaunch_wanted(
        None,
        session_service::configured_restart_resume_agents(configured_extras(opts).as_ref()),
    );

    if let Some(request) = shutdown_request {
        relaunch_after_a_shutdown(name, request, up_lock, relaunch_wanted);
    }
/// The `up` that restored a session a graceful shutdown ended: relaunch the agents it ended, as a
/// restart does, unless `session_service { restart_resume_agents false }` says not to. Run with
/// the up lock given up: a relaunch takes a minute or more, and the watchdog's next tick and the
/// operator's own commands must not wait behind it.
fn relaunch_after_a_shutdown(
    name: &str,
    request: crate::session_relaunch::RelaunchRequest,
    up_lock: Option<zellij_utils::session_lifecycle::UpLock>,
    wanted: bool,
) {
    let log_file = zellij_utils::consts::ZELLIJ_STATE_DIR.join("restart.log");
    if !wanted {
        crate::session_relaunch::report_off(
            name,
            "session_service { restart_resume_agents false }",
            Some(&log_file),
        );
        return;
    }
    drop(up_lock);
    crate::session_relaunch::drive_request(name, request, Some(&log_file));
}

/// What a `session restart` does about the agents it restores.
struct RestartRelaunch {
    /// `Ok` to relaunch them, `Err` with the reason it does not.
    relaunch: Result<(), String>,
    /// `--quit-agents`: ask each agent to exit before the teardown.
    quit_agents: bool,
    /// `--restore <ID>` named the snapshot to come back from.
    restore_named: bool,
}

/// Whether this restart relaunches the agents it restores: the command line, then the config,
/// then on. A `--fresh` restart restores no agent to relaunch.
fn relaunch_choice(
    resume_agents: bool,
    no_resume_agents: bool,
    fresh: bool,
    opts: &CliArgs,
) -> Result<(), String> {
    if fresh {
        return Err("a --fresh restart restores no agent".to_owned());
    }
    let config =
        session_service::configured_restart_resume_agents(configured_extras(opts).as_ref());
    relaunch_choice_of(resume_agents, no_resume_agents, config)
}

/// [`relaunch_choice`] for a restart that restores, given the config's answer.
fn relaunch_choice_of(
    resume_agents: bool,
    no_resume_agents: bool,
    config: Option<bool>,
) -> Result<(), String> {
    let command_line = match (resume_agents, no_resume_agents) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        _ => None,
    };
    if zellij_utils::agent_relaunch::relaunch_wanted(command_line, config) {
        Ok(())
    } else if command_line == Some(false) {
        Err("--no-resume-agents".to_owned())
    } else {
        Err("session_service { restart_resume_agents false }".to_owned())
    }
}

fn restart(
    name: &str,
    shape: UpShape,
    wait_timeout: u64,
    relaunch: RestartRelaunch,
    opts: &CliArgs,
) -> ! {
    let restart_lock = lock_up(name);
    // Asked before anything is quit: the agents the session holds now are the ones to relaunch.
    match &relaunch.relaunch {
        Ok(()) => crate::session_relaunch::request_relaunch(name, "restart", None),
        Err(why) => crate::session_relaunch::report_off(name, why, None),
    }
    let mut shape = shape;
    if relaunch.quit_agents {
        match crate::session_relaunch::quit_agents_keeping_shape(
            name,
            &crate::commands::snapshot_settings(opts),
        ) {
            // the teardown archives the session as it is then, its agents gone: the shape saved
            // before they quit is the one to come back from, unless `--restore` named another
            Ok(id) if !relaunch.restore_named => shape = UpShape::Snapshot(id),
            Ok(_) => {},
            Err(why) => {
                eprintln!(
                    "session restart --quit-agents: {}; nothing was quit or torn down",
                    why
                );
                let _ = std::fs::remove_file(crate::session_relaunch::request_path(name));
                process::exit(1);
            },
        }
    }

    let restored = restart_in_place(name, shape, wait_timeout, opts);
    // The relaunch runs after the restart's hold on the up lock is given up: it takes a minute or
    // more, and the operator's own `up` and `restart` must not wait behind it.
    drop(restart_lock);
    if restored.is_ok() {
        crate::session_relaunch::drive(name, None);
    } else {
        let _ = std::fs::remove_file(crate::session_relaunch::request_path(name));
    }
    process::exit(match restored {
        Ok(()) => 0,
        Err(()) => 1,
    });
fn restart(
    name: &str,
    shape: UpShape,
    wait_timeout: u64,
    _relaunch: RestartRelaunch,
    opts: &CliArgs,
) -> ! {
#[cfg(not(unix))]
    /// `--resume-agents` and `--no-resume-agents` override the config for one run and refuse
    /// each other; `--quit-agents` refuses `--fresh`, which restores no agent to relaunch.
    #[test]
    fn the_relaunch_flags_parse_and_refuse_each_other() {
        use clap::Parser;
        use zellij_utils::cli::on_big_stack;

        let parse =
            |args: &'static [&'static str]| on_big_stack(move || CliArgs::try_parse_from(args));
        let flags = |args: &'static [&'static str]| match parse(args).unwrap().command {
            Some(Command::Sessions(Sessions::Session(SessionLifecycleCli::Restart {
                resume_agents,
                no_resume_agents,
                quit_agents,
                ..
            }))) => (resume_agents, no_resume_agents, quit_agents),
            other => panic!("expected `session restart`, got {:?}", other),
        };
        let restart = |flag: &'static str| -> &'static [&'static str] {
            match flag {
                "" => &["zellij", "session", "restart", "w"],
                "--resume-agents" => &["zellij", "session", "restart", "w", "--resume-agents"],
                "--no-resume-agents" => {
                    &["zellij", "session", "restart", "w", "--no-resume-agents"]
                },
                _ => &["zellij", "session", "restart", "w", "--quit-agents"],
            }
        };
        assert_eq!(flags(restart("")), (false, false, false));
        assert_eq!(flags(restart("--resume-agents")), (true, false, false));
        assert_eq!(flags(restart("--no-resume-agents")), (false, true, false));
        assert_eq!(flags(restart("--quit-agents")), (false, false, true));
        assert!(parse(&[
            "zellij",
            "session",
            "restart",
            "w",
            "--resume-agents",
            "--no-resume-agents",
        ])
        .is_err());
        assert!(parse(&[
            "zellij",
            "session",
            "restart",
            "w",
            "--quit-agents",
            "--fresh",
        ])
        .is_err());
    }

    #[test]
    fn a_relaunch_flag_beats_the_config_and_the_default_is_on() {
        assert_eq!(relaunch_choice_of(false, false, None), Ok(()));
        assert!(relaunch_choice_of(false, false, Some(false))
            .unwrap_err()
            .contains("restart_resume_agents false"));
        assert_eq!(relaunch_choice_of(true, false, Some(false)), Ok(()));
        assert_eq!(
            relaunch_choice_of(false, true, Some(true)),
            Err("--no-resume-agents".to_owned())
        );
        assert_eq!(relaunch_choice_of(false, false, Some(true)), Ok(()));
    }

