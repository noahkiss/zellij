//! Things related to [`Screen`]s.
//!
//! # Tab Identification
//!
//! Tabs have two distinct identifiers:
//!
//! - **ID** (`tab.id`): Stable, unique identifier that never changes after creation.
//!   Used as BTreeMap key and for internal tracking. Monotonically increasing.
//!
//! - **Position** (`tab.position`): Current display order (0-based index in tab bar).
//!   Changes when tabs are moved or closed. Used for user-facing operations.
//!
//! # Terminology Convention
//!
//! - **"id"**: Always means stable identifier
//! - **"position"**: Always means 0-based display order
//! - **"index"**: Synonym for "position" (used in public/plugin APIs)
//!
//! Examples:
//! - `close_tab_by_id(5)` - Closes tab with stable ID 5
//! - `CloseTabWithIndex(2)` - Closes tab at position 2 (3rd tab visually)
//! - `get_tab_by_position(0)` - Gets first tab in display order
//! - `PluginInstruction::NewTab(tab_id, ...)` - Uses ID for async communication
//!
//! # Key Data Structures
//!
//! - `tabs: BTreeMap<usize, Tab>`: Keyed by tab.id (stable identifier)
//! - `active_tab_ids: BTreeMap<ClientId, usize>`: Maps clients to active tab ID
//! - `tab_history: BTreeMap<ClientId, Vec<usize>>`: History of tab IDs per client

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::rc::Rc;
use std::str;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crate::route::NotificationEnd;
use crate::SharedKeybinds;

mod attention;
mod event_subscribers;
mod hidden_bars;
mod live_view;
mod mirror;
mod popups;

use log::{debug, warn};
use std::sync::atomic::{AtomicBool, Ordering};
use zellij_utils::agent_detect::{self, PaneAgent, PaneLastAgent};
use zellij_utils::event_stream::{EventStream, StreamEvent, StreamModel, StreamTab};

use crate::close_tab_or_confirm;
use crate::closed_panes::{ClosedPane, ClosedPaneKind, ClosedPanes, ClosingPane};
use crate::last_agents::{AgentReading, LastAgents};
use zellij_utils::data::{
    BorderStyle, BorderStyleOverride, CommandOrPlugin, ContextMenuContext, ContextMenuEntry,
    ContextMenuTarget, Direction, EventType, FloatingPaneCoordinates, GetFocusedPaneInfoResponse,
    HiddenBars, HostTerminalThemeMode, KeyWithModifier, KeybindsVec, LayoutInfo, LayoutWithError,
    ListPanesResponse, ListTabsResponse, NestedSessionEndReason, NestedSessionKeybinds,
    NestedSessionKeybindsError, NestedSessionKeybindsResponse, NewPanePlacement, PaneContents,
    PaneInfo, PaneListEntry, PaneManifest, PaneRenderReport, PaneScrollbackResponse, PaneTarget,
    PluginPermission, RegexHighlight, Resize, ResizeStrategy, SessionInfo, Styling, TabInfo,
    ThemeHue, WebSharing,
};
use zellij_utils::errors::prelude::*;
use zellij_utils::input::actions::Action;
use zellij_utils::input::command::RunCommand;
use zellij_utils::input::config::Config;
use zellij_utils::input::context_menu::ContextMenuConfig;
use zellij_utils::input::keybinds::{shortcut_for_action, Keybinds};
use zellij_utils::input::mouse::{MouseEvent, MouseEventType};
use zellij_utils::input::mousebinds::Mousebinds;
use zellij_utils::input::options::{
    Clipboard, CommandPaneOnCleanExit, DefaultFloatingSize, HostNotificationProtocol,
    InputWhileScrolled, NestedSessionHandling, PaneFrameStyle, StackListOrientation,
    DEFAULT_WORD_SEPARATORS,
};
use zellij_utils::ipc::{
    ExitReason, MobileActivePanePayload, MobilePanePayload, MobileSessionPayload,
    MobileSizePayload, MobileStatePayload, MobileTabPayload, ServerToClientMsg,
};
use zellij_utils::pane_size::{PaneGeom, Size, SizeInPixels};
use zellij_utils::resurrect_command_hints::{agent_resume_of_kind, prefill_as_paste};
use zellij_utils::shared::{clean_string_from_control_and_linebreak, detect_theme_hue};
use zellij_utils::structured_render;
use zellij_utils::{
    envs::set_session_name,
    input::command::TerminalAction,
    input::layout::{
        FloatingPaneLayout, Layout, PercentOrFixed, Run, RunPluginOrAlias, SwapFloatingLayout,
        SwapTiledLayout, TabLayoutInfo, TiledPaneLayout,
    },
    position::Position,
};

use crate::background_jobs::BackgroundJob;
use crate::bell_dwell::BellDwellTracker;
use crate::notifications::NotificationProtocol;
use crate::os_input_output::{ResizeCache, SendToClientError};
use crate::pane_groups::PaneGroups;
use crate::panes::alacritty_functions::xparse_color;
use crate::panes::grid::{namespace_notification_id, Osc99PayloadType, PendingNotification};
use crate::panes::nested_session_modal::GuestModalShortcuts;
use crate::panes::terminal_character::AnsiCode;
use crate::panes::terminal_pane::{BRACKETED_PASTE_BEGIN, BRACKETED_PASTE_END};
use crate::session_layout_metadata::{PaneLayoutMetadata, SessionLayoutMetadata};
use zellij_utils::data::SessionWarning;

use crate::terminal_progress::ClientProgress;
use crate::{
    nested_guest::NestedGuestTracker,
    output::{
        HostKittyState, Output, RenderPayload, StructuredClientState, STRUCTURED_RENDER_DEADLINE,
    },
    panes::kitty_graphics::{KittyHostCapability, KittyHostSupport, KittyImageStore},
    panes::sixel::SixelImageStore,
    panes::PaneId,
    plugins::{
        DumpSessionLayoutResponse, PluginId, PluginInstruction, PluginRenderAsset, PromptCaller,
    },
    pty::{
        get_default_shell, ClientTabIndexOrPaneId, PaneProcessInfo, PtyInstruction, VteBytes,
        DETECT_AGENTS_DEFAULT,
    },
    pty_writer::PtyWriteInstruction,
    tab::{GuestChoiceIndicator, Pane, PaneLocation, PaneNotCreatedReason, SuppressedPanes, Tab},
    thread_bus::Bus,
    ui::loading_indication::LoadingIndication,
    ClientId, ServerInstruction,
};
use zellij_utils::{
    data::{Event, InputMode, ModeInfo, Palette, PaletteColor, PluginCapabilities, Style},
    errors::{ContextType, ScreenContext},
    input::get_mode_info,
    ipc::{ClientAttributes, PixelDimensions},
    nested_session::{self, NestedSessionCapability, NestedSessionMessage},
};

use crate::mobile_web::MobileWebPrefs;

/// Parses a namespaced OSC 99 response and extracts the original pane ID
/// and un-namespaced response bytes.
///
/// Input bytes (the termwiz OperatingSystemCommand payload after stripping "99;"):
/// e.g. b"i=p42.mynotif" or b"i=p42.mynotif:p=close;some_data"
///
/// Returns Some((terminal_id, full_osc_bytes)) where full_osc_bytes is
/// the complete reconstructed OSC 99 sequence with original identifier,
/// ready to write to the pane's PTY.
pub(crate) struct NotificationResponse {
    pub terminal_id: u32,
    pub forward_to_pane: bool,
    pub focus_pane: bool,
    pub bytes: Vec<u8>,
}

pub(crate) fn denormalize_notification_response(payload: &[u8]) -> Option<NotificationResponse> {
    let payload_str = str::from_utf8(payload).ok()?;

    // Split into metadata and response payload on first ';'
    let (metadata, response_payload) = match payload_str.find(';') {
        Some(idx) => (
            payload_str.get(..idx).unwrap_or_default(),
            payload_str.get(idx..).unwrap_or_default(),
        ),
        None => (payload_str, ""),
    };

    // Find the i= key in colon-separated metadata
    let mut terminal_id = None;
    let mut app_wants_report = false;
    let mut payload_type = Osc99PayloadType::Other;
    let mut restored_parts = Vec::new();

    for kv in metadata.split(':') {
        if let Some(namespaced_value) = kv.strip_prefix("i=p") {
            if let Some(dot_pos) = namespaced_value.find('.') {
                let flags_part = namespaced_value.get(..dot_pos).unwrap_or_default();
                let original_id = namespaced_value.get(dot_pos + 1..).unwrap_or_default();
                let digits = flags_part
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(flags_part.len());
                let pane_id_str = flags_part.get(..digits).unwrap_or_default();
                let flag_chars = flags_part.get(digits..).unwrap_or_default();
                if let Ok(pid) = pane_id_str.parse::<u32>() {
                    terminal_id = Some(pid);
                    app_wants_report = flag_chars.contains('r');
                    if original_id.is_empty() {
                        restored_parts.push("i=0".to_owned());
                    } else {
                        restored_parts.push(format!("i={}", original_id));
                    }
                    continue;
                }
            }
        }
        if let Some(payload_value) = kv.strip_prefix("p=") {
            payload_type = Osc99PayloadType::from_metadata_value(payload_value);
        }
        restored_parts.push(kv.to_string());
    }

    let terminal_id = terminal_id?;
    let response_payload = if payload_type == Osc99PayloadType::Alive {
        let prefix_with_report = format!("p{}r.", terminal_id);
        let prefix = format!("p{}.", terminal_id);
        let alive_ids: Vec<&str> = response_payload
            .trim_start_matches(';')
            .split(',')
            .filter_map(|id| {
                id.strip_prefix(&prefix_with_report)
                    .or_else(|| id.strip_prefix(&prefix))
            })
            .map(|id| if id.is_empty() { "0" } else { id })
            .collect();
        format!(";{}", alive_ids.join(","))
    } else {
        response_payload.to_owned()
    };
    let restored_metadata = restored_parts.join(":");
    let full_response = format!("\x1b]99;{}{}\x1b\\", restored_metadata, response_payload);
    Some(NotificationResponse {
        terminal_id,
        forward_to_pane: app_wants_report || payload_type.is_control_request(),
        focus_pane: !payload_type.is_control_request(),
        bytes: full_response.into_bytes(),
    })
}

/// Get the active tab and call a closure on it
///
/// If no active tab can be found, an error is logged instead.
///
/// # Parameters
///
/// - screen: An instance of `Screen` to operate on
/// - client_id: The client_id, usually taken from the `ScreenInstruction` that's being processed
/// - closure: A closure satisfying `|tab: &mut Tab| -> ()` OR `|tab: &mut Tab| -> Result<T>` (see
///   '?' below)
/// - ?: A literal "?", to append a `?` to the closure when it returns a `Result` type. This
///   argument is optional and not needed when the closure returns `()`
macro_rules! active_tab {
    ($screen:ident, $client_id:ident, $closure:expr) => {
        match $screen.get_active_tab_mut($client_id) {
            Ok(active_tab) => {
                // This could be made more ergonomic by declaring the type of 'active_tab' in the
                // closure, known as "Type Ascription". Then we could hint the type here and forego the
                // "&mut Tab" in all the closures below...
                // See: https://github.com/rust-lang/rust/issues/23416
                $closure(active_tab);
            },
            Err(err) => Err::<(), _>(err).non_fatal(),
        };
    };
    // Same as above, but with an added `?` for when the close returns a `Result` type.
    ($screen:ident, $client_id:ident, $closure:expr, ?) => {
        match $screen.get_active_tab_mut($client_id) {
            Ok(active_tab) => {
            $closure(active_tab)?;
            },
            Err(err) => Err::<(), _>(err).non_fatal(),
        };
    };
}

macro_rules! active_tab_and_connected_client_id {
    ($screen:ident, $client_id:ident, $closure:expr) => {
        match $screen.get_active_tab_mut($client_id) {
            Ok(active_tab) => {
                $closure(active_tab, $client_id);
            },
            Err(_) => {
                if let Some(client_id) = $screen.get_first_client_id() {
                    match $screen.get_active_tab_mut(client_id) {
                        Ok(active_tab) => {
                            $closure(active_tab, client_id);
                        },
                        Err(err) => Err::<(), _>(err).non_fatal(),
                    }
                } else {
                    log::error!("No client ids in screen found");
                };
            },
        }
    };
    // Same as above, but with an added `?` for when the closure returns a `Result` type.
    ($screen:ident, $client_id:ident, $closure:expr, ?) => {
        match $screen.get_active_tab_mut($client_id) {
            Ok(active_tab) => {
                $closure(active_tab, $client_id).non_fatal();
            },
            Err(_) => {
                if let Some(client_id) = $screen.get_first_client_id() {
                    match $screen.get_active_tab_mut(client_id) {
                        Ok(active_tab) => {
                            $closure(active_tab, client_id).non_fatal();
                        },
                        Err(err) => Err::<(), _>(err).non_fatal(),
                    }
                } else {
                    log::error!("No client ids in screen found");
                };
            },
        }
    };
}

macro_rules! active_tab_and_connected_client_id_with_first_tab_fallback {
    ($screen:ident, $client_id:ident, $closure:expr) => {
        match $screen.get_active_tab_mut($client_id) {
            Ok(active_tab) => {
                $closure(active_tab, Some($client_id));
            },
            Err(_) => {
                if let Some(client_id) = $screen.get_first_client_id() {
                    match $screen.get_active_tab_mut(client_id) {
                        Ok(active_tab) => {
                            $closure(active_tab, Some(client_id));
                        },
                        Err(err) => Err::<(), _>(err).non_fatal(),
                    }
                } else {
                    match $screen.get_indexed_tab_mut(0) {
                        Some(first_tab) => {
                            $closure(first_tab, None);
                        },
                        None => {
                            log::error!("Not tabs found!");
                        },
                    }
                };
            },
        }
    };
    // Same as above, but with an added `?` for when the closure returns a `Result` type.
    ($screen:ident, $client_id:ident, $closure:expr, ?) => {
        match $screen.get_active_tab_mut($client_id) {
            Ok(active_tab) => {
                $closure(active_tab, Some($client_id)).non_fatal();
            },
            Err(_) => {
                if let Some(client_id) = $screen.get_first_client_id() {
                    match $screen.get_active_tab_mut(client_id) {
                        Ok(active_tab) => {
                            $closure(active_tab, Some(client_id)).non_fatal();
                        },
                        Err(err) => Err::<(), _>(err).non_fatal(),
                    }
                } else {
                    match $screen.get_indexed_tab_mut(0) {
                        Some(first_tab) => {
                            $closure(first_tab, None).non_fatal();
                        },
                        None => {
                            log::error!("Not tabs found!");
                        },
                    }
                };
            },
        }
    };
}

type InitialTitle = String;
type HoldForCommand = Option<RunCommand>;

/// Result of overriding a single tab's layout
#[derive(Debug, Clone)]
pub struct TabOverrideResult {
    pub tab_index: usize,
    pub tab_name: Option<String>,
    pub tiled_layout: TiledPaneLayout,
    pub floating_layouts: Vec<FloatingPaneLayout>,
    pub swap_tiled_layouts: Option<Vec<SwapTiledLayout>>,
    pub swap_floating_layouts: Option<Vec<SwapFloatingLayout>>,
    pub new_terminal_pids: Vec<(u32, HoldForCommand)>,
    pub new_floating_pane_pids: Vec<(u32, HoldForCommand)>,
    pub plugin_ids: HashMap<RunPluginOrAlias, Vec<u32>>,
}

/// Instructions that can be sent to the [`Screen`].
#[derive(Debug, Clone)]
pub enum ScreenInstruction {
    PtyBytes(u32, VteBytes),
    /// `resurrect_commands "prefill"`: put this command line at the restored pane's prompt, once
    /// its shell is at one, as a bracketed paste. Never run - no newline is sent.
    PrefillPane(u32, String),
    /// The pty thread's once-a-second report of what each terminal pane is running, keyed by
    /// terminal id. Screen keeps it only to stamp `PaneInfo`.
    ///
    /// `detect_agents` rides along because the pty thread owns that option and Screen answers the
    /// question it governs. Sending it with the data it gates is what stops the two halves from
    /// disagreeing: there is no tick on which Screen has process info and a stale opinion about
    /// whether it may look at it.
    UpdatePaneProcessInfo {
        process_info: HashMap<u32, PaneProcessInfo>,
        detect_agents: bool,
        pane_frame_agent_name: bool,
    },
    PluginBytes(Vec<PluginRenderAsset>),
    Render,
    RenderToClients,
    SendVteInstructionToClients(Vec<ClientId>, String),
    NewPane(
        PaneId,
        Option<InitialTitle>,
        HoldForCommand,
        Option<Run>, // invoked with
        NewPanePlacement,
        bool, // start suppressed
        ClientTabIndexOrPaneId,
        Option<NotificationEnd>, // completion signal
        bool,                    // set_blocking
    ),
    OpenInPlaceEditor(PaneId, ClientTabIndexOrPaneId),
    TogglePaneEmbedOrFloating(ClientId, Option<NotificationEnd>),
    ToggleFloatingPanes(ClientId, Option<TerminalAction>, Option<NotificationEnd>),
    ShowFloatingPanes {
        client_id: ClientId,
        tab_id: Option<usize>,
        completion: Option<NotificationEnd>,
    },
    HideFloatingPanes {
        client_id: ClientId,
        tab_id: Option<usize>,
        completion: Option<NotificationEnd>,
    },
    AreFloatingPanesVisible {
        client_id: ClientId,
        tab_id: Option<usize>,
        completion: Option<NotificationEnd>,
    },
    WriteCharacter(
        Option<KeyWithModifier>,
        Vec<u8>,
        bool,
        ClientId,
        Option<NotificationEnd>,
    ), // bool ->
    // is_kitty_keyboard_protocol
    KeyToPopup(
        KeyWithModifier,
        Vec<u8>,
        bool,
        ClientId,
        Option<NotificationEnd>,
    ),
    Resize(ClientId, ResizeStrategy, Option<NotificationEnd>),
    SwitchFocus(ClientId, Option<NotificationEnd>),
    FocusNextPane(ClientId, Option<NotificationEnd>),
    FocusPreviousPane(ClientId, Option<NotificationEnd>),
    FocusLastPane(ClientId, Option<NotificationEnd>),
    MoveFocusLeft(ClientId, Option<NotificationEnd>),
    MoveFocusLeftOrPreviousTab(ClientId, Option<NotificationEnd>),
    MoveFocusDown(ClientId, Option<NotificationEnd>),
    MoveFocusUp(ClientId, Option<NotificationEnd>),
    MoveFocusRight(ClientId, Option<NotificationEnd>),
    MoveFocusRightOrNextTab(ClientId, Option<NotificationEnd>),
    MovePane(ClientId, Option<NotificationEnd>),
    MovePaneBackwards(ClientId, Option<NotificationEnd>),
    MovePaneUp(ClientId, Option<NotificationEnd>),
    MovePaneDown(ClientId, Option<NotificationEnd>),
    MovePaneRight(ClientId, Option<NotificationEnd>),
    MovePaneLeft(ClientId, Option<NotificationEnd>),
    Exit,
    SessionEnding,
    ClearScreen(ClientId, Option<NotificationEnd>),
    DumpScreen(
        Option<String>,
        ClientId,
        bool,
        Option<PaneId>,
        Option<NotificationEnd>,
        Option<ClientId>, // cli_client_id - used to send output to the CLI client's STDOUT
        bool,             // ansi - preserve ANSI styling in the dump output
    ),
    DumpLayout(Option<PathBuf>, ClientId, Option<NotificationEnd>), // PathBuf is the default configured
    // shell
    SaveSession(ClientId, Option<NotificationEnd>),
    DumpLayoutToPlugin {
        plugin_id: PluginId,
        tab_index: Option<usize>,
        response_channel: crossbeam::channel::Sender<DumpSessionLayoutResponse>,
    },
    GetFocusedPaneInfo {
        client_id: ClientId,
        response_channel: crossbeam::channel::Sender<GetFocusedPaneInfoResponse>,
    },
    GetPaneInfo {
        pane_id: PaneId,
        response_channel: crossbeam::channel::Sender<Option<PaneInfo>>,
    },
    GetTabInfo {
        tab_id: usize,
        response_channel: crossbeam::channel::Sender<Option<TabInfo>>,
    },
    EditScrollback(ClientId, bool, Option<NotificationEnd>),
    GetPaneScrollback {
        pane_id: PaneId,
        client_id: ClientId,
        get_full_scrollback: bool,
        response_channel: crossbeam::channel::Sender<PaneScrollbackResponse>,
    },
    ScrollUp(ClientId, Option<NotificationEnd>),
    ScrollUpAt(Position, ClientId, Option<NotificationEnd>),
    ScrollDown(ClientId, Option<NotificationEnd>),
    ScrollDownAt(Position, ClientId, Option<NotificationEnd>),
    ScrollToBottom(ClientId, Option<NotificationEnd>),
    ScrollToTop(ClientId, Option<NotificationEnd>),
    ScrollToPreviousPrompt(ClientId, Option<NotificationEnd>),
    ScrollToNextPrompt(ClientId, Option<NotificationEnd>),
    SelectCommandAtScrollPosition(ClientId, Option<NotificationEnd>),
    CopyLastCommandOutput(ClientId, Option<NotificationEnd>),
    ClearCommandOutputFlash(PaneId),
    PageScrollUp(ClientId, Option<NotificationEnd>),
    PageScrollDown(ClientId, Option<NotificationEnd>),
    HalfPageScrollUp(ClientId, Option<NotificationEnd>),
    HalfPageScrollDown(ClientId, Option<NotificationEnd>),
    ClearScroll(ClientId),
    CloseFocusedPane(ClientId, Option<NotificationEnd>),
    ToggleActiveTerminalFullscreen(ClientId, Option<NotificationEnd>),
    ToggleActiveTerminalNoUiFullscreen(ClientId, Option<NotificationEnd>),
    TogglePaneFrames(Option<NotificationEnd>),
    ToggleStackListOrientation(ClientId, Option<NotificationEnd>),
    ToggleStackListOrientationWithPaneId(PaneId, Option<NotificationEnd>),
    SetPaneFrameStyle(PaneFrameStyle, Option<NotificationEnd>),
    SetSelectable(PaneId, bool),
    ShowPluginCursor(u32, ClientId, Option<(usize, usize)>),
    ClosePane(
        PaneId,
        Option<ClientId>,
        Option<NotificationEnd>,
        Option<i32>,
    ), // i32 -> optional exit
    // status
    HoldPane(PaneId, Option<i32>, RunCommand),
    UpdatePaneName(Vec<u8>, ClientId, Option<NotificationEnd>),
    UndoRenamePane(ClientId, Option<NotificationEnd>),
    NewTab(
        Option<PathBuf>,
        Option<TerminalAction>,
        Option<TiledPaneLayout>,
        Vec<FloatingPaneLayout>,
        Option<String>,
        // `None` falls back to `Screen::default_layout`'s swap layouts.
        (
            Option<Vec<SwapTiledLayout>>,
            Option<Vec<SwapFloatingLayout>>,
        ),
        Option<Vec<CommandOrPlugin>>, // initial_panes
        bool,                         // block_on_first_terminal
        bool,                         // should_change_focus_to_new_tab
        (ClientId, bool),             // bool -> is_web_client
        Option<NotificationEnd>,      // completion signal
    ),
    /// Apply layout to tab with given stable ID.
    ///
    /// The sixth parameter (usize) is a stable identifier (not position) from the
    /// NewTab → ApplyLayout async flow that passes IDs between threads.
    ApplyLayout(
        TiledPaneLayout,
        Vec<FloatingPaneLayout>,
        Vec<(u32, HoldForCommand)>, // new pane pids
        Vec<(u32, HoldForCommand)>, // new floating pane pids
        HashMap<RunPluginOrAlias, Vec<u32>>,
        usize,                          // tab_id - stable identifier from NewTab instruction
        bool,                           // should change focus to new tab
        (ClientId, bool),               // bool -> is_web_client
        Option<NotificationEnd>,        // regular completion signal
        Option<(u32, NotificationEnd)>, // blocking_terminal (terminal_id, completion_tx)
    ),
    SwitchTabNext(ClientId, Option<NotificationEnd>),
    SwitchTabPrev(ClientId, Option<NotificationEnd>),
    ToggleActiveSyncTab(ClientId, Option<NotificationEnd>),
    CloseTab(ClientId, Option<NotificationEnd>),
    /// fork addition: the tab-mode close key. Closes the client's tab if it holds one selectable
    /// pane at most, and launches the confirmation prompt otherwise.
    CloseTabOrConfirm(ClientId, Option<NotificationEnd>),
    GoToTab(u32, Option<ClientId>, Option<NotificationEnd>), // this Option is a hacky workaround, please do not copy this behaviour
    GoToTabName(
        String,
        Option<TerminalAction>, // default_shell
        bool,                   // create the tab if it does not exist
        bool,                   // leave focus where it is
        Option<ClientId>,
        Option<NotificationEnd>,
    ),
    ToggleTab(ClientId, Option<NotificationEnd>),
    UpdateTabName(Vec<u8>, ClientId, Option<NotificationEnd>),
    UndoRenameTab(ClientId, Option<NotificationEnd>),
    MoveTabLeft(ClientId, Option<NotificationEnd>),
    MoveTabRight(ClientId, Option<NotificationEnd>),
    GoToTabWithId(usize, Option<ClientId>, Option<NotificationEnd>),
    CloseTabWithId(usize, Option<NotificationEnd>),
    RenameTabWithId(usize, Vec<u8>, Option<NotificationEnd>),
    BreakPanesToTabWithId {
        pane_ids: Vec<PaneId>,
        tab_id: usize,
        should_change_focus_to_target_tab: bool,
        client_id: ClientId,
        completion_tx: Option<NotificationEnd>,
    },
    RecomputeTabSize(ClientId, Size),
    TerminalPixelDimensions(ClientId, PixelDimensions),
    TerminalBackgroundColor(String),
    TerminalForegroundColor(String),
    TerminalColorRegisters(Vec<(usize, String)>),
    SetKittyGraphicsSupport {
        client_id: ClientId,
        supported: bool,
        local_media: bool,
    },
    SetKittyZlibSupport {
        client_id: ClientId,
        supported: bool,
    },
    SetSixelSupport {
        client_id: ClientId,
        supported: bool,
    },
    SetStructuredRenderSupport {
        client_id: ClientId,
        supported: bool,
        row_shifts: bool,
    },
    SetClipboardPasteSupport {
        client_id: ClientId,
        supported: bool,
        shortcut: Option<String>,
    },
    PasteFromClipboard {
        client_id: ClientId,
        pane_id: zellij_utils::data::PaneId,
    },
    RenderFrameAck {
        client_id: ClientId,
        seq: u64,
    },
    /// A pane's Grid intercepted an app-in-pane whitelisted query; Screen
    /// assigns a token, queues the forward, and dispatches to the client.
    /// `query` carries the classified form so Screen can match on it
    /// directly (for cache-fallback synthesis) without re-parsing bytes.
    ForwardHostQuery {
        pane_id: PaneId,
        query: crate::host_query::HostQuery,
    },
    NestedSessionMessageFromPane {
        pane_id: PaneId,
        message: NestedSessionMessage,
    },
    NestedGuestPingTick {
        pane_id: PaneId,
    },
    PromptReturnedInPane {
        pane_id: PaneId,
    },
    NestedSessionMessageFromHost {
        client_id: ClientId,
        message: NestedSessionMessage,
    },
    GetNestedSessionKeybinds {
        pane_id: PaneId,
        response_channel: crossbeam::channel::Sender<NestedSessionKeybindsResponse>,
    },
    GuestModalChoice {
        client_id: ClientId,
        pane_id: PaneId,
        outcome: GuestModalOutcome,
    },
    ConfirmQuit(ClientId),
    SetOnQuit(zellij_utils::input::options::OnQuit),
    CloseDialogueAnswer {
        client_id: ClientId,
        request_id: u64,
        result: zellij_utils::prompt::PromptResult,
    },
    /// The client observed the host's reply to a previously forwarded
    /// query (closed by the Primary-DA barrier or the 500 ms timeout).
    /// The reply bytes are written verbatim to the originating pane.
    ForwardedReplyFromHost {
        token: u32,
        reply_bytes: Vec<u8>,
    },
    /// Internal: a forwarded reply (or its cache-fallback synthesis,
    /// or a locally-answered query like `ColorPaletteMode`) is ready
    /// to be delivered to the originating pane. Routed through the
    /// owning Tab so that the bytes are written to PTY *and* any
    /// PTY input that arrived while the pane was forward-paused is
    /// drained and re-fed through vte in stream order. This preserves
    /// query/reply ordering even when sync replies (DA1, DSR, DECQRM)
    /// would otherwise race ahead of an async host round-trip.
    ResumePaneAfterForward {
        pane_id: PaneId,
        reply_bytes: Vec<u8>,
    },
    /// The host terminal reported a color-palette theme mode (DSR 997 reply
    /// to `CSI ? 996 n`, or unsolicited notification while `CSI ? 2031 h`
    /// is enabled). Triggers auto-theme switch (when configured), the
    /// `HostTerminalThemeChanged` plugin event, and per-pane DSR forwarding
    /// for panes that opted in via `CSI ? 2031 h`.
    HostTerminalThemeChanged(HostTerminalThemeMode),
    /// Manual theme actions issued via the CLI (e.g. `zellij action set-dark-theme`)
    /// or a keybinding. They share the same convergence point as
    /// `HostTerminalThemeChanged`, but additionally surface a CLI-friendly error
    /// via `NotificationEnd` if `theme_dark` and `theme_light` are not both set
    /// (the auto-switch gate). "Last one wins": these compete naively with
    /// terminal-driven notifications via the dedupe in
    /// `update_host_terminal_theme_mode`.
    SetDarkTheme(Option<NotificationEnd>),
    SetLightTheme(Option<NotificationEnd>),
    ToggleTheme(Option<NotificationEnd>),
    ChangeMode(
        InputMode,
        Option<InputMode>,
        ClientId,
        Option<NotificationEnd>,
    ),
    ChangeModeForAllClients(InputMode, Option<InputMode>, Option<NotificationEnd>),
    MouseEvent(MouseEvent, ClientId, Option<NotificationEnd>),
    Copy(ClientId, Option<NotificationEnd>),
    AddClient(
        ClientId,
        bool,                // is_web_client
        Size,                // client viewport size
        Option<usize>,       // tab position to focus
        Option<(u32, bool)>, // (pane_id, is_plugin) => pane_id to focus
    ),
    /// The terminal device a client is attached to, as the client reported it at startup.
    ///
    /// Its own instruction because the two ways a client arrives - creating the session and
    /// attaching to one - reach `Screen` through different messages, and the tty is equally true
    /// of both. `None` is a client with no controlling terminal.
    SetClientTty(ClientId, Option<String>),
    /// Re-ask the session-wide warning questions - both can change under a running server.
    RecheckSessionWarnings,
    RemoveClient(ClientId),
    UpdateSearch(Vec<u8>, ClientId, Option<NotificationEnd>),
    SearchDown(ClientId, Option<NotificationEnd>),
    SearchUp(ClientId, Option<NotificationEnd>),
    SearchToggleCaseSensitivity(ClientId, Option<NotificationEnd>),
    SearchToggleWholeWord(ClientId, Option<NotificationEnd>),
    SearchToggleWrap(ClientId, Option<NotificationEnd>),
    AddRedPaneFrameColorOverride(Vec<PaneId>, Option<String>), // Option<String> => optional error text
    ClearPaneFrameColorOverride(Vec<PaneId>),
    SetTabBellFlash(usize, bool), // tab_id, is_flashing
    HostTerminalFocusChanged(ClientId, bool),
    SetClientHostTerminalEnv(ClientId, BTreeMap<String, String>),
    ForwardDesktopNotifications {
        pane_id: u32,
        notifications: Vec<PendingNotification>,
    },
    PreviousSwapLayout(ClientId, Option<NotificationEnd>),
    NextSwapLayout(ClientId, Option<NotificationEnd>),
    ApplyTiledSwapLayout(ClientId, String, Option<NotificationEnd>),
    ApplyFloatingSwapLayout(ClientId, String, Option<NotificationEnd>),
    OverrideLayout(
        Option<PathBuf>,        // cwd (applies to all tabs)
        Option<TerminalAction>, // default_shell (applies to all tabs)
        Vec<TabLayoutInfo>,     // layouts for each tab to override
        bool,                   // retain_existing_terminal_panes
        bool,                   // retain_existing_plugin_panes
        bool,                   // apply_only_to_focused_tab
        ClientId,
        Option<NotificationEnd>,
    ),
    OverrideLayoutComplete(
        Vec<TabOverrideResult>, // results for each tab
        bool,                   // retain_existing_terminal_panes
        bool,                   // retain_existing_plugin_panes
        ClientId,
        Option<NotificationEnd>,
    ),
    QueryTabNames(ClientId, Option<NotificationEnd>),
    NewTiledPluginPane(
        RunPluginOrAlias,
        Option<String>,
        bool,
        Option<PathBuf>,
        ClientId,
        Option<NotificationEnd>,
        Option<usize>, // tab_id
        bool,
    ), // Option<String> is
    // optional pane title, bool is skip cache, Option<PathBuf> is an optional cwd
    NewFloatingPluginPane(
        RunPluginOrAlias,
        Option<String>,
        bool,
        Option<PathBuf>,
        Option<FloatingPaneCoordinates>,
        ClientId,
        Option<NotificationEnd>,
        Option<usize>, // tab_id
        bool,
    ), // Option<String> is an
    // optional pane title, bool
    // is skip cache, Option<PathBuf> is an optional cwd
    NewInPlacePluginPane(
        RunPluginOrAlias,
        Option<String>,
        PaneId,
        bool,
        bool,
        ClientId,
        Option<NotificationEnd>,
        Option<usize>, // tab_id
        bool,
    ), // Option<String> is an
    // optional pane title, first bool is skip cache, second bool is close_replaced_pane
    StartOrReloadPluginPane(RunPluginOrAlias, Option<String>, Option<NotificationEnd>),
    AddPlugin(
        Option<bool>, // should_float
        bool,         // should be opened in place
        bool,         // close_replaced_pane
        RunPluginOrAlias,
        Option<String>, // pane title
        Option<usize>,  // tab index
        u32,            // plugin id
        Option<PaneId>,
        Option<PathBuf>, // cwd
        bool,            // start suppressed
        Option<FloatingPaneCoordinates>,
        Option<bool>, // should focus plugin
        Option<ClientId>,
        Option<NotificationEnd>, // completion signal
    ),
    UpdatePluginLoadingStage(u32, LoadingIndication), // u32 - plugin_id
    StartPluginLoadingIndication(u32, LoadingIndication, Option<ClientId>), // u32 - plugin_id
    ProgressPluginLoadingOffset(u32),                 // u32 - plugin id
    RequestStateUpdateForPlugins,
    LaunchOrFocusPlugin(
        RunPluginOrAlias,
        bool,
        bool,
        bool,
        bool,
        Option<PaneId>,
        bool,
        ClientId,
        Option<NotificationEnd>,
        Option<usize>, // tab_id
    ), // bools are: should_float, move_to_focused_tab, should_open_in_place, close_replaced_pane, Option<PaneId> is the pane id to replace, bool following it is skip_cache
    LaunchPlugin(
        RunPluginOrAlias,
        bool,
        bool,
        bool,
        Option<PaneId>,
        bool,
        Option<PathBuf>,
        ClientId,
        Option<NotificationEnd>,
        Option<usize>, // tab_id
        bool,
    ), // bools are: should_float, should_open_in_place, close_replaced_pane, Option<PaneId> is the pane id to replace, Option<PathBuf> is an optional cwd, bool after is skip_cache
    SuppressPane(PaneId, ClientId),
    UnsuppressPane(PaneId, bool), // bool -> should float if hidden
    UnsuppressOrExpandPane(PaneId, bool), // bool -> should float if hidden
    FocusPaneWithId(PaneId, bool, bool, ClientId, Option<NotificationEnd>), // bools:
    // should_float_if_hidden,
    // should_be_in_place_if_hidden
    RenamePane(PaneId, Vec<u8>, Option<NotificationEnd>),
    RenameActivePane(Vec<u8>, ClientId, Option<NotificationEnd>),
    RenameTab(usize, Vec<u8>, Option<NotificationEnd>),
    RequestPluginPermissions(
        u32, // u32 - plugin_id
        PluginPermission,
    ),
    BreakPane(Option<TerminalAction>, ClientId, Option<NotificationEnd>),
    BreakPaneRight(ClientId, Option<NotificationEnd>),
    BreakPaneLeft(ClientId, Option<NotificationEnd>),
    UpdateSessionInfos(
        BTreeMap<String, SessionInfo>, // String is the session name
        BTreeMap<String, Duration>,    // resurrectable sessions - <name, created>
        Option<(u32, ClientId)>,
    ),
    ReplacePane(
        PaneId,
        HoldForCommand,
        Option<InitialTitle>,
        Option<Run>,
        bool, // close replaced pane
        ClientTabIndexOrPaneId,
        Option<NotificationEnd>, // completion signal
    ),
    SerializeLayoutForResurrection,
    RenameSession(String, ClientId, Option<NotificationEnd>), // String -> new name
    UpdateSessionNameDraft(Vec<u8>, ClientId, Option<NotificationEnd>),
    UndoRenameSession(ClientId, Option<NotificationEnd>),
    ListClientsMetadata(Option<PathBuf>, ClientId, bool, Option<NotificationEnd>), // Option<PathBuf> - default shell, bool - render as JSON
    ListPanes {
        show_all: bool,
        response_channel: crossbeam::channel::Sender<ListPanesResponse>,
    },
    ResolvePaneTarget {
        target: PaneTarget,
        response_channel: crossbeam::channel::Sender<Option<PaneId>>,
    },
    /// fork addition: brings back the newest closed terminal pane, or the newest one that had
    /// `handle`. See `crate::closed_panes`.
    ReopenPane {
        handle: Option<String>,
        default_shell: Option<TerminalAction>,
        client_id: ClientId,
        completion_tx: Option<NotificationEnd>,
    },
    /// fork addition: the closed panes a reopen can bring back, newest first.
    ListClosedPanes {
        response_channel: crossbeam::channel::Sender<Vec<ClosedPane>>,
    },
    /// fork addition: `send-message`. Deliver a message to the agent in this terminal pane now,
    /// or hold it; the record says which. See `crate::agent_mail`.
    SendAgentMessage {
        terminal_id: u32,
        text: String,
        from: String,
        from_name: Option<String>,
        from_tab: Option<String>,
        from_person: Option<String>,
        reply_to: Option<String>,
        expire_s: u64,
        /// The sender asks to be told when a held message is delivered.
        receipt: bool,
        response_channel: crossbeam::channel::Sender<zellij_utils::agent_mail::MessageRecord>,
    },
    /// fork addition: `message-status`: one message's record, or every record. `None` answers an
    /// id this session does not know.
    AgentMessageStatus {
        id: Option<String>,
        response_channel:
            crossbeam::channel::Sender<Option<Vec<zellij_utils::agent_mail::MessageRecord>>>,
    },
    /// fork addition: `message-show`: one message and its whole text. `None` answers an id this
    /// session does not know.
    AgentMessageShow {
        id: String,
        response_channel: crossbeam::channel::Sender<Option<crate::agent_mail::Stored>>,
    },
    /// fork addition: `message-cancel`: take a held message out, never to be typed in. See
    /// `Mailbox::cancel` for the answer.
    AgentMessageCancel {
        id: String,
        response_channel: crossbeam::channel::Sender<
            Result<
                zellij_utils::agent_mail::MessageRecord,
                Option<zellij_utils::agent_mail::MessageRecord>,
            >,
        >,
    },
    /// fork addition: try the held messages again, and expire the overdue ones. Sent once a
    /// second while any are held.
    DrainAgentMessages,
    /// fork addition: the answer to a message posted to an OpenCode agent's own server: `Ok`
    /// with the server's port, or why it did not go in. See `crate::opencode_api`.
    OpenCodeMessagePosted {
        id: String,
        outcome: Result<u16, String>,
    },
    /// fork addition: the pty is about to hand over a reopened pane, which takes back this
    /// handle the moment a tab takes it - before the creation is reported.
    ExpectReopenedPane {
        terminal_id: u32,
        handle: String,
    },
    ListTabs {
        client_id: ClientId,
        response_channel: crossbeam::channel::Sender<ListTabsResponse>,
    },
    GetCurrentTabInfo {
        client_id: ClientId,
        response_channel: crossbeam::channel::Sender<Option<TabInfo>>,
    },
    Reconfigure {
        client_id: ClientId,
        keybinds: SharedKeybinds,
        default_mode: InputMode,
        theme: Styling,
        /// Resolved styling for `theme_dark`. When both this and
        /// `host_theme_light` are `Some`, Screen auto-switches the active
        /// palette in response to host CSI 2031 / DSR 997 notifications.
        host_theme_dark: Option<Styling>,
        /// Resolved styling for `theme_light`. See `host_theme_dark`.
        host_theme_light: Option<Styling>,
        explicit_theme_hue: Option<ThemeHue>,
        simplified_ui: bool,
        default_shell: Option<PathBuf>,
        pane_frame_style: PaneFrameStyle,
        copy_command: Option<String>,
        copy_to_clipboard: Option<Clipboard>,
        copy_on_select: bool,
        auto_layout: bool,
        rounded_corners: bool,
        hide_session_name: bool,
        border_style: BorderStyle,
        floating_border_style: BorderStyle,
        stacked_resize: bool,
        stacked_pane_list: bool,
        default_editor: Option<PathBuf>,
        advanced_mouse_actions: bool,
        mouse_scroll_resize: bool,
        scroll_mode_sync: bool,
        mouse_hover_effects: bool,
        mouse_hover_tips: bool,
        visual_bell: bool,
        bell_clear_delay_ms: u64,
        focus_follows_mouse: bool,
        mouse_click_through: bool,
        context_menu_enabled: bool,
        osc133_command_selection: bool,
        word_separators: String,
        host_notification_protocol: HostNotificationProtocol,
        nested_session_handling: NestedSessionHandling,
        dangerously_enable_paste_buffer_read: bool,
        default_floating_size: Option<DefaultFloatingSize>,
        input_while_scrolled: InputWhileScrolled,
        command_pane_on_clean_exit: CommandPaneOnCleanExit,
    },
    RerunCommandPane(u32, Option<NotificationEnd>), // u32 - terminal pane id
    ResizePaneWithId(ResizeStrategy, PaneId),
    EditScrollbackForPaneWithId(PaneId, Option<NotificationEnd>),
    WriteToPaneId(Vec<u8>, PaneId, Option<NotificationEnd>),
    Paste(Vec<u8>, Option<PaneId>, ClientId, Option<NotificationEnd>),
    SetPaneColor(
        PaneId,
        Option<String>,
        Option<String>,
        Option<NotificationEnd>,
    ),
    WriteKeyToPaneId(
        Option<KeyWithModifier>,
        Vec<u8>,
        bool, // is_kitty_keyboard_protocol
        PaneId,
        Option<NotificationEnd>,
    ),
    CopyTextToClipboard(String, u32), // String - text to copy, u32 - plugin_id
    MovePaneWithPaneId(PaneId),
    MovePaneWithPaneIdInDirection(PaneId, Direction),
    ClearScreenForPaneId(PaneId),
    ScrollUpInPaneId(PaneId),
    ScrollDownInPaneId(PaneId),
    ScrollToTopInPaneId(PaneId),
    ScrollToBottomInPaneId(PaneId),
    PageScrollUpInPaneId(PaneId),
    PageScrollDownInPaneId(PaneId),
    TogglePaneIdFullscreen(PaneId),
    SetMobileRenderPreferences {
        client_id: ClientId,
        single_pane: bool,
        fit: bool,
    },
    TogglePaneEmbedOrEjectForPaneId(PaneId),
    MovePaneBetweenLayersForPaneId(PaneId, Option<ClientId>),
    CloseTabWithIndex(usize),
    BreakPanesToNewTab {
        pane_ids: Vec<PaneId>,
        default_shell: Option<TerminalAction>,
        should_change_focus_to_new_tab: bool,
        new_tab_name: Option<String>,
        client_id: ClientId,
        completion_tx: Option<NotificationEnd>,
    },
    BreakPanesToTabWithIndex {
        pane_ids: Vec<PaneId>,
        tab_index: usize,
        should_change_focus_to_new_tab: bool,
        client_id: ClientId,
        completion_tx: Option<NotificationEnd>,
    },
    ListClientsToPlugin(PluginId, ClientId),
    TogglePanePinned(ClientId, Option<NotificationEnd>),
    SetFloatingPanePinned(PaneId, bool),
    StackPanes(Vec<PaneId>, ClientId, Option<NotificationEnd>),
    ChangeFloatingPanesCoordinates(
        Vec<(PaneId, FloatingPaneCoordinates)>,
        bool,
        Option<NotificationEnd>,
    ),
    TogglePaneBorderless(PaneId, Option<NotificationEnd>),
    SetPaneBorderless(PaneId, bool, Option<NotificationEnd>),
    SetPaneBorderStyle(PaneId, BorderStyleOverride, Option<NotificationEnd>),
    AddHighlightPaneFrameColorOverride(Vec<PaneId>, Option<String>), // Option<String> => optional
    // message
    GroupAndUngroupPanes(Vec<PaneId>, Vec<PaneId>, bool, ClientId), // panes_to_group, panes_to_ungroup, bool -> for all clients
    HighlightAndUnhighlightPanes(Vec<PaneId>, Vec<PaneId>, ClientId), // panes_to_highlight, panes_to_unhighlight
    FloatMultiplePanes(Vec<PaneId>, ClientId),
    EmbedMultiplePanes(Vec<PaneId>, ClientId),
    TogglePaneInGroup(ClientId, Option<NotificationEnd>),
    ToggleGroupMarking(ClientId, Option<NotificationEnd>),
    SessionSharingStatusChange(bool),
    SetMouseSelectionSupport(PaneId, bool),
    SetPaneCollapsed(PaneId, bool),
    InterceptKeyPresses(PluginId, ClientId),
    ClearKeyPressesIntercepts(ClientId),
    TogglePaneIdInGroup(PaneId, ClientId, Option<NotificationEnd>),
    StartRenamePaneWithPaneId(PaneId, ClientId),
    StartRenameTabWithTabId(usize, ClientId),
    OpenContextMenuFromPlugin {
        plugin_id: u32,
        client_id: ClientId,
        target: ContextMenuTarget,
        line: usize,
        column: usize,
    },
    OpenSessionCard(ClientId, Option<u64>),
    TerminalInputSubmitted(ClientId),
    TerminalEscapePressed(ClientId),
    ToggleSessionCard(ClientId, Option<NotificationEnd>),
    WaitForPaneExit(PaneId, NotificationEnd),
    SetPopupFocused {
        plugin_id: u32,
        focused: bool,
    },
    PopupToFloatingPane {
        plugin_id: u32,
        coordinates: Option<FloatingPaneCoordinates>,
    },
    ShowSwapLayoutNotification(ClientId),
    SetSwapLayoutNotification(bool),
    ToggleBars(Vec<String>, ClientId, Option<NotificationEnd>),
    HideBars(Vec<String>, ClientId, Option<NotificationEnd>),
    ShowBars(ClientId, Option<NotificationEnd>),
    HideBarByPaneId(PaneId, ClientId, Option<NotificationEnd>),
    SetHiddenBarsNotification(bool),
    /// fork addition: the config's `pane_frame_handle`, at a reload.
    SetPaneFrameHandle(bool),
    /// fork addition: the agent-message guard's windows from the config, at a reload:
    /// `agent_message_quiet` and `agent_startup_grace`, in milliseconds.
    SetAgentMailTimings {
        quiet_ms: u64,
        startup_ms: u64,
    },
    /// fork addition: the input guard's settings from the config, at a reload.
    SetInputGuard {
        guard_ms: u64,
        typing: crate::input_guard::Typing,
        wait_idle_ms: u64,
        wait_max_ms: u64,
    },
    /// fork addition: an agent's CLI call (the CLI client id) is about to run; note where every
    /// client is looking, to compare with after it.
    InputGuardSnapshot(ClientId),
    /// fork addition: that call ran; guard every client whose pane, tab or mode it moved.
    InputGuardArm(ClientId),
    /// fork addition: the guard's clock, while a guard holds: repaint the marker as guards end.
    InputGuardTick,
    /// fork addition: the person's own plain typing, sent instead of `WriteCharacter` while the
    /// input guard is on, so it can be routed to the pane they were in.
    PersonWrite(
        Option<KeyWithModifier>,
        Vec<u8>,
        bool,
        ClientId,
        Option<NotificationEnd>,
    ),
    SetModeHintsWhenBarsHidden(bool),
    SetGraphemeClusters(bool),
    GetSessionPreview {
        tab_index: Option<usize>,
        pane_id: Option<(u32, bool)>,
        anchor: Option<zellij_utils::data::PreviewAnchor>,
        response_channel: crossbeam::channel::Sender<zellij_utils::data::SessionPreview>,
    },
    GetSessionAttention {
        include_command_text: bool,
        response_channel: crossbeam::channel::Sender<zellij_utils::attention::SessionAttention>,
    },
    GlobalAttentionUpdate(zellij_utils::attention::GlobalAttention),
    ClientSessionHistory {
        client_id: ClientId,
        history: zellij_utils::session_history::SessionHistory,
        arrival: Option<zellij_utils::session_history::SessionArrival>,
        arrived_from: Option<String>,
    },
    UpdateClientSessionHistory {
        client_id: ClientId,
        history: zellij_utils::session_history::SessionHistory,
    },
    GoToNextAttention(ClientId, Option<NotificationEnd>),
    MarkPaneSeen {
        session: Option<String>,
        pane_id: Option<zellij_utils::data::PaneId>,
        client_id: ClientId,
        completion: Option<NotificationEnd>,
    },
    MarkAllSeen {
        session: Option<String>,
        this_session: bool,
        completion: Option<NotificationEnd>,
    },
    SessionPaneCommand {
        session_name: Option<String>,
        command: SessionPaneCommand,
        client_id: ClientId,
        completion: Option<NotificationEnd>,
    },
    OpenPluginPopup {
        requesting_plugin_id: u32,
        client_id: ClientId,
        run_plugin_or_alias: RunPluginOrAlias,
        line: usize,
        column: usize,
        width: usize,
        height: usize,
        options: zellij_utils::data::PopupOptions,
    },
    AddPopup {
        plugin_id: u32,
        client_id: ClientId,
        tab_id: usize,
        run_plugin_or_alias: RunPluginOrAlias,
        placement: crate::tab::PopupPlacement,
        behavior: crate::tab::PopupBehavior,
        width: usize,
        height: usize,
        anchor_pane: Option<PaneId>,
    },
    OpenPipePopup {
        pipe_id: String,
        run_plugin_or_alias: RunPluginOrAlias,
        caller_pane_id: Option<PaneId>,
        placement: zellij_utils::data::PipePopupPlacement,
        focused: bool,
        capture_all_keys: bool,
        outside_click: zellij_utils::data::OutsideClick,
    },
    OpenPromptPopup {
        caller: crate::plugins::PromptCaller,
        owner_client_id: ClientId,
        caller_pane_id: Option<PaneId>,
        run_plugin_or_alias: RunPluginOrAlias,
        placement: Option<zellij_utils::prompt::PromptPlacement>,
        focused: bool,
        capture_all_keys: bool,
        outside_click: zellij_utils::data::OutsideClick,
    },
    CloseTopPopup(ClientId),
    ScrollPopup(ClientId, crate::route::PopupScroll),
    DismissInfoPopups(ClientId, Option<NotificationEnd>),
    OpenContextMenu(ClientId, Option<NotificationEnd>),
    SetPopupSize {
        plugin_id: u32,
        width: usize,
        height: usize,
    },
    RevealPopup(u32),
    UpdateContextMenuConfig(ClientId, ContextMenuConfig),
    UpdateMousebinds(ClientId, Arc<Mousebinds>),
    GetContextMenuItemActions {
        plugin_id: u32,
        client_id: ClientId,
        index: usize,
        response_channel: crossbeam::channel::Sender<Vec<Action>>,
    },
    ReplacePaneWithExistingPane(PaneId, PaneId, bool, Option<NotificationEnd>), // bool -> suppress_replaced_pane
    AddWatcherClient(ClientId, Size),
    RemoveWatcherClient(ClientId),
    SetFollowedClient(ClientId),
    WatcherTerminalResize(ClientId, Size),
    ClearMouseHelpText(ClientId),
    UpdateAvailableLayouts(Vec<LayoutInfo>, Vec<LayoutWithError>),
    SetPluginRegexHighlights {
        pane_id: PaneId,
        plugin_id: u32,
        highlights: Vec<RegexHighlight>,
    },
    ClearPluginHighlights {
        pane_id: PaneId,
        plugin_id: u32,
    },
    ClearAllPluginHighlights(u32), // plugin_id — clears across all panes
    SubscribeToPaneRenders {
        client_id: ClientId,
        pane_ids: Vec<zellij_utils::data::PaneId>,
        scrollback: Option<usize>,
        ansi: bool,
    },
    NotifyPaneClosedToSubscribers {
        pane_id: zellij_utils::data::PaneId,
    },
    SubscribeToEvents {
        client_id: ClientId,
        filter: zellij_utils::session_events::CliEventFilter,
    },
    NotifyEventSubscribers(zellij_utils::session_events::CliEvent),
    MirrorAttach {
        subscriber_id: crate::pane_mirror::MirrorSubscriberId,
        attach: zellij_utils::pane_mirror::MirrorAttach,
        outbox: crate::pane_mirror::MirrorOutbox,
    },
    MirrorInput {
        subscriber_id: crate::pane_mirror::MirrorSubscriberId,
        input: zellij_utils::pane_mirror::MirrorInput,
    },
    MirrorResize {
        subscriber_id: crate::pane_mirror::MirrorSubscriberId,
        size: Size,
        focused: bool,
        resize_allowed: bool,
    },
    MirrorFrameAck {
        subscriber_id: crate::pane_mirror::MirrorSubscriberId,
        seq: u64,
    },
    MirrorDetach {
        subscriber_id: crate::pane_mirror::MirrorSubscriberId,
    },
    MirrorPark {
        subscriber_id: crate::pane_mirror::MirrorSubscriberId,
    },
    MirrorUnpark {
        subscriber_id: crate::pane_mirror::MirrorSubscriberId,
        resize_allowed: bool,
    },
    ToggleMirrorResize(ClientId, Option<NotificationEnd>),
    SetMirrorResizesSourcePane(bool),
    MirrorTick,
    MirrorTransportEvent {
        view_id: u32,
        generation: u64,
        event: zellij_utils::pane_mirror::MirrorTransportEvent,
    },
    SetLiveView {
        plugin_pane_id: u32,
        client_id: ClientId,
        view: Option<zellij_utils::data::LiveView>,
    },
    SetLiveViewInput {
        plugin_pane_id: u32,
        client_id: ClientId,
        capture: bool,
    },
    ClearLiveViewsOfPlugin(u32),
    ReleaseLiveViewInputWithKey(ClientId),
    ReportLiveViewCaptureChange,
    SetLiveViewReleaseKey(Option<String>),
    /// fork addition: `zellij action watch` - start a session event stream for this client.
    SubscribeToSessionEvents {
        client_id: ClientId,
        agents_only: bool,
    },
    /// fork addition: the event stream's own tick, while it has a subscriber.
    SessionEventTick,
    DesktopNotificationResponse(Vec<u8>, ClientId),
    UpdateBackgroundPluginSubscriptions(PluginId, ClientId, HashSet<EventType>),
    RemoveBackgroundPluginSubscriptions(PluginId),
    ClearHintTextCache,
    BroadcastModeUpdate(ModeInfo, Option<ClientId>), // ModeInfo, optional specific client_id (None = all clients)
    // Pane-targeting CLI variants
    ScrollUpWithPaneId(PaneId, Option<NotificationEnd>),
    ScrollDownWithPaneId(PaneId, Option<NotificationEnd>),
    ScrollToTopWithPaneId(PaneId, Option<NotificationEnd>),
    ScrollToBottomWithPaneId(PaneId, Option<NotificationEnd>),
    PageScrollUpWithPaneId(PaneId, Option<NotificationEnd>),
    PageScrollDownWithPaneId(PaneId, Option<NotificationEnd>),
    HalfPageScrollUpWithPaneId(PaneId, Option<NotificationEnd>),
    HalfPageScrollDownWithPaneId(PaneId, Option<NotificationEnd>),
    ResizeWithPaneId(PaneId, ResizeStrategy, Option<NotificationEnd>),
    MovePaneWithPaneIdCli(PaneId, Option<Direction>, Option<NotificationEnd>),
    MovePaneBackwardsWithPaneId(PaneId, Option<NotificationEnd>),
    ClearScreenWithPaneId(PaneId, Option<NotificationEnd>),
    EditScrollbackWithPaneId(PaneId, bool, Option<NotificationEnd>),
    ToggleFullscreenWithPaneId(PaneId, Option<NotificationEnd>),
    ToggleNoUiFullscreenWithPaneId(PaneId, Option<NotificationEnd>),
    TogglePaneEmbedOrFloatingWithPaneId(PaneId, Option<ClientId>, Option<NotificationEnd>),
    CloseFocusWithPaneId(PaneId, Option<NotificationEnd>),
    RenamePaneWithPaneId(PaneId, Vec<u8>, Option<NotificationEnd>),
    UndoRenamePaneWithPaneId(PaneId, Option<NotificationEnd>),
    TogglePanePinnedWithPaneId(PaneId, Option<NotificationEnd>),
    // Tab-targeting CLI variants
    UndoRenameTabWithTabId(usize, Option<NotificationEnd>),
    ToggleActiveSyncTabWithTabId(usize, Option<NotificationEnd>),
    ToggleFloatingPanesWithTabId(usize, Option<TerminalAction>, Option<NotificationEnd>),
    PreviousSwapLayoutWithTabId(usize, Option<NotificationEnd>),
    NextSwapLayoutWithTabId(usize, Option<NotificationEnd>),
    ApplyTiledSwapLayoutWithTabId(usize, String, Option<NotificationEnd>),
    ApplyFloatingSwapLayoutWithTabId(usize, String, Option<NotificationEnd>),
    MoveTabWithTabId(usize, Direction, Option<NotificationEnd>),
    MoveTabToPosition(usize, usize, Option<NotificationEnd>),
    SetSoftKeyboard {
        client_id: ClientId,
        on: bool,
    },
    FocusHostSession(ClientId, Option<NotificationEnd>),
    FocusGuestSession(ClientId, Option<NotificationEnd>),
    ToggleHostFullscreen(ClientId, Option<NotificationEnd>),
    AttentionIdleCheck(PaneId),
    AttentionForegroundChanged(PaneId, Option<String>),
    MutePane(
        Option<zellij_utils::data::PaneId>,
        ClientId,
        Option<NotificationEnd>,
    ),
    IgnorePaneOutput(
        Option<zellij_utils::data::PaneId>,
        ClientId,
        Option<NotificationEnd>,
    ),
    WatchPane(
        Option<zellij_utils::data::PaneId>,
        ClientId,
        Option<NotificationEnd>,
    ),
    MuteTab(Option<usize>, ClientId, Option<NotificationEnd>),
    MuteSession(ClientId, Option<NotificationEnd>),
    AttentionCommandPaneStarted(PaneId, Option<String>),
    SetAttentionConfig(zellij_utils::input::attention::AttentionConfig),
    ClearBellAfterDwell(PaneId),
}

impl From<&ScreenInstruction> for ScreenContext {
    fn from(screen_instruction: &ScreenInstruction) -> Self {
        match *screen_instruction {
            ScreenInstruction::PtyBytes(..) => ScreenContext::HandlePtyBytes,
            ScreenInstruction::PrefillPane(..) => ScreenContext::PrefillPane,
            ScreenInstruction::UpdatePaneProcessInfo { .. } => ScreenContext::UpdatePaneProcessInfo,
            ScreenInstruction::PluginBytes(..) => ScreenContext::PluginBytes,
            ScreenInstruction::Render => ScreenContext::Render,
            ScreenInstruction::RenderToClients => ScreenContext::RenderToClients,
            ScreenInstruction::SendVteInstructionToClients(..) => {
                ScreenContext::SendVteInstructionToClients
            },
            ScreenInstruction::NewPane(..) => ScreenContext::NewPane,
            ScreenInstruction::OpenInPlaceEditor(..) => ScreenContext::OpenInPlaceEditor,
            ScreenInstruction::TogglePaneEmbedOrFloating(..) => {
                ScreenContext::TogglePaneEmbedOrFloating
            },
            ScreenInstruction::ToggleFloatingPanes(..) => ScreenContext::ToggleFloatingPanes,
            ScreenInstruction::ShowFloatingPanes { .. } => ScreenContext::ShowFloatingPanes,
            ScreenInstruction::HideFloatingPanes { .. } => ScreenContext::HideFloatingPanes,
            ScreenInstruction::AreFloatingPanesVisible { .. } => {
                ScreenContext::AreFloatingPanesVisible
            },
            ScreenInstruction::WriteCharacter(..) => ScreenContext::WriteCharacter,
            ScreenInstruction::KeyToPopup(..) => ScreenContext::KeyToPopup,
            ScreenInstruction::Resize(.., strategy, _) => match strategy {
                ResizeStrategy {
                    resize: Resize::Increase,
                    direction,
                    ..
                } => match direction {
                    Some(Direction::Left) => ScreenContext::ResizeIncreaseLeft,
                    Some(Direction::Down) => ScreenContext::ResizeIncreaseDown,
                    Some(Direction::Up) => ScreenContext::ResizeIncreaseUp,
                    Some(Direction::Right) => ScreenContext::ResizeIncreaseRight,
                    None => ScreenContext::ResizeIncreaseAll,
                },
                ResizeStrategy {
                    resize: Resize::Decrease,
                    direction,
                    ..
                } => match direction {
                    Some(Direction::Left) => ScreenContext::ResizeDecreaseLeft,
                    Some(Direction::Down) => ScreenContext::ResizeDecreaseDown,
                    Some(Direction::Up) => ScreenContext::ResizeDecreaseUp,
                    Some(Direction::Right) => ScreenContext::ResizeDecreaseRight,
                    None => ScreenContext::ResizeDecreaseAll,
                },
            },
            ScreenInstruction::SwitchFocus(..) => ScreenContext::SwitchFocus,
            ScreenInstruction::FocusNextPane(..) => ScreenContext::FocusNextPane,
            ScreenInstruction::FocusPreviousPane(..) => ScreenContext::FocusPreviousPane,
            ScreenInstruction::FocusLastPane(..) => ScreenContext::FocusLastPane,
            ScreenInstruction::MoveFocusLeft(..) => ScreenContext::MoveFocusLeft,
            ScreenInstruction::MoveFocusLeftOrPreviousTab(..) => {
                ScreenContext::MoveFocusLeftOrPreviousTab
            },
            ScreenInstruction::MoveFocusDown(..) => ScreenContext::MoveFocusDown,
            ScreenInstruction::MoveFocusUp(..) => ScreenContext::MoveFocusUp,
            ScreenInstruction::MoveFocusRight(..) => ScreenContext::MoveFocusRight,
            ScreenInstruction::MoveFocusRightOrNextTab(..) => {
                ScreenContext::MoveFocusRightOrNextTab
            },
            ScreenInstruction::MovePane(..) => ScreenContext::MovePane,
            ScreenInstruction::MovePaneBackwards(..) => ScreenContext::MovePaneBackwards,
            ScreenInstruction::MovePaneDown(..) => ScreenContext::MovePaneDown,
            ScreenInstruction::MovePaneUp(..) => ScreenContext::MovePaneUp,
            ScreenInstruction::MovePaneRight(..) => ScreenContext::MovePaneRight,
            ScreenInstruction::MovePaneLeft(..) => ScreenContext::MovePaneLeft,
            ScreenInstruction::Exit => ScreenContext::Exit,
            ScreenInstruction::SessionEnding => ScreenContext::SessionEnding,
            ScreenInstruction::ClearScreen(..) => ScreenContext::ClearScreen,
            ScreenInstruction::DumpScreen(..) => ScreenContext::DumpScreen,
            ScreenInstruction::DumpLayout(..) => ScreenContext::DumpLayout,
            ScreenInstruction::SaveSession(..) => ScreenContext::SaveSession,
            ScreenInstruction::DumpLayoutToPlugin { .. } => ScreenContext::DumpLayoutToPlugin,
            ScreenInstruction::GetFocusedPaneInfo { .. } => ScreenContext::GetFocusedPaneInfo,
            ScreenInstruction::GetPaneInfo { .. } => ScreenContext::GetPaneInfo,
            ScreenInstruction::GetTabInfo { .. } => ScreenContext::GetTabInfo,
            ScreenInstruction::EditScrollback(..) => ScreenContext::EditScrollback,
            ScreenInstruction::GetPaneScrollback { .. } => ScreenContext::GetPaneScrollback,
            ScreenInstruction::ScrollUp(..) => ScreenContext::ScrollUp,
            ScreenInstruction::ScrollDown(..) => ScreenContext::ScrollDown,
            ScreenInstruction::ScrollToBottom(..) => ScreenContext::ScrollToBottom,
            ScreenInstruction::ScrollToTop(..) => ScreenContext::ScrollToTop,
            ScreenInstruction::ScrollToPreviousPrompt(..) => ScreenContext::ScrollToPreviousPrompt,
            ScreenInstruction::ScrollToNextPrompt(..) => ScreenContext::ScrollToNextPrompt,
            ScreenInstruction::SelectCommandAtScrollPosition(..) => {
                ScreenContext::SelectCommandAtScrollPosition
            },
            ScreenInstruction::CopyLastCommandOutput(..) => ScreenContext::CopyLastCommandOutput,
            ScreenInstruction::ClearCommandOutputFlash(..) => {
                ScreenContext::ClearCommandOutputFlash
            },
            ScreenInstruction::PageScrollUp(..) => ScreenContext::PageScrollUp,
            ScreenInstruction::PageScrollDown(..) => ScreenContext::PageScrollDown,
            ScreenInstruction::HalfPageScrollUp(..) => ScreenContext::HalfPageScrollUp,
            ScreenInstruction::HalfPageScrollDown(..) => ScreenContext::HalfPageScrollDown,
            ScreenInstruction::ClearScroll(..) => ScreenContext::ClearScroll,
            ScreenInstruction::CloseFocusedPane(..) => ScreenContext::CloseFocusedPane,
            ScreenInstruction::ToggleActiveTerminalFullscreen(..) => {
                ScreenContext::ToggleActiveTerminalFullscreen
            },
            ScreenInstruction::ToggleActiveTerminalNoUiFullscreen(..) => {
                ScreenContext::ToggleActiveTerminalNoUiFullscreen
            },
            ScreenInstruction::TogglePaneFrames(..) => ScreenContext::TogglePaneFrames,
            ScreenInstruction::ToggleStackListOrientation(..) => {
                ScreenContext::ToggleStackListOrientation
            },
            ScreenInstruction::ToggleStackListOrientationWithPaneId(..) => {
                ScreenContext::ToggleStackListOrientationWithPaneId
            },
            ScreenInstruction::SetPaneFrameStyle(..) => ScreenContext::SetPaneFrameStyle,
            ScreenInstruction::SetSelectable(..) => ScreenContext::SetSelectable,
            ScreenInstruction::ShowPluginCursor(..) => ScreenContext::ShowPluginCursor,
            ScreenInstruction::ClosePane(..) => ScreenContext::ClosePane,
            ScreenInstruction::HoldPane(..) => ScreenContext::HoldPane,
            ScreenInstruction::UpdatePaneName(..) => ScreenContext::UpdatePaneName,
            ScreenInstruction::UndoRenamePane(..) => ScreenContext::UndoRenamePane,
            ScreenInstruction::NewTab(..) => ScreenContext::NewTab,
            ScreenInstruction::ApplyLayout(..) => ScreenContext::ApplyLayout,
            ScreenInstruction::SwitchTabNext(..) => ScreenContext::SwitchTabNext,
            ScreenInstruction::SwitchTabPrev(..) => ScreenContext::SwitchTabPrev,
            ScreenInstruction::CloseTab(..) => ScreenContext::CloseTab,
            ScreenInstruction::CloseTabOrConfirm(..) => ScreenContext::CloseTabOrConfirm,
            ScreenInstruction::GoToTab(..) => ScreenContext::GoToTab,
            ScreenInstruction::GoToTabName(..) => ScreenContext::GoToTabName,
            ScreenInstruction::UpdateTabName(..) => ScreenContext::UpdateTabName,
            ScreenInstruction::UndoRenameTab(..) => ScreenContext::UndoRenameTab,
            ScreenInstruction::MoveTabLeft(..) => ScreenContext::MoveTabLeft,
            ScreenInstruction::MoveTabRight(..) => ScreenContext::MoveTabRight,
            ScreenInstruction::GoToTabWithId(..) => ScreenContext::GoToTabWithId,
            ScreenInstruction::CloseTabWithId(..) => ScreenContext::CloseTabWithId,
            ScreenInstruction::RenameTabWithId(..) => ScreenContext::RenameTabWithId,
            ScreenInstruction::BreakPanesToTabWithId { .. } => ScreenContext::BreakPanesToTabWithId,
            ScreenInstruction::RecomputeTabSize(..) => ScreenContext::RecomputeTabSize,
            ScreenInstruction::TerminalPixelDimensions(..) => {
                ScreenContext::TerminalPixelDimensions
            },
            ScreenInstruction::TerminalBackgroundColor(..) => {
                ScreenContext::TerminalBackgroundColor
            },
            ScreenInstruction::TerminalForegroundColor(..) => {
                ScreenContext::TerminalForegroundColor
            },
            ScreenInstruction::TerminalColorRegisters(..) => ScreenContext::TerminalColorRegisters,
            ScreenInstruction::SetKittyGraphicsSupport { .. } => {
                ScreenContext::SetKittyGraphicsSupport
            },
            ScreenInstruction::SetKittyZlibSupport { .. } => ScreenContext::SetKittyZlibSupport,
            ScreenInstruction::SetSixelSupport { .. } => ScreenContext::SetSixelSupport,
            ScreenInstruction::SetStructuredRenderSupport { .. } => {
                ScreenContext::SetStructuredRenderSupport
            },
            ScreenInstruction::SetClipboardPasteSupport { .. } => {
                ScreenContext::SetClipboardPasteSupport
            },
            ScreenInstruction::PasteFromClipboard { .. } => ScreenContext::PasteFromClipboard,
            ScreenInstruction::RenderFrameAck { .. } => ScreenContext::RenderFrameAck,
            ScreenInstruction::ForwardHostQuery { .. } => ScreenContext::ForwardHostQuery,
            ScreenInstruction::PromptReturnedInPane { .. } => ScreenContext::PromptReturnedInPane,
            ScreenInstruction::NestedSessionMessageFromPane { .. } => {
                ScreenContext::NestedSessionMessageFromPane
            },
            ScreenInstruction::NestedGuestPingTick { .. } => ScreenContext::NestedGuestPingTick,
            ScreenInstruction::NestedSessionMessageFromHost { .. } => {
                ScreenContext::NestedSessionMessageFromHost
            },
            ScreenInstruction::GetNestedSessionKeybinds { .. } => {
                ScreenContext::GetNestedSessionKeybinds
            },
            ScreenInstruction::GuestModalChoice { .. } => ScreenContext::GuestModalChoice,
            ScreenInstruction::ConfirmQuit(..) => ScreenContext::ConfirmQuit,
            ScreenInstruction::SetOnQuit(..) => ScreenContext::SetOnQuit,
            ScreenInstruction::CloseDialogueAnswer { .. } => ScreenContext::CloseDialogueAnswer,
            ScreenInstruction::ForwardedReplyFromHost { .. } => {
                ScreenContext::ForwardedReplyFromHost
            },
            ScreenInstruction::ResumePaneAfterForward { .. } => {
                ScreenContext::ResumePaneAfterForward
            },
            ScreenInstruction::HostTerminalThemeChanged(..) => {
                ScreenContext::HostTerminalThemeChanged
            },
            ScreenInstruction::SetDarkTheme(..) => ScreenContext::SetDarkTheme,
            ScreenInstruction::SetLightTheme(..) => ScreenContext::SetLightTheme,
            ScreenInstruction::ToggleTheme(..) => ScreenContext::ToggleTheme,
            ScreenInstruction::ChangeMode(..) => ScreenContext::ChangeMode,
            ScreenInstruction::ChangeModeForAllClients(..) => {
                ScreenContext::ChangeModeForAllClients
            },
            ScreenInstruction::ToggleActiveSyncTab(..) => ScreenContext::ToggleActiveSyncTab,
            ScreenInstruction::ScrollUpAt(..) => ScreenContext::ScrollUpAt,
            ScreenInstruction::ScrollDownAt(..) => ScreenContext::ScrollDownAt,
            ScreenInstruction::MouseEvent(..) => ScreenContext::MouseEvent,
            ScreenInstruction::Copy(..) => ScreenContext::Copy,
            ScreenInstruction::ToggleTab(..) => ScreenContext::ToggleTab,
            ScreenInstruction::AddClient(..) => ScreenContext::AddClient,
            ScreenInstruction::SetClientTty(..) => ScreenContext::SetClientTty,
            ScreenInstruction::RecheckSessionWarnings => ScreenContext::RecheckSessionWarnings,
            ScreenInstruction::RemoveClient(..) => ScreenContext::RemoveClient,
            ScreenInstruction::UpdateSearch(..) => ScreenContext::UpdateSearch,
            ScreenInstruction::SearchDown(..) => ScreenContext::SearchDown,
            ScreenInstruction::SearchUp(..) => ScreenContext::SearchUp,
            ScreenInstruction::SearchToggleCaseSensitivity(..) => {
                ScreenContext::SearchToggleCaseSensitivity
            },
            ScreenInstruction::SearchToggleWholeWord(..) => ScreenContext::SearchToggleWholeWord,
            ScreenInstruction::SearchToggleWrap(..) => ScreenContext::SearchToggleWrap,
            ScreenInstruction::AddRedPaneFrameColorOverride(..) => {
                ScreenContext::AddRedPaneFrameColorOverride
            },
            ScreenInstruction::ClearPaneFrameColorOverride(..) => {
                ScreenContext::ClearPaneFrameColorOverride
            },
            ScreenInstruction::SetTabBellFlash(..) => ScreenContext::SetTabBellFlash,
            ScreenInstruction::HostTerminalFocusChanged(..) => {
                ScreenContext::HostTerminalFocusChanged
            },
            ScreenInstruction::SetClientHostTerminalEnv(..) => {
                ScreenContext::SetClientHostTerminalEnv
            },
            ScreenInstruction::ForwardDesktopNotifications { .. } => {
                ScreenContext::ForwardDesktopNotifications
            },
            ScreenInstruction::PreviousSwapLayout(..) => ScreenContext::PreviousSwapLayout,
            ScreenInstruction::NextSwapLayout(..) => ScreenContext::NextSwapLayout,
            ScreenInstruction::ApplyTiledSwapLayout(..) => ScreenContext::ApplyTiledSwapLayout,
            ScreenInstruction::ApplyFloatingSwapLayout(..) => {
                ScreenContext::ApplyFloatingSwapLayout
            },
            ScreenInstruction::OverrideLayout(..) => ScreenContext::OverrideLayout,
            ScreenInstruction::OverrideLayoutComplete(..) => ScreenContext::OverrideLayoutComplete,
            ScreenInstruction::QueryTabNames(..) => ScreenContext::QueryTabNames,
            ScreenInstruction::NewTiledPluginPane(..) => ScreenContext::NewTiledPluginPane,
            ScreenInstruction::NewFloatingPluginPane(..) => ScreenContext::NewFloatingPluginPane,
            ScreenInstruction::StartOrReloadPluginPane(..) => {
                ScreenContext::StartOrReloadPluginPane
            },
            ScreenInstruction::AddPlugin(..) => ScreenContext::AddPlugin,
            ScreenInstruction::UpdatePluginLoadingStage(..) => {
                ScreenContext::UpdatePluginLoadingStage
            },
            ScreenInstruction::ProgressPluginLoadingOffset(..) => {
                ScreenContext::ProgressPluginLoadingOffset
            },
            ScreenInstruction::StartPluginLoadingIndication(..) => {
                ScreenContext::StartPluginLoadingIndication
            },
            ScreenInstruction::RequestStateUpdateForPlugins => {
                ScreenContext::RequestStateUpdateForPlugins
            },
            ScreenInstruction::LaunchOrFocusPlugin(..) => ScreenContext::LaunchOrFocusPlugin,
            ScreenInstruction::LaunchPlugin(..) => ScreenContext::LaunchPlugin,
            ScreenInstruction::SuppressPane(..) => ScreenContext::SuppressPane,
            ScreenInstruction::UnsuppressPane(..) => ScreenContext::UnsuppressPane,
            ScreenInstruction::UnsuppressOrExpandPane(..) => ScreenContext::UnsuppressOrExpandPane,
            ScreenInstruction::FocusPaneWithId(..) => ScreenContext::FocusPaneWithId,
            ScreenInstruction::RenamePane(..) => ScreenContext::RenamePane,
            ScreenInstruction::RenameActivePane(..) => ScreenContext::RenameActivePane,
            ScreenInstruction::RenameTab(..) => ScreenContext::RenameTab,
            ScreenInstruction::RequestPluginPermissions(..) => {
                ScreenContext::RequestPluginPermissions
            },
            ScreenInstruction::BreakPane(..) => ScreenContext::BreakPane,
            ScreenInstruction::BreakPaneRight(..) => ScreenContext::BreakPaneRight,
            ScreenInstruction::BreakPaneLeft(..) => ScreenContext::BreakPaneLeft,
            ScreenInstruction::UpdateSessionInfos(..) => ScreenContext::UpdateSessionInfos,
            ScreenInstruction::ReplacePane(..) => ScreenContext::ReplacePane,
            ScreenInstruction::NewInPlacePluginPane(..) => ScreenContext::NewInPlacePluginPane,
            ScreenInstruction::SerializeLayoutForResurrection => {
                ScreenContext::SerializeLayoutForResurrection
            },
            ScreenInstruction::RenameSession(..) => ScreenContext::RenameSession,
            ScreenInstruction::UpdateSessionNameDraft(..) => ScreenContext::UpdateSessionNameDraft,
            ScreenInstruction::UndoRenameSession(..) => ScreenContext::UndoRenameSession,
            ScreenInstruction::ListClientsMetadata(..) => ScreenContext::ListClientsMetadata,
            ScreenInstruction::ListPanes { .. } => ScreenContext::ListPanes,
            ScreenInstruction::ResolvePaneTarget { .. } => ScreenContext::ResolvePaneTarget,
            ScreenInstruction::ReopenPane { .. } => ScreenContext::ReopenPane,
            ScreenInstruction::ListClosedPanes { .. } => ScreenContext::ListClosedPanes,
            ScreenInstruction::SendAgentMessage { .. } => ScreenContext::SendAgentMessage,
            ScreenInstruction::AgentMessageStatus { .. } => ScreenContext::AgentMessageStatus,
            ScreenInstruction::AgentMessageShow { .. } => ScreenContext::AgentMessageShow,
            ScreenInstruction::AgentMessageCancel { .. } => ScreenContext::AgentMessageCancel,
            ScreenInstruction::DrainAgentMessages => ScreenContext::DrainAgentMessages,
            ScreenInstruction::OpenCodeMessagePosted { .. } => ScreenContext::OpenCodeMessagePosted,
            ScreenInstruction::ExpectReopenedPane { .. } => ScreenContext::ReopenPane,
            ScreenInstruction::ListTabs { .. } => ScreenContext::ListTabs,
            ScreenInstruction::GetCurrentTabInfo { .. } => ScreenContext::GetCurrentTabInfo,
            ScreenInstruction::Reconfigure { .. } => ScreenContext::Reconfigure,
            ScreenInstruction::RerunCommandPane { .. } => ScreenContext::RerunCommandPane,
            ScreenInstruction::ResizePaneWithId(..) => ScreenContext::ResizePaneWithId,
            ScreenInstruction::EditScrollbackForPaneWithId(..) => {
                ScreenContext::EditScrollbackForPaneWithId
            },
            ScreenInstruction::WriteToPaneId(..) => ScreenContext::WriteToPaneId,
            ScreenInstruction::Paste(..) => ScreenContext::Paste,
            ScreenInstruction::SetPaneColor(..) => ScreenContext::SetPaneColor,
            ScreenInstruction::WriteKeyToPaneId(..) => ScreenContext::WriteKeyToPaneId,
            ScreenInstruction::CopyTextToClipboard(..) => ScreenContext::CopyTextToClipboard,
            ScreenInstruction::MovePaneWithPaneId(..) => ScreenContext::MovePaneWithPaneId,
            ScreenInstruction::MovePaneWithPaneIdInDirection(..) => {
                ScreenContext::MovePaneWithPaneIdInDirection
            },
            ScreenInstruction::ClearScreenForPaneId(..) => ScreenContext::ClearScreenForPaneId,
            ScreenInstruction::ScrollUpInPaneId(..) => ScreenContext::ScrollUpInPaneId,
            ScreenInstruction::ScrollDownInPaneId(..) => ScreenContext::ScrollDownInPaneId,
            ScreenInstruction::ScrollToTopInPaneId(..) => ScreenContext::ScrollToTopInPaneId,
            ScreenInstruction::ScrollToBottomInPaneId(..) => ScreenContext::ScrollToBottomInPaneId,
            ScreenInstruction::PageScrollUpInPaneId(..) => ScreenContext::PageScrollUpInPaneId,
            ScreenInstruction::PageScrollDownInPaneId(..) => ScreenContext::PageScrollDownInPaneId,
            ScreenInstruction::TogglePaneIdFullscreen(..) => ScreenContext::TogglePaneIdFullscreen,
            ScreenInstruction::SetMobileRenderPreferences { .. } => {
                ScreenContext::SetMobileRenderPreferences
            },
            ScreenInstruction::TogglePaneEmbedOrEjectForPaneId(..)
            | ScreenInstruction::MovePaneBetweenLayersForPaneId(..) => {
                ScreenContext::TogglePaneEmbedOrEjectForPaneId
            },
            ScreenInstruction::CloseTabWithIndex(..) => ScreenContext::CloseTabWithIndex,
            ScreenInstruction::BreakPanesToNewTab { .. } => ScreenContext::BreakPanesToNewTab,
            ScreenInstruction::BreakPanesToTabWithIndex { .. } => {
                ScreenContext::BreakPanesToTabWithIndex
            },
            ScreenInstruction::ListClientsToPlugin(..) => ScreenContext::ListClientsToPlugin,
            ScreenInstruction::TogglePanePinned(..) => ScreenContext::TogglePanePinned,
            ScreenInstruction::SetFloatingPanePinned(..) => ScreenContext::SetFloatingPanePinned,
            ScreenInstruction::StackPanes(..) => ScreenContext::StackPanes,
            ScreenInstruction::ChangeFloatingPanesCoordinates(..) => {
                ScreenContext::ChangeFloatingPanesCoordinates
            },
            ScreenInstruction::TogglePaneBorderless(..) => ScreenContext::TogglePaneBorderless,
            ScreenInstruction::SetPaneBorderless(..) => ScreenContext::SetPaneBorderless,
            ScreenInstruction::SetPaneBorderStyle(..) => ScreenContext::SetPaneBorderStyle,
            ScreenInstruction::AddHighlightPaneFrameColorOverride(..) => {
                ScreenContext::AddHighlightPaneFrameColorOverride
            },
            ScreenInstruction::GroupAndUngroupPanes(..) => ScreenContext::GroupAndUngroupPanes,
            ScreenInstruction::HighlightAndUnhighlightPanes(..) => {
                ScreenContext::HighlightAndUnhighlightPanes
            },
            ScreenInstruction::FloatMultiplePanes(..) => ScreenContext::FloatMultiplePanes,
            ScreenInstruction::EmbedMultiplePanes(..) => ScreenContext::EmbedMultiplePanes,
            ScreenInstruction::TogglePaneInGroup(..) => ScreenContext::TogglePaneInGroup,
            ScreenInstruction::ToggleGroupMarking(..) => ScreenContext::ToggleGroupMarking,
            ScreenInstruction::SessionSharingStatusChange(..) => {
                ScreenContext::SessionSharingStatusChange
            },
            ScreenInstruction::SetMouseSelectionSupport(..) => {
                ScreenContext::SetMouseSelectionSupport
            },
            ScreenInstruction::SetPaneCollapsed(..) => ScreenContext::SetPaneCollapsed,
            ScreenInstruction::InterceptKeyPresses(..) => ScreenContext::InterceptKeyPresses,
            ScreenInstruction::ClearKeyPressesIntercepts(..) => {
                ScreenContext::ClearKeyPressesIntercepts
            },
            ScreenInstruction::TogglePaneIdInGroup(..) => ScreenContext::TogglePaneIdInGroup,
            ScreenInstruction::StartRenamePaneWithPaneId(..) => {
                ScreenContext::StartRenamePaneWithPaneId
            },
            ScreenInstruction::StartRenameTabWithTabId(..) => {
                ScreenContext::StartRenameTabWithTabId
            },
            ScreenInstruction::OpenContextMenuFromPlugin { .. } => {
                ScreenContext::OpenContextMenuFromPlugin
            },
            ScreenInstruction::OpenPluginPopup { .. } => ScreenContext::OpenPluginPopup,
            ScreenInstruction::OpenSessionCard(..) => ScreenContext::OpenSessionCard,
            ScreenInstruction::TerminalInputSubmitted(..) => ScreenContext::TerminalInputSubmitted,
            ScreenInstruction::TerminalEscapePressed(..) => ScreenContext::TerminalEscapePressed,
            ScreenInstruction::ToggleSessionCard(..) => ScreenContext::ToggleSessionCard,
            ScreenInstruction::WaitForPaneExit(..) => ScreenContext::WaitForPaneExit,
            ScreenInstruction::SetPopupFocused { .. } => ScreenContext::SetPopupFocused,
            ScreenInstruction::PopupToFloatingPane { .. } => ScreenContext::PopupToFloatingPane,
            ScreenInstruction::ShowSwapLayoutNotification(..) => {
                ScreenContext::ShowSwapLayoutNotification
            },
            ScreenInstruction::SetSwapLayoutNotification(..) => {
                ScreenContext::SetSwapLayoutNotification
            },
            ScreenInstruction::ToggleBars(..) => ScreenContext::ToggleBars,
            ScreenInstruction::HideBars(..) => ScreenContext::HideBars,
            ScreenInstruction::ShowBars(..) => ScreenContext::ShowBars,
            ScreenInstruction::HideBarByPaneId(..) => ScreenContext::HideBarByPaneId,
            ScreenInstruction::SetHiddenBarsNotification(..) => {
                ScreenContext::SetHiddenBarsNotification
            },
            ScreenInstruction::SetAgentMailTimings { .. } => ScreenContext::SetAgentMailTimings,
            ScreenInstruction::SetInputGuard { .. } => ScreenContext::SetInputGuard,
            ScreenInstruction::InputGuardSnapshot(..) => ScreenContext::InputGuardSnapshot,
            ScreenInstruction::InputGuardArm(..) => ScreenContext::InputGuardArm,
            ScreenInstruction::InputGuardTick => ScreenContext::InputGuardTick,
            ScreenInstruction::PersonWrite(..) => ScreenContext::PersonWrite,
            ScreenInstruction::SetPaneFrameHandle(..) => ScreenContext::SetPaneFrameHandle,
            ScreenInstruction::SetModeHintsWhenBarsHidden(..) => {
                ScreenContext::SetModeHintsWhenBarsHidden
            },
            ScreenInstruction::SetGraphemeClusters(..) => ScreenContext::SetGraphemeClusters,
            ScreenInstruction::GetSessionPreview { .. } => ScreenContext::GetSessionPreview,
            ScreenInstruction::GetSessionAttention { .. } => ScreenContext::GetSessionAttention,
            ScreenInstruction::GlobalAttentionUpdate(..) => ScreenContext::GlobalAttentionUpdate,
            ScreenInstruction::ClientSessionHistory { .. }
            | ScreenInstruction::UpdateClientSessionHistory { .. } => {
                ScreenContext::ClientSessionHistory
            },
            ScreenInstruction::GoToNextAttention(..) => ScreenContext::GoToNextAttention,
            ScreenInstruction::MarkPaneSeen { .. } => ScreenContext::MarkPaneSeen,
            ScreenInstruction::MarkAllSeen { .. } => ScreenContext::MarkAllSeen,
            ScreenInstruction::SessionPaneCommand { .. } => ScreenContext::SessionPaneCommand,
            ScreenInstruction::AddPopup { .. } => ScreenContext::AddPopup,
            ScreenInstruction::OpenPipePopup { .. } => ScreenContext::OpenPipePopup,
            ScreenInstruction::OpenPromptPopup { .. } => ScreenContext::OpenPromptPopup,
            ScreenInstruction::SetPopupSize { .. } => ScreenContext::SetPopupSize,
            ScreenInstruction::RevealPopup(..) => ScreenContext::RevealPopup,
            ScreenInstruction::CloseTopPopup(..) => ScreenContext::CloseTopPopup,
            ScreenInstruction::ScrollPopup(..) => ScreenContext::ScrollPopup,
            ScreenInstruction::DismissInfoPopups(..) => ScreenContext::DismissInfoPopups,
            ScreenInstruction::OpenContextMenu(..) => ScreenContext::OpenContextMenu,
            ScreenInstruction::UpdateContextMenuConfig(..) => {
                ScreenContext::UpdateContextMenuConfig
            },
            ScreenInstruction::UpdateMousebinds(..) => ScreenContext::UpdateMousebinds,
            ScreenInstruction::GetContextMenuItemActions { .. } => {
                ScreenContext::GetContextMenuItemActions
            },
            ScreenInstruction::ReplacePaneWithExistingPane(..) => {
                ScreenContext::ReplacePaneWithExistingPane
            },
            ScreenInstruction::AddWatcherClient(..) => ScreenContext::AddWatcherClient,
            ScreenInstruction::RemoveWatcherClient(..) => ScreenContext::RemoveWatcherClient,
            ScreenInstruction::SetFollowedClient(..) => ScreenContext::SetFollowedClient,
            ScreenInstruction::WatcherTerminalResize(..) => ScreenContext::WatcherTerminalResize,
            ScreenInstruction::ClearMouseHelpText(..) => ScreenContext::ClearMouseHelpText,
            ScreenInstruction::UpdateAvailableLayouts(..) => ScreenContext::UpdateAvailableLayouts,
            ScreenInstruction::SetPluginRegexHighlights { .. } => {
                ScreenContext::SetPluginRegexHighlights
            },
            ScreenInstruction::ClearPluginHighlights { .. } => ScreenContext::ClearPluginHighlights,
            ScreenInstruction::ClearAllPluginHighlights(..) => ScreenContext::ClearPluginHighlights,
            ScreenInstruction::DesktopNotificationResponse(..) => {
                ScreenContext::DesktopNotificationResponse
            },
            ScreenInstruction::SubscribeToPaneRenders { .. } => {
                ScreenContext::SubscribeToPaneRenders
            },
            ScreenInstruction::NotifyPaneClosedToSubscribers { .. } => {
                ScreenContext::NotifyPaneClosedToSubscribers
            },
            ScreenInstruction::SubscribeToEvents { .. } => ScreenContext::SubscribeToEvents,
            ScreenInstruction::NotifyEventSubscribers(..) => ScreenContext::NotifyEventSubscribers,
            ScreenInstruction::MirrorAttach { .. }
            | ScreenInstruction::MirrorInput { .. }
            | ScreenInstruction::MirrorResize { .. }
            | ScreenInstruction::MirrorFrameAck { .. }
            | ScreenInstruction::MirrorDetach { .. }
            | ScreenInstruction::MirrorPark { .. }
            | ScreenInstruction::MirrorUnpark { .. }
            | ScreenInstruction::ToggleMirrorResize(..)
            | ScreenInstruction::SetMirrorResizesSourcePane(..)
            | ScreenInstruction::MirrorTick
            | ScreenInstruction::MirrorTransportEvent { .. }
            | ScreenInstruction::SetLiveView { .. }
            | ScreenInstruction::SetLiveViewInput { .. }
            | ScreenInstruction::ClearLiveViewsOfPlugin(..)
            | ScreenInstruction::ReleaseLiveViewInputWithKey(..)
            | ScreenInstruction::ReportLiveViewCaptureChange
            | ScreenInstruction::SetLiveViewReleaseKey(..) => ScreenContext::PaneMirror,
            ScreenInstruction::SubscribeToSessionEvents { .. } => {
                ScreenContext::SubscribeToSessionEvents
            },
            ScreenInstruction::SessionEventTick => ScreenContext::SessionEventTick,
            ScreenInstruction::UpdateBackgroundPluginSubscriptions(..) => {
                ScreenContext::UpdateBackgroundPluginSubscriptions
            },
            ScreenInstruction::RemoveBackgroundPluginSubscriptions(..) => {
                ScreenContext::RemoveBackgroundPluginSubscriptions
            },
            ScreenInstruction::ClearHintTextCache => ScreenContext::ClearHintTextCache,
            ScreenInstruction::BroadcastModeUpdate(..) => ScreenContext::BroadcastModeUpdate,
            // Pane-targeting CLI variants
            ScreenInstruction::ScrollUpWithPaneId(..) => ScreenContext::ScrollUpWithPaneId,
            ScreenInstruction::ScrollDownWithPaneId(..) => ScreenContext::ScrollDownWithPaneId,
            ScreenInstruction::ScrollToTopWithPaneId(..) => ScreenContext::ScrollToTopWithPaneId,
            ScreenInstruction::ScrollToBottomWithPaneId(..) => {
                ScreenContext::ScrollToBottomWithPaneId
            },
            ScreenInstruction::PageScrollUpWithPaneId(..) => ScreenContext::PageScrollUpWithPaneId,
            ScreenInstruction::PageScrollDownWithPaneId(..) => {
                ScreenContext::PageScrollDownWithPaneId
            },
            ScreenInstruction::HalfPageScrollUpWithPaneId(..) => {
                ScreenContext::HalfPageScrollUpWithPaneId
            },
            ScreenInstruction::HalfPageScrollDownWithPaneId(..) => {
                ScreenContext::HalfPageScrollDownWithPaneId
            },
            ScreenInstruction::ResizeWithPaneId(..) => ScreenContext::ResizeWithPaneId,
            ScreenInstruction::MovePaneWithPaneIdCli(..) => ScreenContext::MovePaneWithPaneIdCli,
            ScreenInstruction::MovePaneBackwardsWithPaneId(..) => {
                ScreenContext::MovePaneBackwardsWithPaneId
            },
            ScreenInstruction::ClearScreenWithPaneId(..) => ScreenContext::ClearScreenWithPaneId,
            ScreenInstruction::EditScrollbackWithPaneId(..) => {
                ScreenContext::EditScrollbackWithPaneId
            },
            ScreenInstruction::ToggleFullscreenWithPaneId(..) => {
                ScreenContext::ToggleFullscreenWithPaneId
            },
            ScreenInstruction::ToggleNoUiFullscreenWithPaneId(..) => {
                ScreenContext::ToggleNoUiFullscreenWithPaneId
            },
            ScreenInstruction::TogglePaneEmbedOrFloatingWithPaneId(..) => {
                ScreenContext::TogglePaneEmbedOrFloatingWithPaneId
            },
            ScreenInstruction::CloseFocusWithPaneId(..) => ScreenContext::CloseFocusWithPaneId,
            ScreenInstruction::RenamePaneWithPaneId(..) => ScreenContext::RenamePaneWithPaneId,
            ScreenInstruction::UndoRenamePaneWithPaneId(..) => {
                ScreenContext::UndoRenamePaneWithPaneId
            },
            ScreenInstruction::TogglePanePinnedWithPaneId(..) => {
                ScreenContext::TogglePanePinnedWithPaneId
            },
            // Tab-targeting CLI variants
            ScreenInstruction::UndoRenameTabWithTabId(..) => ScreenContext::UndoRenameTabWithTabId,
            ScreenInstruction::ToggleActiveSyncTabWithTabId(..) => {
                ScreenContext::ToggleActiveSyncTabWithTabId
            },
            ScreenInstruction::ToggleFloatingPanesWithTabId(..) => {
                ScreenContext::ToggleFloatingPanesWithTabId
            },
            ScreenInstruction::PreviousSwapLayoutWithTabId(..) => {
                ScreenContext::PreviousSwapLayoutWithTabId
            },
            ScreenInstruction::NextSwapLayoutWithTabId(..) => {
                ScreenContext::NextSwapLayoutWithTabId
            },
            ScreenInstruction::ApplyTiledSwapLayoutWithTabId(..) => {
                ScreenContext::ApplyTiledSwapLayoutWithTabId
            },
            ScreenInstruction::ApplyFloatingSwapLayoutWithTabId(..) => {
                ScreenContext::ApplyFloatingSwapLayoutWithTabId
            },
            ScreenInstruction::MoveTabWithTabId(..) => ScreenContext::MoveTabWithTabId,
            ScreenInstruction::MoveTabToPosition(..) => ScreenContext::MoveTabToPosition,
            ScreenInstruction::SetSoftKeyboard { .. } => ScreenContext::SetSoftKeyboard,
            ScreenInstruction::FocusHostSession(..) => ScreenContext::FocusHostSession,
            ScreenInstruction::FocusGuestSession(..) => ScreenContext::FocusGuestSession,
            ScreenInstruction::ToggleHostFullscreen(..) => ScreenContext::ToggleHostFullscreen,
            ScreenInstruction::AttentionIdleCheck(..) => ScreenContext::AttentionIdleCheck,
            ScreenInstruction::AttentionForegroundChanged(..) => {
                ScreenContext::AttentionForegroundChanged
            },
            ScreenInstruction::MutePane(..) => ScreenContext::MutePane,
            ScreenInstruction::IgnorePaneOutput(..) => ScreenContext::IgnorePaneOutput,
            ScreenInstruction::WatchPane(..) => ScreenContext::WatchPane,
            ScreenInstruction::MuteTab(..) => ScreenContext::MuteTab,
            ScreenInstruction::MuteSession(..) => ScreenContext::MuteSession,
            ScreenInstruction::AttentionCommandPaneStarted(..) => {
                ScreenContext::AttentionCommandPaneStarted
            },
            ScreenInstruction::SetAttentionConfig(..) => ScreenContext::SetAttentionConfig,
            ScreenInstruction::ClearBellAfterDwell(..) => ScreenContext::ClearBellAfterDwell,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CopyOptions {
    pub command: Option<String>,
    pub clipboard: Clipboard,
    pub copy_on_select: bool,
}

impl CopyOptions {
    pub(crate) fn new(
        copy_command: Option<String>,
        copy_clipboard: Clipboard,
        copy_on_select: bool,
    ) -> Self {
        Self {
            command: copy_command,
            clipboard: copy_clipboard,
            copy_on_select,
        }
    }

    #[cfg(test)]
    pub(crate) fn default() -> Self {
        Self {
            command: None,
            clipboard: Clipboard::default(),
            copy_on_select: true,
        }
    }
}

// We use this to delay rendering when a new tab opens so that we make sure all plugins
// (representing portions of the UI) have been fully loaded before the tab is first rendered (with
// a sensible timeout of 100ms)
#[derive(Debug, Clone)]
pub struct RenderBlocker {
    blocking_plugins: HashMap<u32, Instant>,
    #[cfg_attr(test, allow(dead_code))]
    timeout_ms: u64,
}

impl RenderBlocker {
    pub fn new(timeout_ms: u64) -> Self {
        Self {
            blocking_plugins: HashMap::new(),
            timeout_ms,
        }
    }

    pub fn register_blocking_plugin(&mut self, plugin_id: u32) {
        self.blocking_plugins.insert(plugin_id, Instant::now());
    }

    pub fn remove_blocking_plugin(&mut self, plugin_id: u32) {
        self.blocking_plugins.remove(&plugin_id);
    }

    #[cfg(test)]
    pub fn can_render(&mut self) -> bool {
        // we want the tests to be more deterministic and so we always render without any
        // optimizations
        true
    }

    #[cfg(not(test))]
    pub fn can_render(&mut self) -> bool {
        let ret = if self.blocking_plugins.is_empty() {
            true
        } else {
            let timeout = Duration::from_millis(self.timeout_ms);
            let now = Instant::now();

            self.blocking_plugins
                .values()
                .all(|&registered_at| now.duration_since(registered_at) >= timeout)
        };
        if ret {
            self.blocking_plugins.clear();
        }
        ret
    }
}

#[derive(Debug, Clone)]
pub(crate) struct WatcherState {
    size: Size,
    should_force_render: bool,
}

impl WatcherState {
    pub fn new(size: Size) -> Self {
        WatcherState {
            size,
            should_force_render: true,
        }
    }

    pub fn size(&self) -> Size {
        self.size
    }

    pub fn set_size(&mut self, size: Size) {
        self.size = size;
    }

    pub fn should_force_render(&self) -> bool {
        self.should_force_render
    }

    pub fn clear_force_render(&mut self) {
        self.should_force_render = false;
    }

    pub fn set_force_render(&mut self) {
        self.should_force_render = true;
    }
}

struct PaneRenderSubscription {
    pane_ids: HashSet<zellij_utils::data::PaneId>,
    previous_viewports: HashMap<zellij_utils::data::PaneId, Vec<String>>,
    ansi: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NestedGuestChoice {
    Zoom,
    Descend,
    Dismissed,
}

impl NestedGuestChoice {
    fn enters_passthrough(&self) -> bool {
        matches!(self, NestedGuestChoice::Zoom | NestedGuestChoice::Descend)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuestModeReport {
    mode: InputMode,
    base_mode: Option<InputMode>,
    session_path: Vec<String>,
    keybinds_generation: u64,
}

#[derive(Debug, Clone)]
pub(crate) enum KeybindsReplyTo {
    Plugin(crossbeam::channel::Sender<NestedSessionKeybindsResponse>),
    Host {
        client_id: ClientId,
        request_id: u64,
    },
}

#[derive(Debug)]
pub(crate) struct PendingKeybindsRequest {
    pane_id: PaneId,
    reply_to: KeybindsReplyTo,
    deadline: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestModalOutcome {
    Zoom,
    Descend,
}

const CLOSE_DETACH: &str = "detach";
const CLOSE_QUIT: &str = "quit";
const CLOSE_CANCEL: &str = "cancel";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseOutcome {
    Detach,
    Quit,
    Cancel,
}

fn close_prompt_quit_label(session_name: &str, other_clients: usize) -> String {
    match other_clients {
        0 => format!("Quit (ends session '{}')", session_name),
        1 => format!(
            "Quit (ends session '{}' and disconnects 1 other client)",
            session_name
        ),
        count => format!(
            "Quit (ends session '{}' and disconnects {} other clients)",
            session_name, count
        ),
    }
}

fn close_prompt_request(
    session_name: &str,
    other_clients: usize,
) -> zellij_utils::prompt::PromptRequest {
    use zellij_utils::prompt::{ChoiceItem, PromptPlacement, PromptRequest};
    PromptRequest::menu([
        ChoiceItem::labeled(CLOSE_DETACH, "Detach (the session keeps running)").emphasize_first(6),
        ChoiceItem::labeled(
            CLOSE_QUIT,
            close_prompt_quit_label(session_name, other_clients),
        )
        .emphasize_first(4),
        ChoiceItem::labeled(CLOSE_CANCEL, "Cancel").emphasize_first(6),
    ])
    .remember(CLOSE_REMEMBER_LABEL)
    .padded()
    .title("Close this window?")
    .placement(PromptPlacement::Center)
    .capture_all_keys(true)
}

const CLOSE_REMEMBER_LABEL: &str = "Always do this";

fn close_choice(value: &str) -> CloseOutcome {
    match value {
        CLOSE_DETACH => CloseOutcome::Detach,
        CLOSE_QUIT => CloseOutcome::Quit,
        _ => CloseOutcome::Cancel,
    }
}

fn close_prompt_outcome(result: &zellij_utils::prompt::PromptResult) -> (CloseOutcome, bool) {
    use zellij_utils::prompt::{PromptResult, PromptValue, MENU_CHOICE_FIELD, MENU_REMEMBER_FIELD};
    match result {
        PromptResult::Answered(PromptValue::Choice(value)) => (close_choice(value), false),
        PromptResult::Answered(PromptValue::Form(fields)) => {
            let outcome = match fields.get(MENU_CHOICE_FIELD) {
                Some(PromptValue::Choice(value)) | Some(PromptValue::Text(value)) => {
                    close_choice(value)
                },
                _ => CloseOutcome::Cancel,
            };
            let always = matches!(
                fields.get(MENU_REMEMBER_FIELD),
                Some(PromptValue::Bool(true))
            );
            (outcome, always && outcome != CloseOutcome::Cancel)
        },
        _ => (CloseOutcome::Cancel, false),
    }
}

fn format_guest_modal_shortcut(keys: &[KeyWithModifier]) -> Vec<String> {
    keys.iter().map(|key| key.to_string()).collect()
}

/// When a pane last wrote output, taken once at the moment the bytes arrive.
///
/// `at` answers "how long ago" inside this process. `epoch_ms` is the same moment on the wall
/// clock, reported verbatim as `PaneInfo::last_output_at`. Deriving it at read time instead - the
/// wall clock now, minus the monotonic time since `at`, each truncated to the millisecond on its
/// own - moved an idle pane's stamp by a millisecond between reads, and a consumer comparing two
/// reads took that for output.
#[derive(Debug, Clone, Copy)]
struct PaneOutputStamp {
    at: Instant,
    epoch_ms: Option<u64>,
}

impl PaneOutputStamp {
    fn now() -> Self {
        PaneOutputStamp {
            at: Instant::now(),
            epoch_ms: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|since_epoch| since_epoch.as_millis() as u64)
                .ok(),
        }
    }
}

/// A [`Screen`] holds multiple [`Tab`]s, each one holding multiple [`panes`](crate::client::panes).
/// It only directly controls which tab is active, delegating the rest to the individual `Tab`.
struct RowShiftsWhileRendering;

impl RowShiftsWhileRendering {
    fn new(enabled: bool) -> Self {
        crate::output::set_row_shifts(enabled);
        RowShiftsWhileRendering
    }
}

impl Drop for RowShiftsWhileRendering {
    fn drop(&mut self) {
        crate::output::set_row_shifts(false);
    }
}

/// fork addition: how a message reaches an OpenCode agent's own server: the pane's shell, under
/// which `crate::opencode_api` looks for the server, and the session the agent reported.
#[derive(Debug, Clone)]
struct OpenCodeRoute {
    pane_pid: u32,
    session_id: String,
}

/// fork addition: a message posted to an OpenCode agent's server, waiting for the answer.
#[derive(Debug)]
enum OpenCodeAttempt {
    /// A new message, not in the mailbox yet. A failed post gives it its first typed try, and
    /// the sender its answer then.
    First {
        terminal_id: u32,
        expire_s: u64,
        reply: Option<crossbeam::channel::Sender<zellij_utils::agent_mail::MessageRecord>>,
        stored: crate::agent_mail::Stored,
    },
    /// A held message, still in the mailbox, tried for the pane that now has this id.
    Held { pane_id: String },
}

/// The record's `via` for a message posted to an OpenCode agent's server.
const OPENCODE_VIA: &str = "opencode-api";

/// fork addition: one pane's agent, as the session saw it start. A message to an agent with no
/// state is held as `starting` until [`zellij_utils::agent_mail::STARTUP_MS`] after `since`, and
/// refused as `no_state` after it only if the agent never reported a state at all.
///
/// The clock starts when the session first sees the agent, and again when the pane's program asks
/// `OSC 7501 ; ?` (it is starting) or its foreground command changes. A different harness in the
/// pane is a new agent: its clock starts and its reports are counted afresh.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AgentStart {
    pub kind: String,
    pub since: Instant,
    /// The pane's foreground command at the last look.
    pub command: Option<Vec<String>>,
    /// The pane's `OSC 7501` query count at the last look.
    pub queries: u64,
    /// The pane's report count when this agent was first seen; one above it means it reported.
    /// A state the pane already shows at the first look counts as one of this agent's reports.
    pub reports_before: u64,
}

pub(crate) struct Screen {
    /// A Bus for sending and receiving messages with the other threads.
    pub bus: Bus<ScreenInstruction>,
    /// An optional maximal amount of panes allowed per [`Tab`] in this [`Screen`] instance.
    max_panes: Option<usize>,
    /// A map between this [`Screen`]'s tabs and their ID/key.
    tabs: BTreeMap<usize, Tab>,
    last_single_pane_tab_names: HashMap<usize, Option<String>>,
    /// Each connected client's focus when the pane manifest was last built, so a focus move
    /// inside a tab can rebuild it. See `focus_moved_since_last_report`.
    last_reported_focus: HashMap<ClientId, (PaneId, usize)>,
    pixel_dimensions: PixelDimensions,
    character_cell_size: Rc<RefCell<Option<SizeInPixels>>>,
    stacked_resize: Rc<RefCell<bool>>,
    default_floating_size: Rc<RefCell<Option<DefaultFloatingSize>>>,
    input_while_scrolled: Rc<RefCell<InputWhileScrolled>>,
    command_pane_on_clean_exit: Rc<RefCell<CommandPaneOnCleanExit>>,
    stacked_pane_list: Rc<RefCell<bool>>,
    stacked_pane_list_orientation: StackListOrientation,
    sixel_image_store: Rc<RefCell<SixelImageStore>>,
    kitty_image_store: Rc<RefCell<KittyImageStore>>,
    kitty_host_capabilities: Rc<RefCell<HashMap<ClientId, KittyHostCapability>>>,
    kitty_local_media: Rc<RefCell<HashMap<ClientId, bool>>>,
    sixel_host_capabilities: Rc<RefCell<HashMap<ClientId, bool>>>,
    client_kitty_host_state: Rc<RefCell<HashMap<ClientId, HostKittyState>>>,
    structured_render_clients: Rc<RefCell<HashMap<ClientId, StructuredClientState>>>,
    render_waits_for_ack: bool,
    clipboard_paste_clients: HashMap<ClientId, Option<String>>,
    pending_client_vte_instructions: HashMap<ClientId, Vec<String>>,
    terminal_emulator_colors: Rc<RefCell<Palette>>,
    terminal_emulator_color_codes: Rc<RefCell<HashMap<usize, String>>>,
    connected_clients: Rc<RefCell<HashMap<ClientId, bool>>>, // bool -> is_web_client
    client_display_slots: Rc<RefCell<HashMap<ClientId, usize>>>,
    recently_disconnected_clients: VecDeque<ClientId>,
    /// The indices of this [`Screen`]'s active [`Tab`]s.
    active_tab_ids: BTreeMap<ClientId, usize>,
    client_sizes: HashMap<ClientId, Size>,
    /// fork addition: the size a new tab is laid out against when nobody is attached.
    ///
    /// `client_sizes` is keyed by client and `remove_client` deletes the entry, so the last client
    /// to detach used to take the session's only size with it and every tab made afterwards came
    /// out 0x0 - which holds no panes. This is seeded from the size the session was started with
    /// and then tracks the last real client, so a detached session lays out against the terminal it
    /// last had rather than against nothing.
    size_with_no_client: Size,
    /// The terminal device each client is attached to, for the session's client list
    client_ttys: HashMap<ClientId, String>,
    /// What the server is currently telling every client about the session, carried to the bars
    /// on `ModeInfo`
    session_warnings: Vec<SessionWarning>,
    global_last_active_tab_id: usize,
    tab_history: BTreeMap<ClientId, Vec<usize>>,
    pane_history: BTreeMap<ClientId, Vec<PaneId>>,
    mode_info: BTreeMap<ClientId, ModeInfo>,
    default_mode_info: ModeInfo, // TODO: restructure ModeInfo to prevent this duplication
    default_keybinds: SharedKeybinds,
    client_keybinds: BTreeMap<ClientId, SharedKeybinds>,
    default_context_menu_config: ContextMenuConfig,
    context_menu_configs: HashMap<ClientId, ContextMenuConfig>,
    default_mousebinds: Arc<Mousebinds>,
    configured_default_shell: Option<PathBuf>,
    client_mousebinds: HashMap<ClientId, Arc<Mousebinds>>,
    open_context_menus: HashMap<ClientId, (ContextMenuContext, Vec<ContextMenuEntry>)>,
    last_client_input: HashMap<ClientId, std::time::Instant>,
    last_mouse_positions: HashMap<ClientId, Position>,
    rename_pane_targets: HashMap<ClientId, PaneId>,
    rename_tab_targets: HashMap<ClientId, usize>,
    session_rename_drafts: HashMap<ClientId, String>,
    style: Style,
    pane_frame_style: PaneFrameStyle,
    /// Fork addition: the last frame style that was not `none`. `TogglePaneFrames` cycles
    /// through upstream's three styles, which leaves no way back to `top_only`; this is how
    /// a `top_only` user round-trips.
    pane_frame_style_before_none: PaneFrameStyle,
    auto_layout: bool,
    session_serialization: bool,
    serialize_pane_viewport: bool,
    scrollback_lines_to_serialize: Option<usize>,
    session_is_mirrored: bool,
    copy_options: CopyOptions,
    debug: bool,
    session_name: String,
    /// Stable session id (socket/pipe filename), decoupled from `session_name`.
    session_id: String,
    peer_sessions_cache: BTreeMap<String, SessionInfo>, // String is the session name, can
    // also be this session
    resurrectable_sessions_cache: BTreeMap<String, Duration>, // String is the session name,
    // duration is its creation time
    default_layout: Box<Layout>,
    default_shell: PathBuf,
    styled_underlines: bool,
    osc8_hyperlinks: bool,
    arrow_fonts: bool,
    #[cfg_attr(test, allow(dead_code))]
    layout_dir: Option<PathBuf>,
    #[cfg_attr(test, allow(dead_code))]
    default_layout_name: Option<String>,
    explicitly_disable_kitty_keyboard_protocol: bool,
    support_kitty_graphics_protocol: bool,
    default_editor: Option<PathBuf>,
    web_clients_allowed: bool,
    web_sharing: WebSharing,
    current_pane_group: Rc<RefCell<PaneGroups>>,
    advanced_mouse_actions: bool,
    osc133_command_selection: bool,
    word_separators: String,
    mouse_scroll_resize: bool,
    scroll_mode_sync: bool,
    mouse_hover_effects: bool,
    mouse_hover_tips: bool,
    visual_bell: bool,
    focus_follows_mouse: bool,
    mouse_click_through: bool,
    context_menu_enabled: bool,
    currently_marking_pane_group: Rc<RefCell<HashMap<ClientId, bool>>>,
    // the below are the configured values - the ones that will be set if and when the web server
    // is brought online
    web_server_ip: IpAddr,
    web_server_port: u16,
    render_blocker: RenderBlocker,
    /// The tab list as the plugins in EVERY tab last saw it: (id, position, name) per tab.
    ///
    /// A `TabUpdate` normally reaches only the active tab's plugins (upstream #4918 - the frequent
    /// case is a tab switch, and updating every tab's plugins on each one was a measured
    /// regression). That leaves every other tab's tab-bar holding a stale list, which is drawn for
    /// one frame when the user arrives there. Comparing against this tells the rare case - the tab
    /// list actually changed - from the frequent one, so only the rare case pays for the broadcast.
    last_reported_tab_structure: Option<Vec<(usize, usize, String)>>,
    watcher_clients: HashMap<ClientId, WatcherState>,
    followed_client_id: Option<ClientId>,
    watcher_followed_content: Option<(ClientId, Option<Size>)>,
    cached_layouts: Vec<LayoutInfo>,
    cached_layout_errors: Vec<LayoutWithError>,
    pane_render_subscribers: HashMap<ClientId, PaneRenderSubscription>,
    /// fork addition: `zellij action watch`, one stream per subscribed client.
    session_event_streams: HashMap<ClientId, EventStream>,
    /// New for every server, on every line of every stream.
    session_event_epoch: String,
    /// When the streams last looked at the session, for the render path's rate limit.
    session_event_last_look: Option<Instant>,
    /// Cleared to stop the tick thread once the last stream is gone.
    session_event_ticker: Option<Arc<AtomicBool>>,
    event_subscribers: event_subscribers::EventSubscribers,
    background_plugin_subscriptions: HashMap<(PluginId, ClientId), HashSet<EventType>>,
    last_reported_plugin_tab_indices: HashMap<PluginId, usize>,
    pub(crate) pending_session_card: Option<ClientId>,
    pub(crate) terminal_command_submitted: bool,
    pub(crate) swap_layout_notification: bool,
    pub(crate) hidden_bars: HiddenBars,
    pub(crate) hidden_bars_notification: bool,
    pub(crate) mode_hints_when_bars_hidden: bool,
    pub(crate) mode_hints_requested: HashSet<ClientId>,
    grapheme_clusters: bool,
    pub(crate) on_quit: zellij_utils::input::options::OnQuit,
    last_reported_client_visible_plugins: HashMap<ClientId, HashSet<PluginId>>,
    pending_selectable_panes: HashMap<PaneId, bool>,
    state_report_target: Option<(PluginId, ClientId)>,
    next_forward_token: u32,
    pending_forwarded_queries: HashMap<u32, PendingForwardEntry>,
    forward_queue: VecDeque<PendingForward>,
    forward_in_flight_token: Option<u32>,
    pending_clipboard_forwards: HashMap<u32, PendingForwardEntry>,
    clipboard_forward_queue: VecDeque<PendingForward>,
    clipboard_forward_in_flight_token: Option<u32>,
    paste_buffer_read_enabled: bool,
    nested_guest_tracker: NestedGuestTracker,
    nested_ancestry: Vec<String>,
    nested_via_client_id: Option<ClientId>,
    nested_fullscreen_panes: HashSet<PaneId>,
    own_fullscreen_requested: bool,
    reported_guest_fullscreen: HashMap<PaneId, bool>,
    host_fullscreen: bool,
    dimmed_clients: HashSet<ClientId>,
    nested_guest_choices: HashMap<(ClientId, PaneId), NestedGuestChoice>,
    close_prompts: HashMap<ClientId, u64>,
    next_close_prompt_id: u64,
    guest_ascend_keys: HashMap<PaneId, Vec<KeyWithModifier>>,
    guest_capabilities: HashMap<PaneId, Vec<NestedSessionCapability>>,
    guest_last_mode: HashMap<PaneId, GuestModeReport>,
    pending_keybinds_requests: HashMap<u64, PendingKeybindsRequest>,
    next_keybinds_request_id: u64,
    host_capabilities: Vec<NestedSessionCapability>,
    held_keybinds_requests: HashMap<ClientId, VecDeque<u64>>,
    own_keybinds_generation: u64,
    upward_generation: u64,
    upward_identity: Option<(Option<PaneId>, Vec<String>, u64)>,
    last_reported_upward: Option<GuestModeReport>,
    host_descend_keys: Vec<KeyWithModifier>,
    host_descended: bool,
    host_terminal_theme_mode: Option<HostTerminalThemeMode>,
    last_host_reported_theme_mode: Option<HostTerminalThemeMode>,
    theme_policy: ThemePolicy,
    configured_explicit_theme_hue: Option<ThemeHue>,
    host_theme_dark_styling: Option<Styling>,
    host_theme_light_styling: Option<Styling>,
    nested_session_handling: NestedSessionHandling,
    last_mobile_state_sent: HashMap<ClientId, MobileStatePayload>,
    pane_output_activity: HashMap<PaneId, PaneOutputStamp>,
    pane_ids_never_created: BTreeSet<PaneId>,
    pane_not_created_reasons: HashMap<PaneId, PaneNotCreatedReason>,
    /// What the pty thread last told us each terminal pane is running, keyed by terminal id.
    /// Read only when stamping `PaneInfo`; see `ScreenInstruction::UpdatePaneProcessInfo`.
    pane_process_info: HashMap<u32, PaneProcessInfo>,
    /// fork addition: terminal_id -> the agent the session saw start in that pane. A message to
    /// an agent with no state is held as `starting`; see [`AgentStart`].
    agent_seen_at: HashMap<u32, AgentStart>,
    /// fork addition: the last agent each terminal pane ran, for a pane whose agent has left.
    last_agents: LastAgents,
    /// terminal_id -> the command line to type at that pane's first prompt; see
    /// `ScreenInstruction::PrefillPane`.
    pending_prefills: HashMap<u32, String>,
    /// fork addition: the last few closed terminal panes; see `crate::closed_panes`.
    closed_panes: ClosedPanes,
    /// fork addition: messages from other agents, held for this session's agents until they can
    /// go in; see `crate::agent_mail`.
    agent_mail: crate::agent_mail::Mailbox,
    /// fork addition: whether the thread that drives `DrainAgentMessages` runs.
    agent_mail_ticking: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// fork addition: the guard's quiet window: the config's `agent_message_quiet`, or
    /// `agent_mail::QUIET_MS`.
    agent_mail_quiet_ms: u64,
    /// fork addition: how long a new agent has to report a state: the config's
    /// `agent_startup_grace`, or `agent_mail::STARTUP_MS`.
    agent_mail_startup_ms: u64,
    /// fork addition: the input guard, shared with the route thread; see `crate::input_guard`.
    input_guards: crate::input_guard::SharedInputGuards,
    /// fork addition: where every client was looking before an agent's call that is still
    /// running, by the CLI client id of that call.
    input_guard_snapshots: HashMap<
        ClientId,
        (
            std::time::Instant,
            HashMap<ClientId, crate::input_guard::Spot>,
        ),
    >,
    /// fork addition: whether the thread that drives `InputGuardTick` runs.
    input_guard_ticking: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// fork addition: the guard markers the frames were last drawn with.
    input_guard_markers: HashMap<ClientId, PaneId>,
    /// fork addition: messages posted to an OpenCode agent's own server whose answer has not come
    /// back, by id. None of them is typed in while it is here; see `crate::opencode_api`.
    opencode_in_flight: HashMap<String, OpenCodeAttempt>,
    /// fork addition: messages whose post to OpenCode failed once; they are typed in from then on.
    opencode_typed: HashSet<String>,
    /// fork addition: a reopened pane's old handle, waiting for the pane to exist. See
    /// `ScreenInstruction::ExpectReopenedPane`.
    pending_reopen_handles: HashMap<u32, String>,
    /// fork addition: tab id -> the handle and the prefill of the pane a reopen is building
    /// that tab for, applied when its layout arrives.
    reopen_in_new_tab: HashMap<usize, (String, Option<String>)>,
    /// Whether this session answers "which panes run a coding agent" at all. `detect_agents`,
    /// default true, owned by the pty thread and told to Screen with the process info it gates.
    detect_agents: bool,
    mobile_web_prefs: HashMap<ClientId, MobileWebPrefs>,
    client_host_focused: HashMap<ClientId, bool>,
    hidden_plugins: HashSet<u32>,
    client_notification_protocols: HashMap<ClientId, NotificationProtocol>,
    /// fork addition: the `OSC 9;4` progress each client was last sent. See `terminal_progress`.
    client_progress: HashMap<ClientId, ClientProgress>,
    host_notification_protocol: HostNotificationProtocol,
    client_host_terminal_env: HashMap<ClientId, BTreeMap<String, String>>,
    last_forwarded_osc7: HashMap<ClientId, Option<String>>,
    pub attention: crate::attention::AttentionTracker,
    last_session_attention: Option<zellij_utils::attention::SessionAttention>,
    pub(crate) global_attention: Option<zellij_utils::attention::GlobalAttention>,
    pub(crate) client_session_histories: HashMap<ClientId, attention::ClientSessionHistory>,
    last_session_history_infos:
        HashMap<ClientId, zellij_utils::session_history::SessionHistoryInfo>,
    remote_actions: crate::session_link::RemoteActions,
    pub(crate) pending_session_card_away_since: HashMap<ClientId, u64>,
    pane_mirrors: mirror::PaneMirrors,
    mirror_connector: Arc<dyn zellij_utils::pane_mirror::MirrorConnector>,
    live_views: crate::pane_mirror::SharedLiveViews,
    bell_dwell: BellDwellTracker,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionPaneCommand {
    MarkSeen(zellij_utils::data::PaneId),
    Write(zellij_utils::data::PaneId, Vec<u8>),
    Key(zellij_utils::data::PaneId, KeyWithModifier),
    ToggleMute(zellij_utils::data::PaneId),
    ToggleIgnoreOutput(zellij_utils::data::PaneId),
    ToggleWatch(zellij_utils::data::PaneId),
    Focus(zellij_utils::data::PaneId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThemePolicy {
    Auto,
    Pinned(HostTerminalThemeMode),
}

/// What one pass of `Screen::sweep_bells` found.
#[derive(Debug, Default)]
struct BellSweep {
    /// Panes that newly acquired a pending bell, for the visual flash.
    panes_to_flash: Vec<PaneId>,
    /// Tabs whose bell indicator newly lit, for the visual flash.
    tabs_to_flash: Vec<usize>,
    /// A bell rang somewhere this pass, so an attached client should hear one.
    has_bell: bool,
    /// Recorded bell state changed, so the session state is worth reporting.
    state_changed: bool,
}

/// A pending forward waiting to be dispatched once the current in-flight
/// forward's barrier reply (or timeout) arrives.
#[derive(Debug, Clone)]
struct PendingForward {
    token: u32,
    pane_id: PaneId,
    query: crate::host_query::HostQuery,
}

/// A forward currently in flight (dispatched to the client, waiting
/// for a reply). Retains the `HostQuery` classification so we can
/// fall back to cache-synthesized replies when the live reply is
/// empty (no client attached, client-side timeout, etc.) without
/// re-parsing byte strings.
#[derive(Debug, Clone)]
struct PendingForwardEntry {
    pane_id: PaneId,
    query: crate::host_query::HostQuery,
}

/// Reserved sentinel token for Zellij's own startup batch of host
/// queries (pixel dims, bg/fg, sync-output, palette registers). The
/// existing fire-and-forget startup plumbing is unchanged today; the
/// sentinel exists so a future migration can route the startup batch
/// through the same forwarded-query mechanism as per-pane queries
/// while keeping its replies routable to `Screen`'s cached state
/// rather than to a pane's pty. Reserved value 0 is excluded from
/// `next_forward_token` allocation by the wrap-skip in
/// `forward_host_query`.
const STARTUP_SENTINEL_TOKEN: u32 = 0;

/// Server-side deadline for a forwarded host query. If no
/// `ForwardedReplyFromHost` arrives within this window, the server
/// synthesizes an empty reply for itself so the in-flight slot
/// releases and queued forwards continue to drain.
///
/// This recovers the worst-case where the connected client doesn't
/// understand `ServerToClientMsg::ForwardQueryToHost` (an old client
/// against a new server) — without it the slot would deadlock and
/// every app-issued host query would hang. The window is generous
/// relative to the 500 ms client-side deadline so a well-behaved new
/// client always replies first; only the old-client and
/// network-pathological cases ever see this fire.
const SERVER_FORWARD_TIMEOUT_MS: u64 = 1000;

const SERVER_CLIPBOARD_FORWARD_TIMEOUT_MS: u64 = 35_000;

const RECENTLY_DISCONNECTED_CLIENTS_LIMIT: usize = 256;

pub(crate) const ECHO_WINDOW: Duration = Duration::from_millis(50);

pub(crate) fn answers_typed_input(last_input: Option<Instant>, now: Instant) -> bool {
    match last_input {
        Some(last_input) => now.saturating_duration_since(last_input) <= ECHO_WINDOW,
        None => false,
    }
}

#[derive(Debug, Default)]
pub(crate) struct TypedInput {
    last_input: HashMap<u32, Instant>,
}

impl TypedInput {
    pub fn record(&mut self, terminal_id: u32, now: Instant) {
        self.last_input.insert(terminal_id, now);
    }

    pub fn forget(&mut self, terminal_id: u32) {
        self.last_input.remove(&terminal_id);
    }

    pub fn output_answers_input(&mut self, terminal_id: u32, now: Instant) -> bool {
        answers_typed_input(self.last_input.remove(&terminal_id), now)
    }
}

#[cfg(test)]
mod typed_input_tests {
    use super::*;

    #[test]
    fn output_within_the_echo_window_answers_typed_input() {
        let typed_at = Instant::now();
        assert!(answers_typed_input(
            Some(typed_at),
            typed_at + ECHO_WINDOW - Duration::from_millis(1)
        ));
    }

    #[test]
    fn output_after_the_echo_window_does_not_answer_typed_input() {
        let typed_at = Instant::now();
        assert!(!answers_typed_input(
            Some(typed_at),
            typed_at + ECHO_WINDOW + Duration::from_millis(1)
        ));
    }

    #[test]
    fn output_without_typed_input_does_not_answer_it() {
        assert!(!answers_typed_input(None, Instant::now()));
    }

    #[test]
    fn only_the_first_output_after_a_keystroke_answers_it() {
        let typed_at = Instant::now();
        let mut typed_input = TypedInput::default();
        typed_input.record(7, typed_at);
        let now = typed_at + Duration::from_millis(1);
        assert!(typed_input.output_answers_input(7, now));
        assert!(!typed_input.output_answers_input(7, now));
    }

    #[test]
    fn a_keystroke_only_counts_for_the_terminal_it_was_written_to() {
        let typed_at = Instant::now();
        let mut typed_input = TypedInput::default();
        typed_input.record(7, typed_at);
        let now = typed_at + Duration::from_millis(1);
        assert!(!typed_input.output_answers_input(8, now));
        assert!(typed_input.output_answers_input(7, now));
    }

    #[test]
    fn a_forgotten_terminal_no_longer_answers_typed_input() {
        let typed_at = Instant::now();
        let mut typed_input = TypedInput::default();
        typed_input.record(7, typed_at);
        typed_input.forget(7);
        assert!(!typed_input.output_answers_input(7, typed_at));
    }
}
/// What `close-pane` answers when it is asked to close the focused pane and nothing is focused.
///
/// A detached session has no client holding the focus, so the request is well formed and its
/// subject is not there - a miss, not an error, and certainly not a success. The CLI guard
/// (`missing_target_from_outside_a_pane`) catches this from outside the session; from inside it,
/// with `$ZELLIJ_SESSION_NAME` naming a session nobody is attached to, this is the only place that
/// can tell.
pub const NO_FOCUSED_PANE_TO_CLOSE: &str =
    "`close-pane` has no focused pane to close: nothing is attached to this session. \
     Pass --pane-id. `zellij action list-panes` lists them.";

/// What `go-to-tab-name` says when it has only a focus move left to do and nothing is attached.
///
/// Making the tab no longer needs a client - a detached session sizes one against itself - so
/// `--create` is answered. Moving the focus is the half that cannot be done, because a detached
/// session has no focused tab for the command to move.
pub const NO_CLIENT_TO_MOVE_TO_A_TAB: &str =
    "`go-to-tab-name` has no client to move: nothing is attached to this session.";

/// The same, for the verb that takes an id. It has no `--create` half to answer, so with nothing
/// attached there is nothing left of it at all.
pub const NO_CLIENT_TO_MOVE_TO_A_TAB_BY_ID: &str =
    "`go-to-tab-by-id` has no client to move: nothing is attached to this session.";

impl Screen {
    /// Creates and returns a new [`Screen`].
    pub fn new(
        bus: Bus<ScreenInstruction>,
        client_attributes: &ClientAttributes,
        max_panes: Option<usize>,
        mut mode_info: ModeInfo,
        pane_frame_style: PaneFrameStyle,
        auto_layout: bool,
        session_is_mirrored: bool,
        copy_options: CopyOptions,
        debug: bool,
        default_layout: Box<Layout>,
        default_layout_name: Option<String>,
        default_shell: PathBuf,
        session_serialization: bool,
        serialize_pane_viewport: bool,
        scrollback_lines_to_serialize: Option<usize>,
        styled_underlines: bool,
        osc8_hyperlinks: bool,
        arrow_fonts: bool,
        layout_dir: Option<PathBuf>,
        explicitly_disable_kitty_keyboard_protocol: bool,
        support_kitty_graphics_protocol: bool,
        stacked_resize: bool,
        stacked_pane_list: bool,
        stacked_pane_list_orientation: StackListOrientation,
        default_editor: Option<PathBuf>,
        default_floating_size: Option<DefaultFloatingSize>,
        input_while_scrolled: InputWhileScrolled,
        command_pane_on_clean_exit: CommandPaneOnCleanExit,
        web_clients_allowed: bool,
        web_sharing: WebSharing,
        advanced_mouse_actions: bool,
        osc133_command_selection: bool,
        word_separators: String,
        mouse_scroll_resize: bool,
        scroll_mode_sync: bool,
        mouse_hover_effects: bool,
        mouse_hover_tips: bool,
        visual_bell: bool,
        bell_clear_delay_ms: u64,
        focus_follows_mouse: bool,
        mouse_click_through: bool,
        web_server_ip: IpAddr,
        web_server_port: u16,
        nested_session_handling: NestedSessionHandling,
        session_id: String,
    ) -> Self {
        let session_name = mode_info.session_name.clone().unwrap_or_default();
        let session_info = SessionInfo::new(session_name.clone());
        let mut peer_sessions_cache = BTreeMap::new();
        let resurrectable_sessions_cache = BTreeMap::new();
        peer_sessions_cache.insert(session_name.clone(), session_info);
        let current_pane_group = PaneGroups::new(bus.senders.clone());
        Screen {
            bus,
            max_panes,
            pixel_dimensions: Default::default(),
            character_cell_size: Rc::new(RefCell::new(None)),
            stacked_resize: Rc::new(RefCell::new(stacked_resize)),
            default_floating_size: Rc::new(RefCell::new(default_floating_size)),
            input_while_scrolled: Rc::new(RefCell::new(input_while_scrolled)),
            command_pane_on_clean_exit: Rc::new(RefCell::new(command_pane_on_clean_exit)),
            stacked_pane_list: Rc::new(RefCell::new(stacked_pane_list)),
            stacked_pane_list_orientation,
            sixel_image_store: Rc::new(RefCell::new(SixelImageStore::default())),
            kitty_image_store: Rc::new(RefCell::new(KittyImageStore::default())),
            kitty_host_capabilities: Rc::new(RefCell::new(HashMap::new())),
            kitty_local_media: Rc::new(RefCell::new(HashMap::new())),
            sixel_host_capabilities: Rc::new(RefCell::new(HashMap::new())),
            client_kitty_host_state: Rc::new(RefCell::new(HashMap::new())),
            structured_render_clients: Rc::new(RefCell::new(HashMap::new())),
            render_waits_for_ack: false,
            clipboard_paste_clients: HashMap::new(),
            pending_client_vte_instructions: HashMap::new(),
            style: client_attributes.style,
            connected_clients: Rc::new(RefCell::new(HashMap::new())),
            client_display_slots: Rc::new(RefCell::new(HashMap::new())),
            recently_disconnected_clients: VecDeque::new(),
            active_tab_ids: BTreeMap::new(),
            client_sizes: HashMap::new(),
            size_with_no_client: client_attributes.size,
            client_ttys: HashMap::new(),
            session_warnings: vec![],
            global_last_active_tab_id: 0,
            tabs: BTreeMap::new(),
            last_single_pane_tab_names: HashMap::new(),
            last_reported_focus: HashMap::new(),
            terminal_emulator_colors: Rc::new(RefCell::new(Palette::default())),
            terminal_emulator_color_codes: Rc::new(RefCell::new(HashMap::new())),
            tab_history: BTreeMap::new(),
            pane_history: BTreeMap::new(),
            mode_info: BTreeMap::new(),
            default_keybinds: Arc::new(std::mem::take(&mut mode_info.keybinds)),
            client_keybinds: BTreeMap::new(),
            default_context_menu_config: ContextMenuConfig::default(),
            context_menu_configs: HashMap::new(),
            configured_default_shell: None,
            default_mousebinds: zellij_utils::input::config_settings::default_config()
                .mousebinds
                .clone(),
            client_mousebinds: HashMap::new(),
            open_context_menus: HashMap::new(),
            last_client_input: HashMap::new(),
            last_mouse_positions: HashMap::new(),
            rename_pane_targets: HashMap::new(),
            rename_tab_targets: HashMap::new(),
            session_rename_drafts: HashMap::new(),
            default_mode_info: mode_info,
            pane_frame_style,
            pane_frame_style_before_none: pane_frame_style,
            auto_layout,
            session_is_mirrored,
            copy_options,
            debug,
            session_name,
            session_id,
            peer_sessions_cache,
            default_layout,
            default_layout_name,
            default_shell,
            session_serialization,
            serialize_pane_viewport,
            scrollback_lines_to_serialize,
            styled_underlines,
            osc8_hyperlinks,
            arrow_fonts,
            resurrectable_sessions_cache,
            layout_dir,
            explicitly_disable_kitty_keyboard_protocol,
            support_kitty_graphics_protocol,
            default_editor,
            web_clients_allowed,
            web_sharing,
            current_pane_group: Rc::new(RefCell::new(current_pane_group)),
            currently_marking_pane_group: Rc::new(RefCell::new(HashMap::new())),
            advanced_mouse_actions,
            osc133_command_selection,
            word_separators,
            mouse_scroll_resize,
            scroll_mode_sync,
            mouse_hover_effects,
            mouse_hover_tips,
            visual_bell,
            focus_follows_mouse,
            mouse_click_through,
            context_menu_enabled: true,
            web_server_ip,
            web_server_port,
            render_blocker: RenderBlocker::new(100),
            last_reported_tab_structure: None,
            watcher_clients: HashMap::new(),
            followed_client_id: None,
            watcher_followed_content: None,
            cached_layouts: vec![],
            cached_layout_errors: vec![],
            pane_render_subscribers: HashMap::new(),
            event_subscribers: Default::default(),
            pane_mirrors: Default::default(),
            mirror_connector: Arc::new(zellij_utils::pane_mirror::LocalSocketConnector),
            live_views: Default::default(),
            session_event_streams: HashMap::new(),
            session_event_epoch: zellij_utils::event_stream::new_epoch(),
            session_event_last_look: None,
            session_event_ticker: None,
            background_plugin_subscriptions: HashMap::new(),
            last_reported_plugin_tab_indices: HashMap::new(),
            pending_session_card: None,
            terminal_command_submitted: false,
            swap_layout_notification: true,
            hidden_bars: HiddenBars::default(),
            hidden_bars_notification: true,
            mode_hints_when_bars_hidden: true,
            mode_hints_requested: HashSet::new(),
            grapheme_clusters: false,
            on_quit: Default::default(),
            last_reported_client_visible_plugins: HashMap::new(),
            pending_selectable_panes: HashMap::new(),
            state_report_target: None,
            next_forward_token: 1, // 0 is reserved as the startup sentinel
            pending_forwarded_queries: HashMap::new(),
            forward_queue: VecDeque::new(),
            forward_in_flight_token: None,
            pending_clipboard_forwards: HashMap::new(),
            clipboard_forward_queue: VecDeque::new(),
            clipboard_forward_in_flight_token: None,
            paste_buffer_read_enabled: false,
            nested_guest_tracker: NestedGuestTracker::default(),
            nested_ancestry: vec![],
            nested_via_client_id: None,
            nested_fullscreen_panes: HashSet::new(),
            own_fullscreen_requested: false,
            reported_guest_fullscreen: HashMap::new(),
            host_fullscreen: false,
            dimmed_clients: HashSet::new(),
            nested_guest_choices: HashMap::new(),
            close_prompts: HashMap::new(),
            next_close_prompt_id: 0,
            guest_ascend_keys: HashMap::new(),
            guest_capabilities: HashMap::new(),
            guest_last_mode: HashMap::new(),
            pending_keybinds_requests: HashMap::new(),
            next_keybinds_request_id: 0,
            host_capabilities: vec![],
            held_keybinds_requests: HashMap::new(),
            own_keybinds_generation: 0,
            upward_generation: 0,
            upward_identity: None,
            last_reported_upward: None,
            host_descend_keys: vec![],
            host_descended: false,
            host_terminal_theme_mode: None,
            last_host_reported_theme_mode: None,
            theme_policy: ThemePolicy::Auto,
            configured_explicit_theme_hue: None,
            host_theme_dark_styling: None,
            host_theme_light_styling: None,
            nested_session_handling,
            last_mobile_state_sent: HashMap::new(),
            pane_output_activity: HashMap::new(),
            pane_ids_never_created: BTreeSet::new(),
            pane_not_created_reasons: HashMap::new(),
            pane_process_info: HashMap::new(),
            agent_seen_at: HashMap::new(),
            last_agents: LastAgents::default(),
            pending_prefills: HashMap::new(),
            closed_panes: ClosedPanes::default(),
            agent_mail: Default::default(),
            agent_mail_ticking: Default::default(),
            agent_mail_quiet_ms: zellij_utils::agent_mail::QUIET_MS,
            agent_mail_startup_ms: zellij_utils::agent_mail::STARTUP_MS,
            input_guards: Default::default(),
            input_guard_snapshots: HashMap::new(),
            input_guard_ticking: Default::default(),
            input_guard_markers: HashMap::new(),
            opencode_in_flight: HashMap::new(),
            opencode_typed: HashSet::new(),
            pending_reopen_handles: HashMap::new(),
            reopen_in_new_tab: HashMap::new(),
            detect_agents: DETECT_AGENTS_DEFAULT,
            mobile_web_prefs: HashMap::new(),
            client_host_focused: HashMap::new(),
            hidden_plugins: HashSet::new(),
            client_notification_protocols: HashMap::new(),
            client_progress: HashMap::new(),
            host_notification_protocol: HostNotificationProtocol::default(),
            client_host_terminal_env: HashMap::new(),
            last_forwarded_osc7: HashMap::new(),
            attention: {
                let mut attention = crate::attention::AttentionTracker::default();
                attention.set_look_dwell_ms(bell_clear_delay_ms);
                attention
            },
            last_session_attention: None,
            global_attention: None,
            client_session_histories: HashMap::new(),
            last_session_history_infos: HashMap::new(),
            remote_actions: crate::session_link::RemoteActions::default(),
            pending_session_card_away_since: HashMap::new(),
            bell_dwell: {
                let mut bell_dwell = BellDwellTracker::default();
                bell_dwell.set_delay_ms(bell_clear_delay_ms);
                bell_dwell
            },
        }
    }

    fn client_location(&self, client_id: ClientId) -> Option<String> {
        let empty = BTreeMap::new();
        zellij_utils::input::cli_assets::client_location(
            self.client_host_terminal_env
                .get(&client_id)
                .unwrap_or(&empty),
            self.client_is_web(client_id),
        )
    }

    fn client_is_web(&self, client_id: ClientId) -> bool {
        self.connected_clients
            .borrow()
            .get(&client_id)
            .copied()
            .unwrap_or(false)
    }

    fn get_new_tab_id(&self) -> usize {
        if let Some(id) = self.tabs.keys().last() {
            *id + 1
        } else {
            0
        }
    }

    /// Gets a tab by its stable ID (BTreeMap key).
    ///
    /// Use this when you have a tab ID from active_tab_ids, tab_history, or tab.id.
    fn get_tab_by_id(&self, id: usize) -> Option<&Tab> {
        self.tabs.get(&id)
    }

    /// Gets a mutable tab by its stable ID (BTreeMap key).
    fn get_tab_by_id_mut(&mut self, id: usize) -> Option<&mut Tab> {
        self.tabs.get_mut(&id)
    }

    /// Gets a mutable tab by its display position (0-based).
    fn get_tab_by_position_mut(&mut self, position: usize) -> Option<&mut Tab> {
        self.tabs.values_mut().find(|t| t.position == position)
    }

    /// Gets the stable ID of the tab at the given display position.
    ///
    /// Use this to convert position → ID for BTreeMap lookups.
    fn get_tab_id_at_position(&self, position: usize) -> Option<usize> {
        self.tabs
            .values()
            .find(|t| t.position == position)
            .map(|t| t.id)
    }

    /// Gets the display position of the tab with the given ID.
    ///
    /// Use this to convert ID → position for user-facing operations.
    fn get_tab_position_by_id(&self, id: usize) -> Option<usize> {
        self.tabs.get(&id).map(|t| t.position)
    }

    fn move_clients_from_closed_tab(
        &mut self,
        client_ids_and_mode_infos: Vec<(ClientId, ModeInfo)>,
    ) -> Result<()> {
        let err_context = || "failed to move clients from closed tab".to_string();

        if self.tabs.is_empty() {
            Err::<(), _>(anyhow!(
                "No tabs left, cannot move clients: {:?} from closed tab",
                client_ids_and_mode_infos
            ))
            .with_context(err_context)
            .non_fatal();

            return Ok(());
        }
        let first_tab_index = *self
            .tabs
            .keys()
            .next()
            .context("screen contained no tabs")
            .with_context(err_context)?;
        let mut arriving_client_ids: HashMap<usize, Vec<ClientId>> = HashMap::new();
        for (client_id, client_mode_info) in client_ids_and_mode_infos {
            let client_tab_history = self.tab_history.entry(client_id).or_insert_with(Vec::new);
            if let Some(client_previous_tab) = client_tab_history.pop() {
                if let Some(client_active_tab) = self.tabs.get_mut(&client_previous_tab) {
                    self.active_tab_ids.insert(client_id, client_previous_tab);
                    client_active_tab
                        .add_client(client_id, Some(client_mode_info))
                        .with_context(err_context)?;
                    arriving_client_ids
                        .entry(client_previous_tab)
                        .or_default()
                        .push(client_id);
                    continue;
                }
            }
            self.active_tab_ids.insert(client_id, first_tab_index);
            self.tabs
                .get_mut(&first_tab_index)
                .with_context(err_context)?
                .add_client(client_id, Some(client_mode_info))
                .with_context(err_context)?;
            arriving_client_ids
                .entry(first_tab_index)
                .or_default()
                .push(client_id);
        }
        let destinations_overflowed_by_arriving_clients: HashSet<usize> = arriving_client_ids
            .iter()
            .filter(|(destination_tab_id, client_ids)| {
                self.clients_are_larger_than_tab(**destination_tab_id, client_ids)
            })
            .map(|(destination_tab_id, _client_ids)| *destination_tab_id)
            .collect();
        for destination_tab_id in arriving_client_ids.keys() {
            if let Some(destination_tab) = self.tabs.get_mut(destination_tab_id) {
                destination_tab
                    .update_input_modes()
                    .with_context(err_context)?;
                if destinations_overflowed_by_arriving_clients.contains(destination_tab_id) {
                    destination_tab.set_should_clear_display_before_rendering();
                }
            }
        }
        Ok(())
    }

    fn move_suppressed_panes_from_closed_tab(
        &mut self,
        suppressed_panes: SuppressedPanes,
    ) -> Result<()> {
        // TODO: this is not entirely accurate, these also sometimes contain a pane who's
        // scrollback is being edited - in this case we need to close it or to move it to the
        // appropriate tab
        let err_context = || "Failed to move suppressed panes from closed tab";
        let first_tab_index = *self
            .tabs
            .keys()
            .next()
            .context("screen contains no tabs")
            .with_context(err_context)?;
        self.tabs
            .get_mut(&first_tab_index)
            .with_context(err_context)?
            .add_suppressed_panes(suppressed_panes);
        Ok(())
    }

    fn move_clients_between_tabs(
        &mut self,
        source_tab_index: usize,
        destination_tab_index: usize,
        update_mode_infos: bool,
        clients_to_move: Option<Vec<ClientId>>,
    ) -> Result<()> {
        let err_context = || {
            format!(
                "failed to move clients from tab {source_tab_index} to tab {destination_tab_index}"
            )
        };

        // None ==> move all clients
        let drained_clients = self
            .get_indexed_tab_mut(source_tab_index)
            .map(|t| t.drain_connected_clients(clients_to_move));

        if let Some(client_mode_info_in_source_tab) = drained_clients {
            let arriving_client_ids: Vec<ClientId> = client_mode_info_in_source_tab
                .iter()
                .map(|(client_id, _mode_info)| *client_id)
                .collect();
            self.clear_input_guards_on_drain(&arriving_client_ids);
            let arriving_clients_overflow_destination =
                self.clients_are_larger_than_tab(destination_tab_index, &arriving_client_ids);
            let destination_tab = self
                .get_indexed_tab_mut(destination_tab_index)
                .context("failed to get destination tab by index")
                .with_context(err_context)?;
            destination_tab
                .add_multiple_clients(client_mode_info_in_source_tab)
                .with_context(err_context)?;
            if update_mode_infos {
                destination_tab
                    .update_input_modes()
                    .with_context(err_context)?;
            }
            destination_tab.set_force_render();
            if destination_tab.has_stack_lists() || arriving_clients_overflow_destination {
                destination_tab.set_should_clear_display_before_rendering();
            }
            destination_tab.visible(true).with_context(err_context)?;
        }
        Ok(())
    }

    fn update_client_tab_focus(&mut self, client_id: ClientId, new_tab_index: usize) {
        match self.active_tab_ids.get(&client_id).copied() {
            Some(old_tab_index) if old_tab_index != new_tab_index => {
                self.move_popups_to_new_tab(client_id, old_tab_index, new_tab_index);
            },
            None => {
                self.close_popup_for_client(client_id);
            },
            _ => {},
        }
        match self.active_tab_ids.remove(&client_id) {
            Some(old_active_index) => {
                self.active_tab_ids.insert(client_id, new_tab_index);
                let client_tab_history = self.tab_history.entry(client_id).or_insert_with(Vec::new);
                client_tab_history.retain(|&e| e != new_tab_index);
                client_tab_history.push(old_active_index);
            },
            None => {
                self.active_tab_ids.insert(client_id, new_tab_index);
            },
        }
        self.clear_bell_for_focused_pane(client_id);
        self.update_mode_hints(client_id);
    }

    /// A helper function to switch to a new tab at specified position.
    fn switch_active_tab(
        &mut self,
        new_tab_pos: usize,
        should_change_pane_focus: Option<Direction>,
        update_mode_infos: bool,
        client_id: ClientId,
    ) -> Result<()> {
        let err_context = || {
            format!(
            "Failed to switch to active tab at position {new_tab_pos} for client id: {client_id:?}"
        )
        };

        if let Some(new_tab) = self.tabs.values().find(|t| t.position == new_tab_pos) {
            match self.get_active_tab(client_id) {
                Ok(current_tab) => {
                    // If new active tab is same as the current one, do nothing.
                    if current_tab.position == new_tab_pos {
                        return Ok(());
                    }

                    let current_tab_index = current_tab.id;
                    let new_tab_index = new_tab.id;
                    let affected_client_ids: Vec<ClientId> = if self.session_is_mirrored {
                        self.connected_clients
                            .borrow()
                            .iter()
                            .map(|(c, _i)| *c)
                            .collect()
                    } else {
                        vec![client_id]
                    };
                    let old_focused_panes: Vec<(ClientId, Option<PaneId>)> = affected_client_ids
                        .iter()
                        .map(|c| (*c, self.get_active_pane_id(c)))
                        .collect();
                    if self.session_is_mirrored {
                        self.move_clients_between_tabs(
                            current_tab_index,
                            new_tab_index,
                            update_mode_infos,
                            None,
                        )
                        .with_context(err_context)?;
                        let all_connected_clients: Vec<ClientId> = self
                            .connected_clients
                            .borrow()
                            .iter()
                            .map(|(c, _i)| *c)
                            .collect();
                        for client_id in all_connected_clients {
                            self.update_client_tab_focus(client_id, new_tab_index);
                            match (
                                should_change_pane_focus,
                                self.get_indexed_tab_mut(new_tab_index),
                            ) {
                                (Some(direction), Some(new_tab)) => {
                                    new_tab.focus_pane_on_edge(direction, client_id);
                                },
                                _ => {},
                            }
                        }
                    } else {
                        self.move_clients_between_tabs(
                            current_tab_index,
                            new_tab_index,
                            update_mode_infos,
                            Some(vec![client_id]),
                        )
                        .with_context(err_context)?;
                        match (
                            should_change_pane_focus,
                            self.get_indexed_tab_mut(new_tab_index),
                        ) {
                            (Some(direction), Some(new_tab)) => {
                                new_tab.focus_pane_on_edge(direction, client_id);
                            },
                            _ => {},
                        }
                        self.update_client_tab_focus(client_id, new_tab_index);
                    }

                    if let Some(current_tab) = self.get_indexed_tab_mut(current_tab_index) {
                        if current_tab.has_no_connected_clients() {
                            current_tab.visible(false).with_context(err_context)?;
                        }
                    } else {
                        Err::<(), _>(anyhow!("Tab index {:?} not found", current_tab_index))
                            .with_context(err_context)
                            .non_fatal();
                    }

                    // Clear tab bell notification for the newly active tab
                    if let Some(new_tab) = self.tabs.get_mut(&new_tab_index) {
                        let tab_id = new_tab.id;
                        new_tab.clear_tab_bell_notification();
                        let _ = self
                            .bus
                            .senders
                            .send_to_background_jobs(BackgroundJob::StopFlashTabBell(tab_id));
                    }

                    self.recompute_tab_size(current_tab_index)
                        .with_context(err_context)?;
                    self.recompute_tab_size(new_tab_index)
                        .with_context(err_context)?;

                    self.log_and_report_session_state()
                        .with_context(err_context)?;
                    for (affected_client_id, old_pane_id) in old_focused_panes {
                        let new_pane_id = self.get_active_pane_id(&affected_client_id);
                        if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                            self.report_key_passthrough_state(affected_client_id, old, new);
                        }
                        let _ = self.sync_scroll_mode_on_focus(affected_client_id);
                    }
                    return self.render(None).with_context(err_context);
                },
                Err(err) => Err::<(), _>(err).with_context(err_context).non_fatal(),
            }
        }
        Ok(())
    }

    /// A helper function to switch to a new tab with specified name. Return true if tab [name] has
    /// been created, else false.
    fn switch_active_tab_name(&mut self, name: String, client_id: ClientId) -> Result<bool> {
        match self.tabs.values().find(|t| t.name == name) {
            Some(new_tab) => {
                self.switch_active_tab(new_tab.position, None, true, client_id)?;
                Ok(true)
            },
            None => Ok(false),
        }
    }

    /// Sets this [`Screen`]'s active [`Tab`] to the next tab.
    pub fn switch_tab_next(
        &mut self,
        should_change_pane_focus: Option<Direction>,
        update_mode_infos: bool,
        client_id: ClientId,
    ) -> Result<()> {
        let err_context = || format!("failed to switch to next tab for client {client_id}");

        let client_id = if self.get_active_tab(client_id).is_ok() {
            Some(client_id)
        } else {
            self.get_first_client_id()
        };

        if let Some(client_id) = client_id {
            match self.get_active_tab(client_id) {
                Ok(active_tab) => {
                    let active_tab_pos = active_tab.position;
                    let new_tab_pos = (active_tab_pos + 1) % self.tabs.len();
                    return self.switch_active_tab(
                        new_tab_pos,
                        should_change_pane_focus,
                        update_mode_infos,
                        client_id,
                    );
                },
                Err(err) => Err::<(), _>(err).with_context(err_context).non_fatal(),
            }
        }
        Ok(())
    }

    /// Sets this [`Screen`]'s active [`Tab`] to the previous tab.
    pub fn switch_tab_prev(
        &mut self,
        should_change_pane_focus: Option<Direction>,
        update_mode_infos: bool,
        client_id: ClientId,
    ) -> Result<()> {
        let err_context = || format!("failed to switch to previous tab for client {client_id}");

        let client_id = if self.get_active_tab(client_id).is_ok() {
            Some(client_id)
        } else {
            self.get_first_client_id()
        };

        if let Some(client_id) = client_id {
            match self.get_active_tab(client_id) {
                Ok(active_tab) => {
                    let active_tab_pos = active_tab.position;
                    let new_tab_pos = if active_tab_pos == 0 {
                        self.tabs.len() - 1
                    } else {
                        active_tab_pos - 1
                    };

                    return self.switch_active_tab(
                        new_tab_pos,
                        should_change_pane_focus,
                        update_mode_infos,
                        client_id,
                    );
                },
                Err(err) => Err::<(), _>(err).with_context(err_context).non_fatal(),
            }
        }
        Ok(())
    }

    pub fn go_to_tab(&mut self, tab_index: usize, client_id: ClientId) -> Result<()> {
        self.switch_active_tab(tab_index.saturating_sub(1), None, true, client_id)
    }

    pub fn go_to_tab_name(&mut self, name: String, client_id: ClientId) -> Result<bool> {
        self.switch_active_tab_name(name, client_id)
    }

    fn close_tab_by_id(&mut self, tab_id: usize) -> Result<()> {
        let err_context = || format!("failed to close tab at index {tab_id:?}");

        // fork addition: a pane closed with its tab can be reopened like any other
        let closing = self
            .tabs
            .get(&tab_id)
            .map(|tab| self.closing_pane_snapshots(&tab.get_all_pane_ids(), false))
            .unwrap_or_default();
        let mut tab_to_close = self.tabs.remove(&tab_id).with_context(err_context)?;
        self.attention.remove_tab(tab_id);
        let popups_of_closed_tab = tab_to_close.drain_popups();
        self.close_popups_of_closed_tab(popups_of_closed_tab);
        let mut pane_ids = tab_to_close.get_all_pane_ids();

        // here we extract the suppressed panes (these are background panes that don't care which
        // tab they are in, and in the future we should probably make them global to screen rather
        // than to each tab) and move them to another tab if there is one
        let suppressed_panes = tab_to_close.extract_suppressed_panes();
        for suppressed_pane_id in suppressed_panes.keys() {
            pane_ids.retain(|p| p != suppressed_pane_id);
        }
        // a suppressed pane moves to another tab rather than closing
        for (pane_id, closed) in closing {
            if pane_ids.contains(&pane_id) {
                self.closed_panes.remember(closed);
            }
        }

        let _ = self.bus.senders.send_to_plugin(PluginInstruction::Update(
            pane_ids
                .iter()
                .copied()
                .map(|p_id| (None, None, Event::PaneClosed(p_id.into())))
                .collect(),
        ));

        // Notify pane render subscribers of each closed pane
        for p_id in &pane_ids {
            self.notify_pane_closed_to_subscribers((*p_id).into());
        }

        // below we don't check the result of sending the CloseTab instruction to the pty thread
        // because this might be happening when the app is closing, at which point the pty thread
        // has already closed and this would result in an error
        self.bus
            .senders
            .send_to_pty(PtyInstruction::CloseTab(pane_ids))
            .with_context(err_context)?;
        if self.tabs.is_empty() {
            self.active_tab_ids.clear();
            self.end_event_subscriptions();
            self.bus
                .senders
                .send_to_server(ServerInstruction::Render(None))
                .with_context(err_context)
        } else {
            let client_mode_infos_in_closed_tab = tab_to_close.drain_connected_clients(None);
            let drained: Vec<ClientId> = client_mode_infos_in_closed_tab
                .iter()
                .map(|(client_id, _)| *client_id)
                .collect();
            self.clear_input_guards_on_drain(&drained);
            self.move_clients_from_closed_tab(client_mode_infos_in_closed_tab)
                .with_context(err_context)?;
            self.move_suppressed_panes_from_closed_tab(suppressed_panes)
                .with_context(err_context)?;
            let visible_tab_indices: HashSet<usize> =
                self.active_tab_ids.values().copied().collect();
            for t in self.tabs.values_mut() {
                if visible_tab_indices.contains(&t.id) {
                    t.set_force_render();
                    t.visible(true).with_context(err_context)?;
                }
                if t.position > tab_to_close.position {
                    t.position -= 1;
                }
            }
            for tab_id in visible_tab_indices {
                self.recompute_tab_size(tab_id).with_context(err_context)?;
            }
            self.log_and_report_session_state()
                .with_context(err_context)?;
            self.render(None).with_context(err_context)
        }
    }

    // Closes the client_id's focused tab
    pub fn close_tab(&mut self, client_id: ClientId) -> Result<()> {
        let err_context = || format!("failed to close tab for client {client_id:?}");

        let client_id = if self.get_active_tab(client_id).is_ok() {
            Some(client_id)
        } else {
            self.get_first_client_id()
        };

        match client_id {
            Some(client_id) => {
                let active_tab_index = *self
                    .active_tab_ids
                    .get(&client_id)
                    .with_context(err_context)?;
                self.close_tab_by_id(active_tab_index)
                    .with_context(err_context)
            },
            None => Ok(()),
        }
    }

    /// fork addition: the tab-mode close key. Only the client that pressed it counts: a client
    /// with no tab of its own has nothing to close, and never falls back to another client's tab.
    /// A tab that would lose nothing closes here and now, never through the queue, where a tab
    /// switch already waiting for this client would run first and make it close another tab.
    fn close_tab_or_confirm(
        &mut self,
        client_id: ClientId,
        mut completion_tx: Option<NotificationEnd>,
    ) -> Result<()> {
        let panes = self
            .get_active_tab(client_id)
            .ok()
            .map(close_tab_or_confirm::panes_at_stake);
        match panes.map(close_tab_or_confirm::decide) {
            None => {},
            Some(close_tab_or_confirm::Decision::CloseTabNow) => {
                // what the `CloseTab` instruction does, for this client's tab only
                let closed = self.tab_summary_for_client(client_id);
                let tab_index = *self
                    .active_tab_ids
                    .get(&client_id)
                    .context("a client with an active tab has its id")?;
                self.close_tab_by_id(tab_index)?;
                let connected_client_ids: Vec<ClientId> =
                    self.active_tab_ids.keys().copied().collect();
                for connected_client_id in connected_client_ids {
                    self.sync_scroll_mode_on_focus(connected_client_id)?;
                }
                self.render(None)?;
                if let (Some(closed), Some(c)) = (closed, completion_tx.as_mut()) {
                    c.set_stdout_message(format!("closed: {}", closed));
                }
            },
            Some(close_tab_or_confirm::Decision::Ask) => {
                self.bus
                    .senders
                    .send_to_screen(ScreenInstruction::LaunchOrFocusPlugin(
                        close_tab_or_confirm::prompt_plugin(),
                        true,  // floating
                        true,  // move_to_focused_tab
                        false, // in place
                        false, // close_replaced_pane
                        None,
                        false, // skip_cache
                        client_id,
                        completion_tx,
                        None,
                    ))?;
            },
        }
        Ok(())
    }

    pub fn set_client_size(&mut self, client_id: ClientId, size: Size) {
        self.client_sizes.insert(client_id, size);
        // fork addition: remember it for when this client goes. A zero size is not a terminal
        // anyone is looking at, and adopting one would put the session back where it started
        if size.rows > 0 && size.cols > 0 {
            self.size_with_no_client = size;
        }
    }

    /// Re-ask the session-wide questions and, when an answer changed, hand every bar the new set.
    ///
    /// Both are session-global and the config decides whether each is wanted at all: the FDA one is
    /// opt-in, because only the user knows whether they mean zellij to have that permission, and
    /// the stale-build one is on unless it is turned off.
    ///
    /// The answers ride `ModeInfo`, which is the only thing every bar already reads and which
    /// already reaches every tab's plugins. Nothing else about the mode has changed, so the
    /// broadcast is the same shape as `update_all_clients_nesting_mode_info` and costs the same.
    ///
    /// A live warning is re-sent on every tick, not only when it changes. The first tick fires as
    /// the server starts, before any tab exists and before a bar has loaded, so a warning that is
    /// already true then would otherwise reach nobody and - never changing - would never be sent
    /// again. Measured: a session started on a superseded build showed nothing for as long as it
    /// ran. Only the abnormal state repeats, the bars drop an update that matches what they hold,
    /// and the interval is 30 seconds.
    pub fn recheck_session_warnings(&mut self) {
        let warnings = crate::session_warnings::current_warnings();
        if warnings == self.session_warnings && warnings.is_empty() {
            return;
        }
        self.session_warnings = warnings.clone();
        self.default_mode_info.session_warnings = warnings.clone();
        let mut client_ids: Vec<ClientId> = self.mode_info.keys().copied().collect();
        for connected_client_id in self.connected_clients.borrow().keys() {
            if !client_ids.contains(connected_client_id) {
                client_ids.push(*connected_client_id);
            }
        }
        for client_id in client_ids {
            let mode_info = self
                .mode_info
                .entry(client_id)
                .or_insert_with(|| self.default_mode_info.clone());
            mode_info.session_warnings = warnings.clone();
            let mode_info = mode_info.clone();
            for tab in self.tabs.values_mut() {
                tab.change_mode_info(mode_info.clone(), client_id);
            }
        }
        for tab in self.tabs.values_mut() {
            let _ = tab.update_input_modes();
        }
    }

    pub fn set_client_tty(&mut self, client_id: ClientId, tty: Option<String>) {
        match tty {
            Some(tty) => self.client_ttys.insert(client_id, tty),
            None => self.client_ttys.remove(&client_id),
        };
    }

    fn size_for_client(&self, client_id: Option<ClientId>) -> Size {
        client_id
            .and_then(|client_id| self.client_sizes.get(&client_id).copied())
            .or_else(|| {
                self.get_first_client_id()
                    .and_then(|client_id| self.client_sizes.get(&client_id).copied())
            })
            .or_else(|| self.client_sizes.values().next().copied())
            // fork addition: nobody is attached, so fall back to the size the session last had
            // rather than to `Size::default()`, which is 0x0 and holds no panes
            .unwrap_or(self.size_with_no_client)
    }

    fn size_of_tab_of_client(&self, client_id: ClientId) -> Size {
        self.active_tab_ids
            .get(&client_id)
            .and_then(|tab_id| self.tabs.get(tab_id))
            .map(|tab| tab.size)
            .unwrap_or_else(|| self.size_for_client(Some(client_id)))
    }

    fn clients_are_larger_than_tab(&self, tab_id: usize, client_ids: &[ClientId]) -> bool {
        let Some(tab_size) = self.tabs.get(&tab_id).map(|tab| tab.size) else {
            return false;
        };
        client_ids.iter().any(|client_id| {
            self.client_sizes
                .get(client_id)
                .map(|client_size| {
                    client_size.rows > tab_size.rows || client_size.cols > tab_size.cols
                })
                .unwrap_or(false)
        })
    }

    pub fn recompute_tab_size(&mut self, tab_id: usize) -> Result<()> {
        let err_context = || format!("failed to recompute size for tab {tab_id}");

        let mut rows: Vec<usize> = Vec::new();
        let mut cols: Vec<usize> = Vec::new();
        let mut fit_disabled_clients: Vec<ClientId> = Vec::new();
        for (client_id, active_tab) in self.active_tab_ids.iter() {
            if *active_tab == tab_id {
                if self
                    .mobile_web_prefs
                    .get(client_id)
                    .map(|prefs| !prefs.fit)
                    .unwrap_or(false)
                {
                    fit_disabled_clients.push(*client_id);
                    continue;
                }
                if let Some(size) = self.client_sizes.get(client_id) {
                    rows.push(size.rows);
                    cols.push(size.cols);
                }
            }
        }
        for client_id in fit_disabled_clients {
            if let Some(reference) = self.reference_size_for_client(client_id) {
                rows.push(reference.rows);
                cols.push(reference.cols);
            }
        }
        if rows.is_empty() || cols.is_empty() {
            return Ok(());
        }
        rows.sort_unstable();
        cols.sort_unstable();
        let new_size = Size {
            rows: rows[0],
            cols: cols[0],
        };
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            if tab.size != new_size {
                tab.resize_whole_tab(new_size).with_context(err_context)?;
                tab.set_force_render();
            }
        }
        Ok(())
    }

    fn recompute_fit_disabled_tabs(&mut self) -> Result<()> {
        let fit_disabled_clients: Vec<ClientId> = self
            .mobile_web_prefs
            .iter()
            .filter(|(_client_id, prefs)| !prefs.fit)
            .map(|(client_id, _)| *client_id)
            .collect();
        let mut tab_ids: HashSet<usize> = HashSet::new();
        for client_id in fit_disabled_clients {
            if let Some(tab_id) = self.active_tab_ids.get(&client_id).copied() {
                tab_ids.insert(tab_id);
            }
        }
        for tab_id in tab_ids {
            self.recompute_tab_size(tab_id)?;
        }
        Ok(())
    }

    // Only clients viewing the same tab are relevant: fullscreen and tab sizing are per-tab, so a
    // client on another tab is neither disturbed by nor a useful size reference for this one.
    fn shares_tab_with(&self, client_id: ClientId, other_id: ClientId) -> bool {
        if other_id == client_id {
            return false;
        }
        match (
            self.active_tab_ids.get(&client_id),
            self.active_tab_ids.get(&other_id),
        ) {
            (Some(tab_id), Some(other_tab_id)) => tab_id == other_tab_id,
            _ => false,
        }
    }

    fn reference_size_for_client(&self, client_id: ClientId) -> Option<Size> {
        let connected = self.connected_clients.borrow();
        connected
            .keys()
            .filter(|other_id| self.shares_tab_with(client_id, **other_id))
            .filter_map(|other_id| self.client_sizes.get(other_id).copied())
            .max_by_key(|size| size.rows * size.cols)
    }

    fn has_reference_client(&self, client_id: ClientId) -> bool {
        let connected = self.connected_clients.borrow();
        connected
            .keys()
            .any(|other_id| self.shares_tab_with(client_id, *other_id))
    }

    fn tab_id_containing_pane(&self, pane_id: PaneId) -> Option<usize> {
        self.tabs
            .values()
            .find(|tab| tab.has_pane_with_pid(&pane_id))
            .map(|tab| tab.id)
    }

    fn ensure_pane_no_ui_fullscreen(&mut self, pane_id: PaneId) {
        let Some(tab_id) = self.tab_id_containing_pane(pane_id) else {
            return;
        };
        let Some(tab) = self.tabs.get_mut(&tab_id) else {
            return;
        };
        if tab.is_fullscreen_active() {
            if tab.fullscreen_pane_id() == Some(pane_id) {
                if tab.fullscreen_covers_ui() {
                    return;
                }
                tab.toggle_pane_no_ui_fullscreen(pane_id);
                return;
            }
            tab.unset_fullscreen();
        }
        tab.toggle_pane_no_ui_fullscreen(pane_id);
    }

    fn unset_pane_no_ui_fullscreen(&mut self, pane_id: PaneId) {
        let Some(tab_id) = self.tab_id_containing_pane(pane_id) else {
            return;
        };
        let Some(tab) = self.tabs.get_mut(&tab_id) else {
            return;
        };
        if tab.is_fullscreen_active() && tab.fullscreen_pane_id() == Some(pane_id) {
            tab.unset_fullscreen();
        }
    }

    fn active_pane_id_for_client(&mut self, client_id: ClientId) -> Option<PaneId> {
        self.get_active_tab(client_id)
            .ok()
            .and_then(|tab| tab.get_active_pane_id_or_first_selectable(client_id))
    }

    pub fn set_mobile_render_preferences(
        &mut self,
        client_id: ClientId,
        single_pane: bool,
        fit: bool,
    ) -> Result<()> {
        let reference_client_connected = self.has_reference_client(client_id);
        let fit = if !reference_client_connected {
            true
        } else {
            fit
        };

        let previous = self.mobile_web_prefs.get(&client_id).copied();
        let previous_fullscreen = previous.and_then(|p| p.fullscreened_pane);

        let mut fullscreened_pane = previous_fullscreen;
        if single_pane {
            let target = self.active_pane_id_for_client(client_id);
            if let Some(pane_id) = target {
                if previous_fullscreen != Some(pane_id) {
                    if let Some(previous_pane) = previous_fullscreen {
                        self.unset_pane_no_ui_fullscreen(previous_pane);
                    }
                }
                self.ensure_pane_no_ui_fullscreen(pane_id);
                fullscreened_pane = Some(pane_id);
            }
        } else if let Some(previous_pane) = previous_fullscreen {
            self.unset_pane_no_ui_fullscreen(previous_pane);
            fullscreened_pane = None;
        }

        self.mobile_web_prefs.insert(
            client_id,
            MobileWebPrefs {
                single_pane,
                fit,
                fullscreened_pane,
            },
        );

        if let Some(&tab_id) = self.active_tab_ids.get(&client_id) {
            self.recompute_tab_size(tab_id)?;
        }
        self.render(None)?;
        Ok(())
    }

    fn revert_fit_disabled_without_reference_client(&mut self) -> Result<()> {
        let reverted: Vec<ClientId> = self
            .mobile_web_prefs
            .iter()
            .filter(|(_client_id, prefs)| !prefs.fit)
            .map(|(client_id, _)| *client_id)
            .filter(|client_id| !self.has_reference_client(*client_id))
            .collect();
        if reverted.is_empty() {
            return Ok(());
        }
        let mut tabs_to_recompute: HashSet<usize> = HashSet::new();
        for client_id in reverted {
            if let Some(prefs) = self.mobile_web_prefs.get_mut(&client_id) {
                prefs.fit = true;
            }
            if let Some(&tab_id) = self.active_tab_ids.get(&client_id) {
                tabs_to_recompute.insert(tab_id);
            }
        }
        for tab_id in tabs_to_recompute {
            self.recompute_tab_size(tab_id)?;
        }
        Ok(())
    }

    fn reconcile_all_single_pane_focus(&mut self) {
        let single_pane_clients: Vec<ClientId> = self
            .mobile_web_prefs
            .iter()
            .filter(|(_client_id, prefs)| prefs.single_pane)
            .map(|(client_id, _)| *client_id)
            .collect();
        for client_id in single_pane_clients {
            self.reconcile_single_pane_focus(client_id);
        }
    }

    fn reconcile_single_pane_focus(&mut self, client_id: ClientId) {
        let is_single_pane = self
            .mobile_web_prefs
            .get(&client_id)
            .map(|prefs| prefs.single_pane)
            .unwrap_or(false);
        if !is_single_pane {
            return;
        }
        let Some(target) = self.active_pane_id_for_client(client_id) else {
            return;
        };
        let previous = self
            .mobile_web_prefs
            .get(&client_id)
            .and_then(|prefs| prefs.fullscreened_pane);

        // Tab-global fullscreen is the source of truth. When the tracked pane is still the focused
        // one but the tab is no longer fullscreen on it, another actor deliberately left
        // fullscreen, so single-pane yields rather than fighting for it. A changed focus target
        // (own tap, own new pane, closed pane) is instead re-asserted against the new pane.
        let target_tab_fullscreen_ok = self
            .tab_id_containing_pane(target)
            .and_then(|tab_id| self.tabs.get(&tab_id))
            .map(|tab| {
                tab.is_fullscreen_active()
                    && tab.fullscreen_pane_id() == Some(target)
                    && tab.fullscreen_covers_ui()
            })
            .unwrap_or(false);

        if previous == Some(target) {
            if target_tab_fullscreen_ok {
                return;
            }
            self.demote_single_pane(client_id);
            return;
        }
        if let Some(previous_pane) = previous {
            if previous_pane != target {
                self.unset_pane_no_ui_fullscreen(previous_pane);
            }
        }
        self.ensure_pane_no_ui_fullscreen(target);
        if let Some(prefs) = self.mobile_web_prefs.get_mut(&client_id) {
            prefs.fullscreened_pane = Some(target);
        }
    }

    // Leaves the tab as the other client left it and drops the client's single-pane preference.
    // Fit is disabled alongside it when the tab is shared, otherwise the tab would immediately be
    // shrunk to this client's size by the min-size rule - trading one intrusion for another.
    fn demote_single_pane(&mut self, client_id: ClientId) {
        let disable_fit = self.has_reference_client(client_id);
        let mut fit_changed = false;
        if let Some(prefs) = self.mobile_web_prefs.get_mut(&client_id) {
            prefs.single_pane = false;
            prefs.fullscreened_pane = None;
            if disable_fit && prefs.fit {
                prefs.fit = false;
                fit_changed = true;
            }
        }
        if fit_changed {
            if let Some(&tab_id) = self.active_tab_ids.get(&client_id) {
                if let Err(e) = self.recompute_tab_size(tab_id) {
                    log::error!("Failed to recompute tab size after single-pane demotion: {e:?}");
                }
            }
        }
    }

    pub fn update_pixel_dimensions(
        &mut self,
        client_id: ClientId,
        pixel_dimensions: PixelDimensions,
    ) -> bool {
        let previous_character_cell_size = *self.character_cell_size.borrow();
        self.pixel_dimensions.merge(pixel_dimensions);
        if let Some(character_cell_size) = self.pixel_dimensions.character_cell_size {
            *self.character_cell_size.borrow_mut() = Some(character_cell_size);
        } else if let Some(text_area_size) = self.pixel_dimensions.text_area_size {
            let Some(client_size) = self.client_sizes.get(&client_id).copied() else {
                return false;
            };
            if client_size.rows == 0 || client_size.cols == 0 {
                return false;
            }
            let character_cell_size = SizeInPixels {
                height: text_area_size.height / client_size.rows,
                width: text_area_size.width / client_size.cols,
            };
            *self.character_cell_size.borrow_mut() = Some(character_cell_size);
        }
        *self.character_cell_size.borrow() != previous_character_cell_size
    }

    pub fn resize_pty_all_panes(&mut self) -> Result<()> {
        for tab in self.tabs.values_mut() {
            tab.resize_pty_all_panes()
                .context("failed to re-apply pty sizes")?;
        }
        Ok(())
    }

    pub fn update_grapheme_clusters(&mut self, grapheme_clusters: bool) {
        self.grapheme_clusters = grapheme_clusters;
        for tab in self.tabs.values_mut() {
            tab.update_grapheme_clusters(grapheme_clusters);
        }
    }

    pub fn update_kitty_graphics_support(
        &mut self,
        client_id: ClientId,
        supported: bool,
        local_media: bool,
    ) {
        let supported = supported && self.support_kitty_graphics_protocol;
        self.kitty_host_capabilities
            .borrow_mut()
            .entry(client_id)
            .or_default()
            .graphics = supported;
        self.kitty_local_media
            .borrow_mut()
            .insert(client_id, supported && local_media);
        self.push_kitty_host_support_to_tabs();
    }

    pub fn update_kitty_zlib_support(&mut self, client_id: ClientId, supported: bool) {
        if let Some(capability) = self
            .kitty_host_capabilities
            .borrow_mut()
            .get_mut(&client_id)
        {
            capability.zlib = supported;
        }
    }

    fn release_kitty_host_state(&mut self, client_id: ClientId) {
        if let Some(mut state) = self.client_kitty_host_state.borrow_mut().remove(&client_id) {
            state.release_media();
        }
    }

    fn kitty_host_support_aggregate(&self) -> Option<KittyHostSupport> {
        if !self.support_kitty_graphics_protocol {
            return Some(KittyHostSupport::ProtocolDisabled);
        }
        let capabilities = self.kitty_host_capabilities.borrow();
        if capabilities.is_empty() {
            None
        } else {
            Some(KittyHostSupport::from_host_capability(
                capabilities.values().any(|capability| capability.graphics),
            ))
        }
    }

    fn push_kitty_host_support_to_tabs(&mut self) {
        if let Some(aggregate) = self.kitty_host_support_aggregate() {
            for tab in self.tabs.values_mut() {
                tab.update_kitty_host_support(aggregate);
            }
        }
    }

    pub fn queue_vte_instruction_for_clients(
        &mut self,
        client_ids: Vec<ClientId>,
        vte_instruction: String,
    ) {
        for client_id in client_ids {
            self.pending_client_vte_instructions
                .entry(client_id)
                .or_default()
                .push(vte_instruction.clone());
        }
    }
    pub fn set_row_shift_support(&mut self, client_id: ClientId, row_shifts: bool) {
        if let Some(state) = self
            .structured_render_clients
            .borrow_mut()
            .get_mut(&client_id)
        {
            state.row_shifts = row_shifts;
        }
    }

    fn row_shifts_possible(&self) -> bool {
        if !self.watcher_clients.is_empty() {
            return false;
        }
        let connected = self.connected_clients.borrow();
        let mut clients = connected.keys();
        let (Some(client_id), None) = (clients.next(), clients.next()) else {
            return false;
        };
        self.structured_render_clients
            .borrow()
            .get(client_id)
            .map(|state| state.enabled && state.row_shifts && state.in_flight.is_none())
            .unwrap_or(false)
    }

    pub fn update_structured_render_support(&mut self, client_id: ClientId, supported: bool) {
        if !supported {
            self.release_structured_render_state(client_id);
            return;
        }
        let size = self
            .structured_client_viewport(client_id)
            .unwrap_or_default();
        {
            let mut clients = self.structured_render_clients.borrow_mut();
            let state = clients.entry(client_id).or_default();
            state.enabled = true;
            state.reset_viewport(size);
        }
        if let Some(watcher_state) = self.watcher_clients.get_mut(&client_id) {
            watcher_state.set_force_render();
        }
        for tab in self.tabs.values_mut() {
            tab.set_force_render();
        }
    }

    fn structured_client_viewport(&self, client_id: ClientId) -> Option<Size> {
        self.watcher_clients
            .get(&client_id)
            .map(|watcher_state| watcher_state.size())
            .or_else(|| self.client_sizes.get(&client_id).copied())
    }

    fn sync_structured_client_viewports(&mut self) {
        let clients = self.structured_render_clients.clone();
        let mut clients = clients.borrow_mut();
        for (client_id, state) in clients.iter_mut() {
            if let Some(size) = self.structured_client_viewport(*client_id) {
                if state.size != size {
                    state.reset_viewport(size);
                }
            }
        }
    }

    fn release_structured_delivery_for_tab(&mut self, tab_id: usize) {
        if self.structured_render_clients.borrow().is_empty() {
            return;
        }
        let followed_shows_tab = self
            .followed_client_id
            .and_then(|followed| self.active_tab_ids.get(&followed))
            .map(|active| *active == tab_id)
            .unwrap_or(false);
        let mut released_watchers = vec![];
        {
            let clients = self.structured_render_clients.clone();
            let mut clients = clients.borrow_mut();
            for (client_id, state) in clients.iter_mut() {
                let is_watcher = self.watcher_clients.contains_key(client_id);
                let shows_tab = if is_watcher {
                    followed_shows_tab
                } else {
                    self.active_tab_ids.get(client_id) == Some(&tab_id)
                };
                if !shows_tab {
                    continue;
                }
                let size = state.size;
                state.reset_viewport(size);
                if is_watcher {
                    released_watchers.push(*client_id);
                }
            }
        }
        if let Some(tab) = self.get_tab_by_id_mut(tab_id) {
            tab.set_force_render();
        }
        for client_id in released_watchers {
            if let Some(watcher_state) = self.watcher_clients.get_mut(&client_id) {
                watcher_state.set_force_render();
            }
        }
    }

    fn pace_structured_payloads_shifted(&mut self, client_id: ClientId) {
        if let Some(state) = self
            .structured_render_clients
            .borrow_mut()
            .get_mut(&client_id)
        {
            let size = state.size;
            state.reset_viewport(size);
        }
    }

    fn pace_structured_payloads(
        &mut self,
        payloads: &mut HashMap<ClientId, RenderPayload>,
    ) -> Result<()> {
        let err_context = "failed to pace a structured render frame";
        let structured: Vec<ClientId> = payloads
            .iter()
            .filter(|(_, payload)| matches!(payload, RenderPayload::Frame(_)))
            .map(|(client_id, _)| *client_id)
            .collect();
        let mut abandoned = vec![];
        let mut shifted = vec![];
        {
            let clients = self.structured_render_clients.clone();
            let mut clients = clients.borrow_mut();
            for client_id in structured {
                let Some(state) = clients.get_mut(&client_id) else {
                    continue;
                };
                let Some(RenderPayload::Frame(frame)) = payloads.get(&client_id) else {
                    continue;
                };
                if state.in_flight.is_none() {
                    let seq = structured_render::decode(frame)
                        .map_err(|e| anyhow!("{}: {}", err_context, e))?
                        .header()
                        .seq;
                    state.arm(seq);
                    continue;
                }
                if state.delivery_deadline_expired() {
                    let sideband = structured_render::decode(frame)
                        .map(|view| view.sideband().to_vec())
                        .unwrap_or_default();
                    let size = state.size;
                    state.reset_viewport(size);
                    state.overlay.keep_sideband(&sideband);
                    payloads.remove(&client_id);
                    abandoned.push(client_id);
                    continue;
                }
                let view = structured_render::decode(frame)
                    .map_err(|e| anyhow!("{}: {}", err_context, e))?;
                if !view.shifts().is_empty() {
                    state.overlay.keep_sideband(view.sideband());
                    payloads.remove(&client_id);
                    abandoned.push(client_id);
                    shifted.push(client_id);
                    continue;
                }
                state.overlay.merge_frame(&view);
                payloads.remove(&client_id);
            }
        }
        if abandoned.is_empty() {
            return Ok(());
        }
        for client_id in shifted {
            self.pace_structured_payloads_shifted(client_id);
            abandoned.retain(|abandoned_id| *abandoned_id != client_id);
            if let Some(watcher_state) = self.watcher_clients.get_mut(&client_id) {
                watcher_state.set_force_render();
            }
        }
        for client_id in abandoned {
            log::warn!(
                "client {} did not acknowledge a render frame within {:?}, repainting it in full",
                client_id,
                STRUCTURED_RENDER_DEADLINE
            );
            if let Some(watcher_state) = self.watcher_clients.get_mut(&client_id) {
                watcher_state.set_force_render();
            }
        }
        for tab in self.tabs.values_mut() {
            tab.set_force_render();
        }
        self.render(None)
    }

    fn handle_render_frame_ack(&mut self, client_id: ClientId, seq: u64) -> Result<()> {
        let clients = self.structured_render_clients.clone();
        let mut clients = clients.borrow_mut();
        let Some(state) = clients.get_mut(&client_id) else {
            return Ok(());
        };
        if state.in_flight != Some(seq) {
            return Ok(());
        }
        state.disarm();
        if state.overlay.is_dirty() {
            let next_seq = state.allocate_seq();
            let frame = state.overlay.drain(next_seq);
            state.arm(next_seq);
            drop(clients);
            let mut payloads = HashMap::new();
            payloads.insert(client_id, RenderPayload::Frame(frame));
            self.bus
                .senders
                .send_to_server(ServerInstruction::Render(Some(payloads)))
                .context("failed to emit a paced render frame")?;
        } else {
            drop(clients);
        }
        if std::mem::take(&mut self.render_waits_for_ack) {
            self.render_to_clients()?;
        }
        Ok(())
    }

    fn every_client_awaits_a_frame_ack(&self) -> bool {
        if !self.watcher_clients.is_empty() {
            return false;
        }
        let connected = self.connected_clients.borrow();
        if connected.is_empty() {
            return false;
        }
        let structured = self.structured_render_clients.borrow();
        connected.keys().all(|client_id| {
            structured
                .get(client_id)
                .map(|state| {
                    state.enabled && state.in_flight.is_some() && !state.delivery_deadline_expired()
                })
                .unwrap_or(false)
        })
    }

    fn release_structured_render_state(&mut self, client_id: ClientId) {
        self.structured_render_clients
            .borrow_mut()
            .remove(&client_id);
        self.clipboard_paste_clients.remove(&client_id);
    }

    pub fn update_clipboard_paste_support(
        &mut self,
        client_id: ClientId,
        supported: bool,
        shortcut: Option<String>,
    ) {
        if supported {
            self.clipboard_paste_clients.insert(client_id, shortcut);
        } else {
            self.clipboard_paste_clients.remove(&client_id);
        }
    }

    pub fn client_can_paste_from_clipboard(&self, client_id: ClientId) -> bool {
        self.clipboard_paste_clients.contains_key(&client_id)
    }

    pub fn client_paste_shortcut(&self, client_id: ClientId) -> Option<String> {
        self.clipboard_paste_clients
            .get(&client_id)
            .cloned()
            .flatten()
    }

    fn paste_from_clipboard(&self, client_id: ClientId, pane_id: zellij_utils::data::PaneId) {
        if !self.client_can_paste_from_clipboard(client_id) {
            return;
        }
        if let Some(os_input) = &self.bus.os_input {
            let _ = os_input.send_to_client(
                client_id,
                ServerToClientMsg::PasteFromClipboard {
                    pane_id: Some(pane_id),
                },
            );
        }
    }

    pub fn update_sixel_support(&mut self, client_id: ClientId, supported: bool) {
        self.sixel_host_capabilities
            .borrow_mut()
            .insert(client_id, supported);
        self.push_sixel_host_support_to_tabs();
    }

    fn sixel_host_support_aggregate(&self) -> Option<bool> {
        let capabilities = self.sixel_host_capabilities.borrow();
        if capabilities.is_empty() {
            None
        } else {
            Some(capabilities.values().any(|supported| *supported))
        }
    }

    fn push_sixel_host_support_to_tabs(&mut self) {
        if let Some(aggregate) = self.sixel_host_support_aggregate() {
            for tab in self.tabs.values_mut() {
                tab.update_sixel_host_support(aggregate);
            }
        }
    }

    pub fn update_terminal_background_color(&mut self, background_color_instruction: String) {
        if let Some(AnsiCode::RgbCode((r, g, b))) =
            xparse_color(background_color_instruction.as_bytes())
        {
            let bg_palette_color = PaletteColor::Rgb((r, g, b));
            self.terminal_emulator_colors.borrow_mut().bg = bg_palette_color;
        }
    }

    pub fn update_terminal_foreground_color(&mut self, foreground_color_instruction: String) {
        if let Some(AnsiCode::RgbCode((r, g, b))) =
            xparse_color(foreground_color_instruction.as_bytes())
        {
            let fg_palette_color = PaletteColor::Rgb((r, g, b));
            self.terminal_emulator_colors.borrow_mut().fg = fg_palette_color;
        }
    }

    pub fn update_terminal_color_registers(&mut self, color_registers: Vec<(usize, String)>) {
        let mut terminal_emulator_color_codes = self.terminal_emulator_color_codes.borrow_mut();
        for (color_register, color_sequence) in color_registers {
            terminal_emulator_color_codes.insert(color_register, color_sequence);
        }
    }

    /// Enqueue a whitelisted host-terminal query from pane `pane_id`.
    /// Queries are serialized globally: at most one is in flight to the
    /// client at a time; the rest wait in `forward_queue`. Returns the
    /// allocated token so callers (tests) can observe it if useful.
    pub fn forward_host_query(
        &mut self,
        pane_id: PaneId,
        query: crate::host_query::HostQuery,
    ) -> u32 {
        // ColorPaletteMode is answered locally — Zellij already knows
        // the host's mode from its own startup query and from
        // unsolicited DSR 997 updates. Skip the entire forwarding
        // machinery (no token, no in-flight slot, no host round-trip)
        // and write the reply straight to the originating pane's pty.
        if let crate::host_query::HostQuery::ColorPaletteMode = query {
            self.answer_color_palette_mode_query_locally(pane_id);
            return STARTUP_SENTINEL_TOKEN; // sentinel: no real forward happened
        }
        if let crate::host_query::HostQuery::ClipboardContent { .. } = query {
            if !self.paste_buffer_read_enabled {
                let _ = self.resume_pane_after_forward(pane_id, Vec::new());
                return STARTUP_SENTINEL_TOKEN;
            }
            return self.enqueue_clipboard_forward(pane_id, query);
        }
        let token = self.next_forward_token;
        // Skip over the reserved sentinel (0) on wrap; allocate a fresh
        // u32 for every forward.
        self.next_forward_token = self.next_forward_token.wrapping_add(1);
        if self.next_forward_token == STARTUP_SENTINEL_TOKEN {
            self.next_forward_token = 1;
        }
        if self.forward_in_flight_token.is_some() {
            self.forward_queue.push_back(PendingForward {
                token,
                pane_id,
                query,
            });
        } else {
            self.dispatch_forward(token, pane_id, query);
        }
        token
    }

    fn enqueue_clipboard_forward(
        &mut self,
        pane_id: PaneId,
        query: crate::host_query::HostQuery,
    ) -> u32 {
        let token = self.next_forward_token;
        self.next_forward_token = self.next_forward_token.wrapping_add(1);
        if self.next_forward_token == STARTUP_SENTINEL_TOKEN {
            self.next_forward_token = 1;
        }
        if self.clipboard_forward_in_flight_token.is_some() {
            self.clipboard_forward_queue.push_back(PendingForward {
                token,
                pane_id,
                query,
            });
        } else {
            self.dispatch_clipboard_forward(token, pane_id, query);
        }
        token
    }

    fn dispatch_clipboard_forward(
        &mut self,
        token: u32,
        pane_id: PaneId,
        query: crate::host_query::HostQuery,
    ) {
        let query_bytes = query.to_query_bytes();
        self.pending_clipboard_forwards
            .insert(token, PendingForwardEntry { pane_id, query });
        self.clipboard_forward_in_flight_token = Some(token);
        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::ForwardQueryToHost(
                token,
                query_bytes,
                true,
            ));
        let senders = self.bus.senders.clone();
        crate::global_async_runtime::get_tokio_runtime().spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(
                SERVER_CLIPBOARD_FORWARD_TIMEOUT_MS,
            ))
            .await;
            let _ = senders.send_to_screen(ScreenInstruction::ForwardedReplyFromHost {
                token,
                reply_bytes: Vec::new(),
            });
        });
    }

    fn handle_clipboard_reply(&mut self, token: u32, reply_bytes: Vec<u8>) -> Result<()> {
        if let Some(PendingForwardEntry { pane_id, query }) =
            self.pending_clipboard_forwards.remove(&token)
        {
            let payload = if reply_bytes.is_empty() {
                query.empty_reply_bytes()
            } else {
                reply_bytes
            };
            self.resume_pane_after_forward(pane_id, payload)?;
        }
        self.clipboard_forward_in_flight_token = None;
        while let Some(next) = self.clipboard_forward_queue.pop_front() {
            if !self.pane_exists(&next.pane_id) {
                continue;
            }
            self.dispatch_clipboard_forward(next.token, next.pane_id, next.query);
            break;
        }
        Ok(())
    }

    fn answer_color_palette_mode_query_locally(&mut self, pane_id: PaneId) {
        if matches!(pane_id, PaneId::Plugin(_)) {
            return;
        }
        let code: u8 = match self.effective_host_terminal_theme_mode() {
            HostTerminalThemeMode::Dark => 1,
            HostTerminalThemeMode::Light => 2,
        };
        let reply = format!("\u{1b}[?997;{}n", code).into_bytes();
        // Route via Tab so the reply lands on the pane in the correct
        // stream position and any PTY input the app emitted while
        // waiting is replayed.
        let _ = self.resume_pane_after_forward(pane_id, reply);
    }

    fn effective_host_terminal_theme_mode(&self) -> HostTerminalThemeMode {
        self.host_terminal_theme_mode.unwrap_or_else(|| {
            match detect_theme_hue(self.style.colors.text_unselected.background) {
                ThemeHue::Dark => HostTerminalThemeMode::Dark,
                ThemeHue::Light => HostTerminalThemeMode::Light,
            }
        })
    }

    /// Dispatch a forward to the client and mark the slot as in-flight.
    /// Spawns a one-shot timeout task on the global tokio runtime that
    /// synthesizes an empty reply for `token` after
    /// `SERVER_FORWARD_TIMEOUT_MS`. The handler's token-equality guard
    /// makes the timeout a no-op if a real reply arrived first, so no
    /// explicit cancellation is needed.
    fn dispatch_forward(
        &mut self,
        token: u32,
        pane_id: PaneId,
        query: crate::host_query::HostQuery,
    ) {
        let query_bytes = query.to_query_bytes();
        self.pending_forwarded_queries
            .insert(token, PendingForwardEntry { pane_id, query });
        self.forward_in_flight_token = Some(token);
        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::ForwardQueryToHost(
                token,
                query_bytes,
                false,
            ));
        let senders = self.bus.senders.clone();
        crate::global_async_runtime::get_tokio_runtime().spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(SERVER_FORWARD_TIMEOUT_MS)).await;
            let _ = senders.send_to_screen(ScreenInstruction::ForwardedReplyFromHost {
                token,
                reply_bytes: Vec::new(),
            });
        });
    }

    /// Handle a host-reply observed by the client for token `token`.
    /// Writes the bytes to the originating pane's pty (if still present)
    /// and releases the in-flight slot so the next queued forward can
    /// dispatch.
    ///
    /// An empty `reply_bytes` is treated as "nobody answered" — either
    /// because no client was attached to forward the query, or the
    /// chosen client's host timed out. In that case we try to answer
    /// from Zellij's cached view of the host (pixel dims, bg/fg,
    /// palette) so the pane still gets a well-formed reply instead of
    /// zero bytes. If the cache has nothing relevant either, the pane
    /// receives an empty write and the app decides what to do.
    pub fn handle_forwarded_reply_from_host(
        &mut self,
        token: u32,
        reply_bytes: Vec<u8>,
    ) -> Result<()> {
        if self.clipboard_forward_in_flight_token == Some(token) {
            return self.handle_clipboard_reply(token, reply_bytes);
        }
        if self.pending_clipboard_forwards.contains_key(&token) {
            log::debug!(
                "Dropping stale clipboard reply (token={}, len={} bytes)",
                token,
                reply_bytes.len(),
            );
            return Ok(());
        }
        // Stale-reply guard. Both the real `ForwardedReplyFromHost`
        // path and the server-side timeout path land here. If a real
        // reply landed first (releasing the slot AND dispatching the
        // next queued forward), the late timeout's empty reply for the
        // already-cleared token must be a no-op — releasing the slot
        // again would clobber the new in-flight forward. The same
        // logic also rejects duplicate replies and replies for tokens
        // belonging to a previously-closed pane.
        if self.forward_in_flight_token != Some(token) {
            log::debug!(
                "Dropping stale forwarded reply (token={}, in-flight={:?}, len={} bytes)",
                token,
                self.forward_in_flight_token,
                reply_bytes.len(),
            );
            return Ok(());
        }
        if let Some(entry) = self.pending_forwarded_queries.remove(&token) {
            let PendingForwardEntry { pane_id, query } = entry;
            match pane_id {
                PaneId::Terminal(_) => {
                    let payload = if reply_bytes.is_empty() {
                        self.synthesize_cached_reply(&query)
                    } else {
                        reply_bytes
                    };
                    // Route via Tab so the reply lands on the pane in
                    // the correct stream position and any PTY input
                    // the app emitted while waiting is replayed.
                    self.resume_pane_after_forward(pane_id, payload)?;
                },
                PaneId::Plugin(_) => {
                    // Plugin panes do not issue whitelisted host queries;
                    // if we reach here the mapping was populated
                    // erroneously. Drop the reply.
                    log::warn!(
                        "Discarding host reply for plugin pane (token={}); plugins do not forward CSI/OSC queries",
                        token
                    );
                },
            }
        }
        // Release the slot and dispatch the next queued forward, if any.
        self.forward_in_flight_token = None;
        if let Some(next) = self.forward_queue.pop_front() {
            self.dispatch_forward(next.token, next.pane_id, next.query);
        }
        Ok(())
    }

    /// Deliver a forwarded reply (or cache-fallback synthesis, or a
    /// locally-answered query payload) to the originating pane via
    /// the owning Tab. The Tab handler writes the bytes to PTY and
    /// then re-feeds any PTY input that was buffered while the pane
    /// was forward-paused, preserving query/reply ordering.
    pub fn resume_pane_after_forward(
        &mut self,
        pane_id: PaneId,
        reply_bytes: Vec<u8>,
    ) -> Result<()> {
        let terminal_id = match pane_id {
            PaneId::Terminal(id) => id,
            PaneId::Plugin(_) => {
                // Plugin panes do not forward queries — dropping is
                // the correct behaviour matching the existing
                // forwarding path's plugin-pane guard.
                return Ok(());
            },
        };
        let mut found = false;
        for tab in self.tabs.values_mut() {
            if tab.has_pane_with_pid(&pane_id) {
                tab.resume_pane_after_forward(terminal_id, reply_bytes.clone())
                    .non_fatal();
                found = true;
                break;
            }
        }
        if !found {
            // No tab owns the pane — the pane was closed between the
            // forward dispatch and the reply arrival. The terminal id
            // is probably defunct; the write goes to the PTY writer
            // anyway because an empty payload is the canonical "host
            // declined" reply some apps rely on, and a non-empty
            // payload may still be deliverable until the pty drains.
            let _ = self
                .bus
                .senders
                .send_to_pty_writer(PtyWriteInstruction::Write(reply_bytes, terminal_id, None));
            log::debug!(
                "ResumePaneAfterForward: pane {:?} not in any tab, fell back to direct PTY write",
                pane_id
            );
        }
        Ok(())
    }

    pub fn handle_nested_session_message_from_pane(
        &mut self,
        pane_id: PaneId,
        message: NestedSessionMessage,
    ) {
        match message {
            NestedSessionMessage::Announce {
                session_name,
                capabilities,
            } => {
                self.handle_nested_guest_announce(pane_id, session_name, capabilities);
            },
            NestedSessionMessage::Pong => {
                self.nested_guest_tracker.on_pong(pane_id, Instant::now());
                log::debug!("nested session guest in pane {:?} ponged", pane_id);
            },
            NestedSessionMessage::Bye => {
                log::info!(
                    "nested session guest in pane {:?} sent bye, clearing guest flag",
                    pane_id
                );
                self.clear_nested_guest(pane_id);
            },
            NestedSessionMessage::FocusHost { direction } => {
                let clients_focused_on_pane = self.clients_with_pane_focused(pane_id);
                match direction {
                    None => {
                        self.unset_nested_fullscreen_if_active(pane_id);
                        for client_id in clients_focused_on_pane {
                            self.nested_guest_choices
                                .insert((client_id, pane_id), NestedGuestChoice::Dismissed);
                            self.sync_guest_choice_indicator(client_id, pane_id);
                            self.set_client_dimmed(client_id, false, None);
                            let _ = self.bus.senders.send_to_server(
                                ServerInstruction::KeyPassthroughChanged(
                                    client_id, pane_id, pane_id, false, None, true,
                                ),
                            );
                        }
                        self.report_upward();
                        let _ = self.render(None);
                    },
                    Some(direction) => {
                        for client_id in clients_focused_on_pane {
                            let new_pane_id = self
                                .tabs
                                .values_mut()
                                .find(|tab| tab.has_pane_with_pid(&pane_id))
                                .and_then(|tab| {
                                    tab.focus_pane_adjacent_to(pane_id, direction, client_id)
                                });
                            match new_pane_id {
                                Some(new_pane_id) => {
                                    self.report_key_passthrough_state_with_direction(
                                        client_id,
                                        pane_id,
                                        new_pane_id,
                                        Some(direction),
                                    );
                                    let _ = self.render(None);
                                    let _ = self.log_and_report_session_state();
                                },
                                None => {
                                    self.bubble_focus_to_host(client_id, direction);
                                },
                            }
                        }
                    },
                }
            },
            NestedSessionMessage::ShortcutUpdate { ascend_keys, .. } => {
                if !self.nested_guest_tracker.is_tracked(pane_id) {
                    log::debug!(
                        "ignoring nested shortcut update from non-live guest pane {:?}",
                        pane_id
                    );
                    return;
                }
                self.guest_ascend_keys.insert(pane_id, ascend_keys);
                self.refresh_nested_ascend_keys_for_pane(pane_id);
            },
            NestedSessionMessage::GuestModeUpdate {
                mode,
                base_mode,
                session_path,
                keybinds_generation,
            } => {
                if !self.nested_guest_tracker.is_tracked(pane_id) {
                    log::debug!(
                        "ignoring nested mode update from non-live guest pane {:?}",
                        pane_id
                    );
                    return;
                }
                let report = GuestModeReport {
                    mode,
                    base_mode,
                    session_path,
                    keybinds_generation,
                };
                self.guest_last_mode.insert(pane_id, report.clone());
                let _ = self
                    .bus
                    .senders
                    .send_to_plugin(PluginInstruction::Update(vec![(
                        None,
                        None,
                        Event::NestedSessionModeUpdate {
                            pane_id: pane_id.into(),
                            session_path: report.session_path,
                            mode: report.mode,
                            base_mode: report.base_mode,
                            keybinds_generation: report.keybinds_generation,
                        },
                    )]));
                self.report_upward();
            },
            NestedSessionMessage::GuestKeybindsReply { request_id, result } => {
                let belongs_to_pane = self
                    .pending_keybinds_requests
                    .get(&request_id)
                    .map(|pending| pending.pane_id == pane_id)
                    .unwrap_or(false);
                if !belongs_to_pane {
                    log::debug!(
                        "dropping nested keybinding reply {} from pane {:?} with no matching request",
                        request_id,
                        pane_id
                    );
                    return;
                }
                if let Some(pending) = self.pending_keybinds_requests.remove(&request_id) {
                    self.deliver_keybinds_reply(pending, result);
                }
            },
            NestedSessionMessage::ToggleHostFullscreen { fullscreen } => {
                if !self.nested_guest_tracker.is_tracked(pane_id) {
                    log::debug!(
                        "ignoring nested fullscreen request from non-live guest pane {:?}",
                        pane_id
                    );
                    return;
                }
                self.apply_nested_guest_fullscreen(pane_id, fullscreen);
                if let Some(client_id) = self.nested_via_client_id {
                    let payload = nested_session::encode_payload(
                        &NestedSessionMessage::ToggleHostFullscreen { fullscreen },
                    );
                    let _ = self.bus.senders.send_to_server(
                        ServerInstruction::EmitNestedSessionFrameToClient(client_id, payload),
                    );
                }
                let _ = self.render(None);
                let _ = self.log_and_report_session_state();
            },
            other => {
                log::debug!(
                    "dropping unsupported nested session message from pane {:?}: {:?}",
                    pane_id,
                    other
                );
            },
        }
    }

    pub fn get_nested_session_keybinds(&mut self, pane_id: PaneId, reply_to: KeybindsReplyTo) {
        let now = Instant::now();
        self.pending_keybinds_requests
            .retain(|_, pending| pending.deadline > now);
        let terminal_id = match pane_id {
            PaneId::Terminal(terminal_id) => terminal_id,
            PaneId::Plugin(_) => {
                return self.answer_keybinds_request(
                    reply_to,
                    pane_id,
                    Err(NestedSessionKeybindsError::NotANestedSession),
                );
            },
        };
        if self.nested_guest_tracker.is_dormant(pane_id) {
            return self.answer_keybinds_request(
                reply_to,
                pane_id,
                Err(NestedSessionKeybindsError::GuestUnresponsive),
            );
        }
        if !self.nested_guest_tracker.is_tracked(pane_id) {
            return self.answer_keybinds_request(
                reply_to,
                pane_id,
                Err(NestedSessionKeybindsError::NotANestedSession),
            );
        }
        let guest_supports_hint_reporting = self
            .guest_capabilities
            .get(&pane_id)
            .map(|capabilities| capabilities.contains(&NestedSessionCapability::HintReporting))
            .unwrap_or(false);
        if !guest_supports_hint_reporting {
            return self.answer_keybinds_request(
                reply_to,
                pane_id,
                Err(NestedSessionKeybindsError::NotSupported),
            );
        }
        self.next_keybinds_request_id = self.next_keybinds_request_id.wrapping_add(1);
        let request_id = self.next_keybinds_request_id;
        self.pending_keybinds_requests.insert(
            request_id,
            PendingKeybindsRequest {
                pane_id,
                reply_to,
                deadline: now + nested_session::KEYBINDS_REQUEST_TIMEOUT,
            },
        );
        let _ = self
            .bus
            .senders
            .send_to_pty_writer(PtyWriteInstruction::Write(
                nested_session::encode_frame(&NestedSessionMessage::RequestGuestKeybinds {
                    request_id,
                }),
                terminal_id,
                None,
            ));
    }

    fn answer_keybinds_request(
        &mut self,
        reply_to: KeybindsReplyTo,
        pane_id: PaneId,
        result: NestedSessionKeybindsResponse,
    ) {
        self.deliver_keybinds_reply(
            PendingKeybindsRequest {
                pane_id,
                reply_to,
                deadline: Instant::now(),
            },
            result,
        );
    }

    fn deliver_keybinds_reply(
        &mut self,
        pending: PendingKeybindsRequest,
        result: NestedSessionKeybindsResponse,
    ) {
        match pending.reply_to {
            KeybindsReplyTo::Plugin(response_channel) => {
                let _ = response_channel.send(result);
            },
            KeybindsReplyTo::Host {
                client_id,
                request_id,
            } => {
                let relayed_from_current_source =
                    self.refresh_upward_source() == Some(pending.pane_id);
                let result = result.map(|mut nested_session_keybinds| {
                    nested_session_keybinds
                        .session_path
                        .insert(0, self.session_name.clone());
                    nested_session_keybinds.keybinds_generation = if relayed_from_current_source {
                        self.upward_generation
                    } else {
                        0
                    };
                    nested_session_keybinds
                });
                self.send_keybinds_reply_to_host(client_id, request_id, result);
            },
        }
    }

    fn send_keybinds_reply_to_host(
        &mut self,
        client_id: ClientId,
        request_id: u64,
        result: NestedSessionKeybindsResponse,
    ) {
        if self.nested_via_client_id != Some(client_id) {
            return;
        }
        let payload = nested_session::encode_keybinds_reply_payload(request_id, result);
        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::EmitNestedSessionFrameToClient(
                client_id, payload,
            ));
    }

    fn fail_pending_keybinds_requests_for_pane(
        &mut self,
        pane_id: PaneId,
        error: NestedSessionKeybindsError,
    ) {
        let request_ids: Vec<u64> = self
            .pending_keybinds_requests
            .iter()
            .filter(|(_, pending)| pending.pane_id == pane_id)
            .map(|(request_id, _)| *request_id)
            .collect();
        for request_id in request_ids {
            if let Some(pending) = self.pending_keybinds_requests.remove(&request_id) {
                self.deliver_keybinds_reply(pending, Err(error));
            }
        }
    }

    fn notify_plugins_nested_session_ended(
        &mut self,
        pane_id: PaneId,
        reason: NestedSessionEndReason,
    ) {
        let _ = self
            .bus
            .senders
            .send_to_plugin(PluginInstruction::Update(vec![(
                None,
                None,
                Event::NestedSessionEnded {
                    pane_id: pane_id.into(),
                    reason,
                },
            )]));
    }

    fn answer_keybinds_request_from_host(&mut self, client_id: ClientId, request_id: u64) {
        if !self
            .host_capabilities
            .contains(&NestedSessionCapability::HintReporting)
        {
            return;
        }
        match self.refresh_upward_source() {
            Some(guest_pane_id) => {
                self.get_nested_session_keybinds(
                    guest_pane_id,
                    KeybindsReplyTo::Host {
                        client_id,
                        request_id,
                    },
                );
            },
            None => {
                let (mode, base_mode) = self.own_mode_for_host(client_id);
                let result = Ok(NestedSessionKeybinds {
                    session_path: vec![self.session_name.clone()],
                    mode,
                    base_mode,
                    keybinds: self.keybinds_for_client(client_id),
                    keybinds_generation: self.upward_generation,
                });
                self.send_keybinds_reply_to_host(client_id, request_id, result);
            },
        }
    }

    fn hold_keybinds_request_until_acknowledged(&mut self, client_id: ClientId, request_id: u64) {
        let held = self.held_keybinds_requests.entry(client_id).or_default();
        held.push_back(request_id);
        while held.len() > nested_session::MAX_HELD_KEYBINDS_REQUESTS {
            held.pop_front();
        }
    }

    fn release_held_keybinds_requests(&mut self, acknowledged_client_id: ClientId) {
        let held = self
            .held_keybinds_requests
            .remove(&acknowledged_client_id)
            .unwrap_or_default();
        self.held_keybinds_requests.clear();
        for request_id in held {
            self.answer_keybinds_request_from_host(acknowledged_client_id, request_id);
        }
    }

    fn upward_source_pane(&self) -> Option<PaneId> {
        let client_id = self.nested_via_client_id?;
        let active_pane_id = self.get_active_pane_id(&client_id)?;
        if self.should_route_keys_to_pane(client_id, active_pane_id)
            && self.guest_last_mode.contains_key(&active_pane_id)
        {
            Some(active_pane_id)
        } else {
            None
        }
    }

    fn own_mode_for_host(&self, client_id: ClientId) -> (InputMode, Option<InputMode>) {
        let (mode, base_mode) = self.current_mode_for_client(client_id);
        let base_mode = base_mode
            .or(self.default_mode_info.base_mode)
            .unwrap_or(self.default_mode_info.mode);
        (mode, Some(base_mode))
    }

    fn refresh_upward_source(&mut self) -> Option<PaneId> {
        self.current_upward_report()
            .map(|(source, _)| source)
            .flatten()
    }

    fn current_upward_report(&mut self) -> Option<(Option<PaneId>, GuestModeReport)> {
        let client_id = self.nested_via_client_id?;
        let source = self.upward_source_pane();
        let (mode, base_mode, inner_path, inner_generation) =
            match source.and_then(|pane_id| self.guest_last_mode.get(&pane_id)) {
                Some(guest_report) => (
                    guest_report.mode,
                    guest_report.base_mode,
                    guest_report.session_path.clone(),
                    guest_report.keybinds_generation,
                ),
                None => {
                    let (mode, base_mode) = self.own_mode_for_host(client_id);
                    (mode, base_mode, vec![], self.own_keybinds_generation)
                },
            };
        let identity = (source, inner_path.clone(), inner_generation);
        if self.upward_identity.as_ref() != Some(&identity) {
            self.upward_identity = Some(identity);
            self.upward_generation = self.upward_generation.wrapping_add(1);
        }
        let mut session_path = vec![self.session_name.clone()];
        session_path.extend(inner_path);
        Some((
            source,
            GuestModeReport {
                mode,
                base_mode,
                session_path,
                keybinds_generation: self.upward_generation,
            },
        ))
    }

    fn report_upward(&mut self) {
        let Some(client_id) = self.nested_via_client_id else {
            return;
        };
        if !self
            .host_capabilities
            .contains(&NestedSessionCapability::HintReporting)
        {
            return;
        }
        let Some((_, report)) = self.current_upward_report() else {
            return;
        };
        if self.last_reported_upward.as_ref() == Some(&report) {
            return;
        }
        self.last_reported_upward = Some(report.clone());
        let payload = nested_session::encode_payload(&NestedSessionMessage::GuestModeUpdate {
            mode: report.mode,
            base_mode: report.base_mode,
            session_path: report.session_path,
            keybinds_generation: report.keybinds_generation,
        });
        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::EmitNestedSessionFrameToClient(
                client_id, payload,
            ));
    }

    fn handle_nested_guest_announce(
        &mut self,
        pane_id: PaneId,
        guest_session_name: String,
        guest_capabilities: Vec<NestedSessionCapability>,
    ) {
        use crate::nested_guest::AnnounceKind;
        let terminal_id = match pane_id {
            PaneId::Terminal(terminal_id) => terminal_id,
            PaneId::Plugin(_) => return,
        };
        let announce_kind = self
            .nested_guest_tracker
            .on_announce(pane_id, Instant::now());
        let is_fresh = announce_kind == AnnounceKind::New;
        if is_fresh {
            self.nested_guest_choices
                .retain(|(_, choice_pane_id), _| *choice_pane_id != pane_id);
            self.guest_last_mode.remove(&pane_id);
        }
        let connected_client_ids: Vec<ClientId> =
            self.connected_clients.borrow().keys().copied().collect();
        let guest_modal_shortcuts = self.guest_modal_shortcuts();
        let owning_tab = self
            .tabs
            .values_mut()
            .find(|tab| tab.has_pane_with_pid(&pane_id));
        match owning_tab {
            Some(tab) => {
                tab.set_pane_is_nested_guest(pane_id, true);
                tab.set_guest_session_name_on_pane(pane_id, Some(guest_session_name.clone()));
                tab.set_guest_modal_shortcuts_on_pane(pane_id, guest_modal_shortcuts);
                if is_fresh {
                    tab.clear_all_guest_choice_indicators_on_pane(pane_id);
                    if self.nested_session_handling == NestedSessionHandling::Ask {
                        tab.set_guest_modal_on_pane(pane_id, &connected_client_ids);
                    }
                }
            },
            None => {
                self.nested_guest_tracker.remove(pane_id);
                return;
            },
        }
        self.guest_capabilities.insert(pane_id, guest_capabilities);
        let mut ancestry = self.nested_ancestry.clone();
        ancestry.push(self.session_name.clone());
        let announce_ack = NestedSessionMessage::AnnounceAck {
            ancestry,
            capabilities: vec![
                NestedSessionCapability::NestedControl,
                NestedSessionCapability::HintReporting,
            ],
            descend_keys: self.own_descend_shortcut(),
        };
        let _ = self
            .bus
            .senders
            .send_to_pty_writer(PtyWriteInstruction::Write(
                nested_session::encode_frame(&announce_ack),
                terminal_id,
                None,
            ));
        let _ = self
            .bus
            .senders
            .send_to_background_jobs(BackgroundJob::StartNestedGuestPing(pane_id));
        if is_fresh {
            self.auto_apply_nested_session_handling(pane_id, &connected_client_ids);
        } else {
            self.reported_guest_fullscreen.remove(&pane_id);
            self.revive_nested_guest(pane_id);
            self.tell_reannounced_guest_it_has_focus(pane_id, terminal_id);
        }
        let _ = self.render(None);
        if announce_kind != AnnounceKind::Refresh {
            let _ = self.log_and_report_session_state();
        }
        log::info!(
            "nested session handshake ({:?}): guest session {:?} announced in pane {:?}, sent announce_ack",
            announce_kind,
            guest_session_name,
            pane_id
        );
    }

    fn suspend_nested_guest(&mut self, pane_id: PaneId) {
        self.guest_last_mode.remove(&pane_id);
        self.fail_pending_keybinds_requests_for_pane(
            pane_id,
            NestedSessionKeybindsError::GuestUnresponsive,
        );
        self.notify_plugins_nested_session_ended(pane_id, NestedSessionEndReason::Unresponsive);
        let _ = self
            .bus
            .senders
            .send_to_background_jobs(BackgroundJob::StopNestedGuestPing(pane_id));
        self.unset_nested_fullscreen_if_active(pane_id);
        self.reported_guest_fullscreen.remove(&pane_id);
        let affected_clients: Vec<ClientId> = self
            .clients_with_pane_focused(pane_id)
            .into_iter()
            .chain(self.dimmed_clients.iter().copied())
            .collect();
        for tab in self.tabs.values_mut() {
            if tab.has_pane_with_pid(&pane_id) {
                tab.clear_all_guest_modals_on_pane(pane_id);
                break;
            }
        }
        for client_id in affected_clients {
            self.set_client_dimmed(client_id, false, None);
            let _ = self
                .bus
                .senders
                .send_to_server(ServerInstruction::KeyPassthroughChanged(
                    client_id, pane_id, pane_id, false, None, false,
                ));
        }
        self.report_upward();
        let _ = self.log_and_report_session_state();
    }

    fn tell_reannounced_guest_it_has_focus(&self, pane_id: PaneId, terminal_id: u32) {
        let client_ids: Vec<ClientId> = self.connected_clients.borrow().keys().copied().collect();
        let controlled = client_ids.into_iter().any(|client_id| {
            self.get_active_pane_id(&client_id) == Some(pane_id)
                && self.should_route_keys_to_pane(client_id, pane_id)
        });
        if controlled {
            let _ = self
                .bus
                .senders
                .send_to_pty_writer(PtyWriteInstruction::Write(
                    nested_session::encode_frame(&NestedSessionMessage::FocusGained {
                        from_direction: None,
                    }),
                    terminal_id,
                    None,
                ));
        }
    }

    fn revive_nested_guest(&mut self, pane_id: PaneId) {
        self.broadcast_ancestry_update_to_guests();
        self.sync_nested_guest_fullscreen_state();
        let client_ids: Vec<ClientId> = self.connected_clients.borrow().keys().copied().collect();
        for client_id in client_ids {
            self.sync_guest_choice_indicator(client_id, pane_id);
            if self.get_active_pane_id(&client_id) == Some(pane_id) {
                self.report_key_passthrough_state(client_id, pane_id, pane_id);
            }
        }
    }

    fn detach_client(&self, client_id: ClientId) {
        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::DetachSession(vec![client_id], None));
    }

    fn withdraw_close_prompt(&mut self, client_id: ClientId) -> bool {
        match self.close_prompts.remove(&client_id) {
            Some(request_id) => {
                let _ = self
                    .bus
                    .senders
                    .send_to_plugin(PluginInstruction::WithdrawPrompt(
                        PromptCaller::close_dialogue(client_id, request_id),
                    ));
                true
            },
            None => false,
        }
    }

    #[cfg(test)]
    pub fn has_close_prompt(&self, client_id: ClientId) -> bool {
        self.close_prompts.contains_key(&client_id)
    }

    fn quit_client(&self, client_id: ClientId) {
        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::ClientExit(client_id, None));
    }

    fn other_clients(&self, client_id: ClientId) -> usize {
        let connected = self.connected_clients.borrow();
        connected
            .keys()
            .chain(self.watcher_clients.keys())
            .filter(|other| **other != client_id)
            .collect::<HashSet<_>>()
            .len()
    }

    fn end_session(&mut self) {
        self.end_event_subscriptions();
        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::KillSession);
    }

    pub fn confirm_quit(&mut self, client_id: ClientId) {
        use zellij_utils::input::options::OnQuit;
        if self.withdraw_close_prompt(client_id)
            || self.watcher_clients.contains_key(&client_id)
            || self.get_active_tab(client_id).is_err()
        {
            self.quit_client(client_id);
            return;
        }
        match self.on_quit {
            OnQuit::AskQuit => self.open_close_prompt(client_id, CLOSE_QUIT),
            OnQuit::AskDetach => self.open_close_prompt(client_id, CLOSE_DETACH),
            OnQuit::Quit => self.end_session(),
            OnQuit::Detach => self.detach_client(client_id),
        }
    }

    fn open_close_prompt(&mut self, client_id: ClientId, preselected: &str) {
        self.next_close_prompt_id += 1;
        let request_id = self.next_close_prompt_id;
        self.close_prompts.insert(client_id, request_id);
        let request = close_prompt_request(&self.session_name, self.other_clients(client_id))
            .default(preselected);
        let _ = self
            .bus
            .senders
            .send_to_plugin(PluginInstruction::PromptRequest {
                caller: PromptCaller::close_dialogue(client_id, request_id),
                owner_client_id: client_id,
                caller_pane_id: None,
                request,
            });
    }

    pub fn close_dialogue_answer(
        &mut self,
        client_id: ClientId,
        request_id: u64,
        result: zellij_utils::prompt::PromptResult,
    ) {
        if self.close_prompts.get(&client_id) != Some(&request_id) {
            return;
        }
        self.close_prompts.remove(&client_id);
        let (outcome, always) = close_prompt_outcome(&result);
        if always {
            self.remember_on_quit(client_id, outcome);
        }
        match outcome {
            CloseOutcome::Detach => self.detach_client(client_id),
            CloseOutcome::Quit => self.end_session(),
            CloseOutcome::Cancel => {},
        }
    }

    fn remember_on_quit(&mut self, client_id: ClientId, outcome: CloseOutcome) {
        use zellij_utils::input::options::OnQuit;
        let on_quit = match outcome {
            CloseOutcome::Detach => OnQuit::Detach,
            CloseOutcome::Quit => OnQuit::Quit,
            CloseOutcome::Cancel => return,
        };
        self.on_quit = on_quit;
        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::Reconfigure {
                client_id,
                config: format!("on_quit \"{}\"", on_quit.as_str()),
                write_config_to_disk: true,
            });
    }

    fn handle_guest_modal_choice(
        &mut self,
        client_id: ClientId,
        pane_id: PaneId,
        outcome: GuestModalOutcome,
    ) {
        for tab in self.tabs.values_mut() {
            if tab.has_pane_with_pid(&pane_id) {
                tab.clear_guest_modal_on_pane(pane_id, client_id);
                break;
            }
        }
        match outcome {
            GuestModalOutcome::Descend => {
                self.nested_guest_choices
                    .insert((client_id, pane_id), NestedGuestChoice::Descend);
                self.sync_guest_choice_indicator(client_id, pane_id);
                if self.get_active_pane_id(&client_id) == Some(pane_id) {
                    self.report_key_passthrough_state(client_id, pane_id, pane_id);
                }
                let _ = self.render(None);
                let _ = self.log_and_report_session_state();
            },
            GuestModalOutcome::Zoom => {
                self.nested_guest_choices
                    .insert((client_id, pane_id), NestedGuestChoice::Zoom);
                self.sync_guest_choice_indicator(client_id, pane_id);
                if self.get_active_pane_id(&client_id) == Some(pane_id) {
                    self.report_key_passthrough_state(client_id, pane_id, pane_id);
                }
                self.apply_nested_guest_fullscreen(pane_id, true);
                self.sync_nested_guest_fullscreen_state();
                if let Some(via_client_id) = self.nested_via_client_id {
                    let payload = nested_session::encode_payload(
                        &NestedSessionMessage::ToggleHostFullscreen { fullscreen: true },
                    );
                    let _ = self.bus.senders.send_to_server(
                        ServerInstruction::EmitNestedSessionFrameToClient(via_client_id, payload),
                    );
                }
                let _ = self.render(None);
                let _ = self.log_and_report_session_state();
            },
        }
    }

    fn record_nested_guest_choice_for_client(
        &mut self,
        client_id: ClientId,
        pane_id: PaneId,
        choice: NestedGuestChoice,
    ) {
        for tab in self.tabs.values_mut() {
            if tab.has_pane_with_pid(&pane_id) {
                tab.clear_guest_modal_on_pane(pane_id, client_id);
                break;
            }
        }
        self.nested_guest_choices
            .insert((client_id, pane_id), choice);
        self.sync_guest_choice_indicator(client_id, pane_id);
        if self.get_active_pane_id(&client_id) == Some(pane_id) {
            self.report_key_passthrough_state(client_id, pane_id, pane_id);
        }
    }

    fn auto_apply_nested_session_handling(&mut self, pane_id: PaneId, client_ids: &[ClientId]) {
        match self.nested_session_handling {
            NestedSessionHandling::Descend => {
                for client_id in client_ids {
                    self.record_nested_guest_choice_for_client(
                        *client_id,
                        pane_id,
                        NestedGuestChoice::Descend,
                    );
                }
            },
            NestedSessionHandling::Fullscreen => {
                for client_id in client_ids {
                    self.record_nested_guest_choice_for_client(
                        *client_id,
                        pane_id,
                        NestedGuestChoice::Zoom,
                    );
                }
                self.apply_nested_guest_fullscreen(pane_id, true);
                self.sync_nested_guest_fullscreen_state();
                if let Some(via_client_id) = self.nested_via_client_id {
                    let payload = nested_session::encode_payload(
                        &NestedSessionMessage::ToggleHostFullscreen { fullscreen: true },
                    );
                    let _ = self.bus.senders.send_to_server(
                        ServerInstruction::EmitNestedSessionFrameToClient(via_client_id, payload),
                    );
                }
            },
            NestedSessionHandling::Ask | NestedSessionHandling::Never => {},
        }
    }

    fn focus_guest_session(&mut self, client_id: ClientId) {
        let focused_pane_id = match self.get_active_pane_id(&client_id) {
            Some(pane_id) => pane_id,
            None => return,
        };
        let is_live_guest = self.tabs.values().any(|tab| {
            tab.has_pane_with_pid(&focused_pane_id) && tab.is_pane_nested_guest(focused_pane_id)
        }) && self.nested_guest_tracker.is_tracked(focused_pane_id);
        if !is_live_guest {
            return;
        }
        self.nested_guest_choices
            .insert((client_id, focused_pane_id), NestedGuestChoice::Descend);
        for tab in self.tabs.values_mut() {
            if tab.has_pane_with_pid(&focused_pane_id) {
                tab.clear_guest_modal_on_pane(focused_pane_id, client_id);
                break;
            }
        }
        self.sync_guest_choice_indicator(client_id, focused_pane_id);
        self.report_key_passthrough_state(client_id, focused_pane_id, focused_pane_id);
        let _ = self.render(None);
        let _ = self.log_and_report_session_state();
    }

    pub fn handle_prompt_returned_in_pane(&mut self, pane_id: PaneId) {
        if !self.nested_guest_tracker.is_known(pane_id) {
            return;
        }
        log::info!(
            "shell prompt returned in pane {:?} while a nested session guest was still registered, treating the guest as gone",
            pane_id
        );
        self.clear_nested_guest(pane_id);
        for tab in self.tabs.values_mut() {
            if let Some(pane) = tab.get_pane_with_id_mut(pane_id) {
                pane.reset_input_modes_left_by_lost_guest();
                break;
            }
        }
    }

    pub fn clear_nested_guest(&mut self, pane_id: PaneId) {
        let was_nested_guest = self.nested_guest_tracker.is_known(pane_id);
        self.nested_guest_tracker.remove(pane_id);
        self.guest_ascend_keys.remove(&pane_id);
        self.guest_capabilities.remove(&pane_id);
        self.guest_last_mode.remove(&pane_id);
        self.fail_pending_keybinds_requests_for_pane(
            pane_id,
            NestedSessionKeybindsError::GuestGone,
        );
        if was_nested_guest {
            self.notify_plugins_nested_session_ended(pane_id, NestedSessionEndReason::Exited);
        }
        let _ = self
            .bus
            .senders
            .send_to_background_jobs(BackgroundJob::StopNestedGuestPing(pane_id));
        self.unset_nested_fullscreen_if_active(pane_id);
        self.reported_guest_fullscreen.remove(&pane_id);
        let mut affected_clients: Vec<ClientId> = self
            .nested_guest_choices
            .iter()
            .filter(|((_, choice_pane_id), choice)| {
                *choice_pane_id == pane_id && choice.enters_passthrough()
            })
            .map(|((choice_client_id, _), _)| *choice_client_id)
            .collect();
        self.nested_guest_choices
            .retain(|(_, choice_pane_id), _| *choice_pane_id != pane_id);
        for tab in self.tabs.values_mut() {
            if tab.has_pane_with_pid(&pane_id) {
                tab.set_pane_is_nested_guest(pane_id, false);
                tab.clear_all_guest_modals_on_pane(pane_id);
                tab.clear_all_guest_choice_indicators_on_pane(pane_id);
                break;
            }
        }

        for client_id in self.clients_with_pane_focused(pane_id) {
            if !affected_clients.contains(&client_id) {
                affected_clients.push(client_id);
            }
        }
        for client_id in affected_clients {
            self.set_client_dimmed(client_id, false, None);
            let _ = self
                .bus
                .senders
                .send_to_server(ServerInstruction::KeyPassthroughChanged(
                    client_id, pane_id, pane_id, false, None, false,
                ));
        }
        if was_nested_guest {
            self.report_upward();
            let _ = self.log_and_report_session_state();
        }
    }

    fn show_guest_modals_for_new_client(&mut self, client_id: ClientId) {
        let mut live_guest_panes = vec![];
        for tab in self.tabs.values() {
            for pane_id in tab.nested_guest_pane_ids() {
                if self.nested_guest_tracker.is_tracked(pane_id) {
                    live_guest_panes.push(pane_id);
                }
            }
        }
        for pane_id in live_guest_panes {
            if self
                .nested_guest_choices
                .contains_key(&(client_id, pane_id))
            {
                continue;
            }
            match self.nested_session_handling {
                NestedSessionHandling::Ask => {
                    for tab in self.tabs.values_mut() {
                        if tab.has_pane_with_pid(&pane_id) {
                            tab.set_guest_modal_on_pane(pane_id, &[client_id]);
                            break;
                        }
                    }
                },
                NestedSessionHandling::Descend => {
                    self.record_nested_guest_choice_for_client(
                        client_id,
                        pane_id,
                        NestedGuestChoice::Descend,
                    );
                },
                NestedSessionHandling::Fullscreen => {
                    self.record_nested_guest_choice_for_client(
                        client_id,
                        pane_id,
                        NestedGuestChoice::Zoom,
                    );
                },
                NestedSessionHandling::Never => {},
            }
        }
    }

    fn should_route_keys_to_pane(&self, client_id: ClientId, pane_id: PaneId) -> bool {
        for tab in self.tabs.values() {
            if tab.has_pane_with_pid(&pane_id) {
                let is_guest = tab.is_pane_nested_guest(pane_id);
                let is_tracked = self.nested_guest_tracker.is_tracked(pane_id);
                let has_descended = self
                    .nested_guest_choices
                    .get(&(client_id, pane_id))
                    .map(|choice| choice.enters_passthrough())
                    .unwrap_or(false);
                return is_guest && is_tracked && has_descended;
            }
        }
        false
    }

    fn downgrade_zoom_choice_to_descend(&mut self, pane_id: PaneId) {
        let mut affected_clients = vec![];
        for ((client_id, choice_pane_id), choice) in self.nested_guest_choices.iter_mut() {
            if *choice_pane_id == pane_id && *choice == NestedGuestChoice::Zoom {
                *choice = NestedGuestChoice::Descend;
                affected_clients.push(*client_id);
            }
        }
        for client_id in affected_clients {
            self.sync_guest_choice_indicator(client_id, pane_id);
        }
    }

    fn guest_choice_indicator_for(
        &self,
        client_id: ClientId,
        pane_id: PaneId,
    ) -> Option<GuestChoiceIndicator> {
        match self.nested_guest_choices.get(&(client_id, pane_id)) {
            Some(NestedGuestChoice::Descend) => Some(GuestChoiceIndicator::Descended),
            Some(NestedGuestChoice::Dismissed) => Some(GuestChoiceIndicator::Dismissed),
            Some(NestedGuestChoice::Zoom) | None => None,
        }
    }

    fn sync_guest_choice_indicator(&mut self, client_id: ClientId, pane_id: PaneId) {
        let indicator = self.guest_choice_indicator_for(client_id, pane_id);
        for tab in self.tabs.values_mut() {
            if tab.has_pane_with_pid(&pane_id) {
                tab.set_guest_choice_indicator_on_pane(pane_id, client_id, indicator);
                break;
            }
        }
    }

    fn report_key_passthrough_state(
        &mut self,
        client_id: ClientId,
        old_pane_id: PaneId,
        new_pane_id: PaneId,
    ) {
        self.report_key_passthrough_state_with_direction(client_id, old_pane_id, new_pane_id, None);
    }

    fn report_key_passthrough_state_with_direction(
        &mut self,
        client_id: ClientId,
        old_pane_id: PaneId,
        new_pane_id: PaneId,
        entered_from_direction: Option<Direction>,
    ) {
        let should_route = self.should_route_keys_to_pane(client_id, new_pane_id);
        let guest_pane_id = if should_route {
            Some(new_pane_id)
        } else {
            None
        };
        self.set_client_dimmed(client_id, should_route, guest_pane_id);
        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::KeyPassthroughChanged(
                client_id,
                old_pane_id,
                new_pane_id,
                should_route,
                entered_from_direction,
                true,
            ));
        if self.nested_via_client_id == Some(client_id) {
            self.report_upward();
        }
    }

    fn set_client_dimmed(
        &mut self,
        client_id: ClientId,
        dimmed: bool,
        guest_pane_id: Option<PaneId>,
    ) {
        let changed = if dimmed {
            self.dimmed_clients.insert(client_id)
        } else {
            self.dimmed_clients.remove(&client_id)
        };
        let ascend_keys = if dimmed {
            guest_pane_id
                .and_then(|pane_id| self.guest_ascend_keys.get(&pane_id).cloned())
                .unwrap_or_default()
        } else {
            vec![]
        };
        let ascend_keys_changed = self
            .mode_info
            .get(&client_id)
            .map(|mode_info| mode_info.nested_ascend_keys != ascend_keys)
            .unwrap_or_else(|| !ascend_keys.is_empty());
        if !changed && !ascend_keys_changed {
            return;
        }
        self.ensure_client_keybinds(client_id);
        let mode_info = self
            .mode_info
            .entry(client_id)
            .or_insert_with(|| self.default_mode_info.clone());
        mode_info.session_dimmed = if dimmed { Some(true) } else { None };
        mode_info.nested_ascend_keys = ascend_keys;
        let mode_info = mode_info.clone();
        for tab in self.tabs.values_mut() {
            tab.change_mode_info(mode_info.clone(), client_id);
            tab.mark_active_pane_for_rerender(client_id);
            tab.set_client_dimmed(client_id, dimmed);
        }
        for tab in self.tabs.values_mut() {
            let _ = tab.update_input_modes();
        }
        let _ = self.render(None);
    }

    fn base_input_mode(&self) -> InputMode {
        self.default_mode_info.base_mode.unwrap_or_default()
    }

    fn own_ascend_shortcut(&self) -> Vec<KeyWithModifier> {
        shortcut_for_action(&self.default_keybinds, self.base_input_mode(), |action| {
            matches!(action, Action::FocusHostSession)
        })
        .unwrap_or_default()
    }

    fn own_descend_shortcut(&self) -> Vec<KeyWithModifier> {
        shortcut_for_action(&self.default_keybinds, self.base_input_mode(), |action| {
            matches!(action, Action::FocusGuestSession)
        })
        .unwrap_or_default()
    }

    fn own_host_zoom_shortcut(&self) -> Vec<KeyWithModifier> {
        shortcut_for_action(&self.default_keybinds, self.base_input_mode(), |action| {
            matches!(action, Action::ToggleHostFullscreen)
        })
        .unwrap_or_default()
    }

    fn guest_modal_shortcuts(&self) -> GuestModalShortcuts {
        GuestModalShortcuts {
            zoom: format_guest_modal_shortcut(&self.own_host_zoom_shortcut()),
            ascend: format_guest_modal_shortcut(&self.own_ascend_shortcut()),
            descend: format_guest_modal_shortcut(&self.own_descend_shortcut()),
        }
    }

    fn refresh_nested_ascend_keys_for_pane(&mut self, pane_id: PaneId) {
        let keys = self
            .guest_ascend_keys
            .get(&pane_id)
            .cloned()
            .unwrap_or_default();
        let dimmed_client_ids: Vec<ClientId> = self.dimmed_clients.iter().copied().collect();
        let mut clients_to_update: Vec<(ClientId, ModeInfo)> = vec![];
        for client_id in dimmed_client_ids {
            if self.get_active_pane_id(&client_id) != Some(pane_id) {
                continue;
            }
            if let Some(mode_info) = self.mode_info.get_mut(&client_id) {
                if mode_info.nested_ascend_keys != keys {
                    mode_info.nested_ascend_keys = keys.clone();
                    clients_to_update.push((client_id, mode_info.clone()));
                }
            }
        }
        if clients_to_update.is_empty() {
            return;
        }
        for (client_id, mode_info) in clients_to_update {
            for tab in self.tabs.values_mut() {
                tab.change_mode_info(mode_info.clone(), client_id);
            }
        }
        for tab in self.tabs.values_mut() {
            let _ = tab.update_input_modes();
        }
        let _ = self.render(None);
    }

    fn set_host_descended(&mut self, host_descended: bool) {
        if self.host_descended != host_descended {
            self.host_descended = host_descended;
            self.update_all_clients_nesting_mode_info();
        }
    }

    fn broadcast_nested_shortcuts(&mut self) {
        if let Some(client_id) = self.nested_via_client_id {
            let payload = nested_session::encode_payload(&NestedSessionMessage::ShortcutUpdate {
                ascend_keys: self.own_ascend_shortcut(),
                descend_keys: vec![],
            });
            let _ =
                self.bus
                    .senders
                    .send_to_server(ServerInstruction::EmitNestedSessionFrameToClient(
                        client_id, payload,
                    ));
        }
        let frame = nested_session::encode_frame(&NestedSessionMessage::ShortcutUpdate {
            ascend_keys: vec![],
            descend_keys: self.own_descend_shortcut(),
        });
        for terminal_id in self.nested_guest_terminal_ids() {
            let _ = self
                .bus
                .senders
                .send_to_pty_writer(PtyWriteInstruction::Write(frame.clone(), terminal_id, None));
        }
    }

    fn update_all_clients_nesting_mode_info(&mut self) {
        let ancestry = self.nested_ancestry.clone();
        let host_fullscreen = if self.host_fullscreen {
            Some(true)
        } else {
            None
        };
        let session_ascended = if !ancestry.is_empty() && !self.host_descended {
            Some(true)
        } else {
            None
        };
        let descend_keys = self.host_descend_keys.clone();
        self.default_mode_info.session_ancestry = ancestry.clone();
        self.default_mode_info.host_fullscreen = host_fullscreen;
        self.default_mode_info.session_ascended = session_ascended;
        self.default_mode_info.nested_descend_keys = descend_keys.clone();
        let mut client_ids: Vec<ClientId> = self.mode_info.keys().copied().collect();
        for connected_client_id in self.connected_clients.borrow().keys() {
            if !client_ids.contains(connected_client_id) {
                client_ids.push(*connected_client_id);
            }
        }
        for client_id in client_ids {
            self.ensure_client_keybinds(client_id);
            let mode_info = self
                .mode_info
                .entry(client_id)
                .or_insert_with(|| self.default_mode_info.clone());
            mode_info.session_ancestry = ancestry.clone();
            mode_info.host_fullscreen = host_fullscreen;
            mode_info.session_ascended = session_ascended;
            mode_info.nested_descend_keys = descend_keys.clone();
            let mode_info = mode_info.clone();
            for tab in self.tabs.values_mut() {
                tab.change_mode_info(mode_info.clone(), client_id);
            }
        }
        for tab in self.tabs.values_mut() {
            let _ = tab.update_input_modes();
        }
        let _ = self.render(None);
    }

    fn nested_guest_terminal_ids(&self) -> Vec<u32> {
        let mut terminal_ids = vec![];
        for tab in self.tabs.values() {
            for pane_id in tab.nested_guest_pane_ids() {
                if let PaneId::Terminal(terminal_id) = pane_id {
                    if self.nested_guest_tracker.is_tracked(pane_id) {
                        terminal_ids.push(terminal_id);
                    }
                }
            }
        }
        terminal_ids
    }

    fn broadcast_ancestry_update_to_guests(&self) {
        let mut ancestry = self.nested_ancestry.clone();
        ancestry.push(self.session_name.clone());
        let message = NestedSessionMessage::AncestryUpdate { ancestry };
        let frame = nested_session::encode_frame(&message);
        for terminal_id in self.nested_guest_terminal_ids() {
            let _ = self
                .bus
                .senders
                .send_to_pty_writer(PtyWriteInstruction::Write(frame.clone(), terminal_id, None));
        }
    }

    fn apply_nested_guest_fullscreen(&mut self, pane_id: PaneId, fullscreen: bool) {
        let mut actually_fullscreen = false;
        let mut displaced_pane_id = None;
        if let Some(tab) = self
            .tabs
            .values_mut()
            .find(|tab| tab.has_pane_with_pid(&pane_id))
        {
            let currently_fullscreen =
                tab.fullscreen_pane_id() == Some(pane_id) && tab.fullscreen_covers_ui();
            if fullscreen && !currently_fullscreen {
                if let Some(existing_fullscreen) = tab
                    .fullscreen_pane_id()
                    .filter(|existing_fullscreen| *existing_fullscreen != pane_id)
                {
                    displaced_pane_id = Some(existing_fullscreen);
                    tab.toggle_pane_no_ui_fullscreen(existing_fullscreen);
                }
                tab.toggle_pane_no_ui_fullscreen(pane_id);
            } else if !fullscreen && currently_fullscreen {
                tab.toggle_pane_no_ui_fullscreen(pane_id);
            }
            actually_fullscreen =
                tab.fullscreen_pane_id() == Some(pane_id) && tab.fullscreen_covers_ui();
        }
        if let Some(displaced_pane_id) = displaced_pane_id {
            self.nested_fullscreen_panes.remove(&displaced_pane_id);
        }
        if actually_fullscreen {
            self.nested_fullscreen_panes.insert(pane_id);
        } else {
            self.nested_fullscreen_panes.remove(&pane_id);
        }
    }

    fn unset_nested_fullscreen_if_active(&mut self, pane_id: PaneId) {
        if !self.nested_fullscreen_panes.contains(&pane_id) {
            return;
        }
        self.apply_nested_guest_fullscreen(pane_id, false);
        if let Some(client_id) = self.nested_via_client_id {
            let payload =
                nested_session::encode_payload(&NestedSessionMessage::ToggleHostFullscreen {
                    fullscreen: false,
                });
            let _ =
                self.bus
                    .senders
                    .send_to_server(ServerInstruction::EmitNestedSessionFrameToClient(
                        client_id, payload,
                    ));
        }
    }

    fn sync_nested_guest_fullscreen_state(&mut self) {
        let mut actual: HashMap<PaneId, bool> = HashMap::new();
        for tab in self.tabs.values() {
            let fullscreen_pane_id = tab.fullscreen_pane_id();
            let covers_ui = tab.fullscreen_covers_ui();
            for pane_id in tab.nested_guest_pane_ids() {
                if !self.nested_guest_tracker.is_tracked(pane_id) {
                    continue;
                }
                let is_fullscreen = covers_ui && fullscreen_pane_id == Some(pane_id);
                actual.insert(pane_id, is_fullscreen);
            }
        }
        let mut updates: Vec<(u32, bool)> = vec![];
        for (pane_id, is_fullscreen) in actual.iter() {
            let previously = self.reported_guest_fullscreen.get(pane_id).copied();
            if previously != Some(*is_fullscreen) {
                if let PaneId::Terminal(terminal_id) = pane_id {
                    updates.push((*terminal_id, *is_fullscreen));
                }
                self.reported_guest_fullscreen
                    .insert(*pane_id, *is_fullscreen);
            }
        }
        self.reported_guest_fullscreen
            .retain(|pane_id, _| actual.contains_key(pane_id));
        for (pane_id, is_fullscreen) in actual.iter() {
            if !is_fullscreen {
                self.downgrade_zoom_choice_to_descend(*pane_id);
            }
        }
        for (terminal_id, fullscreen) in updates {
            let message = NestedSessionMessage::FullscreenState { fullscreen };
            let _ = self
                .bus
                .senders
                .send_to_pty_writer(PtyWriteInstruction::Write(
                    nested_session::encode_frame(&message),
                    terminal_id,
                    None,
                ));
        }
    }

    fn clients_with_pane_focused(&self, pane_id: PaneId) -> Vec<ClientId> {
        let mut clients = vec![];
        for (client_id, tab_id) in self.active_tab_ids.iter() {
            if let Some(focused) = self
                .tabs
                .get(tab_id)
                .and_then(|t| t.get_active_pane_id(*client_id))
            {
                if focused == pane_id {
                    clients.push(*client_id);
                }
            }
        }
        clients
    }

    fn bubble_focus_to_host(&self, client_id: ClientId, direction: Direction) {
        let payload = nested_session::encode_payload(&NestedSessionMessage::FocusHost {
            direction: Some(direction),
        });
        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::EmitNestedSessionFrameToClient(
                client_id, payload,
            ));
    }

    pub fn handle_nested_session_message_from_host(
        &mut self,
        client_id: ClientId,
        message: NestedSessionMessage,
    ) {
        match message {
            NestedSessionMessage::AnnounceAck {
                ancestry,
                capabilities,
                descend_keys,
            } => {
                log::info!(
                    "nested session handshake complete: this session is nested inside ancestry {:?}",
                    ancestry
                );
                self.nested_ancestry = ancestry;
                self.nested_via_client_id = Some(client_id);
                self.host_descend_keys = descend_keys;
                self.update_all_clients_nesting_mode_info();
                self.broadcast_ancestry_update_to_guests();
                let payload =
                    nested_session::encode_payload(&NestedSessionMessage::ShortcutUpdate {
                        ascend_keys: self.own_ascend_shortcut(),
                        descend_keys: vec![],
                    });
                let _ = self.bus.senders.send_to_server(
                    ServerInstruction::EmitNestedSessionFrameToClient(client_id, payload),
                );
                self.host_capabilities = capabilities;
                self.last_reported_upward = None;
                self.release_held_keybinds_requests(client_id);
                self.report_upward();
            },
            NestedSessionMessage::ShortcutUpdate { descend_keys, .. } => {
                if self.host_descend_keys != descend_keys {
                    self.host_descend_keys = descend_keys;
                    self.update_all_clients_nesting_mode_info();
                }
            },
            NestedSessionMessage::RequestGuestKeybinds { request_id } => {
                if self.nested_via_client_id == Some(client_id) {
                    self.answer_keybinds_request_from_host(client_id, request_id);
                } else {
                    self.hold_keybinds_request_until_acknowledged(client_id, request_id);
                }
            },
            NestedSessionMessage::FullscreenState { fullscreen } => {
                self.host_fullscreen = fullscreen;
                self.own_fullscreen_requested = fullscreen;
                self.update_all_clients_nesting_mode_info();
            },
            NestedSessionMessage::AncestryUpdate { ancestry } => {
                self.nested_ancestry = ancestry;
                self.update_all_clients_nesting_mode_info();
                self.broadcast_ancestry_update_to_guests();
            },
            NestedSessionMessage::FocusGained {
                from_direction: Some(direction),
            } => {
                self.set_host_descended(true);
                let old_pane_id = self.get_active_pane_id(&client_id);
                if let Ok(tab) = self.get_active_tab_mut(client_id) {
                    tab.focus_pane_on_edge(direction, client_id);
                }
                let new_pane_id = self.get_active_pane_id(&client_id);
                if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                    self.report_key_passthrough_state_with_direction(
                        client_id,
                        old,
                        new,
                        Some(direction),
                    );
                }
                let _ = self.render(None);
                let _ = self.log_and_report_session_state();
            },
            NestedSessionMessage::FocusGained {
                from_direction: None,
            } => {
                self.set_host_descended(true);
                let _ = self.render(None);
            },
            NestedSessionMessage::FocusLost => {
                self.set_host_descended(false);
                let _ = self.render(None);
            },
            other => {
                log::debug!(
                    "dropping unsupported nested session message from host: {:?}",
                    other
                );
            },
        }
    }

    pub fn handle_nested_guest_ping_tick(&mut self, pane_id: PaneId) {
        use crate::nested_guest::GuestPingTickAction;
        match self.nested_guest_tracker.on_tick(pane_id, Instant::now()) {
            GuestPingTickAction::SendPing => {
                if let PaneId::Terminal(terminal_id) = pane_id {
                    let _ = self
                        .bus
                        .senders
                        .send_to_pty_writer(PtyWriteInstruction::Write(
                            nested_session::encode_frame(&NestedSessionMessage::Ping),
                            terminal_id,
                            None,
                        ));
                    log::debug!("pinged nested session guest in pane {:?}", pane_id);
                }
            },
            GuestPingTickAction::Suspended => {
                log::info!(
                    "nested session guest in pane {:?} missed the pong timeout, suspending until it re-announces",
                    pane_id
                );
                self.suspend_nested_guest(pane_id);
            },
            GuestPingTickAction::Unknown => {
                let _ = self
                    .bus
                    .senders
                    .send_to_background_jobs(BackgroundJob::StopNestedGuestPing(pane_id));
            },
        }
    }

    /// Build a reply for `query` from whatever host state Zellij has
    /// cached, or an empty `Vec` if nothing relevant is cached. The
    /// classification happened at intercept time (Grid produces a
    /// [`HostQuery`]), so this method is pure structural dispatch —
    /// no re-parsing of bytes.
    fn synthesize_cached_reply(&self, query: &crate::host_query::HostQuery) -> Vec<u8> {
        use crate::host_query::HostQuery;
        match query {
            HostQuery::TextAreaPixelSize => self
                .pixel_dimensions
                .text_area_size
                .map(|dims| format!("\x1b[4;{};{}t", dims.height, dims.width).into_bytes())
                .unwrap_or_default(),
            HostQuery::CharacterCellPixelSize => self
                .pixel_dimensions
                .character_cell_size
                .map(|dims| format!("\x1b[6;{};{}t", dims.height, dims.width).into_bytes())
                .unwrap_or_default(),
            HostQuery::DefaultForeground { terminator }
            | HostQuery::DefaultBackground { terminator } => {
                let palette = self.terminal_emulator_colors.borrow();
                let (channel, color) = if matches!(query, HostQuery::DefaultForeground { .. }) {
                    (10u32, palette.fg)
                } else {
                    (11u32, palette.bg)
                };
                if let PaletteColor::Rgb((r, g, b)) = color {
                    let mut out = format!(
                        "\x1b]{};rgb:{:04x}/{:04x}/{:04x}",
                        channel,
                        (r as u16) * 0x0101,
                        (g as u16) * 0x0101,
                        (b as u16) * 0x0101,
                    )
                    .into_bytes();
                    out.extend_from_slice(terminator.as_bytes());
                    out
                } else {
                    Vec::new()
                }
            },
            HostQuery::PaletteRegister { index, terminator } => {
                let codes = self.terminal_emulator_color_codes.borrow();
                if let Some(color) = codes.get(&(*index as usize)) {
                    let mut out = format!("\x1b]4;{};{}", index, color).into_bytes();
                    out.extend_from_slice(terminator.as_bytes());
                    out
                } else {
                    Vec::new()
                }
            },
            HostQuery::ClipboardContent { .. } => query.empty_reply_bytes(),
            // Should not reach here: ColorPaletteMode short-circuits in
            // `forward_host_query` before any cache-fallback path runs.
            HostQuery::ColorPaletteMode => match self.effective_host_terminal_theme_mode() {
                HostTerminalThemeMode::Dark => b"\x1b[?997;1n".to_vec(),
                HostTerminalThemeMode::Light => b"\x1b[?997;2n".to_vec(),
            },
        }
    }

    pub fn render(&mut self, plugin_render_assets: Option<Vec<PluginRenderAsset>>) -> Result<()> {
        // here we schedule the RenderToClients background job which debounces renders every 10ms
        // rather than actually rendering
        //
        // when this job decides to render, it sends back the ScreenInstruction::RenderToClients
        // message, triggering our render_to_clients method which does the actual rendering

        self.sync_nested_guest_fullscreen_state();
        self.sync_input_guard_markers();

        let _ = self
            .bus
            .senders
            .send_to_background_jobs(BackgroundJob::RenderToClients);
        if let Some(plugin_render_assets) = plugin_render_assets {
            let _ = self
                .bus
                .senders
                .send_to_plugin(PluginInstruction::UnblockCliPipes(plugin_render_assets))
                .context("failed to unblock input pipe");
        }
        Ok(())
    }

    /// Take the bells the panes have latched and turn them into session state.
    ///
    /// Separated from rendering because it must run whether or not anyone is attached: a bell that
    /// is only noticed when a human turns up is no use to a consumer watching a detached session,
    /// and `PaneInfo.has_pending_bell` would be permanently false for one. What the caller does
    /// with the returned lists - flashing panes, forwarding an ANSI BEL - is the part that needs a
    /// client.
    fn sweep_bells(&mut self) -> BellSweep {
        let mut sweep = BellSweep::default();

        if self.visual_bell {
            let active_tab_ids_snapshot: Vec<usize> =
                self.active_tab_ids.values().copied().collect();

            for tab in self.tabs.values_mut() {
                let is_active = active_tab_ids_snapshot.contains(&tab.id);
                let (new_panes, tab_newly_set) = tab.check_and_handle_bell_notifications(is_active);
                if !new_panes.is_empty() {
                    sweep.panes_to_flash.extend(new_panes);
                    sweep.state_changed = true;
                }
                if tab_newly_set {
                    sweep.tabs_to_flash.push(tab.id);
                    sweep.state_changed = true;
                }
            }
            sweep.has_bell = !sweep.panes_to_flash.is_empty() || !sweep.tabs_to_flash.is_empty();
        } else {
            // visual_bell disabled: consume the bell for ANSI BEL forwarding only, recording no
            // per-pane state - which is what this configuration asked for
            for tab in self.tabs.values_mut() {
                if tab.check_and_consume_bells_without_visual_notification() {
                    sweep.has_bell = true;
                }
            }
        }

        // a pane that rings again while it is focused restarts its bell_clear_delay_ms dwell.
        // Nothing is focused in a detached session, so this list is empty there.
        let rang_while_focused: Vec<PaneId> = self
            .tabs
            .values_mut()
            .flat_map(|tab| tab.take_bells_rung_while_focused())
            .collect();
        if self.bell_dwell.is_delayed() {
            let now = Instant::now();
            for pane_id in rang_while_focused {
                self.bell_dwell.record_ring(pane_id, now);
                self.schedule_bell_clear(pane_id);
            }
        }

        sweep
    }

    pub fn render_to_clients(&mut self) -> Result<()> {
        // this method does the actual rendering and is triggered by a debounced BackgroundJob (see
        // the render method for more details)
        let err_context = "failed to render screen";

        // Separate rendering for regular clients and watchers
        let has_regular_clients = self
            .connected_clients
            .borrow()
            .keys()
            .any(|id| !self.watcher_clients.contains_key(id));
        let has_watchers = !self.watcher_clients.is_empty(); // No change needed

        self.sync_structured_client_viewports();
        if self.every_client_awaits_a_frame_ack() {
            self.render_waits_for_ack = true;
            return Ok(());
        }
        self.render_waits_for_ack = false;
        let _row_shifts = RowShiftsWhileRendering::new(self.row_shifts_possible());
        self.sync_attention_visibility();
        self.sync_plugin_visibility();
        self.sync_live_views();
        self.apply_mirror_pins();
        self.deliver_to_mirrors();

        // Track whether non-watcher output was dirty for conditional watcher rendering
        let non_watcher_output_was_dirty;

        let mut tabs_to_close = vec![];

        // A bell is session state, not a client-side effect. This sweep runs before the client
        // gate below so that a fully detached session still records which panes rang - the
        // flashing and the forwarded BEL, which do need a client, stay inside the gate.
        let bells = self.sweep_bells();

        // === PHASE 1: Render for regular clients ===
        if has_regular_clients {
            let mut output = Output::new(
                self.sixel_image_store.clone(),
                self.character_cell_size.clone(),
                self.styled_underlines,
                self.osc8_hyperlinks,
                self.kitty_image_store.clone(),
                self.kitty_host_capabilities.clone(),
                self.kitty_local_media.clone(),
                self.client_kitty_host_state.clone(),
                self.sixel_host_capabilities.clone(),
                self.structured_render_clients.clone(),
            );

            output.collect_ansi_pane_contents =
                self.pane_render_subscribers.values().any(|s| s.ansi);

            for (tab_index, tab) in &mut self.tabs {
                if tab.has_selectable_tiled_panes() {
                    // Pass None for normal client rendering
                    tab.render(&mut output, None)
                        .context(err_context)
                        .non_fatal();
                } else if !tab.is_pending() {
                    tabs_to_close.push(*tab_index);
                }
            }

            for (client_id, vte_instructions) in self.pending_client_vte_instructions.drain() {
                for vte_instruction in vte_instructions {
                    output.add_post_vte_instruction_to_multiple_clients(
                        std::iter::once(client_id),
                        &vte_instruction,
                    );
                }
            }

            let pane_render_report = output.drain_pane_render_report();

            // Subscriber delivery — gated behind is_empty() for zero overhead
            if !self.pane_render_subscribers.is_empty() {
                self.deliver_to_pane_subscribers(Some(&pane_render_report));
            }

            let _ = self
                .bus
                .senders
                .send_to_plugin(PluginInstruction::PaneRenderReport(pane_render_report));

            non_watcher_output_was_dirty = output.is_dirty();

            if !bells.panes_to_flash.is_empty() {
                let _ = self
                    .bus
                    .senders
                    .send_to_background_jobs(BackgroundJob::FlashPaneBell(
                        bells.panes_to_flash.clone(),
                    ));
            }
            for tab_id in &bells.tabs_to_flash {
                let _ = self
                    .bus
                    .senders
                    .send_to_background_jobs(BackgroundJob::FlashTabBell(*tab_id));
            }

            if bells.has_bell {
                output.add_post_vte_instruction_to_multiple_clients(
                    self.active_tab_ids.keys().copied(),
                    "\u{7}", // ANSI BEL
                );
            }

            for (client_id, tab_index) in &self.active_tab_ids {
                if self.watcher_clients.contains_key(client_id) {
                    continue;
                }
                if let Some(tab) = self.tabs.get(tab_index) {
                    output.set_kitty_visible_panes(*client_id, tab.kitty_visible_pane_ids());
                }
            }

            let mut has_osc7_update = false;

            // Forward OSC 7 (working directory) for each client's focused pane
            for (&client_id, &tab_index) in &self.active_tab_ids {
                if self.watcher_clients.contains_key(&client_id) {
                    continue;
                }
                if let Some(tab) = self.tabs.get(&tab_index) {
                    let current_osc7 = tab
                        .get_active_pane(client_id)
                        .and_then(|pane| pane.osc7_payload());
                    let last = self
                        .last_forwarded_osc7
                        .get(&client_id)
                        .and_then(|s| s.as_deref());
                    if current_osc7 != last {
                        if let Some(uri) = current_osc7 {
                            output.add_post_vte_instruction_to_client(
                                client_id,
                                &format!("\x1b]7;{}\x1b\\", uri),
                            );
                            has_osc7_update = true;
                        }
                        self.last_forwarded_osc7
                            .insert(client_id, current_osc7.map(|s| s.to_owned()));
                    }
                }
            }

            let progress_sent = self.sync_progress_to_clients(&mut output);

            if non_watcher_output_was_dirty || bells.has_bell || has_osc7_update || progress_sent {
                let mut serialized_output = output.serialize().context(err_context)?;
                self.pace_structured_payloads(&mut serialized_output)
                    .context(err_context)?;
                if !serialized_output.is_empty() {
                    let _ = self
                        .bus
                        .senders
                        .send_to_server(ServerInstruction::Render(Some(serialized_output)))
                        .context(err_context);
                }
            }

            // focus that moved inside a tab reaches here and nowhere else, and the manifest
            // reports which pane is focused, so it is rebuilt with it, and `zellij events`
            // subscribers hear of the move now rather than at the next full report
            if self.focus_moved_since_last_report() {
                let pane_manifest = self.generate_and_report_pane_state()?;
                self.report_to_event_subscribers(&pane_manifest);
            }
            let single_pane_names_changed = self.update_single_pane_tab_names();
            if bells.state_changed || single_pane_names_changed {
                self.log_and_report_session_state()?;
            }
        } else {
            // No regular clients, output is not dirty
            non_watcher_output_was_dirty = false;
            self.pending_client_vte_instructions.clear();

            // a pane that rang with nobody attached is exactly the case a headless consumer cares
            // about, so the state change is reported here too
            if bells.state_changed {
                self.log_and_report_session_state()?;
            }

            // No regular clients but subscribers exist — every pane is queried directly
            if !self.pane_render_subscribers.is_empty() {
                self.deliver_to_pane_subscribers(None);
            }
        }

        // === PHASE 2: Render for watchers ===
        if has_watchers {
            if let Some(followed_client_id) = self.followed_client_id {
                // Create fresh output for watchers
                let mut watcher_output = Output::new(
                    self.sixel_image_store.clone(),
                    self.character_cell_size.clone(),
                    self.styled_underlines,
                    self.osc8_hyperlinks,
                    self.kitty_image_store.clone(),
                    self.kitty_host_capabilities.clone(),
                    self.kitty_local_media.clone(),
                    self.client_kitty_host_state.clone(),
                    self.sixel_host_capabilities.clone(),
                    self.structured_render_clients.clone(),
                );

                let focused_tab_index_of_followed_client_id =
                    *self.active_tab_ids.get(&followed_client_id).unwrap_or(&0);
                let followed_content_size = self
                    .tabs
                    .get(&focused_tab_index_of_followed_client_id)
                    .map(|tab| tab.size);

                let followed_content = (followed_client_id, followed_content_size);
                if self.watcher_followed_content != Some(followed_content) {
                    self.watcher_followed_content = Some(followed_content);
                    let mut structured = self.structured_render_clients.borrow_mut();
                    for (watcher_id, watcher_state) in self.watcher_clients.iter_mut() {
                        watcher_state.set_force_render();
                        if let Some(state) = structured.get_mut(watcher_id) {
                            state.force_full_repaint = true;
                        }
                    }
                }

                if let Some(tab) = self
                    .tabs
                    .get_mut(&focused_tab_index_of_followed_client_id)
                    .as_mut()
                {
                    // Only force render if:
                    // 1. Non-watcher output was dirty, OR
                    // 2. Any watcher needs a forced render (first render or after resize), OR
                    // 3. No non-watcher clients are connected
                    let any_watcher_needs_force_render = self
                        .watcher_clients
                        .values()
                        .any(|state| state.should_force_render());
                    let should_force_render = non_watcher_output_was_dirty
                        || any_watcher_needs_force_render
                        || !has_regular_clients;

                    if should_force_render {
                        tab.set_force_render();
                    }
                    tab.render(&mut watcher_output, Some(followed_client_id))
                        .context(err_context)
                        .non_fatal();
                }

                // Send the rendered output to all watcher clients
                if watcher_output.is_dirty() {
                    let mut watcher_render_output: HashMap<ClientId, RenderPayload> =
                        HashMap::new();

                    // For each watcher, clone the output and serialize with size constraints
                    for (watcher_id, watcher_state) in &self.watcher_clients {
                        let mut watcher_specific_output = watcher_output.clone();
                        let structured = self
                            .structured_render_clients
                            .borrow()
                            .get(watcher_id)
                            .map(|state| state.enabled)
                            .unwrap_or(false);

                        if structured {
                            let frame = watcher_specific_output
                                .serialize_watcher_frame(followed_client_id, *watcher_id)
                                .context(err_context)?;
                            watcher_render_output.insert(*watcher_id, RenderPayload::Frame(frame));
                            continue;
                        }

                        // Serialize this watcher's output with size constraints (cropping and padding handled inside)
                        let mut serialized_output = watcher_specific_output
                            .serialize_with_size(Some(watcher_state.size()), followed_content_size)
                            .context(err_context)?;

                        // Get the output for the followed client and map it to this watcher
                        if let Some(followed_output) = serialized_output.remove(&followed_client_id)
                        {
                            watcher_render_output
                                .insert(*watcher_id, RenderPayload::Ansi(followed_output));
                        }
                    }

                    // Clear force render flag for all watchers after successful render
                    for watcher_state in self.watcher_clients.values_mut() {
                        watcher_state.clear_force_render();
                    }

                    self.pace_structured_payloads(&mut watcher_render_output)
                        .context(err_context)?;

                    // Send to server for delivery to watcher clients
                    if !watcher_render_output.is_empty() {
                        let _ = self
                            .bus
                            .senders
                            .send_to_server(ServerInstruction::Render(Some(watcher_render_output)))
                            .context(err_context);
                    }
                }
            }
        }
        for tab_index in tabs_to_close {
            self.close_tab_by_id(tab_index)
                .context(err_context)
                .non_fatal();
        }

        Ok(())
    }

    /// Returns a mutable reference to this [`Screen`]'s tabs.
    pub fn get_tabs_mut(&mut self) -> &mut BTreeMap<usize, Tab> {
        &mut self.tabs
    }

    pub fn get_tabs(&self) -> &BTreeMap<usize, Tab> {
        &self.tabs
    }

    /// Returns an immutable reference to this [`Screen`]'s active [`Tab`].
    pub fn get_active_tab(&self, client_id: ClientId) -> Result<&Tab> {
        match self.active_tab_ids.get(&client_id) {
            Some(tab) => self
                .tabs
                .get(tab)
                .ok_or_else(|| anyhow!("active tab {} does not exist", tab)),
            None => Err(anyhow!("active tab not found for client {:?}", client_id)),
        }
    }

    /// The display position of the tab a client is looking at.
    pub fn tab_position_for_client(&self, client_id: ClientId) -> Option<usize> {
        self.get_active_tab(client_id).ok().map(|tab| tab.position)
    }

    /// The tab a client is looking at, as the `<id> <name>` a switch report names it by.
    ///
    /// A client with no active tab - one that has not attached yet - has no answer, and a report
    /// built from it says nothing rather than guessing.
    pub fn tab_summary_for_client(&self, client_id: ClientId) -> Option<String> {
        self.get_active_tab(client_id)
            .ok()
            .map(|tab| format!("{} {}", tab.id, tab.name))
    }

    /// A pane as the `<pane_id> <handle>` a jump report names it by.
    ///
    /// The id comes first for the same reason it does in a tab summary: one field split reads it.
    /// The handle follows because that is the word a human types to come back here.
    pub fn pane_summary(&self, pane_id: PaneId) -> String {
        let printed_id = match pane_id {
            PaneId::Terminal(id) => format!("terminal_{}", id),
            PaneId::Plugin(id) => format!("plugin_{}", id),
        };
        match self.get_pane_info(pane_id) {
            Some(pane_info) if !pane_info.handle.is_empty() => {
                format!("{} {}", printed_id, pane_info.handle)
            },
            _ => printed_id,
        }
    }

    /// The pane a client is focused on, in the tab it is looking at.
    ///
    /// A client that is looking at nothing - a transient CLI connection that never attached - is
    /// answered for by an attached client instead, the same fallback a tab switch already makes.
    /// The alternative is a `from:` that goes missing precisely when a script asked from outside a
    /// pane, which is when it is most wanted.
    pub fn pane_summary_for_client(&self, client_id: ClientId) -> Option<String> {
        let client_id = if self.active_tab_ids.contains_key(&client_id) {
            client_id
        } else {
            *self.active_tab_ids.keys().next()?
        };
        self.get_active_pane_id(&client_id)
            .map(|pane_id| self.pane_summary(pane_id))
    }

    pub fn get_client_input_mode(&self, client_id: ClientId) -> Option<InputMode> {
        self.get_active_tab(client_id)
            .ok()
            .and_then(|tab| tab.get_client_input_mode(client_id))
    }

    pub fn get_first_client_id(&self) -> Option<ClientId> {
        self.active_tab_ids.keys().next().copied()
    }

    pub fn has_no_client_to_act_for(&self, client_id: ClientId) -> bool {
        self.get_active_tab(client_id).is_err() && self.get_first_client_id().is_none()
    }

    pub fn report_no_client_to_act_for(
        &self,
        client_id: ClientId,
        message: String,
        completion_tx: Option<NotificationEnd>,
    ) {
        log::error!("{}", &message);
        let _ = self.bus.senders.send_to_server(ServerInstruction::LogError(
            vec![message],
            client_id,
            completion_tx,
        ));
    }

    /// Returns an immutable reference to this [`Screen`]'s previous active [`Tab`].
    /// Consumes the last entry in tab history.
    pub fn get_previous_tab(&mut self, client_id: ClientId) -> Result<Option<&Tab>> {
        Ok(
            match self
                .tab_history
                .get_mut(&client_id)
                .with_context(|| {
                    format!("failed to retrieve tab history for client {client_id:?}")
                })?
                .pop()
            {
                Some(tab) => self.tabs.get(&tab),
                None => None,
            },
        )
    }

    /// Returns a mutable reference to this [`Screen`]'s active [`Tab`].
    pub fn get_active_tab_mut(&mut self, client_id: ClientId) -> Result<&mut Tab> {
        match self.active_tab_ids.get(&client_id) {
            Some(tab) => self
                .tabs
                .get_mut(tab)
                .ok_or_else(|| anyhow!("active tab {} does not exist", tab)),
            None => Err(anyhow!("active tab not found for client {:?}", client_id)),
        }
    }

    /// Returns a mutable reference to this [`Screen`]'s indexed [`Tab`].
    pub fn get_indexed_tab_mut(&mut self, tab_index: usize) -> Option<&mut Tab> {
        self.get_tabs_mut().get_mut(&tab_index)
    }

    pub fn host_terminal_focus_changed(&mut self, client_id: ClientId, focused: bool) {
        let was_focused = self.client_host_is_focused(&client_id);
        self.client_host_focused.insert(client_id, focused);
        if was_focused == focused {
            return;
        }
        self.sync_attention_visibility();
        let Some(pane_id) = self.get_active_pane_id(&client_id) else {
            return;
        };
        if self.pane_is_held_focused_by_another_client(&client_id, pane_id) {
            return;
        }
        if let Ok(tab) = self.get_active_tab_mut(client_id) {
            tab.send_host_focus_event_to_pane(pane_id, focused);
        }
    }

    fn pane_is_held_focused_by_another_client(
        &self,
        client_id: &ClientId,
        pane_id: PaneId,
    ) -> bool {
        self.active_tab_ids
            .keys()
            .filter(|other_client_id| {
                *other_client_id != client_id && !self.watcher_clients.contains_key(other_client_id)
            })
            .any(|other_client_id| {
                self.client_host_is_focused(other_client_id)
                    && self.get_active_pane_id(other_client_id) == Some(pane_id)
            })
    }

    pub(crate) fn client_host_is_focused(&self, client_id: &ClientId) -> bool {
        self.client_host_focused
            .get(client_id)
            .copied()
            .unwrap_or(true)
    }

    /// The fork's `list-clients --json` reads `rootshell_pane` from here; see `rootshell_pane_of`.
    pub fn set_client_host_terminal_env(
        &mut self,
        client_id: ClientId,
        host_terminal_env: BTreeMap<String, String>,
    ) {
        self.client_notification_protocols.insert(
            client_id,
            NotificationProtocol::resolve(self.host_notification_protocol, &host_terminal_env),
        );
        self.client_host_terminal_env
            .insert(client_id, host_terminal_env);
        let remote = self.client_location(client_id);
        self.ensure_client_keybinds(client_id);
        let mode_info = self
            .mode_info
            .entry(client_id)
            .or_insert_with(|| self.default_mode_info.clone());
        let updated = if mode_info.remote_client != remote {
            mode_info.remote_client = remote;
            Some(mode_info.clone())
        } else {
            None
        };
        if let Some(mode_info) = updated {
            for tab in self.tabs.values_mut() {
                tab.change_mode_info(mode_info.clone(), client_id);
                let _ = tab.update_input_modes();
            }
        }
    }

    pub fn set_host_notification_protocol(
        &mut self,
        host_notification_protocol: HostNotificationProtocol,
    ) {
        self.host_notification_protocol = host_notification_protocol;
        let client_ids: Vec<ClientId> = self.client_host_terminal_env.keys().copied().collect();
        for client_id in client_ids {
            let host_terminal_env = self
                .client_host_terminal_env
                .get(&client_id)
                .cloned()
                .unwrap_or_default();
            self.client_notification_protocols.insert(
                client_id,
                NotificationProtocol::resolve(host_notification_protocol, &host_terminal_env),
            );
        }
    }

    fn notification_protocol_for_client(&self, client_id: &ClientId) -> NotificationProtocol {
        self.client_notification_protocols
            .get(client_id)
            .copied()
            .unwrap_or_else(|| {
                NotificationProtocol::resolve(self.host_notification_protocol, &BTreeMap::new())
            })
    }

    /// fork addition: sends each client the `OSC 9;4` progress of the pane it has focused, when
    /// that pane reported, or when the client's focus moved to another pane or tab. Returns
    /// whether anything was added to `output`.
    fn sync_progress_to_clients(&mut self, output: &mut Output) -> bool {
        let mut sent = false;
        for (client_id, tab_index) in &self.active_tab_ids {
            if self.watcher_clients.contains_key(client_id) {
                continue;
            }
            let focused = self
                .tabs
                .get(tab_index)
                .and_then(|tab| tab.get_active_pane_id(*client_id));
            let (progress, seq) = focused
                .and_then(|pane_id| {
                    self.tabs
                        .get(tab_index)
                        .and_then(|tab| tab.get_pane_with_id(pane_id))
                })
                .map(|pane| pane.progress())
                .unwrap_or((None, 0));
            let client_progress = self.client_progress.entry(*client_id).or_default();
            if let Some(raw) = client_progress.update(focused, progress, seq) {
                output.add_post_vte_instruction_to_multiple_clients(
                    std::iter::once(*client_id),
                    &raw,
                );
                sent = true;
            }
        }
        sent
    }

    fn forward_desktop_notifications(
        &mut self,
        notifications: Vec<PendingNotification>,
        pane_id: u32,
    ) {
        let all_clients: Vec<ClientId> = self.connected_clients.borrow().keys().copied().collect();
        if all_clients.is_empty() || notifications.is_empty() {
            return;
        }
        let mut emitted_anything = false;
        for client_id in &all_clients {
            let protocol = self.notification_protocol_for_client(client_id);
            for notification in &notifications {
                let raw = match (protocol, notification) {
                    (
                        NotificationProtocol::Osc99,
                        PendingNotification::Osc99 {
                            payload,
                            terminator,
                            wants_report,
                            ..
                        },
                    ) => {
                        let (metadata, rest) = match payload.find(';') {
                            Some(idx) => (
                                payload.get(..idx).unwrap_or_default(),
                                payload.get(idx..).unwrap_or_default(),
                            ),
                            None => (payload.as_str(), ""),
                        };
                        let namespaced_metadata =
                            namespace_notification_id(metadata, pane_id, *wants_report);
                        Some(format!(
                            "\u{1b}]99;{}{}{}",
                            namespaced_metadata, rest, terminator
                        ))
                    },
                    (_, PendingNotification::Osc99 { display, .. }) => display
                        .as_ref()
                        .and_then(|(title, body)| protocol.render(title, body)),
                    _ => {
                        let (title, body) = notification.title_and_body();
                        protocol.render(&title, &body)
                    },
                };
                if let Some(raw) = raw {
                    emitted_anything = true;
                    self.queue_vte_instruction_for_clients(vec![*client_id], raw);
                }
            }
        }
        if !emitted_anything {
            return;
        }
        let _ = self.render(None);
    }

    /// Clear bell notification for the currently focused pane of the given client.
    /// Also cancels any running flash jobs if applicable.
    pub fn clear_bell_for_focused_pane(&mut self, client_id: ClientId) {
        let tab_id_and_pane_id: Option<(usize, PaneId)> =
            self.get_active_tab_mut(client_id).ok().and_then(|tab| {
                tab.get_active_pane_id(client_id)
                    .map(|pane_id| (tab.id, pane_id))
            });
        if let Some((tab_id, focused_pane_id)) = tab_id_and_pane_id {
            self.clear_bell_on_focus(tab_id, focused_pane_id, client_id);
        }
    }

    /// Clear bell notification for a specific pane ID in the given client's active tab.
    pub fn clear_bell_for_pane_id(&mut self, pane_id: PaneId, client_id: ClientId) {
        let tab_id: Option<usize> = self.get_active_tab_mut(client_id).ok().map(|tab| tab.id);
        if let Some(tab_id) = tab_id {
            self.clear_bell_on_focus(tab_id, pane_id, client_id);
        }
    }

    /// The bell of a pane the client just focused: cleared right away, or - when
    /// `bell_clear_delay_ms` is set - left alone until the pane has been focused for the
    /// configured dwell.
    fn clear_bell_on_focus(&mut self, tab_id: usize, pane_id: PaneId, client_id: ClientId) {
        if !self.bell_dwell.is_delayed() {
            self.clear_pane_bell(tab_id, pane_id);
            return;
        }
        self.bell_dwell
            .record_focus(client_id, pane_id, Instant::now());
        let has_pending_bell = self
            .tabs
            .get(&tab_id)
            .map_or(false, |tab| tab.panes_with_pending_bell.contains(&pane_id));
        if has_pending_bell {
            self.schedule_bell_clear(pane_id);
        }
    }

    /// Asks for a `ClearBellAfterDwell` one dwell from now. The decision is taken when it
    /// arrives, so a job that is overtaken by a refocus or a new ring is a no-op.
    fn schedule_bell_clear(&self, pane_id: PaneId) {
        let _ = self
            .bus
            .senders
            .send_to_background_jobs(BackgroundJob::ClearPaneBellAfterDwell(
                pane_id,
                self.bell_dwell.delay_ms(),
            ));
    }

    /// A scheduled clear came due: clear the bell only if the pane has really dwelled focused.
    pub fn clear_bell_after_dwell(&mut self, pane_id: PaneId) {
        if !self.bell_dwell.may_clear(pane_id, Instant::now()) {
            return;
        }
        let tab_id = self
            .tabs
            .values()
            .find(|tab| tab.panes_with_pending_bell.contains(&pane_id))
            .map(|tab| tab.id);
        if let Some(tab_id) = tab_id {
            self.clear_pane_bell(tab_id, pane_id);
        }
    }

    /// Clears the pending bell of a pane and stops the flashing that goes with it.
    fn clear_pane_bell(&mut self, tab_id: usize, pane_id: PaneId) {
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            if tab.panes_with_pending_bell.contains(&pane_id) {
                let tab_had_bell = tab.tab_has_pending_bell;
                tab.clear_bell_notification_for_pane(pane_id);
                let tab_bell_now_cleared = tab_had_bell && !tab.tab_has_pending_bell;
                self.bell_dwell.forget_pane(pane_id);
                let _ = self
                    .bus
                    .senders
                    .send_to_background_jobs(BackgroundJob::StopFlashPaneBell(vec![pane_id]));
                if tab_bell_now_cleared {
                    let _ = self
                        .bus
                        .senders
                        .send_to_background_jobs(BackgroundJob::StopFlashTabBell(tab_id));
                }
            }
        }
    }

    pub fn show_floating_panes_in_tab(
        &mut self,
        client_id: ClientId,
        tab_id: Option<usize>,
        completion: Option<NotificationEnd>,
    ) -> Result<()> {
        let tab = match tab_id {
            Some(id) => self.tabs.get_mut(&id),
            None => self.get_active_tab_mut(client_id).ok(),
        };
        match tab {
            None => {
                let mut completion = completion;
                if let Some(c) = completion.as_mut() {
                    c.set_exit_status(1);
                    c.set_error_message("Tab not found".to_string());
                }
                drop(completion);
            },
            Some(tab) => tab.show_floating_panes_atomic(completion),
        }
        Ok(())
    }

    pub fn hide_floating_panes_in_tab(
        &mut self,
        client_id: ClientId,
        tab_id: Option<usize>,
        completion: Option<NotificationEnd>,
    ) -> Result<()> {
        let tab = match tab_id {
            Some(id) => self.tabs.get_mut(&id),
            None => self.get_active_tab_mut(client_id).ok(),
        };
        match tab {
            None => {
                let mut completion = completion;
                if let Some(c) = completion.as_mut() {
                    c.set_exit_status(1);
                    c.set_error_message("Tab not found".to_string());
                }
                drop(completion);
            },
            Some(tab) => tab.hide_floating_panes_atomic(completion),
        }
        Ok(())
    }

    pub fn are_floating_panes_visible_in_tab(
        &self,
        client_id: ClientId,
        tab_id: Option<usize>,
        completion: Option<NotificationEnd>,
    ) -> Result<()> {
        let tab = match tab_id {
            Some(id) => self.tabs.get(&id),
            None => self.get_active_tab(client_id).ok(),
        };
        let mut completion = completion;
        match tab {
            None => {
                if let Some(c) = completion.as_mut() {
                    c.set_error_message("Tab not found".to_string());
                }
            },
            Some(tab) => {
                // a question answers on stdout whichever way it comes out: `false` is the answer,
                // not a failure to answer, so it does not travel as an error message and does not
                // become the exit code an error message turns into
                if let Some(c) = completion.as_mut() {
                    c.set_stdout_message(format!("visible: {}", tab.are_floating_panes_visible()));
                }
            },
        }
        drop(completion);
        Ok(())
    }

    /// Creates a new [`Tab`] in this [`Screen`]
    pub fn new_tab(
        &mut self,
        tab_id: usize,
        swap_layouts: (Vec<SwapTiledLayout>, Vec<SwapFloatingLayout>),
        tab_name: Option<String>,
        client_id: Option<ClientId>,
    ) -> Result<()> {
        let err_context = || format!("failed to create new tab for client {client_id:?}",);

        let client_id = client_id.map(|client_id| {
            if self.get_active_tab(client_id).is_ok() {
                client_id
            } else if let Some(first_client_id) = self.get_first_client_id() {
                first_client_id
            } else {
                client_id
            }
        });

        let tab_name = tab_name.unwrap_or_else(|| String::new());

        let position = self.tabs.len();
        let tab_size = self.size_for_client(client_id);
        let mut tab = Tab::new(
            tab_id,
            position,
            tab_name,
            tab_size,
            self.character_cell_size.clone(),
            self.stacked_resize.clone(),
            self.stacked_pane_list.clone(),
            self.stacked_pane_list_orientation,
            self.default_floating_size.clone(),
            self.input_while_scrolled.clone(),
            self.command_pane_on_clean_exit.clone(),
            self.sixel_image_store.clone(),
            self.kitty_image_store.clone(),
            self.bus
                .os_input
                .as_ref()
                .with_context(err_context)?
                .clone(),
            self.bus.senders.clone(),
            self.max_panes,
            self.style,
            self.default_mode_info.clone(),
            self.pane_frame_style,
            self.auto_layout,
            self.connected_clients.clone(),
            self.client_display_slots.clone(),
            self.session_is_mirrored,
            client_id,
            self.copy_options.clone(),
            self.terminal_emulator_colors.clone(),
            self.terminal_emulator_color_codes.clone(),
            swap_layouts,
            self.default_shell.clone(),
            self.debug,
            self.arrow_fonts,
            self.styled_underlines,
            self.osc8_hyperlinks,
            self.explicitly_disable_kitty_keyboard_protocol,
            self.default_editor.clone(),
            self.web_clients_allowed,
            self.web_sharing,
            self.current_pane_group.clone(),
            self.currently_marking_pane_group.clone(),
            self.advanced_mouse_actions,
            self.mouse_scroll_resize,
            self.mouse_hover_effects,
            self.mouse_hover_tips,
            self.focus_follows_mouse,
            self.mouse_click_through,
            self.web_server_ip,
            self.web_server_port,
        );
        for (client_id, mode_info) in &self.mode_info {
            tab.change_mode_info(mode_info.clone(), *client_id);
        }
        for dimmed_client_id in &self.dimmed_clients {
            tab.set_client_dimmed(*dimmed_client_id, true);
        }
        if let Some(aggregate) = self.kitty_host_support_aggregate() {
            tab.update_kitty_host_support(aggregate);
        }
        if let Some(aggregate) = self.sixel_host_support_aggregate() {
            tab.update_sixel_host_support(aggregate);
        }
        tab.update_selection_options(self.osc133_command_selection, self.word_separators.clone());
        tab.update_context_menu_enabled(self.context_menu_enabled);
        tab.update_grapheme_clusters(self.grapheme_clusters);
        tab.set_live_views(self.live_views.clone());
        self.tabs.insert(tab_id, tab);
        Ok(())
    }
    pub fn apply_layout(
        &mut self,
        layout: TiledPaneLayout,
        floating_panes_layout: Vec<FloatingPaneLayout>,
        new_terminal_ids: Vec<(u32, HoldForCommand)>,
        new_floating_terminal_ids: Vec<(u32, HoldForCommand)>,
        new_plugin_ids: HashMap<RunPluginOrAlias, Vec<u32>>,
        tab_id: usize,
        should_change_client_focus: bool,
        client_id_and_is_web_client: (ClientId, bool),
        blocking_terminal: Option<(u32, NotificationEnd)>,
    ) -> Result<()> {
        if self.tabs.get(&tab_id).is_none() {
            // TODO: we should prevent this situation with a UI - eg. cannot close tabs with a
            // pending state
            log::error!("Tab with index {tab_id} not found. Cannot apply layout!");
            let blocking_terminal_id = blocking_terminal.as_ref().map(|(id, _)| *id);
            for (terminal_id, _) in new_terminal_ids
                .iter()
                .chain(new_floating_terminal_ids.iter())
            {
                if Some(*terminal_id) == blocking_terminal_id {
                    continue;
                }
                self.close_pane_that_was_not_created_without_reporting(
                    PaneId::Terminal(*terminal_id),
                    None,
                    PaneNotCreatedReason::TabNotFound,
                );
            }
            for plugin_id in new_plugin_ids.values().flatten() {
                self.close_pane_that_was_not_created_without_reporting(
                    PaneId::Plugin(*plugin_id),
                    None,
                    PaneNotCreatedReason::TabNotFound,
                );
            }
            if let Some((blocking_terminal_id, notification_end)) = blocking_terminal {
                self.close_pane_that_was_not_created_without_reporting(
                    PaneId::Terminal(blocking_terminal_id),
                    Some(notification_end),
                    PaneNotCreatedReason::TabNotFound,
                );
            }
            return Ok(());
        }
        let (client_id, mut is_web_client) = client_id_and_is_web_client;
        let client_id = if self.get_active_tab(client_id).is_ok() {
            if let Some(connected_client_is_web_client) =
                self.connected_clients.borrow().get(&client_id)
            {
                is_web_client = *connected_client_is_web_client;
            }
            client_id
        } else if let Some(first_client_id) = self.get_first_client_id() {
            if let Some(first_client_is_web_client) =
                self.connected_clients.borrow().get(&first_client_id)
            {
                is_web_client = *first_client_is_web_client;
            }
            first_client_id
        } else {
            client_id
        };
        let err_context = || format!("failed to apply layout for tab {tab_id:?}",);

        let passthrough_affected_client_ids: Vec<ClientId> = if should_change_client_focus {
            if self.session_is_mirrored {
                self.connected_clients
                    .borrow()
                    .iter()
                    .map(|(c, _i)| *c)
                    .collect()
            } else {
                vec![client_id]
            }
        } else {
            vec![]
        };
        let passthrough_old_focused_panes: Vec<(ClientId, Option<PaneId>)> =
            passthrough_affected_client_ids
                .iter()
                .map(|c| (*c, self.get_active_pane_id(c)))
                .collect();
        let mut vacated_tab_ids: Vec<usize> = passthrough_affected_client_ids
            .iter()
            .filter_map(|affected_client_id| self.active_tab_ids.get(affected_client_id).copied())
            .filter(|vacated_tab_id| *vacated_tab_id != tab_id)
            .collect();
        vacated_tab_ids.sort_unstable();
        vacated_tab_ids.dedup();

        // move the relevant clients out of the current tab and place them in the new one
        let drained_clients = if should_change_client_focus {
            if self.session_is_mirrored {
                let client_mode_infos_in_source_tab = if let Ok(active_tab) =
                    self.get_active_tab_mut(client_id)
                {
                    let client_mode_infos_in_source_tab = active_tab.drain_connected_clients(None);
                    if active_tab.has_no_connected_clients() {
                        active_tab
                            .visible(false)
                            .with_context(err_context)
                            .non_fatal();
                    }
                    Some(client_mode_infos_in_source_tab)
                } else {
                    None
                };
                let all_connected_clients: Vec<ClientId> = self
                    .connected_clients
                    .borrow()
                    .iter()
                    .map(|(c, _i)| *c)
                    .collect();
                for client_id in all_connected_clients {
                    self.update_client_tab_focus(client_id, tab_id);
                }
                client_mode_infos_in_source_tab
            } else if let Ok(active_tab) = self.get_active_tab_mut(client_id) {
                let client_mode_info_in_source_tab =
                    active_tab.drain_connected_clients(Some(vec![client_id]));
                if active_tab.has_no_connected_clients() {
                    active_tab
                        .visible(false)
                        .with_context(err_context)
                        .non_fatal();
                }
                self.update_client_tab_focus(client_id, tab_id);
                Some(client_mode_info_in_source_tab)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(drained) = &drained_clients {
            let drained: Vec<ClientId> = drained.iter().map(|(client_id, _)| *client_id).collect();
            self.clear_input_guards_on_drain(&drained);
        }

        if !self.active_tab_ids.contains_key(&client_id) {
            self.connected_clients
                .borrow_mut()
                .insert(client_id, is_web_client);
        }

        // apply the layout to the new tab
        self.tabs
            .get_mut(&tab_id)
            .context("couldn't find tab with index {tab_id}")
            .and_then(|tab| {
                tab.apply_layout(
                    layout,
                    floating_panes_layout,
                    new_terminal_ids,
                    new_floating_terminal_ids,
                    new_plugin_ids,
                    client_id,
                    blocking_terminal,
                )?;
                if let Some(drained_clients) = drained_clients {
                    tab.visible(true)?;
                    tab.add_multiple_clients(drained_clients)?;
                }
                tab.update_input_modes()?;
                let tab_size = tab.size;
                tab.resize_whole_tab(tab_size).with_context(err_context)?;
                tab.set_force_render();
                Ok(())
            })
            .with_context(err_context)?;

        let client_has_since_disconnected = self.recently_disconnected_clients.contains(&client_id);
        if !self.active_tab_ids.contains_key(&client_id) && !client_has_since_disconnected {
            self.add_client(client_id, is_web_client)
                .with_context(err_context)?;
        }

        self.recompute_tab_size(tab_id).with_context(err_context)?;
        for vacated_tab_id in vacated_tab_ids {
            self.recompute_tab_size(vacated_tab_id)
                .with_context(err_context)?;
        }

        for (affected_client_id, old_pane_id) in passthrough_old_focused_panes {
            let new_pane_id = self.get_active_pane_id(&affected_client_id);
            if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                self.report_key_passthrough_state(affected_client_id, old, new);
            }
        }

        self.log_and_report_session_state()
            .and_then(|_| self.render(None))
            .with_context(err_context)
    }

    pub fn add_client(&mut self, client_id: ClientId, is_web_client: bool) -> Result<()> {
        let err_context = |tab_index| {
            format!("failed to attach client {client_id} to tab with index {tab_index}")
        };

        let followed_client_is_gone = self
            .followed_client_id
            .map(|followed_client_id| {
                !self
                    .connected_clients
                    .borrow()
                    .contains_key(&followed_client_id)
            })
            .unwrap_or(true);
        if followed_client_is_gone && !self.watcher_clients.contains_key(&client_id) {
            self.followed_client_id = Some(client_id);
        }

        let mut tab_history = vec![];
        if let Some((_first_client, first_tab_history)) = self.tab_history.iter().next() {
            tab_history = first_tab_history.clone();
        }

        let is_watcher = self.watcher_clients.contains_key(&client_id);
        let attach_to_first_tab_on_tiled_surface = is_web_client && !is_watcher;
        let first_tab_index = self
            .tabs
            .iter()
            .min_by_key(|(_tab_index, tab)| tab.position)
            .map(|(tab_index, _tab)| *tab_index);

        let tab_index = if let Some(first_tab_index) =
            first_tab_index.filter(|_| attach_to_first_tab_on_tiled_surface)
        {
            first_tab_index
        } else if let Some((_first_client, first_active_tab_index)) =
            self.active_tab_ids.iter().next()
        {
            *first_active_tab_index
        } else if self.tabs.contains_key(&self.global_last_active_tab_id) {
            self.global_last_active_tab_id
        } else if self.tabs.contains_key(&0) {
            0
        } else if let Some(tab_index) = self.tabs.keys().next() {
            tab_index.to_owned()
        } else {
            bail!("Can't find a valid tab to attach client to!");
        };

        self.recently_disconnected_clients
            .retain(|disconnected| *disconnected != client_id);
        self.active_tab_ids.insert(client_id, tab_index);
        self.release_kitty_host_state(client_id);
        self.connected_clients
            .borrow_mut()
            .insert(client_id, is_web_client);
        self.assign_display_slot(client_id);
        if is_web_client {
            self.kitty_host_capabilities
                .borrow_mut()
                .entry(client_id)
                .or_default();
            self.kitty_local_media
                .borrow_mut()
                .entry(client_id)
                .or_insert(false);
            self.push_kitty_host_support_to_tabs();
            self.sixel_host_capabilities
                .borrow_mut()
                .entry(client_id)
                .or_insert(false);
            self.push_sixel_host_support_to_tabs();
        }
        self.tab_history.insert(client_id, tab_history);
        let mut client_mode_info = self
            .mode_info
            .get(&client_id)
            .cloned()
            .unwrap_or_else(|| self.default_mode_info.clone());
        client_mode_info.remote_client = self.client_location(client_id);
        let tab = self
            .tabs
            .get_mut(&tab_index)
            .with_context(|| err_context(tab_index))?;
        let tab_was_empty = tab.has_no_connected_clients();
        tab.add_client(client_id, Some(client_mode_info))
            .with_context(|| err_context(tab_index))?;
        if tab_was_empty {
            tab.visible(true).with_context(|| err_context(tab_index))?;
        }
        if attach_to_first_tab_on_tiled_surface && tab.are_floating_panes_visible() {
            tab.hide_floating_panes();
        }
        self.recompute_tab_size(tab_index)
            .with_context(|| err_context(tab_index))?;
        if !self.nested_ancestry.is_empty() || !self.host_descend_keys.is_empty() {
            self.update_all_clients_nesting_mode_info();
        }
        if let Some(mode) = self.host_terminal_theme_mode {
            let _ =
                self.bus
                    .senders
                    .send_to_server(ServerInstruction::HostTerminalThemeModeChanged(
                        Some(client_id),
                        mode,
                    ));
        }
        Ok(())
    }

    pub fn remove_client(&mut self, client_id: ClientId) -> Result<()> {
        let err_context = || format!("failed to remove client {client_id}");
        if !self.recently_disconnected_clients.contains(&client_id) {
            if self.recently_disconnected_clients.len() >= RECENTLY_DISCONNECTED_CLIENTS_LIMIT {
                self.recently_disconnected_clients.pop_front();
            }
            self.recently_disconnected_clients.push_back(client_id);
        }

        // fork: the pty thread forgets where this client was, so its next attach is a first look
        let _ = self
            .bus
            .senders
            .send_to_pty(PtyInstruction::UpdateActivePane(None, client_id));
        self.set_client_dimmed(client_id, false, None);
        self.close_popup_for_client(client_id);
        self.rename_pane_targets.remove(&client_id);
        self.rename_tab_targets.remove(&client_id);
        self.session_rename_drafts.remove(&client_id);
        self.context_menu_configs.remove(&client_id);
        self.client_mousebinds.remove(&client_id);
        self.last_client_input.remove(&client_id);
        self.last_mouse_positions.remove(&client_id);
        let passthrough_panes: Vec<PaneId> = self
            .nested_guest_choices
            .iter()
            .filter(|((choice_client_id, _), choice)| {
                *choice_client_id == client_id && choice.enters_passthrough()
            })
            .map(|((_, choice_pane_id), _)| *choice_pane_id)
            .collect();
        for pane_id in passthrough_panes {
            let _ = self
                .bus
                .senders
                .send_to_server(ServerInstruction::KeyPassthroughChanged(
                    client_id, pane_id, pane_id, false, None, true,
                ));
        }
        self.nested_guest_choices
            .retain(|(choice_client_id, _), _| *choice_client_id != client_id);
        for tab in self.tabs.values_mut() {
            tab.clear_guest_modal_for_client_on_all_panes(client_id);
            tab.clear_guest_choice_indicator_for_client_on_all_panes(client_id);
        }
        self.withdraw_close_prompt(client_id);

        // If the followed client disconnected, find the next regular client
        if Some(client_id) == self.followed_client_id {
            // Try to find another regular (non-watcher) client
            self.followed_client_id = self
                .connected_clients
                .borrow()
                .keys()
                .copied()
                .find(|id| !self.watcher_clients.contains_key(id) && id != &client_id);

            // If no regular client remains but we have watchers, keep the old followed_client_id
            // for terminal rendering (plugins will use their last state)
            if self.followed_client_id.is_none() && !self.watcher_clients.is_empty() {
                self.followed_client_id = Some(client_id); // Keep the disconnected client's ID
            }
        }

        if let Some(prefs) = self.mobile_web_prefs.remove(&client_id) {
            if let Some(pane_id) = prefs.fullscreened_pane {
                self.unset_pane_no_ui_fullscreen(pane_id);
            }
        }

        for tab in self.tabs.values_mut() {
            tab.remove_client(client_id);
            if tab.has_no_connected_clients() {
                tab.visible(false).with_context(err_context)?;
            }
        }

        let previously_active_tab_id = self.active_tab_ids.get(&client_id).copied();
        if let Some(prev_tab_id) = previously_active_tab_id {
            self.global_last_active_tab_id = prev_tab_id;
            self.active_tab_ids.remove(&client_id);
        }
        if self.tab_history.contains_key(&client_id) {
            self.tab_history.remove(&client_id);
        }
        self.connected_clients.borrow_mut().remove(&client_id);
        self.release_kitty_host_state(client_id);
        self.kitty_local_media.borrow_mut().remove(&client_id);
        let removed_kitty_capability = self
            .kitty_host_capabilities
            .borrow_mut()
            .remove(&client_id)
            .is_some();
        if removed_kitty_capability {
            self.push_kitty_host_support_to_tabs();
        }
        let removed_sixel_capability = self
            .sixel_host_capabilities
            .borrow_mut()
            .remove(&client_id)
            .is_some();
        if removed_sixel_capability {
            self.push_sixel_host_support_to_tabs();
        }
        self.client_sizes.remove(&client_id);
        self.client_display_slots.borrow_mut().remove(&client_id);
        self.release_structured_render_state(client_id);
        self.pane_render_subscribers.remove(&client_id);
        self.event_subscribers.remove(&client_id);
        // fork: a background plugin's subscription outlives the client it was loaded with - that
        // id only addresses the instance, and a detached session is where it is needed most. It
        // goes when the plugin does (`RemoveBackgroundPluginSubscriptions`)
        self.last_forwarded_osc7.remove(&client_id);
        self.drop_session_event_stream(client_id);
        self.client_host_focused.remove(&client_id);
        self.client_notification_protocols.remove(&client_id);
        self.client_progress.remove(&client_id);
        self.client_host_terminal_env.remove(&client_id);
        self.revert_fit_disabled_without_reference_client()
            .with_context(err_context)?;
        if let Some(prev_tab_id) = previously_active_tab_id {
            self.recompute_tab_size(prev_tab_id)
                .with_context(err_context)?;
        }
        self.mode_info.remove(&client_id);
        self.client_keybinds.remove(&client_id);
        self.held_keybinds_requests.remove(&client_id);
        self.pending_keybinds_requests.retain(|_, pending| {
            !matches!(pending.reply_to, KeybindsReplyTo::Host { client_id: host_client_id, .. } if host_client_id == client_id)
        });
        if self.nested_via_client_id == Some(client_id) {
            self.host_capabilities = vec![];
            self.last_reported_upward = None;
            self.nested_via_client_id = None;
            self.nested_ancestry = vec![];
            self.host_descended = false;
            self.host_descend_keys = vec![];
            self.update_all_clients_nesting_mode_info();
            self.broadcast_ancestry_update_to_guests();
        }
        self.log_and_report_session_state().non_fatal();
        Ok(())
    }

    pub(crate) fn sync_plugin_visibility(&mut self) {
        let mut present = HashSet::new();
        let mut shown = HashSet::new();
        for tab in self.tabs.values() {
            present.extend(tab.all_plugin_ids());
            shown.extend(tab.shown_plugin_ids());
        }
        let mut updates = vec![];
        for plugin_id in &present {
            let is_shown = shown.contains(plugin_id);
            let was_hidden = self.hidden_plugins.contains(plugin_id);
            if is_shown == was_hidden {
                updates.push((Some(*plugin_id), None, Event::Visible(is_shown)));
            }
        }
        self.hidden_plugins = present.difference(&shown).copied().collect();
        if updates.is_empty() {
            return;
        }
        self.bus
            .senders
            .send_to_plugin(PluginInstruction::Update(updates))
            .context("failed to update plugin visibility")
            .non_fatal();
    }

    pub fn add_watcher_client(&mut self, client_id: ClientId) -> Result<()> {
        // Initialize with a default size - will be updated when we receive the actual size
        let default_size = Size { rows: 24, cols: 80 }; // Reasonable default
        self.watcher_clients
            .insert(client_id, WatcherState::new(default_size));

        // Force a full render for the new watcher
        // This ensures they get complete state, not just delta
        self.render(None)?;

        Ok(())
    }

    pub fn remove_watcher_client(&mut self, client_id: ClientId) {
        self.watcher_clients.remove(&client_id);
        self.release_structured_render_state(client_id);
    }

    pub fn set_followed_client(&mut self, client_id: ClientId) -> Result<()> {
        self.followed_client_id = Some(client_id);
        // Trigger re-render with new followed client
        self.render(None)?;
        Ok(())
    }

    pub fn set_watcher_size(&mut self, client_id: ClientId, size: Size) {
        // Update size if this client is a watcher
        if let Some(watcher_state) = self.watcher_clients.get_mut(&client_id) {
            watcher_state.set_size(size);
            watcher_state.set_force_render();
        }
    }

    pub fn generate_and_report_tab_state(&mut self) -> Result<Vec<TabInfo>> {
        let mut plugin_updates = vec![];
        let mut tab_infos_for_screen_state = BTreeMap::new();
        for tab in self.tabs.values() {
            let all_focused_clients: Vec<ClientId> = self
                .active_tab_ids
                .iter()
                .filter(|(_c_id, tab_position)| **tab_position == tab.id)
                .map(|(c_id, _)| c_id)
                .copied()
                .collect();
            let (active_swap_layout_name, is_swap_layout_dirty) = tab.swap_layout_info();
            let tab_viewport = tab.get_viewport();
            let tab_display_area = tab.get_display_area();
            let selectable_tiled_panes_count = tab.get_selectable_tiled_panes_count();
            let selectable_floating_panes_count = tab.get_selectable_floating_panes_count();
            let tab_info_for_screen = TabInfo {
                position: tab.position,
                name: tab.name.clone(),
                active: self.active_tab_ids.values().any(|i| i == &tab.id),
                panes_to_hide: tab.panes_to_hide_count(),
                is_fullscreen_active: tab.is_fullscreen_active(),
                is_sync_panes_active: tab.is_sync_panes_active(),
                are_floating_panes_visible: tab.are_floating_panes_visible(),
                other_focused_client_slots: self.display_slots_of_clients(&all_focused_clients),
                other_focused_clients: all_focused_clients,
                active_swap_layout_name,
                is_swap_layout_dirty,
                viewport_rows: tab_viewport.rows,
                viewport_columns: tab_viewport.cols,
                display_area_rows: tab_display_area.rows,
                display_area_columns: tab_display_area.cols,
                selectable_tiled_panes_count,
                selectable_floating_panes_count,
                tab_id: tab.id,
                has_bell_notification: tab.tab_has_pending_bell
                    && !self.active_tab_ids.values().any(|i| i == &tab.id),
                is_flashing_bell: tab.tab_bell_flash
                    && !self.active_tab_ids.values().any(|i| i == &tab.id),
                attention: self.tab_attention(tab),
            };
            tab_infos_for_screen_state.insert(tab.position, tab_info_for_screen);
        }
        // the tab list itself changed - so every tab's plugins need to hear it, not just the
        // active one's, or the tabs the user is not looking at keep drawing the old list until
        // they are visited (and then visibly correct themselves)
        let tab_structure = self.tab_structure();
        let tab_structure_changed = self
            .last_reported_tab_structure
            .as_ref()
            .map(|last| last != &tab_structure)
            .unwrap_or(true);
        // a report aimed at one plugin reaches no other, so it must not use up a structure change
        // the rest have not heard yet
        if self.state_report_target.is_none() {
            self.last_reported_tab_structure = Some(tab_structure);
        }

        let mut tab_updates_by_client: HashMap<ClientId, Vec<TabInfo>> = HashMap::new();
        for (client_id, active_tab_index) in self.active_tab_ids.iter() {
            let mut plugin_tab_updates = vec![];
            for tab in self.tabs.values() {
                let other_focused_clients: Vec<ClientId> = if self.session_is_mirrored {
                    vec![]
                } else {
                    self.active_tab_ids
                        .iter()
                        .filter(|(c_id, tab_position)| {
                            **tab_position == tab.id && *c_id != client_id
                        })
                        .map(|(c_id, _)| c_id)
                        .copied()
                        .collect()
                };
                let (active_swap_layout_name, is_swap_layout_dirty) = tab.swap_layout_info();
                let tab_viewport = tab.get_viewport();
                let tab_display_area = tab.get_display_area();
                let selectable_tiled_panes_count = tab.get_selectable_tiled_panes_count();
                let selectable_floating_panes_count = tab.get_selectable_floating_panes_count();
                let tab_info_for_plugins = TabInfo {
                    position: tab.position,
                    name: tab
                        .single_pane_tab_name()
                        .unwrap_or_else(|| tab.name.clone()),
                    active: *active_tab_index == tab.id,
                    panes_to_hide: tab.panes_to_hide_count(),
                    is_fullscreen_active: tab.is_fullscreen_active(),
                    is_sync_panes_active: tab.is_sync_panes_active(),
                    are_floating_panes_visible: tab.are_floating_panes_visible(),
                    other_focused_client_slots: self
                        .display_slots_of_clients(&other_focused_clients),
                    other_focused_clients,
                    active_swap_layout_name,
                    is_swap_layout_dirty,
                    viewport_rows: tab_viewport.rows,
                    viewport_columns: tab_viewport.cols,
                    display_area_rows: tab_display_area.rows,
                    display_area_columns: tab_display_area.cols,
                    selectable_tiled_panes_count,
                    selectable_floating_panes_count,
                    tab_id: tab.id,
                    has_bell_notification: tab.tab_has_pending_bell && *active_tab_index != tab.id,
                    is_flashing_bell: tab.tab_bell_flash && *active_tab_index != tab.id,
                    attention: self.tab_attention(tab),
                };
                plugin_tab_updates.push(tab_info_for_plugins);
            }
            plugin_tab_updates.sort_by(|a, b| a.position.cmp(&b.position));
            let target_plugin_ids = if tab_structure_changed {
                self.all_tab_plugin_ids()
            } else {
                self.active_tab_plugin_ids(*client_id)
            };
            for plugin_id in target_plugin_ids {
                plugin_updates.push((
                    Some(plugin_id),
                    Some(*client_id),
                    Event::TabUpdate(plugin_tab_updates.clone()),
                ));
            }
            tab_updates_by_client.insert(*client_id, plugin_tab_updates);
        }
        // Background plugins get one delivery per subscription per change, whether or not any
        // client is attached. A subscription whose client is attached hears exactly that client's
        // payload: a shared plugin instance draws every pane slot (the tab bar too) from the state
        // its background slot hears, so it must agree with what the client's own slots hear. A
        // subscription with no attached client hears the client-independent tab state, so a
        // detached session's background plugin still tracks its tabs.
        //
        // That screen-wide payload is addressed to the plugin's client id, so the addressed client
        // is never one of the "other" focused clients, or the tab bar draws a multiplayer cursor
        // for the only client there is.
        let background_tab_updates: Vec<TabInfo> =
            tab_infos_for_screen_state.values().cloned().collect();
        for (plugin_id, plugin_client_id) in
            self.background_plugin_ids_subscribed_to(EventType::TabUpdate)
        {
            if let Some(client_tab_updates) = tab_updates_by_client.get(&plugin_client_id) {
                plugin_updates.push((
                    Some(plugin_id),
                    Some(plugin_client_id),
                    Event::TabUpdate(client_tab_updates.clone()),
                ));
                continue;
            }
            let tab_updates: Vec<TabInfo> = background_tab_updates
                .iter()
                .cloned()
                .map(|mut tab_info| {
                    if self.session_is_mirrored {
                        tab_info.other_focused_clients.clear();
                    } else {
                        tab_info
                            .other_focused_clients
                            .retain(|c_id| *c_id != plugin_client_id);
                    }
                    tab_info.other_focused_client_slots =
                        self.display_slots_of_clients(&tab_info.other_focused_clients);
                    tab_info
                })
                .collect();
            plugin_updates.push((
                Some(plugin_id),
                Some(plugin_client_id),
                Event::TabUpdate(tab_updates),
            ));
        }
        self.keep_only_state_report_target(&mut plugin_updates);

        self.bus
            .senders
            .send_to_plugin(PluginInstruction::Update(plugin_updates))
            .context("failed to update tabs")?;
        Ok(tab_infos_for_screen_state.values().cloned().collect())
    }
    /// Stamp a pane as having written output now. The wall-clock millisecond is taken here, once,
    /// so every later read of `last_output_at` reports the same value.
    fn record_pane_output(&mut self, pane_id: PaneId) {
        self.pane_output_activity
            .insert(pane_id, PaneOutputStamp::now());
    }
    /// A tab's panes, with the fields only Screen can fill stamped onto them.
    ///
    /// `Tab` knows a pane's geometry and title; it does not know the pid, the cwd, the command or
    /// when the pane last emitted output. Every consumer of `PaneInfo` goes through here so that
    /// none of them has to know that.
    fn pane_infos_for_tab(&self, tab: &Tab) -> Vec<PaneInfo> {
        let mut pane_infos = tab.pane_infos();
        for pane_info in pane_infos.iter_mut() {
            if pane_info.is_plugin {
                continue;
            }
            if let Some(process_info) = self.pane_process_info.get(&pane_info.id) {
                pane_info.pane_pid = process_info.pid;
                pane_info.pane_cwd = process_info
                    .cwd
                    .as_ref()
                    .map(|cwd| cwd.display().to_string());
                pane_info.pane_command = process_info
                    .command
                    .as_ref()
                    .map(|command| command.join(" "));
            }
            pane_info.last_output_at = self
                .pane_output_activity
                .get(&PaneId::Terminal(pane_info.id))
                .and_then(|stamp| stamp.epoch_ms);
        }
        pane_infos
    }
    fn generate_and_report_pane_state(&mut self) -> Result<PaneManifest> {
        let mut pane_manifest = PaneManifest::default();
        for tab in self.tabs.values() {
            let mut pane_infos = self.pane_infos_for_tab(tab);
            self.decorate_pane_infos(&mut pane_infos);
            pane_manifest.panes.insert(tab.position, pane_infos);
        }
        let mut plugin_updates = vec![];
        let client_ids: Vec<ClientId> = self.active_tab_ids.keys().copied().collect();
        for client_id in client_ids {
            let target_plugin_ids = self.active_tab_plugin_ids(client_id);
            for plugin_id in target_plugin_ids {
                plugin_updates.push((
                    Some(plugin_id),
                    Some(client_id),
                    Event::PaneUpdate(pane_manifest.clone()),
                ));
            }
        }
        // Background plugins get the manifest once per change, whether or not any client is
        // attached, rather than once per connected client.
        for (plugin_id, plugin_client_id) in
            self.background_plugin_ids_subscribed_to(EventType::PaneUpdate)
        {
            plugin_updates.push((
                Some(plugin_id),
                Some(plugin_client_id),
                Event::PaneUpdate(pane_manifest.clone()),
            ));
        }
        self.keep_only_state_report_target(&mut plugin_updates);
        if !plugin_updates.is_empty() {
            self.bus
                .senders
                .send_to_plugin(PluginInstruction::Update(plugin_updates))
                .context("failed to update pane state")?;
        }
        // whatever changed the manifest is news for a watch too, and is told at once
        self.look_for_session_events(true);

        Ok(pane_manifest)
    }

    /// While a state report is aimed at one plugin (it just subscribed), drop every update meant
    /// for anyone else: they heard the current state when it last changed.
    fn keep_only_state_report_target(
        &self,
        plugin_updates: &mut Vec<(Option<PluginId>, Option<ClientId>, Event)>,
    ) {
        if let Some((target_plugin_id, target_client_id)) = self.state_report_target {
            plugin_updates.retain(|(plugin_id, client_id, _)| {
                *plugin_id == Some(target_plugin_id) && *client_id == Some(target_client_id)
            });
        }
    }

    fn report_pane_and_tab_state_to_plugin(
        &mut self,
        plugin_id: PluginId,
        client_id: ClientId,
    ) -> Result<()> {
        self.state_report_target = Some((plugin_id, client_id));
        let pane_state = self.generate_and_report_pane_state();
        let tab_state = self.generate_and_report_tab_state();
        self.state_report_target = None;
        pane_state?;
        tab_state?;
        Ok(())
    }

    fn collect_pane_list(&self, show_all: bool) -> Result<ListPanesResponse> {
        fn should_include_pane(pane_info: &PaneInfo, show_all: bool) -> bool {
            pane_info.is_selectable || show_all
        }

        fn create_pane_list_entry(
            mut pane_info: PaneInfo,
            tab: &crate::tab::Tab,
            agent: Option<PaneAgent>,
            last_agent: Option<PaneLastAgent>,
            mailbox: &crate::agent_mail::Mailbox,
        ) -> PaneListEntry {
            // fork: a CLI row reports focus only for a client that is still connected. A
            // detached client's remembered focus is not somebody looking at the pane
            if pane_info.is_focused {
                let pane_id = if pane_info.is_plugin {
                    PaneId::Plugin(pane_info.id)
                } else {
                    PaneId::Terminal(pane_info.id)
                };
                pane_info.is_focused = tab.pane_is_focused_by_connected_client(pane_id);
            }
            // the markers are on the pane's own grid, so this is a lookup by id rather than
            // something `pane_infos_for_tab` could have carried out
            let (command_state, last_command_exit_code, input_since_prompt) = if pane_info.is_plugin
            {
                (None, None, false)
            } else {
                tab.get_pane_with_id(PaneId::Terminal(pane_info.id))
                    .and_then(|pane| {
                        pane.osc133_command_state().map(|(state, exit_code)| {
                            (Some(state), exit_code, pane.input_since_prompt())
                        })
                    })
                    .unwrap_or((None, None, false))
            };
            // fork: a shell that writes no OSC 133 markers still gets a word, from upstream's
            // foreground-process tracker: `running` or `done`, never an exit code. A shell that
            // does write markers keeps the markers' answer, absent included
            let command_state = if command_state.is_none() && !pane_info.is_plugin {
                zellij_utils::data::PaneCommandState::from_tracker(&pane_info.command_state)
            } else {
                command_state
            };
            let program_status = if pane_info.is_plugin {
                None
            } else {
                tab.get_pane_with_id(PaneId::Terminal(pane_info.id))
                    .and_then(|pane| pane.program_status())
            };
            // only beside a state: a shell pane somebody typed into has no state to call stale
            let input_since_state = program_status.is_some()
                && tab
                    .get_pane_with_id(PaneId::Terminal(pane_info.id))
                    .map_or(false, |pane| pane.input_since_state());
            let queued_messages = if pane_info.is_plugin {
                0
            } else {
                mailbox.held_for(&pane_info.handle)
            };
            let prefilled_command = if pane_info.is_plugin {
                None
            } else {
                tab.get_pane_with_id(PaneId::Terminal(pane_info.id))
                    .and_then(|pane| pane.prefilled_command())
            };
            PaneListEntry {
                pane_info,
                tab_position: tab.position,
                tab_name: tab.name.clone(),
                agent,
                last_agent,
                command_state,
                last_command_exit_code,
                program_status,
                input_since_prompt,
                input_since_state,
                prefilled_command,
                queued_messages,
            }
        }

        fn sort_panes_by_tab_and_type(pane_entries: &mut [PaneListEntry]) {
            pane_entries.sort_by_key(|e| (e.tab_position, !e.pane_info.is_plugin, e.pane_info.id));
        }

        let mut pane_entries = Vec::new();

        for tab in self.tabs.values() {
            let mut pane_infos = self.pane_infos_for_tab(tab);
            self.decorate_pane_infos(&mut pane_infos);

            for pane_info in pane_infos {
                if should_include_pane(&pane_info, show_all) {
                    let agent = self.agent_in_pane(&pane_info);
                    // fork: the last agent only for a pane that runs none now
                    let last_agent =
                        (self.detect_agents && agent.is_none() && !pane_info.is_plugin)
                            .then(|| self.last_agents.last_agent(pane_info.id))
                            .flatten();
                    pane_entries.push(create_pane_list_entry(
                        pane_info,
                        tab,
                        agent,
                        last_agent,
                        &self.agent_mail,
                    ));
                }
            }
        }

        sort_panes_by_tab_and_type(&mut pane_entries);
        Ok(pane_entries)
    }

    /// The coding agent running in a pane, if one is.
    ///
    /// Both halves of the answer are already here: the pane's command arrived with the rest of its
    /// process info, and the harness session-id variables were read by the pty tick - but only for
    /// a pane whose command had already matched, so a pane running a shell costs one string
    /// compare and nothing else. A plugin pane has no process and is never an agent.
    fn agent_in_pane(&self, pane_info: &PaneInfo) -> Option<PaneAgent> {
        // `detect_agents false` means the question is not asked, not that half of it is skipped.
        // The pty tick stops reading identity variables; this stops the match that would report a
        // harness without one, so `list-agents` prints nothing and no pane carries an `agent`
        if !self.detect_agents {
            return None;
        }
        if pane_info.is_plugin {
            return None;
        }
        let process_info = self.pane_process_info.get(&pane_info.id);
        let agent_env = process_info
            .map(|process_info| &process_info.agent_env)
            .cloned()
            .unwrap_or_default();
        // the live argv first, then the command the pane was STARTED with - the second for a pane
        // the process table has not been asked about yet, since a command pane is only probed once
        // it produces output and a harness that has printed nothing has no live argv to match.
        // `list-agents` re-asks which of the two answered, to fill its COMMAND column, so the rule
        // lives in one place rather than in two that could disagree
        // and where its session id came from - the pty's own find, the environment, the argv - or
        // that nothing named it and a restore would offer the agent's picker
        let live_source = process_info.and_then(|info| info.agent_session_source.as_deref());
        // the agent's own `OSC 1337` report on this pane beats anything the walk found
        let osc_session = process_info.and_then(|info| info.osc_agent_session.clone());
        agent_detect::detect_in_pane(
            pane_info.pane_command.as_deref(),
            pane_info.terminal_command.as_deref(),
            &agent_env,
        )
        .map(|(mut agent, command)| {
            agent.name = if agent.kind == "claude" {
                process_info.and_then(|info| info.agent_name.clone())
            } else {
                None
            };
            match osc_session {
                Some(session_id) => {
                    agent.agent_id = Some(session_id);
                    agent_detect::with_session_source(agent, Some("osc"), command)
                },
                None => agent_detect::with_session_source(agent, live_source, command),
            }
        })
    }

    /// fork addition: the command a pane was started with, unless it was started as a plain shell.
    fn pane_started_with(tab: &Tab, pane_id: PaneId) -> Option<RunCommand> {
        tab.get_pane_with_id(pane_id)
            .and_then(|pane| match pane.invoked_with() {
                // a shell opened with a directory of its own still carries it here
                Some(Run::Command(run)) if !(run.args.is_empty() && run.use_terminal_title) => {
                    Some(run.clone())
                },
                _ => None,
            })
    }

    /// fork addition: one look at every terminal pane's agent for [`LastAgents`], on each
    /// process-info tick. The resume line is the one a reopen of the pane would type.
    fn note_last_agents(&mut self) {
        if !self.detect_agents {
            self.last_agents.clear();
            return;
        }
        let mut readings = vec![];
        for tab in self.tabs.values() {
            for info in self.pane_infos_for_tab(tab) {
                if info.is_plugin {
                    continue;
                }
                let reading = self.agent_in_pane(&info).map(|agent| {
                    let started_with = Self::pane_started_with(tab, PaneId::Terminal(info.id));
                    let resumable =
                        agent.agent_id.is_some() && agent_resume_of_kind(&agent.kind).is_some();
                    let resume = resumable
                        .then(|| ClosingPane {
                            agent: Some((agent.kind.as_str(), agent.agent_id.as_deref())),
                            live_argv: self
                                .pane_process_info
                                .get(&info.id)
                                .and_then(|process_info| process_info.command.as_deref()),
                            started_with: started_with
                                .as_ref()
                                .map(|run| (run.command.display().to_string(), run.args.clone())),
                        })
                        .and_then(|closing| closing.prefill());
                    AgentReading {
                        kind: agent.kind,
                        agent_id: agent.agent_id,
                        session_source: agent.session_source,
                        resume,
                    }
                });
                readings.push((info.id, reading));
            }
        }
        let process_info = &self.pane_process_info;
        self.last_agents
            .retain_open(|terminal_id| process_info.contains_key(&terminal_id));
        for (terminal_id, reading) in readings {
            self.last_agents.observe(terminal_id, reading);
        }
    }

    /// fork addition: what a reopen needs of each of `pane_ids` that is a live terminal pane,
    /// read before the panes close. See `remember_closed_panes` for the other half.
    ///
    /// `process_exited` is the close a pane's own process caused. A shell that exited was ended on
    /// purpose, so only an agent or a command pane is kept from that route.
    fn closing_pane_snapshots(
        &self,
        pane_ids: &[PaneId],
        process_exited: bool,
    ) -> Vec<(PaneId, ClosedPane)> {
        let mut snapshots = vec![];
        for tab in self.tabs.values() {
            let here: Vec<u32> = tab
                .get_all_pane_ids()
                .into_iter()
                .filter(|id| pane_ids.contains(id))
                .filter_map(|id| match id {
                    PaneId::Terminal(id) => Some(id),
                    PaneId::Plugin(_) => None,
                })
                .collect();
            if here.is_empty() {
                continue;
            }
            for info in self.pane_infos_for_tab(tab) {
                if info.is_plugin || !here.contains(&info.id) {
                    continue;
                }
                let pane_id = PaneId::Terminal(info.id);
                let started_with = Self::pane_started_with(tab, pane_id);
                let process_info = self.pane_process_info.get(&info.id);
                let agent = self.agent_in_pane(&info);
                let closing = ClosingPane {
                    agent: agent
                        .as_ref()
                        .map(|agent| (agent.kind.as_str(), agent.agent_id.as_deref())),
                    live_argv: process_info.and_then(|info| info.command.as_deref()),
                    started_with: started_with
                        .as_ref()
                        .map(|run| (run.command.display().to_string(), run.args.clone())),
                };
                let kind = closing.kind();
                if process_exited && kind == ClosedPaneKind::Shell {
                    continue;
                }
                let cwd = process_info
                    .and_then(|info| info.cwd.clone())
                    .or_else(|| started_with.as_ref().and_then(|run| run.cwd.clone()));
                snapshots.push((
                    pane_id,
                    ClosedPane {
                        handle: info.handle.clone(),
                        tab_id: tab.id,
                        tab_name: tab.name.clone(),
                        title: info.title.clone(),
                        cwd,
                        kind,
                        prefill: closing.prefill(),
                        agent: agent.as_ref().map(|agent| agent.kind.clone()),
                        agent_session_id: agent.and_then(|agent| agent.agent_id),
                    },
                ));
            }
        }
        snapshots
    }

    /// fork addition: keeps each snapshot whose pane is really gone. A close can refuse, and a
    /// suppressed pane outlives its tab, so the snapshot is only half the answer.
    fn remember_closed_panes(&mut self, snapshots: Vec<(PaneId, ClosedPane)>) {
        for (pane_id, closed) in snapshots {
            if !self.pane_exists(&pane_id) {
                self.closed_panes.remember(closed);
            }
        }
    }

    /// fork addition: the pane a reopened pane stacks under in `tab` - the focused tiled pane of
    /// a client looking at the tab, else the tab's first selectable tiled pane. An explicit
    /// anchor is what lets a reopen work with nobody attached.
    fn reopen_anchor(tab: &Tab, client_id: Option<ClientId>) -> Option<PaneId> {
        let tiled = tab.get_tiled_pane_ids();
        client_id
            .and_then(|client_id| tab.get_active_pane_id(client_id))
            .filter(|pane_id| tiled.contains(pane_id))
            .or_else(|| {
                tiled.into_iter().find(|pane_id| {
                    tab.get_pane_with_id(*pane_id)
                        .map_or(false, |pane| pane.selectable())
                })
            })
    }

    /// Gives a live pane back a handle it held before: a reopened pane's old name.
    ///
    /// The name has to be free among the session's live panes: a handle is an address, and an
    /// address that reached two panes would be no address at all. A taken one is refused here,
    /// and the reopened pane keeps the handle it generated.
    ///
    /// The pane's own handle counts as free for it: setting the name a pane already answers to
    /// changes nothing.
    pub fn set_pane_handle(&mut self, pane_id: PaneId, handle: &str) -> Result<(), String> {
        let pane = self
            .tabs
            .values_mut()
            .find_map(|tab| tab.get_pane_with_id_mut(pane_id))
            .ok_or_else(|| format!("No pane answers to '{}'", pane_id))?;
        if pane.pane_handle() == handle {
            return Ok(());
        }
        if crate::pane_handles::is_live(handle) {
            return Err(format!(
                "The handle '{}' is taken by another pane in this session. \
                 Handles name one pane at a time; `zellij action list-panes` prints them.",
                handle
            ));
        }
        pane.set_pane_handle(handle);
        Ok(())
    }

    /// fork addition: `send-message`. The message goes in now if the guard passes, is held if the
    /// agent is busy or a person is typing, and is refused if the pane runs no agent that could
    /// take it. An `expire_s` of 0 asks for no holding: what would be held is refused instead.
    ///
    /// A message for an OpenCode agent whose server can be found goes in through that server
    /// instead (`crate::opencode_api`); its record is then still `queued` here, and
    /// [`Screen::send_agent_message_replying`] answers once the post comes back.
    pub fn send_agent_message(
        &mut self,
        terminal_id: u32,
        text: String,
        from: String,
        from_name: Option<String>,
        from_tab: Option<String>,
        from_person: Option<String>,
        reply_to: Option<String>,
        expire_s: u64,
        receipt: bool,
    ) -> zellij_utils::agent_mail::MessageRecord {
        self.send_agent_message_replying(
            terminal_id,
            text,
            from,
            from_name,
            from_tab,
            from_person,
            reply_to,
            expire_s,
            receipt,
            None,
        )
    }

    /// [`Screen::send_agent_message`], answering on `reply` once the record is final: at once
    /// for a typed, held or refused message, and when the post comes back for one posted to an
    /// OpenCode agent's server. Returns the record as it stands now.
    pub fn send_agent_message_replying(
        &mut self,
        terminal_id: u32,
        text: String,
        from: String,
        from_name: Option<String>,
        from_tab: Option<String>,
        from_person: Option<String>,
        reply_to: Option<String>,
        expire_s: u64,
        receipt: bool,
        reply: Option<crossbeam::channel::Sender<zellij_utils::agent_mail::MessageRecord>>,
    ) -> zellij_utils::agent_mail::MessageRecord {
        use zellij_utils::agent_mail::{MessageRecord, Status};
        let now_ms = crate::program_status::now_ms();
        let pane = self.agent_mail_pane(|info| !info.is_plugin && info.id == terminal_id);
        // a session's own notice never asks for a receipt, whatever an older client sent
        let receipt = receipt && !zellij_utils::agent_mail::is_session_sender(&from);
        let stored = crate::agent_mail::Stored {
            record: MessageRecord {
                id: self.agent_mail.new_id(),
                status: Status::Queued,
                reason: None,
                pane_id: format!("terminal_{}", terminal_id),
                handle: pane
                    .as_ref()
                    .map(|(info, _)| info.handle.clone())
                    .unwrap_or_default(),
                session: self.session_name.clone(),
                agent: pane
                    .as_ref()
                    .and_then(|(_, agent)| agent.as_ref().map(|a| a.kind.clone())),
                from,
                from_name,
                from_tab,
                from_person,
                reply_to,
                queued_at: now_ms,
                expires_at: now_ms.saturating_add(expire_s.saturating_mul(1000)),
                delivered_at: None,
                via: None,
            },
            text,
            receipt,
        };
        if let Some((_, agent)) = &pane {
            if let Some(route) = self.opencode_route(terminal_id, agent.as_ref(), &stored) {
                let record = stored.record.clone();
                self.start_opencode_post(
                    route,
                    &stored,
                    OpenCodeAttempt::First {
                        terminal_id,
                        expire_s,
                        reply,
                        stored: stored.clone(),
                    },
                );
                return record;
            }
        }
        let record = self.first_typed_attempt(terminal_id, stored, expire_s);
        if let Some(reply) = reply {
            let _ = reply.send(record.clone());
        }
        record
    }

    /// The first try of a new message by typing it in: delivered, held, or refused.
    fn first_typed_attempt(
        &mut self,
        terminal_id: u32,
        mut stored: crate::agent_mail::Stored,
        expire_s: u64,
    ) -> zellij_utils::agent_mail::MessageRecord {
        use zellij_utils::agent_mail::{Decision, Reason, Status};
        let now_ms = crate::program_status::now_ms();
        let pane = self.agent_mail_pane(|info| !info.is_plugin && info.id == terminal_id);
        let decision = match pane {
            Some((_, agent)) => self.try_deliver_agent_message(terminal_id, agent, &stored),
            None => Decision::Refuse(Reason::PaneGone),
        };
        match decision {
            Decision::Deliver => {
                stored.record.status = Status::Delivered;
                stored.record.delivered_at = Some(now_ms);
                let record = stored.record.clone();
                self.agent_mail.remember(stored);
                record
            },
            Decision::Hold(reason) if expire_s > 0 => {
                stored.record.reason = Some(reason);
                let record = stored.record.clone();
                self.agent_mail.hold(stored);
                self.start_agent_mail_ticker();
                record
            },
            Decision::Hold(reason) | Decision::Refuse(reason) => {
                stored.record.status = Status::Refused;
                stored.record.reason = Some(reason);
                stored.record.expires_at = now_ms;
                stored.record
            },
        }
    }

    /// fork addition: where to post `stored` for the agent in `terminal_id` instead of typing it:
    /// the pane's shell pid and the OpenCode session the agent reported over `OSC 1337`. `None`
    /// for any other agent, an OpenCode agent with no reported session (stock OpenCode, without
    /// the agent-session plugin), a pane whose pid is unknown, and a message whose post already
    /// failed once.
    fn opencode_route(
        &self,
        terminal_id: u32,
        agent: Option<&PaneAgent>,
        stored: &crate::agent_mail::Stored,
    ) -> Option<OpenCodeRoute> {
        let agent = agent.filter(|agent| agent.kind == "opencode")?;
        if self.opencode_typed.contains(&stored.record.id) {
            return None;
        }
        let session_id = agent
            .agent_id
            .clone()
            .filter(|_| agent.session_source.as_deref() == Some("osc"));
        let pane_pid = self
            .pane_process_info
            .get(&terminal_id)
            .and_then(|info| info.pid);
        match (session_id, pane_pid) {
            (Some(session_id), Some(pane_pid)) => Some(OpenCodeRoute {
                pane_pid,
                session_id,
            }),
            (session_id, pane_pid) => {
                log::debug!(
                    "message {}: typed into the opencode agent in terminal_{}: {}",
                    stored.record.id,
                    terminal_id,
                    if session_id.is_none() {
                        "it reported no session over OSC 1337"
                    } else if pane_pid.is_none() {
                        "the pane's pid is unknown"
                    } else {
                        "no route"
                    }
                );
                None
            },
        }
    }

    /// fork addition: posts `stored` to the OpenCode agent's own server on a short-lived thread,
    /// and keeps `attempt` until the answer comes back as `OpenCodeMessagePosted`. Nothing is
    /// typed for the message meanwhile. A thread that cannot start is a failed post: the message
    /// is typed in instead.
    fn start_opencode_post(
        &mut self,
        route: OpenCodeRoute,
        stored: &crate::agent_mail::Stored,
        attempt: OpenCodeAttempt,
    ) {
        let id = stored.record.id.clone();
        let body = zellij_utils::agent_mail::opencode_synthetic_at(
            &stored.record,
            &stored.text,
            crate::program_status::now_ms(),
        );
        self.opencode_in_flight.insert(id.clone(), attempt);
        // a unit test drives the answer by hand: it never looks for a real server
        #[cfg(not(test))]
        {
            let senders = self.bus.senders.clone();
            let thread_id = id.clone();
            let started = std::thread::Builder::new()
                .name("opencode_post".to_owned())
                .spawn(move || {
                    let outcome =
                        crate::opencode_api::deliver(route.pane_pid, &route.session_id, &body);
                    let _ = senders.send_to_screen(ScreenInstruction::OpenCodeMessagePosted {
                        id: thread_id,
                        outcome,
                    });
                });
            if let Err(e) = started {
                self.opencode_message_posted(id, Err(format!("cannot start a thread: {}", e)));
            }
        }
        #[cfg(test)]
        {
            let _ = (route.pane_pid, route.session_id, body);
        }
    }

    /// fork addition: the answer to a post to an OpenCode agent's server. HTTP 200 delivers the
    /// message, `via: opencode-api`. Anything else types it in, as if the post had never been
    /// tried, and every later try of it types too. A message cancelled or expired meanwhile is
    /// left as it is.
    pub fn opencode_message_posted(&mut self, id: String, outcome: Result<u16, String>) {
        use zellij_utils::agent_mail::Status;
        let now_ms = crate::program_status::now_ms();
        let Some(attempt) = self.opencode_in_flight.remove(&id) else {
            return;
        };
        if let Err(why) = &outcome {
            log::debug!(
                "message {}: the post to opencode failed, typing it in instead: {}",
                id,
                why
            );
            self.opencode_typed.insert(id.clone());
        }
        match (attempt, outcome) {
            (
                OpenCodeAttempt::First {
                    mut stored, reply, ..
                },
                Ok(port),
            ) => {
                log::info!("message {} posted to opencode on port {}", id, port);
                stored.record.status = Status::Delivered;
                stored.record.delivered_at = Some(now_ms);
                stored.record.via = Some(OPENCODE_VIA.to_owned());
                let record = stored.record.clone();
                self.agent_mail.remember(stored);
                if let Some(reply) = reply {
                    let _ = reply.send(record);
                }
            },
            (
                OpenCodeAttempt::First {
                    terminal_id,
                    expire_s,
                    reply,
                    stored,
                },
                Err(_),
            ) => {
                let record = self.first_typed_attempt(terminal_id, stored, expire_s);
                if let Some(reply) = reply {
                    let _ = reply.send(record);
                }
            },
            (OpenCodeAttempt::Held { pane_id }, Ok(port)) => {
                if self
                    .agent_mail
                    .delivered_via(&id, pane_id, now_ms, OPENCODE_VIA)
                    .is_some()
                {
                    log::info!("message {} posted to opencode on port {}", id, port);
                    self.send_delivery_receipt(&id);
                } else {
                    log::info!(
                        "message {} posted to opencode on port {} after it was settled here",
                        id,
                        port
                    );
                }
            },
            (OpenCodeAttempt::Held { .. }, Err(_)) => {
                let Some(stored) = self
                    .agent_mail
                    .held()
                    .iter()
                    .find(|stored| stored.record.id == id)
                    .cloned()
                else {
                    // cancelled or expired while the post ran: it is not typed in
                    return;
                };
                self.retry_held_message(stored, now_ms);
            },
        }
        if self.agent_mail.is_empty() {
            self.opencode_typed.clear();
        }
    }

    /// fork addition: remember when each pane's agent started, and forget panes that no longer
    /// run one. See [`AgentStart`] for what starts the clock again.
    fn note_agent_starts(&mut self, now: Instant) {
        let kinds: Vec<(u32, String)> = self
            .tabs
            .values()
            .flat_map(|tab| self.pane_infos_for_tab(tab))
            .filter(|info| !info.is_plugin)
            .filter_map(|info| Some((info.id, self.agent_in_pane(&info)?.kind)))
            .collect();
        let live: HashSet<u32> = kinds.iter().map(|(terminal_id, _)| *terminal_id).collect();
        self.agent_seen_at
            .retain(|terminal_id, _| live.contains(terminal_id));
        for (terminal_id, kind) in kinds {
            self.agent_start(terminal_id, &kind, now);
        }
    }

    /// fork addition: how long `terminal_id` has run `kind` in its current start, and whether it
    /// ever reported a state, starting or restarting the clock at this look as [`AgentStart`]
    /// says.
    fn agent_start(&mut self, terminal_id: u32, kind: &str, now: Instant) -> (u64, bool) {
        let (reports, queries, shows_state) = self
            .tabs
            .values()
            .find_map(|tab| tab.get_pane_with_id(PaneId::Terminal(terminal_id)))
            .and_then(|pane| pane.agent_prompt(now))
            .map_or((0, 0, false), |prompt| {
                (
                    prompt.reports,
                    prompt.queries,
                    prompt.program_status.is_some(),
                )
            });
        let command = self
            .pane_process_info
            .get(&terminal_id)
            .and_then(|info| info.command.clone());
        let fresh = AgentStart {
            kind: kind.to_owned(),
            since: now,
            command: command.clone(),
            queries,
            reports_before: reports,
        };
        let entry = self.agent_seen_at.entry(terminal_id).or_insert_with(|| {
            // an agent that reported before the session first looked: its state counts as
            // its report
            let reports_before = if shows_state {
                reports.saturating_sub(1)
            } else {
                reports
            };
            AgentStart {
                reports_before,
                ..fresh.clone()
            }
        });
        if entry.kind != kind {
            *entry = fresh;
        } else if entry.queries != queries || entry.command != command {
            // the program is starting again: a new query, or a new foreground process
            entry.since = now;
            entry.queries = queries;
            entry.command = command;
        }
        (
            now.saturating_duration_since(entry.since).as_millis() as u64,
            reports > entry.reports_before,
        )
    }

    /// fork addition: the held messages, tried again in the order they came; the overdue ones
    /// expire. One message per pane per round: a delivered one leaves the agent's prompt
    /// submitted, and the next waits for the turn it starts to end. A message being posted to an
    /// OpenCode agent's server is neither tried nor expired, and holds back the pane's others.
    pub fn drain_agent_messages(&mut self) {
        let now_ms = crate::program_status::now_ms();
        let in_flight: HashSet<String> = self.opencode_in_flight.keys().cloned().collect();
        for id in self
            .agent_mail
            .expire_except(now_ms, |id| in_flight.contains(id))
        {
            self.notify_expired_sender(&id);
        }
        let held: Vec<crate::agent_mail::Stored> = self.agent_mail.held().to_vec();
        let mut tried = HashSet::new();
        for stored in held {
            if !tried.insert(stored.record.handle.clone()) {
                continue;
            }
            if in_flight.contains(&stored.record.id) {
                continue;
            }
            self.retry_held_message(stored, now_ms);
        }
        if self.agent_mail.is_empty() {
            self.agent_mail_ticking
                .store(false, std::sync::atomic::Ordering::SeqCst);
            self.opencode_typed.clear();
        }
    }

    /// fork addition: one more try of a held message: posted to an OpenCode agent's server when
    /// one can be found, typed in otherwise.
    fn retry_held_message(&mut self, stored: crate::agent_mail::Stored, now_ms: u64) {
        use zellij_utils::agent_mail::{Decision, Reason};
        let handle = stored.record.handle.clone();
        let pane = self.agent_mail_pane(|info| !info.is_plugin && info.handle == handle);
        let Some((info, agent)) = pane else {
            // a pane a restore is bringing back gets its handle again: wait for it
            self.agent_mail
                .set_reason(&stored.record.id, Reason::PaneGone, None);
            return;
        };
        let pane_id = format!("terminal_{}", info.id);
        if let Some(route) = self.opencode_route(info.id, agent.as_ref(), &stored) {
            self.start_opencode_post(route, &stored, OpenCodeAttempt::Held { pane_id });
            return;
        }
        match self.try_deliver_agent_message(info.id, agent, &stored) {
            Decision::Deliver => {
                self.agent_mail
                    .delivered(&stored.record.id, pane_id, now_ms);
                self.send_delivery_receipt(&stored.record.id);
            },
            Decision::Refuse(Reason::NoState) => {
                // the agent outlived its startup window without a word: it never will say
                // it is idle, so holding the message to its expiry helps nobody
                self.agent_mail
                    .set_reason(&stored.record.id, Reason::NoState, Some(pane_id));
                self.agent_mail.settle(
                    &stored.record.id,
                    zellij_utils::agent_mail::Status::Refused,
                    now_ms,
                );
            },
            Decision::Hold(reason) | Decision::Refuse(reason) => {
                // a pane whose agent went away keeps the message until it expires: the agent
                // may be started again under the same handle
                self.agent_mail
                    .set_reason(&stored.record.id, reason, Some(pane_id));
            },
        }
    }

    /// fork addition: tells the sender of message `id`, which just expired, that it never went
    /// in; see `agent_mail::expiry_notice`. A sender that is an agent's pane in this session gets
    /// the notice from this session, as a message like any other. A sender in another session, on
    /// this machine or another, gets it through `send-message` run on a short-lived thread
    /// (`agent_mail::send_notice_elsewhere`): one try, never retried.
    fn notify_expired_sender(&mut self, id: &str) {
        let Some(record) = self.agent_mail.get(id).map(|stored| stored.record.clone()) else {
            return;
        };
        let host = zellij_utils::shared::short_hostname();
        let Some(notice) =
            zellij_utils::agent_mail::expiry_notice(&record, host, &self.session_name)
        else {
            return;
        };
        self.tell_sender(id, &record.from, notice, "expired");
    }

    /// fork addition: sends the receipt for message `id`, which was held and just delivered, when
    /// its sender asked for one (`send-message --receipt`); see `agent_mail::delivery_receipt`.
    /// Called only from the paths that deliver a HELD message: a message delivered at its first
    /// try gets no receipt, since its send already answered `delivered`.
    fn send_delivery_receipt(&mut self, id: &str) {
        let Some(stored) = self.agent_mail.get(id).filter(|stored| stored.receipt) else {
            return;
        };
        let record = stored.record.clone();
        let host = zellij_utils::shared::short_hostname();
        let Some(receipt) =
            zellij_utils::agent_mail::delivery_receipt(&record, host, &self.session_name)
        else {
            return;
        };
        self.tell_sender(id, &record.from, receipt, "delivered");
    }

    /// fork addition: hands `notice` about message `id` to its sender `from`: from this session
    /// when the sender is an agent's pane here, through `send-message` otherwise. `what` names the
    /// event in the log.
    fn tell_sender(
        &mut self,
        id: &str,
        from: &str,
        notice: zellij_utils::agent_mail::Notice,
        what: &str,
    ) {
        use zellij_utils::agent_mail::NoticeTo;
        let NoticeTo::Here { handle } = &notice.to else {
            crate::agent_mail::send_notice_elsewhere(id, &notice, what);
            return;
        };
        let sender = self.agent_mail_pane(|info| !info.is_plugin && &info.handle == handle);
        let Some((info, Some(_))) = sender else {
            log::info!(
                "message {} {}; its sender {} runs no agent here to tell",
                id,
                what,
                from
            );
            return;
        };
        self.send_agent_message(
            info.id,
            notice.text,
            notice.from,
            Some(zellij_utils::agent_mail::SESSION_SENDER.to_owned()),
            None,
            None,
            None,
            zellij_utils::agent_mail::DEFAULT_EXPIRE_S,
            false,
        );
    }

    /// fork addition: the guard and the write, in one step on this thread. A key a person presses
    /// is handled on this same thread, so none can be read between the look and the paste; one
    /// pressed after it is queued behind the Enter by the pty writer.
    fn try_deliver_agent_message(
        &mut self,
        terminal_id: u32,
        agent: Option<PaneAgent>,
        stored: &crate::agent_mail::Stored,
    ) -> zellij_utils::agent_mail::Decision {
        use zellij_utils::agent_mail::{self, Decision, GuardFacts};
        let now = std::time::Instant::now();
        let start = agent
            .as_ref()
            .map(|agent| self.agent_start(terminal_id, &agent.kind, now));
        let prompt = self
            .tabs
            .values()
            .find_map(|tab| tab.get_pane_with_id(PaneId::Terminal(terminal_id)))
            .and_then(|pane| pane.agent_prompt(now));
        // a message this session just typed in is the agent's turn, until it reports one
        let state = if prompt.as_ref().is_some_and(|prompt| prompt.message_pending) {
            Some("working".to_owned())
        } else {
            prompt
                .as_ref()
                .and_then(|prompt| prompt.program_status.as_ref())
                .map(|status| status.state.clone())
        };
        // Claude's own record says whether its main loop takes input, which its report does not
        // while background work runs. A message just typed in is the agent's turn whatever the
        // record says yet.
        let harness_free = if prompt.as_ref().is_some_and(|prompt| prompt.message_pending) {
            None
        } else {
            agent
                .as_ref()
                .filter(|agent| agent.kind == "claude")
                .and_then(|_| self.pane_process_info.get(&terminal_id))
                .and_then(|info| info.claude_record.as_ref())
                .and_then(|(pid, dir)| crate::resurrect_hints::claude_record_status(dir, *pid))
                .and_then(|status| agent_mail::claude_status_free(&status))
        };
        let facts = GuardFacts {
            agent_kind: agent.as_ref().map(|agent| agent.kind.as_str()),
            state: state.as_deref(),
            agent_age_ms: start.map(|(age_ms, _)| age_ms),
            reported_before: start.is_some_and(|(_, reported)| reported),
            draft_pending: prompt.as_ref().is_some_and(|prompt| prompt.draft_pending),
            since_input_ms: prompt
                .as_ref()
                .and_then(|prompt| prompt.since_input)
                .map(|since| since.as_millis() as u64),
            quiet_ms: self.agent_mail_quiet_ms,
            startup_ms: self.agent_mail_startup_ms,
            harness_free,
            // a message just typed in is the agent's turn, whatever the hooks said before it
            turn_ended: prompt
                .as_ref()
                .filter(|prompt| !prompt.message_pending)
                .and_then(|prompt| prompt.turn_ended),
        };
        let decision = agent_mail::guard(&facts);
        if decision != Decision::Deliver {
            return decision;
        }
        let mut paste = b"\x1b[200~".to_vec();
        let now_ms = crate::program_status::now_ms();
        paste.extend_from_slice(
            agent_mail::pasted_at(&stored.record, &stored.text, now_ms).as_bytes(),
        );
        paste.extend_from_slice(b"\x1b[201~");
        let sent = self
            .bus
            .senders
            .send_to_pty_writer(PtyWriteInstruction::Write(paste, terminal_id, None))
            .and_then(|_| {
                self.bus
                    .senders
                    .send_to_pty_writer(PtyWriteInstruction::WriteNotBefore(
                        b"\r".to_vec(),
                        terminal_id,
                        now + crate::agent_mail::ENTER_DELAY,
                    ))
            });
        if let Err(e) = sent {
            log::error!("could not type message {}: {}", stored.record.id, e);
            return Decision::Hold(agent_mail::Reason::Working);
        }
        if let Some(pane) = self
            .tabs
            .values_mut()
            .find_map(|tab| tab.get_pane_with_id_mut(PaneId::Terminal(terminal_id)))
        {
            pane.note_message_delivered(now);
        }
        Decision::Deliver
    }

    /// fork addition: the first pane `matches` picks, and the agent in it.
    fn agent_mail_pane(
        &self,
        matches: impl Fn(&PaneInfo) -> bool,
    ) -> Option<(PaneInfo, Option<PaneAgent>)> {
        self.tabs
            .values()
            .flat_map(|tab| self.pane_infos_for_tab(tab))
            .find(|info| matches(info))
            .map(|info| {
                let agent = self.agent_in_pane(&info);
                (info, agent)
            })
    }

    /// fork addition: a thread that asks for `DrainAgentMessages` once a second, for as long as
    /// any message is held. Started again by the next held message once it stops.
    /// fork addition: where every attached client is looking, for the input guard.
    fn input_guard_spots(&self) -> HashMap<ClientId, crate::input_guard::Spot> {
        let clients: Vec<ClientId> = self.connected_clients.borrow().keys().copied().collect();
        clients
            .into_iter()
            .map(|client_id| {
                (
                    client_id,
                    crate::input_guard::Spot {
                        tab: self.active_tab_ids.get(&client_id).copied(),
                        pane: self.get_active_pane_id(&client_id),
                        mode: self.get_client_input_mode(client_id),
                    },
                )
            })
            .collect()
    }

    /// fork addition: an agent's call (`token`) ran: guard every client it moved. Returns
    /// whether a frame needs drawing.
    fn arm_input_guards(&mut self, token: ClientId) -> bool {
        let Some((taken, before)) = self.input_guard_snapshots.remove(&token) else {
            return false;
        };
        let now = std::time::Instant::now();
        // a call that ran long (one that blocks until a pane exits, or ran out its completion
        // wait) cannot tell its own move from the person's: it arms nothing
        if now.saturating_duration_since(taken) > crate::input_guard::AGENT_CALL_WINDOW {
            return false;
        }
        let moved = crate::input_guard::moved(&before, &self.input_guard_spots());
        if moved.is_empty() {
            return false;
        }
        let mut armed = false;
        if let Ok(mut guards) = self.input_guards.lock() {
            if !guards.enabled() {
                return false;
            }
            for (client_id, previous, focused) in moved {
                // the person moved too, by a key or a click of their own, while the call ran:
                // the move is theirs as much as the agent's, and is not held against them
                if guards.person_moved_since(client_id, taken) {
                    continue;
                }
                log::info!(
                    "input guard: an agent moved client {} from {:?} to {:?}",
                    client_id,
                    previous,
                    focused
                );
                guards.arm(client_id, previous, focused, now);
                armed = true;
            }
        }
        if !armed {
            return false;
        }
        self.start_input_guard_ticker();
        self.sync_input_guard_markers();
        true
    }

    /// fork addition: whether an agent's call is running now - one bracketed within
    /// `input_guard::AGENT_CALL_WINDOW`. An older bracket no longer counts.
    fn agent_call_in_flight(&self) -> bool {
        let now = std::time::Instant::now();
        self.input_guard_snapshots.values().any(|(taken, _)| {
            now.saturating_duration_since(*taken) <= crate::input_guard::AGENT_CALL_WINDOW
        })
    }

    /// fork addition: a client left a tab. Its guard ends - unless an agent's call is still
    /// running, whose own move this is; that call re-arms the guard when it ends, keeping the
    /// pane the person was in first.
    fn clear_input_guards_on_drain(&self, client_ids: &[ClientId]) {
        if self.agent_call_in_flight() {
            return;
        }
        if let Ok(mut guards) = self.input_guards.lock() {
            for client_id in client_ids {
                guards.clear(*client_id);
            }
        }
    }

    /// fork addition: end the guards whose client's focus moved by anything but an agent's call,
    /// forget ended guards, and point the frame marker at the guarded panes. Returns whether the
    /// markers changed, which needs a frame.
    fn sync_input_guard_markers(&mut self) -> bool {
        let now = std::time::Instant::now();
        let guards_handle = self.input_guards.clone();
        let Ok(mut guards) = guards_handle.lock() else {
            return false;
        };
        let mut markers = guards.markers(now);
        if markers.is_empty() && self.input_guard_markers.is_empty() {
            return false;
        }
        // while an agent's call runs, its own move is not a move by somebody else
        if !self.agent_call_in_flight() {
            for (client_id, pane_id) in markers.clone() {
                if self.get_active_pane_id(&client_id) != Some(pane_id) {
                    guards.clear(client_id);
                    markers.remove(&client_id);
                }
            }
        }
        drop(guards);
        if markers == self.input_guard_markers {
            return false;
        }
        crate::ui::pane_contents_and_ui::set_input_guard_markers(markers.clone());
        self.input_guard_markers = markers;
        for tab in self.tabs.values_mut() {
            tab.set_force_render();
        }
        true
    }

    /// fork addition: the person's plain typing, under an input guard. Returns whether it was
    /// handled here (routed to the pane they were in, or dropped); `false` is the normal path.
    fn route_guarded_typing(
        &mut self,
        client_id: ClientId,
        key: &Option<KeyWithModifier>,
        bytes: &[u8],
        is_kitty: bool,
    ) -> bool {
        let focused_now = self.get_active_pane_id(&client_id);
        let verdict = match self.input_guards.lock() {
            Ok(mut guards) => guards.typing(client_id, focused_now, std::time::Instant::now()),
            Err(_) => return false,
        };
        match verdict {
            crate::input_guard::TypingVerdict::Pass => false,
            crate::input_guard::TypingVerdict::Drop => true,
            crate::input_guard::TypingVerdict::ToPane(pane_id) => {
                self.record_client_input(client_id);
                // the same write path a focused pane gets, so the pane's input tracking sees it;
                // a pane that is gone takes nothing
                if let Some(tab) = self
                    .tabs
                    .values_mut()
                    .find(|tab| tab.has_pane_with_pid(&pane_id))
                {
                    tab.write_to_pane_id(
                        key,
                        bytes.to_vec(),
                        is_kitty,
                        pane_id,
                        Some(client_id),
                        None,
                    )
                    .non_fatal();
                }
                let _ = self.render(None);
                true
            },
        }
    }

    /// fork addition: drive `InputGuardTick` while a guard holds, so its marker goes when it ends.
    fn start_input_guard_ticker(&self) {
        use std::sync::atomic::Ordering;
        if self.input_guard_ticking.swap(true, Ordering::SeqCst) {
            return;
        }
        let ticking = self.input_guard_ticking.clone();
        let senders = self.bus.senders.clone();
        let started = std::thread::Builder::new()
            .name("input_guard".to_owned())
            .spawn(move || {
                while ticking.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    if senders
                        .send_to_screen(ScreenInstruction::InputGuardTick)
                        .is_err()
                    {
                        ticking.store(false, Ordering::SeqCst);
                        return;
                    }
                }
            });
        if started.is_err() {
            self.input_guard_ticking.store(false, Ordering::SeqCst);
        }
    }

    fn start_agent_mail_ticker(&self) {
        use std::sync::atomic::Ordering;
        if self.agent_mail_ticking.swap(true, Ordering::SeqCst) {
            return;
        }
        let ticking = self.agent_mail_ticking.clone();
        let senders = self.bus.senders.clone();
        let started = std::thread::Builder::new()
            .name("agent_mail".to_owned())
            .spawn(move || {
                while ticking.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    if senders
                        .send_to_screen(ScreenInstruction::DrainAgentMessages)
                        .is_err()
                    {
                        ticking.store(false, Ordering::SeqCst);
                        return;
                    }
                }
            });
        if started.is_err() {
            self.agent_mail_ticking.store(false, Ordering::SeqCst);
        }
    }

    /// Which pane, if any, a CLI target names.
    ///
    /// The handle and uuid forms are resolved here because here is where the live panes are - the
    /// CLI holds a string and no way to turn it into a pane. An id form needs no lookup and is
    /// returned as given, which deliberately means an id for a pane that does not exist resolves:
    /// "does this id name a live pane" is a different question, and the commands that care already
    /// answer it themselves.
    ///
    /// Non-selectable panes are searched too. They have handles like any other pane, and a target
    /// naming one should reach it rather than silently miss.
    pub fn resolve_pane_target(&self, target: &PaneTarget) -> Option<PaneId> {
        let matches: Box<dyn Fn(&PaneInfo) -> bool> = match target {
            // an id nothing answers to is a miss like a handle nothing holds. It used to be handed
            // straight back, and `wait` - the one caller that asks the server about an id form -
            // then polled a list the pane was not in and read that as an exit: `waited_ms: 0` and
            // `exit_status: -` for a pane that never existed. The pane list is what `wait` polls,
            // so resolving against it is the same question asked once instead of forever
            PaneTarget::Id(pane_id) => {
                let wanted: PaneId = (*pane_id).into();
                let (is_plugin, id) = match wanted {
                    PaneId::Plugin(id) => (true, id),
                    PaneId::Terminal(id) => (false, id),
                };
                Box::new(move |pane_info: &PaneInfo| {
                    pane_info.is_plugin == is_plugin && pane_info.id == id
                })
            },
            PaneTarget::Handle(handle) => {
                let handle = handle.clone();
                Box::new(move |pane_info| pane_info.handle == handle)
            },
            PaneTarget::Uuid(uuid) => {
                let uuid = uuid.clone();
                Box::new(move |pane_info| pane_info.uuid == uuid)
            },
        };
        self.tabs
            .values()
            .flat_map(|tab| self.pane_infos_for_tab(tab))
            .find(|pane_info| matches(pane_info))
            .map(|pane_info| {
                if pane_info.is_plugin {
                    PaneId::Plugin(pane_info.id)
                } else {
                    PaneId::Terminal(pane_info.id)
                }
            })
    }

    fn collect_tab_list(&self, _client_id: ClientId) -> Result<ListTabsResponse> {
        let mut tab_infos = Vec::new();

        for tab in self.tabs.values() {
            if let Some(tab_info) = self.get_tab_info(tab.id) {
                tab_infos.push(tab_info);
            }
        }

        // Sort by position (display order)
        tab_infos.sort_by_key(|t| t.position);

        Ok(tab_infos)
    }

    fn get_current_tab_info(&self, client_id: ClientId) -> Result<Option<TabInfo>> {
        match self.active_tab_ids.get(&client_id) {
            Some(active_tab_id) => Ok(self.get_tab_info(*active_tab_id)),
            None => Ok(None),
        }
    }

    fn update_single_pane_tab_names(&mut self) -> bool {
        let current: HashMap<usize, Option<String>> = self
            .tabs
            .values()
            .map(|tab| (tab.id, tab.single_pane_tab_name()))
            .collect();
        if current != self.last_single_pane_tab_names {
            self.last_single_pane_tab_names = current;
            true
        } else {
            false
        }
    }
    fn assign_display_slot(&mut self, client_id: ClientId) {
        let mut display_slots = self.client_display_slots.borrow_mut();
        if display_slots.contains_key(&client_id) {
            return;
        }
        let taken: HashSet<usize> = display_slots.values().copied().collect();
        let mut slot = 1;
        while taken.contains(&slot) {
            slot += 1;
        }
        display_slots.insert(client_id, slot);
    }
    fn display_slots_of_clients(&self, client_ids: &[ClientId]) -> Vec<usize> {
        let display_slots = self.client_display_slots.borrow();
        client_ids
            .iter()
            .map(|client_id| display_slots.get(client_id).copied().unwrap_or(0))
            .collect()
    }
    fn report_plugin_tab_indices(&mut self) {
        let mut current: HashMap<PluginId, usize> = HashMap::new();
        for tab in self.tabs.values() {
            for plugin_id in tab.get_plugin_ids() {
                current.insert(plugin_id, tab.position);
            }
        }
        if current == self.last_reported_plugin_tab_indices {
            return;
        }
        let tab_indices: Vec<(PluginId, usize)> = current
            .iter()
            .map(|(plugin_id, tab_index)| (*plugin_id, *tab_index))
            .collect();
        let _ = self
            .bus
            .senders
            .send_to_plugin(PluginInstruction::UpdatePluginTabIndices(tab_indices));
        self.last_reported_plugin_tab_indices = current;
    }
    fn apply_pending_selectable_panes(&mut self) {
        if self.pending_selectable_panes.is_empty() {
            return;
        }
        let pending: Vec<(PaneId, bool)> = self.pending_selectable_panes.drain().collect();
        for (pane_id, selectable) in pending {
            let tab = self
                .tabs
                .values_mut()
                .find(|tab| tab.has_pane_with_pid(&pane_id));
            match tab {
                Some(tab) => tab.set_pane_selectable(pane_id, selectable),
                None => {
                    self.pending_selectable_panes.insert(pane_id, selectable);
                },
            }
        }
    }
    fn report_client_visible_plugins(&mut self) {
        let mut visible: HashMap<ClientId, HashSet<PluginId>> = HashMap::new();
        for (client_id, tab_id) in self.active_tab_ids.iter() {
            if let Some(tab) = self.tabs.get(tab_id) {
                visible.insert(
                    *client_id,
                    tab.get_plugin_ids()
                        .into_iter()
                        .chain(tab.popup_plugin_ids_for_client(*client_id))
                        .collect(),
                );
            }
        }
        if visible == self.last_reported_client_visible_plugins {
            return;
        }
        let _ = self
            .bus
            .senders
            .send_to_plugin(PluginInstruction::UpdateClientVisiblePlugins(
                visible.clone(),
            ));
        self.last_reported_client_visible_plugins = visible;
    }
    fn log_and_report_session_state(&mut self) -> Result<()> {
        let err_context = || format!("Failed to log and report session state");
        self.apply_pending_selectable_panes();

        self.update_active_pane_ids();
        self.revert_fit_disabled_without_reference_client()
            .with_context(err_context)?;
        self.reconcile_all_single_pane_focus();
        self.report_plugin_tab_indices();
        self.report_client_visible_plugins();
        self.sync_plugin_visibility();
        // the manifest below is rebuilt either way, so the return is not needed here
        let _ = self.focus_moved_since_last_report();
        // generate own session info
        let pane_manifest = self.generate_and_report_pane_state()?;
        let tab_infos = self.generate_and_report_tab_state()?;
        self.report_to_event_subscribers(&pane_manifest);

        // Lazy-load layouts on first call if cache is empty
        // After that, cache is updated by watcher via UpdateAvailableLayouts instruction
        if self.cached_layouts.is_empty() {
            #[cfg(not(test))]
            {
                let (layouts, errors) = Layout::list_available_layouts(
                    self.layout_dir.clone(),
                    &self.default_layout_name,
                );
                self.cached_layouts = layouts;
                self.cached_layout_errors = errors;
            }
            #[cfg(test)]
            {
                self.cached_layouts = vec![];
                self.cached_layout_errors = vec![];
            }
        }
        let available_layouts = self.cached_layouts.clone();
        let creation_time = {
            // The socket is named by the stable session id, not the display name.
            let sock_path = zellij_utils::consts::session_id_socket_path(&self.session_id);
            std::fs::metadata(&sock_path)
                .ok()
                .and_then(|f| f.created().ok().or_else(|| f.modified().ok()))
                .and_then(|d| d.elapsed().ok())
                .map(|d| Duration::from_secs(d.as_secs()))
                .unwrap_or_default()
        };
        let session_info = SessionInfo {
            name: self.session_name.clone(),
            tabs: tab_infos,
            panes: pane_manifest,
            connected_clients: self.active_tab_ids.keys().len(),
            is_current_session: true,
            available_layouts,
            web_clients_allowed: self.web_sharing.web_clients_allowed(),
            web_client_count: self
                .connected_clients
                .borrow()
                .iter()
                .filter(|(_client_id, is_web_client)| **is_web_client)
                .count(),
            plugins: Default::default(), // these are filled in by the wasm thread
            tab_history: self.tab_history.clone(),
            pane_history: self
                .pane_history
                .iter()
                .map(|(k, v)| (*k, v.iter().map(|v| (*v).into()).collect()))
                .collect(),
            creation_time,
            attention_muted: self.attention.session_is_muted(),
        };
        self.bus
            .senders
            .send_to_background_jobs(BackgroundJob::ReportSessionInfo(
                self.session_name.to_owned(),
                session_info.clone(),
            ))
            .with_context(err_context)?;

        self.peer_sessions_cache
            .insert(self.session_name.clone(), session_info);
        let mut live_sessions: Vec<SessionInfo> =
            self.peer_sessions_cache.values().cloned().collect();
        for info in live_sessions.iter_mut() {
            info.is_current_session = info.name == self.session_name;
        }
        let resurrectable_sessions: Vec<(String, Duration)> = self
            .resurrectable_sessions_cache
            .iter()
            .map(|(n, d)| (n.clone(), *d))
            .collect();
        self.bus
            .senders
            .send_to_plugin(PluginInstruction::Update(vec![(
                None,
                None,
                Event::SessionUpdate(live_sessions, resurrectable_sessions),
            )]))
            .with_context(err_context)?;

        self.bus
            .senders
            .send_to_background_jobs(BackgroundJob::QueryZellijWebServerStatus)
            .with_context(err_context)?;

        self.report_mobile_state();
        Ok(())
    }
    fn report_mobile_state(&mut self) {
        let structured_clients = self.structured_render_clients.borrow();
        let web_client_ids: Vec<ClientId> = self
            .connected_clients
            .borrow()
            .iter()
            .filter(|(client_id, is_web_client)| {
                **is_web_client
                    && !structured_clients
                        .get(*client_id)
                        .map(|state| state.enabled)
                        .unwrap_or(false)
            })
            .map(|(client_id, _)| *client_id)
            .collect();
        drop(structured_clients);
        if web_client_ids.is_empty() {
            self.last_mobile_state_sent
                .retain(|client_id, _| self.connected_clients.borrow().contains_key(client_id));
            return;
        }

        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let now = Instant::now();
        let mut tabs: Vec<MobileTabPayload> = Vec::new();
        let mut panes: Vec<MobilePanePayload> = Vec::new();
        for tab in self.tabs.values() {
            tabs.push(MobileTabPayload {
                position: tab.position,
                name: tab.name.clone(),
                active: self.active_tab_ids.values().any(|i| i == &tab.id),
            });
            let activity = tab.pane_last_activity();
            for pane_info in tab.pane_infos() {
                if pane_info.is_suppressed || !pane_info.is_selectable {
                    continue;
                }
                let pane_id = if pane_info.is_plugin {
                    PaneId::Plugin(pane_info.id)
                } else {
                    PaneId::Terminal(pane_info.id)
                };
                let last_activity_secs_ago = self
                    .pane_output_activity
                    .get(&pane_id)
                    .map(|stamp| now.saturating_duration_since(stamp.at).as_secs())
                    .or_else(|| activity.get(&pane_id).copied())
                    .unwrap_or_default();
                panes.push(MobilePanePayload {
                    tab_position: tab.position,
                    pane_id: pane_info.id,
                    is_plugin: pane_info.is_plugin,
                    title: pane_info.title.clone(),
                    is_floating: pane_info.is_floating,
                    last_activity_secs_ago,
                });
            }
        }
        tabs.sort_by_key(|t| t.position);

        {
            let live_pane_ids: HashSet<PaneId> = self
                .tabs
                .values()
                .flat_map(|tab| tab.get_all_pane_ids())
                .collect();
            self.pane_output_activity
                .retain(|pane_id, _| live_pane_ids.contains(pane_id));
        }

        let sessions: Vec<MobileSessionPayload> = self
            .peer_sessions_cache
            .values()
            .map(|info| MobileSessionPayload {
                name: info.name.clone(),
                web_clients_allowed: info.web_clients_allowed,
                tab_count: info.tabs.len(),
                pane_count: info.panes.panes.values().map(|p| p.len()).sum(),
                connected_clients: info.connected_clients,
                creation_secs_ago: info.creation_time.as_secs(),
            })
            .collect();

        for client_id in web_client_ids {
            let active_pane = self
                .get_active_tab(client_id)
                .ok()
                .and_then(|tab| {
                    tab.get_active_pane_id_or_first_selectable(client_id)
                        .map(|pane_id| (tab.position, pane_id))
                })
                .map(|(tab_position, pane_id)| {
                    let (id, is_plugin) = match pane_id {
                        PaneId::Terminal(id) => (id, false),
                        PaneId::Plugin(id) => (id, true),
                    };
                    MobileActivePanePayload {
                        pane_id: id,
                        is_plugin,
                        tab_position,
                    }
                });

            let is_welcome_screen = active_pane
                .as_ref()
                .map(|ap| {
                    ap.is_plugin
                        && panes
                            .iter()
                            .find(|p| p.pane_id == ap.pane_id && p.is_plugin)
                            .map(|p| p.title == "welcome-screen")
                            .unwrap_or(false)
                })
                .unwrap_or(false);

            let prefs = self.mobile_web_prefs.get(&client_id).copied();
            let active_pane_is_fullscreen = self
                .get_active_tab(client_id)
                .ok()
                .map(|tab| tab.is_fullscreen_active())
                .unwrap_or(false);
            // Defaults must describe what the server has actually applied: a client that never
            // sent preferences has nothing fullscreened, and participates in the tab min-size
            // rule. Reporting an unapplied `single_pane` desynchronises the browser, which then
            // asserts the stale value on its next unrelated preference change.
            let render_prefs = zellij_utils::ipc::MobileRenderPrefsPayload {
                single_pane: prefs.map(|p| p.single_pane).unwrap_or(false),
                fit: prefs.map(|p| p.fit).unwrap_or(true),
                active_pane_is_fullscreen,
            };

            let desktop_client_connected = self.has_reference_client(client_id);
            let desktop_size =
                self.reference_size_for_client(client_id)
                    .map(|s| MobileSizePayload {
                        cols: s.cols,
                        rows: s.rows,
                    });

            let payload = MobileStatePayload {
                session_name: self.session_name.clone(),
                now_secs,
                is_welcome_screen,
                desktop_client_connected,
                desktop_size,
                active_pane,
                tabs: tabs.clone(),
                panes: panes.clone(),
                sessions: sessions.clone(),
                render_prefs,
            };

            let mut comparable = payload.clone();
            comparable.now_secs = 0;
            for pane in comparable.panes.iter_mut() {
                pane.last_activity_secs_ago = 0;
            }
            if self.last_mobile_state_sent.get(&client_id) == Some(&comparable) {
                continue;
            }

            if let Some(os_input) = &self.bus.os_input {
                let _ =
                    os_input.send_to_client(client_id, ServerToClientMsg::MobileState { payload });
            }
            self.last_mobile_state_sent.insert(client_id, comparable);
        }

        let connected = self.connected_clients.borrow();
        self.last_mobile_state_sent
            .retain(|client_id, _| connected.contains_key(client_id));
    }
    fn dump_layout_to_hd(&mut self) -> Result<()> {
        let err_context = || format!("Failed to log and report session state");
        let session_layout_metadata =
            self.get_layout_metadata(Some(self.default_shell.clone()), None);
        self.bus
            .senders
            .send_to_plugin(PluginInstruction::LogLayoutToHd(session_layout_metadata))
            .with_context(err_context)?;

        Ok(())
    }
    pub fn update_session_infos(
        &mut self,
        new_session_infos: BTreeMap<String, SessionInfo>,
        resurrectable_sessions: BTreeMap<String, Duration>,
        requesting_plugin: Option<(u32, ClientId)>,
    ) -> Result<()> {
        self.peer_sessions_cache = new_session_infos;
        self.resurrectable_sessions_cache = resurrectable_sessions;
        if let Some((plugin_id, client_id)) = requesting_plugin {
            self.bus
                .senders
                .send_to_plugin(PluginInstruction::Update(vec![(
                    Some(plugin_id),
                    Some(client_id),
                    Event::SessionUpdate(
                        self.peer_sessions_cache.values().cloned().collect(),
                        self.resurrectable_sessions_cache
                            .iter()
                            .map(|(n, c)| (n.clone(), c.clone()))
                            .collect(),
                    ),
                )]))
                .context("failed to update session info")?;
        }
        self.report_mobile_state();
        Ok(())
    }

    pub fn update_available_layouts(
        &mut self,
        layouts: Vec<LayoutInfo>,
        errors: Vec<LayoutWithError>,
    ) {
        self.cached_layouts = layouts;
        self.cached_layout_errors = errors;
    }

    pub fn start_rename_pane_with_pane_id(&mut self, pane_id: PaneId, client_id: ClientId) {
        let already_focused = self.get_active_pane_id(&client_id) == Some(pane_id);
        if !already_focused {
            self.focus_pane_with_id(pane_id, true, false, client_id)
                .non_fatal();
        }
        let mut found = false;
        for tab in self.tabs.values_mut() {
            if let Some(pane) = tab.get_pane_with_id_mut(pane_id) {
                pane.store_pane_name();
                pane.update_name("\0");
                pane.set_should_render(true);
                found = true;
                break;
            }
        }
        if found {
            self.rename_pane_targets.insert(client_id, pane_id);
            self.log_and_report_session_state().non_fatal();
        }
    }
    pub fn start_rename_tab_with_tab_id(&mut self, tab_id: usize, client_id: ClientId) {
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.prev_name = tab.name.clone();
            tab.name = String::new();
            self.rename_tab_targets.insert(client_id, tab_id);
            self.log_and_report_session_state().non_fatal();
        }
    }
    fn update_rename_target_pane_name(&mut self, buf: Vec<u8>, client_id: ClientId) -> bool {
        let Some(pane_id) = self.rename_pane_targets.get(&client_id).copied() else {
            return false;
        };
        let Ok(s) = str::from_utf8(&buf) else {
            return true;
        };
        let to_update = match s {
            "\0" | "\u{007F}" | "\u{0008}" => s.to_owned(),
            _ => clean_string_from_control_and_linebreak(s).to_string(),
        };
        for tab in self.tabs.values_mut() {
            if let Some(pane) = tab.get_pane_with_id_mut(pane_id) {
                pane.update_name(&to_update);
                pane.set_should_render(true);
                break;
            }
        }
        true
    }
    fn undo_rename_of_target_pane(&mut self, client_id: ClientId) -> bool {
        let Some(pane_id) = self.rename_pane_targets.get(&client_id).copied() else {
            return false;
        };
        for tab in self.tabs.values_mut() {
            if let Some(pane) = tab.get_pane_with_id_mut(pane_id) {
                pane.load_pane_name();
                pane.set_should_render(true);
                break;
            }
        }
        true
    }
    pub fn update_active_tab_name(&mut self, buf: Vec<u8>, client_id: ClientId) -> Result<()> {
        let err_context =
            || format!("failed to update active tabs name for client id: {client_id:?}");
        if let Some(tab_id) = self.rename_tab_targets.get(&client_id).copied() {
            let s = str::from_utf8(&buf)
                .with_context(|| format!("failed to construct tab name from buf: {buf:?}"))
                .with_context(err_context)?;
            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                match s {
                    "\0" => {
                        tab.name = String::new();
                    },
                    "\u{007F}" | "\u{0008}" => {
                        zellij_utils::graphemes::pop_cluster(&mut tab.name);
                    },
                    c => {
                        tab.name
                            .push_str(&clean_string_from_control_and_linebreak(c));
                    },
                }
            }
            return self
                .log_and_report_session_state()
                .with_context(err_context);
        }

        let client_id = if self.get_active_tab(client_id).is_ok() {
            Some(client_id)
        } else {
            self.get_first_client_id()
        };

        match client_id {
            Some(client_id) => {
                let s = str::from_utf8(&buf)
                    .with_context(|| format!("failed to construct tab name from buf: {buf:?}"))
                    .with_context(err_context)?;
                match self.get_active_tab_mut(client_id) {
                    Ok(active_tab) => {
                        match s {
                            "\0" => {
                                active_tab.name = String::new();
                            },
                            "\u{007F}" | "\u{0008}" => {
                                // delete and backspace keys
                                zellij_utils::graphemes::pop_cluster(&mut active_tab.name);
                            },
                            c => {
                                active_tab
                                    .name
                                    .push_str(&clean_string_from_control_and_linebreak(c));
                            },
                        }
                        self.log_and_report_session_state()
                            .with_context(err_context)
                    },
                    Err(err) => {
                        Err::<(), _>(err).with_context(err_context).non_fatal();
                        Ok(())
                    },
                }
            },
            None => Ok(()),
        }
    }
    pub fn undo_active_rename_tab(&mut self, client_id: ClientId) -> Result<()> {
        let err_context = || format!("failed to undo active tab rename for client {}", client_id);
        if let Some(tab_id) = self.rename_tab_targets.get(&client_id).copied() {
            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                if tab.name != tab.prev_name {
                    tab.name = tab.prev_name.clone();
                }
            }
            return self
                .log_and_report_session_state()
                .context("failed to undo renaming of target tab");
        }

        let client_id = if self.get_active_tab(client_id).is_ok() {
            Some(client_id)
        } else {
            self.get_first_client_id()
        };
        match client_id {
            Some(client_id) => {
                match self.get_active_tab_mut(client_id) {
                    Ok(active_tab) => {
                        if active_tab.name != active_tab.prev_name {
                            active_tab.name = active_tab.prev_name.clone();
                            self.log_and_report_session_state()
                                .context("failed to undo renaming of active tab")?;
                        }
                    },
                    Err(err) => Err::<(), _>(err).with_context(err_context).non_fatal(),
                };
                Ok(())
            },
            None => Ok(()),
        }
    }

    pub fn move_active_tab_to_left(&mut self, client_id: ClientId) -> Result<()> {
        let err_context = || "Failed to move active tab left";
        if self.tabs.len() < 2 {
            debug!("cannot move tab to left: only one tab exists");
            return Ok(());
        }
        let Some(client_id) = self.client_id(client_id) else {
            return Ok(());
        };

        match self.get_active_tab(client_id) {
            Ok(active_tab) => {
                let active_tab_pos = active_tab.position;
                if active_tab_pos == 0 {
                    self.rotate_tab_positions_left();
                } else {
                    self.switch_tabs(active_tab_pos, active_tab_pos.saturating_sub(1));
                }
                self.log_and_report_session_state()
                    .context("failed to move tab to left")?;
            },
            Err(err) => Err::<(), _>(err).with_context(err_context).non_fatal(),
        }
        Ok(())
    }

    fn client_id(&mut self, client_id: ClientId) -> Option<ClientId> {
        if self.get_active_tab(client_id).is_ok() {
            Some(client_id)
        } else {
            self.get_first_client_id()
        }
    }

    /// Switches tabs at two positions, swapping their display order.
    ///
    /// # Arguments
    /// * `active_tab_pos` - Current position of active tab (0-based)
    /// * `other_tab_pos` - Position to swap with (0-based)
    ///
    /// NOTE: this expects positions rather than IDs (see distinction at top of file)
    fn switch_tabs(&mut self, active_tab_pos: usize, other_tab_pos: usize) {
        let Some(active_tab_id) = self
            .tabs
            .values()
            .find(|t| t.position == active_tab_pos)
            .map(|t| t.id)
        else {
            log::error!("Failed to find active tab at position: {}", active_tab_pos);
            return;
        };
        let Some(other_tab_id) = self
            .tabs
            .values()
            .find(|t| t.position == other_tab_pos)
            .map(|t| t.id)
        else {
            log::error!(
                "Failed to find tab to switch to at position: {}",
                other_tab_pos
            );
            return;
        };

        if active_tab_id == other_tab_id {
            log::error!("Cannot switch tab {} with itself", active_tab_id);
            return;
        }
        let Some(mut active_tab) = self.tabs.remove(&active_tab_id) else {
            warn!("failed to switch tabs: tab {} not found", active_tab_id);
            return;
        };
        let Some(mut other_tab) = self.tabs.remove(&other_tab_id) else {
            warn!("failed to switch tabs: tab {} not found", other_tab_id);
            self.tabs.insert(active_tab_id, active_tab);
            return;
        };

        std::mem::swap(&mut active_tab.position, &mut other_tab.position);

        self.tabs.insert(active_tab_id, active_tab);
        self.tabs.insert(other_tab_id, other_tab);
    }

    fn rotate_tab_positions_left(&mut self) {
        let last_position = self.tabs.len().saturating_sub(1);
        for tab in self.tabs.values_mut() {
            tab.position = if tab.position == 0 {
                last_position
            } else {
                tab.position.saturating_sub(1)
            };
        }
    }

    fn rotate_tab_positions_right(&mut self) {
        let num_tabs = self.tabs.len();
        for tab in self.tabs.values_mut() {
            tab.position = (tab.position + 1) % num_tabs;
        }
    }

    pub fn move_active_tab_to_right(&mut self, client_id: ClientId) -> Result<()> {
        let err_context = || "Failed to move active tab right ";
        if self.tabs.len() < 2 {
            debug!("cannot move tab to right: only one tab exists");
            return Ok(());
        }
        let Some(client_id) = self.client_id(client_id) else {
            return Ok(());
        };

        match self.get_active_tab(client_id) {
            Ok(active_tab) => {
                let active_tab_pos = active_tab.position;
                if active_tab_pos == self.tabs.len().saturating_sub(1) {
                    self.rotate_tab_positions_right();
                } else {
                    self.switch_tabs(active_tab_pos, active_tab_pos + 1);
                }
                self.log_and_report_session_state()
                    .context("failed to move tab to the right")?;
            },
            Err(err) => Err::<(), _>(err).with_context(err_context).non_fatal(),
        }
        Ok(())
    }

    pub fn move_tab_by_id(&mut self, tab_id: usize, direction: Direction) -> Result<bool> {
        if !self.tabs.contains_key(&tab_id) {
            log::error!("Tab with id {} not found", tab_id);
            return Ok(false);
        }
        if self.tabs.len() < 2 {
            return Ok(true);
        }
        if let Some(tab) = self.tabs.get(&tab_id) {
            let tab_pos = tab.position;
            let num_tabs = self.tabs.len();
            match direction {
                Direction::Left => {
                    if tab_pos == 0 {
                        self.rotate_tab_positions_left();
                    } else {
                        self.switch_tabs(tab_pos, tab_pos.saturating_sub(1));
                    }
                },
                Direction::Right => {
                    if tab_pos == num_tabs.saturating_sub(1) {
                        self.rotate_tab_positions_right();
                    } else {
                        self.switch_tabs(tab_pos, tab_pos + 1);
                    }
                },
                _ => return Ok(true),
            }
            self.log_and_report_session_state().non_fatal();
        }
        Ok(true)
    }

    pub fn move_tab_to_position(&mut self, tab_id: usize, position: usize) -> bool {
        let Some(current_position) = self.tabs.get(&tab_id).map(|t| t.position) else {
            log::error!("Tab with id {} not found", tab_id);
            return false;
        };
        let target = position.min(self.tabs.len().saturating_sub(1));
        if target == current_position {
            return true;
        }
        for tab in self.tabs.values_mut() {
            if tab.id == tab_id {
                tab.position = target;
            } else if current_position < target
                && tab.position > current_position
                && tab.position <= target
            {
                tab.position -= 1;
            } else if target < current_position
                && tab.position >= target
                && tab.position < current_position
            {
                tab.position += 1;
            }
        }
        self.log_and_report_session_state().non_fatal();
        true
    }

    pub fn change_mode(
        &mut self,
        new_mode: InputMode,
        base_mode: Option<InputMode>,
        client_id: ClientId,
    ) -> Result<()> {
        self.ensure_client_keybinds(client_id);
        let mut mode_info = self
            .mode_info
            .get(&client_id)
            .cloned()
            .unwrap_or_else(|| self.default_mode_info.clone());
        let previous_mode = mode_info.mode;
        mode_info.mode = new_mode;
        mode_info.base_mode = base_mode;
        let pending_session_rename = if new_mode == InputMode::RenameSession {
            if !self.session_rename_drafts.contains_key(&client_id) {
                self.session_rename_drafts
                    .insert(client_id, self.session_name.clone());
            }
            None
        } else {
            self.session_rename_drafts.remove(&client_id)
        };
        let session_rename_error = match pending_session_rename {
            Some(new_name) if new_name != self.session_name => self.rename_session(new_name)?.err(),
            _ => None,
        };
        let displayed_session_name = self.displayed_session_name(client_id);
        if mode_info.session_name.as_ref() != Some(&displayed_session_name) {
            mode_info.session_name = Some(displayed_session_name);
        }
        mode_info.remote_client = self.client_location(client_id);

        // If we leave the Search-related modes, we need to clear all previous searches
        let search_related_modes = [InputMode::EnterSearch, InputMode::Search, InputMode::Scroll];
        if search_related_modes.contains(&previous_mode)
            && !search_related_modes.contains(&mode_info.mode)
        {
            active_tab!(self, client_id, |tab: &mut Tab| tab.clear_search(client_id));
        }

        if mode_info.mode != InputMode::RenameTab {
            self.rename_tab_targets.remove(&client_id);
        }
        if mode_info.mode != InputMode::RenamePane {
            self.rename_pane_targets.remove(&client_id);
        }

        if mode_info.mode == InputMode::RenameTab
            && !self.rename_tab_targets.contains_key(&client_id)
        {
            if let Ok(active_tab) = self.get_active_tab_mut(client_id) {
                active_tab.prev_name = active_tab.name.clone();
            }
        }

        if mode_info.mode == InputMode::RenamePane
            && !self.rename_pane_targets.contains_key(&client_id)
        {
            if let Ok(active_tab) = self.get_active_tab_mut(client_id) {
                if let Some(active_pane) =
                    active_tab.get_active_pane_or_floating_pane_mut(client_id)
                {
                    active_pane.store_pane_name();
                }
            }
        }

        self.style = mode_info.style;
        self.propagate_mode_info(mode_info, client_id)?;
        if let Some(error_text) = session_rename_error {
            log::error!("{}", error_text);
            self.show_session_rename_error(client_id, error_text);
        }
        Ok(())
    }

    fn displayed_session_name(&self, client_id: ClientId) -> String {
        self.session_rename_drafts
            .get(&client_id)
            .cloned()
            .unwrap_or_else(|| self.session_name.clone())
    }

    fn refresh_displayed_session_name(&mut self, client_id: ClientId) -> Result<()> {
        let mut mode_info = self
            .mode_info
            .get(&client_id)
            .cloned()
            .unwrap_or_else(|| self.default_mode_info.clone());
        mode_info.session_name = Some(self.displayed_session_name(client_id));
        self.propagate_mode_info(mode_info, client_id)
    }

    pub fn update_session_name_draft(&mut self, buf: Vec<u8>, client_id: ClientId) -> Result<()> {
        let in_rename_mode = self
            .mode_info
            .get(&client_id)
            .map(|mode_info| mode_info.mode == InputMode::RenameSession)
            .unwrap_or(false);
        if !in_rename_mode {
            return Ok(());
        }
        let Ok(s) = str::from_utf8(&buf) else {
            return Ok(());
        };
        let current_name = self.session_name.clone();
        let draft = self
            .session_rename_drafts
            .entry(client_id)
            .or_insert(current_name);
        match s {
            "\0" => draft.clear(),
            "\u{007F}" | "\u{0008}" => {
                zellij_utils::graphemes::pop_cluster(draft);
            },
            c => draft.push_str(&clean_string_from_control_and_linebreak(c)),
        }
        self.refresh_displayed_session_name(client_id)
    }

    pub fn undo_session_rename(&mut self, client_id: ClientId) -> Result<()> {
        if self.session_rename_drafts.remove(&client_id).is_some() {
            self.refresh_displayed_session_name(client_id)?;
        }
        Ok(())
    }

    pub fn rename_session(&mut self, name: String) -> Result<std::result::Result<(), String>> {
        if let Err(error_text) = zellij_utils::sessions::validate_session_name(&name) {
            return Ok(Err(error_text));
        }
        let (_, resurrectable_sessions) = crate::background_jobs::scan_session_list_default_dirs(
            &self.session_name,
            &[],
            &BTreeMap::new(),
        );
        let running_session_exists = zellij_utils::sessions::get_sessions()
            .map(|sessions| sessions.iter().any(|(session, _)| session == &name))
            .unwrap_or(false);
        if self.peer_sessions_cache.contains_key(&name) || running_session_exists {
            return Ok(Err("A session by this name already exists.".to_owned()));
        }
        if self.resurrectable_sessions_cache.contains_key(&name)
            || resurrectable_sessions.contains_key(&name)
        {
            return Ok(Err(
                "A resurrectable session by this name exists, cannot use this name.".to_owned(),
            ));
        }
        let err_context = || format!("Failed to rename session");
        let old_session_name = self.session_name.clone();

        self.session_name = name.clone();
        self.default_mode_info.session_name = Some(name.clone());
        for (_client_id, mode_info) in self.mode_info.iter_mut() {
            mode_info.session_name = Some(name.clone());
        }
        for (_, tab) in self.tabs.iter_mut() {
            tab.rename_session(name.clone()).with_context(err_context)?;
        }
        let clients_with_drafts: Vec<ClientId> =
            self.session_rename_drafts.keys().copied().collect();
        for client_id in clients_with_drafts {
            self.refresh_displayed_session_name(client_id)
                .with_context(err_context)?;
        }

        zellij_utils::sessions::rename_session(&self.session_id, &name);

        self.peer_sessions_cache.remove(&old_session_name);
        self.log_and_report_session_state()
            .with_context(err_context)?;

        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::SessionRenamed(name.clone()));
        let _ = self
            .bus
            .senders
            .send_to_background_jobs(BackgroundJob::SessionSuggestions(
                crate::session_suggestions::SessionSuggestionsJob::SessionRenamed {
                    old_name: old_session_name,
                    new_name: name.clone(),
                },
            ));

        set_session_name(name.clone());
        let connected_client_ids: Vec<ClientId> = self.active_tab_ids.keys().copied().collect();
        for client_id in connected_client_ids {
            if let Some(os_input) = &mut self.bus.os_input {
                let _ = os_input.send_to_client(
                    client_id,
                    ServerToClientMsg::RenamedSession { name: name.clone() },
                );
            }
        }
        Ok(Ok(()))
    }

    fn propagate_mode_info(&mut self, mut mode_info: ModeInfo, client_id: ClientId) -> Result<()> {
        mode_info.hidden_bars = self.hidden_bars.clone();
        self.mode_info.insert(client_id, mode_info.clone());
        for tab in self.tabs.values_mut() {
            tab.change_mode_info(mode_info.clone(), client_id);
            tab.mark_active_pane_for_rerender(client_id);
            tab.update_input_modes()?;
        }
        // Notify background plugins subscribed to ModeUpdate
        let mut bg_updates = vec![];
        for (bg_pid, bg_cid) in self.background_plugin_ids_subscribed_to(EventType::ModeUpdate) {
            if bg_cid == client_id {
                bg_updates.push((
                    Some(bg_pid),
                    Some(bg_cid),
                    Event::ModeUpdate(mode_info.clone()),
                ));
            }
        }
        if !bg_updates.is_empty() {
            self.bus
                .senders
                .send_to_plugin(PluginInstruction::Update(bg_updates))
                .context("failed to update background plugins with mode info")?;
        }
        if self.nested_via_client_id == Some(client_id) {
            self.report_upward();
        }
        self.report_live_views();
        self.update_mode_hints(client_id);
        self.report_mode_to_event_subscribers(client_id);
        Ok(())
    }

    fn current_mode_for_client(&self, client_id: ClientId) -> (InputMode, Option<InputMode>) {
        self.mode_info
            .get(&client_id)
            .map(|mode_info| (mode_info.mode, mode_info.base_mode))
            .unwrap_or((
                self.default_mode_info.mode,
                self.default_mode_info.base_mode,
            ))
    }

    fn keybinds_for_client(&self, client_id: ClientId) -> KeybindsVec {
        self.client_keybinds
            .get(&client_id)
            .unwrap_or(&self.default_keybinds)
            .as_ref()
            .clone()
    }

    fn update_keybinds(&mut self, new_keybinds: SharedKeybinds, client_id: ClientId) {
        self.default_keybinds = new_keybinds.clone();
        if self.connected_clients_contains(&client_id) {
            self.client_keybinds.insert(client_id, new_keybinds);
        }
    }

    fn ensure_client_keybinds(&mut self, client_id: ClientId) {
        if !self.client_keybinds.contains_key(&client_id) {
            self.client_keybinds
                .insert(client_id, self.default_keybinds.clone());
        }
    }

    // Keep the client's mode in sync with the pane it just focused: entering a scrolled
    // pane switches to Scroll so its position is navigable, leaving it returns to the
    // default mode. Only the default<->Scroll pair is touched (Normal by default, Locked
    // under unlock-first), so a client in another mode (Pane, Tab, Search, ...) is never
    // pulled out of it. See #638.
    fn sync_scroll_mode_on_focus(&mut self, client_id: ClientId) -> Result<()> {
        if !self.scroll_mode_sync {
            return Ok(());
        }
        // fork addition: `input_while_scrolled` decides whether the implicit sync runs at
        // all. Guarding here disables every call site at once, because both
        // sync_scroll_mode_if_scroll_changed and sync_scroll_mode_for_pane_id funnel through
        // this function. An explicit SwitchToMode "Scroll" goes through change_mode and is
        // untouched by the option.
        if !self.implicit_scroll_mode_sync_enabled() {
            return Ok(());
        }
        // base_mode is the default config reloads keep current; .mode is the fallback.
        let default_mode = self
            .default_mode_info
            .base_mode
            .unwrap_or(self.default_mode_info.mode);
        if default_mode == InputMode::Scroll {
            return Ok(());
        }
        let current_mode = match self.mode_info.get(&client_id) {
            Some(mode_info) => mode_info.mode,
            None if self.active_tab_ids.contains_key(&client_id) => default_mode,
            None => return Ok(()),
        };
        let active_pane_is_scrolled = self.active_pane_is_scrolled(client_id);
        let new_mode = match (current_mode, active_pane_is_scrolled) {
            (mode, true) if mode == default_mode => InputMode::Scroll,
            (InputMode::Scroll, false) => default_mode,
            _ => return Ok(()),
        };
        // Route through the server like SwitchToMode does, so the client's authoritative
        // input mode (current_input_modes, used for keybind resolution) is updated and not
        // just the mode_info used for rendering. A direct change_mode() would desync the
        // two: the status line would show Scroll while keys still resolved in Normal.
        self.bus
            .senders
            .send_to_server(ServerInstruction::ChangeMode(client_id, new_mode, None))
            .with_context(|| format!("failed to sync scroll mode on focus for client {client_id}"))
    }
    // fork addition: true only under `input_while_scrolled "scroll-mode"`, the upstream
    // behaviour. `jump` and `stay` both mean "no implicit mode switch"; they differ only in
    // what a keypress does to the viewport, which Tab decides.
    fn implicit_scroll_mode_sync_enabled(&self) -> bool {
        *self.input_while_scrolled.borrow() == InputWhileScrolled::ScrollMode
    }
    fn active_pane_is_scrolled(&self, client_id: ClientId) -> bool {
        self.get_active_tab(client_id)
            .map(|tab| tab.active_pane_is_scrolled(client_id))
            .unwrap_or(false)
    }
    fn sync_scroll_mode_if_scroll_changed(
        &mut self,
        client_id: ClientId,
        was_scrolled: bool,
    ) -> Result<()> {
        if self.active_pane_is_scrolled(client_id) == was_scrolled {
            return Ok(());
        }
        self.sync_scroll_mode_on_focus(client_id)
    }
    fn sync_scroll_mode_for_pane_id(&mut self, pane_id: PaneId) -> Result<()> {
        let client_ids: Vec<ClientId> = self.active_tab_ids.keys().copied().collect();
        for client_id in client_ids {
            if self.get_active_pane_id(&client_id) == Some(pane_id) {
                self.sync_scroll_mode_on_focus(client_id)?;
            }
        }
        Ok(())
    }
    pub fn change_mode_for_all_clients(
        &mut self,
        new_mode: InputMode,
        base_mode: Option<InputMode>,
    ) -> Result<()> {
        let err_context = || {
            format!(
                "failed to change input mode to {:?} for all clients",
                new_mode
            )
        };

        let connected_client_ids: Vec<ClientId> = self.active_tab_ids.keys().copied().collect();
        for client_id in connected_client_ids {
            self.change_mode(new_mode, base_mode, client_id)
                .with_context(err_context)?;
        }
        Ok(())
    }
    /// The tab list as a plugin drawing a tab bar sees it: one entry per tab, id, position, name.
    ///
    /// Deliberately excludes which tab is active and everything else that changes while the tabs
    /// themselves do not - this exists to tell "the tab list changed" from "something else did",
    /// and the something else is the frequent case.
    fn tab_structure(&self) -> Vec<(usize, usize, String)> {
        self.tabs
            .values()
            .map(|tab| (tab.id, tab.position, tab.name.clone()))
            .collect()
    }
    /// Every tab's plugins, for the events where the tabs a user is NOT looking at have to be
    /// right the moment they become visible - which is only the ones that change the tab list
    /// itself. Holds no background plugins: those have no tab, and are served client-independently.
    fn all_tab_plugin_ids(&self) -> Vec<PluginId> {
        let mut plugin_ids = Vec::new();
        for tab in self.tabs.values() {
            // upstream: suppressed plugins still hear about the tab list, to decide to show again
            for plugin_id in tab.get_plugin_ids_including_suppressed() {
                if !plugin_ids.contains(&plugin_id) {
                    plugin_ids.push(plugin_id);
                }
            }
        }
        plugin_ids
    }
    /// Collect the plugin IDs living in a client's active tab.
    fn active_tab_plugin_ids(&self, client_id: ClientId) -> Vec<PluginId> {
        let mut plugin_ids = Vec::new();
        // Active-tab plugins, including suppressed ones so they can decide to show themselves
        if let Some(active_tab_id) = self.active_tab_ids.get(&client_id) {
            if let Some(tab) = self.tabs.get(active_tab_id) {
                plugin_ids.extend(tab.get_plugin_ids_including_suppressed());
                for popup_plugin_id in tab.popup_plugin_ids_for_client(client_id) {
                    if !plugin_ids.contains(&popup_plugin_id) {
                        plugin_ids.push(popup_plugin_id);
                    }
                }
            }
        }
        plugin_ids
    }
    /// Collect the background plugins subscribed to an event type, client-independently.
    ///
    /// A background plugin has no client of its own: the ClientId in the key is the id it was
    /// loaded with, which the plugin map needs in order to address the instance. That client may
    /// have detached long ago, or the id may since have been recycled to an unrelated client, so
    /// it must never be used to decide *whether* to deliver - only where to deliver to.
    ///
    /// A plugin whose pane lives in a tab is not background, whatever the subscription map says:
    /// the plugin thread files a plugin as background when it was loaded without a tab index, and
    /// a plugin loading another one into a visible floating pane passes no tab index either. Such
    /// a plugin is served as an active-tab plugin, so serving it here too would deliver twice. The
    /// pane can also move between tabs, so tab ownership is checked at dispatch time, not at load.
    fn background_plugin_ids_subscribed_to(
        &self,
        event_type: EventType,
    ) -> Vec<(PluginId, ClientId)> {
        let plugin_ids_in_tabs = self.all_tab_plugin_ids();
        self.background_plugin_subscriptions
            .iter()
            .filter(|(_, subs)| subs.contains(&event_type))
            .map(|((bg_pid, bg_cid), _)| (*bg_pid, *bg_cid))
            .filter(|(bg_pid, _)| !plugin_ids_in_tabs.contains(bg_pid))
            .collect()
    }
    /// Collect plugin IDs that should receive a broadcast event for a given client.
    /// Returns plugin IDs from the client's active tab plus background plugins
    /// subscribed to the given event type.
    fn targeted_plugin_ids(&self, client_id: ClientId, event_type: EventType) -> Vec<PluginId> {
        if let Some((target_plugin_id, target_client_id)) = self.state_report_target {
            return if target_client_id == client_id {
                vec![target_plugin_id]
            } else {
                vec![]
            };
        }
        let mut plugin_ids = self.active_tab_plugin_ids(client_id);
        // Background plugins subscribed to this event type
        for (bg_pid, bg_cid) in self.background_plugin_ids_subscribed_to(event_type) {
            if bg_cid == client_id && !plugin_ids.contains(&bg_pid) {
                plugin_ids.push(bg_pid);
            }
        }
        plugin_ids
    }
    /// Broadcast a ModeUpdate event to active-tab plugins and subscribed background plugins.
    pub fn broadcast_mode_update(
        &mut self,
        mode_info: ModeInfo,
        target_client_id: Option<ClientId>,
    ) -> Result<()> {
        let mut plugin_updates = vec![];
        let client_ids: Vec<ClientId> = if let Some(cid) = target_client_id {
            vec![cid]
        } else {
            self.active_tab_ids.keys().copied().collect()
        };
        for client_id in client_ids {
            let plugin_ids = self.targeted_plugin_ids(client_id, EventType::ModeUpdate);
            for plugin_id in plugin_ids {
                plugin_updates.push((
                    Some(plugin_id),
                    Some(client_id),
                    Event::ModeUpdate(mode_info.clone()),
                ));
            }
        }
        if !plugin_updates.is_empty() {
            self.bus
                .senders
                .send_to_plugin(PluginInstruction::Update(plugin_updates))
                .context("failed to broadcast mode update")?;
        }
        Ok(())
    }
    pub fn move_focus_left_or_previous_tab(&mut self, client_id: ClientId) -> Result<()> {
        let err_context = || {
            format!(
                "failed to move focus left or to previous tab for client {}",
                client_id
            )
        };

        let client_id = if self.get_active_tab(client_id).is_ok() {
            Some(client_id)
        } else {
            self.get_first_client_id()
        };
        if let Some(client_id) = client_id {
            match self.get_active_tab_mut(client_id) {
                Ok(active_tab) => {
                    active_tab
                        .move_focus_left(client_id)
                        .and_then(|success| {
                            if !success {
                                if self.tabs.len() == 1 {
                                    self.bubble_focus_to_host(client_id, Direction::Left);
                                    Ok(())
                                } else {
                                    self.switch_tab_prev(Some(Direction::Left), true, client_id)
                                        .context("failed to move focus to previous tab")
                                }
                            } else {
                                Ok(())
                            }
                        })
                        .with_context(err_context)?;
                },
                Err(err) => Err::<(), _>(err).with_context(err_context).non_fatal(),
            };
        }
        self.log_and_report_session_state()
            .with_context(err_context)?;
        Ok(())
    }
    pub fn move_focus_right_or_next_tab(&mut self, client_id: ClientId) -> Result<()> {
        let err_context = || {
            format!(
                "failed to move focus right or to next tab for client {}",
                client_id
            )
        };

        let client_id = if self.get_active_tab(client_id).is_ok() {
            Some(client_id)
        } else {
            self.get_first_client_id()
        };

        if let Some(client_id) = client_id {
            match self.get_active_tab_mut(client_id) {
                Ok(active_tab) => {
                    active_tab
                        .move_focus_right(client_id)
                        .and_then(|success| {
                            if !success {
                                if self.tabs.len() == 1 {
                                    self.bubble_focus_to_host(client_id, Direction::Right);
                                    Ok(())
                                } else {
                                    self.switch_tab_next(Some(Direction::Right), true, client_id)
                                        .context("failed to move focus to next tab")
                                }
                            } else {
                                Ok(())
                            }
                        })
                        .with_context(err_context)?;
                },
                Err(err) => Err::<(), _>(err).with_context(err_context).non_fatal(),
            };
        }
        self.log_and_report_session_state()
            .with_context(err_context)?;
        Ok(())
    }
    pub fn toggle_tab(&mut self, client_id: ClientId) -> Result<()> {
        let tab = self
            .get_previous_tab(client_id)
            .context("failed to toggle tabs")?;
        if let Some(t) = tab {
            let position = t.position;
            self.go_to_tab(position + 1, client_id)
                .context("failed to toggle tabs")?;
        };

        self.log_and_report_session_state()
            .context("failed to toggle tabs")?;
        self.render(None)
    }

    pub fn focus_plugin_pane(
        &mut self,
        run_plugin: &RunPluginOrAlias,
        should_float: bool,
        move_to_focused_tab: bool,
        should_be_in_place: bool,
        client_id: ClientId,
        completion_tx: &mut Option<NotificationEnd>,
    ) -> Result<bool> {
        // true => found and focused, false => not
        let err_context = || format!("failed to focus_plugin_pane");
        if let Some(plugin_id) = self.focus_popup_plugin_as_floating_pane(run_plugin, client_id) {
            if let Some(ref mut completion) = completion_tx {
                completion.set_affected_pane_id(PaneId::Plugin(plugin_id));
            }
            return Ok(true);
        }
        let mut tab_index_and_plugin_pane_id = None;
        let mut plugin_pane_to_move_to_active_tab = None;
        let focused_tab_index = *self.active_tab_ids.get(&client_id).unwrap_or(&0);
        let can_move_to_focused_tab = move_to_focused_tab && self.get_active_tab(client_id).is_ok();
        let all_tabs = self.get_tabs_mut();
        for (tab_index, tab) in all_tabs.iter_mut() {
            let found = tab
                .find_plugin(&run_plugin)
                .filter(|pane_id| match pane_id {
                    PaneId::Plugin(plugin_id) => !tab.has_popup_plugin(*plugin_id),
                    PaneId::Terminal(_) => true,
                });
            if let Some(plugin_pane_id) = found {
                tab_index_and_plugin_pane_id = Some((*tab_index, plugin_pane_id));
                if can_move_to_focused_tab && focused_tab_index != *tab_index {
                    plugin_pane_to_move_to_active_tab = tab.extract_pane(plugin_pane_id, true);
                }

                break;
            }
        }
        if let Some(plugin_pane_to_move_to_active_tab) = plugin_pane_to_move_to_active_tab.take() {
            let pane_id = plugin_pane_to_move_to_active_tab.pid();
            let new_active_tab = self.get_active_tab_mut(client_id)?;

            if should_float {
                new_active_tab.show_floating_panes();
                new_active_tab.add_floating_pane(
                    plugin_pane_to_move_to_active_tab,
                    pane_id,
                    None,
                    true,
                    Some(client_id),
                )?;
            // TODO: also should_be_in_place
            } else {
                new_active_tab.hide_floating_panes();
                new_active_tab.add_tiled_pane(
                    plugin_pane_to_move_to_active_tab,
                    pane_id,
                    false,
                    Some(client_id),
                )?;
            }
            // Set affected pane ID for CLI client output
            if let Some(ref mut completion) = completion_tx {
                completion.set_affected_pane_id(pane_id);
            }
            return Ok(true);
        }
        match tab_index_and_plugin_pane_id {
            Some((tab_index, plugin_pane_id)) => {
                self.go_to_tab(tab_index + 1, client_id)?;
                self.tabs
                    .get_mut(&tab_index)
                    .with_context(err_context)?
                    .focus_pane_with_id(plugin_pane_id, should_float, should_be_in_place, client_id)
                    .context("failed to focus plugin pane")?;
                self.log_and_report_session_state()
                    .with_context(err_context)?;
                // Set affected pane ID for CLI client output
                if let Some(ref mut completion) = completion_tx {
                    completion.set_affected_pane_id(plugin_pane_id);
                }
                Ok(true)
            },
            None => Ok(false),
        }
    }

    /// Whether a pane the session was asked to make is actually in a tab.
    ///
    /// A pane is asked for by an id that exists before the pane does: the pty is spawned first and
    /// the tab is offered it afterwards. A tab may decline - it has no size until a client has
    /// attached to it once, and some placements need a focused pane there is none of - and it
    /// declines by dropping the pty, silently. So this is the only thing that separates "made" from
    /// "asked for", and a report that names a pane has to pass through it first.
    ///
    /// Suppressed panes count: a pane opened in place of another is real and addressable, and the
    /// pane it replaced is still there behind it.
    pub fn pane_exists(&self, pane_id: &PaneId) -> bool {
        self.tabs.values().any(|tab| tab.has_pane_with_pid(pane_id))
    }
    pub fn focus_pane_with_id(
        &mut self,
        pane_id: PaneId,
        should_float_if_hidden: bool,
        should_open_in_place: bool,
        client_id: ClientId,
    ) -> Result<()> {
        let err_context = || format!("failed to focus_plugin_pane");
        let tab_index = self
            .tabs
            .iter()
            .find(|(_tab_index, tab)| tab.has_pane_with_pid(&pane_id))
            .map(|(_tab_index, tab)| tab.position);
        match tab_index {
            Some(tab_index) => {
                self.go_to_tab(tab_index + 1, client_id)?;
                self.tabs
                    .iter_mut()
                    .find(|(_, t)| t.position == tab_index)
                    .map(|(_, t)| {
                        t.focus_pane_with_id(
                            pane_id,
                            should_float_if_hidden,
                            should_open_in_place,
                            client_id,
                        )
                    })
                    .with_context(err_context)
                    .non_fatal();
            },
            None => {
                log::error!("Could not find pane with id: {:?}", pane_id);
            },
        };
        Ok(())
    }
    pub fn rerun_command_pane_with_id(
        &mut self,
        terminal_pane_id: u32,
        completion_tx: Option<NotificationEnd>,
    ) -> bool {
        for tab in self.tabs.values_mut() {
            if tab.has_pane_with_pid(&PaneId::Terminal(terminal_pane_id)) {
                return tab.rerun_terminal_pane_with_id(terminal_pane_id, completion_tx);
            }
        }
        log::error!(
            "Failed to find terminal pane with id: {} to run",
            terminal_pane_id
        );
        false
    }
    pub fn resize_pane_with_id(&mut self, resize: ResizeStrategy, pane_id: PaneId) {
        let mut resized_tab_id = None;
        for tab in self.tabs.values_mut() {
            if tab.has_pane_with_pid(&pane_id) {
                tab.resize_pane_with_id(resize, pane_id).non_fatal();
                resized_tab_id = Some(tab.id);
                break;
            }
        }
        match resized_tab_id {
            Some(tab_id) => self.release_structured_delivery_for_tab(tab_id),
            None => log::error!("Failed to find pane with id: {:?} to resize", pane_id),
        }
    }
    pub fn break_pane(
        &mut self,
        default_shell: Option<TerminalAction>,
        default_layout: Box<Layout>,
        client_id: ClientId,
    ) -> Result<()> {
        let err_context = || "failed break pane out of tab".to_string();
        let active_tab = self.get_active_tab_mut(client_id)?;
        let source_tab_id = active_tab.id;
        let active_pane_id = active_tab
            .get_active_pane_id(client_id)
            .with_context(err_context)?;
        if active_tab.get_selectable_tiled_panes_count() > 1
            || active_tab.get_visible_selectable_floating_panes_count() > 0
            || active_tab.pane_is_stack_list_member(&active_pane_id)
        {
            let pane_location = active_tab.pane_location(&active_pane_id);
            let active_pane = active_tab
                .extract_pane(active_pane_id, false)
                .with_context(err_context)?;
            let active_pane_run_instruction = active_pane.invoked_with().clone();
            let tab_index = self.get_new_tab_id();
            let swap_layouts = (
                default_layout.swap_tiled_layouts.clone(),
                default_layout.swap_floating_layouts.clone(),
            );
            if let Err(e) = self.new_tab(tab_index, swap_layouts, None, Some(client_id)) {
                self.return_pane_to_tab(source_tab_id, active_pane, pane_location);
                return Err(e).with_context(err_context);
            }
            let Some(tab) = self.tabs.get_mut(&tab_index) else {
                self.return_pane_to_tab(source_tab_id, active_pane, pane_location);
                return Err(anyhow!("new tab {} not found", tab_index)).with_context(err_context);
            };
            let (mut tiled_panes_layout, floating_panes_layout) = default_layout.new_tab();
            let without_relayout = true;
            tab.add_tiled_pane(
                active_pane,
                active_pane_id,
                without_relayout,
                Some(client_id),
            )?;
            tiled_panes_layout.ignore_run_instruction(active_pane_run_instruction.clone());
            let should_change_focus_to_new_tab = true;
            let is_web_client = self
                .connected_clients
                .borrow()
                .get(&client_id)
                .copied()
                .unwrap_or(false);
            self.bus.senders.send_to_plugin(PluginInstruction::NewTab(
                None,
                default_shell,
                Some(tiled_panes_layout),
                floating_panes_layout,
                tab_index,
                None,  // initial_panes
                false, // block_on_first_terminal
                should_change_focus_to_new_tab,
                (client_id, is_web_client),
                None,
            ))?;
        } else {
            self.bus
                .senders
                .send_to_background_jobs(BackgroundJob::DisplayPaneError(
                    vec![active_pane_id],
                    "Cannot break single pane out!".into(),
                ))
                .with_context(err_context)?;
        }
        Ok(())
    }
    /// The requested panes no tab owns, in the order they were asked for.
    ///
    /// `break_multiple_panes_*` skips a pane it cannot find, so without this check a request naming
    /// only stale ids moves nothing and reports success - and, for a new tab, leaves an empty tab
    /// behind.
    pub fn panes_not_found(&self, pane_ids: &[PaneId]) -> Vec<PaneId> {
        pane_ids
            .iter()
            .copied()
            .filter(|pane_id| {
                !self
                    .tabs
                    .values()
                    .any(|tab| tab.has_non_suppressed_pane_with_pid(pane_id))
            })
            .collect()
    }

    pub fn break_multiple_panes_to_new_tab(
        &mut self,
        pane_ids: Vec<PaneId>,
        default_shell: Option<TerminalAction>,
        should_change_focus_to_new_tab: bool,
        new_tab_name: Option<String>,
        client_id: ClientId,
    ) -> Result<usize> {
        let err_context = || "failed break multiple panes to a new tab".to_string();

        let all_tabs = self.get_tabs_mut();
        let mut extracted_panes = vec![];
        for pane_id in pane_ids {
            for tab in all_tabs.values_mut() {
                // here we pass None instead of the client_id we have because we do not need to
                // necessarily trigger a relayout for this tab
                let pane_location = tab.pane_location(&pane_id);
                if let Some(pane) = tab.extract_pane(pane_id, true).take() {
                    extracted_panes.push((tab.id, pane_location, pane));
                    break;
                }
            }
        }

        let (mut tiled_panes_layout, floating_panes_layout) = self.default_layout.new_tab();
        let tab_index = self.get_new_tab_id();
        let swap_layouts = (
            self.default_layout.swap_tiled_layouts.clone(),
            self.default_layout.swap_floating_layouts.clone(),
        );
        let new_tab_result = if should_change_focus_to_new_tab {
            self.new_tab(tab_index, swap_layouts, None, Some(client_id))
        } else {
            self.new_tab(tab_index, swap_layouts, None, None)
        };
        if let Err(e) = new_tab_result {
            self.return_panes_to_their_tabs(extracted_panes);
            return Err(e).with_context(err_context);
        }
        if !self.tabs.contains_key(&tab_index) {
            self.return_panes_to_their_tabs(extracted_panes);
            return Err(anyhow!("new tab {} not found", tab_index)).with_context(err_context);
        }
        let tab = self.tabs.get_mut(&tab_index).with_context(err_context)?;
        if let Some(new_tab_name) = new_tab_name {
            tab.name = new_tab_name.clone();
        }
        let tab_size = tab.size;
        for (_source_tab_id, _pane_location, mut pane) in extracted_panes {
            let run_instruction = pane.invoked_with().clone();
            let pane_id = pane.pid();
            let without_relayout = true;

            let new_geom = PaneGeom::from(&tab_size);
            pane.set_geom(new_geom);

            // here we pass None instead of the ClientId, because we do not want this pane to be
            // necessarily focused
            tab.add_tiled_pane(pane, pane_id, without_relayout, None)
                .non_fatal();
            tiled_panes_layout.ignore_run_instruction(run_instruction.clone());
        }
        let is_web_client = self
            .connected_clients
            .borrow()
            .get(&client_id)
            .copied()
            .unwrap_or(false);
        self.bus.senders.send_to_plugin(PluginInstruction::NewTab(
            None,
            default_shell,
            Some(tiled_panes_layout),
            floating_panes_layout,
            tab_index,
            None,  // initial_panes
            false, // block_on_first_terminal
            should_change_focus_to_new_tab,
            (client_id, is_web_client),
            None,
        ))?;
        Ok(tab_index)
    }
    pub fn break_pane_to_new_tab(
        &mut self,
        direction: Direction,
        client_id: ClientId,
    ) -> Result<()> {
        let err_context = || "failed break pane out of tab".to_string();
        if self.tabs.len() > 1 {
            let (
                source_tab_id,
                active_pane_id,
                active_pane,
                pane_to_break_is_floating,
                pane_location,
            ) = {
                let active_tab = self.get_active_tab_mut(client_id)?;
                let active_pane_id = active_tab
                    .get_active_pane_id(client_id)
                    .with_context(err_context)?;
                let pane_to_break_is_floating = active_tab.are_floating_panes_visible();
                let pane_location = active_tab.pane_location(&active_pane_id);
                let active_pane = active_tab
                    .extract_pane(active_pane_id, false)
                    .with_context(err_context)?;
                (
                    active_tab.id,
                    active_pane_id,
                    active_pane,
                    pane_to_break_is_floating,
                    pane_location,
                )
            };
            let update_mode_infos = true;
            let switch_result = match direction {
                Direction::Right | Direction::Down => {
                    self.switch_tab_next(None, update_mode_infos, client_id)
                },
                Direction::Left | Direction::Up => {
                    self.switch_tab_prev(None, update_mode_infos, client_id)
                },
            };
            if let Err(e) = switch_result {
                self.return_pane_to_tab(source_tab_id, active_pane, pane_location);
                return Err(e).with_context(err_context);
            }
            let new_active_tab = match self.get_active_tab_mut(client_id) {
                Ok(new_active_tab) => new_active_tab,
                Err(e) => {
                    self.return_pane_to_tab(source_tab_id, active_pane, pane_location);
                    return Err(e).with_context(err_context);
                },
            };

            if pane_to_break_is_floating {
                new_active_tab.show_floating_panes();
                new_active_tab.add_floating_pane(
                    active_pane,
                    active_pane_id,
                    None,
                    true,
                    Some(client_id),
                )?;
            } else {
                new_active_tab.hide_floating_panes();
                new_active_tab.add_tiled_pane(
                    active_pane,
                    active_pane_id,
                    false,
                    Some(client_id),
                )?;
            }

            self.log_and_report_session_state()?;
        } else {
            let active_pane_id = {
                let active_tab = self.get_active_tab_mut(client_id)?;
                active_tab
                    .get_active_pane_id(client_id)
                    .with_context(err_context)?
            };
            self.bus
                .senders
                .send_to_background_jobs(BackgroundJob::DisplayPaneError(
                    vec![active_pane_id],
                    "No other tabs to add pane to!".into(),
                ))
                .with_context(err_context)?;
        }
        self.render(None)?;
        Ok(())
    }
    pub fn break_multiple_panes_to_tab_with_index(
        &mut self,
        pane_ids: Vec<PaneId>,
        tab_index: usize,
        should_change_focus_to_new_tab: bool,
        client_id: ClientId,
    ) -> Result<()> {
        let all_tabs = self.get_tabs_mut();
        let has_tab_with_index = all_tabs
            .values()
            .find(|t| t.position == tab_index)
            .is_some();
        if !has_tab_with_index {
            log::error!("Cannot find tab with index: {tab_index}");
            return Ok(());
        }
        let mut extracted_panes = vec![];
        for pane_id in pane_ids {
            for tab in all_tabs.values_mut() {
                if tab.position == tab_index {
                    continue;
                }
                // here we pass None instead of the client_id we have because we do not need to
                // necessarily trigger a relayout for this tab
                let pane_location = tab.pane_location(&pane_id);
                if let Some(pane) = tab.extract_pane(pane_id, true).take() {
                    extracted_panes.push((tab.id, pane_location, pane));
                    break;
                }
            }
        }

        if should_change_focus_to_new_tab {
            self.go_to_tab(tab_index + 1, client_id).non_fatal();
        }
        if extracted_panes.is_empty() {
            // nothing to do here...
            return Ok(());
        }
        if let Some(new_active_tab) = self.get_indexed_tab_mut(tab_index) {
            let tab_size = new_active_tab.size;
            for (_source_tab_id, pane_location, mut pane) in extracted_panes {
                let pane_id = pane.pid();
                if matches!(pane_location, PaneLocation::Floating { .. }) {
                    let floating_pane_coordinates = FloatingPaneCoordinates {
                        x: Some(PercentOrFixed::Fixed(pane.x())),
                        y: Some(PercentOrFixed::Fixed(pane.y())),
                        width: Some(PercentOrFixed::Fixed(pane.cols())),
                        height: Some(PercentOrFixed::Fixed(pane.rows())),
                        pinned: Some(pane.current_geom().is_pinned),
                        borderless: Some(pane.borderless()),
                        border_style: None,
                    };
                    new_active_tab
                        .add_floating_pane(
                            pane,
                            pane_id,
                            Some(floating_pane_coordinates),
                            false,
                            Some(client_id),
                        )
                        .non_fatal();
                } else {
                    // here we pass None instead of the ClientId, because we do not want this pane to be
                    // necessarily focused

                    let new_geom = PaneGeom::from(&tab_size);
                    pane.set_geom(new_geom);

                    new_active_tab
                        .add_tiled_pane(pane, pane_id, false, None)
                        .non_fatal();
                }
            }
        } else {
            log::error!("Could not find tab with index: {:?}", tab_index);
            self.return_panes_to_their_tabs(extracted_panes);
        }
        self.log_and_report_session_state()?;
        Ok(())
    }
    fn handle_break_pane_result(
        &mut self,
        result: Result<()>,
        completion: &mut Option<NotificationEnd>,
    ) {
        if let Err(e) = result {
            let error_message = format!("Failed to break pane: {}", e);
            Err::<(), _>(e).non_fatal();
            mark_action_as_failed(completion, &error_message);
            self.render(None).non_fatal();
            self.log_and_report_session_state().non_fatal();
        }
    }
    fn return_pane_to_tab(&mut self, tab_id: usize, pane: Box<dyn Pane>, location: PaneLocation) {
        let pane_id = pane.pid();
        log::error!("Returning pane {:?} to tab {}", pane_id, tab_id);
        let fallback_tab_id = self
            .tabs
            .values()
            .find(|t| !t.is_pending())
            .or_else(|| self.tabs.values().next())
            .map(|t| t.id);
        let tab_id = if self.tabs.contains_key(&tab_id) {
            Some(tab_id)
        } else {
            fallback_tab_id
        };
        match tab_id.and_then(|tab_id| self.tabs.get_mut(&tab_id)) {
            Some(tab) => tab.return_pane(pane, location),
            None => {
                log::error!("No tab to return pane {:?} to, closing it", pane_id);
                let mut pane = pane;
                let notification_end = pane.take_notification_end();
                drop(pane);
                self.bus
                    .senders
                    .send_to_plugin(PluginInstruction::Update(vec![(
                        None,
                        None,
                        Event::PaneClosed(pane_id.into()),
                    )]))
                    .non_fatal();
                self.bus
                    .senders
                    .send_to_screen(ScreenInstruction::NotifyPaneClosedToSubscribers {
                        pane_id: pane_id.into(),
                    })
                    .non_fatal();
                self.close_pane_that_was_not_created_without_reporting(
                    pane_id,
                    notification_end,
                    PaneNotCreatedReason::TabNotFound,
                );
            },
        }
    }
    fn return_panes_to_their_tabs(&mut self, panes: Vec<(usize, PaneLocation, Box<dyn Pane>)>) {
        for (tab_id, location, pane) in panes {
            self.return_pane_to_tab(tab_id, pane, location);
        }
    }
    pub fn replace_pane(
        &mut self,
        new_pane_id: PaneId,
        hold_for_command: HoldForCommand,
        run: Option<Run>,
        pane_title: Option<InitialTitle>,
        close_replaced_pane: bool,
        client_id_tab_index_or_pane_id: ClientTabIndexOrPaneId,
    ) -> Result<()> {
        let suppress_pane = |tab: &mut Tab, pane_id: PaneId, new_pane_id: PaneId| {
            let _ = tab.suppress_pane_and_replace_with_pid(
                pane_id,
                new_pane_id,
                close_replaced_pane,
                run,
                None,
                None,
            );
            if let Some(pane_title) = pane_title {
                let _ = tab.rename_pane(pane_title.as_bytes().to_vec(), new_pane_id);
            }
            if let Some(hold_for_command) = hold_for_command {
                let is_first_run = true;
                tab.hold_pane(new_pane_id, None, is_first_run, hold_for_command)
            }
        };
        match client_id_tab_index_or_pane_id {
            ClientTabIndexOrPaneId::ClientId(client_id)
            | ClientTabIndexOrPaneId::ClientIdNoFocus(client_id) => {
                let failure_reason = match self.get_active_tab_mut(client_id) {
                    Ok(tab) => match tab.get_active_pane_id(client_id) {
                        Some(pane_id) => {
                            suppress_pane(tab, pane_id, new_pane_id);
                            None
                        },
                        None => {
                            log::error!(
                                "Failed to find active pane for client id: {:?}",
                                client_id
                            );
                            Some(PaneNotCreatedReason::PaneToReplaceNotFound)
                        },
                    },
                    Err(err) => {
                        Err::<(), _>(err).non_fatal();
                        Some(PaneNotCreatedReason::TabNotFound)
                    },
                };
                if let Some(failure_reason) = failure_reason {
                    self.close_pane_that_was_not_created(new_pane_id, None, failure_reason);
                }
            },
            ClientTabIndexOrPaneId::PaneId(pane_id) => {
                let tab_index = self
                    .tabs
                    .iter()
                    .find(|(_tab_index, tab)| tab.has_pane_with_pid(&pane_id))
                    .map(|(_tab_index, tab)| tab.position);
                match tab_index {
                    Some(tab_index) => {
                        if let Some(tab) =
                            self.tabs.iter_mut().find(|(_, t)| t.position == tab_index)
                        {
                            suppress_pane(tab.1, pane_id, new_pane_id);
                        }
                    },
                    None => {
                        log::error!("Could not find pane with id: {:?}", pane_id);
                        self.close_pane_that_was_not_created(
                            new_pane_id,
                            None,
                            PaneNotCreatedReason::PaneToReplaceNotFound,
                        );
                    },
                };
            },
            ClientTabIndexOrPaneId::TabIndex(_tab_index)
            | ClientTabIndexOrPaneId::TabIndexNoFocus(_tab_index) => {
                log::error!("Cannot replace pane with tab index");
                self.close_pane_that_was_not_created(
                    new_pane_id,
                    None,
                    PaneNotCreatedReason::PaneToReplaceNotFound,
                );
            },
        }
        Ok(())
    }
    pub fn has_pane_with_pid(&self, pane_id: &PaneId) -> bool {
        self.tabs.values().any(|tab| tab.has_pane_with_pid(pane_id))
    }
    fn close_pane_that_was_not_created(
        &mut self,
        pid: PaneId,
        completion: Option<NotificationEnd>,
        reason: PaneNotCreatedReason,
    ) {
        self.close_pane_that_was_not_created_without_reporting(pid, completion, reason);
        self.pane_not_created_reasons.insert(pid, reason);
    }
    fn close_pane_that_was_not_created_without_reporting(
        &mut self,
        pid: PaneId,
        mut completion: Option<NotificationEnd>,
        reason: PaneNotCreatedReason,
    ) {
        log::error!(
            "Pane {:?} was not created ({}), closing it",
            pid,
            reason.message()
        );
        reason.mark_completion(&mut completion);
        self.remember_pane_never_created(pid);
        self.bus
            .senders
            .send_to_pty(PtyInstruction::ClosePaneThatWasNotCreated(pid, completion))
            .non_fatal();
    }
    fn take_pane_not_created_reason(&mut self, pid: &PaneId) -> PaneNotCreatedReason {
        let reason_from_tabs = self
            .tabs
            .values_mut()
            .filter_map(|tab| tab.take_pane_not_created_reason(pid))
            .last();
        self.pane_not_created_reasons
            .remove(pid)
            .or(reason_from_tabs)
            .unwrap_or(PaneNotCreatedReason::Unknown)
    }
    fn apply_pty_bytes(&mut self, pid: u32, vte_bytes: VteBytes) -> Result<Option<VteBytes>> {
        self.record_pane_output(PaneId::Terminal(pid));
        let mut vte_bytes = Some(vte_bytes);
        let mut title_changed = false;
        let mut answers_typed_input = false;
        let mut at_a_prompt = false;
        for tab in self.get_tabs_mut().values_mut() {
            if tab.has_terminal_pid(pid) {
                if let Some(bytes) = vte_bytes.take() {
                    let title_before = tab
                        .get_pane_with_id(PaneId::Terminal(pid))
                        .map(|pane| pane.current_title());
                    tab.handle_pty_bytes(pid, bytes)
                        .context("failed to process pty bytes")?;
                    let title_after = tab
                        .get_pane_with_id(PaneId::Terminal(pid))
                        .map(|pane| pane.current_title());
                    // fork: a title the program set for itself is a pane state change too, and
                    // reaches `program_title` even when a user-given name hides it from the title
                    let program_title_changed = tab.take_program_title_changed(pid);
                    title_changed = title_before != title_after || program_title_changed;
                    answers_typed_input = tab.output_answers_typed_input(pid, Instant::now());
                    at_a_prompt = tab.bracketed_paste_enabled(pid);
                }
                break;
            }
        }
        // fork addition: a prefill is typed only once the line editor is reading. Bytes written
        // before it starts sit in a cooked-mode tty, where the kernel echoes them above the
        // prompt and a shell that flushes input on start drops them
        if at_a_prompt {
            if let Some(prefill) = self.pending_prefills.remove(&pid) {
                self.bus
                    .senders
                    .send_to_pty_writer(PtyWriteInstruction::Write(
                        prefill_as_paste(&prefill),
                        pid,
                        None,
                    ))
                    .context("failed to type a prefill")?;
                // written straight to the pty, not through the pane's input, so this does not
                // count as the input that clears it again
                if let Some(pane) = self
                    .tabs
                    .values_mut()
                    .find_map(|tab| tab.get_pane_with_id_mut(PaneId::Terminal(pid)))
                {
                    pane.set_prefilled_command(Some(prefill));
                }
            }
        }
        if title_changed {
            match self.generate_and_report_pane_state() {
                Ok(pane_manifest) => self.report_to_event_subscribers(&pane_manifest),
                Err(e) => Err::<(), _>(e).non_fatal(),
            }
        }
        if vte_bytes.is_none() {
            self.attention_output(pid);
        }
        let render_request = if answers_typed_input {
            BackgroundJob::RenderToClientsNow
        } else {
            BackgroundJob::RenderToClients
        };
        let _ = self.bus.senders.send_to_background_jobs(render_request);
        Ok(vte_bytes)
    }
    fn finish_pane_creation(
        &mut self,
        pid: PaneId,
        completion: &mut Option<NotificationEnd>,
        pending_events_waiting_for_pane: &mut HashMap<PaneId, Vec<ScreenInstruction>>,
    ) {
        if self.has_pane_with_pid(&pid) {
            self.pane_not_created_reasons.remove(&pid);
            for tab in self.tabs.values_mut() {
                tab.take_pane_not_created_reason(&pid);
            }
            if let Some(pending_events) = pending_events_waiting_for_pane.remove(&pid) {
                for event in pending_events {
                    match event {
                        ScreenInstruction::PtyBytes(terminal_id, vte_bytes) => {
                            self.apply_pty_bytes(terminal_id, vte_bytes).non_fatal();
                        },
                        event => {
                            self.bus.senders.send_to_screen(event).non_fatal();
                        },
                    }
                }
            }
        } else {
            pending_events_waiting_for_pane.remove(&pid);
            let reason = self.take_pane_not_created_reason(&pid);
            reason.mark_completion(completion);
            if reason == PaneNotCreatedReason::Unknown {
                self.bus
                    .senders
                    .send_to_pty(PtyInstruction::ClosePaneThatWasNotCreated(pid, None))
                    .non_fatal();
            }
            self.remember_pane_never_created(pid);
        }
        self.pane_not_created_reasons.clear();
        for tab in self.tabs.values_mut() {
            tab.clear_pane_not_created_reasons();
        }
    }
    fn remember_pane_never_created(&mut self, pid: PaneId) {
        if let PaneId::Terminal(_) = pid {
            self.pane_ids_never_created.insert(pid);
            while self.pane_ids_never_created.len() > MAX_REMEMBERED_PANES_NEVER_CREATED {
                self.pane_ids_never_created.pop_first();
            }
        }
    }
    fn pane_will_never_be_created(&self, pid: &PaneId) -> bool {
        self.pane_ids_never_created.contains(pid)
    }
    pub fn replace_pane_with_existing_pane(
        &mut self,
        pane_id_to_replace: PaneId,
        pane_id_of_existing_pane: PaneId,
        suppress_replaced_pane: bool,
        _completion_tx: Option<NotificationEnd>, // ends here
    ) {
        let Some(tab_index_of_pane_id_to_replace) = self
            .tabs
            .iter()
            .find(|(_tab_index, tab)| tab.has_pane_with_pid(&pane_id_to_replace))
            .map(|(_tab_index, tab)| tab.position)
        else {
            log::error!(
                "Could not find tab with pane_id: {:?} to replace",
                pane_id_to_replace
            );
            return;
        };
        let Some(tab_index_of_existing_pane) = self
            .tabs
            .iter()
            .find(|(_tab_index, tab)| tab.has_pane_with_pid(&pane_id_of_existing_pane))
            .map(|(_tab_index, tab)| tab.position)
        else {
            log::error!(
                "Could not find tab with pane_id: {:?} to be replaced by",
                pane_id_of_existing_pane
            );
            return;
        };
        let existing_pane_location = self
            .tabs
            .values()
            .find(|t| t.position == tab_index_of_existing_pane)
            .map(|t| t.pane_location(&pane_id_of_existing_pane))
            .unwrap_or(PaneLocation::Tiled);
        let Some(extracted_pane_from_other_tab) = self
            .tabs
            .iter_mut()
            .find(|(_, t)| t.position == tab_index_of_existing_pane)
            .and_then(|(_, t)| t.extract_pane(pane_id_of_existing_pane, true))
        else {
            log::error!("Failed to find pane");
            return;
        };
        let unplaced_pane = match self
            .tabs
            .iter_mut()
            .find(|(_, t)| t.position == tab_index_of_pane_id_to_replace)
        {
            Some(tab) if suppress_replaced_pane => tab.1.suppress_pane_and_replace_with_other_pane(
                pane_id_to_replace,
                extracted_pane_from_other_tab,
                None,
            ),
            Some(tab) => tab.1.close_pane_and_replace_with_other_pane(
                pane_id_to_replace,
                extracted_pane_from_other_tab,
                None,
            ),
            None => Some(extracted_pane_from_other_tab),
        };
        if let Some(unplaced_pane) = unplaced_pane {
            log::error!(
                "Could not replace pane {:?}, returning pane {:?} to its tab",
                pane_id_to_replace,
                pane_id_of_existing_pane
            );
            if let Some((_, tab)) = self
                .tabs
                .iter_mut()
                .find(|(_, t)| t.position == tab_index_of_existing_pane)
            {
                tab.return_pane(unplaced_pane, existing_pane_location);
            }
        }
        let _ = self.log_and_report_session_state();
    }
    /// Fork addition: record the current frame style unless it is `none`, so
    /// `TogglePaneFrames` can come back to it. Call before leaving the current style.
    pub fn remember_pane_frame_style(&mut self) {
        if !matches!(self.pane_frame_style, PaneFrameStyle::None) {
            self.pane_frame_style_before_none = self.pane_frame_style;
        }
    }
    /// Advance to the next frame style for `TogglePaneFrames`.
    ///
    /// Upstream cycles `full → titles → none → full`. Fork addition: `top_only` is outside
    /// that cycle, so leaving it for `none` used to be one-way. Coming back from `none` now
    /// returns to `top_only` when that is the style we left.
    pub fn cycle_pane_frame_style(&mut self) {
        let next_pane_frame_style = match self.pane_frame_style {
            PaneFrameStyle::Full => PaneFrameStyle::Titles,
            PaneFrameStyle::Titles => PaneFrameStyle::None,
            PaneFrameStyle::TopOnly => PaneFrameStyle::None,
            PaneFrameStyle::None => {
                if self.pane_frame_style_before_none.is_top_only() {
                    PaneFrameStyle::TopOnly
                } else {
                    PaneFrameStyle::Full
                }
            },
        };
        self.remember_pane_frame_style();
        self.pane_frame_style = next_pane_frame_style;
    }
    pub fn reconfigure(
        &mut self,
        new_keybinds: SharedKeybinds,
        new_default_mode: InputMode,
        theme: Styling,
        simplified_ui: bool,
        default_shell: Option<PathBuf>,
        pane_frame_style: PaneFrameStyle,
        copy_command: Option<String>,
        copy_to_clipboard: Option<Clipboard>,
        copy_on_select: bool,
        auto_layout: bool,
        rounded_corners: bool,
        hide_session_name: bool,
        border_style: BorderStyle,
        floating_border_style: BorderStyle,
        stacked_resize: bool,
        stacked_pane_list: bool,
        default_editor: Option<PathBuf>,
        advanced_mouse_actions: bool,
        mouse_scroll_resize: bool,
        scroll_mode_sync: bool,
        mouse_hover_effects: bool,
        mouse_hover_tips: bool,
        visual_bell: bool,
        bell_clear_delay_ms: u64,
        focus_follows_mouse: bool,
        mouse_click_through: bool,
        osc133_command_selection: bool,
        word_separators: String,
        host_notification_protocol: HostNotificationProtocol,
        nested_session_handling: NestedSessionHandling,
        dangerously_enable_paste_buffer_read: bool,
        default_floating_size: Option<DefaultFloatingSize>,
        input_while_scrolled: InputWhileScrolled,
        command_pane_on_clean_exit: CommandPaneOnCleanExit,
        client_id: ClientId,
    ) -> Result<()> {
        let should_support_arrow_fonts = !simplified_ui;
        self.arrow_fonts = should_support_arrow_fonts;

        // global configuration
        self.style.colors = theme;
        self.default_mode_info.update_theme(theme);
        self.default_mode_info
            .update_rounded_corners(rounded_corners);
        self.default_mode_info
            .update_border_styles(border_style, floating_border_style);
        self.style.border_style = border_style;
        self.style.floating_border_style = floating_border_style;
        // `default_mode_info` is the fallback used by `change_mode` for
        // clients that don't yet have a per-client `mode_info` entry, so its
        // keybinds and base mode must be kept in sync with reconfigures.
        self.update_keybinds(new_keybinds, client_id);
        self.report_live_views();
        self.default_mode_info.update_default_mode(new_default_mode);
        self.default_shell = default_shell.clone().unwrap_or_else(|| get_default_shell());
        self.configured_default_shell = default_shell.clone();
        self.default_editor = default_editor.clone().or_else(|| get_default_editor());
        self.auto_layout = auto_layout;
        self.copy_options.command = copy_command.clone();
        self.copy_options.copy_on_select = copy_on_select;
        self.pane_frame_style = pane_frame_style;
        self.remember_pane_frame_style();
        self.advanced_mouse_actions = advanced_mouse_actions;
        self.mouse_scroll_resize = mouse_scroll_resize;
        self.scroll_mode_sync = scroll_mode_sync;
        self.mouse_hover_effects = mouse_hover_effects;
        self.mouse_hover_tips = mouse_hover_tips;
        self.visual_bell = visual_bell;
        self.bell_dwell.set_delay_ms(bell_clear_delay_ms);
        self.attention.set_look_dwell_ms(bell_clear_delay_ms);
        self.focus_follows_mouse = focus_follows_mouse;
        self.mouse_click_through = mouse_click_through;
        self.osc133_command_selection = osc133_command_selection;
        self.word_separators = word_separators;
        self.set_host_notification_protocol(host_notification_protocol);
        self.nested_session_handling = nested_session_handling;
        self.paste_buffer_read_enabled = dangerously_enable_paste_buffer_read;
        self.default_mode_info
            .update_arrow_fonts(should_support_arrow_fonts);
        self.default_mode_info
            .update_hide_session_name(hide_session_name);
        {
            *self.stacked_resize.borrow_mut() = stacked_resize;
        }
        {
            *self.stacked_pane_list.borrow_mut() = stacked_pane_list;
        }
        {
            *self.default_floating_size.borrow_mut() = default_floating_size;
        }
        {
            *self.input_while_scrolled.borrow_mut() = input_while_scrolled;
        }
        {
            *self.command_pane_on_clean_exit.borrow_mut() = command_pane_on_clean_exit;
        }
        if let Some(copy_to_clipboard) = copy_to_clipboard {
            self.copy_options.clipboard = copy_to_clipboard;
        }
        for tab in self.tabs.values_mut() {
            tab.update_theme(theme);
            tab.update_rounded_corners(rounded_corners);
            tab.update_border_styles(border_style, floating_border_style);
            tab.update_default_shell(default_shell.clone());
            tab.update_default_editor(self.default_editor.clone());
            tab.update_auto_layout(auto_layout);
            tab.update_copy_options(&self.copy_options);
            tab.set_pane_frames(pane_frame_style);
            tab.update_arrow_fonts(should_support_arrow_fonts);
            tab.update_advanced_mouse_actions(advanced_mouse_actions);
            tab.update_mouse_scroll_resize(mouse_scroll_resize);
            tab.update_mouse_hover_effects(mouse_hover_effects);
            tab.update_mouse_hover_tips(mouse_hover_tips);
            tab.update_focus_follows_mouse(focus_follows_mouse);
            tab.update_mouse_click_through(mouse_click_through);
            tab.update_selection_options(osc133_command_selection, self.word_separators.clone());
            tab.sync_stacked_pane_list_mode();
        }

        // Clear hover state when disabled
        if !mouse_hover_effects {
            for tab in self.tabs.values_mut() {
                tab.clear_mouse_hover_state();
            }
        }

        // client specific configuration
        if self.connected_clients_contains(&client_id) {
            let mode_info = self
                .mode_info
                .entry(client_id)
                .or_insert_with(|| self.default_mode_info.clone());
            mode_info.update_default_mode(new_default_mode);
            mode_info.update_theme(theme);
            mode_info.update_arrow_fonts(should_support_arrow_fonts);
            mode_info.update_hide_session_name(hide_session_name);
            for tab in self.tabs.values_mut() {
                tab.change_mode_info(mode_info.clone(), client_id);
                tab.mark_active_pane_for_rerender(client_id);
            }
        }

        // this needs to be done separately at the end because it applies some of the above changes
        // and propagates them to plugins
        for tab in self.tabs.values_mut() {
            tab.update_input_modes()?;
        }
        self.broadcast_nested_shortcuts();
        self.own_keybinds_generation = self.own_keybinds_generation.wrapping_add(1);
        self.report_upward();
        Ok(())
    }
    pub fn update_host_terminal_theme_mode(&mut self, mode: HostTerminalThemeMode) -> Result<()> {
        self.last_host_reported_theme_mode = Some(mode);
        if matches!(self.theme_policy, ThemePolicy::Pinned(_)) {
            return Ok(());
        }
        self.apply_theme_mode(mode)
    }
    fn apply_theme_mode(&mut self, mode: HostTerminalThemeMode) -> Result<()> {
        let err_context = || "Failed to update host terminal theme mode".to_string();

        // dedupe
        if self.host_terminal_theme_mode == Some(mode) {
            return Ok(());
        }
        self.host_terminal_theme_mode = Some(mode);

        // resolve target styling
        let resolved = match mode {
            HostTerminalThemeMode::Dark => self.host_theme_dark_styling,
            HostTerminalThemeMode::Light => self.host_theme_light_styling,
        };

        // theme propagation when both keys configured and the resolved
        // styling exists. (If only one of theme_dark/theme_light is set,
        // skip auto-switch; the static `theme` stays authoritative.)
        let auto_switch_enabled =
            self.host_theme_dark_styling.is_some() && self.host_theme_light_styling.is_some();
        if auto_switch_enabled {
            if let Some(theme) = resolved {
                self.style.colors = theme;
                self.default_mode_info.update_theme(theme);
                for tab in self.tabs.values_mut() {
                    tab.update_theme(theme);
                }
                // Iterate every connected client (active_tab_ids is the
                // canonical "who is connected" map). Iterating
                // self.mode_info.keys() would skip any client that has
                // never manually changed mode
                let client_ids: Vec<ClientId> = self.active_tab_ids.keys().copied().collect();
                let default_for_new = self.default_mode_info.clone();
                for client_id in client_ids {
                    self.ensure_client_keybinds(client_id);
                    let mode_info = self
                        .mode_info
                        .entry(client_id)
                        .or_insert_with(|| default_for_new.clone());
                    mode_info.update_theme(theme);
                    let mode_info_clone = mode_info.clone();
                    // Push the freshly-themed mode_info into every tab's
                    // per-client mode_info map. `update_input_modes` below
                    // reads from THAT map (not Screen's) when fanning out
                    // ModeUpdate to plugins, so without this step plugins
                    // receive ModeUpdate carrying the *old* style and the
                    // status-bar / tab-bar do not repaint. Also mark the
                    // active pane for rerender so terminal panes refresh
                    // their borders/title using the new palette.
                    for tab in self.tabs.values_mut() {
                        tab.change_mode_info(mode_info_clone.clone(), client_id);
                        tab.mark_active_pane_for_rerender(client_id);
                    }
                }
                for tab in self.tabs.values_mut() {
                    tab.update_input_modes().with_context(err_context)?;
                }
            } else {
                log::warn!(
                    "host theme auto-switch enabled but resolved styling missing for {:?}",
                    mode
                );
            }
        }

        // fan out the plugin event
        self.bus
            .senders
            .send_to_plugin(PluginInstruction::Update(vec![(
                None,
                None,
                Event::HostTerminalThemeChanged(mode),
            )]))
            .with_context(err_context)?;

        let _ = self
            .bus
            .senders
            .send_to_server(ServerInstruction::HostTerminalThemeModeChanged(None, mode));

        // forward DSR to opted-in terminal panes
        let mut pty_writes: Vec<(Vec<u8>, u32)> = vec![];
        for tab in self.tabs.values_mut() {
            for pane_id in tab.get_all_pane_ids() {
                if let PaneId::Terminal(terminal_id) = pane_id {
                    if let Some(pane) = tab.get_pane_with_id_mut(pane_id) {
                        pane.push_color_palette_dsr(mode);
                        for bytes in pane.drain_messages_to_pty() {
                            pty_writes.push((bytes, terminal_id));
                        }
                    }
                }
            }
        }
        for (bytes, terminal_id) in pty_writes {
            let _ = self
                .bus
                .senders
                .send_to_pty_writer(PtyWriteInstruction::Write(bytes, terminal_id, None));
        }

        self.render(None)?;
        Ok(())
    }
    /// Apply a manual host-terminal theme mode change requested via the CLI or a
    /// keybinding. Surfaces a clear error to the CLI if the auto-switch gate
    /// (both `theme_dark` and `theme_light` configured) is not satisfied;
    /// otherwise delegates to `update_host_terminal_theme_mode`, which dedupes,
    /// repaints, fans out the plugin event, and forwards DSR to opted-in panes.
    pub fn apply_manual_host_terminal_theme_mode(
        &mut self,
        mode: HostTerminalThemeMode,
        completion_tx: &mut Option<NotificationEnd>,
    ) -> Result<()> {
        let auto_switch_enabled =
            self.host_theme_dark_styling.is_some() && self.host_theme_light_styling.is_some();
        if !auto_switch_enabled {
            if let Some(c) = completion_tx.as_mut() {
                c.set_exit_status(1);
                c.set_error_message(
                    "Manual theme switching requires both `theme_dark` and `theme_light` to be configured."
                        .to_string(),
                );
            }
            return Ok(());
        }
        self.theme_policy = ThemePolicy::Pinned(mode);
        self.apply_theme_mode(mode)
    }
    fn resolve_default_theme_mode(&mut self) -> Result<()> {
        if self.host_terminal_theme_mode.is_some() {
            return Ok(());
        }
        if !matches!(self.theme_policy, ThemePolicy::Auto) {
            return Ok(());
        }
        if self.host_theme_dark_styling.is_some() && self.host_theme_light_styling.is_some() {
            self.apply_theme_mode(HostTerminalThemeMode::Dark)?;
        }
        Ok(())
    }
    fn reapply_effective_theme_mode(&mut self) -> Result<()> {
        let known_mode = match self.theme_policy {
            ThemePolicy::Pinned(mode) => Some(mode),
            ThemePolicy::Auto => self.host_terminal_theme_mode,
        };
        if let Some(mode) = known_mode {
            self.host_terminal_theme_mode = None;
            self.apply_theme_mode(mode)?;
        }
        Ok(())
    }
    fn apply_configured_explicit_theme_hue(
        &mut self,
        explicit_theme_hue: Option<ThemeHue>,
    ) -> Result<()> {
        self.configured_explicit_theme_hue = explicit_theme_hue;
        self.host_terminal_theme_mode = None;
        match explicit_theme_hue {
            Some(hue) => {
                let mode = HostTerminalThemeMode::from(hue);
                self.theme_policy = ThemePolicy::Pinned(mode);
                self.apply_theme_mode(mode)
            },
            None => {
                self.theme_policy = ThemePolicy::Auto;
                match self.last_host_reported_theme_mode {
                    Some(mode) => self.apply_theme_mode(mode),
                    None => Ok(()),
                }
            },
        }
    }
    pub fn toggle_pane_pinned(&mut self, client_id: ClientId) {
        active_tab_and_connected_client_id!(
            self,
            client_id,
            |tab: &mut Tab, client_id: ClientId| {
                tab.toggle_pane_pinned(client_id);
            }
        );
    }
    pub fn set_floating_pane_pinned(&mut self, pane_id: PaneId, should_be_pinned: bool) {
        let mut found = false;
        for tab in self.tabs.values_mut() {
            if tab.has_pane_with_pid(&pane_id) {
                tab.set_floating_pane_pinned(pane_id, should_be_pinned);
                found = true;
                break;
            }
        }
        if !found {
            log::error!(
                "Failed to find pane with id: {:?} to set as pinned",
                pane_id
            );
        }
    }
    pub fn stack_panes(&mut self, mut pane_ids_to_stack: Vec<PaneId>) -> Option<PaneId> {
        // if successful, returns the pane id of the last pane in the stack
        if pane_ids_to_stack.is_empty() {
            log::error!("Got an empty list of pane_ids to stack");
            return None;
        }
        let stack_size = pane_ids_to_stack.len();
        let root_pane_id = pane_ids_to_stack.remove(0);
        let last_pane_id = pane_ids_to_stack.last();
        let Some(root_tab_id) = self
            .tabs
            .iter()
            .find_map(|(tab_id, tab)| {
                if tab.has_pane_with_pid(&root_pane_id) {
                    Some(tab_id)
                } else {
                    None
                }
            })
            .copied()
        else {
            log::error!("Failed to find tab for root_pane_id: {:?}", root_pane_id);
            return None;
        };
        let root_pane_id_is_floating = self
            .tabs
            .get(&root_tab_id)
            .map(|t| t.pane_id_is_floating(&root_pane_id))
            .unwrap_or(false);

        if root_pane_id_is_floating {
            self.tabs.get_mut(&root_tab_id).map(|tab| {
                let _ = tab.toggle_pane_embed_or_floating_for_pane_id(root_pane_id, None);
            });
        }

        let mut panes_to_stack = vec![];
        let target_tab_has_room_for_stack = self
            .tabs
            .get_mut(&root_tab_id)
            .map(|t| t.has_room_for_stack(root_pane_id, stack_size))
            .unwrap_or(false);
        if !target_tab_has_room_for_stack {
            log::error!("No room for stack with root pane id: {:?}", root_pane_id);
            return None;
        }

        for (tab_id, tab) in self.tabs.iter_mut() {
            if tab_id == &root_tab_id {
                // we do this before we extract panes so that the extraction won't trigger a
                // relayout according to the next swapped tiled pane
                tab.set_tiled_panes_damaged();
            }
            for pane_id in &pane_ids_to_stack {
                if tab.has_pane_with_pid(&pane_id) {
                    match tab.extract_pane(*pane_id, false) {
                        Some(pane) => {
                            panes_to_stack.push(pane);
                        },
                        None => {
                            log::error!("Failed to extract pane: {:?}", pane_id);
                        },
                    }
                }
            }
        }
        self.tabs
            .get_mut(&root_tab_id)
            .map(|t| t.stack_panes(root_pane_id, panes_to_stack));
        return last_pane_id.copied();
    }
    pub fn change_floating_panes_coordinates(
        &mut self,
        pane_ids_and_coordinates: Vec<(PaneId, FloatingPaneCoordinates)>,
        float_tiled_panes: bool,
    ) -> Vec<PaneId> {
        let mut failed_pane_ids = vec![];
        for (pane_id, coordinates) in pane_ids_and_coordinates {
            let changed = self
                .tabs
                .values_mut()
                .find(|tab| tab.has_pane_with_pid(&pane_id))
                .map(|tab| {
                    tab.change_floating_pane_coordinates(&pane_id, coordinates, float_tiled_panes)
                });
            match changed {
                Some(Ok(())) => {},
                Some(Err(e)) => {
                    Err::<(), _>(e).non_fatal();
                    failed_pane_ids.push(pane_id);
                },
                None => {
                    log::error!(
                        "Could not find pane {:?} to change its coordinates",
                        pane_id
                    );
                    failed_pane_ids.push(pane_id);
                },
            }
        }
        failed_pane_ids
    }
    pub fn toggle_pane_borderless(&mut self, pane_id: PaneId) {
        for (_tab_id, tab) in self.tabs.iter_mut() {
            if tab.has_pane_with_pid(&pane_id) {
                tab.toggle_pane_borderless(&pane_id).non_fatal();
                break;
            }
        }
    }
    pub fn set_pane_borderless(&mut self, pane_id: PaneId, borderless: bool) {
        for (_tab_id, tab) in self.tabs.iter_mut() {
            if tab.has_pane_with_pid(&pane_id) {
                tab.set_pane_borderless(&pane_id, borderless).non_fatal();
                break;
            }
        }
    }
    pub fn set_pane_border_style(
        &mut self,
        pane_id: PaneId,
        border_style: BorderStyleOverride,
    ) -> bool {
        for (_tab_id, tab) in self.tabs.iter_mut() {
            if tab.has_pane_with_pid(&pane_id) {
                return tab.set_pane_border_style(pane_id, border_style);
            }
        }
        false
    }
    pub fn handle_mouse_event(&mut self, event: MouseEvent, client_id: ClientId) {
        self.record_mouse_position(client_id, event.position);
        if event.event_type == MouseEventType::Press {
            self.record_client_input(client_id);
        }
        if self.handle_live_view_mouse_event(&event, client_id) {
            return;
        }
        if self.handle_popup_mouse_event(&event, client_id) {
            let ends_a_held_gesture = event.event_type == MouseEventType::Release
                && self
                    .get_active_tab(client_id)
                    .map(|tab| tab.mouse_gesture_is_held())
                    .unwrap_or(false);
            if !ends_a_held_gesture {
                return;
            }
        }
        let is_bare_motion = event.event_type == MouseEventType::Motion
            && !event.left
            && !event.right
            && !event.middle
            && !event.wheel_up
            && !event.wheel_down;
        let active_pane_id_before = self
            .get_active_tab(client_id)
            .ok()
            .and_then(|tab| tab.get_active_pane_id(client_id));
        let active_pane_was_scrolled = self.active_pane_is_scrolled(client_id);
        let passthrough_pane_id = active_pane_id_before
            .filter(|pane_id| self.should_route_keys_to_pane(client_id, *pane_id));
        let mousebinds = self
            .client_mousebinds
            .get(&client_id)
            .unwrap_or(&self.default_mousebinds)
            .clone();
        match self.get_active_tab_mut(client_id).and_then(|tab| {
            tab.handle_mouse_event_with_passthrough(
                &event,
                client_id,
                passthrough_pane_id,
                mousebinds,
            )
        }) {
            Ok(mouse_effect) => {
                let mut should_render = false;
                if let Some(actions) = mouse_effect.run_actions.clone() {
                    self.run_mouse_bound_actions(actions, client_id);
                }
                if let Some(pane_id) = mouse_effect.group_toggle {
                    if self.advanced_mouse_actions {
                        self.toggle_pane_id_in_group(pane_id, &client_id);
                        should_render = true;
                    }
                }
                if let Some(pane_id) = mouse_effect.group_add {
                    if self.advanced_mouse_actions {
                        self.add_pane_id_to_group(pane_id, &client_id);
                        should_render = true;
                    }
                }
                if mouse_effect.ungroup {
                    if self.advanced_mouse_actions {
                        self.clear_pane_group(&client_id);
                        should_render = true;
                    }
                }
                if let Some(request) = mouse_effect.open_context_menu {
                    self.open_context_menu_for_pane(request, client_id);
                }
                if mouse_effect.state_changed {
                    if !is_bare_motion {
                        let _ = self.log_and_report_session_state();
                    }
                    let active_pane_id_after = self
                        .get_active_tab(client_id)
                        .ok()
                        .and_then(|tab| tab.get_active_pane_id(client_id));
                    if active_pane_id_before.is_some()
                        && active_pane_id_before != active_pane_id_after
                    {
                        self.clear_bell_for_focused_pane(client_id);
                        if let (Some(old), Some(new)) =
                            (active_pane_id_before, active_pane_id_after)
                        {
                            self.report_key_passthrough_state(client_id, old, new);
                        }
                        // A mouse focus change (click, click-through, focus-follows-mouse)
                        // syncs the scroll mode too, same as a keyboard focus move.
                        let _ = self.sync_scroll_mode_on_focus(client_id);
                    }
                    should_render = true;
                }
                if mouse_effect.pane_resized {
                    if let Some(tab_id) = self.active_tab_ids.get(&client_id).copied() {
                        self.release_structured_delivery_for_tab(tab_id);
                    }
                }
                if !mouse_effect.leave_clipboard_message && !is_bare_motion {
                    let target_plugin_ids =
                        self.targeted_plugin_ids(client_id, EventType::InputReceived);
                    let plugin_updates: Vec<_> = target_plugin_ids
                        .into_iter()
                        .map(|pid| (Some(pid), Some(client_id), Event::InputReceived))
                        .collect();
                    if !plugin_updates.is_empty() {
                        let _ = self
                            .bus
                            .senders
                            .send_to_plugin(PluginInstruction::Update(plugin_updates));
                    }
                    should_render = true;
                }
                let _ =
                    self.sync_scroll_mode_if_scroll_changed(client_id, active_pane_was_scrolled);
                if should_render {
                    self.render(None).non_fatal();
                }
            },
            Err(e) => {
                log::error!("Failed to process MouseEvent: {}", e);
            },
        }
    }
    fn run_mouse_bound_actions(&self, actions: Vec<Action>, client_id: ClientId) {
        let senders = self.bus.senders.clone();
        let default_mode = self
            .mode_info
            .get(&client_id)
            .and_then(|mode_info| mode_info.base_mode)
            .unwrap_or_else(|| self.base_input_mode());
        let default_shell = self.configured_default_shell.clone().map(|command| {
            TerminalAction::RunCommand(RunCommand {
                command,
                use_terminal_title: true,
                ..Default::default()
            })
        });
        std::thread::spawn(move || {
            for action in actions {
                if let Err(e) = crate::route::route_bound_mouse_action(
                    action,
                    client_id,
                    senders.clone(),
                    default_shell.clone(),
                    default_mode,
                ) {
                    log::error!("Failed to run a mouse-bound action: {:?}", e);
                }
            }
        });
    }
    pub fn toggle_pane_in_group(&mut self, client_id: ClientId) -> Result<()> {
        let err_context = "Can't add pane to group";
        let active_tab = self
            .get_active_tab(client_id)
            .with_context(|| err_context)?;
        let active_pane_id = active_tab
            .get_active_pane_id(client_id)
            .with_context(|| err_context)?;
        self.toggle_pane_id_in_group(active_pane_id, &client_id);
        let _ = self.log_and_report_session_state();
        Ok(())
    }
    pub fn toggle_group_marking(&mut self, client_id: ClientId) -> Result<()> {
        let (was_marking_before, marking_pane_group_now) = {
            let mut currently_marking_pane_group = self.currently_marking_pane_group.borrow_mut();
            let previous_value = currently_marking_pane_group
                .remove(&client_id)
                .unwrap_or(false);
            let new_value = !previous_value;
            if new_value {
                currently_marking_pane_group.insert(client_id, true);
            }
            (previous_value, new_value)
        };
        if marking_pane_group_now {
            let active_pane_id = self.get_active_pane_id(&client_id);
            if let Some(active_pane_id) = active_pane_id {
                self.add_pane_id_to_group(active_pane_id, &client_id);
            }
        }
        let value_changed = was_marking_before != marking_pane_group_now;
        if value_changed {
            for tab in self.tabs.values_mut() {
                tab.update_input_modes()?;
            }
            let _ = self.log_and_report_session_state();
        }
        Ok(())
    }
    /// fork: whether this pane still holds the resume line a `resurrect_commands "prefill"`
    /// restore gave it: typed and untouched, or not yet typed because its line editor is not up
    /// and nothing has been typed there either.
    fn prefill_is_pending(&self, pane_id: PaneId, pane: &dyn Pane) -> bool {
        match pane_id {
            PaneId::Terminal(terminal_id) => {
                pane.prefilled_command().is_some()
                    || (self.pending_prefills.contains_key(&terminal_id)
                        && !pane.input_since_prompt())
            },
            PaneId::Plugin(_) => false,
        }
    }
    fn get_layout_metadata(
        &self,
        default_shell: Option<PathBuf>,
        tab_index: Option<usize>,
    ) -> SessionLayoutMetadata {
        let mut session_layout_metadata = SessionLayoutMetadata::new(self.default_layout.clone());
        if let Some(default_shell) = default_shell {
            session_layout_metadata.update_default_shell(default_shell);
        }
        if tab_index.is_none() {
            session_layout_metadata.set_session_attention_muted(self.attention.session_is_muted());
        }
        // the client list is built in the plugin thread, which cannot see these sizes otherwise
        session_layout_metadata.set_client_sizes(
            self.client_sizes
                .iter()
                .map(|(client_id, size)| (*client_id, *size))
                .collect(),
        );
        // and which rootshell tab each one came from, for list-clients --json
        session_layout_metadata.set_client_rootshell_panes(
            self.client_host_terminal_env
                .iter()
                .filter_map(|(client_id, env)| {
                    crate::session_layout_metadata::rootshell_pane_of(env)
                        .map(|pane| (*client_id, pane))
                })
                .collect(),
        );
        session_layout_metadata.set_client_ttys(
            self.client_ttys
                .iter()
                .map(|(client_id, tty)| (*client_id, tty.clone()))
                .collect(),
        );
        // and how long each one's person has been away from the keys, for the watchdog's
        // `upgrade_restarts "idle"`
        if let Ok(mut guards) = self.input_guards.lock() {
            let now = std::time::Instant::now();
            let client_ids: Vec<ClientId> =
                self.connected_clients.borrow().keys().copied().collect();
            session_layout_metadata.set_client_idle_secs(
                client_ids
                    .into_iter()
                    .map(|client_id| (client_id, guards.idle_secs(client_id, now)))
                    .collect(),
            );
        }
        let first_client_id = self.get_first_client_id();
        let active_tab_index =
            first_client_id.and_then(|client_id| self.active_tab_ids.get(&client_id));

        // Filter tabs based on optional tab_index parameter
        let mut tabs_to_process: Vec<_> = self
            .tabs
            .iter()
            .filter(|(idx, _)| tab_index.map_or(true, |target| **idx == target))
            .collect();
        tabs_to_process.sort_by_key(|(_, tab)| tab.position);

        for (tab_index, tab) in tabs_to_process {
            let tab_is_focused = active_tab_index == Some(&tab_index);
            let hide_floating_panes = !tab.are_floating_panes_visible();
            let mut suppressed_panes = HashMap::new();
            for (triggering_pane_id, p) in tab.get_suppressed_panes() {
                suppressed_panes.insert(*triggering_pane_id, p);
            }

            let all_connected_clients: Vec<ClientId> = self
                .connected_clients
                .borrow()
                .iter()
                .map(|(c, _i)| *c)
                .filter(|c| self.active_tab_ids.get(&c) == Some(&tab_index))
                .collect();

            let mut active_pane_ids: HashMap<ClientId, Option<PaneId>> = HashMap::new();
            for connected_client_id in &all_connected_clients {
                active_pane_ids.insert(
                    *connected_client_id,
                    tab.get_active_pane_id(*connected_client_id),
                );
            }

            let serialization_geoms = tab.tiled_pane_serialization_geoms();
            let tiled_panes: Vec<PaneLayoutMetadata> = tab
                .get_tiled_panes()
                .map(|(pane_id, p)| {
                    // here we look to see if this pane triggers any suppressed pane,
                    // and if so we take that suppressed pane - we do this because this
                    // is currently only the case the scrollback editing panes, and
                    // when dumping the layout we want the "real" pane and not the
                    // editor pane
                    let geom_override = serialization_geoms.get(pane_id).copied();
                    let stack_orientation = tab.stack_list_orientation_for_serialization(pane_id);
                    let (pane_id, p) = match suppressed_panes.remove(pane_id) {
                        Some((is_scrollback_editor, suppressed_pane)) if *is_scrollback_editor => {
                            (suppressed_pane.pid(), suppressed_pane)
                        },
                        _ => (*pane_id, p),
                    };
                    (
                        pane_id,
                        p,
                        geom_override.unwrap_or_else(|| p.position_and_size()),
                        stack_orientation,
                    )
                })
                .chain(tab.hidden_stack_list_members_for_serialization())
                .map(|(pane_id, p, geom, stack_orientation)| {
                    let focused_clients: Vec<ClientId> = active_pane_ids
                        .iter()
                        .filter_map(|(c_id, p_id)| {
                            p_id.and_then(|p_id| if p_id == pane_id { Some(*c_id) } else { None })
                        })
                        .collect();
                    let (default_fg, default_bg) = p.get_pane_default_colors();
                    PaneLayoutMetadata::new(
                        pane_id,
                        geom,
                        p.borderless(),
                        p.invoked_with().clone(),
                        p.custom_title(),
                        !focused_clients.is_empty(),
                        if self.serialize_pane_viewport {
                            p.serialize(self.scrollback_lines_to_serialize)
                        } else {
                            None
                        },
                        focused_clients,
                        default_fg,
                        default_bg,
                        p.border_style_override(),
                        Some(p.pane_uuid().to_string()),
                        // a pane that never got a handle - the trait default - has an empty one,
                        // and serializing that would put a handle nothing can address into the
                        // snapshot
                        Some(p.pane_handle()).filter(|handle| !handle.is_empty()),
                    )
                    .with_stack_orientation(stack_orientation)
                    .with_attention_flags(
                        self.attention.pane_is_muted(&pane_id.into()),
                        self.attention.pane_ignores_output(&pane_id.into()),
                    )
                    .with_prefill_pending(self.prefill_is_pending(pane_id, p.as_ref()))
                })
                .collect();
            let floating_panes: Vec<PaneLayoutMetadata> = tab
                .get_floating_panes()
                .map(|(pane_id, p)| {
                    // here we look to see if this pane triggers any suppressed pane,
                    // and if so we take that suppressed pane - we do this because this
                    // is currently only the case the scrollback editing panes, and
                    // when dumping the layout we want the "real" pane and not the
                    // editor pane
                    match suppressed_panes.remove(pane_id) {
                        Some((is_scrollback_editor, suppressed_pane)) if *is_scrollback_editor => {
                            (suppressed_pane.pid(), suppressed_pane)
                        },
                        _ => (*pane_id, p),
                    }
                })
                .map(|(pane_id, p)| {
                    let focused_clients: Vec<ClientId> = active_pane_ids
                        .iter()
                        .filter_map(|(c_id, p_id)| {
                            p_id.and_then(|p_id| if p_id == pane_id { Some(*c_id) } else { None })
                        })
                        .collect();
                    let (default_fg, default_bg) = p.get_pane_default_colors();
                    PaneLayoutMetadata::new(
                        pane_id,
                        p.position_and_size(),
                        p.borderless(),
                        p.invoked_with().clone(),
                        p.custom_title(),
                        !focused_clients.is_empty(),
                        if self.serialize_pane_viewport {
                            p.serialize(self.scrollback_lines_to_serialize)
                        } else {
                            None
                        },
                        focused_clients,
                        default_fg,
                        default_bg,
                        p.border_style_override(),
                        Some(p.pane_uuid().to_string()),
                        // a pane that never got a handle - the trait default - has an empty one,
                        // and serializing that would put a handle nothing can address into the
                        // snapshot
                        Some(p.pane_handle()).filter(|handle| !handle.is_empty()),
                    )
                    .with_attention_flags(
                        self.attention.pane_is_muted(&pane_id.into()),
                        self.attention.pane_ignores_output(&pane_id.into()),
                    )
                    .with_prefill_pending(self.prefill_is_pending(pane_id, p.as_ref()))
                })
                .collect();
            session_layout_metadata.add_tab(
                tab.name.clone(),
                tab_is_focused,
                hide_floating_panes,
                tiled_panes,
                floating_panes,
            );
            session_layout_metadata
                .set_last_tab_attention_muted(self.attention.tab_is_muted(tab.id));
        }
        session_layout_metadata
    }
    fn update_plugin_loading_stage(
        &mut self,
        pid: u32,
        loading_indication: LoadingIndication,
    ) -> bool {
        if loading_indication.is_error() && self.popup_plugin_failed(pid) {
            return true;
        }
        let all_tabs = self.get_tabs_mut();
        let mut found_plugin = false;
        for tab in all_tabs.values_mut() {
            if tab.has_plugin(pid) {
                found_plugin = true;
                tab.update_plugin_loading_stage(pid, loading_indication);
                break;
            }
        }
        found_plugin
    }
    fn connected_clients_contains(&self, client_id: &ClientId) -> bool {
        self.connected_clients.borrow().contains_key(client_id)
    }
    fn get_client_pane_group(&self, client_id: &ClientId) -> HashSet<PaneId> {
        self.current_pane_group
            .borrow()
            .get_client_pane_group(client_id)
    }
    fn clear_pane_group(&mut self, client_id: &ClientId) {
        self.current_pane_group
            .borrow_mut()
            .clear_pane_group(client_id);
        self.currently_marking_pane_group
            .borrow_mut()
            .remove(client_id);
    }
    fn toggle_pane_id_in_group(&mut self, pane_id: PaneId, client_id: &ClientId) {
        let surface_size = self.size_of_tab_of_client(*client_id);
        {
            let mut pane_groups = self.current_pane_group.borrow_mut();
            pane_groups.toggle_pane_id_in_group(pane_id, surface_size, client_id);
        }
        self.retain_only_existing_panes_in_pane_groups();
    }
    fn add_pane_id_to_group(&mut self, pane_id: PaneId, client_id: &ClientId) {
        let surface_size = self.size_of_tab_of_client(*client_id);
        {
            let mut pane_groups = self.current_pane_group.borrow_mut();
            pane_groups.add_pane_id_to_group(pane_id, surface_size, client_id);
        }
        self.retain_only_existing_panes_in_pane_groups();
    }
    fn add_active_pane_to_group_if_marking(&mut self, client_id: &ClientId) {
        {
            if self
                .currently_marking_pane_group
                .borrow()
                .get(client_id)
                .copied()
                .unwrap_or(false)
            {
                let active_pane_id = self.get_active_pane_id(&client_id);
                if let Some(active_pane_id) = active_pane_id {
                    self.add_pane_id_to_group(active_pane_id, &client_id);
                }
            }
        }
        self.retain_only_existing_panes_in_pane_groups();
    }
    fn get_active_pane_id(&self, client_id: &ClientId) -> Option<PaneId> {
        let active_tab = self.get_active_tab(*client_id).ok()?;
        active_tab.get_active_pane_id(*client_id)
    }

    fn pane_title(&self, pane_id: PaneId) -> Option<String> {
        self.tabs
            .values()
            .find_map(|tab| tab.get_pane_with_id(pane_id))
            .map(|pane| pane.current_title())
    }

    fn get_pane_info(&self, pane_id: PaneId) -> Option<PaneInfo> {
        // Search through all tabs to find the pane
        for tab in self.tabs.values() {
            if let Some(pane_info) = tab.get_pane_info(pane_id) {
                let mut pane_infos = vec![pane_info];
                self.decorate_pane_infos(&mut pane_infos);
                return pane_infos.pop();
            }
        }
        None
    }

    fn get_tab_info(&self, tab_id: usize) -> Option<TabInfo> {
        // Look up tab by its stable ID
        self.tabs.get(&tab_id).map(|tab| {
            let all_focused_clients: Vec<ClientId> = self
                .active_tab_ids
                .iter()
                .filter(|(_c_id, active_tab_id)| **active_tab_id == tab.id)
                .map(|(c_id, _)| c_id)
                .copied()
                .collect();
            let (active_swap_layout_name, is_swap_layout_dirty) = tab.swap_layout_info();
            let tab_viewport = tab.get_viewport();
            let tab_display_area = tab.get_display_area();
            let selectable_tiled_panes_count = tab.get_selectable_tiled_panes_count();
            let selectable_floating_panes_count = tab.get_selectable_floating_panes_count();

            TabInfo {
                position: tab.position,
                name: tab.name.clone(),
                active: self.active_tab_ids.values().any(|i| i == &tab.id),
                panes_to_hide: tab.panes_to_hide_count(),
                is_fullscreen_active: tab.is_fullscreen_active(),
                is_sync_panes_active: tab.is_sync_panes_active(),
                are_floating_panes_visible: tab.are_floating_panes_visible(),
                other_focused_client_slots: self.display_slots_of_clients(&all_focused_clients),
                other_focused_clients: all_focused_clients,
                active_swap_layout_name,
                is_swap_layout_dirty,
                viewport_rows: tab_viewport.rows,
                viewport_columns: tab_viewport.cols,
                display_area_rows: tab_display_area.rows,
                display_area_columns: tab_display_area.cols,
                selectable_tiled_panes_count,
                selectable_floating_panes_count,
                tab_id: tab.id,
                has_bell_notification: tab.tab_has_pending_bell
                    && !self.active_tab_ids.values().any(|i| i == &tab.id),
                is_flashing_bell: tab.tab_bell_flash
                    && !self.active_tab_ids.values().any(|i| i == &tab.id),
                attention: self.tab_attention(tab),
            }
        })
    }

    fn group_and_ungroup_panes(
        &mut self,
        pane_ids_to_group: Vec<PaneId>,
        pane_ids_to_ungroup: Vec<PaneId>,
        for_all_clients: bool,
        client_id: ClientId,
    ) {
        let surface_size = self.size_of_tab_of_client(client_id);
        if for_all_clients {
            {
                let mut current_pane_group = self.current_pane_group.borrow_mut();
                current_pane_group.group_and_ungroup_panes_for_all_clients(
                    pane_ids_to_group,
                    pane_ids_to_ungroup,
                    surface_size,
                );
            }
        } else {
            {
                let mut current_pane_group = self.current_pane_group.borrow_mut();
                current_pane_group.group_and_ungroup_panes(
                    pane_ids_to_group,
                    pane_ids_to_ungroup,
                    surface_size,
                    &client_id,
                );
            }
        }
        self.retain_only_existing_panes_in_pane_groups();
        let _ = self.log_and_report_session_state();
    }
    fn retain_only_existing_panes_in_pane_groups(&mut self) {
        let clients_with_empty_group = {
            let mut clients_with_empty_group = vec![];
            let mut current_pane_group = { self.current_pane_group.borrow().clone_inner() };
            for (client_id, panes_in_group) in current_pane_group.iter_mut() {
                let all_tabs = self.get_tabs();
                panes_in_group.retain(|p_id| {
                    let mut found = false;
                    for tab in all_tabs.values() {
                        if tab.has_pane_with_pid(&p_id) {
                            found = true;
                            break;
                        }
                    }
                    found
                });
                if panes_in_group.is_empty() {
                    clients_with_empty_group.push(*client_id)
                }
            }
            self.current_pane_group
                .borrow_mut()
                .override_groups_with(current_pane_group);
            clients_with_empty_group
        };
        for client_id in &clients_with_empty_group {
            self.currently_marking_pane_group
                .borrow_mut()
                .remove(client_id);
        }
        if !clients_with_empty_group.is_empty() {
            let all_tabs = self.get_tabs_mut();
            for tab in all_tabs.values_mut() {
                let _ = tab.update_input_modes();
            }
        }
    }
    /// fork addition: whether any connected client's focus moved since the last call
    ///
    /// Moving focus inside a tab only renders - it never reaches `log_and_report_session_state` -
    /// so `is_focused` in the pane manifest would describe the old focus until something else
    /// reported. The render path asks this and rebuilds the manifest when it says yes. This costs
    /// two hash lookups per connected client, and the render it hangs off is debounced to 10ms.
    fn focus_moved_since_last_report(&mut self) -> bool {
        let mut current_focus = HashMap::new();
        let connected_clients: Vec<ClientId> =
            self.connected_clients.borrow().keys().copied().collect();
        for client_id in connected_clients {
            let (Some(pane_id), Some(tab_id)) = (
                self.get_active_pane_id(&client_id),
                self.active_tab_ids.get(&client_id).copied(),
            ) else {
                continue;
            };
            current_focus.insert(client_id, (pane_id, tab_id));
        }
        let focus_moved = current_focus
            .iter()
            .any(|(client_id, focus)| self.last_reported_focus.get(client_id) != Some(focus));
        self.last_reported_focus = current_focus;
        focus_moved
    }
    fn update_active_pane_ids(&mut self) {
        let connected_clients: Vec<ClientId> =
            self.connected_clients.borrow().keys().copied().collect();
        for client_id in connected_clients {
            if let Some(active_pane_id) = self.get_active_pane_id(&client_id) {
                let active_pane_id: PaneId = active_pane_id.into();
                let history = self.pane_history.entry(client_id).or_insert_with(|| vec![]);
                history.retain(|e| e != &active_pane_id);
                history.push(active_pane_id.into());
            }
        }
    }
    fn subscribe_to_pane_renders(
        &mut self,
        subscriber_client_id: ClientId,
        pane_ids: Vec<zellij_utils::data::PaneId>,
        scrollback: Option<usize>,
        ansi: bool,
    ) {
        let mut previous_viewports = HashMap::new();
        let mut valid_pane_ids = HashSet::new();

        // Get a regular client ID for plugin pane content queries
        let regular_client_id = self
            .connected_clients
            .borrow()
            .keys()
            .find(|id| !self.watcher_clients.contains_key(id))
            .copied();

        for pane_id in &pane_ids {
            let server_pane_id: PaneId = (*pane_id).into();
            let mut found = false;

            for tab in self.tabs.values() {
                if let Some(pane) = tab.get_pane_with_id(server_pane_id) {
                    let get_full_scrollback = scrollback.is_some();
                    let max_lines = scrollback.and_then(|n| if n == 0 { None } else { Some(n) });

                    // For plugin panes, use a regular client_id; for terminal panes, None is fine
                    let query_client_id = match server_pane_id {
                        PaneId::Plugin(_) => regular_client_id,
                        PaneId::Terminal(_) => None,
                    };
                    let contents = if ansi {
                        pane.pane_contents_with_ansi(
                            query_client_id,
                            get_full_scrollback,
                            max_lines,
                        )
                    } else {
                        pane.pane_contents(query_client_id, get_full_scrollback, max_lines)
                    };

                    if let Some(os_input) = &self.bus.os_input {
                        let scrollback_data = if scrollback.is_some() {
                            Some(contents.lines_above_viewport.clone())
                        } else {
                            None
                        };
                        let _ = os_input.send_to_client(
                            subscriber_client_id,
                            ServerToClientMsg::PaneRenderUpdate {
                                pane_id: *pane_id,
                                viewport: contents.viewport.clone(),
                                scrollback: scrollback_data,
                                is_initial: true,
                            },
                        );
                    }

                    previous_viewports.insert(*pane_id, contents.viewport);
                    valid_pane_ids.insert(*pane_id);
                    found = true;
                    break;
                }
            }

            if !found {
                if let Some(os_input) = &self.bus.os_input {
                    let _ = os_input.send_to_client(
                        subscriber_client_id,
                        ServerToClientMsg::LogError {
                            lines: vec![format!("Pane {} not found", pane_id)],
                        },
                    );
                }
            }
        }

        if !valid_pane_ids.is_empty() {
            self.pane_render_subscribers.insert(
                subscriber_client_id,
                PaneRenderSubscription {
                    pane_ids: valid_pane_ids,
                    previous_viewports,
                    ansi,
                },
            );
        } else {
            // a subscribe that named no live pane replaces whatever this client was subscribed
            // to before, rather than leaving the server and the consumer disagreeing about it
            self.pane_render_subscribers.remove(&subscriber_client_id);
        }
    }
    /// Build one contents map for every subscribed pane and deliver from it.
    ///
    /// The render report only carries the panes a client is looking at: `Tab::render` returns early
    /// for a tab no client is on, and floating panes are rendered only while they are visible. So a
    /// subscriber that named a pane elsewhere would be served from the report while nobody was
    /// attached and go silent the moment somebody was. Whatever the report is missing is queried
    /// from its tab here, which is what the detached path always did for every pane — `report` is
    /// simply `None` there.
    fn deliver_to_pane_subscribers(&mut self, report: Option<&PaneRenderReport>) {
        let reported = report.and_then(|r| r.all_pane_contents.values().next());
        let reported_with_ansi = report.and_then(|r| r.all_pane_contents_with_ansi.values().next());
        let has_ansi_subscribers = self.pane_render_subscribers.values().any(|s| s.ansi);

        // Collect unique pane IDs across all subscribers
        let all_subscribed_ids: HashSet<zellij_utils::data::PaneId> = self
            .pane_render_subscribers
            .values()
            .flat_map(|sub| sub.pane_ids.iter().copied())
            .collect();

        // a plugin pane keeps a grid per client, so it is read the way the initial delivery reads
        // it - through a regular client - rather than through the None a terminal pane wants
        let regular_client_id = self
            .connected_clients
            .borrow()
            .keys()
            .find(|id| !self.watcher_clients.contains_key(id))
            .copied();

        let mut pane_map: HashMap<zellij_utils::data::PaneId, PaneContents> = HashMap::new();
        let mut ansi_pane_map: HashMap<zellij_utils::data::PaneId, PaneContents> = HashMap::new();
        for pane_id in &all_subscribed_ids {
            if let Some(contents) = reported.and_then(|m| m.get(pane_id)) {
                pane_map.insert(*pane_id, contents.clone());
            }
            if let Some(contents) = reported_with_ansi.and_then(|m| m.get(pane_id)) {
                ansi_pane_map.insert(*pane_id, contents.clone());
            }
            let needs_plain = !pane_map.contains_key(pane_id);
            let needs_ansi = has_ansi_subscribers && !ansi_pane_map.contains_key(pane_id);
            if !needs_plain && !needs_ansi {
                continue;
            }

            let server_pane_id: PaneId = (*pane_id).into();
            let query_client_id = match server_pane_id {
                PaneId::Plugin(_) => regular_client_id,
                PaneId::Terminal(_) => None,
            };
            for tab in self.tabs.values() {
                if let Some(pane) = tab.get_pane_with_id(server_pane_id) {
                    if needs_plain {
                        pane_map.insert(*pane_id, pane.pane_contents(query_client_id, false, None));
                    }
                    if needs_ansi {
                        ansi_pane_map.insert(
                            *pane_id,
                            pane.pane_contents_with_ansi(query_client_id, false, None),
                        );
                    }
                    break;
                }
            }
        }

        let ansi_map_ref = if has_ansi_subscribers {
            Some(&ansi_pane_map)
        } else {
            None
        };
        self.deliver_subscriber_updates_from_map(&pane_map, ansi_map_ref);
    }
    fn deliver_subscriber_updates_from_map(
        &mut self,
        pane_map: &HashMap<zellij_utils::data::PaneId, PaneContents>,
        ansi_pane_map: Option<&HashMap<zellij_utils::data::PaneId, PaneContents>>,
    ) {
        // Collect updates to send, avoiding borrow conflicts
        let mut updates_to_send: Vec<(ClientId, ServerToClientMsg)> = Vec::new();
        let mut dead_subscribers: Vec<ClientId> = Vec::new();

        for (subscriber_id, subscription) in &self.pane_render_subscribers {
            let effective_map = if subscription.ansi {
                ansi_pane_map.unwrap_or(pane_map)
            } else {
                pane_map
            };

            for pane_id in &subscription.pane_ids {
                if let Some(contents) = effective_map.get(pane_id) {
                    let changed = subscription
                        .previous_viewports
                        .get(pane_id)
                        .map(|prev| prev != &contents.viewport)
                        .unwrap_or(true);

                    if changed {
                        updates_to_send.push((
                            *subscriber_id,
                            ServerToClientMsg::PaneRenderUpdate {
                                pane_id: *pane_id,
                                viewport: contents.viewport.clone(),
                                scrollback: None,
                                is_initial: false,
                            },
                        ));
                    }
                }
            }
        }

        // Send updates. A subscriber whose buffer is full is behind, not dead: skip its update
        // and leave its previous viewport alone, so the next tick re-sends the current contents.
        // Only a client that is actually gone loses its subscription.
        //
        // The skip is per pane, not per subscriber: a channel that fills mid-batch takes some of
        // a subscriber's panes and refuses the rest, and forgetting what the panes it accepted
        // now show would re-send those contents on the next tick as if they had changed.
        let mut busy_updates: Vec<(ClientId, zellij_utils::data::PaneId)> = Vec::new();
        for (subscriber_id, msg) in &updates_to_send {
            if let Some(os_input) = &self.bus.os_input {
                match os_input.try_send_to_client(*subscriber_id, msg.clone()) {
                    Ok(()) => {},
                    Err(SendToClientError::ClientBusy) => {
                        if let ServerToClientMsg::PaneRenderUpdate { pane_id, .. } = msg {
                            busy_updates.push((*subscriber_id, *pane_id));
                        }
                    },
                    Err(SendToClientError::ClientGone) => {
                        dead_subscribers.push(*subscriber_id);
                    },
                }
            }
        }

        // Update previous viewports for successful sends
        for (subscriber_id, msg) in updates_to_send {
            if dead_subscribers.contains(&subscriber_id) {
                continue;
            }
            if let ServerToClientMsg::PaneRenderUpdate {
                pane_id, viewport, ..
            } = msg
            {
                if busy_updates.contains(&(subscriber_id, pane_id)) {
                    continue;
                }
                if let Some(subscription) = self.pane_render_subscribers.get_mut(&subscriber_id) {
                    subscription.previous_viewports.insert(pane_id, viewport);
                }
            }
        }

        for id in dead_subscribers {
            self.pane_render_subscribers.remove(&id);
        }
    }
    /// What a session event stream compares: the tabs, and the pane list `list-panes` answers
    /// with.
    fn session_event_model(&self) -> StreamModel {
        let mut tabs: Vec<&Tab> = self.tabs.values().collect();
        tabs.sort_by_key(|tab| tab.position);
        let tabs = tabs
            .into_iter()
            .map(|tab| StreamTab {
                tab_id: tab.id,
                name: tab.name.clone(),
            })
            .collect();
        let panes = self.collect_pane_list(false).unwrap_or_default();
        StreamModel::new(tabs, panes)
    }
    /// `zellij action watch`: the first lines of a new stream, and the stream kept for later.
    fn subscribe_to_session_events(&mut self, client_id: ClientId, agents_only: bool) {
        let server_build_id = zellij_utils::session_lifecycle::own_executable()
            .and_then(|identity| identity.build_id)
            .map(|id| id.iter().map(|byte| format!("{:02x}", byte)).collect());
        let hello = StreamEvent::Hello {
            server_version: zellij_utils::consts::VERSION.to_owned(),
            server_build_id,
            session: self.session_name.clone(),
        };
        let model = self.session_event_model();
        let (stream, lines) = EventStream::start(
            &self.session_event_epoch,
            hello,
            &model,
            agents_only,
            zellij_utils::event_stream::now_ms(),
        );
        if !self.send_session_event_lines(client_id, lines) {
            return;
        }
        self.session_event_streams.insert(client_id, stream);
        self.session_event_last_look = Some(Instant::now());
        self.start_session_event_ticker();
    }
    /// Look at the session for every stream, and send each the lines its difference is worth.
    ///
    /// `now` is false on the render path, which can run many times a second under output: there a
    /// look is skipped if the last one was under 100ms ago, and the tick picks it up instead.
    fn look_for_session_events(&mut self, now: bool) {
        if self.session_event_streams.is_empty() {
            return;
        }
        if !now
            && self
                .session_event_last_look
                .map_or(false, |at| at.elapsed() < Duration::from_millis(100))
        {
            return;
        }
        self.session_event_last_look = Some(Instant::now());
        let model = self.session_event_model();
        let now_ms = zellij_utils::event_stream::now_ms();
        let mut outgoing = Vec::new();
        for (client_id, stream) in self.session_event_streams.iter_mut() {
            let lines = stream.advance(&model, now_ms);
            if !lines.is_empty() {
                outgoing.push((*client_id, lines));
            }
        }
        for (client_id, lines) in outgoing {
            if !self.send_session_event_lines(client_id, lines) {
                self.drop_session_event_stream(client_id);
            }
        }
    }
    /// Send lines to a stream's client, in order. False when the client is gone.
    ///
    /// A client that is behind has its lines buffered, never dropped: a stream that skipped a line
    /// would break the promise that `seq` has no gaps.
    fn send_session_event_lines(&self, client_id: ClientId, lines: Vec<String>) -> bool {
        let Some(os_input) = &self.bus.os_input else {
            return true;
        };
        for line in lines {
            if os_input
                .send_to_client(client_id, ServerToClientMsg::ForkSessionEvent { line })
                .is_err()
            {
                return false;
            }
        }
        true
    }
    fn drop_session_event_stream(&mut self, client_id: ClientId) {
        self.session_event_streams.remove(&client_id);
        if self.session_event_streams.is_empty() {
            if let Some(running) = self.session_event_ticker.take() {
                running.store(false, Ordering::SeqCst);
            }
        }
    }
    /// The tick that makes a look happen when nothing else does: the trailing `pane_output` line
    /// of a pane that went quiet, and a change the render path's rate limit put off. It runs only
    /// while a stream does.
    fn start_session_event_ticker(&mut self) {
        if self.session_event_ticker.is_some() {
            return;
        }
        let running = Arc::new(AtomicBool::new(true));
        self.session_event_ticker = Some(running.clone());
        let senders = self.bus.senders.clone();
        let _ = std::thread::Builder::new()
            .name("session_event_tick".to_owned())
            .spawn(move || {
                while running.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(250));
                    if !running.load(Ordering::SeqCst) {
                        break;
                    }
                    if senders
                        .send_to_screen(ScreenInstruction::SessionEventTick)
                        .is_err()
                    {
                        break;
                    }
                }
            });
    }
    fn notify_pane_closed_to_subscribers(&mut self, pane_id: zellij_utils::data::PaneId) {
        self.notify_mirrors_pane_closed(pane_id.into());
        if let zellij_utils::data::PaneId::Plugin(plugin_pane_id) = pane_id {
            self.forget_live_views_of_closed_pane(plugin_pane_id);
        }
        let mut dead_subscribers = Vec::new();

        for (subscriber_id, subscription) in &mut self.pane_render_subscribers {
            if subscription.pane_ids.remove(&pane_id) {
                // a terminal id can be reused once the pane holding it is gone, and a stale
                // viewport under a reused id would silence the first update the new pane sends
                subscription.previous_viewports.remove(&pane_id);
                if let Some(os_input) = &self.bus.os_input {
                    let _ = os_input.send_to_client(
                        *subscriber_id,
                        ServerToClientMsg::SubscribedPaneClosed { pane_id },
                    );
                }
                if subscription.pane_ids.is_empty() {
                    if let Some(os_input) = &self.bus.os_input {
                        let _ = os_input.send_to_client(
                            *subscriber_id,
                            ServerToClientMsg::Exit {
                                exit_reason: ExitReason::Normal,
                            },
                        );
                    }
                    dead_subscribers.push(*subscriber_id);
                }
            }
        }

        for id in dead_subscribers {
            self.pane_render_subscribers.remove(&id);
        }
    }
}

#[cfg(not(test))]
fn get_default_editor() -> Option<PathBuf> {
    std::env::var("EDITOR")
        .or_else(|_| std::env::var("VISUAL"))
        .map(|e| PathBuf::from(e))
        .ok()
}

#[cfg(test)]
fn get_default_editor() -> Option<PathBuf> {
    None
}

fn find_already_running_panes(
    tiled_layout: &TiledPaneLayout,
    floating_layouts: &[FloatingPaneLayout],
    active_tab: &Tab,
) -> (Vec<Option<Run>>, Vec<usize>) {
    let mut layout_tiled_instructions = tiled_layout.extract_run_instructions();
    let running_tiled_instructions: Vec<Option<Run>> = active_tab
        .get_tiled_panes()
        .map(|(_, pane)| pane.invoked_with().clone())
        .chain(
            active_tab
                .suppressed_stack_list_members()
                .map(|(_, pane)| pane.invoked_with().clone()),
        )
        .collect();

    let mut tiled_to_ignore = Vec::new();
    for running_instr in running_tiled_instructions {
        if let Some(pos) = layout_tiled_instructions
            .iter()
            .position(|layout_instr| layout_instr == &running_instr)
        {
            layout_tiled_instructions.remove(pos);
            tiled_to_ignore.push(running_instr);
        }
    }

    let mut running_floating_instructions: Vec<Option<Run>> = active_tab
        .get_floating_panes()
        .map(|(_, pane)| pane.invoked_with().clone())
        .collect();

    let mut floating_indices = Vec::new();
    for (idx, floating_layout) in floating_layouts.iter().enumerate() {
        if let Some(pos) = running_floating_instructions
            .iter()
            .position(|instr| instr == &floating_layout.run)
        {
            running_floating_instructions.remove(pos);
            floating_indices.push(idx);
        }
    }

    (tiled_to_ignore, floating_indices)
}

const MAX_REMEMBERED_PANES_NEVER_CREATED: usize = 1024;

fn mark_action_as_failed(completion: &mut Option<NotificationEnd>, error_message: &str) {
    if let Some(completion) = completion.as_mut() {
        completion.set_exit_status(1);
        completion.set_error_message(error_message.to_owned());
    }
}

// The box is here in order to make the
// NewClient enum smaller
#[allow(clippy::boxed_local)]
fn ui_update_needed(result: Result<bool>) -> bool {
    match result {
        Ok(should_update_ui) => should_update_ui,
        Err(e) => {
            Err::<(), _>(e).non_fatal();
            false
        },
    }
}

pub(crate) fn screen_thread_main(
    bus: Bus<ScreenInstruction>,
    max_panes: Option<usize>,
    client_attributes: ClientAttributes,
    config: Config,
    debug: bool,
    default_layout: Box<Layout>,
    default_keybinds: SharedKeybinds,
    session_id: String,
    live_view_captures: crate::pane_mirror::SharedLiveViewCaptures,
    input_guards: crate::input_guard::SharedInputGuards,
) -> Result<()> {
    // Resolve `theme_dark` / `theme_light` to concrete `Styling` from the
    // bundled themes BEFORE `config.options` is moved out below. These
    // populate Screen's auto-switch state at startup; runtime updates
    // continue to flow through `propagate_configuration_changes`.
    let host_theme_dark_styling = config.theme_dark().map(|theme| theme.palette);
    let host_theme_light_styling = config.theme_light().map(|theme| theme.palette);
    if config.options.theme_dark.is_some() && host_theme_dark_styling.is_none() {
        log::warn!(
            "theme_dark='{}' not found in themes; auto-theme switch disabled for dark.",
            config.options.theme_dark.as_deref().unwrap_or("?")
        );
    }
    if config.options.theme_light.is_some() && host_theme_light_styling.is_none() {
        log::warn!(
            "theme_light='{}' not found in themes; auto-theme switch disabled for light.",
            config.options.theme_light.as_deref().unwrap_or("?")
        );
    }

    let explicit_theme_hue = config.options.explicit_theme_hue;

    let config_options = config.options;
    let host_notification_protocol = config_options
        .host_notification_protocol
        .unwrap_or_default();
    let arrow_fonts = !config_options.simplified_ui.unwrap_or_default();
    let pane_frame_style = PaneFrameStyle::from_options(&config_options);
    let auto_layout = config_options.auto_layout.unwrap_or(true);
    let session_serialization = config_options.session_serialization.unwrap_or(true);
    let serialize_pane_viewport = config_options.serialize_pane_viewport.unwrap_or(false);
    let scrollback_lines_to_serialize = config_options.scrollback_lines_to_serialize;
    let session_is_mirrored = config_options.mirror_session.unwrap_or(false);
    let layout_dir = config_options.layout_dir;
    let configured_default_shell = config_options.default_shell.clone();
    #[cfg(test)]
    let default_shell = config_options
        .default_shell
        .clone()
        .unwrap_or(PathBuf::from("/bin/sh"));
    #[cfg(not(test))]
    let default_shell = config_options
        .default_shell
        .clone()
        .unwrap_or_else(|| get_default_shell());
    let default_editor = config_options
        .scrollback_editor
        .clone()
        .or_else(|| get_default_editor());
    let default_layout_name = config_options
        .default_layout
        .map(|l| format!("{}", l.display()));
    let copy_options = CopyOptions::new(
        config_options.copy_command,
        config_options.copy_clipboard.unwrap_or_default(),
        config_options.copy_on_select.unwrap_or(true),
    );
    let web_server_ip = config_options
        .web_server_ip
        .unwrap_or_else(|| IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)));
    let web_server_port = config_options.web_server_port.unwrap_or(8082);
    let styled_underlines = config_options.styled_underlines.unwrap_or(true);
    let osc8_hyperlinks = config_options.osc8_hyperlinks.unwrap_or(true);
    let explicitly_disable_kitty_keyboard_protocol = config_options
        .support_kitty_keyboard_protocol
        .map(|e| !e) // this is due to the config options wording, if
        // "support_kitty_keyboard_protocol" is true,
        // explicitly_disable_kitty_keyboard_protocol is false and vice versa
        .unwrap_or(false); // by default, we try to support this if the terminal supports it and
                           // the program running inside a pane requests it
    let support_kitty_graphics_protocol = config_options
        .support_kitty_graphics_protocol
        .unwrap_or(true);
    let stacked_resize = config_options.stacked_resize.unwrap_or(true);
    let stacked_pane_list = config_options.stacked_pane_list.unwrap_or(true);
    let stacked_pane_list_orientation = config_options
        .stacked_pane_list_orientation
        .unwrap_or_default();
    let default_floating_size = config_options.default_floating_size.clone();
    let input_while_scrolled = config_options.input_while_scrolled.unwrap_or_default();
    let command_pane_on_clean_exit = config_options
        .command_pane_on_clean_exit
        .unwrap_or_default();
    let web_clients_allowed = config_options
        .web_sharing
        .map(|s| s.web_clients_allowed())
        .unwrap_or(false);
    let web_sharing = config_options.web_sharing.unwrap_or_else(Default::default);
    let advanced_mouse_actions = config_options.advanced_mouse_actions.unwrap_or(true);
    let osc133_command_selection = config_options.osc133_command_selection.unwrap_or(true);
    let word_separators = config_options
        .word_separators
        .clone()
        .unwrap_or_else(|| DEFAULT_WORD_SEPARATORS.to_owned());
    let mouse_scroll_resize = config_options.mouse_scroll_resize.unwrap_or(true);
    let scroll_mode_sync = config_options.scroll_mode_sync.unwrap_or(true);
    let mouse_hover_effects = config_options.mouse_hover_effects.unwrap_or(true);
    let mouse_hover_tips = config_options.mouse_hover_tips.unwrap_or(true);
    let visual_bell = config_options.visual_bell.unwrap_or(true);
    let bell_clear_delay_ms = config_options
        .bell_clear_delay_ms
        .unwrap_or(crate::bell_dwell::DEFAULT_BELL_CLEAR_DELAY_MS);
    let focus_follows_mouse = config_options.focus_follows_mouse.unwrap_or(false);
    let mouse_click_through = config_options.mouse_click_through.unwrap_or(false);
    let nested_session_handling = config_options.nested_session_handling.unwrap_or_default();
    let dangerously_enable_paste_buffer_read = config_options
        .dangerously_enable_paste_buffer_read
        .unwrap_or(false);

    let thread_senders = bus.senders.clone();
    let mut screen = Screen::new(
        bus,
        &client_attributes,
        max_panes,
        get_mode_info(
            config_options.default_mode.unwrap_or_default(),
            &client_attributes,
            PluginCapabilities {
                //  ¯\_(ツ)_/¯
                arrow_fonts: !arrow_fonts,
            },
            &Keybinds::default(),
            config_options.default_mode,
        ),
        pane_frame_style,
        auto_layout,
        session_is_mirrored,
        copy_options,
        debug,
        default_layout,
        default_layout_name,
        default_shell,
        session_serialization,
        serialize_pane_viewport,
        scrollback_lines_to_serialize,
        styled_underlines,
        osc8_hyperlinks,
        arrow_fonts,
        layout_dir,
        explicitly_disable_kitty_keyboard_protocol,
        support_kitty_graphics_protocol,
        stacked_resize,
        stacked_pane_list,
        stacked_pane_list_orientation,
        default_editor,
        default_floating_size,
        input_while_scrolled,
        command_pane_on_clean_exit,
        web_clients_allowed,
        web_sharing,
        advanced_mouse_actions,
        osc133_command_selection,
        word_separators,
        mouse_scroll_resize,
        scroll_mode_sync,
        mouse_hover_effects,
        mouse_hover_tips,
        visual_bell,
        bell_clear_delay_ms,
        focus_follows_mouse,
        mouse_click_through,
        web_server_ip,
        web_server_port,
        nested_session_handling,
        session_id,
    );
    screen.default_keybinds = default_keybinds;
    screen.live_views.borrow_mut().captures = live_view_captures;
    screen.input_guards = input_guards;
    if let Ok(mut guards) = screen.input_guards.lock() {
        guards.configure(
            config_options
                .input_guard_ms
                .unwrap_or(crate::input_guard::DEFAULT_GUARD_MS),
            crate::input_guard::Typing::from_config(config_options.input_guard_typing.as_deref()),
        );
        guards.configure_focus_wait(
            zellij_utils::focus_wait::configured_idle_ms(config_options.focus_wait_idle.as_deref()),
            zellij_utils::focus_wait::configured_max_ms(config_options.focus_wait_max.as_deref()),
        );
    }
    screen.default_context_menu_config = config.context_menu.clone();
    screen.default_mousebinds = config.mousebinds.clone();
    screen.configured_default_shell = configured_default_shell;
    screen.update_context_menu_enabled(config_options.context_menu_enabled.unwrap_or(true));
    // fork addition: the messages an earlier server held for this session's agents
    screen.agent_mail = crate::agent_mail::Mailbox::open(
        zellij_utils::consts::ZELLIJ_STATE_DIR
            .join("messages")
            .join(&screen.session_name),
        crate::program_status::now_ms(),
    );
    if !screen.agent_mail.is_empty() {
        screen.start_agent_mail_ticker();
    }
    screen.host_theme_dark_styling = host_theme_dark_styling;
    screen.host_theme_light_styling = host_theme_light_styling;
    screen.paste_buffer_read_enabled = dangerously_enable_paste_buffer_read;
    screen.swap_layout_notification = config_options.swap_layout_notification.unwrap_or(true);
    screen.update_grapheme_clusters(config_options.grapheme_clusters.unwrap_or(true));
    screen
        .set_mirror_resizes_source_pane(config_options.mirror_resizes_source_pane.unwrap_or(true));
    screen.set_live_view_release_key(config_options.live_view_release_key.clone());
    screen.on_quit = config_options.on_quit.unwrap_or_default();
    screen.hidden_bars = config_options
        .bars_hidden_on_start
        .clone()
        .unwrap_or_default();
    screen.hidden_bars_notification = config_options.hidden_bars_notification.unwrap_or(true);
    crate::ui::pane_contents_and_ui::set_frame_handle_shown(
        config_options.pane_frame_handle.unwrap_or(true),
    );
    screen.agent_mail_quiet_ms = zellij_utils::agent_mail::configured_quiet_ms(
        config_options.agent_message_quiet.as_deref(),
    );
    screen.agent_mail_startup_ms = zellij_utils::agent_mail::configured_startup_ms(
        config_options.agent_startup_grace.as_deref(),
    );
    screen.mode_hints_when_bars_hidden = config_options.mode_hints_when_bars_hidden.unwrap_or(true);
    screen.set_host_notification_protocol(host_notification_protocol);
    screen
        .attention
        .set_config(config.attention.clone(), crate::attention::now_ms());
    if screen.default_layout.session_attention_muted {
        screen
            .attention
            .set_session_muted(true, crate::attention::now_ms());
    }
    if let Some(session_name) = Some(screen.session_name.clone()).filter(|n| !n.is_empty()) {
        let session_id = Some(screen.session_id.clone())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| session_name.clone());
        let previous_metadata = std::fs::read_to_string(
            zellij_utils::consts::session_info_cache_file_name(&session_id),
        )
        .ok()
        .and_then(|raw| SessionInfo::from_string(&raw, &session_name).ok());
        if previous_metadata
            .map(|m| m.attention_muted)
            .unwrap_or(false)
        {
            screen
                .attention
                .set_session_muted(true, crate::attention::now_ms());
        }
    }
    if explicit_theme_hue.is_some() {
        screen
            .apply_configured_explicit_theme_hue(explicit_theme_hue)
            .non_fatal();
    } else {
        screen.resolve_default_theme_mode().non_fatal();
    }

    let mut pending_tab_ids: HashSet<usize> = HashSet::new();
    // The handles every pending tab is coming back under, held out of the generator's reach for as
    // long as any tab is still pending. A restore announces all of its tabs before the first tab's
    // panes exist, so reserving per tab - at the moment that tab's panes are built - would leave a
    // handle-less pane in an early tab free to take a name a later tab is restoring under.
    let mut restore_reservation = crate::pane_handles::Reservation::default();
    let mut pending_tab_switches: HashSet<(usize, ClientId)> = HashSet::new(); // usize is the
                                                                               // tab_index
    let mut pending_events_waiting_for_tab: Vec<ScreenInstruction> = vec![];
    let mut pending_events_waiting_for_client: Vec<ScreenInstruction> = vec![];
    let mut pending_events_waiting_for_pane: HashMap<PaneId, Vec<ScreenInstruction>> =
        HashMap::new();
    let mut plugin_loading_message_cache = HashMap::new();
    let mut keybind_intercepts = HashMap::new();
    loop {
        let (event, mut err_ctx) = screen
            .bus
            .recv()
            .context("failed to receive event on channel")?;
        // fork addition: the person's typing under an input guard goes to the pane they were in,
        // or nowhere; without a guard it is an ordinary `WriteCharacter`
        let event = match event {
            ScreenInstruction::PersonWrite(key, bytes, is_kitty, client_id, completion) => {
                if screen.route_guarded_typing(client_id, &key, &bytes, is_kitty) {
                    drop(completion);
                    continue;
                }
                ScreenInstruction::WriteCharacter(key, bytes, is_kitty, client_id, completion)
            },
            event => event,
        };
        let screen_context: ScreenContext = (&event).into();
        err_ctx.add_call(ContextType::Screen(screen_context));

        // here we start caching resizes, so that we'll send them in bulk at the end of each event
        // when this cache is Dropped, for more information, see the comments in PtyWriter
        let _resize_cache = ResizeCache::new(thread_senders.clone());
        if screen.pending_session_card.is_some()
            && !matches!(event, ScreenInstruction::OpenSessionCard(..))
            && !screen.tabs.is_empty()
        {
            screen.open_pending_session_card();
        }

        match event {
            ScreenInstruction::PrefillPane(terminal_id, prefill) => {
                screen.pending_prefills.insert(terminal_id, prefill);
            },
            ScreenInstruction::UpdatePaneProcessInfo {
                process_info,
                detect_agents,
                pane_frame_agent_name,
            } => {
                screen.pane_process_info = process_info;
                screen.detect_agents = detect_agents;
                screen.note_agent_starts(Instant::now());
                screen.note_last_agents();
                // an agent's identity comes from here, so a watch looks at once
                screen.look_for_session_events(true);
                let names: Vec<_> = screen
                    .tabs
                    .values()
                    .flat_map(|tab| screen.pane_infos_for_tab(tab))
                    .filter(|info| !info.is_plugin)
                    .map(|info| {
                        let name = if pane_frame_agent_name {
                            screen.agent_in_pane(&info).and_then(|agent| agent.name)
                        } else {
                            None
                        };
                        (info.id, name)
                    })
                    .collect();
                for tab in screen.tabs.values_mut() {
                    for (id, name) in &names {
                        if let Some(pane) = tab.get_pane_with_id_mut(PaneId::Terminal(*id)) {
                            pane.set_frame_agent_name(name.clone());
                        }
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::PtyBytes(pid, vte_bytes) => {
                if let Some(vte_bytes) = screen.apply_pty_bytes(pid, vte_bytes)? {
                    if !screen.pane_will_never_be_created(&PaneId::Terminal(pid)) {
                        pending_events_waiting_for_pane
                            .entry(PaneId::Terminal(pid))
                            .or_default()
                            .push(ScreenInstruction::PtyBytes(pid, vte_bytes));
                    }
                }
            },
            ScreenInstruction::PluginBytes(mut plugin_render_assets) => {
                for plugin_render_asset in plugin_render_assets.iter_mut() {
                    let plugin_id = plugin_render_asset.plugin_id;
                    let client_id = plugin_render_asset.client_id;
                    let vte_bytes: Vec<u8> = plugin_render_asset.bytes.drain(..).collect();

                    let all_tabs = screen.get_tabs_mut();
                    for tab in all_tabs.values_mut() {
                        if let Some((rows, columns)) = plugin_render_asset.rendered_size {
                            if tab.drop_popup_render_of_another_size(plugin_id, rows, columns) {
                                break;
                            }
                        }
                        if tab.has_plugin(plugin_id) {
                            tab.handle_plugin_bytes(plugin_id, client_id, vte_bytes)
                                .context("failed to process plugin bytes")?;
                            break;
                        }
                    }
                    screen.render_blocker.remove_blocking_plugin(plugin_id);
                }
                screen.render(Some(plugin_render_assets))?;
            },
            ScreenInstruction::Render => {
                screen.render(None)?;
            },
            ScreenInstruction::SendVteInstructionToClients(client_ids, vte_instruction) => {
                screen.queue_vte_instruction_for_clients(client_ids, vte_instruction);
                screen.render(None)?;
            },
            ScreenInstruction::RenderToClients => {
                // render_blocker.can_render() returning true means that either all pending plugins
                // (only those waiting for a new tab layout to be applied!) have been rendered or
                // that a 100ms timeout has been reached (more info in the RenderBlocker comment)
                if screen.render_blocker.can_render() {
                    screen.render_to_clients()?;
                    screen.look_for_session_events(false);
                } else {
                    screen.render(None)?;
                }
            },
            ScreenInstruction::NewPane(
                pid,
                initial_pane_title,
                hold_for_command,
                invoked_with,
                new_pane_placement,
                start_suppressed,
                client_or_tab_index,
                mut completion_tx,
                set_blocking,
            ) => {
                completion_tx.as_mut().map(|c| c.set_affected_pane_id(pid));
                let attention_command = match (&invoked_with, &hold_for_command, pid) {
                    (Some(Run::Command(run_command)), None, PaneId::Terminal(terminal_id))
                        if run_command.hold_on_close || run_command.notify =>
                    {
                        Some((terminal_id, run_command.to_string(), run_command.notify))
                    },
                    _ => None,
                };

                let (blocking_notification, mut completion_tx) = if set_blocking {
                    (completion_tx, None)
                } else {
                    (None, completion_tx)
                };

                match client_or_tab_index {
                    ClientTabIndexOrPaneId::ClientId(client_id)
                    | ClientTabIndexOrPaneId::ClientIdNoFocus(client_id) => {
                        let should_focus_pane =
                            matches!(client_or_tab_index, ClientTabIndexOrPaneId::ClientId(_));
                        let mut blocking_notification = blocking_notification;
                        let mut found_tab = false;
                        active_tab_and_connected_client_id_with_first_tab_fallback!(screen, client_id, |tab: &mut Tab, client_id: Option<ClientId>| {
                            found_tab = true;
                            tab.new_pane(pid,
                               initial_pane_title,
                               invoked_with,
                               start_suppressed,
                               should_focus_pane,
                               new_pane_placement,
                               client_id,
                               blocking_notification.take()
                           )
                        }, ?);
                        if !found_tab {
                            screen.close_pane_that_was_not_created(
                                pid,
                                blocking_notification.take(),
                                PaneNotCreatedReason::TabNotFound,
                            );
                        }
                        if let Some(hold_for_command) = hold_for_command {
                            let is_first_run = true;
                            active_tab_and_connected_client_id_with_first_tab_fallback!(
                                screen,
                                client_id,
                                |tab: &mut Tab, _client_id: Option<ClientId>| tab.hold_pane(
                                    pid,
                                    None,
                                    is_first_run,
                                    hold_for_command
                                )
                            )
                        }
                        if should_focus_pane {
                            screen.sync_scroll_mode_on_focus(client_id)?;
                        }
                    },
                    ClientTabIndexOrPaneId::TabIndex(tab_index)
                    | ClientTabIndexOrPaneId::TabIndexNoFocus(tab_index) => {
                        let should_focus_pane =
                            matches!(client_or_tab_index, ClientTabIndexOrPaneId::TabIndex(_));
                        // Some placements (directional split, stacked without a
                        // target pane) need a client_id to know which pane to
                        // split relative to. Only resolve one when required.
                        let needs_client_id = matches!(
                            new_pane_placement,
                            NewPanePlacement::Tiled {
                                direction: Some(_),
                                ..
                            } | NewPanePlacement::Stacked {
                                pane_id_to_stack_under: None,
                                ..
                            }
                        );
                        let client_id = if needs_client_id {
                            screen
                                .active_tab_ids
                                .iter()
                                .find(|(_, tid)| **tid == tab_index)
                                .map(|(cid, _)| *cid)
                                .or_else(|| screen.active_tab_ids.keys().next().copied())
                        } else {
                            None
                        };
                        if let Some(active_tab) = screen.tabs.get_mut(&tab_index) {
                            active_tab.new_pane(
                                pid,
                                initial_pane_title,
                                invoked_with,
                                start_suppressed,
                                should_focus_pane,
                                new_pane_placement,
                                client_id,
                                blocking_notification,
                            )?;
                            if let Some(hold_for_command) = hold_for_command {
                                let is_first_run = true;
                                active_tab.hold_pane(pid, None, is_first_run, hold_for_command);
                            }
                        } else {
                            log::error!("Tab index not found: {:?}", tab_index);
                            screen.close_pane_that_was_not_created(
                                pid,
                                blocking_notification,
                                PaneNotCreatedReason::TabNotFound,
                            );
                        }
                    },
                    ClientTabIndexOrPaneId::PaneId(pane_id) => {
                        let mut blocking_notification = blocking_notification;
                        let mut found = false;
                        let all_tabs = screen.get_tabs_mut();
                        let should_focus_pane = false;
                        for tab in all_tabs.values_mut() {
                            if tab.has_pane_with_pid(&pane_id) {
                                match new_pane_placement {
                                    NewPanePlacement::Tiled {
                                        direction: Some(direction),
                                        borderless,
                                        border_style: None,
                                    } => {
                                        if direction == Direction::Left
                                            || direction == Direction::Right
                                        {
                                            tab.vertical_split_of_pane_id(
                                                pid,
                                                initial_pane_title,
                                                invoked_with,
                                                pane_id,
                                                blocking_notification.take(),
                                                borderless,
                                            )?;
                                        } else {
                                            tab.horizontal_split_of_pane_id(
                                                pid,
                                                initial_pane_title,
                                                invoked_with,
                                                pane_id,
                                                blocking_notification.take(),
                                                borderless,
                                            )?;
                                        }
                                    },
                                    _ => {
                                        tab.new_pane(
                                            pid,
                                            initial_pane_title,
                                            invoked_with,
                                            start_suppressed,
                                            should_focus_pane,
                                            new_pane_placement,
                                            None,
                                            blocking_notification.take(),
                                        )?;
                                    },
                                }
                                if let Some(hold_for_command) = hold_for_command {
                                    let is_first_run = true;
                                    tab.hold_pane(pid, None, is_first_run, hold_for_command);
                                }
                                found = true;
                                break;
                            }
                        }
                        if !found {
                            log::error!(
                                "Failed to find tab containing pane with id: {:?}",
                                pane_id
                            );
                            screen.close_pane_that_was_not_created(
                                pid,
                                blocking_notification,
                                PaneNotCreatedReason::TargetPaneNotFound,
                            );
                        }
                    },
                };
                // fork addition: a reopened pane answers to its old name before it is reported
                if let PaneId::Terminal(terminal_id) = pid {
                    if let Some(handle) = screen.pending_reopen_handles.remove(&terminal_id) {
                        if let Err(e) = screen.set_pane_handle(pid, &handle) {
                            log::info!("reopen-pane: kept a new handle: {}", e);
                        }
                    }
                }
                screen.finish_pane_creation(
                    pid,
                    &mut completion_tx,
                    &mut pending_events_waiting_for_pane,
                );
                drop(completion_tx);
                if let Some((terminal_id, command, notify)) = attention_command {
                    screen.attention_command_pane_started(terminal_id, Some(command));
                    if notify {
                        screen.arm_pane_watch(zellij_utils::data::PaneId::Terminal(terminal_id));
                    }
                }
                screen.log_and_report_session_state()?;

                screen.render(None)?;
            },
            ScreenInstruction::OpenInPlaceEditor(pid, client_tab_index_or_pane_id) => {
                match client_tab_index_or_pane_id {
                    ClientTabIndexOrPaneId::ClientId(client_id)
                    | ClientTabIndexOrPaneId::ClientIdNoFocus(client_id) => {
                        match screen.get_active_tab_mut(client_id) {
                            Ok(tab) => tab
                                .replace_active_pane_with_editor_pane(pid, client_id)
                                .non_fatal(),
                            Err(err) => {
                                Err::<(), _>(err).non_fatal();
                                screen.close_pane_that_was_not_created(
                                    pid,
                                    None,
                                    PaneNotCreatedReason::TabNotFound,
                                );
                            },
                        }
                        screen.log_and_report_session_state()?;
                    },
                    ClientTabIndexOrPaneId::TabIndex(_tab_index)
                    | ClientTabIndexOrPaneId::TabIndexNoFocus(_tab_index) => {
                        log::error!("Cannot OpenInPlaceEditor with a TabIndex");
                        screen.close_pane_that_was_not_created(
                            pid,
                            None,
                            PaneNotCreatedReason::PaneToReplaceNotFound,
                        );
                    },
                    ClientTabIndexOrPaneId::PaneId(pane_id_to_replace) => {
                        let mut found = false;
                        let all_tabs = screen.get_tabs_mut();
                        for tab in all_tabs.values_mut() {
                            if tab.has_pane_with_pid(&pane_id_to_replace) {
                                tab.replace_pane_with_editor_pane(pid, pane_id_to_replace)
                                    .non_fatal();
                                found = true;
                                break;
                            }
                        }
                        if found {
                            screen.log_and_report_session_state()?;
                        } else {
                            log::error!(
                                "Could not find pane with id {:?} to replace",
                                pane_id_to_replace
                            );
                            screen.close_pane_that_was_not_created(
                                pid,
                                None,
                                PaneNotCreatedReason::PaneToReplaceNotFound,
                            );
                        }
                    },
                }

                screen.finish_pane_creation(pid, &mut None, &mut pending_events_waiting_for_pane);

                screen.render(None)?;
            },
            ScreenInstruction::TogglePaneEmbedOrFloating(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(screen, client_id, |tab: &mut Tab, client_id: ClientId| tab
                    .toggle_pane_embed_or_floating(client_id), ?);
                screen.log_and_report_session_state()?;
                screen.render(None)?;
            },
            ScreenInstruction::ToggleFloatingPanes(client_id, default_shell, completion_tx) => {
                active_tab_and_connected_client_id!(screen, client_id, |tab: &mut Tab, client_id: ClientId| tab
                    .toggle_floating_panes(Some(client_id), default_shell, completion_tx), ?);
                screen.clear_bell_for_focused_pane(client_id);
                screen.sync_scroll_mode_on_focus(client_id)?;
                screen.log_and_report_session_state()?;

                screen.render(None)?;
            },
            ScreenInstruction::ShowFloatingPanes {
                client_id,
                tab_id,
                completion,
            } => {
                screen.show_floating_panes_in_tab(client_id, tab_id, completion)?;
                screen.sync_scroll_mode_on_focus(client_id)?;
                screen.log_and_report_session_state()?;
                screen.render(None)?;
            },
            ScreenInstruction::HideFloatingPanes {
                client_id,
                tab_id,
                completion,
            } => {
                screen.hide_floating_panes_in_tab(client_id, tab_id, completion)?;
                screen.sync_scroll_mode_on_focus(client_id)?;
                screen.log_and_report_session_state()?;
                screen.render(None)?;
            },
            ScreenInstruction::AreFloatingPanesVisible {
                client_id,
                tab_id,
                completion,
            } => {
                screen.are_floating_panes_visible_in_tab(client_id, tab_id, completion)?;
            },
            ScreenInstruction::KeyToPopup(
                key_with_modifier,
                raw_bytes,
                is_kitty_keyboard_protocol,
                client_id,
                completion,
            ) => {
                screen.record_client_input(client_id);
                screen.release_live_view_if_unreachable(client_id);
                if screen.send_key_to_popup(
                    client_id,
                    key_with_modifier.clone(),
                    raw_bytes.clone(),
                    is_kitty_keyboard_protocol,
                ) {
                    drop(completion);
                    screen.render(None)?;
                } else {
                    let _ = screen
                        .bus
                        .senders
                        .send_to_screen(ScreenInstruction::ClearScroll(client_id));
                    let _ = screen
                        .bus
                        .senders
                        .send_to_screen(ScreenInstruction::WriteCharacter(
                            Some(key_with_modifier),
                            raw_bytes,
                            is_kitty_keyboard_protocol,
                            client_id,
                            completion,
                        ));
                }
            },
            ScreenInstruction::WriteCharacter(
                key_with_modifier,
                raw_bytes,
                is_kitty_keyboard_protocol,
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.record_client_input(client_id);
                if let Some(plugin_id) = keybind_intercepts.get(&client_id) {
                    if let Some(key_with_modifier) = key_with_modifier {
                        let _ = screen
                            .bus
                            .senders
                            .send_to_plugin(PluginInstruction::Update(vec![(
                                Some(*plugin_id),
                                Some(client_id),
                                Event::InterceptedKeyPress(key_with_modifier),
                            )]));
                        continue;
                    }
                }
                if screen.write_to_live_view(
                    client_id,
                    &key_with_modifier,
                    &raw_bytes,
                    is_kitty_keyboard_protocol,
                ) {
                    screen.render(None)?;
                    continue;
                }
                let mut state_changed = false;
                let client_input_mode = screen.get_client_input_mode(client_id);
                match client_input_mode {
                    Some(InputMode::RenameTab) => {
                        if !(raw_bytes == BRACKETED_PASTE_BEGIN || raw_bytes == BRACKETED_PASTE_END)
                        {
                            screen.update_active_tab_name(raw_bytes, client_id)?;
                            state_changed = true;
                        }
                    },
                    Some(InputMode::RenameSession) => {
                        if !(raw_bytes == BRACKETED_PASTE_BEGIN || raw_bytes == BRACKETED_PASTE_END)
                        {
                            screen.update_session_name_draft(raw_bytes, client_id)?;
                            state_changed = true;
                        }
                    },
                    Some(InputMode::RenamePane)
                        if screen.rename_pane_targets.contains_key(&client_id) =>
                    {
                        if !(raw_bytes == BRACKETED_PASTE_BEGIN || raw_bytes == BRACKETED_PASTE_END)
                        {
                            screen.update_rename_target_pane_name(raw_bytes, client_id);
                            state_changed = true;
                        }
                    },
                    _ => {
                        active_tab_and_connected_client_id!(
                            screen,
                            client_id,
                            |tab: &mut Tab, client_id: ClientId| {
                                match client_input_mode {
                                    Some(InputMode::EnterSearch) => {
                                        if !(raw_bytes == BRACKETED_PASTE_BEGIN
                                            || raw_bytes == BRACKETED_PASTE_END)
                                        {
                                            if let Err(e) =
                                                tab.update_search_term(raw_bytes, client_id)
                                            {
                                                log::error!("{}", e);
                                            }
                                        }
                                        state_changed = true;
                                    },
                                    Some(InputMode::RenamePane) => {
                                        if !(raw_bytes == BRACKETED_PASTE_BEGIN
                                            || raw_bytes == BRACKETED_PASTE_END)
                                        {
                                            if let Err(e) =
                                                tab.update_active_pane_name(raw_bytes, client_id)
                                            {
                                                log::error!("{}", e);
                                            }
                                            state_changed = true;
                                        }
                                    },
                                    _ => {
                                        let write_result = match tab.is_sync_panes_active() {
                                            true => tab.write_to_terminals_on_current_tab(
                                                &key_with_modifier,
                                                raw_bytes,
                                                is_kitty_keyboard_protocol,
                                                client_id,
                                            ),
                                            false => tab.write_to_active_terminal(
                                                &key_with_modifier,
                                                raw_bytes,
                                                is_kitty_keyboard_protocol,
                                                client_id,
                                            ),
                                        };
                                        if let Ok(true) = write_result {
                                            state_changed = true;
                                        }
                                    },
                                }
                            }
                        );
                    },
                };
                screen.note_attention_input();
                if state_changed {
                    screen.log_and_report_session_state()?;
                }
                screen.render(None)?;
            },
            ScreenInstruction::Resize(client_id, strategy, mut completion_tx) => {
                let mut resize_result = Ok(());
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| {
                        resize_result = tab.resize(client_id, strategy);
                    }
                );
                if let Err(e) = resize_result {
                    let error_message = format!("Failed to resize pane: {}", e);
                    Err::<(), _>(e).non_fatal();
                    if let Some(completion_tx) = completion_tx.as_mut() {
                        completion_tx.set_exit_status(1);
                        completion_tx.set_error_message(error_message);
                    }
                }
                drop(completion_tx);
                if let Some(tab_id) = screen.active_tab_ids.get(&client_id).copied() {
                    screen.release_structured_delivery_for_tab(tab_id);
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::SwitchFocus(client_id, _completion_tx) => {
                let old_pane_id = screen.get_active_pane_id(&client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.focus_next_pane(client_id)
                );
                let new_pane_id = screen.get_active_pane_id(&client_id);
                if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                    screen.report_key_passthrough_state(client_id, old, new);
                }
                screen.sync_scroll_mode_on_focus(client_id)?;
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::FocusNextPane(client_id, mut _completion_tx) => {
                if screen.get_first_client_id().is_none() {
                    log::error!("No connected clients to change focus for");
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message("No connected clients to change focus for".to_string());
                    }
                } else {
                    let old_pane_id = screen.get_active_pane_id(&client_id);
                    active_tab_and_connected_client_id!(
                        screen,
                        client_id,
                        |tab: &mut Tab, client_id: ClientId| tab.focus_next_pane(client_id)
                    );
                    let new_pane_id = screen.get_active_pane_id(&client_id);
                    if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                        screen.report_key_passthrough_state(client_id, old, new);
                    }
                    screen.sync_scroll_mode_on_focus(client_id)?;
                    screen.render(None)?;
                    if old_pane_id != new_pane_id {
                        screen.log_and_report_session_state()?;
                    }
                }
            },
            ScreenInstruction::FocusPreviousPane(client_id, mut _completion_tx) => {
                if screen.get_first_client_id().is_none() {
                    log::error!("No connected clients to change focus for");
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message("No connected clients to change focus for".to_string());
                    }
                } else {
                    let old_pane_id = screen.get_active_pane_id(&client_id);
                    active_tab_and_connected_client_id!(
                        screen,
                        client_id,
                        |tab: &mut Tab, client_id: ClientId| tab.focus_previous_pane(client_id)
                    );
                    let new_pane_id = screen.get_active_pane_id(&client_id);
                    if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                        screen.report_key_passthrough_state(client_id, old, new);
                    }
                    screen.sync_scroll_mode_on_focus(client_id)?;
                    screen.render(None)?;
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::FocusLastPane(client_id, _completion_tx) => {
                let old_pane_id = screen.get_active_pane_id(&client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.focus_last_pane(client_id)
                );
                let new_pane_id = screen.get_active_pane_id(&client_id);
                if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                    screen.report_key_passthrough_state(client_id, old, new);
                }
                screen.sync_scroll_mode_on_focus(client_id)?;
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::MoveFocusLeft(client_id, mut _completion_tx) => {
                if screen.get_first_client_id().is_none() {
                    log::error!("No connected clients to move focus for");
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message("No connected clients to move focus for".to_string());
                    }
                } else {
                    let old_pane_id = screen.get_active_pane_id(&client_id);
                    active_tab_and_connected_client_id!(
                        screen,
                        client_id,
                        |tab: &mut Tab, client_id: ClientId| tab.move_focus_left(client_id),
                        ?
                    );
                    let new_pane_id = screen.get_active_pane_id(&client_id);
                    if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                        if old == new {
                            screen.bubble_focus_to_host(client_id, Direction::Left);
                        } else {
                            screen.report_key_passthrough_state_with_direction(
                                client_id,
                                old,
                                new,
                                Some(Direction::Left),
                            );
                        }
                    }
                    screen.clear_bell_for_focused_pane(client_id);
                    screen.add_active_pane_to_group_if_marking(&client_id);
                    screen.sync_scroll_mode_on_focus(client_id)?;
                    screen.render(None)?;
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::MoveFocusLeftOrPreviousTab(client_id, mut _completion_tx) => {
                if screen.get_first_client_id().is_none() {
                    log::error!("No connected clients to move focus for");
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message("No connected clients to move focus for".to_string());
                    }
                } else {
                    let old_pane_id = screen.get_active_pane_id(&client_id);
                    screen.move_focus_left_or_previous_tab(client_id)?;
                    let new_pane_id = screen.get_active_pane_id(&client_id);
                    if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                        if old != new {
                            screen.report_key_passthrough_state_with_direction(
                                client_id,
                                old,
                                new,
                                Some(Direction::Left),
                            );
                        }
                    }
                    screen.clear_bell_for_focused_pane(client_id);
                    screen.add_active_pane_to_group_if_marking(&client_id);
                    screen.sync_scroll_mode_on_focus(client_id)?;
                    screen.render(None)?;
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::MoveFocusDown(client_id, mut _completion_tx) => {
                if screen.get_first_client_id().is_none() {
                    log::error!("No connected clients to move focus for");
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message("No connected clients to move focus for".to_string());
                    }
                } else {
                    let old_pane_id = screen.get_active_pane_id(&client_id);
                    active_tab_and_connected_client_id!(
                        screen,
                        client_id,
                        |tab: &mut Tab, client_id: ClientId| tab.move_focus_down(client_id),
                        ?
                    );
                    let new_pane_id = screen.get_active_pane_id(&client_id);
                    if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                        if old == new {
                            screen.bubble_focus_to_host(client_id, Direction::Down);
                        } else {
                            screen.report_key_passthrough_state_with_direction(
                                client_id,
                                old,
                                new,
                                Some(Direction::Down),
                            );
                        }
                    }
                    screen.clear_bell_for_focused_pane(client_id);
                    screen.add_active_pane_to_group_if_marking(&client_id);
                    screen.sync_scroll_mode_on_focus(client_id)?;
                    screen.render(None)?;
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::MoveFocusRight(client_id, mut _completion_tx) => {
                if screen.get_first_client_id().is_none() {
                    log::error!("No connected clients to move focus for");
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message("No connected clients to move focus for".to_string());
                    }
                } else {
                    let old_pane_id = screen.get_active_pane_id(&client_id);
                    active_tab_and_connected_client_id!(
                        screen,
                        client_id,
                        |tab: &mut Tab, client_id: ClientId| tab.move_focus_right(client_id),
                        ?
                    );
                    let new_pane_id = screen.get_active_pane_id(&client_id);
                    if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                        if old == new {
                            screen.bubble_focus_to_host(client_id, Direction::Right);
                        } else {
                            screen.report_key_passthrough_state_with_direction(
                                client_id,
                                old,
                                new,
                                Some(Direction::Right),
                            );
                        }
                    }
                    screen.clear_bell_for_focused_pane(client_id);
                    screen.add_active_pane_to_group_if_marking(&client_id);
                    screen.sync_scroll_mode_on_focus(client_id)?;
                    screen.render(None)?;
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::MoveFocusRightOrNextTab(client_id, mut _completion_tx) => {
                if screen.get_first_client_id().is_none() {
                    log::error!("No connected clients to move focus for");
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message("No connected clients to move focus for".to_string());
                    }
                } else {
                    let old_pane_id = screen.get_active_pane_id(&client_id);
                    screen.move_focus_right_or_next_tab(client_id)?;
                    let new_pane_id = screen.get_active_pane_id(&client_id);
                    if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                        if old != new {
                            screen.report_key_passthrough_state_with_direction(
                                client_id,
                                old,
                                new,
                                Some(Direction::Right),
                            );
                        }
                    }
                    screen.clear_bell_for_focused_pane(client_id);
                    screen.add_active_pane_to_group_if_marking(&client_id);
                    screen.sync_scroll_mode_on_focus(client_id)?;
                    screen.render(None)?;
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::MoveFocusUp(client_id, mut _completion_tx) => {
                if screen.get_first_client_id().is_none() {
                    log::error!("No connected clients to move focus for");
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message("No connected clients to move focus for".to_string());
                    }
                } else {
                    let old_pane_id = screen.get_active_pane_id(&client_id);
                    active_tab_and_connected_client_id!(
                        screen,
                        client_id,
                        |tab: &mut Tab, client_id: ClientId| tab.move_focus_up(client_id),
                        ?
                    );
                    let new_pane_id = screen.get_active_pane_id(&client_id);
                    if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                        if old == new {
                            screen.bubble_focus_to_host(client_id, Direction::Up);
                        } else {
                            screen.report_key_passthrough_state_with_direction(
                                client_id,
                                old,
                                new,
                                Some(Direction::Up),
                            );
                        }
                    }
                    screen.clear_bell_for_focused_pane(client_id);
                    screen.add_active_pane_to_group_if_marking(&client_id);
                    screen.sync_scroll_mode_on_focus(client_id)?;
                    screen.render(None)?;
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::ClearScreen(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.clear_active_terminal_screen(
                        client_id,
                    ),
                    ?
                );
                screen.render(None)?;
            },
            ScreenInstruction::DumpScreen(
                file,
                client_id,
                full,
                pane_id,
                mut completion_tx,
                cli_client_id,
                ansi,
            ) => {
                // a target no live pane answers to is a miss - the same one `close-pane` reports -
                // rather than an empty dump, which reads as "this pane's screen is blank" and
                // exits 0. Asked once here so that the file form and the stdout form agree
                if let Some(pane_id) = pane_id {
                    if !screen
                        .tabs
                        .values()
                        .any(|tab| tab.has_pane_with_pid(&pane_id))
                    {
                        if let Some(c) = completion_tx.as_mut() {
                            c.set_error_message(format!(
                                "No pane answers to '{}'",
                                screen.pane_summary(pane_id)
                            ));
                        }
                        continue;
                    }
                }
                match file {
                    Some(file_path) => {
                        // Write dump to file (existing behavior)
                        match pane_id {
                            Some(pane_id) => {
                                for tab in screen.get_tabs_mut().values_mut() {
                                    if tab.has_pane_with_pid(&pane_id) {
                                        if ansi {
                                            tab.dump_with_ansi_terminal_screen(
                                                Some(file_path.clone()),
                                                pane_id,
                                                full,
                                            )?;
                                        } else {
                                            tab.dump_terminal_screen(
                                                Some(file_path.clone()),
                                                pane_id,
                                                full,
                                            )?;
                                        }
                                        break;
                                    }
                                }
                            },
                            None => {
                                if ansi {
                                    active_tab_and_connected_client_id!(
                                        screen,
                                        client_id,
                                        |tab: &mut Tab, client_id: ClientId| tab.dump_with_ansi_active_terminal_screen(
                                            Some(file_path.to_string()),
                                            client_id,
                                            full
                                        ),
                                        ?
                                    );
                                } else {
                                    active_tab_and_connected_client_id!(
                                        screen,
                                        client_id,
                                        |tab: &mut Tab, client_id: ClientId| tab.dump_active_terminal_screen(
                                            Some(file_path.to_string()),
                                            client_id,
                                            full
                                        ),
                                        ?
                                    );
                                }
                            },
                        }
                        screen.render(None)?;
                        drop(completion_tx);
                    },
                    None => {
                        // Dump to STDOUT via Log
                        let dump = match pane_id {
                            Some(pane_id) => {
                                let mut result = String::new();
                                for tab in screen.get_tabs_mut().values_mut() {
                                    if tab.has_pane_with_pid(&pane_id) {
                                        if ansi {
                                            if let Some(dump) = tab
                                                .get_dump_with_ansi_terminal_screen(pane_id, full)
                                            {
                                                result = dump;
                                            }
                                        } else {
                                            if let Some(dump) =
                                                tab.get_dump_terminal_screen(pane_id, full)
                                            {
                                                result = dump;
                                            }
                                        }
                                        break;
                                    }
                                }
                                result
                            },
                            None => {
                                let mut result = String::new();
                                if ansi {
                                    active_tab_and_connected_client_id!(
                                        screen,
                                        client_id,
                                        |tab: &mut Tab, client_id: ClientId| {
                                            result = tab.get_dump_with_ansi_active_terminal_screen(client_id, full);
                                            Ok::<(), anyhow::Error>(())
                                        },
                                        ?
                                    );
                                } else {
                                    active_tab_and_connected_client_id!(
                                        screen,
                                        client_id,
                                        |tab: &mut Tab, client_id: ClientId| {
                                            result = tab.get_dump_active_terminal_screen(client_id, full);
                                            Ok::<(), anyhow::Error>(())
                                        },
                                        ?
                                    );
                                }
                                result
                            },
                        };
                        screen.bus.senders.send_to_server(ServerInstruction::Log(
                            vec![dump],
                            cli_client_id.unwrap_or(client_id),
                            completion_tx,
                        ))?;
                    },
                }
            },
            ScreenInstruction::DumpLayout(default_shell, client_id, completion_tx) => {
                let err_context = || format!("Failed to dump layout");
                let session_layout_metadata = screen.get_layout_metadata(default_shell, None);
                screen
                    .bus
                    .senders
                    .send_to_plugin(PluginInstruction::DumpLayout(
                        session_layout_metadata,
                        client_id,
                        completion_tx,
                    ))
                    .with_context(err_context)?;
            },
            ScreenInstruction::ListClientsMetadata(
                default_shell,
                client_id,
                output_json,
                completion_tx,
            ) => {
                let err_context = || format!("Failed to dump layout");
                let session_layout_metadata = screen.get_layout_metadata(default_shell, None);
                screen
                    .bus
                    .senders
                    .send_to_plugin(PluginInstruction::ListClientsMetadata(
                        session_layout_metadata,
                        client_id,
                        output_json,
                        completion_tx,
                    ))
                    .with_context(err_context)?;
            },
            ScreenInstruction::ListPanes {
                show_all,
                response_channel,
            } => {
                let err_context = || "Failed to list panes";
                let pane_entries = screen
                    .collect_pane_list(show_all)
                    .with_context(err_context)?;
                let _ = response_channel.send(pane_entries);
            },
            ScreenInstruction::ResolvePaneTarget {
                target,
                response_channel,
            } => {
                let _ = response_channel.send(screen.resolve_pane_target(&target));
            },
            ScreenInstruction::ListClosedPanes { response_channel } => {
                let _ = response_channel.send(screen.closed_panes.list());
            },
            ScreenInstruction::SendAgentMessage {
                terminal_id,
                text,
                from,
                from_name,
                from_tab,
                from_person,
                reply_to,
                expire_s,
                receipt,
                response_channel,
            } => {
                // answered here, or once a post to an OpenCode agent's server comes back
                screen.send_agent_message_replying(
                    terminal_id,
                    text,
                    from,
                    from_name,
                    from_tab,
                    from_person,
                    reply_to,
                    expire_s,
                    receipt,
                    Some(response_channel),
                );
            },
            ScreenInstruction::AgentMessageStatus {
                id,
                response_channel,
            } => {
                let records = match id {
                    Some(id) => screen
                        .agent_mail
                        .get(&id)
                        .map(|stored| vec![stored.record.clone()]),
                    None => Some(screen.agent_mail.records()),
                };
                let _ = response_channel.send(records);
            },
            ScreenInstruction::AgentMessageShow {
                id,
                response_channel,
            } => {
                let _ = response_channel.send(screen.agent_mail.get(&id).cloned());
            },
            ScreenInstruction::AgentMessageCancel {
                id,
                response_channel,
            } => {
                let now_ms = crate::program_status::now_ms();
                let _ = response_channel.send(screen.agent_mail.cancel(&id, now_ms));
            },
            ScreenInstruction::DrainAgentMessages => {
                screen.drain_agent_messages();
            },
            ScreenInstruction::OpenCodeMessagePosted { id, outcome } => {
                screen.opencode_message_posted(id, outcome);
            },
            ScreenInstruction::ExpectReopenedPane {
                terminal_id,
                handle,
            } => {
                screen.pending_reopen_handles.insert(terminal_id, handle);
            },
            ScreenInstruction::ReopenPane {
                handle,
                default_shell,
                client_id,
                mut completion_tx,
            } => {
                let Some(closed) = screen.closed_panes.take(handle.as_deref()) else {
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_error_message(match &handle {
                            Some(handle) => format!(
                                "No closed pane had the handle '{}'. `zellij action reopen-pane --list` shows the ones this session remembers.",
                                handle
                            ),
                            None => "No closed pane to reopen.".to_owned(),
                        });
                    }
                    continue;
                };
                // a keypress focuses what it brings back; a call from outside moves nobody
                let attached_client = Some(client_id)
                    .filter(|client_id| screen.active_tab_ids.contains_key(client_id));
                if let Some(tab) = screen.tabs.get(&closed.tab_id) {
                    let looking_at_tab = attached_client
                        .filter(|client_id| screen.active_tab_ids.get(client_id) == Some(&tab.id));
                    let placement = match Screen::reopen_anchor(tab, looking_at_tab) {
                        Some(anchor) => NewPanePlacement::Stacked {
                            pane_id_to_stack_under: Some(anchor.into()),
                            borderless: None,
                            border_style: None,
                        },
                        None => NewPanePlacement::Tiled {
                            direction: None,
                            borderless: None,
                            border_style: None,
                        },
                    };
                    let route = if looking_at_tab.is_some() {
                        ClientTabIndexOrPaneId::TabIndex(tab.id)
                    } else {
                        ClientTabIndexOrPaneId::TabIndexNoFocus(tab.id)
                    };
                    screen
                        .bus
                        .senders
                        .send_to_pty(PtyInstruction::SpawnReopenedTerminal {
                            default_shell,
                            cwd: closed.cwd,
                            placement,
                            client_or_tab_index: route,
                            completion_tx,
                            prefill: closed.prefill,
                            handle: closed.handle,
                        })
                        .context("failed to reopen a pane")?;
                } else {
                    // the tab went with the pane, so it comes back as a tab of its own, under its
                    // old name and built from the session's new-tab template like any other
                    let tab_index = screen.get_new_tab_id();
                    pending_tab_ids.insert(tab_index);
                    let swap_layouts = (
                        screen.default_layout.swap_tiled_layouts.clone(),
                        screen.default_layout.swap_floating_layouts.clone(),
                    );
                    screen.new_tab(
                        tab_index,
                        swap_layouts,
                        Some(closed.tab_name.clone()),
                        attached_client,
                    )?;
                    screen
                        .reopen_in_new_tab
                        .insert(tab_index, (closed.handle, closed.prefill));
                    screen
                        .bus
                        .senders
                        .send_to_plugin(PluginInstruction::NewTab(
                            closed.cwd,
                            default_shell,
                            None,
                            vec![],
                            tab_index,
                            None,
                            false,
                            attached_client.is_some(),
                            (client_id, false),
                            completion_tx,
                        ))?;
                }
            },
            ScreenInstruction::ListTabs {
                client_id,
                response_channel,
            } => {
                let err_context = || "Failed to list tabs";
                let tab_infos = screen
                    .collect_tab_list(client_id)
                    .with_context(err_context)?;
                let _ = response_channel.send(tab_infos);
            },
            ScreenInstruction::GetCurrentTabInfo {
                client_id,
                response_channel,
            } => {
                let err_context = || "Failed to get current tab info";
                let tab_info = screen
                    .get_current_tab_info(client_id)
                    .with_context(err_context)?;
                let _ = response_channel.send(tab_info);
            },
            ScreenInstruction::DumpLayoutToPlugin {
                plugin_id,
                tab_index,
                response_channel,
            } => {
                let err_context = || format!("Failed to dump layout");
                let session_layout_metadata =
                    screen.get_layout_metadata(Some(screen.default_shell.clone()), tab_index);
                screen
                    .bus
                    .senders
                    .send_to_pty(PtyInstruction::DumpLayoutToPlugin {
                        session_layout_metadata,
                        plugin_id,
                        response_channel,
                    })
                    .with_context(err_context)
                    .non_fatal();
            },
            ScreenInstruction::GetFocusedPaneInfo {
                client_id,
                response_channel,
            } => {
                let response = match screen.active_tab_ids.get(&client_id) {
                    Some(&focused_tab_index) => match screen.get_active_pane_id(&client_id) {
                        Some(focused_pane_id) => GetFocusedPaneInfoResponse::Ok {
                            tab_index: focused_tab_index,
                            pane_id: focused_pane_id.into(),
                        },
                        None => GetFocusedPaneInfoResponse::Err(format!(
                            "No active pane found for client {:?}",
                            client_id
                        )),
                    },
                    None => GetFocusedPaneInfoResponse::Err(format!(
                        "Client {:?} not found in active_tab_indices",
                        client_id
                    )),
                };
                let _ = response_channel.send(response);
            },
            ScreenInstruction::GetPaneInfo {
                pane_id,
                response_channel,
            } => {
                let pane_info = screen.get_pane_info(pane_id);
                let _ = response_channel.send(pane_info);
            },
            ScreenInstruction::GetTabInfo {
                tab_id,
                response_channel,
            } => {
                let tab_info = screen.get_tab_info(tab_id);
                let _ = response_channel.send(tab_info);
            },
            ScreenInstruction::ListClientsToPlugin(plugin_id, client_id) => {
                let err_context = || format!("Failed to dump layout");
                let session_layout_metadata =
                    screen.get_layout_metadata(Some(screen.default_shell.clone()), None);
                screen
                    .bus
                    .senders
                    .send_to_pty(PtyInstruction::ListClientsToPlugin(
                        session_layout_metadata,
                        plugin_id,
                        client_id,
                    ))
                    .with_context(err_context)
                    .non_fatal();
            },
            ScreenInstruction::EditScrollback(client_id, ansi, completion_tx) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| {
                        if ansi {
                            tab.edit_scrollback_raw(client_id, completion_tx)
                        } else {
                            tab.edit_scrollback(client_id, completion_tx)
                        }
                    },
                    ?
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::GetPaneScrollback {
                pane_id,
                client_id,
                get_full_scrollback,
                response_channel,
            } => {
                let mut pane_contents: Option<PaneContents> = None;
                for tab in screen.get_tabs_mut().values() {
                    if let Some(pane) = tab.get_pane_with_id(pane_id) {
                        pane_contents =
                            Some(pane.pane_contents(Some(client_id), get_full_scrollback, None));
                        break;
                    }
                }
                // Send response back through channel
                let response = match pane_contents {
                    Some(contents) => PaneScrollbackResponse::Ok(contents),
                    None => {
                        log::warn!(
                            "Plugin requested scrollback for pane {:?} but pane was not found",
                            pane_id
                        );
                        PaneScrollbackResponse::Err(format!("Pane {:?} not found", pane_id))
                    },
                };
                if let Err(_) = response_channel.send(response) {
                    // the plugin likely timed out and dropped the receiver
                    log::debug!(
                        "Plugin timed out before pane scrollback response was sent for pane {:?}",
                        pane_id
                    );
                }
            },
            ScreenInstruction::ScrollUp(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let was_scrolled = screen.active_pane_is_scrolled(client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.scroll_active_terminal_up(client_id)
                );
                screen.sync_scroll_mode_if_scroll_changed(client_id, was_scrolled)?;
                screen.render(None)?;
            },
            ScreenInstruction::ScrollToPreviousPrompt(client_id, _completion_tx) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .scroll_active_terminal_to_previous_prompt(client_id)
                );
                screen.render(None)?;
            },
            ScreenInstruction::ScrollToNextPrompt(client_id, _completion_tx) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .scroll_active_terminal_to_next_prompt(client_id)
                );
                screen.render(None)?;
            },
            ScreenInstruction::SelectCommandAtScrollPosition(client_id, _completion_tx) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .select_command_at_scroll_position(client_id)
                );
                screen.render(None)?;
            },
            ScreenInstruction::CopyLastCommandOutput(client_id, _completion_tx) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.copy_last_command_output(client_id),
                    ?
                );
                screen.render(None)?;
            },
            ScreenInstruction::ClearCommandOutputFlash(pane_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.clear_command_output_flash(pane_id);
                        break;
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::MovePane(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.move_active_pane(client_id)
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::MovePaneBackwards(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.move_active_pane_backwards(client_id)
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::MovePaneDown(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.move_active_pane_down(client_id)
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::MovePaneUp(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.move_active_pane_up(client_id)
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::MovePaneRight(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.move_active_pane_right(client_id)
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::MovePaneLeft(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.move_active_pane_left(client_id)
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ScrollUpAt(
                point,
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let was_scrolled = screen.active_pane_is_scrolled(client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .handle_scrollwheel_up(&point, 3, client_id), ?
                );
                screen.sync_scroll_mode_if_scroll_changed(client_id, was_scrolled)?;
                screen.render(None)?;
            },
            ScreenInstruction::ScrollDown(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let was_scrolled = screen.active_pane_is_scrolled(client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.scroll_active_terminal_down(client_id), ?
                );
                screen.sync_scroll_mode_if_scroll_changed(client_id, was_scrolled)?;
                screen.render(None)?;
            },
            ScreenInstruction::ScrollDownAt(
                point,
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let was_scrolled = screen.active_pane_is_scrolled(client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .handle_scrollwheel_down(&point, 3, client_id), ?
                );
                screen.sync_scroll_mode_if_scroll_changed(client_id, was_scrolled)?;
                screen.render(None)?;
            },
            ScreenInstruction::ScrollToBottom(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let was_scrolled = screen.active_pane_is_scrolled(client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .scroll_active_terminal_to_bottom(client_id), ?
                );
                screen.sync_scroll_mode_if_scroll_changed(client_id, was_scrolled)?;
                screen.render(None)?;
            },
            ScreenInstruction::ScrollToTop(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let was_scrolled = screen.active_pane_is_scrolled(client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .scroll_active_terminal_to_top(client_id), ?
                );
                screen.sync_scroll_mode_if_scroll_changed(client_id, was_scrolled)?;
                screen.render(None)?;
            },
            ScreenInstruction::PageScrollUp(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let was_scrolled = screen.active_pane_is_scrolled(client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .scroll_active_terminal_up_page(client_id)
                );
                screen.sync_scroll_mode_if_scroll_changed(client_id, was_scrolled)?;
                screen.render(None)?;
            },
            ScreenInstruction::PageScrollDown(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let was_scrolled = screen.active_pane_is_scrolled(client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .scroll_active_terminal_down_page(client_id), ?
                );
                screen.sync_scroll_mode_if_scroll_changed(client_id, was_scrolled)?;
                screen.render(None)?;
            },
            ScreenInstruction::HalfPageScrollUp(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let was_scrolled = screen.active_pane_is_scrolled(client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .scroll_active_terminal_up_half_page(client_id)
                );
                screen.sync_scroll_mode_if_scroll_changed(client_id, was_scrolled)?;
                screen.render(None)?;
            },
            ScreenInstruction::HalfPageScrollDown(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let was_scrolled = screen.active_pane_is_scrolled(client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .scroll_active_terminal_down_half_page(client_id), ?
                );
                screen.sync_scroll_mode_if_scroll_changed(client_id, was_scrolled)?;
                screen.render(None)?;
            },
            ScreenInstruction::ClearScroll(client_id) => {
                let was_scrolled = screen.active_pane_is_scrolled(client_id);
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .clear_active_terminal_scroll(client_id), ?
                );
                screen.sync_scroll_mode_if_scroll_changed(client_id, was_scrolled)?;
                screen.render(None)?;
            },
            ScreenInstruction::CloseFocusedPane(client_id, mut completion_tx) => {
                let old_pane_id = screen.get_active_pane_id(&client_id);
                let closing = old_pane_id
                    .map(|pane_id| screen.closing_pane_snapshots(&[pane_id], false))
                    .unwrap_or_default();
                if let Some(old_pane_id) = old_pane_id {
                    // the report is written before the close because the close consumes the
                    // channel. A close that refuses sets an error message, and an error outranks a
                    // report, so saying it early cannot make a failure look like a success
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_stdout_message(format!("closed: {}", old_pane_id));
                    }
                    active_tab_and_connected_client_id!(
                        screen,
                        client_id,
                        |tab: &mut Tab, client_id: ClientId| tab.close_focused_pane(client_id, completion_tx), ?
                    );
                } else if let Some(c) = completion_tx.as_mut() {
                    // nothing holds the focus, so there is nothing this command names. Saying so is
                    // the whole job here: falling through would let the fallback close some other
                    // client's pane, and saying nothing at all exits 0 on a session that still has
                    // every pane it started with
                    c.set_error_message(NO_FOCUSED_PANE_TO_CLOSE.to_owned());
                }
                screen.remember_closed_panes(closing);
                let new_pane_id = screen.get_active_pane_id(&client_id);
                if let (Some(old), Some(new)) = (old_pane_id, new_pane_id) {
                    screen.report_key_passthrough_state(client_id, old, new);
                }
                screen.close_popups_with_missing_anchor();
                screen.sync_scroll_mode_on_focus(client_id)?;
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::SetSelectable(pid, selectable) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found_plugin = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pid) {
                        tab.set_pane_selectable(pid, selectable);
                        found_plugin = true;
                        break;
                    }
                }
                if found_plugin {
                    screen.pending_selectable_panes.remove(&pid);
                } else {
                    screen.pending_selectable_panes.insert(pid, selectable);
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ShowPluginCursor(pid, client_id, cursor_position) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found_plugin = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_plugin(pid) {
                        tab.show_plugin_cursor(pid, client_id, cursor_position);
                        found_plugin = true;
                        break;
                    }
                }
                if !found_plugin {
                    pending_events_waiting_for_tab.push(ScreenInstruction::ShowPluginCursor(
                        pid,
                        client_id,
                        cursor_position,
                    ));
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::SetMouseSelectionSupport(pid, selection_support) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found_plugin = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pid) {
                        tab.set_mouse_selection_support(pid, selection_support);
                        found_plugin = true;
                        break;
                    }
                }
                if !found_plugin {
                    pending_events_waiting_for_tab.push(
                        ScreenInstruction::SetMouseSelectionSupport(pid, selection_support),
                    );
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::SetPaneCollapsed(pid, collapsed) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found_pane = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pid) {
                        tab.set_pane_collapsed(pid, collapsed);
                        found_pane = true;
                        break;
                    }
                }
                if !found_pane {
                    // a plugin can ask for this before its pane has been placed in a tab. Unlike
                    // the other deferred instructions this one is sent whenever the plugin's
                    // content comes and goes, so only the last word on a given pane is worth
                    // keeping and the queue stays one entry deep per pane
                    pending_events_waiting_for_tab.retain(|event| {
                        !matches!(event, ScreenInstruction::SetPaneCollapsed(pending_pid, _) if *pending_pid == pid)
                    });
                    pending_events_waiting_for_tab
                        .push(ScreenInstruction::SetPaneCollapsed(pid, collapsed));
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ClosePane(
                id,
                client_id,
                mut _completion_tx, // the action ends here, dropping this will release anything
                // waiting for it
                exit_status,
            ) => {
                if let PaneId::Plugin(plugin_id) = id {
                    if screen.close_popup_with_plugin_id(plugin_id) {
                        screen.render(None)?;
                        continue;
                    }
                }
                let mut closed_pane_was_never_created = false;
                // fork addition: no client and nobody waiting is the pane's own process exiting
                let process_exited = client_id.is_none() && _completion_tx.is_none();
                let closing = screen.closing_pane_snapshots(&[id], process_exited);
                match client_id {
                    Some(client_id) => {
                        active_tab!(screen, client_id, |tab: &mut Tab| tab.close_pane(
                            id,
                            false,
                            exit_status
                        ));
                        if let Some(ref mut c) = _completion_tx {
                            c.set_stdout_message(format!("closed: {}", id));
                        }
                    },
                    None => {
                        let mut found = false;
                        for tab in screen.tabs.values_mut() {
                            if tab.get_all_pane_ids().contains(&id) {
                                tab.close_pane(id, false, exit_status);
                                found = true;
                                break;
                            }
                        }
                        if found {
                            if let Some(ref mut c) = _completion_tx {
                                // the id and not the handle: the pane is gone, and its handle is
                                // back in circulation for the next pane to be given
                                c.set_stdout_message(format!("closed: {}", id));
                            }
                        }
                        if !found {
                            if screen.pane_ids_never_created.remove(&id) {
                                pending_events_waiting_for_pane.remove(&id);
                                closed_pane_was_never_created = true;
                            } else if let Some(ref mut c) = _completion_tx {
                                // fork: an explicit request (the CLI or a plugin waiting on this)
                                // names a pane that does not exist - say so rather than
                                // queueing the close for a pane that may never appear
                                log::error!("Pane with id {:?} not found", id);
                                c.set_exit_status(1);
                                c.set_error_message(format!("Pane with id {:?} not found", id));
                            } else {
                                pending_events_waiting_for_pane.entry(id).or_default().push(
                                    ScreenInstruction::ClosePane(id, None, None, exit_status),
                                );
                            }
                        }
                    },
                }

                screen.remember_closed_panes(closing);
                screen.clear_nested_guest(id);
                screen.close_popups_with_missing_anchor();

                // Clean up PTY-side resources (async reader task, child PID mapping,
                // terminal_id_to_raw_fd entry). This is needed because the natural
                // child exit path (quit_cb) only sends ScreenInstruction::ClosePane
                // and never sends PtyInstruction::ClosePane. The handler in Pty is
                // idempotent, so this is safe even if ClosePane was already sent.
                let pty_cleanup = if closed_pane_was_never_created {
                    PtyInstruction::ClosePaneThatWasNotCreated(id, None)
                } else {
                    PtyInstruction::ClosePane(id, None)
                };
                let _ = screen.bus.senders.send_to_pty(pty_cleanup);

                let connected_client_ids: Vec<ClientId> =
                    screen.active_tab_ids.keys().copied().collect();
                for connected_client_id in connected_client_ids {
                    screen.sync_scroll_mode_on_focus(connected_client_id)?;
                }
                screen.log_and_report_session_state().non_fatal();
                screen.retain_only_existing_panes_in_pane_groups();
            },
            ScreenInstruction::HoldPane(id, exit_status, run_command) => {
                let is_first_run = false;
                let mut found = false;
                for tab in screen.tabs.values_mut() {
                    if tab.get_all_pane_ids().contains(&id) {
                        tab.hold_pane(id, exit_status, is_first_run, run_command.clone());
                        found = true;
                        break;
                    }
                }
                if found {
                    screen.attention_pane_exited(id, exit_status);
                }
                if !found && screen.pane_ids_never_created.remove(&id) {
                    pending_events_waiting_for_pane.remove(&id);
                } else if !found {
                    pending_events_waiting_for_pane
                        .entry(id)
                        .or_default()
                        .push(ScreenInstruction::HoldPane(id, exit_status, run_command));
                }
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::UpdatePaneName(
                c,
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                if screen.update_rename_target_pane_name(c.clone(), client_id) {
                    screen.render(None)?;
                    screen.log_and_report_session_state()?;
                    continue;
                }
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.update_active_pane_name(c, client_id), ?
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::UndoRenamePane(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let renamed_pane_id = screen
                    .rename_pane_targets
                    .get(&client_id)
                    .copied()
                    .or_else(|| screen.get_active_pane_id(&client_id));
                let title_before = renamed_pane_id.and_then(|p| screen.pane_title(p));
                if !screen.undo_rename_of_target_pane(client_id) {
                    active_tab_and_connected_client_id!(
                        screen,
                        client_id,
                        |tab: &mut Tab, client_id: ClientId| tab
                            .undo_active_rename_pane(client_id),
                        ?
                    );
                }
                screen.render(None)?;
                if renamed_pane_id.and_then(|p| screen.pane_title(p)) != title_before {
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::ToggleActiveTerminalFullscreen(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .toggle_active_pane_fullscreen(client_id)
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ToggleActiveTerminalNoUiFullscreen(client_id, _completion_tx) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .toggle_active_pane_no_ui_fullscreen(client_id)
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::TogglePaneFrames(
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.cycle_pane_frame_style();
                for tab in screen.tabs.values_mut() {
                    tab.set_pane_frames(screen.pane_frame_style);
                    tab.update_input_modes()?;
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ToggleStackListOrientation(client_id, _completion_tx) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| {
                        tab.toggle_stack_list_orientation(client_id);
                    }
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ToggleStackListOrientationWithPaneId(
                pane_id,
                mut _completion_tx,
            ) => {
                let toggled = screen
                    .tabs
                    .values_mut()
                    .any(|tab| tab.toggle_stack_list_orientation_of_pane(pane_id));
                if toggled {
                    screen.render(None)?;
                    screen.log_and_report_session_state()?;
                } else if let Some(ref mut c) = _completion_tx {
                    c.set_exit_status(1);
                    c.set_error_message(format!("Pane {:?} is not in a stack", pane_id));
                }
            },
            ScreenInstruction::SetPaneFrameStyle(pane_frame_style, _completion_tx) => {
                screen.pane_frame_style = pane_frame_style;
                screen.remember_pane_frame_style();
                for tab in screen.tabs.values_mut() {
                    tab.set_pane_frames(screen.pane_frame_style);
                    tab.update_input_modes()?;
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::SwitchTabNext(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.switch_tab_next(None, true, client_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::SwitchTabPrev(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.switch_tab_prev(None, true, client_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::CloseTabOrConfirm(client_id, completion_tx) => {
                screen.close_tab_or_confirm(client_id, completion_tx)?;
            },
            ScreenInstruction::CloseTab(client_id, mut completion_tx) => {
                let closed = screen.tab_summary_for_client(client_id);
                screen.close_tab(client_id)?;
                let connected_client_ids: Vec<ClientId> =
                    screen.active_tab_ids.keys().copied().collect();
                for connected_client_id in connected_client_ids {
                    screen.sync_scroll_mode_on_focus(connected_client_id)?;
                }
                screen.render(None)?;
                if let (Some(closed), Some(c)) = (closed, completion_tx.as_mut()) {
                    c.set_stdout_message(format!("closed: {}", closed));
                }
            },
            ScreenInstruction::NewTab(
                cwd,
                default_shell,
                layout,
                floating_panes_layout,
                tab_name,
                (swap_tiled_layouts, swap_floating_layouts),
                initial_panes,
                block_on_first_terminal,
                should_change_focus_to_new_tab,
                (client_id, is_web_client),
                completion_tx,
            ) => {
                let tab_index = screen.get_new_tab_id();
                pending_tab_ids.insert(tab_index);
                restore_reservation.extend(
                    layout
                        .iter()
                        .flat_map(|layout| layout.pane_handles())
                        .chain(
                            floating_panes_layout
                                .iter()
                                .filter_map(|pane| pane.pane_handle.clone()),
                        ),
                );
                let client_id_for_new_tab = if should_change_focus_to_new_tab {
                    Some(client_id)
                } else {
                    None
                };
                // `is_web_client` may be a placeholder when the NewTab action was
                // initiated over the web control channel (which cannot carry the
                // flag); resolve it from the actual connected-client status.
                let is_web_client = is_web_client || screen.client_is_web(client_id);
                let resolved_swap_layouts = (
                    swap_tiled_layouts
                        .unwrap_or_else(|| screen.default_layout.swap_tiled_layouts.clone()),
                    swap_floating_layouts
                        .unwrap_or_else(|| screen.default_layout.swap_floating_layouts.clone()),
                );
                screen.new_tab(
                    tab_index,
                    resolved_swap_layouts,
                    tab_name.clone(),
                    client_id_for_new_tab,
                )?;
                screen
                    .bus
                    .senders
                    .send_to_plugin(PluginInstruction::NewTab(
                        cwd,
                        default_shell,
                        layout,
                        floating_panes_layout,
                        tab_index,
                        initial_panes,
                        block_on_first_terminal,
                        should_change_focus_to_new_tab,
                        (client_id, is_web_client),
                        completion_tx,
                    ))?;
            },
            ScreenInstruction::ApplyLayout(
                layout,
                floating_panes_layout,
                new_pane_pids,
                new_floating_pane_pids,
                new_plugin_ids,
                tab_id,
                should_change_focus_to_new_tab,
                (client_id, is_web_client),
                mut completion_tx,
                blocking_terminal,
            ) => {
                log::info!(
                    "ScreenInstruction::ApplyLayout: applying layout for tab {}",
                    tab_id
                );
                // fork addition: the tab a reopen built, whose first terminal is the reopened pane
                let reopened = screen
                    .reopen_in_new_tab
                    .remove(&tab_id)
                    .and_then(|reopened| {
                        new_pane_pids
                            .iter()
                            .next()
                            .map(|(terminal_id, ..)| (*terminal_id, reopened))
                    });
                // fork addition: a tab opened on a plugin was told which pane that is by the
                // plugin thread, which put it there - the plugins below include the template's
                // bars, in no particular order
                let pane_already_named = completion_tx
                    .as_ref()
                    .map_or(false, |c| c.has_affected_pane_id());
                if screen.tabs.contains_key(&tab_id) {
                    completion_tx
                        .as_mut()
                        .map(|c| c.set_affected_tab_id(tab_id));
                } else {
                    mark_action_as_failed(&mut completion_tx, "Tab not found");
                }
                screen.apply_layout(
                    layout,
                    floating_panes_layout,
                    new_pane_pids.clone(),
                    new_floating_pane_pids,
                    new_plugin_ids.clone(),
                    tab_id,
                    should_change_focus_to_new_tab,
                    (client_id, is_web_client),
                    blocking_terminal,
                )?;
                screen.apply_hidden_bars_to_tab(tab_id);
                if let Some((terminal_id, (handle, prefill))) = reopened {
                    if let Err(e) = screen.set_pane_handle(PaneId::Terminal(terminal_id), &handle) {
                        log::info!("reopen-pane: kept a new handle: {}", e);
                    }
                    if let Some(prefill) = prefill {
                        screen.pending_prefills.insert(terminal_id, prefill);
                    }
                }
                let tab_of_layout = screen.tabs.get(&tab_id);
                let pane_exists_in_tab = |pane_id: &PaneId| {
                    tab_of_layout
                        .map(|tab| tab.has_pane_with_pid(pane_id))
                        .unwrap_or(false)
                };
                let affected_pane_id = new_pane_pids
                    .iter()
                    .map(|(terminal_id, _)| PaneId::Terminal(*terminal_id))
                    .find(|pane_id| pane_exists_in_tab(pane_id))
                    .or_else(|| {
                        new_plugin_ids
                            .values()
                            .flatten()
                            .map(|plugin_id| PaneId::Plugin(*plugin_id))
                            .find(|pane_id| pane_exists_in_tab(pane_id))
                    });
                let plugin_ids_with_panes: Vec<u32> = new_plugin_ids
                    .values()
                    .flatten()
                    .copied()
                    .filter(|plugin_id| pane_exists_in_tab(&PaneId::Plugin(*plugin_id)))
                    .collect();
                if let (false, Some(affected_pane_id), Some(completion_tx)) =
                    (pane_already_named, affected_pane_id, completion_tx.as_mut())
                {
                    completion_tx.set_affected_pane_id(affected_pane_id);
                }
                pending_tab_ids.remove(&tab_id);
                if pending_tab_ids.is_empty() {
                    // every tab is built, so the names none of them claimed go back into
                    // circulation
                    restore_reservation = crate::pane_handles::Reservation::default();
                    for (tab_index, client_id) in pending_tab_switches.drain() {
                        screen.go_to_tab(tab_index as usize + 1, client_id)?;
                    }
                    if should_change_focus_to_new_tab {
                        // Convert ID → position for go_to_tab (which expects 1-based position)
                        if let Some(tab_position) = screen.get_tab_position_by_id(tab_id) {
                            screen.go_to_tab(tab_position + 1, client_id)?;
                        }
                    }
                } else if should_change_focus_to_new_tab {
                    let client_id_to_switch = if screen.active_tab_ids.contains_key(&client_id) {
                        Some(client_id)
                    } else {
                        screen.active_tab_ids.keys().next().copied()
                    };
                    if let Some(client_id_to_switch) = client_id_to_switch {
                        // Convert ID → position for pending_tab_switches (which stores positions)
                        if let Some(tab_position) = screen.get_tab_position_by_id(tab_id) {
                            pending_tab_switches.insert((tab_position, client_id_to_switch));
                        }
                    }
                }

                for plugin_id in new_plugin_ids.values().flatten() {
                    if !plugin_ids_with_panes.contains(plugin_id) {
                        plugin_loading_message_cache.remove(plugin_id);
                        continue;
                    }
                    if let Some(loading_indication) = plugin_loading_message_cache.remove(plugin_id)
                    {
                        screen.update_plugin_loading_stage(*plugin_id, loading_indication);
                        screen.render(None)?;
                    }
                    screen.render_blocker.register_blocking_plugin(*plugin_id);
                }

                for event in pending_events_waiting_for_client.drain(..) {
                    screen.bus.senders.send_to_screen(event).non_fatal();
                }

                for event in pending_events_waiting_for_tab.drain(..) {
                    screen.bus.senders.send_to_screen(event).non_fatal();
                }

                screen.render(None)?;
            },
            ScreenInstruction::GoToTab(tab_index, client_id, mut completion_tx) => {
                // fork: a position nothing sits at is a miss, not a silent no-op: the report below
                // would otherwise name the tab the client never left, and with nobody attached the
                // switch would be queued for a tab that is never coming. `go-to-tab-name` refuses
                // in both states already.
                //
                // Only asked once the tab list has settled - a pending tab may still be about to
                // take that position, which is the same reason the switch itself waits for it
                if pending_tab_ids.is_empty()
                    && screen
                        .get_tab_id_at_position(tab_index.saturating_sub(1) as usize)
                        .is_none()
                {
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_error_message(format!("No tab at position {}", tab_index));
                    }
                    continue;
                }
                let client_id_to_switch = match client_id {
                    None => None,
                    Some(client_id) if screen.active_tab_ids.contains_key(&client_id) => {
                        Some(client_id)
                    },
                    Some(_) => screen.active_tab_ids.keys().next().copied(),
                };
                match client_id_to_switch {
                    // we must make sure pending_tab_ids is empty because otherwise we cannot be
                    // sure this instruction is applied at the right time (eg. we might have a
                    // pending tab that will become not-pending after this instruction and change
                    // the client focus, which should have happened before this instruction and not
                    // after)
                    Some(client_id) if pending_tab_ids.is_empty() => {
                        let from = screen.tab_summary_for_client(client_id);
                        screen.go_to_tab(tab_index as usize, client_id)?;
                        screen.render(None)?;
                        let to = screen.tab_summary_for_client(client_id);
                        report_focus_switch(completion_tx.as_mut(), from, to);
                    },
                    _ => {
                        if let Some(client_id) = client_id {
                            pending_tab_switches.insert((tab_index as usize, client_id));
                        }
                    },
                }
            },
            ScreenInstruction::GoToTabName(
                tab_name,
                default_shell,
                create,
                no_focus,
                client_id,
                mut completion_tx,
            ) => {
                let swap_layouts = (
                    screen.default_layout.swap_tiled_layouts.clone(),
                    screen.default_layout.swap_floating_layouts.clone(),
                );
                let asking_client_id = client_id;
                let client_id = match client_id {
                    None => None,
                    Some(client_id) if screen.active_tab_ids.contains_key(&client_id) => {
                        Some(client_id)
                    },
                    Some(_) => screen.active_tab_ids.keys().next().copied(),
                };
                // fork addition: with nobody attached, the two halves of this command part company.
                // `--create` no longer needs a client - a tab is sized against the session now -
                // and the focus move has nothing to move, because a detached session has no focused
                // tab at all. So the create is done and the vacuous focus move is passed over; a
                // bare `go-to-tab-name`, which is only a focus move, has nothing left to do and
                // says so
                if client_id.is_none() {
                    let existing_tab_id = screen
                        .tabs
                        .values()
                        .find(|t| t.name == tab_name)
                        .map(|t| t.id);
                    match (existing_tab_id, create) {
                        (Some(existing_tab_id), _) => {
                            completion_tx
                                .as_mut()
                                .map(|c| c.set_affected_tab_id(existing_tab_id));
                            if !create && !no_focus {
                                if let Some(c) = completion_tx.as_mut() {
                                    c.set_error_message(NO_CLIENT_TO_MOVE_TO_A_TAB.to_owned());
                                }
                            }
                        },
                        (None, true) => {
                            let tab_index = screen.get_new_tab_id();
                            screen.new_tab(tab_index, swap_layouts, Some(tab_name), None)?;
                            screen
                                .bus
                                .senders
                                .send_to_plugin(PluginInstruction::NewTab(
                                    None,
                                    default_shell,
                                    None,
                                    vec![],
                                    tab_index,
                                    None,  // initial_panes
                                    false, // block_on_first_terminal
                                    false, // nothing is attached, so no focus to change
                                    // whoever asked, attached or not: `route.rs` always names a
                                    // client, and the layout applier needs an id to place under
                                    (asking_client_id.unwrap_or_default(), false),
                                    completion_tx,
                                ))?;
                            continue; // so we don't get to the completion signalling below
                        },
                        (None, false) => {
                            if let Some(c) = completion_tx.as_mut() {
                                // `--no-focus` is the probe form and answers with an empty stdout
                                // either way, so only the moving form reports a miss
                                if !no_focus {
                                    c.set_error_message(NO_CLIENT_TO_MOVE_TO_A_TAB.to_owned());
                                }
                            }
                        },
                    }
                }
                if let Some(client_id) = client_id {
                    let is_web_client = screen
                        .connected_clients
                        .borrow()
                        .get(&client_id)
                        .copied()
                        .unwrap_or(false);
                    // `no_focus` asks only whether the tab is there, so the existence check and
                    // the focus switch are two calls rather than one
                    let from = screen.tab_summary_for_client(client_id);
                    let tab_lookup = if no_focus {
                        Ok(screen.tabs.values().any(|t| t.name == tab_name))
                    } else {
                        screen.go_to_tab_name(tab_name.clone(), client_id)
                    };
                    if let Ok(tab_exists) = tab_lookup {
                        screen.render(None)?;
                        if tab_exists {
                            if no_focus {
                                // the probe: nothing moved, so the answer is the tab's id and
                                // nothing about focus
                                if let Some(existing_tab) =
                                    screen.tabs.values().find(|t| t.name == tab_name)
                                {
                                    completion_tx
                                        .as_mut()
                                        .map(|c| c.set_affected_tab_id(existing_tab.id));
                                }
                            } else {
                                let to = screen.tab_summary_for_client(client_id);
                                report_focus_switch(completion_tx.as_mut(), from, to);
                            }
                        } else if !create && !no_focus {
                            // asked to go somewhere that is not there: a miss, which the probe
                            // form (`--no-focus`) deliberately does not make - it answers with an
                            // empty stdout and exit 0 either way
                            if let Some(c) = completion_tx.as_mut() {
                                c.set_error_message(format!("No tab named '{}'", tab_name));
                            }
                        }
                        if create && !tab_exists {
                            let tab_index = screen.get_new_tab_id();
                            let should_change_focus_to_new_tab = !no_focus;
                            let client_id_for_new_tab = if should_change_focus_to_new_tab {
                                Some(client_id)
                            } else {
                                None
                            };
                            screen.new_tab(
                                tab_index,
                                swap_layouts,
                                Some(tab_name),
                                client_id_for_new_tab,
                            )?;
                            screen
                                .bus
                                .senders
                                .send_to_plugin(PluginInstruction::NewTab(
                                    None,
                                    default_shell,
                                    None,
                                    vec![],
                                    tab_index,
                                    None,  // initial_panes
                                    false, // block_on_first_terminal
                                    should_change_focus_to_new_tab,
                                    (client_id, is_web_client),
                                    completion_tx,
                                ))?;
                            continue; // so we don't get to the completion signalling below
                        }
                    }
                }
            },
            ScreenInstruction::UpdateTabName(c, client_id, completion_tx) => {
                if screen.has_no_client_to_act_for(client_id) {
                    screen.report_no_client_to_act_for(
                        client_id,
                        "Cannot rename the focused tab: no client is attached to this session. Target a tab explicitly with --tab-id.".to_owned(),
                        completion_tx,
                    );
                } else {
                    screen.update_active_tab_name(c, client_id)?;
                    screen.render(None)?;
                }
            },
            ScreenInstruction::UndoRenameTab(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.undo_active_rename_tab(client_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::MoveTabLeft(client_id, mut completion_tx) => {
                if pending_tab_ids.is_empty() {
                    let from = screen.tab_position_for_client(client_id);
                    screen.move_active_tab_to_left(client_id)?;
                    screen.render(None)?;
                    let to = screen.tab_position_for_client(client_id);
                    report_tab_move(completion_tx.as_mut(), from, to);
                } else {
                    // Defer execution, forward completion_tx
                    pending_events_waiting_for_tab
                        .push(ScreenInstruction::MoveTabLeft(client_id, completion_tx));
                }
            },
            ScreenInstruction::MoveTabRight(client_id, mut completion_tx) => {
                if pending_tab_ids.is_empty() {
                    let from = screen.tab_position_for_client(client_id);
                    screen.move_active_tab_to_right(client_id)?;
                    screen.render(None)?;
                    let to = screen.tab_position_for_client(client_id);
                    report_tab_move(completion_tx.as_mut(), from, to);
                } else {
                    // Defer execution, forward completion_tx
                    pending_events_waiting_for_tab
                        .push(ScreenInstruction::MoveTabRight(client_id, completion_tx));
                }
            },
            ScreenInstruction::RecomputeTabSize(client_id, new_size) => {
                screen.set_client_size(client_id, new_size);
                if screen.tabs.is_empty() {
                    continue;
                }
                let active_tab_id = screen.active_tab_ids.get(&client_id).copied();
                if let Some(tab_id) = active_tab_id {
                    screen.recompute_tab_size(tab_id)?;
                }
                if !screen.client_is_web(client_id) {
                    screen.recompute_fit_disabled_tabs()?;
                }
                if active_tab_id.is_some() || !screen.client_is_web(client_id) {
                    screen.log_and_report_session_state()?;
                    screen.render(None)?;
                }
            },
            ScreenInstruction::TerminalPixelDimensions(client_id, pixel_dimensions) => {
                let character_cell_size_changed =
                    screen.update_pixel_dimensions(client_id, pixel_dimensions);
                if character_cell_size_changed {
                    screen.resize_pty_all_panes()?;
                }
            },
            ScreenInstruction::TerminalBackgroundColor(background_color_instruction) => {
                screen.update_terminal_background_color(background_color_instruction);
            },
            ScreenInstruction::TerminalForegroundColor(background_color_instruction) => {
                screen.update_terminal_foreground_color(background_color_instruction);
            },
            ScreenInstruction::TerminalColorRegisters(color_registers) => {
                screen.update_terminal_color_registers(color_registers);
            },
            ScreenInstruction::SetKittyGraphicsSupport {
                client_id,
                supported,
                local_media,
            } => {
                screen.update_kitty_graphics_support(client_id, supported, local_media);
            },
            ScreenInstruction::SetKittyZlibSupport {
                client_id,
                supported,
            } => {
                screen.update_kitty_zlib_support(client_id, supported);
            },
            ScreenInstruction::SetSixelSupport {
                client_id,
                supported,
            } => {
                screen.update_sixel_support(client_id, supported);
            },
            ScreenInstruction::SetStructuredRenderSupport {
                client_id,
                supported,
                row_shifts,
            } => {
                screen.update_structured_render_support(client_id, supported);
                screen.set_row_shift_support(client_id, row_shifts);
                screen.render(None)?;
            },
            ScreenInstruction::SetClipboardPasteSupport {
                client_id,
                supported,
                shortcut,
            } => {
                screen.update_clipboard_paste_support(client_id, supported, shortcut);
            },
            ScreenInstruction::PasteFromClipboard { client_id, pane_id } => {
                screen.paste_from_clipboard(client_id, pane_id);
            },
            ScreenInstruction::RenderFrameAck { client_id, seq } => {
                screen.handle_render_frame_ack(client_id, seq)?;
            },
            ScreenInstruction::ForwardHostQuery { pane_id, query } => {
                screen.forward_host_query(pane_id, query);
            },
            ScreenInstruction::NestedSessionMessageFromPane { pane_id, message } => {
                screen.handle_nested_session_message_from_pane(pane_id, message);
            },
            ScreenInstruction::NestedGuestPingTick { pane_id } => {
                screen.handle_nested_guest_ping_tick(pane_id);
            },
            ScreenInstruction::PromptReturnedInPane { pane_id } => {
                screen.handle_prompt_returned_in_pane(pane_id);
            },
            ScreenInstruction::NestedSessionMessageFromHost { client_id, message } => {
                screen.handle_nested_session_message_from_host(client_id, message);
            },
            ScreenInstruction::GetNestedSessionKeybinds {
                pane_id,
                response_channel,
            } => {
                screen.get_nested_session_keybinds(
                    pane_id,
                    KeybindsReplyTo::Plugin(response_channel),
                );
            },
            ScreenInstruction::GuestModalChoice {
                client_id,
                pane_id,
                outcome,
            } => {
                screen.handle_guest_modal_choice(client_id, pane_id, outcome);
            },
            ScreenInstruction::ConfirmQuit(client_id) => {
                screen.confirm_quit(client_id);
            },
            ScreenInstruction::CloseDialogueAnswer {
                client_id,
                request_id,
                result,
            } => {
                screen.close_dialogue_answer(client_id, request_id, result);
            },
            ScreenInstruction::ForwardedReplyFromHost { token, reply_bytes } => {
                screen.handle_forwarded_reply_from_host(token, reply_bytes)?;
                // The handler's replay of `pending_pty_input` mutates the
                // grid. Without a render scheduling here the clients
                // keep displaying the pre-reply frame
                screen.render(None)?;
            },
            ScreenInstruction::ResumePaneAfterForward {
                pane_id,
                reply_bytes,
            } => {
                screen.resume_pane_after_forward(pane_id, reply_bytes)?;
                // Same rationale as ForwardedReplyFromHost above — the
                // resume's replay paints the grid, so we must schedule
                // a render before yielding back to the screen loop.
                screen.render(None)?;
            },
            ScreenInstruction::HostTerminalThemeChanged(mode) => {
                screen.update_host_terminal_theme_mode(mode)?;
            },
            ScreenInstruction::SetDarkTheme(mut completion_tx) => {
                screen.apply_manual_host_terminal_theme_mode(
                    HostTerminalThemeMode::Dark,
                    &mut completion_tx,
                )?;
            },
            ScreenInstruction::SetLightTheme(mut completion_tx) => {
                screen.apply_manual_host_terminal_theme_mode(
                    HostTerminalThemeMode::Light,
                    &mut completion_tx,
                )?;
            },
            ScreenInstruction::ToggleTheme(mut completion_tx) => {
                let next = match screen.host_terminal_theme_mode {
                    Some(HostTerminalThemeMode::Dark) => HostTerminalThemeMode::Light,
                    Some(HostTerminalThemeMode::Light) => HostTerminalThemeMode::Dark,
                    // No prior mode: treat as Dark and toggle to Light.
                    None => HostTerminalThemeMode::Light,
                };
                screen.apply_manual_host_terminal_theme_mode(next, &mut completion_tx)?;
            },
            ScreenInstruction::ChangeMode(
                input_mode,
                base_mode,
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.change_mode(input_mode, base_mode, client_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::ChangeModeForAllClients(
                input_mode,
                base_mode,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.change_mode_for_all_clients(input_mode, base_mode)?;
                screen.render(None)?;
            },
            ScreenInstruction::ToggleActiveSyncTab(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, _client_id: ClientId| tab.toggle_sync_panes_is_active()
                );
                screen.log_and_report_session_state()?;
                screen.render(None)?;
            },
            ScreenInstruction::MouseEvent(
                event,
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.handle_mouse_event(event, client_id);
            },
            ScreenInstruction::Copy(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab!(screen, client_id, |tab: &mut Tab| tab
                    .copy_selection(client_id), ?);
                screen.render(None)?;
            },
            ScreenInstruction::SessionEnding => {
                screen.end_mirrors_with_the_session();
                screen.end_event_subscriptions();
            },
            ScreenInstruction::Exit => {
                screen.end_event_subscriptions();
                screen.close_all_mirror_subscribers(
                    zellij_utils::data::MirrorClosedReason::SessionEnding,
                );
                break;
            },
            ScreenInstruction::ToggleTab(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.toggle_tab(client_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::SetClientTty(client_id, tty) => {
                screen.set_client_tty(client_id, tty);
            },
            ScreenInstruction::RecheckSessionWarnings => {
                screen.recheck_session_warnings();
            },
            ScreenInstruction::AddClient(
                client_id,
                is_web_client,
                client_size,
                tab_position_to_focus,
                pane_id_to_focus,
            ) => {
                screen.set_client_size(client_id, client_size);
                screen.add_client(client_id, is_web_client)?;
                let pane_id = pane_id_to_focus.map(|(pane_id, is_plugin)| {
                    if is_plugin {
                        PaneId::Plugin(pane_id)
                    } else {
                        PaneId::Terminal(pane_id)
                    }
                });
                if let Some(pane_id) = pane_id {
                    screen.focus_pane_with_id(pane_id, true, false, client_id)?;
                } else if let Some(tab_position_to_focus) = tab_position_to_focus {
                    screen.go_to_tab(tab_position_to_focus, client_id)?;
                }
                screen.show_guest_modals_for_new_client(client_id);
                screen.show_hidden_bars_notification_on_attach(client_id);
                let focused_pane_id = screen.get_active_pane_id(&client_id);
                if let Some(focused) = focused_pane_id {
                    screen.report_key_passthrough_state(client_id, focused, focused);
                }
                screen.sync_scroll_mode_on_focus(client_id)?;
                for event in pending_events_waiting_for_client.drain(..) {
                    screen.bus.senders.send_to_screen(event).non_fatal();
                }
                screen.log_and_report_session_state()?;

                screen.render(None)?;
            },
            ScreenInstruction::RemoveClient(client_id) => {
                if screen.pending_session_card == Some(client_id) {
                    screen.pending_session_card = None;
                }
                screen.client_session_histories.remove(&client_id);
                screen.last_session_history_infos.remove(&client_id);
                screen.pending_session_card_away_since.remove(&client_id);
                let was_attached = screen.connected_clients.borrow().contains_key(&client_id);
                screen.clear_live_views_of_client(client_id);
                screen.mode_hints_requested.remove(&client_id);
                // fork addition: a client that leaves takes its input guard with it
                if let Ok(mut guards) = screen.input_guards.lock() {
                    guards.forget_client(client_id);
                }
                screen.remove_client(client_id).non_fatal();
                if was_attached {
                    screen.log_and_report_session_state().non_fatal();
                    screen.render(None).non_fatal();
                }
            },
            ScreenInstruction::UpdateSearch(
                c,
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.update_search_term(c, client_id), ?
                );
                screen.render(None)?;
            },
            ScreenInstruction::SearchDown(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.search_down(client_id)
                );
                screen.render(None)?;
            },
            ScreenInstruction::SearchUp(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.search_up(client_id)
                );
                screen.render(None)?;
            },
            ScreenInstruction::SearchToggleCaseSensitivity(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab
                        .toggle_search_case_sensitivity(client_id)
                );
                screen.render(None)?;
            },
            ScreenInstruction::SearchToggleWrap(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.toggle_search_wrap(client_id)
                );
                screen.render(None)?;
            },
            ScreenInstruction::SearchToggleWholeWord(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, client_id: ClientId| tab.toggle_search_whole_words(client_id)
                );
                screen.render(None)?;
            },
            ScreenInstruction::AddRedPaneFrameColorOverride(pane_ids, error_text) => {
                let all_tabs = screen.get_tabs_mut();
                for pane_id in pane_ids {
                    for tab in all_tabs.values_mut() {
                        if tab.has_pane_with_pid(&pane_id) {
                            tab.add_red_pane_frame_color_override(pane_id, error_text.clone());
                            break;
                        }
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::AddHighlightPaneFrameColorOverride(pane_ids, error_text) => {
                let all_tabs = screen.get_tabs_mut();
                for pane_id in pane_ids {
                    for tab in all_tabs.values_mut() {
                        if tab.has_pane_with_pid(&pane_id) {
                            tab.add_highlight_pane_frame_color_override(
                                pane_id,
                                error_text.clone(),
                                None,
                            );
                            break;
                        }
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::ClearPaneFrameColorOverride(pane_ids) => {
                let all_tabs = screen.get_tabs_mut();
                for pane_id in pane_ids {
                    for tab in all_tabs.values_mut() {
                        if tab.has_pane_with_pid(&pane_id) {
                            tab.clear_pane_frame_color_override(pane_id, None);
                            break;
                        }
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::SetTabBellFlash(tab_id, is_flashing) => {
                if let Some(tab) = screen.tabs.values_mut().find(|t| t.id == tab_id) {
                    tab.tab_bell_flash = is_flashing;
                    tab.clear_tab_bell_ring();
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::HostTerminalFocusChanged(client_id, focused) => {
                screen.host_terminal_focus_changed(client_id, focused);
            },
            ScreenInstruction::SetClientHostTerminalEnv(client_id, host_terminal_env) => {
                screen.set_client_host_terminal_env(client_id, host_terminal_env);
            },
            ScreenInstruction::ForwardDesktopNotifications {
                pane_id,
                notifications,
            } => {
                let shown: Vec<(String, String)> = notifications
                    .iter()
                    .filter(|n| {
                        !matches!(
                            n,
                            crate::panes::grid::PendingNotification::Osc99 { display: None, .. }
                        )
                    })
                    .map(|n| n.title_and_body())
                    .collect();
                screen.forward_desktop_notifications(notifications, pane_id);
                for (title, body) in shown {
                    screen.attention_notification(pane_id, title, body);
                }
            },
            ScreenInstruction::PreviousSwapLayout(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, _client_id: ClientId| tab.previous_swap_layout(),
                    ?
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::NextSwapLayout(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, _client_id: ClientId| tab.next_swap_layout(),
                    ?
                );
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ApplyTiledSwapLayout(client_id, layout_name, mut completion_tx) => {
                let mut applied = false;
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, _client_id: ClientId| {
                        applied = tab.apply_tiled_swap_layout(&layout_name)?;
                        Ok::<(), anyhow::Error>(())
                    },
                    ?
                );
                if !applied {
                    log::error!("Tiled swap layout not found or incompatible: {layout_name}");
                    if let Some(ref mut c) = completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!(
                            "Tiled swap layout not found or incompatible: {layout_name}"
                        ));
                    }
                }
                drop(completion_tx);
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ApplyFloatingSwapLayout(
                client_id,
                layout_name,
                mut completion_tx,
            ) => {
                let mut applied = false;
                active_tab_and_connected_client_id!(
                    screen,
                    client_id,
                    |tab: &mut Tab, _client_id: ClientId| {
                        applied = tab.apply_floating_swap_layout(&layout_name)?;
                        Ok::<(), anyhow::Error>(())
                    },
                    ?
                );
                if !applied {
                    log::error!("Floating swap layout not found or incompatible: {layout_name}");
                    if let Some(ref mut c) = completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!(
                            "Floating swap layout not found or incompatible: {layout_name}"
                        ));
                    }
                }
                drop(completion_tx);
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::OverrideLayout(
                cwd,
                default_shell,
                mut tab_layouts,
                retain_existing_terminal_panes,
                retain_existing_plugin_panes,
                apply_only_to_focused_tab,
                client_id,
                mut completion_tx,
            ) => {
                if tab_layouts.is_empty() {
                    log::error!("No tab layouts found, cannot override.");
                    mark_action_as_failed(&mut completion_tx, "No tab layouts found");
                    continue;
                }
                // 1. Determine which tabs to close (exist but not in layout)
                let existing_tab_indices: HashSet<usize> = screen.tabs.keys().copied().collect();
                let layout_tab_indices: HashSet<usize> =
                    tab_layouts.iter().map(|tl| tl.tab_index).collect();
                let tabs_to_close: Vec<usize> = existing_tab_indices
                    .difference(&layout_tab_indices)
                    .copied()
                    .collect();

                // 2. Process each tab layout
                let mut processed_tab_layouts = Vec::new();

                if apply_only_to_focused_tab {
                    match screen.get_active_tab_mut(client_id) {
                        Ok(active_tab) => {
                            let mut tab_layout_info = tab_layouts.remove(0);
                            tab_layout_info.tab_index = active_tab.id;
                            // Set the tab name if provided
                            if let Some(name) = tab_layout_info.tab_name.take() {
                                active_tab.name = name;
                            }

                            // Find already-running panes for this tab
                            let (tiled_to_ignore, floating_indices) = find_already_running_panes(
                                &tab_layout_info.tiled_layout,
                                &tab_layout_info.floating_layouts,
                                active_tab,
                            );

                            // Mark run instructions to ignore (prevents re-spawning)
                            for run_instruction in tiled_to_ignore {
                                tab_layout_info
                                    .tiled_layout
                                    .ignore_run_instruction(run_instruction);
                            }

                            for idx in floating_indices {
                                tab_layout_info
                                    .floating_layouts
                                    .get_mut(idx)
                                    .map(|f| f.already_running = true);
                            }

                            processed_tab_layouts.push(tab_layout_info);
                        },
                        Err(e) => {
                            log::error!("Failed to override layout of active tab: {}", e);
                            mark_action_as_failed(&mut completion_tx, "No active tab found");
                            continue;
                        },
                    }
                } else {
                    for mut tab_layout_info in tab_layouts {
                        // Get the tab by index
                        let tab = match screen.tabs.get_mut(&tab_layout_info.tab_index) {
                            Some(t) => t,
                            None => {
                                // no corresponding tab exists, we'll create it
                                processed_tab_layouts.push(tab_layout_info);
                                continue;
                            },
                        };

                        // Set the tab name if provided
                        if let Some(name) = tab_layout_info.tab_name.take() {
                            tab.name = name;
                        }

                        // Find already-running panes for this tab
                        let (tiled_to_ignore, floating_indices) = find_already_running_panes(
                            &tab_layout_info.tiled_layout,
                            &tab_layout_info.floating_layouts,
                            tab,
                        );

                        // Mark run instructions to ignore (prevents re-spawning)
                        for run_instruction in tiled_to_ignore {
                            tab_layout_info
                                .tiled_layout
                                .ignore_run_instruction(run_instruction);
                        }

                        for idx in floating_indices {
                            tab_layout_info
                                .floating_layouts
                                .get_mut(idx)
                                .map(|f| f.already_running = true);
                        }

                        processed_tab_layouts.push(tab_layout_info);
                    }
                }

                // 3. Send to plugin thread with all tab layouts
                screen
                    .bus
                    .senders
                    .send_to_plugin(PluginInstruction::OverrideLayout(
                        cwd,
                        default_shell,
                        processed_tab_layouts,
                        retain_existing_terminal_panes,
                        retain_existing_plugin_panes,
                        client_id,
                        completion_tx,
                    ))?;

                // 4. Close tabs that aren't in the layout
                if !apply_only_to_focused_tab {
                    for tab_index in tabs_to_close {
                        screen.close_tab_by_id(tab_index)?;
                    }
                }
            },
            ScreenInstruction::OverrideLayoutComplete(
                tab_results,
                retain_existing_terminal_panes,
                retain_existing_plugin_panes,
                client_id,
                completion_tx,
            ) => {
                // Process each tab result
                for tab_result in tab_results {
                    if let Some(tab) = screen.tabs.get_mut(&tab_result.tab_index) {
                        if let Err(e) = tab.override_layout(
                            tab_result.tiled_layout,
                            tab_result.floating_layouts,
                            tab_result.swap_tiled_layouts.clone(),
                            tab_result.swap_floating_layouts.clone(),
                            tab_result.new_terminal_pids,
                            tab_result.new_floating_pane_pids,
                            tab_result.plugin_ids,
                            retain_existing_terminal_panes,
                            retain_existing_plugin_panes,
                            client_id,
                            None,
                        ) {
                            log::error!(
                                "Failed to override layout for tab {}: {:?}",
                                tab_result.tab_index,
                                e
                            );
                        }
                    } else {
                        // Tab doesn't exist - create it
                        let swap_layouts = (
                            tab_result.swap_tiled_layouts.clone().unwrap_or_default(),
                            tab_result.swap_floating_layouts.clone().unwrap_or_default(),
                        );
                        if let Err(e) = screen.new_tab(
                            tab_result.tab_index,
                            swap_layouts,
                            tab_result.tab_name.clone(),
                            None,
                        ) {
                            log::error!(
                                "Failed to create new tab {} during override completion: {:?}",
                                tab_result.tab_index,
                                e
                            );
                            continue;
                        }

                        // Now override the newly created tab's layout
                        if let Some(tab) = screen.tabs.get_mut(&tab_result.tab_index) {
                            if let Err(e) = tab.override_layout(
                                tab_result.tiled_layout,
                                tab_result.floating_layouts,
                                tab_result.swap_tiled_layouts,
                                tab_result.swap_floating_layouts,
                                tab_result.new_terminal_pids,
                                tab_result.new_floating_pane_pids,
                                tab_result.plugin_ids,
                                retain_existing_terminal_panes,
                                retain_existing_plugin_panes,
                                client_id,
                                None,
                            ) {
                                log::error!(
                                    "Failed to override layout for new tab {}: {:?}",
                                    tab_result.tab_index,
                                    e
                                );
                            }
                        }
                    }
                }

                for event in pending_events_waiting_for_client.drain(..) {
                    screen.bus.senders.send_to_screen(event).non_fatal();
                }

                for event in pending_events_waiting_for_tab.drain(..) {
                    screen.bus.senders.send_to_screen(event).non_fatal();
                }

                screen.apply_hidden_bars_to_all_tabs();
                // Single render and log after all tabs are updated (performance optimization)
                screen.log_and_report_session_state()?;
                let _ = screen.render(None);
                drop(completion_tx); // action ends here, notify the action initiator
            },
            ScreenInstruction::QueryTabNames(client_id, completion_tx) => {
                // in the order the tab bar draws them: the map is keyed by stable id, which stops
                // matching the display order the moment a tab is moved
                let mut tabs: Vec<_> = screen.get_tabs_mut().values().collect();
                tabs.sort_by_key(|tab| tab.position);
                let tab_names = tabs
                    .iter()
                    .map(|tab| tab.name.clone())
                    .collect::<Vec<String>>();
                screen.bus.senders.send_to_server(ServerInstruction::Log(
                    tab_names,
                    client_id,
                    completion_tx,
                ))?;
            },
            ScreenInstruction::NewTiledPluginPane(
                run_plugin,
                pane_title,
                skip_cache,
                cwd,
                client_id,
                completion_tx,
                explicit_tab_id,
                no_focus,
            ) => {
                let tab_index = explicit_tab_id
                    .unwrap_or_else(|| *screen.active_tab_ids.values().next().unwrap_or(&1));
                let size = Size::default();
                let should_float = Some(false);
                let should_be_opened_in_place = false;
                let should_focus_plugin = if no_focus { Some(false) } else { None };
                screen
                    .bus
                    .senders
                    .send_to_pty(PtyInstruction::FillPluginCwd(
                        should_float,
                        should_be_opened_in_place,
                        false, // close_replaced_pane
                        pane_title,
                        run_plugin,
                        tab_index,
                        None,
                        client_id,
                        size,
                        skip_cache,
                        cwd,
                        should_focus_plugin,
                        None,
                        completion_tx,
                    ))?;
            },
            ScreenInstruction::NewFloatingPluginPane(
                run_plugin,
                pane_title,
                skip_cache,
                cwd,
                floating_pane_coordinates,
                client_id,
                completion_tx,
                explicit_tab_id,
                no_focus,
            ) => {
                let resolved_tab_index =
                    explicit_tab_id.or_else(|| screen.active_tab_ids.values().next().copied());
                match resolved_tab_index {
                    Some(tab_index) => {
                        let size = Size::default();
                        let should_float = Some(true);
                        let should_be_opened_in_place = false;
                        let should_focus_plugin = if no_focus { Some(false) } else { None };
                        screen
                            .bus
                            .senders
                            .send_to_pty(PtyInstruction::FillPluginCwd(
                                should_float,
                                should_be_opened_in_place,
                                false, // close_replaced_pane
                                pane_title,
                                run_plugin,
                                tab_index,
                                None,
                                client_id,
                                size,
                                skip_cache,
                                cwd,
                                should_focus_plugin,
                                floating_pane_coordinates,
                                completion_tx,
                            ))?;
                    },
                    None => {
                        log::error!(
                            "Could not find an active tab - is there at least 1 connected user?"
                        );
                    },
                }
            },
            ScreenInstruction::NewInPlacePluginPane(
                run_plugin,
                pane_title,
                pane_id_to_replace,
                skip_cache,
                close_replaced_pane,
                client_id,
                completion_tx,
                explicit_tab_id,
                no_focus,
            ) => {
                let resolved_tab_index =
                    explicit_tab_id.or_else(|| screen.active_tab_ids.values().next().copied());
                match resolved_tab_index {
                    Some(tab_index) => {
                        let size = Size::default();
                        let should_float = None;
                        let should_be_in_place = true;
                        let should_focus_plugin = if no_focus { Some(false) } else { None };
                        screen
                            .bus
                            .senders
                            .send_to_pty(PtyInstruction::FillPluginCwd(
                                should_float,
                                should_be_in_place,
                                close_replaced_pane,
                                pane_title,
                                run_plugin,
                                tab_index,
                                Some(pane_id_to_replace),
                                client_id,
                                size,
                                skip_cache,
                                None,
                                should_focus_plugin,
                                None,
                                completion_tx,
                            ))?;
                    },
                    None => {
                        log::error!(
                            "Could not find an active tab - is there at least 1 connected user?"
                        );
                    },
                }
            },
            ScreenInstruction::StartOrReloadPluginPane(run_plugin, pane_title, completion_tx) => {
                let tab_index = screen.active_tab_ids.values().next().unwrap_or(&1);
                let size = Size::default();
                let should_float = Some(false);

                screen
                    .bus
                    .senders
                    .send_to_plugin(PluginInstruction::Reload(
                        should_float,
                        pane_title,
                        run_plugin,
                        *tab_index,
                        size,
                        completion_tx,
                    ))?;
            },
            ScreenInstruction::AddPlugin(
                should_float,
                should_be_in_place,
                close_replaced_pane,
                run_plugin_or_alias,
                pane_title,
                tab_index,
                plugin_id,
                pane_id_to_replace,
                cwd,
                start_suppressed,
                floating_pane_coordinates,
                should_focus_plugin,
                client_id,
                mut completion_tx,
            ) => {
                let mut new_pane_placement = NewPanePlacement::default();
                let maybe_should_float = should_float;
                let should_be_tiled = maybe_should_float.map(|f| !f).unwrap_or(false);
                let should_float = maybe_should_float.unwrap_or(false);
                if floating_pane_coordinates.is_some() || should_float {
                    new_pane_placement = NewPanePlacement::with_floating_pane_coordinates(
                        floating_pane_coordinates.clone(),
                    );
                }
                if should_be_tiled {
                    new_pane_placement = NewPanePlacement::Tiled {
                        direction: None,
                        borderless: None,
                        border_style: None,
                    };
                }
                if should_be_in_place {
                    new_pane_placement = NewPanePlacement::with_pane_id_to_replace(
                        pane_id_to_replace.map(|id| id.into()),
                        close_replaced_pane,
                    );
                }
                if screen.active_tab_ids.is_empty() && tab_index.is_none() {
                    pending_events_waiting_for_client.push(ScreenInstruction::AddPlugin(
                        maybe_should_float,
                        should_be_in_place,
                        close_replaced_pane,
                        run_plugin_or_alias,
                        pane_title,
                        tab_index,
                        plugin_id,
                        pane_id_to_replace,
                        cwd,
                        start_suppressed,
                        floating_pane_coordinates,
                        should_focus_plugin,
                        client_id,
                        completion_tx,
                    ));
                    continue;
                }
                let pane_title = pane_title.unwrap_or_else(|| {
                    format!(
                        "({}) - {}",
                        cwd.map(|cwd| cwd.display().to_string())
                            .unwrap_or(".".to_owned()),
                        run_plugin_or_alias.location_string()
                    )
                });
                let run_plugin = Run::Plugin(run_plugin_or_alias);

                // Set affected pane ID for CLI client output; `finish_pane_creation` clears it
                // again if no tab takes the pane
                if let Some(ref mut completion) = completion_tx {
                    completion.set_affected_pane_id(PaneId::Plugin(plugin_id));
                }

                // fork addition: a tab the client branch below would not open the pane in. That
                // branch always wins, because a plugin is loaded on a client's behalf, so a pane
                // asked for in another tab (`--tab-id`, `--in-tab`) landed in the focused one -
                // or, with no client attached, nowhere.
                let client_tab = client_id
                    .and_then(|client_id| screen.active_tab_ids.get(&client_id))
                    .or_else(|| screen.active_tab_ids.values().next())
                    .copied();
                let other_tab = tab_index
                    .filter(|index| Some(*index) != client_tab)
                    .filter(|index| screen.tabs.contains_key(index));

                if should_be_in_place {
                    if let Some(pane_id_to_replace) = pane_id_to_replace {
                        let client_tab_index_or_pane_id =
                            ClientTabIndexOrPaneId::PaneId(pane_id_to_replace);
                        screen.replace_pane(
                            PaneId::Plugin(plugin_id),
                            None,
                            Some(run_plugin),
                            Some(pane_title),
                            close_replaced_pane,
                            client_tab_index_or_pane_id,
                        )?;
                    } else if let Some(client_id) = client_id {
                        let client_tab_index_or_pane_id =
                            ClientTabIndexOrPaneId::ClientId(client_id);
                        screen.replace_pane(
                            PaneId::Plugin(plugin_id),
                            None,
                            Some(run_plugin),
                            Some(pane_title),
                            close_replaced_pane,
                            client_tab_index_or_pane_id,
                        )?;
                    } else {
                        log::error!("Must have pane id to replace or connected client_id if replacing a pane");
                        screen.close_pane_that_was_not_created(
                            PaneId::Plugin(plugin_id),
                            None,
                            PaneNotCreatedReason::NoClientOrTargetPane,
                        );
                    }
                } else if let Some(tab) = other_tab.and_then(|index| screen.tabs.get_mut(&index)) {
                    tab.new_pane(
                        PaneId::Plugin(plugin_id),
                        Some(pane_title),
                        Some(run_plugin),
                        start_suppressed,
                        should_focus_plugin.unwrap_or(true),
                        new_pane_placement,
                        None,
                        None,
                    )?;
                } else if let Some(client_id) = client_id {
                    let mut found_tab = false;
                    active_tab_and_connected_client_id!(screen, client_id, |active_tab: &mut Tab, _client_id: ClientId| {
                        found_tab = true;
                        active_tab.new_pane(
                            PaneId::Plugin(plugin_id),
                            Some(pane_title),
                            Some(run_plugin),
                            start_suppressed,
                            should_focus_plugin.unwrap_or(true),
                            new_pane_placement,
                            Some(client_id),
                            None,
                        )
                    }, ?);
                    if !found_tab {
                        screen.close_pane_that_was_not_created(
                            PaneId::Plugin(plugin_id),
                            None,
                            PaneNotCreatedReason::TabNotFound,
                        );
                    }
                } else if let Some(active_tab) =
                    tab_index.and_then(|tab_index| screen.tabs.get_mut(&tab_index))
                {
                    active_tab.new_pane(
                        PaneId::Plugin(plugin_id),
                        Some(pane_title),
                        Some(run_plugin),
                        start_suppressed,
                        should_focus_plugin.unwrap_or(true),
                        new_pane_placement,
                        None,
                        None,
                    )?;
                } else {
                    log::error!("Tab index not found: {:?}", tab_index);
                    screen.close_pane_that_was_not_created(
                        PaneId::Plugin(plugin_id),
                        None,
                        PaneNotCreatedReason::TabNotFound,
                    );
                }
                screen.apply_hidden_bars_to_tab_with_pane(PaneId::Plugin(plugin_id));
                screen.finish_pane_creation(
                    PaneId::Plugin(plugin_id),
                    &mut completion_tx,
                    &mut pending_events_waiting_for_pane,
                );
                drop(completion_tx);
                if let Some(loading_indication) = plugin_loading_message_cache.remove(&plugin_id) {
                    screen.update_plugin_loading_stage(plugin_id, loading_indication);
                    screen.render(None)?;
                }
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::UpdatePluginLoadingStage(pid, loading_indication) => {
                let found_plugin =
                    screen.update_plugin_loading_stage(pid, loading_indication.clone());
                if !found_plugin {
                    plugin_loading_message_cache.insert(pid, loading_indication);
                }
                screen.render(None)?;
            },
            ScreenInstruction::StartPluginLoadingIndication(pid, loading_indication, client_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_plugin(pid) {
                        tab.start_plugin_loading_indication(pid, loading_indication, client_id);
                        break;
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::ProgressPluginLoadingOffset(pid) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_plugin(pid) {
                        tab.progress_plugin_loading_offset(pid);
                        break;
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::RequestStateUpdateForPlugins => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    tab.update_input_modes()?;
                }
                screen.log_and_report_session_state()?;
                screen.render(None)?;
            },
            ScreenInstruction::LaunchOrFocusPlugin(
                run_plugin,
                should_float,
                move_to_focused_tab,
                should_open_in_place,
                close_replaced_pane,
                pane_id_to_replace,
                skip_cache,
                client_id,
                mut completion_tx,
                explicit_tab_id,
            ) => match pane_id_to_replace {
                Some(pane_id_to_replace) if should_open_in_place => {
                    let resolved_tab_index =
                        explicit_tab_id.or_else(|| screen.active_tab_ids.values().next().copied());
                    match resolved_tab_index {
                        Some(tab_index) => {
                            let size = Size::default();
                            screen
                                .bus
                                .senders
                                .send_to_pty(PtyInstruction::FillPluginCwd(
                                    Some(should_float),
                                    should_open_in_place,
                                    close_replaced_pane,
                                    None,
                                    run_plugin,
                                    tab_index,
                                    Some(pane_id_to_replace),
                                    client_id,
                                    size,
                                    skip_cache,
                                    None,
                                    None,
                                    None,
                                    completion_tx,
                                ))?;
                        },
                        None => {
                            log::error!(
                            "Could not find an active tab - is there at least 1 connected user?"
                        );
                        },
                    }
                },
                _ => {
                    let client_id = if screen.active_tab_ids.contains_key(&client_id) {
                        Some(client_id)
                    } else {
                        screen.get_first_client_id()
                    };
                    let client_id_and_focused_tab = client_id.and_then(|client_id| {
                        screen
                            .active_tab_ids
                            .get(&client_id)
                            .map(|tab_index| (*tab_index, client_id))
                    });
                    let resolved_tab_and_client = explicit_tab_id
                        .and_then(|tid| client_id.map(|cid| (tid, cid)))
                        .or(client_id_and_focused_tab);
                    match resolved_tab_and_client {
                        Some((tab_index, client_id)) => {
                            let found_and_focused = screen
                                .focus_plugin_pane(
                                    &run_plugin,
                                    should_float,
                                    move_to_focused_tab,
                                    should_open_in_place,
                                    client_id,
                                    &mut completion_tx,
                                )
                                .unwrap_or_else(|e| {
                                    let error_message =
                                        format!("Failed to launch or focus plugin: {}", e);
                                    Err::<(), _>(e).non_fatal();
                                    mark_action_as_failed(&mut completion_tx, &error_message);
                                    if let Some(completion_tx) = completion_tx.as_mut() {
                                        completion_tx.clear_affected_pane_id();
                                    }
                                    true
                                });
                            if found_and_focused {
                                screen.render(None)?;
                                screen.log_and_report_session_state()?;
                            } else {
                                let floating_session_manager = (should_float
                                    && !should_open_in_place
                                    && popups::is_session_manager(&run_plugin))
                                .then(|| screen.get_active_tab(client_id).ok())
                                .flatten()
                                .map(popups::session_manager_coordinates);
                                let (size, coordinates) = match floating_session_manager {
                                    Some((coordinates, content)) => (content, Some(coordinates)),
                                    None => (Size::default(), None),
                                };
                                screen
                                    .bus
                                    .senders
                                    .send_to_pty(PtyInstruction::FillPluginCwd(
                                        Some(should_float),
                                        should_open_in_place,
                                        close_replaced_pane,
                                        None,
                                        run_plugin,
                                        tab_index,
                                        None,
                                        client_id,
                                        size,
                                        skip_cache,
                                        None,
                                        None,
                                        coordinates,
                                        completion_tx,
                                    ))?;
                            }
                        },
                        None => {
                            log::error!("No connected clients found - cannot load or focus plugin")
                        },
                    }
                },
            },
            ScreenInstruction::LaunchPlugin(
                run_plugin,
                should_float,
                should_open_in_place,
                close_replaced_pane,
                pane_id_to_replace,
                skip_cache,
                cwd,
                client_id,
                completion_tx,
                explicit_tab_id,
                no_focus,
            ) => match pane_id_to_replace {
                Some(pane_id_to_replace) => {
                    let resolved_tab_index =
                        explicit_tab_id.or_else(|| screen.active_tab_ids.values().next().copied());
                    match resolved_tab_index {
                        Some(tab_index) => {
                            let size = Size::default();
                            screen
                                .bus
                                .senders
                                .send_to_pty(PtyInstruction::FillPluginCwd(
                                    Some(should_float),
                                    should_open_in_place,
                                    close_replaced_pane,
                                    None,
                                    run_plugin,
                                    tab_index,
                                    Some(pane_id_to_replace),
                                    client_id,
                                    size,
                                    skip_cache,
                                    cwd,
                                    if no_focus { Some(false) } else { None },
                                    None,
                                    completion_tx,
                                ))?;
                        },
                        None => {
                            log::error!(
                                "Could not find an active tab - is there at least 1 connected user?"
                            );
                        },
                    }
                },
                None => {
                    let client_id = if screen.active_tab_ids.contains_key(&client_id) {
                        Some(client_id)
                    } else {
                        screen.get_first_client_id()
                    };
                    let client_id_and_focused_tab = client_id.and_then(|client_id| {
                        screen
                            .active_tab_ids
                            .get(&client_id)
                            .map(|tab_index| (*tab_index, client_id))
                    });
                    let resolved_tab_and_client = explicit_tab_id
                        .and_then(|tid| client_id.map(|cid| (tid, cid)))
                        .or(client_id_and_focused_tab);
                    match resolved_tab_and_client {
                        Some((tab_index, client_id)) => {
                            screen
                                .bus
                                .senders
                                .send_to_pty(PtyInstruction::FillPluginCwd(
                                    Some(should_float),
                                    should_open_in_place,
                                    close_replaced_pane,
                                    None,
                                    run_plugin,
                                    tab_index,
                                    None,
                                    client_id,
                                    Size::default(),
                                    skip_cache,
                                    cwd,
                                    if no_focus { Some(false) } else { None },
                                    None,
                                    completion_tx,
                                ))?;
                        },
                        None => {
                            log::error!("No connected clients found - cannot load or focus plugin")
                        },
                    }
                },
            },
            ScreenInstruction::SuppressPane(pane_id, client_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_non_suppressed_pane_with_pid(&pane_id) {
                        tab.suppress_pane(pane_id, Some(client_id));
                        drop(screen.render(None));
                        break;
                    }
                }
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::UnsuppressPane(pane_id, should_float_if_hidden) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.unsuppress_pane(pane_id, should_float_if_hidden);
                        drop(screen.render(None));
                        break;
                    }
                }
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::UnsuppressOrExpandPane(pane_id, should_float_if_hidden) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.unsuppress_or_expand_pane(pane_id, should_float_if_hidden);
                        drop(screen.render(None));
                        break;
                    }
                }
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::FocusPaneWithId(
                pane_id,
                should_float_if_hidden,
                should_be_in_place_if_hidden,
                client_id,
                mut completion_tx,
            ) => {
                let pane_exists = screen
                    .tabs
                    .iter()
                    .any(|(_, tab)| tab.has_pane_with_pid(&pane_id));
                if !pane_exists {
                    // an id no live pane answers to is a miss, not a failure: the handle and uuid
                    // forms are caught by the resolver before they get here, so what lands here is
                    // an id form for a pane that has since closed
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_error_message(format!(
                            "No pane answers to '{}'",
                            screen.pane_summary(pane_id)
                        ));
                    }
                } else {
                    let from = screen.pane_summary_for_client(client_id);
                    let already_focused = screen
                        .get_active_pane_id(&client_id)
                        .map(|active| active == pane_id)
                        .unwrap_or(false);
                    if !already_focused {
                        screen.focus_pane_with_id(
                            pane_id,
                            should_float_if_hidden,
                            should_be_in_place_if_hidden,
                            client_id,
                        )?;
                        screen.clear_bell_for_pane_id(pane_id, client_id);
                        screen.reconcile_single_pane_focus(client_id);
                        screen.sync_scroll_mode_on_focus(client_id)?;
                        screen.log_and_report_session_state()?;
                    }
                    // a jump that landed where it started reports only `to:`, exactly as a tab
                    // switch does - it went where it was asked to go, and there is no "from" to
                    // put focus back on
                    // `to:` names the pane the command was given, not the one a client happens to
                    // be looking at afterwards - that is the answer even for a caller with no
                    // focus of its own
                    report_focus_switch(
                        completion_tx.as_mut(),
                        from,
                        Some(screen.pane_summary(pane_id)),
                    );
                }
            },
            ScreenInstruction::RenamePane(
                pane_id,
                new_name,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        match tab.rename_pane(new_name, pane_id) {
                            Ok(()) => drop(screen.render(None)),
                            Err(e) => log::error!("Failed to rename pane: {:?}", e),
                        }
                        break;
                    }
                }
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::RenameActivePane(new_name, client_id, completion_tx) => {
                if screen.has_no_client_to_act_for(client_id) {
                    screen.report_no_client_to_act_for(
                        client_id,
                        "Cannot rename the focused pane: no client is attached to this session. Target a pane explicitly with --pane-id.".to_owned(),
                        completion_tx,
                    );
                } else {
                    active_tab_and_connected_client_id!(
                        screen,
                        client_id,
                        |tab: &mut Tab, client_id: ClientId| tab
                            .rename_active_pane(new_name, client_id),
                        ?
                    );
                    screen.render(None)?;
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::RenameTab(
                tab_index,
                new_name,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                // tab_index here is 1-based user input representing display position
                let tab_position = tab_index.saturating_sub(1); // Convert to 0-based

                match screen.get_tab_by_position_mut(tab_position) {
                    Some(tab) => {
                        tab.name = clean_string_from_control_and_linebreak(
                            &String::from_utf8_lossy(&new_name),
                        );
                    },
                    None => {
                        log::error!("Failed to find tab at position: {}", tab_position);
                    },
                }
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::GoToTabWithId(tab_id, client_id, mut completion_tx) => {
                // fork addition: the miss is answered before a client is looked for, the way
                // `go-to-tab` answers one. Asking about the client first left an id nothing answers
                // to reported only while somebody was attached, so a script driving a detached
                // session got a silent success for a tab that was never there.
                //
                // Only asked once the tab list has settled - a pending tab already holds its id and
                // is about to answer to it, which is the same reason `go-to-tab` waits for it
                if pending_tab_ids.is_empty() && screen.get_tab_position_by_id(tab_id).is_none() {
                    log::error!("Tab with ID {} not found", tab_id);
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_error_message(format!("No tab with id {}", tab_id));
                    }
                    continue;
                }
                let client_id_to_switch = client_id
                    .and_then(|cid| {
                        if screen.active_tab_ids.contains_key(&cid) {
                            Some(cid)
                        } else {
                            screen.active_tab_ids.keys().next().copied()
                        }
                    })
                    .or_else(|| screen.active_tab_ids.keys().next().copied());

                if let Some(client_id) = client_id_to_switch {
                    // Get the position from the ID
                    if let Some(tab_position) = screen.get_tab_position_by_id(tab_id) {
                        let from = screen.tab_summary_for_client(client_id);
                        // switch_active_tab expects 0-based position
                        screen.switch_active_tab(tab_position, None, true, client_id)?;
                        screen.render(None)?;

                        screen
                            .tab_history
                            .entry(client_id)
                            .or_insert_with(Vec::new)
                            .push(tab_id);
                        let to = screen.tab_summary_for_client(client_id);
                        report_focus_switch(completion_tx.as_mut(), from, to);
                    } else {
                        log::error!("Tab with ID {} not found", tab_id);
                        if let Some(c) = completion_tx.as_mut() {
                            c.set_error_message(format!("No tab with id {}", tab_id));
                        }
                    }
                } else if let Some(c) = completion_tx.as_mut() {
                    // the tab is there and nothing is attached, so the whole of this command is a
                    // focus move with no focus to move. `go-to-tab-name` refuses in this state
                    // already; staying silent here exits 0 on a session that did not move
                    c.set_error_message(NO_CLIENT_TO_MOVE_TO_A_TAB_BY_ID.to_owned());
                }
            },
            ScreenInstruction::RenameTabWithId(tab_id, new_name, mut completion_tx) => {
                // Use get_tab_by_id_mut() helper method
                if let Some(tab) = screen.get_tab_by_id_mut(tab_id) {
                    tab.name = clean_string_from_control_and_linebreak(&String::from_utf8_lossy(
                        &new_name,
                    ));
                    screen.log_and_report_session_state()?;
                } else {
                    // an id no tab answers to is a miss, and the same one `close-tab --tab-id`
                    // and `undo-rename-tab --tab-id` report. Silence here reads as a rename that
                    // happened
                    log::error!("Failed to find tab with ID: {}", tab_id);
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_error_message(format!("No tab with id {}", tab_id));
                    }
                }
            },
            ScreenInstruction::CloseTabWithId(tab_id, mut completion_tx) => {
                match screen.get_tab_by_id(tab_id) {
                    Some(tab) => {
                        let closed = format!("{} {}", tab.id, tab.name);
                        screen.close_tab_by_id(tab_id).non_fatal();
                        if let Some(c) = completion_tx.as_mut() {
                            c.set_stdout_message(format!("closed: {}", closed));
                        }
                    },
                    None => {
                        log::error!("Failed to find tab with ID: {}", tab_id);
                        if let Some(c) = completion_tx.as_mut() {
                            c.set_error_message(format!("No tab with id {}", tab_id));
                        }
                    },
                }
            },
            ScreenInstruction::BreakPanesToTabWithId {
                pane_ids,
                tab_id,
                should_change_focus_to_target_tab,
                client_id,
                mut completion_tx,
            } => {
                let missing_panes = screen.panes_not_found(&pane_ids);
                // Verify tab exists
                if screen.get_tab_by_id(tab_id).is_none() {
                    log::error!("Tab with ID {} not found", tab_id);
                    // Don't set affected_tab_id, it will remain None to signal failure
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Tab with id {} not found", tab_id));
                    }
                } else if !missing_panes.is_empty() {
                    log::error!("Pane with id {:?} not found", missing_panes[0]);
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_exit_status(1);
                        c.set_error_message(format!(
                            "Pane with id {:?} not found",
                            missing_panes[0]
                        ));
                    }
                } else {
                    // break_multiple_panes_to_tab_with_index uses tab ID
                    screen.break_multiple_panes_to_tab_with_index(
                        pane_ids,
                        tab_id,
                        should_change_focus_to_target_tab,
                        client_id,
                    )?;
                    // Set affected tab ID (tab_id is the ID here)
                    completion_tx
                        .as_mut()
                        .map(|c| c.set_affected_tab_id(tab_id));
                    let pane_group = screen.get_client_pane_group(&client_id);
                    if !pane_group.is_empty() {
                        let _ = screen.bus.senders.send_to_background_jobs(
                            BackgroundJob::HighlightPanesWithMessage(
                                pane_group.iter().copied().collect(),
                                "BROKEN OUT".to_owned(),
                            ),
                        );
                    }
                    screen.clear_pane_group(&client_id);
                }
            },
            ScreenInstruction::RequestPluginPermissions(plugin_id, plugin_permission) => {
                let all_tabs = screen.get_tabs_mut();
                let found = all_tabs.values_mut().any(|tab| {
                    if tab.has_plugin(plugin_id) {
                        tab.request_plugin_permissions(plugin_id, Some(plugin_permission.clone()));
                        true
                    } else {
                        false
                    }
                });

                if found {
                    screen.report_popup_state_for_plugin(plugin_id);
                } else {
                    log::error!("PluginId '{}' not found - caching request", plugin_id);
                    pending_events_waiting_for_client.push(
                        ScreenInstruction::RequestPluginPermissions(plugin_id, plugin_permission),
                    );
                }
            },
            ScreenInstruction::BreakPane(default_shell, client_id, mut completion_tx) => {
                let default_layout = screen.default_layout.clone();
                let result = screen.break_pane(default_shell, default_layout, client_id);
                screen.handle_break_pane_result(result, &mut completion_tx);
            },
            ScreenInstruction::BreakPaneRight(client_id, mut completion_tx) => {
                let result = screen.break_pane_to_new_tab(Direction::Right, client_id);
                screen.handle_break_pane_result(result, &mut completion_tx);
            },
            ScreenInstruction::BreakPaneLeft(client_id, mut completion_tx) => {
                let result = screen.break_pane_to_new_tab(Direction::Left, client_id);
                screen.handle_break_pane_result(result, &mut completion_tx);
            },
            ScreenInstruction::UpdateSessionInfos(
                new_session_infos,
                resurrectable_sessions,
                requesting_plugin,
            ) => {
                screen.update_session_infos(
                    new_session_infos,
                    resurrectable_sessions,
                    requesting_plugin,
                )?;
            },
            ScreenInstruction::UpdateAvailableLayouts(layouts, errors) => {
                screen.update_available_layouts(layouts, errors);
            },
            ScreenInstruction::ReplacePane(
                new_pane_id,
                hold_for_command,
                pane_title,
                invoked_with,
                close_replaced_pane,
                client_id_tab_index_or_pane_id,
                mut completion_tx,
            ) => {
                completion_tx
                    .as_mut()
                    .map(|c| c.set_affected_pane_id(new_pane_id));
                screen.replace_pane(
                    new_pane_id,
                    hold_for_command,
                    invoked_with,
                    pane_title,
                    close_replaced_pane,
                    client_id_tab_index_or_pane_id,
                )?;
                screen.finish_pane_creation(
                    new_pane_id,
                    &mut completion_tx,
                    &mut pending_events_waiting_for_pane,
                );
                drop(completion_tx);

                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::SerializeLayoutForResurrection => {
                if screen.session_serialization {
                    screen.dump_layout_to_hd()?;
                }
            },
            ScreenInstruction::SaveSession(_client_id, completion_tx) => {
                let err_context = || "Failed to save session";

                screen.update_active_pane_ids();
                let pane_manifest = screen.generate_and_report_pane_state()?;
                let tab_infos = screen.generate_and_report_tab_state()?;

                #[cfg(not(test))]
                let (available_layouts, _layout_errors) = Layout::list_available_layouts(
                    screen.layout_dir.clone(),
                    &screen.default_layout_name,
                );
                #[cfg(test)]
                let available_layouts = vec![];

                let creation_time = {
                    // The socket is named by the stable session id, not the display name.
                    let sock_path =
                        zellij_utils::consts::session_id_socket_path(&screen.session_id);
                    std::fs::metadata(&sock_path)
                        .ok()
                        .and_then(|f| f.created().ok().or_else(|| f.modified().ok()))
                        .and_then(|d| d.elapsed().ok())
                        .map(|d| Duration::from_secs(d.as_secs()))
                        .unwrap_or_default()
                };
                let session_info = SessionInfo {
                    name: screen.session_name.clone(),
                    tabs: tab_infos,
                    panes: pane_manifest,
                    connected_clients: screen.active_tab_ids.keys().len(),
                    is_current_session: true,
                    available_layouts,
                    web_clients_allowed: screen.web_sharing.web_clients_allowed(),
                    web_client_count: screen
                        .connected_clients
                        .borrow()
                        .iter()
                        .filter(|(_client_id, is_web_client)| **is_web_client)
                        .count(),
                    plugins: Default::default(),
                    tab_history: screen.tab_history.clone(),
                    pane_history: screen
                        .pane_history
                        .iter()
                        .map(|(k, v)| (*k, v.iter().map(|v| (*v).into()).collect()))
                        .collect(),
                    creation_time,
                    attention_muted: screen.attention.session_is_muted(),
                };

                let session_layout_metadata = if screen.session_serialization {
                    screen.get_layout_metadata(Some(screen.default_shell.clone()), None)
                } else {
                    // Create empty metadata if serialization is disabled
                    SessionLayoutMetadata::new(screen.default_layout.clone())
                };

                screen
                    .bus
                    .senders
                    .send_to_pty(PtyInstruction::SaveSessionToDisk {
                        session_name: screen.session_name.clone(),
                        session_info,
                        session_layout_metadata,
                        completion_tx,
                    })
                    .with_context(err_context)?;
            },
            ScreenInstruction::RenameSession(name, client_id, _completion_tx) => {
                if let Err(error_text) = screen.rename_session(name)? {
                    log::error!("{}", error_text);
                    if let Some(os_input) = &mut screen.bus.os_input {
                        let _ = os_input.send_to_client(
                            client_id,
                            ServerToClientMsg::LogError {
                                lines: vec![error_text],
                            },
                        );
                    }
                }
            },
            ScreenInstruction::UpdateSessionNameDraft(input, client_id, _completion_tx) => {
                screen.update_session_name_draft(input, client_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::UndoRenameSession(client_id, _completion_tx) => {
                screen.undo_session_rename(client_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::Reconfigure {
                client_id,
                keybinds,
                default_mode,
                theme,
                host_theme_dark,
                host_theme_light,
                explicit_theme_hue,
                simplified_ui,
                default_shell,
                pane_frame_style,
                copy_to_clipboard,
                copy_command,
                copy_on_select,
                auto_layout,
                rounded_corners,
                hide_session_name,
                border_style,
                floating_border_style,
                stacked_resize,
                stacked_pane_list,
                default_editor,
                advanced_mouse_actions,
                mouse_scroll_resize,
                scroll_mode_sync,
                mouse_hover_effects,
                mouse_hover_tips,
                visual_bell,
                bell_clear_delay_ms,
                focus_follows_mouse,
                mouse_click_through,
                context_menu_enabled,
                osc133_command_selection,
                word_separators,
                host_notification_protocol,
                nested_session_handling,
                dangerously_enable_paste_buffer_read,
                default_floating_size,
                input_while_scrolled,
                command_pane_on_clean_exit,
            } => {
                screen.update_context_menu_enabled(context_menu_enabled);
                screen.host_theme_dark_styling = host_theme_dark;
                screen.host_theme_light_styling = host_theme_light;
                screen
                    .reconfigure(
                        keybinds,
                        default_mode,
                        theme,
                        simplified_ui,
                        default_shell,
                        pane_frame_style,
                        copy_command,
                        copy_to_clipboard,
                        copy_on_select,
                        auto_layout,
                        rounded_corners,
                        hide_session_name,
                        border_style,
                        floating_border_style,
                        stacked_resize,
                        stacked_pane_list,
                        default_editor,
                        advanced_mouse_actions,
                        mouse_scroll_resize,
                        scroll_mode_sync,
                        mouse_hover_effects,
                        mouse_hover_tips,
                        visual_bell,
                        bell_clear_delay_ms,
                        focus_follows_mouse,
                        mouse_click_through,
                        osc133_command_selection,
                        word_separators,
                        host_notification_protocol,
                        nested_session_handling,
                        dangerously_enable_paste_buffer_read,
                        default_floating_size,
                        input_while_scrolled,
                        command_pane_on_clean_exit,
                        client_id,
                    )
                    .non_fatal();
                if explicit_theme_hue != screen.configured_explicit_theme_hue {
                    screen
                        .apply_configured_explicit_theme_hue(explicit_theme_hue)
                        .non_fatal();
                } else {
                    screen.reapply_effective_theme_mode().non_fatal();
                }
                screen.resolve_default_theme_mode().non_fatal();
            },
            ScreenInstruction::RerunCommandPane(terminal_pane_id, completion_tx) => {
                if screen.rerun_command_pane_with_id(terminal_pane_id, completion_tx) {
                    screen.log_and_report_session_state().non_fatal();
                }
            },
            ScreenInstruction::ResizePaneWithId(resize, pane_id) => {
                screen.resize_pane_with_id(resize, pane_id)
            },
            ScreenInstruction::EditScrollbackForPaneWithId(pane_id, completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut completion_tx = completion_tx;
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.edit_scrollback_for_pane_with_id(pane_id, completion_tx.take())
                            .non_fatal();
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::WriteToPaneId(bytes, pane_id, mut completion) => {
                let mut should_update_ui = false;
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        if tab.is_pane_requesting_permissions(pane_id) {
                            break;
                        }
                        should_update_ui = ui_update_needed(
                            tab.write_to_pane_id(&None, bytes, false, pane_id, None, None),
                        );
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = completion {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.render(None)?;
                if should_update_ui {
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::Paste(bytes, pane_id, client_id, _completion) => {
                let mut should_update_ui = false;
                match pane_id {
                    Some(pane_id) => {
                        let all_tabs = screen.get_tabs_mut();
                        let mut completion = _completion;
                        let mut found = false;
                        for tab in all_tabs.values_mut() {
                            if tab.has_pane_with_pid(&pane_id) {
                                should_update_ui = ui_update_needed(tab.paste_to_pane_id(
                                    bytes,
                                    pane_id,
                                    completion.take(),
                                ));
                                found = true;
                                break;
                            }
                        }
                        if !found {
                            log::error!("Pane with id {:?} not found", pane_id);
                            if let Some(ref mut c) = completion {
                                c.set_exit_status(1);
                                c.set_error_message(format!(
                                    "Pane with id {:?} not found",
                                    pane_id
                                ));
                            }
                        }
                    },
                    None => {
                        screen.release_live_view_if_unreachable(client_id);
                        active_tab_and_connected_client_id!(
                            screen,
                            client_id,
                            |tab: &mut Tab, _client_id: ClientId| {
                                should_update_ui = ui_update_needed(tab.paste_to_active_terminal(
                                    bytes,
                                    client_id,
                                    _completion,
                                ));
                            }
                        );
                    },
                }
                screen.render(None)?;
                if should_update_ui {
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::SetPaneColor(pane_id, fg, bg, _completion) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.set_pane_color(pane_id, fg, bg).non_fatal();
                        break;
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::WriteKeyToPaneId(
                key_with_modifier,
                bytes,
                is_kitty,
                pane_id,
                _completion,
            ) => {
                let mut should_update_ui = false;
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        if tab.is_pane_requesting_permissions(pane_id) {
                            break;
                        }
                        let write_result = tab.write_to_pane_id(
                            &key_with_modifier,
                            bytes,
                            is_kitty,
                            pane_id,
                            None, // client_id not needed for targeted write
                            None, // completion handled by instruction
                        );
                        should_update_ui = ui_update_needed(write_result);
                        break;
                    }
                }
                screen.render(None)?;
                if should_update_ui {
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::CopyTextToClipboard(text, plugin_id) => {
                let plugin_pane_id = PaneId::Plugin(plugin_id);
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&plugin_pane_id) {
                        tab.copy_text_to_clipboard(&text)
                            .with_context(|| {
                                format!(
                                    "failed to copy text to clipboard from plugin {}",
                                    plugin_id
                                )
                            })
                            .non_fatal();
                        break;
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::MovePaneWithPaneId(pane_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.move_pane(pane_id);
                        break;
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::MovePaneWithPaneIdInDirection(pane_id, direction) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        match direction {
                            Direction::Down => tab.move_pane_down(pane_id),
                            Direction::Up => tab.move_pane_up(pane_id),
                            Direction::Left => tab.move_pane_left(pane_id),
                            Direction::Right => tab.move_pane_right(pane_id),
                        }
                        break;
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::ClearScreenForPaneId(pane_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.clear_screen_for_pane_id(pane_id);
                        break;
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::ScrollUpInPaneId(pane_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        if let PaneId::Terminal(terminal_pane_id) = pane_id {
                            tab.scroll_terminal_up(terminal_pane_id)?;
                        } else {
                            // this is because to do this with plugins, we need the client_id -
                            // which we do not have (yet?) in this context...
                            log::error!(
                                "Currently only terminal panes are supported for scrolling up"
                            );
                        }
                        break;
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::ScrollDownInPaneId(pane_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        if let PaneId::Terminal(terminal_pane_id) = pane_id {
                            tab.scroll_terminal_down(terminal_pane_id)?;
                        } else {
                            // this is because to do this with plugins, we need the client_id -
                            // which we do not have (yet?) in this context...
                            log::error!(
                                "Currently only terminal panes are supported for scrolling down"
                            );
                        }
                        break;
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::ScrollToTopInPaneId(pane_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        if let PaneId::Terminal(terminal_pane_id) = pane_id {
                            tab.scroll_terminal_to_top(terminal_pane_id);
                        } else {
                            // this is because to do this with plugins, we need the client_id -
                            // which we do not have (yet?) in this context...
                            log::error!(
                                "Currently only terminal panes are supported for scrolling to top"
                            );
                        }
                        break;
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::ScrollToBottomInPaneId(pane_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        if let PaneId::Terminal(terminal_pane_id) = pane_id {
                            tab.scroll_terminal_to_bottom(terminal_pane_id);
                        } else {
                            // this is because to do this with plugins, we need the client_id -
                            // which we do not have (yet?) in this context...
                            log::error!("Currently only terminal panes are supported for scrolling to bottom");
                        }
                        break;
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::PageScrollUpInPaneId(pane_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        if let PaneId::Terminal(terminal_pane_id) = pane_id {
                            tab.scroll_terminal_page_up(terminal_pane_id);
                        } else {
                            // this is because to do this with plugins, we need the client_id -
                            // which we do not have (yet?) in this context...
                            log::error!(
                                "Currently only terminal panes are supported for scrolling"
                            );
                        }
                        break;
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::PageScrollDownInPaneId(pane_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        if let PaneId::Terminal(terminal_pane_id) = pane_id {
                            tab.scroll_terminal_page_down(terminal_pane_id);
                        } else {
                            // this is because to do this with plugins, we need the client_id -
                            // which we do not have (yet?) in this context...
                            log::error!(
                                "Currently only terminal panes are supported for scrolling"
                            );
                        }
                        break;
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::TogglePaneIdFullscreen(pane_id) => {
                let mut found = false;
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.toggle_pane_fullscreen(pane_id);
                        found = true;
                        break;
                    }
                }
                screen.render(None)?;
                if found {
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::SetMobileRenderPreferences {
                client_id,
                single_pane,
                fit,
            } => {
                screen.set_mobile_render_preferences(client_id, single_pane, fit)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::TogglePaneEmbedOrEjectForPaneId(pane_id) => {
                let mut found = false;
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.toggle_pane_embed_or_floating_for_pane_id(pane_id, None)
                            .non_fatal();
                        found = true;
                        break;
                    }
                }
                screen.render(None)?;
                if found {
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::MovePaneBetweenLayersForPaneId(pane_id, client_id) => {
                let mut found = false;
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.move_pane_between_layers(pane_id, client_id).non_fatal();
                        found = true;
                        break;
                    }
                }
                screen.render(None)?;
                if found {
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::CloseTabWithIndex(tab_index) => {
                // tab_index here means display position (0-based) per API convention
                // Must map to stable ID for close_tab_by_id()

                if let Some(tab_id) = screen.get_tab_id_at_position(tab_index) {
                    screen.close_tab_by_id(tab_id).non_fatal();
                } else {
                    log::error!("Failed to find tab at position: {}", tab_index);
                }
            },
            ScreenInstruction::BreakPanesToNewTab {
                pane_ids,
                default_shell,
                should_change_focus_to_new_tab,
                new_tab_name,
                client_id,
                mut completion_tx,
            } => {
                let missing_panes = screen.panes_not_found(&pane_ids);
                if !missing_panes.is_empty() {
                    // fork: no new tab, an empty one is worse than nothing
                    log::error!("Pane with id {:?} not found", missing_panes[0]);
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_exit_status(1);
                        c.set_error_message(format!(
                            "Pane with id {:?} not found",
                            missing_panes[0]
                        ));
                    }
                    continue;
                }
                match screen.break_multiple_panes_to_new_tab(
                    pane_ids,
                    default_shell,
                    should_change_focus_to_new_tab,
                    new_tab_name,
                    client_id,
                ) {
                    Ok(tab_id) => {
                        completion_tx
                            .as_mut()
                            .map(|c| c.set_affected_tab_id(tab_id));
                    },
                    Err(e) => {
                        let error_message = format!("Failed to break panes to a new tab: {}", e);
                        Err::<(), _>(e).non_fatal();
                        if let Some(completion_tx) = completion_tx.as_mut() {
                            completion_tx.set_exit_status(1);
                            completion_tx.set_error_message(error_message);
                        }
                    },
                }
                // TODO: is this a race?
                let pane_group = screen.get_client_pane_group(&client_id);
                if !pane_group.is_empty() {
                    let _ = screen.bus.senders.send_to_background_jobs(
                        BackgroundJob::HighlightPanesWithMessage(
                            pane_group.iter().copied().collect(),
                            "BROKEN OUT".to_owned(),
                        ),
                    );
                }
                screen.clear_pane_group(&client_id);
            },
            ScreenInstruction::BreakPanesToTabWithIndex {
                pane_ids,
                tab_index,
                should_change_focus_to_new_tab,
                client_id,
                mut completion_tx,
            } => {
                let missing_panes = screen.panes_not_found(&pane_ids);
                if !missing_panes.is_empty() {
                    // no move: a partial break is worse than nothing
                    log::error!("Pane with id {:?} not found", missing_panes[0]);
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_exit_status(1);
                        c.set_error_message(format!(
                            "Pane with id {:?} not found",
                            missing_panes[0]
                        ));
                    }
                    continue;
                }
                // tab_index is the target tab ID
                screen.break_multiple_panes_to_tab_with_index(
                    pane_ids,
                    tab_index,
                    should_change_focus_to_new_tab,
                    client_id,
                )?;
                // Set affected tab ID (tab_index is the ID here)
                completion_tx
                    .as_mut()
                    .map(|c| c.set_affected_tab_id(tab_index));
                let pane_group = screen.get_client_pane_group(&client_id);
                if !pane_group.is_empty() {
                    let _ = screen.bus.senders.send_to_background_jobs(
                        BackgroundJob::HighlightPanesWithMessage(
                            pane_group.iter().copied().collect(),
                            "BROKEN OUT".to_owned(),
                        ),
                    );
                }
                screen.clear_pane_group(&client_id);
            },
            ScreenInstruction::TogglePanePinned(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.toggle_pane_pinned(client_id);
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::SetFloatingPanePinned(pane_id, should_be_pinned) => {
                screen.set_floating_pane_pinned(pane_id, should_be_pinned);
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::StackPanes(
                pane_ids_to_stack,
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                if let Some(last_pane_id) = screen.stack_panes(pane_ids_to_stack) {
                    let _ = screen.focus_pane_with_id(last_pane_id, false, false, client_id);
                    let _ = screen.render(None);
                    let pane_group = screen.get_client_pane_group(&client_id);
                    if !pane_group.is_empty() {
                        let _ = screen.bus.senders.send_to_background_jobs(
                            BackgroundJob::HighlightPanesWithMessage(
                                pane_group.iter().copied().collect(),
                                "STACKED".to_owned(),
                            ),
                        );
                    }
                    screen.clear_pane_group(&client_id);
                    screen.log_and_report_session_state().non_fatal();
                }
            },
            ScreenInstruction::ChangeFloatingPanesCoordinates(
                pane_ids_and_coordinates,
                float_tiled_panes,
                mut completion_tx,
            ) => {
                let failed_pane_ids = screen
                    .change_floating_panes_coordinates(pane_ids_and_coordinates, float_tiled_panes);
                if !failed_pane_ids.is_empty() {
                    if let Some(completion_tx) = completion_tx.as_mut() {
                        completion_tx.set_exit_status(1);
                        completion_tx.set_error_message(format!(
                            "Failed to change the coordinates of panes: {:?}",
                            failed_pane_ids
                        ));
                    }
                }
                drop(completion_tx);
                let _ = screen.render(None);
                screen.log_and_report_session_state().non_fatal();
            },
            ScreenInstruction::TogglePaneBorderless(pane_id, mut completion_tx) => {
                // an id no live pane answers to is a miss, not a silent no-op - the same answer
                // `toggle-pane-pinned` and `toggle-pane-embed-or-floating` give
                if !screen
                    .tabs
                    .values()
                    .any(|tab| tab.has_pane_with_pid(&pane_id))
                {
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_error_message(format!(
                            "No pane answers to '{}'",
                            screen.pane_summary(pane_id)
                        ));
                    }
                    continue;
                }
                screen.toggle_pane_borderless(pane_id);
                let _ = screen.render(None);
            },
            ScreenInstruction::SetPaneBorderless(pane_id, borderless, _completion_tx) => {
                screen.set_pane_borderless(pane_id, borderless);
                let _ = screen.render(None);
            },
            ScreenInstruction::SetPaneBorderStyle(pane_id, border_style, mut completion_tx) => {
                if !screen.set_pane_border_style(pane_id, border_style) {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                let _ = screen.render(None);
            },
            ScreenInstruction::GroupAndUngroupPanes(
                pane_ids_to_group,
                pane_ids_to_ungroup,
                for_all_clients,
                client_id,
            ) => {
                screen.group_and_ungroup_panes(
                    pane_ids_to_group,
                    pane_ids_to_ungroup,
                    for_all_clients,
                    client_id,
                );
                let _ = screen.log_and_report_session_state();
            },
            ScreenInstruction::TogglePaneInGroup(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.toggle_pane_in_group(client_id).non_fatal();
            },
            ScreenInstruction::ToggleGroupMarking(
                client_id,
                _completion_tx, // the action ends here, dropping this will release anything
                                // waiting for it
            ) => {
                screen.toggle_group_marking(client_id).non_fatal();
            },
            ScreenInstruction::SessionSharingStatusChange(web_sharing) => {
                if web_sharing {
                    screen.web_sharing = WebSharing::On;
                } else {
                    screen.web_sharing = WebSharing::Off;
                }

                for tab in screen.tabs.values_mut() {
                    tab.update_web_sharing(screen.web_sharing);
                }
                let _ = screen.log_and_report_session_state();
                let _ = screen.render(None);
            },
            ScreenInstruction::HighlightAndUnhighlightPanes(
                pane_ids_to_highlight,
                pane_ids_to_unhighlight,
                client_id,
            ) => {
                {
                    let all_tabs = screen.get_tabs_mut();
                    for pane_id in pane_ids_to_highlight {
                        for tab in all_tabs.values_mut() {
                            if tab.has_pane_with_pid(&pane_id) {
                                tab.add_highlight_pane_frame_color_override(
                                    pane_id,
                                    None,
                                    Some(client_id),
                                );
                            }
                        }
                    }
                    for pane_id in pane_ids_to_unhighlight {
                        for tab in all_tabs.values_mut() {
                            if tab.has_pane_with_pid(&pane_id) {
                                tab.clear_pane_frame_color_override(pane_id, Some(client_id));
                            }
                        }
                    }
                    screen.render(None)?;
                }
                let _ = screen.log_and_report_session_state();
            },
            ScreenInstruction::FloatMultiplePanes(pane_ids_to_float, client_id) => {
                {
                    let all_tabs = screen.get_tabs_mut();
                    let mut ejected_panes_in_group = vec![];
                    for pane_id in pane_ids_to_float {
                        for tab in all_tabs.values_mut() {
                            if tab.has_pane_with_pid(&pane_id) {
                                if !tab.pane_id_is_floating(&pane_id) {
                                    ejected_panes_in_group.push(pane_id);
                                    tab.toggle_pane_embed_or_floating_for_pane_id(
                                        pane_id,
                                        Some(client_id),
                                    )
                                    .non_fatal();
                                }
                                tab.show_floating_panes();
                            }
                        }
                    }
                    screen.render(None)?;
                    if !ejected_panes_in_group.is_empty() {
                        let _ = screen.bus.senders.send_to_background_jobs(
                            BackgroundJob::HighlightPanesWithMessage(
                                ejected_panes_in_group,
                                "EJECTED".to_owned(),
                            ),
                        );
                    }
                }
                let _ = screen.log_and_report_session_state();
            },
            ScreenInstruction::EmbedMultiplePanes(pane_ids_to_float, client_id) => {
                {
                    let all_tabs = screen.get_tabs_mut();
                    let mut embedded_panes_in_group = vec![];
                    for pane_id in pane_ids_to_float {
                        for tab in all_tabs.values_mut() {
                            if tab.has_pane_with_pid(&pane_id) {
                                if tab.pane_id_is_floating(&pane_id) {
                                    embedded_panes_in_group.push(pane_id);
                                    tab.toggle_pane_embed_or_floating_for_pane_id(
                                        pane_id,
                                        Some(client_id),
                                    )
                                    .non_fatal();
                                }
                                tab.hide_floating_panes();
                            }
                        }
                    }
                    screen.render(None)?;
                    if !embedded_panes_in_group.is_empty() {
                        let _ = screen.bus.senders.send_to_background_jobs(
                            BackgroundJob::HighlightPanesWithMessage(
                                embedded_panes_in_group,
                                "EMBEDDED".to_owned(),
                            ),
                        );
                    }
                }
                let _ = screen.log_and_report_session_state();
            },
            ScreenInstruction::InterceptKeyPresses(plugin_id, client_id) => {
                keybind_intercepts.insert(client_id, plugin_id);
            },
            ScreenInstruction::TogglePaneIdInGroup(pane_id, client_id, _completion_tx) => {
                screen.toggle_pane_id_in_group(pane_id, &client_id);
                screen.log_and_report_session_state().non_fatal();
                screen.render(None)?;
            },
            ScreenInstruction::StartRenamePaneWithPaneId(pane_id, client_id) => {
                screen.start_rename_pane_with_pane_id(pane_id, client_id);
                screen.render(None)?;
            },
            ScreenInstruction::StartRenameTabWithTabId(tab_id, client_id) => {
                screen.start_rename_tab_with_tab_id(tab_id, client_id);
                screen.render(None)?;
            },
            ScreenInstruction::OpenContextMenuFromPlugin {
                plugin_id,
                client_id,
                target,
                line,
                column,
            } => {
                screen.open_context_menu_from_plugin(plugin_id, client_id, target, line, column);
            },
            ScreenInstruction::OpenSessionCard(client_id, away_since_ms) => {
                match away_since_ms {
                    Some(away_since_ms) => {
                        screen
                            .pending_session_card_away_since
                            .insert(client_id, away_since_ms);
                    },
                    None => {
                        screen.pending_session_card_away_since.remove(&client_id);
                    },
                }
                screen.open_session_card(client_id);
            },
            ScreenInstruction::TerminalInputSubmitted(client_id) => {
                screen.terminal_input_submitted(client_id);
            },
            ScreenInstruction::TerminalEscapePressed(client_id) => {
                screen.terminal_escape_pressed(client_id);
            },
            ScreenInstruction::ToggleSessionCard(client_id, _completion_tx) => {
                screen.toggle_session_card(client_id);
            },
            ScreenInstruction::WaitForPaneExit(pane_id, waiter) => {
                screen.wait_for_pane_exit(pane_id, waiter);
            },
            ScreenInstruction::SetPopupFocused { plugin_id, focused } => {
                screen.set_popup_focused(plugin_id, focused);
            },
            ScreenInstruction::PopupToFloatingPane {
                plugin_id,
                coordinates,
            } => {
                screen.popup_to_floating_pane(plugin_id, coordinates);
            },
            ScreenInstruction::ShowSwapLayoutNotification(client_id) => {
                screen.show_swap_layout_notification(client_id);
            },
            ScreenInstruction::SetSwapLayoutNotification(enabled) => {
                screen.swap_layout_notification = enabled;
            },
            ScreenInstruction::ToggleBars(bars, client_id, _completion_tx) => {
                screen.toggle_bars(&bars, client_id);
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::HideBars(bars, client_id, _completion_tx) => {
                screen.hide_bars(&bars, client_id);
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ShowBars(_client_id, _completion_tx) => {
                screen.show_bars();
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::HideBarByPaneId(pane_id, client_id, _completion_tx) => {
                screen.hide_bar_by_pane_id(pane_id, client_id);
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::SetHiddenBarsNotification(enabled) => {
                screen.hidden_bars_notification = enabled;
            },
            ScreenInstruction::SetPaneFrameHandle(shown) => {
                if shown != crate::ui::pane_contents_and_ui::frame_handle_shown() {
                    crate::ui::pane_contents_and_ui::set_frame_handle_shown(shown);
                    screen.render(None)?;
                }
            },
            ScreenInstruction::SetInputGuard {
                guard_ms,
                typing,
                wait_idle_ms,
                wait_max_ms,
            } => {
                if let Ok(mut guards) = screen.input_guards.lock() {
                    guards.configure(guard_ms, typing);
                    guards.configure_focus_wait(wait_idle_ms, wait_max_ms);
                }
                if screen.sync_input_guard_markers() {
                    screen.render(None)?;
                }
            },
            ScreenInstruction::InputGuardSnapshot(token) => {
                let spots = screen.input_guard_spots();
                let now = std::time::Instant::now();
                // a bracket whose end never came is forgotten
                screen.input_guard_snapshots.retain(|_, (taken, _)| {
                    now.saturating_duration_since(*taken) <= crate::input_guard::AGENT_CALL_WINDOW
                });
                screen.input_guard_snapshots.insert(token, (now, spots));
            },
            ScreenInstruction::InputGuardArm(token) => {
                if screen.arm_input_guards(token) {
                    screen.render(None)?;
                }
            },
            ScreenInstruction::InputGuardTick => {
                if screen.sync_input_guard_markers() {
                    screen.render(None)?;
                }
                let still_held = screen
                    .input_guards
                    .lock()
                    .map(|guards| guards.any_active(std::time::Instant::now()))
                    .unwrap_or(false);
                if !still_held {
                    screen
                        .input_guard_ticking
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                }
            },
            ScreenInstruction::PersonWrite(..) => {
                // turned into a `WriteCharacter` or handled where it is received
            },
            ScreenInstruction::SetAgentMailTimings {
                quiet_ms,
                startup_ms,
            } => {
                screen.agent_mail_quiet_ms = quiet_ms;
                screen.agent_mail_startup_ms = startup_ms;
            },
            ScreenInstruction::SetModeHintsWhenBarsHidden(enabled) => {
                screen.mode_hints_when_bars_hidden = enabled;
                screen.update_mode_hints_for_all_clients();
                screen.render(None)?;
            },
            ScreenInstruction::SetGraphemeClusters(enabled) => {
                screen.update_grapheme_clusters(enabled);
            },
            ScreenInstruction::SetOnQuit(on_quit) => {
                screen.on_quit = on_quit;
            },
            ScreenInstruction::GetSessionPreview {
                tab_index,
                pane_id,
                anchor,
                response_channel,
            } => {
                let preview = screen.session_preview(tab_index, pane_id, anchor);
                let _ = response_channel.send(preview);
            },
            ScreenInstruction::GetSessionAttention {
                include_command_text,
                response_channel,
            } => {
                let attention = screen.session_attention();
                let attention = if include_command_text {
                    attention
                } else {
                    attention.without_command_text()
                };
                let _ = response_channel.send(attention);
            },
            ScreenInstruction::GlobalAttentionUpdate(global) => {
                screen.set_global_attention(global);
            },
            ScreenInstruction::ClientSessionHistory {
                client_id,
                history,
                arrival,
                arrived_from,
            } => {
                screen.set_client_session_history(client_id, history, arrival, arrived_from);
            },
            ScreenInstruction::UpdateClientSessionHistory { client_id, history } => {
                screen.update_client_session_history(client_id, history);
            },
            ScreenInstruction::GoToNextAttention(client_id, mut completion) => {
                if screen.go_to_next_attention(client_id) {
                    screen.log_and_report_session_state().non_fatal();
                } else {
                    completion.as_mut().map(|c| {
                        c.set_error_message("Nothing needs attention".to_owned());
                        c.set_exit_status(2)
                    });
                }
            },
            ScreenInstruction::MarkPaneSeen {
                session,
                pane_id,
                client_id,
                mut completion,
            } => {
                if !screen.mark_pane_seen(session, pane_id, client_id) {
                    completion.as_mut().map(|c| {
                        c.set_error_message("Pane not found".to_owned());
                        c.set_exit_status(2)
                    });
                }
            },
            ScreenInstruction::MarkAllSeen {
                session,
                this_session,
                completion: _completion,
            } => {
                screen.mark_all_seen(session, this_session);
            },
            ScreenInstruction::SessionPaneCommand {
                session_name,
                command,
                client_id,
                mut completion,
            } => {
                if !screen.session_pane_command(session_name, command, client_id) {
                    completion.as_mut().map(|c| {
                        c.set_error_message("Pane not found".to_owned());
                        c.set_exit_status(2)
                    });
                }
            },
            ScreenInstruction::OpenPluginPopup {
                requesting_plugin_id,
                client_id,
                run_plugin_or_alias,
                line,
                column,
                width,
                height,
                options,
            } => {
                screen.open_plugin_popup_for_plugin(
                    requesting_plugin_id,
                    client_id,
                    run_plugin_or_alias,
                    line,
                    column,
                    width,
                    height,
                    options,
                );
            },
            ScreenInstruction::AddPopup {
                plugin_id,
                client_id,
                tab_id,
                run_plugin_or_alias,
                placement,
                behavior,
                width,
                height,
                anchor_pane,
            } => {
                screen.add_popup(
                    plugin_id,
                    client_id,
                    tab_id,
                    run_plugin_or_alias,
                    placement,
                    behavior,
                    width,
                    height,
                    anchor_pane,
                )?;
                if let Some(loading_indication) = plugin_loading_message_cache.remove(&plugin_id) {
                    screen.update_plugin_loading_stage(plugin_id, loading_indication);
                    screen.render(None)?;
                }
            },
            ScreenInstruction::OpenPipePopup {
                pipe_id,
                run_plugin_or_alias,
                caller_pane_id,
                placement,
                focused,
                capture_all_keys,
                outside_click,
            } => {
                screen.open_pipe_popup(
                    pipe_id,
                    run_plugin_or_alias,
                    caller_pane_id,
                    placement,
                    focused,
                    capture_all_keys,
                    outside_click,
                );
            },
            ScreenInstruction::OpenPromptPopup {
                caller,
                owner_client_id,
                caller_pane_id,
                run_plugin_or_alias,
                placement,
                focused,
                capture_all_keys,
                outside_click,
            } => {
                screen.open_prompt_popup(
                    caller,
                    owner_client_id,
                    caller_pane_id,
                    run_plugin_or_alias,
                    placement,
                    focused,
                    capture_all_keys,
                    outside_click,
                );
            },
            ScreenInstruction::CloseTopPopup(client_id) => {
                if screen.close_top_popup_for_client(client_id) {
                    screen.render(None)?;
                }
            },
            ScreenInstruction::ScrollPopup(client_id, scroll) => {
                screen.scroll_popup(client_id, scroll);
            },
            ScreenInstruction::DismissInfoPopups(client_id, _completion_tx) => {
                if screen.dismiss_info_popups(client_id) {
                    screen.render(None)?;
                }
            },
            ScreenInstruction::OpenContextMenu(client_id, _completion_tx) => {
                screen.open_context_menu_for_focused_pane(client_id);
            },
            ScreenInstruction::SetPopupSize {
                plugin_id,
                width,
                height,
            } => {
                screen.set_popup_size(plugin_id, width, height)?;
            },
            ScreenInstruction::RevealPopup(plugin_id) => {
                screen.reveal_popup(plugin_id)?;
            },
            ScreenInstruction::UpdateContextMenuConfig(client_id, context_menu_config) => {
                screen.update_context_menu_config(client_id, context_menu_config);
            },
            ScreenInstruction::UpdateMousebinds(client_id, mousebinds) => {
                screen.client_mousebinds.insert(client_id, mousebinds);
            },
            ScreenInstruction::GetContextMenuItemActions {
                plugin_id,
                client_id,
                index,
                response_channel,
            } => {
                let actions = screen.context_menu_item_actions(plugin_id, client_id, index);
                let _ = response_channel.send(actions);
            },
            ScreenInstruction::ClearKeyPressesIntercepts(client_id) => {
                keybind_intercepts.remove(&client_id);
            },
            ScreenInstruction::ReplacePaneWithExistingPane(
                old_pane_id,
                new_pane_id,
                suppress_replaced_pane,
                completion_tx,
            ) => screen.replace_pane_with_existing_pane(
                old_pane_id,
                new_pane_id,
                suppress_replaced_pane,
                completion_tx,
            ),
            ScreenInstruction::AddWatcherClient(client_id, size) => {
                screen
                    .add_watcher_client(client_id)
                    .context("failed to add watcher client")?;
                screen.set_watcher_size(client_id, size);
                screen.render(None)?;
            },
            ScreenInstruction::RemoveWatcherClient(client_id) => {
                screen.remove_watcher_client(client_id);
            },
            ScreenInstruction::SetFollowedClient(client_id) => {
                screen
                    .set_followed_client(client_id)
                    .context("failed to set followed client")?;
            },
            ScreenInstruction::WatcherTerminalResize(client_id, size) => {
                screen.set_watcher_size(client_id, size);
                screen.render(None)?;
            },
            ScreenInstruction::ClearMouseHelpText(client_id) => {
                if let Ok(tab) = screen.get_active_tab_mut(client_id) {
                    tab.clear_mouse_help_text(client_id);
                    screen.render(None)?;
                }
            },
            ScreenInstruction::SetPluginRegexHighlights {
                pane_id,
                plugin_id,
                highlights,
            } => {
                let style = screen.style.clone();
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.set_plugin_regex_highlights_for_pane(
                            pane_id, plugin_id, highlights, &style,
                        );
                        break;
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::ClearPluginHighlights { pane_id, plugin_id } => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.clear_plugin_highlights_for_pane(pane_id, plugin_id);
                        break;
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::ClearAllPluginHighlights(plugin_id) => {
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    tab.clear_all_plugin_highlights(plugin_id);
                }
                screen.render(None)?;
            },
            ScreenInstruction::DesktopNotificationResponse(raw_bytes, client_id) => {
                if let Some(response) = denormalize_notification_response(&raw_bytes) {
                    let pane_id = PaneId::Terminal(response.terminal_id);
                    if response.forward_to_pane {
                        let all_tabs = screen.get_tabs_mut();
                        for tab in all_tabs.values_mut() {
                            if tab.has_pane_with_pid(&pane_id) {
                                tab.write_to_pane_id(
                                    &None,
                                    response.bytes,
                                    false,
                                    pane_id,
                                    None,
                                    None,
                                )
                                .non_fatal();
                                break;
                            }
                        }
                    }
                    if response.focus_pane {
                        screen
                            .focus_pane_with_id(pane_id, false, false, client_id)
                            .non_fatal();
                    }
                    screen.render(None)?;
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::SubscribeToPaneRenders {
                client_id,
                pane_ids,
                scrollback,
                ansi,
            } => {
                screen.subscribe_to_pane_renders(client_id, pane_ids, scrollback, ansi);
            },
            ScreenInstruction::NotifyPaneClosedToSubscribers { pane_id } => {
                screen.notify_pane_closed_to_subscribers(pane_id);
            },
            ScreenInstruction::SubscribeToEvents { client_id, filter } => {
                screen.subscribe_to_events(client_id, filter);
            },
            ScreenInstruction::NotifyEventSubscribers(event) => {
                screen.notify_event_subscribers(event);
            },
            ScreenInstruction::MirrorAttach {
                subscriber_id,
                attach,
                outbox,
            } => {
                screen.mirror_attach(subscriber_id, attach, outbox);
            },
            ScreenInstruction::MirrorInput {
                subscriber_id,
                input,
            } => {
                screen.mirror_input(subscriber_id, input);
            },
            ScreenInstruction::MirrorResize {
                subscriber_id,
                size,
                focused,
                resize_allowed,
            } => {
                screen.mirror_resize(subscriber_id, size, focused, resize_allowed);
            },
            ScreenInstruction::MirrorFrameAck { subscriber_id, seq } => {
                screen.mirror_frame_ack(subscriber_id, seq);
            },
            ScreenInstruction::MirrorDetach { subscriber_id } => {
                screen.mirror_detach(subscriber_id);
            },
            ScreenInstruction::MirrorPark { subscriber_id } => {
                screen.mirror_park(subscriber_id);
            },
            ScreenInstruction::MirrorUnpark {
                subscriber_id,
                resize_allowed,
            } => {
                screen.mirror_unpark(subscriber_id, resize_allowed);
            },
            ScreenInstruction::ToggleMirrorResize(client_id, completion) => {
                screen.toggle_live_view_resize(client_id, completion);
            },
            ScreenInstruction::SetMirrorResizesSourcePane(resizes_source_pane) => {
                screen.set_mirror_resizes_source_pane(resizes_source_pane);
            },
            ScreenInstruction::MirrorTick => {
                screen.mirror_tick();
            },
            ScreenInstruction::MirrorTransportEvent {
                view_id,
                generation,
                event,
            } => {
                screen.handle_live_view_transport_event(view_id, generation, event);
            },
            ScreenInstruction::SetLiveView {
                plugin_pane_id,
                client_id,
                view,
            } => {
                screen.set_live_view(plugin_pane_id, client_id, view);
            },
            ScreenInstruction::SetLiveViewInput {
                plugin_pane_id,
                client_id,
                capture,
            } => {
                screen.set_live_view_input(plugin_pane_id, client_id, capture);
            },
            ScreenInstruction::ClearLiveViewsOfPlugin(plugin_pane_id) => {
                screen.clear_live_views_of_plugin(plugin_pane_id);
            },
            ScreenInstruction::ReleaseLiveViewInputWithKey(client_id) => {
                screen.release_live_view_input(client_id, zellij_utils::data::LiveViewRelease::Key);
            },
            ScreenInstruction::ReportLiveViewCaptureChange => {
                screen.after_live_view_capture_change();
            },
            ScreenInstruction::SetLiveViewReleaseKey(release_key) => {
                screen.set_live_view_release_key(release_key);
            },
            ScreenInstruction::SubscribeToSessionEvents {
                client_id,
                agents_only,
            } => {
                screen.subscribe_to_session_events(client_id, agents_only);
            },
            ScreenInstruction::SessionEventTick => {
                screen.look_for_session_events(true);
            },
            ScreenInstruction::UpdateBackgroundPluginSubscriptions(
                plugin_id,
                client_id,
                subscriptions,
            ) => {
                if subscriptions.is_empty() {
                    screen
                        .background_plugin_subscriptions
                        .remove(&(plugin_id, client_id));
                } else {
                    screen
                        .background_plugin_subscriptions
                        .entry((plugin_id, client_id))
                        .or_default()
                        .extend(subscriptions);
                    screen.report_pane_and_tab_state_to_plugin(plugin_id, client_id)?;
                }
            },
            ScreenInstruction::RemoveBackgroundPluginSubscriptions(plugin_id) => {
                // a plugin that is gone must stop having payloads built for it - every client id
                // it was ever loaded with goes, since the plugin id is what died
                screen
                    .background_plugin_subscriptions
                    .retain(|(bg_pid, _bg_cid), _| *bg_pid != plugin_id);
            },
            ScreenInstruction::ClearHintTextCache => {
                for tab in screen.tabs.values_mut() {
                    tab.clear_hint_text_cache();
                }
                screen.render(None)?;
            },
            ScreenInstruction::BroadcastModeUpdate(mode_info, target_client_id) => {
                screen.broadcast_mode_update(mode_info, target_client_id)?;
            },
            // Pane-targeting CLI handlers
            ScreenInstruction::ScrollUpWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.scroll_up_by_pane_id(pane_id);
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::ScrollDownWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.scroll_down_by_pane_id(pane_id).non_fatal();
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::ScrollToTopWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.scroll_to_top_by_pane_id(pane_id).non_fatal();
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::ScrollToBottomWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.scroll_to_bottom_by_pane_id(pane_id).non_fatal();
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::PageScrollUpWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.page_scroll_up_by_pane_id(pane_id);
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::PageScrollDownWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.page_scroll_down_by_pane_id(pane_id).non_fatal();
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::HalfPageScrollUpWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.half_page_scroll_up_by_pane_id(pane_id);
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::HalfPageScrollDownWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.half_page_scroll_down_by_pane_id(pane_id).non_fatal();
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.sync_scroll_mode_for_pane_id(pane_id)?;
                screen.render(None)?;
            },
            ScreenInstruction::ResizeWithPaneId(pane_id, strategy, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.resize_by_pane_id(pane_id, strategy);
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::MovePaneWithPaneIdCli(pane_id, direction, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.move_pane_by_pane_id(pane_id, direction);
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::MovePaneBackwardsWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.move_pane_backwards_by_pane_id(pane_id);
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ClearScreenWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.clear_screen_by_pane_id(pane_id).non_fatal();
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::EditScrollbackWithPaneId(pane_id, ansi, mut completion_tx) => {
                // asked before the loop, because the loop hands the notification to the tab that
                // takes the pane. An id no live pane answers to is the same miss every other pane
                // target reports; silence here reads as a scrollback editor that opened
                if !screen
                    .tabs
                    .values()
                    .any(|tab| tab.has_pane_with_pid(&pane_id))
                {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(c) = completion_tx.as_mut() {
                        c.set_error_message(format!(
                            "No pane answers to '{}'",
                            screen.pane_summary(pane_id)
                        ));
                    }
                    continue;
                }
                let all_tabs = screen.get_tabs_mut();
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        if ansi {
                            tab.edit_scrollback_raw_for_pane_with_id(pane_id, completion_tx)
                                .non_fatal();
                        } else {
                            tab.edit_scrollback_for_pane_with_id(pane_id, completion_tx)
                                .non_fatal();
                        }
                        break;
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::ToggleFullscreenWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.toggle_fullscreen_by_pane_id(pane_id);
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ToggleNoUiFullscreenWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.toggle_no_ui_fullscreen_by_pane_id(pane_id);
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::TogglePaneEmbedOrFloatingWithPaneId(
                pane_id,
                client_id,
                mut _completion_tx,
            ) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.move_pane_between_layers(pane_id, client_id).non_fatal();
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.log_and_report_session_state()?;
                screen.render(None)?;
            },
            ScreenInstruction::CloseFocusWithPaneId(pane_id, mut completion_tx) => {
                let printed_id = screen.pane_summary(pane_id);
                let closing = screen.closing_pane_snapshots(&[pane_id], false);
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        // the report is written here and the channel is NOT handed on to the pane
                        // being torn down. It used to ride along into the pty thread and drop
                        // there, after that thread had already broadcast its unblock - so the
                        // answer was assembled behind the message that ended the command
                        if let Some(c) = completion_tx.as_mut() {
                            // the id and not the handle: the pane is gone, and its handle is back
                            // in circulation for the next pane to be given
                            c.set_stdout_message(format!("closed: {}", pane_id));
                        }
                        drop(completion_tx.take());
                        tab.close_pane_by_pane_id(pane_id, None).non_fatal();
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(c) = completion_tx.as_mut() {
                        // the miss sentence every pane target answers with, not a debug-formatted
                        // id: `No pane answers to 'terminal_9'` is the same answer the resolver
                        // gives for a handle nothing holds
                        c.set_error_message(format!("No pane answers to '{}'", printed_id));
                    }
                }
                screen.remember_closed_panes(closing);
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::RenamePaneWithPaneId(pane_id, name, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.rename_pane_by_pane_id(pane_id, name).non_fatal();
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::UndoRenamePaneWithPaneId(pane_id, mut _completion_tx) => {
                let title_before = screen.pane_title(pane_id);
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.undo_rename_pane_by_pane_id(pane_id);
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.render(None)?;
                if found && screen.pane_title(pane_id) != title_before {
                    screen.log_and_report_session_state()?;
                }
            },
            ScreenInstruction::TogglePanePinnedWithPaneId(pane_id, mut _completion_tx) => {
                let all_tabs = screen.get_tabs_mut();
                let mut found = false;
                for tab in all_tabs.values_mut() {
                    if tab.has_pane_with_pid(&pane_id) {
                        tab.toggle_pane_pinned_by_pane_id(pane_id);
                        found = true;
                        break;
                    }
                }
                if !found {
                    log::error!("Pane with id {:?} not found", pane_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Pane with id {:?} not found", pane_id));
                    }
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            // Tab-targeting CLI handlers
            ScreenInstruction::UndoRenameTabWithTabId(tab_id, mut _completion_tx) => {
                if let Some(tab) = screen.tabs.get_mut(&tab_id) {
                    if tab.name != tab.prev_name {
                        tab.name = tab.prev_name.clone();
                        screen.log_and_report_session_state()?;
                    }
                } else {
                    log::error!("Tab with id {} not found", tab_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Tab with id {} not found", tab_id));
                    }
                }
                screen.render(None)?;
            },
            ScreenInstruction::ToggleActiveSyncTabWithTabId(tab_id, mut _completion_tx) => {
                if let Some(tab) = screen.tabs.get_mut(&tab_id) {
                    tab.toggle_sync_panes_is_active();
                } else {
                    log::error!("Tab with id {} not found", tab_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Tab with id {} not found", tab_id));
                    }
                }
                screen.log_and_report_session_state()?;
                screen.render(None)?;
            },
            ScreenInstruction::ToggleFloatingPanesWithTabId(
                tab_id,
                default_shell,
                mut completion_tx,
            ) => {
                if let Some(tab) = screen.tabs.get_mut(&tab_id) {
                    // Pass None as client_id so that if a new floating pane must be spawned,
                    // it targets this tab (via TabIndex) rather than the focused tab of some client.
                    tab.toggle_floating_panes(None, default_shell, completion_tx)
                        .non_fatal();
                } else {
                    log::error!("Tab with id {} not found", tab_id);
                    if let Some(ref mut c) = completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Tab with id {} not found", tab_id));
                    }
                    drop(completion_tx);
                }
                screen.log_and_report_session_state()?;
                screen.render(None)?;
            },
            ScreenInstruction::PreviousSwapLayoutWithTabId(tab_id, mut _completion_tx) => {
                if let Some(tab) = screen.tabs.get_mut(&tab_id) {
                    tab.previous_swap_layout().non_fatal();
                } else {
                    log::error!("Tab with id {} not found", tab_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Tab with id {} not found", tab_id));
                    }
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::NextSwapLayoutWithTabId(tab_id, mut _completion_tx) => {
                if let Some(tab) = screen.tabs.get_mut(&tab_id) {
                    tab.next_swap_layout().non_fatal();
                } else {
                    log::error!("Tab with id {} not found", tab_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Tab with id {} not found", tab_id));
                    }
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ApplyTiledSwapLayoutWithTabId(
                tab_id,
                layout_name,
                mut _completion_tx,
            ) => {
                if let Some(tab) = screen.tabs.get_mut(&tab_id) {
                    let applied = tab.apply_tiled_swap_layout(&layout_name)?;
                    if !applied {
                        log::error!("Tiled swap layout not found or incompatible: {layout_name}");
                        if let Some(ref mut c) = _completion_tx {
                            c.set_exit_status(1);
                            c.set_error_message(format!(
                                "Tiled swap layout not found or incompatible: {layout_name}"
                            ));
                        }
                    }
                } else {
                    log::error!("Tab with id {} not found", tab_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Tab with id {} not found", tab_id));
                    }
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::ApplyFloatingSwapLayoutWithTabId(
                tab_id,
                layout_name,
                mut _completion_tx,
            ) => {
                if let Some(tab) = screen.tabs.get_mut(&tab_id) {
                    let applied = tab.apply_floating_swap_layout(&layout_name)?;
                    if !applied {
                        log::error!(
                            "Floating swap layout not found or incompatible: {layout_name}"
                        );
                        if let Some(ref mut c) = _completion_tx {
                            c.set_exit_status(1);
                            c.set_error_message(format!(
                                "Floating swap layout not found or incompatible: {layout_name}"
                            ));
                        }
                    }
                } else {
                    log::error!("Tab with id {} not found", tab_id);
                    if let Some(ref mut c) = _completion_tx {
                        c.set_exit_status(1);
                        c.set_error_message(format!("Tab with id {} not found", tab_id));
                    }
                }
                screen.render(None)?;
                screen.log_and_report_session_state()?;
            },
            ScreenInstruction::MoveTabWithTabId(tab_id, direction, mut _completion_tx) => {
                if pending_tab_ids.is_empty() {
                    let from = screen.get_tab_position_by_id(tab_id);
                    if from.is_none() {
                        // fork: the miss text every by-id tab verb uses
                        mark_action_as_failed(
                            &mut _completion_tx,
                            &format!("No tab with id {}", tab_id),
                        );
                        continue;
                    }
                    screen.move_tab_by_id(tab_id, direction)?;
                    screen.render(None)?;
                    let to = screen.get_tab_position_by_id(tab_id);
                    report_tab_move(_completion_tx.as_mut(), from, to);
                } else {
                    pending_events_waiting_for_tab.push(ScreenInstruction::MoveTabWithTabId(
                        tab_id,
                        direction,
                        _completion_tx,
                    ));
                }
            },
            ScreenInstruction::MoveTabToPosition(tab_id, position, mut _completion_tx) => {
                if pending_tab_ids.is_empty() {
                    // fork: `move-tab --to-index` reports where the tab was and where it went
                    let from = screen.get_tab_position_by_id(tab_id);
                    let tab_found = screen.move_tab_to_position(tab_id, position);
                    if !tab_found {
                        mark_action_as_failed(
                            &mut _completion_tx,
                            &format!("Tab with id {} not found", tab_id),
                        );
                    }
                    screen.render(None)?;
                    if tab_found {
                        let to = screen.get_tab_position_by_id(tab_id);
                        report_tab_move(_completion_tx.as_mut(), from, to);
                    }
                } else {
                    pending_events_waiting_for_tab.push(ScreenInstruction::MoveTabToPosition(
                        tab_id,
                        position,
                        _completion_tx,
                    ));
                }
            },
            ScreenInstruction::SetSoftKeyboard { client_id, on } => {
                if let Some(os_input) = &screen.bus.os_input {
                    let _ = os_input
                        .send_to_client(client_id, ServerToClientMsg::SetSoftKeyboard { on });
                }
            },
            ScreenInstruction::FocusHostSession(client_id, _completion_tx) => {
                let payload = nested_session::encode_payload(&NestedSessionMessage::FocusHost {
                    direction: None,
                });
                let _ = screen.bus.senders.send_to_server(
                    ServerInstruction::EmitNestedSessionFrameToClient(client_id, payload),
                );
            },
            ScreenInstruction::FocusGuestSession(client_id, _completion_tx) => {
                screen.focus_guest_session(client_id);
            },
            ScreenInstruction::ToggleHostFullscreen(client_id, _completion_tx) => {
                screen.own_fullscreen_requested = !screen.own_fullscreen_requested;
                let fullscreen = screen.own_fullscreen_requested;
                let payload =
                    nested_session::encode_payload(&NestedSessionMessage::ToggleHostFullscreen {
                        fullscreen,
                    });
                let _ = screen.bus.senders.send_to_server(
                    ServerInstruction::EmitNestedSessionFrameToClient(client_id, payload),
                );
            },
            ScreenInstruction::AttentionIdleCheck(pane_id) => {
                screen.attention_idle_check(pane_id.into());
            },
            ScreenInstruction::AttentionForegroundChanged(pane_id, command) => {
                screen.attention_foreground_changed(pane_id.into(), command);
            },
            ScreenInstruction::MutePane(pane_id, client_id, mut completion_tx) => {
                if !screen.toggle_pane_mute(pane_id, client_id) {
                    completion_tx.as_mut().map(|c| {
                        c.set_error_message("Pane not found".to_owned());
                        c.set_exit_status(2)
                    });
                }
                screen.log_and_report_session_state().non_fatal();
            },
            ScreenInstruction::IgnorePaneOutput(pane_id, client_id, mut completion_tx) => {
                if !screen.toggle_pane_ignore_output(pane_id, client_id) {
                    completion_tx.as_mut().map(|c| {
                        c.set_error_message("Pane not found".to_owned());
                        c.set_exit_status(2)
                    });
                }
                screen.log_and_report_session_state().non_fatal();
            },
            ScreenInstruction::WatchPane(pane_id, client_id, mut completion_tx) => {
                if !screen.toggle_pane_watch(pane_id, client_id) {
                    completion_tx.as_mut().map(|c| {
                        c.set_error_message("Pane not found".to_owned());
                        c.set_exit_status(2)
                    });
                }
            },
            ScreenInstruction::MuteTab(tab_id, client_id, mut completion_tx) => {
                if !screen.toggle_tab_mute(tab_id, client_id) {
                    completion_tx.as_mut().map(|c| {
                        c.set_error_message("Tab not found".to_owned());
                        c.set_exit_status(2)
                    });
                }
                screen.log_and_report_session_state().non_fatal();
            },
            ScreenInstruction::MuteSession(_client_id, _completion_tx) => {
                screen.toggle_session_mute();
                screen.log_and_report_session_state().non_fatal();
            },
            ScreenInstruction::AttentionCommandPaneStarted(pane_id, command) => {
                if let PaneId::Terminal(terminal_id) = pane_id {
                    screen.attention_command_pane_started(terminal_id, command);
                }
            },
            ScreenInstruction::SetAttentionConfig(config) => {
                screen.reconfigure_attention(config);
            },
            ScreenInstruction::ClearBellAfterDwell(pane_id) => {
                // one dwell has passed since a look at this pane started: the bell decides for
                // itself, and a re-sync lets the attention tracker clear what the look has earned
                screen.clear_bell_after_dwell(pane_id);
                screen.sync_attention_visibility();
                screen.render(None)?;
            },
        }
        screen.process_attention();
    }
    Ok(())
}

#[path = "./unit/screen_tests.rs"]
#[cfg(test)]
mod screen_tests;

/// Report a focus switch as what it left and what it landed on.
///
/// Serves tabs (`<id> <name>`) and panes (`<pane_id> <handle>`) alike: id first, so that a script
/// reads it with one field split and a name with spaces in it stays whole. A switch that landed
/// where it started reports only `to:` - there is no "from" to go back to, and printing the same
/// thing twice would suggest there is.
fn report_focus_switch(
    completion_tx: Option<&mut NotificationEnd>,
    from: Option<String>,
    to: Option<String>,
) {
    let Some(completion_tx) = completion_tx else {
        return;
    };
    let Some(to) = to else {
        return;
    };
    match from {
        Some(from) if from != to => {
            completion_tx.set_stdout_lines(vec![format!("from: {}", from), format!("to: {}", to)]);
        },
        _ => completion_tx.set_stdout_lines(vec![format!("to: {}", to)]),
    }
}

/// Report a tab move as the position it left and the position it holds now.
///
/// Positions are 0-based, the same numbers the `POSITION` column of `list-tabs` prints. A move that
/// went nowhere - the leftmost tab asked to go further left, in a build where that does not wrap -
/// still reports both, because "it is where it was" is the answer to where it went.
fn report_tab_move(
    completion_tx: Option<&mut NotificationEnd>,
    from: Option<usize>,
    to: Option<usize>,
) {
    if let (Some(completion_tx), Some(from), Some(to)) = (completion_tx, from, to) {
        completion_tx.set_stdout_lines(vec![format!("from: {}", from), format!("to: {}", to)]);
    }
}
