use super::*;
use crate::compiler_env;
use crate::frontend::{self, MacroOp, ParseOptions};
use crate::lower;
use crate::platform::{AbiKind, Platform, TargetSpec};
use object::{Architecture, BinaryFormat, Object, ObjectSection, ObjectSymbol};
use std::path::{Path, PathBuf};

static LINUX_TARGET: TargetSpec = TargetSpec::LINUX_X64_GNU;

struct LinuxTestPlatform {
    include_paths: Vec<PathBuf>,
}

impl Platform for LinuxTestPlatform {
    fn name(&self) -> &'static str {
        "linux-test"
    }

    fn target(&self) -> &TargetSpec {
        &LINUX_TARGET
    }

    fn supports_target(&self, target: &str) -> bool {
        target == LINUX_TARGET.triple
    }

    fn target_macros(&self) -> String {
        "#define __linux__ 1\n".to_string()
    }

    fn include_paths(&self) -> &[PathBuf] {
        &self.include_paths
    }

    fn link(
        &self,
        _inputs: &[PathBuf],
        _output: &Path,
        _extra_arguments: &[String],
    ) -> Result<(), String> {
        Err("the object-generation test does not link".into())
    }

    fn disassemble(&self, _object: &Path) -> Result<String, String> {
        Err("the object-generation test does not disassemble".into())
    }

    fn object_extension(&self) -> &'static str {
        "o"
    }

    fn default_executable_name(&self) -> &'static str {
        "a.out"
    }
}

fn compile_linux(source: &str) -> Vec<u8> {
    compile_linux_with_includes(source, Vec::new())
}

fn compile_linux_with_includes(source: &str, include_paths: Vec<PathBuf>) -> Vec<u8> {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("linux-abi.c");
    std::fs::write(&path, source).unwrap();
    let object = try_compile_linux_path(&path, include_paths, &ParseOptions::default()).unwrap();
    if let Some(output) = std::env::var_os("RCC_TEST_KEEP_ELF") {
        std::fs::write(output, &object).unwrap();
    }
    object
}

fn compile_linux_pic(source: &str) -> Vec<u8> {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("linux-pic.c");
    std::fs::write(&path, source).unwrap();
    let object =
        try_compile_linux_path_with_pic(&path, Vec::new(), &ParseOptions::default(), true).unwrap();
    if let Some(output) = std::env::var_os("RCC_TEST_KEEP_ELF") {
        std::fs::write(output, &object).unwrap();
    }
    object
}

fn try_compile_linux_path(
    path: &Path,
    include_paths: Vec<PathBuf>,
    parse_options: &ParseOptions,
) -> Result<Vec<u8>, String> {
    try_compile_linux_path_with_pic(path, include_paths, parse_options, false)
}

fn try_compile_linux_path_with_pic(
    path: &Path,
    include_paths: Vec<PathBuf>,
    parse_options: &ParseOptions,
    pic: bool,
) -> Result<Vec<u8>, String> {
    let platform = LinuxTestPlatform { include_paths };
    let compiler = compiler_env::current();
    let frontend = frontend::parse_with_options(path, parse_options, &platform, compiler.as_ref())?;
    let program = lower::lower(&frontend, &platform)?;
    let options = Options {
        opt_level: "none".into(),
        target: LINUX_TARGET.triple.into(),
        abi: AbiKind::SystemVX64,
        unwind: UnwindPolicy::SystemVEhFrame,
        pic,
    };
    CraneliftBackend.emit_object(&frontend, &program, &options)
}

fn fixture_include_paths() -> Option<Vec<PathBuf>> {
    let gcc_include = std::env::var_os("RCC_TEST_GCC_INCLUDE")?;
    let sysroot = PathBuf::from(std::env::var_os("RCC_TEST_LINUX_SYSROOT")?);
    Some(vec![
        PathBuf::from(gcc_include),
        sysroot.join("usr/include/x86_64-linux-gnu"),
        sysroot.join("usr/include"),
    ])
}

