//! Definition of the actions that can be bound to keys.

pub use super::command::{OpenFilePayload, RunCommandAction};
use super::layout::{
    FloatingPaneLayout, Layout, PluginAlias, PluginUserConfiguration, RunPlugin, RunPluginLocation,
    RunPluginOrAlias, SwapFloatingLayout, SwapTiledLayout, TabLayoutInfo, TiledPaneLayout,
};
use crate::cli::CliAction;
use crate::data::{
    BorderStyleOverride, CommandOrPlugin, Direction, KeyWithModifier, LayoutInfo, NewPanePlacement,
    OriginatingPlugin, PaneId, Resize, UnblockCondition,
};
use crate::data::{FloatingPaneCoordinates, InputMode, PaneTarget};
use crate::home::{find_default_config_dir, get_layout_dir};
use crate::input::config::{Config, ConfigError, KdlError};
use crate::input::mouse::MouseEvent;
use crate::input::options::{OnForceClose, PaneFrameStyle};
use miette::{NamedSource, Report};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

use std::path::PathBuf;
use std::str::FromStr;

use crate::position::Position;

pub fn initial_panes_from_cli(
    initial_command: Vec<String>,
    initial_plugin: Option<String>,
    cwd: Option<PathBuf>,
    caller_cwd: PathBuf,
    close_on_exit: bool,
    start_suspended: bool,
) -> Option<Vec<CommandOrPlugin>> {
    if let Some(plugin_url) = initial_plugin {
        let plugin = match RunPluginLocation::parse(&plugin_url, cwd.clone()) {
            Ok(location) => RunPluginOrAlias::RunPlugin(RunPlugin {
                _allow_exec_host_cmd: false,
                location,
                configuration: Default::default(),
                initial_cwd: cwd,
            }),
            Err(_) => {
                let mut plugin_alias = PluginAlias::new(&plugin_url, &None, cwd);
                plugin_alias.set_caller_cwd_if_not_set(Some(caller_cwd));
                RunPluginOrAlias::Alias(plugin_alias)
            },
        };
        Some(vec![CommandOrPlugin::Plugin(plugin)])
    } else if !initial_command.is_empty() {
        let mut initial_command = initial_command;
        let (command, args) = (
            PathBuf::from(initial_command.remove(0)),
            initial_command.into_iter().collect(),
        );
        let run_command_action = RunCommandAction {
            command,
            args,
            cwd,
            direction: None,
            hold_on_close: !close_on_exit,
            hold_on_start: start_suspended,
            ..Default::default()
        };
        Some(vec![CommandOrPlugin::Command(run_command_action)])
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ResurrectCommand {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum ResizeDirection {
    Left,
    Right,
    Up,
    Down,
    Increase,
    Decrease,
}

impl FromStr for ResizeDirection {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "Left" | "left" => Ok(ResizeDirection::Left),
            "Right" | "right" => Ok(ResizeDirection::Right),
            "Up" | "up" => Ok(ResizeDirection::Up),
            "Down" | "down" => Ok(ResizeDirection::Down),
            "Increase" | "increase" | "+" => Ok(ResizeDirection::Increase),
            "Decrease" | "decrease" | "-" => Ok(ResizeDirection::Decrease),
            _ => Err(format!(
                "Failed to parse ResizeDirection. Unknown ResizeDirection: {}",
                s
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum SearchDirection {
    Down,
    Up,
}

impl FromStr for SearchDirection {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "Down" | "down" => Ok(SearchDirection::Down),
            "Up" | "up" => Ok(SearchDirection::Up),
            _ => Err(format!(
                "Failed to parse SearchDirection. Unknown SearchDirection: {}",
                s
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum SearchOption {
    CaseSensitivity,
    WholeWord,
    Wrap,
}

impl FromStr for SearchOption {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "CaseSensitivity" | "casesensitivity" | "Casesensitivity" => {
                Ok(SearchOption::CaseSensitivity)
            },
            "WholeWord" | "wholeword" | "Wholeword" => Ok(SearchOption::WholeWord),
            "Wrap" | "wrap" => Ok(SearchOption::Wrap),
            _ => Err(format!(
                "Failed to parse SearchOption. Unknown SearchOption: {}",
                s
            )),
        }
    }
}

// As these actions are bound to the default config, please
// do take care when refactoring - or renaming.
// They might need to be adjusted in the default config
// as well `../../assets/config/default.yaml`
/// Actions that can be bound to keys.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Deserialize,
    Serialize,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
)]
#[strum(ascii_case_insensitive)]
pub enum Action {
    /// Quit Zellij.
    Quit,
    /// Write to the terminal.
    Write {
        key_with_modifier: Option<KeyWithModifier>,
        bytes: Vec<u8>,
        is_kitty_keyboard_protocol: bool,
    },
    /// Write Characters to the terminal.
    WriteChars {
        chars: String,
    },
    /// Write to a specific pane by ID.
    WriteToPaneId {
        bytes: Vec<u8>,
        pane_id: PaneId,
    },
    /// Write Characters to a specific pane by ID.
    WriteCharsToPaneId {
        chars: String,
        pane_id: PaneId,
    },
    /// Paste text using bracketed paste mode, optionally to a specific pane.
    Paste {
        chars: String,
        pane_id: Option<PaneId>,
    },
    /// Switch to the specified input mode.
    SwitchToMode {
        input_mode: InputMode,
    },
    /// Switch all connected clients to the specified input mode.
    SwitchModeForAllClients {
        input_mode: InputMode,
    },
    /// Shrink/enlarge focused pane at specified border
    Resize {
        resize: Resize,
        direction: Option<Direction>,
    },
    /// Switch focus to next pane in specified direction.
    FocusNextPane,
    FocusPreviousPane,
    /// Switch focus to the last focused pane.
    FocusLastPane,
    /// Move the focus pane in specified direction.
    SwitchFocus,
    MoveFocus {
        direction: Direction,
    },
    /// Tries to move the focus pane in specified direction.
    /// If there is no pane in the direction, move to previous/next Tab.
    MoveFocusOrTab {
        direction: Direction,
    },
    MovePane {
        direction: Option<Direction>,
    },
    MovePaneBackwards,
    /// Clear all buffers of a current screen
    ClearScreen,
    /// Dumps the screen to a file or STDOUT
    DumpScreen {
        file_path: Option<String>,
        include_scrollback: bool,
        pane_id: Option<PaneId>,
        ansi: bool,
    },
    /// Dumps
    DumpLayout,
    /// Save the current session state to disk
    SaveSession,
    EditScrollback {
        ansi: bool,
    },
    /// Scroll up in focus pane.
    ScrollUp,
    /// Scroll up at point
    ScrollUpAt {
        position: Position,
    },
    /// Scroll down in focus pane.
    ScrollDown,
    /// Scroll down at point
    ScrollDownAt {
        position: Position,
    },
    ScrollToPreviousPrompt,
    ScrollToNextPrompt,
    SelectCommandAtScrollPosition,
    CopyLastCommandOutput,
    /// Scroll down to bottom in focus pane.
    ScrollToBottom,
    /// Scroll up to top in focus pane.
    ScrollToTop,
    /// Scroll up one page in focus pane.
    PageScrollUp,
    /// Scroll down one page in focus pane.
    PageScrollDown,
    /// Scroll up half page in focus pane.
    HalfPageScrollUp,
    /// Scroll down half page in focus pane.
    HalfPageScrollDown,
    /// Toggle between fullscreen focus pane and normal layout.
    ToggleFocusFullscreen,
    ToggleFocusNoUiFullscreen,
    /// Toggle frames around panes in the UI
    TogglePaneFrames,
    /// Switch the focused stack between showing its titles in a column (vertical) and in a row
    /// (horizontal)
    ToggleStackListOrientation,
    ToggleStackListOrientationByPaneId {
        pane_id: PaneId,
    },
    SetPaneFrameStyle(PaneFrameStyle),
    /// Toggle between sending text commands to all panes on the current tab and normal mode.
    ToggleActiveSyncTab,
    /// Open a new pane in the specified direction (relative to focus).
    /// If no direction is specified, will try to use the biggest available space.
    NewPane {
        direction: Option<Direction>,
        pane_name: Option<String>,
        start_suppressed: bool,
    },
    /// Returns: Created pane ID (format: terminal_<id>)
    NewBlockingPane {
        placement: NewPanePlacement,
        pane_name: Option<String>,
        command: Option<RunCommandAction>,
        unblock_condition: Option<UnblockCondition>,
        near_current_pane: bool,
        no_focus: bool,
        tab_id: Option<usize>,
    },
    /// fork addition: open a pane running the session's default shell, in a cwd of the caller's
    /// choosing.
    ///
    /// The four `New*Pane` variants carry their working directory inside `RunCommandAction`, so a
    /// pane with no command has nowhere to put one and `--cwd` was dropped in silence. This is the
    /// command-less half of `zellij action new-pane`, and it is CLI-only: `placement` says which of
    /// the four it stands in for.
    ///
    /// Returns: Created pane ID (format: terminal_<id>)
    NewShellPane {
        placement: NewPanePlacement,
        pane_name: Option<String>,
        cwd: Option<PathBuf>,
        near_current_pane: bool,
        no_focus: bool,
        tab_id: Option<usize>,
    },
    /// Open the file in a new pane using the default editor
    /// Returns: Created pane ID (format: terminal_<id>)
    EditFile {
        payload: OpenFilePayload,
        direction: Option<Direction>,
        floating: bool,
        in_place: bool,
        close_replaced_pane: bool,
        start_suppressed: bool,
        coordinates: Option<FloatingPaneCoordinates>,
        near_current_pane: bool,
        no_focus: bool,
        tab_id: Option<usize>,
    },
    /// Open a new floating pane
    /// Returns: Created pane ID (format: terminal_<id> or plugin_<id>)
    NewFloatingPane {
        command: Option<RunCommandAction>,
        pane_name: Option<String>,
        coordinates: Option<FloatingPaneCoordinates>,
        near_current_pane: bool,
        no_focus: bool,
        tab_id: Option<usize>,
    },
    /// Open a new tiled (embedded, non-floating) pane
    /// Returns: Created pane ID (format: terminal_<id> or plugin_<id>)
    NewTiledPane {
        direction: Option<Direction>,
        command: Option<RunCommandAction>,
        pane_name: Option<String>,
        near_current_pane: bool,
        no_focus: bool,
        borderless: Option<bool>,
        border_style: Option<BorderStyleOverride>,
        tab_id: Option<usize>,
    },
    /// Open a new pane in place of the focused one, suppressing it instead
    /// Returns: Created pane ID (format: terminal_<id> or plugin_<id>)
    NewInPlacePane {
        command: Option<RunCommandAction>,
        pane_name: Option<String>,
        near_current_pane: bool,
        no_focus: bool,
        pane_id_to_replace: Option<PaneId>,
        close_replaced_pane: bool,
        tab_id: Option<usize>,
    },
    /// Returns: Created pane ID (format: terminal_<id> or plugin_<id>)
    NewStackedPane {
        command: Option<RunCommandAction>,
        pane_name: Option<String>,
        near_current_pane: bool,
        no_focus: bool,
        tab_id: Option<usize>,
    },
    /// Embed focused pane in tab if floating or float focused pane if embedded
    TogglePaneEmbedOrFloating,
    /// Toggle the visibility of all floating panes (if any) in the current Tab
    ToggleFloatingPanes,
    /// Show all floating panes in the specified tab (or active tab if tab_id is None)
    ShowFloatingPanes {
        tab_id: Option<usize>,
    },
    /// Hide all floating panes in the specified tab (or active tab if tab_id is None)
    HideFloatingPanes {
        tab_id: Option<usize>,
    },
    /// Check if floating panes are visible in the specified tab (or active tab if tab_id is None)
    AreFloatingPanesVisible {
        tab_id: Option<usize>,
    },
    /// Close the focus pane.
    CloseFocus,
    PaneNameInput {
        input: Vec<u8>,
    },
    UndoRenamePane,
    /// Create a new tab, optionally with a specified tab layout.
    NewTab {
        tiled_layout: Option<TiledPaneLayout>,
        floating_layouts: Vec<FloatingPaneLayout>,
        swap_tiled_layouts: Option<Vec<SwapTiledLayout>>,
        swap_floating_layouts: Option<Vec<SwapFloatingLayout>>,
        tab_name: Option<String>,
        should_change_focus_to_new_tab: bool,
        cwd: Option<PathBuf>,
        initial_panes: Option<Vec<CommandOrPlugin>>,
        first_pane_unblock_condition: Option<UnblockCondition>,
    },
    /// Do nothing.
    NoOp,
    /// Go to the next tab.
    GoToNextTab,
    /// Go to the previous tab.
    GoToPreviousTab,
    /// Close the current tab.
    CloseTab,
    /// fork addition: close the current tab if it holds one selectable pane at most, and ask
    /// first otherwise.
    ///
    /// The server decides for the client that sent it, before any pane exists: a tab worth
    /// nothing closes at once, and a tab with more launches `zellij:confirm-close-tab` to ask.
    /// It is the tab-mode close key; `zellij action close-tab` stays `CloseTab`.
    CloseTabOrConfirm,
    GoToTab {
        index: u32,
    },
    GoToTabName {
        name: String,
        create: bool,
        /// Do not move focus to the tab, whether it already existed or was just created.
        no_focus: bool,
    },
    ToggleTab,
    TabNameInput {
        input: Vec<u8>,
    },
    UndoRenameTab,
    SessionNameInput {
        input: Vec<u8>,
    },
    UndoRenameSession,
    MoveTab {
        direction: Direction,
    },
    /// Run specified command in new pane.
    Run {
        command: RunCommandAction,
        near_current_pane: bool,
        no_focus: bool,
    },
    RunInBackground {
        command: RunCommandAction,
    },
    /// Set pane default foreground/background color
    SetPaneColor {
        pane_id: PaneId,
        fg: Option<String>,
        bg: Option<String>,
    },
    SetResurrectCommand {
        pane_id: PaneId,
        resurrect: Option<ResurrectCommand>,
    },
    /// Detach session and exit
    Detach,
    /// Switch the host-terminal theme mode to dark (uses configured `theme_dark`).
    SetDarkTheme,
    /// Switch the host-terminal theme mode to light (uses configured `theme_light`).
    SetLightTheme,
    /// Toggle between dark and light host-terminal theme modes.
    ToggleTheme,
    /// Switch to a different session
    SwitchSession {
        name: String,
        tab_position: Option<usize>,
        pane_id: Option<(u32, bool)>, // (id, is_plugin)
        layout: Option<LayoutInfo>,
        cwd: Option<PathBuf>,
        close_current: bool,
    },
    /// Returns: Plugin pane ID (format: plugin_<id>) when creating or focusing plugin
    LaunchOrFocusPlugin {
        plugin: RunPluginOrAlias,
        should_float: bool,
        move_to_focused_tab: bool,
        should_open_in_place: bool,
        close_replaced_pane: bool,
        skip_cache: bool,
        tab_id: Option<usize>,
    },
    /// Returns: Plugin pane ID (format: plugin_<id>)
    LaunchPlugin {
        plugin: RunPluginOrAlias,
        should_float: bool,
        should_open_in_place: bool,
        close_replaced_pane: bool,
        skip_cache: bool,
        cwd: Option<PathBuf>,
        no_focus: bool,
        tab_id: Option<usize>,
    },
    MouseEvent {
        event: MouseEvent,
    },
    Copy,
    /// Confirm a prompt
    Confirm,
    /// Deny a prompt
    Deny,
    /// Confirm an action that invokes a prompt automatically
    SkipConfirm {
        action: Box<Action>,
    },
    /// Search for String
    SearchInput {
        input: Vec<u8>,
    },
    /// Search for something
    Search {
        direction: SearchDirection,
    },
    /// Toggle case sensitivity of search
    SearchToggleOption {
        option: SearchOption,
    },
    ToggleMouseMode,
    PreviousSwapLayout,
    NextSwapLayout,
    ApplyTiledSwapLayout {
        name: String,
    },
    ApplyFloatingSwapLayout {
        name: String,
    },
    /// Override the layout of the active tab
    OverrideLayout {
        tabs: Vec<TabLayoutInfo>,
        retain_existing_terminal_panes: bool,
        retain_existing_plugin_panes: bool,
        apply_only_to_active_tab: bool,
    },
    /// Query all tab names
    QueryTabNames,
    /// Open a new tiled (embedded, non-floating) plugin pane
    /// Returns: Created pane ID (format: plugin_<id>)
    NewTiledPluginPane {
        plugin: RunPluginOrAlias,
        pane_name: Option<String>,
        skip_cache: bool,
        cwd: Option<PathBuf>,
        no_focus: bool,
        tab_id: Option<usize>,
    },
    /// Returns: Created pane ID (format: plugin_<id>)
    NewFloatingPluginPane {
        plugin: RunPluginOrAlias,
        pane_name: Option<String>,
        skip_cache: bool,
        cwd: Option<PathBuf>,
        coordinates: Option<FloatingPaneCoordinates>,
        no_focus: bool,
        tab_id: Option<usize>,
    },
    /// Returns: Created pane ID (format: plugin_<id>)
    NewInPlacePluginPane {
        plugin: RunPluginOrAlias,
        pane_name: Option<String>,
        skip_cache: bool,
        close_replaced_pane: bool,
        no_focus: bool,
        tab_id: Option<usize>,
    },
    StartOrReloadPlugin {
        plugin: RunPluginOrAlias,
    },
    CloseTerminalPane {
        pane_id: u32,
    },
    ClosePluginPane {
        pane_id: u32,
    },
    FocusTerminalPaneWithId {
        pane_id: u32,
        should_float_if_hidden: bool,
        should_be_in_place_if_hidden: bool,
    },
    FocusPluginPaneWithId {
        pane_id: u32,
        should_float_if_hidden: bool,
        should_be_in_place_if_hidden: bool,
    },
    RenameTerminalPane {
        pane_id: u32,
        name: Vec<u8>,
    },
    RenamePluginPane {
        pane_id: u32,
        name: Vec<u8>,
    },
    RenameTab {
        tab_index: u32,
        name: Vec<u8>,
    },
    GoToTabById {
        id: u64,
    },
    CloseTabById {
        id: u64,
    },
    RenameTabById {
        id: u64,
        name: String,
    },
    BreakPane,
    BreakPaneRight,
    BreakPaneLeft,
    FocusHostSession,
    FocusGuestSession,
    ToggleHostFullscreen,
    RenameSession {
        name: String,
    },
    CliPipe {
        pipe_id: String,
        name: Option<String>,
        payload: Option<String>,
        args: Option<BTreeMap<String, String>>,
        plugin: Option<String>,
        configuration: Option<BTreeMap<String, String>>,
        launch_new: bool,
        skip_cache: bool,
        floating: Option<bool>,
        in_place: Option<bool>,
        cwd: Option<PathBuf>,
        pane_title: Option<String>,
        popup: Option<crate::data::PipePopupPlacement>,
        #[serde(default)]
        popup_no_focus: bool,
        #[serde(default)]
        popup_capture_all_keys: bool,
        #[serde(default)]
        popup_outside_click: Option<crate::data::OutsideClick>,
    },
    KeybindPipe {
        name: Option<String>,
        payload: Option<String>,
        args: Option<BTreeMap<String, String>>,
        plugin: Option<String>,
        plugin_id: Option<u32>, // supersedes plugin if present
        configuration: Option<BTreeMap<String, String>>,
        launch_new: bool,
        skip_cache: bool,
        floating: Option<bool>,
        in_place: Option<bool>,
        cwd: Option<PathBuf>,
        pane_title: Option<String>,
    },
    ListClients {
        output_json: bool,
    },
    /// Asks the session which pane a CLI target names.
    ///
    /// A handle or a uuid only means something against the live panes, which live in the server -
    /// so the client asks before it builds the action that will act on the pane. The reply is the
    /// pane's id, or a miss on stderr with exit 2.
    ResolvePaneTarget {
        target: String,
    },
    ListPanes {
        show_tab: bool,
        show_command: bool,
        show_state: bool,
        show_geometry: bool,
        show_all: bool,
        output_json: bool,
    },
    /// Every tab with its panes nested beneath it - the shape of the session in one answer.
    ListTree {
        output_json: bool,
    },
    /// fork addition: brings back a terminal pane that was closed lately, or lists the ones the
    /// session remembers.
    ///
    /// The server keeps the last few closed terminal panes in memory. `handle: None` with
    /// `list: false` reopens the newest; a handle reopens that one. `list` changes nothing.
    ReopenPane {
        handle: Option<String>,
        list: bool,
        output_json: bool,
    },
    /// fork addition: a message for the coding agent in a terminal pane, typed in only when the
    /// agent is idle and nobody is typing there, and otherwise held by the session until then.
    ///
    /// The server answers with one JSON record: `delivered`, `queued` or `refused`. See
    /// `zellij-server/src/agent_mail.rs`.
    SendMessage {
        terminal_id: u32,
        text: String,
        /// The sender's address, `host/session/handle`, as the envelope names it.
        from: String,
        from_name: Option<String>,
        /// The sender's tab name, for the envelope.
        from_tab: Option<String>,
        /// The person whose own words the message relays, by name. `None`: the sending agent's
        /// own message.
        from_person: Option<String>,
        /// The message this one answers.
        reply_to: Option<String>,
        /// How long a held message waits before it expires.
        expire_s: u64,
        /// The sender asks for a receipt when the message is held and then delivered.
        receipt: bool,
    },
    /// fork addition: the record of one message this session holds or delivered, or of all of
    /// them. JSON.
    MessageStatus {
        id: Option<String>,
    },
    /// fork addition: one message's record and its whole text, as JSON; `null` for an id this
    /// session does not know.
    MessageShow {
        id: String,
    },
    /// fork addition: cancel a message this session holds, so it is never typed in. JSON: the
    /// record as it stands after, or `null` for an id this session does not know.
    MessageCancel {
        id: String,
    },
    ListTabs {
        show_state: bool,
        show_dimensions: bool,
        show_panes: bool,
        show_layout: bool,
        show_all: bool,
        output_json: bool,
    },
    CurrentTabInfo {
        output_json: bool,
    },
    TogglePanePinned,
    ToggleMirrorResize,
    StackPanes {
        pane_ids: Vec<PaneId>,
    },
    ChangeFloatingPaneCoordinates {
        pane_id: PaneId,
        coordinates: FloatingPaneCoordinates,
    },
    TogglePaneBorderless {
        pane_id: PaneId,
    },
    SetPaneBorderless {
        pane_id: PaneId,
        borderless: bool,
    },
    SetPaneBorderStyle {
        pane_id: PaneId,
        border_style: BorderStyleOverride,
    },
    TogglePaneInGroup,
    ToggleGroupMarking,
    // Pane-targeting CLI-only variants
    ScrollUpByPaneId {
        pane_id: PaneId,
    },
    ScrollDownByPaneId {
        pane_id: PaneId,
    },
    ScrollToTopByPaneId {
        pane_id: PaneId,
    },
    ScrollToBottomByPaneId {
        pane_id: PaneId,
    },
    PageScrollUpByPaneId {
        pane_id: PaneId,
    },
    PageScrollDownByPaneId {
        pane_id: PaneId,
    },
    HalfPageScrollUpByPaneId {
        pane_id: PaneId,
    },
    HalfPageScrollDownByPaneId {
        pane_id: PaneId,
    },
    ResizeByPaneId {
        pane_id: PaneId,
        resize: Resize,
        direction: Option<Direction>,
    },
    MovePaneByPaneId {
        pane_id: PaneId,
        direction: Option<Direction>,
    },
    MovePaneBackwardsByPaneId {
        pane_id: PaneId,
    },
    ClearScreenByPaneId {
        pane_id: PaneId,
    },
    EditScrollbackByPaneId {
        pane_id: PaneId,
        ansi: bool,
    },
    ToggleFocusFullscreenByPaneId {
        pane_id: PaneId,
    },
    ToggleFocusNoUiFullscreenByPaneId {
        pane_id: PaneId,
    },
    TogglePaneEmbedOrFloatingByPaneId {
        pane_id: PaneId,
    },
    CloseFocusByPaneId {
        pane_id: PaneId,
    },
    RenamePaneByPaneId {
        pane_id: Option<PaneId>,
        name: Vec<u8>,
    },
    UndoRenamePaneByPaneId {
        pane_id: PaneId,
    },
    TogglePanePinnedByPaneId {
        pane_id: PaneId,
    },
    FocusPaneByPaneId {
        pane_id: PaneId,
        /// The existence probe: report the pane and leave the focus where it is
        no_focus: bool,
    },
    TogglePaneInGroupByPaneId {
        pane_id: PaneId,
    },
    StartRenamePaneByPaneId {
        pane_id: PaneId,
    },
    // Tab-targeting CLI-only variants
    UndoRenameTabByTabId {
        id: u64,
    },
    ToggleActiveSyncTabByTabId {
        id: u64,
    },
    ToggleFloatingPanesByTabId {
        id: u64,
    },
    PreviousSwapLayoutByTabId {
        id: u64,
    },
    NextSwapLayoutByTabId {
        id: u64,
    },
    ApplyTiledSwapLayoutByTabId {
        id: u64,
        name: String,
    },
    ApplyFloatingSwapLayoutByTabId {
        id: u64,
        name: String,
    },
    MoveTabByTabId {
        id: u64,
        direction: Direction,
    },
    MoveTabToPosition {
        id: u64,
        position: u64,
    },
    StartRenameTabByTabId {
        id: u64,
    },
    DismissInfoPopups,
    OpenContextMenu,
    ToggleSessionCard,
    MutePane,
    MutePaneByPaneId {
        pane_id: PaneId,
    },
    IgnorePaneOutput,
    IgnorePaneOutputByPaneId {
        pane_id: PaneId,
    },
    WatchPane,
    WatchPaneByPaneId {
        pane_id: PaneId,
    },
    MuteTab,
    MuteTabByTabId {
        id: u64,
    },
    MuteSession,
    ToggleSession,
    GoToPreviousSession,
    GoToNextSession,
    GoToNextAttention,
    ToggleTrayIcon,
    OpenSessionInTerminal,
    PasteFromClipboardByPaneId {
        pane_id: PaneId,
    },
    WaitForPaneExit {
        pane_id: PaneId,
    },
    MarkPaneSeen {
        session: Option<String>,
        pane_id: Option<PaneId>,
    },
    MarkAllSeen {
        session: Option<String>,
        this_session: bool,
    },
    WriteKeyToPaneId {
        key_with_modifier: Option<KeyWithModifier>,
        pane_id: PaneId,
    },
    ToggleBars {
        bars: Vec<String>,
    },
    HideBars {
        bars: Vec<String>,
    },
    ShowBars,
    HideBarByPaneId {
        pane_id: PaneId,
    },
}

impl Default for Action {
    fn default() -> Self {
        Action::NoOp
    }
}

fn parse_cli_pane_id(pane_id_str: &str) -> Result<PaneId, String> {
    PaneId::from_str(pane_id_str).map_err(|_| {
        format!(
            "Malformed pane id: {pane_id_str}, expecting either a bare integer (eg. 1), a terminal pane id (eg. terminal_1) or a plugin pane id (eg. plugin_1)"
        )
    })
}

impl Default for SearchDirection {
    fn default() -> Self {
        SearchDirection::Down
    }
}

impl Default for SearchOption {
    fn default() -> Self {
        SearchOption::CaseSensitivity
    }
}

impl Action {
    /// Checks that two Action are match except their mutable attributes.
    pub fn shallow_eq(&self, other_action: &Action) -> bool {
        match (self, other_action) {
            (Action::NewTab { .. }, Action::NewTab { .. }) => true,
            (Action::LaunchOrFocusPlugin { .. }, Action::LaunchOrFocusPlugin { .. }) => true,
            (Action::LaunchPlugin { .. }, Action::LaunchPlugin { .. }) => true,
            (Action::OverrideLayout { .. }, Action::OverrideLayout { .. }) => true,
            _ => self == other_action,
        }
    }

    pub fn keybinding_equivalent(&self) -> Vec<Action> {
        match self {
            Action::ToggleFocusFullscreenByPaneId { .. } => vec![Action::ToggleFocusFullscreen],
            Action::ToggleFocusNoUiFullscreenByPaneId { .. } => {
                vec![Action::ToggleFocusNoUiFullscreen]
            },
            Action::TogglePaneEmbedOrFloatingByPaneId { .. } => {
                vec![Action::TogglePaneEmbedOrFloating]
            },
            Action::CloseFocusByPaneId { .. } => vec![Action::CloseFocus],
            Action::TogglePanePinnedByPaneId { .. } => vec![Action::TogglePanePinned],
            Action::MutePaneByPaneId { .. } => vec![Action::MutePane],
            Action::IgnorePaneOutputByPaneId { .. } => vec![Action::IgnorePaneOutput],
            Action::WatchPaneByPaneId { .. } => vec![Action::WatchPane],
            Action::MuteTabByTabId { .. } => vec![Action::MuteTab],
            Action::ShowBars => vec![Action::ToggleBars { bars: vec![] }],
            Action::HideBars { bars } if bars.is_empty() => {
                vec![Action::ToggleBars { bars: vec![] }]
            },
            Action::TogglePaneInGroupByPaneId { .. } => vec![Action::TogglePaneInGroup],
            Action::StartRenamePaneByPaneId { .. } => vec![
                Action::SwitchToMode {
                    input_mode: InputMode::RenamePane,
                },
                Action::PaneNameInput { input: vec![0] },
            ],
            Action::UndoRenamePaneByPaneId { .. } => vec![Action::UndoRenamePane],
            Action::ScrollUpByPaneId { .. } => vec![Action::ScrollUp],
            Action::ScrollDownByPaneId { .. } => vec![Action::ScrollDown],
            Action::ScrollToTopByPaneId { .. } => vec![Action::ScrollToTop],
            Action::ScrollToBottomByPaneId { .. } => vec![Action::ScrollToBottom],
            Action::PageScrollUpByPaneId { .. } => vec![Action::PageScrollUp],
            Action::PageScrollDownByPaneId { .. } => vec![Action::PageScrollDown],
            Action::HalfPageScrollUpByPaneId { .. } => vec![Action::HalfPageScrollUp],
            Action::HalfPageScrollDownByPaneId { .. } => vec![Action::HalfPageScrollDown],
            Action::ResizeByPaneId {
                resize, direction, ..
            } => vec![Action::Resize {
                resize: *resize,
                direction: *direction,
            }],
            Action::MovePaneByPaneId { direction, .. } => vec![Action::MovePane {
                direction: *direction,
            }],
            Action::MovePaneBackwardsByPaneId { .. } => vec![Action::MovePaneBackwards],
            Action::ClearScreenByPaneId { .. } => vec![Action::ClearScreen],
            Action::EditScrollbackByPaneId { ansi, .. } => {
                vec![Action::EditScrollback { ansi: *ansi }]
            },
            Action::CloseTabById { .. } => vec![Action::CloseTab],
            Action::MoveTabByTabId { direction, .. } => vec![Action::MoveTab {
                direction: *direction,
            }],
            Action::StartRenameTabByTabId { .. } => vec![
                Action::SwitchToMode {
                    input_mode: InputMode::RenameTab,
                },
                Action::TabNameInput { input: vec![0] },
            ],
            Action::UndoRenameTabByTabId { .. } => vec![Action::UndoRenameTab],
            Action::ToggleActiveSyncTabByTabId { .. } => vec![Action::ToggleActiveSyncTab],
            Action::ToggleFloatingPanesByTabId { .. } => vec![Action::ToggleFloatingPanes],
            Action::PreviousSwapLayoutByTabId { .. } => vec![Action::PreviousSwapLayout],
            Action::NextSwapLayoutByTabId { .. } => vec![Action::NextSwapLayout],
            Action::ApplyTiledSwapLayoutByTabId { name, .. } => {
                vec![Action::ApplyTiledSwapLayout { name: name.clone() }]
            },
            Action::ApplyFloatingSwapLayoutByTabId { name, .. } => {
                vec![Action::ApplyFloatingSwapLayout { name: name.clone() }]
            },
            other => vec![other.clone()],
        }
    }

    pub fn matches_binding_for_shortcut(&self, binding: &Action) -> bool {
        match (self, binding) {
            (
                Action::LaunchOrFocusPlugin { plugin, .. },
                Action::LaunchOrFocusPlugin {
                    plugin: bound_plugin,
                    ..
                },
            ) => plugin.location_string() == bound_plugin.location_string(),
            (
                Action::NewPane {
                    direction: None, ..
                },
                Action::NewPane { .. },
            ) => true,
            _ => self == binding,
        }
    }

    /// The plugin a `--plugin` names: a url this build can resolve, or an alias the config names.
    ///
    /// Shared by the two paths that open a plugin pane - one into the current tab, one into a tab
    /// `--new-tab` is making - so a url that works for one works for the other.
    fn run_plugin_or_alias(
        plugin: String,
        configuration: Option<PluginUserConfiguration>,
        cwd: Option<PathBuf>,
        alias_cwd: Option<PathBuf>,
        current_dir: PathBuf,
    ) -> RunPluginOrAlias {
        match RunPluginLocation::parse(&plugin, cwd.clone()) {
            Ok(location) => RunPluginOrAlias::RunPlugin(RunPlugin {
                _allow_exec_host_cmd: false,
                location,
                configuration: configuration.unwrap_or_default(),
                initial_cwd: cwd,
            }),
            Err(_) => {
                let mut plugin_alias = PluginAlias::new(
                    &plugin,
                    &configuration.map(|c| c.inner().clone()),
                    alias_cwd,
                );
                plugin_alias.set_caller_cwd_if_not_set(Some(current_dir));
                RunPluginOrAlias::Alias(plugin_alias)
            },
        }
    }

    /// Turns one CLI invocation into the actions that carry it out.
    ///
    /// `resolve_pane_target` turns a `--pane-id` string into a pane id. A handle or a uuid only
    /// means something against a session's live panes, so the caller supplies a resolver that can
    /// ask the running server; a caller with no session to ask passes [`pane_ids_only`], which
    /// accepts the id forms and refuses the rest. Its error message is what the user sees, so it
    /// is passed through rather than replaced.
    pub fn actions_from_cli(
        cli_action: CliAction,
        get_current_dir: Box<dyn Fn() -> PathBuf>,
        config: Option<Config>,
        resolve_pane_target: &dyn Fn(&str) -> Result<PaneId, String>,
    ) -> Result<Vec<Action>, String> {
        match cli_action {
            CliAction::Write {
                bytes,
                pane_id,
                // resolved by the guard before this: `--focused` means the same pane an
                // absent target does, and only the refusal cared which was typed
                focused: _,
            } => match pane_id {
                Some(pane_id_str) => {
                    let parsed_pane_id = resolve_pane_target(&pane_id_str);
                    match parsed_pane_id {
                        Ok(parsed_pane_id) => Ok(vec![Action::WriteToPaneId {
                            bytes,
                            pane_id: parsed_pane_id,
                        }]),
                        Err(e) => Err(e),
                    }
                },
                None => Ok(vec![Action::Write {
                    key_with_modifier: None,
                    bytes,
                    is_kitty_keyboard_protocol: false,
                }]),
            },
            // the text is optional on the command line because stdin can carry it; the CLI has
            // already read it by the time the action is built, and an empty one never gets here
            CliAction::WriteChars {
                chars,
                pane_id,
                focused: _,
            } => {
                let chars = chars.unwrap_or_default();
                match pane_id {
                    Some(pane_id_str) => {
                        let parsed_pane_id = resolve_pane_target(&pane_id_str);
                        match parsed_pane_id {
                            Ok(parsed_pane_id) => Ok(vec![Action::WriteCharsToPaneId {
                                chars,
                                pane_id: parsed_pane_id,
                            }]),
                            Err(e) => Err(e),
                        }
                    },
                    None => Ok(vec![Action::WriteChars { chars }]),
                }
            },
            CliAction::Paste {
                chars,
                pane_id,
                focused: _,
            } => {
                let chars = chars.unwrap_or_default();
                match pane_id {
                    Some(pane_id_str) => {
                        let parsed_pane_id = resolve_pane_target(&pane_id_str);
                        match parsed_pane_id {
                            Ok(parsed_pane_id) => Ok(vec![Action::Paste {
                                chars,
                                pane_id: Some(parsed_pane_id),
                            }]),
                            Err(e) => Err(e),
                        }
                    },
                    None => Ok(vec![Action::Paste {
                        chars,
                        pane_id: None,
                    }]),
                }
            },
            CliAction::SendKeys {
                keys,
                pane_id,
                focused: _,
            } => {
                let mut actions = Vec::new();

                for (index, key_str) in keys.iter().enumerate() {
                    let key = KeyWithModifier::from_str(key_str).map_err(|e| {
                        let suggestion = suggest_key_fix(key_str);
                        format!(
                            "Invalid key at position {}: \"{}\"\n  Error: {}\n{}",
                            index + 1,
                            key_str,
                            e,
                            suggestion
                        )
                    })?;

                    match &pane_id {
                        Some(pane_id_str) => {
                            #[cfg(not(target_family = "wasm"))]
                            let bytes = key
                                .serialize_non_kitty()
                                .map(|s| s.into_bytes())
                                .unwrap_or_else(Vec::new);
                            #[cfg(target_family = "wasm")]
                            let bytes = vec![];
                            let parsed_pane_id = resolve_pane_target(pane_id_str)?;
                            actions.push(Action::WriteToPaneId {
                                bytes,
                                pane_id: parsed_pane_id,
                            });
                        },
                        None => {
                            #[cfg(not(target_family = "wasm"))]
                            let bytes = key
                                .serialize_kitty()
                                .map(|s| s.into_bytes())
                                .unwrap_or_else(Vec::new);
                            #[cfg(target_family = "wasm")]
                            let bytes = vec![];
                            actions.push(Action::Write {
                                key_with_modifier: Some(key),
                                bytes,
                                is_kitty_keyboard_protocol: true,
                            });
                        },
                    }
                }

                Ok(actions)
            },
            CliAction::Resize {
                resize,
                direction,
                pane_id,
            } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::ResizeByPaneId {
                        pane_id,
                        resize,
                        direction,
                    }])
                },
                None => Ok(vec![Action::Resize { resize, direction }]),
            },
            CliAction::FocusNextPane => Ok(vec![Action::FocusNextPane]),
            CliAction::FocusPreviousPane => Ok(vec![Action::FocusPreviousPane]),
            CliAction::FocusPaneId { pane_id, no_focus } => {
                match resolve_pane_target(&pane_id) {
                    Ok(pane_id) => Ok(vec![Action::FocusPaneByPaneId { pane_id, no_focus }]),
                    // the probe answers "not there" with an empty stdout and exit 0, so a
                    // well-formed target no pane answers to is not a miss for it - there is simply
                    // nothing to report. A malformed one never gets here: the resolver exits 1 on
                    // input that names no pane in any form
                    Err(_) if no_focus => Ok(vec![]),
                    Err(e) => Err(e),
                }
            },
            CliAction::FocusLastPane => Ok(vec![Action::FocusLastPane]),
            CliAction::MoveFocus { direction } => Ok(vec![Action::MoveFocus { direction }]),
            CliAction::MoveFocusOrTab { direction } => {
                Ok(vec![Action::MoveFocusOrTab { direction }])
            },
            CliAction::MovePane { direction, pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::MovePaneByPaneId { pane_id, direction }])
                },
                None => Ok(vec![Action::MovePane { direction }]),
            },
            CliAction::MovePaneBackwards { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::MovePaneBackwardsByPaneId { pane_id }])
                },
                None => Ok(vec![Action::MovePaneBackwards]),
            },
            CliAction::MoveTab {
                direction,
                to_index,
                tab_id,
            } => match (direction, to_index) {
                // `--to-index` is upstream's `MoveTabToPosition`, which names its tab. The client
                // resolves the focused tab into `--tab-id` before this when none was given
                (_, Some(index)) => match tab_id {
                    Some(id) => Ok(vec![Action::MoveTabToPosition {
                        id: id as u64,
                        position: index as u64,
                    }]),
                    None => Err(
                        "`move-tab --to-index` needs the focused tab, and it was not resolved \
                         before the action was built."
                            .to_owned(),
                    ),
                },
                (Some(direction), None) => match tab_id {
                    Some(id) => Ok(vec![Action::MoveTabByTabId {
                        id: id as u64,
                        direction,
                    }]),
                    None => Ok(vec![Action::MoveTab { direction }]),
                },
                (None, None) => Err("move-tab needs either a direction or --to-index".into()),
            },
            CliAction::Clear {
                pane_id,
                // both resolved before this: `--focused` by the guard, `--yes` by the confirm
                focused: _,
                yes: _,
            } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::ClearScreenByPaneId { pane_id }])
                },
                None => Ok(vec![Action::ClearScreen]),
            },
            CliAction::DumpScreen {
                file,
                path,
                full,
                pane_id,
                all,
                ansi,
            } => {
                // a sweep is the client's to run, one pane at a time down one connection, and no
                // action carries more than one pane. Reaching here with a sweep means something
                // built the action itself and went past the client that answers it - which would
                // otherwise dump one pane of the several asked for and say nothing
                if all || pane_id.len() > 1 {
                    return Err(
                        "A dump-screen of several panes is not one action: the client \
                                asks for them a pane at a time."
                            .to_owned(),
                    );
                }
                // the two spellings of the same argument; clap has already refused both at once
                let file_path = path
                    .or(file)
                    .map(|p| p.as_os_str().to_string_lossy().into());
                match pane_id.into_iter().next() {
                    Some(pane_id_str) => {
                        let parsed_pane_id = resolve_pane_target(&pane_id_str);
                        match parsed_pane_id {
                            Ok(parsed_pane_id) => Ok(vec![Action::DumpScreen {
                                file_path,
                                include_scrollback: full,
                                pane_id: Some(parsed_pane_id),
                                ansi,
                            }]),
                            Err(e) => Err(e),
                        }
                    },
                    None => Ok(vec![Action::DumpScreen {
                        file_path,
                        include_scrollback: full,
                        pane_id: None,
                        ansi,
                    }]),
                }
            },
            CliAction::DumpLayout => Ok(vec![Action::DumpLayout]),
            CliAction::SaveSession { .. } => Ok(vec![Action::SaveSession]),
            CliAction::EditScrollback { pane_id, ansi } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::EditScrollbackByPaneId { pane_id, ansi }])
                },
                None => Ok(vec![Action::EditScrollback { ansi }]),
            },
            CliAction::ScrollUp { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::ScrollUpByPaneId { pane_id }])
                },
                None => Ok(vec![Action::ScrollUp]),
            },
            CliAction::ScrollDown { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::ScrollDownByPaneId { pane_id }])
                },
                None => Ok(vec![Action::ScrollDown]),
            },
            CliAction::ScrollToBottom { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::ScrollToBottomByPaneId { pane_id }])
                },
                None => Ok(vec![Action::ScrollToBottom]),
            },
            CliAction::ScrollToTop { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::ScrollToTopByPaneId { pane_id }])
                },
                None => Ok(vec![Action::ScrollToTop]),
            },
            CliAction::PageScrollUp { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::PageScrollUpByPaneId { pane_id }])
                },
                None => Ok(vec![Action::PageScrollUp]),
            },
            CliAction::PageScrollDown { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::PageScrollDownByPaneId { pane_id }])
                },
                None => Ok(vec![Action::PageScrollDown]),
            },
            CliAction::HalfPageScrollUp { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::HalfPageScrollUpByPaneId { pane_id }])
                },
                None => Ok(vec![Action::HalfPageScrollUp]),
            },
            CliAction::HalfPageScrollDown { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::HalfPageScrollDownByPaneId { pane_id }])
                },
                None => Ok(vec![Action::HalfPageScrollDown]),
            },
            CliAction::ToggleFullscreen { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::ToggleFocusFullscreenByPaneId { pane_id }])
                },
                None => Ok(vec![Action::ToggleFocusFullscreen]),
            },
            CliAction::ToggleNoUiFullscreen { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::ToggleFocusNoUiFullscreenByPaneId { pane_id }])
                },
                None => Ok(vec![Action::ToggleFocusNoUiFullscreen]),
            },
            CliAction::TogglePaneFrames => Ok(vec![Action::TogglePaneFrames]),
            CliAction::ToggleStackListOrientation { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = PaneId::from_str(&pane_id_str)
                        .map_err(|_| format!(
                            "Malformed pane id: {pane_id_str}, expecting either a bare integer (eg. 1), a terminal pane id (eg. terminal_1) or a plugin pane id (eg. plugin_1)"
                        ))?;
                    Ok(vec![Action::ToggleStackListOrientationByPaneId { pane_id }])
                },
                None => Ok(vec![Action::ToggleStackListOrientation]),
            },
            CliAction::SetPaneFrameStyle { style } => Ok(vec![Action::SetPaneFrameStyle(style)]),
            CliAction::ToggleBars { bars } => Ok(vec![Action::ToggleBars { bars }]),
            CliAction::HideBars { bars } => Ok(vec![Action::HideBars { bars }]),
            CliAction::ShowBars => Ok(vec![Action::ShowBars]),
            CliAction::ToggleActiveSyncTab { tab_id } => match tab_id {
                Some(id) => Ok(vec![Action::ToggleActiveSyncTabByTabId { id: id as u64 }]),
                None => Ok(vec![Action::ToggleActiveSyncTab]),
            },
            CliAction::NewPane {
                ready: _,
                direction,
                command,
                plugin,
                cwd,
                floating,
                in_place,
                close_replaced_pane,
                pane_id,
                name,
                close_on_exit,
                start_suspended,
                notify,
                configuration,
                skip_plugin_cache,
                x,
                y,
                width,
                height,
                pinned,
                stacked,
                blocking,
                block_until_exit_success,
                block_until_exit_failure,
                block_until_exit,
                unblock_condition,
                new_tab,
                near_current_pane,
                no_focus,
                focus: _,
                borderless,
                border_style,
                tab_id,
                in_tab,
                near,
            } => {
                let border_style =
                    BorderStyleOverride::from_optional_cli_string(border_style.as_deref())?;
                if near.is_some() {
                    // `--near` is resolved and carried by the client, which is what holds the
                    // connection to the server. Reaching here means nobody did that, and the pane
                    // would open beside whichever pane the server found instead.
                    return Err(
                        "`--near` names a pane the session has to identify, and it was not \
                         resolved before the action was built."
                            .to_owned(),
                    );
                }
                if in_tab.is_some() {
                    // `--in-tab` is a name or an id that only the session can turn into the
                    // `--tab-id` this action carries, so the CLI resolves it before building the
                    // action. Reaching here means a caller skipped that, and the pane would
                    // quietly open in the wrong tab.
                    return Err(
                        "`--in-tab` names a tab the session has to identify, and it was not \
                         resolved before the action was built."
                            .to_owned(),
                    );
                }
                let pane_id_to_replace = match pane_id {
                    Some(pane_id_str) => match resolve_pane_target(&pane_id_str) {
                        Ok(parsed_pane_id) => Some(parsed_pane_id),
                        Err(e) => return Err(e),
                    },
                    None => None,
                };
                let current_dir = get_current_dir();
                // cwd should only be specified in a plugin alias if it was explicitly given to us,
                // otherwise the current_dir might override a cwd defined in the alias itself
                let alias_cwd = cwd.clone().map(|cwd| current_dir.join(cwd));
                // fork addition: the directory the caller actually named, resolved but not
                // defaulted. A pane that runs a command has always started in the caller's own
                // directory, but a command-less one inherits the focused pane's - so the
                // shell-pane branch below needs to tell "no --cwd" apart from "--cwd .".
                let explicit_cwd = cwd.clone().map(|cwd| current_dir.join(cwd));
                // Without a command, the pane runs the default shell. An explicit --cwd has
                // to travel with it; otherwise the server uses the focused pane's folder.
                let default_shell_in_cwd =
                    alias_cwd.clone().map(RunCommandAction::default_shell_in);
                let cwd = cwd
                    .map(|cwd| current_dir.join(cwd))
                    .or_else(|| Some(current_dir.clone()));
                let unblock_condition = unblock_condition.or_else(|| {
                    if block_until_exit_success {
                        Some(UnblockCondition::OnExitSuccess)
                    } else if block_until_exit_failure {
                        Some(UnblockCondition::OnExitFailure)
                    } else if block_until_exit {
                        Some(UnblockCondition::OnAnyExit)
                    } else {
                        None
                    }
                });
                if let Some(tab_name) = new_tab {
                    // A tab arrives with a pane in it, so "run this in a tab of its own" is one
                    // action rather than two: the command is handed to the new tab as its first
                    // pane, and what comes back is `tab_id:` with the pane it made. The tab is
                    // built from the session's own new-tab template like every other tab, which is
                    // what keeps its status bars, and its panes, in the session's saved layout.
                    if blocking {
                        return Err(
                            "`--blocking` waits for a pane to close and cannot say which \
                                    pane in a new tab that is. Use --block-until-exit, or open \
                                    the tab first."
                                .to_owned(),
                        );
                    }
                    let initial_panes = if let Some(plugin) = plugin {
                        Some(vec![CommandOrPlugin::Plugin(Self::run_plugin_or_alias(
                            plugin,
                            configuration,
                            cwd.clone(),
                            alias_cwd,
                            current_dir,
                        ))])
                    } else if !command.is_empty() {
                        let mut command = command;
                        let (command, args) = (PathBuf::from(command.remove(0)), command);
                        Some(vec![CommandOrPlugin::Command(RunCommandAction {
                            command,
                            args,
                            cwd: cwd.clone(),
                            hold_on_close: !close_on_exit,
                            hold_on_start: start_suspended,
                            ..Default::default()
                        })])
                    } else {
                        None
                    };
                    return Ok(vec![Action::NewTab {
                        tiled_layout: None,
                        floating_layouts: vec![],
                        swap_tiled_layouts: None,
                        swap_floating_layouts: None,
                        tab_name,
                        should_change_focus_to_new_tab: !no_focus,
                        cwd,
                        initial_panes,
                        first_pane_unblock_condition: unblock_condition,
                    }]);
                }
                if blocking || unblock_condition.is_some() {
                    // For blocking panes, we don't support plugins
                    if plugin.is_some() {
                        return Err("Blocking panes do not support plugin variants".to_string());
                    }

                    let command = if !command.is_empty() {
                        let mut command = command.clone();
                        let (command, args) = (PathBuf::from(command.remove(0)), command);
                        let hold_on_start = start_suspended;
                        let hold_on_close = !close_on_exit;
                        Some(RunCommandAction {
                            command,
                            args,
                            cwd,
                            direction,
                            hold_on_close,
                            hold_on_start,
                            notify,
                            ..Default::default()
                        })
                    } else {
                        default_shell_in_cwd
                    };

                    let placement = if floating {
                        NewPanePlacement::Floating(FloatingPaneCoordinates::merge_border_style(
                            FloatingPaneCoordinates::new(x, y, width, height, pinned, borderless),
                            border_style,
                        ))
                    } else if in_place {
                        NewPanePlacement::InPlace {
                            pane_id_to_replace,
                            close_replaced_pane,
                            borderless,
                            border_style,
                        }
                    } else if stacked {
                        NewPanePlacement::Stacked {
                            pane_id_to_stack_under: None,
                            borderless,
                            border_style,
                        }
                    } else {
                        NewPanePlacement::Tiled {
                            direction,
                            borderless,
                            border_style,
                        }
                    };

                    Ok(vec![Action::NewBlockingPane {
                        placement,
                        pane_name: name,
                        command,
                        unblock_condition,
                        near_current_pane,
                        no_focus,
                        tab_id,
                    }])
                } else if let Some(plugin) = plugin {
                    let plugin = Self::run_plugin_or_alias(
                        plugin,
                        configuration,
                        cwd.clone(),
                        alias_cwd,
                        current_dir,
                    );
                    if floating {
                        Ok(vec![Action::NewFloatingPluginPane {
                            plugin,
                            pane_name: name,
                            skip_cache: skip_plugin_cache,
                            cwd,
                            coordinates: FloatingPaneCoordinates::merge_border_style(
                                FloatingPaneCoordinates::new(
                                    x, y, width, height, pinned, borderless,
                                ),
                                border_style,
                            ),
                            no_focus,
                            tab_id,
                        }])
                    } else if in_place {
                        Ok(vec![Action::NewInPlacePluginPane {
                            plugin,
                            pane_name: name,
                            skip_cache: skip_plugin_cache,
                            close_replaced_pane,
                            no_focus,
                            tab_id,
                        }])
                    } else {
                        // it is intentional that a new tiled plugin pane cannot include a
                        // direction
                        // this is because the cli client opening a tiled plugin pane is a
                        // different client than the one opening the pane, and this can potentially
                        // create very confusing races if the client changes focus while the plugin
                        // is being loaded
                        // this is not the case with terminal panes for historical reasons of
                        // backwards compatibility to a time before we had auto layouts
                        Ok(vec![Action::NewTiledPluginPane {
                            plugin,
                            pane_name: name,
                            skip_cache: skip_plugin_cache,
                            cwd,
                            no_focus,
                            tab_id,
                        }])
                    }
                } else if !command.is_empty() {
                    let mut command = command.clone();
                    let (command, args) = (PathBuf::from(command.remove(0)), command);
                    let hold_on_start = start_suspended;
                    let hold_on_close = !close_on_exit;
                    let run_command_action = RunCommandAction {
                        command,
                        args,
                        cwd,
                        direction,
                        hold_on_close,
                        hold_on_start,
                        notify,
                        ..Default::default()
                    };
                    if floating {
                        Ok(vec![Action::NewFloatingPane {
                            command: Some(run_command_action),
                            pane_name: name,
                            coordinates: FloatingPaneCoordinates::merge_border_style(
                                FloatingPaneCoordinates::new(
                                    x, y, width, height, pinned, borderless,
                                ),
                                border_style,
                            ),
                            near_current_pane,
                            no_focus,
                            tab_id,
                        }])
                    } else if in_place {
                        Ok(vec![Action::NewInPlacePane {
                            command: Some(run_command_action),
                            pane_name: name,
                            near_current_pane,
                            no_focus,
                            pane_id_to_replace,
                            close_replaced_pane,
                            tab_id,
                        }])
                    } else if stacked {
                        Ok(vec![Action::NewStackedPane {
                            command: Some(run_command_action),
                            pane_name: name,
                            near_current_pane,
                            no_focus,
                            tab_id,
                        }])
                    } else {
                        Ok(vec![Action::NewTiledPane {
                            direction,
                            command: Some(run_command_action),
                            pane_name: name,
                            near_current_pane,
                            no_focus,
                            borderless,
                            border_style,
                            tab_id,
                        }])
                    }
                } else {
                    // fork addition: a pane with no command has no `RunCommandAction` to carry the
                    // cwd, so the four `New*Pane` variants dropped `--cwd` here. `NewShellPane`
                    // carries it, and `placement` says which of the four this would have been.
                    let placement = if floating {
                        NewPanePlacement::Floating(FloatingPaneCoordinates::merge_border_style(
                            FloatingPaneCoordinates::new(x, y, width, height, pinned, borderless),
                            border_style,
                        ))
                    } else if in_place {
                        NewPanePlacement::InPlace {
                            pane_id_to_replace,
                            close_replaced_pane,
                            borderless,
                            border_style,
                        }
                    } else if stacked {
                        NewPanePlacement::Stacked {
                            pane_id_to_stack_under: None,
                            borderless,
                            border_style,
                        }
                    } else {
                        NewPanePlacement::Tiled {
                            direction,
                            borderless,
                            border_style,
                        }
                    };
                    Ok(vec![Action::NewShellPane {
                        placement,
                        pane_name: name,
                        cwd: explicit_cwd,
                        near_current_pane,
                        no_focus,
                        tab_id,
                    }])
                }
            },
            CliAction::Edit {
                ready: _,
                direction,
                file,
                line_number,
                floating,
                in_place,
                close_replaced_pane,
                cwd,
                x,
                y,
                width,
                height,
                pinned,
                near_current_pane,
                no_focus,
                borderless,
                border_style,
                tab_id,
            } => {
                let border_style =
                    BorderStyleOverride::from_optional_cli_string(border_style.as_deref())?;
                let mut file = file;
                let current_dir = get_current_dir();
                let cwd = cwd
                    .map(|cwd| current_dir.join(cwd))
                    .or_else(|| Some(current_dir));
                if file.is_relative() {
                    if let Some(cwd) = cwd.as_ref() {
                        file = cwd.join(file);
                    }
                }
                let start_suppressed = false;
                Ok(vec![Action::EditFile {
                    payload: OpenFilePayload::new(file, line_number, cwd),
                    direction,
                    floating,
                    in_place,
                    close_replaced_pane,
                    start_suppressed,
                    coordinates: FloatingPaneCoordinates::merge_border_style(
                        FloatingPaneCoordinates::new(x, y, width, height, pinned, borderless),
                        border_style,
                    ),
                    near_current_pane,
                    no_focus,
                    tab_id,
                }])
            },
            CliAction::SwitchMode { input_mode } => Ok(vec![Action::SwitchToMode { input_mode }]),
            CliAction::TogglePaneEmbedOrFloating { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::TogglePaneEmbedOrFloatingByPaneId { pane_id }])
                },
                None => Ok(vec![Action::TogglePaneEmbedOrFloating]),
            },
            CliAction::ToggleFloatingPanes { tab_id } => match tab_id {
                Some(id) => Ok(vec![Action::ToggleFloatingPanesByTabId { id: id as u64 }]),
                None => Ok(vec![Action::ToggleFloatingPanes]),
            },
            CliAction::ShowFloatingPanes { tab_id } => {
                Ok(vec![Action::ShowFloatingPanes { tab_id }])
            },
            CliAction::HideFloatingPanes { tab_id } => {
                Ok(vec![Action::HideFloatingPanes { tab_id }])
            },
            CliAction::AreFloatingPanesVisible { tab_id } => {
                Ok(vec![Action::AreFloatingPanesVisible { tab_id }])
            },
            CliAction::ClosePane {
                pane_id,
                focused: _,
                yes: _,
            } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::CloseFocusByPaneId { pane_id }])
                },
                None => Ok(vec![Action::CloseFocus]),
            },
            CliAction::RenamePane { name, pane_id } => {
                let pane_id = match pane_id {
                    Some(pane_id_str) => Some(resolve_pane_target(&pane_id_str)?),
                    None => None,
                };
                Ok(vec![Action::RenamePaneByPaneId {
                    pane_id,
                    name: name.as_bytes().to_vec(),
                }])
            },
            CliAction::UndoRenamePane { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::UndoRenamePaneByPaneId { pane_id }])
                },
                None => Ok(vec![Action::UndoRenamePane]),
            },
            CliAction::GoToNextTab => Ok(vec![Action::GoToNextTab]),
            CliAction::GoToPreviousTab => Ok(vec![Action::GoToPreviousTab]),
            CliAction::CloseTab {
                tab_id,
                focused: _,
                yes: _,
            } => match tab_id {
                Some(id) => Ok(vec![Action::CloseTabById { id: id as u64 }]),
                None => Ok(vec![Action::CloseTab]),
            },
            CliAction::GoToTab { index } => Ok(vec![Action::GoToTab { index }]),
            CliAction::GoToTabName {
                name,
                create,
                no_focus,
            } => Ok(vec![Action::GoToTabName {
                name,
                create,
                no_focus,
            }]),
            CliAction::RenameTab { name, tab_id } => match tab_id {
                Some(id) => Ok(vec![Action::RenameTabById {
                    id: id as u64,
                    name,
                }]),
                None => Ok(vec![
                    Action::TabNameInput { input: vec![0] },
                    Action::TabNameInput {
                        input: name.as_bytes().to_vec(),
                    },
                ]),
            },
            CliAction::UndoRenameTab { tab_id } => match tab_id {
                Some(id) => Ok(vec![Action::UndoRenameTabByTabId { id: id as u64 }]),
                None => Ok(vec![Action::UndoRenameTab]),
            },
            CliAction::GoToTabById { id } => Ok(vec![Action::GoToTabById { id }]),
            CliAction::CloseTabById { id } => Ok(vec![Action::CloseTabById { id }]),
            CliAction::RenameTabById { id, name } => Ok(vec![Action::RenameTabById { id, name }]),
            CliAction::NewTab {
                ready: _,
                name,
                layout,
                layout_string,
                layout_dir,
                cwd,
                initial_command,
                initial_plugin,
                close_on_exit,
                start_suspended,
                block_until_exit_success,
                block_until_exit_failure,
                block_until_exit,
                no_focus,
                focus: _,
            } => {
                let current_dir = get_current_dir();
                let cwd = cwd
                    .map(|cwd| current_dir.join(cwd))
                    .or_else(|| Some(current_dir.clone()));

                // Map CLI flags to UnblockCondition
                let first_pane_unblock_condition = if block_until_exit_success {
                    Some(UnblockCondition::OnExitSuccess)
                } else if block_until_exit_failure {
                    Some(UnblockCondition::OnExitFailure)
                } else if block_until_exit {
                    Some(UnblockCondition::OnAnyExit)
                } else {
                    None
                };

                let initial_panes = initial_panes_from_cli(
                    initial_command,
                    initial_plugin,
                    cwd.clone(),
                    current_dir.clone(),
                    close_on_exit,
                    start_suspended,
                );
                if let Some(raw_layout) = layout_string {
                    let layout_source_name = "layout-string".to_owned();
                    let path_to_raw_layout = layout_source_name.clone();
                    let swap_layouts: Option<(String, String)> = None;
                    let should_start_layout_commands_suspended = false;
                    let raw_layout_for_error = raw_layout.clone();
                    let mut layout = Layout::from_str(&raw_layout, path_to_raw_layout, swap_layouts.as_ref().map(|(f, p)| (f.as_str(), p.as_str())), cwd).map_err(|e| {
                        let stringified_error = match e {
                            ConfigError::KdlError(kdl_error) => {
                                let error = kdl_error.add_src(layout_source_name.clone(), raw_layout_for_error);
                                let report: Report = error.into();
                                format!("{:?}", report)
                            }
                            ConfigError::KdlDeserializationError(kdl_error) => {
                                let error_message = match kdl_error.kind {
                                    kdl::KdlErrorKind::Context("valid node terminator") => {
                                        format!("Failed to deserialize KDL node. \nPossible reasons:\n{}\n{}\n{}\n{}",
                                        "- Missing `;` after a node name, eg. { node; another_node; }",
                                        "- Missing quotations (\") around an argument node eg. { first_node \"argument_node\"; }",
                                        "- Missing an equal sign (=) between node arguments on a title line. eg. argument=\"value\"",
                                        "- Found an extraneous equal sign (=) between node child arguments and their values. eg. { argument=\"value\" }")
                                    },
                                    _ => String::from(kdl_error.help.unwrap_or("Kdl Deserialization Error")),
                                };
                                let kdl_error = KdlError {
                                    error_message,
                                    src: Some(NamedSource::new(layout_source_name.clone(), raw_layout_for_error)),
                                    offset: Some(kdl_error.span.offset()),
                                    len: Some(kdl_error.span.len()),
                                    help_message: None,
                                };
                                let report: Report = kdl_error.into();
                                format!("{:?}", report)
                            },
                            e => format!("{}", e)
                        };
                        stringified_error
                    })?;
                    if should_start_layout_commands_suspended {
                        layout.recursively_add_start_suspended_including_template(Some(true));
                    }
                    let mut tabs = layout.tabs();
                    if !tabs.is_empty() {
                        let swap_tiled_layouts = Some(layout.swap_tiled_layouts.clone());
                        let swap_floating_layouts = Some(layout.swap_floating_layouts.clone());
                        let mut new_tab_actions = vec![];
                        let mut has_focused_tab = tabs
                            .iter()
                            .any(|(_, layout, _)| layout.focus.unwrap_or(false));
                        for (tab_name, layout, floating_panes_layout) in tabs.drain(..) {
                            let name = tab_name.or_else(|| name.clone());
                            let should_change_focus_to_new_tab = !no_focus
                                && layout.focus.unwrap_or_else(|| {
                                    if !has_focused_tab {
                                        has_focused_tab = true;
                                        true
                                    } else {
                                        false
                                    }
                                });
                            new_tab_actions.push(Action::NewTab {
                                tiled_layout: Some(layout),
                                floating_layouts: floating_panes_layout,
                                swap_tiled_layouts: swap_tiled_layouts.clone(),
                                swap_floating_layouts: swap_floating_layouts.clone(),
                                tab_name: name,
                                should_change_focus_to_new_tab,
                                cwd: None,
                                initial_panes: initial_panes.clone(),
                                first_pane_unblock_condition,
                            });
                        }
                        Ok(new_tab_actions)
                    } else {
                        let swap_tiled_layouts = Some(layout.swap_tiled_layouts.clone());
                        let swap_floating_layouts = Some(layout.swap_floating_layouts.clone());
                        let (layout, floating_panes_layout) = layout.new_tab();
                        let should_change_focus_to_new_tab = !no_focus;
                        Ok(vec![Action::NewTab {
                            tiled_layout: Some(layout),
                            floating_layouts: floating_panes_layout,
                            swap_tiled_layouts,
                            swap_floating_layouts,
                            tab_name: name,
                            should_change_focus_to_new_tab,
                            cwd: None,
                            initial_panes,
                            first_pane_unblock_condition,
                        }])
                    }
                } else if let Some(layout_path) = layout {
                    let layout_dir = layout_dir
                        .or_else(|| config.and_then(|c| c.options.layout_dir))
                        .or_else(|| get_layout_dir(find_default_config_dir()));

                    let mut should_start_layout_commands_suspended = false;
                    let layout_source_name;
                    let (path_to_raw_layout, raw_layout, swap_layouts) = if let Some(layout_url) =
                        layout_path.to_str().and_then(|l| {
                            if l.starts_with("http://") || l.starts_with("https://") {
                                Some(l)
                            } else {
                                None
                            }
                        }) {
                        should_start_layout_commands_suspended = true;
                        layout_source_name = layout_url.to_owned();
                        (
                            layout_url.to_owned(),
                            Layout::stringified_from_url(layout_url)
                                .map_err(|e| format!("Failed to load layout: {}", e))?,
                            None,
                        )
                    } else {
                        layout_source_name = layout_path
                            .as_path()
                            .as_os_str()
                            .to_string_lossy()
                            .to_string();
                        Layout::stringified_from_path_or_default(Some(&layout_path), layout_dir)
                            .map_err(|e| format!("Failed to load layout: {}", e))?
                    };
                    let mut layout = Layout::from_str(&raw_layout, path_to_raw_layout, swap_layouts.as_ref().map(|(f, p)| (f.as_str(), p.as_str())), cwd).map_err(|e| {
                        let stringified_error = match e {
                            ConfigError::KdlError(kdl_error) => {
                                let error = kdl_error.add_src(layout_source_name.clone(), String::from(raw_layout));
                                let report: Report = error.into();
                                format!("{:?}", report)
                            }
                            ConfigError::KdlDeserializationError(kdl_error) => {
                                let error_message = match kdl_error.kind {
                                    kdl::KdlErrorKind::Context("valid node terminator") => {
                                        format!("Failed to deserialize KDL node. \nPossible reasons:\n{}\n{}\n{}\n{}",
                                        "- Missing `;` after a node name, eg. { node; another_node; }",
                                        "- Missing quotations (\") around an argument node eg. { first_node \"argument_node\"; }",
                                        "- Missing an equal sign (=) between node arguments on a title line. eg. argument=\"value\"",
                                        "- Found an extraneous equal sign (=) between node child arguments and their values. eg. { argument=\"value\" }")
                                    },
                                    _ => String::from(kdl_error.help.unwrap_or("Kdl Deserialization Error")),
                                };
                                let kdl_error = KdlError {
                                    error_message,
                                    src: Some(NamedSource::new(layout_source_name.clone(), String::from(raw_layout))),
                                    offset: Some(kdl_error.span.offset()),
                                    len: Some(kdl_error.span.len()),
                                    help_message: None,
                                };
                                let report: Report = kdl_error.into();
                                format!("{:?}", report)
                            },
                            e => format!("{}", e)
                        };
                        stringified_error
                    })?;
                    if should_start_layout_commands_suspended {
                        layout.recursively_add_start_suspended_including_template(Some(true));
                    }
                    let mut tabs = layout.tabs();
                    if !tabs.is_empty() {
                        let swap_tiled_layouts = Some(layout.swap_tiled_layouts.clone());
                        let swap_floating_layouts = Some(layout.swap_floating_layouts.clone());
                        let mut new_tab_actions = vec![];
                        let mut has_focused_tab = tabs
                            .iter()
                            .any(|(_, layout, _)| layout.focus.unwrap_or(false));
                        for (tab_name, layout, floating_panes_layout) in tabs.drain(..) {
                            let name = tab_name.or_else(|| name.clone());
                            let should_change_focus_to_new_tab = !no_focus
                                && layout.focus.unwrap_or_else(|| {
                                    if !has_focused_tab {
                                        has_focused_tab = true;
                                        true
                                    } else {
                                        false
                                    }
                                });
                            new_tab_actions.push(Action::NewTab {
                                tiled_layout: Some(layout),
                                floating_layouts: floating_panes_layout,
                                swap_tiled_layouts: swap_tiled_layouts.clone(),
                                swap_floating_layouts: swap_floating_layouts.clone(),
                                tab_name: name,
                                should_change_focus_to_new_tab,
                                cwd: None, // the cwd is done through the layout
                                initial_panes: initial_panes.clone(),
                                first_pane_unblock_condition,
                            });
                        }
                        Ok(new_tab_actions)
                    } else {
                        let swap_tiled_layouts = Some(layout.swap_tiled_layouts.clone());
                        let swap_floating_layouts = Some(layout.swap_floating_layouts.clone());
                        let (layout, floating_panes_layout) = layout.new_tab();
                        let should_change_focus_to_new_tab = !no_focus;
                        Ok(vec![Action::NewTab {
                            tiled_layout: Some(layout),
                            floating_layouts: floating_panes_layout,
                            swap_tiled_layouts,
                            swap_floating_layouts,
                            tab_name: name,
                            should_change_focus_to_new_tab,
                            cwd: None, // the cwd is done through the layout
                            initial_panes,
                            first_pane_unblock_condition,
                        }])
                    }
                } else {
                    let should_change_focus_to_new_tab = !no_focus;
                    Ok(vec![Action::NewTab {
                        tiled_layout: None,
                        floating_layouts: vec![],
                        swap_tiled_layouts: None,
                        swap_floating_layouts: None,
                        tab_name: name,
                        should_change_focus_to_new_tab,
                        cwd,
                        initial_panes,
                        first_pane_unblock_condition,
                    }])
                }
            },
            CliAction::PreviousSwapLayout { tab_id } => match tab_id {
                Some(id) => Ok(vec![Action::PreviousSwapLayoutByTabId { id: id as u64 }]),
                None => Ok(vec![Action::PreviousSwapLayout]),
            },
            CliAction::NextSwapLayout { tab_id } => match tab_id {
                Some(id) => Ok(vec![Action::NextSwapLayoutByTabId { id: id as u64 }]),
                None => Ok(vec![Action::NextSwapLayout]),
            },
            CliAction::ApplyTiledSwapLayout { name, tab_id } => match tab_id {
                Some(id) => Ok(vec![Action::ApplyTiledSwapLayoutByTabId {
                    id: id as u64,
                    name,
                }]),
                None => Ok(vec![Action::ApplyTiledSwapLayout { name }]),
            },
            CliAction::ApplyFloatingSwapLayout { name, tab_id } => match tab_id {
                Some(id) => Ok(vec![Action::ApplyFloatingSwapLayoutByTabId {
                    id: id as u64,
                    name,
                }]),
                None => Ok(vec![Action::ApplyFloatingSwapLayout { name }]),
            },
            CliAction::OverrideLayout {
                layout,
                layout_string,
                layout_dir,
                retain_existing_terminal_panes,
                retain_existing_plugin_panes,
                apply_only_to_active_tab,
            } => {
                // Determine layout_dir: CLI arg > config > default
                let layout_dir = layout_dir
                    .or_else(|| config.and_then(|c| c.options.layout_dir))
                    .or_else(|| get_layout_dir(find_default_config_dir()));

                // Load layout from string, URL, or file path
                let layout_source_name;
                let (path_to_raw_layout, raw_layout, swap_layouts) = if let Some(raw) =
                    layout_string
                {
                    layout_source_name = "layout-string".to_owned();
                    (layout_source_name.clone(), raw, None)
                } else if let Some(layout_path) = &layout {
                    if let Some(layout_url) = layout_path.to_str().and_then(|l| {
                        if l.starts_with("http://") || l.starts_with("https://") {
                            Some(l)
                        } else {
                            None
                        }
                    }) {
                        layout_source_name = layout_url.to_owned();
                        (
                            layout_url.to_owned(),
                            Layout::stringified_from_url(layout_url)
                                .map_err(|e| format!("Failed to load layout from URL: {}", e))?,
                            None,
                        )
                    } else {
                        layout_source_name = layout_path
                            .as_path()
                            .as_os_str()
                            .to_string_lossy()
                            .to_string();
                        Layout::stringified_from_path_or_default(Some(layout_path), layout_dir)
                            .map_err(|e| format!("Failed to load layout: {}", e))?
                    }
                } else {
                    return Err("Either layout or layout-string must be provided".to_string());
                };

                // Parse KDL layout
                let layout = Layout::from_str(
                    &raw_layout,
                    path_to_raw_layout,
                    swap_layouts.as_ref().map(|(f, p)| (f.as_str(), p.as_str())),
                    None, // cwd
                )
                .map_err(|e| {
                    let stringified_error = match e {
                        ConfigError::KdlError(kdl_error) => {
                            let error = kdl_error
                                .add_src(layout_source_name.clone(), String::from(raw_layout));
                            let report: Report = error.into();
                            format!("{:?}", report)
                        },
                        ConfigError::KdlDeserializationError(kdl_error) => {
                            let error_message = kdl_error.to_string();
                            format!("Failed to deserialize KDL layout: {}", error_message)
                        },
                        e => format!("{}", e),
                    };
                    stringified_error
                })?;

                // Convert all tabs to Vec<TabLayoutInfo>
                let tabs: Vec<TabLayoutInfo> = layout
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(index, (tab_name, tiled, floating))| TabLayoutInfo {
                        tab_index: index,
                        tab_name: tab_name.clone(),
                        tiled_layout: tiled.clone(),
                        floating_layouts: floating.clone(),
                        swap_tiled_layouts: Some(layout.swap_tiled_layouts.clone()),
                        swap_floating_layouts: Some(layout.swap_floating_layouts.clone()),
                    })
                    .collect();

                // If no tabs, create default tab
                let tabs = if tabs.is_empty() {
                    let (tiled, floating) = layout.new_tab();
                    vec![TabLayoutInfo {
                        tab_index: 0,
                        tab_name: None,
                        tiled_layout: tiled,
                        floating_layouts: floating,
                        swap_tiled_layouts: Some(layout.swap_tiled_layouts),
                        swap_floating_layouts: Some(layout.swap_floating_layouts),
                    }]
                } else {
                    tabs
                };

                Ok(vec![Action::OverrideLayout {
                    tabs,
                    retain_existing_terminal_panes,
                    retain_existing_plugin_panes,
                    apply_only_to_active_tab,
                }])
            },
            CliAction::StartOrReloadPlugin { url, configuration } => {
                let current_dir = get_current_dir();
                let run_plugin_or_alias = RunPluginOrAlias::from_url(
                    &url,
                    &configuration.map(|c| c.inner().clone()),
                    None,
                    Some(current_dir),
                )?;
                Ok(vec![Action::StartOrReloadPlugin {
                    plugin: run_plugin_or_alias,
                }])
            },
            CliAction::LaunchOrFocusPlugin {
                url,
                floating,
                in_place,
                close_replaced_pane,
                move_to_focused_tab,
                configuration,
                skip_plugin_cache,
                tab_id,
            } => {
                let current_dir = get_current_dir();
                let run_plugin_or_alias = RunPluginOrAlias::from_url(
                    url.as_str(),
                    &configuration.map(|c| c.inner().clone()),
                    None,
                    Some(current_dir),
                )?;
                Ok(vec![Action::LaunchOrFocusPlugin {
                    plugin: run_plugin_or_alias,
                    should_float: floating,
                    move_to_focused_tab,
                    should_open_in_place: in_place,
                    close_replaced_pane,
                    skip_cache: skip_plugin_cache,
                    tab_id,
                }])
            },
            CliAction::LaunchPlugin {
                url,
                floating,
                in_place,
                close_replaced_pane,
                configuration,
                skip_plugin_cache,
                no_focus,
                tab_id,
            } => {
                let current_dir = get_current_dir();
                let run_plugin_or_alias = RunPluginOrAlias::from_url(
                    &url.as_str(),
                    &configuration.map(|c| c.inner().clone()),
                    None,
                    Some(current_dir.clone()),
                )?;
                Ok(vec![Action::LaunchPlugin {
                    plugin: run_plugin_or_alias,
                    should_float: floating,
                    should_open_in_place: in_place,
                    close_replaced_pane,
                    skip_cache: skip_plugin_cache,
                    cwd: Some(current_dir),
                    no_focus,
                    tab_id,
                }])
            },
            CliAction::RenameSession { name } => Ok(vec![Action::RenameSession { name }]),
            CliAction::Pipe {
                name,
                payload,
                args,
                plugin,
                plugin_configuration,
                force_launch_plugin,
                skip_plugin_cache,
                floating_plugin,
                in_place_plugin,
                plugin_cwd,
                plugin_title,
                popup,
                popup_no_focus,
                popup_capture_all_keys,
                popup_outside_click,
                // the client holds the pipe's deadline; it never becomes part of the action, so
                // `--timeout` costs the client/server contract nothing
                timeout: _,
            } => {
                let current_dir = get_current_dir();
                let cwd = plugin_cwd
                    .map(|cwd| current_dir.join(cwd))
                    .or_else(|| Some(current_dir));
                let skip_cache = skip_plugin_cache;
                let pipe_id = Uuid::new_v4().to_string();
                Ok(vec![Action::CliPipe {
                    pipe_id,
                    name,
                    payload,
                    args: args.map(|a| a.inner().clone()), // TODO: no clone somehow
                    plugin,
                    configuration: plugin_configuration.map(|a| a.inner().clone()), // TODO: no clone
                    // somehow
                    launch_new: force_launch_plugin,
                    floating: floating_plugin,
                    in_place: in_place_plugin,
                    cwd,
                    pane_title: plugin_title,
                    skip_cache,
                    popup,
                    popup_no_focus,
                    popup_capture_all_keys,
                    popup_outside_click,
                }])
            },
            CliAction::ListClients { json } => Ok(vec![Action::ListClients { output_json: json }]),
            CliAction::ListPanes {
                tab,
                command,
                state,
                geometry,
                all,
                json,
                report_withheld: _,
            } => Ok(vec![Action::ListPanes {
                show_tab: tab,
                show_command: command,
                show_state: state,
                show_geometry: geometry,
                show_all: all,
                output_json: json,
            }]),
            CliAction::ListTree { json } => Ok(vec![Action::ListTree { output_json: json }]),
            CliAction::ReopenPane {
                last: _,
                handle,
                list,
                json,
            } => Ok(vec![Action::ReopenPane {
                handle,
                list,
                output_json: json,
            }]),
            CliAction::ListTabs {
                state,
                dimensions,
                panes,
                layout,
                all,
                json,
            } => Ok(vec![Action::ListTabs {
                show_state: state,
                show_dimensions: dimensions,
                show_panes: panes,
                show_layout: layout,
                show_all: all,
                output_json: json,
            }]),
            CliAction::CurrentTabInfo { json } => {
                Ok(vec![Action::CurrentTabInfo { output_json: json }])
            },
            CliAction::MutePane { pane_id } => match pane_id {
                Some(pane_id_str) => Ok(vec![Action::MutePaneByPaneId {
                    pane_id: parse_cli_pane_id(&pane_id_str)?,
                }]),
                None => Ok(vec![Action::MutePane]),
            },
            CliAction::IgnorePaneOutput { pane_id } => match pane_id {
                Some(pane_id_str) => Ok(vec![Action::IgnorePaneOutputByPaneId {
                    pane_id: parse_cli_pane_id(&pane_id_str)?,
                }]),
                None => Ok(vec![Action::IgnorePaneOutput]),
            },
            CliAction::WatchPane { pane_id } => match pane_id {
                Some(pane_id_str) => Ok(vec![Action::WatchPaneByPaneId {
                    pane_id: parse_cli_pane_id(&pane_id_str)?,
                }]),
                None => Ok(vec![Action::WatchPane]),
            },
            CliAction::MuteTab { tab_id } => match tab_id {
                Some(id) => Ok(vec![Action::MuteTabByTabId { id }]),
                None => Ok(vec![Action::MuteTab]),
            },
            CliAction::MuteSession => Ok(vec![Action::MuteSession]),
            CliAction::ToggleSession => Ok(vec![Action::ToggleSession]),
            CliAction::GoToPreviousSession => Ok(vec![Action::GoToPreviousSession]),
            CliAction::GoToNextSession => Ok(vec![Action::GoToNextSession]),
            CliAction::GoToNextAttention => Ok(vec![Action::GoToNextAttention]),
            CliAction::ToggleTrayIcon => Ok(vec![Action::ToggleTrayIcon]),
            CliAction::MarkPaneSeen { pane_id } => Ok(vec![Action::MarkPaneSeen {
                session: None,
                pane_id: pane_id.as_deref().map(parse_cli_pane_id).transpose()?,
            }]),
            CliAction::MarkAllSeen { this_session } => Ok(vec![Action::MarkAllSeen {
                session: None,
                this_session,
            }]),
            CliAction::TogglePanePinned { pane_id } => match pane_id {
                Some(pane_id_str) => {
                    let pane_id = resolve_pane_target(&pane_id_str)?;
                    Ok(vec![Action::TogglePanePinnedByPaneId { pane_id }])
                },
                None => Ok(vec![Action::TogglePanePinned]),
            },
            CliAction::ToggleMirrorResize => Ok(vec![Action::ToggleMirrorResize]),
            CliAction::StackPanes { pane_ids } => {
                let mut malformed_ids = vec![];
                let pane_ids = pane_ids
                    .iter()
                    .filter_map(|stringified_pane_id| {
                        match resolve_pane_target(stringified_pane_id) {
                            Ok(pane_id) => Some(pane_id),
                            Err(_e) => {
                                malformed_ids.push(stringified_pane_id.to_owned());
                                None
                            },
                        }
                    })
                    .collect();
                if !malformed_ids.is_empty() {
                    Err(
                        format!(
                            "These do not name panes: {}. Expected terminal_1, plugin_1, a bare number, a handle like sunny-otter, or a pane uuid",
                            malformed_ids.join(", ")
                        )
                    )
                } else {
                    Ok(vec![Action::StackPanes { pane_ids }])
                }
            },
            CliAction::ChangeFloatingPaneCoordinates {
                pane_id,
                x,
                y,
                width,
                height,
                pinned,
                borderless,
                border_style,
            } => {
                let border_style =
                    BorderStyleOverride::from_optional_cli_string(border_style.as_deref())?;
                let Some(coordinates) = FloatingPaneCoordinates::merge_border_style(
                    FloatingPaneCoordinates::new(x, y, width, height, pinned, borderless),
                    border_style,
                ) else {
                    return Err(format!("Failed to parse floating pane coordinates"));
                };
                let parsed_pane_id = resolve_pane_target(&pane_id);
                match parsed_pane_id {
                    Ok(parsed_pane_id) => Ok(vec![Action::ChangeFloatingPaneCoordinates {
                        pane_id: parsed_pane_id,
                        coordinates,
                    }]),
                    Err(e) => Err(e),
                }
            },
            CliAction::SetPaneBorderStyle {
                pane_id,
                border_style,
            } => {
                let border_style =
                    BorderStyleOverride::from_optional_cli_string(border_style.as_deref())?
                        .unwrap_or_default();
                let pane_id = resolve_pane_target(&pane_id)?;
                Ok(vec![Action::SetPaneBorderStyle {
                    pane_id,
                    border_style,
                }])
            },
            // `wait` is answered by the client, which holds the caller for as long as the wait
            // lasts. It is intercepted before this, and reaching here means that interception was
            // removed and the command would otherwise go quiet
            CliAction::Wait { .. } => {
                Err("`wait` is run by the client, not sent as an action".into())
            },
            // `list-agents` is a projection of `list-panes` rather than a question of its own. The
            // client asks `list-panes --json` and filters what comes back, which is what keeps a
            // whole verb off the client/server contract. Intercepted before this, like `wait`
            CliAction::Whoami { .. } => {
                Err("`whoami` is run by the client, not sent as an action".into())
            },
            CliAction::ListAgents { .. } => {
                Err("`list-agents` is run by the client, not sent as an action".into())
            },
            // `watch` is a stream on its own connection, opened by the client with
            // `SubscribeToSessionEvents` rather than an action
            CliAction::Watch { .. } => {
                Err("`watch` is run by the client, not sent as an action".into())
            },
            // `last-reply` reads a file on this machine, found from the `list-panes` answer. The
            // session has nothing to add, so it is the client's, like `list-agents`
            CliAction::LastReply { .. } => {
                Err("`last-reply` is run by the client, not sent as an action".into())
            },
            // `resume-line` reads the pane's row of the `list-panes` answer
            CliAction::ResumeLine { .. } => {
                Err("`resume-line` is run by the client, not sent as an action".into())
            },
            // `agent-restart` is a sequence of pastes and waits, each an action of its own
            CliAction::AgentRestart { .. } => {
                Err("`agent-restart` is run by the client, not sent as an action".into())
            },
            // `send-message` resolves its target from the agent list first, and `message-status`
            // waits on a record: both are the client's, which then sends the actions below
            CliAction::SendMessage { .. } => {
                Err("`send-message` is run by the client, not sent as an action".into())
            },
            CliAction::FindAgent { .. } => {
                Err("`find-agent` is run by the client, not sent as an action".into())
            },
            CliAction::MessageStatus { .. } => {
                Err("`message-status` is run by the client, not sent as an action".into())
            },
            CliAction::MessageShow { .. } => {
                Err("`message-show` is run by the client, not sent as an action".into())
            },
            CliAction::MessageCancel { .. } => {
                Err("`message-cancel` is run by the client, not sent as an action".into())
            },
            CliAction::TogglePaneBorderless { pane_id } => {
                let parsed_pane_id = resolve_pane_target(&pane_id);
                match parsed_pane_id {
                    Ok(parsed_pane_id) => Ok(vec![Action::TogglePaneBorderless {
                        pane_id: parsed_pane_id,
                    }]),
                    Err(e) => Err(e),
                }
            },
            CliAction::SetPaneBorderless {
                pane_id,
                borderless,
            } => {
                let parsed_pane_id = resolve_pane_target(&pane_id);
                match parsed_pane_id {
                    Ok(parsed_pane_id) => Ok(vec![Action::SetPaneBorderless {
                        pane_id: parsed_pane_id,
                        borderless,
                    }]),
                    Err(e) => Err(e),
                }
            },
            CliAction::SetPaneColor {
                pane_id,
                fg,
                bg,
                reset,
            } => {
                let pane_id_str = match pane_id {
                    Some(id) => id,
                    None => std::env::var("ZELLIJ_PANE_ID").map_err(|_| {
                        "No --pane-id provided and ZELLIJ_PANE_ID is not set".to_string()
                    })?,
                };
                let parsed_pane_id = resolve_pane_target(&pane_id_str);
                match parsed_pane_id {
                    Ok(parsed_pane_id) => {
                        let (fg, bg) = if reset { (None, None) } else { (fg, bg) };
                        Ok(vec![Action::SetPaneColor {
                            pane_id: parsed_pane_id,
                            fg,
                            bg,
                        }])
                    },
                    Err(e) => Err(e),
                }
            },
            CliAction::SetResurrectCommand {
                pane_id,
                cwd,
                clear,
                mut command,
            } => {
                let pane_id_str = match pane_id {
                    Some(id) => id,
                    None => std::env::var("ZELLIJ_PANE_ID").map_err(|_| {
                        "No --pane-id provided and ZELLIJ_PANE_ID is not set".to_string()
                    })?,
                };
                let parsed_pane_id = PaneId::from_str(&pane_id_str).map_err(|_| {
                    format!(
                        "Malformed pane id: {}, expecting either a bare integer (eg. 1) or a terminal pane id (eg. terminal_1)",
                        pane_id_str
                    )
                })?;
                if matches!(parsed_pane_id, PaneId::Plugin(_)) {
                    return Err(format!(
                        "Pane {} is a plugin pane, a resurrect command can only be set for terminal panes",
                        pane_id_str
                    ));
                }
                let resurrect = if clear {
                    None
                } else {
                    if command.is_empty() {
                        return Err("A command is required unless --clear is given".to_string());
                    }
                    let cwd = cwd.map(|cwd| get_current_dir().join(cwd));
                    let program = PathBuf::from(command.remove(0));
                    Some(ResurrectCommand {
                        command: program,
                        args: command,
                        cwd,
                    })
                };
                Ok(vec![Action::SetResurrectCommand {
                    pane_id: parsed_pane_id,
                    resurrect,
                }])
            },
            CliAction::Detach => Ok(vec![Action::Detach]),
            CliAction::SetDarkTheme => Ok(vec![Action::SetDarkTheme]),
            CliAction::SetLightTheme => Ok(vec![Action::SetLightTheme]),
            CliAction::ToggleTheme => Ok(vec![Action::ToggleTheme]),
            CliAction::DismissInfoPopups => Ok(vec![Action::DismissInfoPopups]),
            CliAction::OpenContextMenu => Ok(vec![Action::OpenContextMenu]),
            CliAction::SwitchSession {
                name,
                tab_position,
                pane_id,
                layout,
                layout_string,
                layout_dir,
                cwd,
                close_current,
            } => {
                // deliberately not `resolve_pane_target`: that resolver answers against the session
                // this process is in, and this pane lives in `name`. See
                // [`cli::cross_session_pane_target_needs_an_id`], which refuses the forms that
                // would need the other session's registry before the call gets this far.
                let pane_id = match pane_id {
                    Some(stringified_pane_id) => match pane_ids_only(&stringified_pane_id) {
                        Ok(PaneId::Terminal(id)) => Some((id, false)),
                        Ok(PaneId::Plugin(id)) => Some((id, true)),
                        Err(e) => return Err(e),
                    },
                    None => None,
                };

                let cwd = cwd.map(|cwd| {
                    let current_dir = get_current_dir();
                    current_dir.join(cwd)
                });

                let layout_dir = layout_dir.map(|layout_dir| {
                    let current_dir = get_current_dir();
                    current_dir.join(layout_dir)
                });

                let layout_info = if let Some(layout_string) = layout_string {
                    // validate the layout string before sending it to the target session
                    let layout_source_name = "layout-string".to_owned();
                    let raw_layout_for_error = layout_string.clone();
                    Layout::from_str(&layout_string, layout_source_name.clone(), None, None)
                        .map_err(|e| {
                            match e {
                                ConfigError::KdlError(kdl_error) => {
                                    let error = kdl_error.add_src(layout_source_name, raw_layout_for_error);
                                    let report: Report = error.into();
                                    format!("{:?}", report)
                                },
                                ConfigError::KdlDeserializationError(kdl_error) => {
                                    let error_message = match kdl_error.kind {
                                        kdl::KdlErrorKind::Context("valid node terminator") => {
                                            format!("Failed to deserialize KDL node. \nPossible reasons:\n{}\n{}\n{}\n{}",
                                            "- Missing `;` after a node name, eg. {{ node; another_node; }}",
                                            "- Missing quotations (\") around an argument node eg. {{ first_node \"argument_node\"; }}",
                                            "- Missing an equal sign (=) between node arguments on a title line. eg. argument=\"value\"",
                                            "- Found an extraneous equal sign (=) between node child arguments and their values. eg. {{ argument=\"value\" }}")
                                        },
                                        _ => String::from(kdl_error.help.unwrap_or("Kdl Deserialization Error")),
                                    };
                                    let kdl_error = KdlError {
                                        error_message,
                                        src: Some(NamedSource::new(layout_source_name, raw_layout_for_error)),
                                        offset: Some(kdl_error.span.offset()),
                                        len: Some(kdl_error.span.len()),
                                        help_message: None,
                                    };
                                    let report: Report = kdl_error.into();
                                    format!("{:?}", report)
                                },
                                e => format!("{}", e),
                            }
                        })?;
                    Some(LayoutInfo::Stringified(layout_string))
                } else if let Some(layout_path) = layout {
                    let layout_dir = layout_dir
                        .or_else(|| config.and_then(|c| c.options.layout_dir.clone()))
                        .or_else(|| get_layout_dir(find_default_config_dir()));
                    // validate the layout file before sending it to the target session
                    let layout_source_name = layout_path.display().to_string();
                    Layout::from_path_or_default_without_config(
                        Some(&layout_path),
                        layout_dir.clone(),
                    )
                    .map_err(|e| {
                        match e {
                            ConfigError::KdlError(kdl_error) => {
                                let report: Report = kdl_error.into();
                                format!("{:?}", report)
                            },
                            ConfigError::KdlDeserializationError(kdl_error) => {
                                let error_message = match kdl_error.kind {
                                    kdl::KdlErrorKind::Context("valid node terminator") => {
                                        format!("Failed to deserialize KDL node. \nPossible reasons:\n{}\n{}\n{}\n{}",
                                        "- Missing `;` after a node name, eg. {{ node; another_node; }}",
                                        "- Missing quotations (\") around an argument node eg. {{ first_node \"argument_node\"; }}",
                                        "- Missing an equal sign (=) between node arguments on a title line. eg. argument=\"value\"",
                                        "- Found an extraneous equal sign (=) between node child arguments and their values. eg. {{ argument=\"value\" }}")
                                    },
                                    _ => String::from(kdl_error.help.unwrap_or("Kdl Deserialization Error")),
                                };
                                let kdl_error = KdlError {
                                    error_message,
                                    src: Some(NamedSource::new(layout_source_name, String::new())),
                                    offset: Some(kdl_error.span.offset()),
                                    len: Some(kdl_error.span.len()),
                                    help_message: None,
                                };
                                let report: Report = kdl_error.into();
                                format!("{:?}", report)
                            },
                            e => format!("{}", e),
                        }
                    })?;
                    LayoutInfo::from_config(&layout_dir, &Some(layout_path))
                } else {
                    None
                };

                Ok(vec![Action::SwitchSession {
                    name: name.clone(),
                    tab_position: tab_position.clone(),
                    pane_id,
                    layout: layout_info,
                    cwd,
                    close_current,
                }])
            },
        }
    }
    pub fn populate_originating_plugin(&mut self, originating_plugin: OriginatingPlugin) {
        match self {
            Action::NewBlockingPane { command, .. }
            | Action::NewFloatingPane { command, .. }
            | Action::NewTiledPane { command, .. }
            | Action::NewInPlacePane { command, .. }
            | Action::NewStackedPane { command, .. } => {
                command
                    .as_mut()
                    .map(|c| c.populate_originating_plugin(originating_plugin));
            },
            Action::Run { command, .. } | Action::RunInBackground { command } => {
                command.populate_originating_plugin(originating_plugin);
            },
            Action::EditFile { payload, .. } => {
                payload.originating_plugin = Some(originating_plugin);
            },
            Action::NewTab { initial_panes, .. } => {
                if let Some(initial_panes) = initial_panes.as_mut() {
                    for pane in initial_panes.iter_mut() {
                        match pane {
                            CommandOrPlugin::Command(run_command) => {
                                run_command.populate_originating_plugin(originating_plugin.clone());
                            },
                            _ => {},
                        }
                    }
                }
            },
            _ => {},
        }
    }
    pub fn launches_plugin(&self, plugin_url: &str) -> bool {
        match self {
            Action::LaunchPlugin { plugin, .. } => &plugin.location_string() == plugin_url,
            Action::LaunchOrFocusPlugin { plugin, .. } => &plugin.location_string() == plugin_url,
            _ => false,
        }
    }
    pub fn is_mouse_action(&self) -> bool {
        if let Action::MouseEvent { .. } = self {
            return true;
        }
        false
    }
}

