//! Linker selection, kept separate from header discovery.
//!
//! The linker is never obtained by asking a C compiler to drive a link. rcc
//! looks for an explicit `RCC_LINKER`, then for a linker installed in the
//! Visual Studio toolset directory that cpp_toolchain's layout discovery found.

use std::path::{Path, PathBuf};

use super::environment::{MsvcEnvironment, resolve_tool};

pub fn find(environment: &MsvcEnvironment) -> Result<PathBuf, String> {
    if let Some(named) = std::env::var_os("RCC_LINKER") {
        return resolve_tool(Path::new(&named))
            .ok_or_else(|| format!("RCC_LINKER does not name a usable executable: {named:?}"));
    }
    // Both accept the MSVC linker command-line shape used by this module.
    for name in ["link.exe", "lld-link.exe"] {
        let candidate = environment.tools_dir().join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "neither link.exe nor lld-link.exe was found in the toolset directory {}",
        environment.tools_dir().display()
    ))
}
