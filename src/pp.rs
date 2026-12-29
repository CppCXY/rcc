use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use cpp_code_analysis::{OpenDocuments, RenderedUnit, Session, SessionFiles, WatchFilter};
use cpp_parser::{CppParser, CppSyntaxTree, CppTokenKind, Dialect, ParserConfig, features, lex};
use cpp_toolchain::{DiskFiles, PathInterner, SkipReason, Visit, directive, normalize_path};
use target_lexicon::{Architecture, Environment, OperatingSystem, Triple};

pub struct Frontend {
    pub tree: CppSyntaxTree,
    pub unit: RenderedUnit,
    pub clang: PathBuf,
    pub system_paths: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

impl Frontend {
    pub fn is_system_at(&self, offset: usize) -> bool {
        self.unit
            .file_at(offset)
            .is_some_and(|path| is_system_file(path, &self.system_paths))
    }

    pub fn error(&self, offset: usize, message: impl AsRef<str>) -> String {
        diagnostic(&self.unit, offset, message.as_ref())
    }
}

pub fn parse(input: &Path) -> Result<Frontend, String> {
    if !cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        return Err("only the x86-64 Windows MSVC ABI is supported at present".into());
    }

    let input = std::path::absolute(input)
        .map_err(|error| format!("cannot resolve {}: {error}", input.display()))?;
    let source = std::fs::read_to_string(&input)
        .map_err(|error| format!("cannot read {}: {error}", input.display()))?;
    let clang = find_clang()?;
    check_target(&clang)?;

    let workspace = tempfile::Builder::new()
        .prefix("rcc-")
        .tempdir()
        .map_err(|error| format!("cannot create temporary preprocessing workspace: {error}"))?;
    let compiler = clang
        .to_str()
        .ok_or_else(|| format!("compiler path is not Unicode: {}", clang.display()))?;
    let config = format!(
        "[compile]\ncompiler = {compiler:?}\nstandard = 'c17'\n\
         args = ['-D_NO_CRT_STDIO_INLINE=1']\nfuzzy_includes = false\n"
    );
    std::fs::write(workspace.path().join(".cppls.toml"), config)
        .map_err(|error| format!("cannot configure preprocessing workspace: {error}"))?;

    let mut session = Session::open(
        workspace.path(),
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(workspace.path()),
    );
    if let Some(problem) = session.project_config().errors().next() {
        return Err(format!(
            "invalid preprocessing configuration: {}",
            problem.message
        ));
    }
    let toolchain = session
        .toolchain()
        .ok_or_else(|| format!("could not discover toolchain for {}", clang.display()))?;
    let selected = toolchain
        .compiler
        .as_ref()
        .ok_or_else(|| "toolchain discovery found headers but no compiler".to_string())?;
    if normalize_path(selected, true) != normalize_path(&clang, true) {
        return Err(format!(
            "expected Clang {}, but toolchain discovery selected {}",
            clang.display(),
            selected.display()
        ));
    }
    if toolchain.dialect != Some(Dialect::ClangCl) {
        return Err(format!(
            "{} does not report the expected Clang/MSVC dialect",
            clang.display()
        ));
    }
    if toolchain.builtin_macros.is_empty() || toolchain.system_include_paths.is_empty() {
        return Err(format!(
            "could not discover C predefined macros and system headers from {}",
            clang.display()
        ));
    }
    let system_paths = toolchain.system_include_paths.clone();

    let mut walk_config = session.config().clone();
    let mut defines = toolchain.builtin_macros.clone();
    defines.extend(walk_config.defines);
    walk_config.defines = defines;
    let mut interner = PathInterner::new(true);
    let empty_tree = CppParser::parse("", ParserConfig::default());
    let graph = cpp_toolchain::walk(
        &source,
        &empty_tree,
        &input,
        &DiskFiles,
        &walk_config,
        &mut interner,
    );
    if let Some(missing) = graph.unresolved.first() {
        let file = interner.path(missing.from).unwrap_or(&input);
        return Err(format!(
            "{}: cannot resolve include {}",
            file.display(),
            missing.name
        ));
    }
    let mut visited = HashSet::new();
    if let Some(root) = interner.get(&input) {
        visited.insert(root);
    }
    for edge in &graph.edges {
        match edge.visit {
            Visit::Analysed if !visited.insert(edge.to) => {
                return Err(format!(
                    "repeated unguarded include {} is not supported",
                    edge.name
                ));
            }
            Visit::Skipped(SkipReason::Cycle | SkipReason::TooDeep) => {
                return Err(format!("cannot fully expand include {}", edge.name));
            }
            _ => {}
        }
    }

    session.add_project_files([input.clone()]);
    session.catch_up(&input);
    session.index_everything();
    let unit = session
        .render_the_unit(&input)
        .ok_or_else(|| format!("could not preprocess {}", input.display()))?;
    if unit.missing != 0 {
        return Err(format!(
            "preprocessing {} left {} unread file(s)",
            input.display(),
            unit.missing
        ));
    }

    let mut warnings = Vec::new();
    for message in &unit.messages {
        if message.fatal {
            return Err(format!(
                "{}: #error {}",
                message.file.display(),
                message.message
            ));
        }
        warnings.push(format!(
            "{}: #warning {}",
            message.file.display(),
            message.message
        ));
    }

    let parser_config = ParserConfig::default()
        .with_language(features::LanguageConfig::new().with_standard(features::Standard::C17))
        .with_dialect(Dialect::ClangCl);
    let lexer_config = parser_config.lexer_config();
    let (tokens, lexical_errors) = lex(&unit.text, &lexer_config);
    if let Some(error) = lexical_errors.first() {
        return Err(diagnostic(&unit, error.offsets().0, &error.message));
    }

