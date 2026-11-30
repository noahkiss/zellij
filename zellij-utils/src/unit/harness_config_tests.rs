use super::*;
use crate::agent_detect::{
    agents_from_pane_list, detect, detect_in_pane, harness_for_command, harness_of_kind, harnesses,
    open_file_session_id, with_session_source, AGENT_KIND,
};
use crate::agent_relaunch::{is_headless, judge_resume_words, kept_flags, NotRun};
use crate::data::{PaneInfo, PaneListEntry};
use crate::input::config::Config;
use crate::resurrect_command_hints::{
    agent_resume_of_kind, args_for_session, argv_session_id, builtin_resume_args, picks_a_session,
};
use std::collections::BTreeMap;
use std::path::Path;

const QUILL: &str = r#"harness "quill" {
    match "quill" "quill-cli"
    id_env "AGENT_SESSION_ID" "QUILL_SESSION_ID"
    id_pattern "token" prefix="qs_" min=4 max=12
    session_source "open-file" pattern="sessions/{}.lock"
    resume_args "--session" "{}"
    picker_args "--pick"
    session_word "--session" "required"
    session_word "--pick"
    id_words "--session"
    keep_flag "--yolo" bypass=true
    keep_flag "--mode" short="-m" bypass="unsafe" repeats_default=true {
        one_of "safe" "fast" "unsafe"
    }
    keep_flag "--tools" {
        list_of "read" "write"
    }
    config_default file=".quill/settings.json" key="permissions.mode" bypass_value="unsafe"
    headless "-p" "--print"
    quit "/exit"
}"#;

fn rows(kdl: &str) -> Vec<HarnessConfig> {
    Config::from_kdl(kdl, None)
        .unwrap()
        .options
        .harnesses
        .unwrap()
}

fn table_of(
    builtins: &[AgentHarness],
    resumes: &[AgentResume],
    kdl: &str,
) -> &'static HarnessTable {
    leak_table(build(builtins, resumes, &rows(kdl)))
}

fn words(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

#[test]
fn a_harness_block_parses_every_field() {
    let quill = rows(QUILL).remove(0);
    assert_eq!(quill.kind, "quill");
    assert_eq!(
        quill.match_commands,
        Some(vec!["quill".into(), "quill-cli".into()])
    );
    assert_eq!(
        quill.id_pattern,
        Some(IdPatternConfig::Token {
            prefix: "qs_".into(),
            min: 4,
            max: 12
        })
    );
    assert_eq!(
        quill.session_source,
        Some(SessionSourceConfig::OpenFile {
            pattern: "sessions/{}.lock".into()
        })
    );
    let flags = quill.keep_flags.as_ref().unwrap();
    assert_eq!(flags[0].bypass, BypassConfig::Always);
    assert_eq!(flags[1].short.as_deref(), Some("-m"));
    assert_eq!(flags[1].bypass, BypassConfig::WithValue("unsafe".into()));
    assert_eq!(
        flags[1].repeats_default,
        RepeatsDefaultConfig::WhenValueIsConfig
    );
    assert_eq!(
        flags[1].value,
        FlagValueConfig::OneOf(vec!["safe".into(), "fast".into(), "unsafe".into()])
    );
    assert_eq!(
        flags[2].value,
        FlagValueConfig::ListOf(vec!["read".into(), "write".into()])
    );
    assert_eq!(quill.quit_input.as_deref(), Some("/exit"));
}

#[test]
fn a_harness_block_survives_a_config_dump() {
    let config = Config::from_kdl(&format!("{}\n{}", QUILL, AGY_AS_CONFIG), None).unwrap();
    let dumped = config.to_string(false);
    let again = Config::from_kdl(&dumped, None).unwrap();
    assert_eq!(again.options.harnesses, config.options.harnesses);
    assert_eq!(again.options.harnesses.unwrap().len(), 2);
}

#[test]
fn no_harness_block_leaves_the_option_unset() {
    let config = Config::from_kdl("detect_agents true", None).unwrap();
    assert_eq!(config.options.harnesses, None);
}

/// An unknown child, and an unknown value of a known one, warn and are skipped: a config written
/// for a newer build still loads.
#[test]
fn an_unknown_entry_warns_and_the_rest_of_the_row_loads() {
    let config = Config::from_kdl(
        r#"harness "quill" {
            match "quill"
            sparkle "yes"
            session_source "carrier-pigeon"
            session_word "--session" "sometimes"
            keep_flag "--mode" { any_of "a"; }
        }"#,
        None,
    )
    .unwrap();
    let quill = &config.options.harnesses.as_ref().unwrap()[0];
    assert_eq!(quill.match_commands, Some(vec!["quill".into()]));
    assert_eq!(quill.session_source, None);
    assert_eq!(quill.session_words, None);
    assert_eq!(
        quill.keep_flags.as_ref().unwrap()[0].value,
        FlagValueConfig::None
    );
    for word in ["sparkle", "carrier-pigeon", "sometimes", "any_of"] {
        assert!(
            config.warnings.iter().any(|warning| warning.contains(word)),
            "{} not warned about: {:?}",
            word,
            config.warnings
        );
    }
}

