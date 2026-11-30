//! Init-system units that keep a session up.
//!
//! A generated unit is a DUMB SCHEDULER: it names the binary, the session, and when to try. It
//! holds no opinion about the environment, because every opinion a launcher held about the
//! environment was eventually wrong in a way nothing could see - a session born under a launchd
//! `TMPDIR` or a stale `ZELLIJ_SOCKET_DIR` is not a misplaced session but an invisible one. The
//! binary resolves its own socket directory and asserts the result, so there is nothing left for a
//! unit file to get right.
//!
//! The division is: supervision (when to run, what to do about failure) belongs to the init
//! system, session correctness belongs to `zellij session up`.
//!
//! Installing a unit is part of the same job, so it lives here too: `zellij session
//! enable|disable|status` writes the file this module renders, hands it to the init system, and
//! takes it back again. The removal half is the half worth having - a launchd job outlives the
//! plist that created it, so deleting the file by hand leaves a job still running from a
//! definition that is gone.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The init systems `zellij setup --generate-service` can write for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind {
    Systemd,
    Launchd,
}

impl ServiceKind {
    pub fn from_name(name: &str) -> Option<ServiceKind> {
        match name.to_lowercase().as_str() {
            "systemd" => Some(ServiceKind::Systemd),
            "launchd" => Some(ServiceKind::Launchd),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            ServiceKind::Systemd => "systemd (user)",
            ServiceKind::Launchd => "launchd (user)",
        }
    }
}

/// Which binary path a unit should exec, and how it was arrived at.
///
/// Neither init system looks anything up on PATH, so the unit needs an absolute path - and WHICH
/// absolute path matters more than it looks. `current_exe` resolves symlinks, and a package manager
/// that installs into a versioned prefix keeps the stable name on PATH as a symlink into the
/// version currently installed. Writing the resolved path into a unit therefore writes down a
/// directory that the next upgrade deletes, and the agent stops working with nothing to show for
/// it. On macOS it is worse than a broken path: permission grants are recorded against the binary
/// launchd started, so a version in the path means the identity changes at every upgrade and the
/// grants stop applying to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceExe {
    /// A path the user named. Only they know when their installation is unusual.
    Given(PathBuf),
    /// The pinned copy asked for by `pin_exe` - a path zellij owns and keeps a build at.
    Pinned(PathBuf),
    /// A name on PATH that resolves to this binary - the stable half of a versioned install.
    Stable(PathBuf),
    /// The resolved path of the running binary, nothing steadier having been found.
    Resolved(PathBuf),
}

impl ServiceExe {
    pub fn path(&self) -> &Path {
        match self {
            ServiceExe::Given(path)
            | ServiceExe::Pinned(path)
            | ServiceExe::Stable(path)
            | ServiceExe::Resolved(path) => path,
        }
    }
}

/// Pick the path to write into a unit: what the user said, else the pinned copy, else the stable
/// name that leads here, else where this binary actually is.
///
/// `--exe` comes first because it was typed for this one command, over a config that describes
/// every command. The pinned path comes next and beats the stable name deliberately: a package
/// manager's stable name is a symlink, and a symlink holds no macOS permission grant of its own -
/// the grant is recorded against the file it resolves to, which is the versioned path the next
/// upgrade deletes. The pinned copy is a real file at a path zellij owns, so the grant outlives
/// the upgrade.
///
/// A PATH entry counts only if it resolves to the SAME file as the running binary - another
/// zellij, further along the same PATH, is a different program and a unit that execs it is a unit
/// that keeps the wrong version alive.
///
/// **The name on PATH does not have to match.** Probing `<dir>/zellij` alone was enough only while
/// the binary being installed was the one `zellij` on PATH leads to. Two builds on one machine
/// break that: with a stock `zellij` linked, `<dir>/zellij` is somebody else's file, the probe
/// fails, and the unit gets the versioned path of this build - which the next upgrade deletes. The
/// stable name was sitting on PATH the whole time under another spelling. So a failed same-name
/// probe is followed by a search of the same directories for ANY entry that resolves here, in PATH
/// order and then alphabetically, which is a stable answer rather than whatever `read_dir` returns
/// first. The scan is paid for only in the case that used to give the wrong answer.
pub fn resolve_service_exe(
    explicit: Option<PathBuf>,
    pinned: Option<PathBuf>,
    current_exe: &Path,
    path_dirs: &[PathBuf],
) -> ServiceExe {
    if let Some(explicit) = explicit {
        return ServiceExe::Given(explicit);
    }
    if let Some(pinned) = pinned {
        return ServiceExe::Pinned(pinned);
    }
    let resolved = current_exe
        .canonicalize()
        .unwrap_or_else(|_| current_exe.to_path_buf());
    let name = resolved.file_name().unwrap_or_else(|| "zellij".as_ref());
    for dir in path_dirs {
        let candidate = dir.join(name);
        if candidate.canonicalize().ok().as_deref() == Some(resolved.as_path()) {
            return ServiceExe::Stable(candidate);
        }
    }
    for dir in path_dirs {
        if let Some(candidate) = path_entry_leading_to(dir, &resolved) {
            return ServiceExe::Stable(candidate);
        }
    }
    ServiceExe::Resolved(resolved)
}

/// The alphabetically first entry of `dir` that resolves to `resolved`, whatever it is called.
///
/// Alphabetical rather than `read_dir` order so that a machine with both `zellij-nkmk` and a `zj`
/// beside it writes the same unit every time. A directory that cannot be read is simply not a
/// directory this binary is on.
fn path_entry_leading_to(dir: &Path, resolved: &Path) -> Option<PathBuf> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|name| dir.join(name))
        .find(|entry| entry.canonicalize().ok().as_deref() == Some(resolved))
}

/// The directories of the PATH variable, in the order they are searched.
pub fn path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default()
}

/// What `pin_exe` in the config asks for: a build of zellij kept at a path zellij owns, which the
/// generated unit then names.
///
/// The point is a path that does not change when the package does. A package manager installs each
/// release into its own versioned directory, so every upgrade moves the binary - and on macOS the
/// permission grants a user gave the last one were recorded against the path it sat at, so they do
/// not follow it. Measured on one machine: a real file at a fixed path keeps its grant when a
/// different build is written over it, and a SYMLINK never holds a grant at all, because macOS
/// resolves it and records the target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PinnedExe {
    /// `pin_exe true` - the platform's canonical per-user data directory.
    Canonical,
    /// `pin_exe "<path>"` - a path the user named, for an install this cannot guess at.
    At(PathBuf),
}

impl PinnedExe {
    /// Where the copy goes, or why this machine cannot say.
    pub fn path(&self) -> Result<PathBuf, String> {
        match self {
            PinnedExe::At(path) => Ok(path.clone()),
            PinnedExe::Canonical => canonical_pinned_exe(),
        }
    }
}

/// The platform-canonical place for a program's own copy of a file: `~/Library/Application
/// Support/zellij/bin/zellij` on macOS, `$XDG_DATA_HOME/zellij/bin/zellij` on Linux.
///
/// DELIBERATELY not zellij's own `consts.rs` paths. Those are derived from `XDG_*` as zellij
/// configures itself, and a machine with unusual values would pin the binary somewhere no other
/// machine has. What is wanted here is the ordinary per-user data directory of the platform, which
/// is what `directories` reports.
pub fn canonical_pinned_exe() -> Result<PathBuf, String> {
    let dirs = directories::BaseDirs::new()
        .ok_or_else(|| "cannot find the home directory to pin the binary in".to_owned())?;
    Ok(dirs.data_dir().join("zellij").join("bin").join("zellij"))
}

/// The path the config's `pin_exe` names, for the callers that only want the answer.
///
/// A machine that cannot say where its own data directory is gets a warning and no pin, rather than
/// a refused command: the pin makes an upgrade keep its permission grants, and failing the whole of
/// `session enable` over it would be a poor trade.
pub fn configured_pinned_exe(extras: Option<&SessionServiceOptions>) -> Option<PathBuf> {
    match extras?.pinned_exe()? {
        Ok(path) => Some(path),
        Err(reason) => {
            eprintln!("warning: `pin_exe` is set, but {}", reason);
            None
        },
    }
}

/// [`SessionServiceOptions::restart_via_launchd`] for a caller that may have no `session_service`
/// block at all, which is the ordinary case.
pub fn configured_restart_via_launchd(extras: Option<&SessionServiceOptions>) -> bool {
    extras
        .map(|extras| extras.restart_via_launchd())
        .unwrap_or(true)
}

/// The binary an interactive launch should start the SERVER from, when `pin_exe` asks for one.
///
/// `pin_exe` was built for the generated service unit, and for a while that was the only thing it
/// covered - so a session started by TYPING `zellij` ran a server from wherever the package manager
/// had put the binary this week. On macOS that is the whole problem the pin exists to solve: TCC
/// records a grant against a file, a package manager installs each release in its own versioned
/// directory, and a server at a versioned path is a client the system has never seen before. Full
/// Disk Access was therefore re-granted after every upgrade for every session not started by the
/// launcher.
///
/// The SERVER is the process that matters - it owns the panes and opens the files, and the client
/// that spawned it is gone from TCC's point of view - so only the server is redirected. What the
/// user typed keeps running as the client, and `zellij --version` still answers for the binary on
/// PATH.
///
/// Returns `None` whenever the current binary should be used, which is every case that is not a
/// pinned copy holding THIS build: no `pin_exe`, already running from the pinned path, or a copy
/// that could not be brought up to date. That last one matters more than it looks - a pinned copy
/// of a different build is a server that would not speak to its client, so the fallback is not a
/// nicety, it is the only correct answer.
///
/// **The refresh is [`install_pinned_exe`](crate::session_lifecycle::install_pinned_exe)'s to
/// decide, not this function's, and that is the whole point.** This is the second caller of the
/// pin's writer, and it is the one that was forgotten when the "do not copy over a signature" rule
/// was written into the OTHER caller: an interactive launch then replaced an Apple Development
/// signature with an ad-hoc copy on the next keystroke, while the first caller's refusal was still
/// on the screen. The rule now lives at the write, so this reads as an ordinary copy and cannot
/// get it wrong.
///
/// One case is deliberate and worth naming: when the writer keeps a signed pin it could not
/// refresh, the path returned holds the PREVIOUS build. This starts the older server on purpose -
/// it keeps its macOS grants, and the socket is scoped by contract version rather than by version
/// string, so a client one build ahead still speaks to it. A new build with no grants would be a
/// session that cannot read the user's files until somebody clicks through a dialog.
/// Whether an interactive launch may serve the session from the configured pin.
///
/// It may not when the installed launcher runs something else. That is [`PinState::Mismatch`], and
/// it is the state `session up` reports as "Nothing was copied" - a pin nothing has been pointed at
/// yet. Serving from it anyway puts the two creators of one session on two different paths, which
/// is the churn `pin_exe` exists to end, and makes the message that has just been printed false.
///
/// A launcher that runs the pin, and no launcher at all, both leave the pin the right answer.
fn pin_applies_to_interactive_launch(pinned: &Path, installed_exe: Option<&str>) -> bool {
    !matches!(pin_state(pinned, installed_exe), PinState::Mismatch { .. })
}

/// A pin the installed launcher does not run is INERT, and `session` names which launcher to ask.
/// `session up` already says so in as many words - "Nothing was copied: what `session up` keeps
/// current is the binary the launcher actually runs" - and this used to copy 40 MB to that pin and
/// serve the session from it on the very next line, in the same process. The operator was told the
/// pin was doing nothing while it was the thing running, and `session up` and `session status`
/// described the machine differently. `None` for the session - a brand-new auto-named one - has no
/// launcher to disagree with, so the pin applies as before.
#[cfg(unix)]
pub fn server_exe_for_interactive_launch(
    extras: Option<&SessionServiceOptions>,
    session: Option<&str>,
) -> Option<PathBuf> {
    use crate::session_lifecycle::{install_pinned_exe, PinOutcome};

    let pinned = configured_pinned_exe(extras)?;
    #[cfg(any(target_os = "linux", target_os = "macos", all(unix, test)))]
    if let Some(session) = session {
        if !pin_applies_to_interactive_launch(&pinned, installed_session_exe(session).as_deref()) {
            return None;
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", all(unix, test))))]
    let _ = session;
    let current_exe = std::env::current_exe().ok()?;
    // fork addition: a watchdog `up` that has just refreshed the pin it runs from sees its own
    // file as "<pin> (deleted)" on Linux. That process is still the pin's, and the pin now holds
    // the newer build it is about to restart the session onto.
    let replaced_pin = current_exe
        .to_str()
        .and_then(|path| path.strip_suffix(" (deleted)"))
        .map_or(false, |path| same_exe_path(Path::new(path), &pinned));
    if replaced_pin || same_exe_path(&current_exe, &pinned) {
        return None;
    }
    match install_pinned_exe(&current_exe, &pinned) {
        // a candidate proves itself and leaves the pin alone, so the server is this binary. Serving
        // from the pin instead would start the PREVIOUS build under an operator who is holding a
        // candidate and watching for its behaviour - a proof of the wrong thing, silently. The
        // writer has already said the pin was not touched.
        Ok(PinOutcome::Candidate(_)) => None,
        Ok(outcome) => Some(outcome.path().to_path_buf()),
        Err(reason) => {
            // the ordinary cause is a pin directory this user cannot write; a server executing the
            // copy no longer blocks it, because the refresh renames rather than writing in place
            eprintln!(
                "warning: `pin_exe` is set, but the pinned copy could not be brought up to date, \
                 so this session's server runs from {}: {}",
                current_exe.display(),
                reason
            );
            None
        },
    }
}

/// The launchd label of the agent that keeps `session` up.
///
/// One label per session name, because one label is one job: a fixed label would mean the second
/// session's plist replaced the first one's, and `zellij session up` would have no way to ask
/// launchd for the job that belongs to the name it was given.
pub fn launchd_label(session: &str) -> String {
    format!("dev.zellij.session.{}", session)
}

/// An installed job, reduced to the two things that identify it: the name the init system knows it
/// by, and the command it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledJob {
    /// The launchd label, or the systemd unit name.
    pub name: String,
    /// The file it was read from.
    pub path: PathBuf,
    /// The arguments it execs.
    pub exec: Vec<String>,
}

/// An installed systemd timer, reduced to its name, its file, and the service it starts.
///
/// A timer cannot be identified the way a service is: it runs nothing, so there is no `session up`
/// in it to match. What it has is a pointer - `Unit=` - at the service that does the work, so a
/// timer is found through the service already found by behaviour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledTimer {
    /// The systemd unit name, e.g. `my-session.timer`.
    pub name: String,
    /// The file it was read from.
    pub path: PathBuf,
    /// The unit it starts, with systemd's implicit default already applied.
    pub starts: String,
}

/// The unit a timer starts: its `Unit=`, else the systemd default of the same basename with
/// `.service`.
///
/// The default is not an edge case. `Unit=` is optional and a hand-written timer very often omits
/// it, precisely because the pair was named to make the default do the work.
pub fn timer_target(unit_file: &str, timer_name: &str) -> String {
    if let Some(unit) = unit_directive(unit_file) {
        return unit;
    }
    let basename = timer_name.strip_suffix(".timer").unwrap_or(timer_name);
    format!("{}.service", basename)
}

/// The `Unit=` directive of a timer file.
///
/// Read the way [`parse_unit_exec_start`] reads `ExecStart`: a commented-out line is not a
/// directive, and a key is the whole of what is left of the `=`. `Unit=` is a `[Timer]` key and no
/// other section of a timer file defines one, so the section headers need not be tracked to tell
/// this key from another of the same name.
fn unit_directive(unit_file: &str) -> Option<String> {
    for line in unit_file.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "Unit" {
            continue;
        }
        let value = value.trim();
        if value.is_empty() {
            // an empty assignment resets the directive, which leaves the default in force
            return None;
        }
        return Some(value.to_owned());
    }
    None
}

/// The timer that starts `service`, whatever the timer is called.
///
/// The first by name where several point at the same service: arbitrary, but stable between runs,
/// and every one of them arms the same watchdog.
pub fn find_service_timer<'a>(
    timers: &'a [InstalledTimer],
    service: &str,
) -> Option<&'a InstalledTimer> {
    let mut matched: Vec<&InstalledTimer> = timers
        .iter()
        .filter(|timer| timer.starts == service)
        .collect();
    matched.sort_by(|one, other| one.name.cmp(&other.name));
    matched.first().copied()
}

/// Which installed job keeps a session up, judged by what it RUNS and not by what it is called.
///
/// [`launchd_label`] and [`systemd_service_name`] are this build's naming convention and nobody
/// else's. A job installed by hand, by an earlier build, or by a dotfiles repository older than
/// these commands does the same work under whatever name its author chose, and a lookup by the
/// derived name calls it absent. That is worse than a cosmetic miss: the macOS domain guard exists
/// to stop a permanently crippled session being created, and a guard that cannot see the job falls
/// through to creating one - for everybody whose agent it did not install itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionJob<'a> {
    /// Nothing installed runs `session up` for this session.
    NotInstalled,
    /// A job runs it, under the name this build would have installed.
    Installed(&'a InstalledJob),
    /// A job runs it under another name. It is still the job; the caller is to say which.
    InstalledAs(&'a InstalledJob),
    /// Several run it and none carries this build's name. All of them are carried, so that the one
    /// chosen from them is not chosen silently.
    Ambiguous(Vec<&'a InstalledJob>),
}

impl<'a> SessionJob<'a> {
    /// The job to act on, where there is one.
    ///
    /// With several it is the first by name: arbitrary, but stable between runs. Every one of them
    /// runs the same command, so any of them does the work - what matters is that the caller names
    /// the others rather than pretending there was nothing to choose.
    pub fn job(&self) -> Option<&'a InstalledJob> {
        match self {
            SessionJob::NotInstalled => None,
            SessionJob::Installed(job) | SessionJob::InstalledAs(job) => Some(job),
            SessionJob::Ambiguous(jobs) => jobs.first().copied(),
        }
    }

    /// The job found under a name this build would not have written, where that is what happened.
    pub fn renamed(&self) -> Option<&'a InstalledJob> {
        match self {
            SessionJob::NotInstalled | SessionJob::Installed(_) => None,
            _ => self.job(),
        }
    }

    /// Every job that runs the command, under a name this build would not have written.
    pub fn renamed_jobs(&self) -> Vec<&'a InstalledJob> {
        match self {
            SessionJob::NotInstalled | SessionJob::Installed(_) => Vec::new(),
            SessionJob::InstalledAs(job) => vec![job],
            SessionJob::Ambiguous(jobs) => jobs.clone(),
        }
    }
}

/// Find the job that keeps `session` up among `jobs`, preferring the one named `derived_name`.
///
/// The exact name wins when it is there, so an install this build wrote is never reported as an
/// oddity, and the ambiguity that remains is real ambiguity.
pub fn find_session_job<'a>(
    jobs: &'a [InstalledJob],
    session: &str,
    derived_name: &str,
) -> SessionJob<'a> {
    let mut matched: Vec<&InstalledJob> = jobs
        .iter()
        .filter(|job| session_up_target(&job.exec) == Some(session))
        .collect();
    if let Some(exact) = matched.iter().copied().find(|job| job.name == derived_name) {
        return SessionJob::Installed(exact);
    }
    matched.sort_by(|one, other| one.name.cmp(&other.name));
    match matched.len() {
        0 => SessionJob::NotInstalled,
        1 => SessionJob::InstalledAs(matched[0]),
        _ => SessionJob::Ambiguous(matched),
    }
}

/// Options of `session up` that take a value, so that the value is not read as the session name.
const SESSION_UP_VALUE_FLAGS: &[&str] = &["--restore"];

/// The session a command line brings up, if that is what it does.
///
/// argv[0] is not looked at. A unit may exec zellij directly or hand it to a wrapper - a launcher,
/// an environment shim, a scheduling helper - with the zellij path several arguments in, and the
/// binary itself need not be called "zellij": a renamed or symlinked build is the same program.
/// What identifies the job is the subcommand it runs, so that is what is matched.
///
/// Two passes, because the subcommand is not always two arguments of the job's own argv. The
/// commonest hand-written agent runs a shell - `["/bin/sh", "-c", "exec zellij session up
/// my-session"]` - and there the whole command line is ONE argument, which is exactly the
/// population this scan exists for: an agent written before these subcommands existed could not
/// have called them, so it calls something that calls them. The second pass reads inside each
/// argument.
pub fn session_up_target(exec: &[String]) -> Option<&str> {
    if let Some(session) = session_up_in_argv(exec) {
        return Some(session);
    }
    exec.iter().find_map(|argument| session_up_inside(argument))
}

/// `session up <name>` spread across separate argv elements, which is what a unit that execs zellij
/// directly produces - and what this build writes.
fn session_up_in_argv(exec: &[String]) -> Option<&str> {
    let up = exec
        .windows(2)
        .position(|pair| pair[0] == "session" && pair[1] == "up")?;
    let mut rest = exec[up + 2..].iter();
    while let Some(argument) = rest.next() {
        if argument.starts_with('-') {
            // `--restore <id>` carries a value that is not the session name
            if SESSION_UP_VALUE_FLAGS.contains(&argument.as_str()) {
                rest.next();
            }
            continue;
        }
        return Some(argument);
    }
    // `session up` with no name takes it from the config, which this cannot read on the unit's
    // behalf - so it names no session here rather than guessing at one
    None
}

/// `session up <name>` written inside ONE argument, as a `sh -c` job writes it.
///
/// The words are read the way a shell reads them, quotes included, so a session name with a space
/// in it survives. What is not attempted is shell semantics: a name built from a variable, or a
/// command that reaches `session up` only through a script this cannot see, is not found here and
/// is not meant to be - see the caller's warning, which says a job may run something unreadable
/// rather than claiming none exists.
fn session_up_inside(argument: &str) -> Option<&str> {
    let words = word_spans(argument);
    let word = |span: &(usize, usize)| &argument[span.0..span.1];
    let up = words
        .windows(2)
        .position(|pair| word(&pair[0]) == "session" && word(&pair[1]) == "up")?;
    let mut rest = words[up + 2..].iter();
    while let Some(span) = rest.next() {
        let candidate = word(span);
        if candidate.starts_with('-') {
            if SESSION_UP_VALUE_FLAGS.contains(&candidate) {
                rest.next();
            }
            continue;
        }
        return Some(candidate);
    }
    None
}

/// The binary a job runs `session up` with, as the job records it.
///
/// Read the same two ways [`session_up_target`] is read, and for the same reason: the subcommand is
/// what identifies the job, so the binary is whatever the job puts in front of it. It is returned
/// exactly as written - a bare `zellij` from an `sh -c` job is not an absolute path and is not
/// turned into one, because a relative name is precisely the thing a caller comparing against a
/// pinned path needs to see.
///
/// Zellij's own global options may sit between the binary and the subcommand - `zellij --layout
/// <file> session up work` - so the binary is the word before those, not the word before `session`.
pub fn session_up_exe(exec: &[String]) -> Option<&str> {
    if let Some(index) = exec
        .windows(2)
        .position(|pair| pair[0] == "session" && pair[1] == "up")
    {
        let words: Vec<&str> = exec[..index].iter().map(String::as_str).collect();
        return binary_before_global_options(&words);
    }
    exec.iter().find_map(|argument| {
        let words = word_spans(argument);
        let word = |span: &(usize, usize)| &argument[span.0..span.1];
        let index = words
            .windows(2)
            .position(|pair| word(&pair[0]) == "session" && word(&pair[1]) == "up")?;
        let before: Vec<&str> = words[..index].iter().map(word).collect();
        binary_before_global_options(&before)
    })
}

/// Zellij's global options that take a value as the next argument. `--layout=<file>` is one word
/// and needs no entry.
const GLOBAL_VALUE_FLAGS: &[&str] = &[
    "-c",
    "--config",
    "--config-dir",
    "--data-dir",
    "-l",
    "--layout",
    "--layout-string",
    "--max-panes",
    "-n",
    "--new-session-with-layout",
    "-s",
    "--session",
    "--server",
];

/// Whether `word` is a global option that takes the next word as its value: a listed flag, or a
/// cluster of short flags that ends in one (`-dl <file>`).
fn takes_a_value(word: &str) -> bool {
    if GLOBAL_VALUE_FLAGS.contains(&word) {
        return true;
    }
    match word.strip_prefix('-') {
        Some(cluster) if !cluster.starts_with('-') && !cluster.contains('=') => {
            cluster.chars().last().map_or(false, |last| {
                GLOBAL_VALUE_FLAGS.contains(&format!("-{}", last).as_str())
            })
        },
        _ => false,
    }
}

/// Whether everything in `words` reads as zellij's global options: flags, each with its value.
fn only_global_options(words: &[&str]) -> bool {
    let mut rest = words.iter();
    while let Some(word) = rest.next() {
        if !word.starts_with('-') {
            return false;
        }
        if takes_a_value(word) && rest.next().is_none() {
            return false;
        }
    }
    true
}

/// The binary among `words`, which end where the subcommand begins. A candidate is a word that only
/// global options follow. Several words can qualify: in `caffeinate -s zellij` both `caffeinate`
/// and `zellij` do, and in `zellij --layout <file>` both `zellij` and the file do. So a word named
/// `zellij` wins. Otherwise a word that is the value of the flag before it is not the binary, and
/// the first remaining candidate is. None when nothing but options precedes the subcommand.
fn binary_before_global_options<'a>(words: &[&'a str]) -> Option<&'a str> {
    let named_zellij = |word: &str| {
        std::path::Path::new(word)
            .file_name()
            .and_then(|name| name.to_str())
            .map_or(false, |name| name == "zellij")
    };
    let candidates: Vec<usize> = (0..words.len())
        .filter(|&index| !words[index].starts_with('-') && only_global_options(&words[index + 1..]))
        .collect();
    let first =
        |keep: &dyn Fn(usize) -> bool| candidates.iter().copied().find(|&index| keep(index));
    first(&|index| named_zellij(words[index]))
        .or_else(|| first(&|index| index == 0 || !takes_a_value(words[index - 1])))
        .map(|index| words[index])
}

/// What the config's `pin_exe` and the installed unit say between them.
///
/// They can disagree, and the disagreement is the state worth reporting: turning the key on AFTER
/// `session enable` leaves a config that asks for a pinned copy and a launcher that still runs
/// something else. Nothing breaks, nothing changes, and it looks like the feature does not work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinState {
    /// Nothing installed runs this session, so no path has been recorded. The configured one is
    /// what `session enable` would write.
    Unrecorded(PathBuf),
    /// The installed unit runs the pinned copy. THIS is the path to install and refresh - see
    /// [`pin_state`] for why it is not re-derived.
    Recorded(PathBuf),
    /// The installed unit runs a different binary.
    Mismatch {
        configured: PathBuf,
        installed: String,
    },
}

/// Compare the path the config asks for against the path the installed unit records.
///
/// The RECORDED path is the one that matters, and re-deriving it would be a bug rather than a
/// simplification: the canonical directory honours `XDG_DATA_HOME` on Linux, and a launcher's
/// environment is not the calling shell's - so a re-derived path can name a different file from
/// the one the launcher actually execs, and `up` would then refresh a copy nothing runs.
pub fn pin_state(configured: &Path, installed_exe: Option<&str>) -> PinState {
    let Some(installed) = installed_exe else {
        return PinState::Unrecorded(configured.to_path_buf());
    };
    if same_exe_path(configured, Path::new(installed)) {
        return PinState::Recorded(PathBuf::from(installed));
    }
    PinState::Mismatch {
        configured: configured.to_path_buf(),
        installed: installed.to_owned(),
    }
}

/// Whether two spellings name the same executable: the same text, or the same file once both have
/// been resolved. A pinned path that does not exist yet cannot be canonicalised, and comparing the
/// text is the whole of what is available then.
fn same_exe_path(one: &Path, other: &Path) -> bool {
    if one == other {
        return true;
    }
    match (one.canonicalize(), other.canonicalize()) {
        (Ok(one), Ok(other)) => one == other,
        _ => false,
    }
}

/// The binary the installed unit for `session` runs, where a unit was found at all.
///
/// Found by behaviour, like everything else that looks for this session's job - a job installed
/// under a name this build did not choose is still the job that runs the session.
#[cfg(any(target_os = "linux", target_os = "macos", all(unix, test)))]
pub fn installed_session_exe(session: &str) -> Option<String> {
    #[cfg(target_os = "linux")]
    let (jobs, derived) = (installed_user_units(), systemd_service_name(session));
    #[cfg(not(target_os = "linux"))]
    let (jobs, derived) = (installed_launch_agents(), launchd_label(session));
    let job = find_session_job(&jobs, session, &derived).job()?;
    session_up_exe(&job.exec).map(|exe| exe.to_owned())
}

/// Where each word of a command line begins and ends, with the quotes around a word left out of the
/// span. A byte offset is only ever taken at ASCII whitespace or an ASCII quote, so every span it
/// produces is a character boundary.
fn word_spans(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut spans = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index].is_ascii_whitespace() {
            index += 1;
            continue;
        }
        if bytes[index] == b'"' || bytes[index] == b'\'' {
            let quote = bytes[index];
            let start = index + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end] != quote {
                end += 1;
            }
            spans.push((start, end));
            index = (end + 1).min(bytes.len());
            continue;
        }
        let start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && bytes[index] != b'"'
            && bytes[index] != b'\''
        {
            index += 1;
        }
        spans.push((start, index));
    }
    spans
}

/// `Label` and `ProgramArguments` out of a launch agent plist.
///
/// Two keys of a known shape, out of a file format that is XML. A whole plist parser, and the
/// dependency it arrives with, buys nothing for that. What this does not read is a plist saved in
/// the binary format - [`read_installed_job`] converts one first.
pub fn parse_launch_agent(xml: &str) -> Option<(String, Vec<String>)> {
    let label = first_string(value_after_key(xml, "Label")?)?;
    let arguments = string_array(value_after_key(xml, "ProgramArguments")?)?;
    Some((label, arguments))
}

/// What follows `<key>NAME</key>`, which is that key's value.
fn value_after_key<'a>(xml: &'a str, key: &str) -> Option<&'a str> {
    let tag = format!("<key>{}</key>", key);
    let start = xml.find(&tag)? + tag.len();
    Some(&xml[start..])
}