fn suggest_key_fix(key_str: &str) -> String {
    if key_str.contains('-') {
        return "  Hint: Use spaces instead of hyphens (e.g., \"Ctrl a\" not \"Ctrl-a\")"
            .to_string();
    }

    if key_str.trim().is_empty() {
        return "  Hint: Key string cannot be empty".to_string();
    }

    let parts: Vec<&str> = key_str.split_whitespace().collect();
    if parts.len() > 1 {
        for part in &parts[..parts.len() - 1] {
            let lower = part.to_ascii_lowercase();
            if lower.starts_with("ctr") && lower != "ctrl" {
                return format!("  Hint: Did you mean \"Ctrl\" instead of \"{}\"?", part);
            }
            if !matches!(lower.as_str(), "ctrl" | "alt" | "shift" | "super") {
                return "  Hint: Valid modifiers are: Ctrl, Alt, Shift, Super".to_string();
            }
        }
    }

    "  Hint: Use format like \"Ctrl a\", \"Alt Shift F1\", or \"Enter\"".to_string()
}

impl From<OnForceClose> for Action {
    fn from(ofc: OnForceClose) -> Action {
        match ofc {
            OnForceClose::Quit => Action::SkipConfirm {
                action: Box::new(Action::Quit),
            },
            OnForceClose::Detach => Action::Detach,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::BareKey;
    use crate::data::KeyModifier;
    use std::path::PathBuf;

    #[test]
    fn by_id_actions_map_to_their_focused_pane_or_tab_actions() {
        let pane_id = PaneId::Terminal(3);
        let pairs = vec![
            (
                Action::ToggleFocusFullscreenByPaneId { pane_id },
                Action::ToggleFocusFullscreen,
            ),
            (
                Action::TogglePaneEmbedOrFloatingByPaneId { pane_id },
                Action::TogglePaneEmbedOrFloating,
            ),
            (Action::CloseFocusByPaneId { pane_id }, Action::CloseFocus),
            (
                Action::TogglePanePinnedByPaneId { pane_id },
                Action::TogglePanePinned,
            ),
            (
                Action::TogglePaneInGroupByPaneId { pane_id },
                Action::TogglePaneInGroup,
            ),
            (
                Action::ScrollUpByPaneId {
                    pane_id: PaneId::Terminal(1),
                },
                Action::ScrollUp,
            ),
            (
                Action::ResizeByPaneId {
                    pane_id: PaneId::Terminal(1),
                    resize: Resize::Increase,
                    direction: Some(Direction::Left),
                },
                Action::Resize {
                    resize: Resize::Increase,
                    direction: Some(Direction::Left),
                },
            ),
            (Action::CloseTabById { id: 2 }, Action::CloseTab),
            (
                Action::MoveTabByTabId {
                    id: 2,
                    direction: Direction::Right,
                },
                Action::MoveTab {
                    direction: Direction::Right,
                },
            ),
            (
                Action::NextSwapLayoutByTabId { id: 1 },
                Action::NextSwapLayout,
            ),
        ];
        for (by_id, focused) in pairs {
            assert_eq!(by_id.keybinding_equivalent(), vec![focused], "{:?}", by_id);
        }
    }

    #[test]
    fn rename_actions_map_to_their_key_sequences() {
        assert_eq!(
            Action::StartRenamePaneByPaneId {
                pane_id: PaneId::Terminal(1)
            }
            .keybinding_equivalent(),
            vec![
                Action::SwitchToMode {
                    input_mode: InputMode::RenamePane
                },
                Action::PaneNameInput { input: vec![0] },
            ]
        );
        assert_eq!(
            Action::StartRenameTabByTabId { id: 1 }.keybinding_equivalent(),
            vec![
                Action::SwitchToMode {
                    input_mode: InputMode::RenameTab
                },
                Action::TabNameInput { input: vec![0] },
            ]
        );
    }

    #[test]
    fn other_actions_map_to_themselves() {
        assert_eq!(Action::Detach.keybinding_equivalent(), vec![Action::Detach]);
    }

    #[test]
    fn shortcut_matching_compares_plugins_by_location_and_new_pane_without_direction() {
        let launch = |name: &str, should_float: bool| Action::LaunchOrFocusPlugin {
            plugin: RunPluginOrAlias::Alias(PluginAlias::new(name, &None, None)),
            should_float,
            move_to_focused_tab: false,
            should_open_in_place: false,
            close_replaced_pane: false,
            skip_cache: false,
            tab_id: None,
        };
        assert!(launch("configuration", true)
            .matches_binding_for_shortcut(&launch("configuration", false)));
        assert!(!launch("configuration", true)
            .matches_binding_for_shortcut(&launch("session-manager", true)));
        let new_pane = |direction| Action::NewPane {
            direction,
            pane_name: None,
            start_suppressed: false,
        };
        assert!(new_pane(None).matches_binding_for_shortcut(&new_pane(Some(Direction::Down))));
        assert!(!new_pane(Some(Direction::Up))
            .matches_binding_for_shortcut(&new_pane(Some(Direction::Down))));
    }

    #[test]
    fn test_send_keys_single_key() {
        let cli_action = CliAction::SendKeys {
            keys: vec!["Enter".to_string()],
            pane_id: None,
            focused: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::Write {
                key_with_modifier,
                bytes,
                is_kitty_keyboard_protocol,
            } => {
                assert!(key_with_modifier.is_some());
                let key = key_with_modifier.as_ref().unwrap();
                assert_eq!(key.bare_key, BareKey::Enter);
                assert!(key.key_modifiers.is_empty());
                assert!(!bytes.is_empty());
                assert_eq!(*is_kitty_keyboard_protocol, true);
            },
            _ => panic!("Expected Write action"),
        }
    }

    #[test]
    fn test_send_keys_with_modifier() {
        let cli_action = CliAction::SendKeys {
            keys: vec!["Ctrl a".to_string()],
            pane_id: None,
            focused: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::Write {
                key_with_modifier,
                is_kitty_keyboard_protocol,
                ..
            } => {
                assert!(key_with_modifier.is_some());
                let key = key_with_modifier.as_ref().unwrap();
                assert_eq!(key.bare_key, BareKey::Char('a'));
                assert!(key.key_modifiers.contains(&KeyModifier::Ctrl));
                assert_eq!(*is_kitty_keyboard_protocol, true);
            },
            _ => panic!("Expected Write action"),
        }
    }

    #[test]
    fn test_send_keys_multiple_keys() {
        let cli_action = CliAction::SendKeys {
            keys: vec!["Ctrl a".to_string(), "F1".to_string(), "Enter".to_string()],
            pane_id: None,
            focused: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 3);
        for action in &actions {
            match action {
                Action::Write {
                    is_kitty_keyboard_protocol,
                    ..
                } => {
                    assert_eq!(*is_kitty_keyboard_protocol, true);
                },
                _ => panic!("Expected Write action"),
            }
        }
    }

    #[test]
    fn test_send_keys_error_hyphen_syntax() {
        let cli_action = CliAction::SendKeys {
            keys: vec!["Ctrl-a".to_string()],
            pane_id: None,
            focused: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("Use spaces instead of hyphens"));
    }

    #[test]
    fn test_send_keys_error_typo() {
        let cli_action = CliAction::SendKeys {
            keys: vec!["Ctrll a".to_string()],
            pane_id: None,
            focused: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("Ctrl") || err.contains("modifier"));
    }

    #[test]
    fn test_send_keys_with_pane_id() {
        let cli_action = CliAction::SendKeys {
            keys: vec!["a".to_string()],
            pane_id: Some("terminal_1".to_string()),
            focused: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::WriteToPaneId { pane_id, bytes } => {
                assert!(matches!(pane_id, PaneId::Terminal(1)));
                assert!(!bytes.is_empty());
            },
            _ => panic!("Expected WriteToPaneId action"),
        }
    }

    #[test]
    fn test_send_keys_error_invalid_pane_id() {
        let cli_action = CliAction::SendKeys {
            keys: vec!["a".to_string()],
            pane_id: Some("invalid_id".to_string()),
            focused: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("does not name a pane"), "got: {}", err);
    }

    // =============================================
    // Category 1: Pane-targeting tests
    // =============================================

    // 1. ScrollUp
    #[test]
    fn test_scroll_up_with_pane_id() {
        let cli_action = CliAction::ScrollUp {
            pane_id: Some("terminal_5".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ScrollUpByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(5)));
            },
            _ => panic!("Expected ScrollUpByPaneId action"),
        }
    }

