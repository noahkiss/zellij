use crate::panes::PaneId;
use crate::ClientId;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use zellij_utils::common_path::common_path_all;
use zellij_utils::pane_size::{PaneGeom, Size};
use zellij_utils::{
    agent_detect::{harness_for_command, AgentHarness},
    agent_relaunch::{drop_repeated_defaults, kept_flags, ConfigAnswer},
    data::{
        BorderStyleOverride, ClientInfo, ClientListEntry, LayoutMetadata, PaneMetadata, TabMetadata,
    },
    input::command::RunCommand,
    input::layout::{Layout, Run, RunPlugin, RunPluginOrAlias},
    input::options::StackListOrientation,
    input::plugins::PluginAliases,
    resurrect_command_hints::{
        agent_resume_of_kind, args_for_session_keeping, builtin_resume_args,
        is_resurrectable_agent, ResurrectCommandHints, HINT_PLACEHOLDER,
    },
    session_serialization::{
        extract_command_and_args, extract_edit_and_line_number, extract_plugin_and_config,
        GlobalLayoutManifest, PaneLayoutManifest, TabLayoutManifest,
    },
};

/// The rootshell tab a client's host terminal map names (`LC_ROOTSHELL_PANE`), if it names a
/// usable one.
///
/// The value is whatever the client's environment held, so it is checked before it is repeated
/// to every reader of `list-clients --json`: trimmed, at most 128 characters, and no control
/// characters. rootshell's own value is a UUID, which passes.
pub fn rootshell_pane_of(host_terminal_env: &BTreeMap<String, String>) -> Option<String> {
    let value = host_terminal_env
        .get(zellij_utils::input::cli_assets::ROOTSHELL_PANE_VAR)?
        .trim();
    let usable =
        !value.is_empty() && value.chars().count() <= 128 && !value.chars().any(|c| c.is_control());
    usable.then(|| value.to_owned())
}

#[derive(Default, Debug, Clone)]
pub struct SessionLayoutMetadata {
    default_layout: Box<Layout>,
    global_cwd: Option<PathBuf>,
    pub default_shell: Option<PathBuf>,
    pub default_editor: Option<PathBuf>,
    tabs: Vec<TabLayoutMetadata>,
    session_attention_muted: bool,
    /// Terminal size per attached client, as `Screen` last recorded it. Carried here because the
    /// client list is assembled in the plugin thread, which has no view of `Screen`'s state.
    client_sizes: BTreeMap<ClientId, Size>,
    /// Terminal device per attached client, same reason as `client_sizes`: assembled in the
    /// plugin thread, which has no view of `Screen`'s state.
    client_ttys: BTreeMap<ClientId, String>,
    /// The rootshell tab per attached client (`LC_ROOTSHELL_PANE`), same reason again. Only the
    /// JSON client list reads it.
    client_rootshell_panes: BTreeMap<ClientId, String>,
    /// fork addition: seconds since each client's person last pressed a key, clicked or
    /// scrolled, same reason again. Only the JSON client list reads it.
    client_idle_secs: BTreeMap<ClientId, u64>,
}

impl SessionLayoutMetadata {
    pub fn new(default_layout: Box<Layout>) -> Self {
        SessionLayoutMetadata {
            default_layout,
            ..Default::default()
        }
    }
    pub fn update_default_shell(&mut self, default_shell: PathBuf) {
        if self.default_shell.is_none() {
            self.default_shell = Some(default_shell);
        }
        for tab in self.tabs.iter_mut() {
            for tiled_pane in tab.tiled_panes.iter_mut() {
                if let Some(Run::Command(run_command)) = tiled_pane.run.as_mut() {
                    if Self::is_default_shell(
                        self.default_shell.as_ref(),
                        &run_command.command.display().to_string(),
                        &run_command.args,
                    ) {
                        tiled_pane.run = None;
                    }
                }
            }
            for floating_pane in tab.floating_panes.iter_mut() {
                if let Some(Run::Command(run_command)) = floating_pane.run.as_mut() {
                    if Self::is_default_shell(
                        self.default_shell.as_ref(),
                        &run_command.command.display().to_string(),
                        &run_command.args,
                    ) {
                        floating_pane.run = None;
                    }
                }
            }
        }
    }
    /// The client table. `requesting_client_id` is the client the `CURRENT` column marks - a
    /// `zellij action` client is its own short-lived client, so a CLI query marks no row.
    pub fn list_clients_metadata(&self, requesting_client_id: ClientId) -> String {
        ClientMetadata::render_many(
            self.all_clients_metadata(),
            &self.default_editor,
            requesting_client_id,
        )
    }
    /// The same client list as `list_clients_metadata`, as the `ClientInfo` array plugins already
    /// receive in `Event::ListClients`.
    ///
    /// `requesting_client_id` marks `is_current_client`. A `zellij action` client is its own
    /// short-lived client that is focused on no pane, so a CLI query marks no row.
    ///
    /// Each row is a [`ClientListEntry`]: the `ClientInfo` keys, flattened, and `rootshell_pane`
    /// where the client had one.
    pub fn list_clients_metadata_json(&self, requesting_client_id: ClientId) -> String {
        let clients: Vec<ClientListEntry> = self
            .client_infos(requesting_client_id)
            .into_iter()
            .map(|client| ClientListEntry {
                rootshell_pane: self.client_rootshell_panes.get(&client.client_id).cloned(),
                idle_s: self.client_idle_secs.get(&client.client_id).copied(),
                client,
            })
            .collect();
        serde_json::to_string_pretty(&clients).unwrap_or_else(|_| "[]".to_string())
    }
    /// Every client this layout knows about, in the shape `Event::ListClients` uses.
    pub fn client_infos(&self, requesting_client_id: ClientId) -> Vec<ClientInfo> {
        self.all_clients_metadata()
            .into_iter()
            .map(|(client_id, client_metadata)| {
                ClientInfo::new(
                    client_id,
                    client_metadata.get_pane_id().into(),
                    client_metadata.stringify_command(&self.default_editor),
                    client_id == requesting_client_id,
                )
                .with_terminal_size(client_metadata.terminal_size())
                .with_tty(client_metadata.tty())
            })
            .collect()
    }
    /// Record the terminal size of every attached client, keyed by client id.
    pub fn set_client_sizes(&mut self, client_sizes: BTreeMap<ClientId, Size>) {
        self.client_sizes = client_sizes;
    }
    pub fn set_client_ttys(&mut self, client_ttys: BTreeMap<ClientId, String>) {
        self.client_ttys = client_ttys;
    }
    pub fn set_client_rootshell_panes(
        &mut self,
        client_rootshell_panes: BTreeMap<ClientId, String>,
    ) {
        self.client_rootshell_panes = client_rootshell_panes;
    }
    pub fn set_client_idle_secs(&mut self, client_idle_secs: BTreeMap<ClientId, u64>) {
        self.client_idle_secs = client_idle_secs;
    }
    /// Every client this layout knows about, and the pane each one is focused on.
    ///
    /// Both pane layers are read, not just the one on screen: floating panes are visible per tab
    /// while focus is per client, so a client focused on a tiled pane in a tab where someone else
    /// has floating panes up is a client with no row at all if only one layer is read. The layer
    /// that is off screen goes in first, so a client that appears in both - its focus in the
    /// hidden layer being only a memory of where it will return - is described by the layer it is
    /// actually looking at.
    pub fn all_clients_metadata(&self) -> BTreeMap<ClientId, ClientMetadata> {
        let mut clients_metadata: BTreeMap<ClientId, ClientMetadata> = BTreeMap::new();
        for tab in &self.tabs {
            let (hidden_panes, visible_panes) = if tab.hide_floating_panes {
                (&tab.floating_panes, &tab.tiled_panes)
            } else {
                (&tab.tiled_panes, &tab.floating_panes)
            };
            for pane in hidden_panes.iter().chain(visible_panes.iter()) {
                for focused_client in &pane.focused_clients {
                    clients_metadata.insert(
                        *focused_client,
                        ClientMetadata {
                            pane_id: pane.id.clone(),
                            command: pane.run.clone(),
                            terminal_size: self.client_sizes.get(focused_client).copied(),
                            tty: self.client_ttys.get(focused_client).cloned(),
                        },
                    );
                }
            }
        }
        clients_metadata
    }
    pub fn set_session_attention_muted(&mut self, session_attention_muted: bool) {
        self.session_attention_muted = session_attention_muted;
    }
    pub fn set_last_tab_attention_muted(&mut self, attention_muted: bool) {
        if let Some(tab) = self.tabs.last_mut() {
            tab.attention_muted = attention_muted;
        }
    }
    fn has_attention_flags(&self) -> bool {
        self.session_attention_muted
            || self.tabs.iter().any(|tab| {
                tab.attention_muted
                    || tab
                        .tiled_panes
                        .iter()
                        .chain(tab.floating_panes.iter())
                        .any(|p| p.attention_muted || p.ignore_output)
            })
    }
    /// A digest of everything this metadata contributes to the serialized layout.
    ///
    /// `is_dirty` answers a different question - whether the session has diverged from the layout
    /// that built it - and a session can be clean and still have changed. Renaming a pane changes
    /// no pane count, no tab and no command, so a clean session that renames a pane is dirty by
    /// nothing and its resurrection cache keeps the old name for as long as the session stays
    /// clean. Every serialized attribute has that shape: cwd, geometry, pinning, borderlessness,
    /// focus, uuid, handle, colours, viewport contents.
    ///
    /// So the caller compares this digest against the one at the last write instead of asking
    /// whether the session diverges from its layout. It is computed from the metadata the
    /// serialization tick has already gathered - no serialization, no extra work in the panes.
    ///
    /// What goes in is exactly what reaches `GlobalLayoutManifest`, and both structs are
    /// destructured field by field so that a field added later fails to compile until someone
    /// decides which side of this it belongs on.
    ///
    /// Two fields are deliberately left out:
    /// - `default_layout`: `Screen` hands the same layout to every tick, so it cannot change
    ///   between two of them. Hashing its template and both swap-layout lists every tick would
    ///   cost more than the whole rest of the digest.
    /// - `default_editor`: it is not serialized. What it decides - whether a pane's command is
    ///   rewritten into `Run::EditFile` - is already in that pane's `run`.
    pub fn serialization_fingerprint(&self) -> u64 {
        let SessionLayoutMetadata {
            default_layout: _,
            global_cwd,
            default_shell,
            default_editor: _,
            tabs,
            client_sizes: _,
            client_ttys: _,
            client_rootshell_panes: _,
            client_idle_secs: _,
            session_attention_muted,
        } = self;
        let mut hasher = DefaultHasher::new();
        session_attention_muted.hash(&mut hasher);
        global_cwd.hash(&mut hasher);
        default_shell.hash(&mut hasher);
        tabs.len().hash(&mut hasher);
        for tab in tabs {
            tab.hash_serialized_fields(&mut hasher);
        }
        hasher.finish()
    }
    pub fn is_dirty(&self) -> bool {
        if self.has_attention_flags()
            || self.tabs.iter().any(|tab| {
                tab.tiled_panes
                    .iter()
                    .any(|pane| pane.stack_orientation.is_some())
            })
        {
            return true;
        }
        // here we check to see if the serialized layout would be different than the base one, and
        // thus is "dirty". A layout is considered dirty if one of the following is true:
        // 1. The current number of panes is different than the number of panes in the base layout
        //    (meaning a pane was opened or closed)
        // 2. One or more terminal panes are running a command that is not the default shell
        // 3. The tabs no longer match the base layout's tabs - one was renamed, added, closed or
        //    MOVED
        let base_layout_pane_count = self.default_layout.pane_count();
        let current_pane_count = self.pane_count();
        if current_pane_count != base_layout_pane_count {
            return true;
        }
        if self.tabs_diverge_from_base_layout() {
            return true;
        }
        for tab in &self.tabs {
            for tiled_pane in &tab.tiled_panes {
                match tiled_pane.run.as_ref() {
                    Some(Run::Command(run_command)) => {
                        if !Self::is_default_shell(
                            self.default_shell.as_ref(),
                            &run_command.command.display().to_string(),
                            &run_command.args,
                        ) {
                            return true;
                        }
                    },
                    Some(Run::EditFile(_, _, _)) => return true,
                    _ => {},
                }
            }
            for floating_pane in &tab.floating_panes {
                match floating_pane.run.as_ref() {
                    Some(Run::Command(run_command)) => {
                        if !Self::is_default_shell(
                            self.default_shell.as_ref(),
                            &run_command.command.display().to_string(),
                            &run_command.args,
                        ) {
                            return true;
                        }
                    },
                    Some(Run::EditFile(_, _, _)) => return true,
                    _ => {},
                }
            }
        }
        false
    }
    /// Whether the tab list differs from the one the base layout describes - in count, in name, or
    /// in ORDER.
    ///
    /// Moving a tab changes none of the things `is_dirty` used to look at: the pane count is the
    /// same and so are the commands. A session that is otherwise clean therefore never writes its
    /// layout again after a move, the copy on disk keeps the pre-move order, and the next restart
    /// that resurrects from that copy hands the tab back where it started - silently, and every
    /// time, since nothing ever marks it dirty.
    ///
    /// A base layout with no tabs of its own says nothing about the tabs a session grew, so it is
    /// not compared. An unnamed base tab matches any name for the same reason: the layout did not
    /// ask for one, so a session that named it itself has not diverged. The cost of that wildcard
    /// is that a move between two tabs the layout left unnamed is not seen; the alternative -
    /// comparing against the default `Tab #n` names - calls every such session dirty forever.
    ///
    fn tabs_diverge_from_base_layout(&self) -> bool {
        let base_tabs = &self.default_layout.tabs;
        if base_tabs.is_empty() {
            return false;
        }
        if base_tabs.len() != self.tabs.len() {
            return true;
        }
        base_tabs
            .iter()
            .zip(self.tabs.iter())
            .any(|((base_name, _, _), tab)| match (base_name, &tab.name) {
                (Some(base_name), Some(name)) => base_name != name,
                (Some(_), None) => true,
                (None, _) => false,
            })
    }
    fn pane_count(&self) -> usize {
        let mut pane_count = 0;
        for tab in &self.tabs {
            for tiled_pane in &tab.tiled_panes {
                if !self.should_exclude_from_count(tiled_pane) {
                    pane_count += 1;
                }
            }
            for floating_pane in &tab.floating_panes {
                if !self.should_exclude_from_count(floating_pane) {
                    pane_count += 1;
                }
            }
        }
        pane_count
    }
    fn should_exclude_from_count(&self, pane: &PaneLayoutMetadata) -> bool {
        if let Some(Run::Plugin(run_plugin)) = &pane.run {
            let location_string = run_plugin.location_string();
            if location_string == "zellij:about" {
                return true;
            }
            if location_string == "zellij:session-manager" {
                return true;
            }
            if location_string == "zellij:plugin-manager" {
                return true;
            }
            if location_string == "zellij:configuration" {
                return true;
            }
            if location_string == "zellij:share" {
                return true;
            }
        }
        false
    }
    fn is_default_shell(
        default_shell: Option<&PathBuf>,
        command_name: &String,
        args: &Vec<String>,
    ) -> bool {
        default_shell
            .as_ref()
            .map(|c| c.display().to_string())
            .as_ref()
            == Some(command_name)
            && args.is_empty()
    }
}

