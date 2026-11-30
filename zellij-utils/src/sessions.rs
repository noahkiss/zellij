use crate::{
    consts::{
        is_ipc_socket, server_version_stamp_file_name, session_info_folder_for_session,
        session_layout_cache_file_name, VERSION, ZELLIJ_SESSION_INFO_CACHE_DIR, ZELLIJ_SOCK_DIR,
    },
    data::SessionInfo,
    envs,
    input::layout::Layout,
    ipc::{ClientToServerMsg, IpcReceiverWithContext, IpcSenderWithContext, ServerToClientMsg},
    session_index::{self, SessionIndex},
    session_snapshot::{archive_session_info, SnapshotReason, SnapshotSettings},
};
use anyhow;
use humantime::format_duration;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{fs, io, process};
use suggest::Suggest;
use uuid::Uuid;

// A session's socket/named pipe and its session-info cache folder are named by a short, stable
// session id rather than by the session's name, so renaming a session renames nothing on disk
// (Windows named pipes cannot be renamed). The session index maps names to ids. Sessions it
// doesn't know (started by versions from before ids) use their name as their id.

/// Generate a new session id: a short random hex string (48 bits of a UUID v4). It is kept to
/// SESSION_ID_LENGTH bytes so that the socket path stays within the platform limit (104 bytes on
/// macOS) even under a long temp dir, which a full 36-char UUID would overflow.
/// `SessionIndex::register` guards against the (astronomically unlikely) collision.
pub fn generate_session_id() -> String {
    let bytes = Uuid::new_v4().into_bytes();
    let mut id = String::with_capacity(crate::consts::SESSION_ID_LENGTH);
    for byte in &bytes[..crate::consts::SESSION_ID_LENGTH / 2] {
        id.push_str(&format!("{:02x}", byte));
    }
    id
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Register a session that is about to start and return the id to name its socket by. A session
/// being resurrected keeps its id, and so its cache folder. Without a usable session index the
/// session is named by its name, as before ids existed.
pub fn register_session(name: &str) -> String {
    match SessionIndex::open_default().and_then(|index| index.register(name, now_secs())) {
        Ok(id) => id,
        Err(e) => {
            log::error!(
                "Failed to register session {:?} in the session index, naming its socket after it: {}",
                name,
                e
            );
            name.to_owned()
        },
    }
}

/// Record a session's new name. Its socket and cache folder keep their id-based names.
pub fn rename_session(session_id: &str, new_name: &str) {
    if let Err(e) = SessionIndex::open_default()
        .and_then(|index| index.rename_by_id(session_id, new_name, now_secs()))
    {
        log::error!(
            "Failed to record the new name of session {:?} in the session index: {}",
            session_id,
            e
        );
    }
}

/// The id of the session with this name, if the session index knows it. Callers fall back to the
/// name itself, which is the id of sessions from before ids.
pub fn resolve_session_id(name: &str) -> Option<String> {
    session_index::session_id_for_name(name)
}

/// The socket path of the session with this name, if the session index knows it.
pub fn resolve_session_socket_path(name: &str) -> Option<PathBuf> {
    resolve_session_id(name).map(|id| ZELLIJ_SOCK_DIR.join(id))
}

/// The name of the session with this id (a socket or cache folder name), or the id itself for
/// sessions from before ids.
pub fn display_name_for_session_id(id: &str) -> String {
    session_index::session_name_for_id(id).unwrap_or_else(|| id.to_owned())
}

/// fork: the id that names this session's socket and session_info folder. The session index maps
/// the name to it; a session the index does not know uses its name, as before ids existed. Every
/// fork path that reaches a session's socket or folder from its NAME goes through here.
pub fn session_id_for(name: &str) -> String {
    resolve_session_id(name).unwrap_or_else(|| name.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneSession {
    Running(String),
    Ended(String),
    Unknown,
}

impl PaneSession {
    pub fn ended_message(name: &str) -> String {
        format!("The session this pane belonged to ('{}') has ended.", name)
    }
}

pub fn this_panes_session() -> PaneSession {
    let Some(id) = envs::get_session_id() else {
        return PaneSession::Unknown;
    };
    pane_session_in(
        &ZELLIJ_SOCK_DIR,
        id,
        envs::get_session_name().ok(),
        session_index::session_name_for_id,
        session_index::session_id_for_name,
    )
}

/// fork: a pane's session runs while a server holds its socket. The listing probe
/// (`get_sessions`) drops a server that is slow to answer, and a pane told its busy session
/// "has ended" exits 2 with a false message, so this asks only whether the socket is occupied.
pub fn pane_session_in(
    sock_dir: &Path,
    id: String,
    name: Option<String>,
    name_for_id: impl Fn(&str) -> Option<String>,
    id_for_name: impl Fn(&str) -> Option<String>,
) -> PaneSession {
    let running = if id.is_empty() || !pane_socket_is_occupied(sock_dir, &id) {
        vec![]
    } else {
        vec![name_for_id(&id).unwrap_or_else(|| id.clone())]
    };
    pane_session_from(Some(id), name, name_for_id, id_for_name, &running)
}

#[cfg(unix)]
fn pane_socket_is_occupied(sock_dir: &Path, id: &str) -> bool {
    socket_path_is_occupied(&sock_dir.join(id))
}

#[cfg(not(unix))]
fn pane_socket_is_occupied(_sock_dir: &Path, id: &str) -> bool {
    assert_socket(id)
}

/// fork: the session the caller runs in, by its current name. A pane's id follows a
/// `rename-session`; `ZELLIJ_SESSION_NAME` keeps the old name. Every fork check of "is this my
/// session" asks here, so routing and self-recognition agree.
pub fn own_session_name() -> Option<String> {
    own_session_name_from(this_panes_session(), envs::get_session_name().ok())
}

/// [`own_session_name`] without the environment, for tests.
pub fn own_session_name_from(pane_session: PaneSession, ambient: Option<String>) -> Option<String> {
    match pane_session {
        PaneSession::Running(name) => Some(name),
        PaneSession::Ended(_) | PaneSession::Unknown => ambient,
    }
}

pub fn pane_session_from(
    id: Option<String>,
    name: Option<String>,
    name_for_id: impl Fn(&str) -> Option<String>,
    id_for_name: impl Fn(&str) -> Option<String>,
    running: &[String],
) -> PaneSession {
    let Some(id) = id.filter(|id| !id.is_empty()) else {
        return PaneSession::Unknown;
    };
    let current = name_for_id(&id).unwrap_or_else(|| id.clone());
    let same_session = id_for_name(&current).unwrap_or_else(|| current.clone()) == id;
    if same_session && running.contains(&current) {
        PaneSession::Running(current)
    } else {
        PaneSession::Ended(name.unwrap_or(current))
    }
}

fn session_name(names_by_id: &HashMap<String, String>, id: String) -> String {
    names_by_id.get(&id).cloned().unwrap_or(id)
}

pub fn get_sessions() -> Result<Vec<(String, Duration)>, io::ErrorKind> {
    match fs::read_dir(&*ZELLIJ_SOCK_DIR) {
        Ok(files) => {
            let names_by_id = session_index::session_names_by_id();
            let mut sessions = Vec::new();
            files.for_each(|file| {
                if let Ok(file) = file {
                    let file_name = file.file_name().into_string().unwrap();
                    // try to get creation time, fall back to modification time on platforms where it's not supported (e.g., musl)
                    // for session creation time these are almost always identical (notable
                    // exceptions are session name changes)
                    let ctime = std::fs::metadata(&file.path())
                        .ok()
                        .and_then(|f| f.created().ok().or_else(|| f.modified().ok()))
                        .and_then(|d| d.elapsed().ok())
                        .unwrap_or_default();
                    let duration = Duration::from_secs(ctime.as_secs());
                    if !crate::consts::is_app_socket_name(&file_name)
                        && is_ipc_socket(&file.file_type().unwrap())
                        && assert_socket(&file_name)
                    {
                        sessions.push((session_name(&names_by_id, file_name), duration));
                    }
                }
            });
            Ok(sessions)
        },
        Err(err) if io::ErrorKind::NotFound != err.kind() => Err(err.kind()),
        Err(_) => Ok(Vec::with_capacity(0)),
    }
}

/// Live sessions of this contract version sitting in a socket root this environment did *not*
/// resolve to, keyed by the directory they were found in.
///
/// Two clients with different environments each build their own server and neither can see the
/// other, so `zellij ls` reports "no sessions" while a server is very much alive elsewhere. This
/// is the scan that makes that split visible.
///
/// Read-only, deliberately: unlike [`assert_socket`], a socket that refuses a connection is left
/// in place rather than removed, because it is not this environment's to clean up.
pub fn get_sessions_in_other_socket_dirs() -> Vec<(std::path::PathBuf, Vec<String>)> {
    use crate::consts::{socket_dir_candidates, CLIENT_SERVER_CONTRACT_DIR};

    socket_dir_candidates()
        .into_iter()
        .map(|root| root.join(&*CLIENT_SERVER_CONTRACT_DIR))
        .filter(|dir| dir != &*ZELLIJ_SOCK_DIR)
        .filter_map(|dir| {
            let sessions: Vec<String> = fs::read_dir(&dir)
                .ok()?
                .filter_map(|file| {
                    let file = file.ok()?;
                    if !is_ipc_socket(&file.file_type().ok()?) {
                        return None;
                    }
                    if !probe_socket(&file.path()) {
                        return None;
                    }
                    file.file_name().into_string().ok()
                })
                .collect();
            if sessions.is_empty() {
                None
            } else {
                Some((dir, sessions))
            }
        })
        .collect()
}

/// fork addition: why a listing that found no session in this build's socket dir should not be
/// read as "no session on this machine", or `None` when it can be.
///
/// A missing socket dir is NOT the signal: a machine that has just booted has none until its first
/// server starts, and `list-agents --all-sessions` must answer `[]` there. What is a signal:
///
/// - the directory the root lives in does not exist (an `XDG_RUNTIME_DIR` or `TMPDIR` naming a
///   place that is not there), or
/// - live sessions answer under another candidate root - the shell lacks the variable its login
///   had (`XDG_RUNTIME_DIR` under cron or ssh, the per-user `TMPDIR` on macOS).
///
/// An explicit `ZELLIJ_SOCKET_DIR` is trusted: it is how a scratch environment is made, and its
/// directory is created by the first server started there.
pub fn socket_dir_misresolved() -> Option<String> {
    if envs::get_socket_dir().is_ok() {
        return None;
    }
    misresolved_note(&ZELLIJ_SOCK_DIR, &get_sessions_in_other_socket_dirs())
}

/// The one-line note [`socket_dir_misresolved`] gives, from what it found. `looked_in` is the
/// contract dir; its parent is the root, and the root's parent is the directory the environment
/// named.
pub fn misresolved_note(
    looked_in: &Path,
    elsewhere: &[(std::path::PathBuf, Vec<String>)],
) -> Option<String> {
    if let Some(base) = looked_in.parent().and_then(Path::parent) {
        if !base.as_os_str().is_empty() && !base.exists() {
            return Some(format!(
                "looked for sessions in {}, but {} does not exist: this shell's XDG_RUNTIME_DIR or TMPDIR is wrong",
                looked_in.display(),
                base.display()
            ));
        }
    }
    let (dir, sessions) = elsewhere.first()?;
    Some(format!(
        "looked for sessions in {}, but {} live session(s) answer in {}: this shell resolves a different socket dir than the one they were started from",
        looked_in.display(),
        sessions.len(),
        dir.display()
    ))
}

/// The client/server contract versions a session by this name has a socket under, other than the
/// one this binary speaks.
///
/// The socket path is contract-scoped and the wire format genuinely differs across a contract bump,
/// so a mismatched client attaching to a live server is a protocol violation rather than a path
/// problem. The right response is a better failure, which needs to know the mismatch is there.
/// Nothing is probed: another contract's server would not understand the question.
pub fn session_in_other_contract_versions(name: &str) -> Vec<usize> {
    use crate::consts::{socket_dir_candidates, CLIENT_SERVER_CONTRACT_DIR};

    let mut contracts: Vec<usize> = socket_dir_candidates()
        .into_iter()
        .flat_map(|root| fs::read_dir(&root).into_iter().flatten().flatten())
        .filter_map(|entry| {
            let dir_name = entry.file_name().to_string_lossy().to_string();
            if dir_name == *CLIENT_SERVER_CONTRACT_DIR {
                return None;
            }
            let contract = dir_name.strip_prefix("contract_version_")?.parse().ok()?;
            let socket = entry.path().join(name);
            if is_ipc_socket(&fs::metadata(&socket).ok()?.file_type()) {
                Some(contract)
            } else {
                None
            }
        })
        .collect();
    contracts.sort_unstable();
    contracts.dedup();
    contracts
}

/// Every socket directory a listing consulted: the one this binary resolved, then the ones a
/// differently-configured environment would have landed in.
///
/// These are the DERIVED candidates and nothing else. A server created under a `ZELLIJ_SOCKET_DIR`
/// that this process was not given cannot be derived from here by anything, which is exactly why
/// naming the list is worth doing: a reader who exported one somewhere else can see at a glance
/// that their directory is not on it.
pub fn searched_socket_dirs() -> Vec<std::path::PathBuf> {
    use crate::consts::{socket_dir_candidates, CLIENT_SERVER_CONTRACT_DIR};

    let mut dirs = vec![ZELLIJ_SOCK_DIR.clone()];
    for root in socket_dir_candidates() {
        let dir = root.join(&*CLIENT_SERVER_CONTRACT_DIR);
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// Say where the listing looked, for the answer that otherwise explains nothing.
///
/// "No active zellij sessions found" is true of a directory, not of a machine, and the two come
/// apart routinely: a session created under an exported `ZELLIJ_SOCKET_DIR` that this shell does
/// not have is running, reachable and completely absent from this list. Naming the directories
/// turns the bare sentence into one a reader can check.
fn print_searched_socket_dirs() {
    let dirs = searched_socket_dirs();
    let mut dirs = dirs.iter();
    if let Some(first) = dirs.next() {
        eprintln!("  looked in {}", first.display());
    }
    for other in dirs {
        eprintln!("  and in    {}", other.display());
    }
    eprintln!(
        "  A server started with a ZELLIJ_SOCKET_DIR this shell does not have is not in that\n  \
         list and cannot be. `zellij session up <name>` scans the process table instead, so it\n  \
         sees one when this does not."
    );
}

fn print_other_socket_dir_warning() {
    for (dir, sessions) in get_sessions_in_other_socket_dirs() {
        eprintln!(
            "WARNING: {} live session(s) in another socket directory: {}",
            sessions.len(),
            dir.display()
        );
        for session in sessions {
            eprintln!("  {}", session);
        }
        eprintln!(
            "These are invisible to this environment. ZELLIJ_SOCK_DIR here is: {}",
            ZELLIJ_SOCK_DIR.display()
        );
    }
}

pub fn get_resurrectable_sessions() -> Vec<(String, Duration)> {
    match fs::read_dir(&*ZELLIJ_SESSION_INFO_CACHE_DIR) {
        Ok(files_in_session_info_folder) => {
            let names_by_id = session_index::session_names_by_id();
            let files_that_are_folders = files_in_session_info_folder
                .filter_map(|f| f.ok().map(|f| f.path()))
                .filter(|f| f.is_dir());
            files_that_are_folders
                .filter_map(|folder_name| {
                    let layout_file_name =
                        session_layout_cache_file_name(&folder_name.display().to_string());
                    // Try to get creation time, fall back to modification time on platforms where it's not supported (e.g., musl)
                    let ctime = std::fs::metadata(&layout_file_name)
                        .ok()
                        .and_then(|metadata| {
                            metadata.created().ok().or_else(|| metadata.modified().ok())
                        });
                    let elapsed_duration = ctime
                        .map(|ctime| {
                            Duration::from_secs(ctime.elapsed().ok().unwrap_or_default().as_secs())
                        })
                        .unwrap_or_default();
                    let session_id = folder_name
                        .file_name()
                        .map(|f| std::path::PathBuf::from(f).display().to_string())?;
                    if crate::consts::is_app_socket_name(&session_id) {
                        return None;
                    }
                    if std::path::Path::new(&layout_file_name).exists() {
                        Some((session_name(&names_by_id, session_id), elapsed_duration))
                    } else {
                        None
                    }
                })
                .collect()
        },
        Err(e) => {
            log::error!(
                "Failed to read session_info cache folder: \"{:?}\": {:?}",
                &*ZELLIJ_SESSION_INFO_CACHE_DIR,
                e
            );
            vec![]
        },
    }
}

pub fn get_resurrectable_session_names() -> Vec<String> {
    match fs::read_dir(&*ZELLIJ_SESSION_INFO_CACHE_DIR) {
        Ok(files_in_session_info_folder) => {
            let names_by_id = session_index::session_names_by_id();
            let files_that_are_folders = files_in_session_info_folder
                .filter_map(|f| f.ok().map(|f| f.path()))
                .filter(|f| f.is_dir());
            files_that_are_folders
                .filter_map(|folder_name| {
                    let folder = folder_name.display().to_string();
                    let resurrection_layout_file = session_layout_cache_file_name(&folder);
                    let hidden = folder_name
                        .file_name()
                        .map(|f| crate::consts::is_app_socket_name(&f.to_string_lossy()))
                        .unwrap_or(false);
                    if !hidden && std::path::Path::new(&resurrection_layout_file).exists() {
                        folder_name
                            .file_name()
                            .map(|f| session_name(&names_by_id, f.to_string_lossy().into_owned()))
                    } else {
                        None
                    }
                })
                .collect()
        },
        Err(e) => {
            log::error!(
                "Failed to read session_info cache folder: \"{:?}\": {:?}",
                &*ZELLIJ_SESSION_INFO_CACHE_DIR,
                e
            );
            vec![]
        },
    }
}

pub fn get_sessions_sorted_by_mtime() -> anyhow::Result<Vec<String>> {
    match fs::read_dir(&*ZELLIJ_SOCK_DIR) {
        Ok(files) => {
            let names_by_id = session_index::session_names_by_id();
            let mut sessions_with_mtime: Vec<(String, SystemTime)> = Vec::new();
            for file in files {
                let file = file?;
                let file_name = file.file_name().into_string().unwrap();
                let file_modified_at = file.metadata()?.modified()?;
                if !crate::consts::is_app_socket_name(&file_name)
                    && is_ipc_socket(&file.file_type()?)
                    && assert_socket(&file_name)
                {
                    sessions_with_mtime
                        .push((session_name(&names_by_id, file_name), file_modified_at));
                }
            }
            sessions_with_mtime.sort_by_key(|x| x.1); // the oldest one will be the first

            let sessions = sessions_with_mtime.iter().map(|x| x.0.clone()).collect();
            Ok(sessions)
        },
        Err(err) if io::ErrorKind::NotFound != err.kind() => Err(err.into()),
        Err(_) => Ok(Vec::with_capacity(0)),
    }
}

/// Probe a session socket to check if a server is alive.
///
/// On Unix, connects and sends a `ConnStatus` message to verify the server responds.
/// On Windows, reads the server PID from the marker file and checks process liveness.
#[cfg(unix)]
fn assert_socket(name: &str) -> bool {
    use crate::consts::ipc_connect;
    let path = &*ZELLIJ_SOCK_DIR.join(name);
    match ipc_connect(path) {
        Ok(stream) => socket_answers(stream),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            drop(fs::remove_file(path));
            false
        },
        Err(_) => false,
    }
}

/// How long the liveness probe gives one server to answer before calling it unresponsive.
///
/// A server that accepts the connection and then never replies is the case this exists for. The
/// probe used to block in `recv` with no deadline, so a single session whose teardown had wedged
/// hung every command that enumerates sessions -- `zellij ls`, `attach`, `delete-session`,
/// `kill-session`, `session up` -- for every session in the socket directory, not just its own.
/// One bad tab close took session enumeration out machine-wide until the pid was killed by hand.
///
/// The scan is serial and the wait is per socket, so this is short enough that a directory holding
/// several dead sockets still answers, and long enough that a merely busy server is not mistaken
/// for a dead one.
///
/// A probe that gives up costs a session its row in a listing and nothing more. The *destructive*
/// paths do not ask this question: [`socket_is_occupied`] asks whether anything is listening and
/// waits for no reply at all, which is what keeps a slow server from being replaced out from under
/// its own panes.
#[cfg(unix)]
const LIVENESS_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Ask a connected server whether it is alive.
#[cfg(unix)]
fn socket_answers(stream: interprocess::local_socket::Stream) -> bool {
    use interprocess::local_socket::traits::Stream as _;
    // both directions, because an unresponsive peer is unresponsive in both: a server that has
    // stopped reading fills the send buffer just as surely as one that has stopped writing leaves
    // the receive buffer empty
    let _ = stream.set_send_timeout(Some(LIVENESS_PROBE_TIMEOUT));
    let _ = stream.set_recv_timeout(Some(LIVENESS_PROBE_TIMEOUT));
    let mut sender: IpcSenderWithContext<ClientToServerMsg> = IpcSenderWithContext::new(stream);
    let _ = sender.send_client_msg(ClientToServerMsg::ConnStatus);
    let mut receiver: IpcReceiverWithContext<ServerToClientMsg> = sender.get_receiver();
    match receiver.recv_server_msg() {
        Some((ServerToClientMsg::Connected, _)) => true,
        None | Some((_, _)) => false,
    }
}

/// Whether a server is bound to this session's socket, without asking it anything.
///
/// [`assert_socket`] is the listing question: it wants a server that answers, and a server that
/// accepts the connection but does not reply is reported as absent. That is the right answer for a
/// listing and the wrong one for a *destructive* decision, because creating a session of the same
/// name unlinks that socket and takes the name -- orphaning a server whose panes are still running,
/// with nothing left that can reach it.
///
/// So this asks the smaller question that cannot go wrong: is the accept queue there. A successful
/// connect means a live process is listening, whatever it goes on to say.
#[cfg(unix)]
pub fn socket_is_occupied(name: &str) -> bool {
    socket_path_is_occupied(&ZELLIJ_SOCK_DIR.join(session_id_for(name)))
}

/// [`socket_is_occupied`] for a path, so the answer can be tested without a global socket
/// directory.
#[cfg(unix)]
pub fn socket_path_is_occupied(path: &std::path::Path) -> bool {
    crate::consts::ipc_connect(path).is_ok()
}

/// Windows has no socket file to bind over; the marker file plus a pid check is the whole answer.
#[cfg(not(unix))]
pub fn socket_is_occupied(name: &str) -> bool {
    assert_socket(&session_id_for(name))
}

/// Refuse, loudly, to do something that would take the name of a session a server still holds.
///
/// Says what it found and what to do about it, and never falls through: the caller's next move
/// would destroy the session it is describing.
pub fn refuse_to_replace_live_session(name: &str, what: &str) -> ! {
    eprintln!(
        "{}: a server is already listening for session '{}'.",
        what, name
    );
    eprintln!(
        "  socket: {}",
        ZELLIJ_SOCK_DIR.join(session_id_for(name)).display()
    );
    eprintln!(
        "  It did not answer the liveness probe, so it is not in `zellij ls` -- but it is there,"
    );
    eprintln!("  and creating a session by this name would unlink its socket and orphan it: its");
    eprintln!("  panes would keep running with nothing able to reach them.");
    eprintln!(
        "  Try `zellij attach {}` to reach it, or `zellij session restart {}` to replace it",
        name, name
    );
    eprintln!("  deliberately. Pick another name to start something new.");
    process::exit(1);
}

/// [`assert_socket`] for a socket outside `ZELLIJ_SOCK_DIR`, without the stale-socket cleanup.
#[cfg(unix)]
fn probe_socket(path: &std::path::Path) -> bool {
    crate::consts::ipc_connect(path)
        .map(socket_answers)
        .unwrap_or(false)
}

/// On Windows, reads the server PID from the marker file and checks whether
/// the process is still alive via `OpenProcess`. Cleans up stale marker files.
#[cfg(windows)]
fn assert_socket(name: &str) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    let path = &*ZELLIJ_SOCK_DIR.join(name);
    let pid_str = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => {
            drop(fs::remove_file(path));
            return false;
        },
    };
    let pid: u32 = match pid_str.trim().parse() {
        Ok(p) => p,
        Err(_) => {
            // Marker file exists but has no valid PID (e.g. empty from old version).
            // Treat as stale.
            drop(fs::remove_file(path));
            return false;
        },
    };
    let alive = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            false
        } else {
            CloseHandle(handle);
            true
        }
    };
    if !alive {
        drop(fs::remove_file(path));
    }
    alive
}