#[test]
fn a_known_entry_of_the_wrong_type_fails_the_config() {
    for bad in [
        r#"harness "quill" { match 3; }"#,
        r#"harness "quill" { session_source "open-file"; }"#,
        r#"harness "quill" { session_source "open-file" pattern="no-placeholder"; }"#,
        r#"harness "quill" { id_pattern "token" prefix="q_"; }"#,
        r#"harness { match "quill"; }"#,
    ] {
        assert!(Config::from_kdl(bad, None).is_err(), "{}", bad);
    }
}

#[test]
fn a_later_block_of_the_same_kind_replaces_an_earlier_one() {
    let rows = rows(
        r#"harness "quill" { match "a"; }
        harness "quill" { match "b"; }"#,
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].match_commands, Some(vec!["b".into()]));
}

/// The done-when test: agy's built-in row deleted from the table and re-added from a config
/// block gives the same row, and the same `list-agents` detection and resume and relaunch.
#[test]
fn agy_deleted_and_re_added_from_config_behaves_the_same() {
    let without_agy: Vec<AgentHarness> = BUILTIN_HARNESSES
        .iter()
        .filter(|harness| harness.kind != "agy")
        .cloned()
        .collect();
    let resumes_without_agy: Vec<AgentResume> = BUILTIN_AGENT_RESUMES
        .iter()
        .filter(|resume| resume.kind != "agy")
        .cloned()
        .collect();
    let from_config = table_of(&without_agy, &resumes_without_agy, AGY_AS_CONFIG);
    let built_in = builtin_table();

    let row = |table: &HarnessTable| {
        table
            .harnesses
            .iter()
            .find(|harness| harness.kind == "agy")
            .cloned()
            .unwrap()
    };
    let resume = |table: &HarnessTable| {
        table
            .resumes
            .iter()
            .find(|resume| resume.kind == "agy")
            .cloned()
            .unwrap()
    };
    assert_eq!(row(from_config).origin, HarnessOrigin::Config);
    assert_eq!(
        AgentHarness {
            origin: HarnessOrigin::BuiltIn,
            ..row(from_config)
        },
        row(built_in)
    );
    assert_eq!(resume(from_config), resume(built_in));

    let id = "a0221949-85c7-4ee9-a2f5-7428ff5cb961";
    let observe = || {
        let entry = PaneListEntry {
            pane_info: PaneInfo {
                id: 3,
                handle: "sunny-otter".to_owned(),
                pane_command: Some(format!("/opt/bin/antigravity --conversation {}", id)),
                terminal_command: Some("agy".to_owned()),
                tab_id: 1,
                ..Default::default()
            },
            tab_position: 0,
            tab_name: "develop".to_owned(),
            last_agent: None,
            agent: detect(
                &words("agy --model m"),
                &env(&[("AGENT_SESSION_ID", id), (AGENT_KIND, "agy")]),
            ),
            command_state: None,
            last_command_exit_code: None,
            program_status: None,
            input_since_prompt: false,
            input_since_state: false,
            prefilled_command: None,
            queued_messages: 0,
        };
        let listed = agents_from_pane_list(vec![entry]);
        let from_argv = detect(&words("agy"), &env(&[]))
            .map(|agent| with_session_source(agent, None, &format!("agy --conversation={}", id)));
        let nested = detect(
            &words("antigravity"),
            &env(&[("AGENT_SESSION_ID", id), (AGENT_KIND, "claude")]),
        );
        let run = |line: &str| {
            judge_resume_words(&words(line), &|_| None, &|_, _| false)
                .map(|line| (line.kind, line.session_id, line.flags))
        };
        let agy = harness_of_kind("agy").unwrap();
        format!(
            "{:?}",
            (
                (
                    harness_for_command(
                        "/opt/homebrew/Caskroom/antigravity-cli/1.5.20/antigravity"
                    )
                    .map(|h| h.kind),
                    harness_for_command("antigravity-ide").map(|h| h.kind),
                    listed,
                    from_argv,
                    nested,
                    detect_in_pane(Some("agy -p hi"), None, &env(&[])),
                ),
                (
                    builtin_resume_args("agy", &words(&format!("--conversation {} --model m", id))),
                    builtin_resume_args("agy", &words("-c --model m")),
                    args_for_session("agy", id),
                    argv_session_id("agy", &words(&format!("-r {}", id))),
                    picks_a_session("agy", &words("--continue")),
                    kept_flags(agy, &words("--model m --yolo")),
                    is_headless(agy, &words("-p hi")),
                    (
                        run(&format!("agy --conversation {}", id)),
                        run("agy --conversation not-a-uuid"),
                        run("agy"),
                        run(&format!("agy --conversation {} --model m", id)),
                    ),
                    (agy.quit_input, agy.session_source),
                )
            )
        )
    };
    let expected = with_table(built_in, observe);
    assert!(expected.contains(id), "{}", expected);
    assert_eq!(with_table(from_config, observe), expected);
}

