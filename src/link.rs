use std::path::Path;
use std::process::Command;

pub fn link_object(clang: &Path, object: &Path, executable: &Path) -> Result<(), String> {
    let output = Command::new(clang)
        .arg("-fuse-ld=link")
        .arg(object)
        .arg("-o")
        .arg(executable)
        .arg("-llegacy_stdio_definitions")
        .output()
        .map_err(|error| format!("cannot invoke linker through {}: {error}", clang.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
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
