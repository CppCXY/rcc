use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use cpp_parser::{
    CppParser, CppSyntaxTree, CppTokenData, CppTokenKind, Dialect, LexerConfig, ParserConfig,
    features, lex,
};
use cpp_toolchain::{
    Branch, CompilerFeatureProbe, Directive, DirectiveKind, FeatureProbe, Include, IncludeForm,
    Lookup, MacroTable, MacroValues, ProbeLanguage, Value,
    cooked::{CookingState, cook_with_search_and_state_and_features, split_a_header_operand},
    expand::Origin,
    token::is_trivia,
};
use target_lexicon::{Architecture, Environment, OperatingSystem, Triple};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CStandard {
    C89,
    C99,
    C11,
    C17,
    C23,
}

impl CStandard {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.strip_prefix("gnu").unwrap_or(text);
        let text = match text {
            "c90" | "iso9899:1990" => "c89",
            "iso9899:1999" => "c99",
            "iso9899:2011" => "c11",
            "c18" | "iso9899:2017" | "iso9899:2018" => "c17",
            "c2x" | "iso9899:2024" => "c23",
            other => other,
        };
        match text {
            "c89" => Some(Self::C89),
            "c99" => Some(Self::C99),
            "c11" => Some(Self::C11),
            "c17" => Some(Self::C17),
            "c23" => Some(Self::C23),
            _ => None,
        }
    }

    pub fn spelling(self) -> &'static str {
        match self {
            Self::C89 => "c89",
            Self::C99 => "c99",
            Self::C11 => "c11",
            Self::C17 => "c17",
            Self::C23 => "c23",
        }
    }

    fn features(self) -> features::Standard {
        match self {
            Self::C89 => features::Standard::C89,
            Self::C99 => features::Standard::C99,
            Self::C11 => features::Standard::C11,
            Self::C17 => features::Standard::C17,
            Self::C23 => features::Standard::C23,
        }
    }
}

#[derive(Clone, Debug)]
pub enum MacroOp {
    Define(String),
    Undef(String),
}

#[derive(Clone, Debug)]
pub struct ParseOptions {
    pub include_dirs: Vec<PathBuf>,
    pub system_include_dirs: Vec<PathBuf>,
    /// `-D` and `-U` in command-line order.
    pub macro_ops: Vec<MacroOp>,
    pub forced_includes: Vec<PathBuf>,
    pub standard: CStandard,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            include_dirs: Vec::new(),
            system_include_dirs: Vec::new(),
            macro_ops: Vec::new(),
            forced_includes: Vec::new(),
            standard: CStandard::C17,
        }
    }
}

#[derive(Clone)]
struct FileInfo {
    path: PathBuf,
    is_system: bool,
}

#[derive(Clone, Copy)]
struct UnitSpan {
    cooked_start: usize,
    cooked_end: usize,
    written_start: usize,
    file: u32,
}

pub struct Frontend {
    pub tree: CppSyntaxTree,
    pub text: String,
    pub clang: PathBuf,
    pub warnings: Vec<String>,
    files: Vec<FileInfo>,
    spans: Vec<UnitSpan>,
}

impl Frontend {
    fn span_at(&self, offset: usize) -> Option<UnitSpan> {
        let index = self.spans.partition_point(|span| span.cooked_start <= offset);
        self.spans
            .get(index.saturating_sub(1))
            .copied()
            .filter(|span| offset <= span.cooked_end)
            .or_else(|| self.spans.get(index).copied())
    }

    pub fn is_system_at(&self, offset: usize) -> bool {
        self.span_at(offset)
            .and_then(|span| self.files.get(span.file as usize))
            .is_some_and(|file| file.is_system)
    }

    pub fn error(&self, offset: usize, message: impl AsRef<str>) -> String {
        let Some(span) = self.span_at(offset) else {
            return format!("preprocessed:{offset}: {}", message.as_ref());
        };
        let Some(file) = self.files.get(span.file as usize) else {
            return format!("preprocessed:{offset}: {}", message.as_ref());
        };
        let source = std::fs::read_to_string(&file.path).unwrap_or_default();
        format!(
            "{}: {}",
            location(&file.path, &source, span.written_start),
            message.as_ref()
        )
    }
}

#[allow(dead_code)]
pub fn parse(input: &Path) -> Result<Frontend, String> {
    parse_with_options(input, &ParseOptions::default())
}