#[test]
fn a_block_of_a_built_in_kind_changes_only_the_fields_it_gives() {
    let table = table_of(
        BUILTIN_HARNESSES,
        BUILTIN_AGENT_RESUMES,
        r#"harness "claude" { match "claude" "claude-nightly"; quit "/bye"; }"#,
    );
    let claude = table
        .harnesses
        .iter()
        .find(|harness| harness.kind == "claude")
        .unwrap();
    let built_in = &BUILTIN_HARNESSES[0];
    assert_eq!(claude.origin, HarnessOrigin::BuiltInChangedByConfig);
    assert_eq!(claude.match_commands, &["claude", "claude-nightly"]);
    assert_eq!(claude.quit_input, Some("/bye"));
    assert_eq!(claude.keep_flags, built_in.keep_flags);
    assert_eq!(claude.session_source, built_in.session_source);
    assert_eq!(claude.config_default, built_in.config_default);
    let resume = table.resumes.iter().find(|r| r.kind == "claude").unwrap();
    assert_eq!(resume, &BUILTIN_AGENT_RESUMES[0]);
    with_table(table, || {
        assert_eq!(
            harness_for_command("/usr/bin/claude-nightly").map(|h| h.kind),
            Some("claude")
        );
        assert_eq!(
            harnesses()
                .iter()
                .filter(|h| h.origin == HarnessOrigin::BuiltIn)
                .count(),
            BUILTIN_HARNESSES.len() - 1
        );
    });
}

