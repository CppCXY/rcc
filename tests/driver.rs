#![cfg(all(target_os = "windows", target_arch = "x86_64"))]

use std::path::Path;
use std::process::{Command, Output};

use object::{Object, ObjectSection};

fn compile(source: &Path, output: &Path, object_only: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rcc"));
    command.arg(source).arg("-o").arg(output);
    if object_only {
        command.arg("-c");
    }
    command.output().expect("run rcc")
}

fn compile_optimized(source: &Path, output: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg("-O2")
        .arg(source)
        .arg("-o")
        .arg(output)
        .output()
        .expect("run rcc")
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn compile_and_run_source(source: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("program.c");
    let executable = dir.path().join("program.exe");
    std::fs::write(&input, source).unwrap();
    success(&compile(&input, &executable, false));
    Command::new(executable).output().unwrap()
}

fn assert_compile_failure(source: &str, expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("program.c");
    let executable = dir.path().join("program.exe");
    std::fs::write(&input, source).unwrap();
    let result = compile(&input, &executable, false);
    assert!(
        !result.status.success(),
        "unexpected success for {source:?}"
    );
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains(expected),
        "expected {expected:?}, got {stderr:?}"
    );
    assert!(!executable.exists());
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
            "int main(void) { goto nowhere; return 0; }\n",
            "undefined label",
        ),
        ("int main(void) { return missing; }\n", "unknown identifier"),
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
            "int main(void) { const int value = 1; value = 2; return value; }\n",
            "read-only location",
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

    success(&compile(&helper, &helper_object, true));
    let link_result = Command::new(env!("CARGO_BIN_EXE_rcc"))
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

#[test]
fn compiles_real_cjson_parser_and_printer() {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus");
    if !corpus.join("cJSON.c").is_file() || !corpus.join("cJSON.h").is_file() {
        eprintln!("skipping optional cJSON corpus test (corpus/cJSON.c and cJSON.h not present)");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let smoke = dir.path().join("cjson_smoke.c");
    std::fs::write(
        &smoke,
        r#"#include <stdio.h>
#include <string.h>
#include "cJSON.h"
int main(void)
{
    const char *text = "{\"name\":\"rcc\",\"values\":[1,2,3],\"ok\":true,\"none\":null}";
    cJSON *root = cJSON_Parse(text);
    if (root == NULL) return 1;
    cJSON *name = cJSON_GetObjectItemCaseSensitive(root, "name");
    cJSON *values = cJSON_GetObjectItem(root, "values");
    cJSON *first = cJSON_GetArrayItem(values, 0);
    cJSON *ok = cJSON_GetObjectItem(root, "ok");
    if (name == NULL || values == NULL || first == NULL || ok == NULL) return 2;
    printf("name=%s first=%d size=%d ok=%d\n", cJSON_GetStringValue(name), first->valueint,
           cJSON_GetArraySize(values), cJSON_IsTrue(ok));
    char *parsed = cJSON_PrintUnformatted(root);
    if (parsed == NULL) return 3;
    printf("parsed=%s\n", parsed);
    cJSON *built = cJSON_CreateObject();
    cJSON_AddStringToObject(built, "greeting", "hello");
    cJSON_AddNumberToObject(built, "answer", 42.5);
    cJSON_AddItemToObject(built, "parsed", cJSON_Duplicate(root, 1));
    char *printed = cJSON_PrintUnformatted(built);
    if (printed == NULL) return 4;
    printf("built=%s\n", printed);
    int failed = strcmp(printed, "{\"greeting\":\"hello\",\"answer\":42.5,\"parsed\":{\"name\":\"rcc\",\"values\":[1,2,3],\"ok\":true,\"none\":null}}") != 0;
    cJSON_free(printed);
    cJSON_free(parsed);
    cJSON_Delete(built);
    cJSON_Delete(root);
    return failed ? 5 : 0;
}
"#,
    )
    .unwrap();
    let output = dir.path().join("cjson_smoke.exe");
    let result = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg(corpus.join("cJSON.c"))
        .arg(&smoke)
        .arg("-I")
        .arg(&corpus)
        .arg("-DCJSON_HIDE_SYMBOLS")
        .arg("-O2")
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    success(&result);

    let run = Command::new(&output).output().unwrap();
    success(&run);
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(stdout.contains("name=rcc first=1 size=3 ok=1"), "{stdout}");
    assert!(
        stdout.contains("parsed={\"name\":\"rcc\",\"values\":[1,2,3],\"ok\":true,\"none\":null}"),
        "{stdout}"
    );
    assert!(
        stdout.contains(
            "built={\"greeting\":\"hello\",\"answer\":42.5,\"parsed\":{\"name\":\"rcc\",\"values\":[1,2,3],\"ok\":true,\"none\":null}}"
        ),
        "{stdout}"
    );
}

#[test]
fn supports_gcc_style_driver_options() {
    let dir = tempfile::tempdir().unwrap();
    let include = dir.path().join("include");
    std::fs::create_dir_all(&include).unwrap();
    std::fs::write(
        include.join("config.h"),
        "#pragma once\n#define BASE 40\n#ifndef EXTRA\n#define EXTRA 2\n#endif\n",
    )
    .unwrap();
    let source = dir.path().join("main.c");
    std::fs::write(
        &source,
        "#include <stdio.h>\n#include \"config.h\"\n\
         int main(void) { printf(\"sum=%d\\n\", BASE + EXTRA); return 0; }\n",
    )
    .unwrap();

    // Preprocess only, with -I/-D/-U and explicit standard.
    let preprocessed = dir.path().join("main.i");
    let preprocess = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg("-E")
        .arg("-std=c11")
        .arg("-I")
        .arg(&include)
        .arg("-DEXTRA=2")
        .arg("-UEXTRA")
        .arg("-DEXTRA=2")
        .arg(&source)
        .arg("-o")
        .arg(&preprocessed)
        .output()
        .unwrap();
    success(&preprocess);
    let text = std::fs::read_to_string(&preprocessed).unwrap();
    assert!(!text.contains("#include \"config.h\""));
    assert!(text.contains("printf"));

    // A mixture of common compiler-driver flags is accepted.
    let executable = dir.path().join("program.exe");
    let compile_and_link = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg("-std=c17")
        .arg("-O2")
        .arg("-g")
        .arg("-Wall")
        .arg("-Wextra")
        .arg("-Werror")
        .arg("-m64")
        .arg("-fno-strict-aliasing")
        .arg("-fno-builtin")
        .arg("-I")
        .arg(&include)
        .arg("-DEXTRA=2")
        .arg(&source)
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    success(&compile_and_link);
    let run = Command::new(&executable).output().unwrap();
    success(&run);
    assert_eq!(run.stdout, b"sum=42\r\n");

    // Object-only compilation produces a COFF object; linking the object works.
    let object = dir.path().join("main.obj");
    let compile_only = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg("-c")
        .arg("-std=c17")
        .arg("-I")
        .arg(&include)
        .arg("-DEXTRA=2")
        .arg(&source)
        .arg("-o")
        .arg(&object)
        .output()
        .unwrap();
    success(&compile_only);
    let bytes = std::fs::read(&object).unwrap();
    assert_eq!(bytes.get(..2), Some(&[0x64, 0x86][..]));
    let link = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg(&object)
        .arg("-o")
        .arg(dir.path().join("linked.exe"))
        .output()
        .unwrap();
    success(&link);
}

#[test]
fn compiles_multiple_sources_and_rejects_bad_options() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.c");
    let second = dir.path().join("second.c");
    std::fs::write(&first, "int helper(void) { return 19; }\n").unwrap();
    std::fs::write(
        &second,
        "#include <stdio.h>\nint helper(void);\nint main(void) { printf(\"%d\\n\", helper() + 23); return 0; }\n",
    )
    .unwrap();

    let object_dir = tempfile::tempdir().unwrap();
    let compile = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg("-c")
        .arg(&first)
        .arg(&second)
        .current_dir(object_dir.path())
        .output()
        .unwrap();
    success(&compile);
    assert!(object_dir.path().join("first.obj").is_file());
    assert!(object_dir.path().join("second.obj").is_file());

    let link = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg(object_dir.path().join("first.obj"))
        .arg(object_dir.path().join("second.obj"))
        .arg("-o")
        .arg(dir.path().join("combined.exe"))
        .output()
        .unwrap();
    success(&link);
    let run = Command::new(dir.path().join("combined.exe"))
        .output()
        .unwrap();
    success(&run);
    assert_eq!(run.stdout, b"42\r\n");

    let bad = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg("--definitely-not-a-compiler-option")
        .arg(&first)
        .output()
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unsupported option"));
}

#[test]
fn accepts_include_and_macro_edge_cases() {
    let dir = tempfile::tempdir().unwrap();
    let forced = dir.path().join("forced.h");
    std::fs::write(&forced, "#define FORCED_VALUE 7\n").unwrap();
    let source = dir.path().join("main.c");
    std::fs::write(
        &source,
        "#include <stdio.h>\nint main(void) { printf(\"%d\\n\", FORCED_VALUE + EXTRA); return 0; }\n",
    )
    .unwrap();
    let executable = dir.path().join("macro.exe");
    let compile = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg("-include")
        .arg(&forced)
        .arg("-D")
        .arg("EXTRA=35")
        .arg(&source)
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    success(&compile);
    let run = Command::new(&executable).output().unwrap();
    success(&run);
    assert_eq!(run.stdout, b"42\r\n");
}

#[test]
fn handles_deep_left_associative_expressions() {
    let dir = tempfile::tempdir().unwrap();
    let terms = 2000usize;
    let expression = format!("1{}", "+1".repeat(terms - 1));
    let source = dir.path().join("deep.c");
    let executable = dir.path().join("deep.exe");
    std::fs::write(
        &source,
        format!("int main(void) {{ return {expression}; }}\n"),
    )
    .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg(&source)
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    success(&result);
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(terms as i32));
}

#[test]
fn emulates_the_gcc_predefined_environment() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("macros.c");
    let executable = dir.path().join("macros.exe");
    std::fs::write(
        &source,
        r#"#include <stdio.h>
#if !defined(__GNUC__) || __GNUC__ != 15 || __GNUC_MINOR__ != 1
#error unexpected GCC identity
#endif
#if !defined(_WIN32) || !defined(_WIN64) || !defined(__x86_64__)
#error unexpected target environment
#endif
#if __STDC_VERSION__ != 201710L || __SIZEOF_POINTER__ != 8
#error unexpected C or data model
#endif
#if defined(_MSC_VER)
#error rcc must not identify itself as MSVC
#endif
#if !defined(__has_builtin) || !defined(__has_include)
#error GCC query operators should be visible to defined()
#endif
#if __has_builtin(__builtin_expect) != 1
#error builtin_expect should be advertised
#endif
#if __has_builtin(__builtin_unreachable) != 0
#error unimplemented builtins must not be advertised
#endif
#if __has_attribute(unused) != 1 || __has_attribute(aligned) != 0
#error attribute queries do not match the implemented subset
#endif
#if !__has_include(<stdio.h>) || __has_include(<definitely_missing_rcc_header.h>)
#error __has_include did not consult the discovered system headers
#endif
#define STORED_BUILTIN_QUERY __has_builtin(__builtin_expect)
#define STORED_INCLUDE_QUERY __has_include(<stdio.h>)
#if !STORED_BUILTIN_QUERY || !STORED_INCLUDE_QUERY
#error query results stored in macros lost the operator semantics
#endif
int main(void)
{
    printf("gcc=%d minor=%d pointer_width=%d host_bits=%d\n",
           __GNUC__, __GNUC_MINOR__, __SIZEOF_POINTER__, (int)sizeof(void *));
    return 0;
}
"#,
    )
    .unwrap();
    let result = compile(&source, &executable, false);
    success(&result);
    let run = Command::new(executable).output().unwrap();
    success(&run);
    assert_eq!(
        run.stdout,
        b"gcc=15 minor=1 pointer_width=8 host_bits=8\r\n"
    );
}