pub fn parse_with_options(input: &Path, options: &ParseOptions) -> Result<Frontend, String> {
    if !cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        return Err("only the x86-64 Windows MSVC ABI is supported at present".into());
    }

    let input = std::path::absolute(input)
        .map_err(|error| format!("cannot resolve {}: {error}", input.display()))?;
    let clang = find_clang()?;
    check_target(&clang)?;

    let include_flags = build_include_flags(options)?;
    let discovery = discover_toolchain(&clang, options, &include_flags)?;
    let mut user_dirs = HashSet::new();
    for directory in &options.include_dirs {
        let directory = std::path::absolute(directory).map_err(|error| {
            format!("cannot resolve include directory {}: {error}", directory.display())
        })?;
        user_dirs.insert(path_key(&directory));
    }
    let mut search = Vec::new();
    let mut seen_search = HashSet::new();
    for directory in &discovery.system_include_paths {
        let absolute = std::path::absolute(directory).unwrap_or_else(|_| directory.clone());
        let key = path_key(&absolute);
        if !seen_search.insert(key) {
            continue;
        }
        search.push(SearchDir {
            path: directory.clone(),
            is_system: !user_dirs.contains(&path_key(directory)),
        });
    }
    let system_only_paths: Vec<PathBuf> = search
        .iter()
        .filter(|directory| directory.is_system)
        .map(|directory| directory.path.clone())
        .collect();
    let mut seed_source = String::new();
    for line in discovery.builtin_lines {
        seed_source.push_str(&line);
        seed_source.push('\n');
    }
    seed_source.push_str("#define _NO_CRT_STDIO_INLINE 1\n");
    for operation in &options.macro_ops {
        match operation {
            MacroOp::Define(definition) => {
                seed_source.push_str(&define_line(definition));
                seed_source.push('\n');
            }
            MacroOp::Undef(name) => {
                seed_source.push_str(&format!("#undef {name}\n"));
            }
        }
    }
    let (seed_tokens, _) = lex(&seed_source, &LexerConfig::default());
    let mut state = CookingState::default();
    for spanned in cpp_toolchain::scan_directives(&seed_source, &seed_tokens) {
        match &spanned.directive {
            Directive::Define(define) => {
                if let Some(definition) = &define.macro_def {
                    state
                        .macros
                        .define_shared_at(Arc::new(definition.clone()), 0);
                }
            }
            Directive::Undef { name: Some(name) } => state.macros.undefine(name, 0),
            _ => {}
        }
    }

    let features = CompilerFeatureProbe::new(
        clang.clone(),
        Arc::new(cpp_toolchain::DiskCommands),
        ProbeLanguage::C,
        Some(options.standard.spelling().to_string()),
    );
    let mut preprocessor = Preprocessor {
        search,
        system_paths: system_only_paths,
        state,
        features,
        files: Vec::new(),
        file_ids: HashMap::new(),
        sources: HashMap::new(),
        text: String::new(),
        spans: Vec::new(),
        previous_source_end: None,
        once_files: HashSet::new(),
        stack: Vec::new(),
        warnings: Vec::new(),
    };

    for forced in &options.forced_includes {
        let forced = std::path::absolute(forced)
            .map_err(|error| format!("cannot resolve {}: {error}", forced.display()))?;
        if !forced.is_file() {
            return Err(format!("forced include {} does not exist", forced.display()));
        }
        let is_system = preprocessor.is_under_system_dir(&forced);
        preprocessor.process_file(&forced, None, is_system)?;
    }
    let root_is_system = preprocessor.is_under_system_dir(&input);
    preprocessor.process_file(&input, None, root_is_system)?;

    let mut text = preprocessor.text;
    let parser_config = ParserConfig::default()
        .with_language(features::LanguageConfig::new().with_standard(options.standard.features()))
        .with_dialect(Dialect::ClangCl);
    let lexer_config = parser_config.lexer_config();

    // `_Pragma` and a few vendor pragmas can survive as text. Strip pragma lines and reject
    // any other directive, which would mean the preprocessor left work undone.
    let (tokens, errors) = lex(&text, &lexer_config);
    if let Some(error) = errors.first() {
        return Err(diagnostic(
            &preprocessor.files,
            &preprocessor.spans,
            error.offsets().0,
            &error.message,
        ));
    }
    for item in cpp_toolchain::scan_directives(&text, &tokens) {
        if item.directive.kind() != DirectiveKind::Pragma {
            return Err(diagnostic(
                &preprocessor.files,
                &preprocessor.spans,
                item.line.start_offset,
                "unprocessed preprocessor directive",
            ));
        }
        // SAFETY: only ASCII whitespace bytes are replaced; the UTF-8 code-unit
        // structure of the string is therefore preserved.
        unsafe {
            for byte in &mut text.as_bytes_mut()[item.range.start_offset..item.range.end_offset()] {
                if *byte != b'\n' && *byte != b'\r' {
                    *byte = b' ';
                }
            }
        }
    }
    let (tokens, errors) = lex(&text, &lexer_config);
    if let Some(error) = errors.first() {
        return Err(diagnostic(
            &preprocessor.files,
            &preprocessor.spans,
            error.offsets().0,
            &error.message,
        ));
    }
    if let Some(token) = tokens.iter().find(|token| token.kind == CppTokenKind::Hash) {
        return Err(diagnostic(
            &preprocessor.files,
            &preprocessor.spans,
            token.range.start_offset,
            "unprocessed '#' token",
        ));
    }
    let tree = CppParser::parse(&text, parser_config);
    if let Some(error) = tree.get_errors().first() {
        return Err(diagnostic(
            &preprocessor.files,
            &preprocessor.spans,
            error.offsets().0,
            &error.message,
        ));
    }
    if tree.unbalanced_events() != 0 {
        return Err("parser produced an unbalanced syntax tree".into());
    }

    Ok(Frontend {
        tree,
        text,
        clang,
        warnings: preprocessor.warnings,
        files: preprocessor.files,
        spans: preprocessor.spans,
    })
}