#[cfg(not(any(unix, windows)))]
fn assert_socket(_name: &str) -> bool {
    true
}

/// Only unix resolves the socket directory from the environment, so there is never another
/// directory to scan elsewhere.
#[cfg(not(unix))]
fn probe_socket(_path: &std::path::Path) -> bool {
    false
}

/// One row of the `zellij ls` table, already stringified.
///
/// `CREATED` is last and is the only column that can hold spaces: a duration reads as "2days 3h"
/// to a human, and putting it last keeps every other column reachable with a field split.
pub struct SessionListRow {
    pub name: String,
    pub status: &'static str,
    pub is_current: bool,
    pub clients: String,
    pub created: String,
}

pub const SESSION_LIST_HEADER: [&str; 5] = ["NAME", "STATUS", "CURRENT", "CLIENTS", "CREATED"];

/// Build the table `zellij ls` prints, in the order it prints it.
pub fn session_list_rows(
    mut sessions: Vec<(String, Duration, bool)>,
    current_session: &str,
    live_session_states: &BTreeMap<String, SessionInfo>,
    reverse: bool,
) -> Vec<SessionListRow> {
    sessions.sort_by(|a, b| {
        // the age is truncated to whole seconds, so sessions made in the same second tie. Break
        // the tie on the name, or the listing reorders itself between two runs
        if reverse {
            // sort by `Duration` ascending (newest would be first)
            a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0))
        } else {
            b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0))
        }
    });
    sessions
        .into_iter()
        .map(|(name, timestamp, is_dead)| SessionListRow {
            status: if is_dead { "exited" } else { "live" },
            is_current: name == current_session,
            clients: live_session_states
                .get(&name)
                .map(|info| info.connected_clients.to_string())
                .unwrap_or_else(|| "-".to_owned()),
            created: format_duration(timestamp).to_string(),
            name,
        })
        .collect()
}

