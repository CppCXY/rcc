use std::path::Path;
use std::process::Command;

/// Link native objects through Clang's driver so that the MSVC linker and the
/// Windows SDK import libraries are configured the way the target expects.
pub fn link(
    clang: &Path,
    inputs: &[std::path::PathBuf],
    output: &Path,
    extra_arguments: &[String],
) -> Result<(), String> {
    let mut command = Command::new(clang);
    command.arg("-fuse-ld=link");
    for input in inputs {
        command.arg(input);
    }
    for argument in extra_arguments {
        command.arg(argument);
    }
    command
        .arg("-o")
        .arg(output)
        .arg("-llegacy_stdio_definitions");
    let result = command
        .output()
        .map_err(|error| format!("cannot invoke linker through {}: {error}", clang.display()))?;
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    if !result.status.success() {
        return Err(format!("system linker failed:\n{stdout}{stderr}"));
    }
    if !stdout.is_empty() {
        eprint!("{stdout}");
    }
    if !stderr.is_empty() {
        eprint!("{stderr}");
    }
    Ok(())
}
