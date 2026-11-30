    if flag(args, "from_person") {
        argv.push(FROM_PERSON.to_owned());
    }
    if flag(args, "receipt") {
        argv.push(RECEIPT.to_owned());
    }
/// The session a `cancel` acts in: the `session` argument, `host/session` or bare. A cancel
/// carries nothing else: a `to`, `text` or `reply_to` with it is two requests in one call.
pub fn cancel_session(args: &Map<String, Value>) -> Result<&str, String> {
    if let Some(other) = ["to", "text", "reply_to"]
        .iter()
        .find(|name| args.contains_key(**name))
    {
        return Err(format!(
            "`cancel` takes back a queued message and sends nothing: pass it without `{}`.",
            other
        ));
    }
    args.get("session")
        .and_then(Value::as_str)
        .filter(|session| !session.is_empty())
        .ok_or_else(|| {
            "`cancel` needs `session`: the host/session from the message's record (its `session`, \
             and `host` for another machine). Ids are counted per receiving session, so the \
             session is never guessed."
                .to_owned()
        })
}

/// The command line that cancels message `id` in `session`, on the machine that holds it.
pub fn cancel_argv(id: &str, session: &str) -> Vec<String> {
    ["-s", session, "action", "message-cancel", id, "--json"]
        .iter()
        .map(|word| word.to_string())
        .collect()
}

/// The flag that says the text relays the person's own words. A receiving build from before it
/// refuses the flag; the message is then sent again without it, and the envelope there says it is
/// not from the person.
pub const FROM_PERSON: &str = "--from-person";

/// The flag that asks for a receipt when a held message is delivered. A receiving build from
/// before it refuses the flag; the message is then sent again without it, and no receipt comes.
pub const RECEIPT: &str = "--receipt";

/// The flags a receiving build may not know yet, each with whether it takes a value. clap names
/// one unknown flag per refusal, so a build that knows none of them refuses once for each.
pub const NEWER_FLAGS: &[(&str, bool)] =
    &[(FROM_TAB, true), (FROM_PERSON, false), (RECEIPT, false)];

/// The command line without the one flag of [`NEWER_FLAGS`] the receiving build refused, when it
/// refused that flag and nothing else. `None` when the refusal was about something else, or the
/// line has no such flag.
pub fn without_refused_flag(argv: &[String], stderr: &str) -> Option<Vec<String>> {
    // clap names the word it refused first, `unexpected argument '--x' found` (clap 4) or
    // `Found argument '--x' which wasn't expected` (clap 3); a tip after it may name another flag
    let refused = ["unexpected argument '", "Found argument '"]
        .iter()
        .find_map(|lead| {
            let rest = &stderr[stderr.find(lead)? + lead.len()..];
            Some(&rest[..rest.find('\'')?])
        })?;
    let (flag, takes_value) = NEWER_FLAGS.iter().find(|(flag, _)| *flag == refused)?;
    let at = argv[..end].iter().position(|word| word == flag)?;
    let width = if *takes_value { 2 } else { 1 };
    argv.drain(at..(at + width).min(end));
/// A boolean argument: `true`, or the string `"true"`.
fn flag(args: &Map<String, Value>, name: &str) -> bool {
    match args.get(name) {
        Some(Value::Bool(set)) => *set,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

        // the person's own words, relayed
        let args: Map<String, Value> = serde_json::from_value(json!({
            "to": "a/develop", "text": "Ship it.", "from_person": true
        }))
        .unwrap();
        assert_eq!(
            argv(&r, &sender, &args).unwrap().join(" "),
            "action send-message --to develop --all-sessions \
             --from here/main/brisk-heron --from-name builder --from-tab develop --from-person \
             --json -- Ship it."
        );
        let args: Map<String, Value> =
            serde_json::from_value(json!({"text": "hi", "from_person": false})).unwrap();
        assert!(!argv(&r, &sender, &args)
            .unwrap()
            .contains(&FROM_PERSON.to_owned()));
        // a receipt, asked for
        let args: Map<String, Value> =
            serde_json::from_value(json!({"text": "hi", "receipt": true})).unwrap();
        assert!(argv(&r, &sender, &args)
            .unwrap()
            .contains(&RECEIPT.to_owned()));
        let args: Map<String, Value> = serde_json::from_value(json!({"text": "hi"})).unwrap();
        assert!(!argv(&r, &sender, &args)
            .unwrap()
            .contains(&RECEIPT.to_owned()));
    #[test]
    fn a_cancel_names_its_session_and_carries_nothing_else() {
        let args: Map<String, Value> =
            serde_json::from_value(json!({"cancel": "3", "session": "boxa/work"})).unwrap();
        assert_eq!(cancel_session(&args).unwrap(), "boxa/work");
        assert_eq!(
            cancel_argv("3", "work").join(" "),
            "-s work action message-cancel 3 --json"
        );
        // no session: refused, never this server's own session by default
        let args: Map<String, Value> = serde_json::from_value(json!({"cancel": "3"})).unwrap();
        assert!(cancel_session(&args)
            .unwrap_err()
            .contains("needs `session`"));
        let args: Map<String, Value> =
            serde_json::from_value(json!({"cancel": "3", "session": "work", "text": "hi"}))
                .unwrap();
        assert!(cancel_session(&args)
            .unwrap_err()
            .contains("without `text`"));
    }

            without_refused_flag(&argv, refused).unwrap().join(" "),
        assert!(without_refused_flag(&argv, "No agent answers to 'develop'.").is_none());
        let again = without_refused_flag(&argv, refused).unwrap();
        assert!(without_refused_flag(&again, refused).is_none());
    }

    #[test]
    fn a_build_that_refuses_from_person_is_asked_again_without_it_and_then_without_the_tab() {
        let argv: Vec<String> = "action send-message --to develop --from a/b/c --from-tab dev \
                                 --from-person --json -- say --from-person"
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let refused = "error: unexpected argument '--from-person' found\n\n  tip: a similar \
                       argument exists: '--from-tab'";
        let without_person = without_refused_flag(&argv, refused).unwrap();
        assert_eq!(
            without_person.join(" "),
            "action send-message --to develop --from a/b/c --from-tab dev --json -- say \
             --from-person"
        );
        assert!(without_refused_flag(&without_person, refused).is_none());
        // a build older still refuses the tab first, then the person
        let tab_refused = "error: unexpected argument '--from-tab' found";
        let without_tab = without_refused_flag(&argv, tab_refused).unwrap();
        assert_eq!(
            without_refused_flag(&without_tab, refused)
                .unwrap()
                .join(" "),
            "action send-message --to develop --from a/b/c --json -- say --from-person"
        );
