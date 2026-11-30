    // a harness's own name or command, config rows' included, says nothing about the work
        || bare.eq_ignore_ascii_case("claude code")
        || zellij_utils::agent_detect::harnesses()
            .iter()
            .any(|harness| {
                bare.eq_ignore_ascii_case(harness.kind)
                    || harness
                        .match_commands
                        .iter()
                        .any(|name| bare.eq_ignore_ascii_case(name))
            });
            search_exclude: Vec::new(),
