//! What a CMake build says a project is built from, read from its `CMakeCache.txt`: nothing is
//! configured or run.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crosscut_contracts::plugin::{BuildLink, BuildLinks};

const CACHE: &str = "CMakeCache.txt";

/// Directories of a checkout whose own directories are builds, one per configuration.
const BUILD_ROOTS: &[&str] = &["out", "out/build", "build", "builds"];

/// The caches of the builds beneath `root` and when each was written: of the root itself, of
/// a directory in it, and of one in a [`BUILD_ROOTS`].
fn caches(root: &Path) -> Vec<(PathBuf, SystemTime)> {
    let mut builds = vec![root.to_owned()];
    let within = std::iter::once(root.to_owned()).chain(BUILD_ROOTS.iter().map(|b| root.join(b)));
    for directory in within {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        let directories = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()));
        builds.extend(directories.map(|entry| entry.path()));
    }
    let mut found: Vec<(PathBuf, SystemTime)> = builds
        .into_iter()
        .filter_map(|build| {
            let cache = build.join(CACHE);
            let written = std::fs::metadata(&cache).ok()?.modified().ok()?;
            Some((cache, written))
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// What the build configured last beneath `root` uses from outside it, and what it fetched.
pub(crate) fn links(root: &Path, known: Option<&BuildLinks>) -> BuildLinks {
    let read = caches(root);
    if let Some(known) = known
        && known.read == read
    {
        return known.clone();
    }
    let newest = read.iter().max_by_key(|(_, written)| *written);
    let links = newest
        .and_then(|(cache, _)| std::fs::read(cache).ok())
        .map(|bytes| {
            used(root, &String::from_utf8_lossy(&bytes), &|path| {
                path.is_dir()
            })
        })
        .unwrap_or_default();
    BuildLinks { links, read }
}

/// The links a cache's text gives, checkouts and then packages, each by path.
fn used(root: &Path, cache: &str, exists: &dyn Fn(&Path) -> bool) -> Vec<BuildLink> {
    let entries: BTreeMap<&str, &str> = cache
        .lines()
        .filter(|line| !line.starts_with(['#', '/']))
        .filter_map(|line| {
            let (name, value) = line.split_once('=')?;
            let (name, _) = name.rsplit_once(':')?;
            Some((name, value.trim()))
        })
        .collect();
    let fetched = entries
        .get("FETCHCONTENT_BASE_DIR")
        .map(|base| root.join(base));
    let mut packages: BTreeSet<PathBuf> = BTreeSet::new();
    let mut projects: BTreeSet<PathBuf> = BTreeSet::new();
    for (name, value) in &entries {
        if let Some(package) = name.strip_prefix("FETCHCONTENT_SOURCE_DIR_") {
            if !value.is_empty() {
                packages.insert(root.join(value));
            } else if let Some(base) = &fetched {
                // Fetched by this build, where it always puts one.
                let own = base.join(format!("{}-src", package.to_lowercase()));
                if exists(&own) {
                    packages.insert(own);
                }
            }
        } else if name.ends_with("_SOURCE_DIR") && !value.is_empty() {
            let path = root.join(value);
            let by_manager = name.starts_with("CPM_PACKAGE_");
            if by_manager || fetched.as_ref().is_some_and(|base| path.starts_with(base)) {
                packages.insert(path);
            } else if !path.starts_with(root) {
                projects.insert(path);
            }
        }
    }
    let link = |package| move |root: PathBuf| BuildLink { root, package };
    let projects = projects.difference(&packages).cloned().map(link(false));
    let all = projects.chain(packages.iter().cloned().map(link(true)));
    all.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cache_gives_the_projects_outside_the_root_and_what_was_fetched() {
        let cache = "\
# This is the CMakeCache file.
//Value Computed by CMake
Game_SOURCE_DIR:STATIC=F:/dev/game
Tools_SOURCE_DIR:STATIC=F:/dev/game/tools
Engine_SOURCE_DIR:STATIC=F:/dev/engine
box_SOURCE_DIR:STATIC=F:/dev/engine/out/_deps/box-src
fmt_SOURCE_DIR:STATIC=F:/dev/game/out/Debug/_deps/fmt-src
CPM_PACKAGE_lz_SOURCE_DIR:INTERNAL=C:/cpm/lz/1f
FETCHCONTENT_BASE_DIR:PATH=F:/dev/game/out/Debug/_deps
FETCHCONTENT_SOURCE_DIR_BOX:PATH=F:/dev/engine/out/_deps/box-src
FETCHCONTENT_SOURCE_DIR_STB:PATH=
FETCHCONTENT_SOURCE_DIR_GONE:PATH=
CMAKE_BUILD_TYPE:STRING=Debug
";
        let found = used(Path::new("F:/dev/game"), cache, &|path| {
            !path.ends_with("gone-src")
        });
        let found: Vec<(String, bool)> = found
            .into_iter()
            .map(|link| {
                let root = link.root.to_string_lossy().replace('\\', "/");
                (root, link.package)
            })
            .collect();
        let expected = [
            ("F:/dev/engine", false),
            ("C:/cpm/lz/1f", true),
            ("F:/dev/engine/out/_deps/box-src", true),
            ("F:/dev/game/out/Debug/_deps/fmt-src", true),
            ("F:/dev/game/out/Debug/_deps/stb-src", true),
        ];
        assert_eq!(
            found,
            expected.map(|(root, package)| (root.to_owned(), package))
        );
    }
}
