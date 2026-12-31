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
    let shared = expanded.iter().any(|argument| argument == "-shared");
    let pie = expanded.iter().any(|argument| argument == "-pie");
    let static_link = expanded.iter().any(|argument| argument == "-static");
    if shared && pie {
        return Err("cannot combine -shared and -pie on the same link".into());
    }

    let mut arguments = Vec::new();
    arguments.push(OsString::from("-o"));
    arguments.push(output.as_os_str().to_os_string());
    if shared {
        arguments.push(OsString::from("-shared"));
    }
    if pie {
        arguments.push(OsString::from("-pie"));
    }
    if static_link {
        arguments.push(OsString::from("-static"));
    }
    arguments.push(OsString::from("--eh-frame-hdr"));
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
        let startup_object = if pie {
            startup.scrt1.as_ref().ok_or_else(|| {
                "Scrt1.o was not found in the Linux library directories; install the \
                 C runtime startup objects or set RCC_SYSROOT"
                    .to_string()
            })?
        } else {
            startup.crt1.as_ref().ok_or_else(|| {
                "crt1.o was not found in the Linux library directories; install the \
                 C runtime startup objects or set RCC_SYSROOT"
                    .to_string()
            })?
        };
        arguments.push(startup_object.as_os_str().to_os_string());
    }
    if let Some(crti) = &startup.crti {
        arguments.push(crti.as_os_str().to_os_string());
    }
    if (shared || pie)
        && let Some(crtbegin) = &startup.crtbegin_shared
    {
        arguments.push(crtbegin.as_os_str().to_os_string());
    }
    for input in inputs {
        arguments.push(input.as_os_str().to_os_string());
    }

    for argument in expanded {
        if matches!(
            argument.as_str(),
            "-shared" | "-static" | "-pie" | "-no-pie"
        ) {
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

    if (shared || pie)
        && let Some(crtend) = &startup.crtend_shared
    {
        arguments.push(crtend.as_os_str().to_os_string());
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
    use crate::platform::linux::environment::{DynamicLoader, StartupFiles};

    fn test_environment() -> LinuxEnvironment {
        let root = Path::new("/virtual/toolchain");
        LinuxEnvironment::for_test(
            vec![root.join("lib")],
            Some(root.join("gcc")),
            StartupFiles {
                crt1: Some(root.join("crt1.o")),
                scrt1: Some(root.join("Scrt1.o")),
                crti: Some(root.join("crti.o")),
                crtn: Some(root.join("crtn.o")),
                crtbegin_shared: Some(root.join("crtbeginS.o")),
                crtend_shared: Some(root.join("crtendS.o")),
            },
            Some(DynamicLoader {
                guest: "/lib64/ld-linux-x86-64.so.2".into(),
            }),
        )
    }

    fn link_arguments(expanded: &[&str]) -> Result<Vec<String>, String> {
        let environment = test_environment();
        let expanded: Vec<String> = expanded
            .iter()
            .map(|argument| argument.to_string())
            .collect();
        let expanded = expand_extra_arguments(&expanded)?;
        let arguments = command_arguments(
            &environment,
            &[PathBuf::from("unit.o")],
            Path::new("program"),
            &expanded,
        )?;
        Ok(arguments
            .into_iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect())
    }

    fn contains_path(arguments: &[String], expected: &str) -> bool {
        arguments
            .iter()
            .any(|argument| Path::new(argument) == Path::new(expected))
    }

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

    #[test]
    fn links_non_pie_executables_with_crt1() {
        let arguments = link_arguments(&[]).unwrap();
        assert!(arguments.contains(&"--eh-frame-hdr".to_string()));
        assert!(arguments.contains(&"-dynamic-linker".to_string()));
        assert!(contains_path(&arguments, "/virtual/toolchain/crt1.o"));
        assert!(contains_path(&arguments, "/virtual/toolchain/crti.o"));
        assert!(!arguments.contains(&"--start-group".to_string()));
        assert!(arguments.contains(&"-lc".to_string()));
        assert!(!arguments.contains(&"-pie".to_string()));
        assert!(!arguments.contains(&"-shared".to_string()));
    }

    #[test]
    fn links_pie_executables_with_scrt1_and_shared_crt_objects() {
        let arguments = link_arguments(&["-pie"]).unwrap();
        assert!(arguments.contains(&"-pie".to_string()));
        assert!(arguments.contains(&"--eh-frame-hdr".to_string()));
        assert!(arguments.contains(&"-dynamic-linker".to_string()));
        assert!(contains_path(&arguments, "/virtual/toolchain/Scrt1.o"));
        assert!(!contains_path(&arguments, "/virtual/toolchain/crt1.o"));
        assert!(contains_path(&arguments, "/virtual/toolchain/crti.o"));
        assert!(contains_path(&arguments, "/virtual/toolchain/crtbeginS.o"));
        assert!(contains_path(&arguments, "/virtual/toolchain/crtendS.o"));
        assert!(contains_path(&arguments, "/virtual/toolchain/crtn.o"));
        assert_eq!(
            arguments
                .iter()
                .filter(|argument| *argument == "-pie")
                .count(),
            1
        );
    }

    #[test]
    fn links_shared_objects_without_executable_startup_files() {
        let arguments = link_arguments(&["-shared", "-Wl,-soname,libexample.so.1"]).unwrap();
        assert!(arguments.contains(&"-shared".to_string()));
        assert!(arguments.contains(&"-soname".to_string()));
        assert!(arguments.contains(&"libexample.so.1".to_string()));
        assert!(!arguments.contains(&"-pie".to_string()));
        assert!(!arguments.contains(&"-dynamic-linker".to_string()));
        assert!(arguments.contains(&"--eh-frame-hdr".to_string()));
        assert!(!contains_path(&arguments, "/virtual/toolchain/crt1.o"));
        assert!(!contains_path(&arguments, "/virtual/toolchain/Scrt1.o"));
        assert!(contains_path(&arguments, "/virtual/toolchain/crti.o"));
        assert!(contains_path(&arguments, "/virtual/toolchain/crtbeginS.o"));
        assert!(contains_path(&arguments, "/virtual/toolchain/crtendS.o"));
        assert!(contains_path(&arguments, "/virtual/toolchain/crtn.o"));
        assert_eq!(
            arguments
                .iter()
                .filter(|argument| *argument == "-shared")
                .count(),
            1
        );
    }

    #[test]
    fn rejects_conflicting_shared_and_pie_modes() {
        let error = link_arguments(&["-shared", "-pie"]).unwrap_err();
        assert!(error.contains("cannot combine -shared and -pie"));
    }
}
