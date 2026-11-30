//! fork addition: which project a directory belongs to, and which pane a tab is about.
//!
//! A project is found by walking up from a pane's working directory to the first directory that
//! holds a marker. The markers come from the config's `project_markers` block; without one the
//! only marker is `.git`:
//!
//! ```kdl
//! project_markers {
//!     marker ".git"
//!     marker ".project.yml" key="name" stop_at_self=true
//! }
//! ```
//!
//! - **`.git`** names the folder that holds the repository's common directory, so a worktree
//!   names its main repository and not its own folder. A submodule, whose `.git` file points into
//!   another repository's `modules/`, is its own project.
//! - **`key="<name>"`** reads the project's name from a `name: value` (or `name = value`) line in
//!   the marker file. Without the line, or without `key`, the name is the folder's.
//! - **`stop_at_self=true`** makes a marker count only in the directory the walk starts in, never
//!   for a directory below it. A marker at the top of a tree of unrelated folders then names that
//!   folder alone.
//!
//! The walk is `stat` calls and at most two small reads; no subprocess runs. The block is read
//! from the config file by name, by the commands that need it, and never enters `Options`, which
//! crosses the client/server contract.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use kdl::{KdlDocument, KdlValue};

/// The config's top-level block that lists the markers.
pub const PROJECT_MARKERS_NODE: &str = "project_markers";

/// One `marker` line of the block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    /// The file or directory name looked for in each directory: `.git`.
    pub file: String,
    /// The key whose value in the marker file names the project.
    pub key: Option<String>,
    /// The marker counts only in the directory the walk starts in.
    pub stop_at_self: bool,
}

/// The markers, in the order they are tried in each directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMarkers {
    pub markers: Vec<Marker>,
    /// An entry this build did not understand, said once per entry. Never an error.
    pub warnings: Vec<String>,
}

impl Default for ProjectMarkers {
    fn default() -> Self {
        ProjectMarkers {
            markers: vec![Marker {
                file: ".git".to_owned(),
                key: None,
                stop_at_self: false,
            }],
            warnings: Vec::new(),
        }
    }
}

/// A directory's project: its name and the folder the marker was found in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub name: String,
    pub root: PathBuf,
}

impl ProjectMarkers {
    /// The block in the config file at `path`. A missing or unreadable file, or one with no
    /// block, gives the default markers.
    pub fn load(path: Option<&Path>) -> Self {
        path.and_then(|path| std::fs::read_to_string(path).ok())
            .map(|text| ProjectMarkers::parse(&text))
            .unwrap_or_default()
    }

    /// The block out of a whole config file's text. A block with no usable marker gives the
    /// default markers, and says so in `warnings`.
    pub fn parse(text: &str) -> Self {
        let Ok(document) = text.parse::<KdlDocument>() else {
            return ProjectMarkers::default();
        };
        let Some(block) = document.get(PROJECT_MARKERS_NODE) else {
            return ProjectMarkers::default();
        };
        let mut markers = Vec::new();
        let mut warnings = Vec::new();
        for node in block.children().map(|c| c.nodes()).unwrap_or_default() {
            if node.name().value() != "marker" {
                warnings.push(format!(
                    "unknown project_markers entry {:?}, ignored (expected marker)",
                    node.name().value()
                ));
                continue;
            }
            let mut file = None;
            let mut key = None;
            let mut stop_at_self = false;
            for entry in node.entries() {
                match (entry.name().map(|name| name.value()), entry.value()) {
                    (None, KdlValue::String(value)) if file.is_none() => file = Some(value.clone()),
                    (Some("key"), KdlValue::String(value)) if !value.trim().is_empty() => {
                        key = Some(value.trim().to_owned())
                    },
                    (Some("stop_at_self"), KdlValue::Bool(value)) => stop_at_self = *value,
                    (name, value) => warnings.push(format!(
                        "project_markers: marker entry {}{} ignored (expected a file name, \
                         key=\"...\" or stop_at_self=true)",
                        name.map(|name| format!("{}=", name)).unwrap_or_default(),
                        value
                    )),
                }
            }
            match file {
                Some(file) if is_plain_name(&file) => markers.push(Marker {
                    file,
                    key,
                    stop_at_self,
                }),
                Some(file) => warnings.push(format!(
                    "project_markers: {:?} is not a plain file name, ignored",
                    file
                )),
                None => warnings.push("project_markers: a marker with no file, ignored".into()),
            }
        }
        if markers.is_empty() {
            warnings.push("project_markers lists no usable marker; `.git` is used".to_owned());
            return ProjectMarkers {
                warnings,
                ..ProjectMarkers::default()
            };
        }
        ProjectMarkers { markers, warnings }
    }

