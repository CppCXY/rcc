mod codegen;
mod hir;
mod link;
mod lower;
mod pp;

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: rcc <source.c> [-o <output>] [-c]\n\
                     -c  emit a Windows x64 object file without linking\n\
                     RCC_CLANG may name the Clang executable";

struct Options {
    input: PathBuf,
    output: PathBuf,
    object_only: bool,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rcc: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let Some(options) = arguments()? else {
        println!("{USAGE}");
        return Ok(());
    };
    if let (Ok(input), Ok(output)) = (
        std::fs::canonicalize(&options.input),
        std::fs::canonicalize(&options.output),
    ) && input == output
    {
        return Err("input and output refer to the same file".into());
    }

    let frontend = pp::parse(&options.input)?;
    for warning in &frontend.warnings {
        eprintln!("{warning}");
    }
    let program = lower::lower(&frontend)?;
    let object = codegen::object(&frontend, &program)?;
    if options.object_only {
        std::fs::write(&options.output, object)
            .map_err(|error| format!("cannot write {}: {error}", options.output.display()))?;
    } else {
        let temporary = tempfile::Builder::new()
            .prefix("rcc-link-")
            .tempdir()
            .map_err(|error| format!("cannot create temporary link directory: {error}"))?;
        let path = temporary.path().join("unit.obj");
        std::fs::write(&path, object)
            .map_err(|error| format!("cannot write temporary object: {error}"))?;
        link::link_object(&frontend.clang, &path, &options.output)?;
    }
    Ok(())
}

fn arguments() -> Result<Option<Options>, String> {
    let mut args = std::env::args_os().skip(1);
    let mut input = None;
    let mut output = None;
    let mut object_only = false;
    let mut options = true;
    while let Some(arg) = args.next() {
        if options && (arg == OsStr::new("-h") || arg == OsStr::new("--help")) {
            return Ok(None);
        }
        if options && arg == OsStr::new("--") {
            options = false;
        } else if options && arg == OsStr::new("-c") {
            object_only = true;
        } else if options && arg == OsStr::new("-o") {
            if output.is_some() {
                return Err("output specified more than once".into());
            }
            output = Some(PathBuf::from(
                args.next()
                    .ok_or_else(|| "-o requires a path".to_string())?,
            ));
        } else if options && arg.to_string_lossy().starts_with('-') {
            return Err(format!("unknown option: {}", arg.to_string_lossy()));
        } else if input.replace(PathBuf::from(arg)).is_some() {
            return Err("only one source file is currently supported".into());
        }
    }
    let input = input.ok_or_else(|| USAGE.to_string())?;
    let output = match output {
        Some(output) => output,
        None if object_only => {
            let stem = input
                .file_stem()
                .ok_or_else(|| format!("invalid input path: {}", input.display()))?;
            let mut output = PathBuf::from(stem);
            output.set_extension("obj");
            output
        }
        None => PathBuf::from("a.exe"),
    };
    Ok(Some(Options {
        input,
        output,
        object_only,
    }))
}
