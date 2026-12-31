use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cpp_parser::{
    CppParser, CppSyntaxTree, CppTokenData, CppTokenKind, Dialect, LexerConfig, ParserConfig,
    SymbolTable, features, lex,
};
use cpp_toolchain::guards::Guard as IncludeGuard;
use cpp_toolchain::{
    Branch, Directive, DirectiveKind, Include, IncludeForm, Lookup, MacroTable, MacroValues, Value,
    cooked::{CookingState, cook_with_search_and_state_and_features, split_a_header_operand},
    token::is_trivia,
};

use crate::compiler_env::CompilerEnvironment;
use crate::platform::Platform;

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
        let text = match text.strip_prefix("gnu") {
            Some("89" | "90") => "c89",
            Some("99") => "c99",
            Some("11") => "c11",
            Some("17" | "18") => "c17",
            Some("23" | "2x") => "c23",
            Some(other) => other,
            None => text,
        };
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

#[cfg(test)]
mod tests {
    use super::CStandard;

    #[test]
    fn parses_iso_and_gnu_standard_spellings() {
        for (spelling, expected) in [
            ("c89", CStandard::C89),
            ("gnu89", CStandard::C89),
            ("gnu90", CStandard::C89),
            ("c99", CStandard::C99),
            ("gnu99", CStandard::C99),
            ("c11", CStandard::C11),
            ("gnu11", CStandard::C11),
            ("c17", CStandard::C17),
            ("gnu17", CStandard::C17),
            ("gnu18", CStandard::C17),
            ("c23", CStandard::C23),
            ("gnu2x", CStandard::C23),
            ("iso9899:2011", CStandard::C11),
        ] {
            assert_eq!(CStandard::parse(spelling), Some(expected), "{spelling}");
        }
        assert_eq!(CStandard::parse("gnu"), None);
        assert_eq!(CStandard::parse("c++17"), None);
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
    pub warnings: Vec<String>,
    standard: CStandard,
    files: Vec<FileInfo>,
    spans: Vec<UnitSpan>,
    /// Packing alignment in effect at each cooked-text offset, recorded when
    /// an active `#pragma pack` changes it.
    pack_regions: Vec<(usize, Option<usize>)>,
}

impl Frontend {
    /// Parse a synthetic fragment with the same language configuration as the
    /// original unit. Callers preserve source offsets in the synthetic text so
    /// diagnostics continue to point at the original file.
    pub(crate) fn parse_synthetic(&self, text: &str) -> CppSyntaxTree {
        self.parse_synthetic_with_symbols(text, None)
    }

    /// Parse a synthetic fragment with optional knowledge about the names in
    /// scope. The parser uses that table to reject declarations whose leading
    /// name is already known to be a function or an object, and to recognize
    /// typedef names in casts and `sizeof`.
    pub(crate) fn parse_synthetic_with_symbols(
        &self,
        text: &str,
        symbols: Option<&dyn SymbolTable>,
    ) -> CppSyntaxTree {
        let mut parser_config = ParserConfig::default()
            .with_language(features::LanguageConfig::new().with_standard(self.standard.features()))
            .with_dialect(Dialect::Gnu);
        if let Some(symbols) = symbols {
            parser_config = parser_config.with_symbol_table(symbols);
        }
        CppParser::parse(text, parser_config)
    }

    pub(crate) fn standard(&self) -> CStandard {
        self.standard
    }