#[test]
fn a_new_kind_is_matched_before_the_built_in_rows() {
    let table = table_of(
        BUILTIN_HARNESSES,
        BUILTIN_AGENT_RESUMES,
        r#"harness "wrapped" { match "claude"; }"#,
    );
    assert_eq!(table.harnesses[0].kind, "wrapped");
    assert_eq!(table.harnesses[0].identity_env, &["AGENT_SESSION_ID"]);
    with_table(table, || {
        assert_eq!(
            harness_for_command("claude").map(|h| h.kind),
            Some("wrapped")
        );
        // no resume_args: detected, and never resumed by id
        assert_eq!(agent_resume_of_kind("wrapped"), None);
        assert_eq!(builtin_resume_args("claude", &[]), None);
    });
}

/// A config row runs a resume line only when it has `resume_args` and a session source.
#[test]
fn a_config_row_relaunches_only_with_resume_args_and_a_session_source() {
    let id = "0b9e0e2c-3d8f-4f2b-9a51-8d1d2c3b4a5f";
    let judge = |kdl: &str, line: &str| {
        let table = table_of(BUILTIN_HARNESSES, BUILTIN_AGENT_RESUMES, kdl);
        with_table(table, || {
            judge_resume_words(&words(line), &|_| None, &|_, _| false)
                .map(|line| (line.kind, line.session_id))
        })
    };
    let line = format!("quill --session {}", id);
    assert_eq!(
        judge(
            r#"harness "quill" { id_pattern "uuid"; resume_args "--session" "{}"; }"#,
            &line
        ),
        Err(NotRun::NoSessionSource("quill"))
    );
    assert_eq!(
        judge(
            r#"harness "quill" { id_pattern "uuid"; session_source "argv"; }"#,
            &line
        ),
        Err(NotRun::NotAHarness("quill".into()))
    );
    assert_eq!(
        judge(
            r#"harness "quill" { id_pattern "uuid"; session_source "argv"; resume_args "--session" "{}"; }"#,
            &line
        ),
        Ok(("quill", id.to_owned()))
    );
    // and with no id shape it fails safe
    assert_eq!(
        judge(
            r#"harness "quill" { session_source "env"; resume_args "--session" "{}"; }"#,
            &line
        ),
        Err(NotRun::NoIdPattern("quill"))
    );
}

#[test]
fn a_new_kind_derives_its_session_words_from_its_resume_args() {
    let table = table_of(
        BUILTIN_HARNESSES,
        BUILTIN_AGENT_RESUMES,
        r#"harness "quill" { resume_args "--resume" "{}"; picker_args "--resume"; }
           harness "quail" { resume_args "open" "{}"; picker_args "--list"; }"#,
    );
    let resume = |kind: &str| table.resumes.iter().find(|r| r.kind == kind).unwrap();
    assert_eq!(resume("quill").id_words, &["--resume"]);
    assert_eq!(
        resume("quill").session_words,
        &[("--resume", SessionValue::Optional)]
    );
    assert_eq!(
        resume("quail").session_words,
        &[
            ("open", SessionValue::Required),
            ("--list", SessionValue::None)
        ]
    );
    with_table(table, || {
        assert_eq!(
            argv_session_id("quail", &words("open s-1")).as_deref(),
            Some("s-1")
        );
        assert_eq!(
            builtin_resume_args("quill", &words("hello")),
            Some(words("--resume"))
        );
    });
}

