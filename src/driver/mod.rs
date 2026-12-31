//! GCC-style command-line driver.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::backend::{self, Backend, Options as BackendOptions, UnwindPolicy};
use crate::compiler_env::{self, CompilerEnvironment};
use crate::frontend::{self, CStandard, MacroOp, ParseOptions};
use crate::ir;
use crate::lower;
use crate::opt;
use crate::platform::{self, AbiKind, Platform};

const VERSION: &str = concat!(
    "rcc ",
    env!("CARGO_PKG_VERSION"),
    " (experimental C compiler)"
);

const USAGE: &str = "\
usage: rcc [options] file...

Modes:
  -E                 preprocess only, write to stdout or -o
  -S                 emit a disassembly listing
  -c                 compile and assemble sources, do not link
  -fsyntax-only      parse and type-check only
  -o <file>          write output to <file>
  -MD, -MMD          write a compiler-style dependency file
  -MF <file>         dependency file name
  -MT <target>       target name in the dependency file

Preprocessor and language:
  -I <dir>, -I<dir>            add an include directory
  -isystem <dir>               add a system include directory
  -D <name>[=<value>]          define a macro
  -U <name>                    undefine a macro
  -include <file>              force-include a header
  -std=<std>                   select C17 (default), C11, C99, C89 or C23
  -x c                         treat following inputs as C source
  -L <dir>, -l<name>           linker search path / library
  -Wl,<arg>                    pass an argument to the linker
  -shared, -pie, -static        produce a shared object, PIE, or static link
  -fPIC, -fPIE                  emit position-independent code on Linux
  -fno-pic, -fno-pie            disable automatic PIC for -shared/-pie
  -O0/-O1/-O2/-O3/-Os/-Oz/-Og  optimization level
  -g                            accepted (debug info is not emitted yet)
  -Wall/-Wextra/-Werror/-w      diagnostic policy
  -f<flag>                      accepted for GCC compatibility
  -m64                          target x86-64 (MSVC ABI on Windows, System V on Linux)
  -h, --help, --version

Environment:
  RCC_LINKER names the linker (link.exe/lld-link.exe on Windows, ld/ld.lld on
  Linux). RCC_DUMPBIN (Windows) or RCC_OBJDUMP (Linux) selects the -S
  disassembler. On Linux, RCC_SYSROOT and RCC_INCLUDE_PATH can point header
  and toolchain discovery at another root. Headers, startup objects and
  libraries are found by the platform layer; no C compiler is invoked.";
#[derive(Clone, Copy, PartialEq, Eq)]
enum InputKind {
    Source,
    Object,
}

struct Input {
    path: PathBuf,
    kind: InputKind,
}

#[derive(Default)]
struct Cli {
    inputs: Vec<Input>,
    output: Option<PathBuf>,
    preprocess_only: bool,
    compile_only: bool,
    assemble_only: bool,
    syntax_only: bool,
    pp_options: ParseOptions,
    backend_options: BackendOptions,
    link_args: Vec<String>,
    warnings_as_errors: bool,
    suppress_warnings: bool,
    help: bool,
    version: bool,
    requested_target: Option<String>,
    emit_dependencies: bool,
    dependency_file: Option<PathBuf>,
    dependency_target: Option<String>,
    /// Explicit `-fPIC`/`-fPIE` or `-fno-pic`/`-fno-pie` selection.
    pic: Option<bool>,
}

