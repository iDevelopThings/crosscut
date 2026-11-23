//! The TypeScript a checkout installs, which chooses its server (ADR 0003 §2).
//!
//! TypeScript 7 and later ship the compiler as a native program in a platform package
//! (`@typescript/typescript-<platform>-<arch>`), whose `tsc --lsp` is the language server.
//! Below 7, or with no TypeScript installed, typescript-language-server serves the checkout
//! with the checkout's own tsserver, or its own when the checkout has none.
//!
//! The package is the one the plugin's `typescript` setting names, else a TypeScript 7 or
//! later the project's `package.json` installs under an alias (`npm:typescript@…`), else the
//! `typescript` package Node resolves.

use std::path::{Path, PathBuf};

use crosscut_contracts::settings::SettingValue;
use crosscut_contracts::source::WorkspacePath;
use semver::Version;
use serde_json::Value;

/// The first major version whose compiler is native.
const NATIVE_MAJOR: u64 = 7;

/// The key of the plugin's table naming the package to use, relative to the checkout's root.
pub(crate) const SETTING: &str = "typescript";

/// The dependency lists of a `package.json` an alias may be declared in.
const DEPENDENCY_LISTS: &[&str] = &[
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
];

/// How a dependency's spec installs TypeScript under another name.
const ALIAS_PREFIX: &str = "npm:typescript@";

/// The server a checkout's installed TypeScript chooses.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Installed {
    /// No TypeScript, or one below 7.
    BelowNative,
    /// TypeScript `version`, 7 or later. `program` is its native compiler beneath the
    /// checkout's root, with `/` separators; `None` when the install lacks this platform's
    /// package.
    Native {
        version: String,
        program: Option<String>,
    },
    /// The `typescript` setting names no TypeScript package. The text says why, following
    /// "the setting": what the directory it names holds instead, or what is wrong with it.
    Unusable(String),
}

/// The package the plugin's table names with [`SETTING`], `None` when it names none, or what
/// is wrong with the value. A value the pass refused ([`check_setting`]) can still arrive
/// here, since a view reads the file as it is now, so it is reported rather than dropped:
/// dropping it would serve the checkout from a TypeScript the setting meant to replace.
pub(crate) fn setting(table: &SettingValue) -> Option<Result<WorkspacePath, String>> {
    Some(parse_setting(table.as_table()?.get(SETTING)?))
}

/// What is wrong with a value of the [`SETTING`], checked when the file is read.
pub(crate) fn check_setting(value: &SettingValue) -> Option<String> {
    parse_setting(value).err()
}

/// The value as a relative path inside the checkout, or what is wrong with it.
fn parse_setting(value: &SettingValue) -> Result<WorkspacePath, String> {
    let Some(text) = value.as_str() else {
        return Err(format!("is {}, not a string", value.kind()));
    };
    WorkspacePath::new(text)
        .map_err(|_| format!("is {text}, not a relative path inside the checkout"))
}

/// Node's names for this platform and architecture, as the platform packages are named.
fn platform_package() -> String {
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        "solaris" | "illumos" => "sunos",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        "powerpc64" => "ppc64",
        "loongarch64" => "loong64",
        "mips64" => "mips64el",
        other => other,
    };
    format!("typescript-{platform}-{arch}")
}

/// The TypeScript for the project anchored at `anchor` (a path beneath `root`, with `/`
/// separators). `named` (the plugin's [`SETTING`]) decides when given. Otherwise each
/// directory from the anchor's up to the checkout's root is asked in turn: an installed
/// TypeScript of 7 or later that its `package.json` declares under an alias decides, the
/// highest among several; else a `typescript` package in its `node_modules` decides, as Node
/// resolves the plain name, so a nearer pin keeps its version. A workspace's root may so
/// declare the tooling its packages are served by.
pub(crate) fn installed(
    root: &Path,
    anchor: Option<&str>,
    named: Option<&WorkspacePath>,
) -> Installed {
    if let Some(named) = named {
        return named_package(root, named);
    }
    let directories = upward(anchor);
    (0..directories.len())
        .find_map(|at| {
            if let Some(aliased) = aliased(root, &directories[at..]) {
                return Some(aliased);
            }
            let modules = root
                .join(program_path(&directories[at]))
                .join("node_modules");
            let package = modules.join("typescript");
            // The nearest install decides, even one whose version cannot be read.
            package.join("package.json").is_file().then(|| {
                typescript_version(&package).map_or(Installed::BelowNative, |version| {
                    choose(root, &modules, &package, version)
                })
            })
        })
        .unwrap_or(Installed::BelowNative)
}