    #[test]
    fn test_scroll_up_without_pane_id() {
        let cli_action = CliAction::ScrollUp { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ScrollUp));
    }

    // 2. ScrollDown
    #[test]
    fn test_scroll_down_with_pane_id() {
        let cli_action = CliAction::ScrollDown {
            pane_id: Some("terminal_2".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ScrollDownByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(2)));
            },
            _ => panic!("Expected ScrollDownByPaneId action"),
        }
    }

    #[test]
    fn test_scroll_down_without_pane_id() {
        let cli_action = CliAction::ScrollDown { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ScrollDown));
    }

    // 3. ScrollToTop
    #[test]
    fn test_scroll_to_top_with_pane_id() {
        let cli_action = CliAction::ScrollToTop {
            pane_id: Some("terminal_1".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ScrollToTopByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(1)));
            },
            _ => panic!("Expected ScrollToTopByPaneId action"),
        }
    }

    #[test]
    fn test_scroll_to_top_without_pane_id() {
        let cli_action = CliAction::ScrollToTop { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ScrollToTop));
    }

    // 4. ScrollToBottom
    #[test]
    fn test_scroll_to_bottom_with_pane_id() {
        let cli_action = CliAction::ScrollToBottom {
            pane_id: Some("terminal_4".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ScrollToBottomByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(4)));
            },
            _ => panic!("Expected ScrollToBottomByPaneId action"),
        }
    }

    #[test]
    fn test_scroll_to_bottom_without_pane_id() {
        let cli_action = CliAction::ScrollToBottom { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ScrollToBottom));
    }

    // 5. PageScrollUp
    #[test]
    fn test_page_scroll_up_with_pane_id() {
        let cli_action = CliAction::PageScrollUp {
            pane_id: Some("terminal_6".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::PageScrollUpByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(6)));
            },
            _ => panic!("Expected PageScrollUpByPaneId action"),
        }
    }

    #[test]
    fn test_page_scroll_up_without_pane_id() {
        let cli_action = CliAction::PageScrollUp { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::PageScrollUp));
    }

    // 6. PageScrollDown
    #[test]
    fn test_page_scroll_down_with_pane_id() {
        let cli_action = CliAction::PageScrollDown {
            pane_id: Some("terminal_8".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::PageScrollDownByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(8)));
            },
            _ => panic!("Expected PageScrollDownByPaneId action"),
        }
    }

    #[test]
    fn test_page_scroll_down_without_pane_id() {
        let cli_action = CliAction::PageScrollDown { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::PageScrollDown));
    }

    // 7. HalfPageScrollUp
    #[test]
    fn test_half_page_scroll_up_with_pane_id() {
        let cli_action = CliAction::HalfPageScrollUp {
            pane_id: Some("terminal_10".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::HalfPageScrollUpByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(10)));
            },
            _ => panic!("Expected HalfPageScrollUpByPaneId action"),
        }
    }

    #[test]
    fn test_half_page_scroll_up_without_pane_id() {
        let cli_action = CliAction::HalfPageScrollUp { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::HalfPageScrollUp));
    }

    // 8. HalfPageScrollDown
    #[test]
    fn test_half_page_scroll_down_with_pane_id() {
        let cli_action = CliAction::HalfPageScrollDown {
            pane_id: Some("terminal_12".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::HalfPageScrollDownByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(12)));
            },
            _ => panic!("Expected HalfPageScrollDownByPaneId action"),
        }
    }

    #[test]
    fn test_half_page_scroll_down_without_pane_id() {
        let cli_action = CliAction::HalfPageScrollDown { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::HalfPageScrollDown));
    }

    // 9. Resize
    #[test]
    fn test_resize_with_pane_id() {
        let cli_action = CliAction::Resize {
            resize: Resize::Increase,
            direction: Some(Direction::Left),
            pane_id: Some("terminal_3".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ResizeByPaneId {
                pane_id,
                resize,
                direction,
            } => {
                assert!(matches!(pane_id, PaneId::Terminal(3)));
                assert!(matches!(resize, Resize::Increase));
                assert!(matches!(direction, Some(Direction::Left)));
            },
            _ => panic!("Expected ResizeByPaneId action"),
        }
    }

    #[test]
    fn test_resize_without_pane_id() {
        let cli_action = CliAction::Resize {
            resize: Resize::Increase,
            direction: Some(Direction::Left),
            pane_id: None,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::Resize { resize, direction } => {
                assert!(matches!(resize, Resize::Increase));
                assert!(matches!(direction, Some(Direction::Left)));
            },
            _ => panic!("Expected Resize action"),
        }
    }

    // 10. MovePane
    #[test]
    fn test_move_pane_with_pane_id() {
        let cli_action = CliAction::MovePane {
            direction: Some(Direction::Right),
            pane_id: Some("terminal_9".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::MovePaneByPaneId { pane_id, direction } => {
                assert!(matches!(pane_id, PaneId::Terminal(9)));
                assert!(matches!(direction, Some(Direction::Right)));
            },
            _ => panic!("Expected MovePaneByPaneId action"),
        }
    }

    #[test]
    fn test_move_pane_without_pane_id() {
        let cli_action = CliAction::MovePane {
            direction: Some(Direction::Right),
            pane_id: None,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::MovePane { direction } => {
                assert!(matches!(direction, Some(Direction::Right)));
            },
            _ => panic!("Expected MovePane action"),
        }
    }

    // 11. MovePaneBackwards
    #[test]
    fn test_move_pane_backwards_with_pane_id() {
        let cli_action = CliAction::MovePaneBackwards {
            pane_id: Some("terminal_11".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::MovePaneBackwardsByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(11)));
            },
            _ => panic!("Expected MovePaneBackwardsByPaneId action"),
        }
    }

    #[test]
    fn test_move_pane_backwards_without_pane_id() {
        let cli_action = CliAction::MovePaneBackwards { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::MovePaneBackwards));
    }

    // 12. Clear
    #[test]
    fn test_clear_with_pane_id() {
        let cli_action = CliAction::Clear {
            pane_id: Some("terminal_14".to_string()),
            focused: false,
            yes: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ClearScreenByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(14)));
            },
            _ => panic!("Expected ClearScreenByPaneId action"),
        }
    }

    #[test]
    fn test_clear_without_pane_id() {
        let cli_action = CliAction::Clear {
            pane_id: None,
            focused: false,
            yes: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ClearScreen));
    }

    // 13. EditScrollback
    #[test]
    fn test_edit_scrollback_with_pane_id() {
        let cli_action = CliAction::EditScrollback {
            pane_id: Some("terminal_15".to_string()),
            ansi: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::EditScrollbackByPaneId { pane_id, ansi } => {
                assert!(matches!(pane_id, PaneId::Terminal(15)));
                assert!(!ansi);
            },
            _ => panic!("Expected EditScrollbackByPaneId action"),
        }
    }

    #[test]
    fn test_edit_scrollback_without_pane_id() {
        let cli_action = CliAction::EditScrollback {
            pane_id: None,
            ansi: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::EditScrollback { ansi: false }));
    }

    // 14. ToggleFullscreen
    #[test]
    fn test_toggle_fullscreen_with_pane_id() {
        let cli_action = CliAction::ToggleFullscreen {
            pane_id: Some("terminal_16".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ToggleFocusFullscreenByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(16)));
            },
            _ => panic!("Expected ToggleFocusFullscreenByPaneId action"),
        }
    }

    #[test]
    fn test_toggle_fullscreen_without_pane_id() {
        let cli_action = CliAction::ToggleFullscreen { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ToggleFocusFullscreen));
    }

    #[test]
    fn test_toggle_no_ui_fullscreen_with_pane_id() {
        let cli_action = CliAction::ToggleNoUiFullscreen {
            pane_id: Some("terminal_16".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ToggleFocusNoUiFullscreenByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(16)));
            },
            _ => panic!("Expected ToggleFocusNoUiFullscreenByPaneId action"),
        }
    }

    #[test]
    fn test_toggle_no_ui_fullscreen_without_pane_id() {
        let cli_action = CliAction::ToggleNoUiFullscreen { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ToggleFocusNoUiFullscreen));
    }

    // 15. TogglePaneEmbedOrFloating
    #[test]
    fn test_toggle_pane_embed_or_floating_with_pane_id() {
        let cli_action = CliAction::TogglePaneEmbedOrFloating {
            pane_id: Some("terminal_17".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::TogglePaneEmbedOrFloatingByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(17)));
            },
            _ => panic!("Expected TogglePaneEmbedOrFloatingByPaneId action"),
        }
    }

    #[test]
    fn test_toggle_pane_embed_or_floating_without_pane_id() {
        let cli_action = CliAction::TogglePaneEmbedOrFloating { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::TogglePaneEmbedOrFloating));
    }

    // 16. ClosePane
    #[test]
    fn test_close_pane_with_pane_id() {
        let cli_action = CliAction::ClosePane {
            pane_id: Some("terminal_18".to_string()),
            focused: false,
            yes: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::CloseFocusByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(18)));
            },
            _ => panic!("Expected CloseFocusByPaneId action"),
        }
    }

    #[test]
    fn test_close_pane_without_pane_id() {
        let cli_action = CliAction::ClosePane {
            pane_id: None,
            focused: false,
            yes: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::CloseFocus));
    }

    // 17. RenamePane
    #[test]
    fn test_rename_pane_with_pane_id() {
        let cli_action = CliAction::RenamePane {
            name: "my-pane".to_string(),
            pane_id: Some("terminal_19".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::RenamePaneByPaneId { pane_id, name } => {
                assert!(matches!(pane_id, Some(PaneId::Terminal(19))));
                assert_eq!(name, &"my-pane".as_bytes().to_vec());
            },
            _ => panic!("Expected RenamePaneByPaneId action"),
        }
    }

    #[test]
    fn test_rename_pane_without_pane_id() {
        let cli_action = CliAction::RenamePane {
            name: "my-pane".to_string(),
            pane_id: None,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::RenamePaneByPaneId { pane_id, name } => {
                assert!(pane_id.is_none());
                assert_eq!(name, &"my-pane".as_bytes().to_vec());
            },
            _ => panic!("Expected RenamePaneByPaneId action"),
        }
    }

    // 18. UndoRenamePane
    #[test]
    fn test_undo_rename_pane_with_pane_id() {
        let cli_action = CliAction::UndoRenamePane {
            pane_id: Some("terminal_20".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::UndoRenamePaneByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(20)));
            },
            _ => panic!("Expected UndoRenamePaneByPaneId action"),
        }
    }

    #[test]
    fn test_undo_rename_pane_without_pane_id() {
        let cli_action = CliAction::UndoRenamePane { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::UndoRenamePane));
    }

    // 19. TogglePanePinned
    #[test]
    fn test_toggle_pane_pinned_with_pane_id() {
        let cli_action = CliAction::TogglePanePinned {
            pane_id: Some("terminal_21".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::TogglePanePinnedByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(21)));
            },
            _ => panic!("Expected TogglePanePinnedByPaneId action"),
        }
    }

    #[test]
    fn test_toggle_pane_pinned_without_pane_id() {
        let cli_action = CliAction::TogglePanePinned { pane_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::TogglePanePinned));
    }

    #[test]
    fn test_toggle_mirror_resize() {
        let cli_action = CliAction::ToggleMirrorResize;
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ToggleMirrorResize));
    }

    // Extra pane tests
    #[test]
    fn test_scroll_up_with_plugin_pane_id() {
        let cli_action = CliAction::ScrollUp {
            pane_id: Some("plugin_3".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ScrollUpByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Plugin(3)));
            },
            _ => panic!("Expected ScrollUpByPaneId action with plugin pane id"),
        }
    }

    #[test]
    fn test_scroll_up_with_bare_integer_pane_id() {
        let cli_action = CliAction::ScrollUp {
            pane_id: Some("7".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ScrollUpByPaneId { pane_id } => {
                assert!(matches!(pane_id, PaneId::Terminal(7)));
            },
            _ => panic!("Expected ScrollUpByPaneId action with bare integer pane id"),
        }
    }

    #[test]
    fn test_scroll_up_with_invalid_pane_id() {
        let cli_action = CliAction::ScrollUp {
            pane_id: Some("invalid_id".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("does not name a pane"), "got: {}", err);
    }

    // =============================================
    // Category 1: Tab-targeting tests
    // =============================================

    // 20. CloseTab
    #[test]
    fn test_close_tab_with_tab_id() {
        let cli_action = CliAction::CloseTab {
            tab_id: Some(5),
            focused: false,
            yes: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::CloseTabById { id } => {
                assert_eq!(*id, 5u64);
            },
            _ => panic!("Expected CloseTabById action"),
        }
    }

    #[test]
    fn test_close_tab_without_tab_id() {
        let cli_action = CliAction::CloseTab {
            tab_id: None,
            focused: false,
            yes: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::CloseTab));
    }

    #[test]
    fn test_set_dark_theme_cli_to_action() {
        let result = Action::actions_from_cli(
            CliAction::SetDarkTheme,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        let actions = result.expect("SetDarkTheme conversion should succeed");
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::SetDarkTheme));
    }

    #[test]
    fn test_set_light_theme_cli_to_action() {
        let result = Action::actions_from_cli(
            CliAction::SetLightTheme,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        let actions = result.expect("SetLightTheme conversion should succeed");
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::SetLightTheme));
    }

    #[test]
    fn test_toggle_theme_cli_to_action() {
        let result = Action::actions_from_cli(
            CliAction::ToggleTheme,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        let actions = result.expect("ToggleTheme conversion should succeed");
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ToggleTheme));
    }

    #[test]
    fn test_dismiss_info_popups_cli_to_action() {
        let actions = Action::actions_from_cli(
            CliAction::DismissInfoPopups,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        )
        .unwrap();
        assert_eq!(actions, vec![Action::DismissInfoPopups]);
    }

    #[test]
    fn test_open_context_menu_cli_to_action() {
        let actions = Action::actions_from_cli(
            CliAction::OpenContextMenu,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        )
        .unwrap();
        assert_eq!(actions, vec![Action::OpenContextMenu]);
    }

    // 21. RenameTab
    #[test]
    fn test_rename_tab_with_tab_id() {
        let cli_action = CliAction::RenameTab {
            name: "my-tab".to_string(),
            tab_id: Some(3),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::RenameTabById { id, name } => {
                assert_eq!(*id, 3u64);
                assert_eq!(name, "my-tab");
            },
            _ => panic!("Expected RenameTabById action"),
        }
    }

    #[test]
    fn test_rename_tab_without_tab_id() {
        let cli_action = CliAction::RenameTab {
            name: "my-tab".to_string(),
            tab_id: None,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 2);
        assert!(matches!(actions[0], Action::TabNameInput { .. }));
        assert!(matches!(actions[1], Action::TabNameInput { .. }));
    }

    // 22. UndoRenameTab
    #[test]
    fn test_undo_rename_tab_with_tab_id() {
        let cli_action = CliAction::UndoRenameTab { tab_id: Some(7) };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::UndoRenameTabByTabId { id } => {
                assert_eq!(*id, 7u64);
            },
            _ => panic!("Expected UndoRenameTabByTabId action"),
        }
    }

    #[test]
    fn test_undo_rename_tab_without_tab_id() {
        let cli_action = CliAction::UndoRenameTab { tab_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::UndoRenameTab));
    }

    // 23. ToggleActiveSyncTab
    #[test]
    fn test_toggle_active_sync_tab_with_tab_id() {
        let cli_action = CliAction::ToggleActiveSyncTab { tab_id: Some(2) };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ToggleActiveSyncTabByTabId { id } => {
                assert_eq!(*id, 2u64);
            },
            _ => panic!("Expected ToggleActiveSyncTabByTabId action"),
        }
    }

    #[test]
    fn test_toggle_active_sync_tab_without_tab_id() {
        let cli_action = CliAction::ToggleActiveSyncTab { tab_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ToggleActiveSyncTab));
    }

    // 24. ToggleFloatingPanes
    #[test]
    fn test_toggle_floating_panes_with_tab_id() {
        let cli_action = CliAction::ToggleFloatingPanes { tab_id: Some(4) };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::ToggleFloatingPanesByTabId { id } => {
                assert_eq!(*id, 4u64);
            },
            _ => panic!("Expected ToggleFloatingPanesByTabId action"),
        }
    }

    #[test]
    fn test_toggle_floating_panes_without_tab_id() {
        let cli_action = CliAction::ToggleFloatingPanes { tab_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::ToggleFloatingPanes));
    }

    // 25. PreviousSwapLayout
    #[test]
    fn test_previous_swap_layout_with_tab_id() {
        let cli_action = CliAction::PreviousSwapLayout { tab_id: Some(6) };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::PreviousSwapLayoutByTabId { id } => {
                assert_eq!(*id, 6u64);
            },
            _ => panic!("Expected PreviousSwapLayoutByTabId action"),
        }
    }

    #[test]
    fn test_previous_swap_layout_without_tab_id() {
        let cli_action = CliAction::PreviousSwapLayout { tab_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::PreviousSwapLayout));
    }

    // 26. NextSwapLayout
    #[test]
    fn test_next_swap_layout_with_tab_id() {
        let cli_action = CliAction::NextSwapLayout { tab_id: Some(8) };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NextSwapLayoutByTabId { id } => {
                assert_eq!(*id, 8u64);
            },
            _ => panic!("Expected NextSwapLayoutByTabId action"),
        }
    }

    #[test]
    fn test_next_swap_layout_without_tab_id() {
        let cli_action = CliAction::NextSwapLayout { tab_id: None };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::NextSwapLayout));
    }

    // 27. MoveTab
    #[test]
    fn test_move_tab_with_tab_id() {
        let cli_action = CliAction::MoveTab {
            direction: Some(Direction::Right),
            to_index: None,
            tab_id: Some(10),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::MoveTabByTabId { id, direction } => {
                assert_eq!(*id, 10u64);
                assert!(matches!(direction, Direction::Right));
            },
            _ => panic!("Expected MoveTabByTabId action"),
        }
    }

    #[test]
    fn test_move_tab_without_tab_id() {
        let cli_action = CliAction::MoveTab {
            direction: Some(Direction::Right),
            to_index: None,
            tab_id: None,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::MoveTab { direction } => {
                assert!(matches!(direction, Direction::Right));
            },
            _ => panic!("Expected MoveTab action"),
        }
    }

    #[test]
    fn test_move_tab_to_index_with_tab_id() {
        let cli_action = CliAction::MoveTab {
            direction: None,
            to_index: Some(2),
            tab_id: Some(10),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::MoveTabToPosition { id, position } => {
                assert_eq!(*id, 10u64);
                assert_eq!(*position, 2u64);
            },
            _ => panic!("Expected MoveTabToPosition action"),
        }
    }

    #[test]
    fn test_move_tab_to_index_without_tab_id() {
        let cli_action = CliAction::MoveTab {
            direction: None,
            to_index: Some(0),
            tab_id: None,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        // the client resolves the focused tab first; unresolved, the action is refused
        assert!(result.is_err());
    }

    #[test]
    fn test_move_tab_without_direction_or_index() {
        let cli_action = CliAction::MoveTab {
            direction: None,
            to_index: None,
            tab_id: None,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_err());
    }

    // 28. ANSI flag tests

    #[test]
    fn test_edit_scrollback_with_ansi_flag() {
        let cli_action = CliAction::EditScrollback {
            pane_id: None,
            ansi: true,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(actions[0], Action::EditScrollback { ansi: true }));
    }

    #[test]
    fn test_edit_scrollback_with_pane_id_and_ansi() {
        let cli_action = CliAction::EditScrollback {
            pane_id: Some("terminal_15".to_string()),
            ansi: true,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::EditScrollbackByPaneId { pane_id, ansi } => {
                assert_eq!(*pane_id, PaneId::Terminal(15));
                assert!(*ansi);
            },
            _ => panic!("Expected EditScrollbackByPaneId action"),
        }
    }

    #[test]
    fn test_dump_screen_with_ansi_flag() {
        let cli_action = CliAction::DumpScreen {
            file: None,
            path: Some(PathBuf::from("/tmp/test")),
            full: true,
            pane_id: vec![],
            all: false,
            ansi: true,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::DumpScreen {
                ansi,
                include_scrollback,
                ..
            } => {
                assert!(*ansi);
                assert!(*include_scrollback);
            },
            _ => panic!("Expected DumpScreen action"),
        }
    }

    #[test]
    fn dump_screen_of_several_panes_is_not_one_action() {
        for pane_id in [
            vec!["terminal_5".to_string(), "terminal_6".to_string()],
            vec![],
        ] {
            let all = pane_id.is_empty();
            let cli_action = CliAction::DumpScreen {
                file: None,
                path: None,
                full: false,
                pane_id,
                all,
                ansi: false,
            };
            let result = Action::actions_from_cli(
                cli_action,
                Box::new(|| PathBuf::from("/tmp")),
                None,
                &pane_ids_only,
            );
            // the client runs a sweep a pane at a time; nothing here may quietly answer with the
            // first pane of several
            assert!(result.is_err(), "a sweep is not an action");
        }
    }

    #[test]
    fn test_dump_screen_with_pane_id_and_ansi() {
        let cli_action = CliAction::DumpScreen {
            file: None,
            path: None,
            full: false,
            pane_id: vec!["terminal_5".to_string()],
            all: false,
            ansi: true,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::DumpScreen { pane_id, ansi, .. } => {
                assert_eq!(*pane_id, Some(PaneId::Terminal(5)));
                assert!(*ansi);
            },
            _ => panic!("Expected DumpScreen action"),
        }
    }

    #[test]
    fn test_focus_pane_id() {
        let cli_action = CliAction::FocusPaneId {
            pane_id: "terminal_7".to_string(),
            no_focus: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::FocusPaneByPaneId { pane_id, .. } => {
                assert!(matches!(pane_id, PaneId::Terminal(7)));
            },
            _ => panic!("Expected FocusPaneByPaneId action"),
        }
    }

    #[test]
    fn go_to_pane_no_focus_is_a_probe() {
        let cli_action = CliAction::FocusPaneId {
            pane_id: "terminal_7".to_string(),
            no_focus: true,
        };
        let actions = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        )
        .unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::FocusPaneByPaneId { pane_id, no_focus } => {
                assert!(matches!(pane_id, PaneId::Terminal(7)));
                assert!(*no_focus, "the probe asked for the focus to move");
            },
            other => panic!("Expected FocusPaneByPaneId action, got {:?}", other),
        }
    }

    #[test]
    fn go_to_pane_no_focus_says_nothing_about_a_pane_that_is_not_there() {
        // the probe exits 0 either way, so a target no pane answers to leaves nothing to send
        let cli_action = CliAction::FocusPaneId {
            pane_id: "sunny-otter".to_string(),
            no_focus: true,
        };
        let actions = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        )
        .unwrap();
        assert!(
            actions.is_empty(),
            "the probe sent an action for a pane it could not resolve: {:?}",
            actions
        );
    }

    #[test]
    fn go_to_pane_without_no_focus_still_refuses_a_pane_that_is_not_there() {
        // the negative control: only the probe swallows an unresolvable target. The jump itself is
        // still a miss, which is what exits 2
        let cli_action = CliAction::FocusPaneId {
            pane_id: "sunny-otter".to_string(),
            no_focus: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_focus_pane_id_bare_int() {
        let cli_action = CliAction::FocusPaneId {
            pane_id: "3".to_string(),
            no_focus: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::FocusPaneByPaneId { pane_id, .. } => {
                assert!(matches!(pane_id, PaneId::Terminal(3)));
            },
            _ => panic!("Expected FocusPaneByPaneId action"),
        }
    }

    #[test]
    fn test_focus_pane_id_plugin() {
        let cli_action = CliAction::FocusPaneId {
            pane_id: "plugin_2".to_string(),
            no_focus: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::FocusPaneByPaneId { pane_id, .. } => {
                assert!(matches!(pane_id, PaneId::Plugin(2)));
            },
            _ => panic!("Expected FocusPaneByPaneId action"),
        }
    }

    #[test]
    fn test_focus_pane_id_malformed() {
        let cli_action = CliAction::FocusPaneId {
            pane_id: "invalid_id".to_string(),
            no_focus: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_new_tab_with_layout_string() {
        let cli_action = CliAction::NewTab {
            ready: Default::default(),
            name: None,
            layout: None,
            layout_string: Some("layout {\n    pane\n    pane\n}\n".into()),
            layout_dir: None,
            cwd: None,
            initial_command: vec![],
            initial_plugin: None,
            close_on_exit: Default::default(),
            start_suspended: Default::default(),
            block_until_exit: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            no_focus: false,
            focus: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewTab {
                tiled_layout,
                floating_layouts,
                ..
            } => {
                assert!(tiled_layout.is_some());
                let layout = tiled_layout.as_ref().unwrap();
                // layout { pane; pane } produces a layout with 2 children
                assert_eq!(layout.children.len(), 2);
                assert!(floating_layouts.is_empty());
            },
            _ => panic!("Expected NewTab action"),
        }
    }

    #[test]
    fn test_new_tab_with_invalid_layout_string() {
        let cli_action = CliAction::NewTab {
            ready: Default::default(),
            name: None,
            layout: None,
            layout_string: Some("invalid { kdl".into()),
            layout_dir: None,
            cwd: None,
            initial_command: vec![],
            initial_plugin: None,
            close_on_exit: Default::default(),
            start_suspended: Default::default(),
            block_until_exit: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            no_focus: false,
            focus: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_override_layout_with_layout_string() {
        let cli_action = CliAction::OverrideLayout {
            layout: None,
            layout_string: Some("layout {\n    pane\n    pane\n}\n".into()),
            layout_dir: None,
            retain_existing_terminal_panes: false,
            retain_existing_plugin_panes: false,
            apply_only_to_active_tab: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::OverrideLayout { tabs, .. } => {
                assert!(!tabs.is_empty());
            },
            _ => panic!("Expected OverrideLayout action"),
        }
    }

    #[test]
    fn test_switch_session_with_layout_string() {
        let cli_action = CliAction::SwitchSession {
            name: "test-session".into(),
            tab_position: None,
            pane_id: None,
            layout: None,
            layout_string: Some("layout {\n    pane\n}\n".into()),
            layout_dir: None,
            cwd: None,
            close_current: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::SwitchSession { layout, .. } => {
                assert!(matches!(
                    layout,
                    Some(crate::data::LayoutInfo::Stringified(_))
                ));
            },
            _ => panic!("Expected SwitchSession action"),
        }
    }

    #[test]
    fn test_switch_session_with_invalid_layout_string() {
        let cli_action = CliAction::SwitchSession {
            name: "test-session".into(),
            tab_position: None,
            pane_id: None,
            layout: None,
            layout_string: Some("invalid { kdl".into()),
            layout_dir: None,
            cwd: None,
            close_current: false,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_err());
    }

    fn new_pane_cli_action(floating: bool, border_style: Option<&str>) -> CliAction {
        CliAction::NewPane {
            ready: Default::default(),
            new_tab: None,
            in_tab: None,
            near: None,
            focus: false,
            direction: None,
            command: vec![],
            plugin: None,
            cwd: None,
            floating,
            in_place: false,
            close_replaced_pane: false,
            pane_id: None,
            name: None,
            close_on_exit: false,
            start_suspended: false,
            configuration: None,
            skip_plugin_cache: false,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            stacked: false,
            blocking: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            block_until_exit: false,
            unblock_condition: None,
            near_current_pane: false,
            no_focus: false,
            borderless: None,
            tab_id: None,
            border_style: border_style.map(|s| s.to_string()),
            notify: Default::default(),
        }
    }

    #[test]
    fn test_new_tiled_pane_with_border_style() {
        let result = Action::actions_from_cli(
            new_pane_cli_action(false, Some("top:double,rounded")),
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        let actions = result.unwrap();
        // fork: a command-less pane is a `NewShellPane`; its placement carries the border
        match &actions[0] {
            Action::NewShellPane {
                placement: NewPanePlacement::Tiled { border_style, .. },
                ..
            } => {
                assert_eq!(
                    *border_style,
                    Some(BorderStyleOverride {
                        top: Some(crate::data::LineStyle::Double),
                        rounded_corners: Some(true),
                        ..Default::default()
                    })
                );
            },
            other => panic!("Expected a tiled NewShellPane action, got {:?}", other),
        }
    }

    // The new pane action that `zellij action new-pane` sends, run from /tmp. fork: a
    // command-less tiled or floating pane is a `NewShellPane` carrying the cwd; only the blocking
    // placement takes upstream's default-shell request.
    fn new_pane_command(cwd: Option<&str>, floating: bool, blocking: bool) -> Action {
        let mut cli_action = new_pane_cli_action(floating, None);
        if let CliAction::NewPane {
            cwd: cli_cwd,
            blocking: cli_blocking,
            ..
        } = &mut cli_action
        {
            *cli_cwd = cwd.map(PathBuf::from);
            *cli_blocking = blocking;
        }
        let actions = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        )
        .unwrap();
        actions.into_iter().next().expect("one action")
    }

    #[test]
    fn new_pane_with_a_cwd_and_no_command_asks_for_the_default_shell_there() {
        for (floating, blocking) in [(false, false), (true, false), (false, true)] {
            match new_pane_command(Some("project"), floating, blocking) {
                Action::NewBlockingPane {
                    command: Some(command),
                    ..
                } if blocking => {
                    assert!(command.requests_default_shell());
                    assert_eq!(command.cwd, Some(PathBuf::from("/tmp").join("project")));
                },
                Action::NewShellPane { cwd, .. } if !blocking => {
                    assert_eq!(cwd, Some(PathBuf::from("/tmp").join("project")));
                },
                other => panic!("Expected a new pane action, got {:?}", other),
            }
        }
    }

    #[test]
    fn new_pane_without_a_cwd_or_command_leaves_the_folder_to_the_server() {
        for (floating, blocking) in [(false, false), (true, false), (false, true)] {
            match new_pane_command(None, floating, blocking) {
                Action::NewBlockingPane { command, .. } if blocking => assert_eq!(command, None),
                Action::NewShellPane { cwd, .. } if !blocking => assert_eq!(cwd, None),
                other => panic!("Expected a new pane action, got {:?}", other),
            }
        }
    }

    #[test]
    fn test_new_floating_pane_with_border_style() {
        let result = Action::actions_from_cli(
            new_pane_cli_action(true, Some("heavy")),
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        let actions = result.unwrap();
        match &actions[0] {
            Action::NewShellPane {
                placement: NewPanePlacement::Floating(coordinates),
                ..
            } => {
                assert_eq!(
                    coordinates.as_ref().unwrap().border_style,
                    Some(BorderStyleOverride {
                        all: Some(crate::data::LineStyle::Heavy),
                        ..Default::default()
                    })
                );
            },
            other => panic!("Expected a floating NewShellPane action, got {:?}", other),
        }
    }

    #[test]
    fn test_new_pane_without_border_style() {
        let result = Action::actions_from_cli(
            new_pane_cli_action(false, None),
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        let actions = result.unwrap();
        match &actions[0] {
            Action::NewShellPane {
                placement: NewPanePlacement::Tiled { border_style, .. },
                ..
            } => assert_eq!(*border_style, None),
            other => panic!("Expected a tiled NewShellPane action, got {:?}", other),
        }
    }

    #[test]
    fn test_new_pane_with_malformed_border_style_is_an_error() {
        let result = Action::actions_from_cli(
            new_pane_cli_action(false, Some("squiggly")),
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_set_pane_border_style() {
        let cli_action = CliAction::SetPaneBorderStyle {
            pane_id: "plugin_4".to_string(),
            border_style: Some("bottom:heavy".to_string()),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::SetPaneBorderStyle {
                pane_id,
                border_style,
            } => {
                assert_eq!(*pane_id, PaneId::Plugin(4));
                assert_eq!(
                    *border_style,
                    BorderStyleOverride {
                        bottom: Some(crate::data::LineStyle::Heavy),
                        ..Default::default()
                    }
                );
            },
            other => panic!("Expected SetPaneBorderStyle action, got {:?}", other),
        }
    }

    #[test]
    fn test_set_pane_border_style_without_a_style_clears_the_override() {
        let cli_action = CliAction::SetPaneBorderStyle {
            pane_id: "3".to_string(),
            border_style: None,
        };
        let actions = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        )
        .unwrap();
        match &actions[0] {
            Action::SetPaneBorderStyle { border_style, .. } => {
                assert!(border_style.is_empty());
            },
            other => panic!("Expected SetPaneBorderStyle action, got {:?}", other),
        }
    }

    #[test]
    fn test_set_pane_border_style_with_a_malformed_pane_id_is_an_error() {
        let cli_action = CliAction::SetPaneBorderStyle {
            pane_id: "not_a_pane".to_string(),
            border_style: None,
        };
        assert!(Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only
        )
        .is_err());
    }

    #[test]
    fn test_change_floating_pane_coordinates_with_border_style() {
        let cli_action = CliAction::ChangeFloatingPaneCoordinates {
            pane_id: "terminal_2".to_string(),
            x: Some("10".to_string()),
            y: None,
            width: None,
            height: None,
            pinned: None,
            borderless: None,
            border_style: Some("double".to_string()),
        };
        let actions = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        )
        .unwrap();
        match &actions[0] {
            Action::ChangeFloatingPaneCoordinates { coordinates, .. } => {
                assert_eq!(
                    coordinates.border_style,
                    Some(BorderStyleOverride {
                        all: Some(crate::data::LineStyle::Double),
                        ..Default::default()
                    })
                );
            },
            other => panic!(
                "Expected ChangeFloatingPaneCoordinates action, got {:?}",
                other
            ),
        }
    }

    // Tab-targeting for pane creation commands

    #[test]
    fn test_new_pane_tiled_with_tab_id() {
        let cli_action = CliAction::NewPane {
            ready: Default::default(),
            direction: Some(Direction::Right),
            command: vec![],
            plugin: None,
            cwd: None,
            floating: false,
            in_place: false,
            close_replaced_pane: false,
            pane_id: None,
            name: None,
            close_on_exit: false,
            start_suspended: false,
            configuration: None,
            skip_plugin_cache: false,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            stacked: false,
            blocking: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            block_until_exit: false,
            unblock_condition: None,
            new_tab: None,
            in_tab: None,
            near: None,
            near_current_pane: false,
            no_focus: false,
            focus: false,
            borderless: None,
            tab_id: Some(3),
            border_style: None,
            notify: Default::default(),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewShellPane {
                placement, tab_id, ..
            } => {
                assert_eq!(*tab_id, Some(3));
                assert!(matches!(
                    placement,
                    NewPanePlacement::Tiled {
                        direction: Some(Direction::Right),
                        ..
                    }
                ));
            },
            _ => panic!("Expected NewShellPane action"),
        }
    }

    #[test]
    fn test_new_pane_tiled_without_tab_id() {
        let cli_action = CliAction::NewPane {
            ready: Default::default(),
            direction: None,
            command: vec![],
            plugin: None,
            cwd: None,
            floating: false,
            in_place: false,
            close_replaced_pane: false,
            pane_id: None,
            name: None,
            close_on_exit: false,
            start_suspended: false,
            configuration: None,
            skip_plugin_cache: false,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            stacked: false,
            blocking: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            block_until_exit: false,
            unblock_condition: None,
            new_tab: None,
            in_tab: None,
            near: None,
            near_current_pane: false,
            no_focus: false,
            focus: false,
            borderless: None,
            tab_id: None,
            border_style: None,
            notify: Default::default(),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewShellPane {
                placement, tab_id, ..
            } => {
                assert_eq!(*tab_id, None);
                assert!(matches!(placement, NewPanePlacement::Tiled { .. }));
            },
            _ => panic!("Expected NewShellPane action"),
        }
    }

    fn command_less_new_pane_with_cwd(cwd: Option<PathBuf>, stacked: bool) -> Vec<Action> {
        let cli_action = CliAction::NewPane {
            ready: Default::default(),
            direction: None,
            command: vec![],
            plugin: None,
            cwd,
            floating: false,
            in_place: false,
            close_replaced_pane: false,
            pane_id: None,
            name: None,
            close_on_exit: false,
            start_suspended: false,
            configuration: None,
            skip_plugin_cache: false,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            stacked,
            blocking: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            block_until_exit: false,
            unblock_condition: None,
            new_tab: None,
            in_tab: None,
            near: None,
            near_current_pane: false,
            no_focus: false,
            focus: false,
            borderless: None,
            border_style: None,
            notify: false,
            tab_id: None,
        };
        Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        )
        .unwrap()
    }

    #[test]
    fn test_command_less_new_pane_carries_an_explicit_cwd() {
        let actions = command_less_new_pane_with_cwd(Some(PathBuf::from("/some/dir")), false);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewShellPane { cwd, .. } => {
                assert_eq!(*cwd, Some(PathBuf::from("/some/dir")));
            },
            other => panic!("Expected NewShellPane action, got {:?}", other),
        }
    }

    #[test]
    fn test_command_less_new_pane_resolves_a_relative_cwd() {
        let actions = command_less_new_pane_with_cwd(Some(PathBuf::from("sub/dir")), true);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewShellPane { cwd, placement, .. } => {
                assert_eq!(*cwd, Some(PathBuf::from("/tmp/sub/dir")));
                assert!(matches!(placement, NewPanePlacement::Stacked { .. }));
            },
            other => panic!("Expected NewShellPane action, got {:?}", other),
        }
    }

    #[test]
    fn test_command_less_new_pane_without_cwd_names_no_directory() {
        // without a `--cwd` the pane still inherits the focused pane's directory, which is what
        // the server does for a `None` cwd - so nothing may be filled in on the caller's behalf
        let actions = command_less_new_pane_with_cwd(None, false);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewShellPane { cwd, .. } => {
                assert_eq!(*cwd, None);
            },
            other => panic!("Expected NewShellPane action, got {:?}", other),
        }
    }

    #[test]
    fn test_new_in_place_pane_with_pane_id_to_replace() {
        let cli_action = CliAction::NewPane {
            ready: Default::default(),
            direction: None,
            command: vec![],
            plugin: None,
            cwd: None,
            floating: false,
            in_place: true,
            close_replaced_pane: true,
            pane_id: Some("terminal_4".to_string()),
            name: None,
            close_on_exit: false,
            start_suspended: false,
            configuration: None,
            skip_plugin_cache: false,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            stacked: false,
            blocking: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            block_until_exit: false,
            unblock_condition: None,
            new_tab: None,
            in_tab: None,
            near: None,
            near_current_pane: false,
            no_focus: false,
            focus: false,
            borderless: None,
            tab_id: None,
            border_style: None,
            notify: Default::default(),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewShellPane { placement, .. } => {
                assert!(matches!(
                    placement,
                    NewPanePlacement::InPlace {
                        pane_id_to_replace: Some(PaneId::Terminal(4)),
                        close_replaced_pane: true,
                        ..
                    }
                ));
            },
            _ => panic!("Expected NewShellPane action"),
        }
    }

    #[test]
    fn test_new_in_place_pane_with_malformed_pane_id() {
        let cli_action = CliAction::NewPane {
            ready: Default::default(),
            direction: None,
            command: vec![],
            plugin: None,
            cwd: None,
            floating: false,
            in_place: true,
            close_replaced_pane: false,
            pane_id: Some("not_a_pane".to_string()),
            name: None,
            close_on_exit: false,
            start_suspended: false,
            configuration: None,
            skip_plugin_cache: false,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            stacked: false,
            blocking: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            block_until_exit: false,
            unblock_condition: None,
            new_tab: None,
            in_tab: None,
            near: None,
            near_current_pane: false,
            no_focus: false,
            focus: false,
            borderless: None,
            tab_id: None,
            border_style: None,
            notify: Default::default(),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.contains("does not name a pane"), "got: {}", err);
    }

    #[test]
    fn test_new_pane_floating_with_tab_id() {
        let cli_action = CliAction::NewPane {
            ready: Default::default(),
            direction: None,
            command: vec![],
            plugin: None,
            cwd: None,
            floating: true,
            in_place: false,
            close_replaced_pane: false,
            pane_id: None,
            name: None,
            close_on_exit: false,
            start_suspended: false,
            configuration: None,
            skip_plugin_cache: false,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            stacked: false,
            blocking: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            block_until_exit: false,
            unblock_condition: None,
            new_tab: None,
            in_tab: None,
            near: None,
            near_current_pane: false,
            no_focus: false,
            focus: false,
            borderless: None,
            tab_id: Some(5),
            border_style: None,
            notify: Default::default(),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewShellPane {
                placement, tab_id, ..
            } => {
                assert_eq!(*tab_id, Some(5));
                assert!(matches!(placement, NewPanePlacement::Floating(_)));
            },
            _ => panic!("Expected NewShellPane action"),
        }
    }

    #[test]
    fn test_new_pane_stacked_with_tab_id() {
        let cli_action = CliAction::NewPane {
            ready: Default::default(),
            direction: None,
            command: vec!["ls".into()],
            plugin: None,
            cwd: None,
            floating: false,
            in_place: false,
            close_replaced_pane: false,
            pane_id: None,
            name: None,
            close_on_exit: false,
            start_suspended: false,
            configuration: None,
            skip_plugin_cache: false,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            stacked: true,
            blocking: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            block_until_exit: false,
            unblock_condition: None,
            new_tab: None,
            in_tab: None,
            near: None,
            near_current_pane: false,
            no_focus: false,
            focus: false,
            borderless: None,
            tab_id: Some(1),
            border_style: None,
            notify: Default::default(),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewStackedPane { tab_id, .. } => {
                assert_eq!(*tab_id, Some(1));
            },
            _ => panic!("Expected NewStackedPane action"),
        }
    }

    #[test]
    fn test_new_pane_blocking_with_tab_id() {
        let cli_action = CliAction::NewPane {
            ready: Default::default(),
            direction: None,
            command: vec!["ls".into()],
            plugin: None,
            cwd: None,
            floating: false,
            in_place: false,
            close_replaced_pane: false,
            pane_id: None,
            name: None,
            close_on_exit: false,
            start_suspended: false,
            configuration: None,
            skip_plugin_cache: false,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            stacked: false,
            blocking: true,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            block_until_exit: false,
            unblock_condition: None,
            new_tab: None,
            in_tab: None,
            near: None,
            near_current_pane: false,
            no_focus: false,
            focus: false,
            borderless: None,
            tab_id: Some(2),
            border_style: None,
            notify: Default::default(),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewBlockingPane { tab_id, .. } => {
                assert_eq!(*tab_id, Some(2));
            },
            _ => panic!("Expected NewBlockingPane action"),
        }
    }

    #[test]
    fn test_edit_with_tab_id() {
        let cli_action = CliAction::Edit {
            ready: Default::default(),
            file: PathBuf::from("/tmp/test.rs"),
            direction: None,
            line_number: None,
            floating: false,
            in_place: false,
            close_replaced_pane: false,
            cwd: None,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            near_current_pane: false,
            no_focus: false,
            borderless: None,
            tab_id: Some(4),
            border_style: None,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::EditFile { tab_id, .. } => {
                assert_eq!(*tab_id, Some(4));
            },
            _ => panic!("Expected EditFile action"),
        }
    }

    #[test]
    fn test_edit_without_tab_id() {
        let cli_action = CliAction::Edit {
            ready: Default::default(),
            file: PathBuf::from("/tmp/test.rs"),
            direction: None,
            line_number: None,
            floating: false,
            in_place: false,
            close_replaced_pane: false,
            cwd: None,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            near_current_pane: false,
            no_focus: false,
            borderless: None,
            tab_id: None,
            border_style: None,
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::EditFile { tab_id, .. } => {
                assert_eq!(*tab_id, None);
            },
            _ => panic!("Expected EditFile action"),
        }
    }

    #[test]
    fn test_new_pane_plugin_tiled_with_tab_id() {
        let cli_action = CliAction::NewPane {
            ready: Default::default(),
            direction: None,
            command: vec![],
            plugin: Some("zellij:strider".into()),
            cwd: None,
            floating: false,
            in_place: false,
            close_replaced_pane: false,
            pane_id: None,
            name: None,
            close_on_exit: false,
            start_suspended: false,
            configuration: None,
            skip_plugin_cache: false,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            stacked: false,
            blocking: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            block_until_exit: false,
            unblock_condition: None,
            new_tab: None,
            in_tab: None,
            near: None,
            near_current_pane: false,
            no_focus: false,
            focus: false,
            borderless: None,
            tab_id: Some(2),
            border_style: None,
            notify: Default::default(),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewTiledPluginPane { tab_id, .. } => {
                assert_eq!(*tab_id, Some(2));
            },
            _ => panic!("Expected NewTiledPluginPane action"),
        }
    }

    #[test]
    fn test_new_pane_plugin_floating_with_tab_id() {
        let cli_action = CliAction::NewPane {
            ready: Default::default(),
            direction: None,
            command: vec![],
            plugin: Some("zellij:strider".into()),
            cwd: None,
            floating: true,
            in_place: false,
            close_replaced_pane: false,
            pane_id: None,
            name: None,
            close_on_exit: false,
            start_suspended: false,
            configuration: None,
            skip_plugin_cache: false,
            x: None,
            y: None,
            width: None,
            height: None,
            pinned: None,
            stacked: false,
            blocking: false,
            block_until_exit_success: false,
            block_until_exit_failure: false,
            block_until_exit: false,
            unblock_condition: None,
            new_tab: None,
            in_tab: None,
            near: None,
            near_current_pane: false,
            no_focus: false,
            focus: false,
            borderless: None,
            tab_id: Some(1),
            border_style: None,
            notify: Default::default(),
        };
        let result = Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        );
        assert!(result.is_ok());
        let actions = result.unwrap();
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            Action::NewFloatingPluginPane { tab_id, .. } => {
                assert_eq!(*tab_id, Some(1));
            },
            _ => panic!("Expected NewFloatingPluginPane action"),
        }
    }

    fn set_resurrect_command_from_cli(
        pane_id: Option<&str>,
        cwd: Option<&str>,
        clear: bool,
        command: Vec<&str>,
    ) -> Result<Vec<Action>, String> {
        let cli_action = CliAction::SetResurrectCommand {
            pane_id: pane_id.map(|p| p.to_string()),
            cwd: cwd.map(PathBuf::from),
            clear,
            command: command.into_iter().map(|c| c.to_string()).collect(),
        };
        Action::actions_from_cli(
            cli_action,
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &pane_ids_only,
        )
    }

    #[test]
    fn test_set_resurrect_command_with_pane_id() {
        let actions = set_resurrect_command_from_cli(
            Some("terminal_4"),
            None,
            false,
            vec!["opencode", "-s", "ses_abc"],
        )
        .unwrap();
        assert_eq!(
            actions,
            vec![Action::SetResurrectCommand {
                pane_id: PaneId::Terminal(4),
                resurrect: Some(ResurrectCommand {
                    command: PathBuf::from("opencode"),
                    args: vec!["-s".to_string(), "ses_abc".to_string()],
                    cwd: None,
                }),
            }]
        );
    }

    #[test]
    fn test_set_resurrect_command_resolves_cwd() {
        let actions =
            set_resurrect_command_from_cli(Some("4"), Some("project"), false, vec!["opencode"])
                .unwrap();
        assert_eq!(
            actions,
            vec![Action::SetResurrectCommand {
                pane_id: PaneId::Terminal(4),
                resurrect: Some(ResurrectCommand {
                    command: PathBuf::from("opencode"),
                    args: vec![],
                    cwd: Some(PathBuf::from("/tmp/project")),
                }),
            }]
        );
    }

    #[test]
    fn test_set_resurrect_command_clear() {
        let actions =
            set_resurrect_command_from_cli(Some("terminal_4"), None, true, vec![]).unwrap();
        assert_eq!(
            actions,
            vec![Action::SetResurrectCommand {
                pane_id: PaneId::Terminal(4),
                resurrect: None,
            }]
        );
    }

    #[test]
    fn test_set_resurrect_command_rejects_plugin_pane() {
        let result =
            set_resurrect_command_from_cli(Some("plugin_2"), None, false, vec!["opencode"]);
        assert!(result.is_err());
    }

    #[test]
    fn test_set_resurrect_command_rejects_malformed_pane_id() {
        let result = set_resurrect_command_from_cli(Some("nope"), None, false, vec!["opencode"]);
        assert!(result.is_err());
    }
}