/// The `<string>` a value begins with. It has to BEGIN with one: a value of another type followed
/// by an unrelated string later in the dictionary is not this key's value.
fn first_string(value: &str) -> Option<String> {
    let value = value.trim_start().strip_prefix("<string>")?;
    let end = value.find("</string>")?;
    Some(xml_unescape(&value[..end]))
}

fn string_array(value: &str) -> Option<Vec<String>> {
    let value = value.trim_start().strip_prefix("<array>")?;
    let end = value.find("</array>")?;
    let mut strings = Vec::new();
    let mut rest = &value[..end];
    while let Some(start) = rest.find("<string>") {
        rest = &rest[start + "<string>".len()..];
        let end = rest.find("</string>")?;
        strings.push(xml_unescape(&rest[..end]));
        rest = &rest[end..];
    }
    Some(strings)
}

/// The inverse of [`xml_escape`]. An unrecognised entity is left alone rather than dropped: a
/// literal that this does not know is still closer to the truth than nothing.
fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        // last, so that an escaped entity such as `&amp;lt;` does not become a tag
        .replace("&amp;", "&")
}

/// The `ExecStart` of a systemd unit, split into arguments.
///
/// `ExecStartPre` and `ExecStartPost` are other keys and are not it, and a commented-out line is
/// not a directive - both are the ordinary ways a naive substring search reads a unit wrongly.
pub fn parse_unit_exec_start(unit: &str) -> Option<Vec<String>> {
    for line in unit.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, command)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "ExecStart" {
            continue;
        }
        // systemd's prefixes on a command: ignore failure, run as root, and so on. None of them
        // change which command it is.
        let command = command.trim_start_matches(['-', '+', '!', '@', ':']);
        return Some(split_command_line(command));
    }
    None
}

/// Split a command line the way both unit formats quote one: whitespace separates arguments, and
/// quotes hold one together.
fn split_command_line(line: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote = None;
    for character in line.chars() {
        match (quote, character) {
            (Some(open), character) if character == open => quote = None,
            (Some(_), character) => current.push(character),
            (None, '"') | (None, '\'') => {
                quote = Some(character);
                started = true;
            },
            (None, character) if character.is_whitespace() => {
                if started {
                    arguments.push(std::mem::take(&mut current));
                    started = false;
                }
            },
            (None, character) => {
                current.push(character);
                started = true;
            },
        }
    }
    if started {
        arguments.push(current);
    }
    arguments
}

/// Every job installed for this user that this build can read, whatever it is called.
///
/// The files are read rather than the init system asked, and for launchd that is the deliberate
/// choice: `launchctl list` gives labels with no command line, so the command would have to be
/// fetched with one `launchctl print` per label - hundreds of subprocesses, over output whose
/// format is undocumented and differs between releases. A plist holds both keys in a documented
/// format that has not changed. Whether the init system currently HOLDS a job is a separate
/// question, asked by name afterwards, so nothing here depends on the file being the whole truth.
///
/// Compiled under `cfg(test)` on every unix so the macOS path cannot rot on a machine that never
/// builds it.
#[cfg(any(target_os = "macos", all(unix, test)))]
pub fn installed_launch_agents() -> Vec<InstalledJob> {
    installed_jobs(ServiceKind::Launchd, "plist")
}

/// The systemd user units installed for this user.
#[cfg(target_os = "linux")]
pub fn installed_user_units() -> Vec<InstalledJob> {
    installed_jobs(ServiceKind::Systemd, "service")
}

/// The timers installed for this user, each paired with the unit it starts.
///
/// The same directory `installed_user_units` reads, filtered to the other extension - a timer and
/// the service it starts live side by side, so this is a second filter over one directory and not a
/// second place to look.
#[cfg(target_os = "linux")]
pub fn installed_user_timers() -> Vec<InstalledTimer> {
    unit_files(ServiceKind::Systemd, "timer")
        .into_iter()
        .filter_map(|path| {
            let unit_file = std::fs::read_to_string(&path).ok()?;
            let name = path.file_name()?.to_str()?.to_owned();
            Some(InstalledTimer {
                starts: timer_target(&unit_file, &name),
                name,
                path,
            })
        })
        .collect()
}

#[cfg(any(target_os = "linux", target_os = "macos", all(unix, test)))]
fn installed_jobs(kind: ServiceKind, extension: &str) -> Vec<InstalledJob> {
    unit_files(kind, extension)
        .iter()
        .filter_map(|path| read_installed_job(kind, path))
        .collect()
}

/// The read-only directory launchd also loads agents from into a user's graphical domain.
///
/// An agent here is as loaded, and as much in the way, as one in the user's own directory - which
/// is the whole point of looking: a job installed by a package or by an MDM profile keeps a session
/// up exactly as a hand-written one does, and a scan that could not see it reported "nothing
/// installed" for a machine with a launcher on it.
///
/// `/System/Library/LaunchAgents` is not scanned. System Integrity Protection keeps it to Apple's
/// own agents, so no job there can run `session up`. Several of them still contain the word
/// "session" (`nsurlsessiond`, `parsecd`), so the byte filter passed them and every watchdog tick
/// converted each with `plutil`: a dozen processes every 15 seconds per session, for nothing.
#[cfg(any(target_os = "macos", all(unix, test)))]
const LAUNCHD_SYSTEM_DIRS: &[&str] = &["/Library/LaunchAgents"];

/// The read-only directories the systemd USER manager also reads units from, in its own order of
/// preference. `/etc` is the administrator's, `/run` is generated, the two `lib` paths are what
/// packages install into.
#[cfg(any(target_os = "linux", all(unix, test)))]
const SYSTEMD_SYSTEM_DIRS: &[&str] = &[
    "/etc/systemd/user",
    "/run/systemd/user",
    "/usr/local/lib/systemd/user",
    "/usr/lib/systemd/user",
];

/// Every directory the init system loads units from, the user's own first.
///
/// The order is the init system's own precedence, and it is what makes the de-duplication below
/// correct: a unit in the user's directory SHADOWS one of the same file name further down, so the
/// first of a name is the one that runs.
///
/// Only the user's directory is ever written to. `enable` and `disable` go through `service_dir`,
/// not through this - installing into `/usr/lib` would need root and would be somebody else's file.
#[cfg(any(target_os = "linux", target_os = "macos", all(unix, test)))]
fn unit_search_dirs(kind: ServiceKind) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(dir) = service_dir(kind) {
        dirs.push(dir);
    }
    let system: &[&str] = match kind {
        #[cfg(any(target_os = "macos", all(unix, test)))]
        ServiceKind::Launchd => LAUNCHD_SYSTEM_DIRS,
        #[cfg(not(any(target_os = "macos", all(unix, test))))]
        ServiceKind::Launchd => &[],
        #[cfg(any(target_os = "linux", all(unix, test)))]
        ServiceKind::Systemd => SYSTEMD_SYSTEM_DIRS,
        #[cfg(not(any(target_os = "linux", all(unix, test))))]
        ServiceKind::Systemd => &[],
    };
    dirs.extend(system.iter().map(PathBuf::from));
    dirs
}

/// Every file of this extension the init system would load, nearest definition of each name first.
#[cfg(any(target_os = "linux", target_os = "macos", all(unix, test)))]
fn unit_files(kind: ServiceKind, extension: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut seen: Vec<std::ffi::OsString> = Vec::new();
    for dir in unit_search_dirs(kind) {
        // no directory is not a fault: a machine with nothing installed has nothing to enumerate,
        // and several of these exist only on some distributions
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.extension().and_then(|e| e.to_str()) != Some(extension) {
                continue;
            }
            let Some(name) = path.file_name().map(|name| name.to_owned()) else {
                continue;
            };
            // a nearer directory has already defined this name, and its file is the one that runs
            if seen.contains(&name) {
                continue;
            }
            seen.push(name);
            files.push(path);
        }
    }
    files
}

/// One job read off disk, or nothing if the file is not one this can make sense of.
#[cfg(any(target_os = "linux", target_os = "macos", all(unix, test)))]
fn read_installed_job(kind: ServiceKind, path: &Path) -> Option<InstalledJob> {
    match kind {
        ServiceKind::Systemd => {
            let unit = std::fs::read_to_string(path).ok()?;
            Some(InstalledJob {
                name: path.file_name()?.to_str()?.to_owned(),
                path: path.to_path_buf(),
                exec: parse_unit_exec_start(&unit)?,
            })
        },
        ServiceKind::Launchd => {
            let xml = launch_agent_xml(path)?;
            let (label, exec) = parse_launch_agent(&xml)?;
            Some(InstalledJob {
                name: label,
                path: path.to_path_buf(),
                exec,
            })
        },
    }
}

/// Whether a plist could possibly be a job that runs `session up`, judged on its raw bytes.
///
/// Most launch agents are saved in the binary format, and converting one forks `plutil`, on every
/// `session up` - which a watchdog runs every 15 seconds. This is the cheap half of that question,
/// asked before any conversion.
///
/// It is exactly as precise as the parser it stands in front of. What identifies the job is the
/// words `session` and `up` in the command line, so a plist whose bytes do not contain "session"
/// cannot produce a match however it is parsed - and both plist formats store their strings
/// literally, so the bytes are there to be found in either.
#[cfg(any(target_os = "linux", target_os = "macos", all(unix, test)))]
fn could_run_session_up(bytes: &[u8]) -> bool {
    bytes
        .windows(b"session".len())
        .any(|window| window == b"session")
}

/// A launch agent as XML, converting it first if it was saved in the binary plist format.
#[cfg(any(target_os = "linux", target_os = "macos", all(unix, test)))]
fn launch_agent_xml(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if !could_run_session_up(&bytes) {
        return None;
    }
    if !bytes.starts_with(b"bplist") {
        return String::from_utf8(bytes).ok();
    }
    let converted = std::process::Command::new(crate::session_lifecycle::PLUTIL)
        .args(["-convert", "xml1", "-o", "-"])
        .arg(path)
        .output()
        .ok()?;
    converted
        .status
        .success()
        .then(|| String::from_utf8(converted.stdout).ok())
        .flatten()
}

/// Local facts a generated unit cannot know: that this session must start after some other
/// service, that it wants a particular nice level, that launchd should treat it as interactive.
///
/// RAW PASSTHROUGH, deliberately. zellij does not model systemd's schema or launchd's - it places
/// what it is given in the right section of the right file and validates only what it must, which
/// is that the entry does not overwrite the part of the unit the generator is responsible for.
/// Modelling the schemas would be a second, worse copy of two specifications that already exist,
/// and it would reject every key added to them after this was written.
///
/// This lives in the config rather than in a systemd drop-in directory because a drop-in is
/// invisible to the tool that generated the unit: `zellij session status` could not report it, and
/// someone reading the config would have no idea it existed. Configuration a tool generates from
/// belongs where the tool can see it.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionServiceOptions {
    #[serde(default)]
    pub systemd: SystemdDirectives,
    #[serde(default)]
    pub launchd: Vec<LaunchdKey>,
    /// Environment variables to put in the generated plist's `EnvironmentVariables` dictionary.
    ///
    /// The systemd side has always been able to say this - an `Environment=` line is a directive
    /// like any other, and `session_service { systemd { service "Environment=SSH_AUTH_SOCK=..." } }`
    /// works. launchd had no equivalent: the `keys` block writes TOP-LEVEL plist keys, and launchd
    /// has none named after an environment variable, so the same fact written there was accepted,
    /// generated, installed and then ignored.
    #[serde(default)]
    pub launchd_env: Vec<LaunchdEnvVar>,
    /// Keep a copy of the binary at a fixed path and point the unit at it. Unset is off, and off is
    /// the whole feature: nothing is copied, nothing is reported, and the unit names whatever it
    /// named before.
    #[serde(default)]
    pub pin_exe: Option<PinnedExe>,
    /// Whether `session up` hands session creation to the installed launch agent when it is
    /// already in the graphical session. Unset is on.
    ///
    /// An escape hatch rather than a preference. Deferring to the agent is what keeps the pinned
    /// copy the responsible process for every server, and so what keeps a macOS grant working
    /// across an upgrade - see `session_lifecycle::gui_domain_action`. It is here because that
    /// path runs on a machine nobody is watching, at login and at every watchdog tick, and a
    /// machine that cannot start its session is not a machine to debug over SSH with no config
    /// key. `false` restores the older behaviour: create the session here, since the domain is
    /// already right.
    ///
    /// macOS only. Nothing outside it consults this.
    #[serde(default)]
    pub restart_via_launchd: Option<bool>,
    /// fork addition: whether the watchdog's `session up` restarts a session nobody is attached to
    /// onto a newer pinned build. Unset is [`UpgradeRestarts::Clientless`].
    #[serde(default)]
    pub upgrade_restarts: Option<UpgradeRestarts>,
    /// fork addition: how long, in seconds, a session must have had no client before the
    /// watchdog's upgrade restart takes it. Unset is 0: at the first clientless tick.
    #[serde(default)]
    pub upgrade_restart_clientless_for: Option<u64>,
    /// fork addition: whether `session restart` relaunches the agents it restores, the watchdog's
    /// upgrade restart included. Unset is on; `--resume-agents` and `--no-resume-agents` override
    /// it for one run.
    #[serde(default)]
    pub restart_resume_agents: Option<bool>,
    /// Entries in this block that this binary does not know, in the words a human should read.
    ///
    /// A block that parses its own children used to REJECT an unknown one, and a rejection here
    /// fails the whole config rather than the block - so a key could never reach a shared config
    /// before the binary that understands it reached every machine. Keeping the names instead of
    /// erroring is what makes the order "config first, binaries after" work for a nested key the
    /// way it already worked for a top-level one.
    ///
    /// Kept rather than only logged because `zellij setup --check` is where someone looks when a
    /// key appears to do nothing, and a server log line is not there. Not written back out by
    /// [`crate::input::config::Config::to_string`]: an ignored key is not part of this build's
    /// configuration, and re-emitting it would make a dump claim otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_entries: Vec<String>,
}

/// fork addition: `session_service { upgrade_restarts "clientless" | "idle" | "never" }`.
///
/// After an upgrade refreshes the pin, the watchdog's `session up` restarts a session onto it
/// only when no client is attached and no agent in it is working. `idle` also restarts a session
/// with clients attached, once nobody has pressed a key in it for
/// [`UPGRADE_RESTART_IDLE_FOR`]; the clients reattach. `never` leaves every session on the build
/// it started with until someone restarts it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpgradeRestarts {
    #[default]
    Clientless,
    Idle,
    Never,
}

/// fork addition: how long every attached client must have gone without a key, a click or a
/// scroll before `upgrade_restarts "idle"` restarts a session with clients attached.
pub const UPGRADE_RESTART_IDLE_FOR: std::time::Duration = std::time::Duration::from_secs(30 * 60);

impl UpgradeRestarts {
    /// The config value, or `None` for one this build does not know.
    pub fn from_config_value(value: &str) -> Option<Self> {
        match value {
            "clientless" => Some(UpgradeRestarts::Clientless),
            "idle" => Some(UpgradeRestarts::Idle),
            "never" => Some(UpgradeRestarts::Never),
            _ => None,
        }
    }

    pub fn config_value(&self) -> &'static str {
        match self {
            UpgradeRestarts::Clientless => "clientless",
            UpgradeRestarts::Idle => "idle",
            UpgradeRestarts::Never => "never",
        }
    }
}

/// [`SessionServiceOptions::upgrade_restarts`] for a caller that may have no `session_service`
/// block at all.
pub fn configured_upgrade_restarts(extras: Option<&SessionServiceOptions>) -> UpgradeRestarts {
    extras
        .map(|extras| extras.upgrade_restarts())
        .unwrap_or_default()
}

/// [`SessionServiceOptions::restart_resume_agents`] for a caller that may have no
/// `session_service` block at all: `None` when the config does not say.
pub fn configured_restart_resume_agents(extras: Option<&SessionServiceOptions>) -> Option<bool> {
    extras.and_then(|extras| extras.restart_resume_agents)
}

/// The bounds of `session_service { upgrade_restart_clientless_for }`: zero (the default, restart
/// at the first clientless tick) or whole seconds up to 30 days. The watchdog ticks every 15
/// seconds, so a shorter span is met at the next tick that finds no client.
pub const UPGRADE_RESTART_CLIENTLESS_FOR_BOUNDS: crate::config_span::SpanBounds =
    crate::config_span::SpanBounds {
        min: std::time::Duration::from_secs(1),
        max: std::time::Duration::from_secs(30 * 24 * 60 * 60),
        zero: true,
        whole_seconds: true,
    };

/// [`SessionServiceOptions::upgrade_restart_clientless_for`] for a caller that may have no
/// `session_service` block at all.
pub fn configured_upgrade_restart_clientless_for(
    extras: Option<&SessionServiceOptions>,
) -> std::time::Duration {
    extras
        .map(|extras| extras.upgrade_restart_clientless_for())
        .unwrap_or_default()
}

/// Literal directive lines, per section of the generated `.service` file.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemdDirectives {
    #[serde(default)]
    pub unit: Vec<String>,
    #[serde(default)]
    pub service: Vec<String>,
    #[serde(default)]
    pub install: Vec<String>,
}

/// One key of the generated plist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchdKey {
    pub name: String,
    pub value: PlistValue,
}

/// One entry of the generated plist's `EnvironmentVariables` dictionary.
///
/// Separate from [`LaunchdKey`] because it is not a plist key and cannot be one: launchd has no
/// top-level key by any environment variable's name, so a name put through the `keys` hatch lands
/// where launchd never reads it. The value is a `String` and not a [`PlistValue`] for the same
/// reason - that dictionary holds strings, and an array there is not a thing launchd understands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchdEnvVar {
    pub name: String,
    pub value: String,
}

/// Every shape a plist value takes, because a generated plist has to carry every shape a
/// hand-written one did.
///
/// Scalars were enough for as long as the plists were WRITTEN BY HAND: anything the config could
/// not express, you wrote yourself. Once the plist is generated, this block is the ONLY route any
/// local knowledge has into the file, so the ceiling became the real limit - and the keys beyond it
/// are the ones people actually reach for. `KeepAlive` in its useful form is a dictionary,
/// `WatchPaths` is an array, `StartCalendarInterval` is either.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlistValue {
    String(String),
    Integer(i64),
    Bool(bool),
    Array(Vec<PlistValue>),
    /// Ordered, not a map: a plist dictionary is written in a fixed order and a config that
    /// round-trips through this should come back looking like what was typed.
    Dict(Vec<(String, PlistValue)>),
}

impl PlistValue {
    /// Every string anywhere inside this value, however deeply nested.
    ///
    /// The guard against a config pinning `TMPDIR` or `ZELLIJ_SOCKET_DIR` reads values, and a
    /// value that can contain other values can hide one inside itself.
    pub fn strings(&self) -> Vec<&str> {
        match self {
            PlistValue::String(value) => vec![value.as_str()],
            PlistValue::Integer(_) | PlistValue::Bool(_) => Vec::new(),
            PlistValue::Array(values) => values.iter().flat_map(PlistValue::strings).collect(),
            PlistValue::Dict(entries) => entries
                .iter()
                .flat_map(|(name, value)| {
                    let mut strings = vec![name.as_str()];
                    strings.extend(value.strings());
                    strings
                })
                .collect(),
        }
    }
}

/// The plist keys the generator OWNS, as opposed to the ones it supplies a default for.
///
/// A dictionary with the same key twice is not a plist, so an extra key that is one of these is not
/// an override but a broken file - and each of the three is what the whole unit is FOR: the label
/// is the job's identity, `ProgramArguments` is the command, and `EnvironmentVariables` is where a
/// pinned `TMPDIR` would go, which is the failure this module exists to prevent.
///
/// The scheduling keys are deliberately NOT here. `RunAtLoad`, `StartInterval` and
/// `LimitLoadToSessionType` are decisions the generator makes a sensible default for, not parts of
/// the file it owns - a watchdog that should tick every five minutes rather than every minute is a
/// local fact, and once the plists are generated this config is the only route such a fact has into
/// one. They are taken out of the extras and written in their proper places, so the key still
/// appears exactly once.
const GENERATED_LAUNCHD_KEYS: &[&str] = &["Label", "ProgramArguments", "EnvironmentVariables"];

/// Variables a unit must never pin. The whole design rests on the binary resolving its own socket
/// directory: a unit that sets either of these builds a session no login shell can see, and the
/// failure is invisible rather than loud. See this module's own documentation.
const FORBIDDEN_ENV_NAMES: &[&str] = &["TMPDIR", "ZELLIJ_SOCKET_DIR"];

impl SessionServiceOptions {
    /// Whether this block says anything this build acts on. [`Self::unknown_entries`] deliberately
    /// does not count: a block holding nothing else is empty, and writing it back out would put a
    /// key this build ignores into a config dump that claims to describe this build.
    pub fn is_empty(&self) -> bool {
        self.systemd.unit.is_empty()
            && self.systemd.service.is_empty()
            && self.systemd.install.is_empty()
            && self.launchd.is_empty()
            && self.launchd_env.is_empty()
            && self.pin_exe.is_none()
            && self.restart_via_launchd.is_none()
            && self.upgrade_restarts.is_none()
            && self.upgrade_restart_clientless_for.is_none()
            && self.restart_resume_agents.is_none()
    }

    /// Record an entry of this block that this binary does not know, and say so in the log.
    ///
    /// The two surfaces are one call because they answer the same question in two places: the log
    /// line is for a session that is already running, and the kept string is what
    /// `zellij setup --check` prints for someone holding a config that seems to be ignored.
    pub fn note_unknown_entry(&mut self, message: String) {
        log::warn!("{}", message);
        self.unknown_entries.push(message);
    }

    /// Whether a `systemd` child block names a section of the generated unit.
    ///
    /// Split out of [`Self::add_systemd_directive`] because an unknown section has to be caught
    /// BEFORE its directives are walked: a misspelled section holding no lines never reaches that
    /// function at all, and so would be ignored without a word.
    pub fn is_known_systemd_section(section: &str) -> bool {
        matches!(section, "unit" | "service" | "install")
    }

    /// Whether anything here is written INTO a unit. `pin_exe` is in this block but is not one of
    /// those: it decides which binary the unit names, not what the unit contains.
    pub fn has_unit_extras(&self) -> bool {
        !(self.systemd.unit.is_empty()
            && self.systemd.service.is_empty()
            && self.systemd.install.is_empty()
            && self.launchd.is_empty()
            && self.launchd_env.is_empty())
    }

    /// Where this config says the binary is to be pinned, or nothing when it does not say.
    ///
    /// An unresolvable canonical directory is not silently treated as "off": the config asked for a
    /// pin, so the caller is to report that it could not be honoured.
    pub fn pinned_exe(&self) -> Option<Result<PathBuf, String>> {
        self.pin_exe.as_ref().map(|pin| pin.path())
    }

    /// Whether a graphical `session up` defers to the launch agent. On unless turned off.
    ///
    /// Default-on is the load-bearing half: the machines this matters for are the ones whose
    /// config nobody has touched, and a key they have to add to get the fix would leave every one
    /// of them on the broken path.
    pub fn restart_via_launchd(&self) -> bool {
        self.restart_via_launchd.unwrap_or(true)
    }

    /// fork addition: what the watchdog does with a session left on a superseded build. Unset is
    /// [`UpgradeRestarts::Clientless`].
    pub fn upgrade_restarts(&self) -> UpgradeRestarts {
        self.upgrade_restarts.unwrap_or_default()
    }

    /// fork addition: how long a session must have been clientless before the watchdog's upgrade
    /// restart takes it. Unset is zero.
    pub fn upgrade_restart_clientless_for(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.upgrade_restart_clientless_for.unwrap_or(0))
    }

    /// Add a literal directive line to one section of the generated service file.
    ///
    /// The error names the offending entry, because the person reading it is looking at a config
    /// file and needs to know which line of it to change.
    pub fn add_systemd_directive(&mut self, section: &str, directive: &str) -> Result<(), String> {
        let target = match section {
            "unit" => &mut self.systemd.unit,
            "service" => &mut self.systemd.service,
            "install" => &mut self.systemd.install,
            other => {
                return Err(format!(
                    "unknown systemd section '{}' (expected unit, service or install)",
                    other
                ))
            },
        };
        let key = directive.split('=').next().unwrap_or("").trim();
        if key.is_empty() || !directive.contains('=') {
            return Err(format!(
                "'{}' is not a systemd directive (expected `Key=value`)",
                directive
            ));
        }
        // ExecStart IS the unit: what it runs, against which session, from which binary path. An
        // extra one appends for Type=oneshot rather than replacing, which is worse than an
        // override - the session would be brought up and then something else would run as well.
        if key.eq_ignore_ascii_case("ExecStart") {
            return Err(format!(
                "'{}' sets ExecStart, which `zellij session up` owns - the unit runs that command \
                 and nothing else",
                directive
            ));
        }
        if let Some(name) = forbidden_systemd_assignment(directive) {
            return Err(format!(
                "'{}' sets {}, which would build a session no terminal can see - the binary \
                 resolves that itself",
                directive, name
            ));
        }
        target.push(directive.to_owned());
        Ok(())
    }

    /// Add a key to the generated plist.
    pub fn add_launchd_key(&mut self, name: &str, value: PlistValue) -> Result<(), String> {
        if let Some(generated) = GENERATED_LAUNCHD_KEYS
            .iter()
            .find(|generated| generated.eq_ignore_ascii_case(name))
        {
            return Err(format!(
                "'{}' is written by zellij itself; a plist cannot carry the same key twice",
                generated
            ));
        }
        // every string in the value, not only a top-level one: an array or a dictionary can hide a
        // forbidden name inside itself, and the guard is worth nothing if a nesting evades it
        if let Some(forbidden) = forbidden_env_name(name)
            .or_else(|| value.strings().into_iter().find_map(forbidden_env_name))
        {
            return Err(format!(
                "'{}' names {}, which would build a session no terminal can see - the binary \
                 resolves that itself",
                name, forbidden
            ));
        }
        self.launchd.push(LaunchdKey {
            name: name.to_owned(),
            value,
        });
        Ok(())
    }

    /// Add an entry to the generated plist's `EnvironmentVariables` dictionary.
    ///
    /// A repeated name REPLACES the earlier one rather than being refused. A dictionary with the
    /// same key twice is not a plist, so one of the two has to go; a config file is read top to
    /// bottom, so the later line is the one the person writing it meant.
    pub fn add_launchd_env(&mut self, name: &str, value: &str) -> Result<(), String> {
        if name.is_empty() {
            return Err("an environment variable needs a name".to_owned());
        }
        // launchd reads this dictionary as `NAME=value` pairs; a name carrying either character
        // produces a variable nothing can refer to, and the file still installs.
        if name.contains('=') || name.chars().any(char::is_whitespace) {
            return Err(format!(
                "'{}' is not an environment variable name (no '=' and no spaces)",
                name
            ));
        }
        if let Some(forbidden) = forbidden_env_name(name) {
            return Err(format!(
                "'{}' names {}, which would build a session no terminal can see - the binary \
                 resolves that itself",
                name, forbidden
            ));
        }
        self.launchd_env.retain(|entry| entry.name != name);
        self.launchd_env.push(LaunchdEnvVar {
            name: name.to_owned(),
            value: value.to_owned(),
        });
        Ok(())
    }
}

/// Which forbidden variable a systemd directive SETS, if it sets one.
///
/// A mention is not an assignment, and the difference is not academic: `UnsetEnvironment=ZELLIJ
/// ZELLIJ_SESSION_NAME ZELLIJ_PANE_ID ZELLIJ_SOCKET_DIR` is a unit doing exactly what this guard
/// wants, and reading it as a violation refused it - at KDL parse time, which fails the WHOLE
/// config, so `setup --check` and every other command fail with it, not only `session enable`.
///
/// So the directives are read the way systemd reads them:
///
/// - `Environment=` / `DefaultEnvironment=` carry `NAME=value` words, and it is the NAME that has
///   to be looked at. Words are separated by whitespace and may be quoted.
/// - `PassEnvironment=` names variables to import from the manager's environment, which puts the
///   value into the unit as surely as an assignment does.
/// - `EnvironmentFile=` is opaque - the file could set anything and cannot be read from here - so
///   it stays as strict as it was: naming a forbidden variable at all is refused.
/// - Everything else, `UnsetEnvironment=` included, may name what it likes.
fn forbidden_systemd_assignment(directive: &str) -> Option<&'static str> {
    let (key, value) = directive.split_once('=')?;
    let key = key.trim();
    if key.eq_ignore_ascii_case("EnvironmentFile") {
        return forbidden_env_name(value);
    }
    let names_variables = key.eq_ignore_ascii_case("PassEnvironment");
    if !names_variables
        && !key.eq_ignore_ascii_case("Environment")
        && !key.eq_ignore_ascii_case("DefaultEnvironment")
    {
        return None;
    }
    value
        .split_whitespace()
        .map(|word| word.trim_matches(['"', '\'']))
        .find_map(|word| {
            let assigned = if names_variables {
                word
            } else {
                word.split('=').next()?
            };
            FORBIDDEN_ENV_NAMES
                .iter()
                .find(|name| **name == assigned)
                .copied()
        })
}

fn forbidden_env_name(text: &str) -> Option<&'static str> {
    FORBIDDEN_ENV_NAMES
        .iter()
        .find(|name| text.contains(*name))
        .copied()
}

/// Render the unit for `kind`, running `exe` against `session`, with whatever the config adds.
pub fn service_unit(
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
    state_home: Option<&Path>,
) -> String {
    render_unit(
        kind,
        exe,
        session,
        extras,
        state_home,
        &RecordedEnv::default(),
    )
}

/// [`service_unit`], with the environment values an installed unit already records put in place of
/// this process's own. See [`RecordedEnv`].
fn render_unit(
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
    state_home: Option<&Path>,
    recorded: &RecordedEnv,
) -> String {
    match kind {
        ServiceKind::Systemd => systemd_unit(exe, session, extras, state_home, recorded),
        ServiceKind::Launchd => launchd_plist(exe, session, extras, state_home, recorded),
    }
}

