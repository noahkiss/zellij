        // this server searches the fleet itself; the commands it runs never search again
        .env(super::project_search::HOP_ENV, "1")
        // a restart outlives any request deadline, and this server dies with the agent it may be
        // restarting: it always runs detached, in a floating pane of its own
        "zellij_restart_agent" => {
            let mode = match args.required("mode")?.as_str() {
                "fresh" => "--fresh",
                "resume" => "--resume",
                other => {
                    return Err(format!("`mode` must be fresh or resume, not `{}`.", other));
                },
            };
            if mode == "--resume" && args.string("seed").is_some() {
                return Err(
                    "`seed` is the first prompt of a new session: pass it with mode=fresh."
                        .to_owned(),
                );
            }
            let mut rest = vec![
                "action".to_owned(),
                "agent-restart".to_owned(),
                flag_value("--pane", &args.required("pane")?),
                mode.to_owned(),
                "--detach".to_owned(),
                "--json".to_owned(),
            ];
            for (param, flag) in [
                ("before", "--before"),
                ("expect_file", "--expect-file"),
                ("seed", "--seed"),
                ("launch", "--launch"),
                ("timeout", "--timeout"),
            ] {
                if let Some(value) = args.string(param) {
                    rest.push(flag_value(flag, &value));
                }
            }
            Ok(scoped(rest))
        },
/// The session an unqualified tool call is about: whatever this server was started inside, by its
/// current name, so a `rename-session` is followed.
    zellij_utils::sessions::own_session_name().filter(|name| !name.is_empty())
    #[test]
    fn a_restart_always_runs_detached_and_passes_only_what_was_given() {
        assert_eq!(
            line(
                "zellij_restart_agent",
                json!({"pane": "sunny-otter", "mode": "resume"}),
                Some("work")
            ),
            "-s work action agent-restart --pane=sunny-otter --resume --detach --json"
        );
        assert_eq!(
            line(
                "zellij_restart_agent",
                json!({
                    "pane": "sunny-otter",
                    "mode": "fresh",
                    "before": "write a hand-off",
                    "expect_file": "/notes/handoff.md",
                    "seed": "Read /notes/handoff.md",
                    "timeout": "5m",
                }),
                None
            ),
            "action agent-restart --pane=sunny-otter --fresh --detach --json \
             --before=write a hand-off --expect-file=/notes/handoff.md \
             --seed=Read /notes/handoff.md --timeout=5m"
        );
        assert!(
            refusal("zellij_restart_agent", json!({"pane": "sunny-otter"}))
                .contains("`mode` is required")
        );
        assert!(refusal(
            "zellij_restart_agent",
            json!({"pane": "x", "mode": "refresh"})
        )
        .contains("fresh or resume"));
        assert!(refusal("zellij_restart_agent", json!({"mode": "fresh"}))
            .contains("`pane` is required"));
        assert!(refusal(
            "zellij_restart_agent",
            json!({"pane": "x", "mode": "resume", "seed": "hi"})
        )
        .contains("mode=fresh"));
    }

