/// The pane a tab is about: `zellij_utils::project::main_pane`, the rule `send-message` finds a
/// tab's project by.
    let places: Vec<zellij_utils::project::PanePlace> = panes
        .map(|(row, pane)| {
            let at = |key: &str| {
                row.get(key)
                    .and_then(Value::as_u64)
                    .map_or(usize::MAX, |n| n as usize)
            };
            zellij_utils::project::PanePlace {
                is_agent: pane.contains_key("agent"),
                y: at("pane_y"),
                x: at("pane_x"),
            }
        .collect();
    zellij_utils::project::main_pane(&places).map(|at| &panes[at].1)
