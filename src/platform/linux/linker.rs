//! Direct GNU `ld`/LLD invocation for Linux x86-64.
//!
//! rcc supplies startup objects and library search directories itself instead
//! of delegating to a GCC or Clang link driver.  User options keep the GCC
//! driver spelling accepted by the command-line frontend.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::environment::{LinuxEnvironment, resolve_tool};

pub(super) fn link(
    environment: &LinuxEnvironment,
    inputs: &[PathBuf],
    output: &Path,
    extra_arguments: &[String],
) -> Result<(), String> {
    let linker = find_linker()?;
    let expanded = expand_extra_arguments(extra_arguments)?;
    if expanded.iter().any(|argument| argument == "-shared") {
        return Err(
            "shared libraries are not supported on Linux yet: rcc's ELF objects are \
             non-PIC and use absolute .eh_frame relocations; link an executable instead"
                .into(),
        );
    }
    if expanded.iter().any(|argument| argument == "-pie") {
        return Err(
            "PIE executables are not supported on Linux yet: rcc's ELF objects use \
             non-PIC code and absolute .eh_frame relocations"
                .into(),
        );
    }
    let arguments = command_arguments(environment, inputs, output, &expanded)?;
    let result = Command::new(&linker)
        .args(&arguments)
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

fn find_linker() -> Result<PathBuf, String> {
    if let Some(name) = std::env::var_os("RCC_LINKER") {
        let name = name.to_string_lossy();
        return resolve_tool(&name)
            .ok_or_else(|| format!("RCC_LINKER does not name a usable executable: {name:?}"));
    }
    for name in ["ld", "ld.lld", "ld.gold", "ld.bfd"] {
        if let Some(path) = resolve_tool(name) {
            return Ok(path);
        }
    }
    Err(
        "no GNU ld or lld executable was found on PATH; install binutils/lld or set RCC_LINKER"
            .into(),
    )
}

fn command_arguments(
    environment: &LinuxEnvironment,
    inputs: &[PathBuf],
    output: &Path,
    expanded: &[String],
) -> Result<Vec<OsString>, String> {
    // `link` rejects shared objects for now because rcc's ELF objects are
    // non-PIC.  Keep the layout branches here so the startup-file order is
    // already in place when PIC generation is implemented.
    let shared = expanded.iter().any(|argument| argument == "-shared");
    let static_link = expanded.iter().any(|argument| argument == "-static");
    debug_assert!(!shared);

    let mut arguments = Vec::new();
    arguments.push(OsString::from("-o"));
    arguments.push(output.as_os_str().to_os_string());
    if shared {
        arguments.push(OsString::from("-shared"));
    }
    if static_link {
        arguments.push(OsString::from("-static"));
    }
    if !shared {
        arguments.push(OsString::from("--eh-frame-hdr"));
    }
    if !shared && !static_link {
        let loader = environment.dynamic_loader().ok_or_else(|| {
            "the dynamic loader for Linux x64 was not found; install the libc \
             runtime or set RCC_SYSROOT"
                .to_string()
        })?;
        arguments.push(OsString::from("-dynamic-linker"));
        arguments.push(OsString::from(&loader.guest));
    }

    let startup = environment.startup();
    if !shared {
        let crt1 = startup.crt1.as_ref().ok_or_else(|| {
            "crt1.o was not found in the Linux library directories; install the \
             C runtime startup objects or set RCC_SYSROOT"
                .to_string()
        })?;
        arguments.push(crt1.as_os_str().to_os_string());
    }
    if let Some(crti) = &startup.crti {
        arguments.push(crti.as_os_str().to_os_string());
    }
    for input in inputs {
        arguments.push(input.as_os_str().to_os_string());
    }

    for argument in expanded {
        if argument == "-shared" || argument == "-static" {
            continue;
        }
        arguments.push(OsString::from(argument));
    }

    for directory in environment.library_paths() {
        arguments.push(OsString::from("-L"));
        arguments.push(directory.as_os_str().to_os_string());
    }

    let gcc_library_dir = environment
        .gcc_library_dir()
        .filter(|directory| directory.join("libgcc.a").is_file());
    if static_link {
        if let Some(directory) = gcc_library_dir {
            arguments.push(OsString::from("-L"));
            arguments.push(directory.as_os_str().to_os_string());
        }
        if gcc_library_dir.is_some() {
            arguments.push(OsString::from("-lgcc"));
            arguments.push(OsString::from("-lgcc_eh"));
        }
        arguments.push(OsString::from("--start-group"));
        arguments.push(OsString::from("-lc"));
        if gcc_library_dir.is_some() {
            arguments.push(OsString::from("-lgcc"));
            arguments.push(OsString::from("-lgcc_eh"));
        }
        arguments.push(OsString::from("--end-group"));
    } else {
        arguments.push(OsString::from("-lc"));
    }

    if let Some(crtn) = &startup.crtn {
        arguments.push(crtn.as_os_str().to_os_string());
    }
    Ok(arguments)
}

fn expand_extra_arguments(arguments: &[String]) -> Result<Vec<String>, String> {
    let mut expanded = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        index += 1;
        match argument.as_str() {
            "-Xlinker" => {
                let value = arguments
                    .get(index)
                    .ok_or_else(|| "-Xlinker requires a following argument".to_string())?;
                index += 1;
                expanded.push(value.clone());
            }
            "-l" | "-L" => {
                let value = arguments
                    .get(index)
                    .ok_or_else(|| format!("{argument} requires a following argument"))?;
                index += 1;
                expanded.push(format!("{argument}{value}"));
            }
            value if value.starts_with("-Wl,") => {
                for part in value[4..].split(',') {
                    if !part.is_empty() {
                        expanded.push(part.to_string());
                    }
                }
            }
            _ => expanded.push(argument.clone()),
        }
    }
    Ok(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_gcc_and_cmake_linker_spellings() {
        let arguments = vec![
            "-shared".to_string(),
            "-Wl,-soname,libx.so.1".to_string(),
            "-Wl,--as-needed".to_string(),
            "-L".to_string(),
            "/opt/lib".to_string(),
            "-l".to_string(),
            "m".to_string(),
            "-Xlinker".to_string(),
            "--no-undefined".to_string(),
            "-Wl,-rpath,/opt/lib".to_string(),
        ];
        assert_eq!(
            expand_extra_arguments(&arguments).unwrap(),
            vec![
                "-shared",
                "-soname",
                "libx.so.1",
                "--as-needed",
                "-L/opt/lib",
                "-lm",
                "--no-undefined",
                "-rpath",
                "/opt/lib",
            ]
        );
    }
}