impl SessionLayoutMetadata {
    /// The tab names in the order they were added - which is the order a restored session gets
    /// its tabs back in.
    #[cfg(test)]
    pub fn tab_names(&self) -> Vec<String> {
        self.tabs
            .iter()
            .map(|tab| tab.name.clone().unwrap_or_default())
            .collect()
    }
    /// What the serialized layout would record for this terminal pane.
    #[cfg(test)]
    pub fn terminal_run(&self, terminal_id: u32) -> Option<&Run> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.tiled_panes.iter().chain(tab.floating_panes.iter()))
            .find(|pane| pane.id == PaneId::Terminal(terminal_id))
            .and_then(|pane| pane.run.as_ref())
    }
    #[cfg(test)]
    pub fn terminal_prefill_pending(&self, terminal_id: u32) -> Option<bool> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.tiled_panes.iter().chain(tab.floating_panes.iter()))
            .find(|pane| pane.id == PaneId::Terminal(terminal_id))
            .map(|pane| pane.prefill_pending)
    }
    /// Whether any terminal pane runs a harness this build knows: claude, codex, opencode, pi or
    /// agy.
    pub fn runs_a_known_agent(&self) -> bool {
        self.tabs
            .iter()
            .flat_map(|tab| tab.tiled_panes.iter().chain(tab.floating_panes.iter()))
            .any(|pane| match (&pane.id, pane.run.as_ref()) {
                (PaneId::Terminal(_), Some(Run::Command(run_command))) => {
                    harness_for_command(&run_command.command.display().to_string()).is_some()
                },
                _ => false,
            })
    }
    pub fn add_tab(
        &mut self,
        name: String,
        is_focused: bool,
        hide_floating_panes: bool,
        tiled_panes: Vec<PaneLayoutMetadata>,
        floating_panes: Vec<PaneLayoutMetadata>,
    ) {
        self.tabs.push(TabLayoutMetadata {
            name: Some(name),
            is_focused,
            hide_floating_panes,
            tiled_panes,
            floating_panes,
            attention_muted: false,
        })
    }
    pub fn all_terminal_ids(&self) -> Vec<u32> {
        let mut terminal_ids = vec![];
        for tab in &self.tabs {
            for pane_layout_metadata in &tab.tiled_panes {
                if let PaneId::Terminal(id) = pane_layout_metadata.id {
                    terminal_ids.push(id);
                }
            }
            for pane_layout_metadata in &tab.floating_panes {
                if let PaneId::Terminal(id) = pane_layout_metadata.id {
                    terminal_ids.push(id);
                }
            }
        }
        terminal_ids
    }
    /// The terminal panes whose own process is the command they were opened with - a command
    /// pane or an editor - rather than a shell. Their children are the command's helpers, not jobs
    /// a user started, so discovery must not mistake the newest of them for what the pane runs.
    pub fn command_terminal_ids(&self) -> HashSet<u32> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.tiled_panes.iter().chain(tab.floating_panes.iter()))
            .filter(|pane| matches!(pane.run, Some(Run::Command(_)) | Some(Run::EditFile(..))))
            .filter_map(|pane| match pane.id {
                PaneId::Terminal(id) => Some(id),
                PaneId::Plugin(_) => None,
            })
            .collect()
    }
    pub fn all_plugin_ids(&self) -> Vec<u32> {
        let mut plugin_ids = vec![];
        for tab in &self.tabs {
            for pane_layout_metadata in &tab.tiled_panes {
                if let PaneId::Plugin(id) = pane_layout_metadata.id {
                    plugin_ids.push(id);
                }
            }
            for pane_layout_metadata in &tab.floating_panes {
                if let PaneId::Plugin(id) = pane_layout_metadata.id {
                    plugin_ids.push(id);
                }
            }
        }
        plugin_ids
    }
    pub fn remove_plugin_from_layout(&mut self, plugin_id_to_remove: u32) {
        for tab in &mut self.tabs {
            // Filter tiled panes
            tab.tiled_panes.retain(|pane| {
                if let PaneId::Plugin(id) = pane.id {
                    id != plugin_id_to_remove
                } else {
                    true
                }
            });

            // Filter floating panes
            tab.floating_panes.retain(|pane| {
                if let PaneId::Plugin(id) = pane.id {
                    id != plugin_id_to_remove
                } else {
                    true
                }
            });
        }
    }
    pub fn update_terminal_commands(
        &mut self,
        mut terminal_ids_to_commands: HashMap<u32, Vec<String>>,
    ) {
        let mut update_cmd_in_pane_metadata = |pane_layout_metadata: &mut PaneLayoutMetadata| {
            if let PaneId::Terminal(id) = pane_layout_metadata.id {
                if let Some(command) = terminal_ids_to_commands.remove(&id) {
                    let mut command_line = command.iter();
                    if let Some(command_name) = command_line.next() {
                        let args: Vec<String> = command_line.map(|c| c.to_owned()).collect();
                        if Self::is_default_shell(self.default_shell.as_ref(), &command_name, &args)
                        {
                            pane_layout_metadata.run = None;
                        } else {
                            let mut run_command = RunCommand::new(PathBuf::from(command_name));
                            run_command.args = args;
                            pane_layout_metadata.run = Some(Run::Command(run_command));
                        }
                    }
                }
            }
        };
        for tab in self.tabs.iter_mut() {
            for pane_layout_metadata in tab.tiled_panes.iter_mut() {
                update_cmd_in_pane_metadata(pane_layout_metadata);
            }
            for pane_layout_metadata in tab.floating_panes.iter_mut() {
                update_cmd_in_pane_metadata(pane_layout_metadata);
            }
        }
    }
    pub fn update_terminal_cwds(&mut self, mut terminal_ids_to_cwds: HashMap<u32, PathBuf>) {
        if let Some(common_path_between_cwds) =
            common_path_all(terminal_ids_to_cwds.values().map(|p| p.as_path()))
        {
            terminal_ids_to_cwds.values_mut().for_each(|p| {
                if let Ok(stripped) = p.strip_prefix(&common_path_between_cwds) {
                    *p = PathBuf::from(stripped)
                }
            });
            self.global_cwd = Some(PathBuf::from(common_path_between_cwds));
        }
        let mut update_cwd_in_pane_metadata = |pane_layout_metadata: &mut PaneLayoutMetadata| {
            if let PaneId::Terminal(id) = pane_layout_metadata.id {
                if let Some(cwd) = terminal_ids_to_cwds.remove(&id) {
                    pane_layout_metadata.cwd = Some(cwd);
                }
            }
        };
        for tab in self.tabs.iter_mut() {
            for pane_layout_metadata in tab.tiled_panes.iter_mut() {
                update_cwd_in_pane_metadata(pane_layout_metadata);
            }
            for pane_layout_metadata in tab.floating_panes.iter_mut() {
                update_cwd_in_pane_metadata(pane_layout_metadata);
            }
        }
    }
    pub fn update_plugin_cmds(&mut self, mut plugin_ids_to_run_plugins: HashMap<u32, RunPlugin>) {
        let mut update_cmd_in_pane_metadata = |pane_layout_metadata: &mut PaneLayoutMetadata| {
            if let PaneId::Plugin(id) = pane_layout_metadata.id {
                if let Some(run_plugin) = plugin_ids_to_run_plugins.remove(&id) {
                    pane_layout_metadata.run =
                        Some(Run::Plugin(RunPluginOrAlias::RunPlugin(run_plugin)));
                }
            }
        };
        for tab in self.tabs.iter_mut() {
            for pane_layout_metadata in tab.tiled_panes.iter_mut() {
                update_cmd_in_pane_metadata(pane_layout_metadata);
            }
            for pane_layout_metadata in tab.floating_panes.iter_mut() {
                update_cmd_in_pane_metadata(pane_layout_metadata);
            }
        }
    }
    pub fn update_default_editor(&mut self, default_editor: &Option<PathBuf>) {
        let default_editor = default_editor.clone().unwrap_or_else(|| {
            PathBuf::from(
                std::env::var("EDITOR")
                    .unwrap_or_else(|_| std::env::var("VISUAL").unwrap_or_else(|_| "vi".into())),
            )
        });
        self.default_editor = Some(default_editor);
    }
    pub fn detect_editor_panes(&mut self) {
        let default_editor = match &self.default_editor {
            Some(e) => e.clone(),
            None => return,
        };
        let editor_binary_name = default_editor
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();

        let is_vim_family = |name: &str| matches!(name, "vim" | "nvim" | "emacs" | "nano" | "kak");
        let is_helix = |name: &str| matches!(name, "hx" | "helix");
        // Narrow vi/vim lineage used for cross-matching.
        // These are argument-compatible and commonly aliased to one another.
        let is_vi_vim = |name: &str| matches!(name, "vi" | "vim" | "nvim");

        let configured_is_vi_vim = is_vi_vim(&editor_binary_name);
        let configured_is_helix = is_helix(&editor_binary_name);

        let upgrade_pane = |pane: &mut PaneLayoutMetadata| {
            if let Some(Run::Command(run_command)) = &pane.run {
                let command_binary_name = run_command
                    .command
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                let is_editor = !editor_binary_name.is_empty()
                    && (command_binary_name == editor_binary_name
                        || run_command.command == default_editor
                        || (configured_is_vi_vim && is_vi_vim(&command_binary_name))
                        || (configured_is_helix && is_helix(&command_binary_name)));
                if !is_editor {
                    return;
                }

                let args = &run_command.args;
                let binary = &command_binary_name;

                let edit_file: Option<(PathBuf, Option<usize>)> = if is_vim_family(binary) {
                    match args.len() {
                        1 => args
                            .first()
                            .filter(|f| !f.starts_with('-'))
                            .map(|f| (PathBuf::from(f), None)),
                        2 => match (args.first(), args.get(1)) {
                            (Some(line_arg), Some(file)) => line_arg
                                .strip_prefix('+')
                                .and_then(|n| n.parse::<usize>().ok())
                                .map(|line| (PathBuf::from(file), Some(line))),
                            _ => None,
                        },
                        _ => None,
                    }
                } else if is_helix(binary) {
                    if args.len() == 1 {
                        args.first().and_then(|arg| {
                            if let Some(colon_pos) = arg.rfind(':') {
                                let file_part = &arg[..colon_pos];
                                if let Some(line) = arg
                                    .get(colon_pos + 1..)
                                    .and_then(|s| s.parse::<usize>().ok())
                                {
                                    return Some((PathBuf::from(file_part), Some(line)));
                                }
                            }
                            Some((PathBuf::from(arg.as_str()), None))
                        })
                    } else {
                        None
                    }
                } else {
                    if args.len() == 1 {
                        args.first()
                            .filter(|f| !f.starts_with('-'))
                            .map(|f| (PathBuf::from(f), None))
                    } else {
                        None
                    }
                };

                if let Some((file_path, line_number)) = edit_file {
                    pane.run = Some(Run::EditFile(file_path, line_number, None));
                }
            }
        };

        for tab in self.tabs.iter_mut() {
            for pane in tab.tiled_panes.iter_mut() {
                upgrade_pane(pane);
            }
            for pane in tab.floating_panes.iter_mut() {
                upgrade_pane(pane);
            }
        }
    }
    /// Appends resume arguments to the recorded command of any pane a `resurrect_command_hints`
    /// entry applies to, so that the resurrected pane offers to resume the tool's session instead
    /// of starting a new one.
    ///
    /// The recorded argv0 is kept, path and all. For a harness this build knows, the hint's words
    /// replace the whole observed argv, so the pane holds only the bare resume; for any other
    /// command the hint only appends to the observed argv. See `ResurrectCommandHint::args_for`.
    ///
    /// `read_env` is the seam over the platform: it is handed a terminal id and a variable name and
    /// returns the value found in that pane's processes. Everything the hints decide is here;
    /// everything about processes is on the other side of that closure.
    ///
    /// A pane is left exactly as it was whenever anything does not line up - no hint matches, the
    /// variable is not set, the observed arguments already resume. There is no failure mode: a hint
    /// that does not resolve gives the same snapshot the feature would have produced by not
    /// existing.
    pub fn apply_resurrect_command_hints<F>(
        &mut self,
        hints: &ResurrectCommandHints,
        mut read_env: F,
    ) where
        F: FnMut(u32, &str) -> Option<String>,
    {
        if hints.is_empty() {
            return;
        }
        for tab in self.tabs.iter_mut() {
            for pane in tab
                .tiled_panes
                .iter_mut()
                .chain(tab.floating_panes.iter_mut())
            {
                let PaneId::Terminal(terminal_id) = pane.id else {
                    continue;
                };
                let Some(Run::Command(run_command)) = pane.run.as_ref() else {
                    continue;
                };
                let Some(hint) = hints.hint_for(&run_command.command.display().to_string()) else {
                    continue;
                };
                let Some(env_value) = read_env(terminal_id, &hint.env) else {
                    continue;
                };
                let command = run_command.command.display().to_string();
                let Some(args) = hint.args_for(&command, &run_command.args, &env_value) else {
                    log::debug!(
                        "resurrect_command_hints {:?}: resume_args {:?} add nothing to the observed \
                         command of terminal {}",
                        hint.name,
                        hint.resume_args,
                        terminal_id
                    );
                    continue;
                };
                let mut rewritten = run_command.clone();
                rewritten.args = args;
                log::debug!(
                    "resurrect_command_hints {:?}: recording {:?} {:?} for terminal {}",
                    hint.name,
                    rewritten.command,
                    rewritten.args,
                    terminal_id
                );
                pane.run = Some(Run::Command(rewritten));
            }
        }
    }
    /// Records every agent pane with the bare resume of the session its agent process holds NOW,
    /// in place of its whole observed argv: `claude --resume <id>`, `codex resume <id>`,
    /// `opencode --session <id>`, `pi --session <id>`, `agy --conversation <id>`. Launch flags and a launch prompt are
    /// dropped; a kept prompt is sent again as a new turn when Enter re-runs the pane.
    ///
    /// `live_session_id` is the seam over the platform: handed a terminal id, the harness kind and
    /// the recorded command, it returns `Some(Some(id))` for the session the agent in that pane
    /// holds, `Some(None)` when it looked and found none, and `None` when this pane is not to be
    /// asked. It runs AFTER the hints, so the live session is the one that stays.
    ///
    /// A pane that was asked and has no session is recorded with the bare resume of the id its
    /// arguments name, or with the agent's bare picker when they name none - never with a "newest
    /// session" flag, whether the argv or a configured hint put it there.
    pub fn pin_live_agent_sessions<F>(&mut self, mut live_session_id: F)
    where
        F: FnMut(u32, &str, &str) -> Option<Option<String>>,
    {
        for tab in self.tabs.iter_mut() {
            for pane in tab
                .tiled_panes
                .iter_mut()
                .chain(tab.floating_panes.iter_mut())
            {
                let PaneId::Terminal(terminal_id) = pane.id else {
                    continue;
                };
                let Some(Run::Command(run_command)) = pane.run.as_mut() else {
                    continue;
                };
                let command = run_command.command.display().to_string();
                let Some(harness) = harness_for_command(&command) else {
                    continue;
                };
                let Some(found) = live_session_id(terminal_id, harness.kind, &command) else {
                    continue;
                };
                let Some(session_id) = found else {
                    if let Some(args) = builtin_resume_args(&command, &run_command.args) {
                        run_command.args = args;
                    }
                    continue;
                };
                let Some(args) = args_for_session_keeping(&command, &session_id, &run_command.args)
                else {
                    continue;
                };
                run_command.args = args;
                log::debug!(
                    "resurrect: terminal {} records {}'s live session {}",
                    terminal_id,
                    harness.kind,
                    session_id
                );
            }
        }
    }
    /// fork: drops from every agent pane's recorded resume the kept launch flags that only repeat
    /// the harness's configured default (`--dangerously-skip-permissions` where claude's settings
    /// already default to bypass). `config_default` answers for one harness; it is asked once per
    /// harness that has a pane here, and never for a harness with no config default.
    pub fn drop_flags_repeating_defaults<F>(&mut self, mut config_default: F)
    where
        F: FnMut(&'static AgentHarness) -> ConfigAnswer,
    {
        let mut answers: HashMap<&'static str, ConfigAnswer> = HashMap::new();
        for tab in self.tabs.iter_mut() {
            for pane in tab
                .tiled_panes
                .iter_mut()
                .chain(tab.floating_panes.iter_mut())
            {
                let Some(Run::Command(run_command)) = pane.run.as_mut() else {
                    continue;
                };
                let command = run_command.command.display().to_string();
                let Some(harness) = harness_for_command(&command) else {
                    continue;
                };
                if harness.config_default.is_none() {
                    continue;
                }
                let Some(resume) = agent_resume_of_kind(harness.kind) else {
                    continue;
                };
                // the flags follow the session words; a pane recorded some other way, by a
                // configured hint or an explicit override, is left as it is
                let session_words =
                    if run_command
                        .args
                        .get(..resume.session_args.len())
                        .map_or(false, |head| {
                            head.iter().zip(resume.session_args).all(|(word, want)| {
                                if *want == HINT_PLACEHOLDER {
                                    !word.starts_with('-')
                                } else {
                                    word == want
                                }
                            })
                        })
                    {
                        resume.session_args.len()
                    } else if run_command.args.starts_with(
                        &resume
                            .picker_args
                            .iter()
                            .map(|arg| (*arg).to_owned())
                            .collect::<Vec<_>>(),
                    ) {
                        resume.picker_args.len()
                    } else {
                        continue;
                    };
                let (head, flags) = run_command.args.split_at(session_words);
                if flags.is_empty() || kept_flags(harness, flags) != flags {
                    continue;
                }
                let answer = answers
                    .entry(harness.kind)
                    .or_insert_with(|| config_default(harness));
                let kept = drop_repeated_defaults(harness, flags, answer);
                if kept.len() != flags.len() {
                    let mut args = head.to_vec();
                    args.extend(kept);
                    run_command.args = args;
                }
            }
        }
    }
    /// `resurrect_commands "agents"` or `"prefill"`: keeps the command of every pane running a
    /// coding agent and drops
    /// every other one, so a restored session offers to resume its agents and nothing else.
    ///
    /// An agent is a harness this build knows - `claude`, `codex`, `opencode`, `pi`, `agy` - or a command
    /// one of `hints` names. A known harness is recorded as its bare resume: the id its arguments
    /// name, or its picker. A hinted command keeps its argv. Any other terminal pane loses its `run` and comes back as a
    /// plain shell in its directory: a long-lived tool, an editor, and a short-lived process that
    /// happened to be the newest child of an idle shell when the tick ran - a prompt being drawn,
    /// a shell init step.
    pub fn keep_only_agent_commands(&mut self, hints: Option<&ResurrectCommandHints>) {
        for tab in self.tabs.iter_mut() {
            for pane in tab
                .tiled_panes
                .iter_mut()
                .chain(tab.floating_panes.iter_mut())
            {
                if !matches!(pane.id, PaneId::Terminal(_)) {
                    continue;
                }
                match pane.run.as_mut() {
                    Some(Run::Command(run_command)) => {
                        let command = run_command.command.display().to_string();
                        if !is_resurrectable_agent(&command, hints) {
                            log::debug!(
                                "resurrect_commands: {:?} is not an agent, recording a shell",
                                command
                            );
                            pane.run = None;
                        } else if let Some(args) = builtin_resume_args(&command, &run_command.args)
                        {
                            run_command.args = args;
                        }
                    },
                    Some(Run::EditFile(..)) => pane.run = None,
                    _ => {},
                }
            }
        }
    }
    /// fork: records every pane whose prefilled resume line is still pending as the command that
    /// line types, in place of the idle shell the pane runs. `prefilled_runs` maps a terminal id to
    /// that command. Once input reaches the pane the screen stops reporting it pending, and the
    /// pane is recorded as whatever it runs, like any other.
    ///
    /// Without this a pane restored by `resurrect_commands "prefill"` and serialized again before
    /// anyone touches it is recorded as a plain shell, and the next restore types nothing.
    pub fn record_pending_prefills(&mut self, prefilled_runs: &HashMap<u32, RunCommand>) {
        for tab in self.tabs.iter_mut() {
            for pane in tab
                .tiled_panes
                .iter_mut()
                .chain(tab.floating_panes.iter_mut())
            {
                let PaneId::Terminal(terminal_id) = pane.id else {
                    continue;
                };
                // whatever discovery found in the pane, nobody started it: no input has reached
                // the pane since its shell came up
                if !pane.prefill_pending {
                    continue;
                }
                if let Some(run_command) = prefilled_runs.get(&terminal_id) {
                    pane.run = Some(Run::Command(run_command.clone()));
                }
            }
        }
    }
    pub fn update_plugin_aliases_in_default_layout(&mut self, plugin_aliases: &PluginAliases) {
        self.default_layout
            .populate_plugin_aliases_in_layout(&plugin_aliases);
    }
    pub fn to_layout_metadata(&self) -> LayoutMetadata {
        // Get current timestamp for both creation and update time
        let current_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs().to_string())
            .unwrap_or_default();

        // Convert all tabs
        let tabs = self.tabs.iter().map(|tab| tab.to_tab_metadata()).collect();

        LayoutMetadata {
            tabs,
            creation_time: current_time.clone(),
            update_time: current_time,
        }
    }
}