pub fn print_sessions(
    sessions: Vec<(String, Duration, bool)>,
    no_formatting: bool,
    short: bool,
    reverse: bool,
    live_session_states: &BTreeMap<String, SessionInfo>,
) {
    let curr_session = envs::get_session_name().unwrap_or_else(|_| "".into());
    let rows = session_list_rows(sessions, &curr_session, live_session_states, reverse);
    if short {
        // the name stays the first whitespace-separated field so `zellij ls -s` remains
        // cut/awk-parseable, but a resurrectable session is no longer indistinguishable
        // from a running one
        for row in &rows {
            if row.status == "exited" {
                println!("{} (EXITED)", row.name);
            } else {
                println!("{}", row.name);
            }
        }
        return;
    }
    let mut widths: Vec<usize> = SESSION_LIST_HEADER.iter().map(|h| h.len()).collect();
    let cells: Vec<[String; 5]> = rows
        .iter()
        .map(|row| {
            [
                row.name.clone(),
                row.status.to_owned(),
                row.is_current.to_string(),
                row.clients.clone(),
                row.created.clone(),
            ]
        })
        .collect();
    for cell_row in &cells {
        for (i, cell) in cell_row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    // the columns are padded from the plain text and coloured afterwards, so a colour escape never
    // counts toward a width. The last column is never padded, so no line ends in whitespace
    let last = SESSION_LIST_HEADER.len() - 1;
    let pad = move |text: &str, i: usize, widths: &[usize]| {
        if i == last {
            text.to_owned()
        } else {
            format!("{:width$}", text, width = widths[i])
        }
    };
    println!(
        "{}",
        SESSION_LIST_HEADER
            .iter()
            .enumerate()
            .map(|(i, header)| pad(header, i, &widths))
            .collect::<Vec<_>>()
            .join("  ")
    );
    for (row, cell_row) in rows.iter().zip(cells.iter()) {
        let mut printed: Vec<String> = cell_row
            .iter()
            .enumerate()
            .map(|(i, cell)| pad(cell, i, &widths))
            .collect();
        if !no_formatting {
            printed[0] = format!("\u{1b}[32;1m{}\u{1b}[m", printed[0]);
            if row.status == "exited" {
                printed[1] = format!("\u{1b}[31;1m{}\u{1b}[m", printed[1]);
            }
            printed[4] = format!("\u{1b}[35;1m{}\u{1b}[m", printed[4]);
        }
        println!("{}", printed.join("  "));
    }
}

pub fn print_sessions_with_index(sessions: Vec<String>) {
    let curr_session = envs::get_session_name().unwrap_or_else(|_| "".into());
    for (i, session) in sessions.iter().enumerate() {
        let suffix = if curr_session == *session {
            " (current)"
        } else {
            ""
        };
        println!("{}: {}{}", i, session, suffix);
    }
}

pub enum ActiveSession {
    None,
    One(String),
    Many,
}

pub fn get_active_session() -> ActiveSession {
    match get_sessions() {
        Ok(sessions) if sessions.is_empty() => ActiveSession::None,
        Ok(mut sessions) if sessions.len() == 1 => ActiveSession::One(sessions.pop().unwrap().0),
        Ok(_) => ActiveSession::Many,
        Err(e) => {
            eprintln!("Error occurred: {:?}", e);
            process::exit(1);
        },
    }
}

/// On Windows the server answers on the connection's reply pipe, and waiting for that answer
/// keeps the request from being dropped before the server has read it.
#[cfg(windows)]
pub fn send_kill_session(path: &std::path::Path) -> std::io::Result<()> {
    let (stream, reply_stream) = crate::pipe_pairs::connect_pair(path)?;
    let _ = IpcSenderWithContext::<ClientToServerMsg>::new(stream)
        .send_client_msg(ClientToServerMsg::KillSession);
    let mut receiver: IpcReceiverWithContext<ServerToClientMsg> =
        IpcReceiverWithContext::new(reply_stream);
    let _ = receiver.recv_server_msg();
    Ok(())
}

#[cfg(not(windows))]
pub fn send_kill_session(path: &std::path::Path) -> std::io::Result<()> {
    let stream = crate::consts::ipc_connect(path)?;
    let _ = IpcSenderWithContext::<ClientToServerMsg>::new(stream)
        .send_client_msg(ClientToServerMsg::KillSession);
    Ok(())
}

/// Whether a kill waits for the server process to be gone, and for how long.
///
/// The default is to wait: "the kill was sent" is not a useful answer to callers who kill a session
/// in order to build another one in its place.
#[derive(Debug, Clone, Copy)]
pub struct KillWait {
    timeout: Option<Duration>,
}

impl KillWait {
    /// Build from the CLI's `--no-wait` / `--wait-timeout <secs>` pair.
    pub fn from_cli(no_wait: bool, wait_timeout_secs: u64) -> Self {
        KillWait {
            timeout: if no_wait {
                None
            } else {
                Some(Duration::from_secs(wait_timeout_secs))
            },
        }
    }

    /// Send the kill and return, without waiting for anything.
    pub fn none() -> Self {
        KillWait { timeout: None }
    }
}

/// How long a `--no-wait` kill still allows for the message itself to reach the server.
const KILL_SEND_TIMEOUT: Duration = Duration::from_millis(500);
const KILL_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Kill the session's server. Returns `false` if it was still running when the wait ran out.
pub fn kill_session(name: &str, wait: KillWait) -> bool {
    kill_and_wait(name, wait)
}

/// Send `KillSession` and, unless waiting is switched off, block until the server is really gone.
///
/// The send itself awaits the server's `Exit` acknowledgement (or its socket closing), so even
/// `--no-wait` no longer returns before the server has read the message.
fn kill_and_wait(name: &str, wait: KillWait) -> bool {
    kill_and_wait_by_id(name, &session_id_for(name), wait)
}

/// [`kill_and_wait`] for a session whose id is already resolved. `name` is only for messages.
fn kill_and_wait_by_id(name: &str, session_id: &str, wait: KillWait) -> bool {
    let send_budget = wait.timeout.unwrap_or(KILL_SEND_TIMEOUT);
    let deadline = std::time::Instant::now() + send_budget;
    // ask who is on the other end before killing them; afterwards there is nobody to ask
    let pid = server_pid(session_id);
    send_kill_session_and_await(session_id, send_budget);

    let Some(timeout) = wait.timeout else {
        return true;
    };
    while std::time::Instant::now() < deadline {
        if server_is_gone(session_id, pid) {
            return true;
        }
        std::thread::sleep(KILL_POLL_INTERVAL);
    }
    if server_is_gone(session_id, pid) {
        return true;
    }
    eprintln!(
        "session '{}': server still running after {}s",
        name,
        timeout.as_secs()
    );
    false
}

/// Deliver `KillSession` and wait for the server to acknowledge it.
///
/// Failures here are not reported: connecting to a socket that has already gone is the ordinary
/// outcome of racing another kill, and whether the server is gone is settled by polling, not by
/// this send.
fn send_kill_session_and_await(session_id: &str, budget: Duration) {
    let name = session_id;
    let path = ZELLIJ_SOCK_DIR.join(session_id);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            log::error!(
                "Failed to build a runtime to kill session {:?}: {}",
                name,
                e
            );
            return;
        },
    };
    if let Err(e) = runtime.block_on(async {
        tokio::time::timeout(budget, crate::ipc::async_send_kill_and_await(&path)).await
    }) {
        log::debug!("Session {:?} did not acknowledge the kill: {}", name, e);
    }
}

