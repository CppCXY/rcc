use std::path::{Path, PathBuf};
use std::process::Command;

use super::environment::resolve_tool;

pub(super) fn disassemble(object: &Path) -> Result<String, String> {
    let tool = find_disassembler()?;
    let result = Command::new(&tool)
        .arg("-d")
        .arg(object)
        .output()
        .map_err(|error| format!("cannot run {} for -S: {error}", tool.display()))?;
    if !result.status.success() {
        return Err(format!(
            "-S failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}

fn find_disassembler() -> Result<PathBuf, String> {
    if let Some(name) = std::env::var_os("RCC_OBJDUMP") {
        let name = name.to_string_lossy();
        return resolve_tool(&name)
            .ok_or_else(|| format!("RCC_OBJDUMP does not name a usable executable: {name:?}"));
    }
    for name in ["objdump", "llvm-objdump"] {
        if let Some(path) = resolve_tool(name) {
            return Ok(path);
        }
    }
    Err(
        "no objdump or llvm-objdump was found on PATH; install binutils/llvm or set RCC_OBJDUMP"
            .into(),
    )
}