impl Into<GlobalLayoutManifest> for SessionLayoutMetadata {
    fn into(self) -> GlobalLayoutManifest {
        GlobalLayoutManifest {
            default_layout: self.default_layout,
            default_shell: self.default_shell,
            global_cwd: self.global_cwd,
            tabs: self
                .tabs
                .into_iter()
                .map(|t| (t.name.clone().unwrap_or_default(), t.into()))
                .collect(),
            session_attention_muted: self.session_attention_muted,
        }
    }
}

impl Into<TabLayoutManifest> for TabLayoutMetadata {
    fn into(self) -> TabLayoutManifest {
        TabLayoutManifest {
            tiled_panes: self.tiled_panes.into_iter().map(|t| t.into()).collect(),
            floating_panes: self.floating_panes.into_iter().map(|t| t.into()).collect(),
            is_focused: self.is_focused,
            hide_floating_panes: self.hide_floating_panes,
            attention_muted: self.attention_muted,
        }
    }
}

impl TabLayoutMetadata {
    /// Every field of this tab that `TabLayoutManifest` carries into the serialized layout.
    /// See `SessionLayoutMetadata::serialization_fingerprint`.
    fn hash_serialized_fields(&self, hasher: &mut DefaultHasher) {
        let TabLayoutMetadata {
            name,
            tiled_panes,
            floating_panes,
            is_focused,
            hide_floating_panes,
            attention_muted,
        } = self;
        name.hash(hasher);
        is_focused.hash(hasher);
        hide_floating_panes.hash(hasher);
        attention_muted.hash(hasher);
        tiled_panes.len().hash(hasher);
        for pane in tiled_panes {
            pane.hash_serialized_fields(hasher);
        }
        floating_panes.len().hash(hasher);
        for pane in floating_panes {
            pane.hash_serialized_fields(hasher);
        }
    }
    fn to_tab_metadata(&self) -> TabMetadata {
        let mut panes = Vec::new();

        // Extract pane metadata from tiled panes
        for pane in &self.tiled_panes {
            panes.push(pane.to_pane_metadata());
        }

        // Extract pane metadata from floating panes
        for pane in &self.floating_panes {
            panes.push(pane.to_pane_metadata());
        }

        TabMetadata {
            panes,
            name: self.name.clone(),
        }
    }
}