/// Whether the session's server is gone, as opposed to merely no longer answering.
///
/// A server that has been told to die stops answering immediately and then spends real time killing
/// pane shells, so "stopped answering" is the wrong question -- it is what made `zellij ls` report
/// a session as deleted while its server still held four shells. The server unlinks its socket only
/// once teardown is complete, so the file going away is the honest signal. Where the kernel would
/// name the peer (see [`server_pid`]), the process itself is checked and the socket is not
/// consulted at all.
#[cfg(unix)]
fn server_is_gone(session_id: &str, pid: Option<u32>) -> bool {
    if let Some(pid) = pid {
        return !process_is_alive(pid);
    }
    let path = ZELLIJ_SOCK_DIR.join(session_id);
    match crate::consts::ipc_connect(&path) {
        Ok(_) => false,
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                || e.kind() == io::ErrorKind::ConnectionRefused =>
        {
            // a refused connection on a file that is still there is an abandoned socket; take it
            // away so the absence check settles instead of spinning until the timeout
            drop(fs::remove_file(&path));
            !path.exists()
        },
        Err(_) => false,
    }
}

/// Windows records the server's PID beside the pipe, so "gone" is answerable directly.
#[cfg(not(unix))]
fn server_is_gone(session_id: &str, _pid: Option<u32>) -> bool {
    !assert_socket(session_id)
}

/// The PID of the process listening on this session's socket, where the kernel will say.
///
/// The server double-forks and writes no PID file, but a connected unix socket carries its peer's
/// credentials, which is all the kill path needs. Platforms that decline to report a PID leave the
/// caller watching the socket file instead.
#[cfg(unix)]
fn server_pid(session_id: &str) -> Option<u32> {
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::UnixStream;
    let path = ZELLIJ_SOCK_DIR.join(session_id);
    let stream = UnixStream::connect(&path).ok()?;
    peer_pid(stream.as_raw_fd())
}

#[cfg(not(unix))]
fn server_pid(_session_id: &str) -> Option<u32> {
    None
}

/// `std::os::unix::net::UnixStream::peer_cred` is still unstable, so ask the socket directly.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_pid(fd: std::os::unix::io::RawFd) -> Option<u32> {
    let mut creds: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of_val(&creds) as libc::socklen_t;
    let got = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut creds as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    (got == 0 && creds.pid > 0).then_some(creds.pid as u32)
}

#[cfg(target_vendor = "apple")]
fn peer_pid(fd: std::os::unix::io::RawFd) -> Option<u32> {
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of_val(&pid) as libc::socklen_t;
    let got = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            &mut pid as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    (got == 0 && pid > 0).then_some(pid as u32)
}

/// Everything else falls back to watching the socket file.
#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "android", target_vendor = "apple"))
))]
fn peer_pid(_fd: std::os::unix::io::RawFd) -> Option<u32> {
    None
}

/// Signal 0 asks the kernel whether the process exists without touching it. The server is
/// daemonized, so it is never a zombie of ours and never lingers in the table after it exits.
#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

/// What a delete found to remove, and whether the server it belonged to went away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletedSession {
    /// `false` if the server was still running when the wait ran out.
    pub killed: bool,
    /// `false` if there was no session_info folder to remove - the session was already gone.
    pub found: bool,
}

/// Delete the session, and say what was there to delete.
///
/// Whether finding nothing is a failure is the CALLER's question, not this function's: to
/// `delete-session` it is a name that does not exist, and to `session down` it is the state that
/// was asked for. Both need the same removal, so only the verdict is left to them.
pub fn delete_session_reporting(
    name: &str,
    force: bool,
    snapshot_settings: &SnapshotSettings,
    wait: KillWait,
) -> DeletedSession {
    // upstream: the socket and the cache folder are named by the session id; the index row by
    // the name
    let session_id = match resolve_session_id(name) {
        Some(id) => id,
        None => {
            // a string that is another session's id names no session of its own
            if display_name_for_session_id(name) != name {
                return DeletedSession {
                    killed: true,
                    found: false,
                };
            }
            name.to_owned()
        },
    };
    if let Err(e) = validate_session_folder_name(&session_id) {
        eprintln!("{}", e);
        return DeletedSession {
            killed: true,
            found: false,
        };
    }
    let killed = if force {
        kill_and_wait_by_id(name, &session_id, wait)
    } else {
        true
    };
    if let Ok(index) = crate::session_index::SessionIndex::open_default() {
        let _ = index.delete(name);
    }
    let mut found = true;
    if let Err(e) = remove_session_info_folder(name, &session_id, snapshot_settings) {
        if e.kind() == std::io::ErrorKind::NotFound {
            found = false;
        } else {
            log::error!("Failed to remove session {:?}: {:?}", name, e);
        }
    } else {
        println!("Session: {:?} successfully deleted.", name);
    }
    DeletedSession { killed, found }
}

/// Delete the session. Returns `false` if the server was still running when the wait ran out.
pub fn delete_session(
    name: &str,
    force: bool,
    snapshot_settings: &SnapshotSettings,
    wait: KillWait,
) -> bool {
    let deleted = delete_session_reporting(name, force, snapshot_settings, wait);
    if !deleted.found {
        eprintln!("Session: {:?} not found.", name);
        process::exit(2);
    }
    deleted.killed
}

const DELETE_SESSION_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long to keep sweeping the session_info folder after the server socket has gone away.
const DELETE_SESSION_SWEEP_DURATION: Duration = Duration::from_millis(500);

/// Archive the session's shape, remove the session_info folder, then keep sweeping it briefly in
/// case the exiting server writes its snapshot back after the socket has already gone.
///
/// Archiving first is what turns the destructive path into the capturing one: deleting a session is
/// exactly the operation that later motivates restoring it. The server usually archives the same
/// shape on its way out, and the archive drops a copy identical to the newest one, so an ordinary
/// `delete-session --force` still leaves one snapshot rather than two.
fn remove_session_info_folder(
    name: &str,
    session_id: &str,
    snapshot_settings: &SnapshotSettings,
) -> std::io::Result<()> {
    if let Err(e) = archive_session_info(name, SnapshotReason::Delete, snapshot_settings) {
        log::error!(
            "Failed to archive session {:?} before deleting it: {}",
            name,
            e
        );
    }
    let folder = session_info_folder_for_session(session_id);
    std::fs::remove_dir_all(&folder)?;
    let deadline = std::time::Instant::now() + DELETE_SESSION_SWEEP_DURATION;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(DELETE_SESSION_POLL_INTERVAL);
        if folder.exists() {
            let _ = std::fs::remove_dir_all(&folder);
        }
    }
    Ok(())
}

/// One session as `zellij ls --json` reports it.
///
/// The first four fields are what the human listing shows. The rest come from the session's own
/// `session-metadata.kdl`, which the server already writes and `ls` never read: they are absent for
/// a dead session, which has no metadata to read, and for a live session whose metadata this scan
/// could not parse.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct SessionListEntry {
    pub name: String,
    /// Age of the session's socket, in seconds. The human listing formats this same number.
    pub created_seconds_ago: u64,
    /// True for the session this command was run from.
    pub is_current: bool,
    /// True for a resurrectable session - one with a saved layout and no server.
    pub is_dead: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connected_clients: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_client_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_clients_allowed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_count: Option<usize>,
    /// The executable the session's server is actually running, read out of the OS by pid.
    ///
    /// Absent for a dead session, which has no server, and for a live one whose pid the platform
    /// will not answer about or which has two servers for its name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_exe: Option<String>,
    /// The build identity of that executable, hex: the Mach-O `LC_UUID` on macOS, the GNU build-id
    /// on Linux. **This, and not the path, is what says which BUILD a session is on** - a pinned
    /// copy and the binary it was copied from are two files holding one program, and they agree
    /// here and nowhere else. Absent when the toolchain stamped none, or the file could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_build_id: Option<String>,
    /// Whether that build is the one running this command: `same`, `different`, or `unknown`.
    ///
    /// `unknown` is a real answer and not a failure - see `compare_builds`, which reports it rather
    /// than guess, because a wrong "different" sends someone to restart a session that was fine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_build: Option<String>,
    /// The file the server started from is no longer at its path: an upgrade wrote over it in
    /// place. Linux says so through `/proc/<pid>/exe`; every platform says so when the file at
    /// that path was modified after the session's socket was bound. The field is there only when
    /// the answer is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_exe_replaced: Option<bool>,
    /// The version the session's server is running: what its `zellij --version` prints after
    /// "zellij ". Absent for a dead session, and whenever it is not known - see
    /// `server_identity_fields` for the two ways it is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
    /// Whether moving this session onto the build running this command needs a restart. It is the
    /// same decision `session restart --dry-run` prints, so a newer build that declares the same
    /// server reads `false`. Anything not known reads `true`. Absent for a dead session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart_needed: Option<bool>,
    /// Why, in the words of the `session restart --dry-run` line. Present with `restart_needed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restart_reason: Option<String>,
}

/// What `ls --json` reports about the binary behind one live session.
///
/// **Nothing here crosses a contract.** The answer is read from the OS by pid, on the side that
/// runs `ls`, exactly as the stale-build warning already does - no `SessionInfo` field, no
/// protobuf tag, no client/server message. FORK.md declined putting a version on the plugin API
/// for a warning, and this stays inside that decision by never asking the session anything.
///
/// **The version is never asked of the binary.** Running every server's executable to ask its
/// version turns a read of the socket directory into an execution of whatever those paths point
/// at. It also hangs while one of them is on a mount that has gone away. So `server_version` comes
/// from one of two places, and from nowhere else:
///
/// 1. The build is `same` as this one. Then the version is this binary's own. A stamp naming
///    another version first overrules a `same` read off the path (`executable_of_server`).
/// 2. Otherwise, the stamp the server wrote into its session_info folder as it started. The stamp
///    names the pid that wrote it, and it counts only when that pid is the pid serving the
///    session now. A stamp left by an earlier server under the same name never counts.
///
/// Neither: the field is absent. A wrong version is worse than none. The build id stays the
/// answer to "which build": two builds of one version have different build ids.
fn server_identity_fields(name: &str, is_dead: bool) -> ServerIdentityFields {
    if is_dead {
        return ServerIdentityFields::default();
    }
    let Some(server) = crate::session_lifecycle::the_server_for_session(name) else {
        // nothing is known about the server, but the session is live: a restart reads as needed,
        // as `session restart --dry-run` says
        let (restart_needed, restart_reason) =
            restart_fields(None, crate::session_lifecycle::BuildMatch::Unknown);
        return ServerIdentityFields {
            restart_needed,
            restart_reason,
            ..Default::default()
        };
    };
    let stamp = std::fs::read_to_string(server_version_stamp_file_name(&session_id_for(name))).ok();
    let Some(theirs) = crate::session_lifecycle::executable_of_server(&server) else {
        let version = server_version(
            crate::session_lifecycle::BuildMatch::Unknown,
            stamp.as_deref(),
            server.pid,
        );
        let (restart_needed, restart_reason) = restart_fields(
            version.as_deref(),
            crate::session_lifecycle::BuildMatch::Unknown,
        );
        return ServerIdentityFields {
            server_version: version,
            restart_needed,
            restart_reason,
            ..Default::default()
        };
    };
    let ours = crate::session_lifecycle::own_executable();
    let verdict = crate::session_lifecycle::compare_builds(ours.as_ref(), Some(&theirs));
    let version = server_version(verdict, stamp.as_deref(), server.pid);
    let (restart_needed, restart_reason) = restart_fields(version.as_deref(), verdict);
    ServerIdentityFields {
        server_exe: Some(theirs.path.display().to_string()),
        server_build_id: theirs.build_id.as_ref().map(|id| {
            id.iter()
                .map(|byte| format!("{:02x}", byte))
                .collect::<String>()
        }),
        server_build: Some(
            match verdict {
                crate::session_lifecycle::BuildMatch::Same => "same",
                crate::session_lifecycle::BuildMatch::Different => "different",
                crate::session_lifecycle::BuildMatch::Unknown => "unknown",
            }
            .to_owned(),
        ),
        server_exe_replaced: theirs.replaced.then_some(true),
        server_version: version,
        restart_needed,
        restart_reason,
    }
}