    /// The project `cwd` belongs to, or `None` for a relative path or a directory under no
    /// marker.
    pub fn project_of(&self, cwd: &Path) -> Option<Project> {
        if !cwd.is_absolute() {
            return None;
        }
        for dir in cwd.ancestors() {
            for marker in &self.markers {
                if marker.stop_at_self && dir != cwd {
                    continue;
                }
                let found = dir.join(&marker.file);
                if std::fs::symlink_metadata(&found).is_err() {
                    continue;
                }
                if marker.file == ".git" {
                    let root = git_root(dir, &found);
                    let name = folder_name(&root)?;
                    return Some(Project { name, root });
                }
                let name = marker
                    .key
                    .as_deref()
                    .and_then(|key| value_in_file(&found, key))
                    .or_else(|| folder_name(dir))?;
                return Some(Project {
                    name,
                    root: dir.to_path_buf(),
                });
            }
        }
        None
    }
}

/// [`ProjectMarkers::project_of`], asked once per distinct directory within one command.
pub struct ProjectCache<'a> {
    markers: &'a ProjectMarkers,
    seen: HashMap<String, Option<Project>>,
}

impl<'a> ProjectCache<'a> {
    pub fn new(markers: &'a ProjectMarkers) -> Self {
        ProjectCache {
            markers,
            seen: HashMap::new(),
        }
    }

    pub fn project_of(&mut self, cwd: &str) -> Option<Project> {
        let markers = self.markers;
        self.seen
            .entry(cwd.to_owned())
            .or_insert_with(|| markers.project_of(Path::new(cwd)))
            .clone()
    }
}

/// The folder a repository belongs to, from the `.git` found in `dir`.
///
/// A `.git` directory is the repository's own: `dir`. A `.git` file points at a git directory;
/// when that directory names a common directory (a worktree), the project is the folder holding
/// the common directory - its parent when it is a `.git`, or the bare repository itself. A git
/// directory with no common directory (a submodule) leaves the project at `dir`.
fn git_root(dir: &Path, dot_git: &Path) -> PathBuf {
    if dot_git.is_dir() {
        return dir.to_path_buf();
    }
    let Some(git_dir) = std::fs::read_to_string(dot_git).ok().and_then(|text| {
        let line = text.lines().find_map(|line| line.strip_prefix("gitdir:"))?;
        let path = PathBuf::from(line.trim());
        Some(if path.is_absolute() {
            path
        } else {
            dir.join(path)
        })
    }) else {
        return dir.to_path_buf();
    };
    let Some(common) = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
    else {
        return dir.to_path_buf();
    };
    let common = PathBuf::from(common);
    let common = if common.is_absolute() {
        common
    } else {
        git_dir.join(common)
    };
    let common = normalize(&common);
    match common.file_name().and_then(|name| name.to_str()) {
        Some(".git") => common.parent().map_or(common.clone(), Path::to_path_buf),
        // a bare repository's worktree: the repository folder, named without its `.git`
        Some(_) => common,
        None => dir.to_path_buf(),
    }
}

/// `..` and `.` taken out of a path without asking the filesystem.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            },
            std::path::Component::CurDir => {},
            other => out.push(other),
        }
    }
    out
}

fn folder_name(dir: &Path) -> Option<String> {
    let name = dir.file_name()?.to_string_lossy();
    let name = name.strip_suffix(".git").unwrap_or(&name);
    (!name.is_empty()).then(|| name.to_owned())
}

/// The value of `key: value` or `key = value` in a small text file, unquoted.
fn value_in_file(path: &Path, key: &str) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    // a marker file is a few lines; a huge one is not read whole
    std::io::Read::read_to_string(&mut std::io::Read::take(file, 64 * 1024), &mut text).ok()?;
    text.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix(key)?.trim_start();
        let value = rest
            .strip_prefix(':')
            .or_else(|| rest.strip_prefix('='))?
            .trim();
        let value = value.split(" #").next().unwrap_or(value).trim();
        let value = value.trim_matches(|c| c == '"' || c == '\'').trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