impl Into<PaneLayoutManifest> for PaneLayoutMetadata {
    fn into(self) -> PaneLayoutManifest {
        PaneLayoutManifest {
            geom: self.geom,
            stack_orientation: self.stack_orientation,
            run: self.run,
            cwd: self.cwd,
            is_borderless: self.is_borderless,
            title: self.title,
            is_focused: self.is_focused,
            pane_contents: self.pane_contents,
            default_fg: self.default_fg,
            default_bg: self.default_bg,
            border_style: self.border_style.none_if_empty(),
            attention_muted: self.attention_muted,
            ignore_output: self.ignore_output,
            pane_uuid: self.pane_uuid,
            pane_handle: self.pane_handle,
        }
    }
}

#[derive(Default, Debug, Clone)]
pub struct TabLayoutMetadata {
    name: Option<String>,
    tiled_panes: Vec<PaneLayoutMetadata>,
    floating_panes: Vec<PaneLayoutMetadata>,
    is_focused: bool,
    hide_floating_panes: bool,
    attention_muted: bool,
}

#[derive(Debug, Clone)]
pub struct PaneLayoutMetadata {
    id: PaneId,
    geom: PaneGeom,
    stack_orientation: Option<StackListOrientation>,
    run: Option<Run>,
    cwd: Option<PathBuf>,
    is_borderless: bool,
    title: Option<String>,
    is_focused: bool,
    pane_contents: Option<String>,
    focused_clients: Vec<ClientId>,
    default_fg: Option<String>,
    default_bg: Option<String>,
    border_style: BorderStyleOverride,
    attention_muted: bool,
    ignore_output: bool,
    /// This pane's uuid, so a pane restored from the serialized layout can name what it continues.
    pane_uuid: Option<String>,
    /// This pane's handle, so a pane restored from the serialized layout comes back at it.
    pane_handle: Option<String>,
    /// fork: the screen holds a resume line for this pane that no input has consumed yet. See
    /// `SessionLayoutMetadata::record_pending_prefills`.
    prefill_pending: bool,
}

impl PaneLayoutMetadata {
    pub fn new(
        id: PaneId,
        geom: PaneGeom,
        is_borderless: bool,
        run: Option<Run>,
        title: Option<String>,
        is_focused: bool,
        pane_contents: Option<String>,
        focused_clients: Vec<ClientId>,
        default_fg: Option<String>,
        default_bg: Option<String>,
        border_style: BorderStyleOverride,
        pane_uuid: Option<String>,
        pane_handle: Option<String>,
    ) -> Self {
        PaneLayoutMetadata {
            id,
            geom,
            stack_orientation: None,
            run,
            cwd: None,
            is_borderless,
            title,
            is_focused,
            pane_contents,
            focused_clients,
            default_fg,
            default_bg,
            border_style,
            attention_muted: false,
            ignore_output: false,
            pane_uuid,
            pane_handle,
            prefill_pending: false,
        }
    }
    pub fn with_prefill_pending(mut self, prefill_pending: bool) -> Self {
        self.prefill_pending = prefill_pending;
        self
    }
    pub fn with_stack_orientation(
        mut self,
        stack_orientation: Option<StackListOrientation>,
    ) -> Self {
        self.stack_orientation = stack_orientation;
        self
    }
    pub fn with_attention_flags(mut self, attention_muted: bool, ignore_output: bool) -> Self {
        self.attention_muted = attention_muted;
        self.ignore_output = ignore_output;
        self
    }
    /// Every field of this pane that `PaneLayoutManifest` carries into the serialized layout.
    /// See `SessionLayoutMetadata::serialization_fingerprint`.
    ///
    /// The geometry is hashed through its `Debug` rendering rather than its `Hash`, on purpose:
    /// `PaneGeom`'s `PartialEq` and `Hash` both ignore `is_pinned` (see `pane_size.rs`), and the
    /// serialized layout writes `pinned`. Hashing the geometry as a geometry would therefore be
    /// blind to the one attribute of it a user can toggle from the CLI.
    ///
    /// `focused_clients` is left out: it is not serialized. `is_focused`, which is derived from it
    /// and is serialized, is included.
    fn hash_serialized_fields(&self, hasher: &mut DefaultHasher) {
        let PaneLayoutMetadata {
            id,
            geom,
            run,
            cwd,
            is_borderless,
            title,
            is_focused,
            pane_contents,
            focused_clients: _,
            default_fg,
            default_bg,
            border_style,
            attention_muted,
            ignore_output,
            stack_orientation,
            pane_uuid,
            pane_handle,
            // not serialized itself: `record_pending_prefills` turns it into `run`
            prefill_pending: _,
        } = self;
        id.hash(hasher);
        format!("{:?}", border_style).hash(hasher);
        attention_muted.hash(hasher);
        ignore_output.hash(hasher);
        format!("{:?}", stack_orientation).hash(hasher);
        format!("{:?}", geom).hash(hasher);
        format!("{:?}", run).hash(hasher);
        cwd.hash(hasher);
        is_borderless.hash(hasher);
        title.hash(hasher);
        is_focused.hash(hasher);
        pane_contents.hash(hasher);
        default_fg.hash(hasher);
        default_bg.hash(hasher);
        pane_uuid.hash(hasher);
        pane_handle.hash(hasher);
    }
    fn to_pane_metadata(&self) -> PaneMetadata {
        // Try to extract a meaningful name from the pane
        // Priority: explicit title > command name > file name > plugin location
        let name = self.title.clone().or_else(|| {
            self.run.as_ref().and_then(|run| match run {
                Run::Command(cmd) => Some(cmd.command.display().to_string()),
                Run::EditFile(path, _, _) => {
                    path.file_name().map(|n| n.to_string_lossy().to_string())
                },
                Run::Plugin(plugin) => Some(plugin.location_string()),
                Run::Cwd(_) => None,
            })
        });

        let is_plugin = matches!(self.id, PaneId::Plugin(_));

        // Detect if this is a builtin plugin
        let is_builtin_plugin = self
            .run
            .as_ref()
            .map(|run| match run {
                Run::Plugin(plugin) => plugin.is_builtin_plugin(),
                _ => false,
            })
            .unwrap_or(false);

        PaneMetadata {
            name,
            is_plugin,
            is_builtin_plugin,
        }
    }
}

