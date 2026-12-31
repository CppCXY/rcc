//! Windows x64 implementation of [`Platform`] (MSVC ABI / UCRT).

#![cfg_attr(
    not(all(target_os = "windows", target_arch = "x86_64")),
    allow(dead_code)
)]

mod disassembler;
mod environment;
mod linker;
mod linker_discovery;

use std::path::{Path, PathBuf};

use super::{Platform, TargetSpec};

/// OS and toolchain compatibility macros required by the UCRT and Windows SDK
/// headers. Compiler identity macros (GCC version, C standard, data-model
/// macros) belong to the compiler environment, not here.
const TARGET_MACROS: &str = r#"#define _WIN32 1
#define _WIN64 1
#define WIN32 1
#define __WIN32 1
#define __WIN32__ 1
#define __WIN64 1
#define __WIN64__ 1
#define __WINNT 1
#define __WINNT__ 1
#define _M_X64 100
#define _M_AMD64 100
#define _NO_CRT_STDIO_INLINE 1
/* rcc reports __STDC__=1 like GCC, while these headers are the MSVC UCRT.
   Keep the POSIX spellings (O_RDONLY, open, read, ...) that MSVC exposes
   because its default __STDC__ is 0. */
#define _CRT_DECLARE_NONSTDC_NAMES 1
#define __pragma(...)
"#;

pub(super) struct WindowsPlatform {
    environment: environment::MsvcEnvironment,
    target: TargetSpec,
}

impl WindowsPlatform {
    pub(super) fn discover() -> Result<Self, String> {
        Ok(Self {
            environment: environment::MsvcEnvironment::discover()?,
            target: TargetSpec::WINDOWS_X64_MSVC,
        })
    }
}

impl Platform for WindowsPlatform {
    fn name(&self) -> &'static str {
        "windows-x64-msvc"
    }

    fn target(&self) -> &TargetSpec {
        &self.target
    }

    fn supports_target(&self, target: &str) -> bool {
        target == self.target.triple
    }

    fn target_macros(&self) -> String {
        TARGET_MACROS.to_string()
    }

    fn include_paths(&self) -> &[PathBuf] {
        self.environment.include_paths()
    }

    fn link(
        &self,
        inputs: &[PathBuf],
        output: &Path,
        extra_arguments: &[String],
    ) -> Result<(), String> {
        linker::link(&self.environment, inputs, output, extra_arguments)
    }

    fn disassemble(&self, object: &Path) -> Result<String, String> {
        disassembler::disassemble(&self.environment, object)
    }

    fn object_extension(&self) -> &'static str {
        "obj"
    }

    fn default_executable_name(&self) -> &'static str {
        "a.exe"
    }

    fn inline_crt_alias(&self, name: &str) -> Option<&'static str> {
        Some(match name {
            "time" => "_time64",
            "gmtime" => "_gmtime64",
            "localtime" => "_localtime64",
            "mktime" => "_mktime64",
            "difftime" => "_difftime64",
            "ctime" => "_ctime64",
            "_mkgmtime" => "_mkgmtime64",
            "timespec_get" => "_timespec64_get",
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::platform::windows::TARGET_MACROS;

    #[test]
    fn target_macros_keep_ucrt_nonstandard_names() {
        assert!(TARGET_MACROS.contains("#define _CRT_DECLARE_NONSTDC_NAMES 1\n"));
    }
}