#[test]
fn emits_elf_objects_with_eh_frame_and_variadic_thunks() {
    let object = compile_linux(
        r#"
typedef __builtin_va_list va_list;
typedef struct Pair { long a; long b; } Pair;
typedef struct Mix { int i; double d; } Mix;
typedef struct Big { long a; long b; long c; } Big;
typedef struct LD { long double value; } LD;

Pair take_pair(Pair p) { p.a += 1; return p; }
Mix take_mix(Mix m) { m.i += 1; return m; }
Big take_big(Big b) { b.a += 1; return b; }
long take_ld(LD value) { return (long)sizeof(value); }
long take_aligned(int a1, int a2, int a3, int a4, int a5, int a6, int a7, LD value) {
return (long)sizeof(value) + a1 + a2 + a3 + a4 + a5 + a6 + a7;
}

Pair call_pair(Pair p) { return take_pair(p); }
Big call_big(Big b) { return take_big(b); }

long sum_variadic(int n, ...) {
va_list ap;
int total = 0;
__builtin_va_start(ap, n);
for (int i = 0; i < n; i++)
    total += __builtin_va_arg(ap, int);
__builtin_va_end(ap);
return total;
}

long copy_variadic(int first, ...) {
va_list ap, copy;
__builtin_va_start(ap, first);
__builtin_va_copy(copy, ap);
long a = __builtin_va_arg(ap, int);
long b = __builtin_va_arg(copy, int);
__builtin_va_end(ap);
__builtin_va_end(copy);
return a + b;
}

Pair first_pair(int n, ...) {
va_list ap;
__builtin_va_start(ap, n);
Pair pair = __builtin_va_arg(ap, Pair);
__builtin_va_end(ap);
return pair;
}

double first_double(int n, ...) {
va_list ap;
__builtin_va_start(ap, n);
double value = __builtin_va_arg(ap, double);
__builtin_va_end(ap);
return value;
}

Big first_big(int n, ...) {
va_list ap;
__builtin_va_start(ap, n);
Big value = __builtin_va_arg(ap, Big);
__builtin_va_end(ap);
return value;
}

long call_variadic(void) {
return sum_variadic(7, 1, 2, 3, 4, 5, 6, 7);
}

Pair call_pair_variadic(Pair p) { return first_pair(1, p); }
double call_double_variadic(void) { return first_double(1, 2.5); }
Big call_big_variadic(Big b) { return first_big(1, b); }
"#,
    );

    let file = object::File::parse(&*object).unwrap();
    assert_eq!(file.format(), BinaryFormat::Elf);
    assert_eq!(file.architecture(), Architecture::X86_64);
    assert!(
        file.section_by_name(".text")
            .is_some_and(|section| { section.data().is_ok_and(|data| !data.is_empty()) })
    );
    assert!(
        file.section_by_name(".eh_frame")
            .and_then(|section| section.data().ok())
            .is_some_and(|data| !data.is_empty())
    );
    assert!(file.section_by_name(".note.GNU-stack").is_some());
    assert!(file.section_by_name(".pdata").is_none());
    assert!(file.section_by_name(".xdata").is_none());

    let thunk = file
        .symbols()
        .find(|symbol| {
            symbol
                .name()
                .ok()
                .is_some_and(|name| name.starts_with(".rcc.vararg."))
        })
        .expect("a System V variadic call should define a raw thunk");
    assert_eq!(thunk.size(), 8);
    let section = file
        .section_by_index(thunk.section_index().unwrap())
        .unwrap();
    let data = section.data().unwrap();
    let address = thunk.address() as usize;
    let bytes = &data[address..address + 8];
    assert_eq!(bytes[0], 0xB8);
    assert!(bytes[1] <= 8);
    assert_eq!(&bytes[5..], &[0x41, 0xFF, 0xE7]);
}

