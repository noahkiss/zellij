//! Bringing a session up, tearing it down, and PROVING which of the two happened.
//!
//! Every session operation is scoped to one socket directory, resolved from the environment, and
//! `zellij ls` reads only its own. A launcher whose environment differs from a login shell's
//! therefore does not create a MISPLACED session - it creates an INVISIBLE one, and the next client
//! silently builds a second server for the same name. Nothing warns, because from inside either
//! environment everything looks right.
//!
//! The answer is not another layer of environment agreement: it is to state the post-condition and
//! check it. After `session up` there is to be exactly one server process for this name, and its
//! socket is to be the one path this binary resolved. Anything else is a fault with diagnostics,
//! not a session. That catches the next unknown variable too, without anyone predicting which.
//!
//! Nothing here reads `ZELLIJ_SOCKET_DIR`. [`ZELLIJ_SOCK_DIR`] already resolves it - honouring an
//! explicit override, deriving the value otherwise - so the checker and the thing it checks cannot
//! disagree by construction.

use crate::consts::ZELLIJ_SOCK_DIR;
use crate::sessions::{
    get_sessions_in_other_socket_dirs, session_exists, session_in_other_contract_versions,
    DeletedSession,
};
use std::path::{Path, PathBuf};

/// A live `zellij --server` process, as the process table describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerProcess {
    pub pid: u32,
    pub socket: PathBuf,
}

impl ServerProcess {
    /// The session a server serves is the last component of its socket path.
    pub fn session_name(&self) -> Option<&str> {
        self.socket.file_name().and_then(|n| n.to_str())
    }
}

/// The zellij servers named in `ps -eo pid=,command=` output.
///
/// Matched on the SHAPE of the command line rather than on the process name: the server's argv[0]
/// is the resolved binary path, which is not always literally "zellij" (a symlinked or renamed
/// build resolves to its real name). A zellij server's argv is exactly
/// `<binary> --server <socket-path>`, so `--server` must be the second-to-last field - an unrelated
/// `ssh ... rsync --server ...` carries the flag too and would otherwise be counted the moment one
/// of its paths happened to end in a session name.
pub fn parse_server_processes(ps_output: &str) -> Vec<ServerProcess> {
    ps_output
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 3 || fields[fields.len() - 2] != "--server" {
                return None;
            }
            Some(ServerProcess {
                pid: fields[0].parse().ok()?,
                socket: PathBuf::from(fields[fields.len() - 1]),
            })
        })
        .collect()
}

/// Every zellij server running on this machine, in any socket directory.
///
/// `ps` rather than `/proc`, because this has to answer the same question on the BSDs and on macOS.
/// Sockets are not consulted at all: the point of the scan is to find servers this environment
/// cannot reach, and an unreachable server has no socket here to be found by.
/// What the scan asks `ps` for.
///
/// **`-ww` is load-bearing.** BSD `ps` - which is macOS's - sizes its output from `COLUMNS` or a
/// `TIOCGWINSZ`, and truncates every line to it; only `-ww` makes the width unlimited. A server's
/// argv is `/opt/homebrew/bin/zellij --server /var/folders/xx/.../T/zellij-501/zellij-<contract>/
/// <name>`, well past eighty columns, and the socket path is the LAST field - so a cut line makes
/// `parse_server_processes` read a truncated socket, `servers_for_session` return nothing for a
/// healthy session, `session status` print `running no`, and the guard that refuses to create a
/// second server for a name stop guarding.
///
/// fork addition: the system tools the session commands run, by absolute path on macOS.
///
/// Spawned by bare name, each tool cost one failed spawn per PATH directory before the one that
/// holds it: the watchdog's `session up` ran 14 helpers every 15 seconds, and with `/usr/bin` 17th
/// in a unit's PATH that was about 230 forks a run, each inspected by an endpoint scanner. macOS
/// keeps these three at fixed paths. Linux distributions place them differently, so there they are
/// still found on PATH.
#[cfg(target_os = "macos")]
pub const PS: &str = "/bin/ps";
#[cfg(not(target_os = "macos"))]
pub const PS: &str = "ps";
#[cfg(target_os = "macos")]
pub const LAUNCHCTL: &str = "/bin/launchctl";
#[cfg(not(target_os = "macos"))]
pub const LAUNCHCTL: &str = "launchctl";
#[cfg(target_os = "macos")]
pub const PLUTIL: &str = "/usr/bin/plutil";
#[cfg(not(target_os = "macos"))]
pub const PLUTIL: &str = "plutil";

/// Accepted by procps and by BSD `ps` alike, which the test below asserts by running it.
#[cfg(unix)]
const PS_ARGS: &[&str] = &["-ww", "-eo", "pid=,command="];

#[cfg(unix)]
pub fn running_servers() -> Vec<ServerProcess> {
    let output = match std::process::Command::new(crate::session_lifecycle::PS)
        .args(PS_ARGS)
        .output()
    {
        Ok(output) => output,
        Err(e) => {
            log::debug!("Could not list processes: {}", e);
            return Vec::new();
        },
    };
    let me = std::process::id();
    parse_server_processes(&String::from_utf8_lossy(&output.stdout))
        .into_iter()
        // an argv of ours that happens to end in `--server <path>` is not a server
        .filter(|server| server.pid != me)
        .collect()
}

/// Windows has no process table to walk portably; the socket checks carry the assertion there.
#[cfg(not(unix))]
pub fn running_servers() -> Vec<ServerProcess> {
    Vec::new()
}

/// The servers serving this session name, wherever their sockets live.
pub fn servers_for_session(name: &str) -> Vec<ServerProcess> {
    // a server's socket is named by the session id; a session the index does not know uses its name
    let session_id = crate::sessions::session_id_for(name);
    running_servers()
        .into_iter()
        .filter(|server| {
            server.session_name() == Some(name) || server.session_name() == Some(&session_id)
        })
        .collect()
}

/// What the machine says about one session name, gathered once so a check and its diagnostics
/// cannot describe two different moments.
#[derive(Debug, Clone)]
pub struct SessionFacts {
    pub name: String,
    /// The socket directory this binary resolved, with no help from the environment.
    pub socket_dir: PathBuf,
    /// Where this session's socket belongs, if it is ours.
    pub expected_socket: PathBuf,
    /// Servers serving this name anywhere on the machine.
    pub servers: Vec<ServerProcess>,
    pub socket_exists: bool,
    /// Whether the session is one `zellij ls` would list here.
    pub listed: bool,
}

impl SessionFacts {
    pub fn collect(name: &str) -> Self {
        let expected_socket = ZELLIJ_SOCK_DIR.join(crate::sessions::session_id_for(name));
        SessionFacts {
            name: name.to_owned(),
            socket_dir: ZELLIJ_SOCK_DIR.clone(),
            socket_exists: expected_socket.exists(),
            expected_socket,
            servers: servers_for_session(name),
            listed: session_exists(name).unwrap_or(false),
        }
    }

    /// The servers that are ours: serving this name from the socket this binary resolved.
    pub fn our_servers(&self) -> Vec<&ServerProcess> {
        self.servers
            .iter()
            .filter(|server| server.socket == self.expected_socket)
            .collect()
    }

    /// The servers serving this name from somewhere else - the invisible-duplicate case.
    pub fn foreign_servers(&self) -> Vec<&ServerProcess> {
        self.servers
            .iter()
            .filter(|server| server.socket != self.expected_socket)
            .collect()
    }

    /// The post-condition of `session up`: one server, ours, listening on a socket that is there.
    pub fn assert_up(&self) -> Result<(), String> {
        assert_up_from(
            &self.servers,
            &self.expected_socket,
            self.socket_exists,
            self.listed,
            cfg!(unix),
        )
    }

    /// The post-condition of `session down`: no server for this name anywhere, no socket left.
    pub fn assert_down(&self) -> Result<(), String> {
        if !self.servers.is_empty() {
            return Err(format!(
                "{} server process(es) still serving session '{}'",
                self.servers.len(),
                self.name
            ));
        }
        if self.socket_exists {
            return Err(format!(
                "socket {} is still present",
                self.expected_socket.display()
            ));
        }
        Ok(())
    }

    /// Say what is on the machine, in the terms that usually explain the failure.
    ///
    /// A server in another socket directory or under another contract version is the ordinary cause
    /// of both assertions failing, and it is invisible to every other command, so it is named here
    /// rather than left for the reader to go looking for.
    pub fn print_diagnostics(&self) {
        eprintln!("  session        : {}", self.name);
        eprintln!("  socket dir     : {}", self.socket_dir.display());
        for server in &self.servers {
            if server.socket == self.expected_socket {
                eprintln!("  server pid {} -> {}", server.pid, server.socket.display());
            } else {
                eprintln!(
                    "  server pid {} -> {} (OUTSIDE this socket dir - invisible to this binary)",
                    server.pid,
                    server.socket.display()
                );
            }
        }
        let others: Vec<ServerProcess> = running_servers()
            .into_iter()
            .filter(|server| server.session_name() != Some(self.name.as_str()))
            .collect();
        if !others.is_empty() {
            eprintln!("  other zellij servers on this machine:");
            for server in others {
                eprintln!("    pid {} -> {}", server.pid, server.socket.display());
            }
        }
        for contract in session_in_other_contract_versions(&self.name) {
            eprintln!(
                "  a session by this name also has a socket under contract version {}",
                contract
            );
        }
        for (dir, sessions) in get_sessions_in_other_socket_dirs() {
            eprintln!(
                "  {} live session(s) in {}: {}",
                sessions.len(),
                dir.display(),
                sessions.join(", ")
            );
        }
        eprintln!(
            "  sessions visible here: {}",
            match crate::sessions::get_sessions() {
                Ok(sessions) if sessions.is_empty() => "(none)".to_owned(),
                Ok(sessions) => sessions
                    .into_iter()
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>()
                    .join(", "),
                Err(e) => format!("(could not be listed: {:?})", e),
            }
        );
    }
}

/// How long to wait for another `session up` to finish before going ahead without the lock.
///
/// Comfortably longer than an `up` takes, and it has to STAY that way: a `restart` holds this lock
/// across both halves, so the longest legitimate hold is a `--wait-timeout` down plus a
/// `SERVER_APPEARANCE_TIMEOUT` up - 10 plus 30 seconds at the defaults. A wait that runs out
/// therefore means the holder is wedged rather than busy, and refusing to bring the session up over
/// a wedged neighbour would be a worse outcome than the race the lock prevents. Set this below the
/// sum and a waiting `up` gives up on a restart that is merely slow, which is that race put back.
#[cfg(unix)]
pub const UP_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
#[cfg(unix)]
const UP_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// The lock file one session name's `up` takes, in the socket directory this binary resolved.
///
/// That directory and no other: the two processes racing here are two zellij binaries, and the
/// socket directory is the one path they are guaranteed to have resolved the same way - it is the
/// directory whose contents they are racing to create. A lock somewhere derived from the
/// environment would be two different files on the two sides, which is no lock at all.
#[cfg(unix)]
pub fn up_lock_path(name: &str) -> PathBuf {
    ZELLIJ_SOCK_DIR.join(format!(".{}.up.lock", name))
}

/// An advisory lock held across the whole of one `session up` - the check AND the creation.
///
/// `up` is only idempotent if those two are one step. Two of them at once - a `restart` typed by
/// hand overlapping the watchdog's minute tick - both find no server, both create one, and the name
/// ends up with two servers where it allows one. `assert_up` then reports the duplicate on both
/// sides and neither cleans it up, so every later `up` refuses until somebody kills a server by
/// hand.
///
/// With the lock the second one waits, then finds the session healthy and says "already running",
/// which is what it should have said in the first place.
///
/// `restart` needs it over a longer stretch than that. It is a `down` followed by an `up`, and the
/// watchdog's tick fits between them: the tick's `up` takes the lock first, builds the session
/// fresh from the layout, and the restart's `up` then finds it healthy and reports success without
/// ever restoring the snapshot the user asked for. So the lock is taken once for the whole restart
/// and the inner `up` re-enters it - see [`lock_up`].
#[cfg(unix)]
pub struct UpLock {
    /// `None` on a re-entrant handle: this thread holds the `flock` further up the stack, and
    /// taking it again on a second descriptor would block against itself.
    file: Option<std::fs::File>,
    path: PathBuf,
    /// Not `Send`: the hold is recorded per thread, so it has to be given up on the thread that
    /// took it or the count it decrements is somebody else's.
    _not_send: std::marker::PhantomData<*const ()>,
}

thread_local! {
    /// The lock files this THREAD holds, and how many nested holders each has.
    ///
    /// Per thread rather than per process, because re-entrancy is a property of one call stack:
    /// `restart` calling `up` is the same work continuing, while two threads racing for one name
    /// are two `up`s and must contend at the `flock` like two processes would.
    ///
    /// Nothing is persisted, which is the point - a `restart` that dies mid-hold takes the table
    /// with it, and the kernel releases the `flock` on the way out. Staleness is therefore not a
    /// state anyone has to clean up.
    ///
    /// The descriptor is recorded beside the count so that the hold can be given up from a nested
    /// frame - see [`hand_over_up_lock`] - which the outermost `UpLock` alone could not do.
    #[cfg(unix)]
    static HELD_UP_LOCKS: std::cell::RefCell<
        std::collections::HashMap<PathBuf, (usize, std::os::unix::io::RawFd)>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

#[cfg(unix)]
impl Drop for UpLock {
    fn drop(&mut self) {
        HELD_UP_LOCKS.with(|held| {
            let mut held = held.borrow_mut();
            match held.get_mut(&self.path) {
                // an inner holder went away; the outermost one still holds the flock
                Some((holders, _)) if *holders > 1 => *holders -= 1,
                _ => {
                    held.remove(&self.path);
                },
            }
        });
        // The descriptor decides, not the count: a re-entrant handle never took an `flock` and so
        // has nothing to give back. The one handle that did is the one that releases it.
        let Some(file) = self.file.as_ref() else {
            return;
        };
        use std::os::unix::io::AsRawFd;
        // closing the descriptor would release it anyway; releasing it deliberately is cheaper
        // than leaving the next reader to know that
        // SAFETY: the descriptor is owned by this struct and is open for as long as it is
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Take the lock for `name`, waiting for a holder to finish.
///
/// Re-entrant WITHIN one thread: a caller that already holds this lock - `restart`, over its
/// `down` and its `up` - gets a handle that keeps the hold rather than a second `flock` that would
/// wait for the first until the timeout ran out. Only the outermost handle releases.
///
/// `None` means the caller proceeds unlocked, and both ways of getting it are deliberate. A lock
/// file that cannot be created (an unwritable socket directory) and a holder that never lets go are
/// both worse reasons to leave a machine with no session than the race is to run.
///
/// The longest legitimate hold is a `restart`: its `down` waits `--wait-timeout` seconds (10 by
/// default) and its `up` up to ten more, so the default fits inside this timeout with room. A
/// `--wait-timeout` raised past about twenty seconds does not, and a waiting `up` then gives up on
/// a holder that is merely slow and proceeds unlocked - the race this closes, reopened by hand.
/// Raise the timeout here with it if that combination is ever wanted.
#[cfg(unix)]
pub fn lock_up(name: &str) -> Option<UpLock> {
    lock_up_at(up_lock_path(name), name)
}

/// Give the up-lock for `name` up NOW, because another process is about to do the creating.
///
/// The lock exists to keep two creators apart, and it is held across the whole of a `session up` -
/// across the whole of a `restart`, in fact, its `down` and its `up` together. Both of those are
/// right for as long as this process is the one that creates the session. The moment it hands
/// creation to launchd they are exactly wrong: the kickstarted job runs `session up`, that `up`
/// waits for this very lock, and this process is meanwhile waiting for the session that job was
/// going to create. Nothing here can see that it is waiting for itself. It ends with the wait
/// running out, `restart` reporting a post-condition failure, and the session appearing half a
/// minute later once the lock is finally released - a restart that says it failed and did not.
///
/// So the `flock` is released and this thread's record of it dropped, while the `UpLock` values
/// themselves stay alive up the stack. They become handles over nothing, which is what they should
/// be: releasing an already-released lock on drop does nothing, and the thing they were guarding
/// belongs to another process now.
#[cfg(unix)]
pub fn hand_over_up_lock(name: &str) {
    hand_over_up_lock_at(up_lock_path(name));
}

/// Whether the up-lock for `name` is free, asked on a descriptor of its own.
///
/// An `flock` belongs to an open file description rather than to a process, so a fresh handle
/// contends with a hold this process already has exactly as another process would. That is the
/// question a kickstarted launch agent asks, and the only way to ask it from this side without
/// being answered by our own re-entrancy.
#[cfg(unix)]
pub fn up_lock_is_free(name: &str) -> bool {
    use std::os::unix::io::AsRawFd;

    let Ok(file) = std::fs::OpenOptions::new()
        .write(true)
        .open(up_lock_path(name))
    else {
        // no lock file is no lock
        return true;
    };
    // SAFETY: the descriptor is owned by `file`, which outlives both calls
    let taken = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    if taken {
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    }
    taken
}

/// [`hand_over_up_lock`], with the lock file named rather than derived, for the same reason
/// [`lock_up_at`] exists.
#[cfg(unix)]
fn hand_over_up_lock_at(path: PathBuf) {
    HELD_UP_LOCKS.with(|held| {
        if let Some((_, fd)) = held.borrow_mut().remove(&path) {
            // SAFETY: the descriptor is owned by an `UpLock` further up this thread's stack, which
            // cannot have been dropped while a frame below it is running
            unsafe { libc::flock(fd, libc::LOCK_UN) };
        }
    });
}

/// [`lock_up`], with the lock file named rather than derived, so it can be exercised off a real
/// socket directory.
#[cfg(unix)]
fn lock_up_at(path: PathBuf, name: &str) -> Option<UpLock> {
    use std::os::unix::io::AsRawFd;

    let already_held = HELD_UP_LOCKS.with(|held| match held.borrow_mut().get_mut(&path) {
        Some((holders, _)) => {
            *holders += 1;
            true
        },
        None => false,
    });
    if already_held {
        return Some(UpLock {
            file: None,
            path,
            _not_send: std::marker::PhantomData,
        });
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // never truncated: the file is a name to lock, not a file with contents, and truncating it
    // would rewrite a file another process is holding
    let file = match std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) => {
            log::debug!("could not open {} to lock it: {}", path.display(), e);
            return None;
        },
    };
    let deadline = std::time::Instant::now() + UP_LOCK_TIMEOUT;
    loop {
        // SAFETY: the descriptor is owned by `file`, which outlives this call
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            // recorded before the caller can nest: the entry is what makes the next one re-enter
            HELD_UP_LOCKS.with(|held| {
                held.borrow_mut()
                    .insert(path.clone(), (1, file.as_raw_fd()))
            });
            return Some(UpLock {
                file: Some(file),
                path,
                _not_send: std::marker::PhantomData,
            });
        }
        if std::time::Instant::now() >= deadline {
            eprintln!(
                "warning: another `zellij session up` or `session restart` for '{}' has held {} \
                 for {}s. Going ahead without the lock, so two servers for this name are possible.",
                name,
                path.display(),
                UP_LOCK_TIMEOUT.as_secs()
            );
            return None;
        }
        std::thread::sleep(UP_LOCK_POLL);
    }
}

/// Nothing to lock where there is no `flock`: the socket checks carry what they carried before.
#[cfg(not(unix))]
pub struct UpLock;

#[cfg(not(unix))]
pub fn lock_up(_name: &str) -> Option<UpLock> {
    None
}

/// The up post-condition, separated from the machine so it can be exercised without one.
///
/// `have_process_table` is false where no portable process scan exists; the socket then carries the
/// whole assertion, which is weaker but not wrong.
fn assert_up_from(
    servers: &[ServerProcess],
    expected_socket: &Path,
    socket_exists: bool,
    listed: bool,
    have_process_table: bool,
) -> Result<(), String> {
    if have_process_table {
        let ours = servers
            .iter()
            .filter(|s| s.socket == expected_socket)
            .count();
        let elsewhere = servers.len() - ours;
        if servers.is_empty() {
            return Err("no 'zellij --server' process for this session".to_owned());
        }
        if servers.len() > 1 {
            return Err(format!(
                "{} server processes for this session (expected exactly 1)",
                servers.len()
            ));
        }
        if elsewhere > 0 {
            return Err(
                "the server for this session is listening outside the socket directory this binary \
                 resolved, so it is invisible here"
                    .to_owned(),
            );
        }
    }
    if !socket_exists {
        return Err(format!(
            "socket {} does not exist",
            expected_socket.display()
        ));
    }
    if !listed {
        return Err("the session is not listed by this binary".to_owned());
    }
    Ok(())
}

/// What a `session down` did, judged from what the removal found and whether the post-condition
/// then held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownOutcome {
    /// The session was there, and is gone.
    Removed,
    /// There was nothing to remove, and the name is down all the same.
    ///
    /// This is a success. The caller asked for a state the machine was already in, and got it; a
    /// `restart` that gave up here - `restart` being a `down` followed by an `up` - would leave the
    /// user with no session at all over a session that was already absent.
    NothingToRemove,
    /// Something is still serving the name, or the removal itself failed.
    Failed(String),
}

impl DownOutcome {
    /// The post-condition is checked first and decides on its own: what is still serving the name
    /// is worth reporting whatever the removal thought it did.
    pub fn judge(deleted: DeletedSession, post_condition: Result<(), String>) -> Self {
        if let Err(reason) = post_condition {
            return DownOutcome::Failed(reason);
        }
        if !deleted.killed {
            return DownOutcome::Failed(
                "the server was still running when the wait ran out".to_owned(),
            );
        }
        if deleted.found {
            DownOutcome::Removed
        } else {
            DownOutcome::NothingToRemove
        }
    }

    pub fn is_failure(&self) -> bool {
        matches!(self, DownOutcome::Failed(_))
    }
}

/// What `session up` should do about the macOS session domain before it creates anything.
///
/// macOS puts every process in a session domain, and only the graphical one - launchd calls it
/// `Aqua` - can reach TCC-gated resources, the login keychain, the pasteboard or notifications. The
/// domain is fixed when the server is created and inherited by every pane in it; attaching later
/// never changes it. So whoever creates the session first decides this for its whole life, and a
/// shell over SSH is not in the graphical session: create it from there and the session is
/// permanently without that access, with nothing anywhere saying so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuiDomainAction {
    /// Nothing to arrange - already graphical, or the session exists and the question is settled.
    Proceed,
    /// Ask launchd to start this job, so the session is created in the graphical session rather
    /// than in this one.
    Kickstart(String),
    /// Create it here, and say what it will not be able to do. There is no job to defer to, and
    /// refusing would leave the user with no session over a capability they may not want.
    ProceedWithoutGui,
    /// Nobody is logged in graphically, so there is no session domain to create it in. Reported
    /// rather than quietly answered with the wrong domain.
    NoGuiSession,
}

/// Decide from what the machine says: the domain this process is in, whether a graphical session
/// exists at all, the label of a LOADED job for this session if there is one, whether the session
/// is already there, and whether this process is that job.
///
/// **Being in the graphical session is not a reason to create the session here.** It was, until it
/// turned out to answer a second question wrongly. The domain is only half of what creating a
/// server decides; the other half is which executable macOS holds RESPONSIBLE for what the server
/// then does. A server spawned as a child of the client is attributed to the client's binary, and
/// a Homebrew binary lives at a versioned Cellar path that changes at every upgrade - so the Full
/// Disk Access grant made yesterday names a path today's build is not, and the user is asked
/// again. The launch agent runs the pinned copy, whose path never changes, which is the whole
/// reason the pin exists. So when there is a job to defer to, defer to it from the graphical
/// session too, and keep every server on one responsible path.
///
/// `via_launchd` is the config's say over that one paragraph - `session_service {
/// restart_via_launchd false }` - and over nothing else here. It is an escape hatch for a machine
/// whose agent will not start, not a preference: every other branch is the older guard against a
/// session created in a domain it can never leave, which the config does not get to turn off.
///
/// `running_as_job` is what stops that from being infinite. The job's own `session up` reaches
/// this function in the Aqua domain with its own label installed, and without the flag it would
/// ask launchd to start the job it IS - see [`running_as_launchd_job`].
pub fn gui_domain_action(
    manager_name: Option<&str>,
    gui_domain_available: bool,
    installed_job: Option<&str>,
    session_exists: bool,
    running_as_job: bool,
    via_launchd: bool,
) -> GuiDomainAction {
    // an existing session already has a domain, and `up` is not going to replace it over this
    if session_exists {
        return GuiDomainAction::Proceed;
    }
    // the job cannot defer to itself, and this is the ONLY thing standing between it and a loop
    if running_as_job {
        return GuiDomainAction::Proceed;
    }
    if manager_name == Some(GUI_MANAGER_NAME) {
        // `restart_via_launchd false` turns exactly this off and nothing else: the domain here is
        // already the right one, so creating the session in place is a worse answer rather than a
        // wrong one. The non-graphical branch below is the older guard against a permanently
        // crippled session and is not the config's to disable.
        if !via_launchd {
            return GuiDomainAction::Proceed;
        }
        // already graphical, so a job is an improvement rather than a necessity: with none, this
        // process creates the session in the right domain and nothing is lost but the pinned path
        return match installed_job {
            Some(label) => GuiDomainAction::Kickstart(label.to_owned()),
            None => GuiDomainAction::Proceed,
        };
    }
    if !gui_domain_available {
        return GuiDomainAction::NoGuiSession;
    }
    match installed_job {
        Some(label) => GuiDomainAction::Kickstart(label.to_owned()),
        None => GuiDomainAction::ProceedWithoutGui,
    }
}

/// What `launchctl managername` calls the graphical login session.
pub const GUI_MANAGER_NAME: &str = "Aqua";

/// Asking launchd what this process is in and what it has been given to run.
///
/// Compiled under `cfg(test)` on every unix so that the macOS-only path cannot rot unnoticed on a
/// machine that never builds it; nothing outside macOS calls it.
#[cfg(any(target_os = "macos", all(unix, test)))]
pub mod launchctl {
    use std::process::Command;

    /// The session domain this process is in. `None` when launchctl will not say - an answer we do
    /// not have is not one to act on.
    pub fn manager_name() -> Option<String> {
        let output = Command::new(crate::session_lifecycle::LAUNCHCTL)
            .arg("managername")
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// The graphical domain of the user running this process.
    pub fn gui_domain() -> String {
        format!("gui/{}", unsafe { libc::getuid() })
    }

    /// Whether there is a graphical login session for this user at all.
    pub fn gui_domain_exists() -> bool {
        print_succeeds(&gui_domain())
    }

    /// Whether a job by this label is loaded in the graphical domain.
    pub fn job_is_installed(label: &str) -> bool {
        print_succeeds(&format!("{}/{}", gui_domain(), label))
    }

    /// Start the job. It returns 0 from a non-graphical shell too: what the domain of the CALLER
    /// is has no bearing on the domain the job runs in, which is the point.
    pub fn kickstart(label: &str) -> Result<(), String> {
        let target = format!("{}/{}", gui_domain(), label);
        match Command::new(crate::session_lifecycle::LAUNCHCTL)
            .args(["kickstart", &target])
            .output()
        {
            Ok(output) if output.status.success() => Ok(()),
            Ok(output) => Err(format!(
                "launchctl kickstart {} failed: {}",
                target,
                String::from_utf8_lossy(&output.stderr).trim()
            )),
            Err(e) => Err(format!("could not run launchctl: {}", e)),
        }
    }

    /// What `launchctl print` says about a target, or `None` when it will not say.
    pub fn print(target: &str) -> Option<String> {
        let output = Command::new(crate::session_lifecycle::LAUNCHCTL)
            .args(["print", target])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn print_succeeds(target: &str) -> bool {
        print(target).is_some()
    }
}

/// The pid `launchctl print` reports for a job, if it is running one.
///
/// Its output is an indented `key = value` block, and the line wanted is `pid = 1234`. Matched on
/// the whole key so that `ppid` - which is on the neighbouring line and would satisfy a substring
/// test - is not read as this one.
pub fn job_pid(printed: &str) -> Option<u32> {
    printed.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "pid").then(|| value.trim().parse().ok())?
    })
}

/// What launchd puts in a job's environment to name the job it is running.
///
/// **launchd's, not ours.** An earlier version of this guard added a `ZELLIJ_SESSION_SERVICE_JOB`
/// key to the generated plist to carry the same fact, which worked and cost every machine a
/// `session enable` to rewrite its agent before the guard could see anything. Reading launchd's
/// own variable needs no plist change at all, so the guard works on the agents that are already
/// installed - confirmed on a real Mac against an agent written two releases ago.
const LAUNCHD_JOB_ENV: &str = "XPC_SERVICE_NAME";

/// Whether the environment alone says this process is the launch agent job for `label`.
///
/// Pure, so the comparison can be exercised without a launchd. An ordinary process has this set to
/// `0` rather than unset, which is why the test is an equality against the label and never a
/// presence check.
pub fn env_says_launchd_job(xpc_service_name: Option<&str>, label: &str) -> bool {
    xpc_service_name == Some(label)
}

/// Whether THIS process is the launch agent job for `label`, and so must not ask launchd to start
/// it.
///
/// Two signals. [`LAUNCHD_JOB_ENV`] is the first and answers on every machine, installed agents
/// included, with no subprocess: launchd sets it in the job's environment and nothing else on the
/// system sets it to our label.
///
/// launchd is then asked directly, as a fallback for an agent that reaches zellij through a
/// wrapper script - where the variable belongs to the wrapper's environment and may not survive
/// into ours. The pid it reports for the job is compared with this process's and with its
/// parent's. **`getppid() == 1` is NOT one of the signals**, tempting as it looks: `session
/// restart` daemonizes before it does any of this work, so a restart typed at a terminal has a
/// parent of 1 too, and reading that as "I am the job" would stop the very command this patch
/// exists to fix from ever kickstarting.
#[cfg(any(target_os = "macos", all(unix, test)))]
pub fn running_as_launchd_job(label: &str) -> bool {
    if env_says_launchd_job(std::env::var(LAUNCHD_JOB_ENV).ok().as_deref(), label) {
        return true;
    }
    let Some(printed) = launchctl::print(&format!("{}/{}", launchctl::gui_domain(), label)) else {
        return false;
    };
    let Some(pid) = job_pid(&printed) else {
        return false;
    };
    let ours = std::process::id();
    // SAFETY: getppid cannot fail and touches nothing
    let parent = unsafe { libc::getppid() } as u32;
    pid == ours || pid == parent
}