/// Directive lines as they go into a unit file: one per line, or nothing at all.
///
/// Nothing at all has to be an empty string rather than a blank line, so that a config with no
/// extras produces the same bytes as a build that had never heard of them.
fn directive_lines(lines: &[String]) -> String {
    lines
        .iter()
        .map(|line| format!("{}\n", line))
        .collect::<String>()
}

/// The configured keys, XML-escaped, at the indentation the generated dict uses.
fn plist_entries(keys: &[LaunchdKey]) -> String {
    keys.iter()
        .map(|key| plist_entry(&key.name, &key.value, 1))
        .collect::<String>()
}

/// One `<key>` and its value, indented for the depth it sits at.
///
/// A container's contents go one level deeper, so a nested dictionary reads the way a hand-written
/// plist does - which matters because the person reading it is comparing it against one.
fn plist_entry(name: &str, value: &PlistValue, depth: usize) -> String {
    let indent = "    ".repeat(depth);
    format!(
        "{indent}<key>{name}</key>\n{value}",
        indent = indent,
        name = xml_escape(name),
        value = plist_element(value, depth),
    )
}

/// One plist value as its own line or block, indented for the depth it sits at.
fn plist_element(value: &PlistValue, depth: usize) -> String {
    let indent = "    ".repeat(depth);
    match value {
        PlistValue::String(value) => {
            format!("{}<string>{}</string>\n", indent, xml_escape(value))
        },
        PlistValue::Integer(value) => format!("{}<integer>{}</integer>\n", indent, value),
        PlistValue::Bool(true) => format!("{}<true/>\n", indent),
        PlistValue::Bool(false) => format!("{}<false/>\n", indent),
        PlistValue::Array(values) => {
            let inner: String = values
                .iter()
                .map(|value| plist_element(value, depth + 1))
                .collect();
            format!(
                "{indent}<array>\n{inner}{indent}</array>\n",
                indent = indent
            )
        },
        PlistValue::Dict(entries) => {
            let inner: String = entries
                .iter()
                .map(|(name, value)| plist_entry(name, value, depth + 1))
                .collect();
            format!("{indent}<dict>\n{inner}{indent}</dict>\n", indent = indent)
        },
    }
}

/// Escape for XML character data. A plist is XML, and a value carrying an ampersand or an angle
/// bracket would otherwise produce a file launchd refuses to parse - reported, if at all, as a job
/// that simply never loads.
fn xml_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    escaped
}

/// How often the scheduler re-runs `session up`. The command is idempotent, so a pass over a
/// healthy session is a no-op and a pass over a missing one restores it.
const CHECK_INTERVAL_SECS: u64 = 15;

/// The launchd session type an agent for a graphical login belongs to.
///
/// Spelled here rather than taken from `session_lifecycle`, which is not built for wasm while this
/// module is. It is the same word launchd uses in both places, and duplicating one constant costs
/// less than the module split it would otherwise force.
const GUI_SESSION_TYPE: &str = "Aqua";

/// Whether the config already sets this variable for the service.
///
/// systemd takes the last assignment of a variable, so a second `Environment=NAME=` line would not
/// break anything - but two of them in one unit is a thing to read twice and get wrong, and the
/// generator's default is the one to drop.
fn sets_env_var(directives: &[String], name: &str) -> bool {
    let assignment = format!("{}=", name);
    directives.iter().any(|directive| {
        directive
            .strip_prefix("Environment=")
            .map(|value| {
                value
                    .trim_start_matches(['"', '\''])
                    .starts_with(&assignment)
            })
            .unwrap_or(false)
    })
}

/// One word of a unit file, quoted the way systemd reads one.
///
/// **Nothing here was quoted, and a single space broke the unit in two places at once.** systemd
/// splits `ExecStart=` and `Environment=` into space-separated words, so with `pin_exe
/// "/home/u/My Tools/zellij"` - or a `--exe` with a space, or a `$HOME` with one -
/// `ExecStart=/home/u/My Tools/zellij session up work` execs `/home/u/My`, and
/// `Environment=PATH=/home/u/My Tools/zellij:/usr/local/bin:...` is read as a list of `NAME=VALUE`
/// words: systemd sets `PATH=/home/u/My`, logs "Ignoring invalid environment assignment" for the
/// rest, and the session comes up with a one-entry PATH that does not exist. Every layout
/// `command`, `zellij run --` and `copy_command` then fails with "command not found" beside an
/// interactive pane that works - which is the exact symptom the PATH default was added to end.
///
/// Quoted unconditionally rather than only when a space is present, so the bytes do not depend on
/// what the path happens to contain. `\` and `"` are escaped, because inside systemd's double
/// quotes they are the two characters that mean something.
fn unit_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// One `Environment="NAME=value"` line, or nothing when the config has already written one.
fn env_default(directives: &[String], name: &str, value: &str) -> String {
    if sets_env_var(directives, name) {
        String::new()
    } else {
        format!(
            "Environment={}\n",
            unit_quote(&format!("{}={}", name, value))
        )
    }
}

/// The platform's own default PATH, as `sh` uses with no PATH at all.
///
/// The FALLBACK now, and nothing else: a unit records the PATH of the environment that installed
/// it, and this is what an environment with no PATH to record leaves behind. It is deliberately
/// still a working PATH, so a unit generated from a degenerate environment starts a usable server.
const PLATFORM_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// The PATH to WRITE DOWN in a unit, resolved once here at generate time.
///
/// This is not the same question as a pane's PATH, and that is the trap. A pane shell sources the
/// rc chain and fixes its own PATH; the SERVER resolves a layout `command`, a `zellij run --`, a
/// `zellij edit`, a `copy_command` and every command a snapshot resurrects against the PATH it was
/// started with, once, for the life of the session. So a launcher-created session had an
/// interactive pane that worked beside a layout pane reporting "Command not found" - and only on
/// the machine where the launcher won the race.
///
/// It used to be the binary's own directory ahead of [`PLATFORM_PATH`], on the reasoning that the
/// directory the binary was found in is the one directory this machine is known to keep terminal
/// software in - so a package manager prefix arrived that way instead of being hardcoded. `pin_exe`
/// broke exactly that: the binary the unit execs is then zellij's own pin directory, which holds
/// zellij and nothing else, and the package prefix drops out along with `~/.local/bin` and every
/// npm or bun global bin. `claude`, `codex` and `opencode` all stopped resolving.
///
/// So the answer is RECORDED rather than reasoned about - the same principle as
/// [`recorded_state_home`], and as the absolute binary path the unit names instead of a name to
/// re-resolve. What the shell that ran `session enable` could resolve, the server it installs can
/// resolve too. The binary's own directory still leads, because that entry has its own purpose:
/// the unit must be able to reach the build it execs whatever the recorded PATH says.
///
/// Where the installing PATH ALREADY names that directory, two rules, and which one applies turns
/// on whether the directory is the canonical [`canonical_pinned_exe`] one:
///
/// - The pin directory is hoisted to the front anyway. It holds zellij and nothing else, so the
///   hoist changes which `zellij` the server resolves by NAME and changes nothing else. Without it,
///   a shell whose PATH puts the pin directory eighth records it eighth, and the unit execs the
///   pinned build while every `zellij` the server resolves by name - a `zellij run --`, a `zellij
///   edit`, a resurrected command - is the package one.
/// - Any OTHER directory keeps its own ordering, because it is one the operator placed
///   deliberately and hoisting it would change which build of everything ELSE the server resolves.
///
/// A hoist is the only reordering: the directory's later occurrence is dropped by the same dedup
/// that drops any other repeat, and every other entry keeps its place and its relative order.
///
/// It is a SNAPSHOT, so it goes stale: a PATH that changes after the install is not the one the
/// unit carries until the next `session enable`. That is the same trade [`recorded_state_home`]
/// makes. A shell with a different PATH would write a different unit, so drift is NOT judged from
/// this: [`comparison_files`] re-reads the PATH the installed unit records. Judging it from the
/// asking shell made an SSH shell report drift on a correct install, and following that report
/// recorded the SSH shell's thinner PATH for the next server.
fn service_path(exe: &Path) -> String {
    service_path_from(exe, &path_dirs())
}

/// [`service_path`] over a given installing PATH, with this machine's pin directory.
fn service_path_from(exe: &Path, installing: &[PathBuf]) -> String {
    // A machine that cannot say where its own data directory is has no pin directory to compare
    // against, and then every exe directory takes the second rule. That is the same trade
    // `configured_pinned_exe` makes: no pin, rather than a refused command.
    let pin_dir = canonical_pinned_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    service_path_over(exe, installing, pin_dir.as_deref())
}

/// The PATH a unit rendered now carries: the one the installed unit records, else this process's.
///
/// The recorded one goes through the same rule as a fresh one. For the same `exe` that returns it
/// unchanged, because the rule is idempotent over its own output. For a new `exe` it leads with the
/// new directory, so a real change of binary still reads as drift in PATH as well as in the command.
fn path_for_unit(exe: &Path, recorded: &RecordedEnv) -> String {
    match &recorded.path {
        Some(path) => {
            let dirs: Vec<PathBuf> = path.split(':').map(PathBuf::from).collect();
            service_path_from(exe, &dirs)
        },
        None => service_path(exe),
    }
}

/// [`service_path`] over a given PATH and pin directory, so the rule is provable without touching
/// this process's environment.
fn service_path_over(exe: &Path, installing: &[PathBuf], pin_dir: Option<&Path>) -> String {
    let exe_dir = exe
        .parent()
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    // An empty entry is `.` to every exec that reads a PATH, and a server that resolves commands
    // against whatever directory it happens to sit in is not what a `::` in a shell's PATH asked
    // for. Dropped here rather than recorded.
    let installing: Vec<String> = installing
        .iter()
        .map(|dir| dir.display().to_string())
        .filter(|dir| !dir.is_empty())
        .collect();
    let recorded = if installing.is_empty() {
        PLATFORM_PATH.split(':').map(str::to_owned).collect()
    } else {
        installing
    };
    let mut dirs: Vec<String> = Vec::with_capacity(recorded.len() + 1);
    // Where the recorded PATH already names the exe directory, only the canonical pin directory is
    // hoisted over its own entry - it holds zellij and nothing else, so the hoist changes which
    // `zellij` the server resolves by name and nothing more. Any other directory keeps the place
    // the operator gave it. The dedup below drops a hoisted directory's later occurrence.
    let is_pin_dir = pin_dir
        .map(|dir| dir.display().to_string() == exe_dir)
        .unwrap_or(false);
    if !exe_dir.is_empty() && (is_pin_dir || !recorded.iter().any(|dir| *dir == exe_dir)) {
        dirs.push(exe_dir);
    }
    for dir in recorded {
        if !dirs.iter().any(|seen| *seen == dir) {
            dirs.push(dir);
        }
    }
    dirs.join(":")
}

/// The `XDG_STATE_HOME` to WRITE DOWN in a unit, resolved once here at generate time.
///
/// Everything the fork keeps between sessions hangs off this one variable - the snapshot archive
/// `down` writes and `up --restore latest` reads, and `restart.log`. A launcher's environment has
/// no `XDG_STATE_HOME` and a login shell that exports one does, so the two resolve DIFFERENT state
/// roots: `down` typed in a pane archives the session's shape to one, the launcher's
/// `up --restore latest` looks in the other, finds nothing, and comes back from the layout instead
/// of the shape that was saved. Nothing fails; the session simply comes back wrong.
///
/// So the value is resolved once, by the command that installs the unit, and RECORDED in it - the
/// same principle that puts an absolute binary path in the unit rather than a name to re-resolve.
/// Nothing is recorded when this environment has no absolute one, because then there is nothing to
/// disagree about: both sides fall through to the platform's own per-user directory, which is
/// derived from `HOME` and identical either way.
pub fn recorded_state_home() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("XDG_STATE_HOME")?);
    path.is_absolute().then_some(path)
}

/// The `XDG_STATE_HOME` a unit ALREADY ON DISK records, read back out of it.
///
/// Pure, over the file's own bytes, so it is the same answer from any process.
pub fn state_home_in_unit(kind: ServiceKind, contents: &str) -> Option<String> {
    env_in_unit(kind, contents, "XDG_STATE_HOME")
}

/// The value a unit ALREADY ON DISK records for the environment variable `name`.
///
/// Pure, over the file's own bytes, so it is the same answer from any process. The systemd side
/// undoes exactly what [`unit_quote`] does, and the launchd side what [`xml_escape`] does.
pub fn env_in_unit(kind: ServiceKind, contents: &str, name: &str) -> Option<String> {
    match kind {
        ServiceKind::Systemd => contents.lines().find_map(|line| {
            // `Environment=NAME=<value>`, with or without the quotes systemd accepts
            let assignment = line.trim().strip_prefix("Environment=")?.trim();
            let assignment = match assignment
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
            {
                Some(quoted) => unit_unquote(quoted),
                None => assignment.to_owned(),
            };
            Some(assignment.strip_prefix(name)?.strip_prefix('=')?.to_owned())
        }),
        ServiceKind::Launchd => plist_string_after_key(contents, name),
    }
}

/// The inverse of [`unit_quote`] for the text between its quotes: `\x` is `x`.
fn unit_unquote(quoted: &str) -> String {
    let mut unquoted = String::with_capacity(quoted.len());
    let mut chars = quoted.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(escaped) = chars.next() {
                unquoted.push(escaped);
            }
        } else {
            unquoted.push(c);
        }
    }
    unquoted
}

/// The `<string>` that directly follows `<key>{key}</key>` in a plist this module wrote.
///
/// Only whitespace may sit between the two. A key whose value is not a string answers nothing,
/// rather than the first string found further down the file.
fn plist_string_after_key(contents: &str, key: &str) -> Option<String> {
    let after_key = contents
        .split(&format!("<key>{}</key>", xml_escape(key)))
        .nth(1)?;
    let value = after_key.trim_start().strip_prefix("<string>")?;
    Some(xml_unescape(value.split("</string>").next()?))
}

/// The values an installed unit records about the shell that ran `session enable`.
///
/// Drift is judged against these, not against the shell that asks. A unit generated from an SSH
/// shell's PATH differs from one generated from a terminal's, and neither is the unit being wrong.
/// Each is `None` when the unit records nothing, and the renderer then falls back to this process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordedEnv {
    /// `PATH`, on both platforms.
    pub path: Option<String>,
    /// launchd's `StandardOutPath` and `StandardErrorPath`. They hang off the caller's state
    /// directory, so a caller with another `XDG_STATE_HOME` renders other paths. systemd logs to
    /// the journal and has no equivalent.
    pub out_log: Option<String>,
    pub err_log: Option<String>,
}

impl RecordedEnv {
    /// Read the recorded values back out of a unit's own bytes.
    pub fn in_unit(kind: ServiceKind, contents: &str) -> Self {
        match kind {
            ServiceKind::Systemd => RecordedEnv {
                path: env_in_unit(kind, contents, "PATH"),
                ..RecordedEnv::default()
            },
            ServiceKind::Launchd => RecordedEnv {
                path: env_in_unit(kind, contents, "PATH"),
                out_log: plist_string_after_key(contents, "StandardOutPath"),
                err_log: plist_string_after_key(contents, "StandardErrorPath"),
            },
        }
    }
}

/// The state root a unit generated NOW should carry: what the installed one already records, and
/// only failing that, this environment's.
///
/// The recorded value wins for the reason [`pin_state`] gives about the binary path - it is what
/// the launcher actually uses, and this process's environment is not the one that installed it. Any
/// process may generate a unit to compare against (`session status`, `session up`'s drift warning,
/// `session doctor`), and a shell that exports no `XDG_STATE_HOME` used to regenerate a unit
/// without the line and report drift on a correct install. Following that report's advice then
/// rewrote the unit without the state root, after which the launcher's `up --restore latest` read a
/// different archive from the one a `down` in a pane writes.
///
/// So the recording is made once, by the first `enable`, and re-read from then on. To move it,
/// `session disable` and enable again from a shell that exports the new one.
pub fn state_home_for_unit(kind: ServiceKind, session: &str) -> Option<PathBuf> {
    #[cfg(any(target_os = "linux", target_os = "macos", all(unix, test)))]
    {
        if let Some(installed) = installed_session_state_home(kind, session) {
            return Some(installed);
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", all(unix, test))))]
    let _ = (kind, session);
    recorded_state_home()
}

/// The `XDG_STATE_HOME` recorded by whatever unit currently keeps `session` up.
///
/// Found by behaviour like every other lookup of this session's job, so a unit installed under a
/// name this build did not choose still answers.
#[cfg(any(target_os = "linux", target_os = "macos", all(unix, test)))]
fn installed_session_state_home(kind: ServiceKind, session: &str) -> Option<PathBuf> {
    let (extension, derived) = match kind {
        ServiceKind::Systemd => ("service", systemd_service_name(session)),
        ServiceKind::Launchd => ("plist", launchd_label(session)),
    };
    let jobs = installed_jobs(kind, extension);
    let job = find_session_job(&jobs, session, &derived).job()?;
    let contents = std::fs::read_to_string(&job.path).ok()?;
    let path = PathBuf::from(state_home_in_unit(kind, &contents)?);
    path.is_absolute().then_some(path)
}

/// The `Environment=XDG_STATE_HOME=` line of a generated unit, with the comment that explains it,
/// or nothing at all.
///
/// Nothing at all when there is no absolute one to record, so that a machine without one produces
/// the same bytes as a build that had never heard of this.
fn state_home_directive(service_directives: &[String], state_home: Option<&Path>) -> String {
    let Some(state_home) = state_home else {
        return String::new();
    };
    let line = env_default(
        service_directives,
        "XDG_STATE_HOME",
        &state_home.display().to_string(),
    );
    if line.is_empty() {
        // the config wrote its own, which is the answer this would have supplied a default for
        return line;
    }
    format!(
        "# XDG_STATE_HOME, written down when this unit was enabled rather than resolved here. The\n\
         # snapshot archive and restart.log both hang off it and a launcher has none, so a `down`\n\
         # typed in a pane archived the session's shape to one root while this unit's `up --restore\n\
         # latest` looked in another and came back from the layout instead.\n\
         {}",
        line
    )
}

fn systemd_unit(
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
    state_home: Option<&Path>,
    recorded: &RecordedEnv,
) -> String {
    let extras = extras.cloned().unwrap_or_default();
    // Defaults, not decisions: a config that sets its own TERM or PATH replaces these lines rather
    // than adding a second assignment of the same variable.
    let term = env_default(&extras.systemd.service, "TERM", crate::shared::DEFAULT_TERM);
    let path = env_default(
        &extras.systemd.service,
        "PATH",
        &path_for_unit(exe, recorded),
    );
    let state_home = state_home_directive(&extras.systemd.service, state_home);
    format!(
        "\
# zellij session '{session}' - write to ~/.config/systemd/user/{unit}
#
# `zellij session enable {session}` writes this file and its watchdog timer, and loads both. By
# hand it is:
#     systemctl --user daemon-reload
#     systemctl --user enable --now {unit}
#
# `zellij session up` is idempotent and asserts its own result, so the paired {timer} is a watchdog
# rather than a duplicate risk: it re-runs the same command every {interval}s.
#
# Deliberately absent: TMPDIR and ZELLIJ_SOCKET_DIR. The binary resolves its own socket directory,
# and a unit that pins a different one creates a session no login shell can see.

[Unit]
Description=zellij session {session}
After=default.target
{unit_extra}
[Service]
Type=oneshot
RemainAfterExit=no
# KillMode=process, and it is load-bearing. `session up` daemonizes the server and returns, so
# with the default control-group mode systemd tears the cgroup down the moment this oneshot
# deactivates - taking the server it has just started with it. The session appears for a second
# and vanishes, which looks like the session dying rather than the launcher killing it. It only
# bites when this unit CREATES the session, so it stays hidden for as long as something else
# gets there first.
KillMode=process
# The server hands its own environment to every pane shell, and a unit has no TERM: without this
# every pane in a session this unit created comes up with TERM=dumb. Setting your own terminal type
# in the config's `session_service` block replaces this line rather than adding a second one.
{term}\
# PATH, for the same reason and a different symptom. The SERVER resolves a layout `command`, a
# `zellij run --`, a `zellij edit`, a `copy_command` and every command a snapshot resurrects against
# its own PATH, once, for the life of the session - a pane shell fixing its own PATH from the rc
# chain does not fix that. A unit is started with none. This is the PATH of the shell that ran
# `session enable`, written down then rather than re-derived here, led by the directory the binary
# below was found in. It is a snapshot: a PATH that changes afterwards reaches the server at the
# next `session enable`. Setting PATH in the config's `session_service` block replaces this line.
{path}{state_home}ExecStart={quoted_exe} session up {quoted_session}
{service_extra}
[Install]
WantedBy=default.target
{install_extra}",
        session = session,
        quoted_exe = unit_quote(&exe.display().to_string()),
        quoted_session = unit_quote(session),
        interval = CHECK_INTERVAL_SECS,
        term = term,
        path = path,
        state_home = state_home,
        unit = systemd_service_name(session),
        timer = systemd_timer_name(session),
        unit_extra = directive_lines(&extras.systemd.unit),
        service_extra = directive_lines(&extras.systemd.service),
        install_extra = directive_lines(&extras.systemd.install),
    )
}

/// The watchdog half of the systemd install.
///
/// launchd gets this for free - `StartInterval` is a key on the job itself - so without a timer the
/// two platforms would not behave the same: a session that died at 3am would come back at the next
/// login on Linux and within a minute on macOS. The service is enabled as well as the timer, so the
/// session is created at login and re-checked on the interval, which is what the plist does.
fn systemd_timer(session: &str) -> String {
    format!(
        "\
# Watchdog for {unit} - write to ~/.config/systemd/user/{timer}
#
# `zellij session enable {session}` writes and loads this alongside the service. It re-runs
# `zellij session up`, which is idempotent: a pass over a healthy session is a no-op.

[Unit]
Description=zellij session {session} watchdog

[Timer]
OnBootSec={interval}
OnUnitActiveSec={interval}
Unit={unit}

[Install]
WantedBy=timers.target
",
        session = session,
        interval = CHECK_INTERVAL_SECS,
        unit = systemd_service_name(session),
        timer = systemd_timer_name(session),
    )
}

/// The systemd unit name of the service that keeps `session` up.
///
/// One unit per session name, for the reason [`launchd_label`] gives: a fixed name would let the
/// second session's install overwrite the first one's.
pub fn systemd_service_name(session: &str) -> String {
    format!("zellij-session-{}.service", session)
}

/// The systemd unit name of the timer that re-runs the service.
pub fn systemd_timer_name(session: &str) -> String {
    format!("zellij-session-{}.timer", session)
}

/// Take a string value the generator has a default for out of the configured keys.
///
/// The keys are removed whether or not a string comes back, because every one of these is written
/// by the generator itself: leaving one in the extras would put the key in the dictionary twice,
/// and a dict with the same key twice is not a plist.
fn take_default_key(keys: &mut Vec<LaunchdKey>, name: &str) -> Option<String> {
    match take_default_value(keys, name)? {
        PlistValue::String(value) => Some(value),
        // another type where a string belongs is not a value to guess at, and the key has been
        // removed either way so it cannot end up in the dictionary twice
        _ => None,
    }
}

/// The same, for a key whose default is not a string.
fn take_default_value(keys: &mut Vec<LaunchdKey>, name: &str) -> Option<PlistValue> {
    let mut given = None;
    keys.retain(|key| {
        if key.name != name {
            return true;
        }
        if given.is_none() {
            given = Some(key.value.clone());
        }
        false
    });
    given
}

/// Take one environment variable out of the configured `env` block.
///
/// Removed whether or not it is used, for the same reason [`take_default_value`] removes a key: an
/// entry left behind would be written into the dictionary a second time.
fn take_env_value(env: &mut Vec<LaunchdEnvVar>, name: &str) -> Option<String> {
    let mut given = None;
    env.retain(|entry| {
        if entry.name != name {
            return true;
        }
        if given.is_none() {
            given = Some(entry.value.clone());
        }
        false
    });
    given
}

/// A configured integer where the generator has an integer default.
fn take_default_integer(keys: &mut Vec<LaunchdKey>, name: &str) -> Option<i64> {
    match take_default_value(keys, name)? {
        PlistValue::Integer(value) => Some(value),
        _ => None,
    }
}

/// A configured boolean where the generator has a boolean default.
fn take_default_bool(keys: &mut Vec<LaunchdKey>, name: &str) -> Option<bool> {
    match take_default_value(keys, name)? {
        PlistValue::Bool(value) => Some(value),
        _ => None,
    }
}

/// Where a launchd job's output goes, per session.
///
/// launchd sends the output of a job that names no path to `/dev/null`, and that is where the whole
/// design's diagnostics went: `session up` asserts its post-condition and prints why it failed, and
/// on a Mac nobody could read it. A session that never came back after login left no evidence
/// anywhere. systemd needed nothing here - a unit's stderr is the journal.
///
/// The state directory, not `/tmp`: this is the same state that holds the restart log and the
/// snapshot archive, it is per-user, and it survives a reboot, which a log about what happened at
/// login has to.
pub fn launchd_log_paths(session: &str) -> (PathBuf, PathBuf) {
    let dir = crate::consts::ZELLIJ_STATE_DIR.clone();
    (
        dir.join(format!("session-{}.out.log", session)),
        dir.join(format!("session-{}.err.log", session)),
    )
}

/// The directory a launchd-created session's panes start in.
///
/// launchd gives a job no working directory, so it inherits `/` and every pane of a session the
/// agent created opens there. A systemd user unit is right by accident - it defaults to `$HOME` -
/// which is why the generated unit says nothing about it and this one has to.
fn launchd_working_directory() -> String {
    directories::BaseDirs::new()
        .map(|dirs| dirs.home_dir().display().to_string())
        .unwrap_or_else(|| "/".to_owned())
}

fn launchd_plist(
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
    state_home: Option<&Path>,
    recorded: &RecordedEnv,
) -> String {
    let mut extras = extras.cloned().unwrap_or_default();
    // The `env` block, whose entries go into EnvironmentVariables and nowhere else. It is read
    // FIRST for each of the three names below, because it says what the value is in the dictionary
    // launchd actually reads, while a name put through `keys` says it in the one place launchd
    // does not - the hatch is kept working, but it is the less specific of the two statements.
    let mut env = std::mem::take(&mut extras.launchd_env);
    // Every one of these is a value the generator owns a DEFAULT for rather than a part of the
    // plist it owns outright, so a config entry naming one replaces the value instead of being
    // refused. TERM and PATH are environment variables, not plist keys - launchd has no top-level
    // key by either name - so a configured one is routed into EnvironmentVariables, where it means
    // something. The rest are real plist keys and are written where they belong.
    let mut keys = extras.launchd;
    // Both halves are taken unconditionally, even when the `env` block has already answered: a key
    // left in the extras would be written a second time, at the top level, where launchd ignores it.
    let keyed_term = take_default_key(&mut keys, "TERM");
    let term = take_env_value(&mut env, "TERM")
        .or(keyed_term)
        .unwrap_or_else(|| crate::shared::DEFAULT_TERM.to_owned());
    let keyed_path = take_default_key(&mut keys, "PATH");
    let path = take_env_value(&mut env, "PATH")
        .or(keyed_path)
        .unwrap_or_else(|| path_for_unit(exe, recorded));
    let working_directory =
        take_default_key(&mut keys, "WorkingDirectory").unwrap_or_else(launchd_working_directory);
    let (default_out, default_err) = launchd_log_paths(session);
    // The config first, then what the installed plist records, then this process's state
    // directory - which is the caller's `XDG_STATE_HOME`, and so not the same from every shell.
    let out_path = take_default_key(&mut keys, "StandardOutPath")
        .or_else(|| recorded.out_log.clone())
        .unwrap_or_else(|| default_out.display().to_string());
    let err_path = take_default_key(&mut keys, "StandardErrorPath")
        .or_else(|| recorded.err_log.clone())
        .unwrap_or_else(|| default_err.display().to_string());
    // The scheduling keys, which are defaults and not parts of the plist the generator owns: a
    // watchdog that should tick every five minutes rather than every minute is a local fact, and
    // once the plists are generated the config is the only route such a fact has into one.
    let session_type = take_default_key(&mut keys, "LimitLoadToSessionType")
        .unwrap_or_else(|| GUI_SESSION_TYPE.to_owned());
    let run_at_load = take_default_bool(&mut keys, "RunAtLoad").unwrap_or(true);
    let interval =
        take_default_integer(&mut keys, "StartInterval").unwrap_or(CHECK_INTERVAL_SECS as i64);
    // Not a plist key either: it goes inside EnvironmentVariables like TERM and PATH, and unlike
    // them it is absent altogether when this machine has no absolute one to record.
    let keyed_state_home = take_default_key(&mut keys, "XDG_STATE_HOME");
    let state_home = take_env_value(&mut env, "XDG_STATE_HOME")
        .or(keyed_state_home)
        .or_else(|| state_home.map(|home| home.display().to_string()))
        .map(|value| {
            format!(
                "        <key>XDG_STATE_HOME</key>\n        <string>{}</string>\n",
                xml_escape(&value)
            )
        })
        .unwrap_or_default();
    // Whatever the `env` block named that the generator has no opinion about, in the order the
    // config gave them. The three above have been taken out, so nothing here repeats a key.
    let extra_env = env
        .iter()
        .map(|entry| {
            format!(
                "        <key>{}</key>\n        <string>{}</string>\n",
                xml_escape(&entry.name),
                xml_escape(&entry.value)
            )
        })
        .collect::<String>();
    format!(
        "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<!--
  zellij session '{session}' - write to ~/Library/LaunchAgents/{label}.plist

  `zellij session enable {session}` writes this file and loads it. By hand it is:
      launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/{label}.plist
      launchctl kickstart -k gui/$(id -u)/{label}

  RunAtLoad brings the session up at login; StartInterval re-checks it. `zellij session up` is
  idempotent and asserts its own result, so a pass over a healthy session does nothing.

  Loading into the gui/ domain above is what puts this job in the graphical login session, and that
  is why the agent is worth having. A job there runs with the context that grants access to
  TCC-gated resources, the login keychain, the pasteboard and notifications. A process cannot ask
  for that context: it is conferred by the domain the job was loaded into, and inherited by
  children. For a multiplexer that is decisive, because the server is long-lived and every pane in
  it inherits what the server has - a server first started from an SSH shell lacks that access for
  as long as it lives, and attaching to it later from a graphical terminal does not change it.
  Started from here it always has it, however you attach afterwards.

  LimitLoadToSessionType Aqua does NOT itself confer that context - a job bootstrapped into gui/
  reports the Aqua domain with or without the key. What it does is restrict which session types
  the job may auto-load into, so at login it cannot come up anywhere else. Keep it for that, but
  do not read its presence as the thing granting the context: the bootstrap target is.

  EnvironmentVariables carries PATH, TERM, and XDG_STATE_HOME where there was one to record - in
  particular no TMPDIR and no ZELLIJ_SOCKET_DIR. launchd hands out a per-user TMPDIR that differs
  from the one a login shell sees, so a pinned socket directory here would build a session invisible
  to every terminal. The binary resolves that directory itself.

  XDG_STATE_HOME is the opposite case, and is written down for exactly that reason. The snapshot
  archive and restart.log hang off it, a launch agent has none, and a login shell that exports one
  does - so `session down` typed in a pane archived the session's shape to one root while this
  agent's `up --restore latest` looked in another and came back from the layout instead. It is the
  value the shell that ran `session enable` resolved, recorded here rather than re-derived at run
  time, and it is absent altogether when that shell had no absolute one - both sides then fall
  through to the same home-derived directory.

  TERM is here because a launch agent has none, and the server hands its own environment to every
  pane shell it spawns: without it every pane of a session this agent created comes up with
  TERM=dumb. PATH is here for the same reason and a different symptom: the SERVER resolves a layout
  `command`, a `zellij run --`, a `zellij edit`, a `copy_command` and every command a snapshot
  resurrects against its own PATH, once, for the life of the session, and a pane shell fixing its
  own PATH from the rc chain does not fix that. Like XDG_STATE_HOME it is recorded rather than
  reasoned about: it is the PATH of the shell that ran `session enable`, led by the directory the
  binary above was found in, so what that shell could resolve this server can resolve too. It is a
  snapshot - a PATH that changes afterwards reaches the server at the next `session enable`.

  StandardOutPath and StandardErrorPath are not decoration. `zellij session up` asserts that the
  session it created is really there and prints why if it is not, and launchd sends the output of a
  job that names no path to /dev/null - so a session that never came back after login used to leave
  no evidence anywhere at all.

  WorkingDirectory, because launchd gives a job none: without it every pane of a session this agent
  created opens in /. A systemd user unit defaults to the home directory and needs no such line.

  Each of these is a DEFAULT, and so are the scheduling keys - LimitLoadToSessionType, RunAtLoad
  and StartInterval. A key of the same name in the config's `session_service` launchd block
  replaces it and is not written twice. Only Label, ProgramArguments and EnvironmentVariables are
  the generator's outright, because those three are what the unit IS. TERM, PATH and XDG_STATE_HOME
  are replaced inside this dictionary, where they mean something, because launchd has no top-level
  key by any of those names.

  Anything else this dictionary carries came from the `env` block of the config's `session_service`
  launchd section, which is how a config names an environment variable here. The `keys` block
  beside it writes TOP-LEVEL plist keys, and launchd has none named after an environment variable -
  so a name written there and not here is installed and then ignored. Where both name the same
  variable, `env` wins, and the variable is written once.
-->
<plist version=\"1.0\">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>session</string>
        <string>up</string>
        <string>{session}</string>
    </array>
    <key>LimitLoadToSessionType</key>
    <string>{session_type}</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>{path}</string>
        <key>TERM</key>
        <string>{term}</string>
{state_home}{extra_env}    </dict>
    <key>WorkingDirectory</key>
    <string>{working_directory}</string>
    <key>StandardOutPath</key>
    <string>{out_path}</string>
    <key>StandardErrorPath</key>
    <string>{err_path}</string>
    <key>RunAtLoad</key>
    {run_at_load}
    <key>StartInterval</key>
    <integer>{interval}</integer>
{extra_keys}</dict>
</plist>
",
        session = session,
        label = launchd_label(session),
        exe = exe.display(),
        interval = interval,
        session_type = xml_escape(&session_type),
        run_at_load = if run_at_load { "<true/>" } else { "<false/>" },
        term = xml_escape(&term),
        path = xml_escape(&path),
        state_home = state_home,
        extra_env = extra_env,
        working_directory = xml_escape(&working_directory),
        out_path = xml_escape(&out_path),
        err_path = xml_escape(&err_path),
        extra_keys = plist_entries(&keys),
    )
}

/// The init system of the machine this is running on, where there is one this module can drive.
pub fn native_service_kind() -> Option<ServiceKind> {
    #[cfg(target_os = "linux")]
    {
        Some(ServiceKind::Systemd)
    }
    #[cfg(target_os = "macos")]
    {
        Some(ServiceKind::Launchd)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Where a user's own units live. Both are per-user directories: nothing here needs root, and a
/// session belongs to the user whose login session it runs in.
pub fn service_dir(kind: ServiceKind) -> Result<PathBuf, String> {
    let dirs = directories::BaseDirs::new()
        .ok_or_else(|| "cannot find the home directory to install into".to_owned())?;
    Ok(match kind {
        ServiceKind::Systemd => systemd_unit_dir(dirs.config_dir()),
        ServiceKind::Launchd => dirs.home_dir().join("Library").join("LaunchAgents"),
    })
}

/// The `systemd/user` directory under a config home.
fn user_units_under(config_home: &Path) -> PathBuf {
    config_home.join("systemd").join("user")
}

/// Where the user's systemd manager READS units from - asked, not derived.
///
/// `config_dir()` honours the `XDG_CONFIG_HOME` of the process that calls it, and the manager's is
/// not necessarily the calling shell's. The manager keeps the environment it was started with,
/// which on most machines is the login session's; a shell that exports its own afterwards is a
/// different answer, and writing the unit into THAT directory installs a file the manager never
/// looks at. `enable` then reports success, `daemon-reload` finds nothing, and every symptom points
/// at the unit rather than at where it was put.
///
/// The manager can simply be asked, so it is. Falling back to the derived path keeps a machine with
/// no running user manager working exactly as before.
#[cfg(target_os = "linux")]
fn systemd_unit_dir(derived_config_home: &Path) -> PathBuf {
    match manager_config_home() {
        Some(config_home) => user_units_under(&config_home),
        None => user_units_under(derived_config_home),
    }
}

#[cfg(not(target_os = "linux"))]
fn systemd_unit_dir(derived_config_home: &Path) -> PathBuf {
    user_units_under(derived_config_home)
}

/// The `XDG_CONFIG_HOME` the user's systemd manager holds, asked once per process.
///
/// Once, because every command here calls `service_dir` several times over - to write, to scan, to
/// report - and each ask is a subprocess.
#[cfg(target_os = "linux")]
pub fn manager_config_home() -> Option<PathBuf> {
    static ASKED: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    ASKED
        .get_or_init(|| {
            let environment = systemctl::show_environment()?;
            let value = environment_value(&environment, "XDG_CONFIG_HOME")?;
            let path = PathBuf::from(value);
            // a relative one is not something to install against, and not something systemd would
            // have honoured either
            path.is_absolute().then_some(path)
        })
        .clone()
}

/// One `NAME=value` out of `systemctl --user show-environment`.
///
/// A value systemd chose to quote - it writes `NAME=$'...'` for anything with a special character
/// in it - is left unread rather than unquoted by halves. A config home whose path needs escaping
/// is not a case to guess at, and guessing wrongly would install into a directory that does not
/// exist while reporting success.
#[cfg(target_os = "linux")]
fn environment_value<'a>(environment: &'a str, name: &str) -> Option<&'a str> {
    environment.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        if key != name || value.starts_with('$') || value.starts_with('\'') {
            return None;
        }
        Some(value)
    })
}

