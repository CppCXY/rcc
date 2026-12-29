#![cfg(all(target_os = "windows", target_arch = "x86_64"))]

use std::path::Path;
use std::process::{Command, Output};

use object::{Object, ObjectSection};

fn clang() -> std::ffi::OsString {
    if let Some(path) = std::env::var_os("RCC_CLANG") {
        return path;
    }
    if Command::new("clang")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        return "clang".into();
    }
    for variable in ["ProgramFiles", "ProgramW6432"] {
        if let Some(root) = std::env::var_os(variable) {
            let path = Path::new(&root).join("LLVM").join("bin").join("clang.exe");
            if path.is_file() {
                return path.into_os_string();
            }
        }
    }
    panic!("Clang not found");
}

fn compile(source: &Path, output: &Path, object_only: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rcc"));
    command.arg(source).arg("-o").arg(output);
    if object_only {
        command.arg("-c");
    }
    command.output().expect("run rcc")
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn compiles_and_runs_real_stdio_hello_world() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("hello.c");
    let output = dir.path().join("hello.exe");
    std::fs::write(
        &input,
        "#include <stdio.h>\nint main(void) { printf(\"Hello, world!\\n\"); return 0; }\n\
         extern int printf(const char *, ...);\n",
    )
    .unwrap();

    success(&compile(&input, &output, false));
    let run = Command::new(output).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"Hello, world!\r\n");
    assert!(run.stderr.is_empty());
}

#[test]
fn lowers_functions_and_windows_variadic_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("args.c");
    let executable = dir.path().join("args.exe");
    let object = dir.path().join("args.obj");
    std::fs::write(
        &input,
        r#"#include <stdio.h>
int add(int a, int b) { return a + b; }
int main(void) {
    int value = add(19, 23);
    printf("value=" "%d; %s; %d %d %d\n", value, "ok", 1, 2, 3);
    printf("escape=\x41\102\"\\\n");
    return 7;
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(7));
    assert_eq!(run.stdout, b"value=42; ok; 1 2 3\r\nescape=AB\"\\\r\n");

    success(&compile(&input, &object, true));
    let bytes = std::fs::read(object).unwrap();
    assert_eq!(bytes.get(..2), Some(&[0x64, 0x86][..]));
    let file = object::File::parse(&*bytes).unwrap();
    let pdata = file
        .section_by_name(".pdata")
        .expect("runtime function table");
    let xdata = file.section_by_name(".xdata").expect("unwind info");
    assert_eq!(pdata.data().unwrap().len(), 24);
    assert_eq!(pdata.relocations().count(), 6);
    assert!(!xdata.data().unwrap().is_empty());
}

#[test]
fn preprocesses_local_includes_and_macros() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("main.c");
    let output = dir.path().join("hello.exe");
    std::fs::write(
        dir.path().join("greeting.h"),
        "#pragma once\n#define ENABLED 7\n#define MESSAGE \"from header\"\n\
         int puts(const char *text);\n",
    )
    .unwrap();
    std::fs::write(
        &input,
        "#if 0\n#include \"inactive.h\"\n#endif\n\
         #ifdef __cplusplus\n#error C language mode required\n#endif\n\
         #include \"greeting.h\"\n#include \"greeting.h\"\n\
         #if ENABLED != 7\n#error incorrect macro state\n#endif\n\
         int main(void) { puts(MESSAGE); return 0; }\n",
    )
    .unwrap();

    success(&compile(&input, &output, false));
    let run = Command::new(output).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"from header\r\n");
}

#[test]
fn reports_frontend_and_codegen_failures() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("bad.c");
    let output = dir.path().join("bad.exe");
    for (source, expected) in [
        (
            "#include \"missing.h\"\nint main(void) { return 0; }\n",
            "cannot resolve include",
        ),
        (
            "int main(void) { if (1) return 0; return 0; }\n",
            "unsupported statement",
        ),
        ("int main(void) { return missing; }\n", "unknown variable"),
        (
            "#error intentional\nint main(void) { return 0; }\n",
            "#error intentional",
        ),
        (
            "#include <stdio.h>\nint printf(int x) { return x; }\n\
             int main(void) { return 0; }\n",
            "conflicting declaration",
        ),
        (
            "#pragma onceevil\nint main(void) { return 0; }\n",
            "user pragmas",
        ),
        ("int main(void) { return 0;\n", "expected"),
    ] {
        std::fs::write(&input, source).unwrap();
        let result = compile(&input, &output, false);
        assert!(
            !result.status.success(),
            "unexpected success for {source:?}"
        );
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains(expected),
            "expected {expected:?}, got {stderr:?}"
        );
        assert!(!output.exists());
    }
}

#[test]
fn does_not_overwrite_the_input_file() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("main.c");
    let source = "int main(void) { return 0; }\n";
    std::fs::write(&input, source).unwrap();
    let result = compile(&input, &input, false);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("same file"));
    assert_eq!(std::fs::read_to_string(input).unwrap(), source);
}

#[test]
fn windows_unwinder_walks_generated_functions() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("program.c");
    let object = dir.path().join("program.obj");
    let helper = dir.path().join("unwind_helper.c");
    let helper_object = dir.path().join("unwind_helper.obj");
    let executable = dir.path().join("unwind.exe");
    std::fs::write(
        &source,
        "int check_unwind(void);\n\
         int traced_entry(void) { return check_unwind(); }\n\
         int main(void) { return traced_entry(); }\n",
    )
    .unwrap();
    std::fs::write(&helper, include_str!("unwind_helper.c")).unwrap();
    success(&compile(&source, &object, true));

    let compiler = clang();
    let helper_result = Command::new(&compiler)
        .arg("-c")
        .arg(&helper)
        .arg("-o")
        .arg(&helper_object)
        .output()
        .unwrap();
    success(&helper_result);
    let link_result = Command::new(compiler)
        .arg("-fuse-ld=link")
        .arg(&object)
        .arg(&helper_object)
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    success(&link_result);
    let run = Command::new(executable).output().unwrap();
    assert_eq!(
        run.status.code(),
        Some(0),
        "RtlVirtualUnwind failed to walk the generated frames"
    );
}