/// Arrange for the session to be created in the graphical session, or say why it will not be.
///
/// `Ok(true)` means launchd has been asked for it and the caller is to wait for the session rather
/// than create it itself.
/// Compiled under `cfg(test)` on every unix for the same reason [`launchctl`] is.
#[cfg(any(target_os = "macos", all(unix, test)))]
pub fn ensure_gui_session_domain(
    session: &str,
    session_exists: bool,
    via_launchd: bool,
) -> Result<bool, String> {
    use crate::session_service::{find_session_job, installed_launch_agents, SessionJob};

    let derived = crate::session_service::launchd_label(session);
    let agents = installed_launch_agents();
    let found = find_session_job(&agents, session, &derived);
    if let SessionJob::Ambiguous(all) = &found {
        eprintln!(
            "warning: {} launch agents run `session up {}`: {}",
            all.len(),
            session,
            all.iter()
                .map(|job| job.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    // A plist on disk that launchd was never given is not a job that can be started, and a job may
    // equally have been loaded from a file this scan cannot see - so the disk says WHICH job it is
    // and launchd says whether it is there. Falling back to the derived label keeps the case this
    // build installed itself working even if its file has been moved.
    let label = found
        .job()
        .map(|job| job.name.clone())
        .filter(|label| launchctl::job_is_installed(label))
        .or_else(|| launchctl::job_is_installed(&derived).then(|| derived.clone()));
    // A plist that is on disk and not loaded is the case that would otherwise be silent: nothing
    // is broken, the session is created here and works, and the pinned path the agent exists to
    // keep is quietly not the one macOS will remember. One line, and only when there is something
    // to say.
    if label.is_none() {
        if let Some(job) = found.job() {
            println!(
                "      the launch agent '{}' is on disk but not loaded, so '{}' is created here \
                 instead; `zellij session enable {}` loads it",
                job.name, session, session
            );
        }
    }
    let running_as_job = label
        .as_deref()
        .map(running_as_launchd_job)
        .unwrap_or(false);
    let action = gui_domain_action(
        launchctl::manager_name().as_deref(),
        launchctl::gui_domain_exists(),
        label.as_deref(),
        session_exists,
        running_as_job,
        via_launchd,
    );
    match action {
        GuiDomainAction::Proceed => Ok(false),
        GuiDomainAction::Kickstart(label) => {
            // say why this label, when it is not the one this build would have installed: from the
            // outside the choice would otherwise look like it came from nowhere
            if label != derived {
                println!(
                    "      '{}' is kept up by the launch agent '{}', installed under a name this \
                     build did not choose",
                    session, label
                );
            }
            println!(
                "      asking launchd for '{}' in the graphical session",
                label
            );
            launchctl::kickstart(&label)?;
            Ok(true)
        },
        GuiDomainAction::ProceedWithoutGui => {
            eprintln!(
                "warning: creating '{}' outside the graphical session. Every pane in it inherits \n         \
                 that, for as long as the server lives, and attaching from a graphical terminal \n         \
                 later does not change it: access to TCC-gated resources, the login keychain, the \n         \
                 pasteboard and notifications will be unavailable.\n         \
                 No loaded launch agent was found naming `session up {}` - one that reaches it\n         \
                 through a wrapper script may not be recognisable from its plist.\n         \
                 Install one to avoid this: zellij session enable {}",
                session, session, session
            );
            Ok(false)
        },
        GuiDomainAction::NoGuiSession => Err(format!(
            "there is no graphical login session to create '{}' in, and creating it here would \
             give it a session domain it could never leave. Log in graphically first, or create \
             the session deliberately from a shell in that session.",
            session
        )),
    }
}

/// Whether a `/proc/self/cgroup` body says this process is inside the systemd unit `unit`.
///
/// Pure, so the parse can be exercised on a machine with no systemd. The body is one or more
/// `hierarchy:controllers:path` lines and the path ends in the unit name for anything the user
/// manager started - `0::/user.slice/user-1000.slice/user@1000.service/app.slice/some.service`.
///
/// The test is on a whole path SEGMENT, not a substring: a unit called `zellij-session-my.service`
/// must not answer for `zellij-session-mysession.service`, and a substring test would say it
/// does.
pub fn cgroup_says_systemd_unit(cgroup: &str, unit: &str) -> bool {
    cgroup.lines().any(|line| {
        line.rsplit(':')
            .next()
            .map(|path| path.split('/').any(|segment| segment == unit))
            .unwrap_or(false)
    })
}

/// Whether THIS process is the systemd user unit for a session, read from its own cgroup.
///
/// The cgroup rather than an environment variable, for the reason the launchd guard reads launchd's
/// own `XPC_SERVICE_NAME`: it is the init system's record of what it started, so it answers on the
/// units that are already installed and costs no change to a generated file.
#[cfg(target_os = "linux")]
pub fn running_as_systemd_unit(unit: &str) -> bool {
    std::fs::read_to_string("/proc/self/cgroup")
        .map(|cgroup| cgroup_says_systemd_unit(&cgroup, unit))
        .unwrap_or(false)
}

/// Whether THIS process is the init system's own job for `session`.
///
/// Both platforms answer from the init system's own record.
pub fn running_as_the_unit(session: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        running_as_launchd_job(&crate::session_service::launchd_label(session))
    }
    #[cfg(target_os = "linux")]
    {
        running_as_systemd_unit(&crate::session_service::systemd_service_name(session))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = session;
        false
    }
}

/// Re-exported so the term logic and its callers still read `session_lifecycle::DEFAULT_TERM`.
/// The const itself lives in `shared` because `session_service` needs it and is built for wasm,
/// while this module is not - see the note beside its definition.
pub use crate::shared::DEFAULT_TERM;

/// The TERM to give a session being CREATED, or `None` to keep what is already there.
///
/// The server hands its own environment to every pane shell it spawns, so whatever TERM the creator
/// had is the TERM of every pane, for the life of the session. A launcher - a launch agent, a
/// systemd user unit - is not a login shell and has no TERM at all, and the shells in those panes
/// then come up with `TERM=dumb`: keys repeat, and programs report that TERM is not set. It stayed
/// hidden for as long as a login shell always won the race to create the session, because a shell
/// always has one.
///
/// `dumb` is treated as absent rather than as a choice. It is what an environment with no terminal
/// type produces, and it is never what a pane wants. Anything else is left alone: a real terminal
/// knows what it is better than this does.
pub fn term_for_new_session(current: Option<&str>) -> Option<&'static str> {
    match current {
        Some(term) if !term.is_empty() && term != "dumb" => None,
        _ => Some(DEFAULT_TERM),
    }
}

/// What a truecolor-capable terminal puts in COLORTERM, and what zellij's renderer is.
pub const DEFAULT_COLORTERM: &str = "truecolor";

/// The COLORTERM to give a session being CREATED, or `None` to keep what is already there.
///
/// The same argument as [`term_for_new_session`], and the same place in the code, because it is the
/// same fact: this describes the CONNECTION, not the user. zellij's own renderer emits 24-bit
/// colour to the pane, so a pane inside it really is looking at a truecolor surface - the value is
/// true of the thing on the other end of the pty whatever the user would have preferred. That is
/// what separates it from a locale, which is a preference the rc chain re-derives for itself.
///
/// A launcher supplies none, and the server hands its environment to every pane, so without it
/// nvim colourschemes, delta, bat and eza fall back to 256 colours in a launcher-created session
/// and look right in a terminal opened beside it - the same session, judged differently by the two
/// panes. Anything already set is left alone: a terminal that says something about itself is
/// better informed than this is.
pub fn colorterm_for_new_session(current: Option<&str>) -> Option<&'static str> {
    match current {
        Some(colorterm) if !colorterm.is_empty() => None,
        _ => Some(DEFAULT_COLORTERM),
    }
}

/// Whether an inherited `SSH_AUTH_SOCK` points at a socket that is not there any more.
///
/// A STALE value is worse than none, and that is the whole reason this is checked. With no
/// `SSH_AUTH_SOCK` at all, `ssh` and `git push` fall through to the keys on disk and ask for a
/// passphrase - awkward, but it works and the reason is legible. With one that names a socket that
/// has gone, every agent-backed operation in every pane fails with "Permission denied (publickey)"
/// for the life of the session, while a terminal opened beside it works.
///
/// A graphical login exports `/tmp/ssh-XXXX/agent.<pid>`, which is a new path at every login, so a
/// session created from an old shell hands out the previous login's path. The server gives its
/// environment to every pane, so the wrong value is inherited by all of them and outlives whatever
/// set it.
///
/// Only the DANGLING case is answered here. Inventing a value is a different question with no
/// portable answer - see the `session_service` docs for the one a config can state for itself.
pub fn ssh_auth_sock_is_dangling(value: Option<&str>) -> bool {
    match value {
        Some(path) if !path.is_empty() => !Path::new(path).exists(),
        _ => false,
    }
}

/// The variables an X or Wayland client needs to find the display it copies into.
pub const DISPLAY_ENV_NAMES: &[&str] = &["DISPLAY", "WAYLAND_DISPLAY"];

/// Whether a configured `copy_command` is about to be given no display to talk to.
///
/// `copy_command` runs IN THE SERVER, not in the pane that copied, so it inherits the environment
/// the session was CREATED with and keeps it for the session's whole life. A launcher has no
/// `DISPLAY` and no `WAYLAND_DISPLAY`, so `wl-copy` or `xclip` in a launcher-created session finds
/// no display and exits non-zero - and the only place that goes is `log::error!`. From inside, copy
/// does nothing at all and says nothing at all, in a session where everything else works.
///
/// This says the environment is missing, not that the command needs it: a `copy_command` that
/// writes a file or speaks OSC 52 wants neither variable and is not broken. Which is why the
/// caller's wording is conditional - what is being reported is a fact about the environment, and
/// the reader knows what their own command does.
pub fn copy_command_has_no_display<'a>(
    copy_command: Option<&str>,
    env_names: impl IntoIterator<Item = &'a str>,
) -> bool {
    if copy_command.map_or(true, |command| command.trim().is_empty()) {
        return false;
    }
    let mut names = env_names.into_iter();
    !names.any(|name| DISPLAY_ENV_NAMES.contains(&name))
}

/// Whether one `session_restart_drop_env` pattern names this variable.
///
/// Two cases and no more: an exact name, or a name ending in `*`, which matches by prefix. A `*`
/// anywhere else is an ordinary character and matches itself - environment variable names are
/// matched, not globbed, and half a glob implementation is worse than none, because the pattern
/// that silently means something else is the one that drops the wrong variable.
fn drop_pattern_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

/// The variable names among `names` that `patterns` names, in the order they were given.
///
/// A pattern that matches nothing is not an error: config is written once and travels between
/// machines, where the program it describes may not be installed.
pub fn env_vars_to_drop<'a>(
    patterns: &[String],
    names: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| {
            patterns
                .iter()
                .any(|pattern| drop_pattern_matches(pattern, name))
        })
        .map(|name| name.to_owned())
        .collect()
}

/// Which build is serving a session, relative to the binary that is asking.
///
/// `Unknown` is not a fault to report. A client that cannot see the server's executable knows
/// nothing about it, and a wrong "your session is stale" costs more than saying nothing: it sends
/// someone to restart a session that did not need restarting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildMatch {
    Same,
    Different,
    Unknown,
}

/// A running program's executable, identified by more than its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutableIdentity {
    /// The path, canonicalised where it could be. A package manager installs a stable name that is
    /// a symlink into a versioned directory, so two spellings routinely name one build.
    pub path: PathBuf,
    /// Device and inode, where the file could be stat'ed. One file has one pair whatever it is
    /// called, and a replacement gets a new one, so equal inodes settle it - but UNEQUAL ones do
    /// not, because a COPY of a build is a different file holding the same program.
    pub file_id: Option<(u64, u64)>,
    /// What the linker stamped into the file: the Mach-O `LC_UUID` on macOS, the GNU build-id on
    /// Linux. This is the only field that identifies a BUILD rather than a file, so two copies of
    /// one binary agree here and nowhere else.
    pub build_id: Option<Vec<u8>>,
    /// The file's length. Not an identity - two builds can share one - but a DIFFERENCE is proof
    /// of two builds, which is what it is kept for where nothing stamped an id.
    pub size: Option<u64>,
    /// The file the process started from is no longer at its path - an upgrade wrote over it in
    /// place. Linux says so by appending " (deleted)" to the `/proc/<pid>/exe` link.
    pub replaced: bool,
}

impl ExecutableIdentity {
    /// Forget everything that was read off the file, keeping only the path and the fact that the
    /// file is no longer the process's.
    ///
    /// The same shape [`identify_executable`] produces for a Linux " (deleted)" path, and for the
    /// same reason: an inode, a stamp and a size read off a REPLACEMENT describe a build nobody is
    /// running, and left in place they are worse than nothing - the inode is the first evidence
    /// [`compare_builds`] trusts, so a pin overwritten in place would compare equal to itself.
    fn read_off_the_wrong_file(self) -> Self {
        ExecutableIdentity {
            path: self.path,
            file_id: None,
            build_id: None,
            size: None,
            replaced: true,
        }
    }
}

/// What can be learnt about the file at `path`, without failing if the answer is "not much".
pub fn identify_executable(path: PathBuf) -> ExecutableIdentity {
    let (path, replaced) = match path.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        Some(real_path) => (PathBuf::from(real_path), true),
        None => (path, false),
    };
    let path = path.canonicalize().unwrap_or(path);
    // a replaced file's path now holds its replacement, and nothing read from it describes the
    // build that is actually running
    #[cfg(unix)]
    let (file_id, size, build_id) = if replaced {
        (None, None, None)
    } else {
        let stat = std::fs::metadata(&path).ok();
        let file_id = stat.as_ref().map(|metadata| {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        });
        (
            file_id,
            stat.as_ref().map(|metadata| metadata.len()),
            build_id_of(&path),
        )
    };
    #[cfg(not(unix))]
    let (file_id, size, build_id): (Option<(u64, u64)>, Option<u64>, Option<Vec<u8>>) =
        (None, None, None);
    ExecutableIdentity {
        path,
        file_id,
        build_id,
        size,
        replaced,
    }
}

/// A read of exactly `len` bytes at `offset`, and nothing else.
///
/// The binary is around 40 MB and this runs on every CLI invocation, so no path through here is
/// allowed to read the whole file. Every caller caps `len` from a header field before asking.
#[cfg(unix)]
fn read_at(file: &std::fs::File, offset: u64, len: usize) -> Option<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut buffer = vec![0u8; len];
    file.read_exact_at(&mut buffer, offset).ok()?;
    Some(buffer)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn u16_at(bytes: &[u8], offset: usize, little: bool) -> Option<u16> {
    let raw: [u8; 2] = bytes.get(offset..offset + 2)?.try_into().ok()?;
    Some(if little {
        u16::from_le_bytes(raw)
    } else {
        u16::from_be_bytes(raw)
    })
}

#[cfg(unix)]
fn u32_at(bytes: &[u8], offset: usize, little: bool) -> Option<u32> {
    let raw: [u8; 4] = bytes.get(offset..offset + 4)?.try_into().ok()?;
    Some(if little {
        u32::from_le_bytes(raw)
    } else {
        u32::from_be_bytes(raw)
    })
}

#[cfg(unix)]
fn u64_at(bytes: &[u8], offset: usize, little: bool) -> Option<u64> {
    let raw: [u8; 8] = bytes.get(offset..offset + 8)?.try_into().ok()?;
    Some(if little {
        u64::from_le_bytes(raw)
    } else {
        u64::from_be_bytes(raw)
    })
}

/// The build the file at `path` IS, as its own contents record it.
///
/// A copy of a binary is a different file holding the same program, so nothing the filesystem knows
/// can tell the two apart. Both formats stamp an identity near the front of the file - the Mach-O
/// `LC_UUID`, the GNU build-id note - and reading it costs a few kilobytes, not 40 MB.
///
/// `None` is an ordinary answer: not every linker emits one. It means "no evidence", never
/// "different".
#[cfg(unix)]
fn build_id_of(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let header = read_at(&file, 0, 64)?;
    #[cfg(target_os = "macos")]
    {
        macho_build_id(&file, &header)
    }
    #[cfg(not(target_os = "macos"))]
    {
        if header.get(..4)? == b"\x7fELF" {
            elf_build_id(&file, &header)
        } else {
            None
        }
    }
}

/// The GNU build-id, found through the PROGRAM headers.
///
/// The note is reachable two ways, and only one of them survives: sections are what `strip` is
/// entitled to discard, segments are not. So the `PT_NOTE` segments are walked, not
/// `.note.gnu.build-id` by name.
#[cfg(all(unix, not(target_os = "macos")))]
fn elf_build_id(file: &std::fs::File, header: &[u8]) -> Option<Vec<u8>> {
    const PT_NOTE: u32 = 4;
    // a program header table longer than this is not something a linker produced
    const MAX_SEGMENTS: u16 = 128;
    // notes are a handful of small records; a segment larger than this is not one of ours
    const MAX_NOTE_SEGMENT: u64 = 64 * 1024;

    let sixty_four = match header.get(4)? {
        2 => true,
        1 => false,
        _ => return None,
    };
    let little = match header.get(5)? {
        1 => true,
        2 => false,
        _ => return None,
    };
    let (table_at, entry_size, count) = if sixty_four {
        (
            u64_at(header, 0x20, little)?,
            u16_at(header, 0x36, little)? as usize,
            u16_at(header, 0x38, little)?,
        )
    } else {
        (
            u32_at(header, 0x1c, little)? as u64,
            u16_at(header, 0x2a, little)? as usize,
            u16_at(header, 0x2c, little)?,
        )
    };
    let smallest_entry = if sixty_four { 56 } else { 32 };
    if count == 0 || count > MAX_SEGMENTS || entry_size < smallest_entry {
        return None;
    }
    let table = read_at(file, table_at, entry_size * count as usize)?;
    for entry in table.chunks_exact(entry_size) {
        if u32_at(entry, 0, little)? != PT_NOTE {
            continue;
        }
        let (notes_at, notes_size) = if sixty_four {
            (u64_at(entry, 8, little)?, u64_at(entry, 32, little)?)
        } else {
            (
                u32_at(entry, 4, little)? as u64,
                u32_at(entry, 16, little)? as u64,
            )
        };
        if notes_size == 0 || notes_size > MAX_NOTE_SEGMENT {
            continue;
        }
        let Some(notes) = read_at(file, notes_at, notes_size as usize) else {
            continue;
        };
        if let Some(build_id) = gnu_build_id_in_notes(&notes, little) {
            return Some(build_id);
        }
    }
    None
}

/// The `NT_GNU_BUILD_ID` record in one note segment, if it holds one.
///
/// Each record is a 12-byte header, then a name and a payload, each padded up to four bytes. Both
/// lengths are checked against the buffer before either is used, so a malformed file yields `None`
/// rather than a panic.
#[cfg(all(unix, not(target_os = "macos")))]
fn gnu_build_id_in_notes(notes: &[u8], little: bool) -> Option<Vec<u8>> {
    const NT_GNU_BUILD_ID: u32 = 3;
    let padded = |length: usize| length.checked_add(3).map(|length| length & !3);

    let mut at = 0usize;
    while at + 12 <= notes.len() {
        let name_size = u32_at(notes, at, little)? as usize;
        let payload_size = u32_at(notes, at + 4, little)? as usize;
        let kind = u32_at(notes, at + 8, little)?;
        let name_at = at + 12;
        let payload_at = name_at.checked_add(padded(name_size)?)?;
        let end = payload_at.checked_add(padded(payload_size)?)?;
        if end > notes.len() {
            return None;
        }
        if kind == NT_GNU_BUILD_ID && notes.get(name_at..name_at + name_size) == Some(&b"GNU\0"[..])
        {
            return notes
                .get(payload_at..payload_at + payload_size)
                .map(|build_id| build_id.to_vec());
        }
        at = end;
    }
    None
}

/// The `LC_UUID` of one Mach-O image, which may be a slice inside a universal file.
///
/// Only the load commands are read - they follow the header directly, and their total size is in
/// the header, so the read is bounded before the file is touched a second time.
#[cfg(target_os = "macos")]
fn macho_uuid(file: &std::fs::File, image_at: u64) -> Option<Vec<u8>> {
    const LC_UUID: u32 = 0x1b;
    // both caps are far above anything a real image carries
    const MAX_LOAD_COMMANDS: u32 = 4096;
    const MAX_LOAD_COMMANDS_SIZE: u32 = 256 * 1024;

    let header = read_at(file, image_at, 32)?;
    let (sixty_four, little) = match u32_at(&header, 0, true)? {
        0xfeed_facf => (true, true),
        0xcffa_edfe => (true, false),
        0xfeed_face => (false, true),
        0xcefa_edfe => (false, false),
        _ => return None,
    };
    let count = u32_at(&header, 16, little)?;
    let commands_size = u32_at(&header, 20, little)?;
    if count == 0 || count > MAX_LOAD_COMMANDS || commands_size > MAX_LOAD_COMMANDS_SIZE {
        return None;
    }
    let commands_at = image_at + if sixty_four { 32 } else { 28 };
    let commands = read_at(file, commands_at, commands_size as usize)?;
    let mut at = 0usize;
    for _ in 0..count {
        let kind = u32_at(&commands, at, little)?;
        let size = u32_at(&commands, at + 4, little)? as usize;
        if size < 8 {
            return None;
        }
        if kind == LC_UUID {
            return commands.get(at + 8..at + 24).map(|uuid| uuid.to_vec());
        }
        at = at.checked_add(size)?;
    }
    None
}

/// The identity of a Mach-O file, universal or not.
///
/// A universal file is one build only if every slice in it is, so all of their UUIDs are joined in
/// file order and compared as one value. A thin file is the same walk with one image at offset 0.
#[cfg(target_os = "macos")]
fn macho_build_id(file: &std::fs::File, header: &[u8]) -> Option<Vec<u8>> {
    const FAT_MAGIC: u32 = 0xcafe_babe;
    const FAT_MAGIC_64: u32 = 0xcafe_babf;
    // a universal binary of more than this many architectures is not one we produced
    const MAX_ARCHITECTURES: u32 = 16;

    // a fat header is big-endian whatever the images inside it are
    let magic = u32_at(header, 0, false)?;
    if magic != FAT_MAGIC && magic != FAT_MAGIC_64 {
        return macho_uuid(file, 0);
    }
    let wide = magic == FAT_MAGIC_64;
    let count = u32_at(header, 4, false)?;
    if count == 0 || count > MAX_ARCHITECTURES {
        return None;
    }
    let entry_size = if wide { 32 } else { 20 };
    let table = read_at(file, 8, entry_size * count as usize)?;
    let mut joined = Vec::new();
    for entry in table.chunks_exact(entry_size) {
        let image_at = if wide {
            u64_at(entry, 8, false)?
        } else {
            u32_at(entry, 8, false)? as u64
        };
        joined.extend(macho_uuid(file, image_at)?);
    }
    if joined.is_empty() {
        return None;
    }
    Some(joined)
}

/// Whether two executables are the same build, judged only on what was actually established.
///
/// The evidence is tried strongest first, and each step only reports `Different` on something that
/// PROVES it:
///
/// 1. one inode is one file, so equal inodes are `Same` and cost nothing beyond the stat already
///    taken. Unequal inodes prove nothing - a copy of a build is a different file;
/// 2. the id the linker stamped in decides both ways. It identifies the BUILD, so a copy at a
///    pinned path and the binary it was copied from agree here;
/// 3. with no stamp on one side, a size that DIFFERS is still proof of two builds;
/// 4. same size and nothing to identify either: `Unknown`. Two names for one build is at least as
///    likely as two builds, and only one of those two answers costs the user anything - a wrong
///    "your session is stale" sends someone to restart a session that did not need it.
pub fn compare_builds(
    ours: Option<&ExecutableIdentity>,
    theirs: Option<&ExecutableIdentity>,
) -> BuildMatch {
    let (Some(ours), Some(theirs)) = (ours, theirs) else {
        return BuildMatch::Unknown;
    };
    if ours.replaced {
        // our own file has been replaced too, so there is nothing left on disk to compare against
        return BuildMatch::Unknown;
    }
    if theirs.replaced {
        // ours is on disk and theirs is not, so they cannot be the same file
        return BuildMatch::Different;
    }
    if let (Some(our_file), Some(their_file)) = (ours.file_id, theirs.file_id) {
        if our_file == their_file {
            return BuildMatch::Same;
        }
    }
    if let (Some(our_id), Some(their_id)) = (&ours.build_id, &theirs.build_id) {
        return if our_id == their_id {
            BuildMatch::Same
        } else {
            BuildMatch::Different
        };
    }
    if let (Some(our_size), Some(their_size)) = (ours.size, theirs.size) {
        if our_size != their_size {
            return BuildMatch::Different;
        }
    }
    match (ours.file_id, theirs.file_id) {
        // two distinct files that nothing above could tell apart
        (Some(_), Some(_)) => BuildMatch::Unknown,
        // neither could be stat'ed, so only agreement counts: two spellings may be one build
        _ if ours.path == theirs.path => BuildMatch::Same,
        _ => BuildMatch::Unknown,
    }
}

/// A release's statement that its server is the same as an earlier release's.
///
/// Most releases change the server, but not all: a release that changes only the CLI, a plugin
/// or the MCP server can serve a session that an earlier release started, and a restart onto it
/// cuts every pane for nothing. The release says so here, by version string, and `session status`
/// and `session restart --dry-run` read it.
///
/// The statement counts only for the release it names. A release that bumps the version and does
/// not touch this const leaves `declared_for` naming the release before it, so the statement is
/// ignored and every restart reads as needed. Forgetting fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerUnchanged {
    /// The version this statement was written for. It must equal this build's `VERSION`.
    pub declared_for: &'static str,
    /// Versions whose server is the same as this one's. Empty when this release changed the server.
    pub same_server_as: &'static [&'static str],
}

/// This release's statement. Each release sets `declared_for` to its own version. A release that
/// changes nothing a server runs lists the earlier versions it serves the same as (carrying the
/// previous list forward); a release that changes the server empties the list.
pub const SERVER_UNCHANGED: ServerUnchanged = ServerUnchanged {
    declared_for: "0.46.0-nkmk.51",
    same_server_as: &[],
};

/// Whether moving a running session onto this build needs a restart, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RestartNeed {
    Needed(String),
    NotNeeded(String),
}

/// Decide [`RestartNeed`] for a session whose server runs `running` (its version, when known)
/// against a build of version `ours` that carries `mark`. `build` is how the running server's
/// executable compares with this one. Anything not known reads as needed.
pub fn restart_need(
    ours: &str,
    mark: &ServerUnchanged,
    running: Option<&str>,
    build: BuildMatch,
) -> RestartNeed {
    if build == BuildMatch::Same {
        return RestartNeed::NotNeeded("the session already runs this build".to_owned());
    }
    let Some(running) = running else {
        return RestartNeed::Needed("the running server's version is not known".to_owned());
    };
    // A reinstall of the same version: a package manager re-pouring one release, or a release
    // promoted from its candidate's build. The version names one server, so a restart onto it
    // changes nothing. Only while this build's own statement is current, so a version string that
    // a forgotten bump left behind still reads as needed.
    if running == ours && mark.declared_for == ours {
        return RestartNeed::NotNeeded(format!(
            "the server runs {}, this build's own version",
            running
        ));
    }
    if mark.declared_for != ours {
        return RestartNeed::Needed(format!(
            "the server runs {} and this build ({}) does not say its server is unchanged",
            running, ours
        ));
    }
    if mark.same_server_as.contains(&running) {
        return RestartNeed::NotNeeded(format!(
            "the server runs {}, and {} declares the same server",
            running, ours
        ));
    }
    RestartNeed::Needed(format!(
        "the server runs {}, and {} changed the server",
        running, ours
    ))
}

#[cfg(test)]
mod restart_need_tests {
    use super::*;

    const MARK: ServerUnchanged = ServerUnchanged {
        declared_for: "0.46.0-nkmk.2",
        same_server_as: &["0.46.0-nkmk.1"],
    };

    fn needed(need: RestartNeed) -> bool {
        matches!(need, RestartNeed::Needed(_))
    }

    #[test]
    fn a_listed_version_needs_no_restart() {
        let need = restart_need(
            "0.46.0-nkmk.2",
            &MARK,
            Some("0.46.0-nkmk.1"),
            BuildMatch::Different,
        );
        assert!(!needed(need));
    }

    #[test]
    fn an_unlisted_version_needs_one() {
        let need = restart_need(
            "0.46.0-nkmk.2",
            &MARK,
            Some("0.46.0-nkmk.0"),
            BuildMatch::Different,
        );
        assert!(needed(need));
    }

    #[test]
    fn a_mark_left_over_from_the_previous_release_is_ignored() {
        // the release after MARK's bumped the version and forgot the const
        let need = restart_need(
            "0.46.0-nkmk.3",
            &MARK,
            Some("0.46.0-nkmk.1"),
            BuildMatch::Different,
        );
        assert!(needed(need));
    }

    #[test]
    fn an_unknown_server_version_needs_one() {
        assert!(needed(restart_need(
            "0.46.0-nkmk.2",
            &MARK,
            None,
            BuildMatch::Unknown
        )));
        assert!(needed(restart_need(
            "0.46.0-nkmk.2",
            &MARK,
            None,
            BuildMatch::Different
        )));
    }

    #[test]
    fn the_same_build_needs_none() {
        assert!(!needed(restart_need(
            "0.46.0-nkmk.2",
            &MARK,
            None,
            BuildMatch::Same
        )));
    }

    #[test]
    fn a_reinstall_of_this_version_needs_none() {
        // a second build of this release's own version, as a reinstall or a promotion leaves
        let need = restart_need(
            "0.46.0-nkmk.2",
            &MARK,
            Some("0.46.0-nkmk.2"),
            BuildMatch::Different,
        );
        assert!(!needed(need));
        assert!(!needed(restart_need(
            "0.46.0-nkmk.2",
            &MARK,
            Some("0.46.0-nkmk.2"),
            BuildMatch::Unknown,
        )));
    }

    #[test]
    fn the_same_version_under_a_stale_mark_still_needs_one() {
        // the release after MARK's forgot the const: its version string proves nothing
        let need = restart_need(
            "0.46.0-nkmk.3",
            &MARK,
            Some("0.46.0-nkmk.3"),
            BuildMatch::Different,
        );
        assert!(needed(need));
    }

    #[test]
    fn this_release_declares_its_own_version() {
        assert_eq!(SERVER_UNCHANGED.declared_for, crate::consts::VERSION);
    }
}

/// The executable a running process started from.
///
/// `/proc/<pid>/exe` is the whole answer on Linux: it is the kernel's own reference to the file,
/// and it says so when the file has since been replaced.
#[cfg(target_os = "linux")]
fn executable_of_pid(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{}/exe", pid)).ok()
}

/// The executable a running process started from.
///
/// macOS has no `/proc`, and `ps -o comm=` is not a substitute - it is truncated at the column
/// width. `proc_pidpath` is the kernel asked directly, and fills a buffer with the full path.
/// It stays the first choice because it is the resolved path, which TCC and the pin logic want.
/// When the file has been deleted it answers nothing, so [`exec_path_of_pid`] answers instead.
#[cfg(target_os = "macos")]
fn executable_of_pid(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    // PROC_PIDPATHINFO_MAXSIZE, which is not exposed by the libc crate
    let mut buffer = vec![0u8; 4096];
    let length = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buffer.as_mut_ptr() as *mut libc::c_void,
            buffer.len() as u32,
        )
    };
    if length <= 0 {
        return exec_path_of_pid(pid);
    }
    buffer.truncate(length as usize);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buffer)))
}