fn define_line(definition: &str) -> String {
    match definition.split_once('=') {
        Some((name, value)) => format!("#define {name} {value}"),
        None if definition.contains('(') => format!("#define {definition}"),
        None => format!("#define {definition} 1"),
    }
}

struct SearchDir {
    path: PathBuf,
    is_system: bool,
}

struct ResolvedInclude {
    path: PathBuf,
    origin: Option<usize>,
    is_system: bool,
}

struct EvalMacros<'a> {
    table: &'a MacroTable,
    features: &'a CompilerFeatureProbe,
    search: &'a [SearchDir],
    directory: &'a Path,
}

impl MacroValues for EvalMacros<'_> {
    fn lookup(&self, name: &str) -> Lookup<'_> {
        self.table
            .get(name)
            .map_or(Lookup::Undefined, Lookup::Defined)
    }

    fn builtin_operator(&self, name: &str, operand: &str) -> Option<Value> {
        match name {
            "__has_include" | "__has_include_next" => {
                let (target, quoted) = split_a_header_operand(operand)?;
                let found = find_include(
                    self.search,
                    target,
                    quoted,
                    self.directory,
                    false,
                    None,
                    false,
                )
                .is_some();
                Some(Value::Known(i128::from(found)))
            }
            _ => self.features.answer(name, operand).map(Value::Known),
        }
    }
}

struct IfFrame {
    parent_active: bool,
    any_taken: bool,
    active: bool,
}

struct Preprocessor {
    search: Vec<SearchDir>,
    system_paths: Vec<PathBuf>,
    state: CookingState,
    features: CompilerFeatureProbe,
    files: Vec<FileInfo>,
    file_ids: HashMap<String, u32>,
    sources: HashMap<PathBuf, String>,
    text: String,
    spans: Vec<UnitSpan>,
    previous_source_end: Option<(u32, usize)>,
    once_files: HashSet<PathBuf>,
    stack: Vec<PathBuf>,
    warnings: Vec<String>,
}

impl Preprocessor {
    fn is_under_system_dir(&self, path: &Path) -> bool {
        let key = path_key(path);
        self.system_paths.iter().any(|directory| {
            let directory = path_key(directory);
            key == directory || key.starts_with(&format!("{directory}\\"))
        })
    }

    fn intern_file(&mut self, path: &Path, is_system: bool) -> u32 {
        let key = path_key(path);
        if let Some(id) = self.file_ids.get(&key) {
            return *id;
        }
        let id = self.files.len() as u32;
        self.files.push(FileInfo {
            path: path.to_path_buf(),
            is_system,
        });
        self.file_ids.insert(key, id);
        id
    }

