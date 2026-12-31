//! Discovery of the Linux x86-64 headers, startup files and loader paths.
//!
//! The compiler never asks GCC or Clang to print its search list.  It looks
//! for the small compiler-owned header directories directly and combines them
//! with the normal multiarch/libc include directories.  The linker and
//! disassembler are discovered separately.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub(super) struct StartupFiles {
    pub crt1: Option<PathBuf>,
    pub scrt1: Option<PathBuf>,
    pub crti: Option<PathBuf>,
    pub crtn: Option<PathBuf>,
    pub crtbegin_shared: Option<PathBuf>,
    pub crtend_shared: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub(super) struct DynamicLoader {
    /// Path recorded in the executable's `PT_INTERP` program header.
    pub guest: String,
}

#[derive(Clone, Debug)]
pub(super) struct LinuxEnvironment {
    include_paths: Vec<PathBuf>,
    library_paths: Vec<PathBuf>,
    gcc_library_dir: Option<PathBuf>,
    startup: StartupFiles,
    dynamic_loader: Option<DynamicLoader>,
}

#[derive(Clone, Debug)]
struct GccInstall {
    include: PathBuf,
    include_fixed: Option<PathBuf>,
    library_dir: PathBuf,
    version: Vec<u32>,
}

impl LinuxEnvironment {
    pub(super) fn discover() -> Result<Self, String> {
        Self::discover_in(sysroot())
    }

    pub(super) fn discover_in(root: PathBuf) -> Result<Self, String> {
        let gcc = find_gcc_install(&root);
        let mut include_paths = Vec::new();

        for variable in ["RCC_INCLUDE_PATH", "CPATH"] {
            append_environment_dirs(&mut include_paths, variable);
        }
        if let Some(gcc) = &gcc {
            push_existing_dir(&mut include_paths, &gcc.include);
        } else if let Some(clang) = find_clang_include(&root) {
            push_existing_dir(&mut include_paths, &clang);
        }
        push_existing_dir(&mut include_paths, &root.join("usr/local/include"));
        if let Some(gcc) = &gcc
            && let Some(fixed) = &gcc.include_fixed
        {
            push_existing_dir(&mut include_paths, fixed);
        }
        push_existing_dir(
            &mut include_paths,
            &root.join("usr/include/x86_64-linux-gnu"),
        );
        push_existing_dir(&mut include_paths, &root.join("usr/include"));
        append_environment_dirs(&mut include_paths, "C_INCLUDE_PATH");

        if include_paths.is_empty() {
            return Err(format!(
                "no Linux C headers were found under {}; install libc development \
                 headers and a GCC (or Clang) builtin-header directory, or set \
                 RCC_INCLUDE_PATH",
                root.display()
            ));
        }

        let library_paths = discover_library_paths(&root);
        let gcc_library_dir = gcc.as_ref().map(|install| install.library_dir.clone());
        let startup = find_startup_files(&library_paths, gcc_library_dir.as_deref());
        let dynamic_loader = find_dynamic_loader(&root);
        Ok(Self {
            include_paths,
            library_paths,
            gcc_library_dir,
            startup,
            dynamic_loader,
        })
    }

    pub(super) fn include_paths(&self) -> &[PathBuf] {
        &self.include_paths
    }

    pub(super) fn library_paths(&self) -> &[PathBuf] {
        &self.library_paths
    }

    pub(super) fn gcc_library_dir(&self) -> Option<&Path> {
        self.gcc_library_dir.as_deref()
    }

    pub(super) fn startup(&self) -> &StartupFiles {
        &self.startup
    }

    pub(super) fn dynamic_loader(&self) -> Option<&DynamicLoader> {
        self.dynamic_loader.as_ref()
    }

    #[cfg(test)]
    pub(super) fn for_test(
        library_paths: Vec<PathBuf>,
        gcc_library_dir: Option<PathBuf>,
        startup: StartupFiles,
        dynamic_loader: Option<DynamicLoader>,
    ) -> Self {
        Self {
            include_paths: Vec::new(),
            library_paths,
            gcc_library_dir,
            startup,
            dynamic_loader,
        }
    }
}