fn is_plain_name(file: &str) -> bool {
    !file.is_empty() && file != "." && file != ".." && !file.contains('/') && !file.contains('\\')
}

/// Where a pane sits in its tab, for [`main_pane`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanePlace {
    pub is_agent: bool,
    pub y: usize,
    pub x: usize,
}

/// The pane a tab is about, as an index into `panes`: the tab's one agent pane, or else its first
/// pane by position (top, then left).
///
/// Not the focused pane, which only a connected client has, and not the largest, which flips when
/// someone switches a stack. `panes` holds a tab's terminal panes; plugin panes are the caller's
/// to leave out.
pub fn main_pane(panes: &[PanePlace]) -> Option<usize> {
    let agents: Vec<usize> = (0..panes.len()).filter(|at| panes[*at].is_agent).collect();
    if let [only] = agents.as_slice() {
        return Some(*only);
    }
    (0..panes.len()).min_by_key(|at| (panes[*at].y, panes[*at].x))
}

/// The directory a pane's project is looked up from: the one its shell last reported (OSC 7),
/// unless that names another machine, and else the cwd of the process running in it.
///
/// The reported directory is where the shell sat when the program started, so an agent that `cd`s
/// into a subfolder keeps its project.
pub fn pane_dir(pane: &crate::data::PaneInfo) -> Option<&str> {
    match &pane.command_state.cwd {
        Some(reported) if !reported.is_local => None,
        Some(reported) if !reported.path.is_empty() => Some(reported.path.as_str()),
        _ => pane.pane_cwd.as_deref().filter(|cwd| !cwd.is_empty()),
    }
}

/// Whether a restored pane's waiting prefill is a coding agent's command line, so the pane is
/// that agent, not yet running.
pub fn is_agent_prefill(prefilled_command: Option<&str>) -> bool {
    prefilled_command.is_some_and(|line| {
        crate::agent_detect::detect_command_line(line, &Default::default()).is_some()
    })
}