/// The manager's unit directory and the one this shell would have derived, when they differ.
///
/// Reported rather than silently reconciled: the file goes where the manager reads, but a person
/// who then looks for it under their own `XDG_CONFIG_HOME` will not find it, and the difference is
/// worth one line at the moment it is acted on.
#[cfg(target_os = "linux")]
pub fn unit_dir_disagreement() -> Option<(PathBuf, PathBuf)> {
    let manager = user_units_under(&manager_config_home()?);
    let dirs = directories::BaseDirs::new()?;
    let shell = user_units_under(dirs.config_dir());
    (manager != shell).then_some((manager, shell))
}

#[cfg(not(target_os = "linux"))]
pub fn unit_dir_disagreement() -> Option<(PathBuf, PathBuf)> {
    None
}

/// One file of an install, and the name the init system knows it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceFile {
    /// What this file is, for a person reading the output: "service", "timer", "agent".
    pub role: &'static str,
    /// The unit name `systemctl` takes. launchd is addressed by label, not by file name, so this
    /// is the label there and the file is named after it.
    pub unit: String,
    pub path: PathBuf,
    pub contents: String,
}

impl ServiceFile {
    /// Whether the file on disk is already exactly this one. An install that would change nothing
    /// is an install that should say so rather than reload the init system for no reason.
    pub fn is_current(&self) -> bool {
        std::fs::read_to_string(&self.path).map_or(false, |on_disk| on_disk == self.contents)
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }
}

/// Every file an install of `session` writes, in the order they should be written.
///
/// systemd needs two - see [`systemd_timer`] for why - and launchd one.
pub fn service_files(
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
) -> Result<Vec<ServiceFile>, String> {
    rendered_files(kind, exe, session, extras, Recording::Fresh)
}

/// The files `enable` writes: [`service_files`], except that a thinner shell does not shrink the
/// installed unit's PATH. See [`path_to_keep`].
fn enable_files(
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
) -> Result<Vec<ServiceFile>, String> {
    rendered_files(kind, exe, session, extras, Recording::KeepingPath)
}

/// Which values a rendering takes from the unit already on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recording {
    /// None: everything comes from this process. What `setup --generate-service` prints.
    Fresh,
    /// Every recorded environment value. What drift is judged against.
    AsRecorded,
    /// Only the recorded PATH, and only when this process's PATH is a thinner view of it. What
    /// `enable` writes.
    KeepingPath,
}

/// What `enable` keeps of the PATH an installed unit records: the PATH to write, and the recorded
/// directories this shell's PATH lacks that it carries over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptPath {
    /// The PATH `enable` writes.
    pub path: String,
    /// The recorded directories this shell lacks that `path` keeps, in recorded order.
    pub kept: Vec<String>,
}

/// Whether `enable` keeps directories from the PATH an installed unit records, and if so, which.
///
/// **An SSH shell is a thinner view of the same machine, not a new PATH.** A non-interactive SSH
/// shell skips most of the rc chain, so its PATH lacks `/usr/local/bin`, version-manager shims and
/// the like. The release runbook runs `session enable` over SSH, and every release re-recorded
/// that PATH: 17 entries became 13, and the next server could not resolve what the 4 named.
///
/// The first fix kept the recorded PATH only when this shell's PATH added nothing to it. That read
/// one addition as permission to drop everything else: a dotfile change put mise's shims on every
/// shell's PATH, and the next `enable` over SSH turned 20 entries into 14, dropping 7 that exist.
///
/// So `enable` MERGES. A recorded directory this shell drops is kept when it still exists:
///
/// - a shell that adds nothing keeps the recorded PATH, in its own order;
/// - a shell that adds a directory - a new package prefix, a version manager's shims - is recorded,
///   followed by the dropped directories it lacks, in recorded order.
///
/// `None` - record this shell's PATH as it is - when it drops nothing worth keeping. A dropped
/// directory that is gone from the disk is a cleanup, not a shrink, and is not kept. Neither is
/// one that only ever lives for one shell ([`is_ephemeral_path_dir`]).
///
/// A directory that still exists and should go is dropped by `session disable` and an `enable`
/// from the shell that lacks it: a unit that is not installed has no PATH to keep. A PATH the
/// config states is written as stated, and this never runs on it.
pub fn path_to_keep(
    recorded: &str,
    fresh: &str,
    exists: impl Fn(&Path) -> bool,
) -> Option<KeptPath> {
    let recorded: Vec<&str> = recorded.split(':').filter(|dir| !dir.is_empty()).collect();
    let fresh: Vec<&str> = fresh.split(':').filter(|dir| !dir.is_empty()).collect();
    let keeps =
        |dir: &str| !fresh.contains(&dir) && !is_ephemeral_path_dir(dir) && exists(Path::new(dir));
    let kept: Vec<String> = recorded
        .iter()
        .copied()
        .filter(|dir| keeps(dir))
        .map(str::to_owned)
        .collect();
    if kept.is_empty() {
        return None;
    }
    let adds = fresh.iter().any(|dir| !recorded.contains(dir));
    let dirs: Vec<&str> = if adds {
        fresh
            .iter()
            .copied()
            .chain(kept.iter().map(String::as_str))
            .collect()
    } else {
        recorded
            .iter()
            .copied()
            .filter(|dir| fresh.contains(dir) || keeps(dir))
            .collect()
    };
    let mut path: Vec<&str> = Vec::with_capacity(dirs.len());
    for dir in dirs {
        if !path.contains(&dir) {
            path.push(dir);
        }
    }
    Some(KeptPath {
        path: path.join(":"),
        kept,
    })
}

/// A PATH directory that exists for one shell and is not worth carrying into a unit: fnm's
/// per-shell `fnm_multishells/<id>/bin`. It outlives its shell on disk, so "still exists" is no
/// sign that anything still wants it.
fn is_ephemeral_path_dir(dir: &str) -> bool {
    dir.contains("/fnm_multishells/")
}

/// What an `enable` renders with, out of what the installed unit records: the PATH
/// [`path_to_keep`] merges, when it keeps a directory, and nothing otherwise - every other value is
/// re-recorded as before.
fn recorded_for_enable(
    on_disk: RecordedEnv,
    fresh_path: &str,
    exists: impl Fn(&Path) -> bool,
) -> RecordedEnv {
    match on_disk
        .path
        .and_then(|path| path_to_keep(&path, fresh_path, exists))
    {
        Some(kept) => RecordedEnv {
            path: Some(kept.path),
            ..RecordedEnv::default()
        },
        None => RecordedEnv::default(),
    }
}

/// What `enable` will keep of the installed unit's PATH rather than re-record: the directories
/// this shell's PATH drops, when keeping them changes the files written. `None` when this shell's
/// PATH drops nothing worth keeping, or when the config states its own PATH and neither is written.
///
/// Asked BEFORE `enable`, so the caller can say so beside what `enable` reports.
pub fn path_kept_on_enable(
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
) -> Option<KeptPath> {
    let fresh = service_files(kind, exe, session, extras).ok()?;
    let kept = enable_files(kind, exe, session, extras).ok()?;
    if fresh == kept {
        return None;
    }
    let file = kept.first()?;
    let on_disk = std::fs::read_to_string(&file.path).ok()?;
    let recorded = RecordedEnv::in_unit(kind, &on_disk).path?;
    path_to_keep(&recorded, &service_path(exe), |dir| dir.is_dir())
}

/// The files to judge drift against: [`service_files`], except that a file already on disk lends
/// the new rendering the environment values it records. See [`RecordedEnv`].
///
/// Everything the config decides is still rendered from the config, so a real change - another
/// binary, another interval, an added directive - still reads as drift. What stops reading as drift
/// is the asking shell's own PATH and state directory. Only an explicit `session enable` records
/// those, and it names what it changed when it does.
pub fn comparison_files(
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
) -> Result<Vec<ServiceFile>, String> {
    rendered_files(kind, exe, session, extras, Recording::AsRecorded)
}

fn rendered_files(
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
    recording: Recording,
) -> Result<Vec<ServiceFile>, String> {
    let dir = service_dir(kind)?;
    Ok(rendered_files_in(
        &dir, kind, exe, session, extras, recording,
    ))
}

/// [`rendered_files`] into a given unit directory, so a test can render against files it made.
fn rendered_files_in(
    dir: &Path,
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
    recording: Recording,
) -> Vec<ServiceFile> {
    let recorded = |path: &Path| -> RecordedEnv {
        if recording == Recording::Fresh {
            return RecordedEnv::default();
        }
        let on_disk = std::fs::read_to_string(path)
            .map(|on_disk| RecordedEnv::in_unit(kind, &on_disk))
            .unwrap_or_default();
        if recording == Recording::AsRecorded {
            return on_disk;
        }
        recorded_for_enable(on_disk, &service_path(exe), |dir| dir.is_dir())
    };
    // Resolved once, here, so that WRITING a unit and COMPARING against one both see the same
    // state root - and so that neither depends on whether the calling shell exports one.
    let state_home = state_home_for_unit(kind, session);
    let state_home = state_home.as_deref();
    match kind {
        ServiceKind::Systemd => {
            let unit = systemd_service_name(session);
            let timer = systemd_timer_name(session);
            let path = dir.join(&unit);
            let recorded = recorded(&path);
            vec![
                ServiceFile {
                    role: "service",
                    path,
                    contents: render_unit(kind, exe, session, extras, state_home, &recorded),
                    unit,
                },
                ServiceFile {
                    role: "timer",
                    path: dir.join(&timer),
                    contents: systemd_timer(session),
                    unit: timer,
                },
            ]
        },
        ServiceKind::Launchd => {
            let label = launchd_label(session);
            let path = dir.join(format!("{}.plist", label));
            let recorded = recorded(&path);
            vec![ServiceFile {
                role: "agent",
                path,
                contents: render_unit(kind, exe, session, extras, state_home, &recorded),
                unit: label,
            }]
        },
    }
}

/// Where the PATH an `enable` writes comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathDecision {
    /// The config states PATH, so neither this shell's nor the installed unit's is written.
    Configured,
    /// This shell's PATH, as it is. `installed` says whether a unit is installed: when it is, this
    /// shell drops nothing it records that still exists.
    Fresh { installed: bool },
    /// The installed unit's PATH, in its own order, because this shell adds nothing to it. `kept`
    /// is what this shell lacks.
    Kept { kept: Vec<String> },
    /// This shell's PATH, then the directories of the installed one that it lacks (`kept`).
    Merged { kept: Vec<String> },
}

/// What one file of an install would come to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlannedChange {
    /// No file at the path yet.
    New,
    /// The file on disk is already these bytes.
    Unchanged,
    /// The file on disk differs, by these keys.
    Rewritten(DriftedFile),
}

/// One file `enable` would write, and what writing it would change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    pub file: ServiceFile,
    pub change: PlannedChange,
}

/// What `session enable` would do, worked out without doing any of it. `session enable --dry-run`
/// prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnablePlan {
    pub files: Vec<PlannedFile>,
    pub path: PathDecision,
    /// The PATH the unit would carry, read back out of the rendered unit.
    pub path_value: Option<String>,
    /// Why `enable` would refuse, when it would. See [`refusal_to_install_beside`].
    pub refusal: Option<String>,
    /// Jobs under another name that already keep this session up.
    pub beside: Vec<InstalledJob>,
    /// What `enable` would run to load the job, one command per line.
    pub load: Vec<String>,
}

/// Work out what [`enable`] would do, and do none of it: no file written, no directory made, no
/// init-system command run.
///
/// The same questions, asked of the same functions, in the same order - the refusal, then the
/// files `enable` renders - so the plan is the decision the real run makes rather than a guess at
/// it. What it reads is the unit directory, which is where `enable` reads too.
pub fn plan_enable(
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
    force: bool,
) -> Result<EnablePlan, String> {
    let beside = jobs_under_another_name(kind, session);
    let refusal = if force {
        None
    } else {
        refusal_to_install_beside(&beside, session)
    };
    let files = enable_files(kind, exe, session, extras)?;
    let mut plan = plan_over(kind, exe, extras, files);
    plan.refusal = refusal;
    plan.beside = beside;
    Ok(plan)
}

/// The plan for files already rendered: what each would change, and where the PATH comes from.
fn plan_over(
    kind: ServiceKind,
    exe: &Path,
    extras: Option<&SessionServiceOptions>,
    files: Vec<ServiceFile>,
) -> EnablePlan {
    let path = path_decision(
        kind,
        exe,
        extras,
        files.first().map(|file| file.path.as_path()),
    );
    let path_value = files
        .first()
        .and_then(|file| env_in_unit(kind, &file.contents, "PATH"));
    let load = load_commands(kind, &files);
    let files = files
        .into_iter()
        .map(|file| {
            let change = match std::fs::read_to_string(&file.path) {
                Ok(on_disk) if on_disk == file.contents => PlannedChange::Unchanged,
                Ok(on_disk) => PlannedChange::Rewritten(DriftedFile::between(
                    &file.path,
                    &on_disk,
                    &file.contents,
                )),
                Err(_) => PlannedChange::New,
            };
            PlannedFile { file, change }
        })
        .collect();
    EnablePlan {
        files,
        path,
        path_value,
        refusal: None,
        beside: Vec::new(),
        load,
    }
}

/// Where the PATH `enable` writes comes from, asked of the same rule `enable` renders with: the
/// config first, then [`path_to_keep`] over the installed unit's PATH and this shell's.
fn path_decision(
    kind: ServiceKind,
    exe: &Path,
    extras: Option<&SessionServiceOptions>,
    unit: Option<&Path>,
) -> PathDecision {
    if config_states_path(kind, extras) {
        return PathDecision::Configured;
    }
    let Some(on_disk) = unit.and_then(|unit| std::fs::read_to_string(unit).ok()) else {
        return PathDecision::Fresh { installed: false };
    };
    let Some(recorded) = RecordedEnv::in_unit(kind, &on_disk).path else {
        return PathDecision::Fresh { installed: true };
    };
    let fresh = service_path(exe);
    match path_to_keep(&recorded, &fresh, |dir| dir.is_dir()) {
        None => PathDecision::Fresh { installed: true },
        Some(kept) if shell_adds_to(&recorded, &fresh) => PathDecision::Merged { kept: kept.kept },
        Some(kept) => PathDecision::Kept { kept: kept.kept },
    }
}

/// Whether `fresh` names a directory `recorded` does not: the case [`path_to_keep`] merges in.
fn shell_adds_to(recorded: &str, fresh: &str) -> bool {
    let recorded: Vec<&str> = recorded.split(':').filter(|dir| !dir.is_empty()).collect();
    fresh
        .split(':')
        .filter(|dir| !dir.is_empty())
        .any(|dir| !recorded.contains(&dir))
}

/// Whether the config states the unit's PATH, which then replaces the generated one.
fn config_states_path(kind: ServiceKind, extras: Option<&SessionServiceOptions>) -> bool {
    let Some(extras) = extras else {
        return false;
    };
    match kind {
        ServiceKind::Systemd => sets_env_var(&extras.systemd.service, "PATH"),
        ServiceKind::Launchd => {
            extras.launchd_env.iter().any(|entry| entry.name == "PATH")
                || extras.launchd.iter().any(|key| key.name == "PATH")
        },
    }
}

/// The init-system commands [`load_job`] runs for these files, as a person would type them.
fn load_commands(kind: ServiceKind, files: &[ServiceFile]) -> Vec<String> {
    match kind {
        ServiceKind::Systemd => std::iter::once("systemctl --user daemon-reload".to_owned())
            .chain(
                files
                    .iter()
                    .rev()
                    .map(|file| format!("systemctl --user enable --now {}", file.unit)),
            )
            .collect(),
        ServiceKind::Launchd => files
            .iter()
            .flat_map(|file| {
                [
                    format!(
                        "launchctl bootout gui/$UID/{}   (only if launchd holds it)",
                        file.unit
                    ),
                    format!("launchctl bootstrap gui/$UID {}", file.path.display()),
                ]
            })
            .collect(),
    }
}

/// What an `enable` did, so the caller can report the difference between doing the work and
/// finding it already done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnableOutcome {
    /// Every file was already what this build writes, and the init system already had the job.
    ///
    /// Not quite "touched nothing": the launchd log directory is ensured on this path too, because
    /// its absence stops the job running while leaving the plist byte-identical. See
    /// [`ensure_launchd_log_dir`].
    AlreadyEnabled,
    Enabled {
        written: Vec<PathBuf>,
        /// What changed in each file that was rewritten over an existing one, by key. Printed, so
        /// that a rewrite from a shell with a thinner PATH is seen at the moment it is made.
        changed: Vec<DriftedFile>,
        /// Jobs under another name that already keep this session up, installed beside all the
        /// same because `--force` said so. Never non-empty without it.
        beside: Vec<InstalledJob>,
    },
}

/// What a `disable` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisableOutcome {
    /// Nothing was installed and nothing was loaded: the state asked for is the state found.
    NotInstalled,
    /// Nothing this build wrote is installed, but something else keeps the session up. Saying
    /// "nothing to remove" here would contradict `status`, which reports that job by name.
    NotOurs { jobs: Vec<InstalledJob> },
    Disabled {
        removed: Vec<PathBuf>,
        /// Jobs under another name that this command did NOT touch. Removal is scoped to exactly
        /// what `enable` wrote; a job written by hand is somebody else's file.
        remaining: Vec<InstalledJob>,
        /// What the init system would not accept - a unit that refused to disable, or a
        /// `daemon-reload` that failed - on a run whose files were removed all the same.
        ///
        /// Carried WITH the outcome rather than returned instead of it. The files are gone either
        /// way, and a caller told only "it failed" would report a machine that is not the one it
        /// is looking at. `None` is a clean disable.
        unload_error: Option<String>,
    },
}

/// Why an install must not join a job that already keeps this session up, when there is one.
///
/// Two launchers for one session is not redundancy. Both fire at login - `RunAtLoad`, `After=` -
/// and they race: one creates the server, the other reaches `session up`, finds a server already
/// serving the name, and refuses to create a second one. On systemd that second job is then left
/// in `failed`, which is what a person eventually goes looking at, and it is not where the fault
/// is. So the second install is refused before it happens rather than diagnosed afterwards.
///
/// The message says which job is which, because the two are removed by different means: `session
/// disable` takes back exactly what `session enable` wrote and nothing else, so a job zellij did
/// not write has to be removed by whoever wrote it.
pub fn refusal_to_install_beside(jobs: &[InstalledJob], session: &str) -> Option<String> {
    if jobs.is_empty() {
        return None;
    }
    let listed = jobs
        .iter()
        .map(|job| format!("\n        {} ({})", job.name, job.path.display()))
        .collect::<String>();
    Some(format!(
        "something already runs `session up {session}` under a name this build did not \
         choose:{listed}\n  \
         Installing beside it gives '{session}' two launchers, and at login both start: one \
         creates\n  the server and the other refuses to create a second, and is left failed. \
         Remove the job\n  above first - it is not zellij's file, so `zellij session disable \
         {session}` will not touch\n  it - or re-run with --force to install beside it anyway.",
        session = session,
        listed = listed,
    ))
}

/// What a `disable` amounts to when this build's own install is not there to remove.
///
/// Not the same answer as "nothing is installed": a job under another name is still keeping the
/// session up, and this command will not remove somebody else's file.
pub fn nothing_of_ours_to_remove(foreign: Vec<InstalledJob>) -> DisableOutcome {
    if foreign.is_empty() {
        DisableOutcome::NotInstalled
    } else {
        DisableOutcome::NotOurs { jobs: foreign }
    }
}

/// The facts that come apart, which is why `status` reports them apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatus {
    pub kind: ServiceKind,
    pub files: Vec<ServiceFileStatus>,
    /// Whether the init system currently holds the job, and how it phrased that.
    pub loaded: bool,
    pub load_detail: String,
    /// Jobs that keep this session up under a name this build would not have written. Ordinarily
    /// empty. When it is not, the derived file is absent and the work is being done all the same -
    /// which is the opposite of what "missing" would say.
    pub installed_as: Vec<InstalledJob>,
    /// The timer that starts the service doing the work, when it is not the timer this build would
    /// have written. Systemd only - launchd has no timer, the job carries its own interval.
    ///
    /// Without this the same output block reported the service by behaviour and the timer by name,
    /// so an armed watchdog under another name read as "missing" - and a reader who believes that
    /// installs a second one, which is the two-schedulers race `enable` refuses.
    pub timer_installed_as: Option<InstalledTimer>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceFileStatus {
    pub role: &'static str,
    pub path: PathBuf,
    pub present: bool,
    /// Present, but not what this build would write now - an upgrade or a config edit that has not
    /// been re-enabled.
    pub stale: bool,
}

/// What the unit ON DISK holds, against what this config and this environment would write now.
///
/// The state worth naming is the middle one. Change the config and the loaded job does not change
/// with it: the file is stale, the init system is still running the definition it was handed, and
/// nothing anywhere says so. It is the same class of fault as a pinned path the launcher does not
/// run - internally consistent from every angle, wrong only when the two are compared - which is
/// why it is reported the same way, by [`PinState`]'s example.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnitDrift {
    /// Nothing this build wrote is on disk, so there is nothing that could have drifted. A job
    /// under another name is somebody else's file and is not compared against a generated one.
    NotInstalled,
    /// Every file present is byte-for-byte what `session enable` would write now.
    Current,
    /// A file present is not. Named, with the keys that differ, because the remedy is to rewrite
    /// exactly these and the reader should see why first.
    Drifted { files: Vec<DriftedFile> },
}

/// One file whose installed bytes differ from the rendering, and the keys that differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftedFile {
    pub path: PathBuf,
    /// Empty when only text outside any key differs - a comment a newer build words differently.
    pub changes: Vec<KeyChange>,
}

impl DriftedFile {
    /// The file compared as keys: what is on disk against what would be written.
    fn between(path: &Path, on_disk: &str, rendered: &str) -> Self {
        DriftedFile {
            path: path.to_path_buf(),
            changes: key_changes(on_disk, rendered),
        }
    }

    /// "ProgramArguments differs", "PATH and TERM differ", or what differs when no key does.
    pub fn differing_keys(&self) -> String {
        let keys: Vec<&str> = self
            .changes
            .iter()
            .map(|change| change.key.as_str())
            .collect();
        match keys.as_slice() {
            [] => "only its comments differ".to_owned(),
            [key] => format!("{} differs", key),
            [rest @ .., last] => format!("{} and {} differ", rest.join(", "), last),
        }
    }
}