pub fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rcc: error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut cli = parse_arguments()?;
    if cli.help {
        println!("{USAGE}");
        return Ok(());
    }
    if cli.version {
        println!("{VERSION}");
        return Ok(());
    }
    if cli.inputs.is_empty() {
        return Err(USAGE.to_string());
    }
    if let Some(output) = &cli.output {
        for input in &cli.inputs {
            if let (Ok(input_path), Ok(output_path)) = (
                std::fs::canonicalize(&input.path),
                std::fs::canonicalize(output),
            ) && input_path == output_path
            {
                return Err("input and output refer to the same file".into());
            }
        }
    }
    let platform = platform::current()?;
    if let Some(target) = &cli.requested_target
        && !platform.supports_target(target)
    {
        return Err(format!(
            "target {target} is unsupported; this platform targets {}",
            platform.target().triple
        ));
    }
    let compiler = compiler_env::current();
    cli.backend_options.target = platform.target().triple.to_string();
    cli.backend_options.abi = platform.target().abi;
    cli.backend_options.unwind = UnwindPolicy::for_target(platform.target())?;
    let link_requests_pic = cli
        .link_args
        .iter()
        .any(|argument| argument == "-shared" || argument == "-pie");
    cli.backend_options.pic = matches!(platform.target().abi, AbiKind::SystemVX64)
        && cli.pic.unwrap_or(link_requests_pic);
    let sources: Vec<_> = cli
        .inputs
        .iter()
        .filter(|input| input.kind == InputKind::Source)
        .collect();
    let objects: Vec<_> = cli
        .inputs
        .iter()
        .filter(|input| input.kind == InputKind::Object)
        .collect();

    if cli.preprocess_only {
        return preprocess_only(&cli, &sources, platform.as_ref(), compiler.as_ref());
    }
    if cli
        .inputs
        .iter()
        .any(|input| input.kind == InputKind::Object)
        && (cli.compile_only || cli.assemble_only || cli.syntax_only)
    {
        return Err("linker inputs cannot be combined with -c, -S or -fsyntax-only".into());
    }
    if (cli.compile_only || cli.assemble_only || cli.syntax_only)
        && cli.output.is_some()
        && sources.len() > 1
    {
        return Err("cannot specify -o with multiple input files in this mode".into());
    }
    if sources.is_empty() && !cli.compile_only && !cli.assemble_only && !cli.syntax_only {
        return link_only(&cli, &objects, platform.as_ref());
    }

    let backend: Box<dyn Backend> = Box::new(backend::CraneliftBackend);
    if std::env::var_os("RCC_TRACE").is_some() {
        eprintln!(
            "rcc-trace: backend {} target {} platform {} compiler {}",
            backend.name(),
            platform.target().triple,
            platform.name(),
            compiler.name()
        );
    }
    let temporary = tempfile::Builder::new()
        .prefix("rcc-")
        .tempdir()
        .map_err(|error| format!("cannot create temporary directory: {error}"))?;
    let mut compiled_objects = Vec::new();
    for (index, input) in sources.iter().enumerate() {
        let (frontend, program) = analyze(&cli, &input.path, platform.as_ref(), compiler.as_ref())?;
        let object = backend.emit_object(&frontend, &program, &cli.backend_options)?;
        if cli.syntax_only {
            continue;
        }
        if cli.compile_only {
            let output = match &cli.output {
                Some(output) => output.clone(),
                None => default_compile_output(&input.path, platform.object_extension()),
            };
            write_output(&output, &object)?;
            if cli.emit_dependencies {
                let dependency_file = cli
                    .dependency_file
                    .clone()
                    .unwrap_or_else(|| output.with_extension("d"));
                let target = cli
                    .dependency_target
                    .clone()
                    .unwrap_or_else(|| output.to_string_lossy().into_owned());
                write_dependencies(&dependency_file, &target, &frontend.dependency_files())?;
            }
            continue;
        }
        if cli.assemble_only {
            let output = match &cli.output {
                Some(output) => output.clone(),
                None => default_compile_output(&input.path, "s"),
            };
            write_assembly(
                platform.as_ref(),
                &object,
                &output,
                &temporary
                    .path()
                    .join(format!("unit-{index}.{}", platform.object_extension())),
            )?;
            continue;
        }
        let object_path = temporary
            .path()
            .join(format!("unit-{index}.{}", platform.object_extension()));
        std::fs::write(&object_path, &object)
            .map_err(|error| format!("cannot write temporary object: {error}"))?;
        compiled_objects.push(object_path);
    }
    if cli.compile_only || cli.assemble_only || cli.syntax_only {
        return Ok(());
    }

    let mut link_inputs = compiled_objects;
    link_inputs.extend(objects.iter().map(|input| input.path.clone()));
    let output = cli
        .output
        .clone()
        .unwrap_or_else(|| PathBuf::from(platform.default_executable_name()));
    platform.link(&link_inputs, &output, &cli.link_args)
}