/// `restart_needed` and `restart_reason` for a server running `version` whose build compares with
/// this one as `build`.
fn restart_fields(
    version: Option<&str>,
    build: crate::session_lifecycle::BuildMatch,
) -> (Option<bool>, Option<String>) {
    use crate::session_lifecycle::{restart_need, RestartNeed, SERVER_UNCHANGED};
    match restart_need(VERSION, &SERVER_UNCHANGED, version, build) {
        RestartNeed::Needed(why) => (Some(true), Some(why)),
        RestartNeed::NotNeeded(why) => (Some(false), Some(why)),
    }
}

/// The running server's version and whether it is this build, for a session that is live.
///
/// The same two answers `ls --json` gives as `server_version` and `server_build`, and from the same
/// place, so `session status` and `session restart --dry-run` cannot disagree with it.
pub fn running_server_identity(
    name: &str,
) -> (Option<String>, crate::session_lifecycle::BuildMatch) {
    let fields = server_identity_fields(name, false);
    let build = match fields.server_build.as_deref() {
        Some("same") => crate::session_lifecycle::BuildMatch::Same,
        Some("different") => crate::session_lifecycle::BuildMatch::Different,
        _ => crate::session_lifecycle::BuildMatch::Unknown,
    };
    (fields.server_version, build)
}

/// The version of the server with `pid`, from what `server_identity_fields` knows about it. A
/// `Same` verdict has already been checked against the stamp (`executable_of_server`).
fn server_version(
    verdict: crate::session_lifecycle::BuildMatch,
    stamp: Option<&str>,
    pid: u32,
) -> Option<String> {
    if verdict == crate::session_lifecycle::BuildMatch::Same {
        return Some(VERSION.to_owned());
    }
    version_from_stamp(stamp?, pid)
}

/// The version the server with `pid` stamped for session `name` as it started. `None` when there
/// is no stamp, or the stamp was written by another pid.
pub fn stamped_server_version(name: &str, pid: u32) -> Option<String> {
    let stamp =
        std::fs::read_to_string(server_version_stamp_file_name(&session_id_for(name))).ok()?;
    version_from_stamp(&stamp, pid)
}

/// What a server writes into its version stamp: its pid, then its version, a line each.
pub fn server_version_stamp_contents(pid: u32, version: &str) -> String {
    format!("{}\n{}\n", pid, version)
}

/// The version a stamp records, if the stamp was written by `pid`.
///
/// Anything else is `None`: another pid, a malformed stamp, or a truncated one. Both lines must
/// end in a newline, so a stamp read halfway through its write never counts.
fn version_from_stamp(stamp: &str, pid: u32) -> Option<String> {
    let mut lines = stamp.split_inclusive('\n');
    let stamp_pid = lines.next()?.strip_suffix('\n')?;
    let version = lines.next()?.strip_suffix('\n')?;
    if lines.next().is_some() || stamp_pid.parse::<u32>().ok()? != pid {
        return None;
    }
    if version.is_empty() || version.chars().any(char::is_whitespace) {
        return None;
    }
    Some(version.to_owned())
}

/// Record this server's pid and version in its session's session_info folder.
///
/// The server calls this once, as it starts. A failure is logged and nothing more: without the
/// stamp `ls --json` omits `server_version` for a server of another build, which is safe.
pub fn write_server_version_stamp(session_name: &str) {
    // a name or an id: the folder is named by the id either way
    let session_id = session_id_for(session_name);
    let folder = session_info_folder_for_session(&session_id);
    let stamp = server_version_stamp_file_name(&session_id);
    let pid = process::id();
    // written beside the stamp and renamed over it, so a reader never sees half a stamp
    let partial = folder.join(format!(
        "{}.{}.partial",
        crate::consts::SERVER_VERSION_STAMP_FILE_NAME,
        pid
    ));
    let written = fs::create_dir_all(&folder)
        .and_then(|_| fs::write(&partial, server_version_stamp_contents(pid, VERSION)))
        .and_then(|_| fs::rename(&partial, &stamp));
    if let Err(e) = written {
        let _ = fs::remove_file(&partial);
        log::error!(
            "Failed to write the server version stamp {:?}: {:?}",
            stamp,
            e
        );
    }
}

/// Remove this server's version stamp from its session's session_info folder, as it exits.
///
/// Only a stamp this process wrote: a new server under the same name may already have replaced it.
pub fn remove_own_server_version_stamp(session_name: &str) {
    let stamp = server_version_stamp_file_name(&session_id_for(session_name));
    let ours = fs::read_to_string(&stamp)
        .ok()
        .and_then(|contents| version_from_stamp(&contents, process::id()))
        .is_some();
    if ours {
        let _ = fs::remove_file(&stamp);
    }
}

#[derive(Default)]
struct ServerIdentityFields {
    server_exe: Option<String>,
    server_build_id: Option<String>,
    server_build: Option<String>,
    server_exe_replaced: Option<bool>,
    server_version: Option<String>,
    restart_needed: Option<bool>,
    restart_reason: Option<String>,
}

/// Build the `ls --json` listing from the session names and the metadata each live session wrote.
pub fn session_list_entries(
    sessions: Vec<(String, Duration, bool)>,
    current_session: &str,
    live_session_states: &BTreeMap<String, SessionInfo>,
    reverse: bool,
) -> Vec<SessionListEntry> {
    let mut sessions = sessions;
    sessions.sort_by(|a, b| {
        // same tie-break as the human listing: the age is whole seconds, and the names arrive out
        // of a HashMap, so without this two same-second sessions swap places between runs
        if reverse {
            a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0))
        } else {
            b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0))
        }
    });
    sessions
        .into_iter()
        .map(|(name, timestamp, is_dead)| {
            let info = live_session_states.get(&name);
            let server = server_identity_fields(&name, is_dead);
            SessionListEntry {
                created_seconds_ago: timestamp.as_secs(),
                is_current: name == current_session,
                is_dead,
                connected_clients: info.map(|i| i.connected_clients),
                web_client_count: info.map(|i| i.web_client_count),
                web_clients_allowed: info.map(|i| i.web_clients_allowed),
                tab_count: info.map(|i| i.tabs.len()),
                pane_count: info.map(|i| i.panes.panes.values().map(|p| p.len()).sum()),
                server_exe: server.server_exe,
                server_build_id: server.server_build_id,
                server_build: server.server_build,
                server_exe_replaced: server.server_exe_replaced,
                server_version: server.server_version,
                restart_needed: server.restart_needed,
                restart_reason: server.restart_reason,
                name,
            }
        })
        .collect()
}

pub fn list_sessions(no_formatting: bool, short: bool, reverse: bool, json: bool) {
    let exit_code = match get_sessions() {
        Ok(running_sessions) => {
            let resurrectable_sessions = get_resurrectable_sessions();
            let mut all_sessions: HashMap<String, (Duration, bool)> = resurrectable_sessions
                .iter()
                .map(|(name, timestamp)| (name.clone(), (timestamp.clone(), true)))
                .collect();
            for (session_name, duration) in running_sessions {
                all_sessions.insert(session_name.clone(), (duration, false));
            }
            let sessions: Vec<(String, Duration, bool)> = all_sessions
                .iter()
                .map(|(name, (timestamp, is_dead))| (name.clone(), timestamp.clone(), *is_dead))
                .collect();
            if sessions.is_empty() {
                // an empty listing is still a listing: a JSON consumer gets an empty array on
                // stdout, and the human note stays on stderr where it always was
                if json {
                    println!("[]");
                }
                eprintln!("No active zellij sessions found.");
                print_searched_socket_dirs();
                print_other_socket_dir_warning();
                1
            } else {
                if json {
                    let current_session = envs::get_session_name().unwrap_or_else(|_| "".into());
                    let live_session_states =
                        read_live_session_states_default_dirs(&current_session);
                    let entries = session_list_entries(
                        sessions,
                        &current_session,
                        &live_session_states,
                        reverse,
                    );
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&entries).unwrap_or_else(|_| "[]".to_string())
                    );
                } else {
                    let current_session = envs::get_session_name().unwrap_or_else(|_| "".into());
                    let live_session_states =
                        read_live_session_states_default_dirs(&current_session);
                    print_sessions(
                        sessions,
                        no_formatting,
                        short,
                        reverse,
                        &live_session_states,
                    );
                }
                print_other_socket_dir_warning();
                0
            }
        },
        Err(e) => {
            eprintln!("Error occurred: {:?}", e);
            1
        },
    };
    process::exit(exit_code);
}

#[derive(Debug, Clone)]
pub enum SessionNameMatch {
    AmbiguousPrefix(Vec<String>),
    UniquePrefix(String),
    Exact(String),
    None,
}

pub fn match_session_name(prefix: &str) -> Result<SessionNameMatch, io::ErrorKind> {
    let sessions = get_sessions()?;

    let filtered_sessions: Vec<_> = sessions
        .iter()
        .filter(|s| s.0.starts_with(prefix))
        .collect();

    if filtered_sessions.iter().any(|s| s.0 == prefix) {
        return Ok(SessionNameMatch::Exact(prefix.to_string()));
    }

    Ok({
        match &filtered_sessions[..] {
            [] => SessionNameMatch::None,
            [s] => SessionNameMatch::UniquePrefix(s.0.to_string()),
            _ => SessionNameMatch::AmbiguousPrefix(
                filtered_sessions.into_iter().map(|s| s.0.clone()).collect(),
            ),
        }
    })
}

pub fn session_exists(name: &str) -> Result<bool, io::ErrorKind> {
    match match_session_name(name) {
        Ok(SessionNameMatch::Exact(_)) => Ok(true),
        Ok(_) => Ok(false),
        Err(e) => Err(e),
    }
}

// if the session is resurrecable, the returned layout is the one to be used to resurrect it
pub fn resurrection_layout(session_name_to_resurrect: &str) -> Result<Option<Layout>, String> {
    let session_id = resolve_session_id(session_name_to_resurrect)
        .unwrap_or_else(|| session_name_to_resurrect.to_owned());
    let layout_file_name = session_layout_cache_file_name(&session_id);
    let raw_layout = match std::fs::read_to_string(&layout_file_name) {
        Ok(raw_layout) => raw_layout,
        Err(_e) => {
            return Ok(None);
        },
    };
    match Layout::from_kdl(
        &raw_layout,
        Some(layout_file_name.display().to_string()),
        None,
        None,
    ) {
        Ok(layout) => Ok(Some(layout)),
        Err(e) => {
            let error_text = crate::input::keybind_presets::config_error_text(&e);
            log::error!(
                "Failed to parse resurrection layout file {}: {}",
                layout_file_name.display(),
                error_text
            );
            return Err(format!(
                "Failed to parse resurrection layout file {}: {}.",
                layout_file_name.display(),
                error_text
            ));
        },
    }
}

pub fn assert_session(name: &str) {
    match session_exists(name) {
        Ok(result) => {
            if result {
                return;
            } else {
                println!("No session named {:?} found.", name);
                if let Some(sugg) = get_sessions()
                    .unwrap()
                    .iter()
                    .map(|s| s.0.clone())
                    .collect::<Vec<_>>()
                    .suggest(name)
                {
                    println!("  help: Did you mean `{}`?", sugg);
                }
            }
        },
        Err(e) => {
            eprintln!("Error occurred: {:?}", e);
        },
    };
    process::exit(1);
}