#[test]
fn emits_elf_hello_object_for_linking() {
    let object = compile_linux(
        r#"
extern int puts(const char *);
int main(void) { return puts("hello from rcc"); }
"#,
    );
    let file = object::File::parse(&*object).unwrap();
    assert_eq!(file.format(), BinaryFormat::Elf);
    assert!(file.symbol_by_name("main").is_some());
    assert!(
        file.symbols()
            .any(|symbol| symbol.name().ok() == Some("puts"))
    );
    assert!(file.section_by_name(".eh_frame").is_some());
}

#[test]
fn emits_elf_objects_with_tls_and_atomic_accesses() {
    let object = compile_linux(
        r#"
_Thread_local int tls_value = 3;
_Atomic int counter;

int update(void) {
    tls_value += 1;
    counter++;
    return tls_value + counter;
}
"#,
    );
    let file = object::File::parse(&*object).unwrap();
    assert_eq!(file.format(), BinaryFormat::Elf);
    assert!(file.symbol_by_name("tls_value").is_some());
    assert!(file.section_by_name(".tdata").is_some() || file.section_by_name(".tbss").is_some());
    assert!(file.symbol_by_name("update").is_some());
}

#[test]
fn emits_elf_objects_with_dense_and_sparse_switches() {
    let object = compile_linux(
        r#"
int dense(int value) {
switch (value) {
case -2: return 1;
case -1: return 2;
case 0: return 3;
case 1: return 4;
case 2: return 5;
default: return -1;
}
}

int sparse(int value) {
switch (value) {
case 1: return 1;
case 1000: return 2;
case 1000000: return 3;
default: return -1;
}
}

int wide(long long value) {
switch (value) {
case 0: return 1;
case 1: return 2;
case 2: return 3;
case 3: return 4;
default: return 0;
}
}
"#,
    );
    let file = object::File::parse(&*object).unwrap();
    assert_eq!(file.format(), BinaryFormat::Elf);
    assert_eq!(file.architecture(), Architecture::X86_64);
    for name in ["dense", "sparse", "wide"] {
        assert!(file.symbol_by_name(name).is_some(), "missing {name}");
    }
    assert!(file.section_by_name(".eh_frame").is_some());
}

#[test]
fn emits_elf_objects_with_direct_label_table_dispatch() {
    let object = compile_linux(
        r#"
int dispatch(int index) {
static const void *const table[] = { &&first, &&second, &&third };
goto *table[index];
first: return 10;
second: return 20;
third: return 30;
}

int call_dispatch(int index) { return dispatch(index); }
"#,
    );
    let file = object::File::parse(&*object).unwrap();
    assert_eq!(file.format(), BinaryFormat::Elf);
    assert!(file.symbol_by_name("dispatch").is_some());
    let table = file
        .symbols()
        .find(|symbol| {
            symbol
                .name()
                .ok()
                .is_some_and(|name| name.contains("__rcc_static_dispatch_table"))
        })
        .expect("the static label table should be emitted");
    for section in file.sections() {
        for (_, relocation) in section.relocations() {
            if let object::RelocationTarget::Symbol(target) = relocation.target() {
                assert_ne!(
                    target,
                    table.index(),
                    "direct dispatch must not load the label table"
                );
            }
        }
    }
}