/// One key whose value differs between two renderings of a unit. `None` is a key that is absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChange {
    pub key: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

impl KeyChange {
    /// One line for a person: `KEY: old -> new`, or `added` / `removed`.
    ///
    /// PATH is summarised, because two whole PATHs side by side are unreadable and the two facts
    /// worth seeing are how long each is and what leads the new one.
    pub fn describe(&self) -> String {
        match (&self.old, &self.new) {
            (Some(old), Some(new)) if self.key == "PATH" => format!(
                "PATH: {} entries -> {} entries, first: {}",
                old.split(':').count(),
                new.split(':').count(),
                new.split(':').next().unwrap_or_default()
            ),
            (Some(old), Some(new)) => format!("{}: {} -> {}", self.key, old, new),
            (None, Some(new)) => format!("{}: added, {}", self.key, new),
            (Some(old), None) => format!("{}: removed, was {}", self.key, old),
            (None, None) => format!("{}: unchanged", self.key),
        }
    }
}

/// The keys of a unit this module wrote, in file order, each with its value as a person reads it.
///
/// Line-based, not a real parser, and that is enough because both formats are the ones
/// [`systemd_unit`] and [`launchd_plist`] write: one directive or one plist element per line.
///
/// - **systemd**: every `Name=value` line outside a comment. `Environment=` is keyed by the
///   variable it sets, so PATH, TERM and XDG_STATE_HOME are keys of their own.
/// - **launchd**: every `<key>`, with the element lines up to the next key as its value. Inside
///   `EnvironmentVariables` the variable name is the key; any other nested key is `Parent.Key`.
///   A string's value is its text, and an array's is its strings joined by spaces.
///
/// A key that repeats keeps every value, so a directive written twice compares as a list.
fn unit_keys(contents: &str) -> Vec<(String, String)> {
    let is_plist = contents.trim_start().starts_with("<?xml") || contents.contains("<plist");
    if is_plist {
        plist_keys(contents)
    } else {
        contents
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with(';'))
            .filter_map(|line| {
                let (name, value) = line.split_once('=')?;
                if name == "Environment" {
                    let assignment = match value
                        .strip_prefix('"')
                        .and_then(|rest| rest.strip_suffix('"'))
                    {
                        Some(quoted) => unit_unquote(quoted),
                        None => value.to_owned(),
                    };
                    let (var, value) = assignment.split_once('=')?;
                    Some((var.to_owned(), value.to_owned()))
                } else {
                    Some((name.to_owned(), value.to_owned()))
                }
            })
            .collect()
    }
}

fn plist_keys(contents: &str) -> Vec<(String, String)> {
    let mut keys: Vec<(String, Vec<String>)> = Vec::new();
    // the key whose value the next element lines belong to
    let mut current: Option<usize> = None;
    // the key each open `<dict>` is the value of, `None` for the top-level one
    let mut parents: Vec<Option<String>> = Vec::new();
    let mut in_comment = false;
    for line in contents.lines().map(str::trim) {
        if in_comment {
            in_comment = !line.contains("-->");
            continue;
        }
        if line.starts_with("<!--") {
            in_comment = !line.contains("-->");
            continue;
        }
        if line.starts_with("<?xml")
            || line.starts_with("<!DOCTYPE")
            || line.starts_with("<plist")
            || line == "</plist>"
            || line.is_empty()
        {
            continue;
        }
        if let Some(name) = line
            .strip_prefix("<key>")
            .and_then(|rest| rest.strip_suffix("</key>"))
        {
            let name = xml_unescape(name);
            let name = match parents.last() {
                Some(Some(parent)) if parent != "EnvironmentVariables" => {
                    format!("{}.{}", parent, name)
                },
                _ => name,
            };
            keys.push((name, Vec::new()));
            current = Some(keys.len() - 1);
            continue;
        }
        if line == "<dict>" {
            parents.push(current.map(|index| keys[index].0.clone()));
            current = None;
            continue;
        }
        if line == "</dict>" {
            // back to the key that owns the dictionary, for a dictionary inside an array
            let owner = parents.pop().flatten();
            current = owner.and_then(|owner| keys.iter().rposition(|(name, _)| *name == owner));
            continue;
        }
        if let Some(index) = current {
            if let Some(text) = line
                .strip_prefix("<string>")
                .and_then(|rest| rest.strip_suffix("</string>"))
            {
                keys[index].1.push(xml_unescape(text));
            } else if let Some(number) = line
                .strip_prefix("<integer>")
                .and_then(|rest| rest.strip_suffix("</integer>"))
            {
                keys[index].1.push(number.to_owned());
            } else if line == "<true/>" || line == "<false/>" {
                keys[index]
                    .1
                    .push(line.trim_matches(&['<', '/', '>'][..]).to_owned());
            }
            // `<array>` and `</array>` carry nothing of their own
        }
    }
    keys.into_iter()
        .map(|(name, values)| (name, values.join(" ")))
        .collect()
}

/// The keys whose values differ between two renderings of a unit, in the order the new one has
/// them, then any key only the old one has.
pub fn key_changes(old: &str, new: &str) -> Vec<KeyChange> {
    let collect = |contents: &str| {
        let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
        for (key, value) in unit_keys(contents) {
            match grouped.iter_mut().find(|(name, _)| *name == key) {
                Some((_, values)) => values.push(value),
                None => grouped.push((key, vec![value])),
            }
        }
        grouped
    };
    let old = collect(old);
    let new = collect(new);
    let lookup = |grouped: &[(String, Vec<String>)], key: &str| {
        grouped
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, values)| values.join("; "))
    };
    let mut changes: Vec<KeyChange> = Vec::new();
    for (key, _) in new.iter().chain(old.iter()) {
        if changes.iter().any(|change| change.key == *key) {
            continue;
        }
        let (was, now) = (lookup(&old, key), lookup(&new, key));
        if was != now {
            changes.push(KeyChange {
                key: key.clone(),
                old: was,
                new: now,
            });
        }
    }
    changes
}

/// Compare the installed files against the ones this config would generate.
///
/// Against [`comparison_files`], so the answer is the same from any shell: the environment values
/// the installed unit records are not judged against the asking shell's own.
pub fn unit_drift(
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
) -> Result<UnitDrift, String> {
    Ok(drift_of(&comparison_files(kind, exe, session, extras)?))
}

/// The comparison itself, over files that already carry both halves: what is on disk, and what
/// `contents` says would be written.
pub fn drift_of(files: &[ServiceFile]) -> UnitDrift {
    let present: Vec<&ServiceFile> = files.iter().filter(|file| file.exists()).collect();
    if present.is_empty() {
        return UnitDrift::NotInstalled;
    }
    let drifted: Vec<DriftedFile> = present
        .iter()
        .filter_map(|file| {
            let on_disk = std::fs::read_to_string(&file.path).ok()?;
            (on_disk != file.contents)
                .then(|| DriftedFile::between(&file.path, &on_disk, &file.contents))
        })
        .collect();
    if drifted.is_empty() {
        UnitDrift::Current
    } else {
        UnitDrift::Drifted { files: drifted }
    }
}

/// Write the files and hand them to the init system.
///
/// Idempotent in both directions: a second `enable` over an unchanged install reports
/// [`EnableOutcome::AlreadyEnabled`] and touches nothing, and an `enable` over a changed one
/// rewrites and reloads. The reload matters - both init systems keep the definition they were
/// given rather than the file it came from, so a rewritten file that is not reloaded is a lie on
/// disk.
pub fn enable(
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
    force: bool,
) -> Result<EnableOutcome, String> {
    // Asked BEFORE anything is written, because the fault this prevents is a second launcher
    // existing at all - see [`refusal_to_install_beside`]. `status` has always reported such a job;
    // this is the command that acts on the same fact instead of installing on top of it.
    let beside = jobs_under_another_name(kind, session);
    if !force {
        if let Some(refusal) = refusal_to_install_beside(&beside, session) {
            return Err(refusal);
        }
    }
    let files = enable_files(kind, exe, session, extras)?;
    // Before the short-circuit below, and that placement is the whole of it - see
    // `ensure_launchd_log_dir`.
    ensure_launchd_log_dir(kind, session)?;
    let up_to_date = files.iter().all(|file| file.is_current());
    if up_to_date && job_is_loaded(kind, &files) {
        return Ok(EnableOutcome::AlreadyEnabled);
    }

    let mut written = Vec::new();
    let mut changed = Vec::new();
    for file in &files {
        if file.is_current() {
            continue;
        }
        if let Ok(on_disk) = std::fs::read_to_string(&file.path) {
            changed.push(DriftedFile::between(&file.path, &on_disk, &file.contents));
        }
        ensure_dir(file.path.parent())?;
        std::fs::write(&file.path, &file.contents)
            .map_err(|e| format!("could not write {}: {}", file.path.display(), e))?;
        written.push(file.path.clone());
    }
    load_job(&files)?;
    Ok(EnableOutcome::Enabled {
        written,
        changed,
        beside,
    })
}

/// Make sure launchd can open the log paths the plist names.
///
/// launchd opens them itself and creates neither the directory above them nor the job when it
/// cannot, so a missing log directory stops the session coming up at all - a poor trade for a log.
///
/// Called BEFORE the already-enabled short-circuit, and that placement is the point. The plist can
/// be byte-identical and the job still held while the directory has gone: a cleanup script, a
/// relocated state root, a volume that did not mount. `zellij session enable work` used to print
/// "already enabled" and create nothing, so at the next login the job did not run and the one
/// command the user is told to run said everything was fine.
///
/// Idempotent, so running it on every `enable` costs a `stat` on the ordinary path.
fn ensure_launchd_log_dir(kind: ServiceKind, session: &str) -> Result<(), String> {
    if kind != ServiceKind::Launchd {
        return Ok(());
    }
    let (out, _) = launchd_log_paths(session);
    ensure_dir(out.parent())
}

/// `create_dir_all` over an optional parent, naming the directory in the error.
fn ensure_dir(dir: Option<&Path>) -> Result<(), String> {
    let Some(dir) = dir else {
        return Ok(());
    };
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {}", dir.display(), e))
}