    // cpp_toolchain retains pragma lines in its rendering. They are not parser input.
    let mut text = unit.text.as_bytes().to_vec();
    for item in directive::scan_directives(&unit.text, &tokens) {
        let start = item.range.start_offset;
        if item.directive.kind() != directive::DirectiveKind::Pragma {
            return Err(diagnostic(
                &unit,
                start,
                "unprocessed preprocessor directive",
            ));
        }
        let from_system = unit
            .file_at(start)
            .is_some_and(|path| is_system_file(path, &system_paths));
        let is_once = match &item.directive {
            directive::Directive::Pragma { tokens } => {
                let mut tokens = tokens
                    .iter()
                    .filter(|token| !cpp_toolchain::token::is_trivia(token.kind));
                tokens.next().is_some_and(|token| token.text() == "once") && tokens.next().is_none()
            }
            _ => false,
        };
        if !from_system && !is_once {
            return Err(diagnostic(&unit, start, "user pragmas are not supported"));
        }
        for byte in &mut text[start..item.range.end_offset()] {
            if *byte != b'\n' && *byte != b'\r' {
                *byte = b' ';
            }
        }
    }
    let text =
        String::from_utf8(text).map_err(|error| format!("invalid preprocessed UTF-8: {error}"))?;
    let (tokens, lexical_errors) = lex(&text, &lexer_config);
    if let Some(error) = lexical_errors.first() {
        return Err(diagnostic(&unit, error.offsets().0, &error.message));
    }
    if let Some(token) = tokens.iter().find(|token| token.kind == CppTokenKind::Hash) {
        return Err(diagnostic(
            &unit,
            token.range.start_offset,
            "unprocessed '#' token",
        ));
    }
    let tree = CppParser::parse(&text, parser_config);
    if let Some(error) = tree.get_errors().first() {
        return Err(diagnostic(&unit, error.offsets().0, &error.message));
    }
    if tree.unbalanced_events() != 0 {
        return Err("parser produced an unbalanced syntax tree".into());
    }

    Ok(Frontend {
        tree,
        unit,
        clang,
        system_paths,
        warnings,
    })
}

fn find_clang() -> Result<PathBuf, String> {
    if let Some(named) = std::env::var_os("RCC_CLANG") {
        return resolve_executable(&named)
            .ok_or_else(|| format!("RCC_CLANG does not name a usable executable: {named:?}"));
    }
    if let Some(path) = resolve_executable(OsStr::new("clang")) {
        return Ok(path);
    }
    for name in ["ProgramFiles", "ProgramW6432"] {
        if let Some(root) = std::env::var_os(name) {
            let candidate = PathBuf::from(root)
                .join("LLVM")
                .join("bin")
                .join("clang.exe");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    Err("Clang not found; install Clang or set RCC_CLANG to clang.exe".into())
}

fn resolve_executable(name: &OsStr) -> Option<PathBuf> {
    let path = PathBuf::from(name);
    if path.components().count() > 1 || path.is_absolute() {
        return path
            .is_file()
            .then(|| std::path::absolute(path).ok())
            .flatten();
    }
    let paths = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&paths) {
        let candidate = directory.join(&path);
        if candidate.is_file() {
            return std::path::absolute(candidate).ok();
        }
        if path.extension().is_none() {
            let candidate = directory.join(&path).with_extension("exe");
            if candidate.is_file() {
                return std::path::absolute(candidate).ok();
            }
        }
    }
    None
}

fn check_target(clang: &Path) -> Result<(), String> {
    let result = Command::new(clang)
        .arg("-dumpmachine")
        .output()
        .map_err(|error| format!("cannot run {}: {error}", clang.display()))?;
    if !result.status.success() {
        return Err(format!(
            "{} -dumpmachine failed: {}",
            clang.display(),
            String::from_utf8_lossy(&result.stderr).trim()
        ));
    }
    let target = std::str::from_utf8(&result.stdout)
        .map_err(|error| format!("invalid compiler target: {error}"))?
        .trim();
    let triple: Triple = target
        .parse()
        .map_err(|error| format!("invalid Clang target {target:?}: {error}"))?;
    if triple.architecture != Architecture::X86_64
        || triple.operating_system != OperatingSystem::Windows
        || triple.environment != Environment::Msvc
    {
        return Err(format!(
            "Clang target {target} is unsupported; expected x86_64-pc-windows-msvc"
        ));
    }
    Ok(())
}

fn is_system_file(path: &Path, directories: &[PathBuf]) -> bool {
    let path = normalize_path(path, true);
    directories.iter().any(|directory| {
        let directory = normalize_path(directory, true);
        path == directory
            || path
                .strip_prefix(&directory)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn diagnostic(unit: &RenderedUnit, offset: usize, message: &str) -> String {
    let Some((file, written)) = unit.written_at(offset) else {
        return format!("preprocessed:{offset}: {message}");
    };
    let Some(path) = unit.file_of(file) else {
        return format!("preprocessed:{offset}: {message}");
    };
    let Ok(source) = std::fs::read_to_string(path) else {
        return format!("{}: {message}", path.display());
    };
    let Some(prefix) = source.get(..written.start_offset) else {
        return format!("{}: {message}", path.display());
    };
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = prefix.rsplit('\n').next().map_or(1, |last| last.len() + 1);
    format!("{}:{line}:{column}: {message}", path.display())
}