fn sysroot() -> PathBuf {
    std::env::var_os("RCC_SYSROOT")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn append_environment_dirs(paths: &mut Vec<PathBuf>, variable: &str) {
    let Some(value) = std::env::var_os(variable) else {
        return;
    };
    for path in std::env::split_paths(&value) {
        push_existing_dir(paths, &path);
    }
}

fn push_existing_dir(paths: &mut Vec<PathBuf>, path: &Path) {
    if path.is_dir() && !paths.iter().any(|existing| existing == path) {
        paths.push(path.to_path_buf());
    }
}

fn discover_library_paths(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for relative in [
        "usr/local/lib",
        "usr/lib/x86_64-linux-gnu",
        "lib/x86_64-linux-gnu",
        "usr/lib64",
        "lib64",
        "usr/lib",
        "lib",
    ] {
        push_existing_dir(&mut paths, &root.join(relative));
    }
    paths
}

fn find_startup_files(library_paths: &[PathBuf], gcc_library_dir: Option<&Path>) -> StartupFiles {
    let mut directories = library_paths.to_vec();
    if let Some(directory) = gcc_library_dir {
        directories.push(directory.to_path_buf());
    }
    let find = |names: &[&str]| {
        directories.iter().find_map(|directory| {
            names
                .iter()
                .map(|name| directory.join(name))
                .find(|candidate| candidate.is_file())
        })
    };
    StartupFiles {
        crt1: find(&["crt1.o"]),
        scrt1: find(&["Scrt1.o"]),
        crti: find(&["crti.o"]),
        crtn: find(&["crtn.o"]),
        crtbegin_shared: find(&["crtbeginS.o"]),
        crtend_shared: find(&["crtendS.o"]),
    }
}

fn find_dynamic_loader(root: &Path) -> Option<DynamicLoader> {
    for guest in [
        "/lib64/ld-linux-x86-64.so.2",
        "/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
        "/usr/lib/x86_64-linux-gnu/ld-linux-x86-64.so.2",
        "/usr/lib64/ld-linux-x86-64.so.2",
        "/lib/ld-linux-x86-64.so.2",
    ] {
        let host = root.join(guest.trim_start_matches('/'));
        if host.is_file() {
            return Some(DynamicLoader {
                guest: guest.to_string(),
            });
        }
    }
    None
}

fn find_gcc_install(root: &Path) -> Option<GccInstall> {
    let mut candidates = Vec::new();
    for relative in [
        "usr/lib/gcc",
        "usr/lib64/gcc",
        "usr/local/lib/gcc",
        "lib/gcc",
    ] {
        let base = root.join(relative);
        let Ok(triples) = fs::read_dir(&base) else {
            continue;
        };
        for triple in triples.flatten() {
            let triple_path = triple.path();
            if !triple_path.is_dir() {
                continue;
            }
            let triple_name = triple.file_name().to_string_lossy().into_owned();
            if !triple_name.starts_with("x86_64") {
                continue;
            }
            let Ok(versions) = fs::read_dir(&triple_path) else {
                continue;
            };
            for version in versions.flatten() {
                let directory = version.path();
                let include = directory.join("include");
                if !include.join("stdarg.h").is_file() {
                    continue;
                }
                let include_fixed = directory.join("include-fixed");
                candidates.push(GccInstall {
                    include,
                    include_fixed: include_fixed.is_dir().then_some(include_fixed),
                    library_dir: directory.clone(),
                    version: version_key(&version.file_name().to_string_lossy()),
                });
            }
        }
    }
    candidates.sort_by(|left, right| {
        left.version
            .cmp(&right.version)
            .then_with(|| left.include.cmp(&right.include))
    });
    candidates.pop()
}

fn find_clang_include(root: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for relative in ["usr/lib", "usr/local/lib"] {
        let base = root.join(relative);
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let directory = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let resource = if name.starts_with("llvm-") {
                directory.join("lib/clang")
            } else if name == "clang" {
                directory
            } else {
                continue;
            };
            let Ok(versions) = fs::read_dir(&resource) else {
                continue;
            };
            for version in versions.flatten() {
                let include = version.path().join("include");
                if include.join("stdarg.h").is_file() {
                    candidates.push(include);
                }
            }
        }
    }
    candidates.sort();
    candidates.pop()
}

fn version_key(name: &str) -> Vec<u32> {
    name.split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0))
        .collect()
}

pub(super) fn resolve_tool(name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() || path.components().count() > 1 {
        return path
            .is_file()
            .then(|| std::path::absolute(path).ok())
            .flatten();
    }
    let path_variable = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path_variable) {
        let candidate = directory.join(path);
        if candidate.is_file() {
            return std::path::absolute(candidate).ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a local Linux sysroot; set RCC_TEST_LINUX_SYSROOT"]
    fn discovers_headers_libraries_startup_files_and_loader() {
        let Some(root) = std::env::var_os("RCC_TEST_LINUX_SYSROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let environment = LinuxEnvironment::discover_in(root).unwrap();
        assert!(
            environment
                .include_paths()
                .iter()
                .any(|path| path.ends_with("usr/include"))
        );
        assert!(environment.include_paths().iter().any(|path| {
            path.components()
                .any(|component| component.as_os_str() == "gcc" || component.as_os_str() == "clang")
        }));
        assert!(
            environment
                .library_paths()
                .iter()
                .any(|path| path.ends_with("usr/lib/x86_64-linux-gnu"))
        );
        assert!(environment.startup().crt1.is_some());
        assert!(environment.startup().scrt1.is_some());
        assert!(environment.startup().crti.is_some());
        assert!(environment.startup().crtn.is_some());
        assert!(environment.startup().crtbegin_shared.is_some());
        assert!(environment.startup().crtend_shared.is_some());
        assert!(environment.dynamic_loader().is_some());
        if let Some(gcc) = environment.gcc_library_dir() {
            assert!(gcc.join("libgcc.a").is_file());
            assert!(gcc.join("libgcc_eh.a").is_file());
        }
    }
}