pub struct ClientMetadata {
    pane_id: PaneId,
    command: Option<Run>,
    terminal_size: Option<Size>,
    tty: Option<String>,
}
impl ClientMetadata {
    pub fn terminal_size(&self) -> Option<Size> {
        self.terminal_size
    }
    pub fn tty(&self) -> Option<String> {
        self.tty.clone()
    }
    pub fn stringify_pane_id(&self) -> String {
        match self.pane_id {
            PaneId::Terminal(terminal_id) => format!("terminal_{}", terminal_id),
            PaneId::Plugin(plugin_id) => format!("plugin_{}", plugin_id),
        }
    }
    pub fn stringify_command(&self, editor: &Option<PathBuf>) -> String {
        let stringified = match &self.command {
            Some(Run::Command(..)) => {
                let (command, args) = extract_command_and_args(&self.command);
                command.map(|c| format!("{} {}", c, args.join(" ")))
            },
            Some(Run::EditFile(..)) => {
                let (file_to_edit, _line_number) = extract_edit_and_line_number(&self.command);
                editor.as_ref().and_then(|editor| {
                    file_to_edit
                        .map(|file_to_edit| format!("{} {}", editor.display(), file_to_edit))
                })
            },
            Some(Run::Plugin(..)) => {
                let (plugin, _plugin_config) = extract_plugin_and_config(&self.command);
                plugin.map(|p| format!("{}", p))
            },
            _ => None,
        };
        stringified.unwrap_or("N/A".to_owned())
    }
    pub fn get_pane_id(&self) -> PaneId {
        self.pane_id
    }
    /// The terminal this client is attached through, or `-` for one that reports none.
    pub fn stringify_tty(&self) -> String {
        self.tty.clone().unwrap_or_else(|| "-".to_owned())
    }
    /// The client's terminal size as `COLSxROWS`, or `-` for one that reports none.
    pub fn stringify_size(&self) -> String {
        self.terminal_size
            .map(|size| format!("{}x{}", size.cols, size.rows))
            .unwrap_or_else(|| "-".to_owned())
    }
    pub fn render_many(
        clients_metadata: BTreeMap<ClientId, ClientMetadata>,
        default_editor: &Option<PathBuf>,
        requesting_client_id: ClientId,
    ) -> String {
        let mut lines = vec![];
        // the first three columns are what this table has always printed, in the order it printed
        // them; the rest are the fields that used to be reachable only through --json
        lines.push(String::from(
            "CLIENT_ID ZELLIJ_PANE_ID RUNNING_COMMAND TTY             SIZE      CURRENT",
        ));

        for (client_id, client_metadata) in clients_metadata.iter() {
            // 9 - CLIENT_ID, 14 - ZELLIJ_PANE_ID, 15 - RUNNING_COMMAND, 15 - TTY, 9 - SIZE
            lines.push(format!(
                "{} {} {} {} {} {}",
                format!("{0: <9}", client_id),
                format!("{0: <14}", client_metadata.stringify_pane_id()),
                format!(
                    "{0: <15}",
                    client_metadata.stringify_command(default_editor)
                ),
                format!("{0: <15}", client_metadata.stringify_tty()),
                format!("{0: <9}", client_metadata.stringify_size()),
                *client_id == requesting_client_id,
            ));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zellij_utils::data::PaneId as ZellijPaneId;
    use zellij_utils::input::layout::TiledPaneLayout;
    use zellij_utils::pane_size::PaneGeom;

    fn make_command_pane(terminal_id: u32, command: &str, args: Vec<&str>) -> PaneLayoutMetadata {
        let mut run_command = RunCommand::new(PathBuf::from(command));
        run_command.args = args.into_iter().map(|s| s.to_string()).collect();
        PaneLayoutMetadata::new(
            PaneId::Terminal(terminal_id),
            PaneGeom::default(),
            false,
            Some(Run::Command(run_command)),
            None,
            false,
            None,
            vec![],
            None,
            None,
            Default::default(),
            None,
            None,
        )
    }

    fn make_plain_pane(terminal_id: u32) -> PaneLayoutMetadata {
        PaneLayoutMetadata::new(
            PaneId::Terminal(terminal_id),
            PaneGeom::default(),
            false,
            None,
            None,
            false,
            None,
            vec![],
            None,
            None,
            Default::default(),
            None,
            None,
        )
    }

    /// A session in exactly the shape of the layout it was built from: one plain pane per tab, the
    /// tabs named and ordered as the layout names and orders them. Nothing about it is dirty.
    fn session_matching_layout(tab_names: &[&str]) -> SessionLayoutMetadata {
        let mut layout = Layout::default();
        layout.tabs = tab_names
            .iter()
            .map(|name| (Some(name.to_string()), TiledPaneLayout::default(), vec![]))
            .collect();
        let mut session_layout_metadata = SessionLayoutMetadata::new(Box::new(layout));
        for (i, name) in tab_names.iter().enumerate() {
            session_layout_metadata.add_tab(
                name.to_string(),
                i == 0,
                false,
                vec![make_plain_pane(i as u32)],
                vec![],
            );
        }
        session_layout_metadata
    }

    fn make_edit_file_pane(
        terminal_id: u32,
        path: &str,
        line_number: Option<usize>,
    ) -> PaneLayoutMetadata {
        PaneLayoutMetadata::new(
            PaneId::Terminal(terminal_id),
            PaneGeom::default(),
            false,
            Some(Run::EditFile(PathBuf::from(path), line_number, None)),
            None,
            false,
            None,
            vec![],
            None,
            None,
            Default::default(),
            None,
            None,
        )
    }

    fn session_with_editor(editor: &str, panes: Vec<PaneLayoutMetadata>) -> SessionLayoutMetadata {
        let mut meta = SessionLayoutMetadata::default();
        meta.default_editor = Some(PathBuf::from(editor));
        meta.add_tab("tab1".to_string(), true, false, panes, vec![]);
        meta
    }

    #[test]
    fn command_and_editor_panes_run_their_own_command() {
        let mut meta = SessionLayoutMetadata::default();
        let mut editor = make_plain_pane(3);
        editor.run = Some(Run::EditFile(PathBuf::from("file.txt"), None, None));
        let floating_command = make_command_pane(4, "claude", vec![]);
        meta.add_tab(
            "tab1".to_string(),
            true,
            false,
            vec![
                make_command_pane(1, "claude", vec![]),
                make_plain_pane(2),
                editor,
            ],
            vec![floating_command],
        );
        assert_eq!(meta.command_terminal_ids(), HashSet::from([1, 3, 4]));
    }

    fn get_first_tiled_run(meta: &SessionLayoutMetadata) -> Option<&Run> {
        meta.tabs[0].tiled_panes[0].run.as_ref()
    }

    #[test]
    fn detects_editor_pane_no_line_number() {
        let pane = make_command_pane(1, "nvim", vec!["file.txt"]);
        let mut meta = session_with_editor("nvim", vec![pane]);
        meta.detect_editor_panes();
        assert_eq!(
            get_first_tiled_run(&meta),
            Some(&Run::EditFile(PathBuf::from("file.txt"), None, None))
        );
    }

    #[test]
    fn detects_editor_pane_with_line_number_vim_family() {
        let pane = make_command_pane(1, "nvim", vec!["+50", "file.txt"]);
        let mut meta = session_with_editor("nvim", vec![pane]);
        meta.detect_editor_panes();
        assert_eq!(
            get_first_tiled_run(&meta),
            Some(&Run::EditFile(PathBuf::from("file.txt"), Some(50), None))
        );
    }

    #[test]
    fn detects_editor_pane_with_line_number_helix() {
        let pane = make_command_pane(1, "hx", vec!["file.txt:50"]);
        let mut meta = session_with_editor("hx", vec![pane]);
        meta.detect_editor_panes();
        assert_eq!(
            get_first_tiled_run(&meta),
            Some(&Run::EditFile(PathBuf::from("file.txt"), Some(50), None))
        );
    }

    #[test]
    fn detects_editor_pane_helix_no_line_number() {
        let pane = make_command_pane(1, "helix", vec!["file.txt"]);
        let mut meta = session_with_editor("helix", vec![pane]);
        meta.detect_editor_panes();
        assert_eq!(
            get_first_tiled_run(&meta),
            Some(&Run::EditFile(PathBuf::from("file.txt"), None, None))
        );
    }

    #[test]
    fn skips_non_editor_command() {
        let pane = make_command_pane(1, "grep", vec!["pattern", "file.txt"]);
        let mut meta = session_with_editor("nvim", vec![pane]);
        meta.detect_editor_panes();
        // Run::Command(grep ...) unchanged
        match get_first_tiled_run(&meta) {
            Some(Run::Command(rc)) => {
                assert_eq!(rc.command, PathBuf::from("grep"));
            },
            other => panic!("expected Command, got {:?}", other),
        }
    }

    #[test]
    fn skips_editor_with_no_args() {
        let pane = make_command_pane(1, "nvim", vec![]);
        let mut meta = session_with_editor("nvim", vec![pane]);
        meta.detect_editor_panes();
        match get_first_tiled_run(&meta) {
            Some(Run::Command(rc)) => {
                assert_eq!(rc.command, PathBuf::from("nvim"));
                assert!(rc.args.is_empty());
            },
            other => panic!("expected Command, got {:?}", other),
        }
    }

    #[test]
    fn skips_editor_with_multiple_files() {
        let pane = make_command_pane(1, "nvim", vec!["a.txt", "b.txt"]);
        let mut meta = session_with_editor("nvim", vec![pane]);
        meta.detect_editor_panes();
        match get_first_tiled_run(&meta) {
            Some(Run::Command(rc)) => {
                assert_eq!(rc.command, PathBuf::from("nvim"));
                assert_eq!(rc.args, vec!["a.txt", "b.txt"]);
            },
            other => panic!("expected Command, got {:?}", other),
        }
    }

    #[test]
    fn detects_editor_matching_by_binary_name() {
        // configured as /usr/bin/nvim, running as nvim
        let pane = make_command_pane(1, "nvim", vec!["file.txt"]);
        let mut meta = session_with_editor("/usr/bin/nvim", vec![pane]);
        meta.detect_editor_panes();
        assert_eq!(
            get_first_tiled_run(&meta),
            Some(&Run::EditFile(PathBuf::from("file.txt"), None, None))
        );
    }

    #[test]
    fn does_not_affect_existing_edit_file_run() {
        let pane = make_edit_file_pane(1, "file.txt", Some(10));
        let mut meta = session_with_editor("nvim", vec![pane]);
        meta.detect_editor_panes();
        assert_eq!(
            get_first_tiled_run(&meta),
            Some(&Run::EditFile(PathBuf::from("file.txt"), Some(10), None))
        );
    }

    #[test]
    fn detects_vi_when_editor_is_vim() {
        // configured as vim, pane running vi (common alias)
        let pane = make_command_pane(1, "vi", vec!["file.txt"]);
        let mut meta = session_with_editor("vim", vec![pane]);
        meta.detect_editor_panes();
        assert_eq!(
            get_first_tiled_run(&meta),
            Some(&Run::EditFile(PathBuf::from("file.txt"), None, None))
        );
    }

    #[test]
    fn detects_nvim_when_editor_is_vi() {
        // configured as vi, pane running nvim
        let pane = make_command_pane(1, "nvim", vec!["file.txt"]);
        let mut meta = session_with_editor("vi", vec![pane]);
        meta.detect_editor_panes();
        assert_eq!(
            get_first_tiled_run(&meta),
            Some(&Run::EditFile(PathBuf::from("file.txt"), None, None))
        );
    }

    #[test]
    fn does_not_cross_match_vim_with_emacs() {
        // configured as emacs, pane running vim — NOT cross-matched
        let pane = make_command_pane(1, "vim", vec!["file.txt"]);
        let mut meta = session_with_editor("emacs", vec![pane]);
        meta.detect_editor_panes();
        match get_first_tiled_run(&meta) {
            Some(Run::Command(rc)) => assert_eq!(rc.command, PathBuf::from("vim")),
            other => panic!("expected Command, got {:?}", other),
        }
    }

    #[test]
    fn detects_hx_when_editor_is_helix() {
        let pane = make_command_pane(1, "hx", vec!["file.txt"]);
        let mut meta = session_with_editor("helix", vec![pane]);
        meta.detect_editor_panes();
        assert_eq!(
            get_first_tiled_run(&meta),
            Some(&Run::EditFile(PathBuf::from("file.txt"), None, None))
        );
    }

    fn hints(entries: &[(&str, &str, &str)]) -> ResurrectCommandHints {
        let mut hints = ResurrectCommandHints::default();
        for (match_command, env, resume_args) in entries {
            hints.push(
                zellij_utils::resurrect_command_hints::ResurrectCommandHint {
                    name: match_command.to_string(),
                    match_command: match_command.to_string(),
                    env: env.to_string(),
                    resume_args: resume_args.to_string(),
                },
            );
        }
        hints
    }

    fn session_with_panes(panes: Vec<PaneLayoutMetadata>) -> SessionLayoutMetadata {
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab("tab1".to_string(), true, false, panes, vec![]);
        meta
    }

    /// The env-reading seam every test below stands in for: a fixed answer, so that what is
    /// exercised is the decision and not the platform.
    fn env_always(value: Option<&str>) -> impl FnMut(u32, &str) -> Option<String> {
        let value = value.map(|v| v.to_string());
        move |_terminal_id, _var| value.clone()
    }

    #[test]
    fn appends_resume_args_when_the_variable_is_found() {
        let mut meta = session_with_panes(vec![make_command_pane(1, "claude", vec![])]);
        meta.apply_resurrect_command_hints(
            &hints(&[("claude", "CLAUDE_CODE_SESSION_ID", "--continue")]),
            env_always(Some("abc-123")),
        );
        match get_first_tiled_run(&meta) {
            Some(Run::Command(rc)) => {
                assert_eq!(rc.command, PathBuf::from("claude"));
                assert_eq!(rc.args, vec!["--continue".to_owned()]);
            },
            other => panic!("expected Command, got {:?}", other),
        }
    }

    /// A hint used to REPLACE the command line, so the recorded command lost its path. The path
    /// is kept. For a tool this build has no session words for, so is every observed argument:
    /// the observed argv plus the resume flag, and nothing else.
    #[test]
    fn keeps_the_observed_path_and_an_unknown_tools_arguments() {
        let mut meta = session_with_panes(vec![
            make_command_pane(1, "/opt/homebrew/bin/claude", vec!["--model", "opus"]),
            make_command_pane(2, "/opt/bin/aider", vec!["--model", "opus"]),
        ]);
        meta.apply_resurrect_command_hints(
            &hints(&[
                ("claude", "CLAUDE_CODE_SESSION_ID", "--continue"),
                ("aider", "AIDER_ID", "--restore-chat-history"),
            ]),
            env_always(Some("abc-123")),
        );
        assert_eq!(
            command_line(&meta, 0),
            Some((
                "/opt/homebrew/bin/claude".to_owned(),
                owned(&["--continue"])
            ))
        );
        assert_eq!(
            command_line(&meta, 1),
            Some((
                "/opt/bin/aider".to_owned(),
                owned(&["--model", "opus", "--restore-chat-history"])
            ))
        );
    }

    /// A pane of a tool this build has no session words for, that already ran the hint's resume
    /// flag, is recorded exactly as it ran. The environment value is a detector here, and must
    /// not become a second, contradictory resume argument.
    #[test]
    fn observed_arguments_that_already_resume_are_left_alone() {
        let mut meta = session_with_panes(vec![make_command_pane(
            1,
            "aider",
            vec!["--model", "opus", "--restore-chat-history"],
        )]);
        meta.apply_resurrect_command_hints(
            &hints(&[("aider", "AIDER_ID", "--restore-chat-history")]),
            env_always(Some("an-internal-session-id")),
        );
        assert_eq!(
            command_line(&meta, 0),
            Some((
                "aider".to_owned(),
                owned(&["--model", "opus", "--restore-chat-history"])
            ))
        );
    }

    #[test]
    fn leaves_the_command_alone_when_the_variable_is_missing() {
        let mut meta = session_with_panes(vec![make_command_pane(1, "claude", vec!["--verbose"])]);
        meta.apply_resurrect_command_hints(
            &hints(&[("claude", "CLAUDE_CODE_SESSION_ID", "--continue")]),
            env_always(None),
        );
        match get_first_tiled_run(&meta) {
            Some(Run::Command(rc)) => {
                assert_eq!(rc.command, PathBuf::from("claude"));
                assert_eq!(rc.args, vec!["--verbose".to_owned()]);
            },
            other => panic!("expected Command, got {:?}", other),
        }
    }

    #[test]
    fn leaves_an_unmatched_command_alone_and_never_reads_its_environment() {
        let mut meta = session_with_panes(vec![make_command_pane(1, "htop", vec![])]);
        let mut reads = 0;
        meta.apply_resurrect_command_hints(
            &hints(&[("claude", "CLAUDE_CODE_SESSION_ID", "--continue")]),
            |_terminal_id, _var| {
                reads += 1;
                Some("abc-123".to_owned())
            },
        );
        assert_eq!(reads, 0, "an unmatched pane must cost no process lookup");
        match get_first_tiled_run(&meta) {
            Some(Run::Command(rc)) => assert_eq!(rc.command, PathBuf::from("htop")),
            other => panic!("expected Command, got {:?}", other),
        }
    }

    #[test]
    fn expands_a_placeholder_that_sits_in_an_argument() {
        let mut meta = session_with_panes(vec![make_command_pane(1, "opencode", vec![])]);
        meta.apply_resurrect_command_hints(
            &hints(&[("opencode", "OPENCODE_SESSION_ID", "--session={} --continue")]),
            env_always(Some("xyz")),
        );
        match get_first_tiled_run(&meta) {
            Some(Run::Command(rc)) => {
                assert_eq!(rc.command, PathBuf::from("opencode"));
                assert_eq!(
                    rc.args,
                    vec!["--session=xyz".to_owned(), "--continue".to_owned()]
                );
            },
            other => panic!("expected Command, got {:?}", other),
        }
    }

    #[test]
    fn no_hints_configured_changes_nothing() {
        let mut meta = session_with_panes(vec![make_command_pane(1, "claude", vec![])]);
        meta.apply_resurrect_command_hints(
            &ResurrectCommandHints::default(),
            env_always(Some("abc-123")),
        );
        match get_first_tiled_run(&meta) {
            Some(Run::Command(rc)) => {
                assert_eq!(rc.command, PathBuf::from("claude"));
                assert!(rc.args.is_empty());
            },
            other => panic!("expected Command, got {:?}", other),
        }
    }

    #[test]
    fn a_pane_running_no_command_is_untouched() {
        let mut pane = make_command_pane(1, "claude", vec![]);
        pane.run = None;
        let mut meta = session_with_panes(vec![pane]);
        meta.apply_resurrect_command_hints(
            &hints(&[("claude", "CLAUDE_CODE_SESSION_ID", "--continue")]),
            env_always(Some("abc-123")),
        );
        assert_eq!(get_first_tiled_run(&meta), None);
    }

    #[test]
    fn floating_panes_get_resume_args_too() {
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab(
            "tab1".to_string(),
            true,
            false,
            vec![],
            vec![make_command_pane(1, "claude", vec![])],
        );
        meta.apply_resurrect_command_hints(
            &hints(&[("claude", "CLAUDE_CODE_SESSION_ID", "--continue")]),
            env_always(Some("abc-123")),
        );
        match meta.tabs[0].floating_panes[0].run.as_ref() {
            Some(Run::Command(rc)) => {
                assert_eq!(rc.args, vec!["--continue".to_owned()])
            },
            other => panic!("expected Command, got {:?}", other),
        }
    }

    #[test]
    fn absolute_file_path_preserved() {
        let pane = make_command_pane(1, "nvim", vec!["/home/user/file.txt"]);
        let mut meta = session_with_editor("nvim", vec![pane]);
        meta.detect_editor_panes();
        assert_eq!(
            get_first_tiled_run(&meta),
            Some(&Run::EditFile(
                PathBuf::from("/home/user/file.txt"),
                None,
                None
            ))
        );
    }

    fn make_focused_pane(id: PaneId, focused_clients: Vec<ClientId>) -> PaneLayoutMetadata {
        PaneLayoutMetadata::new(
            id,
            PaneGeom::default(),
            false,
            None,
            None,
            !focused_clients.is_empty(),
            None,
            focused_clients,
            None,
            None,
            Default::default(),
            None,
            None,
        )
    }

    fn focused_pane_ids(meta: &SessionLayoutMetadata) -> Vec<(ClientId, PaneId)> {
        meta.all_clients_metadata()
            .into_iter()
            .map(|(client_id, client_metadata)| (client_id, client_metadata.get_pane_id()))
            .collect()
    }

    #[test]
    fn a_panes_handle_reaches_the_serialized_layout() {
        // the wiring the snapshot rests on: what `Pane::pane_handle` reports at save time is what
        // the pane comes back under, so a handle dropped anywhere along here is a broken address
        let pane = PaneLayoutMetadata::new(
            PaneId::Terminal(1),
            PaneGeom::default(),
            false,
            None,
            None,
            false,
            None,
            vec![],
            None,
            None,
            Default::default(),
            None,
            Some("sunny-otter".to_owned()),
        );
        let manifest: PaneLayoutManifest = pane.into();
        assert_eq!(manifest.pane_handle.as_deref(), Some("sunny-otter"));
    }

    #[test]
    fn client_list_covers_both_pane_layers() {
        // client 2 is focused on a tiled pane while the tab shows floating panes: floating
        // visibility is per tab, focus is per client, so this is not a contradiction
        let tiled = make_focused_pane(PaneId::Terminal(1), vec![2]);
        let floating = make_focused_pane(PaneId::Plugin(3), vec![1]);
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab("tab1".to_string(), true, false, vec![tiled], vec![floating]);
        assert_eq!(
            focused_pane_ids(&meta),
            vec![(1, PaneId::Plugin(3)), (2, PaneId::Terminal(1))]
        );
    }

    #[test]
    fn client_list_describes_a_client_by_the_layer_it_sees() {
        // the same client is remembered by both layers - only the one on screen is where it is
        let tiled = make_focused_pane(PaneId::Terminal(1), vec![1]);
        let floating = make_focused_pane(PaneId::Terminal(2), vec![1]);

        let mut floating_shown = SessionLayoutMetadata::default();
        floating_shown.add_tab(
            "tab1".to_string(),
            true,
            false,
            vec![tiled.clone()],
            vec![floating.clone()],
        );
        assert_eq!(
            focused_pane_ids(&floating_shown),
            vec![(1, PaneId::Terminal(2))]
        );

        let mut floating_hidden = SessionLayoutMetadata::default();
        floating_hidden.add_tab("tab1".to_string(), true, true, vec![tiled], vec![floating]);
        assert_eq!(
            focused_pane_ids(&floating_hidden),
            vec![(1, PaneId::Terminal(1))]
        );
    }

    #[test]
    fn rendered_client_list_names_every_client() {
        let tiled = make_focused_pane(PaneId::Terminal(1), vec![2]);
        let floating = make_focused_pane(PaneId::Plugin(3), vec![1]);
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab("tab1".to_string(), true, false, vec![tiled], vec![floating]);
        let rendered = meta.list_clients_metadata(2);
        assert_eq!(rendered.lines().count(), 3, "a header and two clients");
        assert!(rendered.contains("plugin_3"), "{}", rendered);
        assert!(rendered.contains("terminal_1"), "{}", rendered);
    }

    #[test]
    fn rendered_client_list_carries_the_columns_json_used_to_keep() {
        let tiled = make_focused_pane(PaneId::Terminal(1), vec![2]);
        let floating = make_focused_pane(PaneId::Plugin(3), vec![1]);
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab("tab1".to_string(), true, false, vec![tiled], vec![floating]);

        let rendered = meta.list_clients_metadata(2);
        let header = rendered.lines().next().unwrap();
        for column in ["CLIENT_ID", "ZELLIJ_PANE_ID", "RUNNING_COMMAND"] {
            assert!(header.contains(column), "{}", header);
        }
        for column in ["TTY", "SIZE", "CURRENT"] {
            assert!(header.contains(column), "{}", header);
        }
        // the requesting client is the one marked, and only it
        let marked: Vec<&str> = rendered
            .lines()
            .skip(1)
            .filter(|line| line.ends_with("true"))
            .collect();
        assert_eq!(marked.len(), 1, "{}", rendered);
        assert!(marked[0].starts_with('2'), "{}", marked[0]);
    }

    #[test]
    fn a_cli_query_marks_no_client_as_current() {
        // `zellij action list-clients` runs as its own short-lived client, which is in no row
        let tiled = make_focused_pane(PaneId::Terminal(1), vec![2]);
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab("tab1".to_string(), true, false, vec![tiled], vec![]);

        let rendered = meta.list_clients_metadata(99);
        assert!(
            !rendered.lines().skip(1).any(|line| line.ends_with("true")),
            "{}",
            rendered
        );
    }

    #[test]
    fn json_client_list_carries_every_client() {
        let tiled = make_focused_pane(PaneId::Terminal(1), vec![2]);
        let floating = make_focused_pane(PaneId::Plugin(3), vec![1]);
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab("tab1".to_string(), true, false, vec![tiled], vec![floating]);

        let clients = meta.client_infos(2);
        assert_eq!(clients.len(), 2);
        assert_eq!(clients[0].client_id, 1);
        assert_eq!(clients[0].pane_id, ZellijPaneId::Plugin(3));
        assert!(!clients[0].is_current_client);
        assert_eq!(clients[1].client_id, 2);
        assert_eq!(clients[1].pane_id, ZellijPaneId::Terminal(1));
        assert!(clients[1].is_current_client, "the requesting client");
    }

    #[test]
    fn json_client_list_is_an_array_and_nothing_else() {
        let tiled = make_focused_pane(PaneId::Terminal(1), vec![2]);
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab("tab1".to_string(), true, false, vec![tiled], vec![]);
        let rendered = meta.list_clients_metadata_json(2);
        let parsed: Vec<ClientInfo> = serde_json::from_str(&rendered).expect("valid JSON array");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].client_id, 2);
    }