    /// Maximum member alignment from `#pragma pack` at a cooked-text offset.
    pub fn pack_at(&self, offset: usize) -> Option<usize> {
        let index = self
            .pack_regions
            .partition_point(|(start, _)| *start <= offset);
        index
            .checked_sub(1)
            .and_then(|index| self.pack_regions[index].1)
    }
}

impl Frontend {
    fn span_at(&self, offset: usize) -> Option<UnitSpan> {
        let index = self
            .spans
            .partition_point(|span| span.cooked_start <= offset);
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

    /// Every file that contributed to the translated translation unit, in
    /// inclusion order. This is the input to a compiler-style `.d` file.
    pub fn dependency_files(&self) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        self.files
            .iter()
            .filter(|file| seen.insert(file.path.clone()))
            .map(|file| file.path.clone())
            .collect()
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

pub fn parse_with_options(
    input: &Path,
    options: &ParseOptions,
    platform: &dyn Platform,
    compiler: &dyn CompilerEnvironment,
) -> Result<Frontend, String> {
    let input = std::path::absolute(input)
        .map_err(|error| format!("cannot resolve {}: {error}", input.display()))?;
    let mut search = Vec::new();
    let mut seen_search = HashSet::new();
    let mut add_search = |directory: &Path, is_system: bool| {
        let absolute = std::path::absolute(directory).unwrap_or_else(|_| directory.to_path_buf());
        if seen_search.insert(path_key(&absolute)) {
            search.push(SearchDir {
                path: absolute,
                is_system,
            });
        }
    };
    for directory in &options.include_dirs {
        add_search(directory, false);
    }
    for directory in &options.system_include_dirs {
        add_search(directory, true);
    }
    for directory in platform.include_paths() {
        add_search(directory, true);
    }
    let system_only_paths: Vec<PathBuf> = search
        .iter()
        .filter(|directory| directory.is_system)
        .map(|directory| directory.path.clone())
        .collect();
    let mut seed_source =
        compiler.predefined_macros(platform.target(), options.standard.spelling());
    seed_source.push_str(&platform.target_macros());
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

    let mut preprocessor = Preprocessor {
        search,
        system_paths: system_only_paths,
        state,
        compiler,
        pack: None,
        pack_stack: Vec::new(),
        pack_regions: Vec::new(),
        files: Vec::new(),
        file_ids: HashMap::new(),
        sources: HashMap::new(),
        text: String::new(),
        spans: Vec::new(),
        once_files: HashSet::new(),
        file_guards: HashMap::new(),
        stack: Vec::new(),
        warnings: Vec::new(),
    };

    for forced in &options.forced_includes {
        let forced = std::path::absolute(forced)
            .map_err(|error| format!("cannot resolve {}: {error}", forced.display()))?;
        if !forced.is_file() {
            return Err(format!(
                "forced include {} does not exist",
                forced.display()
            ));
        }
        let is_system = preprocessor.is_under_system_dir(&forced);
        preprocessor.process_file(&forced, None, is_system)?;
    }
    let root_is_system = preprocessor.is_under_system_dir(&input);
    preprocessor.process_file(&input, None, root_is_system)?;

    let mut text = preprocessor.text;
    let parser_config = ParserConfig::default()
        .with_language(features::LanguageConfig::new().with_standard(options.standard.features()))
        .with_dialect(Dialect::Gnu);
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
        warnings: preprocessor.warnings,
        standard: options.standard,
        files: preprocessor.files,
        spans: preprocessor.spans,
        pack_regions: preprocessor.pack_regions,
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
    compiler: &'a dyn CompilerEnvironment,
    search: &'a [SearchDir],
    directory: &'a Path,
}

impl MacroValues for EvalMacros<'_> {
    fn lookup(&self, name: &str) -> Lookup<'_> {
        if self.compiler.is_query_operator(name) {
            return Lookup::DefinedWithoutAValue;
        }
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
            _ => self
                .compiler
                .feature_probe()
                .answer(name, operand)
                .map(Value::Known),
        }
    }
}

enum PackPragma {
    Set(Option<usize>),
    Push {
        label: Option<String>,
        alignment: Option<usize>,
    },
    Pop {
        label: Option<String>,
        alignment: Option<usize>,
    },
}

