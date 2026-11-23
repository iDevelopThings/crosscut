//! The TypeScript a checkout installs, which chooses its server (ADR 0003 §2).
//!
//! TypeScript 7 and later ship the compiler as a native program in a platform package
//! (`@typescript/typescript-<platform>-<arch>`), whose `tsc --lsp` is the language server.
//! Below 7, or with no TypeScript installed, typescript-language-server serves the checkout
//! with the checkout's own tsserver, or its own when the checkout has none.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// The first major version whose compiler is native.
const NATIVE_MAJOR: u64 = 7;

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

/// The TypeScript installed for the project anchored at `anchor` (a path beneath `root`, with
/// `/` separators), found as Node resolves the `typescript` package: in the `node_modules` of
/// the anchor's directory or the nearest one above it, up to the checkout's root.
pub(crate) fn installed(root: &Path, anchor: Option<&str>) -> Installed {
    let mut directory = anchor
        .and_then(|anchor| anchor.rsplit_once('/'))
        .map(|(parent, _)| parent.to_owned());
    loop {
        let modules = match &directory {
            Some(relative) => root.join(relative).join("node_modules"),
            None => root.join("node_modules"),
        };
        if let Some(installed) = in_modules(root, &modules) {
            return installed;
        }
        directory = match directory {
            Some(relative) => relative
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_owned()),
            None => return Installed::BelowNative,
        };
    }
}

/// The TypeScript in one `node_modules`, if it holds one.
fn in_modules(root: &Path, modules: &Path) -> Option<Installed> {
    let package = modules.join("typescript");
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(package.join("package.json")).ok()?).ok()?;
    let version = manifest.get("version")?.as_str()?.to_owned();
    let major = version.split('.').next()?.parse::<u64>().ok()?;
    if major < NATIVE_MAJOR {
        return Some(Installed::BelowNative);
    }
    let program = native_program(root, modules, &package);
    Some(Installed::Native { version, program })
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
        assert_eq!(installed(&dir.0, None), Installed::BelowNative);
        dir.typescript("node_modules", "5.9.3");
        assert_eq!(
            installed(&dir.0, Some("tsconfig.json")),
            Installed::BelowNative
        );

        dir.typescript("node_modules", "7.0.2");
        assert_eq!(
            installed(&dir.0, Some("tsconfig.json")),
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
        assert_eq!(installed(&dir.0, Some("tsconfig.json")), hoisted);
        assert_eq!(
            installed(&dir.0, Some("web/app/tsconfig.json")),
            hoisted,
            "a project beneath the root resolves the root's install"
        );

        dir.typescript("web/node_modules", "6.0.0");
        assert_eq!(
            installed(&dir.0, Some("web/app/tsconfig.json")),
            Installed::BelowNative,
            "the nearest install wins"
        );

        dir.typescript("node_modules", "7.1.0-dev.20261123.1");
        assert!(matches!(
            installed(&dir.0, None),
            Installed::Native { version, .. } if version == "7.1.0-dev.20261123.1"
        ));
        dir.typescript("node_modules", "next");
        assert_eq!(installed(&dir.0, None), Installed::BelowNative);
    }

    /// A platform package nested beneath `typescript`, as npm installs one whose version
    /// conflicts with a hoisted one.
    #[test]
    fn a_nested_platform_package_is_found() {
        let dir = Dir::new("nested");
        dir.typescript("node_modules", "7.0.2");
        dir.write(&compiler("node_modules/typescript/node_modules"), "");
        assert_eq!(
            installed(&dir.0, None),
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
}