/// The path a process was exec'd with, as the kernel kept it.
///
/// `proc_pidpath` fails with `ENOENT` once the executable file is unlinked, so a server whose
/// binary was removed would have no path at all, and no build to compare. `KERN_PROCARGS2` keeps
/// the exec-time path for the life of the process, so it still names the file that is gone. It is
/// the path handed to `execve`, before symlink resolution, which is why it is only the fallback.
///
/// The size query is not reliable for `KERN_PROCARGS2`, so the buffer is `ARG_MAX` bytes and the
/// call is made once. Any failure answers `None`, exactly as a failed `proc_pidpath` did.
#[cfg(target_os = "macos")]
fn exec_path_of_pid(pid: u32) -> Option<PathBuf> {
    let arg_max = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
    if arg_max <= 0 {
        return None;
    }
    let mut buffer = vec![0u8; arg_max as usize];
    let mut length: libc::size_t = buffer.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buffer.as_mut_ptr() as *mut libc::c_void,
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return None;
    }
    exec_path_from_procargs(&buffer[..length.min(buffer.len())])
}

/// The exec path out of a `KERN_PROCARGS2` buffer: a native-endian `argc`, then the path the
/// process was exec'd with up to its NUL, then the arguments. A buffer too short to hold both, an
/// `argc` below one, or an empty path answers `None`.
///
/// Compiled under `cfg(test)` on every unix so the parsing is tested where macOS is not.
#[cfg(any(target_os = "macos", all(unix, test)))]
fn exec_path_from_procargs(buffer: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let argc = i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?);
    if argc < 1 {
        return None;
    }
    let rest = &buffer[4..];
    let end = rest.iter().position(|byte| *byte == 0)?;
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&rest[..end])))
}

/// Everywhere else there is no portable way to ask, so nothing is claimed.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn executable_of_pid(_pid: u32) -> Option<PathBuf> {
    None
}

/// The build behind the server serving `name` from the socket directory this binary resolved.
///
/// Exactly one such server, or nothing: two servers for one name is its own fault, reported by the
/// post-conditions, and guessing which of them a client will reach would be inventing an answer.
pub fn server_executable(name: &str) -> Option<ExecutableIdentity> {
    executable_of_server(&the_server_for_session(name)?)
}

/// The one server serving `name` from the socket directory this binary resolved.
///
/// Nothing when there is none, and nothing when there are two: the same rule as
/// [`server_executable`], which is this plus the executable.
pub fn the_server_for_session(name: &str) -> Option<ServerProcess> {
    let expected_socket = ZELLIJ_SOCK_DIR.join(crate::sessions::session_id_for(name));
    let mut ours = servers_for_session(name)
        .into_iter()
        .filter(|server| server.socket == expected_socket);
    let server = ours.next()?;
    if ours.next().is_some() {
        return None;
    }
    Some(server)
}

/// The build behind one server process, read out of the OS by its pid, corrected by the file's
/// mtime ([`as_the_server_runs_it`]) and by the version the server stamped as it started
/// ([`as_the_stamp_says`]).
pub fn executable_of_server(server: &ServerProcess) -> Option<ExecutableIdentity> {
    let identity = identify_executable(executable_of_pid(server.pid)?);
    let identity = as_the_server_runs_it(identity, &server.socket);
    // the socket is named by the session id, and the stamp's folder is too
    let stamped = server
        .socket
        .file_name()
        .and_then(|id| id.to_str())
        .and_then(|id| crate::sessions::stamped_server_version(id, server.pid));
    // a server that stamped this build's version, or none, is left as read and costs no more
    // than the stamp's read; only a contradiction is worth identifying this binary for
    match stamped {
        Some(version) if version != crate::consts::VERSION => Some(as_the_stamp_says(
            identity,
            own_executable().as_ref(),
            crate::consts::VERSION,
            Some(&version),
        )),
        _ => Some(identity),
    }
}

/// The identity read off a server's executable path, corrected for what that path no longer holds.
///
/// Two ways the file at the path is not the one the server started from, on every platform: it is
/// gone, or it was written after the server bound `socket`. Either way nothing read off the path
/// describes the running build, so the identity keeps only the path and the `replaced` flag.
///
/// The missing-file rule lives here and not in [`identify_executable`], whose other callers may
/// identify a path that is legitimately absent. A server's own executable is never legitimately
/// absent: Linux marks a removed one " (deleted)", but macOS reports the old path and says nothing.
fn as_the_server_runs_it(identity: ExecutableIdentity, socket: &Path) -> ExecutableIdentity {
    let gone = !identity.replaced && !identity.path.exists();
    if gone || written_after_the_server_started(&identity, socket) {
        identity.read_off_the_wrong_file()
    } else {
        identity
    }
}

/// Whether the file now at the server's executable path was written after that server started.
///
/// **This is the check that stops a refreshed pin being compared with itself.** Everything else
/// here reads the build off the file at the path the process reports, and that file is only the
/// build the process is running while nobody has written over it. `session enable` writes over it:
/// it renames a newer build onto the pinned path under a live server, and from that moment the path
/// holds a build the server is not running. Linux notices on its own - `/proc/<pid>/exe` gains a
/// " (deleted)" suffix once the file is renamed away. **macOS notices nothing**, because
/// `proc_pidpath` reports the path and the path now holds the replacement, so the comparison is the
/// new pin against itself and the answer is `Same`: a machine told its rollout finished while the
/// old server is still serving.
///
/// The reference time is the session's own socket, bound by that server as it came up and never
/// written again. It costs one `stat`, spawns nothing, parses nothing, and cannot be wrong about
/// the order: `session up` refreshes the pin and THEN starts the server, so a pin the running
/// server did start from is always older than the socket.
///
/// What it answers, exactly, is "this file is not the one the process started from" - so a rewrite
/// that did not change the build would be reported as a build that did. That is bounded by
/// [`install_pinned_exe`] being the pin's one writer and refusing to write unless the build
/// differs; nothing in the steady state moves the mtime.
///
/// Both ways of not knowing answer `false`. A socket or an executable that cannot be stat'ed leaves
/// the identity exactly as it was read, because a wrong "your session is stale" sends someone to
/// restart a session that did not need it - the same rule `compare_builds` is written to.
fn written_after_the_server_started(identity: &ExecutableIdentity, socket: &Path) -> bool {
    if identity.replaced {
        // already known to be the wrong file, and there is no mtime left to read
        return false;
    }
    let written = modified_time(&identity.path);
    let bound = modified_time(socket);
    match (written, bound) {
        (Some(written), Some(bound)) => written > bound,
        _ => false,
    }
}

fn modified_time(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// fork addition: `theirs`, a running server's identity, corrected by the version the server
/// stamped as it started. `ours` is the build of version `our_version` it is to be compared with,
/// and `stamped` is the server's stamped version, already checked against its pid.
///
/// **The mtime rule above has a hole on macOS.** The as-is pin refresh keeps the release binary's
/// mtime, which is the CI build time. A server that started between that build and the upgrade
/// bound its socket AFTER the new file's mtime, so the replaced pin reads as the file the server
/// started from. The comparison then sees the new pin against itself and says `Same`.
///
/// The stamp closes it without any file time. One build has one `VERSION`, so a server that
/// stamped another version than ours cannot be running our build. When the identity read off the
/// path compares `Same` with ours and the stamp disagrees, the file at the path is not the one the
/// server runs, and the identity is corrected as a replaced file is. No stamp, or a stamp that
/// agrees, leaves the identity exactly as read: two builds of one version stay the build id's
/// question.
pub fn as_the_stamp_says(
    theirs: ExecutableIdentity,
    ours: Option<&ExecutableIdentity>,
    our_version: &str,
    stamped: Option<&str>,
) -> ExecutableIdentity {
    let contradicted = stamped.is_some_and(|version| version != our_version)
        && compare_builds(ours, Some(&theirs)) == BuildMatch::Same;
    if contradicted {
        theirs.read_off_the_wrong_file()
    } else {
        theirs
    }
}

/// The build of the binary running right now.
pub fn own_executable() -> Option<ExecutableIdentity> {
    std::env::current_exe().ok().map(identify_executable)
}

/// The binary a long-lived process should spawn to run itself again.
///
/// `current_exe()` is the wrong answer after an upgrade on Linux. An upgrade renames a new build
/// over the running file, and the kernel then reports the old path with a " (deleted)" suffix. A
/// process that execs that path fails with `ENOENT` on every spawn until it is restarted. This
/// strips the suffix, so the spawn runs the build that is there now.
pub fn own_exe_for_spawn() -> std::io::Result<PathBuf> {
    exe_for_spawn(
        std::env::current_exe()?,
        &crate::session_service::path_dirs(),
    )
}

/// [`own_exe_for_spawn`], with `path_dirs` standing in for `PATH`.
///
/// When the stripped path does not exist either - the upgrade took the whole versioned directory -
/// it falls back to the first entry on `PATH` with the same file name.
pub fn exe_for_spawn(exe: PathBuf, path_dirs: &[PathBuf]) -> std::io::Result<PathBuf> {
    let exe = match exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        Some(real_path) => PathBuf::from(real_path),
        None => exe,
    };
    if exe.exists() {
        return Ok(exe);
    }
    let name = exe.file_name().unwrap_or_else(|| "zellij".as_ref());
    path_dirs
        .iter()
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "{} no longer exists, and no `{}` is on PATH",
                    exe.display(),
                    name.to_string_lossy()
                ),
            )
        })
}

/// The path of the binary running right now, with symlinks resolved.
///
/// macOS keys a TCC grant (Full Disk Access and friends) to the RESOLVED executable, so anything
/// that shows a user which binary to grant has to name this path. A package manager installs the
/// binary in a versioned directory and puts a symlink on PATH; `current_exe()` hands back the
/// symlink, which is a path TCC never records. Falls back to the unresolved path, which is still
/// truer than nothing when the resolve fails.
pub fn own_executable_path() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?;
    Some(std::fs::canonicalize(&path).unwrap_or(path))
}

/// What a pass over the pinned copy did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinOutcome {
    /// There was no file at the pinned path, and now there is.
    Installed(PathBuf),
    /// The pinned path held a different build, and now holds this one.
    Refreshed(PathBuf),
    /// The pinned path already holds this build. The common case, and the reason the build is
    /// identified at all: copying 40 MB on every `session up` for nothing.
    UpToDate(PathBuf),
    /// The pinned path held an anchored signature and a different build, and now holds this
    /// release build with the Developer ID signature it arrived with - nothing was signed here.
    /// Copying, verifying and renaming were one transaction; see
    /// [`refresh_pin_through_signing`](crate::session_signing::refresh_pin_through_signing).
    AsReleased(PathBuf),
    /// The pinned path holds an anchored signature and a DIFFERENT build, and it was left exactly
    /// as it was: the build is not a release build, or this run was told to leave the signed pin
    /// alone, or the copy did not verify. The caller gets the path anyway: the previous
    /// signed copy is a working server that still holds its macOS grants, and starting it beats
    /// replacing it with a new build that holds none. The refusal has already been reported.
    Kept(PathBuf),
    /// The pin would have been written, and was not, because THIS BUILD IS A RELEASE CANDIDATE.
    /// The path is handed back for reporting only - see
    /// [`release_candidate_must_not_be_pinned`], and the callers, which run the candidate itself
    /// rather than a pin that may not even exist.
    Candidate(PathBuf),
}

impl PinOutcome {
    pub fn path(&self) -> &Path {
        match self {
            PinOutcome::Installed(path)
            | PinOutcome::Refreshed(path)
            | PinOutcome::UpToDate(path)
            | PinOutcome::AsReleased(path)
            | PinOutcome::Kept(path)
            | PinOutcome::Candidate(path) => path,
        }
    }
}

/// What the pin's one writer decided to do about a pin it was about to overwrite.
///
/// Gated with the writer: `install_pinned_exe` is `cfg(unix)`, and a platform with no pin to write
/// has nothing to decide.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum PinRefresh {
    /// Nothing to protect: no signature, or an ad-hoc one that a rebuild voids anyway. The
    /// ordinary copy proceeds.
    Copy,
    /// The transaction put this release build at the pin's path with its own signature. Nothing
    /// more to do, and nothing to re-stamp - the transaction wrote the stamp itself.
    AsReleased,
    /// The pin carries a signature this run cannot replace, so it was not touched. The reason, for
    /// the one line that says so.
    Kept(String),
}

/// The decision, with the two facts it turns on supplied by the caller.
///
/// Pure and injectable so that the rule can be tested where `codesign` cannot run: an anchored pin
/// is never overwritten, a transaction that lands a release build owns the refresh, and one that
/// refuses leaves the pin alone rather than falling through to the copy.
#[cfg(unix)]
fn decide_pin_refresh<A, S>(anchored: A, install: S) -> PinRefresh
where
    A: FnOnce() -> bool,
    S: FnOnce() -> Result<(), String>,
{
    if !anchored() {
        return PinRefresh::Copy;
    }
    match install() {
        Ok(()) => PinRefresh::AsReleased,
        Err(reason) => PinRefresh::Kept(reason),
    }
}

/// Whether a version string names a release candidate.
///
/// `release.yml` builds an RC tag from the untouched checkout, so a candidate's binary reports the
/// version it may become (`0.46.1-nkmk.52`) and is promoted without a rebuild. Only a candidate
/// from before nkmk.52 reports its tag, such as `0.45.1-nkmk.23-rc.1`, and this still recognises
/// one of those so it never becomes the pin.
pub fn version_is_a_release_candidate(version: &str) -> bool {
    version.contains("-rc.")
}

/// Whether the binary running now is a release candidate.
pub fn this_build_is_a_release_candidate() -> bool {
    version_is_a_release_candidate(crate::consts::VERSION)
}

/// A candidate never becomes the pin, and this is the only place that decides it.
///
/// The pin is not a cache of the build that happened to run last - it is the binary the launcher
/// starts and a restart comes back on. AGENTS.md puts it plainly: RC tags are proof, never install
/// targets. But the pin's writer only ever asked whether the build DIFFERS, so proving a candidate
/// on a machine put the candidate on the path that machine restarts from, and the next reboot
/// brought up a session on a build that was never released. It happened during an RC proof, with
/// the rc formula linked, which is the one situation the whole rule exists for.
///
/// Said once per pin per process, for the reason the signing refusal is: `session up` asserts the
/// pin and then launches a client, which resolves the server binary through the pin again, so one
/// command reaches this twice and two lines would read as two faults.
#[cfg(unix)]
fn release_candidate_must_not_be_pinned(target: &Path) -> bool {
    if !this_build_is_a_release_candidate() {
        return false;
    }
    let refused = release_candidate_refused_for(target);
    if let Ok(mut said) = CANDIDATE_REFUSALS.lock() {
        if !said.iter().any(|pin| pin == target) {
            said.push(target.to_path_buf());
            if refused {
                eprintln!(
                    "warning: {} was left alone: this build is a release candidate ({}), and the \
                     pin is the build a restart comes back on.",
                    target.display(),
                    crate::consts::VERSION
                );
            } else {
                eprintln!(
                    "warning: pinning release candidate {} at {}: {}=1 is set and the pin is \
                     outside this account's home directory.",
                    crate::consts::VERSION,
                    target.display(),
                    PIN_ALLOW_RC_ENV
                );
            }
        }
    }
    refused
}

/// The variable that lets a release candidate write a pin OUTSIDE the account's home directory:
/// the scratch pin an RC proof refreshes to prove the as-is signature path. See
/// [`release_candidate_refused_for`].
pub const PIN_ALLOW_RC_ENV: &str = "ZELLIJ_PIN_ALLOW_RC";

/// Whether this build may not write the pin at `target` because it is a release candidate.
///
/// The one question every door to the pin asks: [`install_pinned_exe`], and doctor's deferred
/// signing refresh, which writes the pin through the signing transaction and never reaches that
/// function. Asked of the same predicate, so the two cannot disagree. Prints nothing; the writer
/// says the line once.
///
/// A candidate is refused unless `ZELLIJ_PIN_ALLOW_RC=1` is set AND the pin is outside the
/// account's home directory, read from the passwd database rather than from `HOME` - a proof sets
/// `HOME` to a scratch directory, and the real pin lives under the real one. So the override can
/// reach a scratch pin and never the pin a restart comes back on.
#[cfg(unix)]
pub fn release_candidate_refused_for(target: &Path) -> bool {
    if !this_build_is_a_release_candidate() {
        return false;
    }
    let allowed = std::env::var(PIN_ALLOW_RC_ENV).map_or(false, |value| value == "1");
    !candidate_may_pin(allowed, target, account_home().as_deref())
}

/// The override's rule, apart from the environment, so it can be tested. A candidate may write the
/// pin only when the override is set, the account's home is known, and the pin is not under it.
#[cfg(unix)]
fn candidate_may_pin(allowed: bool, target: &Path, account_home: Option<&Path>) -> bool {
    let Some(home) = account_home else {
        return false;
    };
    if !allowed {
        return false;
    }
    !path_is_under_home(target, home)
}

/// Whether `target` is under `home`, by any spelling of either.
#[cfg(unix)]
fn path_is_under_home(target: &Path, home: &Path) -> bool {
    // Both spellings of each, as typed and as the disk resolves them, and a pin is under the home
    // when ANY spelling is. A link outside the home that leads into it is the home; so is a link
    // inside the home that leads out of it, such as a `~/.cache` or `~/.local/share` that is a
    // symlink to another disk - which is exactly where the real pin can live.
    let homes = [
        home.to_path_buf(),
        home.canonicalize().unwrap_or_else(|_| home.to_path_buf()),
    ];
    let resolved = match (target.parent(), target.file_name()) {
        (Some(parent), Some(name)) => parent
            .canonicalize()
            .map(|parent| parent.join(name))
            .unwrap_or_else(|_| target.to_path_buf()),
        _ => target.to_path_buf(),
    };
    [target.to_path_buf(), resolved]
        .iter()
        .any(|spelling| homes.iter().any(|home| spelling.starts_with(home)))
}

/// Whether a scratch environment must leave the pin at `target` alone, and the line that says so.
///
/// A scratch environment is one whose `ZELLIJ_SOCKET_DIR` moves the socket directory off this
/// user's default. A generated unit never sets that variable (`FORBIDDEN_ENV_NAMES` in
/// `session_service`), so the launcher that runs the real pin never counts as scratch. Its pin is
/// still the real one when it lies under the account's home, read from the passwd database as the
/// release-candidate guard does: a scratch run that moved its sockets and not its pin would copy a
/// dev build over the build the real launcher runs. A pin outside that home is a scratch pin.
#[cfg(unix)]
pub fn scratch_pin_refusal(target: &Path) -> Option<String> {
    let explicit = crate::envs::get_socket_dir().ok().map(PathBuf::from);
    let default = crate::consts::ZELLIJ_PROJ_DIR
        .runtime_dir()
        .map_or_else(|| crate::consts::ZELLIJ_TMP_DIR.clone(), |p| p.to_owned());
    let redirected = socket_dir_redirects(explicit.as_deref(), &default);
    if scratch_may_write_pin(redirected, target, account_home().as_deref()) {
        return None;
    }
    let fix = if cfg!(target_os = "macos") {
        "on macOS XDG_DATA_HOME does not move it: give the scratch config no `pin_exe`, or \
         `pin_exe \"<scratch path>\"`"
    } else {
        "set XDG_DATA_HOME to a scratch directory too"
    };
    Some(format!(
        "refusing to write the pin {}: ZELLIJ_SOCKET_DIR points at a scratch socket directory, \
         but the pin is the real one under this account's home; {}",
        target.display(),
        fix
    ))
}

/// Whether an explicit socket directory moves the sockets off `default`, by any spelling.
#[cfg(unix)]
fn socket_dir_redirects(explicit: Option<&Path>, default: &Path) -> bool {
    let Some(explicit) = explicit else {
        return false;
    };
    let spell = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    explicit != default && spell(explicit) != spell(default)
}

/// The rule, apart from the environment. Outside a scratch environment the pin is always the
/// pin's own business. Inside one, the pin may be written only when it is not under the account's
/// home, and an account with no known home writes none.
#[cfg(unix)]
fn scratch_may_write_pin(redirected: bool, target: &Path, account_home: Option<&Path>) -> bool {
    if !redirected {
        return true;
    }
    match account_home {
        Some(home) => !path_is_under_home(target, home),
        None => false,
    }
}

/// This account's home directory as the passwd database records it, whatever `HOME` says.
#[cfg(unix)]
fn account_home() -> Option<PathBuf> {
    nix::unistd::User::from_uid(nix::unistd::getuid())
        .ok()
        .flatten()
        .map(|user| user.dir)
}

/// Pins this process has already left alone for being a candidate, so the line is said once.
#[cfg(unix)]
static CANDIDATE_REFUSALS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Pins this process has already refused to refresh, so the refusal is said once.
#[cfg(unix)]
static PIN_REFUSALS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Ask the decision, and report a refusal ONCE per pin per process.
///
/// Once is the requirement, not a nicety. `zellij session up` asserts the pin and then launches a
/// client, which resolves the server binary through the pin again - so a machine whose refresh is
/// refused reaches this twice in one command. Saying it twice would read as two faults.
#[cfg(unix)]
fn guard_anchored_pin(source: &Path, target: &Path) -> PinRefresh {
    if pin_refusal_already_said(target) {
        return PinRefresh::Kept(String::new());
    }
    let decision = decide_pin_refresh(
        || crate::session_signing::pin_is_anchored(&crate::session_doctor::SystemCommander, target),
        || crate::session_signing::refresh_pin_through_signing(source, target),
    );
    if let PinRefresh::Kept(reason) = &decision {
        if let Ok(mut said) = PIN_REFUSALS.lock() {
            said.push(target.to_path_buf());
        }
        say_the_pin_was_not_refreshed(reason);
    }
    decision
}

#[cfg(unix)]
fn pin_refusal_already_said(target: &Path) -> bool {
    PIN_REFUSALS
        .lock()
        .map(|said| said.iter().any(|pin| pin == target))
        .unwrap_or(false)
}

/// The one line a machine whose refresh was refused is told, and the only place it is written.
#[cfg(unix)]
fn say_the_pin_was_not_refreshed(reason: &str) {
    eprintln!("warning: the pin was NOT refreshed: {}", reason);
    eprintln!("         the previously signed copy is still in place, on the previous build,");
    eprintln!("         and that is the build this session starts. Every grant it holds is");
    eprintln!("         intact. Install the brew release to finish the upgrade: its build is");
    eprintln!("         pinned with its own signature.");
}

/// Put this build at `target`, if it is not there already.
///
/// WRITTEN TO A TEMP FILE IN THE SAME DIRECTORY AND `rename(2)`d over the target, never in place.
/// The comment that stood here said the opposite - that the refresh had to keep the inode, because
/// macOS keys a permission grant to the file rather than the path. That model is refuted. TCC.db
/// has no inode or device column: a non-bundled client is keyed by absolute PATH plus a recorded
/// `csreq` requirement the running process has to satisfy. Mysk's 2026-07 write-up overwrites an
/// executable in place, keeping the inode, and the grants are gone anyway. Path stability is what
/// earns the pin its place, and a rename preserves the path.
///
/// Two reasons for the rename stand on their own, whatever TCC does:
///
/// - it is atomic, so no reader ever sees a half-written binary at the pinned path;
/// - it does not fail `ETXTBSY` against a running server, which holds the pinned copy open for
///   execution. An in-place refresh under a live session also left the kernel holding the OLD
///   cdhash for that vnode, and the next launch died with `OS_REASON_CODESIGNING` while
///   `codesign --verify` called the file valid on disk.
///
/// Whether to write at all is decided by [`pin_is_stale`], which asks what the pinned copy was made
/// FROM rather than what it now contains. The pinned copy is not required to stay byte-identical to
/// its source - signing it changes it deliberately - so a comparison of the two files would call a
/// signed pin stale and copy over the signature on the next `session up`.
///
/// That question is asked of a SHA-256 of the source, which is 40 MB of reading on a pass that
/// nearly always concludes nothing has to be done. [`pin_hash_can_be_skipped`] is a cache in front
/// of it, keyed on what the source looks like to `stat`. It is a cache and not an answer: it can
/// only skip the hash, never supply one, and every case it is unsure about falls through to
/// hashing.
///
/// A write that fails part-way leaves nothing behind: the temp file is removed and the pinned path
/// still holds whatever it held before, which is a working binary rather than a short one.
///
/// **A source that IS the target is refused before any of that.** Once the launcher runs the pin,
/// `session up` passes the pin as its own source - see `pin_this_build_at` - and there is nothing
/// a copy could achieve. Allowed through, it does harm: a SIGNED pin fails the stamp comparison,
/// because signing changed the very file the stamp was taken from, so the refresh copies the pin
/// over itself AND rewrites the stamp to the signed copy's own hash. The next zellij run off
/// `PATH` then reads its unchanged package binary as stale and copies it over the signature,
/// taking every macOS grant with it. Nothing upstream of here can tell the two paths apart.
///
/// **THE ONE WRITER, and it never replaces an anchored signature with anything but a release.** Every path
/// that puts a build at the pin comes through here - `session up`, `session enable`, doctor's
/// `--fix`, and `server_exe_for_interactive_launch` on every interactive launch - and the last of
/// those is why the rule lives here rather than in a caller. It was added to ONE caller first,
/// and the caller that had not been told copied an unsigned build over an Apple Development
/// signature on the very next launch, while the other caller's refusal was still on the screen. A
/// rule a caller can be written without is a rule that will be written without. So: an existing
/// pin that carries an anchored signature is refreshed through the signing transaction - which
/// takes only a release build, as it arrived - or not at all, and a caller cannot ask for anything
/// else, because there is no parameter to ask with.
#[cfg(unix)]
pub fn install_pinned_exe(source: &Path, target: &Path) -> Result<PinOutcome, String> {
    if is_the_same_file(source, target) {
        return Ok(PinOutcome::UpToDate(target.to_path_buf()));
    }
    // A scratch environment touches nothing beside the real pin, not even its stamp. The verbs ask
    // this first and exit; this is the backstop for every other caller, an interactive launch
    // above all, which then serves the session from the build it already is.
    if let Some(refusal) = scratch_pin_refusal(target) {
        return Err(refusal);
    }
    let key = source_identity(source);
    // the pin's OWN identity, asked before anything below trusts the stamp beside it: a stamp
    // vouches for the file zellij wrote, not for whatever was copied over it since
    let replaced = target.exists() && pin_replaced_behind_its_stamp(target);
    if target.exists() && !replaced && pin_hash_can_be_skipped(target, key.as_ref()) {
        return Ok(PinOutcome::UpToDate(target.to_path_buf()));
    }
    let source_hash = sha256_of_file(source);
    if target.exists() && !replaced && !pin_stamp_is_stale(source, target, source_hash.as_deref()) {
        // the pin is current, but nothing here could say so without hashing 40 MB. Record what the
        // source looked like while it was hashed, so the next pass answers from two `stat`s.
        record_pin_source(target, source_hash.as_deref(), key.as_ref());
        return Ok(PinOutcome::UpToDate(target.to_path_buf()));
    }
    let refreshing = target.exists();
    // The SECOND guard on the one writer, and it is asked first because it is the cheaper refusal:
    // a candidate must not reach the pin at all, so it must not reach the signing transaction
    // either - that would run `codesign` over a build that is not going to be installed whatever
    // the answer. Asked here rather than at the top so that a candidate whose
    // build already IS the pin still reports `UpToDate` and says nothing: the line is for a write
    // that was prevented, not for every command an RC runs.
    if release_candidate_must_not_be_pinned(target) {
        return Ok(PinOutcome::Candidate(target.to_path_buf()));
    }
    // THE guard, and it is here because here is the only place the pin is written. A pin that
    // holds an anchored signature holds macOS grants with it, and a plain copy over it destroys
    // both - so from this point the copy runs only once something has said there is nothing to
    // lose. See `guard_anchored_pin`.
    if refreshing {
        match guard_anchored_pin(source, target) {
            PinRefresh::Copy => {},
            PinRefresh::AsReleased => return Ok(PinOutcome::AsReleased(target.to_path_buf())),
            PinRefresh::Kept(_) => return Ok(PinOutcome::Kept(target.to_path_buf())),
        }
    }
    let directory = pin_directory(target);
    std::fs::create_dir_all(&directory).map_err(|e| pin_write_error(&directory, &e))?;
    let mut input = std::fs::File::open(source)
        .map_err(|e| format!("could not read {}: {}", source.display(), e))?;
    // the same directory, or the rename would cross a filesystem and stop being a rename
    let temporary = directory.join(format!("{}{}.tmp", pin_temp_prefix(), std::process::id()));
    if let Err(reason) = write_pin_temp(&mut input, &temporary) {
        let _ = std::fs::remove_file(&temporary);
        return Err(reason);
    }
    if let Err(error) = std::fs::rename(&temporary, target) {
        let _ = std::fs::remove_file(&temporary);
        return Err(pin_write_error(target, &error));
    }
    sync_pin_directory(&directory);
    // `key` is reused rather than re-`stat`ing the source, and the pairing is the safety. The key
    // exists to say "this hash was taken from a source that looked like THIS", so it has to name
    // the source as it looked WHEN IT WAS HASHED. A source that changed while it was being read
    // then leaves a key the next pass cannot match, which is a re-hash and a correction. A
    // post-copy `stat` would instead file the OLD hash under the NEW identity - the next pass
    // matches, skips the hash, and calls the pin current for as long as the source sits still.
    record_pin_source(target, source_hash.as_deref(), key.as_ref());
    record_pin_identity(target, None);
    Ok(if refreshing {
        PinOutcome::Refreshed(target.to_path_buf())
    } else {
        PinOutcome::Installed(target.to_path_buf())
    })
}

/// Record which source build the pin was made from, when something other than
/// [`install_pinned_exe`] put it there.
///
/// The macOS signing flow refreshes and signs as one transaction - see
/// [`SigningContext::refresh_from`](crate::session_signing::SigningContext) - so it writes the pin
/// itself and this is how the stamp beside it stays true. Without it the next run reads a stamp
/// naming the previous build, decides the pin is stale, and refreshes a pin that is current.
///
/// The order is the same as `install_pinned_exe`'s and for the same reason: the identity is taken
/// BEFORE the hash, so a source that changed while it was read leaves a key the next pass cannot
/// match, which is a re-hash and a correction rather than a stale hash filed under a fresh identity.
#[cfg(unix)]
pub fn record_pin_refreshed_from(source: &Path, target: &Path) {
    let key = source_identity(source);
    let source_hash = sha256_of_file(source);
    record_pin_source(target, source_hash.as_deref(), key.as_ref());
    record_pin_identity(target, None);
}

/// Signing is a macOS flow, and `session_signing` compiles everywhere. A stub rather than a
/// `cfg` at the call site: the caller states what it wants once, and the platforms that have no
/// pin to stamp say so here.
#[cfg(not(unix))]
pub fn record_pin_refreshed_from(_source: &Path, _target: &Path) {}

/// Flush a temp the signing flow wrote, before it is renamed over the pin.
///
/// The same guarantee [`install_pinned_exe`] gives its own copy, and it now matters just as much:
/// that rename IS the pin refresh when the two steps are one transaction, so a temp that is not on
/// the disk is a pin that may not be there after a crash. Reported rather than best-effort, for the
/// reason [`sync_pin_temp`] gives - the next statement renames it over the only good binary there
/// is.
///
/// The file is opened again rather than kept: `codesign` wrote it, so this side never held a handle
/// to it. `fsync` on a read-only descriptor is what it needs and all it needs.
#[cfg(unix)]
pub fn flush_pin_temp(temporary: &Path) -> Result<(), String> {
    let handle = std::fs::File::open(temporary)
        .map_err(|e| format!("could not open {} to flush it: {}", temporary.display(), e))?;
    sync_pin_temp(&handle, temporary)
}