fn link_only(cli: &Cli, objects: &[&Input], platform: &dyn Platform) -> Result<(), String> {
    let output = cli
        .output
        .clone()
        .unwrap_or_else(|| PathBuf::from(platform.default_executable_name()));
    let inputs: Vec<_> = objects.iter().map(|input| input.path.clone()).collect();
    platform.link(&inputs, &output, &cli.link_args)
}

fn analyze(
    cli: &Cli,
    input: &Path,
    platform: &dyn Platform,
    compiler: &dyn CompilerEnvironment,
) -> Result<(frontend::Frontend, ir::Program), String> {
    let trace = std::env::var_os("RCC_TRACE").is_some();
    if trace {
        eprintln!("rcc-trace: parse");
    }
    let frontend = frontend::parse_with_options(input, &cli.pp_options, platform, compiler)?;
    if !cli.suppress_warnings {
        for warning in &frontend.warnings {
            eprintln!("{warning}");
        }
        if cli.warnings_as_errors && !frontend.warnings.is_empty() {
            return Err("warnings treated as errors".into());
        }
    }
    if trace {
        eprintln!("rcc-trace: lower");
    }
    let mut program = lower::lower(&frontend, platform)?;
    if cli.backend_options.opt_level != "none" {
        let inlined = opt::optimize(&mut program)?;
        if trace {
            eprintln!(
                "rcc-trace: inlined {inlined} calls; {} expressions, {} statements",
                program.exprs.len(),
                program.stmts.len()
            );
        }
    }
    if trace {
        eprintln!(
            "rcc-trace: lowered {} expressions, {} statements",
            program.exprs.len(),
            program.stmts.len()
        );
    }
    Ok((frontend, program))
}

fn preprocess_only(
    cli: &Cli,
    sources: &[&Input],
    platform: &dyn Platform,
    compiler: &dyn CompilerEnvironment,
) -> Result<(), String> {
    if sources.is_empty() {
        return Err("no C source files to preprocess".into());
    }
    if cli.output.is_some() && sources.len() > 1 {
        return Err("cannot specify -o with multiple input files when preprocessing".into());
    }
    let mut combined = String::new();
    for input in sources {
        let frontend =
            frontend::parse_with_options(&input.path, &cli.pp_options, platform, compiler)?;
        if !cli.suppress_warnings {
            for warning in &frontend.warnings {
                eprintln!("{warning}");
            }
        }
        if let Some(output) = &cli.output {
            write_output(output, frontend.text.as_bytes())?;
        } else {
            combined.push_str(&frontend.text);
            if !combined.ends_with('\n') {
                combined.push('\n');
            }
        }
    }
    if cli.output.is_none() {
        print!("{combined}");
    }
    Ok(())
}

fn default_compile_output(input: &Path, extension: &str) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|stem| stem.to_os_string())
        .unwrap_or_else(|| "output".into());
    PathBuf::from(stem).with_extension(extension)
}