#[test]
fn works_without_any_compiler_on_path() {
    let dir = tempfile::tempdir().unwrap();
    let empty_path = dir.path().join("empty-path");
    std::fs::create_dir_all(&empty_path).unwrap();
    let source = dir.path().join("isolated.c");
    let executable = dir.path().join("isolated.exe");
    std::fs::write(
        &source,
        "#include <stdio.h>\nint main(void) { printf(\"no external compiler\\n\"); return 0; }\n",
    )
    .unwrap();

    let result = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg(&source)
        .arg("-o")
        .arg(&executable)
        .env("PATH", &empty_path)
        .env_remove("CC")
        .env_remove("CXX")
        .env_remove("RCC_LINKER")
        .env_remove("RCC_DUMPBIN")
        .output()
        .unwrap();
    success(&result);
    let run = Command::new(&executable).output().unwrap();
    success(&run);
    assert_eq!(run.stdout, b"no external compiler\r\n");
}

#[test]
fn emits_disassembly_without_llvm_or_clang_on_path() {
    let dir = tempfile::tempdir().unwrap();
    let empty_path = dir.path().join("empty-path");
    std::fs::create_dir_all(&empty_path).unwrap();
    let source = dir.path().join("listing.c");
    let listing = dir.path().join("listing.s");
    std::fs::write(&source, "int add(int a, int b) { return a + b; }\n").unwrap();

    let result = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg("-S")
        .arg(&source)
        .arg("-o")
        .arg(&listing)
        .env("PATH", &empty_path)
        .env_remove("RCC_LINKER")
        .env_remove("RCC_DUMPBIN")
        .output()
        .unwrap();
    success(&result);
    let text = std::fs::read_to_string(listing).unwrap();
    assert!(text.contains("disassembly listing"), "{text}");
    assert!(text.contains("COFF OBJECT"), "{text}");
    assert!(text.contains("add"), "{text}");
}

#[test]
fn handles_guarded_recursive_includes_macro_operators_and_offsetof() {
    let dir = tempfile::tempdir().unwrap();
    let include = dir.path().join("include");
    std::fs::create_dir_all(&include).unwrap();
    std::fs::write(
        include.join("a.h"),
        "#ifndef RCC_TEST_A_H\n#define RCC_TEST_A_H\n#include \"b.h\"\n\
         struct Pair { int a; double b; };\n#endif\n",
    )
    .unwrap();
    std::fs::write(
        include.join("b.h"),
        "#ifndef RCC_TEST_B_H\n#define RCC_TEST_B_H\n#include \"a.h\"\n#endif\n",
    )
    .unwrap();
    let source = dir.path().join("main.c");
    std::fs::write(
        &source,
        "#include <stdio.h>\n#include <stddef.h>\n#include \"a.h\"\n#include \"b.h\"\n\
         #define GE(a, b) ((a) >= (b))\n\
         int main(void) { printf(\"offset=%d ge=%d\\n\", (int)offsetof(struct Pair, b), GE(3, 2)); return 0; }\n",
    )
    .unwrap();
    let executable = dir.path().join("main.exe");
    let result = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg("-I")
        .arg(&include)
        .arg(&source)
        .arg("-o")
        .arg(&executable)
        .output()
        .unwrap();
    success(&result);
    let run = Command::new(&executable).output().unwrap();
    success(&run);
    assert_eq!(run.stdout, b"offset=8 ge=1\r\n");
}

