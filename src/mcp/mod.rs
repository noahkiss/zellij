//! * **Eight tools, not eighty-seven.** The table in [`tools`] is the whole surface, and a test
//!   fails if it grows past eight or if a tool asks for more than nine parameters.
pub mod host_index;
pub mod project_search;
typing there (an OpenCode agent gets it through its own server instead). Do not wait for the answer: it arrives typed into your own prompt as a new message
    /// The session the server was started for (`--session`). Without it, an unqualified call is
    /// about the pane's own session, read at each call so a `rename-session` is followed.
    session: Option<String>,
    /// Which hosts' builds can answer a bare-word search, learned once per host.
    host_capabilities: project_search::HostCapabilities,
    /// The session an unqualified call is about: the one the server was started for, else the
    /// pane's own session by its current name.
    fn ambient_session(&self) -> Option<String> {
        self.session.clone().or_else(invoke::ambient_session)
    }

            session,
            host_capabilities: project_search::HostCapabilities::default(),
        let ambient = self.ambient_session();
        let plan = match invoke::plan(name, &arguments, ambient.as_deref(), &target).await {
            Ok(plan) => plan,
            // a call that could not be turned into a command line never ran, and the caller is
            // told what was missing rather than being handed an empty result
            Err(message) => {
                return with_host(
                    failed(message, json!({"reason": reason::BAD_ARGUMENTS})),
                    &target,
                )
            },
        };
            match invoke::then_wait(&arguments, ambient.as_deref(), &target) {
            // this server can look for project markers only on its own machine
            let markers = zellij_utils::project::ProjectMarkers::load(self.config_path.as_deref());
            let mut project_of = |cwd: &str| {
                local
                    .then(|| markers.project_of(std::path::Path::new(cwd)))
                    .flatten()
                    .map(|project| project.name)
            };
        let ambient = self.ambient_session();
        if let Some(id) = arguments.get("cancel").and_then(Value::as_str) {
            return self.cancel(arguments, id, local).await;
        }
                // the caller's session: the pane this server runs in, then the one it was started
                // for; never a default picked from the sessions that happen to be running
                let caller = invoke::ambient_session().or_else(|| self.session.clone());
                let argv = match reply_lookup_argv(id, caller.as_deref()) {
                    Ok(argv) => argv,
                };
                            "No message '{}' was delivered in this session ({}), so there is no sender to reply to. Pass `to` instead.",
                            id,
                            caller.as_deref().unwrap_or_default()
        let mut route = match send::route(&to, session, &hosts, local) {
        // a bare word, with no host and no session: this host first, then the searchable hosts
        let mut notes: Vec<String> = Vec::new();
        let mut search = Map::new();
        let searched = session.is_none()
            && arguments.get("reply_to").is_none()
            && project_search::is_bare_word(&to)
            && route.target == remote::Target::Local
            && !project_search::remote_targets(&hosts, local).is_empty();
        // the host a cached index picked, forgotten if the send there fails
        let mut cached_pick: Option<String> = None;
        let store = host_index::Store::user_dirs();
        // an exact handle, name or tab here is sent here at once: nothing elsewhere is asked
        let here = if searched {
            project_search::ask(&local_name, &remote::Target::Local, &to, None).await
        } else {
            project_search::HostAnswer::Skipped(String::new())
        };
        if searched && !project_search::settled_here(&here) {
            let asker: std::sync::Arc<dyn project_search::Asker> =
                std::sync::Arc::new(project_search::Ssh {
                    capabilities: Some(self.host_capabilities.clone()),
                });
            let searched = project_search::search(
                (local_name.clone(), remote::Target::Local, here),
                project_search::remote_targets(&hosts, local),
                &to,
                asker.clone(),
                &store,
                project_search::now_ms(),
            )
            .await;
            project_search::refresh_in_background(searched.aging.clone(), asker, store.clone());
            let answers = searched.answers;
            let skipped = project_search::skipped(&answers);
            if !skipped.is_empty() {
                search.insert("skipped".to_owned(), json!(skipped));
            }
            notes.extend(skipped);
            match project_search::decide(&answers, &local_name) {
                project_search::Decision::Send {
                    host,
                    to: address,
                    picked,
                    others,
                } => {
                    route.target = if host == local_name {
                        remote::Target::Local
                    } else {
                        match hosts.find(&host) {
                            Some(found) => remote::Target::Remote(found.clone()),
                            None => remote::Target::Local,
                        }
                    };
                    if searched.from_cache.contains(&host) {
                        cached_pick = Some(host.clone());
                    }
                    route.to = address;
                    route.session = None;
                    notes.insert(0, format!("picked {}", picked));
                    if !others.is_empty() {
                        notes.push(format!(
                            "also answers to '{}' (pass one as `to` to reach it instead):",
                            to
                        ));
                        notes.extend(others.iter().map(|other| format!("  {}", other)));
                        search.insert("runner_up".to_owned(), json!(others));
                    }
                    search.insert("picked".to_owned(), json!(picked));
                },
                project_search::Decision::Refuse(message) => {
                    let mut result = failed(message, json!({"reason": reason::MISS}));
                    for note in &notes {
                        result.content.push(ContentBlock::text(note));
                    }
                    return result;
                },
                project_search::Decision::Nothing(lines) => notes.extend(lines),
            }
        }
        // a receiving build from before `--from-tab` or `--from-person`: the same message, without
        // the flag it refused, once for each flag it may not know
        for _ in send::NEWER_FLAGS {
            if !outcome.is_error() {
                break;
            }
            if let Some(older) = send::without_refused_flag(&argv, &outcome.stderr) {
            } else {
                break;
        if let (true, Some(host)) = (outcome.is_error(), &cached_pick) {
            store.forget_index(host);
        }
        record_on_top(&mut result, record);
        if !notes.is_empty() {
            result.content.push(ContentBlock::text(notes.join("\n")));
        }
        if !search.is_empty() {
            if let Some(Value::Object(structure)) = result.structured_content.as_mut() {
                structure.insert("search".to_owned(), Value::Object(search));
            }
        }
    /// message. Ids are counted per receiving session, so the session is named, never guessed: a
    /// fall-back to this server's own session could cancel another sender's message there.
    async fn cancel(
        &self,
        arguments: &Map<String, Value>,
        id: &str,
        local: &str,
    ) -> CallToolResult {
        let session = match send::cancel_session(arguments) {
            Ok(session) => session,
            Err(message) => return bad(message),
        };
        let mut routed = Map::new();
        routed.insert("session".to_owned(), json!(session));
        let target = match remote::route(&mut routed, &self.remote_hosts(), local) {
            Ok(target) => target,
            Err(message) => return bad(message),
        };
        let session = routed
            .get("session")
            .and_then(Value::as_str)
            .unwrap_or(session);
        let argv = send::cancel_argv(id, session);
        let outcome = match invoke::run_on(&target, &argv).await {
            Ok(outcome) => outcome,
            Err(message) => {
            },
        };
        // a failed cancel keeps the CLI's own line, which says why
        let record = (!outcome.is_error())
            .then(|| {
                serde_json::from_str::<zellij_utils::agent_mail::MessageRecord>(
                    outcome.stdout.trim(),
                )
                .ok()
            })
            .flatten();
        record_on_top(&mut result, record);
        with_host(result, &target)
    }

                    self.ambient_session()
        let ambient = self.ambient_session();
                    ambient.as_deref()
/// A message record is the answer whatever its status: its keys at the top, where a caller looks
/// for `status`, and its one line as the text.
fn record_on_top(
    result: &mut CallToolResult,
    record: Option<zellij_utils::agent_mail::MessageRecord>,
) {
    if let (Some(record), Some(Value::Object(structured))) =
        (record, result.structured_content.as_mut())
    {
        structured.remove("reason");
        if let Ok(Value::Object(keys)) = serde_json::to_value(&record) {
            structured.extend(keys);
        }
        result.content = vec![ContentBlock::text(record.line())];
    }
}

/// session of the pane this server runs in, from its own environment. Ids repeat from session to
/// session, so the lookup never falls back to another one; with no session of its own, a reply
/// cannot be resolved here at all.
fn reply_lookup_argv(id: &str, caller_session: Option<&str>) -> Result<Vec<String>, String> {
    let Some(session) = caller_session else {
        return Err(format!(
            "reply_to={} is looked up in the session of the pane this server runs in, and it runs \
             in none (no ZELLIJ_SESSION_NAME). Pass `to` instead.",
            id
        ));
    };
    Ok(["-s", session, "action", "message-status", id, "--json"]
        .iter()
        .map(|word| word.to_string())
        .collect())
}

    #[test]
    fn a_reply_is_looked_up_in_the_callers_session_only() {
        assert_eq!(
            reply_lookup_argv("3", Some("alpha")).unwrap(),
            ["-s", "alpha", "action", "message-status", "3", "--json"]
        );
        // no session of its own: no lookup at all, rather than whichever session answers
        let miss = reply_lookup_argv("3", None).unwrap_err();
        assert!(miss.contains("Pass `to` instead"), "{}", miss);
    }

        // `zellij_restart_agent` restarts one agent in its pane; the session stays up
        for verb in [
            "session_up",
            "session_down",
            "session_restart",
            "restart_session",
            "kill",
            "delete",
        ] {