#[cfg(not(unix))]
pub fn flush_pin_temp(_temporary: &Path) -> Result<(), String> {
    Ok(())
}

/// Put the renamed NAME on the disk too, after the rename. Best-effort; see [`sync_pin_directory`].
#[cfg(unix)]
pub fn flush_pin_directory(directory: &Path) {
    sync_pin_directory(directory);
}

#[cfg(not(unix))]
pub fn flush_pin_directory(_directory: &Path) {}

/// Whether [`install_pinned_exe`] would write, asked without writing.
///
/// The same questions that function asks, in the same order, so that a dry run reports the
/// decision the real run makes rather than a guess at it. A dry run whose answer is derived some
/// other way is a dry run that eventually disagrees with the fix, and then it is worse than no dry
/// run at all.
///
/// The same-file question is the FIRST of them, and it was missing here while
/// [`install_pinned_exe`] had it - which is a disagreement with real consequences rather than a
/// tidiness point. Doctor run from the pin itself (its directory is on `PATH`, which is the point
/// of pinning) asks this, is told the pin is stale against itself, copies the file over itself,
/// re-signs it, and stamps it with its OWN hash. The next run from the package path then sees a
/// stamp naming the wrong source, calls the pin stale, and copies back over the signature just
/// made. The two alternate for ever, re-signing on every pass, and each cycle throws away the
/// grants the last signature earned.
#[cfg(unix)]
pub fn pin_needs_refresh(source: &Path, target: &Path) -> bool {
    if is_the_same_file(source, target) {
        return false;
    }
    !target.exists() || pin_is_stale(source, target, sha256_of_file(source).as_deref())
}

/// The file recording which source build the pinned copy was made from.
///
/// Beside the pin rather than inside it: the pin has to stay a plain executable a launcher can run,
/// and on macOS its bytes are the thing a signature covers.
#[cfg(unix)]
pub fn pin_source_stamp(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".source-sha256");
    pin_directory(target).join(name)
}

/// The file caching WHICH source the stamp's hash was taken from, as the source looked at the time.
///
/// A second file rather than a second line in the stamp, for two reasons. The stamp is the
/// authority and this is a cache, and a reader that cannot tell them apart will eventually trust
/// the wrong one. And the stamp's format is `<hash>\n` and is compared with `trim()`, so a build
/// that predates this file reads a one-line stamp exactly as it always did - append a line and
/// every older binary on the machine calls the pin stale and copies 40 MB to fix it.
#[cfg(unix)]
pub fn pin_source_key(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".source-key");
    pin_directory(target).join(name)
}

/// What a source file looks like from the outside, cheaply.
///
/// Device and inode as well as size and mtime, because they cost nothing here and they close the
/// commonest way the other three lie: a package manager that unpacks a new build over the old path
/// writes a NEW file, and a new file has a new inode however carefully its mtime was preserved.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SourceIdentity {
    device: u64,
    inode: u64,
    size: u64,
    modified_seconds: i64,
    modified_nanoseconds: u32,
}

#[cfg(unix)]
impl SourceIdentity {
    fn encode(&self) -> String {
        format!(
            "{} {} {} {} {}",
            self.device, self.inode, self.size, self.modified_seconds, self.modified_nanoseconds
        )
    }

    /// Anything that does not parse is no answer rather than a wrong one - the caller then hashes,
    /// which is what it would have done without this file at all.
    fn decode(fields: &[&str]) -> Option<SourceIdentity> {
        let [device, inode, size, seconds, nanoseconds] = fields else {
            return None;
        };
        Some(SourceIdentity {
            device: device.parse().ok()?,
            inode: inode.parse().ok()?,
            size: size.parse().ok()?,
            modified_seconds: seconds.parse().ok()?,
            modified_nanoseconds: nanoseconds.parse().ok()?,
        })
    }
}

/// Whether two paths name one file, asked of the inode rather than of the spelling.
///
/// A symlink, a hard link and a second spelling of the same directory all reach the pin under a
/// name that is not the pin's, and every one of them is still the pin.
#[cfg(unix)]
pub fn is_the_same_file(one: &Path, other: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let (Ok(one), Ok(other)) = (std::fs::metadata(one), std::fs::metadata(other)) else {
        return false;
    };
    one.dev() == other.dev() && one.ino() == other.ino()
}

#[cfg(unix)]
fn source_identity(source: &Path) -> Option<SourceIdentity> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(source).ok()?;
    Some(SourceIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.size(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec() as u32,
    })
}

/// Whether the 40 MB hash of the source can be skipped on this pass.
///
/// THIS IS A CACHE AND NOT THE ANSWER. The question the pin actually turns on is the one
/// [`pin_is_stale`] asks - does the stamp name the hash of the source in front of us - and the
/// recorded hash stays the only thing allowed to settle it. All this decides is whether the hash
/// has to be TAKEN AGAIN, and it says yes to anything it is not certain about: no key file, a key
/// file that does not parse, a key file recorded against a different stamp, a source that will not
/// `stat`. Every one of those falls through to hashing, which is the behaviour that existed before
/// this cache did.
///
/// It earns its place on the pass that does nothing, which is nearly every pass. `session up` runs
/// from a watchdog every minute and an interactive launch runs it too, and hashing 40 MB to
/// discover that nothing changed cost around 75 ms of every one of them.
///
/// **The blind spot, stated plainly.** A source rewritten in place, to the same size, with its
/// mtime restored and its inode kept, is a source this returns `true` for - so the pin is left
/// alone though its source now holds different bytes. Nothing short of hashing can see that, which
/// is the trade. It needs a writer that preserves size, mtime and inode together: no package
/// manager does, `install` and `cp` do not, and `cp -p` keeps the mtime but writes through a new
/// file only when the target is unlinked first. The recovery is `zellij session doctor --fix` after
/// removing the key file, or any change to the source that moves one of the five fields.
#[cfg(unix)]
fn pin_hash_can_be_skipped(target: &Path, key: Option<&SourceIdentity>) -> bool {
    let Some(key) = key else {
        return false;
    };
    let Ok(recorded) = std::fs::read_to_string(pin_source_key(target)) else {
        return false;
    };
    let fields: Vec<&str> = recorded.split_whitespace().collect();
    let Some((recorded_hash, recorded_identity)) = fields.split_first() else {
        return false;
    };
    if SourceIdentity::decode(recorded_identity) != Some(*key) {
        return false;
    }
    // the key names the hash it was recorded beside. A stamp rewritten by anything else - an older
    // build, a hand-edit, the signing flow re-stamping the pin - leaves the two disagreeing, and a
    // key that does not belong to the stamp in force is not allowed to speak for it.
    match std::fs::read_to_string(pin_source_stamp(target)) {
        Ok(stamped) => stamped.trim() == *recorded_hash,
        Err(_) => false,
    }
}

/// Whether the pinned copy has to be written again.
///
/// The question is NOT whether the two files agree. Once the pin is signed it differs from its
/// source by design, and every signature is a fresh certificate over a fresh cdhash - so an answer
/// derived from the pin's own contents says "stale" forever and the next `session up`, a minute
/// later on the watchdog, copies over the work. What settles it is the source this copy was made
/// from, recorded when it was made.
///
/// A stamp that is missing or unreadable means stale. A pin nobody stamped is a pin from before
/// this scheme, or one somebody put there by hand, and re-copying it once is cheap and correct.
///
/// [`compare_builds`] is the fallback for a source that cannot be hashed at all, which is the same
/// judgement the pin used before there were stamps: worse, because it cannot see a signature, but
/// better than refusing to answer.
#[cfg(unix)]
fn pin_is_stale(source: &Path, target: &Path, source_hash: Option<&str>) -> bool {
    pin_stamp_is_stale(source, target, source_hash)
        || (target.exists() && check_pin_identity(target) == PinIdentity::Replaced)
}

/// The stamp's half of [`pin_is_stale`]: does the stamp name the source in front of us. It says
/// nothing about whether the pin is still the file the stamp was written beside - that is
/// [`check_pin_identity`]'s question.
#[cfg(unix)]
fn pin_stamp_is_stale(source: &Path, target: &Path, source_hash: Option<&str>) -> bool {
    let Some(source_hash) = source_hash else {
        let ours = identify_executable(source.to_path_buf());
        let theirs = identify_executable(target.to_path_buf());
        return compare_builds(Some(&ours), Some(&theirs)) != BuildMatch::Same;
    };
    match std::fs::read_to_string(pin_source_stamp(target)) {
        Ok(recorded) => recorded.trim() != source_hash,
        Err(_) => true,
    }
}

/// Record what the pin was made from, so the next pass can tell a signed pin from a stale one.
///
/// Best effort, and deliberately not an error: the copy is in place and working, and a stamp that
/// could not be written costs one needless 40 MB copy on the next pass rather than a failed
/// `session up`. A partial write is self-correcting for the same reason - it cannot match, so the
/// pin reads stale and is written again.
///
/// The stamp is written FIRST and the key second, and the order is the safety. A key naming a hash
/// the stamp does not carry is ignored by [`pin_hash_can_be_skipped`], so a crash between the two
/// writes costs one hash and never a wrong answer - where the reverse order would leave a key
/// vouching for a stamp that was never written.
#[cfg(unix)]
fn record_pin_source(target: &Path, source_hash: Option<&str>, key: Option<&SourceIdentity>) {
    let stamp = pin_source_stamp(target);
    let key_file = pin_source_key(target);
    match source_hash {
        Some(hash) => {
            // a stamp that already says this is left as it is: the pin's identity record is bound
            // to the stamp file's own `stat`, and rewriting the same line would unbind it
            let line = format!("{}\n", hash);
            let already = std::fs::read_to_string(&stamp).is_ok_and(|stamped| stamped == line);
            if !already && std::fs::write(&stamp, line).is_err() {
                // no stamp means no authority, and a cache for an authority that is not there is
                // the one state that could outlive its stamp and be believed later
                let _ = std::fs::remove_file(&key_file);
                let _ = std::fs::remove_file(pin_identity_record(target));
                return;
            }
            match key {
                Some(key) => {
                    let _ = std::fs::write(key_file, format!("{} {}\n", hash, key.encode()));
                },
                None => {
                    let _ = std::fs::remove_file(key_file);
                },
            }
        },
        // a stamp left over from an earlier pin would name a source this copy did not come from
        None => {
            let _ = std::fs::remove_file(stamp);
            let _ = std::fs::remove_file(key_file);
            let _ = std::fs::remove_file(pin_identity_record(target));
        },
    }
}

/// The file recording what the PIN itself looked like when zellij wrote it.
///
/// The stamp says which build the pin was made from. It cannot say the pin is still that file: a
/// `cp` of another build over a stamped pin leaves the stamp vouching for the replacement, and
/// every reader of the stamp - `session up`, doctor, an interactive launch - called it current.
/// This record closes that. A third file rather than a field in the stamp, for the reason
/// [`pin_source_key`] gives: an older build reads a one-line stamp and must keep reading it.
///
/// One line: the stamp hash it was recorded beside, the pin's SHA-256, the pin's `stat` identity,
/// and the stamp file's own `stat` identity. See [`check_pin_identity`] for how each is used.
#[cfg(unix)]
pub fn pin_identity_record(target: &Path) -> PathBuf {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(".pin-identity");
    pin_directory(target).join(name)
}

/// What the pin's identity record says about the file at the pinned path now.
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum PinIdentity {
    /// The pin looks, to `stat`, exactly as it did when zellij wrote it.
    Verified,
    /// The pin's `stat` moved and its bytes did not - a `touch`, or a copy of the very same file.
    /// The hash is handed back so a writer can record the new `stat` without taking it again.
    SameBytes(String),
    /// Nothing to check against: no record, one that does not parse, or one that belongs to
    /// another stamp - left by a build from before this record existed, or by one that has since
    /// rewritten the stamp. The stamp is believed, as it always was.
    Unverified,
    /// The pin is not the file zellij wrote beside this stamp.
    Replaced,
}

/// Whether the file at the pinned path is still the one zellij wrote beside the stamp in force.
///
/// **The cost is two `stat`s on nearly every pass.** The pin's `stat` identity - device, inode,
/// size, mtime - is compared first, and a match settles it. Only a pin whose `stat` moved is
/// hashed, once, to tell a `touch` from a replacement. `cp` over a pin writes in place and moves
/// the mtime; `cp -p` keeps the mtime and moves the size unless the two builds are one length; `mv`
/// and `install` bring a new inode. The blind spot is the one [`pin_hash_can_be_skipped`] already
/// accepts for the source: a writer that keeps all four.
///
/// **A record belongs to one stamp, and to one write of it.** It names the stamp's hash and the
/// stamp file's own `stat`. A build from before this record re-stamps without re-recording, so a
/// record it left behind would describe a pin that build has since rewritten - by refreshing it,
/// or by signing it in place - and calling that "replaced outside zellij" would copy over a pin
/// zellij wrote itself. A stamp written since the record makes the record say nothing.
#[cfg(unix)]
fn check_pin_identity(target: &Path) -> PinIdentity {
    let Ok(recorded) = std::fs::read_to_string(pin_identity_record(target)) else {
        return PinIdentity::Unverified;
    };
    let fields: Vec<&str> = recorded.split_whitespace().collect();
    let [stamp_hash, pin_hash, rest @ ..] = fields.as_slice() else {
        return PinIdentity::Unverified;
    };
    if rest.len() != 10 {
        return PinIdentity::Unverified;
    }
    let (Some(pin_then), Some(stamp_then)) = (
        SourceIdentity::decode(&rest[..5]),
        SourceIdentity::decode(&rest[5..]),
    ) else {
        return PinIdentity::Unverified;
    };
    let stamp = pin_source_stamp(target);
    match std::fs::read_to_string(&stamp) {
        Ok(stamped) if stamped.trim() == *stamp_hash => {},
        _ => return PinIdentity::Unverified,
    }
    if source_identity(&stamp) != Some(stamp_then) {
        return PinIdentity::Unverified;
    }
    let Some(pin_now) = source_identity(target) else {
        return PinIdentity::Unverified;
    };
    if pin_now == pin_then {
        return PinIdentity::Verified;
    }
    match sha256_of_file(target) {
        Some(hash) if hash == *pin_hash => PinIdentity::SameBytes(hash),
        _ => PinIdentity::Replaced,
    }
}

/// Whether the pin was replaced behind its stamp's back, asked by a command that only reports:
/// `session status` and doctor's dry run. Writes nothing and prints nothing.
#[cfg(unix)]
pub fn pin_replaced_outside_zellij(target: &Path) -> bool {
    target.exists() && check_pin_identity(target) == PinIdentity::Replaced
}

#[cfg(not(unix))]
pub fn pin_replaced_outside_zellij(_target: &Path) -> bool {
    false
}

/// The writer's form of [`pin_replaced_outside_zellij`]. It says a replacement once per pin per
/// process, and records the new `stat` of a pin whose bytes did not change, so the next pass is two
/// `stat`s again rather than a hash.
#[cfg(unix)]
fn pin_replaced_behind_its_stamp(target: &Path) -> bool {
    match check_pin_identity(target) {
        PinIdentity::Verified | PinIdentity::Unverified => false,
        PinIdentity::SameBytes(hash) => {
            record_pin_identity(target, Some(hash));
            false
        },
        PinIdentity::Replaced => {
            if let Ok(mut said) = PIN_REPLACEMENTS.lock() {
                if !said.iter().any(|pin| pin == target) {
                    said.push(target.to_path_buf());
                    eprintln!(
                        "warning: {} was replaced outside zellij: it is not the file zellij wrote \
                         from the build its stamp names, so it is treated as stale.",
                        target.display()
                    );
                }
            }
            true
        },
    }
}

/// Pins this process has already said were replaced, so the line is said once.
#[cfg(unix)]
static PIN_REPLACEMENTS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Record what the pin looks like now, beside the stamp in force. The two writers call it right
/// after the stamp, so the record is bound to the stamp they just wrote.
///
/// Best effort, like the stamp: a record that could not be written leaves the pin unverified, which
/// is how every pin read before this record existed. The `stat` is taken BEFORE the hash, for the
/// reason `install_pinned_exe` gives for the source key: a pin that changes while it is hashed
/// leaves a record the next pass cannot match, and that pass hashes again and corrects it.
#[cfg(unix)]
fn record_pin_identity(target: &Path, pin_hash: Option<String>) {
    let record = pin_identity_record(target);
    let stamp = pin_source_stamp(target);
    let line = (|| {
        let stamped = std::fs::read_to_string(&stamp).ok()?;
        let stamp_identity = source_identity(&stamp)?;
        let pin_identity = source_identity(target)?;
        let pin_hash = pin_hash.or_else(|| sha256_of_file(target))?;
        Some(format!(
            "{} {} {} {}\n",
            stamped.trim(),
            pin_hash,
            pin_identity.encode(),
            stamp_identity.encode()
        ))
    })();
    let written = line.is_some_and(|line| std::fs::write(&record, line).is_ok());
    if !written {
        let _ = std::fs::remove_file(&record);
    }
}

/// The SHA-256 of a file, as lowercase hex, streamed rather than read whole - the binary is around
/// 40 MB and this runs on every `session up`.
#[cfg(unix)]
fn sha256_of_file(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{:02x}", byte))
            .collect(),
    )
}

/// The directory the pinned copy lives in, for a target that may name no directory at all.
#[cfg(unix)]
pub fn pin_directory(target: &Path) -> PathBuf {
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The name a half-finished refresh leaves behind in the pin directory.
///
/// Its own prefix, distinct from the signing flow's `.zellij.sign.`, so that sweeping one never
/// removes the other. Both live in the pin's directory because a rename has to stay inside one
/// filesystem.
#[cfg(unix)]
pub fn pin_temp_prefix() -> &'static str {
    ".zellij.pin."
}

/// How long an abandoned pin temp has to have sat there before anything removes it.
///
/// An hour, which is far longer than the copy it belongs to could possibly take, and short enough
/// that a `session doctor` run the day after a crash still finds it. The number is not load-bearing
/// - the pid check below is what makes the sweep safe - it is the second belt.
#[cfg(unix)]
pub const PIN_TEMP_MINIMUM_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// The abandoned temp copies in a pin directory: 40 MB each, and nothing else ever removes them.
///
/// A refresh writes `.zellij.pin.<pid>.tmp` and renames it. Killed with `SIGKILL` between the two -
/// an OOM kill, a reboot, a power cut - it leaves the temp file behind for good, and the next
/// refresh writes a new one under a new pid rather than reusing it.
///
/// **Two gates, and the pid one is the important one.** A temp file whose pid is still running
/// belongs to a refresh that is still going, and removing it would make that refresh rename a name
/// nothing holds. `kill(pid, 0)` answers that: `EPERM` counts as alive, because a pid this user may
/// not signal is still a pid in use. The age gate is the second belt, for a fresh temp being
/// written by a process that has not been observed yet, and for a clock or a filesystem that makes
/// the mtime unreadable.
///
/// Neither gate covers pid reuse, and the age gate is not the one that would. A pid recycled onto
/// an unrelated LIVE process makes `kill(pid, 0)` say yes however old the file is, so that temp is
/// kept for good - which is the safe direction, and is why the sweep is a reclamation and not a
/// guarantee.
///
/// **Deliberately not called from [`install_pinned_exe`].** That runs before anything takes a lock,
/// on every `session up` and every interactive launch, so two of them overlap routinely - and a
/// sweep there would be one refresh deleting another's temp file mid-copy. Sweeping belongs to
/// `session doctor`, which the user runs on purpose, one at a time.
#[cfg(unix)]
pub fn stale_pin_temps(directory: &Path, minimum_age: std::time::Duration) -> Vec<PathBuf> {
    stale_temps(directory, pin_temp_prefix(), minimum_age)
}

/// The same two gates, for any `<prefix><pid>.tmp` written beside the pin.
///
/// The pin's refresh is not the only thing that writes one: the macOS signing flow copies the pin
/// to `.zellij.sign.<pid>.tmp`, signs the copy and renames it, and it is abandoned by exactly the
/// same accidents. Both prefixes therefore ask the same question here rather than each keeping its
/// own answer - see [`crate::session_signing::sweep_stale_temps`], which used to remove every
/// `.zellij.sign.*.tmp` it found, including the one a concurrent run was signing into.
#[cfg(unix)]
pub fn stale_temps(
    directory: &Path,
    prefix: &str,
    minimum_age: std::time::Duration,
) -> Vec<PathBuf> {
    let now = std::time::SystemTime::now();
    let mut abandoned: Vec<PathBuf> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                return false;
            };
            let Some(pid) = name
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_suffix(".tmp"))
            else {
                return false;
            };
            // a name shaped like ours but not written by us is not ours to remove
            let Ok(pid) = pid.parse::<i32>() else {
                return false;
            };
            if process_is_running(pid) {
                return false;
            }
            let Ok(metadata) = entry.metadata() else {
                return false;
            };
            metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= minimum_age)
        })
        .map(|entry| entry.path())
        .collect();
    abandoned.sort();
    abandoned
}

/// Remove what [`stale_pin_temps`] found, reporting only what actually went.
#[cfg(unix)]
pub fn sweep_stale_pin_temps(directory: &Path, minimum_age: std::time::Duration) -> Vec<PathBuf> {
    sweep_stale_temps(directory, pin_temp_prefix(), minimum_age)
}

/// Remove what [`stale_temps`] found under one prefix, reporting only what actually went.
#[cfg(unix)]
pub fn sweep_stale_temps(
    directory: &Path,
    prefix: &str,
    minimum_age: std::time::Duration,
) -> Vec<PathBuf> {
    stale_temps(directory, prefix, minimum_age)
        .into_iter()
        .filter(|path| std::fs::remove_file(path).is_ok())
        .collect()
}

/// Whether a pid is in use, asked the only way that is portable across unix.
///
/// Signal 0 is the "check, do not send" signal. `EPERM` means a process is there and belongs to
/// somebody else, which for this purpose is the same answer as yes.
#[cfg(unix)]
fn process_is_running(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied
}

/// Fill the temp copy, make it executable and get it ONTO THE DISK before it takes the pinned
/// path, so the file that appears there is complete and runnable from its first instant.
///
/// The rename is atomic against other processes, which is a different guarantee from atomic
/// against the power going out. `rename(2)` orders nothing: the directory entry can reach the disk
/// while the 40 MB it points at is still in page cache, and the machine that comes back up then
/// has a pinned path holding a short file. Nothing above could tell - the stamp beside it describes
/// the SOURCE, and the source is intact - so a truncated pin would be judged current and executed
/// on every start until somebody upgraded.
#[cfg(unix)]
fn write_pin_temp(source: &mut std::fs::File, temporary: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let mut output =
        std::fs::File::create(temporary).map_err(|e| pin_write_error(temporary, &e))?;
    std::io::copy(source, &mut output)
        .map_err(|e| format!("could not write {}: {}", temporary.display(), e))?;
    output
        .set_permissions(std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("could not make {} executable: {}", temporary.display(), e))?;
    // after the mode, not before: this has to carry the permission bits down with the bytes
    sync_pin_temp(&output, temporary)
}

/// Flush one finished temp copy to the disk, and REPORT IT WHEN IT FAILS.
///
/// Not best-effort. Everything else here treats a failure as one wasted copy, because the pinned
/// path still holds a working binary. This one is different: a sync that failed is a copy that may
/// not be on the disk, and the very next statement renames it over the only good binary there is.
/// Refusing to rename costs a refresh; renaming anyway can cost the session.
#[cfg(unix)]
fn sync_pin_temp(output: &std::fs::File, temporary: &Path) -> Result<(), String> {
    output.sync_all().map_err(|error| {
        format!(
            "could not flush {} to the disk: {}",
            temporary.display(),
            error
        )
    })
}

/// Flush the pin directory, so the renamed name is on the disk too.
///
/// The other half of the same problem, and the cheaper half: syncing the file puts 40 MB of bytes
/// somewhere durable, and syncing the directory puts the NAME that reaches them there. Without it
/// a crash can lose the rename and leave the old pin in place - which is a stale pin rather than a
/// broken one, and no worse than never having refreshed.
///
/// Best-effort for exactly that reason, and because the rename has already happened by the time it
/// is called: there is nothing left to refuse to do. Not every filesystem lets a directory be
/// opened for `fsync` at all.
#[cfg(unix)]
fn sync_pin_directory(directory: &Path) {
    if let Ok(handle) = std::fs::File::open(directory) {
        let _ = handle.sync_all();
    }
}

/// Why the pinned copy could not be written, saying what to do about the cause that is ordinary:
/// the directory is not ours to write in.
///
/// There is no `ETXTBSY` case here any more. The copy is written to a temp file and renamed over
/// the target, and neither step opens a file that is being executed - which is the point of the
/// rename. A server that is up no longer blocks the refresh of the copy it started from.
#[cfg(unix)]
fn pin_write_error(path: &Path, error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        return format!(
            "could not write {}: {}. The pinned copy is zellij's own, so the directory holding it \
             has to be writable by the user the session runs as.",
            path.display(),
            error
        );
    }
    format!("could not write {}: {}", path.display(), error)
}

/// What to say about a session served by a build that is not this one, if it is.
///
/// A server keeps the binary it started with for the whole life of the session, so upgrading the
/// package changes nothing until the session is restarted. Nothing else says so, and a machine can
/// therefore sit on a superseded build for days while everyone believes the upgrade took effect.
pub fn build_mismatch_warning(name: &str) -> Option<String> {
    build_mismatch_warning_of(
        name,
        own_executable().as_ref(),
        server_executable(name).as_ref(),
    )
}

/// [`build_mismatch_warning`] over identities already read, for a caller that keeps them.
pub fn build_mismatch_warning_of(
    name: &str,
    ours: Option<&ExecutableIdentity>,
    theirs: Option<&ExecutableIdentity>,
) -> Option<String> {
    if compare_builds(ours, theirs) != BuildMatch::Different {
        return None;
    }
    let (ours, theirs) = (ours?, theirs?);
    Some(format!(
        "warning: session '{}' is running a different build of zellij than this binary.\n  \
         running: {}\n  this:    {}\n  \
         A server keeps the binary it started with, so an upgrade does not reach a running \
         session.\n  Run `zellij session restart {}` to bring it onto this build.",
        name,
        theirs.path.display(),
        ours.path.display(),
        name
    ))
}

/// The build this process started as, taken once, before anything can write over it.
///
/// **The badge needs this because the file cannot be trusted later.** An upgrade with `pin_exe` on
/// renames a new build over the pin under the live server. Linux then reports the old path with a
/// " (deleted)" suffix, but macOS reports the exec-time path, which exists again and holds the NEW
/// build. Every identity read off that path afterwards describes a build nobody is running, so a
/// server that reads its own identity late compares the new pin with itself and says `Same`.
#[derive(Debug, Clone)]
pub struct RunningBuild {
    /// The executable as it was at startup: canonical path, inode, stamp and size.
    pub identity: ExecutableIdentity,
    /// The session socket the server binds as it comes up. Its mtime marks the start.
    pub socket: Option<PathBuf>,
    /// When the snapshot was taken. The reference when there is no socket to read.
    pub taken_at: std::time::SystemTime,
    /// The executable's mtime at startup. A file still carrying it has not been rewritten.
    pub modified_at_start: Option<std::time::SystemTime>,
}

impl RunningBuild {
    /// Identify the executable at `path` now, for a server whose socket is `socket`.
    pub fn taken_now(path: PathBuf, socket: Option<PathBuf>) -> Self {
        let identity = identify_executable(path);
        let modified_at_start = if identity.replaced {
            None
        } else {
            modified_time(&identity.path)
        };
        RunningBuild {
            identity,
            socket,
            taken_at: std::time::SystemTime::now(),
            modified_at_start,
        }
    }

    /// The canonical path this process started from, without any " (deleted)" suffix.
    pub fn path(&self) -> &Path {
        &self.identity.path
    }
}

static RUNNING_BUILD: std::sync::OnceLock<Option<RunningBuild>> = std::sync::OnceLock::new();

/// Record the build this server started as. Call it once, at server startup, before any thread
/// can ask. Only the first call counts.
pub fn record_running_build(socket: PathBuf) {
    if let Ok(path) = std::env::current_exe() {
        let _ = RUNNING_BUILD.set(Some(RunningBuild::taken_now(path, Some(socket))));
    }
}

/// The build this process started as.
///
/// A process that never called [`record_running_build`] - a test, a client - gets a snapshot
/// taken on first ask. That is exact until something writes over the file, which is the best a
/// late snapshot can do.
pub fn running_build() -> Option<&'static RunningBuild> {
    RUNNING_BUILD
        .get_or_init(|| {
            std::env::current_exe()
                .ok()
                .map(|path| RunningBuild::taken_now(path, None))
        })
        .as_ref()
}

/// Whether the server serving a session is this build, as a reader acts on it.
///
/// [`build_mismatch_warning`] answers only "is it different", so its silence covers two answers:
/// the same build, and a comparison that could not be made. A report that turns that silence into
/// "this build" claims something it never checked. This keeps the three apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildVerdict {
    Same,
    Different {
        running: PathBuf,
        this: PathBuf,
    },
    /// The comparison could not be made. The string says what could not be read.
    CannotTell(String),
}

/// [`BuildVerdict`] for the session `name`, from this binary and the server serving it.
pub fn build_verdict(name: &str) -> BuildVerdict {
    build_verdict_of(own_executable().as_ref(), server_executable(name).as_ref())
}

/// [`build_verdict`] over identities already read, so each answer is provable without a server.
pub fn build_verdict_of(
    ours: Option<&ExecutableIdentity>,
    theirs: Option<&ExecutableIdentity>,
) -> BuildVerdict {
    match (compare_builds(ours, theirs), ours, theirs) {
        (BuildMatch::Same, ..) => BuildVerdict::Same,
        (BuildMatch::Different, Some(ours), Some(theirs)) => BuildVerdict::Different {
            running: theirs.path.clone(),
            this: ours.path.clone(),
        },
        (_, None, _) => {
            BuildVerdict::CannotTell("this binary's own executable could not be read".to_owned())
        },
        (_, _, None) => BuildVerdict::CannotTell(
            "the running server's executable could not be read, or more than one server \
             serves the name"
                .to_owned(),
        ),
        (_, Some(ours), _) if ours.replaced => BuildVerdict::CannotTell(
            "this binary's own file was replaced after it started, so there is nothing to \
             compare against"
                .to_owned(),
        ),
        _ => BuildVerdict::CannotTell(
            "the two are different files, and neither a build id nor a size tells them apart"
                .to_owned(),
        ),
    }
}

/// Whether this running server's own build has been superseded.
///
/// A server keeps the binary it started with for the whole life of the session, so an upgrade
/// reaches nothing until the session is restarted - and nothing else says so, which is how a
/// machine sits on a superseded build for days while everyone believes the upgrade took effect.
///
/// Asked of the path this server was STARTED FROM, against the identity recorded at startup by
/// [`record_running_build`]. See [`build_superseded_since`] for the rules.
pub fn build_is_superseded(pinned_exe: Option<&Path>) -> bool {
    running_build().map_or(false, |build| {
        build_superseded_since(build, pinned_exe, &crate::session_service::path_dirs())
    })
}