/// A folder named `word` beside the roots of known projects that would itself be a project, for
/// a refusal to name: "no tab works in `api`; its folder is /srv/work/api".
pub fn folder_beside<'a>(
    word: &str,
    roots: impl IntoIterator<Item = &'a Path>,
    markers: &ProjectMarkers,
) -> Option<Project> {
    if !is_plain_name(word) {
        return None;
    }
    let mut parents: Vec<&Path> = roots.into_iter().filter_map(Path::parent).collect();
    parents.sort();
    parents.dedup();
    parents.into_iter().find_map(|parent| {
        let candidate = parent.join(word);
        let project = markers.project_of(&candidate)?;
        (project.root == candidate && project.name.eq_ignore_ascii_case(word)).then_some(project)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> tempfile::TempDir {
        tempfile::tempdir().expect("a temp dir")
    }

    #[test]
    fn a_project_is_the_folder_holding_the_nearest_git() {
        let root = temp();
        let repo = root.path().join("handbook");
        let deep = repo.join("guides").join("style");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();
        let markers = ProjectMarkers::default();
        assert_eq!(
            markers.project_of(&deep),
            Some(Project {
                name: "handbook".into(),
                root: repo.clone()
            })
        );
        assert_eq!(markers.project_of(Path::new("relative/path")), None);
        assert_eq!(markers.project_of(root.path()), None, "no marker above");
    }

    #[test]
    fn a_worktree_names_its_main_repository() {
        let root = temp();
        let repo = root.path().join("handbook");
        let tree = root.path().join("handbook-wt");
        let git_dir = repo.join(".git").join("worktrees").join("handbook-wt");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::write(
            tree.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
        let project = ProjectMarkers::default()
            .project_of(&tree.join("src"))
            .unwrap();
        assert_eq!(project.name, "handbook");
        assert_eq!(project.root, repo);
    }

    #[test]
    fn a_submodule_and_a_bare_repositorys_worktree_name_themselves_and_the_repository() {
        let root = temp();
        // a submodule: its git dir has no commondir
        let modules = root
            .path()
            .join("api")
            .join(".git")
            .join("modules")
            .join("docs");
        std::fs::create_dir_all(&modules).unwrap();
        let sub = root.path().join("api").join("docs");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../.git/modules/docs\n").unwrap();
        assert_eq!(
            ProjectMarkers::default().project_of(&sub).unwrap().name,
            "docs"
        );
        // a worktree of a bare repository `handbook.git`
        let bare = root.path().join("handbook.git");
        let git_dir = bare.join("worktrees").join("main");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
        let tree = root.path().join("main");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(
            tree.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        assert_eq!(
            ProjectMarkers::default().project_of(&tree).unwrap().name,
            "handbook"
        );
    }

    #[test]
    fn a_marker_with_a_key_names_the_project_and_stop_at_self_keeps_it_to_its_folder() {
        let root = temp();
        let top = root.path().join("work");
        let plain = top.join("notes").join("deep");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(top.join(".project.yml"), "name: everything\n").unwrap();
        let named = top.join("site");
        std::fs::create_dir_all(named.join("src")).unwrap();
        std::fs::write(named.join(".project.yml"), "# about\nname: \"docs\"\n").unwrap();
        let markers = ProjectMarkers::parse(
            "project_markers {\n  marker \".git\"\n  marker \".project.yml\" key=\"name\"\n}\n",
        );
        assert!(markers.warnings.is_empty(), "{:?}", markers.warnings);
        assert_eq!(markers.project_of(&named.join("src")).unwrap().name, "docs");
        assert_eq!(markers.project_of(&plain).unwrap().name, "everything");
        // stop_at_self: the top marker names its own folder, and nothing below it
        let markers = ProjectMarkers::parse(
            "project_markers {\n  marker \".project.yml\" key=\"name\" stop_at_self=true\n}\n",
        );
        assert_eq!(markers.project_of(&top).unwrap().name, "everything");
        assert_eq!(markers.project_of(&plain), None);
        assert_eq!(markers.project_of(&named).unwrap().name, "docs");
        assert_eq!(markers.project_of(&named.join("src")), None);
        // a key the file does not carry: the folder's name
        std::fs::write(named.join(".project.yml"), "other: x\n").unwrap();
        assert_eq!(markers.project_of(&named).unwrap().name, "site");
    }

    #[test]
    fn a_block_this_build_does_not_understand_warns_and_falls_back() {
        assert_eq!(
            ProjectMarkers::parse("default_shell \"zsh\"\n"),
            ProjectMarkers::default()
        );
        let markers = ProjectMarkers::parse(
            "project_markers {\n  marker \"../up\"\n  folder \".git\"\n  marker \".git\" depth=2\n}\n",
        );
        assert_eq!(markers.markers, ProjectMarkers::default().markers);
        assert_eq!(markers.warnings.len(), 3, "{:?}", markers.warnings);
        let markers = ProjectMarkers::parse("project_markers {\n}\n");
        assert_eq!(markers.markers, ProjectMarkers::default().markers);
        assert_eq!(markers.warnings.len(), 1);
    }

    #[test]
    fn the_main_pane_is_the_one_agent_or_else_the_first_by_position() {
        let at = |is_agent, y, x| PanePlace { is_agent, y, x };
        assert_eq!(main_pane(&[at(false, 0, 0), at(true, 10, 0)]), Some(1));
        assert_eq!(
            main_pane(&[at(false, 10, 0), at(false, 0, 40), at(false, 0, 0)]),
            Some(2)
        );
        // two agents: position decides
        assert_eq!(
            main_pane(&[at(true, 10, 0), at(true, 0, 0), at(false, 5, 0)]),
            Some(1)
        );
        assert_eq!(main_pane(&[]), None);
    }

    #[test]
    fn an_agent_prefill_is_told_from_any_other() {
        assert!(is_agent_prefill(Some("claude --resume 1a2b")));
        assert!(!is_agent_prefill(Some("make test")));
        assert!(!is_agent_prefill(None));
    }

    #[test]
    fn a_folder_beside_known_projects_is_found_by_name() {
        let root = temp();
        for name in ["handbook", "api"] {
            std::fs::create_dir_all(root.path().join(name).join(".git")).unwrap();
        }
        std::fs::create_dir_all(root.path().join("loose")).unwrap();
        let markers = ProjectMarkers::default();
        let known = [root.path().join("handbook")];
        let roots = known.iter().map(PathBuf::as_path);
        assert_eq!(
            folder_beside("api", roots.clone(), &markers).unwrap().root,
            root.path().join("api")
        );
        assert_eq!(folder_beside("loose", roots.clone(), &markers), None);
        assert_eq!(folder_beside("../api", roots, &markers), None);
    }
}