    fn read_source(&mut self, path: &Path) -> Result<String, String> {
        if let Some(source) = self.sources.get(path) {
            return Ok(source.clone());
        }
        let mut source = std::fs::read_to_string(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if source.starts_with('\u{feff}') {
            source.remove(0);
        }
        self.sources.insert(path.to_path_buf(), source.clone());
        Ok(source)
    }

    fn process_file(
        &mut self,
        path: &Path,
        origin: Option<usize>,
        is_system: bool,
    ) -> Result<(), String> {
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if self.once_files.contains(&canonical) {
            return Ok(());
        }
        if self.stack.iter().any(|active| active == &canonical) {
            return Err(format!("include cycle involving {}", canonical.display()));
        }
        if self.stack.len() >= 160 {
            return Err(format!("include nesting is too deep at {}", canonical.display()));
        }
        self.stack.push(canonical.clone());
        let result = self.process_file_inner(&canonical, origin, is_system);
        self.stack.pop();
        result
    }

    fn process_file_inner(
        &mut self,
        path: &Path,
        origin: Option<usize>,
        is_system: bool,
    ) -> Result<(), String> {
        let source = self.read_source(path)?;
        let file_id = self.intern_file(path, is_system);
        let directory = path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
        let (tokens, _) = lex(&source, &LexerConfig::default());
        let directives = cpp_toolchain::scan_directives(&source, &tokens);
        let mut frames: Vec<IfFrame> = Vec::new();

        // Walk the file in segments. `run_start` is the first token not yet cooked or skipped.
        let mut run_start = 0usize;
        for spanned in &directives {
            let line = spanned.line;
            let run_end = first_token_at_or_after(&tokens, run_start, line.start_offset);
            if frame_active(&frames) && run_end > run_start {
                self.cook_run(path, &source, &directory, file_id, &tokens[run_start..run_end])?;
            }
            let active = frame_active(&frames);
            match &spanned.directive {
                Directive::Conditional { kind, condition } => {
                    self.conditional(*kind, condition, None, line, &mut frames, &directory, origin);
                }
                Directive::Ifdef { kind, name } => {
                    self.conditional(*kind, &[], Some(name.clone()), line, &mut frames, &directory, origin);
                }
                Directive::Marker { kind } => {
                    self.conditional(*kind, &[], None, line, &mut frames, &directory, origin);
                }
                Directive::Define(define) => {
                    if active {
                        if let Some(definition) = &define.macro_def {
                            self.state
                                .macros
                                .define_shared_at(Arc::new(definition.clone()), 0);
                        }
                    }
                }
                Directive::Undef { name: Some(name) } => {
                    if active {
                        self.state.macros.undefine(name, 0);
                    }
                }
                Directive::Undef { name: None } => {}
                Directive::Include(include) => {
                    if active {
                        self.include(include, path, &directory, origin, line, &source)?;
                    }
                }
                Directive::Diagnostic { kind, message } => {
                    if active {
                        let position = location(path, &source, line.start_offset);
                        if *kind == DirectiveKind::Error {
                            return Err(format!("{position}: #error {message}"));
                        }
                        self.warnings.push(format!("{position}: #warning {message}"));
                    }
                }
                Directive::Pragma { tokens } => {
                    if active {
                        let significant: Vec<_> = tokens
                            .iter()
                            .filter(|token| !is_trivia(token.kind))
                            .map(|token| token.text())
                            .collect();
                        if significant.as_slice() == ["once"] {
                            self.once_files.insert(path.to_path_buf());
                        }
                    }
                }
                Directive::Line { .. } | Directive::Null | Directive::Other { .. } => {}
            }
            run_start = first_token_at_or_after(&tokens, run_start, line.end_offset());
        }
        if frame_active(&frames) && run_start < tokens.len() {
            self.cook_run(path, &source, &directory, file_id, &tokens[run_start..])?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn conditional(
        &mut self,
        kind: DirectiveKind,
        tokens: &[cpp_toolchain::Token],
        name: Option<Box<str>>,
        range: cpp_parser::SourceRange,
        frames: &mut Vec<IfFrame>,
        directory: &Path,
        origin: Option<usize>,
    ) {
        let _ = origin;
        let parent_active = frame_active(frames);
        match kind {
            DirectiveKind::If | DirectiveKind::Ifdef | DirectiveKind::Ifndef => {
                let condition = if parent_active {
                    self.evaluate_condition(kind, tokens.to_vec(), name, range, directory)
                } else {
                    false
                };
                frames.push(IfFrame {
                    parent_active,
                    any_taken: condition,
                    active: condition,
                });
            }
            DirectiveKind::Elif => {
                if let Some(top) = frames.last_mut() {
                    let condition = if top.parent_active && !top.any_taken {
                        self.evaluate_condition(kind, tokens.to_vec(), name, range, directory)
                    } else {
                        false
                    };
                    top.active = condition;
                    top.any_taken |= condition;
                }
            }
            DirectiveKind::Else => {
                if let Some(top) = frames.last_mut() {
                    top.active = top.parent_active && !top.any_taken;
                    top.any_taken |= top.active;
                }
            }
            DirectiveKind::Endif => {
                frames.pop();
            }
            _ => {}
        }
    }

    fn evaluate_condition(
        &self,
        kind: DirectiveKind,
        tokens: Vec<cpp_toolchain::Token>,
        name: Option<Box<str>>,
        range: cpp_parser::SourceRange,
        directory: &Path,
    ) -> bool {
        let branch = Branch::new(kind, tokens, name, range);
        let evaluator = EvalMacros {
            table: &self.state.macros,
            features: &self.features,
            search: &self.search,
            directory,
        };
        branch.holds(&evaluator).unwrap_or(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn include(
        &mut self,
        include: &Include,
        current_file: &Path,
        directory: &Path,
        current_origin: Option<usize>,
        line: cpp_parser::SourceRange,
        source: &str,
    ) -> Result<(), String> {
        let (target, quoted) = match include.form {
            IncludeForm::Quote => (include.target.to_string(), true),
            IncludeForm::Angle => (include.target.to_string(), false),
            IncludeForm::Macro => {
                let Some((target, quoted)) = self.expand_include_target(&include.target, directory)
                else {
                    return Err(format!(
                        "{}: cannot expand include target {}",
                        location(current_file, source, line.start_offset),
                        include.target
                    ));
                };
                (target, quoted)
            }
        };
        let resolved = find_include(
            &self.search,
            &target,
            quoted,
            directory,
            include.is_next,
            current_origin,
            self.is_under_system_dir(current_file),
        )
        .ok_or_else(|| {
            format!(
                "{}: cannot resolve include {target}",
                location(current_file, source, line.start_offset)
            )
        })?;
        self.process_file(&resolved.path, resolved.origin, resolved.is_system)
    }

    fn expand_include_target(&self, spelling: &str, directory: &Path) -> Option<(String, bool)> {
        let definition = self.state.macros.get(spelling)?;
        let evaluator = EvalMacros {
            table: &self.state.macros,
            features: &self.features,
            search: &self.search,
            directory,
        };
        let expanded = cpp_toolchain::expand(&definition.body.tokens, &evaluator);
        let text: String = expanded
            .tokens
            .iter()
            .map(|token| token.text())
            .collect();
        let (target, quoted) = split_a_header_operand(&text)?;
        Some((target.to_string(), quoted))
    }

    fn cook_run(
        &mut self,
        path: &Path,
        source: &str,
        directory: &Path,
        file_id: u32,
        tokens: &[CppTokenData],
    ) -> Result<(), String> {
        if tokens.is_empty() {
            return Ok(());
        }
        let empty = MacroTable::new();
        let cooked = cook_with_search_and_state_and_features(
            source,
            tokens,
            &empty,
            &mut self.state,
            None,
            directory,
            Some(path),
            Some(&self.features),
        );
        if cooked.exhausted {
            return Err(format!(
                "{}: macro expansion limit exceeded",
                path.display()
            ));
        }
        for token in &cooked.tokens {
            let written = token.diagnostic_range();
            let is_source = matches!(token.origin, Origin::Source);
            let adjacent = is_source
                && self.previous_source_end == Some((file_id, written.start_offset));
            let spelling = token.text();
            if spelling.is_empty() {
                continue;
            }
            if !self.text.is_empty() && !adjacent {
                self.text.push(' ');
            }
            let start = self.text.len();
            self.text.push_str(spelling);
            let end = self.text.len();
            self.spans.push(UnitSpan {
                cooked_start: start,
                cooked_end: end,
                written_start: written.start_offset,
                file: file_id,
            });
            self.previous_source_end = is_source.then_some((file_id, written.end_offset()));
        }
        Ok(())
    }
}

fn first_token_at_or_after(tokens: &[CppTokenData], from: usize, offset: usize) -> usize {
    let mut index = from;
    while index < tokens.len() && tokens[index].range.start_offset < offset {
        index += 1;
    }
    index
}

fn frame_active(frames: &[IfFrame]) -> bool {
    frames.last().is_none_or(|frame| frame.active)
}

fn location(path: &Path, source: &str, offset: usize) -> String {
    let offset = offset.min(source.len());
    let prefix = &source[..offset];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = prefix.rsplit('\n').next().map_or(1, |last| last.len() + 1);
    format!("{}:{line}:{column}", path.display())
}

fn path_key(path: &Path) -> String {
    let normalized = cpp_toolchain::normalize_path(path, true);
    normalized.replace('/', "\\").to_ascii_lowercase()
}

fn find_include(
    search: &[SearchDir],
    target: &str,
    quoted: bool,
    directory: &Path,
    include_next: bool,
    current_origin: Option<usize>,
    current_is_system: bool,
) -> Option<ResolvedInclude> {
    let target_path = Path::new(target);
    if target_path.is_absolute() {
        return target_path.is_file().then(|| ResolvedInclude {
            path: target_path.to_path_buf(),
            origin: None,
            is_system: current_is_system,
        });
    }
    if quoted && !include_next {
        let candidate = directory.join(target_path);
        if candidate.is_file() {
            return Some(ResolvedInclude {
                path: candidate,
                origin: current_origin,
                is_system: current_is_system,
            });
        }
    }
    let start = if include_next {
        current_origin.map_or(0, |origin| origin + 1)
    } else {
        0
    };
    for (index, dir) in search.iter().enumerate().skip(start) {
        let candidate = dir.path.join(target_path);
        if candidate.is_file() {
            return Some(ResolvedInclude {
                path: candidate,
                origin: Some(index),
                is_system: dir.is_system,
            });
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn diagnostic(
    files: &[FileInfo],
    spans: &[UnitSpan],
    offset: usize,
    message: &str,
) -> String {
    let index = spans.partition_point(|span| span.cooked_start <= offset);
    let span = spans
        .get(index.saturating_sub(1))
        .copied()
        .filter(|span| offset <= span.cooked_end)
        .or_else(|| spans.get(index).copied());
    let Some(span) = span else {
        return format!("preprocessed:{offset}: {message}");
    };
    let Some(file) = files.get(span.file as usize) else {
        return format!("preprocessed:{offset}: {message}");
    };
    let source = std::fs::read_to_string(&file.path).unwrap_or_default();
    format!(
        "{}: {message}",
        location(&file.path, &source, span.written_start)
    )
}

struct Discovery {
    system_include_paths: Vec<PathBuf>,
    builtin_lines: Vec<String>,
}

fn build_include_flags(options: &ParseOptions) -> Result<Vec<String>, String> {
    let mut flags = Vec::new();
    for directory in &options.include_dirs {
        let directory = std::path::absolute(directory).map_err(|error| {
            format!("cannot resolve include directory {}: {error}", directory.display())
        })?;
        flags.push(format!("-I{}", directory.display()));
    }
    for directory in &options.system_include_dirs {
        let directory = std::path::absolute(directory).map_err(|error| {
            format!("cannot resolve include directory {}: {error}", directory.display())
        })?;
        flags.push("-isystem".to_string());
        flags.push(directory.display().to_string());
    }
    Ok(flags)
}

fn discover_toolchain(
    clang: &Path,
    options: &ParseOptions,
    include_flags: &[String],
) -> Result<Discovery, String> {
    let mut command = Command::new(clang);
    command
        .arg("-dM")
        .arg("-E")
        .arg("-v")
        .arg("-x")
        .arg("c")
        .arg(format!("-std={}", options.standard.spelling()))
        .args(include_flags)
        .arg("-")
        .stdin(Stdio::null());
    let output = command
        .output()
        .map_err(|error| format!("cannot invoke {}: {error}", clang.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        return Err(format!(
            "{} failed while discovering the C toolchain:\n{stderr}",
            clang.display()
        ));
    }
    let combined = format!("{stderr}\n{stdout}");
    let system_include_paths = cpp_toolchain::parse_search_list(&combined);
    if system_include_paths.is_empty() {
        return Err(format!(
            "{} did not report any system include directories",
            clang.display()
        ));
    }
    let builtin_lines = stdout
        .lines()
        .filter(|line| line.starts_with("#define "))
        .map(str::to_string)
        .collect();
    Ok(Discovery {
        system_include_paths,
        builtin_lines,
    })
}

pub fn find_clang() -> Result<PathBuf, String> {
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

/// Locate an LLVM helper tool beside the clang executable, falling back to PATH.
pub fn clang_path_for_tool(clang: &Path, tool: &str) -> PathBuf {
    let file = if cfg!(windows) {
        format!("{tool}.exe")
    } else {
        tool.to_string()
    };
    if let Some(directory) = clang.parent() {
        let candidate = directory.join(&file);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(file)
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