#[test]
fn the_quill_example_keeps_its_flags_and_reports_its_bypass() {
    let table = table_of(BUILTIN_HARNESSES, BUILTIN_AGENT_RESUMES, QUILL);
    with_table(table, || {
        let quill = harness_of_kind("quill").unwrap();
        assert_eq!(
            kept_flags(
                quill,
                &words("-m fast --tools read,write --tools=read,exec --yolo x")
            ),
            words("--mode fast --tools read,write --yolo")
        );
        assert_eq!(
            builtin_resume_args("quill-cli", &words("--session qs_ab12 -m safe prompt")),
            Some(words("--session qs_ab12 --mode safe"))
        );
        let answer = crate::agent_relaunch::config_answer_from_json(
            Some(r#"{"permissions":{"mode":"unsafe"}}"#),
            "permissions.mode",
        );
        assert!(crate::agent_relaunch::bypass_reason(quill, &[], &answer).is_some());
        assert_eq!(
            crate::agent_relaunch::drop_repeated_defaults(quill, &words("--mode unsafe"), &answer),
            Vec::<String>::new()
        );
        assert_eq!(
            judge_resume_words(
                &words("quill --session qs_ab12cd --mode fast"),
                &|_| None,
                &|_, _| false
            )
            .map(|line| line.flags),
            Ok(words("--mode fast"))
        );
    });
}

#[test]
fn an_open_file_pattern_names_the_id_its_placeholder_stands_for() {
    let uuid = "a0221949-85c7-4ee9-a2f5-7428ff5cb961";
    let shape = SessionIdPattern::Uuid;
    let id =
        |pattern: &str, path: String| open_file_session_id(pattern, Path::new(&path), Some(&shape));
    assert_eq!(
        id("presence/{}.lock", format!("/h/presence/{}.lock", uuid)).as_deref(),
        Some(uuid)
    );
    assert_eq!(
        id("presence/{}.lock", format!("/h/brain/{}.lock", uuid)),
        None
    );
    assert_eq!(
        id("presence/{}.lock", format!("/h/presence/{}.db", uuid)),
        None
    );
    assert_eq!(id("presence/{}.lock", "/h/presence/nope.lock".into()), None);
    // codex's rollout name: the id is the tail of the stem, after a timestamp with dashes
    assert_eq!(
        id(
            "rollout-*-{}.jsonl",
            format!(
                "/h/.codex/sessions/rollout-2026-10-06T16-17-39-{}.jsonl",
                uuid
            )
        )
        .as_deref(),
        Some(uuid)
    );
    // with no shape, any non-empty text is the id
    assert_eq!(
        open_file_session_id("run/{}.pid", Path::new("/var/run/s-1.pid"), None).as_deref(),
        Some("s-1")
    );
    assert_eq!(
        open_file_session_id("run/{}.pid", Path::new("/var/run/.pid"), None),
        None
    );
}

#[test]
fn the_built_in_table_is_the_default_and_names_its_origin() {
    let table = builtin_table();
    assert_eq!(table.harnesses, BUILTIN_HARNESSES);
    assert!(origins(table)
        .iter()
        .all(|(_, origin)| *origin == HarnessOrigin::BuiltIn));
    let quill = table_of(BUILTIN_HARNESSES, BUILTIN_AGENT_RESUMES, QUILL);
    assert_eq!(origins(quill)[0], ("quill", HarnessOrigin::Config));
}

#[test]
fn the_harness_map_names_each_rows_origin() {
    let table = table_of(
        BUILTIN_HARNESSES,
        BUILTIN_AGENT_RESUMES,
        r#"harness "quill" { session_source "env"; }
           harness "claude" { match "claude" "claude-nightly"; }"#,
    );
    let rows = with_table(table, || crate::harness_map::inventory().unwrap().table);
    assert_eq!(rows[0].kind, "quill");
    assert_eq!(rows[0].origin, "config");
    assert_eq!(rows[0].session_source.as_deref(), Some("env"));
    assert!(!rows[0].resumes);
    let claude = rows.iter().find(|row| row.kind == "claude").unwrap();
    assert_eq!(claude.origin, "built in, changed by config");
    assert_eq!(claude.match_commands, vec!["claude", "claude-nightly"]);
    assert_eq!(claude.session_source.as_deref(), Some("record"));
    let agy = rows.iter().find(|row| row.kind == "agy").unwrap();
    assert_eq!(agy.origin, "built in");
    assert_eq!(
        agy.session_source.as_deref(),
        Some("open-file presence/{}.lock")
    );
    let text = with_table(table, || crate::harness_map::inventory().unwrap().to_text());
    assert!(
        text.contains("  quill: config; match quill; session_source env; no resume_args"),
        "{}",
        text
    );
}