pub fn assert_dead_session(name: &str, force: bool) {
    match session_exists(name) {
        Ok(exists) => {
            if exists && !force {
                println!(
                    "A session by the name {:?} exists and is active, use --force to delete it.",
                    name
                )
            } else if exists && force {
                println!("A session by the name {:?} exists and is active, but will be force killed and deleted.", name);
                return;
            } else {
                return;
            }
        },
        Err(e) => {
            eprintln!("Error occurred: {:?}", e);
        },
    };
    process::exit(1);
}

pub fn validate_session_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err(
            "Session name cannot be empty. Please provide a specific session name.".to_string(),
        );
    }
    if name == "." || name == ".." {
        return Err(format!("Invalid session name: \"{}\".", name));
    }
    if name.contains('/') {
        return Err("Session name cannot contain '/'.".to_string());
    }
    #[cfg(windows)]
    if name.contains('\\') {
        return Err("Session name cannot contain '\\'.".to_string());
    }
    #[cfg(windows)]
    if let Some(problem) = windows_file_name_problem(name) {
        return Err(problem);
    }
    Ok(())
}

/// Why Windows can't use `name` as a file name, which a session's socket falls back to when the
/// session index can't be written.
#[cfg(windows)]
fn windows_file_name_problem(name: &str) -> Option<String> {
    if let Some(c) = name
        .chars()
        .find(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Some(format!("Session name cannot contain {:?}.", c));
    }
    if name.ends_with(['.', ' ']) {
        return Some("Session name cannot end with a dot or a space.".to_string());
    }
    // Device names are reserved even with an extension, as in "nul.txt".
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_uppercase();
    let letters: Vec<char> = stem.chars().collect();
    let numbered_device = letters.len() == 4
        && matches!(letters[..3], ['C', 'O', 'M'] | ['L', 'P', 'T'])
        && matches!(letters[3], '0'..='9' | '¹' | '²' | '³');
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered_device {
        return Some(format!(
            "Session name cannot be {:?}: Windows reserves that name.",
            name
        ));
    }
    None
}

pub fn validate_session_folder_name(name: &str) -> Result<(), String> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(component)), None)
            if component == std::ffi::OsStr::new(name) =>
        {
            Ok(())
        },
        _ => Err(format!("Invalid session name or id: {:?}.", name)),
    }
}

/// Drop a dead session's resurrection snapshot, so the name is free and the next session by that
/// name is built from the layout rather than from the shape it happened to have when it died.
pub fn discard_resurrection_snapshot(name: &str) {
    if let Err(e) = std::fs::remove_dir_all(session_info_folder_for_session(&session_id_for(name)))
    {
        if e.kind() != std::io::ErrorKind::NotFound {
            log::error!(
                "Failed to discard the resurrection snapshot for session {:?}: {:?}",
                name,
                e
            );
        }
    }
}

pub fn assert_session_ne(name: &str) {
    if let Err(e) = validate_session_name(name) {
        eprintln!("{}", e);
        process::exit(1);
    }

    // `session_exists` is a listing question and a listing can be wrong in the one direction that
    // costs a session here: a server that is bound but does not answer reads as absent, and the
    // create that follows would unlink its socket. Ask the smaller question first.
    if socket_is_occupied(name) && !session_exists(name).unwrap_or(false) {
        refuse_to_replace_live_session(name, "session create");
    }

    match session_exists(name) {
        Ok(result) if !result => {
            let resurrectable_sessions = get_resurrectable_session_names();
            if resurrectable_sessions.iter().find(|s| s == &name).is_some() {
                println!("Session with name {:?} already exists, but is dead. Use the attach command to resurrect it or, the delete-session command to kill it or specify a different name.", name);
            } else {
                return
            }
        }
        Ok(_) => println!("Session with name {:?} already exists. Use attach command to connect to it or specify a different name.", name),
        Err(e) => eprintln!("Error occurred: {:?}", e),
    };
    process::exit(1);
}

pub fn session_listing_error_message(kind: io::ErrorKind) -> String {
    format!(
        "Failed to list existing Zellij sessions in the socket directory:\n  {}\n\n\
         Reason: {}\n\n\
         This usually means the directory (or one of its parents) is not readable \
         by the current user - for example if $ZELLIJ_SOCKET_DIR or $XDG_RUNTIME_DIR \
         points to a directory you do not own.\n\
         To fix this, set a readable and writable socket directory, eg.:\n  \
         ZELLIJ_SOCKET_DIR=/tmp/zellij-$USER zellij",
        ZELLIJ_SOCK_DIR.display(),
        io::Error::from(kind)
    )
}

pub fn read_live_session_states(
    current_session_name: &str,
    sock_dir: &Path,
    session_info_cache_dir: &Path,
) -> BTreeMap<String, SessionInfo> {
    let mut other_session_names: Vec<(String, Duration)> = vec![];
    let mut session_infos_on_machine = BTreeMap::new();
    if let Ok(files) = fs::read_dir(sock_dir) {
        files.for_each(|file| {
            if let Ok(file) = file {
                if let Ok(file_name) = file.file_name().into_string() {
                    if !crate::consts::is_app_socket_name(&file_name)
                        && file
                            .file_type()
                            .map(|file_type| is_ipc_socket(&file_type))
                            .unwrap_or(false)
                    {
                        let creation_time = std::fs::metadata(&file.path())
                            .ok()
                            .and_then(|f| f.created().ok().or_else(|| f.modified().ok()))
                            .and_then(|d| d.elapsed().ok())
                            .unwrap_or_default();
                        other_session_names.push((file_name, creation_time));
                    }
                }
            }
        });
    }

    let names_by_id = session_index::session_names_by_id();
    let mut dropped_this_pass: HashMap<String, String> = HashMap::new();
    for (session_id, creation_time) in other_session_names {
        let session_name = session_name(&names_by_id, session_id.clone());
        let session_cache_file_name = session_info_cache_dir
            .join(&session_id)
            .join("session-metadata.kdl");
        match fs::read_to_string(&session_cache_file_name) {
            Ok(raw_session_info) => {
                match SessionInfo::from_string(&raw_session_info, current_session_name) {
                    Ok(mut session_info) => {
                        session_info.creation_time = creation_time;
                        session_infos_on_machine.insert(session_name, session_info);
                    },
                    Err(e) => {
                        dropped_this_pass.insert(
                            session_name,
                            format!("its metadata file does not parse: {}", e),
                        );
                    },
                }
            },
            Err(e) => {
                dropped_this_pass.insert(
                    session_name,
                    format!(
                        "{} could not be read: {}",
                        session_cache_file_name.display(),
                        e
                    ),
                );
            },
        }
    }
    report_dropped_sessions(dropped_this_pass);
    session_infos_on_machine
}

/// Why each session is currently missing from the scan, so the same fault is logged once.
static DROPPED_SESSIONS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, String>>> =
    std::sync::OnceLock::new();

/// Name the live sessions this scan could not list, once each.
///
/// A session with a socket but no readable, parseable `session-metadata.kdl` is dropped and the
/// scan still reports success, so the session manager shows an empty list while `zellij ls` - which
/// reads the sockets alone - keeps listing the session. That divergence went unexplained for
/// months. It is a fault, not chatter, so it warns.
///
/// The scan runs on every poll of every session-manager plugin, which is about once a second each,
/// so a persistent fault would otherwise fill the log with one identical line per second. Log only
/// when a session enters the dropped state or its reason changes, and forget the sessions this pass
/// listed fine, so a recurrence is reported rather than swallowed.
fn report_dropped_sessions(dropped_this_pass: HashMap<String, String>) {
    let previously_dropped = DROPPED_SESSIONS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut previously_dropped = match previously_dropped.lock() {
        Ok(previously_dropped) => previously_dropped,
        Err(poisoned) => poisoned.into_inner(), // a poisoned log-gating map is no reason to panic
    };
    for (session_name, reason) in &dropped_this_pass {
        if previously_dropped.get(session_name) != Some(reason) {
            log::warn!(
                "session {} is running but cannot be listed: {}",
                session_name,
                reason
            );
        }
    }
    *previously_dropped = dropped_this_pass;
}

pub fn read_live_session_states_default_dirs(
    current_session_name: &str,
) -> BTreeMap<String, SessionInfo> {
    read_live_session_states(
        current_session_name,
        &*ZELLIJ_SOCK_DIR,
        &*ZELLIJ_SESSION_INFO_CACHE_DIR,
    )
}

pub fn generate_unique_session_name() -> Option<String> {
    let sessions = get_sessions().map(|sessions| {
        sessions
            .iter()
            .map(|s| s.0.clone())
            .collect::<Vec<String>>()
    });
    let dead_sessions = get_resurrectable_session_names();
    let sessions = match sessions {
        Ok(sessions) => sessions,
        Err(kind) => {
            eprintln!("{}", session_listing_error_message(kind));
            return None;
        },
    };

    let name = get_name_generator()
        .take(1000)
        .find(|name| !sessions.contains(name) && !dead_sessions.contains(name));

    if let Some(name) = name {
        return Some(name);
    } else {
        return None;
    }
}

/// Create a new random name generator
///
/// Used to provide a memorable handle for a session when users don't specify a session name when the session is
/// created.
///
/// Uses the list of adjectives and nouns defined below, with the intention of avoiding unfortunate
/// and offensive combinations. Care should be taken when adding or removing to either list due to the birthday paradox/
/// hash collisions, e.g. with 4096 unique names, the likelihood of a collision in 10 session names is 1%.
pub fn get_name_generator() -> impl Iterator<Item = String> {
    names::Generator::new(&ADJECTIVES, &NOUNS, names::Name::Plain)
}

/// Generates a random human-readable name using curated adjectives and nouns.
/// Returns a single name in the format: AdjectiveNoun (e.g., "BraveRustacean")
pub fn generate_random_name() -> String {
    get_name_generator().next().unwrap()
}

const ADJECTIVES: &[&'static str] = &[
    "adamant",
    "adept",
    "adventurous",
    "arcadian",
    "auspicious",
    "awesome",
    "blossoming",
    "brave",
    "charming",
    "chatty",
    "circular",
    "considerate",
    "cubic",
    "curious",
    "delighted",
    "didactic",
    "diligent",
    "effulgent",
    "erudite",
    "excellent",
    "exquisite",
    "fabulous",
    "fascinating",
    "friendly",
    "glowing",
    "gracious",
    "gregarious",
    "hopeful",
    "implacable",
    "inventive",
    "joyous",
    "judicious",
    "jumping",
    "kind",
    "likable",
    "loyal",
    "lucky",
    "marvellous",
    "mellifluous",
    "nautical",
    "oblong",
    "outstanding",
    "polished",
    "polite",
    "profound",
    "quadratic",
    "quiet",
    "rectangular",
    "remarkable",
    "rusty",
    "sensible",
    "sincere",
    "sparkling",
    "splendid",
    "stellar",
    "tenacious",
    "tremendous",
    "triangular",
    "undulating",
    "unflappable",
    "unique",
    "verdant",
    "vitreous",
    "wise",
    "zippy",
];

