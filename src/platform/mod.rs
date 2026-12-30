//! Host platforms and target toolchains.
//!
//! Everything that differs between operating systems or target ABIs lives
//! behind [`Platform`]: system include directories, platform compatibility
//! macros, the linker, the disassembler and default file names. The driver and
//! frontend use this trait rather than Windows-specific APIs, so adding a
//! platform means implementing one trait and selecting it in [`current`].

mod linux;
mod target;
mod windows;

use std::path::{Path, PathBuf};

#[allow(unused_imports)]
pub use target::{
    AbiKind, Architecture, DataModel, Endianness, LongDoubleFormat, OperatingSystem, TargetSpec,
};

pub trait Platform {
    /// Short platform/ABI name, for diagnostics and tracing.
    fn name(&self) -> &'static str;

    /// Target facts shared with the compiler environment and backend.
    fn target(&self) -> &TargetSpec;

    /// Whether a `--target=<triple>` spelling names this platform's target.
    fn supports_target(&self, target: &str) -> bool;

    /// OS/ABI compatibility macros needed by this platform's system headers.
    fn target_macros(&self) -> String;

    /// System include directories, in the platform's search order.
    fn include_paths(&self) -> &[PathBuf];

    /// Link target objects into an executable (or DLL/shared object).
    fn link(
        &self,
        inputs: &[PathBuf],
        output: &Path,
        extra_arguments: &[String],
    ) -> Result<(), String>;

    /// Produce a human-readable disassembly listing for an object file.
    fn disassemble(&self, object: &Path) -> Result<String, String>;

    /// Default object-file extension for `-c` without `-o`.
    fn object_extension(&self) -> &'static str;

    /// Default executable name when linking without `-o`.
    fn default_executable_name(&self) -> &'static str;

    /// A CRT inline wrapper and the exported symbol implementing it.
    ///
    /// The UCRT declares functions such as `time` only as `static __inline`
    /// definitions that forward to `_time64`. rcc does not compile system
    /// header bodies, so a direct reference to the wrapper is redirected here.
    fn inline_crt_alias(&self, name: &str) -> Option<&'static str> {
        let _ = name;
        None
    }
}

/// Select the platform implementation for the host environment.
pub fn current() -> Result<Box<dyn Platform>, String> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Ok(Box::new(windows::WindowsPlatform::discover()?))
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Ok(Box::new(linux::LinuxPlatform::discover()?))
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64")
    )))]
    {
        Err("no platform implementation is available for this host".into())
    }
}