fn write_output(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        return Err(format!(
            "output directory {} does not exist",
            parent.display()
        ));
    }
    std::fs::write(path, bytes).map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn dependency_path(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            ' ' | '#' => {
                escaped.push('\\');
                escaped.push(character);
            }
            '$' => escaped.push_str("$$"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn write_dependencies(path: &Path, target: &str, inputs: &[PathBuf]) -> Result<(), String> {
    let mut line = dependency_path(Path::new(target));
    line.push(':');
    let mut columns = line.len();
    for input in inputs {
        let escaped = dependency_path(input);
        if columns + escaped.len() + 1 > 100 {
            line.push_str(" \\\n ");
            columns = 1;
        }
        line.push(' ');
        line.push_str(&escaped);
        columns += escaped.len() + 1;
    }
    line.push('\n');
    write_output(path, line.as_bytes())
}

fn write_assembly(
    platform: &dyn Platform,
    object: &[u8],
    output: &Path,
    temporary_object: &Path,
) -> Result<(), String> {
    std::fs::write(temporary_object, object)
        .map_err(|error| format!("cannot write temporary object: {error}"))?;
    let listing = platform.disassemble(temporary_object)?;
    let mut text = format!(
        "; rcc disassembly listing generated from the rcc-emitted object\n; target: {}\n",
        platform.target().triple
    );
    text.push_str(&listing);
    write_output(output, text.as_bytes())
}

fn parse_arguments() -> Result<Cli, String> {
    let mut cli = Cli::default();
    let mut arguments = std::env::args_os().skip(1).peekable();
    let mut options = true;
    let mut forced_language: Option<InputKind> = None;

    while let Some(argument) = arguments.next() {
        let text = argument
            .to_str()
            .ok_or_else(|| format!("argument is not valid Unicode: {argument:?}"))?
            .to_string();
        if options && text == "--" {
            options = false;
            continue;
        }
        if options && text.starts_with('-') && text != "-" {
            match text.as_str() {
                "-h" | "--help" => cli.help = true,
                "--version" => cli.version = true,
                "-E" => cli.preprocess_only = true,
                "-c" => cli.compile_only = true,
                "-S" => cli.assemble_only = true,
                "-fsyntax-only" => cli.syntax_only = true,
                "-MD" | "-MMD" => cli.emit_dependencies = true,
                "-MF" => {
                    cli.dependency_file = Some(PathBuf::from(take_value(&mut arguments, "-MF")?));
                }
                "-MT" | "-MQ" => {
                    cli.dependency_target = Some(take_string(&mut arguments, &text)?);
                }
                "-o" => {
                    if cli.output.is_some() {
                        return Err("output specified more than once".into());
                    }
                    cli.output = Some(PathBuf::from(take_value(&mut arguments, "-o")?));
                }
                "-I" => cli
                    .pp_options
                    .include_dirs
                    .push(PathBuf::from(take_value(&mut arguments, "-I")?)),
                "-isystem" => cli
                    .pp_options
                    .system_include_dirs
                    .push(PathBuf::from(take_value(&mut arguments, "-isystem")?)),
                "-include" => cli
                    .pp_options
                    .forced_includes
                    .push(PathBuf::from(take_value(&mut arguments, "-include")?)),
                "-D" => {
                    let value = take_string(&mut arguments, "-D")?;
                    cli.pp_options.macro_ops.push(MacroOp::Define(value));
                }
                "-U" => {
                    let value = take_string(&mut arguments, "-U")?;
                    cli.pp_options.macro_ops.push(MacroOp::Undef(value));
                }
                "-x" => {
                    let language = take_string(&mut arguments, "-x")?;
                    forced_language = match language.as_str() {
                        "c" => Some(InputKind::Source),
                        "none" => None,
                        other => return Err(format!("unsupported language for -x: {other}")),
                    };
                }
                "-m64" => {}
                "-m32" => return Err("32-bit targets are not supported".into()),
                "-pthread" => {}
                "-v" | "--verbose" => {}
                "-static" | "-shared" => cli.link_args.push(text.clone()),
                "-pie" => cli.link_args.push(text.clone()),
                "-no-pie" => {}
                "-fPIC" | "-fpic" | "-fPIE" | "-fpie" => cli.pic = Some(true),
                "-fno-PIC" | "-fno-pic" | "-fno-PIE" | "-fno-pie" => cli.pic = Some(false),
                "-w" => cli.suppress_warnings = true,
                "-Werror" | "-Werror=all" => cli.warnings_as_errors = true,
                "-Werror=cpp" => cli.warnings_as_errors = true,
                "-O" | "-O1" | "-O2" | "-O3" | "-Og" | "-Ofast" => {
                    cli.backend_options.opt_level = "speed".into();
                }
                "-O0" => cli.backend_options.opt_level = "none".into(),
                "-Os" | "-Oz" => cli.backend_options.opt_level = "speed_and_size".into(),
                "-Xlinker" => {
                    cli.link_args.push("-Xlinker".into());
                    cli.link_args.push(take_string(&mut arguments, "-Xlinker")?);
                }
                "-l" => {
                    cli.link_args.push("-l".into());
                    cli.link_args.push(take_string(&mut arguments, "-l")?);
                }
                "-L" => {
                    cli.link_args.push("-L".into());
                    cli.link_args.push(take_string(&mut arguments, "-L")?);
                }
                _ => {
                    if let Some(rest) = text.strip_prefix("-o")
                        && !rest.is_empty()
                    {
                        if cli.output.is_some() {
                            return Err("output specified more than once".into());
                        }
                        cli.output = Some(PathBuf::from(rest));
                        continue;
                    }
                    if let Some(rest) = text.strip_prefix("-I")
                        && !rest.is_empty()
                    {
                        cli.pp_options.include_dirs.push(PathBuf::from(rest));
                        continue;
                    }
                    if let Some(rest) = text.strip_prefix("-D")
                        && !rest.is_empty()
                    {
                        cli.pp_options
                            .macro_ops
                            .push(MacroOp::Define(rest.to_string()));
                        continue;
                    }
                    if let Some(rest) = text.strip_prefix("-U")
                        && !rest.is_empty()
                    {
                        cli.pp_options
                            .macro_ops
                            .push(MacroOp::Undef(rest.to_string()));
                        continue;
                    }
                    if let Some(rest) = text.strip_prefix("-std=") {
                        cli.pp_options.standard = CStandard::parse(rest)
                            .ok_or_else(|| format!("unsupported C standard: {rest}"))?;
                        continue;
                    }
                    if let Some(rest) = text.strip_prefix("-l")
                        && !rest.is_empty()
                    {
                        cli.link_args.push(format!("-l{rest}"));
                        continue;
                    }
                    if let Some(rest) = text.strip_prefix("-L")
                        && !rest.is_empty()
                    {
                        cli.link_args.push(format!("-L{rest}"));
                        continue;
                    }
                    if text.starts_with("-Wl,") {
                        cli.link_args.push(text.clone());
                        continue;
                    }
                    if text.starts_with("-W") {
                        if text.starts_with("-Werror") {
                            cli.warnings_as_errors = true;
                        }
                        continue;
                    }
                    if text.starts_with("-g") {
                        continue;
                    }
                    if text.starts_with("-f") {
                        // GCC compatibility switches that do not change the
                        // supported object model. Unknown -f flags are accepted so
                        // build systems can pass their usual spellings.
                        continue;
                    }
                    if let Some(target) = text.strip_prefix("--target=") {
                        if cli.requested_target.is_some() {
                            return Err("target specified more than once".into());
                        }
                        cli.requested_target = Some(target.to_string());
                        continue;
                    }
                    return Err(format!("unsupported option: {text}"));
                }
            }
            if let Some(rest) = text.strip_prefix("-std=") {
                cli.pp_options.standard = CStandard::parse(rest)
                    .ok_or_else(|| format!("unsupported C standard: {rest}"))?;
            }
            continue;
        }

        let path = PathBuf::from(&text);
        let kind = forced_language.unwrap_or_else(|| classify_input(&path));
        cli.inputs.push(Input { path, kind });
    }
    if cli.inputs.iter().any(|input| input.path == Path::new("-")) {
        return Err("reading source from standard input is not supported".into());
    }
    Ok(cli)
}

fn classify_input(path: &Path) -> InputKind {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match extension.as_str() {
        "c" | "i" | "h" => InputKind::Source,
        _ => InputKind::Object,
    }
}

fn take_value(
    arguments: &mut impl Iterator<Item = std::ffi::OsString>,
    option: &str,
) -> Result<std::ffi::OsString, String> {
    arguments
        .next()
        .ok_or_else(|| format!("{option} requires an argument"))
}

fn take_string(
    arguments: &mut impl Iterator<Item = std::ffi::OsString>,
    option: &str,
) -> Result<String, String> {
    take_value(arguments, option)?
        .into_string()
        .map_err(|value| format!("{option} argument is not valid Unicode: {value:?}"))
}