#[test]
fn defines_variadic_functions_and_passes_va_list_to_the_crt() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("variadic.c");
    let executable = dir.path().join("variadic.exe");
    std::fs::write(
        &input,
        r#"#include <stdarg.h>
#include <setjmp.h>
#include <stddef.h>
#include <stdio.h>
#include <time.h>

static long total(int count, ...) {
    va_list ap;
    long sum = 0;
    va_start(ap, count);
    for (int i = 0; i < count; i++)
        sum += va_arg(ap, int);
    va_end(ap);
    return sum;
}

static long through_pointer(long (*fn)(int, ...), int count, ...) {
    va_list ap;
    va_start(ap, count);
    int first = va_arg(ap, int);
    int second = va_arg(ap, int);
    va_end(ap);
    return fn(count, first, second);
}

static int render(char *buffer, size_t size, const char *format, ...) {
    va_list ap;
    va_start(ap, format);
    int written = vsnprintf(buffer, size, format, ap);
    va_end(ap);
    return written;
}

static jmp_buf jump_buffer;

int main(void) {
    char text[64];
    time_t now = time(NULL);
    long first = total(10, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    long second = through_pointer(total, 2, 9, 10);
    int written = render(text, sizeof text, "%s=%d", "value", 42);
    int jumped = 0;
    if (setjmp(jump_buffer) == 0)
        longjmp(jump_buffer, 7);
    else
        jumped = 7;
    printf("%ld %ld %s %d %d %d\n", first, second, text, written, jumped, now > 0);
    return !(first == 55 && second == 19 && text[0] == 'v' && written == 8
             && jumped == 7 && now > 0);
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"55 19 value=42 8 7 1\r\n");
}

#[test]
fn reconstructs_split_operators_and_scales_pointer_differences() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("operators.c");
    let executable = dir.path().join("operators.exe");
    std::fs::write(
        &input,
        r#"#include <stddef.h>
#include <stdio.h>

struct Node {
    long long value;
    unsigned char tag;
    unsigned char kind;
    int next;
    long long key;
};

int main(void) {
    struct Node nodes[8];
    ptrdiff_t delta = &nodes[5] - &nodes[2];
    nodes[0].next = 3;
    struct Node *cursor = &nodes[0];
    cursor += cursor->next;
    unsigned x = 512;
    unsigned ge = x >= 512;
    unsigned gt = x > 512;
    x >>= 8;
    x |= 1;
    x &= 0xfe;
    unsigned shifted = 0x12345678u >> 8;
    int walked = (int)(cursor - &nodes[0]);
    printf("%d %d %u %u %u %x\n", (int)delta, walked, ge, gt, x, shifted);
    return !(delta == 3 && walked == 3 && ge == 1 && gt == 0 && x == 2
             && shifted == 0x123456);
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"3 3 1 0 2 123456\r\n");
}

#[test]
fn writes_compiler_style_dependency_files() {
    let dir = tempfile::tempdir().unwrap();
    let include = dir.path().join("value.h");
    let input = dir.path().join("main.c");
    let object = dir.path().join("main.obj");
    let dependencies = dir.path().join("main.d");
    std::fs::write(&include, "#define VALUE 42\n").unwrap();
    std::fs::write(
        &input,
        "#if 0\n#include \"inactive.h\"\n#endif\n\
         #include \"value.h\"\nint value(void) { return VALUE; }\n",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_rcc"))
        .arg("-c")
        .arg("-MD")
        .arg("-MT")
        .arg("custom target.obj")
        .arg("-MF")
        .arg(&dependencies)
        .arg("-o")
        .arg(&object)
        .arg(&input)
        .output()
        .unwrap();
    success(&output);
    assert!(object.is_file());
    let text = std::fs::read_to_string(&dependencies).unwrap();
    assert!(text.starts_with("custom\\ target.obj:"), "{text}");
    assert!(text.contains("main.c"), "{text}");
    assert!(text.contains("value.h"), "{text}");
    assert!(!text.contains("inactive.h"), "{text}");
}

#[test]
fn passes_and_returns_structs_by_value() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("aggregates.c");
    let executable = dir.path().join("aggregates.exe");
    std::fs::write(
        &input,
        r#"#include <stdio.h>
#include <stdlib.h>

typedef struct { unsigned char a; } S1;
typedef struct { unsigned short a; } S2;
typedef struct { unsigned int a; } S4;
typedef struct { unsigned long long a; } S8;
typedef struct { unsigned char a, b, c; } S3;
typedef struct { unsigned long long a, b; } S16;
typedef struct { unsigned long long a, b, c; } S24;
typedef union {
    unsigned long long bits;
    struct { unsigned int lo, hi; } parts;
} U8;

static S1 f1(S1 x) { x.a += 1; return x; }
static S2 f2(S2 x) { x.a += 2; return x; }
static S4 f4(S4 x) { x.a += 3; return x; }
static S8 f8(S8 x) { x.a += 4; return x; }
static S3 f3(S3 x) { x.a += 1; x.b += 2; x.c += 3; return x; }
static S16 f16(S16 x) { x.a += 10; x.b += 20; return x; }
static S24 f24(S24 x) { x.a += 100; x.b += 200; x.c += 300; return x; }
static U8 fu8(U8 x) { x.parts.lo += 5; return x; }
static unsigned long long sum16(S16 x, S16 y, unsigned long long z) {
    return x.a + x.b + y.a + y.b + z;
}
static S24 call24(S24 (*fn)(S24), S24 value) { return fn(value); }

int main(void) {
    S1 i1 = {10};
    S2 i2 = {20};
    S4 i4 = {30};
    S8 i8 = {40};
    S3 i3 = {1, 2, 3};
    S16 i16 = {1, 2};
    S24 i24 = {3, 4, 5};
    U8 iu = {.bits = 0x0000000100000002ULL};
    S16 left = {7, 8};
    S16 right = {9, 10};
    int choose = 0;

    S1 o1 = f1(i1);
    S2 o2 = f2(i2);
    S4 o4 = f4(i4);
    S8 o8 = f8(i8);
    S3 o3 = f3(i3);
    S16 o16 = f16(i16);
    S24 o24 = call24(f24, i24);
    U8 ou = fu8(iu);
    S16 picked = choose ? left : right;
    S8 (*fp)(S8) = f8;
    S8 fpout = fp(i8);
    unsigned long long summed = sum16(left, right, 11);
    div_t dv = div(17, 5);

    printf("%u %u %u %llu %u %u %u %llu %llu %u %llu %llu %llu %llu %llu %llu %llu %llu %u\n",
        o1.a, o2.a, o4.a, o8.a, o3.a, o3.b, o3.c, o16.a, o16.b,
        ou.bits == 0x0000000100000007ULL, o24.a, o24.b, o24.c,
        picked.a, picked.b, summed, (unsigned long long)dv.quot,
        (unsigned long long)dv.rem, fpout.a);
    return !(o1.a == 11 && o2.a == 22 && o4.a == 33 && o8.a == 44
             && o3.a == 2 && o3.b == 4 && o3.c == 6
             && o16.a == 11 && o16.b == 22
             && ou.bits == 0x0000000100000007ULL
             && o24.a == 103 && o24.b == 204 && o24.c == 305
             && picked.a == 9 && picked.b == 10 && picked.a + picked.b == 19
             && summed == 45 && dv.quot == 3 && dv.rem == 2 && fpout.a == 44);
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(
        run.stdout,
        b"11 22 33 44 2 4 6 11 22 1 103 204 305 9 10 45 3 2 44\r\n"
    );
}

#[test]
fn uses_mixed_standard_variadic_arguments_and_returns() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("standard-variadic.c");
    let executable = dir.path().join("standard-variadic.exe");
    std::fs::write(
        &input,
        r#"#include <stdarg.h>
#include <stdio.h>

typedef struct { unsigned long long a, b, c; } Big;

static double mixed(double base, int count, ...) {
    va_list ap;
    double sum = base;
    va_start(ap, count);
    for (int i = 0; i < count; i++)
        sum += va_arg(ap, double);
    va_end(ap);
    return sum;
}

static long many_named(int a, int b, int c, int d, int e, ...) {
    va_list ap;
    long sum = a + b + c + d + e;
    va_start(ap, e);
    for (int i = 0; i < 5; i++)
        sum += va_arg(ap, int);
    va_end(ap);
    return sum;
}

static Big big_result(int n, ...) {
    Big result = {0, 0, 0};
    va_list ap;
    va_start(ap, n);
    for (int i = 0; i < n; i++)
        result.a += va_arg(ap, int);
    result.b = result.a * 2;
    result.c = result.a * 3;
    va_end(ap);
    return result;
}

static int via_pointer(int (*fn)(int, ...), int count, ...) {
    va_list ap;
    va_start(ap, count);
    int x = va_arg(ap, int);
    int y = va_arg(ap, int);
    int z = va_arg(ap, int);
    va_end(ap);
    return fn(count, x, y, z);
}

static int sum(int count, ...) {
    va_list ap;
    int total = 0;
    va_start(ap, count);
    for (int i = 0; i < count; i++)
        total += va_arg(ap, int);
    va_end(ap);
    return total;
}

int main(void) {
    double d = mixed(1.5, 4, 2.25, 3.5, 4.75, 5.0);
    long m = many_named(1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    Big b = big_result(3, 10, 20, 30);
    int p = via_pointer(sum, 3, 7, 8, 9);
    char buffer[64];
    int w = snprintf(buffer, sizeof buffer, "%.2f:%d", 1.5, 7);
    printf("%.2f %ld %llu %llu %llu %d %s %d\n", d, m, b.a, b.b, b.c, p, buffer, w);
    return !(d == 17.0 && m == 55 && b.a == 60 && b.b == 120 && b.c == 180
             && p == 24 && w == 6 && buffer[0] == '1' && buffer[1] == '.'
             && buffer[2] == '5' && buffer[3] == '0' && buffer[4] == ':'
             && buffer[5] == '7');
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"17.00 55 60 120 180 24 1.50:7 6\r\n");
}

#[test]
fn supports_gnu_label_addresses_and_computed_goto() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("computed-goto.c");
    let executable = dir.path().join("computed-goto.exe");
    std::fs::write(
        &input,
        r#"#include <stdio.h>

static void *identity(void *pointer) { return pointer; }
static void *foreign_label(void);

static int run(int *sequence, int count) {
    static const void *const table[] = { &&first, &&second, &&third };
    int index = 0;
    int sum = 0;
    void *saved = 0;
    goto *identity(table[sequence[0]]);
first:
    saved = &&first;
    sum += 1;
    if (++index >= count) goto finished;
    goto *table[sequence[index]];
second:
    sum += 2;
    if (++index >= count) goto finished;
    goto *table[sequence[index]];
third:
    sum += 3;
    if (++index >= count) goto finished;
    goto *table[sequence[index]];
finished:
    return sum + (saved == &&first ? 100 : 0)
        + (saved != foreign_label() ? 0 : 1000);
}

static void *foreign_label(void) {
    return &&foreign;
foreign:
    return 0;
}

static int local_table(void) {
    void *table[2] = { &&left, &&right };
    goto *table[1];
left:
    return 1;
right:
    return 2;
}

int main(void) {
    int sequence[5] = {2, 0, 1, 1, 2};
    int result = run(sequence, 5);
    int local = local_table();
    printf("%d %d\n", result, local);
    return !(result == 111 && local == 2);
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"111 2\r\n");
}

#[test]
fn lowers_constant_label_tables_and_preserves_shared_table_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("label-table.c");
    let executable = dir.path().join("label-table.exe");
    std::fs::write(
        &input,
        r#"#include <stdio.h>

static int dispatch(int index) {
    static const void *const table[] = { &&first, &&second, &&third, &&fourth };
    goto *table[index];
first: return 10;
second: return 20;
third: return 30;
fourth: return 40;
}

static int dispatch_wide(long long index) {
    static const void *const table[] = { &&left, &&right };
    goto *table[index];
left: return 1;
right: return 2;
}

static int dispatch_through_value(int index) {
    static const void *const table[] = { &&left, &&right };
    void *target = table[index];
    goto *target;
left: return 3;
right: return 4;
}

static int dispatch_mutable_table(int index) {
    static void *table[] = { &&left, &&right };
    table[0] = &&right;
    goto *table[index];
left: return 5;
right: return 6;
}

int main(void) {
    int ok = 1;
    for (int index = 0; index < 4; index++) {
        if (dispatch(index) != 10 + index * 10)
            ok = 0;
    }
    if (dispatch_wide(0) != 1 || dispatch_wide(1) != 2)
        ok = 0;
    if (dispatch_through_value(0) != 3 || dispatch_through_value(1) != 4)
        ok = 0;
    if (dispatch_mutable_table(0) != 6 || dispatch_mutable_table(1) != 6)
        ok = 0;
    printf("table ok=%d\n", ok);
    return !ok;
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"table ok=1\r\n");
}

#[test]
fn models_qualified_types_and_preserves_volatile_locals_across_longjmp() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("qualifiers.c");
    let executable = dir.path().join("qualifiers.exe");
    std::fs::write(
        &input,
        r#"#include <setjmp.h>
#include <stdio.h>

static jmp_buf environment;

static int const_parameter(const int value);
static int const_parameter(const int value) {
    return value + 1;
}

static int read_volatile_pointer(const volatile int *pointer) {
    return *pointer;
}

struct Pair {
    int a;
    const int b;
};

int main(void) {
    volatile int value = 0;
    int jumped = setjmp(environment);
    if (jumped == 0) {
        value = 42;
        longjmp(environment, 1);
    }
    int ordinary = 5;
    struct Pair pair = { 3, 4 };
    int total = read_volatile_pointer(&ordinary) + const_parameter(4) + pair.a + pair.b;
    printf("value=%d total=%d\n", value, total);
    return value == 42 && total == 17 ? 0 : 1;
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"value=42 total=17\r\n");
}

#[test]
fn lowers_dense_switch_tables_and_fallthrough_correctly() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("switch.c");
    let executable = dir.path().join("switch.exe");
    std::fs::write(
        &input,
        r#"#include <stdio.h>

static void check(int condition, int *ok) {
    if (!condition)
        *ok = 0;
}

static int dense(int value) {
    switch (value) {
    case 0: return 10;
    case 1: return 11;
    case 2: return 12;
    case 3: return 13;
    case 4: return 14;
    case 5: return 15;
    default: return -1;
    }
}

static int gaps(int value) {
    switch (value) {
    case -2: return 20;
    case -1: return 21;
    case 0: return 22;
    case 2: return 24;
    case 3: return 25;
    default: return -2;
    }
}

static int sparse(int value) {
    switch (value) {
    case 1: return 1;
    case 1000: return 2;
    case 1000000: return 3;
    default: return 4;
    }
}

static int wide(long long value) {
    switch (value) {
    case 0: return 30;
    case 1: return 31;
    case 2: return 32;
    case 3: return 33;
    case 4: return 34;
    default: return -3;
    }
}

static int fallthrough(int value) {
    int result = 0;
    switch (value) {
    case 0: result += 1;
    case 1: result += 2;
    case 2: result += 4; break;
    case 3: result += 8; break;
    case 8: result += 16; break;
    case 9: result += 32; break;
    default: result = 100;
    }
    return result;
}

int main(void) {
    int ok = 1;
    check(dense(0) == 10, &ok);
    check(dense(5) == 15, &ok);
    check(dense(6) == -1, &ok);
    check(dense(-1) == -1, &ok);
    check(gaps(-2) == 20, &ok);
    check(gaps(-1) == 21, &ok);
    check(gaps(1) == -2, &ok);
    check(gaps(3) == 25, &ok);
    check(gaps(4) == -2, &ok);
    check(sparse(1) == 1, &ok);
    check(sparse(1000) == 2, &ok);
    check(sparse(1000000) == 3, &ok);
    check(sparse(2) == 4, &ok);
    check(wide(0) == 30, &ok);
    check(wide(4) == 34, &ok);
    check(wide(0x100000002LL) == -3, &ok);
    check(wide(-0x100000000LL) == -3, &ok);
    check(fallthrough(0) == 7, &ok);
    check(fallthrough(1) == 6, &ok);
    check(fallthrough(2) == 4, &ok);
    check(fallthrough(3) == 8, &ok);
    check(fallthrough(8) == 16, &ok);
    check(fallthrough(9) == 32, &ok);
    check(fallthrough(4) == 100, &ok);
    check(fallthrough(-1) == 100, &ok);
    printf("switch ok=%d\n", ok);
    return !ok;
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"switch ok=1\r\n");
}

#[test]
fn longjmp_unwinds_real_stack_frames() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("setjmp-frames.c");
    let executable = dir.path().join("setjmp-frames.exe");
    std::fs::write(
        &input,
        r#"#include <setjmp.h>
#include <stdio.h>

static jmp_buf environment;

static void descend(int depth) {
    volatile char local[96];
    local[0] = (char)depth;
    if (depth == 0)
        longjmp(environment, 17);
    descend(depth - 1);
    local[1] = local[0];
}

int main(void) {
    _JUMP_BUFFER *buffer = (_JUMP_BUFFER *)environment;
    int value = setjmp(environment);
    if (value == 0) {
        if (buffer->Frame == 0) {
            printf("null frame\n");
            return 2;
        }
        descend(4);
        printf("unexpected\n");
        return 1;
    }
    printf("jumped=%d frame=%d\n", value, buffer->Frame != 0);
    return !(value == 17 && buffer->Frame != 0);
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"jumped=17 frame=1\r\n");
}

#[test]
fn lowers_gcc_variadic_builtins_and_aggregate_varargs() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("gcc-varargs.c");
    let executable = dir.path().join("gcc-varargs.exe");
    std::fs::write(
        &input,
        r#"#include <stddef.h>
#include <stdio.h>

typedef __builtin_va_list va_list;
typedef struct { unsigned long long a; } S8;
typedef struct { unsigned long long a, b, c; } Big;

static long sum_ints(int n, ...) {
    va_list ap;
    long sum = 0;
    __builtin_va_start(ap, n);
    for (int i = 0; i < n; i++)
        sum += __builtin_va_arg(ap, int);
    __builtin_va_end(ap);
    return sum;
}

static long copy_test(int n, ...) {
    va_list ap, copy;
    __builtin_va_start(ap, n);
    __builtin_va_copy(copy, ap);
    long a = __builtin_va_arg(ap, int);
    long b = __builtin_va_arg(copy, int);
    __builtin_va_end(ap);
    __builtin_va_end(copy);
    return a * 100 + b;
}

static double sum_doubles(int n, ...) {
    va_list ap;
    double sum = 0;
    __builtin_va_start(ap, n);
    for (int i = 0; i < n; i++)
        sum += __builtin_va_arg(ap, double);
    __builtin_va_end(ap);
    return sum;
}

static double sum_long_doubles(int n, ...) {
    va_list ap;
    double sum = 0;
    __builtin_va_start(ap, n);
    for (int i = 0; i < n; i++)
        sum += (double)__builtin_va_arg(ap, long double);
    __builtin_va_end(ap);
    return sum;
}

static unsigned long long sum_big(int n, ...) {
    va_list ap;
    Big value;
    __builtin_va_start(ap, n);
    value = __builtin_va_arg(ap, Big);
    unsigned long long result = value.a + value.b + value.c;
    __builtin_va_end(ap);
    return result;
}

static unsigned long long small(int n, ...) {
    va_list ap;
    S8 value;
    __builtin_va_start(ap, n);
    value = __builtin_va_arg(ap, S8);
    __builtin_va_end(ap);
    return value.a;
}

static unsigned long long pointer_and_size(int n, ...) {
    va_list ap;
    const char *text;
    size_t size;
    __builtin_va_start(ap, n);
    text = __builtin_va_arg(ap, const char *);
    size = __builtin_va_arg(ap, size_t);
    __builtin_va_end(ap);
    return (unsigned long long)text[0] + (unsigned long long)size;
}

int main(void) {
    Big big = {10, 20, 30};
    S8 s = {42};
    long a = sum_ints(4, 1, 2, 3, 4);
    long b = copy_test(2, 7, 8);
    double c = sum_doubles(3, 1.5, 2.25, 3.0);
    double g = sum_long_doubles(2, 1.5L, 2.25L);
    unsigned long long d = sum_big(1, big);
    unsigned long long e = small(1, s);
    unsigned long long f = pointer_and_size(2, "A", (size_t)55);
    printf("%ld %ld %.2f %llu %llu %llu %.2f\n", a, b, c, d, e, f, g);
    return !(a == 10 && b == 707 && c == 6.75 && d == 60 && e == 42 && f == 120
             && g == 3.75);
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"10 707 6.75 60 42 120 3.75\r\n");
}

#[test]
fn lowers_long_double_and_target_sized_integer_types() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("data-model.c");
    let executable = dir.path().join("data-model.exe");
    std::fs::write(
        &input,
        r#"#include <stddef.h>
#include <stdio.h>

static long double twice(long double value) {
    return value + value;
}

int main(void) {
    long double value = 1.5L;
    double result = (double)twice(value);
    printf("%d %d %d %d %.2f\n",
        (int)sizeof(long), (int)sizeof(long double),
        (int)sizeof(size_t), (int)sizeof(ptrdiff_t), result);
    return !(sizeof(long) == 4 && sizeof(long double) == 8
             && sizeof(size_t) == 8 && sizeof(ptrdiff_t) == 8
             && result == 3.0);
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert_eq!(run.stdout, b"4 8 8 8 3.00\r\n");
}

#[test]
fn calls_functions_whose_names_match_struct_tags() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("tag-function.c");
    let executable = dir.path().join("tag-function.exe");
    std::fs::write(
        &input,
        r#"struct sample { int value; };

static int sample(int value) {
    return value + 1;
}

int main(void) {
    struct sample item = { 41 };
    return !(sample(item.value) == 42 && item.value == 41);
}
"#,
    )
    .unwrap();

    success(&compile(&input, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn optimizes_inline_calls_and_preserves_c_semantics() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("inline.c");
    let executable = dir.path().join("inline.exe");
    std::fs::write(
        &input,
        r#"static int side_effects;

static int record(int value) {
    side_effects += value;
    return value * 2;
}

static int choose(int value) {
    for (int i = 0; i < 4; i++) {
        if (value == i)
            return i * 10;
    }
    if (value < 0)
        return -1;
    return 7;
}

static int sum3(int a, int b, int c) {
    return a + b + c;
}

static int mix(int *pointer, int value) {
    int old = *pointer;
    *pointer = value;
    return old;
}

static int next_counter(void) {
    static int counter = 5;
    counter += 3;
    return counter;
}

static int recursive_fib(int n) {
    if (n < 2)
        return n;
    return recursive_fib(n - 1) + recursive_fib(n - 2);
}

static double add_double(double a, double b) {
    return a + b;
}

static long long add_long(long long a, long long b, int c) {
    return a + b + c;
}

static int *advance(int *pointer) {
    return pointer + 1;
}

static int short_circuit(int value) {
    if (value > 0 && record(value) > 0)
        return 1;
    if (value == 0 || record(10) > 0)
        return 2;
    return 3;
}

struct Pair {
    int first;
    int second;
};

static int pair_sum(int value) {
    struct Pair pair;
    pair.first = value;
    pair.second = value + 1;
    return pair.first + pair.second;
}

static int scan(int limit) {
    int total = 0;
    for (int i = 0; i < limit; i++) {
        if (i == 2)
            continue;
        if (i == 5)
            break;
        total += i;
    }
    if (limit < 0)
        return -1;
    return total;
}

int main(void) {
    int result = 0;
    if (choose(2) != 20) result |= 1;
    if (choose(9) != 7) result |= 2;
    if (choose(-3) != -1) result |= 4;
    if (sum3(1, 2, 3) != 6) result |= 8;
    side_effects = 0;
    int total = record(1) + record(2) + record(3);
    if (total != 12 || side_effects != 6) result |= 16;
    if (0 && record(4)) result |= 16384;
    if (1 || record(5)) {
    } else {
        result |= 32768;
    }
    int conditional = 1 ? 7 : record(6);
    if (conditional != 7 || side_effects != 6) result |= 65536;
    int value = 10;
    if (mix(&value, 20) != 10 || value != 20) result |= 32;
    if (next_counter() != 8 || next_counter() != 11) result |= 64;
    if (short_circuit(3) != 1) result |= 128;
    if (short_circuit(0) != 2) result |= 256;
    if (short_circuit(-1) != 2) result |= 512;
    if (recursive_fib(10) != 55) result |= 1024;
    if (add_double(1.5, 2.25) != 3.75) result |= 2048;
    if (add_long(10000000000LL, 2LL, 3) != 10000000005LL) result |= 4096;
    int values[3] = { 4, 5, 6 };
    if (*advance(values) != 5) result |= 8192;
    if (pair_sum(20) != 41) result |= 131072;
    if (scan(6) != 8) result |= 262144;
    if (scan(-1) != -1) result |= 524288;
    return result;
}
"#,
    )
    .unwrap();

    success(&compile_optimized(&input, &executable));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn optimizes_goto_and_label_table_dispatch_soundly() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("dispatch.c");
    let executable = dir.path().join("dispatch.exe");
    std::fs::write(
        &input,
        r#"static int bump(int value) {
    return value + 1;
}

static int classify(int value) {
    for (int i = 0; i < 4; i++) {
        if (value == i)
            return i * 10;
    }
    if (value < 0)
        return -1;
    return 7;
}

static int dispatch_loop(int n) {
    static const void *const table[2] = { &&step, &&done };
    int state = 0;
    int sum = 0;
    goto *table[state];
step: {
        int local = bump(n);
        int classified = classify(local);
        sum += classified;
        int nested = n + local;
        sum += nested - local - n;
        if (n > 0)
            n--;
        if (n > 0) {
            state = 0;
            goto *table[state];
        }
        state = 1;
        goto *table[state];
    }
done:
    return sum;
}

static int local_index_dispatch(int value) {
    static const void *const table[2] = { &&zero, &&one };
    int result = 0;
    {
        int index = value & 1;
        goto *table[index];
    }
zero:
    result = 10;
    goto finished;
one:
    result = 20;
    goto finished;
finished:
    return result;
}

static int conflicting_index_dispatch(int select, int value) {
    static const void *const table[2] = { &&zero, &&one };
    int result = 0;
    int index = value & 1;
    if (select == 0)
        goto *table[0];
    goto *table[index];
zero:
    result = 100;
    goto finished;
one:
    result = 200;
    goto finished;
finished:
    return result;
}

int main(void) {
    int result = 0;
    if (dispatch_loop(3) != 57) result |= 1;
    if (dispatch_loop(0) != 10) result |= 2;
    if (dispatch_loop(-1) != 0) result |= 4;
    if (local_index_dispatch(0) != 10) result |= 8;
    if (local_index_dispatch(1) != 20) result |= 16;
    if (conflicting_index_dispatch(0, 1) != 100) result |= 32;
    if (conflicting_index_dispatch(1, 0) != 100) result |= 64;
    if (conflicting_index_dispatch(1, 1) != 200) result |= 128;
    return result;
}
"#,
    )
    .unwrap();

    success(&compile_optimized(&input, &executable));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn optimizes_nonnegative_bounds_and_extending_loads() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("ranges.c");
    let executable = dir.path().join("ranges.exe");
    std::fs::write(
        &input,
        r#"struct Value {
    long long payload;
    unsigned char tag;
};

struct Pair {
    long long first;
    long long second;
};

static int values[8] = { 0, 10, 20, 30, 40, 50, 60, 70 };

static int masked_index(unsigned int value) {
    int index = (int)((value >> 7) & 0xffu);
    if (index < 8)
        return values[index];
    return -index;
}

static int conditional_local_index(int *base, int condition) {
    int index = 0;
    if (condition)
        index = 1;
    return base[index];
}

static int conditional_param_index(int *base, int value, int condition) {
    if (condition)
        value = 1;
    return base[value];
}

static int tag_weight(const struct Value *value) {
    unsigned char tag = value->tag;
    int result = 0;
    if (tag == 3)
        result += 1;
    if (tag == 19)
        result += 2;
    return result;
}

static int narrow_casts(void) {
    signed char negative = -1;
    unsigned char positive = 255;
    int a = negative;
    int b = positive;
    if (a != -1)
        return 1;
    if (b != 255)
        return 2;
    long long c = a;
    long long d = b;
    if (c != -1)
        return 3;
    if (d != 255)
        return 4;
    return 0;
}

static long long distance(struct Pair *high, struct Pair *low) {
    return high - low;
}

int main(void) {
    int result = 0;
    if (masked_index(1u << 31) != 0) result |= 1;
    if (masked_index(7u << 7) != 70) result |= 2;
    if (masked_index(8u << 7) != -8) result |= 4;
    if (conditional_local_index(&values[0], 0) != 0) result |= 8;
    if (conditional_local_index(&values[0], 1) != 10) result |= 16;
    if (conditional_param_index(&values[2], -2, 0) != 0) result |= 32;
    if (conditional_param_index(&values[2], -2, 1) != 30) result |= 64;
    struct Value a;
    struct Value b;
    struct Value c;
    a.payload = 1;
    a.tag = 3;
    b.payload = 2;
    b.tag = 19;
    c.payload = 3;
    c.tag = 7;
    if (tag_weight(&a) != 1 || tag_weight(&b) != 2 || tag_weight(&c) != 0)
        result |= 128;
    if (narrow_casts() != 0)
        result |= 256;
    struct Pair pairs[4];
    for (int i = 0; i < 4; i++) {
        pairs[i].first = i;
        pairs[i].second = i * 2;
    }
    if (distance(&pairs[3], &pairs[1]) != 2)
        result |= 512;
    if (distance(&pairs[1], &pairs[3]) != -2)
        result |= 1024;
    return result;
}
"#,
    )
    .unwrap();

    success(&compile_optimized(&input, &executable));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
}
#[test]
fn supports_bit_fields_across_layout_initializers_and_mutations() {
    let run = compile_and_run_source(
        r#"struct Bits {
    unsigned a : 3;
    int b : 5;
    unsigned c : 8;
    int d;
    unsigned char e : 4;
    unsigned char f : 4;
};

union Packed {
    unsigned nibble : 4;
    unsigned byte : 8;
};

static struct Bits global = { .a = 5, .b = -7, .c = 200, .d = 42 };

int main(void) {
    struct Bits value = { .a = 5, .b = -9, .c = 200, .d = -3 };
    if (sizeof(value) != 12)
        return 1;
    if (value.a != 5 || value.b != -9 || value.c != 200 || value.d != -3)
        return 2;
    if (global.a != 5 || global.b != -7 || global.c != 200 || global.d != 42)
        return 3;
    value.a = 10;
    value.b = 15;
    value.a++;
    value.c += 100;
    int previous = --value.b;
    if (value.a != 3 || value.b != 14 || value.c != 44 || previous != 14)
        return 4;
    union Packed packed = { .nibble = 15 };
    if (packed.nibble != 15 || packed.byte != 15)
        return 5;
    packed.byte = 0xab;
    if (packed.nibble != 11 || packed.byte != 0xab)
        return 6;
    static struct Bits local = { .a = 1, .b = -1, .c = 7, .d = 9 };
    if (local.a != 1 || local.b != -1 || local.c != 7 || local.d != 9)
        return 7;
    return 0;
}
"#,
    );
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn supports_variable_length_arrays_and_runtime_sizeof() {
    let run = compile_and_run_source(
        r#"static int sum_vla(int n) {
    int values[n];
    for (int i = 0; i < n; i++)
        values[i] = i + 1;
    int total = 0;
    for (int i = 0; i < n; i++)
        total += values[i];
    if (sizeof(values) != (unsigned long long)n * sizeof(int))
        return -1;
    return total + (int)sizeof(values);
}

static int grid(int rows, int columns) {
    int values[rows][columns];
    for (int i = 0; i < rows; i++)
        for (int j = 0; j < columns; j++)
            values[i][j] = i * 10 + j;
    int total = 0;
    for (int i = 0; i < rows; i++)
        for (int j = 0; j < columns; j++)
            total += values[i][j];
    if (sizeof(values) != (unsigned long long)rows * columns * sizeof(int))
        return -1;
    values[2][1] = 99;
    return total + values[2][1] + (int)sizeof(values);
}

static int loop_vla(int limit) {
    int total = 0;
    for (int i = 1; i <= limit; i++) {
        int values[i];
        for (int j = 0; j < i; j++)
            values[j] = j + 1;
        total += values[i - 1];
        if (i == 3)
            break;
    }
    for (int i = 1; i <= limit; i++) {
        int values[i];
        values[0] = i;
        if (i == 2)
            continue;
        total += values[0];
    }
    return total;
}

static int parameter_vla(int n, int values[n]) {
    int total = 0;
    for (int i = 0; i < n; i++)
        total += values[i];
    return total + (int)sizeof(values);
}

static int runtime_sizeof_type_names(int n, int m) {
    if (sizeof(int[n]) != (unsigned long long)n * sizeof(int))
        return 1;
    if (sizeof(int[n][m]) != (unsigned long long)n * m * sizeof(int))
        return 2;
    int evaluated = 0;
    unsigned long long size = sizeof(int[(evaluated++, n)]);
    if (evaluated != 1)
        return 3;
    if (size != (unsigned long long)n * sizeof(int))
        return 4;
    if (sizeof(int[3][4]) != 12 * sizeof(int))
        return 5;
    return 0;
}

static int fixed[4] = { 1, 2, 3, 4 };

int main(void) {
    int count = 5;
    if (sum_vla(count) != 35)
        return 1;
    if (grid(3, 4) != 285)
        return 2;
    if (loop_vla(4) != 14)
        return 3;
    if (parameter_vla(4, fixed) != 18)
        return 4;
    int initial[3] = { 7, 8, 9 };
    int values[count];
    for (int i = 0; i < count; i++)
        values[i] = initial[i % 3] + i;
    if (values[0] != 7 || values[1] != 9 || values[2] != 11 || values[4] != 12)
        return 5;
    if (runtime_sizeof_type_names(3, 5) != 0)
        return 6;
    return 0;
}
"#,
    );
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn supports_generic_selection_without_evaluating_unselected_operands() {
    let run = compile_and_run_source(
        r#"static int side_effects;

static int bump(void) {
    side_effects++;
    return 7;
}

#define KIND(value) _Generic((value), int: 1, const int: 2, double: 3, \
                             char *: 4, default: 5)

int main(void) {
    int integer = 3;
    const int constant = 4;
    double real = 2.5;
    char *text = "text";
    if (KIND(integer) != 1 || KIND(constant) != 1 || KIND(real) != 3 ||
        KIND(text) != 4 || KIND(1.0f) != 5)
        return 1;
    int selected = _Generic(integer, double: 100, int: 41, default: 9);
    int value = _Generic(integer, int: 7, double: bump());
    int controlled = _Generic(bump(), int: 5, default: 6);
    if (selected != 41 || value != 7 || controlled != 5)
        return 2;
    if (side_effects != 0)
        return 3;
    if (sizeof(_Generic(integer, int: integer, double: real)) != sizeof(int))
        return 4;
    return 0;
}
"#,
    );
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn supports_wide_and_unicode_strings_and_character_literals() {
    let run = compile_and_run_source(
        r#"#include <stddef.h>

int main(void) {
    wchar_t wide[] = L"ab\u00e9";
    unsigned short utf16[] = u"hi\U0001F600";
    unsigned int utf32[] = U"h\u00e9";
    char utf8[] = u8"\u00e9";
    wchar_t *pointer = L"xyz";
    wchar_t *joined = L"a" L"b";
    wchar_t wc = L'\u00e9';
    unsigned int uc = U'\U0001F600';
    unsigned short u16 = u'Z';
    unsigned char u8 = u8'a';
    if (sizeof(wide) / sizeof(wide[0]) != 4 || wide[2] != 233 || wide[3] != 0)
        return 1;
    if (sizeof(utf16) / sizeof(utf16[0]) != 5 || utf16[2] != 0xd83d ||
        utf16[3] != 0xde00)
        return 2;
    if (sizeof(utf32) / sizeof(utf32[0]) != 3 || utf32[1] != 233)
        return 3;
    if (sizeof(utf8) != 3 || (unsigned char)utf8[0] != 0xc3 ||
        (unsigned char)utf8[1] != 0xa9)
        return 4;
    if (pointer[2] != 'z' || joined[1] != 'b' || sizeof(L"ab") != 6)
        return 5;
    if (wc != 233 || uc != 0x1f600 || u16 != 'Z' || u8 != 'a')
        return 6;
    return 0;
}
"#,
    );
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn supports_chained_designated_initializers() {
    let run = compile_and_run_source(
        r#"struct Item {
    int x;
    int y;
};

struct Holder {
    struct Item items[2];
    int matrix[2][2];
};

static struct Holder holder = {
    .items[1].x = 3,
    .items[0].y = 4,
    .matrix[0][1] = 5,
    .matrix[1][0] = 6
};
static int matrix[2][2] = { [0][1] = 7, [1][0] = 8 };
static int cube[2][2][2] = { [0][1][1] = 9, [1][0][0] = 10 };
static struct Item items[2] = { [1].y = 11 };

int main(void) {
    struct Holder local = { .items[0].x = 1, .items[1].y = 2, .matrix[1][1] = 12 };
    if (holder.items[1].x != 3 || holder.items[0].y != 4 ||
        holder.matrix[0][1] != 5 || holder.matrix[1][0] != 6)
        return 1;
    if (matrix[0][1] != 7 || matrix[1][0] != 8 || cube[0][1][1] != 9 ||
        cube[1][0][0] != 10 || items[1].y != 11)
        return 2;
    if (local.items[0].x != 1 || local.items[1].y != 2 ||
        local.matrix[1][1] != 12 || local.items[0].y != 0)
        return 3;
    return 0;
}
"#,
    );
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn supports_function_definitions_returning_function_pointers() {
    let run = compile_and_run_source(
        r#"static double add(double left, double right) {
    return left + right;
}

static int twice(int value) {
    return value * 2;
}

static double (*choose(int which))(double, double) {
    if (which)
        return add;
    return 0;
}

static int (*pick(int which))(int) {
    if (which == 1)
        return twice;
    return 0;
}

static int (*none(void))(int) {
    return twice;
}

int main(void) {
    double (*add_pointer)(double, double) = choose(1);
    int (*twice_pointer)(int) = pick(1);
    int (*direct)(int) = none();
    if (add_pointer(1.5, 2.5) != 4.0 || twice_pointer(21) != 42 || direct(5) != 10)
        return 1;
    if (choose(0) != 0 || pick(0) != 0)
        return 2;
    return 0;
}
"#,
    );
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn supports_complex_va_arg_type_declarators_and_expressions() {
    let run = compile_and_run_source(
        r#"typedef __builtin_va_list va_list;

struct Pair {
    int first;
    int second;
};

static int increment(int value) {
    return value + 1;
}

static int collect(int count, ...) {
    va_list list;
    __builtin_va_start(list, count);
    int (*function)(int) = __builtin_va_arg(list, int (*)(int));
    int *pointer = __builtin_va_arg(list, int *);
    int (*array_pointer)[3] = __builtin_va_arg(list, int (*)[3]);
    struct Pair pair = __builtin_va_arg(list, struct Pair);
    int copy = pointer[0];
    __builtin_va_end(list);
    return function(*pointer) + (*array_pointer)[1] + pair.first + pair.second + copy;
}

static int from_pointer(int count, ...) {
    va_list list;
    __builtin_va_start(list, count);
    va_list *pointer = &list;
    int value = __builtin_va_arg(*pointer, int);
    __builtin_va_end(list);
    return value;
}

int main(void) {
    int value = 10;
    int array[3] = { 1, 2, 3 };
    struct Pair pair = { 4, 5 };
    if (collect(4, increment, &value, &array, pair) != 32)
        return 1;
    if (from_pointer(1, 33) != 33)
        return 2;
    return 0;
}
"#,
    );
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn supports_atomic_objects_and_thread_local_storage() {
    let run = compile_and_run_source(
        r#"typedef unsigned long DWORD;
typedef void *HANDLE;
typedef void *LPVOID;
typedef DWORD (__stdcall *LPTHREAD_START_ROUTINE)(LPVOID);

__declspec(dllimport) HANDLE __stdcall CreateThread(
    void *, unsigned long long, LPTHREAD_START_ROUTINE, LPVOID, DWORD, DWORD *);
__declspec(dllimport) DWORD __stdcall WaitForSingleObject(HANDLE, DWORD);
__declspec(dllimport) int __stdcall CloseHandle(HANDLE);

struct Box {
    _Atomic int value;
    _Atomic double ratio;
};

struct BoolFlags {
    _Bool value : 1;
};

static _Thread_local int thread_value = 5;
static _Atomic long atomic_counter;
static _Atomic double real_counter;
static _Atomic unsigned long thread_result;

static DWORD __stdcall worker(LPVOID argument) {
    (void)argument;
    int before = thread_value;
    thread_value = 42;
    for (int i = 0; i < 200000; i++)
        atomic_counter++;
    thread_result = (unsigned long)before * 1000 + (unsigned long)thread_value;
    return 0;
}

static DWORD __stdcall real_worker(LPVOID argument) {
    (void)argument;
    for (int i = 0; i < 50000; i++)
        real_counter += 1.0;
    return 0;
}

int main(void) {
    _Atomic int value = 1;
    value = 2;
    value += 3;
    value++;
    ++value;
    value ^= 1;
    if (value != 6)
        return 1;

    _Atomic int arithmetic = 5;
    arithmetic *= 3;
    arithmetic /= 2;
    arithmetic %= 5;
    arithmetic <<= 3;
    arithmetic >>= 1;
    arithmetic &= 6;
    arithmetic |= 1;
    arithmetic ^= 3;
    if (arithmetic != 2)
        return 9;

    _Atomic unsigned char small = 250;
    small += 10;
    small /= 3;
    small <<= 9;
    if (small != 0)
        return 10;

    _Atomic double real = 2.5;
    real = 3.5;
    real += 1.5;
    real *= 2.0;
    real -= 0.5;
    real /= 2.0;
    double previous = real++;
    double current = --real;
    if (previous != 4.75 || current != 4.75 || real != 4.75)
        return 11;

    _Atomic float single = 1.5f;
    single += 0.5f;
    single *= 3.0f;
    single--;
    single /= 2.0;
    if (single != 2.5f)
        return 12;

    _Atomic _Bool flag = 0;
    _Bool previous_flag = flag++;
    if (previous_flag != 0 || flag != 1)
        return 13;
    previous_flag = flag--;
    if (previous_flag != 1 || flag != 0)
        return 14;
    previous_flag = flag--;
    if (previous_flag != 0 || flag != 1)
        return 15;
    flag += 1;
    flag -= 2;
    if (!flag)
        return 16;
    flag *= 0;
    if (flag)
        return 17;

    _Bool plain = 0;
    plain--;
    if (!plain)
        return 18;
    _Bool plain_before = plain--;
    if (!plain_before || plain)
        return 19;
    struct BoolFlags flags = { .value = 0 };
    flags.value--;
    if (!flags.value)
        return 20;

    float plain_single = 2.0f;
    plain_single--;
    double plain_double = 2.0;
    plain_double--;
    long double plain_long = 2.0L;
    plain_long--;
    if (plain_single != 1.0f || plain_double != 1.0 || plain_long != 1.0L)
        return 24;

    int values[3] = { 10, 11, 12 };
    int * _Atomic pointer = values;
    pointer++;
    pointer += 1;
    if (pointer[0] != 12)
        return 3;
    struct Box box = { .value = 4, .ratio = 3.0 };
    box.value += 2;
    box.value++;
    box.ratio *= 2.0;
    if (box.value != 7 || box.ratio != 6.0)
        return 4;
    static _Thread_local int block_value = 5;
    block_value += 1;
    if (block_value != 6 || thread_value != 5)
        return 5;
    thread_value = 1;
    HANDLE thread = CreateThread(0, 0, worker, 0, 0, 0);
    if (thread == 0)
        return 6;
    if (WaitForSingleObject(thread, 0xffffffffUL) != 0)
        return 7;
    CloseHandle(thread);
    if (thread_value != 1 || atomic_counter != 200000 || thread_result != 5042)
        return 8;

    HANDLE real_threads[2];
    real_threads[0] = CreateThread(0, 0, real_worker, 0, 0, 0);
    real_threads[1] = CreateThread(0, 0, real_worker, 0, 0, 0);
    if (real_threads[0] == 0 || real_threads[1] == 0)
        return 21;
    for (int i = 0; i < 2; i++) {
        if (WaitForSingleObject(real_threads[i], 0xffffffffUL) != 0)
            return 22;
        CloseHandle(real_threads[i]);
    }
    if (real_counter != 100000.0)
        return 23;
    return 0;
}
"#,
    );
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn supports_atomic_builtins_and_stdatomic_header() {
    let source = r#"#include <stdatomic.h>

static int roundtrip(atomic_int *value, int next) {
    atomic_store(value, next);
    return atomic_fetch_add(value, 2) + atomic_load(value);
}

int main(void) {
    atomic_int x;
    atomic_init(&x, 1);
    if (atomic_load(&x) != 1)
        return 1;
    atomic_store(&x, 5);
    if (atomic_load(&x) != 5)
        return 2;
    if (atomic_fetch_add(&x, 2) != 5 || atomic_load(&x) != 7)
        return 3;
    if (atomic_fetch_sub(&x, 3) != 7 || atomic_load(&x) != 4)
        return 4;
    atomic_store(&x, 0xF0);
    if (atomic_fetch_or(&x, 0x0F) != 0xF0 || atomic_load(&x) != 0xFF)
        return 5;
    if (atomic_fetch_and(&x, 0x3C) != 0xFF || atomic_load(&x) != 0x3C)
        return 6;
    if (atomic_fetch_xor(&x, 0xFF) != 0x3C || atomic_load(&x) != 0xC3)
        return 7;
    if (atomic_exchange(&x, 42) != 0xC3 || atomic_load(&x) != 42)
        return 8;
    int expected = 42;
    if (!atomic_compare_exchange_strong(&x, &expected, 50) ||
        atomic_load(&x) != 50)
        return 9;
    expected = 49;
    if (atomic_compare_exchange_strong(&x, &expected, 60) ||
        expected != 50 || atomic_load(&x) != 50)
        return 10;
    atomic_store_explicit(&x, 3, memory_order_relaxed);
    if (atomic_load_explicit(&x, memory_order_acquire) != 3)
        return 11;
    int second = 3;
    if (!atomic_compare_exchange_weak_explicit(&x, &second, 9,
                                                memory_order_acq_rel,
                                                memory_order_relaxed) ||
        atomic_load(&x) != 9)
        return 12;

    atomic_bool flag = 0;
    if (atomic_load(&flag))
        return 13;
    atomic_store(&flag, 1);
    if (!atomic_load(&flag))
        return 14;
    if (atomic_exchange(&flag, 0) != 1 || atomic_load(&flag))
        return 15;
    atomic_flag lock = ATOMIC_FLAG_INIT;
    if (atomic_flag_test_and_set(&lock))
        return 16;
    if (!atomic_flag_test_and_set(&lock))
        return 17;
    atomic_flag_clear(&lock);
    if (atomic_flag_test_and_set(&lock))
        return 18;
    atomic_flag_clear(&lock);

    if (roundtrip(&x, 5) != 12 || atomic_load(&x) != 7)
        return 19;
    __atomic_store_n(&x, 10, 3);
    if (__atomic_load_n(&x, 2) != 10)
        return 20;
    if (__atomic_fetch_add(&x, 5, 4) != 10 ||
        __atomic_load_n(&x, 0) != 15)
        return 21;
    if (__atomic_exchange_n(&x, 20, 5) != 15)
        return 22;
    int third = 20;
    if (!__atomic_compare_exchange_n(&x, &third, 30, 0, 5, 0))
        return 23;
    if (__sync_fetch_and_sub(&x, 5) != 30 ||
        __atomic_load_n(&x, 5) != 25)
        return 24;
    int nand = __atomic_fetch_nand(&x, 0x0F, 5);
    if (nand != 25 || __atomic_load_n(&x, 5) != ~(25 & 0x0F))
        return 28;

    _Atomic double real = 1.5;
    if (atomic_exchange(&real, 2.5) != 1.5)
        return 25;
    double expected_real = 2.5;
    if (!atomic_compare_exchange_strong(&real, &expected_real, 3.5) ||
        atomic_load(&real) != 3.5)
        return 26;
    expected_real = 2.0;
    if (atomic_compare_exchange_strong(&real, &expected_real, 4.5) ||
        expected_real != 3.5 || atomic_load(&real) != 3.5)
        return 27;
    return 0;
}
"#;
    for optimized in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let source_path = directory.path().join("program.c");
        let executable = directory.path().join("program.exe");
        std::fs::write(&source_path, source).unwrap();
        let compiled = if optimized {
            compile_optimized(&source_path, &executable)
        } else {
            compile(&source_path, &executable, false)
        };
        success(&compiled);
        let run = Command::new(executable).output().unwrap();
        assert_eq!(
            run.status.code(),
            Some(0),
            "optimized={optimized}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }
}

#[test]
fn supports_generic_gcc_atomic_builtins_and_sync_operations() {
    let source = r#"_Static_assert(__ATOMIC_RELAXED == 0, "relaxed order");
_Static_assert(__ATOMIC_SEQ_CST == 5, "sequence order");
_Static_assert(__GCC_ATOMIC_INT_LOCK_FREE == 2, "int lock-free");
_Static_assert(__GCC_ATOMIC_TEST_AND_SET_TRUEVAL == 1, "flag value");
_Static_assert(__GCC_HAVE_SYNC_COMPARE_AND_SWAP_8 == 1, "64-bit CAS");
_Static_assert(__atomic_always_lock_free(sizeof(int), 0), "constant query");

int main(void) {
    int target = 1;
    int value = 5;
    int old = 0;
    __atomic_store(&target, &value, __ATOMIC_SEQ_CST);
    if (target != 5)
        return 1;
    value = 0;
    __atomic_load(&target, &value, __ATOMIC_ACQUIRE);
    if (value != 5)
        return 2;
    int next = 9;
    __atomic_exchange(&target, &next, &old, __ATOMIC_ACQ_REL);
    if (old != 5 || target != 9)
        return 3;
    int expected = 8;
    int desired = 11;
    if (__atomic_compare_exchange(&target, &expected, &desired, 0,
                                  __ATOMIC_SEQ_CST, __ATOMIC_ACQUIRE))
        return 4;
    if (expected != 9)
        return 5;
    expected = 9;
    if (!__atomic_compare_exchange(&target, &expected, &desired, 0,
                                   __ATOMIC_SEQ_CST, __ATOMIC_ACQUIRE))
        return 6;
    if (target != 11)
        return 7;

    _Atomic double real_target = 1.25;
    double real_next = 2.5;
    double real_old = 0.0;
    __atomic_exchange(&real_target, &real_next, &real_old, __ATOMIC_SEQ_CST);
    if (real_old != 1.25 || real_target != 2.5)
        return 8;
    real_old = 0.0;
    __atomic_load(&real_target, &real_old, __ATOMIC_ACQUIRE);
    if (real_old != 2.5)
        return 9;

    int x = 1;
    if (!__sync_bool_compare_and_swap(&x, 1, 2, 3, 4))
        return 10;
    if (x != 2)
        return 11;
    if (__sync_bool_compare_and_swap(&x, 1, 3))
        return 12;
    if (__sync_val_compare_and_swap(&x, 2, 4, 5, 6) != 2 || x != 4)
        return 13;
    old = __sync_lock_test_and_set(&x, 7, 8);
    if (old != 4 || x != 7)
        return 14;
    __sync_lock_release(&x, 9);
    if (x != 0)
        return 15;
    __sync_synchronize();

    int *pointer = &x;
    int *expected_pointer = &x;
    int *null_pointer = 0;
    if (!__sync_bool_compare_and_swap(&pointer, expected_pointer, null_pointer))
        return 16;
    if (pointer != 0)
        return 17;

    int side = 0;
    if (!__atomic_is_lock_free(sizeof(int), &side))
        return 18;
    if (__atomic_is_lock_free(3, &side))
        return 19;
    if (__atomic_is_lock_free(16, &side))
        return 20;
    if (__atomic_always_lock_free(16, 0))
        return 21;
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    __atomic_signal_fence(__ATOMIC_ACQUIRE);

    unsigned char byte = 0;
    if (__atomic_test_and_set(&byte, __ATOMIC_SEQ_CST))
        return 22;
    if (!__atomic_test_and_set(&byte, __ATOMIC_SEQ_CST))
        return 23;
    __atomic_clear(&byte, __ATOMIC_RELEASE);
    if (__atomic_test_and_set(&byte, __ATOMIC_ACQUIRE))
        return 24;
    __atomic_clear(&byte, __ATOMIC_SEQ_CST);
    return 0;
}
"#;
    for optimized in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let source_path = directory.path().join("program.c");
        let executable = directory.path().join("program.exe");
        std::fs::write(&source_path, source).unwrap();
        let compiled = if optimized {
            compile_optimized(&source_path, &executable)
        } else {
            compile(&source_path, &executable, false)
        };
        success(&compiled);
        let run = Command::new(executable).output().unwrap();
        assert_eq!(
            run.status.code(),
            Some(0),
            "optimized={optimized}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }
}

#[test]
fn supports_gnu_stdatomic_wrappers_and_type_inference() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("stdatomic.h"),
        r#"#ifndef TEST_STDATOMIC_H
#define TEST_STDATOMIC_H

typedef enum {
    memory_order_relaxed = __ATOMIC_RELAXED,
    memory_order_consume = __ATOMIC_CONSUME,
    memory_order_acquire = __ATOMIC_ACQUIRE,
    memory_order_release = __ATOMIC_RELEASE,
    memory_order_acq_rel = __ATOMIC_ACQ_REL,
    memory_order_seq_cst = __ATOMIC_SEQ_CST
} memory_order;

typedef _Atomic _Bool atomic_bool;
typedef _Atomic int atomic_int;
typedef _Atomic struct { _Bool __val; } atomic_flag;

#define ATOMIC_FLAG_INIT { 0 }
#define ATOMIC_VAR_INIT(VALUE) (VALUE)
#define ATOMIC_INT_LOCK_FREE __GCC_ATOMIC_INT_LOCK_FREE
#define ATOMIC_BOOL_LOCK_FREE __GCC_ATOMIC_BOOL_LOCK_FREE

#define atomic_init(PTR, VAL) atomic_store_explicit(PTR, VAL, __ATOMIC_RELAXED)
#define atomic_thread_fence(MO) __atomic_thread_fence(MO)
#define atomic_signal_fence(MO) __atomic_signal_fence(MO)
#define atomic_is_lock_free(OBJ) __atomic_is_lock_free(sizeof(*(OBJ)), (OBJ))
#define kill_dependency(Y) __extension__ ({ __auto_type tmp = (Y); tmp; })

#define atomic_store_explicit(PTR, VAL, MO) \
    __extension__ ({ \
        __auto_type ptr = (PTR); \
        __typeof__ ((void)0, *ptr) tmp = (VAL); \
        __atomic_store(ptr, &tmp, (MO)); \
    })
#define atomic_store(PTR, VAL) \
    atomic_store_explicit(PTR, VAL, __ATOMIC_SEQ_CST)

#define atomic_load_explicit(PTR, MO) \
    __extension__ ({ \
        __auto_type ptr = (PTR); \
        __typeof__ ((void)0, *ptr) tmp; \
        __atomic_load(ptr, &tmp, (MO)); \
        tmp; \
    })
#define atomic_load(PTR) \
    atomic_load_explicit(PTR, __ATOMIC_SEQ_CST)

#define atomic_exchange_explicit(PTR, VAL, MO) \
    __extension__ ({ \
        __auto_type ptr = (PTR); \
        __typeof__ ((void)0, *ptr) value = (VAL); \
        __typeof__ ((void)0, *ptr) old; \
        __atomic_exchange(ptr, &value, &old, (MO)); \
        old; \
    })
#define atomic_exchange(PTR, VAL) \
    atomic_exchange_explicit(PTR, VAL, __ATOMIC_SEQ_CST)

#define atomic_compare_exchange_strong_explicit(PTR, EXPECTED, DESIRED, SUC, FAIL) \
    __extension__ ({ \
        __auto_type ptr = (PTR); \
        __typeof__ ((void)0, *ptr) desired = (DESIRED); \
        __atomic_compare_exchange(ptr, (EXPECTED), &desired, 0, (SUC), (FAIL)); \
    })
#define atomic_compare_exchange_strong(PTR, EXPECTED, DESIRED) \
    atomic_compare_exchange_strong_explicit(PTR, EXPECTED, DESIRED, \
                                             __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)

#define atomic_compare_exchange_weak_explicit(PTR, EXPECTED, DESIRED, SUC, FAIL) \
    __extension__ ({ \
        __auto_type ptr = (PTR); \
        __typeof__ ((void)0, *ptr) desired = (DESIRED); \
        __atomic_compare_exchange(ptr, (EXPECTED), &desired, 1, (SUC), (FAIL)); \
    })
#define atomic_compare_exchange_weak(PTR, EXPECTED, DESIRED) \
    atomic_compare_exchange_weak_explicit(PTR, EXPECTED, DESIRED, \
                                           __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)

#define atomic_fetch_add_explicit(PTR, VAL, MO) \
    __atomic_fetch_add((PTR), (VAL), (MO))
#define atomic_fetch_add(PTR, VAL) \
    atomic_fetch_add_explicit(PTR, VAL, __ATOMIC_SEQ_CST)

#define atomic_flag_test_and_set(PTR) \
    __atomic_test_and_set((PTR), __ATOMIC_SEQ_CST)
#define atomic_flag_test_and_set_explicit(PTR, MO) \
    __atomic_test_and_set((PTR), (MO))
#define atomic_flag_clear(PTR) __atomic_clear((PTR), __ATOMIC_SEQ_CST)
#define atomic_flag_clear_explicit(PTR, MO) __atomic_clear((PTR), (MO))

#endif
"#,
    )
    .unwrap();
    let source = directory.path().join("program.c");
    std::fs::write(
        &source,
        r#"#include "stdatomic.h"

_Static_assert(ATOMIC_INT_LOCK_FREE == 2, "int lock-free");
_Static_assert(ATOMIC_BOOL_LOCK_FREE == 2, "bool lock-free");

__auto_type global_inferred = 5;
static __auto_type module_static = 6;

int main(void) {
    atomic_int x;
    atomic_init(&x, 1);
    if (atomic_load(&x) != 1)
        return 1;
    atomic_store(&x, 5);
    if (atomic_load(&x) != 5)
        return 2;
    if (atomic_fetch_add_explicit(&x, 2, memory_order_acq_rel) != 5 ||
        atomic_load(&x) != 7)
        return 3;
    if (atomic_exchange(&x, 42) != 7 || atomic_load(&x) != 42)
        return 4;
    int expected = 42;
    if (!atomic_compare_exchange_strong(&x, &expected, 50) ||
        atomic_load(&x) != 50)
        return 5;
    expected = 49;
    if (atomic_compare_exchange_weak(&x, &expected, 60) ||
        expected != 50 || atomic_load(&x) != 50)
        return 6;
    expected = 50;
    if (!atomic_compare_exchange_weak_explicit(&x, &expected, 70,
                                                memory_order_acq_rel,
                                                memory_order_acquire) ||
        atomic_load(&x) != 70)
        return 7;
    atomic_thread_fence(memory_order_seq_cst);
    atomic_signal_fence(memory_order_acquire);
    if (kill_dependency(2) != 2)
        return 8;

    atomic_flag flag = ATOMIC_FLAG_INIT;
    if (atomic_flag_test_and_set(&flag))
        return 9;
    if (!atomic_flag_test_and_set_explicit(&flag, memory_order_acquire))
        return 10;
    atomic_flag_clear(&flag);
    if (atomic_flag_test_and_set(&flag))
        return 11;
    atomic_flag_clear_explicit(&flag, memory_order_release);
    if (!atomic_is_lock_free(&x))
        return 12;

    __auto_type inferred = 3;
    const __auto_type inferred_const = 4;
    typedef __typeof__(inferred) inferred_type;
    inferred_type typed = inferred + inferred_const;
    __auto_type answer = __extension__ ({ int tmp = typed; tmp + 6; });
    if (answer != 13)
        return 13;
    int array[2] = { 1, 2 };
    __auto_type decayed = array;
    if (sizeof(decayed) != sizeof(int *) || decayed[1] != 2)
        return 14;
    int plus = 1 + __extension__ ({ 2; });
    if (plus != 3)
        return 15;
    if (global_inferred + module_static != 11)
        return 16;
    return 0;
}
"#,
    )
    .unwrap();
    for optimized in [false, true] {
        let executable = directory.path().join(format!("program-{optimized}.exe"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_rcc"));
        if optimized {
            command.arg("-O2");
        }
        command
            .arg("-I")
            .arg(directory.path())
            .arg(&source)
            .arg("-o")
            .arg(&executable);
        let compiled = command.output().expect("run rcc");
        success(&compiled);
        let run = Command::new(executable).output().unwrap();
        assert_eq!(
            run.status.code(),
            Some(0),
            "optimized={optimized}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
    }
}

#[test]
fn omits_unreferenced_external_declarations() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("unused.h"),
        "extern int unused_function(int);\nextern int unused_variable;\n",
    )
    .unwrap();
    let source = directory.path().join("program.c");
    std::fs::write(
        &source,
        "#include \"unused.h\"\nextern void unused_another(void);\nint main(void) { return 0; }\n",
    )
    .unwrap();
    let executable = directory.path().join("program.exe");
    success(&compile(&source, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn applies_alignas_to_globals_locals_and_record_fields() {
    let run = compile_and_run_source(
        r#"#include <stddef.h>

_Alignas(16) int global_value = 3;
_Alignas(int) int global_typed = 4;
_Alignas(0) int global_zero = 5;

struct Aligned {
    _Alignas(16) int first;
    int second;
};

struct Aligned global_struct;

int main(void) {
    _Alignas(16) int local_value = 6;
    _Alignas(16) struct Aligned local_struct = { 1, 2 };
    if ((size_t)&global_value % 16 != 0 || (size_t)&local_value % 16 != 0 ||
        (size_t)&local_struct.first % 16 != 0 ||
        (size_t)&global_struct.first % 16 != 0)
        return 1;
    if (sizeof(struct Aligned) != 16 ||
        __builtin_offsetof(struct Aligned, second) != 4)
        return 2;
    if (global_value != 3 || global_typed != 4 || global_zero != 5 ||
        local_value != 6 || local_struct.first != 1 || local_struct.second != 2)
        return 3;
    return 0;
}
"#,
    );
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn supports_pragma_pack_layouts() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("packed.h"),
        r#"#pragma once
#pragma pack(push, HeaderPack, 1)
struct HeaderPacked { char c; int i; };
#pragma pack(pop, HeaderPack)
"#,
    )
    .unwrap();
    let source = directory.path().join("program.c");
    std::fs::write(
        &source,
        r#"#include <stddef.h>
#include "packed.h"

#define MACRO_PACK 2

struct Natural { char c; double d; };

#pragma pack(push, Outer, 4)
#pragma pack(push, Inner, 1)
struct One { char c; int i; };
#pragma pack(pop, Inner)
struct Four { char c; double d; };
#pragma pack(pop, Outer)

#pragma pack(push, MacroPack, MACRO_PACK)
struct MacroPacked { char c; long long l; };
#pragma pack(pop, MacroPack)

#pragma pack(push, 2)
struct NumberPush { char c; long long l; };
#pragma pack(pop)

#pragma pack(push)
#pragma pack(1)
struct BarePush { char c; int i; };
#pragma pack(pop)

#pragma pack(2)
struct DirectTwo { char c; int i; };
#pragma pack()

#pragma pack(1)
struct AlignedField { char c; _Alignas(8) int i; };
#pragma pack()

struct Restored { char c; double d; };

int main(void) {
    if (sizeof(struct HeaderPacked) != 5 || _Alignof(struct HeaderPacked) != 1)
        return 1;
    if (offsetof(struct HeaderPacked, i) != 1)
        return 2;
    if (sizeof(struct One) != 5 || _Alignof(struct One) != 1)
        return 3;
    if (sizeof(struct Four) != 12 || _Alignof(struct Four) != 4 ||
        offsetof(struct Four, d) != 4)
        return 4;
    if (sizeof(struct Natural) != 16 || _Alignof(struct Natural) != 8)
        return 5;
    if (sizeof(struct MacroPacked) != 10 || _Alignof(struct MacroPacked) != 2 ||
        offsetof(struct MacroPacked, l) != 2)
        return 6;
    if (sizeof(struct NumberPush) != 10 || _Alignof(struct NumberPush) != 2)
        return 7;
    if (sizeof(struct BarePush) != 5 || _Alignof(struct BarePush) != 1)
        return 8;
    if (sizeof(struct DirectTwo) != 6 || _Alignof(struct DirectTwo) != 2)
        return 9;
    if (sizeof(struct AlignedField) != 16 ||
        _Alignof(struct AlignedField) != 8 ||
        offsetof(struct AlignedField, i) != 8)
        return 10;
    if (sizeof(struct Restored) != 16 || _Alignof(struct Restored) != 8)
        return 11;
    return 0;
}
"#,
    )
    .unwrap();
    let executable = directory.path().join("program.exe");
    success(&compile(&source, &executable, false));
    let run = Command::new(executable).output().unwrap();
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn supports_static_assertions() {
    let run = compile_and_run_source(
        r#"_Static_assert(sizeof(int) == 4, "int width");
static_assert(sizeof(long long) == 8, "long long width");

int main(void) {
    _Static_assert(1 == 1, "always true");
    int value = 3;
    _Static_assert(sizeof(value) == 4, "declared size");
    return value - 3;
}
"#,
    );
    assert_eq!(run.status.code(), Some(0));
}

#[test]
fn rejects_invalid_uses_of_the_added_syntax() {
    for (source, expected) in [
        (
            "struct S { int a : 33; }; int main(void) { return 0; }\n",
            "bit-field width exceeds its type",
        ),
        (
            "struct S { int a : 0; }; int main(void) { return 0; }\n",
            "named bit-field cannot have zero width",
        ),
        (
            "struct S { float a : 2; }; int main(void) { return 0; }\n",
            "bit-field has a non-integer type",
        ),
        (
            "struct S { int a : 3; }; int main(void) { struct S s; return &s.a != 0; }\n",
            "cannot take the address of a bit-field",
        ),
        (
            "struct S { int a : 3; }; int main(void) { struct S s; return (int)sizeof(s.a); }\n",
            "sizeof/alignof cannot be applied to a bit-field",
        ),
        (
            "int main(void) { int n = 3; static int values[n]; return values[0]; }\n",
            "variable length array cannot have static storage",
        ),
        (
            "int main(void) { int n = 3; int values[n] = { 0 }; return 0; }\n",
            "variable length array cannot be initialized",
        ),
        (
            "int main(void) { int n = 3; int m = 4; int values[n][m]; return values[0]; }\n",
            "variable length array subscripts must cover all dimensions",
        ),
        (
            "int main(void) { int n = 3; int values[n]; return &values != 0; }\n",
            "cannot take the address of a variable length array",
        ),
        (
            "int main(void) { int x = 1; return _Generic(x, double: 1); }\n",
            "no compatible association or default",
        ),
        (
            "int main(void) { int x = 1; return _Generic(x, default: 1, default: 2); }\n",
            "duplicate default generic association",
        ),
        (
            "int main(void) { int x = 1; return _Generic(x, int: 1, int: 2); }\n",
            "duplicate compatible generic association",
        ),
        (
            "int main(void) { int x = 1; int *pointer = &_Generic(x, int: 1); return *pointer; }\n",
            "cannot take the address of an rvalue",
        ),
        (
            "int main(void) { char *text = L\"a\" u\"b\"; return 0; }\n",
            "adjacent string literals use different encodings",
        ),
        (
            "int main(void) { return (int)L'ab'; }\n",
            "wide character literal must contain exactly one character",
        ),
        (
            "_Atomic void *value; int main(void) { return 0; }\n",
            "_Atomic is only supported for scalar types or the atomic_flag record type",
        ),
        (
            "struct S { int x; }; _Atomic struct S value; int main(void) { return 0; }\n",
            "_Atomic is only supported for scalar types or the atomic_flag record type",
        ),
        (
            "struct Flag { _Bool __val; }; int main(void) { _Atomic struct Flag flag = { 0 }; return flag.__val; }\n",
            "direct member access to an atomic record is not supported",
        ),
        (
            "struct Flag { _Bool __val; }; int main(void) { _Atomic struct Flag a = { 0 }; _Atomic struct Flag b = { 0 }; a = b; return 0; }\n",
            "assignment to an atomic record is not supported",
        ),
        (
            "int main(void) { __auto_type value; return 0; }\n",
            "__auto_type variable requires an initializer",
        ),
        (
            "int main(void) { __auto_type *value = 0; return 0; }\n",
            "__auto_type requires a plain identifier as declarator",
        ),
        (
            "typedef __auto_type value; int main(void) { return 0; }\n",
            "__auto_type cannot be used in a typedef",
        ),
        (
            "int function(__auto_type value) { return value; } int main(void) { return 0; }\n",
            "__auto_type cannot be applied to a parameter",
        ),
        (
            "struct S { __auto_type value; }; int main(void) { return 0; }\n",
            "__auto_type cannot be applied to a record field",
        ),
        (
            "int main(void) { __auto_type value = { 1 }; return value; }\n",
            "__auto_type requires an expression initializer",
        ),
        (
            "int main(void) { return __atomic_is_lock_free(\"bad\", 0); }\n",
            "__atomic_is_lock_free expects an integer size",
        ),
        (
            "int main(void) { int n = 4; return __atomic_always_lock_free(n, 0); }\n",
            "not a constant expression",
        ),
        (
            "int main(void) { int value = 1; return __atomic_test_and_set(&value, 0); }\n",
            "requires a pointer to a one-byte object",
        ),
        (
            "int main(void) { double value = 1.0; return __sync_bool_compare_and_swap(&value, 1.0, 2.0); }\n",
            "requires an integer or pointer object",
        ),
        (
            "int main(void) { int value = 1; return __sync_lock_test_and_set(&value); }\n",
            "expects at least 2 arguments",
        ),
        (
            "int main(void) { int value = ({ (void)1; }); return value; }\n",
            "incompatible types: expected int, found void",
        ),
        (
            "int main(void) { return __atomic_load_n(1, 0); }\n",
            "expects a pointer argument",
        ),
        (
            "int main(void) { _Atomic int x = 1; return __atomic_load_n(&x, 7); }\n",
            "memory order must be an integer from 0 through 5",
        ),
        (
            "int main(void) { _Atomic double x = 1.0; return (int)__atomic_fetch_add(&x, 1.0, 0); }\n",
            "requires an integer object other than _Bool",
        ),
        (
            "_Static_assert(sizeof(int) == 2, \"bad int size\"); int main(void) { return 0; }\n",
            "static assertion failed: \"bad int size\"",
        ),
        (
            "int main(void) { int value = 1; _Static_assert(value, \"not constant\"); return 0; }\n",
            "not a constant expression",
        ),
        (
            "int main(void) { _Thread_local int value = 1; return value; }\n",
            "block-scope thread-local variable must be static or extern",
        ),
        (
            "void collect(int n, ...) { __builtin_va_list ap; __builtin_va_start(ap, n); \
             __builtin_va_arg(ap, int(int)); }\nint main(void) { return 0; }\n",
            "__builtin_va_arg requires a complete object type",
        ),
        (
            "_Alignas(3) int value; int main(void) { return 0; }\n",
            "alignment must be a power of two",
        ),
        (
            "_Alignas(32) int value; int main(void) { return 0; }\n",
            "alignment greater than 16 is not supported",
        ),
        (
            "_Alignas(2) int *value; int main(void) { return 0; }\n",
            "alignment specifier is weaker than the type's natural alignment",
        ),
        (
            "_Alignas(16) int function(void); int main(void) { return 0; }\n",
            "alignment specifier cannot be applied to a function",
        ),
        (
            "int main(void) { int n = 3; _Alignas(16) int values[n]; return 0; }\n",
            "alignment specifier on a variable length array is not supported",
        ),
        (
            "struct S { _Alignas(8) int value : 3; }; int main(void) { return 0; }\n",
            "alignment specifier cannot be used on a bit-field",
        ),
    ] {
        assert_compile_failure(source, expected);
    }
}