/// Parse a list of `--pane-id` values, naming the first one that does not parse.
/// The resolver for a caller with no running session to ask.
///
/// Accepts the id forms, which need nothing but parsing, and refuses a handle or a uuid - both name
/// a pane only against live panes, and there are none here to name.
pub fn pane_ids_only(target: &str) -> Result<PaneId, String> {
    match target.parse::<PaneTarget>()? {
        PaneTarget::Id(pane_id) => Ok(pane_id),
        other => Err(format!(
            "'{}' can only be resolved against a running session",
            other
        )),
    }
}

#[cfg(test)]
mod pane_target_resolution_tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn a_caller_with_no_session_takes_the_id_forms_and_refuses_the_rest() {
        assert_eq!(pane_ids_only("terminal_9"), Ok(PaneId::Terminal(9)));
        assert_eq!(pane_ids_only("plugin_2"), Ok(PaneId::Plugin(2)));
        assert_eq!(pane_ids_only("3"), Ok(PaneId::Terminal(3)));
        // a handle and a uuid name a pane only against live panes, and there are none to name here
        for needs_a_session in ["sunny-otter", "e9b82dbd-0000-4000-8000-0000000000aa"] {
            let err = pane_ids_only(needs_a_session).expect_err(needs_a_session);
            assert!(err.contains("running session"), "got: {}", err);
        }
    }

    #[test]
    fn a_handle_on_the_command_line_reaches_the_resolver() {
        // the wiring: `--pane-id sunny-otter` must not be rejected before anyone can look it up
        let asked = RefCell::new(Vec::new());
        let resolve = |target: &str| -> Result<PaneId, String> {
            asked.borrow_mut().push(target.to_owned());
            Ok(PaneId::Terminal(9))
        };
        let actions = Action::actions_from_cli(
            CliAction::ClosePane {
                pane_id: Some("sunny-otter".to_owned()),
                focused: false,
                yes: false,
            },
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &resolve,
        )
        .expect("the handle reaches the resolver");
        assert_eq!(asked.into_inner(), vec!["sunny-otter".to_owned()]);
        assert_eq!(
            actions,
            vec![Action::CloseFocusByPaneId {
                pane_id: PaneId::Terminal(9)
            }]
        );
    }

    #[test]
    fn the_resolvers_own_message_is_what_the_user_sees() {
        // the server knows why the target missed; replacing that with "malformed" would throw away
        // the only sentence that tells a human what to do next
        let resolve = |_: &str| -> Result<PaneId, String> {
            Err("No pane answers to 'sunny-otter'".to_owned())
        };
        let err = Action::actions_from_cli(
            CliAction::ClosePane {
                pane_id: Some("sunny-otter".to_owned()),
                focused: false,
                yes: false,
            },
            Box::new(|| PathBuf::from("/tmp")),
            None,
            &resolve,
        )
        .expect_err("a miss is an error");
        assert_eq!(err, "No pane answers to 'sunny-otter'");
    }

    #[test]
    fn an_id_target_is_never_sent_to_the_resolver_by_the_parser() {
        // the id forms cost no round trip, which is why the common case is unchanged
        assert_eq!(
            "terminal_9".parse::<PaneTarget>().unwrap().as_pane_id(),
            Some(PaneId::Terminal(9))
        );
    }
}