/// The anchor's directory and each above it, ending with the checkout's root (`""`).
fn upward(anchor: Option<&str>) -> Vec<String> {
    let mut directories = Vec::new();
    let mut directory = anchor
        .and_then(|anchor| anchor.rsplit_once('/'))
        .map(|(parent, _)| parent.to_owned());
    while let Some(relative) = directory {
        directory = relative
            .rsplit_once('/')
            .map(|(parent, _)| parent.to_owned());
        directories.push(relative);
    }
    directories.push(String::new());
    directories
}

/// The server the `typescript` package at `package`, of `version`, chooses.
fn choose(root: &Path, modules: &Path, package: &Path, version: Version) -> Installed {
    if version.major < NATIVE_MAJOR {
        return Installed::BelowNative;
    }
    Installed::Native {
        version: version.to_string(),
        program: native_program(root, modules, package),
    }
}

/// The version of the `typescript` package at `package`, or what the directory holds instead.
fn typescript_version(package: &Path) -> Result<Version, String> {
    let manifest: Value = std::fs::read(package.join("package.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or("holds no package.json")?;
    match manifest.get("name").and_then(Value::as_str) {
        Some("typescript") => {}
        Some(other) => return Err(format!("holds the package {other}, not typescript")),
        None => return Err("holds a package.json without a name".into()),
    }
    let version = manifest
        .get("version")
        .and_then(Value::as_str)
        .ok_or("holds a typescript package.json without a version")?;
    Version::parse(version).map_err(|_| format!("holds typescript {version}, not a version"))
}

/// The package the setting names. Its native compiler is looked for as for any install, the
/// directory holding the package standing for its `node_modules`.
fn named_package(root: &Path, named: &WorkspacePath) -> Installed {
    let package = root.join(program_path(named.as_str()));
    match typescript_version(&package) {
        Ok(version) => {
            let modules = package
                .parent()
                .map_or_else(|| root.to_owned(), Path::to_owned);
            choose(root, &modules, &package, version)
        }
        Err(reason) => Installed::Unusable(format!("names {}, which {reason}", named.as_str())),
    }
}

/// The highest TypeScript of 7 or later that the `package.json` of `directories[0]` declares
/// under an alias, each resolved as Node resolves a package from that directory: in the
/// `node_modules` of it or the nearest directory above. `None` when it declares no such alias
/// that is installed.
fn aliased(root: &Path, directories: &[String]) -> Option<Installed> {
    let bytes = std::fs::read(
        root.join(program_path(&directories[0]))
            .join("package.json"),
    )
    .ok()?;
    let manifest: Value = serde_json::from_slice(&bytes).ok()?;
    let aliases = DEPENDENCY_LISTS
        .iter()
        .filter_map(|list| manifest.get(list)?.as_object())
        .flatten()
        .filter(|(_, spec)| {
            spec.as_str()
                .is_some_and(|spec| spec.starts_with(ALIAS_PREFIX))
        })
        .map(|(alias, _)| alias.as_str());
    let mut best: Option<(Version, PathBuf, PathBuf)> = None;
    for alias in aliases {
        let Some((version, modules, package)) = directories.iter().find_map(|directory| {
            let modules = root.join(program_path(directory)).join("node_modules");
            let package = modules.join(program_path(alias));
            Some((typescript_version(&package).ok()?, modules, package))
        }) else {
            continue;
        };
        if version.major >= NATIVE_MAJOR && best.as_ref().is_none_or(|(top, ..)| version > *top) {
            best = Some((version, modules, package));
        }
    }
    let (version, modules, package) = best?;
    Some(choose(root, &modules, &package, version))
}

/// The native compiler of the `typescript` package at `package`, relative to `root`. npm,
/// Yarn and Bun hoist the platform package beside it, or nest it beneath it when versions
/// conflict; pnpm links it beside the package's real directory in its store.
fn native_program(root: &Path, modules: &Path, package: &Path) -> Option<String> {
    let name = platform_package();
    let program = format!("tsc{}", std::env::consts::EXE_SUFFIX);
    let beneath = |parent: &Path| {
        parent
            .join("@typescript")
            .join(&name)
            .join("lib")
            .join(&program)
    };
    let mut candidates = vec![beneath(modules), beneath(&package.join("node_modules"))];
    let real_root = std::fs::canonicalize(root).ok();
    if let Some(real) = std::fs::canonicalize(package)
        .ok()
        .and_then(|real| real.parent().map(Path::to_owned))
    {
        candidates.push(beneath(&real));
    }
    candidates.into_iter().find_map(|candidate| {
        if !candidate.is_file() {
            return None;
        }
        let relative = match candidate.strip_prefix(root) {
            Ok(relative) => relative.to_owned(),
            Err(_) => candidate.strip_prefix(real_root.as_ref()?).ok()?.to_owned(),
        };
        Some(slashed(&relative))
    })
}

fn slashed(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// The program's path on this machine, from its form in a sharing key.
pub(crate) fn program_path(program: &str) -> PathBuf {
    program.split('/').collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "crosscut-ts-installed-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, relative: &str, text: &str) {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn typescript(&self, modules: &str, version: &str) {
            self.write(
                &format!("{modules}/typescript/package.json"),
                &format!(r#"{{"name": "typescript", "version": "{version}"}}"#),
            );
        }

        /// TypeScript `version` installed at `<modules>/<alias>`.
        fn aliased(&self, modules: &str, alias: &str, version: &str) {
            self.write(
                &format!("{modules}/{alias}/package.json"),
                &format!(r#"{{"name": "typescript", "version": "{version}"}}"#),
            );
        }
    }

    fn native(version: &str, program: Option<String>) -> Installed {
        Installed::Native {
            version: version.into(),
            program,
        }
    }

    fn path(text: &str) -> WorkspacePath {
        WorkspacePath::new(text).unwrap()
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn compiler(modules: &str) -> String {
        format!(
            "{modules}/@typescript/{}/lib/tsc{}",
            platform_package(),
            std::env::consts::EXE_SUFFIX
        )
    }

    /// The version decides, read from the `node_modules` nearest the project's anchor; no
    /// install, or one Node cannot read, keeps the older server.
    #[test]
    fn the_installed_major_version_chooses_the_server() {
        let dir = Dir::new("versions");
        assert_eq!(installed(&dir.0, None, None), Installed::BelowNative);
        dir.typescript("node_modules", "5.9.3");
        assert_eq!(
            installed(&dir.0, Some("tsconfig.json"), None),
            Installed::BelowNative
        );

        dir.typescript("node_modules", "7.0.2");
        assert_eq!(
            installed(&dir.0, Some("tsconfig.json"), None),
            Installed::Native {
                version: "7.0.2".into(),
                program: None
            },
            "without its platform package there is no program"
        );
        dir.write(&compiler("node_modules"), "");
        let hoisted = Installed::Native {
            version: "7.0.2".into(),
            program: Some(compiler("node_modules")),
        };
        assert_eq!(installed(&dir.0, Some("tsconfig.json"), None), hoisted);
        assert_eq!(
            installed(&dir.0, Some("web/app/tsconfig.json"), None),
            hoisted,
            "a project beneath the root resolves the root's install"
        );

        dir.typescript("web/node_modules", "6.0.0");
        assert_eq!(
            installed(&dir.0, Some("web/app/tsconfig.json"), None),
            Installed::BelowNative,
            "the nearest install wins"
        );

        dir.typescript("node_modules", "7.1.0-dev.20261123.1");
        assert!(matches!(
            installed(&dir.0, None, None),
            Installed::Native { version, .. } if version == "7.1.0-dev.20261123.1"
        ));
        dir.typescript("node_modules", "next");
        assert_eq!(installed(&dir.0, None, None), Installed::BelowNative);
    }

    /// A platform package nested beneath `typescript`, as npm installs one whose version
    /// conflicts with a hoisted one.
    #[test]
    fn a_nested_platform_package_is_found() {
        let dir = Dir::new("nested");
        dir.typescript("node_modules", "7.0.2");
        dir.write(&compiler("node_modules/typescript/node_modules"), "");
        assert_eq!(
            installed(&dir.0, None, None),
            Installed::Native {
                version: "7.0.2".into(),
                program: Some(compiler("node_modules/typescript/node_modules")),
            }
        );
        assert_eq!(
            program_path(&compiler("node_modules")),
            Path::new("node_modules")
                .join("@typescript")
                .join(platform_package())
                .join("lib")
                .join(format!("tsc{}", std::env::consts::EXE_SUFFIX))
        );
    }

    /// Lathe's install: TypeScript 7 under an alias beside a plain 6 kept for other tools.
    /// An alias of 7 or later wins over the plain package, the highest among several; one
    /// below 7, one not installed, one whose directory holds another package, and a spec
    /// that is not an alias of TypeScript leave the choice to the plain package.
    #[test]
    fn an_aliased_typescript_7_wins_over_the_plain_package() {
        let dir = Dir::new("aliases");
        dir.typescript("node_modules", "6.0.3");
        dir.write(
            "package.json",
            r#"{"devDependencies": {"typescript": "6.0.3", "typescript7": "npm:typescript@7.0.2"},
               "dependencies": {"old": "npm:typescript@5.9.3", "absent": "npm:typescript@7.1.0",
                                "other": "npm:typescript@7.0.0", "tsgo": "npm:@typescript/native-preview@7"}}"#,
        );
        dir.aliased("node_modules", "old", "5.9.3");
        dir.write(
            "node_modules/other/package.json",
            r#"{"name": "not-typescript", "version": "9.0.0"}"#,
        );
        dir.aliased("node_modules", "tsgo", "9.0.0");
        assert_eq!(
            installed(&dir.0, Some("tsconfig.json"), None),
            Installed::BelowNative,
            "an alias not yet installed, or of a package other than typescript, is not used"
        );

        dir.aliased("node_modules", "typescript7", "7.0.2");
        dir.write(&compiler("node_modules"), "");
        assert_eq!(
            installed(&dir.0, Some("tsconfig.json"), None),
            native("7.0.2", Some(compiler("node_modules"))),
            "the platform package hoisted beside the alias"
        );

        dir.aliased("node_modules", "absent", "7.1.0");
        assert_eq!(
            installed(&dir.0, Some("tsconfig.json"), None),
            native("7.1.0", Some(compiler("node_modules"))),
            "the highest version wins"
        );
    }

    /// Each directory from the anchor's upward is asked in turn: its manifest's installed
    /// alias of 7 or later, else its own `node_modules/typescript`. So a workspace root's
    /// alias serves a package beneath it, a nearer plain install pins its version, and a
    /// nearer alias wins over that pin. An alias resolves upward from its manifest, as a
    /// hoisting workspace installs it, its platform package possibly nested beneath it.
    #[test]
    fn each_directory_upward_is_asked_for_an_alias_then_its_own_install() {
        let dir = Dir::new("alias-walk");
        dir.typescript("node_modules", "6.0.3");
        dir.write(
            "package.json",
            r#"{"devDependencies": {"ts7": "npm:typescript@7.0.2"}}"#,
        );
        dir.write("web/package.json", r#"{"name": "web"}"#);
        dir.aliased("node_modules", "ts7", "7.0.2");
        dir.write(&compiler("node_modules/ts7/node_modules"), "");
        let root_alias = native("7.0.2", Some(compiler("node_modules/ts7/node_modules")));
        assert_eq!(installed(&dir.0, Some("tsconfig.json"), None), root_alias);
        assert_eq!(
            installed(&dir.0, Some("web/app/tsconfig.json"), None),
            root_alias,
            "web's manifest declares no alias and web installs no typescript, so the root decides"
        );

        dir.typescript("web/node_modules", "6.0.3");
        assert_eq!(
            installed(&dir.0, Some("web/app/tsconfig.json"), None),
            Installed::BelowNative,
            "web's own install pins it below the root's alias"
        );

        dir.write(
            "web/package.json",
            r#"{"devDependencies": {"@scope/ts": "npm:typescript@7.0.2"}}"#,
        );
        dir.aliased("node_modules", "@scope/ts", "7.0.2");
        assert_eq!(
            installed(&dir.0, Some("web/app/tsconfig.json"), None),
            native("7.0.2", None),
            "web's own alias wins over its pin: scoped, hoisted to the root, its platform              package missing"
        );
    }

    /// The setting decides whatever is installed: a package below 7 keeps the older server
    /// though an alias of 7 is installed, one of 7 serves though the plain package is 6, and
    /// a path holding no TypeScript package is named with what it holds.
    #[test]
    fn the_setting_names_the_package_whatever_detection_would_choose() {
        let dir = Dir::new("setting");
        dir.typescript("node_modules", "6.0.3");
        dir.write(
            "package.json",
            r#"{"devDependencies": {"typescript7": "npm:typescript@7.0.2"}}"#,
        );
        dir.aliased("node_modules", "typescript7", "7.0.2");
        dir.write(&compiler("node_modules"), "");
        assert_eq!(
            installed(&dir.0, None, Some(&path("node_modules/typescript"))),
            Installed::BelowNative
        );
        dir.aliased("vendor/ts/node_modules", "typescript", "7.0.2");
        dir.write(&compiler("vendor/ts/node_modules"), "");
        std::fs::remove_dir_all(dir.0.join("node_modules/typescript7")).unwrap();
        assert_eq!(installed(&dir.0, None, None), Installed::BelowNative);
        assert_eq!(
            installed(
                &dir.0,
                None,
                Some(&path("vendor/ts/node_modules/typescript"))
            ),
            native("7.0.2", Some(compiler("vendor/ts/node_modules")))
        );

        for (named, reason) in [
            ("node_modules/nothing", "holds no package.json"),
            (
                "node_modules/other",
                "holds the package other, not typescript",
            ),
        ] {
            dir.write(
                "node_modules/other/package.json",
                r#"{"name": "other", "version": "1.0.0"}"#,
            );
            assert_eq!(
                installed(&dir.0, None, Some(&path(named))),
                Installed::Unusable(format!("names {named}, which {reason}"))
            );
        }
    }

    #[test]
    fn the_setting_is_a_relative_path_inside_the_checkout() {
        let table = |value: SettingValue| {
            SettingValue::Table([(SETTING.to_owned(), value)].into_iter().collect())
        };
        let named = table(SettingValue::String("node_modules/typescript7".into()));
        assert_eq!(setting(&named), Some(Ok(path("node_modules/typescript7"))));
        assert_eq!(setting(&SettingValue::empty_table()), None);
        assert_eq!(
            check_setting(&SettingValue::String("node_modules/typescript7".into())),
            None
        );
        for wrong in ["../typescript", "C:/typescript", "/typescript", ""] {
            let problem = format!("is {wrong}, not a relative path inside the checkout");
            assert_eq!(
                check_setting(&SettingValue::String(wrong.into())).as_deref(),
                Some(problem.as_str())
            );
            assert_eq!(
                setting(&table(SettingValue::String(wrong.into()))),
                Some(Err(problem)),
                "a value the pass refused is reported, not dropped"
            );
        }
        assert_eq!(
            check_setting(&SettingValue::Integer(7)).as_deref(),
            Some("is an integer, not a string")
        );
    }
}