const NOUNS: &[&'static str] = &[
    "aardvark",
    "accordion",
    "apple",
    "apricot",
    "bee",
    "brachiosaur",
    "cactus",
    "capsicum",
    "clarinet",
    "cowbell",
    "crab",
    "cuckoo",
    "cymbal",
    "diplodocus",
    "donkey",
    "drum",
    "duck",
    "echidna",
    "elephant",
    "foxglove",
    "galaxy",
    "glockenspiel",
    "goose",
    "hill",
    "horse",
    "iguanodon",
    "jellyfish",
    "kangaroo",
    "lake",
    "lemon",
    "lemur",
    "magpie",
    "megalodon",
    "mountain",
    "mouse",
    "muskrat",
    "newt",
    "oboe",
    "ocelot",
    "orange",
    "panda",
    "peach",
    "pepper",
    "petunia",
    "pheasant",
    "piano",
    "pigeon",
    "platypus",
    "quasar",
    "rhinoceros",
    "river",
    "rustacean",
    "salamander",
    "sitar",
    "stegosaurus",
    "tambourine",
    "tiger",
    "tomato",
    "triceratops",
    "ukulele",
    "viola",
    "weasel",
    "xylophone",
    "yak",
    "zebra",
];

#[cfg(test)]
mod session_id_tests {
    use super::*;

    #[test]
    fn generated_id_is_short_hex() {
        let id = generate_session_id();
        assert_eq!(id.len(), crate::consts::SESSION_ID_LENGTH);
        assert!(
            id.bytes().all(|b| b.is_ascii_hexdigit()),
            "id should be hex: {}",
            id
        );
        assert_ne!(id, generate_session_id());
    }

    fn index(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect()
    }

    fn resolve(
        id: Option<&str>,
        name: &str,
        names_by_id: &HashMap<String, String>,
        running: &[&str],
    ) -> PaneSession {
        let running: Vec<String> = running.iter().map(|name| name.to_string()).collect();
        pane_session_from(
            id.map(str::to_owned),
            Some(name.to_owned()),
            |id| names_by_id.get(id).cloned(),
            |name| {
                names_by_id
                    .iter()
                    .find(|(_, known)| known.as_str() == name)
                    .map(|(id, _)| id.clone())
            },
            &running,
        )
    }

    #[test]
    fn a_pane_of_a_running_session_reaches_it_by_its_name() {
        let names = index(&[("a1", "work")]);
        assert_eq!(
            resolve(Some("a1"), "work", &names, &["work"]),
            PaneSession::Running("work".to_owned())
        );
    }

    #[test]
    fn a_pane_of_a_renamed_session_reaches_it_by_its_new_name() {
        let names = index(&[("a1", "renamed")]);
        assert_eq!(
            resolve(Some("a1"), "work", &names, &["renamed"]),
            PaneSession::Running("renamed".to_owned())
        );
    }

    #[test]
    fn a_session_that_took_the_old_name_is_never_reached_from_a_renamed_sessions_pane() {
        let names = index(&[("a1", "renamed"), ("b2", "work")]);
        assert_eq!(
            resolve(Some("a1"), "work", &names, &["renamed", "work"]),
            PaneSession::Running("renamed".to_owned())
        );
    }

    #[test]
    fn a_pane_of_an_ended_session_is_not_sent_to_whichever_session_runs() {
        let names = index(&[("b2", "work")]);
        assert_eq!(
            resolve(Some("a1"), "work", &names, &["work"]),
            PaneSession::Ended("work".to_owned())
        );
        let names = index(&[("a1", "work")]);
        assert_eq!(
            resolve(Some("a1"), "work", &names, &["other"]),
            PaneSession::Ended("work".to_owned())
        );
    }

    #[test]
    fn a_session_from_before_ids_is_its_own_id() {
        assert_eq!(
            resolve(Some("work"), "work", &HashMap::new(), &["work"]),
            PaneSession::Running("work".to_owned())
        );
    }

    #[test]
    fn a_pane_without_an_id_is_left_to_the_name_it_carries() {
        assert_eq!(
            resolve(None, "work", &HashMap::new(), &["work"]),
            PaneSession::Unknown
        );
        assert_eq!(
            resolve(Some(""), "work", &HashMap::new(), &["work"]),
            PaneSession::Unknown
        );
    }

    /// The renamed-session index of these tests, as `pane_session_in` reads it.
    fn in_sock_dir(
        sock_dir: &Path,
        id: &str,
        name: &str,
        names_by_id: &HashMap<String, String>,
    ) -> PaneSession {
        pane_session_in(
            sock_dir,
            id.to_owned(),
            Some(name.to_owned()),
            |id| names_by_id.get(id).cloned(),
            |name| {
                names_by_id
                    .iter()
                    .find(|(_, known)| known.as_str() == name)
                    .map(|(id, _)| id.clone())
            },
        )
    }

    #[test]
    #[cfg(unix)]
    fn a_busy_server_that_holds_the_socket_is_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let names = index(&[("a1", "work")]);
        // bound and never accepted or answered: the liveness probe would give up on it
        let _listener = crate::consts::ipc_bind(&dir.path().join("a1")).unwrap();
        assert_eq!(
            in_sock_dir(dir.path(), "a1", "work", &names),
            PaneSession::Running("work".to_owned())
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_socket_nothing_holds_is_an_ended_session() {
        let dir = tempfile::tempdir().unwrap();
        let names = index(&[("a1", "work")]);
        assert_eq!(
            in_sock_dir(dir.path(), "a1", "work", &names),
            PaneSession::Ended("work".to_owned())
        );
        std::fs::write(dir.path().join("a1"), b"stale").unwrap();
        assert_eq!(
            in_sock_dir(dir.path(), "a1", "work", &names),
            PaneSession::Ended("work".to_owned())
        );
    }

    #[test]
    #[cfg(unix)]
    fn own_session_name_follows_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        // renamed from "work": the id names "renamed", ZELLIJ_SESSION_NAME still says "work"
        let names = index(&[("a1", "renamed")]);
        let _listener = crate::consts::ipc_bind(&dir.path().join("a1")).unwrap();
        let session = in_sock_dir(dir.path(), "a1", "work", &names);
        assert_eq!(
            own_session_name_from(session, Some("work".to_owned())),
            Some("renamed".to_owned())
        );
    }

    #[test]
    fn own_session_name_falls_back_to_the_name_the_pane_carries() {
        assert_eq!(
            own_session_name_from(PaneSession::Unknown, Some("work".to_owned())),
            Some("work".to_owned())
        );
        assert_eq!(
            own_session_name_from(
                PaneSession::Ended("work".to_owned()),
                Some("work".to_owned())
            ),
            Some("work".to_owned())
        );
        assert_eq!(own_session_name_from(PaneSession::Unknown, None), None);
    }
}

#[cfg(test)]
mod session_folder_name_tests {
    use super::*;

    #[test]
    fn session_folder_name_accepts_plain_names() {
        assert!(validate_session_folder_name(&generate_session_id()).is_ok());
        assert!(validate_session_folder_name("my-session").is_ok());
        assert!(validate_session_folder_name("my session.v2").is_ok());
    }

