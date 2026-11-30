    /// The hosts a bare word is not looked for on: `search_exclude "boxc" "boxd"`, by name or
    /// alias. They stay reachable by `host/...`.
    pub search_exclude: Vec<String>,
                "search_exclude" => {
                    for entry in node.entries() {
                        match (entry.name(), entry.value()) {
                            (None, KdlValue::String(name)) if !name.trim().is_empty() => {
                                hosts.search_exclude.push(name.trim().to_ascii_lowercase())
                            },
                            (_, value) => hosts.warnings.push(format!(
                                "remote_hosts: search_exclude takes host names, and {} is not one",
                                value
                            )),
                        }
                    }
                },
                     connect_timeout, fleet_timeout or search_exclude)",
    /// The other hosts a bare word is looked for on: every listed host but this machine and
    /// those `search_exclude` names, by name, alias or first label.
    pub fn searchable(&self, local: &str) -> Vec<&RemoteHost> {
        self.remote(local)
            .into_iter()
            .filter(|host| {
                !self.search_exclude.iter().any(|excluded| {
                    is_local(&host.name, excluded)
                        || host.name.eq_ignore_ascii_case(excluded)
                        || host
                            .alias
                            .as_deref()
                            .is_some_and(|alias| alias.eq_ignore_ascii_case(excluded))
                })
            })
            .collect()
    }

///
/// Every remote line also sets [`super::project_search::HOP_ENV`]: a command another machine asked
/// for never searches the fleet in its turn.
    let hop = super::project_search::HOP_ENV;
    let script = if strict {
        format!(
            "{}=1; export {}; {}=1; export {}; {}",
            hop,
            hop,
        )
        format!("{}=1; export {}; {}", hop, hop, ZELLIJ_ON_REMOTE)
    };
    remote_command(&script, &args)
    #[test]
    fn a_remote_line_says_it_came_from_another_machine() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("zellij");
        std::fs::write(
            &fake,
            "#!/bin/sh\nprintf '%s' \"${ZELLIJ_FLEET_HOP-unset}\"\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let host = RemoteHost {
            name: "boxa".into(),
            bin: Some(fake.display().to_string()),
            alias: None,
            connect_timeout_s: zellij_utils::remote_timeouts::DEFAULT_CONNECT_TIMEOUT_S,
        };
        for strict in [false, true] {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(zellij_command_with(&host, &["ls".to_owned()], strict))
                .env_remove("ZELLIJ_FLEET_HOP")
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), "1");
        }
    }

    #[test]
    fn search_exclude_keeps_a_host_out_of_a_bare_word_search_and_reachable() {
        let dir = tempfile::tempdir().unwrap();
        let table = dir.path().join("machines.tsv");
        std::fs::write(&table, "hostname\tshort\nboxc.example.net\tc\nboxd\t\n").unwrap();
        let hosts = RemoteHosts::parse(&format!(
            "remote_hosts {{\n  from \"{}\" alias_column=\"short\"\n  host \"boxa\"\n  \
             host \"boxb\" alias=\"b\"\n  host \"here\"\n  search_exclude \"b\" \"boxc\" \
             \"BOXD\"\n}}\n",
            table.display()
        ));
        assert_eq!(hosts.warnings, Vec::<String>::new());
        let names: Vec<&str> = hosts
            .searchable("here")
            .iter()
            .map(|host| host.name.as_str())
            .collect();
        assert_eq!(names, vec!["boxa"]);
        assert!(hosts.find("boxc.example.net").is_some());
        assert!(hosts.find("b").is_some());
        let bad = RemoteHosts::parse("remote_hosts {\n  search_exclude 3\n}\n");
        assert_eq!(bad.warnings.len(), 1);
    }

