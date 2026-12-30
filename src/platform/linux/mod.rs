//! Linux x86-64 implementation of [`Platform`] (System V ABI / ELF).

#![cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]

mod disassembler;
mod environment;
mod linker;

use std::path::{Path, PathBuf};

use super::{Platform, TargetSpec};

/// Operating-system macros a GNU/Linux target exposes to its headers.  The
/// compiler identity (`__GNUC__`, integer type limits, ...) is supplied by the
/// compiler environment instead.
const TARGET_MACROS: &str = r#"#define __linux__ 1
#define __linux 1
#define linux 1
#define __unix__ 1
#define __unix 1
#define unix 1
#define __ELF__ 1
#define __gnu_linux__ 1
"#;

pub(super) struct LinuxPlatform {
    environment: environment::LinuxEnvironment,
    target: TargetSpec,
}

impl LinuxPlatform {
    pub(super) fn discover() -> Result<Self, String> {
        Ok(Self {
            environment: environment::LinuxEnvironment::discover()?,
            target: TargetSpec::LINUX_X64_GNU,
        })
    }
}

impl Platform for LinuxPlatform {
    fn name(&self) -> &'static str {
        "linux-x64-systemv"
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
        disassembler::disassemble(object)
    }

    fn object_extension(&self) -> &'static str {
        "o"
    }

    fn default_executable_name(&self) -> &'static str {
        "a.out"
    }
}
