//! What a dedicated `roslyn-language-server` lacks in the checkout it reads (ADR 0005 §2).
//!
//! The server loads the checkout as it is, and Crosscut never restores in a user's checkout.
//! A project whose packages are not restored there, or whose project file or package
//! settings changed after its last restore (a merge that adds a package or a reference),
//! loads with its references missing, and the compiler reports each as `CS0246` or `CS0103`
//! in the files that use them, which the server would answer as a complete search. The check
//! is the one NuGet leaves on disk: `obj/project.assets.json` beside the project, written by
//! each restore.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crosscut_contracts::evidence::{CoverageGap, GapReason};
use crosscut_contracts::source::WorkspacePath;
use crosscut_lsp::ViewContext;

/// Files of a project's directory or an ancestor's that change what a restore resolves.
const RESTORE_INPUTS: &[&str] = &[
    "Directory.Build.props",
    "Directory.Packages.props",
    "NuGet.Config",
    "nuget.config",
];
/// Projects a gap names before "and N more".
const NAMED: usize = 5;

/// One gap naming the view's projects whose restore is missing or older than what it
/// resolves, or none when every project is restored.
pub(crate) fn unrestored(view: &ViewContext<'_>) -> Vec<CoverageGap> {
    let Some(anchor) = &view.spec.project.anchor else {
        return Vec::new();
    };
    let root = view.paths.server_root();
    let mut stale: Vec<WorkspacePath> = projects_of(root, anchor)
        .into_iter()
        .filter(|project| needs_restore(root, project))
        .collect();
    stale.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    let Some(first) = stale.first().cloned() else {
        return Vec::new();
    };
    let mut named = stale
        .iter()
        .take(NAMED)
        .map(WorkspacePath::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    if stale.len() > NAMED {
        named.push_str(&format!(" and {} more", stale.len() - NAMED));
    }
    vec![CoverageGap {
        reason: GapReason::Other,
        path: Some(first),
        detail: format!(
            "this checkout has no restore, or an older one than its project files, for {named}, so \
             their packages and references may resolve nowhere and appear as missing-type errors; \
             run `dotnet restore` in this checkout"
        ),
    }]
}

/// Whether the project's `obj/project.assets.json` is missing or older than the project file
/// or a restore input of its directory or any above it.
fn needs_restore(root: &Path, project: &WorkspacePath) -> bool {
    let file = path_of(root, project);
    let directory = file.parent().unwrap_or(root);
    let Some(restored) = modified(&directory.join("obj").join("project.assets.json")) else {
        return true;
    };
    let mut newest = modified(&file);
    let mut above = Some(directory);
    while let Some(dir) = above {
        for name in RESTORE_INPUTS {
            newest = newest.max(modified(&dir.join(name)));
        }
        above = if dir == root { None } else { dir.parent() };
    }
    newest.is_some_and(|newest| newest > restored)
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn path_of(root: &Path, path: &WorkspacePath) -> PathBuf {
    let mut out = root.to_path_buf();
    out.extend(path.as_str().split('/'));
    out
}

fn directory_of(path: &WorkspacePath) -> &str {
    path.as_str().rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The project files an anchor loads, relative to the root: a solution's `.csproj` entries,
/// or the project file itself. An entry outside the root or of another kind is left out.
fn projects_of(root: &Path, anchor: &WorkspacePath) -> Vec<WorkspacePath> {
    let key = anchor.comparison_key();
    if key.ends_with(".csproj") {
        return vec![anchor.clone()];
    }
    let Ok(text) = std::fs::read_to_string(path_of(root, anchor)) else {
        return Vec::new();
    };
    let (base, entries) = if key.ends_with(".slnx") {
        (
            directory_of(anchor).to_owned(),
            quoted_after(&text, "Path=\""),
        )
    } else if key.ends_with(".sln") {
        let entries = text
            .lines()
            .filter(|line| line.trim_start().starts_with("Project("))
            .filter_map(|line| line.split('"').nth(5).map(str::to_owned))
            .collect();
        (directory_of(anchor).to_owned(), entries)
    } else if key.ends_with(".slnf") {
        let Ok(filter) = serde_json::from_str::<serde_json::Value>(&text) else {
            return Vec::new();
        };
        // The filter's projects are named relative to the solution it filters.
        let Some(solution) = filter["solution"]["path"]
            .as_str()
            .and_then(|path| relative(directory_of(anchor), path))
        else {
            return Vec::new();
        };
        let entries = filter["solution"]["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.as_str().map(str::to_owned))
            .collect();
        (directory_of(&solution).to_owned(), entries)
    } else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| relative(&base, entry))
        .filter(|path| path.comparison_key().ends_with(".csproj"))
        .collect()
}

/// Each value that follows `prefix` up to the next quote.
fn quoted_after(text: &str, prefix: &str) -> Vec<String> {
    text.match_indices(prefix)
        .filter_map(|(at, _)| {
            let rest = &text[at + prefix.len()..];
            rest.find('"').map(|end| rest[..end].to_owned())
        })
        .collect()
}

/// `entry`, written with either separator relative to `directory`, as a path under the root;
/// `None` when it climbs out of it.
fn relative(directory: &str, entry: &str) -> Option<WorkspacePath> {
    let mut parts: Vec<&str> = directory.split('/').filter(|p| !p.is_empty()).collect();
    for part in entry.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    WorkspacePath::new(&parts.join("/")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosscut_contracts::project::{InputFingerprint, ProjectCandidate};
    use crosscut_contracts::scope::{ProjectContextId, RepositoryId, WorkspaceId};
    use crosscut_contracts::semantic::{PathMap, ViewSpec};
    use crosscut_contracts::settings::SettingValue;
    use std::fs;
    use std::time::Duration;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "crosscut-restore-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn set_age(root: &Path, relative: &str, ago: u64) {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(root.join(relative))
            .unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(ago))
            .unwrap();
    }

    fn gaps(root: &Path, anchor: &str) -> Vec<CoverageGap> {
        let spec = ViewSpec {
            repository: RepositoryId(1),
            workspace: WorkspaceId(1),
            root: root.to_path_buf(),
            project_id: ProjectContextId(1),
            project: ProjectCandidate {
                source_files: None,
                key: anchor.into(),
                kind_label: "solution".into(),
                display_name: "All".into(),
                anchor: Some(WorkspacePath::new(anchor).unwrap()),
            },
            inputs: InputFingerprint([0; 32]),
            settings: SettingValue::empty_table(),
            base: None,
        };
        let paths = PathMap::new(root.to_path_buf());
        unrestored(&ViewContext {
            spec: &spec,
            paths: &paths,
        })
    }

    /// A merge worktree adds a project and a package: its restore is missing for one project
    /// and older than the project file for another, and the answer says so; a restore after
    /// the edit clears it.
    #[test]
    fn a_project_without_a_restore_or_edited_after_it_is_a_gap_until_restored() {
        let root = scratch("merge");
        write(
            &root,
            "All.slnx",
            "<Solution>\n  <Project Path=\"src/Lib/Lib.csproj\" />\n  <Project Path=\"src\\App\\App.csproj\" />\n  <Project Path=\"src/Added/Added.csproj\" />\n</Solution>\n",
        );
        for project in ["Lib", "App", "Added"] {
            write(
                &root,
                &format!("src/{project}/{project}.csproj"),
                "<Project />",
            );
        }
        for project in ["Lib", "App"] {
            write(
                &root,
                &format!("src/{project}/obj/project.assets.json"),
                "{}",
            );
            set_age(&root, &format!("src/{project}/{project}.csproj"), 100);
            set_age(&root, &format!("src/{project}/obj/project.assets.json"), 50);
        }
        // The merge brought a package reference into App, after its restore, and a project
        // that was never restored.
        set_age(&root, "src/App/App.csproj", 10);
        let found = gaps(&root, "All.slnx");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reason, GapReason::Other);
        assert!(
            found[0]
                .detail
                .contains("src/Added/Added.csproj, src/App/App.csproj"),
            "{}",
            found[0].detail
        );
        assert!(!found[0].detail.contains("Lib.csproj"));

        // A package setting above a restored project, edited later, stales it too.
        write(&root, "Directory.Packages.props", "<Project />");
        write(&root, "src/Added/obj/project.assets.json", "{}");
        for project in ["Lib", "App", "Added"] {
            set_age(&root, &format!("src/{project}/obj/project.assets.json"), 20);
        }
        set_age(&root, "Directory.Packages.props", 5);
        let found = gaps(&root, "All.slnx");
        assert_eq!(found.len(), 1);
        assert!(
            found[0]
                .detail
                .contains("src/Added/Added.csproj, src/App/App.csproj, src/Lib/Lib.csproj"),
            "{}",
            found[0].detail
        );

        for project in ["Lib", "App", "Added"] {
            set_age(&root, &format!("src/{project}/obj/project.assets.json"), 0);
        }
        assert_eq!(gaps(&root, "All.slnx"), Vec::new());
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn solution_formats_and_project_anchors_name_their_projects() {
        let root = scratch("formats");
        write(
            &root,
            "All.sln",
            "Project(\"{FAE04EC0}\") = \"Lib\", \"src\\Lib\\Lib.csproj\", \"{1}\"\nEndProject\nProject(\"{2150E333}\") = \"Items\", \"Items\", \"{2}\"\nEndProject\n",
        );
        write(
            &root,
            "Only.slnf",
            "{\"solution\": {\"path\": \"All.sln\", \"projects\": [\"src\\\\Lib\\\\Lib.csproj\"]}}",
        );
        write(&root, "src/Lib/Lib.csproj", "<Project />");
        for anchor in ["All.sln", "Only.slnf", "src/Lib/Lib.csproj"] {
            let found = gaps(&root, anchor);
            assert_eq!(found.len(), 1, "{anchor}");
            assert!(found[0].detail.contains("src/Lib/Lib.csproj"), "{anchor}");
            assert!(!found[0].detail.contains("Items"), "{anchor}");
        }
        fs::remove_dir_all(root).ok();
    }
}