fn parse_pack_pragma(spelling: &str) -> Option<PackPragma> {
    let inner = spelling.strip_prefix("pack(")?.strip_suffix(')')?;
    if inner.is_empty() {
        return Some(PackPragma::Set(None));
    }
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    if parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    match parts[0].to_ascii_lowercase().as_str() {
        "push" => parse_pack_push(&parts[1..]),
        "pop" => parse_pack_pop(&parts[1..]),
        "show" => None,
        _ if parts.len() == 1 => {
            if is_pack_number(parts[0]) {
                parse_pack_alignment(parts[0]).map(|value| PackPragma::Set(Some(value)))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_pack_push(parts: &[&str]) -> Option<PackPragma> {
    match parts {
        [] => Some(PackPragma::Push {
            label: None,
            alignment: None,
        }),
        [single] => {
            if is_pack_number(single) {
                let alignment = parse_pack_alignment(single)?;
                Some(PackPragma::Push {
                    label: None,
                    alignment: Some(alignment),
                })
            } else {
                Some(PackPragma::Push {
                    label: Some((*single).to_string()),
                    alignment: None,
                })
            }
        }
        [label, number] if !is_pack_number(label) => {
            let alignment = parse_pack_alignment(number)?;
            Some(PackPragma::Push {
                label: Some((*label).to_string()),
                alignment: Some(alignment),
            })
        }
        _ => None,
    }
}

fn parse_pack_pop(parts: &[&str]) -> Option<PackPragma> {
    match parts {
        [] => Some(PackPragma::Pop {
            label: None,
            alignment: None,
        }),
        [single] => {
            if is_pack_number(single) {
                let alignment = parse_pack_alignment(single)?;
                Some(PackPragma::Pop {
                    label: None,
                    alignment: Some(alignment),
                })
            } else {
                Some(PackPragma::Pop {
                    label: Some((*single).to_string()),
                    alignment: None,
                })
            }
        }
        [label, number] if !is_pack_number(label) => {
            let alignment = parse_pack_alignment(number)?;
            Some(PackPragma::Pop {
                label: Some((*label).to_string()),
                alignment: Some(alignment),
            })
        }
        _ => None,
    }
}

fn is_pack_number(text: &str) -> bool {
    cpp_toolchain::condition::parse_integer(text).is_some()
}

fn parse_pack_alignment(text: &str) -> Option<usize> {
    let value = usize::try_from(cpp_toolchain::condition::parse_integer(text)?).ok()?;
    matches!(value, 1 | 2 | 4 | 8 | 16).then_some(value)
}

struct IfFrame {
    parent_active: bool,
    any_taken: bool,
    active: bool,
}

struct PackFrame {
    label: Option<String>,
    previous: Option<usize>,
}

struct Preprocessor<'a> {
    search: Vec<SearchDir>,
    system_paths: Vec<PathBuf>,
    state: CookingState,
    compiler: &'a dyn CompilerEnvironment,
    pack: Option<usize>,
    pack_stack: Vec<PackFrame>,
    pack_regions: Vec<(usize, Option<usize>)>,
    files: Vec<FileInfo>,
    file_ids: HashMap<String, u32>,
    sources: HashMap<PathBuf, String>,
    text: String,
    spans: Vec<UnitSpan>,
    once_files: HashSet<PathBuf>,
    file_guards: HashMap<PathBuf, IncludeGuard>,
    stack: Vec<PathBuf>,
    warnings: Vec<String>,
}

impl Preprocessor<'_> {
    fn is_under_system_dir(&self, path: &Path) -> bool {
        let key = path_key(path);
        self.system_paths.iter().any(|directory| {
            let directory = path_key(directory);
            key == directory || key.starts_with(&format!("{directory}\\"))
        })
    }

    fn apply_pack_pragma(&mut self, tokens: &[cpp_toolchain::Token], directory: &Path) {
        if tokens.len() <= 1 {
            return;
        }
        let evaluator = EvalMacros {
            table: &self.state.macros,
            compiler: self.compiler,
            search: &self.search,
            directory,
        };
        let expanded = cpp_toolchain::expand(&tokens[1..], &evaluator);
        let mut spelling = String::from("pack");
        for token in &expanded.tokens {
            if !is_trivia(token.kind()) {
                spelling.push_str(token.text());
            }
        }
        let Some(command) = parse_pack_pragma(&spelling) else {
            return;
        };
        self.apply_pack_command(command);
    }

    fn apply_pack_command(&mut self, command: PackPragma) {
        match command {
            PackPragma::Set(pack) => self.set_pack(pack),
            PackPragma::Push { label, alignment } => {
                let previous = self.pack;
                self.pack_stack.push(PackFrame { label, previous });
                if let Some(alignment) = alignment {
                    self.set_pack(Some(alignment));
                }
            }
            PackPragma::Pop { label, alignment } => {
                if let Some(label) = label {
                    if let Some(index) = self
                        .pack_stack
                        .iter()
                        .rposition(|frame| frame.label.as_deref() == Some(label.as_str()))
                    {
                        let previous = self.pack_stack[index].previous;
                        self.pack_stack.truncate(index);
                        self.set_pack(previous);
                    }
                } else if let Some(frame) = self.pack_stack.pop() {
                    self.set_pack(frame.previous);
                } else {
                    self.set_pack(None);
                }
                if let Some(alignment) = alignment {
                    self.set_pack(Some(alignment));
                }
            }
        }
    }

    fn set_pack(&mut self, pack: Option<usize>) {
        if self.pack == pack {
            return;
        }
        self.pack = pack;
        self.pack_regions.push((self.text.len(), pack));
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
        if let Some(guard) = self.file_guards.get(&canonical)
            && guard.blocks_a_visit(|name| self.state.macros.get(name).is_some())
        {
            return Ok(());
        }
        if self.stack.len() >= 160 {
            return Err(format!(
                "include nesting is too deep at {}",
                canonical.display()
            ));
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
        let directory = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let (tokens, _) = lex(&source, &LexerConfig::default());
        let directives = cpp_toolchain::scan_directives(&source, &tokens);
        let guard = cpp_toolchain::guards::detect_guard_from_tokens(&directives, &tokens);
        self.file_guards.insert(path.to_path_buf(), guard);
        let mut frames: Vec<IfFrame> = Vec::new();

        // Walk the file in segments. `run_start` is the first token not yet cooked or skipped.
        let mut run_start = 0usize;
        for spanned in &directives {
            let line = spanned.line;
            let run_end = first_token_at_or_after(&tokens, run_start, line.start_offset);
            if frame_active(&frames) && run_end > run_start {
                self.cook_run(
                    path,
                    &source,
                    &directory,
                    file_id,
                    &tokens[run_start..run_end],
                )?;
            }
            let active = frame_active(&frames);
            match &spanned.directive {
                Directive::Conditional { kind, condition } => {
                    self.conditional(
                        *kind,
                        condition,
                        None,
                        line,
                        &mut frames,
                        &directory,
                        origin,
                    );
                }
                Directive::Ifdef { kind, name } => {
                    self.conditional(
                        *kind,
                        &[],
                        Some(name.clone()),
                        line,
                        &mut frames,
                        &directory,
                        origin,
                    );
                }
                Directive::Marker { kind } => {
                    self.conditional(*kind, &[], None, line, &mut frames, &directory, origin);
                }
                Directive::Define(define) => {
                    if active && let Some(definition) = &define.macro_def {
                        self.state
                            .macros
                            .define_shared_at(Arc::new(definition.clone()), 0);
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
                        self.warnings
                            .push(format!("{position}: #warning {message}"));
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
                        } else if tokens.first().is_some_and(|token| token.text() == "pack") {
                            self.apply_pack_pragma(tokens, &directory);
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
            compiler: self.compiler,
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
            compiler: self.compiler,
            search: &self.search,
            directory,
        };
        let expanded = cpp_toolchain::expand(&definition.body.tokens, &evaluator);
        let text: String = expanded.tokens.iter().map(|token| token.text()).collect();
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
            Some(self.compiler.feature_probe()),
        );
        if cooked.exhausted {
            return Err(format!(
                "{}: macro expansion limit exceeded",
                path.display()
            ));
        }
        let rendered = cooked.render();
        if rendered.text.is_empty() {
            return Ok(());
        }
        // Segments are split at directive lines, so a separator between
        // rendered runs is always safe. Inside a run, cpp_toolchain's renderer
        // preserves adjacency of cooked tokens such as `>` + `=` and avoids
        // gluing together spellings that would lex as a different token.
        if !self.text.is_empty() {
            self.text.push(' ');
        }
        let base = self.text.len();
        self.text.push_str(&rendered.text);
        for span in &rendered.spans {
            if span.cooked.is_empty() {
                continue;
            }
            self.spans.push(UnitSpan {
                cooked_start: base + span.cooked.start_offset,
                cooked_end: base + span.cooked.end_offset(),
                written_start: span.reported.start_offset,
                file: file_id,
            });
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
fn diagnostic(files: &[FileInfo], spans: &[UnitSpan], offset: usize, message: &str) -> String {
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