/// Whether `build` is no longer what is installed, with `path_dirs` standing in for `PATH`.
///
/// Four rules, in order. Each one that holds answers `true`:
///
/// 1. the path the server started from no longer exists. The upgrade took the whole versioned
///    directory with it;
/// 2. the file at that path was written after the server started: its mtime is newer than the
///    socket's, or than the snapshot when there is no socket, and differs from the mtime recorded
///    at startup. This is the rule that catches a pin refreshed under the server on macOS;
/// 3. the file at that path is a different build from the one recorded at startup;
/// 4. the path is the configured pin, and the first `zellij` on `PATH` past the pin
///    ([`installed_beside`]) is a different build from the one recorded at startup. An upgrade
///    reaches the pin only when something runs `session up`, so between the two the pin still
///    holds the running build and rules 1 to 3 stay silent.
///
/// Rule 4 applies to the pin alone. Comparing an unpinned server against whatever `zellij` is on
/// `PATH` would call a deliberately-mixed setup stale forever.
pub fn build_superseded_since(
    build: &RunningBuild,
    pinned_exe: Option<&Path>,
    path_dirs: &[PathBuf],
) -> bool {
    let started_from = build.path();
    if !started_from.exists() {
        return true;
    }
    if rewritten_since_start(build) {
        return true;
    }
    let there_now = identify_executable(started_from.to_path_buf());
    if compare_builds(Some(&build.identity), Some(&there_now)) == BuildMatch::Different {
        return true;
    }
    if pinned_exe.map_or(false, |pinned| same_executable_path(pinned, started_from)) {
        return installed_beside_in(started_from, path_dirs).map_or(false, |installed| {
            compare_builds(Some(&build.identity), Some(&installed)) == BuildMatch::Different
        });
    }
    false
}

/// Rule 2 of [`build_superseded_since`]: the file at the start path was written after the server
/// started.
///
/// The same reference [`written_after_the_server_started`] uses, with two additions a server can
/// afford. It knows its own start time, so a missing socket still leaves a reference. And it knows
/// the mtime the file had at startup, so a file stamped in the future by an archive is not called
/// rewritten while it still carries that stamp.
fn rewritten_since_start(build: &RunningBuild) -> bool {
    if build.identity.replaced {
        return false;
    }
    let Some(written) = modified_time(build.path()) else {
        return false;
    };
    if Some(written) == build.modified_at_start {
        return false;
    }
    let reference = build
        .socket
        .as_deref()
        .and_then(modified_time)
        .unwrap_or(build.taken_at);
    written > reference
}

/// The build of the first `zellij` on `PATH` that is not `running` itself.
///
/// It skips any entry that is the same file as `running`, and any entry inside `running`'s
/// directory. The generated unit puts the pin directory FIRST on the server's `PATH`, so without
/// the skip this finds the pin and compares the pin with itself.
pub fn installed_beside(running: &Path) -> Option<ExecutableIdentity> {
    installed_beside_in(running, &crate::session_service::path_dirs())
}

/// [`installed_beside`], with `path_dirs` standing in for `PATH`.
pub fn installed_beside_in(running: &Path, path_dirs: &[PathBuf]) -> Option<ExecutableIdentity> {
    let name = running.file_name()?;
    let running = running
        .canonicalize()
        .unwrap_or_else(|_| running.to_path_buf());
    let running_dir = running.parent();
    path_dirs
        .iter()
        .filter(|dir| {
            let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
            Some(dir.as_path()) != running_dir
        })
        .map(|dir| dir.join(name))
        .filter(|candidate| candidate.is_file())
        .find(|candidate| {
            let resolved = candidate
                .canonicalize()
                .unwrap_or_else(|_| candidate.clone());
            resolved != running && resolved.parent() != running_dir
        })
        .map(identify_executable)
}

/// Two spellings of one file, for paths that both exist.
fn same_executable_path(one: &Path, other: &Path) -> bool {
    one == other
        || match (one.canonicalize(), other.canonicalize()) {
            (Ok(one), Ok(other)) => one == other,
            _ => false,
        }
}

/// The system TCC directory: on every Mac, and gated by Full Disk Access on every macOS version.
///
/// Not the per-user `~/Library/Application Support/com.apple.TCC/TCC.db` the probes opened before.
/// macOS 27 has no such file, so every probe of it answered "unknown", granted or not.
#[cfg(target_os = "macos")]
const SYSTEM_TCC_DIR: &str = "/Library/Application Support/com.apple.TCC";

/// Whether Full Disk Access is granted to THIS binary, asked fresh.
///
/// Cheap enough to ask on a timer, which it has to be: an FDA toggle takes effect on a live
/// process, so a session that was refused at startup can be granted while it runs and a cached
/// answer would keep telling the user to fix something they have already fixed.
///
/// `None` means the question was not answered - the directory is missing, or the failure was not
/// a permission one. It is not the same as "denied" and must never be reported as one.
#[cfg(target_os = "macos")]
pub fn full_disk_access_granted() -> Option<bool> {
    // the same directory the startup probe uses last: reachable only with Full Disk Access, and
    // reading no entry out of it - the open IS the question
    let error = std::fs::read_dir(SYSTEM_TCC_DIR).err().map(|e| e.kind());
    match classify_tcc_probe(error) {
        TccProbe::Reachable => Some(true),
        TccProbe::Refused => Some(false),
        TccProbe::Absent | TccProbe::Inconclusive => None,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn full_disk_access_granted() -> Option<bool> {
    // there is no such permission to be missing
    None
}

/// Whether this binary was refused a Full Disk Access-gated open just now.
///
/// False on every platform without the permission, and false when the question was not answered:
/// [`full_disk_access_granted`] returns `None` for a missing file or a non-permission failure, and
/// neither is a denial.
pub fn full_disk_access_missing() -> bool {
    full_disk_access_granted() == Some(false)
}

/// The environment variable that turns a proven build mismatch from a warning into a refusal.
///
/// For a program that drives zellij over the CLI and must not act on a session served by another
/// build. The default stays a warning: an upgrade leaves every running server on the old build
/// until it restarts, and a refusal by default would lock the operator out in that window.
pub const STRICT_VERSION_ENV: &str = "ZELLIJ_STRICT_VERSION";

/// The exit code of a strict-mode refusal. Not 1 (error) and not 2 (changed nothing): a caller
/// told "this session is another build" must be able to tell it apart from both.
pub const STRICT_VERSION_EXIT_CODE: i32 = 3;

/// Whether a value of [`STRICT_VERSION_ENV`] turns strict mode on. Unset, empty, `0`, `false`,
/// `no` and `off` leave it off; anything else turns it on.
pub fn strict_version_value_is_on(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("") => false,
        Some(value) => !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
    }
}

/// Whether this process runs in strict version mode. `--strict-version` sets the variable for the
/// process, so both spellings land here and reach any zellij this process runs.
pub fn strict_version() -> bool {
    strict_version_value_is_on(std::env::var(STRICT_VERSION_ENV).ok().as_deref())
}

/// Which kind of command is asking. An exempt command is one a caller runs to get OUT of skew -
/// `session restart`, `session up`, `kill-session` - so strict mode never refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkewCaller {
    Gated,
    Exempt,
}

/// What a client does about the build serving the session it is about to reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkewDecision {
    /// Same build, or nothing could be proven either way.
    Proceed,
    /// A proven mismatch, said on stderr; the command goes ahead.
    Warn(String),
    /// A proven mismatch in strict mode; the command does not run.
    Refuse(String),
}

/// [`SkewDecision`] over identities already read. Only a PROVEN mismatch warns or refuses: "cannot
/// tell" proceeds in strict mode too.
pub fn skew_decision(
    name: &str,
    ours: Option<&ExecutableIdentity>,
    theirs: Option<&ExecutableIdentity>,
    strict: bool,
    caller: SkewCaller,
) -> SkewDecision {
    let Some(warning) = build_mismatch_warning_of(name, ours, theirs) else {
        return SkewDecision::Proceed;
    };
    if !strict || caller == SkewCaller::Exempt {
        return SkewDecision::Warn(warning);
    }
    let (ours, theirs) = match (ours, theirs) {
        (Some(ours), Some(theirs)) => (ours, theirs),
        _ => return SkewDecision::Warn(warning),
    };
    SkewDecision::Refuse(format!(
        "error: session '{}' is running a different build of zellij than this binary, and {} is \
         set, so this command did not run.\n  running: {}\n  this:    {}\n  \
         Run `zellij session restart {}` to bring it onto this build, or unset {} (and drop \
         --strict-version) to go ahead with a warning.",
        name,
        STRICT_VERSION_ENV,
        theirs.path.display(),
        ours.path.display(),
        name,
        STRICT_VERSION_ENV
    ))
}

/// Check the build serving `name` before a command reaches it: warn at most once for the life of
/// this process, or, in strict mode, refuse and exit with [`STRICT_VERSION_EXIT_CODE`].
///
/// A client talks to its server many times over; the mismatch is one fact about the session and is
/// worth one line, not one line per action, per reconnect or per render.
pub fn check_server_build(name: &str) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let strict = strict_version();
    if !strict && WARNED.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    match skew_decision(
        name,
        own_executable().as_ref(),
        server_executable(name).as_ref(),
        strict,
        SkewCaller::Gated,
    ) {
        SkewDecision::Proceed => {},
        SkewDecision::Warn(warning) => {
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!("{}", warning);
            }
        },
        SkewDecision::Refuse(message) => {
            eprintln!("{}", message);
            std::process::exit(STRICT_VERSION_EXIT_CODE);
        },
    }
}

/// What one probe of a TCC-protected location found.
///
/// The interesting distinction is not allowed-vs-refused, it is whether a DECISION EXISTS. macOS
/// asks the user once per client and remembers the answer forever; a refusal therefore means the
/// question has already been put and answered, and putting it again is not possible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TccProbe {
    /// Opened. Either a grant exists, or none was needed, or the user has just been asked and said
    /// yes - from here the three are indistinguishable, and none of them is a problem.
    Reachable,
    /// macOS refused. A decision is already recorded as denied, so nothing prompted and nothing
    /// will.
    Refused,
    /// Not there to probe. Says nothing about permissions.
    Absent,
    /// Some other I/O failure. NOT a permission answer - do not report it as one.
    Inconclusive,
}

/// Classify a probe from the error it did or did not produce.
///
/// Split from the probing so the mapping can be tested on any platform: the part worth getting
/// right is that only `PermissionDenied` means refused, and every other failure is inconclusive
/// rather than quietly folded in with it.
pub fn classify_tcc_probe(error: Option<std::io::ErrorKind>) -> TccProbe {
    match error {
        None => TccProbe::Reachable,
        Some(std::io::ErrorKind::PermissionDenied) => TccProbe::Refused,
        Some(std::io::ErrorKind::NotFound) => TccProbe::Absent,
        Some(_) => TccProbe::Inconclusive,
    }
}

/// Touch every TCC-protected location a session needs, so macOS decides about THIS binary now.
///
/// A session created by a launcher has no terminal emulator above it, and macOS attributes a pane's
/// file access to the responsible process - which is this binary, not the shell and not whatever the
/// user ran. Proof from a real machine: a denial recorded while running `ls` and `codex` was written
/// against the zellij executable's path, not against theirs.
///
/// That attribution is the whole problem, because TCC keys a path-based client on its ABSOLUTE PATH.
/// A package manager puts each release in its own versioned directory, so every upgrade is a client
/// macOS has never seen, holding none of the grants the last one earned. The user does not connect
/// the two: they upgrade zellij, and a week later an unrelated tool fails with "Operation not
/// permitted" in a directory that worked yesterday.
///
/// Probing at server start puts the decision back where it belongs - next to the upgrade that caused
/// it, while the user is still looking. Two kinds of location, which behave differently and are both
/// worth touching:
///
/// - **Files & Folders** (Downloads, Desktop, Documents). Promptable. With no decision on record the
///   probe raises the ordinary consent dialog, and one click restores what the previous version had.
/// - **Full Disk Access**. NOT promptable - Apple offers no API to request it, and the attempt was
///   NOT observed to list the client in that settings pane either: four controlled tests on a clean
///   slate produced no row, from the server process and from a pane descendant alike. So the FDA
///   half of this probe has no demonstrated effect, and the path still has to be added by hand. It
///   is kept because the attempt is free and the log line tells the user which path to add.
///
/// Deliberately silent about success and best-effort throughout: this reports a fault, it does not
/// gate a session on one. A refusal is logged rather than raised because the process that will
/// actually hit the wall is a pane's, minutes or days later, and nothing here can intercept it.
///
/// Blocking. Call [`probe_protected_locations`] instead unless the wait is wanted.
#[cfg(target_os = "macos")]
pub fn probe_protected_locations_now() {
    // The warning has to name the resolved path, not the one this process was started through -
    // see `own_executable_path`. Naming the symlink sends the reader to a settings entry that will
    // never appear.
    fn responsible_executable_path() -> String {
        own_executable_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| String::from("<unknown>"))
    }

    let Some(dirs) = directories::BaseDirs::new() else {
        return;
    };
    let home = dirs.home_dir();

    // The FDA-gated path goes last: it always refuses without a grant, and going first would put a
    // refusal at the top of the log every single start, ahead of the ones that mean something.
    let locations = [
        home.join("Downloads"),
        home.join("Desktop"),
        home.join("Documents"),
        std::path::PathBuf::from(SYSTEM_TCC_DIR),
    ];

    for path in locations {
        // read_dir opens the directory, which is where TCC intercepts; File::open does the same for
        // a path that is not one. Neither reads an entry - the open IS the probe.
        let error = if path.is_dir() {
            std::fs::read_dir(&path).err()
        } else {
            std::fs::File::open(&path).err()
        }
        .map(|e| e.kind());

        if classify_tcc_probe(error) == TccProbe::Refused {
            log::warn!(
                "macOS refuses this server access to {}. Every pane will see \"Operation not \
                 permitted\" there, whatever it runs. The grant is keyed to this exact executable \
                 path, so an upgrade loses it: {}. Files & Folders records a refusal permanently \
                 and stops asking - REMOVE the zellij entry under System Settings > Privacy & \
                 Security > Files and Folders to be asked again. Full Disk Access is never asked \
                 for, only toggled, and has to be added by hand at that path.",
                path.display(),
                responsible_executable_path()
            );
        }
    }
}

/// Start the probe on its own thread and return at once.
///
/// The probe MUST NOT run on the caller's thread. A promptable location with no decision on record
/// blocks inside the open until someone answers the consent dialog - measured at about 100 seconds
/// on one machine, and once until the machine was rebooted. The caller is the server's main thread,
/// so a waiting dialog means the session never appears at all, and every retry is refused as a
/// second server. The failure names nothing near its cause.
///
/// This gives up an ordering guarantee: panes now spawn while a decision may still be pending. It
/// costs nothing, because TCC coalesces. Measured on a machine with no decision on record: two
/// processes touching the same protected directory, one pending dialog, and BOTH waited - neither
/// was refused. So a pane that touches a protected directory in those first seconds waits alongside
/// the probe and proceeds once the user answers.
#[cfg(target_os = "macos")]
pub fn probe_protected_locations() {
    let _ = std::thread::Builder::new()
        .name("tcc_probe".to_string())
        .spawn(probe_protected_locations_now);
}

/// Everywhere else has no TCC, so there is nothing to decide.
#[cfg(not(target_os = "macos"))]
pub fn probe_protected_locations() {}