    #[test]
    fn json_client_list_names_the_rootshell_tab_where_a_client_had_one() {
        let tiled = make_focused_pane(PaneId::Terminal(1), vec![1, 2]);
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab("tab1".to_string(), true, false, vec![tiled], vec![]);
        meta.set_client_rootshell_panes([(2, "a-tab-uuid".to_owned())].into_iter().collect());
        let rendered = meta.list_clients_metadata_json(1);
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["client_id"], 1);
        assert!(
            parsed[0].get("rootshell_pane").is_none(),
            "absent, not null"
        );
        assert_eq!(parsed[1]["client_id"], 2);
        assert_eq!(parsed[1]["rootshell_pane"], "a-tab-uuid");
        // every ClientInfo key is still there, flat
        let as_info: Vec<ClientInfo> = serde_json::from_str(&rendered).unwrap();
        assert_eq!(as_info[1].client_id, 2);
    }

    #[test]
    fn only_a_usable_rootshell_tab_is_repeated() {
        let env = |value: &str| -> BTreeMap<String, String> {
            [("LC_ROOTSHELL_PANE".to_owned(), value.to_owned())]
                .into_iter()
                .collect()
        };
        assert_eq!(
            super::rootshell_pane_of(&env(" 00000000-0000-4000-8000-000000000001\n")).as_deref(),
            Some("00000000-0000-4000-8000-000000000001")
        );
        assert_eq!(super::rootshell_pane_of(&env("")), None);
        assert_eq!(super::rootshell_pane_of(&env("a\u{1b}]52;c;x")), None);
        assert_eq!(super::rootshell_pane_of(&env(&"x".repeat(129))), None);
        assert_eq!(super::rootshell_pane_of(&BTreeMap::new()), None);
    }

    #[test]
    fn json_client_list_is_empty_when_nobody_is_attached() {
        let meta = SessionLayoutMetadata::default();
        assert_eq!(meta.list_clients_metadata_json(1), "[]");
    }

    #[test]
    fn removing_a_plugin_takes_the_clients_focused_on_it() {
        // why the client list must not drop the plugin that asked for it: the pane it would drop
        // is the pane its clients are looking at
        let floating = make_focused_pane(PaneId::Plugin(3), vec![1, 2]);
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab("tab1".to_string(), true, false, vec![], vec![floating]);
        assert_eq!(meta.all_clients_metadata().len(), 2);
        meta.remove_plugin_from_layout(3);
        assert!(meta.all_clients_metadata().is_empty());
    }

    fn pane_focused_by(terminal_id: u32, focused_clients: Vec<ClientId>) -> PaneLayoutMetadata {
        PaneLayoutMetadata::new(
            PaneId::Terminal(terminal_id),
            PaneGeom::default(),
            false,
            None,
            None,
            !focused_clients.is_empty(),
            None,
            focused_clients,
            None,
            None,
            Default::default(),
            None,
            None,
        )
    }

    #[test]
    fn each_client_carries_the_size_of_its_own_terminal() {
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab(
            "tab1".to_string(),
            true,
            true,
            vec![pane_focused_by(1, vec![1]), pane_focused_by(2, vec![2])],
            vec![],
        );
        let mut client_sizes = BTreeMap::new();
        client_sizes.insert(
            1,
            Size {
                rows: 50,
                cols: 200,
            },
        );
        client_sizes.insert(2, Size { rows: 20, cols: 60 });
        meta.set_client_sizes(client_sizes);

        let clients = meta.all_clients_metadata();
        assert_eq!(
            clients.get(&1).and_then(|c| c.terminal_size()),
            Some(Size {
                rows: 50,
                cols: 200
            })
        );
        assert_eq!(
            clients.get(&2).and_then(|c| c.terminal_size()),
            Some(Size { rows: 20, cols: 60 })
        );
    }

    #[test]
    fn a_client_the_server_has_not_sized_reports_no_size() {
        let mut meta = SessionLayoutMetadata::default();
        meta.add_tab(
            "tab1".to_string(),
            true,
            true,
            vec![pane_focused_by(1, vec![1])],
            vec![],
        );
        let clients = meta.all_clients_metadata();
        assert_eq!(clients.get(&1).and_then(|c| c.terminal_size()), None);
    }

    #[test]
    fn a_session_in_the_shape_of_its_layout_is_not_dirty() {
        let meta = session_matching_layout(&["one", "two", "three"]);
        assert!(
            !meta.is_dirty(),
            "nothing has changed since the layout built it"
        );
    }

    #[test]
    fn a_moved_tab_makes_the_layout_dirty() {
        // a move changes neither the pane count nor any command, so it is invisible to every other
        // dirty check - and a layout that is never rewritten hands the tab back where it started
        let mut meta = session_matching_layout(&["one", "two", "three"]);
        meta.tabs.swap(1, 2);
        assert_eq!(
            meta.tab_names(),
            vec!["one".to_string(), "three".to_string(), "two".to_string()],
            "the tab really moved"
        );
        assert!(
            meta.is_dirty(),
            "the order on disk no longer matches the order the user sees"
        );
    }

    #[test]
    fn a_renamed_tab_makes_the_layout_dirty() {
        let mut meta = session_matching_layout(&["one", "two"]);
        meta.tabs[1].name = Some("renamed".to_string());
        assert!(meta.is_dirty(), "the name on disk is the old one");
    }

    #[test]
    fn a_layout_that_names_no_tabs_of_its_own_leaves_the_session_clean() {
        // the base layout describes a template rather than tabs, so it says nothing about the tabs
        // this session has - and a session that has diverged from nothing is not dirty
        let mut layout = Layout::default();
        layout.template = Some((TiledPaneLayout::default(), vec![]));
        let mut meta = SessionLayoutMetadata::new(Box::new(layout));
        meta.add_tab(
            "Tab #1".to_string(),
            true,
            false,
            vec![make_plain_pane(0)],
            vec![],
        );
        assert!(
            !meta.is_dirty(),
            "a template-only layout must not make every session dirty"
        );
    }

    #[test]
    fn a_moved_tab_diverges_from_a_layout_parsed_from_kdl() {
        // the shape a real session is built from: named tabs over a default_tab_template, parsed
        // by the same parser that reads the layout file
        let raw = "layout {\n \
                   default_tab_template {\n \
                   pane size=1 borderless=true {\n \
                   plugin location=\"zellij:tab-bar\"\n \
                   }\n \
                   children\n \
                   }\n \
                   tab name=\"console\"\n \
                   tab name=\"develop\"\n \
                   }";
        let layout = Layout::from_str(raw, "test".into(), None, None).unwrap();
        let mut meta = SessionLayoutMetadata::new(Box::new(layout));
        for (i, name) in ["console", "develop"].iter().enumerate() {
            meta.add_tab(
                name.to_string(),
                i == 0,
                false,
                vec![
                    make_plain_pane(i as u32 * 2),
                    make_plain_pane(i as u32 * 2 + 1),
                ],
                vec![],
            );
        }
        assert!(
            !meta.tabs_diverge_from_base_layout(),
            "the session is in the shape the layout describes"
        );
        // this used to assert the opposite: `Layout::pane_count` counted the template's panes on
        // top of the tabs it had already been expanded into, so a session in exactly the shape of
        // the layout that built it failed the pane count comparison and was dirty before its tabs
        // were ever looked at
        assert!(
            !meta.is_dirty(),
            "a session in the shape of the layout that parsed it is clean"
        );
        meta.tabs.swap(0, 1);
        assert!(
            meta.tabs_diverge_from_base_layout(),
            "the tabs are no longer in the order the layout lists them"
        );
        assert!(
            meta.is_dirty(),
            "and `is_dirty` now reaches the tab comparison to see it"
        );
    }

    #[test]
    fn an_unchanged_session_keeps_its_fingerprint() {
        let meta = session_matching_layout(&["one", "two"]);
        assert_eq!(
            meta.serialization_fingerprint(),
            meta.serialization_fingerprint(),
            "the fingerprint of a session that has not changed is the same fingerprint"
        );
        let identical = session_matching_layout(&["one", "two"]);
        assert_eq!(
            meta.serialization_fingerprint(),
            identical.serialization_fingerprint(),
            "and two ticks that gather the same session agree, or every tick would rewrite"
        );
    }

    #[test]
    fn every_serialized_pane_attribute_moves_the_fingerprint() {
        // the regression this guards is F2: a session in the shape of its layout is CLEAN, so
        // `is_dirty` is false for every one of these and the cache would never be rewritten. Each
        // case asserts both halves - the session really is clean, and the fingerprint sees the
        // change anyway.
        let mutations: Vec<(&str, fn(&mut PaneLayoutMetadata))> = vec![
            ("title", |pane| {
                pane.title = Some("renamed-here".to_string())
            }),
            ("cwd", |pane| {
                pane.cwd = Some(PathBuf::from("/somewhere/else"))
            }),
            ("geometry", |pane| pane.geom.x += 1),
            ("pinning", |pane| pane.geom.is_pinned = !pane.geom.is_pinned),
            ("borderlessness", |pane| {
                pane.is_borderless = !pane.is_borderless
            }),
            ("focus", |pane| pane.is_focused = !pane.is_focused),
            ("viewport contents", |pane| {
                pane.pane_contents = Some("what the pane was showing".to_string())
            }),
            ("default foreground", |pane| {
                pane.default_fg = Some("#ff0000".to_string())
            }),
            ("default background", |pane| {
                pane.default_bg = Some("#00ff00".to_string())
            }),
            ("uuid", |pane| {
                pane.pane_uuid = Some("a-brand-new-uuid".to_string())
            }),
            ("handle", |pane| {
                pane.pane_handle = Some("a-brand-new-handle".to_string())
            }),
            ("run instruction", |pane| {
                pane.run = Some(Run::Cwd(PathBuf::from("/somewhere/else")))
            }),
        ];
        for (what, mutate) in mutations {
            let mut meta = session_matching_layout(&["one", "two"]);
            let before = meta.serialization_fingerprint();
            mutate(&mut meta.tabs[0].tiled_panes[0]);
            assert!(
                !meta.is_dirty(),
                "changing the {} leaves the session clean, which is exactly why `is_dirty` cannot \
                 be what decides whether the cache is rewritten",
                what
            );
            assert_ne!(
                before,
                meta.serialization_fingerprint(),
                "the {} of a pane is serialized, so changing it has to change the fingerprint",
                what
            );
        }
    }

    #[test]
    fn every_serialized_tab_attribute_moves_the_fingerprint() {
        let mutations: Vec<(&str, fn(&mut TabLayoutMetadata))> = vec![
            ("focus", |tab| tab.is_focused = !tab.is_focused),
            ("floating pane visibility", |tab| {
                tab.hide_floating_panes = !tab.hide_floating_panes
            }),
        ];
        for (what, mutate) in mutations {
            let mut meta = session_matching_layout(&["one", "two"]);
            let before = meta.serialization_fingerprint();
            mutate(&mut meta.tabs[1]);
            assert!(!meta.is_dirty(), "the {} leaves the session clean", what);
            assert_ne!(
                before,
                meta.serialization_fingerprint(),
                "the {} of a tab is serialized, so changing it has to change the fingerprint",
                what
            );
        }
    }

    #[test]
    fn moving_a_pane_between_the_two_layers_moves_the_fingerprint() {
        // the pane count is the same on both sides of the move, and so is every command, so this
        // is another change no `is_dirty` check can see
        let mut meta = session_matching_layout(&["one"]);
        let before = meta.serialization_fingerprint();
        let pane = meta.tabs[0].tiled_panes.remove(0);
        meta.tabs[0].floating_panes.push(pane);
        assert!(!meta.is_dirty(), "the same panes, on the other layer");
        assert_ne!(
            before,
            meta.serialization_fingerprint(),
            "a pane that floats is serialized in the floating list, not the tiled one"
        );
    }

    #[test]
    fn the_global_cwd_moves_the_fingerprint() {
        let mut meta = session_matching_layout(&["one"]);
        let before = meta.serialization_fingerprint();
        meta.global_cwd = Some(PathBuf::from("/somewhere/else"));
        assert_ne!(
            before,
            meta.serialization_fingerprint(),
            "the global cwd is written at the top of the serialized layout"
        );
    }

    #[test]
    fn what_is_not_serialized_leaves_the_fingerprint_alone() {
        // the other half of the contract: a fingerprint that moves for something the layout does
        // not carry puts the session back to rewriting its cache on every tick. Client bookkeeping
        // is gathered by the same tick and serialized by nothing.
        let mut meta = session_matching_layout(&["one"]);
        let before = meta.serialization_fingerprint();
        let mut client_sizes = BTreeMap::new();
        client_sizes.insert(
            1,
            Size {
                rows: 50,
                cols: 200,
            },
        );
        meta.set_client_sizes(client_sizes);
        let mut client_ttys = BTreeMap::new();
        client_ttys.insert(1, "/dev/pts/9".to_string());
        meta.set_client_ttys(client_ttys);
        assert_eq!(
            before,
            meta.serialization_fingerprint(),
            "a client arriving changes nothing the resurrection cache holds"
        );
    }

    fn command_line(meta: &SessionLayoutMetadata, index: usize) -> Option<(String, Vec<String>)> {
        match meta.tabs[0].tiled_panes[index].run.as_ref() {
            Some(Run::Command(rc)) => Some((rc.command.display().to_string(), rc.args.clone())),
            _ => None,
        }
    }

    fn owned(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    /// The operator's report: a restored pane offered `starship` and `brew`. With the switch on,
    /// a pane that is not an agent comes back with no command at all.
    #[test]
    fn only_agents_survive_and_the_rest_become_shells() {
        let mut meta = session_with_panes(vec![
            make_command_pane(1, "claude", vec!["--dangerously-skip-permissions"]),
            make_command_pane(2, "starship", vec!["prompt"]),
            make_command_pane(3, "/home/linuxbrew/.linuxbrew/bin/brew", vec!["shellenv"]),
            make_command_pane(4, "/opt/bin/codex", vec!["-m", "o3"]),
            make_command_pane(5, "htop", vec![]),
        ]);
        meta.keep_only_agent_commands(None);
        assert_eq!(
            command_line(&meta, 0),
            Some((
                "claude".to_owned(),
                owned(&["--resume", "--dangerously-skip-permissions"])
            ))
        );
        assert_eq!(command_line(&meta, 1), None);
        assert_eq!(command_line(&meta, 2), None);
        assert_eq!(
            command_line(&meta, 3),
            Some(("/opt/bin/codex".to_owned(), owned(&["resume"])))
        );
        assert_eq!(command_line(&meta, 4), None);
    }

    /// The operator's report of 2026-10-06: several panes in one directory all resumed the same
    /// session, because each was recorded with the agent's "newest session" flag. Each agent pane
    /// is recorded with the session its own process holds, in that agent's own form.
    #[test]
    fn every_agent_pane_records_its_own_session_in_its_own_form() {
        let mut meta = session_with_panes(vec![
            make_command_pane(
                1,
                "claude",
                vec!["--dangerously-skip-permissions", "--resume"],
            ),
            make_command_pane(2, "/opt/bin/codex", vec!["-m", "o3"]),
            make_command_pane(3, "opencode", vec!["--continue"]),
            make_command_pane(4, "pi", vec![]),
            make_command_pane(5, "htop", vec![]),
            make_command_pane(6, "agy", vec!["-c"]),
        ]);
        let mut asked = Vec::new();
        meta.pin_live_agent_sessions(|terminal_id, kind, _command| {
            asked.push(kind.to_owned());
            Some(Some(format!("{}-{}", kind, terminal_id)))
        });
        meta.keep_only_agent_commands(None);
        assert_eq!(asked, owned(&["claude", "codex", "opencode", "pi", "agy"]));
        assert_eq!(
            command_line(&meta, 0).unwrap().1,
            owned(&["--resume", "claude-1", "--dangerously-skip-permissions"])
        );
        assert_eq!(
            command_line(&meta, 1),
            Some(("/opt/bin/codex".to_owned(), owned(&["resume", "codex-2"])))
        );
        assert_eq!(
            command_line(&meta, 2).unwrap().1,
            owned(&["--session", "opencode-3"])
        );
        assert_eq!(
            command_line(&meta, 3).unwrap().1,
            owned(&["--session", "pi-4"])
        );
        assert_eq!(command_line(&meta, 4), None);
        assert_eq!(
            command_line(&meta, 5).unwrap().1,
            owned(&["--conversation", "agy-6"])
        );
    }

    /// With no session found, no agent pane is recorded with a "newest session" flag: it gets
    /// its bare picker, or the bare resume of the id its own argv named.
    #[test]
    fn with_no_session_found_no_agent_is_recorded_resuming_its_newest_session() {
        let mut meta = session_with_panes(vec![
            make_command_pane(1, "claude", vec!["--dangerously-skip-permissions"]),
            make_command_pane(2, "codex", vec![]),
            make_command_pane(3, "opencode", vec![]),
            make_command_pane(4, "pi", vec![]),
            make_command_pane(5, "pi", vec!["--thinking", "high", "--session", "argv-id"]),
        ]);
        meta.pin_live_agent_sessions(|_, _, _| Some(None));
        meta.keep_only_agent_commands(None);
        assert_eq!(
            command_line(&meta, 0).unwrap().1,
            owned(&["--resume", "--dangerously-skip-permissions"])
        );
        assert_eq!(command_line(&meta, 1).unwrap().1, owned(&["resume"]));
        assert_eq!(command_line(&meta, 2).unwrap().1, Vec::<String>::new());
        assert_eq!(command_line(&meta, 3).unwrap().1, owned(&["--resume"]));
        assert_eq!(
            command_line(&meta, 4).unwrap().1,
            owned(&["--session", "argv-id"])
        );
    }

    /// The flightdeck pane of 2026-10-11: launch flags and a positional launch prompt. It came back
    /// holding the prompt, and Enter would have resumed AND sent the brief again as a new turn.
    /// Every path records only the bare resume.
    #[test]
    fn a_launch_prompt_never_reaches_the_restored_pane() {
        let launched = vec![
            "--model",
            "opus",
            "--dangerously-skip-permissions",
            "Read X and do it.",
        ];
        let mut meta = session_with_panes(vec![
            make_command_pane(1, "/usr/local/bin/claude", launched.clone()),
            make_command_pane(2, "claude", launched.clone()),
            make_command_pane(3, "claude", launched.clone()),
        ]);
        meta.apply_resurrect_command_hints(
            &hints(&[("claude", "CLAUDE_CODE_SESSION_ID", "--resume {}")]),
            |terminal_id, _var| (terminal_id == 3).then(|| "hinted".to_owned()),
        );
        meta.pin_live_agent_sessions(|terminal_id, _, _| match terminal_id {
            1 => Some(Some("live".to_owned())),
            2 => Some(None),
            _ => None,
        });
        meta.keep_only_agent_commands(None);
        assert_eq!(
            command_line(&meta, 0),
            Some((
                "/usr/local/bin/claude".to_owned(),
                owned(&[
                    "--resume",
                    "live",
                    "--model",
                    "opus",
                    "--dangerously-skip-permissions"
                ])
            ))
        );
        assert_eq!(
            command_line(&meta, 1),
            Some((
                "claude".to_owned(),
                owned(&[
                    "--resume",
                    "--model",
                    "opus",
                    "--dangerously-skip-permissions"
                ])
            ))
        );
        assert_eq!(
            command_line(&meta, 2),
            Some(("claude".to_owned(), owned(&["--resume", "hinted"])))
        );
    }

    /// A kept flag that only says what claude's configured default says is not recorded; a flag
    /// that says something else is, and an unreadable config drops nothing.
    #[test]
    fn a_kept_flag_that_repeats_the_configured_default_is_not_recorded() {
        let mut meta = session_with_panes(vec![
            make_command_pane(
                1,
                "claude",
                vec!["--dangerously-skip-permissions", "--model", "opus"],
            ),
            make_command_pane(2, "claude", vec!["--permission-mode", "plan"]),
            make_command_pane(
                3,
                "codex",
                vec!["--dangerously-bypass-approvals-and-sandbox"],
            ),
        ]);
        meta.pin_live_agent_sessions(|terminal_id, _, _| Some(Some(format!("id-{}", terminal_id))));
        let mut asked = Vec::new();
        meta.drop_flags_repeating_defaults(|harness| {
            asked.push(harness.kind);
            ConfigAnswer::Value("bypassPermissions".to_owned())
        });
        // asked once for claude, never for a harness with no config default
        assert_eq!(asked, vec!["claude"]);
        assert_eq!(
            command_line(&meta, 0).unwrap().1,
            owned(&["--resume", "id-1", "--model", "opus"])
        );
        assert_eq!(
            command_line(&meta, 1).unwrap().1,
            owned(&["--resume", "id-2", "--permission-mode", "plan"])
        );
        assert_eq!(
            command_line(&meta, 2).unwrap().1,
            owned(&[
                "resume",
                "id-3",
                "--dangerously-bypass-approvals-and-sandbox"
            ])
        );
        // run again over its own output, and with a config that does not parse: unchanged
        let before = command_line(&meta, 0);
        meta.drop_flags_repeating_defaults(|_| ConfigAnswer::Unreadable);
        assert_eq!(command_line(&meta, 0), before);
    }

    /// The picker form keeps its flags too, and the default-drop reads them there as well.
    #[test]
    fn the_picker_form_drops_a_repeated_default_too() {
        let mut meta = session_with_panes(vec![make_command_pane(
            1,
            "claude",
            vec!["--dangerously-skip-permissions"],
        )]);
        meta.pin_live_agent_sessions(|_, _, _| Some(None));
        assert_eq!(
            command_line(&meta, 0).unwrap().1,
            owned(&["--resume", "--dangerously-skip-permissions"])
        );
        meta.drop_flags_repeating_defaults(|_| ConfigAnswer::Value("bypassPermissions".into()));
        assert_eq!(command_line(&meta, 0).unwrap().1, owned(&["--resume"]));
    }

    #[test]
    fn a_hinted_command_is_an_agent_too() {
        let mut meta = session_with_panes(vec![make_command_pane(1, "aider", vec![])]);
        let hints = hints(&[("aider", "AIDER_ID", "--restore-chat-history")]);
        meta.keep_only_agent_commands(Some(&hints));
        assert_eq!(command_line(&meta, 0), Some(("aider".to_owned(), vec![])));
    }

    #[test]
    fn an_editor_pane_becomes_a_shell_when_only_agents_survive() {
        let mut meta = session_with_editor("nvim", vec![make_command_pane(1, "nvim", vec!["f"])]);
        meta.detect_editor_panes();
        meta.keep_only_agent_commands(None);
        assert_eq!(get_first_tiled_run(&meta), None);
    }

    /// The operator's other report: the hint offered the FIRST session the pane's claude ran.
    /// The live record names the current one, and it replaces whatever the argv said.
    #[test]
    fn a_claude_pane_records_its_live_session() {
        let mut meta = session_with_panes(vec![
            make_command_pane(1, "claude", vec!["--resume", "first"]),
            make_command_pane(2, "htop", vec![]),
        ]);
        meta.pin_live_agent_sessions(|_, _, _| Some(Some("live".to_owned())));
        assert_eq!(
            command_line(&meta, 0),
            Some(("claude".to_owned(), owned(&["--resume", "live"])))
        );
        assert_eq!(command_line(&meta, 1), Some(("htop".to_owned(), vec![])));
    }

    /// The order the pty thread runs them in: hints, then the live session, then the filter. The
    /// live session replaces the id the hint read from a stale environment.
    #[test]
    fn the_live_session_replaces_the_hints_stale_id() {
        let mut meta = session_with_panes(vec![make_command_pane(1, "claude", vec!["--continue"])]);
        meta.apply_resurrect_command_hints(
            &hints(&[("claude", "CLAUDE_CODE_SESSION_ID", "--resume {}")]),
            env_always(Some("first")),
        );
        meta.pin_live_agent_sessions(|_, _, _| Some(Some("live".to_owned())));
        meta.keep_only_agent_commands(None);
        assert_eq!(
            command_line(&meta, 0),
            Some(("claude".to_owned(), owned(&["--resume", "live"])))
        );
    }

    #[test]
    fn a_pane_not_asked_about_is_left_alone() {
        let mut meta = session_with_panes(vec![make_command_pane(1, "claude", vec!["-c"])]);
        meta.pin_live_agent_sessions(|_, _, _| None);
        assert_eq!(
            command_line(&meta, 0),
            Some(("claude".to_owned(), owned(&["-c"])))
        );
    }

    /// `resurrect_commands "all"` with the documented `claude` hint: the hint appends
    /// `--continue`, nothing names the session, and the pane still comes back with the picker.
    #[test]
    fn a_hint_that_adds_a_latest_flag_still_ends_at_the_picker() {
        let mut meta = session_with_panes(vec![make_command_pane(
            1,
            "claude",
            vec!["--dangerously-skip-permissions"],
        )]);
        meta.apply_resurrect_command_hints(
            &hints(&[("claude", "CLAUDE_CODE_SESSION_ID", "--continue")]),
            env_always(Some("x")),
        );
        meta.pin_live_agent_sessions(|_, _, _| Some(None));
        assert_eq!(
            command_line(&meta, 0),
            Some(("claude".to_owned(), owned(&["--resume"])))
        );
    }

    /// The operator's third report: `claude --dangerously-skip-permissions --continue --resume
    /// <id>`. A hint for a known agent replaces the whole argv with its own words instead of
    /// stacking a second session on it.
    #[test]
    fn a_hint_replaces_the_session_the_argv_picked() {
        let mut meta = session_with_panes(vec![
            make_command_pane(
                1,
                "claude",
                vec!["--dangerously-skip-permissions", "--continue"],
            ),
            make_command_pane(2, "claude", vec!["--resume", "old-id", "--model", "opus"]),
        ]);
        meta.apply_resurrect_command_hints(
            &hints(&[("claude", "CLAUDE_CODE_SESSION_ID", "--resume {}")]),
            env_always(Some("new-id")),
        );
        assert_eq!(
            command_line(&meta, 0),
            Some(("claude".to_owned(), owned(&["--resume", "new-id"])))
        );
        assert_eq!(
            command_line(&meta, 1),
            Some(("claude".to_owned(), owned(&["--resume", "new-id"])))
        );
    }

    /// A pane restored once carries its old `--resume <id>` into the next restart. Recording it
    /// again must leave exactly one resume, naming the live session.
    #[test]
    fn a_second_restart_keeps_one_resume() {
        let mut meta = session_with_panes(vec![make_command_pane(
            1,
            "claude",
            vec!["--dangerously-skip-permissions", "--resume", "first"],
        )]);
        meta.apply_resurrect_command_hints(
            &hints(&[("claude", "CLAUDE_CODE_SESSION_ID", "--resume {}")]),
            env_always(Some("first")),
        );
        meta.pin_live_agent_sessions(|_, _, _| Some(Some("second".to_owned())));
        meta.keep_only_agent_commands(None);
        assert_eq!(
            command_line(&meta, 0),
            Some(("claude".to_owned(), owned(&["--resume", "second"])))
        );
    }
}
