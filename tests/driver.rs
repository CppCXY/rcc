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
