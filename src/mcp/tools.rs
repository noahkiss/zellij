//! The eight tools, and the half of each one that is generated rather than written.
//! Eight, not one per verb. `zellij action` has eighty-seven of those, and a surface nobody can
               pane, cwd, host and project (by project_markers; a worktree names its repo), and per pane what \
               running claude, opencode, codex, pi or agy, each with a live name (Claude only for now), \
               opencode, agy, or an agent that has not been sent a message yet, the call misses and \
        reports: &["action send-message", "action message-cancel"],
               reached the pane in the quiet window (5 seconds unless the receiving machine's \
               agent_message_quiet says otherwise). Otherwise it holds the message and tries \
               expire_s, or when you give none, after the receiving machine's configured \
               default (agent_message_expire, 30 minutes unset); you then get a notice from \
               zellij, in another session or on another machine too. receipt=true asks for a \
               one-line notice from zellij when a held message is delivered; a message delivered \
               at once gets none, since this call already says delivered. A receipt costs you a \
               turn when it arrives, so ask only when the timing matters; `zellij action \
               message-status <id>` in that session polls instead. A message that lands late \
               tells the receiver how long ago it was queued. Refused means not sent: not_agent, no_state, or a target that named no \
               agent or several, with the candidates listed. The receiver reads, with your text, \
               an envelope that names you and the message id; it answers with reply_to=<id>. A \
               Claude Code receiver gets a cross-session message, shown collapsed when your text \
               is one short line. An OpenCode receiver whose server the session finds gets the \
               message through that server instead, whole and at once (via opencode-api), shown \
               as one line. A message whose paste passes 600 characters arrives as a \
               one-line stub, its first line and a note; the receiver reads the whole text with \
               `zellij action message-show <id>` in its shell. cancel=<id> takes back a message \
               still queued, with session=<host/session> from its record when that is not your \
               own session. A \
                describe: "Who gets it: a pane handle, then an agent or tab name, then a \
                           project (the repo a pane works in), optionally after host/ and \
                           session/: boxa/develop, boxa/work/develop. With no session, every \
                           session on that machine is searched. A bare word that is not a \
                           handle, agent name or tab here is looked for on every host in \
                           remote_hosts too, from each host's cached index where it is fresh; \
                           a host that timed out lately is skipped. A handle, name or tab must \
                           match one agent; several matches in one project or on several hosts \
                           are a pick, and the answer names the others as to=host/handle. \
                           Required unless reply_to.",
                required: false,
                describe: "The message. Newlines are kept; it is sent as one paste. Required \
                           unless cancel.",
                describe: "The id of a message you received, from its envelope. Without `to`, \
                describe: "Seconds a held message waits before it expires. 0 means deliver now \
                           or not at all. Leave it out to use the receiving machine's configured \
                           default.",
                default: None,
            ParamSpec {
                name: "from_person",
                kind: ParamKind::Bool,
                required: false,
                from: Some(("action send-message", "--from-person")),
                describe: "Set it only when the text is the person's own words or request, which \
                           you relay for them: the receiver is told it comes directly from that \
                           person, by name. Never set it for your own messages.",
                default: None,
            },
            ParamSpec {
                name: "receipt",
                kind: ParamKind::Bool,
                required: false,
                from: Some(("action send-message", "--receipt")),
                describe: "Be told, by a one-line notice from zellij, when a message that was \
                           held is delivered. It costs you a turn; leave it out unless the \
                           timing matters. A message delivered at once gets no receipt.",
                default: None,
            },
            ParamSpec {
                name: "cancel",
                kind: ParamKind::Str,
                required: false,
                from: Some(("action message-cancel", "id")),
                describe: "Take back a message you sent that is still queued, by the id in its \
                           record; it is never typed in. Pass it alone, with `session` set to the \
                           record's host/session when the message is held in another session. A \
                           delivered or expired message cannot be cancelled.",
                default: None,
            },
    ToolSpec {
        name: "zellij_restart_agent",
        summary: "Restart the coding agent in a zellij pane: it exits, and the same harness starts \
                  again in the same pane, as a new session (mode=fresh) or the same session \
                  (mode=resume).",
        best_for: "a clean restart of an agent - your own or another's - to pick up a new build, \
                   MCP or config, or to hand off to a fresh session: type a hand-off request \
                   first with before, wait for the file it writes with expect_file, and give the \
                   new agent its first prompt with seed.",
        not_for: "telling an agent something - use zellij_message_agent - and not a pane that \
                  runs no agent, or an agent that is the pane's own command rather than started \
                  from its shell.",
        follow_up: Some(
            "zellij_wait_for until=agent_change on the pane, or read the log the answer names, to \
             see the restart finish",
        ),
        reports: &["action agent-restart"],
        tips: "The call answers at once: the restart runs in a floating pane of the agent's tab \
               that closes when it succeeds, and writes each step to the log the answer names. \
               It types each thing as one paste and an Enter, and only while the agent reported \
               idle, done or error with nothing typed into its prompt. So restarting your own \
               pane works: end your turn after this call, and the restart goes on once you are \
               idle. Without before or expect_file it exits the agent at its next idle moment, \
               with the harness's own exit command. The new agent is started by the program the \
               pane ran, without its flags; pass launch for flags such as a model. mode=resume \
               needs the session id the agent reported (zellij_overview scope=agents shows \
               agent_id). A failure holds the floating pane open with the reason, and the agent \
               is never killed: an agent that never goes idle, or never writes expect_file, \
               keeps running untouched.",
        params: &[
            SESSION,
            ParamSpec {
                name: "pane",
                kind: ParamKind::Str,
                required: true,
                from: Some(("action agent-restart", "--pane")),
                describe: "The agent's pane: its handle, like sunny-otter, or terminal_1, a bare \
                           integer or a pane uuid. Your own pane is fine.",
                default: None,
            },
            ParamSpec {
                name: "mode",
                kind: ParamKind::Enum(&["fresh", "resume"]),
                required: true,
                from: None,
                describe: "fresh starts a new session of the same harness; resume starts the \
                           session it had, by the harness's resume form.",
                default: None,
            },
            ParamSpec {
                name: "before",
                kind: ParamKind::Str,
                required: false,
                from: Some(("action agent-restart", "--before")),
                describe: "Text typed into the agent before it is told to exit, such as a request \
                           to write a hand-off. The exit waits until the agent finished that turn.",
                default: None,
            },
            ParamSpec {
                name: "expect_file",
                kind: ParamKind::Str,
                required: false,
                from: Some(("action agent-restart", "--expect-file")),
                describe: "An absolute path that must be written after the call before the agent \
                           is told to exit. Never written in time: no exit, the agent keeps \
                           running.",
                default: None,
            },
            ParamSpec {
                name: "seed",
                kind: ParamKind::Str,
                required: false,
                from: Some(("action agent-restart", "--seed")),
                describe: "With mode=fresh: the new agent's first prompt, such as `Read \
                           <hand-off path> and continue`.",
                default: None,
            },
            ParamSpec {
                name: "launch",
                kind: ParamKind::Str,
                required: false,
                from: Some(("action agent-restart", "--launch")),
                describe: "The command line that starts the new agent, typed into the pane's \
                           shell as given; the resume or seed words go after it. Default: the \
                           program the pane ran, without its flags.",
                default: None,
            },
            ParamSpec {
                name: "timeout",
                kind: ParamKind::Str,
                required: false,
                from: Some(("action agent-restart", "--timeout")),
                describe: "How long each wait may take - for idle, for the file, for the exit, \
                           for the new agent - as a span such as 90s or 10m.",
                default: Some("10m"),
            },
        ],
        read_only: false,
        destructive: true,
        idempotent: false,
    },
/// The shape of every tool's `structuredContent`, which is the same for all eight.
/// One schema rather than eight, because every tool is the same child process reported the same
    #[test]
    fn the_restart_tool_is_listed_and_says_on_its_first_line_what_it_does() {
        let tool = tool_list()
            .into_iter()
            .find(|tool| tool.name == "zellij_restart_agent")
            .expect("the restart tool is listed");
        let description = tool.description.as_deref().unwrap_or_default();
        let first = description.lines().next().unwrap_or_default();
        for words in [
            "Restart the coding agent",
            "same pane",
            "mode=fresh",
            "mode=resume",
        ] {
            assert!(first.contains(words), "line 1 lacks {}: {}", words, first);
        }
        assert!(first.chars().count() <= 250, "{}", first);
        assert!(description.chars().count() < CLAUDE_CODE_DESCRIPTION_CAP);
        let schema = serde_json::to_value(&tool.input_schema).unwrap();
        let mut required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        required.sort();
        assert_eq!(required, ["mode", "pane"]);
        assert_eq!(
            schema["properties"]["mode"]["enum"],
            json!(["fresh", "resume"])
        );
        // not loaded up front: it is reached for, not routed through
        assert!(tool.meta.is_none());
    }

            TOOLS.len() <= 8,