/// Everywhere else has no TCC, so there is nothing to decide.
#[cfg(not(target_os = "macos"))]
pub fn probe_protected_locations_now() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `KERN_PROCARGS2` buffer as the kernel lays it out: `argc`, the exec path, then argv.
    #[cfg(unix)]
    fn procargs(argc: i32, rest: &[u8]) -> Vec<u8> {
        let mut buffer = argc.to_ne_bytes().to_vec();
        buffer.extend_from_slice(rest);
        buffer
    }

    /// The exec path is the string between `argc` and its NUL, and argv after it is not read.
    #[cfg(unix)]
    #[test]
    fn procargs_yields_the_exec_path() {
        let buffer = procargs(2, b"/opt/zellij/bin/zellij\0\0\0zellij\0--server\0");
        assert_eq!(
            exec_path_from_procargs(&buffer),
            Some(PathBuf::from("/opt/zellij/bin/zellij"))
        );
    }

    /// A buffer that does not hold a whole answer is no answer: too short for `argc`, no process
    /// arguments, an empty path, or a path the buffer ends inside.
    #[cfg(unix)]
    #[test]
    fn procargs_that_are_malformed_yield_nothing() {
        assert_eq!(exec_path_from_procargs(&[1, 0]), None);
        assert_eq!(exec_path_from_procargs(&procargs(0, b"/bin/sleep\0")), None);
        assert_eq!(exec_path_from_procargs(&procargs(1, b"\0sleep\0")), None);
        assert_eq!(exec_path_from_procargs(&procargs(1, b"/bin/sle")), None);
    }

    /// The bug this guards: `proc_pidpath` answers nothing for a process whose executable was
    /// deleted, so a server whose binary was removed read as "cannot tell" instead of replaced.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_deleted_executable_is_still_named_by_its_exec_path() {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("zellij-deleted-exe-test");
        std::fs::copy("/bin/sleep", &copy).unwrap();
        let mut child = std::process::Command::new(&copy).arg("30").spawn().unwrap();
        std::fs::remove_file(&copy).unwrap();
        let named = executable_of_pid(child.id());
        let _ = child.kill();
        let _ = child.wait();
        let named = named.expect("no path for a process whose executable was deleted");
        assert!(
            named.ends_with("zellij-deleted-exe-test"),
            "named {} instead of the deleted copy",
            named.display()
        );
    }

    /// A pin with nothing to protect is copied over, exactly as it always was. Ad-hoc and unsigned
    /// pins land here: a rebuild voids what they carry anyway, so refusing to refresh one would
    /// strand the machine on an old build to protect nothing.
    #[cfg(unix)]
    #[test]
    fn a_pin_that_is_not_anchored_is_copied_over() {
        let decision = decide_pin_refresh(
            || false,
            || panic!("the signing transaction was run for a pin with no signature to lose"),
        );
        assert_eq!(decision, PinRefresh::Copy);
    }

    /// An anchored pin is only ever replaced by the transaction that installs a release build, so a
    /// run that lands one hands the whole refresh over - copy, verify and rename are one step, and
    /// nothing after this writes the pin again.
    #[cfg(unix)]
    #[test]
    fn an_anchored_pin_is_refreshed_through_the_signing_transaction() {
        let decision = decide_pin_refresh(|| true, || Ok(()));
        assert_eq!(decision, PinRefresh::AsReleased);
    }

    /// The case the guard exists for. A build that is not the release is refused, and the answer
    /// is to leave the signed pin exactly where it is and say so - NOT to fall through to the
    /// plain copy, which is what voided an Apple Development signature on a real machine.
    #[cfg(unix)]
    #[test]
    fn an_anchored_pin_that_cannot_be_signed_is_left_alone() {
        let decision = decide_pin_refresh(
            || true,
            || Err("the new build is not a release build".to_owned()),
        );
        assert_eq!(
            decision,
            PinRefresh::Kept("the new build is not a release build".to_owned())
        );
    }

    /// A refusal is reported once per pin per process. `session up` asserts the pin and then
    /// launches a client that resolves the server binary through the pin again, so the same
    /// refusal is reached twice in one command.
    #[cfg(unix)]
    #[test]
    fn a_refusal_is_said_once_per_pin() {
        let pin = PathBuf::from("/nowhere/a-pin-this-test-owns");
        assert!(!pin_refusal_already_said(&pin));
        PIN_REFUSALS.lock().unwrap().push(pin.clone());
        assert!(pin_refusal_already_said(&pin));
        assert!(!pin_refusal_already_said(Path::new("/nowhere/another-pin")));
    }

    /// The scan's argv has to be one BOTH `ps` implementations accept, and there is no way to know
    /// that except by running it. `-ww` is the flag that stops BSD `ps` cutting each line to the
    /// terminal width; a cut line loses the socket path, which is the last field, and a healthy
    /// session then looks like no session at all.
    #[test]
    #[cfg(unix)]
    fn the_process_scan_asks_ps_for_untruncated_lines() {
        assert_eq!(PS_ARGS[0], "-ww");
        let output = std::process::Command::new(crate::session_lifecycle::PS)
            .args(PS_ARGS)
            .output()
            .expect("ps is on every unix this builds for");
        assert!(
            output.status.success(),
            "this platform's ps rejected {:?}: {}",
            PS_ARGS,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.stdout.is_empty(), "ps listed no processes at all");
    }

    #[test]
    fn parses_a_server_line() {
        let servers =
            parse_server_processes("  1234 /usr/bin/zellij --server /run/user/1000/zellij/c1/work");
        assert_eq!(
            servers,
            vec![ServerProcess {
                pid: 1234,
                socket: PathBuf::from("/run/user/1000/zellij/c1/work"),
            }]
        );
    }

    #[test]
    fn a_renamed_binary_is_still_a_server() {
        let servers = parse_server_processes("7 /opt/builds/zellij-nightly --server /tmp/z/work");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].session_name(), Some("work"));
    }

    #[test]
    fn an_unrelated_server_flag_is_not_a_zellij_server() {
        // rsync-over-ssh carries `--server` too, just not in the second-to-last position
        let servers = parse_server_processes(
            "42 /usr/bin/ssh host rsync --server -logDtpre.iLsfxCIvu . /srv/work\n\
             43 /usr/bin/rsync --server --sender -e.LsfxCIvu . /srv/work",
        );
        assert!(servers.is_empty());
    }

    #[test]
    fn a_prefix_named_session_is_not_this_session() {
        let servers = parse_server_processes(
            "1 /usr/bin/zellij --server /run/zellij/c1/work\n\
             2 /usr/bin/zellij --server /run/zellij/c1/work-notes",
        );
        let for_work: Vec<&ServerProcess> = servers
            .iter()
            .filter(|s| s.session_name() == Some("work"))
            .collect();
        assert_eq!(for_work.len(), 1);
        assert_eq!(for_work[0].pid, 1);
    }

    fn server(pid: u32, socket: &str) -> ServerProcess {
        ServerProcess {
            pid,
            socket: PathBuf::from(socket),
        }
    }

    #[test]
    fn one_server_on_the_resolved_socket_is_up() {
        let expected = PathBuf::from("/run/zellij/c1/work");
        assert!(assert_up_from(
            &[server(1, "/run/zellij/c1/work")],
            &expected,
            true,
            true,
            true
        )
        .is_ok());
    }

    #[test]
    fn no_server_is_not_up() {
        let expected = PathBuf::from("/run/zellij/c1/work");
        assert!(assert_up_from(&[], &expected, false, false, true).is_err());
    }

    #[test]
    fn two_servers_for_one_name_is_the_duplicate_fault() {
        let expected = PathBuf::from("/run/zellij/c1/work");
        let err = assert_up_from(
            &[
                server(1, "/run/zellij/c1/work"),
                server(2, "/tmp/zellij-1000/c1/work"),
            ],
            &expected,
            true,
            true,
            true,
        )
        .unwrap_err();
        assert!(err.contains("expected exactly 1"), "{}", err);
    }

    #[test]
    fn a_lone_server_in_another_socket_dir_is_named_as_invisible() {
        let expected = PathBuf::from("/run/zellij/c1/work");
        let err = assert_up_from(
            &[server(2, "/tmp/zellij-1000/c1/work")],
            &expected,
            false,
            false,
            true,
        )
        .unwrap_err();
        assert!(err.contains("invisible"), "{}", err);
    }

    #[test]
    fn an_ssh_auth_sock_nothing_is_listening_on_is_dangling() {
        assert!(ssh_auth_sock_is_dangling(Some(
            "/tmp/ssh-NOTHING/agent.99999"
        )));
    }

    #[test]
    fn an_ssh_auth_sock_that_is_there_is_left_alone() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("agent.1");
        std::fs::write(&socket, b"").unwrap();
        assert!(!ssh_auth_sock_is_dangling(socket.to_str()));
    }

    #[test]
    fn an_unset_or_empty_ssh_auth_sock_is_not_dangling() {
        // nothing to drop, and reporting one would send the reader after a variable that is
        // already absent
        assert!(!ssh_auth_sock_is_dangling(None));
        assert!(!ssh_auth_sock_is_dangling(Some("")));
    }

    #[test]
    fn a_copy_command_with_no_display_variable_is_reported() {
        assert!(copy_command_has_no_display(
            Some("wl-copy"),
            ["HOME", "PATH", "TERM"]
        ));
    }

    #[test]
    fn either_display_variable_answers_it() {
        assert!(!copy_command_has_no_display(Some("xclip -i"), ["DISPLAY"]));
        assert!(!copy_command_has_no_display(
            Some("wl-copy"),
            ["WAYLAND_DISPLAY"]
        ));
    }

    #[test]
    fn no_copy_command_is_nothing_to_report() {
        assert!(!copy_command_has_no_display(None, ["HOME"]));
        assert!(!copy_command_has_no_display(Some("  "), ["HOME"]));
    }

    #[test]
    fn a_server_without_its_socket_is_not_up() {
        let expected = PathBuf::from("/run/zellij/c1/work");
        let err = assert_up_from(
            &[server(1, "/run/zellij/c1/work")],
            &expected,
            false,
            true,
            true,
        )
        .unwrap_err();
        assert!(err.contains("does not exist"), "{}", err);
    }

    #[test]
    fn without_a_process_table_the_socket_carries_the_assertion() {
        let expected = PathBuf::from("/run/zellij/c1/work");
        assert!(assert_up_from(&[], &expected, true, true, false).is_ok());
        assert!(assert_up_from(&[], &expected, false, true, false).is_err());
    }

    #[test]
    fn a_creator_with_no_term_hands_out_a_usable_one() {
        // the launcher case: a launch agent or a systemd unit has no TERM at all
        assert_eq!(term_for_new_session(None), Some(DEFAULT_TERM));
        assert_eq!(term_for_new_session(Some("")), Some(DEFAULT_TERM));
        // `dumb` is what an environment with no terminal type produces, not a choice anyone made
        assert_eq!(term_for_new_session(Some("dumb")), Some(DEFAULT_TERM));
    }

    #[test]
    fn a_creator_with_no_colorterm_hands_out_truecolor() {
        assert_eq!(
            colorterm_for_new_session(None),
            Some(DEFAULT_COLORTERM),
            "zellij's renderer really does present a truecolor surface to the pane"
        );
        assert_eq!(colorterm_for_new_session(Some("")), Some(DEFAULT_COLORTERM));
    }

    #[test]
    fn a_colorterm_that_is_already_set_is_never_overridden() {
        assert_eq!(colorterm_for_new_session(Some("truecolor")), None);
        assert_eq!(colorterm_for_new_session(Some("24bit")), None);
    }

    #[test]
    fn a_real_terminal_keeps_the_term_it_came_with() {
        assert_eq!(term_for_new_session(Some("xterm-256color")), None);
        assert_eq!(term_for_new_session(Some("screen-256color")), None);
        assert_eq!(term_for_new_session(Some("dumb-but-not-dumb")), None);
    }

    fn patterns(patterns: &[&str]) -> Vec<String> {
        patterns.iter().map(|p| p.to_string()).collect()
    }

    const ENVIRONMENT: &[&str] = &[
        "MY_VAR",
        "MY_VAR_TOO",
        "MY_PREFIX_ONE",
        "MY_PREFIX_TWO",
        "PATH",
    ];

    #[test]
    fn an_exact_pattern_drops_only_that_variable() {
        assert_eq!(
            env_vars_to_drop(&patterns(&["MY_VAR"]), ENVIRONMENT.iter().copied()),
            vec!["MY_VAR".to_owned()]
        );
    }

    #[test]
    fn a_trailing_star_drops_the_whole_prefix() {
        assert_eq!(
            env_vars_to_drop(&patterns(&["MY_PREFIX_*"]), ENVIRONMENT.iter().copied()),
            vec!["MY_PREFIX_ONE".to_owned(), "MY_PREFIX_TWO".to_owned()]
        );
    }

    #[test]
    fn a_star_that_is_not_at_the_end_is_a_literal_character() {
        // the pattern names a variable called exactly `MY_*_VAR`, which is not in the environment
        assert!(env_vars_to_drop(&patterns(&["MY_*_VAR"]), ENVIRONMENT.iter().copied()).is_empty());
    }

    #[test]
    fn a_pattern_that_matches_nothing_drops_nothing() {
        assert!(env_vars_to_drop(
            &patterns(&["NOT_HERE", "NOT_HERE_*"]),
            ENVIRONMENT.iter().copied()
        )
        .is_empty());
    }

    #[test]
    fn no_patterns_drop_nothing() {
        assert!(env_vars_to_drop(&[], ENVIRONMENT.iter().copied()).is_empty());
    }

    #[test]
    fn a_variable_named_by_two_patterns_is_dropped_once() {
        assert_eq!(
            env_vars_to_drop(&patterns(&["MY_VAR", "MY_*"]), ENVIRONMENT.iter().copied()),
            vec![
                "MY_VAR".to_owned(),
                "MY_VAR_TOO".to_owned(),
                "MY_PREFIX_ONE".to_owned(),
                "MY_PREFIX_TWO".to_owned()
            ]
        );
    }

    fn deleted(killed: bool, found: bool) -> DeletedSession {
        DeletedSession { killed, found }
    }

    #[test]
    fn a_session_that_was_there_and_is_gone_was_removed() {
        assert_eq!(
            DownOutcome::judge(deleted(true, true), Ok(())),
            DownOutcome::Removed
        );
    }

    #[test]
    fn a_session_that_was_already_absent_is_not_a_failure() {
        // what a restart depends on: it tears down and rebuilds, and a session that was already
        // down must not stop it from getting to the rebuild
        let outcome = DownOutcome::judge(deleted(true, false), Ok(()));
        assert_eq!(outcome, DownOutcome::NothingToRemove);
        assert!(!outcome.is_failure());
    }

    #[test]
    fn a_name_still_being_served_is_a_failure() {
        let outcome = DownOutcome::judge(
            deleted(true, true),
            Err("1 server process(es) still serving session 'my-session'".to_owned()),
        );
        assert!(outcome.is_failure());
        // the post-condition speaks for itself, whatever the removal believed it did
        assert_eq!(
            outcome,
            DownOutcome::Failed(
                "1 server process(es) still serving session 'my-session'".to_owned()
            )
        );
    }

    #[test]
    fn a_server_that_outlived_the_wait_is_a_failure() {
        assert!(DownOutcome::judge(deleted(false, true), Ok(())).is_failure());
    }

    /// A terminal in the graphical session used to create the session itself, and the domain it
    /// got was right. What was wrong was the RESPONSIBLE executable: the server it spawns is
    /// attributed to the binary that spawned it, which under Homebrew is a versioned Cellar path
    /// that moves at every upgrade, so the grant made against the pinned copy is never consulted
    /// and the user is prompted again after each one. The agent runs the pin, so it gets the work.
    #[test]
    fn a_graphical_shell_hands_the_work_to_the_job_so_the_pin_stays_responsible() {
        assert_eq!(
            gui_domain_action(
                Some(GUI_MANAGER_NAME),
                true,
                Some("a.label"),
                false,
                false,
                true
            ),
            GuiDomainAction::Kickstart("a.label".to_owned())
        );
    }

    /// With no job there is nothing to hand it to, and being graphical already means creating it
    /// here costs only the pinned path. It is NOT `ProceedWithoutGui`: nothing is missing.
    #[test]
    fn a_graphical_shell_with_no_job_still_creates_the_session_itself() {
        assert_eq!(
            gui_domain_action(Some(GUI_MANAGER_NAME), true, None, false, false, true),
            GuiDomainAction::Proceed
        );
    }

    /// The recursion guard, and the one assertion standing between this patch and a fork bomb of
    /// kickstarts. The job's own `session up` sees precisely the graphical case above.
    #[test]
    fn the_job_itself_never_asks_launchd_to_start_the_job() {
        assert_eq!(
            gui_domain_action(
                Some(GUI_MANAGER_NAME),
                true,
                Some("a.label"),
                false,
                true,
                true
            ),
            GuiDomainAction::Proceed
        );
        // and not from a non-graphical domain either, which is where a `KeepAlive` restart of the
        // job lands if the plist ever grows one
        assert_eq!(
            gui_domain_action(Some("Background"), true, Some("a.label"), false, true, true),
            GuiDomainAction::Proceed
        );
    }

    /// The escape hatch, and the shape of what it may and may not turn off. A machine whose agent
    /// will not start needs a way back to creating the session in place without waiting for a
    /// release; it does not get a way to create one in a domain it can never leave.
    #[test]
    fn restart_via_launchd_false_only_gives_the_graphical_shell_its_old_answer_back() {
        assert_eq!(
            gui_domain_action(
                Some(GUI_MANAGER_NAME),
                true,
                Some("a.label"),
                false,
                false,
                false
            ),
            GuiDomainAction::Proceed
        );
        // the non-graphical guard is older than the key and is not the config's to disable: a
        // session created from here would be crippled for its whole life
        assert_eq!(
            gui_domain_action(
                Some("Background"),
                true,
                Some("a.label"),
                false,
                false,
                false
            ),
            GuiDomainAction::Kickstart("a.label".to_owned())
        );
        assert_eq!(
            gui_domain_action(
                Some("Background"),
                false,
                Some("a.label"),
                false,
                false,
                false
            ),
            GuiDomainAction::NoGuiSession
        );
    }

    /// The primary signal, and the reason no plist has to be rewritten for the guard to work:
    /// launchd sets this itself. Confirmed on a real Mac against an agent two releases old.
    #[test]
    fn launchd_names_the_job_in_the_environment_it_gives_it() {
        let label = "dev.zellij.session.mysession";
        assert!(env_says_launchd_job(Some(label), label));

        // what a process that is NOT a job carries. `0` is the trap: a presence check would read
        // it as "I am the job" and nothing would ever kickstart again
        assert!(!env_says_launchd_job(Some("0"), label));
        assert!(!env_says_launchd_job(None, label));
        // another zellij agent's job is not this one, and a prefix is not a match
        assert!(!env_says_launchd_job(
            Some("dev.zellij.session.other"),
            label
        ));
        assert!(!env_says_launchd_job(Some("dev.zellij.session"), label));
    }

    /// The fallback, for an agent that reaches zellij through a wrapper script - where the variable
    /// above belongs to the wrapper and may not reach us.
    ///
    /// The block is the real one, from `launchctl print gui/501/dev.zellij.session.mysession` on a
    /// Mac, with the paths made generic. The `pid` line is the documented shape a running job adds
    /// to it; that machine's job was idle when it was captured.
    #[test]
    fn the_job_pid_is_read_off_launchctl_print_and_is_not_the_parent_pid() {
        let printed = "\
dev.zellij.session.mysession = {
	active count = 1
	path = /Users/user/Library/LaunchAgents/dev.zellij.session.mysession.plist
	state = running
	program = /Users/user/Library/Application Support/zellij/bin/zellij
	arguments = {
		/Users/user/Library/Application Support/zellij/bin/zellij
		session
		up
		mysession
	}
	runs = 3936
	last exit code = 0
	ppid = 1
	pid = 47213
	environment = {
		XPC_SERVICE_NAME => dev.zellij.session.mysession
	}
}
";
        assert_eq!(job_pid(printed), Some(47213));
        // an idle job reports `state = not running` and no pid at all, which is the state that
        // machine was actually in - inventing one there would make every caller the job
        assert_eq!(
            job_pid("dev.zellij.session.x = {\n\tstate = not running\n\truns = 3936\n}\n"),
            None
        );
        assert_eq!(job_pid(""), None);
    }

    #[test]
    fn a_session_that_already_exists_settles_the_question() {
        // its domain was decided when it was created and `up` is not going to replace it
        assert_eq!(
            gui_domain_action(Some("Background"), true, Some("a.label"), true, false, true),
            GuiDomainAction::Proceed
        );
    }

    #[test]
    fn a_non_graphical_shell_defers_to_the_installed_job() {
        assert_eq!(
            gui_domain_action(
                Some("Background"),
                true,
                Some("a.label"),
                false,
                false,
                true
            ),
            GuiDomainAction::Kickstart("a.label".to_owned())
        );
    }

    #[test]
    fn without_a_job_the_session_is_created_anyway_and_said_so() {
        // no job to defer to, and no session at all is worse than a session without GUI access
        assert_eq!(
            gui_domain_action(Some("Background"), true, None, false, false, true),
            GuiDomainAction::ProceedWithoutGui
        );
    }

    #[test]
    fn with_nobody_logged_in_graphically_there_is_nothing_to_create_it_in() {
        assert_eq!(
            gui_domain_action(
                Some("Background"),
                false,
                Some("a.label"),
                false,
                false,
                true
            ),
            GuiDomainAction::NoGuiSession
        );
        // and an unknown domain is not treated as the graphical one
        assert_eq!(
            gui_domain_action(None, false, None, false, false, true),
            GuiDomainAction::NoGuiSession
        );
    }

    fn executable(path: &str, file_id: Option<(u64, u64)>) -> ExecutableIdentity {
        ExecutableIdentity {
            path: PathBuf::from(path),
            file_id,
            build_id: None,
            size: None,
            replaced: false,
        }
    }

    fn stamped(path: &str, file_id: (u64, u64), build_id: &[u8]) -> ExecutableIdentity {
        ExecutableIdentity {
            build_id: Some(build_id.to_vec()),
            size: Some(41_000_000),
            ..executable(path, Some(file_id))
        }
    }

    /// Strict mode on and off, against a proven mismatch, the same build, and a comparison that
    /// cannot be made, for a gated command and an exempt one.
    #[test]
    fn strict_version_refuses_only_a_proven_mismatch_and_only_for_a_gated_command() {
        let ours = stamped("/new/zellij", (66, 2), b"new");
        let other = stamped("/old/zellij", (66, 1), b"old");
        let copy = stamped("/pin/zellij", (66, 3), b"new");
        // no size and no stamp: two files, nothing to tell them apart by
        let unknown = executable("/mystery/zellij", Some((66, 4)));
        let decide = |theirs: Option<&ExecutableIdentity>, strict, caller| {
            skew_decision("s", Some(&ours), theirs, strict, caller)
        };
        for caller in [SkewCaller::Gated, SkewCaller::Exempt] {
            for strict in [false, true] {
                assert_eq!(
                    decide(Some(&copy), strict, caller),
                    SkewDecision::Proceed,
                    "same build, strict={strict}, {caller:?}"
                );
                assert_eq!(
                    decide(Some(&unknown), strict, caller),
                    SkewDecision::Proceed,
                    "cannot tell, strict={strict}, {caller:?}"
                );
                assert_eq!(
                    decide(None, strict, caller),
                    SkewDecision::Proceed,
                    "no server executable, strict={strict}, {caller:?}"
                );
            }
        }
        let warned = |decision: SkewDecision| match decision {
            SkewDecision::Warn(text) => text,
            other => panic!("expected a warning, got {:?}", other),
        };
        assert!(warned(decide(Some(&other), false, SkewCaller::Gated)).starts_with("warning: "));
        assert!(warned(decide(Some(&other), false, SkewCaller::Exempt)).starts_with("warning: "));
        assert!(warned(decide(Some(&other), true, SkewCaller::Exempt)).starts_with("warning: "));
        match decide(Some(&other), true, SkewCaller::Gated) {
            SkewDecision::Refuse(text) => {
                assert!(text.starts_with("error: session 's'"), "{}", text);
                assert!(text.contains("running: /old/zellij"), "{}", text);
                assert!(text.contains("this:    /new/zellij"), "{}", text);
                assert!(text.contains(STRICT_VERSION_ENV), "{}", text);
                assert!(text.contains("zellij session restart s"), "{}", text);
            },
            other => panic!("expected a refusal, got {:?}", other),
        }
    }

    #[test]
    fn strict_version_reads_its_variable_as_a_switch() {
        for on in ["1", "true", "yes", "on", "TRUE", " 1 "] {
            assert!(strict_version_value_is_on(Some(on)), "{:?}", on);
        }
        for off in ["", "0", "false", "no", "off", "OFF", " "] {
            assert!(!strict_version_value_is_on(Some(off)), "{:?}", off);
        }
        assert!(!strict_version_value_is_on(None));
    }

    #[test]
    fn the_strict_exit_code_is_none_the_cli_already_uses() {
        // 0 acted, 1 error, 2 changed nothing
        assert!(![0, 1, 2].contains(&STRICT_VERSION_EXIT_CODE));
    }

    #[test]
    fn one_file_under_two_names_is_one_build() {
        // the stable name and the versioned path a package manager points it at
        let ours = executable("/opt/zellij/bin/zellij", Some((66, 1234)));
        let theirs = executable("/opt/zellij/1.2.3/bin/zellij", Some((66, 1234)));
        assert_eq!(compare_builds(Some(&ours), Some(&theirs)), BuildMatch::Same);
    }

    #[test]
    fn a_different_file_at_the_same_path_is_a_different_build() {
        // the ordinary upgrade: one path, a new file behind it, a server still on the old one
        let ours = stamped("/opt/zellij/bin/zellij", (66, 4321), b"newer");
        let theirs = stamped("/opt/zellij/bin/zellij", (66, 1234), b"older");
        assert_eq!(
            compare_builds(Some(&ours), Some(&theirs)),
            BuildMatch::Different
        );
    }

    #[test]
    fn a_copy_of_one_binary_is_one_build() {
        // what a pinned copy at a stable path looks like: same program, two files, two inodes.
        // The whole point of the stamped id - by inode alone this is the false alarm.
        let ours = stamped("/opt/zellij/bin/zellij", (66, 4321), b"one build");
        let theirs = stamped("/var/zellij/bin/zellij", (66, 9876), b"one build");
        assert_eq!(compare_builds(Some(&ours), Some(&theirs)), BuildMatch::Same);
    }

    #[test]
    fn without_a_stamp_a_size_that_differs_is_still_proof() {
        // no linker id on either side, so the only evidence left is the one that cannot lie
        let ours = ExecutableIdentity {
            size: Some(41_000_000),
            ..executable("/opt/zellij/bin/zellij", Some((66, 4321)))
        };
        let theirs = ExecutableIdentity {
            size: Some(40_000_000),
            ..executable("/opt/zellij/bin/zellij", Some((66, 1234)))
        };
        assert_eq!(
            compare_builds(Some(&ours), Some(&theirs)),
            BuildMatch::Different
        );
    }

    #[test]
    fn two_unstamped_files_of_one_size_say_nothing() {
        // a copy on a toolchain that emitted no build id. Silence is the answer that cannot send
        // someone to restart a session that did not need it
        let ours = ExecutableIdentity {
            size: Some(41_000_000),
            ..executable("/opt/zellij/bin/zellij", Some((66, 4321)))
        };
        let theirs = ExecutableIdentity {
            size: Some(41_000_000),
            ..executable("/var/zellij/bin/zellij", Some((66, 9876)))
        };
        assert_eq!(
            compare_builds(Some(&ours), Some(&theirs)),
            BuildMatch::Unknown
        );
    }

    #[test]
    fn a_server_whose_file_is_gone_is_on_another_build() {
        let ours = executable("/opt/zellij/bin/zellij", Some((66, 4321)));
        let theirs = ExecutableIdentity {
            replaced: true,
            ..executable("/opt/zellij/bin/zellij", None)
        };
        assert_eq!(
            compare_builds(Some(&ours), Some(&theirs)),
            BuildMatch::Different
        );
    }

    #[test]
    fn an_executable_that_could_not_be_read_says_nothing() {
        let ours = executable("/opt/zellij/bin/zellij", Some((66, 4321)));
        assert_eq!(compare_builds(Some(&ours), None), BuildMatch::Unknown);
        assert_eq!(compare_builds(None, Some(&ours)), BuildMatch::Unknown);
        assert_eq!(compare_builds(None, None), BuildMatch::Unknown);
    }

    #[test]
    fn without_inodes_only_agreement_is_trusted() {
        // two spellings with nothing to tell them apart by may still be one build
        let ours = executable("/opt/zellij/bin/zellij", None);
        let theirs = executable("/opt/zellij/1.2.3/bin/zellij", None);
        assert_eq!(
            compare_builds(Some(&ours), Some(&theirs)),
            BuildMatch::Unknown
        );
        assert_eq!(
            compare_builds(
                Some(&ours),
                Some(&executable("/opt/zellij/bin/zellij", None))
            ),
            BuildMatch::Same
        );
    }

    #[test]
    fn only_permission_denied_is_a_refusal() {
        use std::io::ErrorKind;
        assert_eq!(
            classify_tcc_probe(Some(ErrorKind::PermissionDenied)),
            TccProbe::Refused
        );
        assert_eq!(classify_tcc_probe(None), TccProbe::Reachable);
        assert_eq!(
            classify_tcc_probe(Some(ErrorKind::NotFound)),
            TccProbe::Absent
        );
    }

    #[test]
    fn other_failures_do_not_masquerade_as_a_refusal() {
        // A busy disk or a broken symlink says nothing about consent. Reporting either as a
        // refusal would send the user to a settings pane that cannot help them.
        for kind in [
            std::io::ErrorKind::Interrupted,
            std::io::ErrorKind::InvalidInput,
            std::io::ErrorKind::Other,
        ] {
            assert_eq!(classify_tcc_probe(Some(kind)), TccProbe::Inconclusive);
        }
    }

    #[test]
    fn probing_is_safe_to_call_anywhere() {
        // Off macOS this is empty, and on macOS it must survive a missing home, an absent
        // directory and a refusal without propagating any of them. A session is never gated on it.
        probe_protected_locations_now();
        probe_protected_locations();
    }

    /// The smallest ELF file that carries a build id: a header, one `PT_NOTE` program header, and
    /// the note itself. Written by hand so the parser is tested against the format rather than
    /// against whatever the local toolchain happens to emit - which, as it turns out, may emit no
    /// build id at all.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn elf_with_build_id(build_id: &[u8], padding: usize) -> Vec<u8> {
        let mut note = Vec::new();
        note.extend((4u32).to_le_bytes()); // n_namesz, for "GNU\0"
        note.extend((build_id.len() as u32).to_le_bytes());
        note.extend((3u32).to_le_bytes()); // NT_GNU_BUILD_ID
        note.extend(b"GNU\0");
        note.extend(build_id);
        while note.len() % 4 != 0 {
            note.push(0);
        }

        let mut file = vec![0u8; 120];
        file[..4].copy_from_slice(b"\x7fELF");
        file[4] = 2; // 64-bit
        file[5] = 1; // little-endian
        file[6] = 1; // version
        file[0x10..0x12].copy_from_slice(&2u16.to_le_bytes()); // e_type: ET_EXEC
        file[0x12..0x14].copy_from_slice(&0x3eu16.to_le_bytes()); // e_machine
        file[0x14..0x18].copy_from_slice(&1u32.to_le_bytes()); // e_version
        file[0x20..0x28].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        file[0x34..0x36].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
        file[0x36..0x38].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        file[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes()); // e_phnum

        file[64..68].copy_from_slice(&4u32.to_le_bytes()); // p_type: PT_NOTE
        file[72..80].copy_from_slice(&120u64.to_le_bytes()); // p_offset
        file[96..104].copy_from_slice(&(note.len() as u64).to_le_bytes()); // p_filesz

        file.extend(note);
        file.extend(std::iter::repeat(0).take(padding));
        file
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    struct ScratchDir(PathBuf);

    #[cfg(all(unix, not(target_os = "macos")))]
    impl ScratchDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "zellij-build-identity-{}-{}",
                std::process::id(),
                name
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("a writable temp dir");
            ScratchDir(path)
        }

        fn write(&self, name: &str, contents: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, contents).expect("a writable temp dir");
            path
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_copied_binary_reads_as_the_same_build() {
        // the case that made this necessary: byte-identical files, two inodes, no false warning
        let scratch = ScratchDir::new("copy");
        let original = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let copy = scratch.0.join("zellij-pinned");
        std::fs::copy(&original, &copy).expect("a writable temp dir");

        let ours = identify_executable(original);
        let theirs = identify_executable(copy);
        assert_ne!(ours.file_id, theirs.file_id, "a copy is a different file");
        assert_eq!(ours.build_id, Some(vec![0xab; 20]));
        assert_eq!(compare_builds(Some(&ours), Some(&theirs)), BuildMatch::Same);
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn two_builds_read_as_different_builds() {
        let scratch = ScratchDir::new("different");
        let ours = scratch.write("new", &elf_with_build_id(&[0xab; 20], 4096));
        // a differing size alone would settle this, so keep them equal and make the id do the work
        let theirs = scratch.write("old", &elf_with_build_id(&[0xcd; 20], 4096));

        let ours = identify_executable(ours);
        let theirs = identify_executable(theirs);
        assert_eq!(ours.size, theirs.size);
        assert_eq!(
            compare_builds(Some(&ours), Some(&theirs)),
            BuildMatch::Different
        );
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_symlink_still_reads_as_the_same_build() {
        // the original case: the installed name pointing into a versioned directory
        let scratch = ScratchDir::new("symlink");
        let original = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let link = scratch.0.join("zellij-current");
        std::os::unix::fs::symlink(&original, &link).expect("a writable temp dir");

        let ours = identify_executable(original);
        let theirs = identify_executable(link);
        assert_eq!(ours.file_id, theirs.file_id, "a symlink is one file");
        assert_eq!(compare_builds(Some(&ours), Some(&theirs)), BuildMatch::Same);
    }

    /// Give `path` an mtime `seconds` before now, so a test can put two files in an order without
    /// sleeping through it.
    #[cfg(unix)]
    fn written_seconds_ago(path: &Path, seconds: u64) {
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds);
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("a writable temp file")
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(when)
                    .set_modified(when),
            )
            .expect("a filesystem that records times");
    }

    /// The bug this check exists for, in the shape it was reported in: `session enable` refreshed
    /// the pin while the old server was still serving, so the path the server started from now
    /// holds a build nobody is running. Read straight off the file it says `Same` - the new pin
    /// compared with itself - and a rollout stops one step early.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_pin_refreshed_under_a_running_server_is_not_the_build_it_is_running() {
        let scratch = ScratchDir::new("pin-refreshed-under-server");
        // the pin, holding the build that was installed ten minutes ago...
        let pinned = scratch.write("zellij", &elf_with_build_id(&[0xcd; 20], 4096));
        written_seconds_ago(&pinned, 600);
        // ...the server that started from it five minutes ago, its socket bound as it came up...
        let socket = scratch.write("mysession", b"");
        written_seconds_ago(&socket, 300);
        // ...and the refresh that has just renamed a newer build onto that same path
        let newer = scratch.write("zellij-newer", &elf_with_build_id(&[0xab; 20], 4096));
        std::fs::rename(&newer, &pinned).expect("a writable temp dir");

        let read_off_the_path = identify_executable(pinned.clone());
        let ours =
            identify_executable(scratch.write("this", &elf_with_build_id(&[0xab; 20], 4096)));
        assert_eq!(
            compare_builds(Some(&ours), Some(&read_off_the_path)),
            BuildMatch::Same,
            "the file alone cannot tell them apart - that is the bug"
        );

        assert!(written_after_the_server_started(
            &read_off_the_path,
            &socket
        ));
        let running = read_off_the_path.read_off_the_wrong_file();
        assert!(running.replaced);
        assert_eq!(running.build_id, None, "nothing read off the replacement");
        assert_eq!(
            compare_builds(Some(&ours), Some(&running)),
            BuildMatch::Different,
            "so a restart is owed and doctor has to say so"
        );
    }

    /// The version an RC binary reports is the whole tag - `release.yml` patches it in before it
    /// builds - so the candidate and the release it is a candidate for differ in exactly this.
    #[test]
    fn a_candidates_version_is_told_from_the_release_it_is_for() {
        assert!(version_is_a_release_candidate("0.45.1-nkmk.22-rc.1"));
        assert!(version_is_a_release_candidate("0.45.1-nkmk.22-rc.11"));
        assert!(!version_is_a_release_candidate("0.45.1-nkmk.22"));
        // the release must not be read as a candidate on a coincidence of spelling
        assert!(!version_is_a_release_candidate("0.45.1-nkmk.22-rcx"));
        assert!(!version_is_a_release_candidate("0.45.1-rc-nkmk.22"));
    }

    /// The build running these tests is a release version, so every pin test below is testing the
    /// path the guard lets through. Asserted rather than assumed: if this ever became a candidate,
    /// the pin tests would pass for the wrong reason.
    #[test]
    fn the_build_under_test_is_not_a_candidate() {
        assert!(!this_build_is_a_release_candidate());
    }

    /// The override for an RC proof's scratch pin: only with `ZELLIJ_PIN_ALLOW_RC=1`, only when the
    /// account's home is known, and never for a pin under it - however the path is spelled.
    #[cfg(unix)]
    #[test]
    fn a_candidate_may_pin_only_a_scratch_pin_and_only_when_told() {
        let home = tempfile::TempDir::new().unwrap();
        let scratch = tempfile::TempDir::new().unwrap();
        let home_pin = home.path().join("bin").join("zellij");
        std::fs::create_dir_all(home_pin.parent().unwrap()).unwrap();
        let scratch_pin = scratch.path().join("zellij");
        let home_path = Some(home.path());

        assert!(candidate_may_pin(true, &scratch_pin, home_path));
        assert!(
            !candidate_may_pin(false, &scratch_pin, home_path),
            "not told"
        );
        assert!(
            !candidate_may_pin(true, &home_pin, home_path),
            "the real pin"
        );
        assert!(
            !candidate_may_pin(true, &scratch_pin, None),
            "no home to compare"
        );
        // a link outside the home that leads into it is still the home
        let link = scratch.path().join("link");
        std::os::unix::fs::symlink(home_pin.parent().unwrap(), &link).unwrap();
        let sneaky = link.join("zellij");
        assert!(
            !candidate_may_pin(true, &sneaky, home_path),
            "{}",
            sneaky.display()
        );
        // and a link inside the home that leads out of it is still the home: a `~/.cache` on
        // another disk holds paths that are the account's own
        let outward = home.path().join("cache");
        std::os::unix::fs::symlink(scratch.path(), &outward).unwrap();
        assert!(!candidate_may_pin(true, &outward.join("zellij"), home_path));
    }

    /// A scratch environment (sockets moved by `ZELLIJ_SOCKET_DIR`) may not write a pin under the
    /// account's home, by any spelling; a pin outside it is a scratch pin and may be written.
    /// Outside a scratch environment the rule says nothing, so a real install is never refused.
    #[cfg(unix)]
    #[test]
    fn a_scratch_environment_may_not_write_the_real_pin() {
        let home = tempfile::TempDir::new().unwrap();
        let scratch = tempfile::TempDir::new().unwrap();
        let home_pin = home.path().join("data").join("zellij");
        std::fs::create_dir_all(home_pin.parent().unwrap()).unwrap();
        let scratch_pin = scratch.path().join("zellij");
        let home_path = Some(home.path());

        assert!(scratch_may_write_pin(false, &home_pin, home_path), "real");
        assert!(
            scratch_may_write_pin(false, &home_pin, None),
            "real, no home"
        );
        assert!(
            !scratch_may_write_pin(true, &home_pin, home_path),
            "scratch"
        );
        assert!(scratch_may_write_pin(true, &scratch_pin, home_path));
        assert!(!scratch_may_write_pin(true, &scratch_pin, None), "no home");
        let link = scratch.path().join("link");
        std::os::unix::fs::symlink(home_pin.parent().unwrap(), &link).unwrap();
        assert!(!scratch_may_write_pin(
            true,
            &link.join("zellij"),
            home_path
        ));
    }

    /// Only a socket directory that differs from the default makes a scratch environment. A shell
    /// that exports the default value is not one.
    #[cfg(unix)]
    #[test]
    fn only_a_moved_socket_dir_makes_a_scratch_environment() {
        let default = tempfile::TempDir::new().unwrap();
        let other = tempfile::TempDir::new().unwrap();
        assert!(!socket_dir_redirects(None, default.path()));
        assert!(!socket_dir_redirects(Some(default.path()), default.path()));
        let link = other.path().join("link");
        std::os::unix::fs::symlink(default.path(), &link).unwrap();
        assert!(!socket_dir_redirects(Some(&link), default.path()), "a link");
        assert!(socket_dir_redirects(Some(other.path()), default.path()));
        assert!(socket_dir_redirects(
            Some(Path::new("/tmp/zj-test/sock")),
            default.path()
        ));
    }

    /// The other half of the rule, and the half that costs something to get wrong: the ordinary
    /// session, whose pin was written before the server that started from it. Calling that stale
    /// would send someone to restart a session that was fine.
    #[test]
    #[cfg(unix)]
    fn a_pin_older_than_the_socket_is_the_build_that_is_running() {
        let scratch = tempfile::tempdir().unwrap();
        let pinned = scratch.path().join("zellij");
        std::fs::write(&pinned, b"this build").unwrap();
        written_seconds_ago(&pinned, 600);
        let socket = scratch.path().join("mysession");
        std::fs::write(&socket, b"").unwrap();

        let identity = identify_executable(pinned);
        assert!(!written_after_the_server_started(&identity, &socket));
    }

    /// Not knowing is not a fault. A socket that has been removed under a live server leaves
    /// nothing to compare against, and a guess there is the wrong kind of answer.
    #[test]
    #[cfg(unix)]
    fn a_missing_socket_says_nothing_about_the_build() {
        let scratch = tempfile::tempdir().unwrap();
        let pinned = scratch.path().join("zellij");
        std::fs::write(&pinned, b"this build").unwrap();

        let identity = identify_executable(pinned);
        assert!(!written_after_the_server_started(
            &identity,
            &scratch.path().join("gone")
        ));
    }

    /// A server whose executable path no longer exists is running a replaced build, on every
    /// platform. macOS reports the old path with no " (deleted)" suffix, so the path being absent
    /// is the only signal there.
    #[test]
    #[cfg(unix)]
    fn a_server_executable_that_is_gone_is_a_replaced_one() {
        let scratch = tempfile::tempdir().unwrap();
        let exe = scratch.path().join("zellij");
        std::fs::write(&exe, b"the build the server started as").unwrap();
        written_seconds_ago(&exe, 600);
        let socket = scratch.path().join("mysession");
        std::fs::write(&socket, b"").unwrap();

        let identity = identify_executable(exe.clone());
        assert!(!as_the_server_runs_it(identity.clone(), &socket).replaced);

        std::fs::remove_file(&exe).unwrap();
        let running = as_the_server_runs_it(identity, &socket);
        assert!(running.replaced);
        assert_eq!(
            running.file_id, None,
            "nothing read off a file that is gone"
        );
        let this = scratch.path().join("this");
        std::fs::write(&this, b"the build asking").unwrap();
        let ours = identify_executable(this);
        assert_eq!(
            compare_builds(Some(&ours), Some(&running)),
            BuildMatch::Different,
            "so ls --json says different and doctor says a restart is owed"
        );
    }

    /// Linux reports a file renamed over as "<path> (deleted)". The spawn runs the build that is
    /// at the path now.
    #[test]
    #[cfg(unix)]
    fn a_deleted_suffix_is_stripped_for_a_spawn() {
        let scratch = tempfile::tempdir().unwrap();
        let exe = scratch.path().join("zellij");
        std::fs::write(&exe, b"the build that is there now").unwrap();
        let reported = PathBuf::from(format!("{} (deleted)", exe.display()));
        assert_eq!(exe_for_spawn(reported, &[]).unwrap(), exe);
        assert_eq!(exe_for_spawn(exe.clone(), &[]).unwrap(), exe);
    }

    /// The whole versioned directory is gone: the spawn falls back to the same name on PATH, and
    /// with none there the error names both the path and the name.
    #[test]
    #[cfg(unix)]
    fn a_vanished_executable_is_found_again_on_path() {
        let gone = tempfile::tempdir().unwrap();
        let reported = PathBuf::from(format!(
            "{} (deleted)",
            gone.path().join("old-version").join("zellij").display()
        ));
        let empty = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let installed = bin.path().join("zellij");
        std::fs::write(&installed, b"the build the upgrade installed").unwrap();
        let path = [empty.path().to_path_buf(), bin.path().to_path_buf()];
        assert_eq!(exe_for_spawn(reported.clone(), &path).unwrap(), installed);

        let error = exe_for_spawn(reported, &[empty.path().to_path_buf()]).unwrap_err();
        assert!(error.to_string().contains("old-version"), "{}", error);
        assert!(error.to_string().contains("`zellij`"), "{}", error);
    }

    /// A scratch "server": its executable written ten minutes ago, its socket five minutes ago,
    /// and the snapshot the server would record at startup.
    #[cfg(unix)]
    fn a_started_server(dir: &Path, contents: &[u8]) -> (PathBuf, RunningBuild) {
        let exe = dir.join("zellij");
        std::fs::write(&exe, contents).unwrap();
        written_seconds_ago(&exe, 600);
        let socket = dir.join("mysession");
        std::fs::write(&socket, b"").unwrap();
        written_seconds_ago(&socket, 300);
        let build = RunningBuild::taken_now(exe.clone(), Some(socket));
        (exe, build)
    }

    /// The macOS shape of the bug: a new build renamed over the path the server started from.
    /// The path exists again, so only the recorded identity and the mtime can tell.
    #[test]
    #[cfg(unix)]
    fn a_file_rewritten_after_the_server_started_is_superseded() {
        let scratch = tempfile::tempdir().unwrap();
        let (exe, build) = a_started_server(scratch.path(), b"the build the server started as");
        let newer = scratch.path().join("zellij-newer");
        std::fs::write(&newer, b"the build the upgrade wrote").unwrap();
        std::fs::rename(&newer, &exe).unwrap();
        assert!(build_superseded_since(&build, None, &[]));
    }

    /// The ordinary session, which must stay quiet.
    #[test]
    #[cfg(unix)]
    fn an_untouched_executable_is_not_superseded() {
        let scratch = tempfile::tempdir().unwrap();
        let (exe, build) = a_started_server(scratch.path(), b"the build the server started as");
        assert!(!build_superseded_since(&build, None, &[]));
        assert!(!build_superseded_since(
            &build,
            Some(&exe),
            &[scratch.path().to_path_buf()]
        ));
    }

    /// Rule 1: the upgrade removed the file the server started from.
    #[test]
    #[cfg(unix)]
    fn a_removed_executable_is_superseded() {
        let scratch = tempfile::tempdir().unwrap();
        let (exe, build) = a_started_server(scratch.path(), b"the build the server started as");
        std::fs::remove_file(&exe).unwrap();
        assert!(build_superseded_since(&build, None, &[]));
    }

    /// Rule 4: the package upgraded, the pin has not been refreshed yet, and the unit puts the pin
    /// directory first on PATH. The first `zellij` on PATH is the pin itself; the one that counts
    /// is the one past it.
    #[test]
    #[cfg(unix)]
    fn a_newer_build_past_the_pin_on_path_supersedes_it() {
        let pin_dir = tempfile::tempdir().unwrap();
        let (pin, build) = a_started_server(pin_dir.path(), b"the build the pin holds");
        let package = tempfile::tempdir().unwrap();
        std::fs::write(
            package.path().join("zellij"),
            b"the newer build the package manager installed",
        )
        .unwrap();
        let path = [pin_dir.path().to_path_buf(), package.path().to_path_buf()];
        assert!(build_superseded_since(&build, Some(&pin), &path));
        assert_eq!(
            installed_beside_in(&pin, &path).map(|found| found.path),
            Some(package.path().join("zellij").canonicalize().unwrap())
        );
    }

    /// A PATH that leads only to the pin, directly or through a symlink, has nothing to compare
    /// the pin with, and says nothing.
    #[test]
    #[cfg(unix)]
    fn a_path_that_leads_only_to_the_pin_says_nothing() {
        let pin_dir = tempfile::tempdir().unwrap();
        let (pin, build) = a_started_server(pin_dir.path(), b"the build the pin holds");
        let bin = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&pin, bin.path().join("zellij")).unwrap();
        let path = [pin_dir.path().to_path_buf(), bin.path().to_path_buf()];
        assert_eq!(installed_beside_in(&pin, &path), None);
        assert!(!build_superseded_since(&build, Some(&pin), &path));
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn the_pinned_copy_is_created_where_there_was_none() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = ScratchDir::new("pin-new");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        // a directory that does not exist yet: the pin is zellij's own, so nothing else made it
        let target = scratch.0.join("bin/zellij");

        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::Installed(target.clone()))
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            std::fs::read(&source).unwrap()
        );
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "a launcher has to be able to exec it");
    }

    /// The reason the build is identified at all. `session up` runs this on every pass, including
    /// the one a watchdog takes every minute, and the binary is around 40 MB.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn the_same_build_is_not_copied_over_itself() {
        let scratch = ScratchDir::new("pin-same");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");
        let before = std::fs::metadata(&target).unwrap().modified().unwrap();

        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::UpToDate(target.clone()))
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().modified().unwrap(),
            before,
            "a copy of the same build was written all the same"
        );
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn installing_the_pin_records_the_source_it_came_from() {
        let scratch = ScratchDir::new("pin-stamp");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");

        install_pinned_exe(&source, &target).expect("a writable temp dir");
        let recorded = std::fs::read_to_string(pin_source_stamp(&target)).expect("a stamp");
        assert_eq!(
            recorded.trim(),
            sha256_of_file(&source).unwrap(),
            "the stamp has to name the SOURCE, not the copy"
        );
    }

    /// The reason the stamp exists. A signed pin differs from its source by design, and the pass
    /// `session up` takes every minute must not copy over the signature.
    ///
    /// The source carries no linker stamp, which is the case that makes this bite: with no id to
    /// compare, [`compare_builds`] falls through to size, a signature changes the size, and the pin
    /// reads as another build every minute forever.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_pin_that_differs_from_its_source_is_left_alone_while_the_stamp_agrees() {
        let scratch = ScratchDir::new("pin-signed");
        let source = scratch.write("zellij", &vec![0x7f; 4096]);
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");
        // what signing does to the copy: same build, more bytes
        let mut signed = std::fs::read(&target).unwrap();
        signed.extend(std::iter::repeat(0xcd).take(900));
        std::fs::write(&target, &signed).unwrap();
        // and records the signed copy, as the signing transaction does after its rename
        record_pin_refreshed_from(&source, &target);

        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::UpToDate(target.clone()))
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            signed,
            "the signature was copied over by the next `session up`"
        );
    }

    /// The fault the identity record exists for: `cp` of another build over a pin whose stamp
    /// names this source. The stamp still agrees, and before the record every reader believed it.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_build_copied_over_a_stamped_pin_reads_as_replaced_and_is_refreshed() {
        let scratch = ScratchDir::new("pin-replaced");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");
        assert!(
            pin_identity_record(&target).exists(),
            "the writer records the pin"
        );
        assert!(!pin_replaced_outside_zellij(&target));

        // what `cp other-build pinned` does: the same inode, rewritten in place
        let other = elf_with_build_id(&[0x29; 20], 5000);
        std::fs::write(&target, &other).unwrap();

        assert!(pin_replaced_outside_zellij(&target));
        assert!(
            pin_needs_refresh(&source, &target),
            "a dry run has to report the refresh the fix makes"
        );
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::Refreshed(target.clone()))
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            std::fs::read(&source).unwrap()
        );
        assert!(
            !pin_replaced_outside_zellij(&target),
            "the refresh re-records"
        );
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::UpToDate(target.clone()))
        );
    }

    /// `mv` or `install` over the pin brings a new inode, which `stat` sees even when the size and
    /// the mtime were made to match.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_pin_renamed_over_with_its_size_and_mtime_kept_reads_as_replaced() {
        let scratch = ScratchDir::new("pin-renamed");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");
        let length = std::fs::metadata(&target).unwrap().len() as usize;
        let mtime = std::fs::metadata(&target).unwrap().modified().unwrap();

        let impostor = scratch.write("impostor", &vec![0x55; length]);
        std::fs::File::options()
            .write(true)
            .open(&impostor)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        std::fs::rename(&impostor, &target).unwrap();

        assert!(pin_replaced_outside_zellij(&target));
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::Refreshed(target.clone()))
        );
    }

    /// A `touch` moves the mtime and not the bytes. The hash tells the two apart, and the writer
    /// records the new `stat` so the next pass does not hash again.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_touched_pin_is_not_called_replaced() {
        let scratch = ScratchDir::new("pin-touched");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");
        let recorded = std::fs::read_to_string(pin_identity_record(&target)).unwrap();

        std::fs::File::options()
            .write(true)
            .open(&target)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();

        assert!(!pin_replaced_outside_zellij(&target));
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::UpToDate(target.clone()))
        );
        let after = std::fs::read_to_string(pin_identity_record(&target)).unwrap();
        assert_ne!(after, recorded, "the new `stat` was not recorded");
        assert_eq!(check_pin_identity(&target), PinIdentity::Verified);
    }

    /// A pin stamped by a build from before the identity record has no record to check against.
    /// It is believed as it always was - unverified, not broken.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_stamp_without_an_identity_record_is_believed_as_before() {
        let scratch = ScratchDir::new("pin-old-stamp");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");
        std::fs::remove_file(pin_identity_record(&target)).unwrap();
        std::fs::write(&target, b"anything at all").unwrap();

        assert_eq!(check_pin_identity(&target), PinIdentity::Unverified);
        assert!(!pin_replaced_outside_zellij(&target));
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::UpToDate(target.clone()))
        );
        assert!(
            !pin_identity_record(&target).exists(),
            "a pass that wrote nothing has no file of its own to vouch for"
        );
    }

    /// An older build re-stamps without re-recording - after its own refresh, or after signing the
    /// pin in place. A record from before that write describes a file zellij itself replaced, so
    /// it must not speak.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_record_from_before_the_stamp_was_rewritten_says_nothing() {
        let scratch = ScratchDir::new("pin-restamped");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");

        // what an older build's signing pass does: rewrite the pin, then the stamp, same hash
        std::fs::write(&target, b"the signed copy").unwrap();
        let stamp = pin_source_stamp(&target);
        let stamped = std::fs::read_to_string(&stamp).unwrap();
        std::fs::write(&stamp, &stamped).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&stamp)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(2))
            .unwrap();

        assert_eq!(check_pin_identity(&target), PinIdentity::Unverified);
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::UpToDate(target.clone()))
        );
    }

    /// The writer leaves a stamp that already says the right thing exactly as it is, because the
    /// identity record is bound to the stamp file's own `stat`.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_pass_that_finds_the_pin_current_keeps_its_record_valid() {
        let scratch = ScratchDir::new("pin-current");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");
        // no key, so the pass hashes and re-records the source
        std::fs::remove_file(pin_source_key(&target)).unwrap();

        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::UpToDate(target.clone()))
        );
        assert_eq!(check_pin_identity(&target), PinIdentity::Verified);
    }

    /// What `zellij session doctor --dry-run` reports, asked without writing.
    ///
    /// It has to answer the same three ways the fix acts - no pin, stale pin, current pin - or a
    /// dry run says one thing and the run after it does another, which is the one failure a dry run
    /// cannot survive.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn what_the_pin_would_do_is_answered_without_writing_anything() {
        let scratch = ScratchDir::new("pin-dry");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");

        assert!(
            pin_needs_refresh(&source, &target),
            "a pin that is not there has to be written"
        );
        assert!(!target.exists(), "asking must not write the pin");

        install_pinned_exe(&source, &target).expect("a writable temp dir");
        assert!(
            !pin_needs_refresh(&source, &target),
            "a pin made from this source is current"
        );

        std::fs::write(pin_source_stamp(&target), "a hash of some other build\n").unwrap();
        assert!(
            pin_needs_refresh(&source, &target),
            "a stamp naming another source is a pin from another source"
        );
    }

    /// The pin is not stale against itself, and saying it is starts a loop that never settles.
    ///
    /// Doctor run FROM the pin - which is the ordinary case once the pin directory is on `PATH` -
    /// used to be told to refresh it, so it copied the file over itself, re-signed it, and stamped
    /// it with its own hash. The next run from the package path then read a stamp naming the wrong
    /// source, called the pin stale, and copied back over the signature. Each half of that cycle
    /// throws away the grants the other half's signature earned.
    ///
    /// `install_pinned_exe` has always answered this correctly, which is what made the
    /// disagreement invisible: the writer refused while the question said yes, so only the callers
    /// that ACT on the question - doctor's report, `refresh_belongs_to_signing` - saw it.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_pin_asked_about_itself_is_never_stale() {
        let scratch = ScratchDir::new("pin-self");
        let target = scratch.write("pinned", &elf_with_build_id(&[0xcd; 20], 4096));

        // no stamp at all, which is what a pin doctor has never refreshed looks like, and what
        // `pin_is_stale` reads as "made from something else"
        assert!(!pin_source_stamp(&target).exists());
        assert!(
            !pin_needs_refresh(&target, &target),
            "the pin was called stale against itself"
        );
        // and a stamp naming somebody else does not change it either: the file IS the source
        std::fs::write(pin_source_stamp(&target), "a hash of some other build\n").unwrap();
        assert!(!pin_needs_refresh(&target, &target));
        // the writer agreed all along; this is the assertion the two now share
        assert!(matches!(
            install_pinned_exe(&target, &target),
            Ok(PinOutcome::UpToDate(_))
        ));
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_pin_whose_stamp_is_missing_or_disagrees_is_written_again() {
        let scratch = ScratchDir::new("pin-stale");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");

        std::fs::write(pin_source_stamp(&target), "a hash of some other build\n").unwrap();
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::Refreshed(target.clone())),
            "a stamp naming another source is a pin from another source"
        );

        std::fs::remove_file(pin_source_stamp(&target)).unwrap();
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::Refreshed(target.clone())),
            "an unstamped pin is one nothing here put there, and is not trusted"
        );
    }

    /// The point of the key file. The pass that finds nothing to do is nearly every pass, and it
    /// used to hash 40 MB of source to reach that conclusion.
    ///
    /// Proved by making the hash IMPOSSIBLE to take while leaving the five recorded fields exactly
    /// where they were: the source is chmod-ed unreadable, which moves its ctime and nothing the
    /// key looks at. A pass that reaches the hash gets `None` from it, falls through to
    /// [`compare_builds`], finds a pin that is bigger than its source - the signed shape - calls it
    /// stale, and then fails outright because the copy cannot open the source either. So `UpToDate`
    /// is reachable here only by never taking the hash.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_source_that_has_not_moved_is_not_hashed_again() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = ScratchDir::new("pin-key");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");
        let key = std::fs::read_to_string(pin_source_key(&target)).expect("a key beside the stamp");
        let recorded_hash = key.split_whitespace().next().unwrap().to_owned();
        assert_eq!(
            recorded_hash,
            sha256_of_file(&source).unwrap(),
            "the key has to name the hash it was recorded beside, or it cannot vouch for it"
        );
        // what signing does: the pin stops matching its source by size, so the fallback that a
        // missing hash lands on would call this pin stale
        let mut signed = std::fs::read(&target).unwrap();
        signed.extend(std::iter::repeat(0xcd).take(900));
        std::fs::write(&target, &signed).unwrap();
        // and records the signed copy, as the signing transaction does after its rename
        record_pin_refreshed_from(&source, &target);

        let before = source_identity(&source).unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(sha256_of_file(&source), None, "the hash is now impossible");
        assert_eq!(
            source_identity(&source),
            Some(before),
            "chmod moved a field the key reads, so this no longer tests what it says"
        );

        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::UpToDate(target.clone())),
            "the source was hashed, or the pin was judged without its hash"
        );
        assert_eq!(
            std::fs::read_to_string(pin_source_stamp(&target))
                .unwrap()
                .trim(),
            recorded_hash,
            "the stamp is still the authority and still says what it said"
        );
        // or the scratch directory cannot be removed
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    /// An old pin carries a stamp and no key, and must not be copied over for want of one. It is
    /// hashed once, as it always was, and the key it lacked is written while the hash is in hand.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_stamp_from_before_the_key_is_given_one_without_a_copy() {
        use std::os::unix::fs::MetadataExt;

        let scratch = ScratchDir::new("pin-migrate");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");
        // what a pin installed by a build that predates the key looks like
        std::fs::remove_file(pin_source_key(&target)).unwrap();
        let inode = std::fs::metadata(&target).unwrap().ino();

        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::UpToDate(target.clone())),
            "a pin whose stamp agrees is current, key file or no key file"
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().ino(),
            inode,
            "40 MB was copied to make up for a missing cache entry"
        );
        assert!(
            std::fs::read_to_string(pin_source_key(&target))
                .unwrap()
                .starts_with(&sha256_of_file(&source).unwrap()),
            "the key was not written, so every later pass hashes the source again"
        );
    }

    /// The cache may never outvote the stamp. A key recorded against some other hash is a key from
    /// a recording that is no longer in force, and the source gets hashed.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_key_that_does_not_belong_to_the_stamp_is_ignored() {
        let scratch = ScratchDir::new("pin-key-orphan");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");

        // the stamp now names a source this pin did not come from. The key still describes the
        // source in front of us, and must not be allowed to say the pin is current.
        std::fs::write(pin_source_stamp(&target), "a hash of some other build\n").unwrap();
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::Refreshed(target.clone())),
            "the key spoke for a stamp it was not recorded against"
        );
    }

    /// A source that moved is hashed, and the pin is refreshed when the hash disagrees. The key
    /// gates the hash and nothing else, so a NEW build at the same path is still caught.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_source_that_changed_is_still_caught_through_the_key() {
        let scratch = ScratchDir::new("pin-key-upgrade");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");

        // an upgrade: a new file over the same path, which is a new inode whatever else it keeps
        std::fs::remove_file(&source).unwrap();
        scratch.write("zellij", &elf_with_build_id(&[0xcd; 20], 4096));
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::Refreshed(target.clone()))
        );
        assert_eq!(
            identify_executable(target.clone()).build_id,
            Some(vec![0xcd; 20]),
            "the pin was left on the build before the upgrade"
        );
        assert!(
            std::fs::read_to_string(pin_source_key(&target))
                .unwrap()
                .starts_with(&sha256_of_file(&source).unwrap()),
            "the key still names the source the pin no longer came from"
        );
    }

    /// The accepted blind spot, asserted rather than described, so that the day it stops being
    /// true this test says so.
    ///
    /// A source rewritten in place - same size, same inode, mtime put back - is a source the key
    /// cannot tell apart from the one it recorded, and the pin is left alone. Nothing short of
    /// hashing every pass can see this, which is the whole trade. See FORK.md.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_source_rewritten_under_its_own_identity_is_the_blind_spot() {
        use std::fs::OpenOptions;
        use std::io::Write;

        let scratch = ScratchDir::new("pin-key-blind");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");
        let recorded = std::fs::read_to_string(pin_source_key(&target)).unwrap();

        // written THROUGH the file, so the inode and the size are the ones the key recorded
        let replacement = elf_with_build_id(&[0xcd; 20], 4096);
        let mut handle = OpenOptions::new().write(true).open(&source).unwrap();
        handle.write_all(&replacement).unwrap();
        handle.flush().unwrap();
        drop(handle);
        // and the mtime put back where it was, which is the last of the five fields to move
        let key_fields: Vec<&str> = recorded.split_whitespace().collect();
        let seconds: i64 = key_fields[4].parse().unwrap();
        let nanoseconds: i64 = key_fields[5].parse().unwrap();
        set_modified_time(&source, seconds, nanoseconds);
        assert_eq!(
            source_identity(&source).map(|identity| identity.encode()),
            Some(key_fields[1..].join(" ")),
            "the identity moved, so this is no longer the blind spot it means to test"
        );

        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::UpToDate(target.clone())),
            "the blind spot closed, which is good news and makes this test wrong"
        );
        // and the recovery FORK.md names: drop the cache, and the hash settles it
        std::fs::remove_file(pin_source_key(&target)).unwrap();
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::Refreshed(target.clone())),
            "removing the key has to put the pin back under the hash's judgement"
        );
    }

    /// A source that changes after it is hashed must not be filed under the identity it ENDED up
    /// with. The key says "this hash came from a source that looked like this"; pairing the old
    /// hash with the new identity makes the next pass match, skip the hash, and believe a pin that
    /// was never made from the file now sitting at the source path.
    ///
    /// A FIFO at the source path is what holds the run still. `install_pinned_exe` reads the
    /// source twice - once to hash it, once to copy it - and a read of a FIFO blocks until a
    /// writer arrives and ends when that writer leaves. So the writer decides when the hash
    /// finishes, and renaming a plain file over the path BEFORE it closes puts the change squarely
    /// between the hash and everything after it. No sleeps and no polling: the ordering is the
    /// FIFO's, not the scheduler's.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_source_that_changed_after_it_was_hashed_is_not_cached_under_its_new_identity() {
        use std::ffi::CString;
        use std::io::Write;

        let scratch = ScratchDir::new("pin-key-race");
        let source = scratch.0.join("zellij");
        let target = scratch.0.join("pinned");
        let raw = CString::new(source.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::mkfifo(raw.as_ptr(), 0o644) },
            0,
            "the scratch directory would not take a FIFO"
        );
        // taken before anything writes to the FIFO, so it is the identity the run itself sees
        let hashed_identity = source_identity(&source).expect("a FIFO still `stat`s");

        let hashed_bytes = elf_with_build_id(&[0xab; 20], 4096);
        let replacement_bytes = elf_with_build_id(&[0xcd; 20], 8192);
        let writer_path = source.clone();
        let writer_bytes = hashed_bytes.clone();
        let writer_replacement = replacement_bytes.clone();
        let writer = std::thread::spawn(move || {
            // blocks until the hash opens the FIFO to read it
            let mut handle = std::fs::OpenOptions::new()
                .write(true)
                .open(&writer_path)
                .unwrap();
            handle.write_all(&writer_bytes).unwrap();
            // the source is replaced while the hash still holds the FIFO open. The rename lands
            // before this writer closes, and the hash cannot end until it does - so the copy that
            // follows opens the REPLACEMENT, and any `stat` after the copy sees it too.
            let staged = writer_path.with_extension("replacement");
            std::fs::write(&staged, &writer_replacement).unwrap();
            std::fs::rename(&staged, &writer_path).unwrap();
            drop(handle);
        });

        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::Installed(target.clone()))
        );
        writer.join().expect("the writer thread panicked");

        // the run is only interesting if the source really did move under it
        assert_ne!(
            source_identity(&source),
            Some(hashed_identity),
            "the source never changed, so this test no longer tests the race"
        );
        let recorded = std::fs::read_to_string(pin_source_key(&target)).unwrap();
        assert!(
            recorded.contains(&hashed_identity.encode()),
            "the key was filed under the identity the source ENDED with: {}",
            recorded.trim()
        );

        // and the behaviour that costs, if it is filed wrong: the next pass matches its own
        // `stat`, skips the hash, and calls a pin the source never produced current
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::Refreshed(target.clone())),
            "the change was cached away - the pin is now wrong for as long as the source sits still"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            replacement_bytes,
            "the refresh did not put the pin on the source that is actually there"
        );
    }

    /// `utimensat`, which `std::fs` has no wrapper for. Only a test needs it: the blind spot cannot
    /// be reached without putting an mtime back where it was.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn set_modified_time(path: &Path, seconds: i64, nanoseconds: i64) {
        use std::ffi::CString;

        let raw = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        let times = [
            libc::timespec {
                tv_sec: seconds,
                tv_nsec: nanoseconds,
            },
            libc::timespec {
                tv_sec: seconds,
                tv_nsec: nanoseconds,
            },
        ];
        let set = unsafe { libc::utimensat(libc::AT_FDCWD, raw.as_ptr(), times.as_ptr(), 0) };
        assert_eq!(set, 0, "could not put the mtime back");
    }

    /// A pid that is certainly not in use: spawned, waited for, and therefore reaped.
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_pid_that_has_finished() -> u32 {
        // `/bin/sh`, not `/bin/true`: POSIX puts a shell at that path on every unix, while macOS
        // keeps `true` in `/usr/bin` and has nothing at `/bin/true` to spawn.
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("every unix has a shell");
        let pid = child.id();
        child.wait().expect("it exits at once");
        pid
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn an_abandoned_temp(scratch: &ScratchDir, pid: u32, age: std::time::Duration) -> PathBuf {
        let path = scratch.write(
            &format!("{}{}.tmp", pin_temp_prefix(), pid),
            &vec![0x7f; 512],
        );
        let when = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            - age;
        set_modified_time(&path, when.as_secs() as i64, 0);
        path
    }

    /// The file finding 3 is about: `SIGKILL` between the copy and the rename leaves 40 MB in the
    /// pin directory, the next refresh writes a new one under a new pid, and nothing else ever
    /// removes them.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn an_abandoned_temp_copy_is_swept_once_it_is_old_enough() {
        let scratch = ScratchDir::new("pin-sweep");
        let abandoned = an_abandoned_temp(
            &scratch,
            a_pid_that_has_finished(),
            std::time::Duration::from_secs(2 * 60 * 60),
        );

        assert_eq!(
            sweep_stale_pin_temps(&scratch.0, PIN_TEMP_MINIMUM_AGE),
            vec![abandoned.clone()]
        );
        assert!(!abandoned.exists(), "it is still there");
    }

    /// The gate that makes the sweep safe. A temp file whose pid is alive belongs to a refresh
    /// that is still copying into it, and removing it would leave that refresh renaming a name
    /// nothing holds.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_temp_copy_whose_process_is_alive_is_never_swept() {
        let scratch = ScratchDir::new("pin-sweep-live");
        // this process, which is beyond argument the most alive pid available
        let live = an_abandoned_temp(
            &scratch,
            std::process::id(),
            std::time::Duration::from_secs(48 * 60 * 60),
        );

        assert!(process_is_running(std::process::id() as i32));
        assert_eq!(
            sweep_stale_pin_temps(&scratch.0, PIN_TEMP_MINIMUM_AGE),
            Vec::<PathBuf>::new(),
            "a refresh in flight had its temp file deleted under it"
        );
        assert!(live.exists());
    }

    /// The second belt: a pid can be recycled onto some unrelated process, and a temp written
    /// moments ago by a process nothing has observed yet must survive that coincidence.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_temp_copy_younger_than_the_gate_is_left_alone() {
        let scratch = ScratchDir::new("pin-sweep-young");
        let fresh = an_abandoned_temp(
            &scratch,
            a_pid_that_has_finished(),
            std::time::Duration::from_secs(60),
        );

        assert_eq!(
            stale_pin_temps(&scratch.0, PIN_TEMP_MINIMUM_AGE),
            Vec::<PathBuf>::new()
        );
        assert!(fresh.exists());
    }

    /// The pin directory holds the pin, its two stamps and the signing flow's own temp files. A
    /// sweep that took any of those would be worse than the files it is there to remove.
    ///
    /// The signing temp is given THE SAME dead pid as the pin temp, deliberately. Any other pid
    /// and the liveness gate would be what spares it, and the prefix - the thing that actually
    /// keeps the two sweeps out of each other's files - would go untested.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn the_sweep_takes_nothing_that_is_not_a_pin_temp() {
        let scratch = ScratchDir::new("pin-sweep-others");
        let old = std::time::Duration::from_secs(48 * 60 * 60);
        let finished = a_pid_that_has_finished();
        let sign_temp = format!(".zellij.sign.{}.tmp", finished);
        let bystanders = [
            sign_temp.as_str(),
            "zellij",
            "zellij.source-sha256",
            "zellij.source-key",
            ".zellij.pin.not-a-pid.tmp",
            ".zellij.pin.1",
        ];
        for name in bystanders {
            let path = scratch.write(name, b"whatever");
            let when = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                - old;
            set_modified_time(&path, when.as_secs() as i64, 0);
        }
        let ours = an_abandoned_temp(&scratch, finished, old);

        assert_eq!(
            sweep_stale_pin_temps(&scratch.0, PIN_TEMP_MINIMUM_AGE),
            vec![ours]
        );
        for name in bystanders {
            assert!(scratch.0.join(name).exists(), "{} was swept", name);
        }
    }

    /// The temp copy is flushed to the disk before anything renames it over the pinned path, and a
    /// flush that fails STOPS the refresh instead of renaming a file that may not be there.
    ///
    /// `fsync` on a character device is `EINVAL` on Linux, which is the only way to make the flush
    /// fail without a filesystem that is coming apart. It also has to be asked of the flush on its
    /// own: the whole of [`write_pin_temp`] cannot be pointed at `/dev/null`, because setting the
    /// mode on it fails first for a user that does not own it.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_temp_copy_that_will_not_flush_is_a_refusal_and_not_a_warning() {
        let sink = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .expect("every unix has one");

        let refused = sync_pin_temp(&sink, Path::new("/dev/null"));
        assert!(
            refused.is_err(),
            "fsync on a character device stopped failing, so this no longer proves anything"
        );
        assert!(
            refused.unwrap_err().contains("could not flush"),
            "the refusal has to name what went wrong, or `session up` prints nothing useful"
        );
    }

    /// And the ordinary path runs the flush and completes: same bytes, still executable.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn the_finished_copy_is_flushed_before_it_takes_the_pinned_path() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = ScratchDir::new("pin-flush");
        let contents = elf_with_build_id(&[0xab; 20], 4096);
        let source = scratch.write("zellij", &contents);
        let temporary = scratch.0.join(".zellij.pin.1.tmp");
        let mut handle = std::fs::File::open(&source).unwrap();

        assert_eq!(write_pin_temp(&mut handle, &temporary), Ok(()));
        assert_eq!(std::fs::read(&temporary).unwrap(), contents);
        let mode = std::fs::metadata(&temporary).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o111,
            0o111,
            "the flush has to come after the mode, or it carries down the wrong metadata"
        );

        // the directory flush is the best-effort half: it must not panic, and it must not care
        sync_pin_directory(&scratch.0);
        sync_pin_directory(&scratch.0.join("no-such-directory"));
    }

    /// The stamp cannot answer for a source that will not read, and refusing to answer would leave
    /// the pin unmanaged. The build comparison is the same judgement the pin used before stamps.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn without_a_source_hash_the_build_comparison_decides() {
        let scratch = ScratchDir::new("pin-nohash");
        let unreadable = scratch.0.join("a-directory");
        std::fs::create_dir(&unreadable).expect("a writable temp dir");
        let other = scratch.write("pinned", &elf_with_build_id(&[0xcd; 20], 4096));

        assert_eq!(sha256_of_file(&unreadable), None);
        assert!(!pin_is_stale(&unreadable, &unreadable, None), "one file");
        assert!(pin_is_stale(&unreadable, &other, None), "two files");
    }

    /// The refresh renames a finished copy over the target rather than writing through the file a
    /// running server is executing. What TCC keys on is the path, which the rename keeps; what an
    /// in-place write cost was a live server killed with `OS_REASON_CODESIGNING`.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_refresh_replaces_the_pinned_file_rather_than_writing_through_it() {
        use std::os::unix::fs::MetadataExt;

        let scratch = ScratchDir::new("pin-refresh");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 8192));
        let target = scratch.write("pinned", &elf_with_build_id(&[0xcd; 20], 4096));
        let before = std::fs::metadata(&target).unwrap().ino();

        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::Refreshed(target.clone()))
        );
        assert_ne!(
            std::fs::metadata(&target).unwrap().ino(),
            before,
            "the old file was written through, so a running server keeps executing the new bytes"
        );
        assert_eq!(
            identify_executable(target).build_id,
            Some(vec![0xab; 20]),
            "and it is the new build"
        );
    }

    /// The pinned copy is the binary a launcher execs, so a failed refresh must leave the working
    /// one in place. A directory opens but does not read, which fails the copy after the temp file
    /// exists - the one window where an in-place write would already have truncated the target.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_write_that_fails_leaves_the_pinned_copy_and_no_temp_behind() {
        let scratch = ScratchDir::new("pin-fail");
        let source = scratch.0.join("not-a-file");
        std::fs::create_dir(&source).expect("a writable temp dir");
        let target = scratch.write("pinned", &elf_with_build_id(&[0xcd; 20], 4096));
        let before = std::fs::read(&target).unwrap();

        assert!(install_pinned_exe(&source, &target).is_err());
        assert_eq!(
            std::fs::read(&target).unwrap(),
            before,
            "the pinned copy was damaged by a refresh that never completed"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&scratch.0)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a failed refresh left {:?} behind, and the binary is around 40 MB",
            leftovers
        );
    }

    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn a_file_that_is_not_an_executable_yields_no_id() {
        // "no evidence" has to stay distinct from "different", or every unreadable file warns
        let scratch = ScratchDir::new("not-elf");
        let path = scratch.write("zellij", b"#!/bin/sh\nexec zellij \"$@\"\n");
        assert_eq!(identify_executable(path).build_id, None);
    }

    /// A directory of this test's own, so the lock tests never touch a real socket directory.
    #[cfg(unix)]
    fn lock_scratch(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("zellij-up-lock-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("a writable temp dir");
        path
    }

    /// Whether the lock file is free, asked the way another PROCESS would ask: a descriptor of its
    /// own. `flock` is per open file description, so this contends with a held lock even here.
    #[cfg(unix)]
    fn lock_is_free(path: &Path) -> bool {
        use std::os::unix::io::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .expect("a writable lock file");
        let free = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        if free {
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        }
        free
    }

    /// `restart` holds the lock and then calls `up`, which takes it again. Without re-entrancy that
    /// inner take waits for the outer one until the timeout runs out and then proceeds unlocked -
    /// the deadlock dressed up as a 30-second pause.
    #[test]
    #[cfg(unix)]
    fn a_nested_lock_re_enters_the_one_this_thread_already_holds() {
        let dir = lock_scratch("nested");
        let path = dir.join(".work.up.lock");

        let outer = lock_up_at(path.clone(), "work").expect("the lock is free");
        assert!(outer.file.is_some(), "the outer holder owns the flock");
        assert!(!lock_is_free(&path));

        let inner = lock_up_at(path.clone(), "work").expect("re-entered rather than waited");
        assert!(inner.file.is_none(), "the inner holder took a second flock");

        // the inner `up` finishing must not open the window the outer hold exists to close
        drop(inner);
        assert!(
            !lock_is_free(&path),
            "the inner drop released the outer hold"
        );

        drop(outer);
        assert!(lock_is_free(&path), "the outermost drop left the lock held");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Handing creation to launchd hands the lock over with it. The job launchd starts runs
    /// `session up` and waits for this lock; a caller that kept holding it while waiting for the
    /// session would be waiting for itself, and `restart` would report a failure it caused.
    ///
    /// Written as `restart` shapes it - an outer hold with a nested one inside - because that is
    /// the case a lone `UpLock::drop` cannot answer: the nested frame cannot drop its caller's
    /// handle.
    #[test]
    #[cfg(unix)]
    fn handing_the_work_to_launchd_gives_the_lock_up_from_a_nested_frame() {
        let dir = lock_scratch("handover");
        let path = dir.join(".work.up.lock");

        let outer = lock_up_at(path.clone(), "work").expect("the lock is free");
        let inner = lock_up_at(path.clone(), "work").expect("re-entered rather than waited");
        assert!(!lock_is_free(&path));

        hand_over_up_lock_at(path.clone());
        assert!(
            lock_is_free(&path),
            "the job launchd just started would wait for this"
        );

        // both handles are still alive and become handles over nothing. Dropping them must not
        // panic, and must not release a lock the other process now holds either.
        drop(inner);
        drop(outer);
        let after = lock_up_at(path.clone(), "work").expect("the lock is free");
        assert!(
            after.file.is_some(),
            "re-entered a hold that had been handed over"
        );
        drop(after);
        assert!(lock_is_free(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A restart that dies between its two steps must not leave the count claiming a hold nobody
    /// has. The unwind drops both handles, so the next take on this thread is a real `flock`
    /// again - a count left high would hand out a pass-through handle over an unheld lock.
    #[test]
    #[cfg(unix)]
    fn an_unwind_gives_back_every_nested_hold() {
        let dir = lock_scratch("unwind");
        let path = dir.join(".work.up.lock");

        let died = std::panic::catch_unwind({
            let path = path.clone();
            move || {
                let _outer = lock_up_at(path.clone(), "work").expect("the lock is free");
                let _inner = lock_up_at(path, "work").expect("re-entered rather than waited");
                panic!("the `down` failed");
            }
        });
        assert!(died.is_err(), "the panic never happened");

        assert!(lock_is_free(&path), "the unwind left the flock held");
        let after = lock_up_at(path.clone(), "work").expect("the lock is free again");
        assert!(
            after.file.is_some(),
            "re-entered a hold the unwind had given up"
        );
        drop(after);
        assert!(lock_is_free(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The fault this is all for. `restart` is a `down` and then an `up`, and the watchdog's minute
    /// tick used to fit between them: its `up` rebuilt the session fresh from the layout, and the
    /// restart's `up` then found a healthy session and reported success - having dropped the
    /// snapshot the restart existed to restore.
    #[test]
    #[cfg(unix)]
    fn the_watchdog_cannot_slip_between_a_restarts_down_and_its_up() {
        use std::sync::mpsc;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Session {
            alive: bool,
            built_from: Option<&'static str>,
            builds: usize,
        }

        /// `up`, reduced to the part that races: take the lock, and build only what is not there.
        fn up(path: &Path, session: &Mutex<Session>, from: &'static str) {
            let _guard = lock_up_at(path.to_path_buf(), "work");
            let mut session = session.lock().unwrap();
            if !session.alive {
                session.alive = true;
                session.built_from = Some(from);
                session.builds += 1;
            }
        }

        let dir = lock_scratch("restart-window");
        let path = dir.join(".work.up.lock");
        let session = Arc::new(Mutex::new(Session {
            alive: true,
            ..Session::default()
        }));

        // the restart takes the lock ONCE, for both of its steps
        let restart_lock = lock_up_at(path.clone(), "work");
        assert!(restart_lock.is_some(), "the lock is free");
        // ... `down`
        session.lock().unwrap().alive = false;

        // and the watchdog's tick lands here, in the window
        let (tx, rx) = mpsc::channel();
        let watchdog = std::thread::spawn({
            let path = path.clone();
            let session = Arc::clone(&session);
            move || {
                up(&path, &session, "layout");
                let _ = tx.send(());
            }
        });
        // Blocks until the watchdog HAS rebuilt the session, so the failing case is decided by the
        // event rather than by the clock. The timeout only bounds the case where the lock held it
        // off, which is the case that has nothing to wait for.
        let slipped_in = rx
            .recv_timeout(std::time::Duration::from_millis(500))
            .is_ok();

        // ... and `up`, which re-enters the hold rather than waiting for it
        up(&path, &session, "restore");
        drop(restart_lock);
        watchdog.join().unwrap();

        let built_from = { session.lock().unwrap().built_from };
        assert_eq!(
            built_from,
            Some("restore"),
            "the session came back from the layout, so the restore was discarded"
        );
        assert!(
            !slipped_in,
            "the watchdog's `up` ran between the restart's `down` and its `up`"
        );
        assert_eq!(
            session.lock().unwrap().builds,
            1,
            "the session was built more than once"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The launcher execs the pin, so `session up` hands the pin to itself as its own source. A
    /// copy could achieve nothing there, and the ordinary path does harm.
    ///
    /// Signing deliberately changes the pin, and the stamp was taken from the file signing
    /// changed. Left to fall through, the self-compare calls the signed pin stale, copies it over
    /// itself and re-stamps it with the signed copy's own hash - and the next run off `PATH`, with
    /// the package binary UNCHANGED and no upgrade anywhere, then reads that stamp, calls the pin
    /// stale and copies the unsigned package over the signature. Every macOS grant goes with it.
    #[test]
    #[cfg(all(unix, not(target_os = "macos")))]
    fn the_pin_handed_to_itself_as_its_own_source_is_left_exactly_alone() {
        let scratch = ScratchDir::new("pin-self");
        let source = scratch.write("zellij", &elf_with_build_id(&[0xab; 20], 4096));
        let target = scratch.0.join("pinned");
        install_pinned_exe(&source, &target).expect("a writable temp dir");
        let stamped = std::fs::read_to_string(pin_source_stamp(&target)).unwrap();

        // what signing does: the pin stops being byte-identical to the source it came from
        let mut signed = std::fs::read(&target).unwrap();
        signed.extend(std::iter::repeat(0xcd).take(900));
        std::fs::write(&target, &signed).unwrap();
        // and records the signed copy, as the signing transaction does after its rename
        record_pin_refreshed_from(&source, &target);

        assert_eq!(
            install_pinned_exe(&target, &target),
            Ok(PinOutcome::UpToDate(target.clone())),
            "the pin was compared with itself and copied over itself"
        );
        assert_eq!(
            std::fs::read_to_string(pin_source_stamp(&target)).unwrap(),
            stamped,
            "the self-compare re-stamped the pin with its own hash, which is the damage"
        );

        // and the package binary, unchanged and still the source the stamp names, stays current
        assert_eq!(
            install_pinned_exe(&source, &target),
            Ok(PinOutcome::UpToDate(target.clone()))
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            signed,
            "the signature was copied over by a refresh nothing had asked for"
        );
    }

    /// The Linux half of the recursion guard, and the reason it reads a path SEGMENT: one session
    /// name being a prefix of another must not make one unit answer for the other.
    #[test]
    fn a_cgroup_names_the_unit_it_is_in_and_not_a_neighbour() {
        let inside = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/\
                      zellij-session-mysession.service\n";
        assert!(cgroup_says_systemd_unit(
            inside,
            "zellij-session-mysession.service"
        ));
        assert!(!cgroup_says_systemd_unit(
            inside,
            "zellij-session-my.service"
        ));
        // a login shell is in the session scope, not in any unit of ours
        assert!(!cgroup_says_systemd_unit(
            "0::/user.slice/user-1000.slice/session-3.scope\n",
            "zellij-session-mysession.service"
        ));
        // cgroup v1 writes several lines, and the unit may be named on only one of them
        let v1 = "12:pids:/user.slice/user-1000.slice/session-3.scope\n\
                  0::/user.slice/user-1000.slice/user@1000.service/zellij-session-x.service\n";
        assert!(cgroup_says_systemd_unit(v1, "zellij-session-x.service"));
        assert!(!cgroup_says_systemd_unit("", "zellij-session-x.service"));
    }
}

// fork addition: an upgrade reaches a session nobody is attached to.
//
// Once the launcher runs the pin, the watchdog's `session up` is the pin, so the pin is never stale
// against the process asking. These are the pure halves of the two steps `session up` now takes on
// its healthy path: find the installed build the pin was made from and refresh the pin from it, then
// restart a session that nobody is attached to onto the refreshed pin. The machine halves live in
// `src/session_commands.rs`.

/// The installed `zellij` the pin is refreshed from: the first entry of `path_dirs` named like the
/// pin that is a file and is not the pin, skipping the pin's own directory. The generated unit's
/// `PATH` leads with that directory, so without the skip every lookup would find the pin itself.
///
/// `None` when the first such entry IS the pin under another name, or when there is none.
#[cfg(unix)]
pub fn installed_build_on_path(pin: &Path, path_dirs: &[PathBuf]) -> Option<PathBuf> {
    let name = pin.file_name()?;
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let pin_dir = pin.parent().map(canonical);
    path_dirs
        .iter()
        .filter(|dir| dir.is_absolute())
        .filter(|dir| pin_dir.as_deref() != Some(canonical(dir).as_path()))
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .filter(|candidate| !is_the_same_file(candidate, pin))
}

/// Whether the pin's recorded source key names `source` as it looks now: two `stat`s and two small
/// reads, no hash. `true` means the pin was made from this very file and nothing has changed.
#[cfg(unix)]
pub fn pin_was_made_from(source: &Path, target: &Path) -> bool {
    pin_hash_can_be_skipped(target, source_identity(source).as_ref())
}

/// What a file looks like to `stat`: device, inode, size and mtime. A new install is a new file,
/// so an upgrade always changes it.
#[cfg(unix)]
pub fn file_fingerprint(path: &Path) -> Option<String> {
    source_identity(path).map(|identity| identity.encode())
}

/// The version on the first line of `zellij --version`: `zellij 0.46.0-nkmk.43`.
pub fn version_from_version_output(output: &str) -> Option<String> {
    let first = output.lines().next()?.trim();
    let version = first.strip_prefix("zellij ")?.trim();
    (!version.is_empty() && !version.contains(char::is_whitespace)).then(|| version.to_owned())
}

/// What the watchdog does with the installed build it found on `PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstalledBuild {
    /// A release of the same fork: refresh the pin from it. The pin's writer still decides whether
    /// the bytes differ.
    Pin,
    /// A release candidate. A candidate never becomes the pin.
    Candidate,
    /// Not a build of this fork, or a version that could not be read. A stock zellij has no
    /// `session up`, and a unit that execs it fails at every tick.
    Foreign,
}

/// Decide [`InstalledBuild`] for an installed build that reports `installed`, against this build's
/// version `ours`. The fork name has to match, so a stock `zellij` further along `PATH` never
/// replaces the fork's pin.
pub fn installed_build_verdict(ours: &str, installed: Option<&str>) -> InstalledBuild {
    use crate::capabilities::VersionInfo;
    let Some(installed) = installed else {
        return InstalledBuild::Foreign;
    };
    let fork = |version: &str| VersionInfo::from_version_string(version).fork;
    let theirs = fork(installed);
    if theirs.is_none() || theirs != fork(ours) {
        return InstalledBuild::Foreign;
    }
    if version_is_a_release_candidate(installed) {
        return InstalledBuild::Candidate;
    }
    InstalledBuild::Pin
}

/// Whether the watchdog looks any further at restarting a session onto the pin: the config allows
/// it, the running server is PROVEN to be another build than the pin, the pin's own
/// [`SERVER_UNCHANGED`] does not declare that server the same as its own (`need`, from
/// [`restart_need`]), and no restart has already been tried for this pin. Only `Different` counts:
/// "cannot tell" never restarts a session, though [`restart_need`] reads it as needed.
pub fn upgrade_restart_wanted(
    mode: crate::session_service::UpgradeRestarts,
    build: BuildMatch,
    need: &RestartNeed,
    already_tried: bool,
) -> bool {
    mode != crate::session_service::UpgradeRestarts::Never
        && build == BuildMatch::Different
        && matches!(need, RestartNeed::Needed(_))
        && !already_tried
}

/// fork addition: whether this watchdog tick decides an upgrade restart at all. Not on the tick
/// that saw a new installed build: that tick may have written the pin, and then this process is
/// the OLD build, whose `VERSION` and [`SERVER_UNCHANGED`] are stale. The next tick execs the new
/// pin and decides with the new build's own mark. Not when this process is no longer the pin's
/// file either, for the same reason.
pub fn upgrade_restart_decided_now(saw_a_new_installed_build: bool, still_the_pin: bool) -> bool {
    !saw_a_new_installed_build && still_the_pin
}

/// The gate itself: no attached client, and an answer that no agent is working. A question the
/// session did not answer is `None`, and `None` never restarts - unlike `session restart`, which
/// nobody typed here.
pub fn upgrade_restart_allowed(clients: Option<usize>, busy_agents: Option<usize>) -> bool {
    clients == Some(0) && busy_agents == Some(0)
}

/// fork addition: the gate `upgrade_restarts "idle"` adds for a session with clients attached:
/// every client answered how long its person has gone without a key, a click or a scroll, and each
/// has gone `idle_for` or longer. A client that did not answer (`None`: a server from before the
/// field) is not idle, so a session on an older server is never restarted with a client attached.
/// No client at all is the clientless gate's business, not this one's.
pub fn clients_idle_for(idle_s: &[Option<u64>], idle_for: std::time::Duration) -> bool {
    !idle_s.is_empty()
        && idle_s
            .iter()
            .all(|idle| idle.is_some_and(|idle| idle >= idle_for.as_secs()))
}

/// fork addition: the marker a restart leaves beside the up lock while it tears a session down and
/// brings it back, so a client the teardown sends away knows to wait and reattach. Holds the
/// epoch seconds it was written at.
pub fn restart_marker_path(name: &str) -> PathBuf {
    crate::consts::ZELLIJ_SOCK_DIR.join(format!(".{}.restarting", name))
}

/// How long a restart marker counts. A restart's teardown and restore take well under this; a
/// marker older than it belongs to a restart that died.
pub const RESTART_MARKER_TTL: std::time::Duration = std::time::Duration::from_secs(180);

/// Write the restart marker for `name`. Best effort: without it, clients exit as before.
pub fn write_restart_marker(name: &str) {
    let path = restart_marker_path(name);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let _ = std::fs::write(path, format!("{}\n", now));
}

pub fn clear_restart_marker(name: &str) {
    let _ = std::fs::remove_file(restart_marker_path(name));
}

/// Whether a marker written at `written_s` (its contents) still counts at `now_s`.
pub fn restart_marker_is_live(contents: &str, now_s: u64) -> bool {
    contents
        .trim()
        .parse::<u64>()
        .is_ok_and(|written| now_s.saturating_sub(written) <= RESTART_MARKER_TTL.as_secs())
}

/// Whether a restart of `name` is in progress now, by its marker.
pub fn restart_in_progress(name: &str) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    std::fs::read_to_string(restart_marker_path(name))
        .is_ok_and(|contents| restart_marker_is_live(&contents, now))
}

/// fork addition: whether a session the watchdog first found clientless at `since_s` (seconds
/// since the epoch) has been so for `dwell` at `now_s`: `session_service {
/// upgrade_restart_clientless_for }`. Zero is always met, so the default restarts at the first
/// clientless tick as before; a dwell with nothing recorded yet is not met.
pub fn clientless_dwell_met(since_s: Option<u64>, now_s: u64, dwell: std::time::Duration) -> bool {
    dwell.is_zero() || since_s.is_some_and(|since| now_s.saturating_sub(since) >= dwell.as_secs())
}

/// Whether one of Claude Code's per-process records (`<sessions dir>/<pid>.json`) says the claude
/// running session `session_id` is still at work: `busy` mid-turn, or `shell`, a turn that ended
/// while background shells or subagents still run. Its `OSC 7501` report can read `done` over
/// background work the report does not count, and a teardown kills that work too.
pub fn claude_record_says_working(record: &serde_json::Value, session_id: &str) -> bool {
    record.get("sessionId").and_then(|id| id.as_str()) == Some(session_id)
        && matches!(
            record.get("status").and_then(|status| status.as_str()),
            Some("busy") | Some("shell")
        )
}

/// Where Claude Code keeps those records: `$CLAUDE_CONFIG_DIR/sessions`, or `~/.claude/sessions`.
/// The same rule the server's agent detection reads them by.
pub fn claude_sessions_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("ZELLIJ_CLAUDE_SESSIONS_DIR").filter(|dir| !dir.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => Some(PathBuf::from(dir).join("sessions")),
        None => std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| PathBuf::from(home).join(".claude").join("sessions")),
    }
}

#[cfg(all(test, unix))]
mod upgrade_tests {
    use super::*;
    use crate::session_service::UpgradeRestarts;

    #[test]
    fn the_installed_build_skips_the_pin_directory_and_the_pin_itself() {
        let root = tempfile::tempdir().unwrap();
        let pin_dir = root.path().join("pin");
        let installed_dir = root.path().join("installed");
        let other_dir = root.path().join("other");
        for dir in [&pin_dir, &installed_dir, &other_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let pin = pin_dir.join("zellij");
        std::fs::write(&pin, b"pin").unwrap();
        let installed = installed_dir.join("zellij");
        std::fs::write(&installed, b"new").unwrap();
        // the unit's PATH leads with the pin directory; a directory with no zellij is passed over
        let dirs = vec![pin_dir.clone(), other_dir.clone(), installed_dir.clone()];
        assert_eq!(
            installed_build_on_path(&pin, &dirs),
            Some(installed.clone())
        );
        // nothing outside the pin directory
        assert_eq!(installed_build_on_path(&pin, &[pin_dir.clone()]), None);
        // a relative entry is never trusted
        assert_eq!(
            installed_build_on_path(&pin, &[PathBuf::from("installed")]),
            None
        );
        // the first zellij outside the pin directory is the pin under another name: no source
        std::os::unix::fs::symlink(&pin, other_dir.join("zellij")).unwrap();
        assert_eq!(installed_build_on_path(&pin, &dirs), None);
    }

    #[test]
    fn the_pin_was_made_from_a_source_until_the_source_changes() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("zellij-installed");
        let pin = root.path().join("pin").join("zellij");
        std::fs::write(&source, vec![7u8; 4096]).unwrap();
        // nothing recorded yet
        assert!(!pin_was_made_from(&source, &pin));
        install_pinned_exe(&source, &pin).unwrap();
        assert!(pin_was_made_from(&source, &pin));
        let before = file_fingerprint(&source).unwrap();
        // an upgrade is a new file at the installed path
        std::fs::remove_file(&source).unwrap();
        std::fs::write(&source, vec![8u8; 8192]).unwrap();
        assert_ne!(file_fingerprint(&source).unwrap(), before);
        assert!(!pin_was_made_from(&source, &pin));
    }

    #[test]
    fn the_version_is_the_first_line_of_version_output() {
        assert_eq!(
            version_from_version_output("zellij 0.46.0-nkmk.43\nupstream v0.46.0 @ aedee21cb\n")
                .as_deref(),
            Some("0.46.0-nkmk.43")
        );
        assert_eq!(
            version_from_version_output("zellij 0.44.1\n").as_deref(),
            Some("0.44.1")
        );
        for garbage in ["", "something else 1.0", "zellij \n"] {
            assert_eq!(version_from_version_output(garbage), None, "{:?}", garbage);
        }
    }

    #[test]
    fn only_a_release_of_the_same_fork_becomes_the_pin() {
        let ours = "0.46.0-nkmk.43";
        assert_eq!(
            installed_build_verdict(ours, Some("0.46.0-nkmk.44")),
            InstalledBuild::Pin
        );
        // a different upstream base of the same fork is still the fork
        assert_eq!(
            installed_build_verdict(ours, Some("0.47.0-nkmk.1")),
            InstalledBuild::Pin
        );
        assert_eq!(
            installed_build_verdict(ours, Some("0.46.0-nkmk.44-rc.1")),
            InstalledBuild::Candidate
        );
        // stock zellij, another fork, or no version at all
        for installed in [Some("0.46.0"), Some("0.46.0-other.3"), None] {
            assert_eq!(
                installed_build_verdict(ours, installed),
                InstalledBuild::Foreign,
                "{:?}",
                installed
            );
        }
    }

    #[test]
    fn a_restart_is_wanted_only_for_a_proven_mismatch_not_yet_tried() {
        use BuildMatch::*;
        let on = UpgradeRestarts::Clientless;
        let needed = RestartNeed::Needed("the server changed".to_owned());
        assert!(upgrade_restart_wanted(on, Different, &needed, false));
        assert!(!upgrade_restart_wanted(on, Different, &needed, true));
        assert!(!upgrade_restart_wanted(on, Same, &needed, false));
        // `restart_need` reads "cannot tell" as needed; the watchdog still never restarts on it
        assert!(!upgrade_restart_wanted(on, Unknown, &needed, false));
        assert!(!upgrade_restart_wanted(
            UpgradeRestarts::Never,
            Different,
            &needed,
            false
        ));
        assert!(upgrade_restart_wanted(
            UpgradeRestarts::Idle,
            Different,
            &needed,
            false
        ));
    }

    #[test]
    fn idle_restarts_only_when_every_client_has_been_idle_long_enough() {
        let idle_for = std::time::Duration::from_secs(30 * 60);
        // every client quiet past the span
        assert!(clients_idle_for(&[Some(1800), Some(4000)], idle_for));
        // one person typed within it
        assert!(!clients_idle_for(&[Some(1800), Some(60)], idle_for));
        // a server from before the field answers nothing: never idle
        assert!(!clients_idle_for(&[None], idle_for));
        assert!(!clients_idle_for(&[Some(4000), None], idle_for));
        // no client is the clientless gate's case
        assert!(!clients_idle_for(&[], idle_for));
    }

    #[test]
    fn a_restart_marker_counts_only_while_fresh() {
        assert!(restart_marker_is_live("1000\n", 1000));
        assert!(restart_marker_is_live(
            "1000",
            1000 + RESTART_MARKER_TTL.as_secs()
        ));
        assert!(!restart_marker_is_live(
            "1000",
            1001 + RESTART_MARKER_TTL.as_secs()
        ));
        assert!(!restart_marker_is_live("", 1000));
        assert!(!restart_marker_is_live("not a time", 1000));
    }

    /// The mark of the pin decides between a proven mismatch that needs a restart and one that
    /// does not, through the same `restart_need` that `session status` and `ls --json` read.
    #[test]
    fn a_server_the_pin_declares_unchanged_is_not_restarted() {
        const MARK: ServerUnchanged = ServerUnchanged {
            declared_for: "0.46.0-nkmk.8",
            same_server_as: &["0.46.0-nkmk.7"],
        };
        let on = UpgradeRestarts::Clientless;
        let wanted = |running: Option<&str>, build: BuildMatch| {
            let need = restart_need("0.46.0-nkmk.8", &MARK, running, build);
            upgrade_restart_wanted(on, build, &need, false)
        };
        // the same server, declared: no restart
        assert!(!wanted(Some("0.46.0-nkmk.7"), BuildMatch::Different));
        // a changed server: a restart
        assert!(wanted(Some("0.46.0-nkmk.6"), BuildMatch::Different));
        // a server whose version is not known: a restart, as before the mark was read
        assert!(wanted(None, BuildMatch::Different));
        // a mark left from the release before is no statement
        let stale = |running: Option<&str>| {
            let need = restart_need("0.46.0-nkmk.9", &MARK, running, BuildMatch::Different);
            upgrade_restart_wanted(on, BuildMatch::Different, &need, false)
        };
        assert!(stale(Some("0.46.0-nkmk.7")));
    }

    /// An upgrade from a build whose server changed onto one that declares it unchanged. The tick
    /// that refreshes the pin runs the old build, whose mark knows nothing of the new one and reads
    /// "needed". It decides nothing. The next tick runs the new pin, and its mark says "not needed".
    #[test]
    fn the_tick_that_refreshes_the_pin_leaves_the_decision_to_the_next() {
        const OLD: ServerUnchanged = ServerUnchanged {
            declared_for: "0.46.0-nkmk.7",
            same_server_as: &[],
        };
        const NEW: ServerUnchanged = ServerUnchanged {
            declared_for: "0.46.0-nkmk.8",
            same_server_as: &["0.46.0-nkmk.7"],
        };
        let on = UpgradeRestarts::Clientless;
        let running = Some("0.46.0-nkmk.7");
        let restarts = |ours: &str, mark: &ServerUnchanged, saw_new: bool, still_pin: bool| {
            let need = restart_need(ours, mark, running, BuildMatch::Different);
            upgrade_restart_decided_now(saw_new, still_pin)
                && upgrade_restart_wanted(on, BuildMatch::Different, &need, false)
        };
        // the old build's mark, read for the new build's version, says "needed": the stale-mark
        // trap (read for its own version it says "not needed", a reinstall)
        assert!(matches!(
            restart_need("0.46.0-nkmk.8", &OLD, running, BuildMatch::Different),
            RestartNeed::Needed(_)
        ));
        // tick 1, the old build, which just wrote the pin: no decision
        assert!(!restarts("0.46.0-nkmk.7", &OLD, true, true));
        // the same tick on Linux, where the old process's file now reads "(deleted)"
        assert!(!restarts("0.46.0-nkmk.7", &OLD, true, false));
        // tick 2, the new pin: its mark declares the running server the same
        assert!(!restarts("0.46.0-nkmk.8", &NEW, false, true));
        // and a new pin that changed the server restarts on tick 2, not before
        let changed = ServerUnchanged {
            declared_for: "0.46.0-nkmk.8",
            same_server_as: &[],
        };
        assert!(!restarts("0.46.0-nkmk.8", &changed, true, true));
        assert!(restarts("0.46.0-nkmk.8", &changed, false, true));
    }

    fn identity(path: &str, file_id: (u64, u64), build_id: &[u8]) -> ExecutableIdentity {
        ExecutableIdentity {
            path: PathBuf::from(path),
            file_id: Some(file_id),
            build_id: Some(build_id.to_vec()),
            size: Some(41_000_000),
            replaced: false,
        }
    }

    /// The macOS as-is refresh: the server's path now holds the new pin, with an mtime older than
    /// the server's socket, so the identity read off the path is the pin's own. The server's
    /// stamp names the old version, and that is what tells them apart.
    #[test]
    fn a_stamp_naming_another_version_overrules_a_same_read_off_the_path() {
        let pin = identity("/pin/zellij", (9, 2), b"new");
        let read_off_the_path = pin.clone();
        assert_eq!(
            compare_builds(Some(&pin), Some(&read_off_the_path)),
            BuildMatch::Same,
            "the trap: the replaced file compares as the pin itself"
        );
        let running = as_the_stamp_says(
            read_off_the_path.clone(),
            Some(&pin),
            "0.46.0-nkmk.8",
            Some("0.46.0-nkmk.7"),
        );
        assert!(running.replaced);
        assert_eq!(running.build_id, None, "nothing read off the wrong file");
        assert_eq!(
            compare_builds(Some(&pin), Some(&running)),
            BuildMatch::Different
        );
        // and the restart decision then reads the mark for the stamped version
        let need = restart_need(
            "0.46.0-nkmk.8",
            &ServerUnchanged {
                declared_for: "0.46.0-nkmk.8",
                same_server_as: &[],
            },
            Some("0.46.0-nkmk.7"),
            BuildMatch::Different,
        );
        assert!(upgrade_restart_wanted(
            UpgradeRestarts::Clientless,
            BuildMatch::Different,
            &need,
            false
        ));
    }

    #[test]
    fn a_stamp_that_agrees_or_is_missing_leaves_the_identity_as_read() {
        let pin = identity("/pin/zellij", (9, 2), b"new");
        let same = pin.clone();
        // the server stamped our version: it runs this build
        assert_eq!(
            as_the_stamp_says(
                same.clone(),
                Some(&pin),
                "0.46.0-nkmk.8",
                Some("0.46.0-nkmk.8")
            ),
            same
        );
        // no stamp (a server older than the stamp): only the file can say
        assert_eq!(
            as_the_stamp_says(same.clone(), Some(&pin), "0.46.0-nkmk.8", None),
            same
        );
        // a proven other build stays as read: the stamp only overrules a `Same`
        let other = identity("/pin/zellij", (9, 1), b"old");
        assert_eq!(
            as_the_stamp_says(
                other.clone(),
                Some(&pin),
                "0.46.0-nkmk.8",
                Some("0.46.0-nkmk.7")
            ),
            other
        );
        // with nothing to compare against, nothing is overruled
        assert_eq!(
            as_the_stamp_says(same.clone(), None, "0.46.0-nkmk.8", Some("0.46.0-nkmk.7")),
            same
        );
    }

    #[test]
    fn a_session_with_a_client_or_a_working_agent_is_never_restarted() {
        assert!(upgrade_restart_allowed(Some(0), Some(0)));
        assert!(!upgrade_restart_allowed(Some(1), Some(0)));
        assert!(!upgrade_restart_allowed(Some(0), Some(1)));
        // no answer is no restart
        assert!(!upgrade_restart_allowed(None, Some(0)));
        assert!(!upgrade_restart_allowed(Some(0), None));
    }

    #[test]
    fn the_clientless_dwell_is_met_only_after_its_span_and_zero_at_once() {
        use std::time::Duration;
        let dwell = Duration::from_secs(900);
        // zero is the old rule: the first clientless tick
        assert!(clientless_dwell_met(None, 1_000, Duration::ZERO));
        // nothing recorded yet: the tick that records it does not restart
        assert!(!clientless_dwell_met(None, 1_000, dwell));
        assert!(!clientless_dwell_met(Some(1_000), 1_899, dwell));
        assert!(clientless_dwell_met(Some(1_000), 1_900, dwell));
        // a clock that went back never meets it early
        assert!(!clientless_dwell_met(Some(2_000), 1_000, dwell));
    }

    #[test]
    fn a_claude_record_saying_shell_or_busy_counts_as_working() {
        let record =
            |status: &str| serde_json::json!({"pid": 10, "sessionId": "abc", "status": status});
        assert!(claude_record_says_working(&record("busy"), "abc"));
        assert!(claude_record_says_working(&record("shell"), "abc"));
        assert!(!claude_record_says_working(&record("idle"), "abc"));
        assert!(!claude_record_says_working(&record("waiting"), "abc"));
        // another session's record says nothing about this one
        assert!(!claude_record_says_working(&record("busy"), "xyz"));
        assert!(!claude_record_says_working(
            &serde_json::json!({"sessionId": "abc"}),
            "abc"
        ));
    }
}
