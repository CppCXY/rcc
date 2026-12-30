use std::path::Path;
use std::process::Command;

use super::environment::MsvcEnvironment;

pub(super) fn disassemble(environment: &MsvcEnvironment, object: &Path) -> Result<String, String> {
    let dumpbin = environment.disassembler()?;
    let result = Command::new(&dumpbin)
        .arg("/NOLOGO")
        .arg("/DISASM")
        .arg(object)
        .output()
        .map_err(|error| format!("cannot run {} for -S: {error}", dumpbin.display()))?;
    if !result.status.success() {
        return Err(format!(
            "-S failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&result.stdout).into_owned())
}