#[test]
fn emits_pic_elf_objects_with_pc_relative_eh_frame_relocations() {
    let object = compile_linux_pic(
        r#"
extern int external_value;
extern int external_function(int);
int global_value = 7;
int *global_pointer = &global_value;
int local_array[4];

int call_external(void) {
    return external_function(external_value);
}

int address_of_external(void) {
    return (int)(long)&external_value;
}

int *local_pointer(void) {
    return local_array;
}

int local_calls(int value) {
    return value > 0 ? call_external() + global_value : external_function(value);
}
"#,
    );
    let file = object::File::parse(&*object).unwrap();
    assert_eq!(file.format(), BinaryFormat::Elf);
    let text = file.section_by_name(".text").unwrap();
    let text_relocations: Vec<_> = text.relocations().collect();
    assert!(
        text_relocations
            .iter()
            .any(|(_, relocation)| relocation.kind() == object::RelocationKind::GotRelative),
        "PIC code must address globals through the GOT: {text_relocations:?}"
    );
    assert!(
        text_relocations
            .iter()
            .any(|(_, relocation)| relocation.kind() == object::RelocationKind::PltRelative),
        "PIC calls to external functions must use PLT relocations: {text_relocations:?}"
    );
    assert!(
        text_relocations
            .iter()
            .all(|(_, relocation)| relocation.kind() != object::RelocationKind::Absolute),
        "PIC text must not contain absolute relocations: {text_relocations:?}"
    );

    let eh_frame = file.section_by_name(".eh_frame").unwrap();
    let unwind_relocations: Vec<_> = eh_frame.relocations().collect();
    assert!(!unwind_relocations.is_empty());
    assert!(
        unwind_relocations.iter().all(|(_, relocation)| {
            relocation.kind() == object::RelocationKind::Relative && relocation.size() == 32
        }),
        "unwind addresses must be PC-relative: {unwind_relocations:?}"
    );
}

#[test]
fn emits_pic_elf_object_with_a_pie_entry_point() {
    let object = compile_linux_pic(
        r#"
int global_value = 3;
int main(void) {
    return global_value - 3;
}
"#,
    );
    let file = object::File::parse(&*object).unwrap();
    assert_eq!(file.format(), BinaryFormat::Elf);
    assert!(file.symbol_by_name("main").is_some());
    let text = file.section_by_name(".text").unwrap();
    assert!(text.relocations().all(|(_, relocation)| {
        relocation.kind() == object::RelocationKind::GotRelative
            || relocation.kind() == object::RelocationKind::PltRelative
            || relocation.kind() == object::RelocationKind::Relative
    }));
    let eh_frame = file.section_by_name(".eh_frame").unwrap();
    assert!(eh_frame.relocations().all(|(_, relocation)| {
        relocation.kind() == object::RelocationKind::Relative && relocation.size() == 32
    }));
}

#[test]
#[ignore = "requires a local Linux sysroot; set RCC_TEST_LINUX_SYSROOT and RCC_TEST_GCC_INCLUDE"]
fn compiles_linux_system_headers_when_a_fixture_is_configured() {
    let Some(include_paths) = fixture_include_paths() else {
        return;
    };
    let object = compile_linux_with_includes(
        r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <stddef.h>
#include <stdarg.h>
#include <limits.h>
#include <float.h>
#include <math.h>
#include <setjmp.h>
#include <sys/stat.h>

static jmp_buf jump_state;
int main(void) {
struct stat st;
int jumped = setjmp(jump_state);
if (jumped == 0) {
    if (stat(".", &st) != 0)
        return 2;
    longjmp(jump_state, 7);
}
printf("%d %.2f %g\n", (int)sizeof(size_t), 1.5, DBL_MAX);
return jumped == 7 ? 0 : 3;
}
"#,
        include_paths,
    );
    let file = object::File::parse(&*object).unwrap();
    assert_eq!(file.format(), BinaryFormat::Elf);
}

#[test]
fn recovers_call_parsed_as_parenthesized_pointer_declaration() {
    let object = compile_linux(
        r#"
typedef unsigned long size_t;

static int consume(int value) {
    return value;
}

int entry(int input) {
    int *pointer = &input;
    consume(*pointer);
    consume((int)(size_t)*pointer);
    return consume(input);
}
"#,
    );
    assert!(!object.is_empty());
}

#[test]
fn emits_elf_object_for_pretty_function_identifier() {
    let object = compile_linux(
        r#"
const char *pretty_name(void) {
    return __PRETTY_FUNCTION__;
}
"#,
    );
    let file = object::File::parse(&*object).unwrap();
    assert_eq!(file.format(), BinaryFormat::Elf);
    assert!(file.section_by_name(".text").is_some());
}