/// Unload the job, then remove the files - in that order.
///
/// The order is the reason this command exists. Both init systems hold a definition of their own
/// once they have been given one, so removing the file first leaves a job that still runs, from a
/// definition nothing on disk describes. launchd is the worse of the two: `bootout` needs the
/// label, and the label lives in the file that has just been deleted.
///
/// What is removed is exactly what `enable` wrote, and that scope is deliberate: a job somebody
/// wrote by hand is their file, and a command that deletes it because the name matched a session
/// would be a command nobody could trust with a `--force`. Such a job is REPORTED instead - saying
/// "nothing to remove" while `status` names the job that is doing the work is the contradiction
/// this fixes.
pub fn disable(kind: ServiceKind, session: &str) -> Result<DisableOutcome, String> {
    // only the paths and the unit names matter here, not the contents, so any exe will do
    let files = service_files(kind, Path::new("zellij"), session, None)?;
    let anything_present = files.iter().any(|file| file.exists());
    let loaded = job_is_loaded(kind, &files);
    let foreign = jobs_under_another_name(kind, session);
    if !anything_present && !loaded {
        return Ok(nothing_of_ours_to_remove(foreign));
    }

    let unloaded = unload_job(&files_to_unload(&files));
    // Removal proceeds even when the unload did not, and that is the whole of this: giving up here
    // left the surviving unit installed AND enabled, and every retry did exactly the same, so
    // `disable` could never reach a clean state without an `rm` by hand. The failure is reported
    // with the outcome instead of in place of it.
    let mut removed = Vec::new();
    for file in &files {
        match std::fs::remove_file(&file.path) {
            Ok(()) => removed.push(file.path.clone()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
            Err(e) => return Err(format!("could not remove {}: {}", file.path.display(), e)),
        }
    }
    // systemd keeps a removed unit in its state until it is told to look again
    let reloaded = reload_after_removal();
    Ok(DisableOutcome::Disabled {
        removed,
        remaining: foreign,
        unload_error: collect_failures([unloaded, reloaded].into_iter()).err(),
    })
}

/// The files `disable` asks the init system to let go of.
///
/// Only the ones that are ON DISK, because `systemctl --user disable --now <unit>` fails for a unit
/// that does not exist - `Failed to disable unit: ... does not exist`, exit 1 - and a half-install
/// is a real state: an `enable` that died between its two writes, a service written before the
/// paired timer existed, a file removed by hand.
///
/// Nothing on disk at all still gets the whole list, because a job can be loaded from a file
/// somebody has since deleted, and that job is exactly the one worth booting out.
fn files_to_unload(files: &[ServiceFile]) -> Vec<ServiceFile> {
    let on_disk: Vec<ServiceFile> = files.iter().filter(|file| file.exists()).cloned().collect();
    if on_disk.is_empty() {
        files.to_vec()
    } else {
        on_disk
    }
}

/// Report the install without changing it.
pub fn status(
    kind: ServiceKind,
    exe: &Path,
    session: &str,
    extras: Option<&SessionServiceOptions>,
) -> Result<ServiceStatus, String> {
    // The comparison rendering, so `stale` agrees with the drift line printed beside it.
    let files = comparison_files(kind, exe, session, extras)?;
    let installed_as = jobs_under_another_name(kind, session);
    let timer_installed_as = timer_under_another_name(kind, session, installed_as.first());
    let (loaded, load_detail) = job_load_state(&files, &installed_as, timer_installed_as.as_ref());
    Ok(ServiceStatus {
        kind,
        installed_as,
        timer_installed_as,
        files: files
            .iter()
            .map(|file| ServiceFileStatus {
                role: file.role,
                path: file.path.clone(),
                present: file.exists(),
                stale: file.exists() && !file.is_current(),
            })
            .collect(),
        loaded,
        load_detail,
    })
}

fn job_is_loaded(_kind: ServiceKind, files: &[ServiceFile]) -> bool {
    // `enable` and `disable` act on the install this build writes, so only its own names decide
    // whether that install is loaded
    job_load_state(files, &[], None).0
}

/// The timer that arms the service keeping `session` up, when it is not the timer this build
/// writes.
///
/// The service is found by behaviour first, and the timer is then found through it. The derived
/// timer name is only fallen back on when the service was itself found under the derived name -
/// otherwise the search would pair a foreign service with this build's own timer, which is the
/// mismatch this exists to end.
fn timer_under_another_name(
    kind: ServiceKind,
    session: &str,
    service: Option<&InstalledJob>,
) -> Option<InstalledTimer> {
    if kind != ServiceKind::Systemd {
        // launchd has no timer: `StartInterval` is a key on the job itself
        return None;
    }
    let service_name = service
        .map(|job| job.name.clone())
        .unwrap_or_else(|| systemd_service_name(session));
    let timers = installed_timers();
    let timer = find_service_timer(&timers, &service_name)?;
    (timer.name != systemd_timer_name(session)).then(|| timer.clone())
}

/// Every timer this build can read.
#[cfg(target_os = "linux")]
fn installed_timers() -> Vec<InstalledTimer> {
    installed_user_timers()
}

#[cfg(not(target_os = "linux"))]
fn installed_timers() -> Vec<InstalledTimer> {
    Vec::new()
}

/// The jobs that keep `session` up under a name this build would not have written.
///
/// Empty on a machine whose install came from this command, which is the ordinary case.
#[cfg(target_os = "linux")]
fn jobs_under_another_name(_kind: ServiceKind, session: &str) -> Vec<InstalledJob> {
    let units = installed_user_units();
    find_session_job(&units, session, &systemd_service_name(session))
        .renamed_jobs()
        .into_iter()
        .cloned()
        .collect()
}

#[cfg(target_os = "macos")]
fn jobs_under_another_name(_kind: ServiceKind, session: &str) -> Vec<InstalledJob> {
    let agents = installed_launch_agents();
    find_session_job(&agents, session, &launchd_label(session))
        .renamed_jobs()
        .into_iter()
        .cloned()
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn jobs_under_another_name(_kind: ServiceKind, _session: &str) -> Vec<InstalledJob> {
    Vec::new()
}

#[cfg(target_os = "linux")]
fn job_load_state(
    files: &[ServiceFile],
    installed_as: &[InstalledJob],
    timer: Option<&InstalledTimer>,
) -> (bool, String) {
    // whether the watchdog is armed is a separate fact from whether it is enabled, and it is the
    // one that decides whether a session that dies at night is back by morning - so a timer found
    // under another name is reported here as well, rather than left out of the sentence that
    // answers the question it answers
    let found_timer = timer.map(|timer| {
        let state = systemctl::is_enabled(&timer.name).unwrap_or_else(|| "unknown".to_owned());
        if systemctl::is_active(&timer.name) {
            format!("{} {} and armed", timer.name, state)
        } else {
            format!("{} {}", timer.name, state)
        }
    });
    // The install this build would write is not the one doing the work, so its unit names say
    // nothing about whether the session is looked after. Report the unit that does it.
    if let Some(job) = installed_as.first() {
        let state = systemctl::is_enabled(&job.name).unwrap_or_else(|| "unknown".to_owned());
        let mut detail = format!("{} {}", job.name, state);
        if let Some(found_timer) = found_timer {
            detail = format!("{}, {}", detail, found_timer);
        }
        return (state == "enabled", detail);
    }
    let states: Vec<String> = files
        .iter()
        .map(|file| {
            let state = systemctl::is_enabled(&file.unit).unwrap_or_else(|| "unknown".to_owned());
            // whether the watchdog is armed is a separate fact from whether it is enabled, and it
            // is the one that decides whether a session that dies at night is back by morning
            if file.role == "timer" && systemctl::is_active(&file.unit) {
                format!("{} {} and armed", file.role, state)
            } else {
                format!("{} {}", file.role, state)
            }
        })
        .collect();
    let mut states = states;
    if let Some(found_timer) = found_timer {
        states.push(found_timer);
    }
    // every unit of the install has to be enabled for the install to be: a service without its
    // timer comes up at login and is never checked again. A timer under another name arms the same
    // service, so it satisfies that half.
    let loaded = files.iter().all(|file| {
        systemctl::is_enabled(&file.unit).as_deref() == Some("enabled")
            || (file.role == "timer"
                && timer.map_or(false, |timer| {
                    systemctl::is_enabled(&timer.name).as_deref() == Some("enabled")
                }))
    });
    (loaded, states.join(", "))
}

#[cfg(target_os = "macos")]
fn job_load_state(
    files: &[ServiceFile],
    installed_as: &[InstalledJob],
    _timer: Option<&InstalledTimer>,
) -> (bool, String) {
    // whichever label carries the job, that is the one to ask launchd about
    let label = installed_as
        .first()
        .map(|job| job.name.clone())
        .or_else(|| files.first().map(|file| file.unit.clone()))
        .unwrap_or_default();
    let loaded = launchctl::job_is_loaded(&label);
    let detail = if loaded {
        format!("{}/{}", launchctl::gui_domain(), label)
    } else {
        format!("not in {}", launchctl::gui_domain())
    };
    (loaded, detail)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn job_load_state(
    _files: &[ServiceFile],
    _installed_as: &[InstalledJob],
    _timer: Option<&InstalledTimer>,
) -> (bool, String) {
    (false, "unsupported init system".to_owned())
}

/// Arm the watchdog FIRST, and let every unit be tried before anything is reported.
///
/// `enable --now` starts the unit as well as enabling it, and the service is a `oneshot` that runs
/// `session up` - so on a machine where `up` is failing, enabling the service fails too. Doing that
/// first and returning on it left the TIMER never enabled, on exactly the machine whose session most
/// needs re-checking: the one thing that would have retried was the casualty of the first attempt.
///
/// So the timer goes first, and the failures are collected rather than returned on. Both units are
/// enabled whatever the other one did, and the caller is told about all of it at once instead of
/// about whichever failed earliest.
#[cfg(target_os = "linux")]
fn load_job(files: &[ServiceFile]) -> Result<(), String> {
    systemctl::daemon_reload()?;
    // `service_files` writes the service first and the timer second, so the reverse is the timer
    // first - the same order `unload_job` uses, and for the same reason
    collect_failures(
        files
            .iter()
            .rev()
            .map(|file| systemctl::enable_now(&file.unit)),
    )
}

/// Run every step, then report all of the failures together.
///
/// A partial install is the fault worth avoiding here; stopping at the first failure is what
/// produces one.
///
/// Ungated on purpose: `disable` calls it on every platform, and gating a helper that an ungated
/// caller reaches is the asymmetry that stops `zellij-utils` building for wasm.
fn collect_failures(results: impl Iterator<Item = Result<(), String>>) -> Result<(), String> {
    let failures: Vec<String> = results.filter_map(Result::err).collect();
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n                 "))
    }
}

#[cfg(target_os = "macos")]
fn load_job(files: &[ServiceFile]) -> Result<(), String> {
    for file in files {
        // launchd refuses to bootstrap a label it already holds, and it would keep the definition
        // it was given rather than the file just written - so a reload is boot out, then in
        if launchctl::job_is_loaded(&file.unit) {
            launchctl::bootout(&file.unit)?;
        }
        launchctl::bootstrap(&file.path)?;
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn load_job(_files: &[ServiceFile]) -> Result<(), String> {
    Err("no init system this build knows how to load a unit into".to_owned())
}

#[cfg(target_os = "linux")]
fn unload_job(files: &[ServiceFile]) -> Result<(), String> {
    // The timer first: stopping the service while its timer still runs invites the timer to start
    // it again between the two commands. Collected rather than returned on, for the mirror of the
    // reason `load_job` collects - a half-install is a real state, and giving up on the first unit
    // that will not disable would leave the other one enabled and remove neither file.
    collect_failures(
        files
            .iter()
            .rev()
            .map(|file| systemctl::disable_now(&file.unit)),
    )
}

#[cfg(target_os = "macos")]
fn unload_job(files: &[ServiceFile]) -> Result<(), String> {
    for file in files {
        if launchctl::job_is_loaded(&file.unit) {
            launchctl::bootout(&file.unit)?;
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn unload_job(_files: &[ServiceFile]) -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "linux")]
fn reload_after_removal() -> Result<(), String> {
    systemctl::daemon_reload()
}

#[cfg(not(target_os = "linux"))]
fn reload_after_removal() -> Result<(), String> {
    Ok(())
}

/// The systemd user manager, addressed as the user - never as root, never system-wide.
#[cfg(target_os = "linux")]
pub mod systemctl {
    use std::process::Command;

    fn run(args: &[&str]) -> Result<String, String> {
        let output = Command::new("systemctl")
            .arg("--user")
            .args(args)
            .output()
            .map_err(|e| format!("could not run systemctl: {}", e))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        } else {
            Err(format!(
                "systemctl --user {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }

    pub fn daemon_reload() -> Result<(), String> {
        run(&["daemon-reload"]).map(|_| ())
    }

    /// The environment the user's manager holds, as `NAME=value` lines.
    ///
    /// `None` when there is no user manager to ask - which is an ordinary state in a container or
    /// over a bare SSH login, not a fault to report.
    pub fn show_environment() -> Option<String> {
        run(&["show-environment"]).ok()
    }

    pub fn enable_now(unit: &str) -> Result<(), String> {
        run(&["enable", "--now", unit]).map(|_| ())
    }

    pub fn disable_now(unit: &str) -> Result<(), String> {
        run(&["disable", "--now", unit]).map(|_| ())
    }

    /// What systemd calls the unit's install state - "enabled", "disabled", "not-found". It exits
    /// non-zero for every answer but "enabled", so the exit status says nothing the word does not.
    pub fn is_enabled(unit: &str) -> Option<String> {
        let output = Command::new("systemctl")
            .args(["--user", "is-enabled", unit])
            .output()
            .ok()?;
        let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!state.is_empty()).then_some(state)
    }

    /// Whether the timer is armed, which is the fact a person wants next after "is it enabled".
    pub fn is_active(unit: &str) -> bool {
        Command::new("systemctl")
            .args(["--user", "is-active", unit])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }
}

/// launchd, in the graphical login session domain - see the plist's own comment for why that
/// domain and no other.
#[cfg(target_os = "macos")]
pub mod launchctl {
    use std::path::Path;
    use std::process::Command;

    pub fn gui_domain() -> String {
        format!("gui/{}", unsafe { libc::getuid() })
    }

    pub fn job_is_loaded(label: &str) -> bool {
        Command::new(crate::session_lifecycle::LAUNCHCTL)
            .args(["print", &format!("{}/{}", gui_domain(), label)])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    pub fn bootstrap(plist: &Path) -> Result<(), String> {
        run(&["bootstrap", &gui_domain(), &plist.display().to_string()])
    }

    pub fn bootout(label: &str) -> Result<(), String> {
        run(&["bootout", &format!("{}/{}", gui_domain(), label)])
    }

    fn run(args: &[&str]) -> Result<(), String> {
        let output = Command::new(crate::session_lifecycle::LAUNCHCTL)
            .args(args)
            .output()
            .map_err(|e| format!("could not run launchctl: {}", e))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "launchctl {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn exe() -> PathBuf {
        PathBuf::from("/usr/local/bin/zellij")
    }

    /// A versioned install: the stable name on PATH is a symlink into the version installed now.
    ///
    /// Unix only, and so are the four tests below it: the helper builds a symlink, and the thing
    /// under test resolves the executable named in a systemd unit or a launchd plist. Neither
    /// exists on Windows, so there is nothing there for these to assert about.
    #[cfg(unix)]
    fn versioned_install() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::TempDir::new().unwrap();
        let versioned = root.path().join("versions/1.2.3/bin");
        let stable_dir = root.path().join("bin");
        std::fs::create_dir_all(&versioned).unwrap();
        std::fs::create_dir_all(&stable_dir).unwrap();
        let real = versioned.join("zellij");
        std::fs::write(&real, b"binary").unwrap();
        let stable = stable_dir.join("zellij");
        std::os::unix::fs::symlink(&real, &stable).unwrap();
        (root, real, stable)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn the_managers_config_home_is_read_out_of_show_environment() {
        let environment = "LANG=en_GB.UTF-8\nXDG_CONFIG_HOME=/home/u/.dotconfig\nPATH=/usr/bin\n";
        assert_eq!(
            environment_value(environment, "XDG_CONFIG_HOME"),
            Some("/home/u/.dotconfig")
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_quoted_value_is_left_unread_rather_than_half_unquoted() {
        // systemd writes `NAME=$'...'` for anything needing an escape; guessing at the unquoted
        // form would install into a directory that does not exist and report success
        let environment = "XDG_CONFIG_HOME=$'/home/u/my config'\n";
        assert_eq!(environment_value(environment, "XDG_CONFIG_HOME"), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn an_absent_variable_is_not_an_empty_path() {
        assert_eq!(environment_value("LANG=C\n", "XDG_CONFIG_HOME"), None);
    }

    #[test]
    #[cfg(unix)]
    fn the_users_own_directory_is_searched_before_the_system_ones() {
        let dirs = unit_search_dirs(ServiceKind::Systemd);
        assert_eq!(
            dirs.first(),
            service_dir(ServiceKind::Systemd).ok().as_ref()
        );
        assert!(dirs.iter().any(|dir| dir == Path::new("/etc/systemd/user")));
        let agents = unit_search_dirs(ServiceKind::Launchd);
        assert!(agents
            .iter()
            .any(|dir| dir == Path::new("/Library/LaunchAgents")));
        // SIP keeps it to Apple's agents: scanning it only forked plutil every watchdog tick
        assert!(!agents
            .iter()
            .any(|dir| dir == Path::new("/System/Library/LaunchAgents")));
    }

    #[test]
    #[cfg(unix)]
    fn a_plist_that_never_says_session_is_not_converted() {
        // the cheap half of the question, asked before plutil is forked for an agent on every pass
        assert!(!could_run_session_up(
            b"bplist00\x00com.apple.somethingelse"
        ));
        assert!(could_run_session_up(
            b"bplist00\x00zellij\x00session\x00up\x00work"
        ));
    }

    /// An install of one unit: what is on disk, against what the generator would write.
    fn installed_unit(
        dir: &tempfile::TempDir,
        on_disk: Option<&str>,
        would_write: &str,
    ) -> Vec<ServiceFile> {
        let path = dir.path().join("zellij-session-work.service");
        if let Some(on_disk) = on_disk {
            std::fs::write(&path, on_disk).unwrap();
        }
        vec![ServiceFile {
            role: "service",
            unit: "zellij-session-work.service".to_owned(),
            path,
            contents: would_write.to_owned(),
        }]
    }

    #[test]
    fn an_unchanged_unit_has_not_drifted() {
        let dir = tempfile::TempDir::new().unwrap();
        let files = installed_unit(&dir, Some("[Service]\n"), "[Service]\n");
        assert_eq!(drift_of(&files), UnitDrift::Current);
    }

    #[test]
    fn a_changed_config_shows_up_as_drift() {
        // the fault is invisible from every other angle: the file is internally fine, the loaded
        // job is internally fine, and only the comparison says anything
        let dir = tempfile::TempDir::new().unwrap();
        let files = installed_unit(&dir, Some("[Service]\nNice=-5\n"), "[Service]\n");
        match drift_of(&files) {
            UnitDrift::Drifted { files } => {
                assert_eq!(files[0].differing_keys(), "Nice differs");
                assert_eq!(files[0].changes[0].describe(), "Nice: removed, was -5");
            },
            other => panic!("expected drift, got {:?}", other),
        }
    }

    /// The memory limits are `service` directives like any other, the swap limit included: the
    /// generated unit carries all three in `[Service]`, and a unit missing the swap limit drifts.
    #[test]
    fn the_memory_and_swap_limits_reach_the_unit_and_their_drift_is_seen() {
        let mut extras = SessionServiceOptions::default();
        for directive in ["MemoryHigh=16G", "MemoryMax=19G", "MemorySwapMax=3G"] {
            extras.add_systemd_directive("service", directive).unwrap();
        }
        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", Some(&extras), None);
        let service = unit
            .split("[Service]\n")
            .nth(1)
            .and_then(|rest| rest.split("\n[").next())
            .expect("a [Service] section");
        for directive in ["MemoryHigh=16G", "MemoryMax=19G", "MemorySwapMax=3G"] {
            assert!(service.lines().any(|line| line == directive), "{}", unit);
        }

        let without_swap = unit.replace("MemorySwapMax=3G\n", "");
        let dir = tempfile::TempDir::new().unwrap();
        let files = installed_unit(&dir, Some(&without_swap), &unit);
        match drift_of(&files) {
            UnitDrift::Drifted { files } => {
                assert_eq!(files[0].differing_keys(), "MemorySwapMax differs");
            },
            other => panic!("expected drift, got {:?}", other),
        }
    }

    /// Every file under `dir`, with its bytes and its modification time, in a stable order.
    fn tree_of(dir: &Path) -> Vec<(PathBuf, Vec<u8>, std::time::SystemTime)> {
        let mut tree: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let bytes = std::fs::read(&path).unwrap_or_default();
                let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
                (path, bytes, modified)
            })
            .collect();
        tree.sort();
        tree
    }

    /// `session enable --dry-run` prints this plan, and the plan is the proof that the dry run
    /// touches nothing: it is worked out over a unit directory holding an installed unit and no
    /// timer, and the directory is byte-for-byte and mtime-for-mtime what it was before. The same
    /// plan names the PATH decision the real `enable` would make.
    #[test]
    fn an_enable_plan_writes_nothing_and_names_the_path_decision() {
        let exe = Path::new("/opt/zellij-dry-run-test/bin/zellij");
        let session = "zellij-dry-run-test-session";
        for kind in [ServiceKind::Systemd, ServiceKind::Launchd] {
            let dir = tempfile::TempDir::new().unwrap();
            let unit_dir = dir.path().join("units");
            std::fs::create_dir(&unit_dir).unwrap();
            // a directory the installed unit records and this shell's PATH lacks, that still exists
            let lacking = dir.path().join("only-in-the-unit");
            std::fs::create_dir(&lacking).unwrap();
            let lacking = lacking.display().to_string();

            // nothing installed: this shell's PATH, and every file new
            let files =
                rendered_files_in(&unit_dir, kind, exe, session, None, Recording::KeepingPath);
            let plan = plan_over(kind, exe, None, files);
            assert_eq!(plan.path, PathDecision::Fresh { installed: false });
            assert!(plan
                .files
                .iter()
                .all(|planned| planned.change == PlannedChange::New));
            assert!(tree_of(&unit_dir).is_empty(), "the plan wrote a file");

            let unit_path = |files: &[ServiceFile]| files[0].path.clone();
            let installed_with = |recorded_path: String| {
                let files =
                    rendered_files_in(&unit_dir, kind, exe, session, None, Recording::Fresh);
                let recorded = RecordedEnv {
                    path: Some(recorded_path),
                    ..RecordedEnv::default()
                };
                let contents = render_unit(kind, exe, session, None, None, &recorded);
                std::fs::write(unit_path(&files), contents).unwrap();
            };

            // this shell adds nothing to the installed PATH: the installed one is kept
            installed_with(format!("{}:{}", service_path(exe), lacking));
            let before = tree_of(&unit_dir);
            let files =
                rendered_files_in(&unit_dir, kind, exe, session, None, Recording::KeepingPath);
            let plan = plan_over(kind, exe, None, files);
            assert_eq!(
                tree_of(&unit_dir),
                before,
                "the plan changed the unit directory"
            );
            assert_eq!(
                plan.path,
                PathDecision::Kept {
                    kept: vec![lacking.clone()]
                },
                "{:?}",
                kind
            );
            assert!(plan.path_value.as_deref().unwrap().contains(&lacking));
            assert_ne!(plan.files[0].change, PlannedChange::New);
            if kind == ServiceKind::Systemd {
                assert_eq!(plan.files[1].change, PlannedChange::New, "the timer");
                assert_eq!(plan.load[0], "systemctl --user daemon-reload");
            }

            // this shell adds a directory the installed PATH lacks: the two are merged
            installed_with(format!("{}:/zellij-dry-run-test-gone", lacking));
            let before = tree_of(&unit_dir);
            let files =
                rendered_files_in(&unit_dir, kind, exe, session, None, Recording::KeepingPath);
            let plan = plan_over(kind, exe, None, files);
            assert_eq!(
                tree_of(&unit_dir),
                before,
                "the plan changed the unit directory"
            );
            assert_eq!(
                plan.path,
                PathDecision::Merged {
                    kept: vec![lacking.clone()]
                },
                "{:?}",
                kind
            );
        }

        // a PATH the config states is written as stated, and no shell's PATH is
        let mut extras = SessionServiceOptions::default();
        extras
            .add_systemd_directive("service", "Environment=PATH=/my/bin")
            .unwrap();
        extras.add_launchd_env("PATH", "/my/bin").unwrap();
        for kind in [ServiceKind::Systemd, ServiceKind::Launchd] {
            let dir = tempfile::TempDir::new().unwrap();
            let files = rendered_files_in(
                dir.path(),
                kind,
                exe,
                session,
                Some(&extras),
                Recording::KeepingPath,
            );
            let plan = plan_over(kind, exe, Some(&extras), files);
            assert_eq!(plan.path, PathDecision::Configured);
            assert_eq!(plan.path_value.as_deref(), Some("/my/bin"));
            assert!(tree_of(dir.path()).is_empty(), "the plan wrote a file");
        }
    }

    /// An install whose file on disk is `on_disk`, compared the way [`comparison_files`] compares
    /// it: rendered for `exe` with the environment values that file records.
    fn compared_install(
        dir: &tempfile::TempDir,
        kind: ServiceKind,
        exe: &Path,
        on_disk: &str,
    ) -> Vec<ServiceFile> {
        let path = dir.path().join("unit");
        std::fs::write(&path, on_disk).unwrap();
        vec![ServiceFile {
            role: "service",
            unit: "unit".to_owned(),
            path,
            contents: render_unit(
                kind,
                exe,
                "work",
                None,
                None,
                &RecordedEnv::in_unit(kind, on_disk),
            ),
        }]
    }

    /// The fault found on a real Mac: doctor over SSH said the agent "is not what this config
    /// writes now", and the same command with the plist's own PATH said `drift none`. The unit was
    /// right. Only the asking shell differed, and following the report would have recorded the SSH
    /// shell's PATH for the next server.
    #[test]
    fn a_unit_recording_another_shells_path_has_not_drifted() {
        for kind in [ServiceKind::Systemd, ServiceKind::Launchd] {
            let dir = tempfile::TempDir::new().unwrap();
            let recorded = RecordedEnv {
                path: Some("/opt/terminal-only/bin:/usr/bin:/bin".to_owned()),
                ..RecordedEnv::default()
            };
            let on_disk = render_unit(kind, &exe(), "work", None, None, &recorded);
            // the asking process renders another PATH, so the old whole-file compare said drift
            assert_ne!(on_disk, service_unit(kind, &exe(), "work", None, None));
            let files = compared_install(&dir, kind, &exe(), &on_disk);
            assert_eq!(drift_of(&files), UnitDrift::Current, "{:?}", kind);
        }
    }

    /// A Mac's PATH, cut down: what an interactive shell recorded, and the thinner PATH a
    /// non-interactive SSH shell has.
    const INTERACTIVE_PATH: &str =
        "/pin:/opt/homebrew/bin:/usr/local/bin:/home/u/.rbenv/shims:/usr/bin:/bin:/usr/sbin:/sbin";
    const SSH_PATH: &str = "/pin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin";

    fn kept(path: &str, kept: &[&str]) -> Option<KeptPath> {
        Some(KeptPath {
            path: path.to_owned(),
            kept: kept.iter().map(|dir| (*dir).to_owned()).collect(),
        })
    }

    #[test]
    fn a_thinner_shell_keeps_the_recorded_path() {
        let everything_exists = |_: &Path| true;
        // a shell that adds nothing keeps the recorded PATH whole, in its own order
        assert_eq!(
            path_to_keep(INTERACTIVE_PATH, SSH_PATH, everything_exists),
            kept(
                INTERACTIVE_PATH,
                &["/usr/local/bin", "/home/u/.rbenv/shims"]
            )
        );
        // the same PATH, or the same set in another order, drops nothing: re-recorded as before
        assert_eq!(
            path_to_keep(INTERACTIVE_PATH, INTERACTIVE_PATH, everything_exists),
            None
        );
        // a dropped directory that is gone from the disk is a cleanup, not a shrink
        assert_eq!(
            path_to_keep(INTERACTIVE_PATH, SSH_PATH, |dir: &Path| {
                dir != Path::new("/usr/local/bin") && dir != Path::new("/home/u/.rbenv/shims")
            }),
            None
        );
        // and only the dropped directories that exist are kept and named
        assert_eq!(
            path_to_keep(INTERACTIVE_PATH, SSH_PATH, |dir: &Path| {
                dir != Path::new("/home/u/.rbenv/shims")
            }),
            kept(
                "/pin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
                &["/usr/local/bin"]
            )
        );
    }

    /// The decision that went wrong on a Mac: a shell that ADDS a directory used to re-record, and
    /// drop everything else it lacked with it.
    #[test]
    fn a_shell_that_adds_a_directory_is_merged_with_the_recorded_path() {
        let everything_exists = |_: &Path| true;
        // (a) adds one, drops several that exist: this shell's PATH, then the dropped directories
        // in recorded order
        assert_eq!(
            path_to_keep(
                INTERACTIVE_PATH,
                "/pin:/home/u/.local/share/mise/shims:/opt/homebrew/bin:/usr/bin:/bin",
                everything_exists
            ),
            kept(
                "/pin:/home/u/.local/share/mise/shims:/opt/homebrew/bin:/usr/bin:/bin\
                 :/usr/local/bin:/home/u/.rbenv/shims:/usr/sbin:/sbin",
                &[
                    "/usr/local/bin",
                    "/home/u/.rbenv/shims",
                    "/usr/sbin",
                    "/sbin"
                ]
            )
        );
        // (b) adds one, drops only directories gone from the disk: this shell's PATH, as before
        assert_eq!(
            path_to_keep(
                INTERACTIVE_PATH,
                "/pin:/new/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin",
                |dir: &Path| {
                    dir != Path::new("/usr/local/bin") && dir != Path::new("/home/u/.rbenv/shims")
                }
            ),
            None
        );
        // adds one and drops nothing: this shell's PATH, as before
        assert_eq!(
            path_to_keep(
                INTERACTIVE_PATH,
                &format!("/new/bin:{}", INTERACTIVE_PATH),
                everything_exists
            ),
            None
        );
    }

    /// fnm's per-shell directory outlives its shell on disk. Existing is no reason to keep it.
    #[test]
    fn a_per_shell_directory_is_not_kept() {
        let recorded =
            "/pin:/home/u/.local/state/fnm_multishells/123_456/bin:/usr/local/bin:/usr/bin";
        assert_eq!(
            path_to_keep(recorded, "/pin:/usr/bin", |_: &Path| true),
            kept("/pin:/usr/local/bin:/usr/bin", &["/usr/local/bin"])
        );
        assert_eq!(
            path_to_keep(recorded, "/pin:/mise/shims:/usr/bin", |_: &Path| true),
            kept(
                "/pin:/mise/shims:/usr/bin:/usr/local/bin",
                &["/usr/local/bin"]
            )
        );
        // the per-shell directory alone is nothing worth keeping
        assert_eq!(
            path_to_keep(
                "/pin:/home/u/.local/state/fnm_multishells/123_456/bin:/usr/bin",
                "/pin:/usr/bin",
                |_: &Path| true
            ),
            None
        );
    }

    /// A Mac's vector from the nkmk.31 rollout, verbatim but for the home directory: the PATH the
    /// running server carried (recorded from a Ghostty terminal), and the one an `enable` over SSH
    /// wrote after mise's shims joined `.profile`. 20 entries became 14.
    #[test]
    fn a_mac_enable_over_ssh_keeps_what_it_dropped() {
        const RECORDED: &str = "/Users/u/Library/Application Support/zellij/bin\
            :/Users/u/.local/state/fnm_multishells/50496_1791169579118/bin\
            :/Users/u/.rbenv/shims:/usr/local/bin:/System/Cryptexes/App/usr/bin\
            :/usr/bin:/bin:/usr/sbin:/sbin:/Library/Apple/usr/bin\
            :/opt/homebrew/opt/gnu-getopt/bin:/opt/homebrew/opt/gnu-sed/libexec/gnubin\
            :/opt/homebrew/opt/coreutils/libexec/gnubin:/opt/homebrew/bin\
            :/Users/u/bin:/Users/u/.local/bin:/Users/u/.cargo/bin:/opt/homebrew/sbin\
            :/Applications/Ghostty.app/Contents/MacOS:/Users/u/.orbstack/bin";
        const SSH: &str = "/Users/u/Library/Application Support/zellij/bin\
            :/Users/u/.local/share/mise/shims\
            :/opt/homebrew/opt/gnu-getopt/bin:/opt/homebrew/opt/gnu-sed/libexec/gnubin\
            :/opt/homebrew/opt/coreutils/libexec/gnubin:/opt/homebrew/bin\
            :/Users/u/bin:/Users/u/.local/bin:/Users/u/.cargo/bin:/opt/homebrew/sbin\
            :/usr/bin:/bin:/usr/sbin:/sbin";
        assert_eq!(RECORDED.split(':').count(), 20);
        assert_eq!(SSH.split(':').count(), 14);
        // every dropped directory existed on that Mac, the stale fnm one included
        let on_that_mac = |_: &Path| true;
        let merged = path_to_keep(RECORDED, SSH, on_that_mac).expect("the merge keeps directories");
        // six of the seven: the fnm one lived for one shell
        assert_eq!(
            merged.kept,
            [
                "/Users/u/.rbenv/shims",
                "/usr/local/bin",
                "/System/Cryptexes/App/usr/bin",
                "/Library/Apple/usr/bin",
                "/Applications/Ghostty.app/Contents/MacOS",
                "/Users/u/.orbstack/bin",
            ]
        );
        assert_eq!(merged.path, format!("{}:{}", SSH, merged.kept.join(":")));
        assert_eq!(merged.path.split(':').count(), 20);
        // and the next `enable` from the same shell keeps the merged PATH as it is
        assert_eq!(
            path_to_keep(&merged.path, SSH, on_that_mac).map(|again| again.path),
            Some(merged.path.clone())
        );
    }

    /// The release runbook's `enable` over SSH, end to end: the unit it writes carries the PATH
    /// the interactive shell recorded, and drift judges it current - so nothing asks for another
    /// `enable` that would record the SSH PATH after all.
    #[test]
    fn an_enable_from_a_thinner_shell_writes_the_recorded_path_and_no_drift() {
        for kind in [ServiceKind::Systemd, ServiceKind::Launchd] {
            let dir = tempfile::TempDir::new().unwrap();
            let interactive = RecordedEnv {
                path: Some(INTERACTIVE_PATH.to_owned()),
                ..RecordedEnv::default()
            };
            let on_disk = render_unit(kind, &exe(), "work", None, None, &interactive);
            let kept = recorded_for_enable(
                RecordedEnv::in_unit(kind, &on_disk),
                SSH_PATH,
                |_: &Path| true,
            );
            let written = render_unit(kind, &exe(), "work", None, None, &kept);
            assert_eq!(
                RecordedEnv::in_unit(kind, &written).path,
                RecordedEnv::in_unit(kind, &on_disk).path,
                "{:?}",
                kind
            );
            let files = compared_install(&dir, kind, &exe(), &written);
            assert_eq!(drift_of(&files), UnitDrift::Current, "{:?}", kind);

            // a shell that adds a directory is written, and what it lacks follows it
            let added = recorded_for_enable(
                RecordedEnv::in_unit(kind, &on_disk),
                "/pin:/new/bin:/usr/bin",
                |_: &Path| true,
            );
            let written = render_unit(kind, &exe(), "work", None, None, &added);
            let path = RecordedEnv::in_unit(kind, &written).path.unwrap();
            assert!(
                path.ends_with(
                    "/pin:/new/bin:/usr/bin:/opt/homebrew/bin:/usr/local/bin\
                     :/home/u/.rbenv/shims:/bin:/usr/sbin:/sbin"
                ),
                "{:?}: {}",
                kind,
                path
            );
        }
    }

    /// A PATH the config states is written as stated, whatever `enable` would keep: the merge is a
    /// rule about the recorded default, not about a machine's stated value.
    #[test]
    fn a_configured_path_is_written_as_stated_by_an_enable_that_keeps_directories() {
        let mut systemd = SessionServiceOptions::default();
        systemd
            .add_systemd_directive("service", "Environment=PATH=/my/bin")
            .unwrap();
        let mut launchd = SessionServiceOptions::default();
        launchd.add_launchd_env("PATH", "/my/bin").unwrap();
        for (kind, extras) in [
            (ServiceKind::Systemd, &systemd),
            (ServiceKind::Launchd, &launchd),
        ] {
            let interactive = RecordedEnv {
                path: Some(INTERACTIVE_PATH.to_owned()),
                ..RecordedEnv::default()
            };
            let kept =
                recorded_for_enable(interactive, "/pin:/mise/shims:/usr/bin", |_: &Path| true);
            assert!(kept.path.is_some(), "{:?}", kind);
            let written = render_unit(kind, &exe(), "work", Some(extras), None, &kept);
            assert_eq!(
                RecordedEnv::in_unit(kind, &written).path.as_deref(),
                Some("/my/bin"),
                "{:?}",
                kind
            );
        }
    }

    #[test]
    fn a_unit_recording_other_log_paths_has_not_drifted() {
        // launchd's log paths hang off the caller's state directory, so a shell with another
        // XDG_STATE_HOME rendered other paths and reported drift on a correct install
        let dir = tempfile::TempDir::new().unwrap();
        let recorded = RecordedEnv {
            path: None,
            out_log: Some("/elsewhere/state/zellij/session-work.out.log".to_owned()),
            err_log: Some("/elsewhere/state/zellij/session-work.err.log".to_owned()),
        };
        let on_disk = render_unit(ServiceKind::Launchd, &exe(), "work", None, None, &recorded);
        let files = compared_install(&dir, ServiceKind::Launchd, &exe(), &on_disk);
        assert_eq!(drift_of(&files), UnitDrift::Current);
        assert_eq!(
            RecordedEnv::in_unit(ServiceKind::Launchd, &on_disk).out_log,
            recorded.out_log
        );
    }

    #[test]
    fn another_binary_is_still_drift_and_names_the_key() {
        // the recorded environment is reused and nothing else is: a unit that execs another build
        // is a real change, and the drift line says which key
        let dir = tempfile::TempDir::new().unwrap();
        let recorded = RecordedEnv {
            path: Some("/usr/bin:/bin".to_owned()),
            ..RecordedEnv::default()
        };
        let old_exe = PathBuf::from("/opt/old/zellij");
        let on_disk = render_unit(
            ServiceKind::Launchd,
            &old_exe,
            "work",
            None,
            None,
            &recorded,
        );
        let files = compared_install(&dir, ServiceKind::Launchd, &exe(), &on_disk);
        let UnitDrift::Drifted { files } = drift_of(&files) else {
            panic!("a changed binary must read as drift");
        };
        let keys: Vec<&str> = files[0].changes.iter().map(|c| c.key.as_str()).collect();
        assert!(keys.contains(&"ProgramArguments"), "{:?}", keys);
        assert!(files[0].differing_keys().contains("ProgramArguments"));
        let arguments = files[0]
            .changes
            .iter()
            .find(|change| change.key == "ProgramArguments")
            .unwrap();
        assert_eq!(
            arguments.describe(),
            "ProgramArguments: /opt/old/zellij session up work -> /usr/local/bin/zellij session up work"
        );
    }

    #[test]
    fn a_systemd_exec_change_is_named_by_directive() {
        let old = "# a comment\n[Service]\nEnvironment=\"PATH=/a:/b\"\nExecStart=\"/old/zellij\" session up \"work\"\n";
        let new = "# another comment\n[Service]\nEnvironment=\"PATH=/c:/a:/b\"\nExecStart=\"/new/zellij\" session up \"work\"\n";
        let changes = key_changes(old, new);
        let keys: Vec<&str> = changes.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["PATH", "ExecStart"]);
        assert_eq!(
            changes[0].describe(),
            "PATH: 2 entries -> 3 entries, first: /c"
        );
    }

    #[test]
    fn a_comment_only_difference_names_no_key() {
        let dir = tempfile::TempDir::new().unwrap();
        let files = installed_unit(&dir, Some("# old\n[Service]\n"), "# new\n[Service]\n");
        let UnitDrift::Drifted { files } = drift_of(&files) else {
            panic!("bytes differ, so it is drift");
        };
        assert_eq!(files[0].differing_keys(), "only its comments differ");
    }

    #[test]
    fn a_recorded_value_survives_systemd_quoting() {
        let unit = format!(
            "Environment={}\n",
            unit_quote("PATH=/opt/a \"b\"\\c:/usr/bin")
        );
        assert_eq!(
            env_in_unit(ServiceKind::Systemd, &unit, "PATH").as_deref(),
            Some("/opt/a \"b\"\\c:/usr/bin")
        );
    }

    #[test]
    fn nothing_installed_is_not_drift() {
        // a machine with no launcher has nothing to have drifted, and reporting drift there would
        // fire on every `up` forever
        let dir = tempfile::TempDir::new().unwrap();
        let files = installed_unit(&dir, None, "[Service]\n");
        assert_eq!(drift_of(&files), UnitDrift::NotInstalled);
    }

    /// The keys the hand-written launch agents this generator is replacing actually carry.
    ///
    /// The audit that had to pass before those files could be retired: every one of them has to be
    /// expressible here, or generating the plist would silently drop something the machine relied
    /// on. `StartInterval`, `RunAtLoad` and `LimitLoadToSessionType` were NOT expressible before -
    /// the generator wrote its own value and refused an extra of the same name - so a hand-written
    /// agent that ticked on any interval but this one could not have been reproduced.
    #[test]
    fn every_key_the_hand_written_agents_used_can_be_configured() {
        let mut extras = SessionServiceOptions::default();
        for (name, value) in [
            (
                "LimitLoadToSessionType",
                PlistValue::String("Background".to_owned()),
            ),
            ("RunAtLoad", PlistValue::Bool(false)),
            ("StartInterval", PlistValue::Integer(300)),
            (
                "WorkingDirectory",
                PlistValue::String("/srv/work".to_owned()),
            ),
            (
                "StandardOutPath",
                PlistValue::String("/tmp/out.log".to_owned()),
            ),
            (
                "StandardErrorPath",
                PlistValue::String("/tmp/err.log".to_owned()),
            ),
        ] {
            extras
                .add_launchd_key(name, value)
                .unwrap_or_else(|e| panic!("{} should be configurable: {}", name, e));
        }
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None);
        for expected in [
            "<key>LimitLoadToSessionType</key>\n    <string>Background</string>",
            "<key>RunAtLoad</key>\n    <false/>",
            "<key>StartInterval</key>\n    <integer>300</integer>",
            "<key>WorkingDirectory</key>\n    <string>/srv/work</string>",
            "<key>StandardOutPath</key>\n    <string>/tmp/out.log</string>",
            "<key>StandardErrorPath</key>\n    <string>/tmp/err.log</string>",
        ] {
            assert!(
                plist.contains(expected),
                "missing {}\nin {}",
                expected,
                plist
            );
        }
        // and each exactly once: a dict with the same key twice is not a plist
        for name in [
            "LimitLoadToSessionType",
            "RunAtLoad",
            "StartInterval",
            "WorkingDirectory",
        ] {
            let tag = format!("<key>{}</key>", name);
            assert_eq!(plist.matches(&tag).count(), 1, "{} appears twice", name);
        }
    }

    #[test]
    fn the_scheduling_keys_keep_their_defaults_when_nothing_configures_them() {
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, None);
        assert!(plist.contains("<key>LimitLoadToSessionType</key>\n    <string>Aqua</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains(&format!(
            "<key>StartInterval</key>\n    <integer>{}</integer>",
            CHECK_INTERVAL_SECS
        )));
    }

    #[test]
    fn an_array_value_is_emitted_as_a_plist_array() {
        let mut extras = SessionServiceOptions::default();
        extras
            .add_launchd_key(
                "WatchPaths",
                PlistValue::Array(vec![
                    PlistValue::String("/one".to_owned()),
                    PlistValue::String("/two".to_owned()),
                ]),
            )
            .unwrap();
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None);
        assert!(
            plist.contains(
                "    <key>WatchPaths</key>\n    <array>\n        <string>/one</string>\n        \
                 <string>/two</string>\n    </array>\n"
            ),
            "{}",
            plist
        );
    }

    #[test]
    fn a_dictionary_value_is_emitted_as_a_plist_dict() {
        let mut extras = SessionServiceOptions::default();
        extras
            .add_launchd_key(
                "KeepAlive",
                PlistValue::Dict(vec![("SuccessfulExit".to_owned(), PlistValue::Bool(false))]),
            )
            .unwrap();
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None);
        assert!(
            plist.contains(
                "    <key>KeepAlive</key>\n    <dict>\n        <key>SuccessfulExit</key>\n        \
                 <false/>\n    </dict>\n"
            ),
            "{}",
            plist
        );
    }

    #[test]
    fn a_nested_value_is_still_xml_escaped() {
        let mut extras = SessionServiceOptions::default();
        extras
            .add_launchd_key(
                "WatchPaths",
                PlistValue::Array(vec![PlistValue::String("<one & two>".to_owned())]),
            )
            .unwrap();
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None);
        assert!(
            plist.contains("<string>&lt;one &amp; two&gt;</string>"),
            "{}",
            plist
        );
    }

    #[test]
    fn a_forbidden_name_nested_in_a_value_is_refused() {
        // the guard is worth nothing if a nesting evades it
        let mut extras = SessionServiceOptions::default();
        let refused = extras.add_launchd_key(
            "Overrides",
            PlistValue::Dict(vec![(
                "ZELLIJ_SOCKET_DIR".to_owned(),
                PlistValue::String("/tmp/elsewhere".to_owned()),
            )]),
        );
        assert!(refused.is_err(), "{:?}", refused);
    }

    #[test]
    fn an_absolute_state_home_is_written_into_the_unit() {
        let directive = state_home_directive(&[], Some(Path::new("/home/u/.state")));
        assert!(
            directive.ends_with("Environment=\"XDG_STATE_HOME=/home/u/.state\"\n"),
            "{}",
            directive
        );
    }

    #[test]
    fn no_state_home_leaves_the_unit_exactly_as_it_was() {
        // both sides then fall through to the same HOME-derived directory, so there is nothing to
        // record and nothing to disagree about
        assert_eq!(state_home_directive(&[], None), "");
    }

    #[test]
    fn a_configured_state_home_replaces_the_recorded_one() {
        let configured = vec!["Environment=XDG_STATE_HOME=/elsewhere".to_owned()];
        assert_eq!(
            state_home_directive(&configured, Some(Path::new("/home/u/.state"))),
            ""
        );
    }

    #[test]
    fn the_log_directory_is_made_where_it_is_missing_and_left_where_it_is_not() {
        let root = std::env::temp_dir().join(format!("zj-logdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("state").join("zellij").join("logs");

        ensure_dir(Some(&nested)).unwrap();
        assert!(nested.is_dir());
        // idempotent, so running it on every `enable` - including the one that changes nothing
        // else - costs a stat rather than an error
        ensure_dir(Some(&nested)).unwrap();
        assert!(nested.is_dir());
        ensure_dir(None).unwrap();

        // systemd writes to the journal, so there is no directory for this to make
        ensure_launchd_log_dir(ServiceKind::Systemd, "work").unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_half_installed_pair_is_unloaded_by_the_half_that_is_there() {
        let root = std::env::temp_dir().join(format!("zj-unload-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = |role: &'static str, name: &str| ServiceFile {
            role,
            unit: name.to_owned(),
            path: root.join(name),
            contents: String::new(),
        };
        let service = file("service", "zellij-session-work.service");
        let timer = file("timer", "zellij-session-work.timer");
        std::fs::write(&service.path, "[Service]\n").unwrap();

        // `systemctl --user disable --now <unit>` fails for a unit that does not exist, and the
        // failure used to abort `disable` before it removed anything - so the service stayed
        // installed and enabled, and every retry did the same
        let files = vec![service.clone(), timer.clone()];
        assert_eq!(
            files_to_unload(&files)
                .iter()
                .map(|file| file.unit.clone())
                .collect::<Vec<_>>(),
            vec!["zellij-session-work.service".to_owned()]
        );

        // nothing on disk is the other real state: a job loaded from a file since deleted, which
        // is exactly the one worth booting out
        std::fs::remove_file(&service.path).unwrap();
        assert_eq!(files_to_unload(&files).len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// systemd splits `ExecStart=` and `Environment=` into space-separated words, so one space in
    /// a path used to break both at once: `ExecStart=/opt/my tools/zellij ...` execs `/opt/my`,
    /// and `Environment=PATH=/opt/my tools:...` sets `PATH=/opt/my` and discards the rest as
    /// "invalid environment assignment" - after which every layout `command`, `zellij run --` and
    /// `copy_command` fails with "command not found" beside an interactive pane that works.
    #[test]
    fn a_space_in_the_path_does_not_split_the_unit_into_two_words() {
        let spaced = Path::new("/opt/my tools/zellij");
        let unit = service_unit(ServiceKind::Systemd, spaced, "my session", None, None);

        assert!(
            unit.contains("ExecStart=\"/opt/my tools/zellij\" session up \"my session\"\n"),
            "{}",
            unit
        );
        assert!(
            unit.contains(&format!("Environment=\"PATH={}\"\n", service_path(spaced))),
            "{}",
            unit
        );

        // and the unit still reads back as the job it is - `word_spans` takes the quotes off, so
        // `installed_session_exe` and the "is a launcher already installed" scan still answer
        let exec = parse_unit_exec_start(&unit).expect("an ExecStart to read");
        assert_eq!(session_up_exe(&exec), Some("/opt/my tools/zellij"));
        assert_eq!(session_up_target(&exec), Some("my session"));
    }

    #[test]
    fn a_recorded_state_home_is_read_back_out_of_the_unit_it_was_written_into() {
        for kind in [ServiceKind::Systemd, ServiceKind::Launchd] {
            let recorded = PathBuf::from("/home/u/.local/state");
            let unit = service_unit(kind, &exe(), "work", None, Some(&recorded));
            let read_back = state_home_in_unit(kind, &unit);
            assert_eq!(read_back.as_deref(), Some("/home/u/.local/state"));
            // the whole point of reading it back: regenerating from the RECORDED value is
            // byte-identical, so drift cannot fire in a process that exports nothing
            assert_eq!(
                service_unit(
                    kind,
                    &exe(),
                    "work",
                    None,
                    read_back.map(PathBuf::from).as_deref()
                ),
                unit
            );
            // and regenerating from an empty environment, which is what used to happen, does not
            assert_ne!(service_unit(kind, &exe(), "work", None, None), unit);
        }
    }

    #[test]
    fn a_unit_recording_no_state_home_reads_back_as_none() {
        for kind in [ServiceKind::Systemd, ServiceKind::Launchd] {
            let unit = service_unit(kind, &exe(), "work", None, None);
            assert_eq!(state_home_in_unit(kind, &unit), None);
        }
    }

    #[test]
    fn a_quoted_environment_line_is_read_back_without_its_quotes() {
        // systemd accepts `Environment="NAME=value"`, so a hand-edited unit - or one written by a
        // build that quotes what it emits - has to read back the same as an unquoted one
        assert_eq!(
            state_home_in_unit(
                ServiceKind::Systemd,
                "[Service]\nEnvironment=\"XDG_STATE_HOME=/home/u/.state\"\n"
            )
            .as_deref(),
            Some("/home/u/.state")
        );
    }

    #[test]
    fn a_state_home_needing_xml_escaping_round_trips_through_the_plist() {
        let recorded = PathBuf::from("/home/u&b/.state");
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, Some(&recorded));
        assert!(plist.contains("<string>/home/u&amp;b/.state</string>"));
        assert_eq!(
            state_home_in_unit(ServiceKind::Launchd, &plist).as_deref(),
            Some("/home/u&b/.state")
        );
    }

    #[test]
    #[cfg(unix)]
    fn the_stable_name_on_path_is_preferred_to_the_version_it_points_at() {
        let (_root, real, stable) = versioned_install();
        let stable_dir = stable.parent().unwrap().to_path_buf();
        assert_eq!(
            resolve_service_exe(None, None, &real, &[stable_dir]),
            ServiceExe::Stable(stable)
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_path_entry_that_is_a_different_binary_is_not_this_one() {
        let (_root, real, stable) = versioned_install();
        // another zellij, earlier on PATH: same name, its own file
        let other_dir = stable.parent().unwrap().parent().unwrap().join("other");
        std::fs::create_dir_all(&other_dir).unwrap();
        std::fs::write(other_dir.join("zellij"), b"another binary").unwrap();
        assert_eq!(
            resolve_service_exe(None, None, &real, &[other_dir]),
            ServiceExe::Resolved(real.canonicalize().unwrap())
        );
    }

    /// Two builds on one machine, which is the case that used to give the wrong answer. `zellij` on
    /// PATH is the stock build's, so the same-name probe finds somebody else's file - but this
    /// build's own stable name is on the same PATH under another spelling, and a unit naming that
    /// survives the upgrade the versioned path does not.
    #[test]
    #[cfg(unix)]
    fn a_stable_name_on_path_counts_even_when_another_build_owns_the_plain_name() {
        let (root, real, stable) = versioned_install();
        let stable_dir = stable.parent().unwrap().to_path_buf();
        // the stock build, linked under the plain name, in the same directory
        let stock = root.path().join("versions/9.9.9/bin");
        std::fs::create_dir_all(&stock).unwrap();
        std::fs::write(stock.join("zellij"), b"the stock build").unwrap();
        std::fs::remove_file(&stable).unwrap();
        std::os::unix::fs::symlink(stock.join("zellij"), &stable).unwrap();
        // and this build beside it, under a name of its own
        let ours = stable_dir.join("zellij-nkmk");
        std::os::unix::fs::symlink(&real, &ours).unwrap();

        assert_eq!(
            resolve_service_exe(None, None, &real, &[stable_dir]),
            ServiceExe::Stable(ours)
        );
    }

    /// The negative control for the scan: a directory holding neither name that leads here is not a
    /// directory this binary is on, and the answer stays the honest `Resolved` that warns.
    #[test]
    #[cfg(unix)]
    fn scanning_a_path_directory_does_not_invent_a_stable_name() {
        let (root, real, _stable) = versioned_install();
        let unrelated = root.path().join("unrelated");
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(unrelated.join("zellij"), b"another binary").unwrap();
        std::fs::write(unrelated.join("zellij-nkmk"), b"and another").unwrap();
        assert_eq!(
            resolve_service_exe(None, None, &real, &[unrelated]),
            ServiceExe::Resolved(real.canonicalize().unwrap())
        );
    }

    /// The pin beats the stable name deliberately: that name is a symlink, and a symlink holds no
    /// macOS permission grant of its own - the grant follows it to the versioned file the next
    /// upgrade deletes.
    #[test]
    #[cfg(unix)]
    fn the_pinned_copy_is_preferred_to_the_stable_name_on_path() {
        let (_root, real, stable) = versioned_install();
        let stable_dir = stable.parent().unwrap().to_path_buf();
        let pinned = PathBuf::from("/data/zellij/bin/zellij");
        assert_eq!(
            resolve_service_exe(None, Some(pinned.clone()), &real, &[stable_dir]),
            ServiceExe::Pinned(pinned)
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_path_typed_for_this_command_still_beats_the_pin_in_the_config() {
        let (_root, real, _stable) = versioned_install();
        let given = PathBuf::from("/opt/zellij/bin/zellij");
        assert_eq!(
            resolve_service_exe(
                Some(given.clone()),
                Some(PathBuf::from("/data/zellij/bin/zellij")),
                &real,
                &[]
            ),
            ServiceExe::Given(given)
        );
    }

    #[test]
    fn the_canonical_pin_is_the_platforms_own_data_directory() {
        let path = canonical_pinned_exe().expect("a home directory in the test environment");
        assert!(path.is_absolute());
        assert!(path.ends_with("zellij/bin/zellij"), "{}", path.display());
        // and the data directory, not zellij's own XDG-derived config or cache locations
        let data = directories::BaseDirs::new()
            .unwrap()
            .data_dir()
            .to_path_buf();
        assert!(path.starts_with(data), "{}", path.display());
    }

    #[test]
    #[cfg(unix)]
    fn no_pin_means_an_interactive_launch_starts_the_server_it_already_is() {
        assert_eq!(server_exe_for_interactive_launch(None, None), None);
        let options = SessionServiceOptions::default();
        assert_eq!(
            server_exe_for_interactive_launch(Some(&options), None),
            None
        );
    }

    #[test]
    fn a_pin_the_launcher_does_not_run_is_inert_for_an_interactive_launch_too() {
        let pinned = Path::new("/Users/u/Library/Application Support/zellij/bin/zellij");

        // `pin_exe` turned on after `session enable`, so the unit still names the package path.
        // `session up` prints "Nothing was copied" for this and used to copy 40 MB to the pin and
        // serve the session from it on the next line, in the same process.
        assert!(!pin_applies_to_interactive_launch(
            pinned,
            Some("/opt/homebrew/bin/zellij")
        ));

        // the launcher runs the pin: it is the path with the grants, and the right one to serve
        assert!(pin_applies_to_interactive_launch(pinned, pinned.to_str()));

        // no launcher installed at all - nothing to disagree with, so the pin applies as before
        assert!(pin_applies_to_interactive_launch(pinned, None));
    }

    #[test]
    #[cfg(unix)]
    fn a_pin_that_names_the_running_binary_redirects_nothing() {
        // the launcher's own server IS the pinned copy, and copying a file over itself would
        // truncate the binary that is running
        let mut options = SessionServiceOptions::default();
        options.pin_exe = Some(PinnedExe::At(std::env::current_exe().unwrap()));
        assert_eq!(
            server_exe_for_interactive_launch(Some(&options), None),
            None
        );
    }

    #[test]
    fn a_named_pin_path_is_taken_as_written() {
        let named = PathBuf::from("/opt/zellij/bin/zellij");
        assert_eq!(PinnedExe::At(named.clone()).path().unwrap(), named);
    }

    #[test]
    fn a_pin_only_config_still_writes_nothing_into_the_unit() {
        let mut options = SessionServiceOptions::default();
        options.pin_exe = Some(PinnedExe::Canonical);
        // it decides which binary the unit names, which is not a directive the unit carries
        assert!(!options.has_unit_extras());
        // but it is not "nothing configured" either, or it would never be written back out
        assert!(!options.is_empty());
    }

    #[test]
    fn the_binary_a_job_runs_is_read_from_argv_and_from_a_shell_line() {
        let argv: Vec<String> = ["/data/zellij/bin/zellij", "session", "up", "work"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(session_up_exe(&argv), Some("/data/zellij/bin/zellij"));

        // the commonest hand-written agent, where the whole command line is one argument
        let shell: Vec<String> = [
            "/bin/sh",
            "-c",
            "exec /opt/homebrew/bin/zellij session up work",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(session_up_exe(&shell), Some("/opt/homebrew/bin/zellij"));

        // a job that names no binary before the subcommand names none, rather than one made up
        let bare: Vec<String> = ["session", "up", "work"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(session_up_exe(&bare), None);
    }

    /// A LaunchAgent that runs `zellij --layout <file> session up <name>` read the layout file as
    /// its binary, so `pin_exe` warned every tick and the restart preflight ran the layout file.
    #[test]
    fn global_options_before_the_subcommand_are_not_the_binary() {
        let to_vec = |words: &[&str]| words.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        let layout = to_vec(&[
            "/opt/homebrew/bin/zellij",
            "--layout",
            "/srv/project/layout.kdl",
            "session",
            "up",
            "work",
        ]);
        assert_eq!(session_up_exe(&layout), Some("/opt/homebrew/bin/zellij"));
        assert_eq!(session_up_target(&layout), Some("work"));

        let mixed = to_vec(&[
            "/data/zellij/bin/zellij",
            "-c",
            "/etc/zj.kdl",
            "--debug",
            "--layout=/tmp/l.kdl",
            "session",
            "up",
            "work",
        ]);
        assert_eq!(session_up_exe(&mixed), Some("/data/zellij/bin/zellij"));

        let shell = to_vec(&[
            "/bin/sh",
            "-c",
            "exec /opt/homebrew/bin/zellij --layout '/my dir/l.kdl' session up work",
        ]);
        assert_eq!(session_up_exe(&shell), Some("/opt/homebrew/bin/zellij"));

        // a wrapper's own flag that is spelt like a zellij value flag does not swallow the binary
        let caffeinate = to_vec(&[
            "/usr/bin/caffeinate",
            "-s",
            "/opt/homebrew/bin/zellij",
            "session",
            "up",
            "work",
        ]);
        assert_eq!(
            session_up_exe(&caffeinate),
            Some("/opt/homebrew/bin/zellij")
        );

        // a cluster of short flags that ends in a value flag takes the value
        let cluster = to_vec(&[
            "/opt/z/zellij",
            "-dl",
            "/srv/l.kdl",
            "session",
            "up",
            "work",
        ]);
        assert_eq!(session_up_exe(&cluster), Some("/opt/z/zellij"));

        // a renamed binary is still found when nothing is named zellij
        let renamed = to_vec(&[
            "/opt/zj-dev",
            "--layout",
            "/srv/l.kdl",
            "session",
            "up",
            "work",
        ]);
        assert_eq!(session_up_exe(&renamed), Some("/opt/zj-dev"));

        // options with no binary in front name none
        let options_only = to_vec(&["--layout", "l.kdl", "session", "up", "work"]);
        assert_eq!(session_up_exe(&options_only), None);
    }

    /// Turning `pin_exe` on AFTER `session enable` is the state that looks like the feature does not
    /// work: the config asks for a pinned copy and the launcher still runs the package's own path.
    #[test]
    fn a_launcher_running_another_binary_is_a_mismatch_naming_both_paths() {
        let pinned = Path::new("/data/zellij/bin/zellij");
        assert_eq!(
            pin_state(pinned, Some("/opt/homebrew/bin/zellij")),
            PinState::Mismatch {
                configured: pinned.to_path_buf(),
                installed: "/opt/homebrew/bin/zellij".to_owned(),
            }
        );
    }

    #[test]
    fn the_recorded_path_is_what_is_refreshed_even_before_the_copy_exists() {
        let pinned = Path::new("/data/zellij/bin/zellij");
        // the unit records it, and it is returned as the unit spells it
        assert_eq!(
            pin_state(pinned, Some("/data/zellij/bin/zellij")),
            PinState::Recorded(pinned.to_path_buf())
        );
        // nothing installed records anything, so the configured path is what `enable` would write
        assert_eq!(
            pin_state(pinned, None),
            PinState::Unrecorded(pinned.to_path_buf())
        );
    }

    /// Two spellings of one file agree. A launcher written by hand may name the copy through a
    /// symlinked home directory, and calling that a mismatch would send the reader after a fault
    /// that is not there.
    #[test]
    #[cfg(unix)]
    fn two_spellings_of_the_pinned_copy_are_not_a_mismatch() {
        let root = tempfile::TempDir::new().unwrap();
        let real_dir = root.path().join("data/zellij/bin");
        std::fs::create_dir_all(&real_dir).unwrap();
        let pinned = real_dir.join("zellij");
        std::fs::write(&pinned, b"binary").unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(root.path().join("data"), &link).unwrap();
        let through_link = link.join("zellij/bin/zellij");

        assert_eq!(
            pin_state(&pinned, through_link.to_str()),
            PinState::Recorded(through_link)
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_path_the_user_named_wins() {
        let (_root, real, stable) = versioned_install();
        let stable_dir = stable.parent().unwrap().to_path_buf();
        let given = PathBuf::from("/opt/zellij/bin/zellij");
        assert_eq!(
            resolve_service_exe(Some(given.clone()), None, &real, &[stable_dir]),
            ServiceExe::Given(given)
        );
    }

    #[test]
    #[cfg(unix)]
    fn with_nothing_on_path_the_unit_still_gets_an_absolute_path() {
        let (_root, real, _stable) = versioned_install();
        let exe = resolve_service_exe(None, None, &real, &[]);
        assert_eq!(exe, ServiceExe::Resolved(real.canonicalize().unwrap()));
        assert!(exe.path().is_absolute());
    }

    #[test]
    fn each_session_has_its_own_launchd_job() {
        assert_eq!(launchd_label("work"), "dev.zellij.session.work");
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, None);
        assert!(plist.contains(&format!(
            "<key>Label</key>\n    <string>{}</string>",
            launchd_label("work")
        )));
        // what `zellij session up` will ask launchd for is what the install line loads
        assert!(plist.contains(&format!("gui/$(id -u)/{}", launchd_label("work"))));
    }

    #[test]
    fn each_session_has_its_own_systemd_units() {
        assert_eq!(systemd_service_name("work"), "zellij-session-work.service");
        assert_eq!(systemd_timer_name("work"), "zellij-session-work.timer");
        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", None, None);
        // the install line has to name the file the installer writes, or a hand install lands
        // somewhere `zellij session status` never looks
        assert!(unit.contains("systemctl --user enable --now zellij-session-work.service"));
    }

    /// The plist gets its watchdog from a key on the job itself. Without a matching timer the same
    /// command on Linux would only try at login, and the two platforms would behave differently in
    /// exactly the case the unit exists for.
    #[test]
    fn the_linux_timer_re_checks_as_often_as_the_plist_does() {
        let timer = systemd_timer("work");
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, None);
        assert!(timer.contains(&format!("OnUnitActiveSec={}", CHECK_INTERVAL_SECS)));
        assert!(timer.contains("Unit=zellij-session-work.service"));
        assert!(plist.contains(&format!(
            "<key>StartInterval</key>\n    <integer>{}</integer>",
            CHECK_INTERVAL_SECS
        )));
    }

    #[test]
    fn a_systemd_install_is_the_service_and_its_timer() {
        let files = service_files(ServiceKind::Systemd, &exe(), "work", None).unwrap();
        let names: Vec<&str> = files.iter().map(|file| file.unit.as_str()).collect();
        assert_eq!(
            names,
            ["zellij-session-work.service", "zellij-session-work.timer"]
        );
        // the service is written first: a timer loaded before the unit it triggers is a timer
        // systemd cannot start
        assert_eq!(files[0].role, "service");
    }

    #[test]
    fn a_launchd_install_is_one_plist_named_by_its_label() {
        let files = service_files(ServiceKind::Launchd, &exe(), "work", None).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].unit, launchd_label("work"));
        assert_eq!(
            files[0].path.file_name().unwrap().to_string_lossy(),
            format!("{}.plist", launchd_label("work"))
        );
    }

    fn job(name: &str, exec: &[&str]) -> InstalledJob {
        InstalledJob {
            name: name.to_owned(),
            path: PathBuf::from(format!("/agents/{}", name)),
            exec: exec.iter().map(|argument| (*argument).to_owned()).collect(),
        }
    }

    fn timer(name: &str, unit_file: &str) -> InstalledTimer {
        InstalledTimer {
            name: name.to_owned(),
            path: PathBuf::from(format!("/units/{}", name)),
            starts: timer_target(unit_file, name),
        }
    }

    /// The ordinary hand-written pair: the timer says which service it starts.
    #[test]
    fn a_timer_is_found_through_the_service_its_unit_key_names() {
        let timers = [timer(
            "my-session.timer",
            "[Timer]\nOnUnitActiveSec=60\nUnit=my-session.service\n",
        )];
        let found = find_service_timer(&timers, "my-session.service").expect("must find the timer");
        assert_eq!(found.name, "my-session.timer");
    }

    /// `Unit=` is optional. A timer that omits it starts the service of the same basename, and a
    /// hand-written pair very often relies on exactly that.
    #[test]
    fn a_timer_without_a_unit_key_starts_the_service_of_its_own_name() {
        let timers = [timer("my-session.timer", "[Timer]\nOnUnitActiveSec=60\n")];
        assert_eq!(timers[0].starts, "my-session.service");
        assert!(find_service_timer(&timers, "my-session.service").is_some());
    }

    /// The case that produced the wrong output: the service is found by behaviour under a name this
    /// build did not choose, and the timer that arms it is named after IT, not after this build's
    /// unit. Deriving the timer name called it missing while it was firing every minute.
    #[test]
    fn a_renamed_timer_is_found_through_a_renamed_service() {
        let jobs = [job(
            "my-session.service",
            &["/usr/bin/zellij", "session", "up", "work"],
        )];
        let service = find_session_job(&jobs, "work", &systemd_service_name("work"))
            .job()
            .expect("the service is found by what it runs");
        assert_eq!(service.name, "my-session.service");
        let timers = [timer(
            "my-session.timer",
            "[Timer]\nUnit=my-session.service\n",
        )];
        let found = find_service_timer(&timers, &service.name).expect("must find the timer");
        assert_eq!(found.name, "my-session.timer");
        // and it is not the name this build would have written, which is what `status` says
        assert_ne!(found.name, systemd_timer_name("work"));
    }

    #[test]
    fn a_service_with_no_timer_finds_none() {
        assert_eq!(find_service_timer(&[], "my-session.service"), None);
    }

    /// A timer pointing at another service is another watchdog. Matching it would report a session
    /// as looked after by a job that never touches it.
    #[test]
    fn a_timer_that_starts_a_different_service_is_not_the_timer() {
        let timers = [
            timer("backup.timer", "[Timer]\nUnit=backup.service\n"),
            timer("other.timer", "[Timer]\nOnUnitActiveSec=60\n"),
        ];
        assert_eq!(find_service_timer(&timers, "my-session.service"), None);
    }

    /// A commented-out directive is not a directive, and neither is a key of another name that ends
    /// in one - the same two ways a naive search reads `ExecStart` wrongly.
    #[test]
    fn a_commented_unit_key_leaves_the_default_in_force() {
        assert_eq!(
            timer_target(
                "[Timer]\n# Unit=commented-out.service\nOnUnitActiveSec=60\n",
                "my-session.timer"
            ),
            "my-session.service"
        );
    }

    /// `status` has always reported a job installed under another name. Installing a second job
    /// beside it is what produces the login race: both start, one creates the server and the other
    /// refuses to create a second and is left failed.
    #[test]
    fn an_install_is_refused_beside_a_job_that_already_does_the_work() {
        let jobs = [job(
            "com.example.my-terminal",
            &["/usr/local/bin/zellij", "session", "up", "work"],
        )];
        let refusal = refusal_to_install_beside(&jobs, "work").expect("must refuse");
        assert!(refusal.contains("com.example.my-terminal"));
        assert!(refusal.contains("/agents/com.example.my-terminal"));
        // and it says which job is which: `session disable` takes back what `enable` wrote, so it
        // is not the way to remove somebody else's file
        assert!(refusal.contains("--force"));
        assert!(refusal.contains("will not touch"));
    }

    #[test]
    fn every_job_that_does_the_work_is_named_in_the_refusal() {
        let jobs = [
            job(
                "com.example.one",
                &["/usr/bin/zellij", "session", "up", "work"],
            ),
            job(
                "com.example.two",
                &["/usr/bin/zellij", "session", "up", "work"],
            ),
        ];
        let refusal = refusal_to_install_beside(&jobs, "work").expect("must refuse");
        assert!(refusal.contains("com.example.one"));
        assert!(refusal.contains("com.example.two"));
    }

    #[test]
    fn nothing_is_refused_on_the_ordinary_machine() {
        assert_eq!(refusal_to_install_beside(&[], "work"), None);
    }

    /// The contradiction this fixes: `status` naming the job that keeps the session up while
    /// `disable` calls the same machine "nothing installed".
    #[test]
    fn disable_names_the_foreign_job_rather_than_calling_it_nothing() {
        let foreign = vec![job(
            "com.example.my-terminal",
            &["/usr/local/bin/zellij", "session", "up", "work"],
        )];
        assert_eq!(
            nothing_of_ours_to_remove(foreign.clone()),
            DisableOutcome::NotOurs { jobs: foreign }
        );
        // and removal is still scoped to what `enable` wrote: the outcome carries the job to
        // report, not a file to delete
        assert_eq!(
            nothing_of_ours_to_remove(Vec::new()),
            DisableOutcome::NotInstalled
        );
    }

    #[test]
    fn the_job_this_build_installed_is_found_by_its_own_name() {
        let jobs = [job(
            &launchd_label("work"),
            &["/usr/local/bin/zellij", "session", "up", "work"],
        )];
        assert_eq!(
            find_session_job(&jobs, "work", &launchd_label("work")),
            SessionJob::Installed(&jobs[0])
        );
    }

    /// The case the derived name misses entirely: an agent installed by hand, or by anything older
    /// than this command, doing the job under a name of its author's choosing.
    #[test]
    fn a_job_under_another_name_is_still_the_job() {
        let jobs = [job(
            "com.example.my-terminal",
            &["/usr/local/bin/zellij", "session", "up", "work"],
        )];
        let found = find_session_job(&jobs, "work", &launchd_label("work"));
        assert_eq!(found, SessionJob::InstalledAs(&jobs[0]));
        assert_eq!(found.renamed(), Some(&jobs[0]));
    }

    #[test]
    fn a_job_for_another_session_is_not_this_session_s() {
        let jobs = [
            job(
                "com.example.one",
                &["/usr/bin/zellij", "session", "up", "notes"],
            ),
            job(
                "com.example.two",
                &["/usr/bin/zellij", "session", "up", "work-notes"],
            ),
        ];
        assert_eq!(
            find_session_job(&jobs, "work", &launchd_label("work")),
            SessionJob::NotInstalled
        );
    }

    #[test]
    fn a_job_running_another_subcommand_is_not_a_match() {
        let jobs = [
            job(
                "com.example.down",
                &["/usr/bin/zellij", "session", "down", "work"],
            ),
            job("com.example.attach", &["/usr/bin/zellij", "attach", "work"]),
            job(
                "com.example.action",
                &["/usr/bin/zellij", "-s", "work", "action", "dump-screen"],
            ),
        ];
        assert_eq!(
            find_session_job(&jobs, "work", &launchd_label("work")),
            SessionJob::NotInstalled
        );
    }

    /// argv[0] is whatever the author put in front: a wrapper, an environment shim, a scheduler.
    /// The subcommand is what identifies the job, and the binary need not even be called zellij.
    #[test]
    fn a_wrapper_in_front_of_the_binary_does_not_hide_the_job() {
        let jobs = [
            job(
                "com.example.wrapped",
                &[
                    "/usr/bin/env",
                    "-i",
                    "/opt/builds/zj-nightly",
                    "session",
                    "up",
                    "work",
                ],
            ),
            job(
                "com.example.restoring",
                &[
                    "/usr/bin/zellij",
                    "session",
                    "up",
                    "--restore",
                    "3",
                    "other",
                ],
            ),
        ];
        assert_eq!(
            find_session_job(&jobs, "work", &launchd_label("work")),
            SessionJob::InstalledAs(&jobs[0])
        );
        // and the value of an option is not read as the session name
        assert_eq!(
            find_session_job(&jobs, "3", &launchd_label("3")),
            SessionJob::NotInstalled
        );
        assert_eq!(
            find_session_job(&jobs, "other", &launchd_label("other")),
            SessionJob::InstalledAs(&jobs[1])
        );
    }

    #[test]
    fn several_jobs_for_one_session_are_all_reported() {
        let jobs = [
            job(
                "com.example.second",
                &["/usr/bin/zellij", "session", "up", "work"],
            ),
            job(
                "com.example.first",
                &["/usr/bin/zellij", "session", "up", "work"],
            ),
        ];
        let found = find_session_job(&jobs, "work", &launchd_label("work"));
        assert_eq!(found, SessionJob::Ambiguous(vec![&jobs[1], &jobs[0]]));
        // one of them is acted on, and both are named so that the choice is not made in silence
        assert_eq!(found.job(), Some(&jobs[1]));
        assert_eq!(found.renamed_jobs().len(), 2);
    }

    /// This build's own name settles it: an install it wrote is never reported as an oddity just
    /// because something else on the machine runs the same command.
    #[test]
    fn the_derived_name_wins_over_the_others() {
        let jobs = [
            job(
                "com.example.other",
                &["/usr/bin/zellij", "session", "up", "work"],
            ),
            job(
                &launchd_label("work"),
                &["/usr/bin/zellij", "session", "up", "work"],
            ),
        ];
        let found = find_session_job(&jobs, "work", &launchd_label("work"));
        assert_eq!(found, SessionJob::Installed(&jobs[1]));
        assert!(found.renamed().is_none());
    }

    #[test]
    fn with_nothing_installed_nothing_is_found() {
        assert_eq!(
            find_session_job(&[], "work", &launchd_label("work")),
            SessionJob::NotInstalled
        );
        // a job that names no session takes it from the config, which cannot be read from here
        let jobs = [job(
            "com.example.bare",
            &["/usr/bin/zellij", "session", "up"],
        )];
        assert_eq!(
            find_session_job(&jobs, "work", &launchd_label("work")),
            SessionJob::NotInstalled
        );
    }

    /// What this build writes has to be readable by what this build reads, or the whole lookup is
    /// theoretical.
    #[test]
    fn the_generated_units_are_read_back_as_the_jobs_they_are() {
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras()), None);
        let (label, arguments) = parse_launch_agent(&plist).unwrap();
        assert_eq!(label, launchd_label("work"));
        assert_eq!(session_up_target(&arguments), Some("work"));

        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", Some(&extras()), None);
        let arguments = parse_unit_exec_start(&unit).unwrap();
        assert_eq!(arguments[0], exe().display().to_string());
        assert_eq!(session_up_target(&arguments), Some("work"));
    }

    /// A hand-written agent: keys in another order, other keys around them, and XML entities in the
    /// values. All three are ordinary in a file this build did not write.
    #[test]
    fn a_hand_written_agent_is_read_the_way_launchd_reads_it() {
        let plist = "\
<plist version=\"1.0\">
<dict>
    <key>RunAtLoad</key>
    <true/>
    <key>ProgramArguments</key>
    <array>
        <string>/usr/bin/zellij</string>
        <string>session</string>
        <string>up</string>
        <string>one &amp; two</string>
    </array>
    <key>Label</key>
    <string>com.example.my-terminal</string>
    <key>StandardOutPath</key>
    <string>/dev/null</string>
</dict>
</plist>
";
        let (label, arguments) = parse_launch_agent(plist).unwrap();
        assert_eq!(label, "com.example.my-terminal");
        assert_eq!(arguments.len(), 4);
        assert_eq!(session_up_target(&arguments), Some("one & two"));
    }

    #[test]
    fn a_hand_written_unit_is_read_the_way_systemd_reads_it() {
        let unit = "\
[Unit]
Description=a terminal
# ExecStart=/usr/bin/zellij session up commented-out

[Service]
ExecStartPre=/usr/bin/zellij session down work
ExecStart=-/opt/my tools/zellij \"session\" up 'my session'
";
        let arguments = parse_unit_exec_start(unit).unwrap();
        // the `-` prefix is systemd's, not part of the path, and a quoted argument is one argument
        assert_eq!(arguments[0], "/opt/my");
        assert_eq!(session_up_target(&arguments), Some("my session"));
    }

    /// The commonest hand-written agent of all: the whole command line in one argument, handed to
    /// a shell. An agent old enough to predate these subcommands could not have called them
    /// directly, so this is the shape the scan most needs to read.
    #[test]
    fn a_command_line_inside_one_argument_is_still_the_job() {
        let arguments: Vec<String> = ["/bin/sh", "-c", "exec zellij session up my-session"]
            .iter()
            .map(|argument| (*argument).to_string())
            .collect();
        assert_eq!(session_up_target(&arguments), Some("my-session"));

        let jobs = [job(
            "com.example.my-terminal",
            &["/bin/sh", "-c", "exec zellij session up work"],
        )];
        assert_eq!(
            find_session_job(&jobs, "work", &launchd_label("work")),
            SessionJob::InstalledAs(&jobs[0])
        );
    }

    #[test]
    fn a_quoted_name_inside_one_argument_survives_the_quotes() {
        let arguments = vec![
            "/bin/bash".to_string(),
            "-lc".to_string(),
            "zellij session up 'my session' >/dev/null".to_string(),
        ];
        assert_eq!(session_up_target(&arguments), Some("my session"));
    }

    #[test]
    fn a_flag_with_a_value_inside_one_argument_is_not_the_session_name() {
        let arguments = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "zellij session up --restore latest work".to_string(),
        ];
        assert_eq!(session_up_target(&arguments), Some("work"));
    }

    #[test]
    fn a_shell_running_another_subcommand_is_still_not_a_match() {
        let arguments = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "zellij session down work && zellij attach work".to_string(),
        ];
        assert_eq!(session_up_target(&arguments), None);
    }

    #[test]
    fn a_file_that_is_not_a_job_is_not_read_as_one() {
        assert_eq!(parse_launch_agent("<plist><dict></dict></plist>"), None);
        assert_eq!(
            parse_unit_exec_start("[Unit]\nDescription=nothing to run\n"),
            None
        );
    }

    #[test]
    fn kinds_are_named_by_their_init_system() {
        assert_eq!(
            ServiceKind::from_name("SystemD"),
            Some(ServiceKind::Systemd)
        );
        assert_eq!(
            ServiceKind::from_name("launchd"),
            Some(ServiceKind::Launchd)
        );
        assert_eq!(ServiceKind::from_name("upstart"), None);
    }

    fn extras() -> SessionServiceOptions {
        let mut extras = SessionServiceOptions::default();
        extras
            .add_systemd_directive("unit", "After=network.target")
            .unwrap();
        extras
            .add_systemd_directive("unit", "Before=some-other.service")
            .unwrap();
        extras.add_systemd_directive("service", "Nice=-5").unwrap();
        extras
            .add_systemd_directive("install", "WantedBy=graphical-session.target")
            .unwrap();
        extras
            .add_launchd_key("ProcessType", PlistValue::String("Interactive".to_owned()))
            .unwrap();
        extras
            .add_launchd_key("Nice", PlistValue::Integer(5))
            .unwrap();
        extras
            .add_launchd_key("AbandonProcessGroup", PlistValue::Bool(true))
            .unwrap();
        extras
    }

    /// A machine with nothing configured must get the unit it got before this option existed.
    /// Asserted at the three places a directive can be inserted, which are the only three places
    /// the bytes could drift - an empty section must leave no blank line and no trailing one.
    #[test]
    fn a_config_with_no_extras_writes_the_unit_unchanged() {
        let empty = SessionServiceOptions::default();
        for kind in [ServiceKind::Systemd, ServiceKind::Launchd] {
            assert_eq!(
                service_unit(kind, &exe(), "work", None, None),
                service_unit(kind, &exe(), "work", Some(&empty), None)
            );
        }
        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", None, None);
        assert!(unit.contains("After=default.target\n\n[Service]"));
        assert!(unit.contains("session up \"work\"\n\n[Install]"));
        assert!(unit.ends_with("WantedBy=default.target\n"));
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, None);
        assert!(plist.contains("<integer>15</integer>\n</dict>\n</plist>\n"));
    }

    #[test]
    fn systemd_extras_are_appended_to_the_section_they_name() {
        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", Some(&extras()), None);
        assert!(unit.contains(
            "After=default.target\nAfter=network.target\nBefore=some-other.service\n\n[Service]"
        ));
        assert!(unit.contains("session up \"work\"\nNice=-5\n\n[Install]"));
        assert!(unit.ends_with("WantedBy=default.target\nWantedBy=graphical-session.target\n"));
    }

    #[test]
    fn launchd_extras_become_plist_keys_of_their_own_type() {
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras()), None);
        assert!(plist.contains("    <key>ProcessType</key>\n    <string>Interactive</string>\n"));
        assert!(plist.contains("    <key>Nice</key>\n    <integer>5</integer>\n"));
        assert!(plist.contains("    <key>AbandonProcessGroup</key>\n    <true/>\n"));
        // and the dict is still closed after them
        assert!(plist.contains("<true/>\n</dict>\n</plist>\n"));
    }

    /// A plist is XML. An unescaped ampersand does not produce a wrong value, it produces a file
    /// launchd will not parse - reported, if at all, as a job that never loads.
    #[test]
    fn a_plist_value_is_xml_escaped() {
        let mut extras = SessionServiceOptions::default();
        extras
            .add_launchd_key("ProcessType", PlistValue::String("<one & two>".to_owned()))
            .unwrap();
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None);
        assert!(plist.contains("<string>&lt;one &amp; two&gt;</string>"));
    }

    /// The generator owns what the unit runs. Everything this module promises follows from it.
    #[test]
    fn an_extra_cannot_take_over_what_the_unit_runs() {
        let mut extras = SessionServiceOptions::default();
        let error = extras
            .add_systemd_directive("service", "ExecStart=/bin/false")
            .unwrap_err();
        assert!(error.contains("ExecStart=/bin/false"), "{}", error);

        for key in GENERATED_LAUNCHD_KEYS {
            let error = extras
                .add_launchd_key(key, PlistValue::String("mine".to_owned()))
                .unwrap_err();
            assert!(error.contains(key), "{}", error);
        }
    }

    /// The two variables the whole design rests on the binary resolving for itself. A unit that
    /// pins either builds a session no terminal can see, and nothing reports it.
    #[test]
    fn an_extra_cannot_pin_a_socket_dir_or_a_tmpdir() {
        let mut extras = SessionServiceOptions::default();
        for directive in [
            "Environment=TMPDIR=/tmp/mine",
            "Environment=ZELLIJ_SOCKET_DIR=/tmp/mine",
            "EnvironmentFile=/etc/zellij/TMPDIR",
        ] {
            assert!(
                extras.add_systemd_directive("service", directive).is_err(),
                "accepted {}",
                directive
            );
        }
        assert!(extras
            .add_launchd_key("TMPDIR", PlistValue::String("/tmp/mine".to_owned()))
            .is_err());
        assert!(extras
            .add_launchd_key(
                "StandardOutPath",
                PlistValue::String("/tmp/ZELLIJ_SOCKET_DIR".to_owned())
            )
            .is_err());
    }

    /// A directive that UNSETS the variables is the guard's own argument written into the unit, and
    /// refusing it was a mention being read as an assignment. It refused at KDL parse time, so the
    /// whole config failed with it - `setup --check` and every other command, not just `session
    /// enable`.
    #[test]
    fn a_directive_that_unsets_the_variables_is_the_opposite_of_pinning_them() {
        let mut extras = SessionServiceOptions::default();
        for directive in [
            "UnsetEnvironment=ZELLIJ ZELLIJ_SESSION_NAME ZELLIJ_PANE_ID ZELLIJ_SOCKET_DIR",
            "UnsetEnvironment=TMPDIR",
            // a value that merely mentions one is not an assignment of it either
            "Description=keeps TMPDIR out of the session",
        ] {
            assert!(
                extras.add_systemd_directive("service", directive).is_ok(),
                "refused {}",
                directive
            );
        }
    }

    #[test]
    fn setting_them_is_still_refused_however_it_is_written() {
        let mut extras = SessionServiceOptions::default();
        for directive in [
            "Environment=TMPDIR=/tmp/mine",
            "Environment=FOO=bar TMPDIR=/tmp/mine",
            "Environment=\"ZELLIJ_SOCKET_DIR=/tmp/mine\"",
            "DefaultEnvironment=TMPDIR=/tmp/mine",
            // importing it from the manager's environment puts it in the unit just the same
            "PassEnvironment=ZELLIJ_SOCKET_DIR",
            // an env file could set anything and cannot be read from here, so it stays strict
            "EnvironmentFile=/etc/zellij/TMPDIR",
        ] {
            assert!(
                extras.add_systemd_directive("service", directive).is_err(),
                "accepted {}",
                directive
            );
        }
    }

    #[test]
    fn a_variable_whose_name_only_starts_the_same_is_not_a_forbidden_one() {
        let mut extras = SessionServiceOptions::default();
        assert!(extras
            .add_systemd_directive("service", "Environment=TMPDIR_BACKUP=/tmp/mine")
            .is_ok());
        assert!(extras
            .add_systemd_directive("service", "Environment=MY_TMPDIR=/tmp/mine")
            .is_ok());
    }

    #[test]
    fn an_entry_that_is_not_a_directive_is_refused() {
        let mut extras = SessionServiceOptions::default();
        assert!(extras.add_systemd_directive("unit", "After").is_err());
        assert!(extras.add_systemd_directive("unit", "=value").is_err());
        let error = extras
            .add_systemd_directive("timer", "OnCalendar=daily")
            .unwrap_err();
        assert!(error.contains("unit, service or install"), "{}", error);
    }

    #[test]
    fn the_systemd_unit_calls_session_up() {
        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", None, None);
        assert!(unit.contains("ExecStart=\"/usr/local/bin/zellij\" session up \"work\""));
        assert!(unit.contains("[Install]"));
    }

    #[test]
    fn the_launchd_plist_passes_the_session_as_its_own_argument() {
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, None);
        assert!(plist.contains("<string>up</string>\n        <string>work</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
    }

    /// launchd sends the output of a job that names no path to /dev/null - including the
    /// post-condition failure `session up` prints, which is the whole diagnostic this design rests
    /// on. Without these keys a session that never came back after login left no evidence anywhere.
    #[test]
    fn the_launchd_plist_says_where_the_job_s_output_goes() {
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, None);
        let (out, err) = launchd_log_paths("work");
        assert!(plist.contains(&format!(
            "<key>StandardOutPath</key>\n    <string>{}</string>",
            out.display()
        )));
        assert!(plist.contains(&format!(
            "<key>StandardErrorPath</key>\n    <string>{}</string>",
            err.display()
        )));
        // the state directory, not /tmp: per-user, and it survives the reboot the log is about
        assert!(out.starts_with(&*crate::consts::ZELLIJ_STATE_DIR));
        assert!(out.to_string_lossy().contains("work"));
    }

    /// launchd gives a job no working directory, so without this every pane of a session the agent
    /// created opens in `/`. A systemd user unit defaults to the home directory, which is why only
    /// this generator says anything about it.
    #[test]
    fn the_launchd_plist_starts_the_session_in_the_home_directory() {
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, None);
        let home = directories::BaseDirs::new().unwrap();
        assert!(plist.contains(&format!(
            "<key>WorkingDirectory</key>\n    <string>{}</string>",
            home.home_dir().display()
        )));
    }

    /// The PATH an install would record here, for the tests that assert a whole generated file.
    /// The rule itself is proved over a fixed list below, where nothing depends on the environment
    /// the suite happens to run in.
    fn recorded_path() -> String {
        service_path(&exe())
    }

    /// The canonical pin directory, as [`canonical_pinned_exe`] reports it on a machine whose home
    /// is `/home/user`. Which of the two rules an exe directory takes turns on this, so the tests
    /// state it rather than reading the environment the suite happens to run in.
    const PIN_DIR: &str = "/home/user/.local/share/zellij/bin";

    fn pin_dir() -> Option<&'static Path> {
        Some(Path::new(PIN_DIR))
    }

    /// A PATH of the shape an operator's shell actually has: a package prefix, a per-user bin, and
    /// the platform's own directories under them.
    fn installing_path() -> Vec<PathBuf> {
        [
            "/opt/homebrew/bin",
            "/home/user/.local/bin",
            "/usr/bin",
            "/bin",
        ]
        .iter()
        .map(PathBuf::from)
        .collect()
    }

    /// The server resolves a layout `command`, `zellij run --`, `zellij edit` and `copy_command`
    /// against its OWN PATH, once, for the life of the session - so a launcher-created session had
    /// an interactive pane that worked beside a layout pane reporting "Command not found". Both
    /// generators have to answer it, and they used to disagree: the plist pinned a Homebrew-shaped
    /// PATH and the unit pinned none at all.
    #[test]
    fn both_generators_give_the_server_a_path() {
        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", None, None);
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, None);
        let expected = recorded_path();
        assert!(unit.contains(&format!("Environment=\"PATH={}\"\n", expected)));
        assert!(plist.contains(&format!(
            "<key>PATH</key>\n        <string>{}</string>",
            expected
        )));
        // whatever this environment's PATH is, the binary's own directory can always be reached
        assert!(expected.split(':').any(|dir| dir == "/usr/local/bin"));
    }

    /// The bug `pin_exe` created. The old rule was the binary's directory ahead of the platform
    /// default, on the reasoning that the binary's directory is where this machine keeps terminal
    /// software - and a pin directory holds zellij and nothing else, so the package prefix,
    /// `~/.local/bin` and every npm or bun global bin dropped out and `claude` stopped resolving.
    #[test]
    fn the_recorded_path_is_the_installing_environments_own() {
        // a pin directory the installing PATH does not name at all is prepended
        let pinned = Path::new("/home/user/.local/share/zellij/bin/zellij");
        assert_eq!(
            service_path_over(pinned, &installing_path(), pin_dir()),
            "/home/user/.local/share/zellij/bin:/opt/homebrew/bin:/home/user/.local/bin:/usr/bin:/bin"
        );
        // and so is a NON-pin exe directory the installing PATH does not name - the two rules only
        // differ where the PATH already names the directory
        assert_eq!(
            service_path_over(
                Path::new("/opt/local/bin/zellij"),
                &installing_path(),
                pin_dir()
            ),
            "/opt/local/bin:/opt/homebrew/bin:/home/user/.local/bin:/usr/bin:/bin"
        );
        // and unpinned, where the exe directory is a package prefix, the rest still comes along
        let unpinned = Path::new("/opt/homebrew/bin/zellij");
        assert_eq!(
            service_path_over(unpinned, &installing_path(), pin_dir()),
            "/opt/homebrew/bin:/home/user/.local/bin:/usr/bin:/bin"
        );
    }

    /// The pin directory leads even when the installing PATH already names it further down. The
    /// bug: an agent shell whose PATH put the pin directory third, behind a package prefix,
    /// recorded it third, so the unit execd the pinned build while every `zellij` the server
    /// resolved by name was the package one. The pin directory holds zellij and nothing else, so
    /// the hoist changes which `zellij` resolves by name and nothing else about the PATH.
    #[test]
    fn the_pin_directory_leads_even_when_the_installing_path_already_names_it() {
        let exe = Path::new("/home/user/.local/share/zellij/bin/zellij");
        let shell = [
            "/opt/homebrew/bin",
            "/home/user/.local/bin",
            PIN_DIR,
            "/usr/bin",
            "/bin",
        ]
        .iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
        // hoisted to the front, and the later occurrence is gone rather than repeated
        assert_eq!(
            service_path_over(exe, &shell, pin_dir()),
            "/home/user/.local/share/zellij/bin:/opt/homebrew/bin:/home/user/.local/bin:/usr/bin:/bin"
        );
        // a shell that already leads with the pin directory records a byte-identical PATH
        let already_first = [PIN_DIR, "/opt/homebrew/bin", "/usr/bin"]
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        assert_eq!(
            service_path_over(exe, &already_first, pin_dir()),
            "/home/user/.local/share/zellij/bin:/opt/homebrew/bin:/usr/bin"
        );
        // and a machine that cannot say where its data directory is has no pin directory to
        // recognise, so the same PATH takes the other rule
        assert_eq!(
            service_path_over(exe, &shell, None),
            "/opt/homebrew/bin:/home/user/.local/bin:/home/user/.local/share/zellij/bin:/usr/bin:/bin"
        );
    }

    /// Any directory that is NOT the pin one keeps the place the installing PATH gave it: hoisting
    /// a directory the operator placed deliberately would change which build of everything ELSE
    /// the server resolves, which is a bigger blast radius than the bug being fixed.
    #[test]
    fn a_non_pin_directory_the_installing_path_already_names_keeps_its_place() {
        let exe = Path::new("/usr/bin/zellij");
        assert_eq!(
            service_path_over(exe, &installing_path(), pin_dir()),
            "/opt/homebrew/bin:/home/user/.local/bin:/usr/bin:/bin"
        );
        // a PATH that repeats a directory is recorded once, in its first position
        let repeated = ["/usr/bin", "/opt/bin", "/usr/bin", "/opt/bin"]
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        assert_eq!(
            service_path_over(exe, &repeated, pin_dir()),
            "/usr/bin:/opt/bin"
        );
        // including where the exe directory is hoisted over its own entry - the hoist is the only
        // reordering, and a repeat of some other directory still collapses to its first position
        let with_pin = ["/usr/bin", PIN_DIR, "/opt/bin", "/usr/bin"]
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>();
        assert_eq!(
            service_path_over(
                Path::new("/home/user/.local/share/zellij/bin/zellij"),
                &with_pin,
                pin_dir()
            ),
            "/home/user/.local/share/zellij/bin:/usr/bin:/opt/bin"
        );
    }

    /// A launcher's environment can have no PATH at all, and a unit generated from one still has to
    /// start a server that can run something. The platform default is what is left to record.
    #[test]
    fn an_environment_with_no_path_falls_back_to_the_platform_default() {
        let exe = Path::new("/opt/homebrew/bin/zellij");
        assert_eq!(
            service_path_over(exe, &[], pin_dir()),
            format!("/opt/homebrew/bin:{}", PLATFORM_PATH)
        );
        // an empty PATH entry is `.` to every exec that reads one, so it is dropped rather than
        // recorded - a server resolving commands against its own working directory is nobody's
        // intent. A PATH of nothing but empties is an environment with no PATH.
        assert_eq!(
            service_path_over(exe, &[PathBuf::from(""), PathBuf::from("")], pin_dir()),
            format!("/opt/homebrew/bin:{}", PLATFORM_PATH)
        );
        assert_eq!(
            service_path_over(
                exe,
                &[PathBuf::from(""), PathBuf::from("/opt/bin")],
                pin_dir()
            ),
            "/opt/homebrew/bin:/opt/bin"
        );
        // and a binary the platform default already names does not repeat itself
        assert_eq!(
            service_path_over(Path::new("/usr/bin/zellij"), &[], pin_dir()),
            PLATFORM_PATH
        );
    }

    /// The recording is a DEFAULT like every other value in a generated unit: a machine that states
    /// its own PATH gets it, and the recorded one is not written beside it.
    #[test]
    fn a_configured_path_beats_the_recorded_one_in_both_generators() {
        let recorded = recorded_path();

        let mut systemd = SessionServiceOptions::default();
        systemd
            .add_systemd_directive("service", "Environment=PATH=/my/bin")
            .unwrap();
        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", Some(&systemd), None);
        assert!(unit.contains("Environment=PATH=/my/bin"));
        assert!(!unit.contains(&format!("PATH={}", recorded)));

        // the launchd `env` block, which is the one launchd reads
        let mut env = SessionServiceOptions::default();
        env.add_launchd_env("PATH", "/my/bin").unwrap();
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&env), None);
        assert!(plist.contains("<key>PATH</key>\n        <string>/my/bin</string>"));
        assert!(!plist.contains(&recorded));

        // and the `keys` hatch, which is routed into that same dictionary
        let mut keys = SessionServiceOptions::default();
        keys.add_launchd_key("PATH", PlistValue::String("/my/bin".to_owned()))
            .unwrap();
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&keys), None);
        assert!(plist.contains("<key>PATH</key>\n        <string>/my/bin</string>"));
        assert!(!plist.contains(&recorded));
    }

    /// Each generated default has to be replaceable, and replacing it must not leave the key in the
    /// file twice: a dict with one key twice is not a plist, and two systemd assignments of one
    /// variable are a unit nobody can read with confidence.
    #[test]
    fn every_generated_default_is_overridable_without_being_written_twice() {
        let mut extras = SessionServiceOptions::default();
        extras
            .add_systemd_directive("service", "Environment=PATH=/my/bin")
            .unwrap();
        for (key, value) in [
            ("PATH", "/my/bin"),
            ("WorkingDirectory", "/my/home"),
            ("StandardOutPath", "/my/logs/out.log"),
            ("StandardErrorPath", "/my/logs/err.log"),
        ] {
            extras
                .add_launchd_key(key, PlistValue::String(value.to_owned()))
                .unwrap();
        }

        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", Some(&extras), None);
        assert_eq!(unit.matches("Environment=PATH=").count(), 1);
        assert!(unit.contains("Environment=PATH=/my/bin"));

        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None);
        for (key, value) in [
            ("PATH", "/my/bin"),
            ("WorkingDirectory", "/my/home"),
            ("StandardOutPath", "/my/logs/out.log"),
            ("StandardErrorPath", "/my/logs/err.log"),
        ] {
            assert_eq!(
                plist.matches(&format!("<key>{}</key>", key)).count(),
                1,
                "{} is written twice",
                key
            );
            assert!(plist.contains(&format!("<string>{}</string>", value)));
        }
        // PATH belongs inside EnvironmentVariables: a top-level key by that name is one launchd
        // ignores in silence
        assert!(plist.contains("<key>PATH</key>\n        <string>/my/bin</string>"));
    }

    /// The session the server is started in is the session every pane inherits, and only the domain
    /// the job is loaded into can confer it. Without this the agent is no better than the first
    /// interactive attach, which is the thing it exists to beat.
    #[test]
    fn the_launchd_plist_loads_into_the_graphical_login_session() {
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, None);
        assert!(plist.contains("<key>LimitLoadToSessionType</key>\n    <string>Aqua</string>"));
    }

    /// The whole point of generating these: a unit that pins either variable builds a session the
    /// rest of the machine cannot see.
    #[test]
    fn the_systemd_unit_does_not_kill_the_session_it_started() {
        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", None, None);
        // The default control-group kill mode reaps the daemonized server when this oneshot
        // deactivates, so the session it just created dies seconds after appearing.
        assert!(
            unit.contains("KillMode=process"),
            "systemd unit would kill the server it started"
        );
    }
    #[test]
    fn the_launchd_plist_does_not_throttle_the_session() {
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, None);
        // ProcessType Background asks launchd to deprioritize CPU and I/O. Panes inherit the
        // server's QoS, so it would throttle every build and long-running job in the session.
        // Omitting the key leaves launchd's Standard default, which is what an interactive
        // multiplexer wants.
        assert!(
            !plist.contains("<key>ProcessType</key>"),
            "plist sets ProcessType, which panes inherit"
        );
    }
    /// A launcher has no TERM, and the server hands its own environment to every pane shell it
    /// spawns - so without this every pane of a session the unit created comes up with TERM=dumb.
    #[test]
    fn every_generated_unit_sets_a_term() {
        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", None, None);
        assert!(unit.contains(&format!(
            "Environment=\"TERM={}\"\n",
            crate::shared::DEFAULT_TERM
        )));
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", None, None);
        assert!(plist.contains(&format!(
            "<key>TERM</key>\n        <string>{}</string>",
            crate::shared::DEFAULT_TERM
        )));
    }

    /// TERM is a default, unlike ExecStart or the label: a machine whose terminal is something else
    /// has to be able to say so. What it must not do is end up set twice - a plist dict cannot
    /// carry one key twice at all, and two systemd assignments of one variable are a unit nobody
    /// can read with confidence.
    #[test]
    fn a_configured_term_replaces_the_default_rather_than_joining_it() {
        let mut extras = SessionServiceOptions::default();
        extras
            .add_systemd_directive("service", "Environment=TERM=screen-256color")
            .unwrap();
        extras
            .add_launchd_key("TERM", PlistValue::String("screen-256color".to_owned()))
            .unwrap();

        let unit = service_unit(ServiceKind::Systemd, &exe(), "work", Some(&extras), None);
        assert_eq!(unit.matches("Environment=TERM=").count(), 1);
        assert!(unit.contains("Environment=TERM=screen-256color"));

        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None);
        assert_eq!(plist.matches("<key>TERM</key>").count(), 1);
        assert!(plist.contains("<key>TERM</key>\n        <string>screen-256color</string>"));
        // and inside EnvironmentVariables, where it means something - launchd has no top-level
        // key by that name
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
        assert!(!plist.contains("    <key>TERM</key>\n    <string>"));
    }

    /// The gap this closes. systemd could always say `Environment=SSH_AUTH_SOCK=...`; launchd's only
    /// hatch wrote TOP-LEVEL plist keys, and launchd has none named after an environment variable,
    /// so the same fact was accepted, generated, installed and then ignored.
    #[test]
    fn an_env_entry_lands_in_environment_variables_and_nowhere_else() {
        let mut extras = SessionServiceOptions::default();
        extras
            .add_launchd_env("SSH_AUTH_SOCK", "/private/tmp/agent/Listeners")
            .unwrap();
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None);

        assert_eq!(plist.matches("<key>SSH_AUTH_SOCK</key>").count(), 1);
        assert!(
            plist.contains(
                "<key>SSH_AUTH_SOCK</key>\n        <string>/private/tmp/agent/Listeners</string>"
            ),
            "in {}",
            plist
        );
        // eight spaces of indent is inside the dictionary; four would be a top-level key
        assert!(
            !plist.contains("    <key>SSH_AUTH_SOCK</key>\n    <string>"),
            "in {}",
            plist
        );
    }

    /// The generator's own three are DEFAULTS here as everywhere else in this block: a machine that
    /// needs another TERM says so, and the variable is still written once.
    #[test]
    fn an_env_entry_replaces_the_generators_default_rather_than_joining_it() {
        let mut extras = SessionServiceOptions::default();
        extras.add_launchd_env("TERM", "screen-256color").unwrap();
        extras.add_launchd_env("PATH", "/my/bin").unwrap();
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None);

        assert_eq!(plist.matches("<key>TERM</key>").count(), 1);
        assert_eq!(plist.matches("<key>PATH</key>").count(), 1);
        assert!(plist.contains("<key>TERM</key>\n        <string>screen-256color</string>"));
        assert!(plist.contains("<key>PATH</key>\n        <string>/my/bin</string>"));
    }

    /// `env` names the dictionary launchd actually reads; `keys` names the one place it does not.
    /// So `env` is the more specific statement and wins - and the losing half is still taken out of
    /// the extras, or the variable would appear a second time at the top level.
    #[test]
    fn an_env_entry_beats_the_same_name_put_through_the_keys_hatch() {
        let mut extras = SessionServiceOptions::default();
        extras
            .add_launchd_key("TERM", PlistValue::String("screen-256color".to_owned()))
            .unwrap();
        extras.add_launchd_env("TERM", "xterm-256color").unwrap();
        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None);

        assert_eq!(plist.matches("<key>TERM</key>").count(), 1);
        assert!(plist.contains("<key>TERM</key>\n        <string>xterm-256color</string>"));
        assert!(!plist.contains("screen-256color"), "in {}", plist);
    }

    /// A dictionary with one key twice is not a plist, so a repeated name cannot simply be appended.
    /// A config file is read top to bottom, so the later line is the one that was meant.
    #[test]
    fn a_repeated_env_name_is_the_later_one_and_is_written_once() {
        let mut extras = SessionServiceOptions::default();
        extras.add_launchd_env("LANG", "C").unwrap();
        extras.add_launchd_env("LANG", "en_US.UTF-8").unwrap();
        assert_eq!(extras.launchd_env.len(), 1);

        let plist = service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None);
        assert_eq!(plist.matches("<key>LANG</key>").count(), 1);
        assert!(plist.contains("<key>LANG</key>\n        <string>en_US.UTF-8</string>"));
    }

    /// The `keys` block already refuses these, and the new route must not become the way around it.
    #[test]
    fn the_env_block_refuses_the_names_no_unit_may_pin() {
        for name in FORBIDDEN_ENV_NAMES {
            let mut extras = SessionServiceOptions::default();
            let error = extras.add_launchd_env(name, "/somewhere").unwrap_err();
            assert!(error.contains(name), "{}", error);
            assert!(extras.launchd_env.is_empty());
        }
    }

    /// launchd reads this dictionary as name/value pairs, so a name carrying an `=` or a space
    /// produces a variable nothing can refer to - and the plist still installs, so nothing later
    /// says anything about it.
    #[test]
    fn the_env_block_refuses_a_name_that_is_not_one() {
        let mut extras = SessionServiceOptions::default();
        assert!(extras.add_launchd_env("", "value").is_err());
        assert!(extras.add_launchd_env("SSH_AUTH_SOCK=x", "value").is_err());
        assert!(extras.add_launchd_env("TWO WORDS", "value").is_err());
        assert!(extras.launchd_env.is_empty());
    }

    /// The whole point of a default: a config that has never heard of this block writes the file it
    /// wrote before, byte for byte.
    #[test]
    fn an_unset_env_block_writes_the_plist_it_always_wrote() {
        let extras = SessionServiceOptions::default();
        assert_eq!(
            service_unit(ServiceKind::Launchd, &exe(), "work", Some(&extras), None),
            service_unit(ServiceKind::Launchd, &exe(), "work", None, None)
        );
        assert!(extras.is_empty());
        assert!(!extras.has_unit_extras());
    }

    /// `has_unit_extras` decides whether a machine is told its unit carries local additions. An
    /// `env` block is one, and a block that answered `false` here would go unmentioned.
    #[test]
    fn an_env_block_counts_as_a_unit_extra() {
        let mut extras = SessionServiceOptions::default();
        extras
            .add_launchd_env("SSH_AUTH_SOCK", "/private/tmp/x")
            .unwrap();
        assert!(extras.has_unit_extras());
        assert!(!extras.is_empty());
    }

    #[test]
    fn no_unit_sets_a_socket_dir_or_a_tmpdir() {
        let units = [
            (
                "systemd",
                service_unit(ServiceKind::Systemd, &exe(), "work", None, None),
            ),
            (
                "launchd",
                service_unit(ServiceKind::Launchd, &exe(), "work", None, None),
            ),
            ("timer", systemd_timer("work")),
        ];
        for (kind, unit) in units {
            for line in unit.lines().filter(|l| !l.trim_start().starts_with('#')) {
                assert!(
                    !line.contains("<key>TMPDIR</key>") && !line.contains("Environment=TMPDIR"),
                    "{:?} unit sets TMPDIR: {}",
                    kind,
                    line
                );
                assert!(
                    !line.contains("<key>ZELLIJ_SOCKET_DIR</key>")
                        && !line.contains("Environment=ZELLIJ_SOCKET_DIR"),
                    "{:?} unit sets ZELLIJ_SOCKET_DIR: {}",
                    kind,
                    line
                );
            }
        }
    }
}
