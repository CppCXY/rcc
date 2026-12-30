//! Linker discovery and invocation.
//!
//! rcc does not delegate to Clang or GCC drivers. It discovers Microsoft's
//! linker (or an explicit `RCC_LINKER` override), supplies the x64 library
//! directories discovered from the installed Visual Studio/Windows SDK, and
//! passes the target objects directly to the linker.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::environment::MsvcEnvironment;
use super::linker_discovery;

/// Build an executable (or DLL with `-shared`) from COFF objects.
pub(super) fn link(
    environment: &MsvcEnvironment,
    inputs: &[PathBuf],
    output: &Path,
    extra_arguments: &[String],
) -> Result<(), String> {
    let linker = linker_discovery::find(environment)?;
    let arguments = command_arguments(&environment, output, extra_arguments)?;

    let mut command = Command::new(&linker);
    command.args(&arguments);
    for input in inputs {
        command.arg(input);
    }
    let result = command
        .output()
        .map_err(|error| format!("cannot invoke linker {}: {error}", linker.display()))?;
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    if !result.status.success() {
        return Err(format!(
            "linker {} failed:\n{stdout}{stderr}",
            linker.display()
        ));
    }
    if !stdout.is_empty() {
        eprint!("{stdout}");
    }
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    Ok(())
}

fn command_arguments(
    environment: &MsvcEnvironment,
    output: &Path,
    extra_arguments: &[String],
) -> Result<Vec<String>, String> {
    let mut arguments = vec![
        "/NOLOGO".to_string(),
        "/MACHINE:X64".to_string(),
        format!("/OUT:{}", output.display()),
        // The UCRT headers are expanded with _NO_CRT_STDIO_INLINE so that the
        // system inline wrappers (which rcc deliberately does not compile) are
        // not required. The old stdio entry points live in this import library.
        "/DEFAULTLIB:libcmt".to_string(),
        "/DEFAULTLIB:oldnames".to_string(),
        "/DEFAULTLIB:legacy_stdio_definitions".to_string(),
        "/DEFAULTLIB:kernel32".to_string(),
    ];
    for directory in environment.library_paths() {
        arguments.push(format!("/LIBPATH:{}", directory.display()));
    }

    let mut index = 0;
    while index < extra_arguments.len() {
        let argument = &extra_arguments[index];
        index += 1;
        match argument.as_str() {
            "-shared" => arguments.push("/DLL".to_string()),
            "-static" => {
                // libcmt is already the statically linked CRT; GCC's -static
                // has no additional effect on this target.
            }
            "-Xlinker" => {
                let next = extra_arguments
                    .get(index)
                    .ok_or_else(|| "-Xlinker requires a following argument".to_string())?;
                arguments.push(next.clone());
                index += 1;
            }
            "-l" | "-L" => {
                let next = extra_arguments
                    .get(index)
                    .ok_or_else(|| format!("{argument} requires a following argument"))?;
                if argument == "-l" {
                    arguments.push(library_name(next));
                } else {
                    arguments.push(format!("/LIBPATH:{next}"));
                }
                index += 1;
            }
            value if value.starts_with("-Wl,") => {
                // CMake's GNU-driver executable rule passes ELF-style
                // import-library/version/archive switches even on Windows.
                // The MSVC linker has no use for them; the import library
                // and version resource are not emitted by rcc. Whole-archive
                // requests are harmless to drop because the objects are
                // passed directly or resolved from the archive as needed.
                if value.starts_with("-Wl,--out-implib,")
                    || value.starts_with("-Wl,--major-image-version,")
                    || value.starts_with("-Wl,--minor-image-version,")
                    || value.starts_with("-Wl,--whole-archive")
                    || value.starts_with("-Wl,--no-whole-archive")
                {
                    continue;
                }
                for part in value["-Wl,".len()..].split(',') {
                    if !part.is_empty() {
                        arguments.push(part.to_string());
                    }
                }
            }
            value if value.starts_with("-l") => arguments.push(library_name(&value[2..])),
            value if value.starts_with("-L") => {
                arguments.push(format!("/LIBPATH:{}", &value[2..]));
            }
            value => arguments.push(value.to_string()),
        }
    }
    Ok(arguments)
}

fn library_name(name: &str) -> String {
    let name = name.strip_prefix(':').unwrap_or(name);
    if name.ends_with(".lib") {
        name.to_string()
    } else {
        format!("{name}.lib")
    }
}