#[test]
#[ignore = "requires a local Linux sysroot and RCC_TEST_ZLIB_SRC"]
fn compiles_zlib_linux_sources_when_a_fixture_is_configured() {
    let Some(include_paths) = fixture_include_paths() else {
        return;
    };
    let Some(zlib_source) = std::env::var_os("RCC_TEST_ZLIB_SRC") else {
        return;
    };
    let zlib_source = PathBuf::from(zlib_source);
    let object_directory = std::env::var_os("RCC_TEST_ZLIB_OBJECT_DIR").map(PathBuf::from);
    let mut options = ParseOptions::default();
    options.include_dirs.push(zlib_source.clone());
    // configure writes this into zconf.h on Linux; gzlib.c then sees lseek and
    // SEEK_* through unistd.h.
    options
        .macro_ops
        .push(MacroOp::Define("HAVE_UNISTD_H=1".into()));

    let mut sources: Vec<_> = std::fs::read_dir(&zlib_source)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "c"))
        .collect();
    for name in ["example.c", "minigzip.c", "infcover.c"] {
        sources.push(zlib_source.join("test").join(name));
    }
    sources.sort();

    let mut failures = Vec::new();
    let mut compiled = 0;
    for source in &sources {
        match try_compile_linux_path(source, include_paths.clone(), &options) {
            Ok(object) => {
                let has_text = object::File::parse(&*object).is_ok_and(|file| {
                    file.section_by_name(".text")
                        .is_some_and(|section| section.size() > 0)
                });
                if !has_text {
                    failures.push(format!("{}: emitted no .text section", source.display()));
                    continue;
                }
                compiled += 1;
                if let Some(directory) = &object_directory {
                    std::fs::create_dir_all(directory).unwrap();
                    let name = source.file_stem().unwrap().to_os_string();
                    let output = directory.join(name).with_extension("o");
                    std::fs::write(output, object).unwrap();
                }
            }
            Err(error) => failures.push(format!("{}: {error}", source.display())),
        }
    }
    eprintln!(
        "compiled {compiled} of {} zlib Linux sources",
        sources.len()
    );
    assert!(
        failures.is_empty(),
        "{} zlib sources failed:\n{}",
        failures.len(),
        failures
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(compiled >= 18);
}

#[test]
#[ignore = "requires a local Linux sysroot and RCC_TEST_LUA_SRC"]
fn compiles_lua_linux_sources_when_a_fixture_is_configured() {
    let Some(include_paths) = fixture_include_paths() else {
        return;
    };
    let Some(lua_source) = std::env::var_os("RCC_TEST_LUA_SRC") else {
        return;
    };
    let lua_source = PathBuf::from(lua_source);
    let object_directory = std::env::var_os("RCC_TEST_LUA_OBJECT_DIR").map(PathBuf::from);
    let mut options = ParseOptions::default();
    options
        .macro_ops
        .push(MacroOp::Define("LUA_USE_LINUX".into()));

    let mut sources: Vec<_> = std::fs::read_dir(&lua_source)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "c"))
        .filter(|path| path.file_name().is_some_and(|name| name != "ltests.c"))
        .collect();
    sources.sort();
    let mut failures = Vec::new();
    let mut compiled = 0;
    for source in &sources {
        match try_compile_linux_path(source, include_paths.clone(), &options) {
            Ok(object) => {
                compiled += 1;
                if let Some(directory) = &object_directory {
                    std::fs::create_dir_all(directory).unwrap();
                    let name = source.file_stem().unwrap().to_os_string();
                    let output = directory.join(name).with_extension("o");
                    std::fs::write(output, object).unwrap();
                }
            }
            Err(error) => failures.push(format!("{}: {error}", source.display())),
        }
    }
    eprintln!("compiled {compiled} of {} Lua Linux sources", sources.len());
    assert!(
        failures.is_empty(),
        "{} Lua sources failed:\n{}",
        failures.len(),
        failures
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(compiled >= 30);
}
