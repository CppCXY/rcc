//! Discovery of the Windows system headers, libraries and linker.
//!
//! This module uses `cpp_toolchain`'s MSVC layout discovery (the same lookup
//! `cpp_toolchain::system_headers` uses) so that installed Visual Studio and
//! Windows SDK files can be found without starting a compiler. The compilers
//! themselves are never invoked: rcc is the compiler. Only the system headers,
//! Microsoft's import/static libraries and the linker are located here.

use std::path::{Path, PathBuf};

use cpp_toolchain::msvc::{self, WindowsLayout};

/// The Windows x64 MSVC-compatible toolchain the backend targets.
#[derive(Clone, Debug)]
pub struct MsvcEnvironment {
    include_paths: Vec<PathBuf>,
    library_paths: Vec<PathBuf>,
    tools_dir: PathBuf,
}

impl MsvcEnvironment {
    /// Locate Visual Studio's C/C++ include directories and the Windows SDK.
    ///
    /// `cpp_toolchain::msvc::discover` first honours an existing developer
    /// prompt's `INCLUDE`; otherwise it asks `vswhere` and inspects the
    /// installed toolset/SDK on disk. It does not run `cl.exe`, `clang.exe` or
    /// any other compiler.
    pub fn discover() -> Result<Self, String> {
        if !cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            return Err("only the x86-64 Windows target is supported at present".into());
        }
        let layout = WindowsLayout::current();
        let found = msvc::discover(&cpp_toolchain::DiskCommands, &layout).ok_or_else(|| {
            "Visual Studio C/C++ headers and the Windows SDK were not found; \
             install the MSVC build tools or run from a developer command prompt"
                .to_string()
        })?;
        let include_paths = found.include_paths();
        if include_paths.is_empty() {
            return Err("the detected MSVC toolchain reports no include directories".into());
        }
        let tools_dir = found
            .toolset
            .cl
            .parent()
            .ok_or_else(|| format!("invalid compiler path {}", found.toolset.cl.display()))?
            .to_path_buf();

        // Mirrors the search order a Visual Studio developer prompt uses for
        // the x64 library directories. Paths that do not exist are skipped.
        let mut library_paths = Vec::new();
        let mut push = |path: PathBuf| {
            if path.is_dir() && !library_paths.contains(&path) {
                library_paths.push(path);
            }
        };
        push(found.toolset.root.join("lib").join("x64"));
        push(found.toolset.root.join("atlmfc").join("lib").join("x64"));
        if let Some(sdk) = &found.sdk {
            let root = sdk.root.join("Lib").join(&sdk.version);
            push(root.join("ucrt").join("x64"));
            push(root.join("um").join("x64"));
        }
        if let Some(lib) = std::env::var_os("LIB") {
            for path in std::env::split_paths(&lib) {
                push(path);
            }
        }
        if library_paths.is_empty() {
            return Err("the detected MSVC toolchain reports no x64 library directories".into());
        }

        Ok(Self {
            include_paths,
            library_paths,
            tools_dir,
        })
    }

    pub fn include_paths(&self) -> &[PathBuf] {
        &self.include_paths
    }

    pub fn library_paths(&self) -> &[PathBuf] {
        &self.library_paths
    }

    /// The directory containing `cl.exe`, `dumpbin.exe` and the toolset linker.
    /// The linker module performs its own linker selection from this directory.
    pub fn tools_dir(&self) -> &Path {
        &self.tools_dir
    }

    /// The disassembler used by `-S`. It ships with the same MSVC toolset as
    /// the linker, so no LLVM/Clang installation is needed.
    pub fn disassembler(&self) -> Result<PathBuf, String> {
        if let Some(named) = std::env::var_os("RCC_DUMPBIN") {
            return resolve_tool(Path::new(&named)).ok_or_else(|| {
                format!("RCC_DUMPBIN does not name a usable executable: {named:?}")
            });
        }
        let candidate = self.tools_dir.join("dumpbin.exe");
        if candidate.is_file() {
            return Ok(candidate);
        }
        Err(format!(
            "dumpbin.exe was not found beside the MSVC toolset in {}",
            self.tools_dir.display()
        ))
    }
}

pub(crate) fn resolve_tool(path: &Path) -> Option<PathBuf> {
    if path.components().count() > 1 || path.is_absolute() {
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
        if path.extension().is_none() {
            let candidate = directory.join(path).with_extension("exe");
            if candidate.is_file() {
                return std::path::absolute(candidate).ok();
            }
        }
    }
    None
}