    #[test]
    fn session_folder_name_rejects_paths() {
        for name in [
            "",
            ".",
            "..",
            "../x",
            "../../../../poc",
            "a/b",
            "/abs",
            "a/",
            "./a",
        ] {
            assert!(
                validate_session_folder_name(name).is_err(),
                "should reject {:?}",
                name
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn session_folder_name_rejects_windows_paths() {
        for name in ["..\\x", "a\\b", "C:\\x", "C:x", "\\\\server\\share"] {
            assert!(
                validate_session_folder_name(name).is_err(),
                "should reject {:?}",
                name
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn validate_session_name_rejects_backslash_on_windows() {
        assert!(validate_session_name("a\\b").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn validate_session_name_rejects_what_windows_cannot_name_a_file() {
        for name in [
            "a:b",
            "a*",
            "a?",
            "a\"b",
            "a<b",
            "a>b",
            "a|b",
            "a\tb",
            "trailing.",
            "trailing ",
            "CON",
            "nul",
            "Aux.txt",
            "com1",
            "LPT9.log",
            "COM¹",
            "prn ",
        ] {
            assert!(
                validate_session_name(name).is_err(),
                "should reject {:?}",
                name
            );
        }
        for name in [
            "my-session",
            "con-artist",
            "com10",
            "lpt",
            "nullable",
            ".zj-panel",
            "v1.2",
            "café",
        ] {
            assert!(
                validate_session_name(name).is_ok(),
                "should accept {:?}",
                name
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn misresolved_note_is_none_for_a_machine_with_no_session_yet() {
        // a fresh boot: the runtime dir is there, the zellij root under it is not
        let base = tempfile::tempdir().unwrap();
        let looked_in = base.path().join("zellij").join("contract_version_1");
        assert_eq!(super::misresolved_note(&looked_in, &[]), None);
    }

    #[test]
    fn misresolved_note_names_a_base_dir_that_does_not_exist() {
        let base = tempfile::tempdir().unwrap();
        let missing = base.path().join("no-such-runtime-dir");
        let looked_in = missing.join("zellij").join("contract_version_1");
        let note = super::misresolved_note(&looked_in, &[]).expect("a note");
        assert!(note.contains(&looked_in.display().to_string()), "{}", note);
        assert!(note.contains("does not exist"), "{}", note);
        assert!(!note.contains('\n'), "one line: {}", note);
    }

    #[test]
    fn misresolved_note_names_where_live_sessions_answer() {
        let base = tempfile::tempdir().unwrap();
        let looked_in = base.path().join("zellij").join("contract_version_1");
        let other = std::path::PathBuf::from("/elsewhere/zellij/contract_version_1");
        let note = super::misresolved_note(
            &looked_in,
            &[(other.clone(), vec!["work".to_owned(), "play".to_owned()])],
        )
        .expect("a note");
        assert!(note.contains(&looked_in.display().to_string()), "{}", note);
        assert!(note.contains(&other.display().to_string()), "{}", note);
        assert!(note.contains("2 live session(s)"), "{}", note);
        // the fleet overview reads an exit 2 whose stderr names this flag as an older build
        assert!(!note.contains("--all-sessions"), "{}", note);
        assert!(!note.contains('\n'), "one line: {}", note);
    }

    #[test]
    #[cfg(unix)]
    fn socket_path_is_occupied_sees_a_bound_listener() {
        use crate::consts::ipc_bind;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live");
        let _listener = ipc_bind(&path).unwrap();
        assert!(
            super::socket_path_is_occupied(&path),
            "a bound listener must read as occupied even before it answers anything"
        );
    }

    #[test]
    #[cfg(unix)]
    fn socket_path_is_occupied_is_false_without_a_listener() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            !super::socket_path_is_occupied(&dir.path().join("absent")),
            "a path with no socket is not occupied"
        );
        let stale = dir.path().join("stale");
        std::fs::write(&stale, b"not a socket").unwrap();
        assert!(
            !super::socket_path_is_occupied(&stale),
            "a regular file left at the socket path is not a live server"
        );
    }

    use super::*;
    use crate::data::{PaneInfo, PaneManifest, TabInfo};

    fn live(connected_clients: usize, tabs: usize, panes_per_tab: usize) -> SessionInfo {
        let mut panes = PaneManifest::default();
        for tab in 0..tabs {
            panes
                .panes
                .insert(tab, vec![PaneInfo::default(); panes_per_tab]);
        }
        SessionInfo {
            tabs: vec![TabInfo::default(); tabs],
            panes,
            connected_clients,
            web_client_count: 1,
            web_clients_allowed: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_live_session_carries_what_its_metadata_knows() {
        let mut states = BTreeMap::new();
        states.insert("alive".to_string(), live(2, 3, 2));
        let entries = session_list_entries(
            vec![("alive".to_string(), Duration::from_secs(90), false)],
            "alive",
            &states,
            false,
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "alive");
        assert_eq!(entries[0].created_seconds_ago, 90);
        assert!(entries[0].is_current);
        assert!(!entries[0].is_dead);
        assert_eq!(entries[0].connected_clients, Some(2));
        assert_eq!(entries[0].tab_count, Some(3));
        assert_eq!(entries[0].pane_count, Some(6));
        assert_eq!(entries[0].web_clients_allowed, Some(true));
    }

    #[test]
    fn a_dead_session_carries_only_what_the_socket_scan_knows() {
        let entries = session_list_entries(
            vec![("gone".to_string(), Duration::from_secs(5), true)],
            "other",
            &BTreeMap::new(),
            false,
        );
        assert!(entries[0].is_dead);
        assert!(!entries[0].is_current);
        assert_eq!(entries[0].connected_clients, None);
        assert_eq!(entries[0].tab_count, None);
        // a dead session has no server, so it is never asked about one - and the server fields go
        // the way of the metadata fields: absent from the JSON rather than null
        assert_eq!(entries[0].server_exe, None);
        assert_eq!(entries[0].server_build, None);
        let rendered = serde_json::to_string(&entries[0]).expect("TEST");
        assert!(!rendered.contains("connected_clients"), "{}", rendered);
        assert!(!rendered.contains("server_"), "{}", rendered);
        assert!(!rendered.contains("restart_"), "{}", rendered);
    }

    /// A live session nothing is actually serving - which is every session in these tests, and any
    /// session on a platform that will not answer about a pid. The fields are omitted rather than
    /// filled with a guess, so a consumer that sees `server_exe` can trust it.
    #[test]
    fn a_session_whose_server_cannot_be_identified_carries_no_server_fields() {
        let mut states = BTreeMap::new();
        states.insert("unserved".to_string(), live(1, 1, 1));
        let entries = session_list_entries(
            vec![("unserved".to_string(), Duration::from_secs(10), false)],
            "",
            &states,
            false,
        );
        assert_eq!(entries[0].server_exe, None);
        assert_eq!(entries[0].server_build_id, None);
        assert_eq!(entries[0].server_build, None);
        assert_eq!(entries[0].server_exe_replaced, None);
        assert_eq!(entries[0].server_version, None);
        // the metadata fields are still there, so this is the server lookup coming back empty and
        // not the whole entry being empty
        assert_eq!(entries[0].connected_clients, Some(1));
        let rendered = serde_json::to_string(&entries[0]).expect("TEST");
        assert!(!rendered.contains("server_"), "{}", rendered);
        // a live session nothing is known about needs a restart, as the dry-run says
        assert_eq!(entries[0].restart_needed, Some(true));
        assert!(entries[0]
            .restart_reason
            .as_deref()
            .expect("TEST")
            .contains("not known"));
    }

    /// The three verdicts are the strings a consumer matches on, and `unknown` is one of them - it
    /// is what `compare_builds` reports rather than guess, so it must not read as a missing field.
    #[test]
    fn the_server_build_verdict_serializes_as_a_word() {
        let entry = SessionListEntry {
            name: "s".to_owned(),
            created_seconds_ago: 1,
            is_current: false,
            is_dead: false,
            connected_clients: None,
            web_client_count: None,
            web_clients_allowed: None,
            tab_count: None,
            pane_count: None,
            server_exe: Some("/opt/zellij/bin/zellij".to_owned()),
            server_build_id: Some("aabbcc".to_owned()),
            server_build: Some("unknown".to_owned()),
            server_exe_replaced: None,
            server_version: None,
            restart_needed: None,
            restart_reason: None,
        };
        let rendered = serde_json::to_string(&entry).expect("TEST");
        assert!(
            rendered.contains(r#""server_exe":"/opt/zellij/bin/zellij""#),
            "{}",
            rendered
        );
        assert!(
            rendered.contains(r#""server_build_id":"aabbcc""#),
            "{}",
            rendered
        );
        assert!(
            rendered.contains(r#""server_build":"unknown""#),
            "{}",
            rendered
        );
        // not replaced means the field is not there at all, rather than `false`
        assert!(!rendered.contains("server_exe_replaced"), "{}", rendered);
    }

    #[test]
    fn the_server_version_is_in_the_json_only_when_known() {
        let mut entry = SessionListEntry {
            name: "s".to_owned(),
            created_seconds_ago: 1,
            is_current: false,
            is_dead: false,
            connected_clients: None,
            web_client_count: None,
            web_clients_allowed: None,
            tab_count: None,
            pane_count: None,
            server_exe: None,
            server_build_id: None,
            server_build: None,
            server_exe_replaced: None,
            server_version: Some("0.45.1-nkmk.36".to_owned()),
            restart_needed: None,
            restart_reason: None,
        };
        let rendered = serde_json::to_string(&entry).expect("TEST");
        assert!(
            rendered.contains(r#""server_version":"0.45.1-nkmk.36""#),
            "{}",
            rendered
        );
        entry.server_version = None;
        let rendered = serde_json::to_string(&entry).expect("TEST");
        assert!(!rendered.contains("server_version"), "{}", rendered);
    }

    /// `restart_needed` is the dry-run's decision: the same build, or a server this build declares
    /// the same, needs none; a version it does not list, or none known, needs one.
    #[test]
    fn restart_fields_follow_the_restart_decision() {
        use crate::session_lifecycle::{BuildMatch, SERVER_UNCHANGED};
        let (needed, why) = restart_fields(Some(VERSION), BuildMatch::Same);
        assert_eq!(needed, Some(false));
        assert!(why.expect("TEST").contains("already runs this build"));

        let (needed, _) = restart_fields(None, BuildMatch::Unknown);
        assert_eq!(needed, Some(true));

        let (needed, _) = restart_fields(Some("0.0.1-unlisted"), BuildMatch::Different);
        assert_eq!(needed, Some(true));

        if SERVER_UNCHANGED.declared_for == VERSION {
            if let Some(listed) = SERVER_UNCHANGED.same_server_as.first() {
                let (needed, why) = restart_fields(Some(listed), BuildMatch::Different);
                assert_eq!(needed, Some(false));
                assert!(why.expect("TEST").contains("declares the same server"));
            }
        }
    }

    #[test]
    fn the_restart_fields_are_in_the_json_only_when_known() {
        let mut entry = SessionListEntry {
            name: "s".to_owned(),
            created_seconds_ago: 1,
            is_current: false,
            is_dead: false,
            connected_clients: None,
            web_client_count: None,
            web_clients_allowed: None,
            tab_count: None,
            pane_count: None,
            server_exe: None,
            server_build_id: None,
            server_build: None,
            server_exe_replaced: None,
            server_version: None,
            restart_needed: Some(false),
            restart_reason: Some("the session already runs this build".to_owned()),
        };
        let rendered = serde_json::to_string(&entry).expect("TEST");
        assert!(
            rendered.contains(r#""restart_needed":false"#),
            "{}",
            rendered
        );
        assert!(
            rendered.contains(r#""restart_reason":"the session already runs this build""#),
            "{}",
            rendered
        );
        entry.restart_needed = None;
        entry.restart_reason = None;
        let rendered = serde_json::to_string(&entry).expect("TEST");
        assert!(!rendered.contains("restart_"), "{}", rendered);
    }

    #[test]
    fn a_same_build_server_runs_our_version_whatever_the_stamp_says() {
        use crate::session_lifecycle::BuildMatch;
        assert_eq!(
            server_version(BuildMatch::Same, None, 42),
            Some(VERSION.to_owned())
        );
        assert_eq!(
            server_version(BuildMatch::Same, Some("7\n0.1.0\n"), 42),
            Some(VERSION.to_owned())
        );
    }

    #[test]
    fn another_build_takes_its_version_from_a_stamp_its_own_pid_wrote() {
        use crate::session_lifecycle::BuildMatch;
        let stamp = server_version_stamp_contents(42, "0.45.1-nkmk.35");
        for verdict in [BuildMatch::Different, BuildMatch::Unknown] {
            assert_eq!(
                server_version(verdict, Some(&stamp), 42),
                Some("0.45.1-nkmk.35".to_owned())
            );
            // an earlier server under the same name wrote this one
            assert_eq!(server_version(verdict, Some(&stamp), 43), None);
            assert_eq!(server_version(verdict, None, 42), None);
        }
    }

    #[test]
    fn a_malformed_or_truncated_stamp_names_no_version() {
        for stamp in [
            "",
            "42",
            "42\n",
            "42\n0.45.1",
            "42\n\n",
            "42\n0.45 .1\n",
            "x\n0.45.1\n",
            "42\n0.45.1\nextra\n",
        ] {
            assert_eq!(version_from_stamp(stamp, 42), None, "{:?}", stamp);
        }
        assert_eq!(
            version_from_stamp("42\n0.45.1\n", 42),
            Some("0.45.1".to_owned())
        );
    }

    #[test]
    fn the_listing_is_ordered_by_age_and_reversible() {
        let sessions = vec![
            ("old".to_string(), Duration::from_secs(500), false),
            ("new".to_string(), Duration::from_secs(5), false),
        ];
        let names = |reverse| {
            session_list_entries(sessions.clone(), "", &BTreeMap::new(), reverse)
                .into_iter()
                .map(|e| e.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(false), vec!["old", "new"]);
        assert_eq!(names(true), vec!["new", "old"]);
    }

    #[test]
    fn the_session_table_says_which_are_live_and_who_is_on_them() {
        let mut states = BTreeMap::new();
        states.insert("alive".to_string(), live(2, 3, 2));
        let rows = session_list_rows(
            vec![
                ("alive".to_string(), Duration::from_secs(90), false),
                ("gone".to_string(), Duration::from_secs(5), true),
            ],
            "alive",
            &states,
            false,
        );
        assert_eq!(rows[0].name, "alive");
        assert_eq!(rows[0].status, "live");
        assert!(rows[0].is_current);
        assert_eq!(rows[0].clients, "2");
        assert_eq!(rows[1].name, "gone");
        assert_eq!(rows[1].status, "exited");
        assert!(!rows[1].is_current);
        // a dead session has no metadata to read, so the count is absent rather than zero
        assert_eq!(rows[1].clients, "-");
    }

    #[test]
    fn the_session_table_is_ordered_like_the_json_listing() {
        let sessions = vec![
            ("old".to_string(), Duration::from_secs(500), false),
            ("new".to_string(), Duration::from_secs(5), false),
        ];
        let names = |reverse| {
            session_list_rows(sessions.clone(), "", &BTreeMap::new(), reverse)
                .into_iter()
                .map(|row| row.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(false), vec!["old", "new"]);
        assert_eq!(names(true), vec!["new", "old"]);
    }

    #[test]
    fn sessions_of_the_same_age_are_ordered_by_name() {
        // the age is whole seconds, so sessions made in the same second tie. The names arrive out
        // of a HashMap, so without a tie-break the listing reorders itself between runs
        let same_second = Duration::from_secs(42);
        let sessions = vec![
            ("charlie".to_string(), same_second, false),
            ("alpha".to_string(), same_second, false),
            ("bravo".to_string(), same_second, false),
        ];
        let names = |reverse| {
            session_list_entries(sessions.clone(), "", &BTreeMap::new(), reverse)
                .into_iter()
                .map(|e| e.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(false), vec!["alpha", "bravo", "charlie"]);
        assert_eq!(names(true), vec!["alpha", "bravo", "charlie"]);
    }
}
