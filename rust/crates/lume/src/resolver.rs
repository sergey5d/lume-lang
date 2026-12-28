use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
};

use crate::{
    Diagnostic,
    ast::{
        Annotation, AssignOp, AssignmentStmt, Binding, Block, CallableBody, ElseBranch,
        ElseExprBranch, Expr, ExprStmt, ExtensionBlock, ForBinding, ForStmt, FunctionDecl,
        GenericCondition, IfConditionClause, IfStmt, ImportSymbol, LambdaBody, LetElseStmt,
        LoopStmt, MatchCase, MatchCaseBody, MethodDecl, Pattern, PatternBindingStmt, Program,
        RecordTypeField, Stmt, TypeDecl, TypeKind, TypeMember, TypeParam, TypeRef, Visibility,
    },
    lexer::lex,
    parser::parse_program,
    render_diagnostic,
    source::SourceFile,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocatedDiagnostic {
    pub path: String,
    pub diagnostic: Diagnostic,
}

#[derive(Debug, Clone, Default)]
pub struct ResolveResult {
    pub diagnostics: Vec<LocatedDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionTarget {
    pub path: String,
    pub span: crate::source::Span,
}

impl ResolveResult {
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|located| located.diagnostic.severity == crate::Severity::Error)
    }
}

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub diagnostics: Vec<Diagnostic>,
}

pub fn resolve_program(program: &Program) -> CheckResult {
    let ambient = default_inline_ambient_registry();
    let modules = HashMap::new();
    let module = LoadedModule {
        path: PathBuf::from("<memory>"),
        display_path: "<memory>".to_string(),
        program: program.clone(),
        source: ModuleSource::Source,
        typecheck_only_types: HashSet::new(),
        imports: HashMap::new(),
        symbol_imports: HashMap::new(),
        extension_imports: Vec::new(),
        dependencies: Vec::new(),
    };
    let mut resolver = Resolver::new("<memory>", &module, &modules, &ambient);
    resolver.resolve();
    CheckResult {
        diagnostics: resolver.into_diagnostics(),
    }
}

fn default_inline_ambient_registry() -> AmbientRegistry {
    AmbientRegistry::from_declarations(crate::stdlib::declarations())
}

pub fn resolve_path(path: impl AsRef<Path>) -> Result<ResolveResult, String> {
    resolve_path_with_options(path, &ModuleLoadOptions::default())
}

pub fn definition_at_path(
    path: impl AsRef<Path>,
    source: Option<&str>,
    offset: usize,
) -> Result<Option<DefinitionTarget>, String> {
    let path = path.as_ref();
    let root =
        fs::canonicalize(path).map_err(|err| format!("resolve {}: {err}", path.display()))?;
    let mut ambient = default_inline_ambient_registry();
    if let Ok(stdlib_dir) = find_stdlib_dir(root.parent().unwrap_or_else(|| Path::new("."))) {
        ambient.load_navigation_sources(&stdlib_dir);
    }
    let mut options = ModuleLoadOptions::default();
    if let Some(source) = source {
        options
            .source_overrides
            .insert(root.clone(), source.to_string());
    }
    options.allow_missing_modules = true;
    let (mut graph, root) = load_module_graph_with_options(&root, &options)?;
    for module in graph.modules.values_mut() {
        if module.source == ModuleSource::Library
            && let Ok(source) = parse_program_from_path(Path::new(&module.display_path))
        {
            overlay_navigation_spans(&mut module.program, &source);
        }
    }
    let module = graph
        .modules
        .get(&root)
        .ok_or_else(|| format!("loaded module missing {}", root.display()))?;
    let mut resolver = Resolver::new(
        module.display_path.as_str(),
        module,
        &graph.modules,
        &ambient,
    );
    resolver.definition_offset = Some(offset);
    resolver.resolve();
    Ok(resolver.definition)
}

pub(crate) fn module_definition_references(
    module: &LoadedModule,
    graph: &ModuleGraph,
) -> HashMap<(usize, usize), DefinitionTarget> {
    let ambient = default_inline_ambient_registry();
    let mut resolver = Resolver::new(&module.display_path, module, &graph.modules, &ambient);
    resolver.definition_references = Some(HashMap::new());
    resolver.resolve();
    resolver.definition_references.unwrap_or_default()
}

fn overlay_navigation_spans(program: &mut Program, source: &Program) {
    for item in &mut program.items {
        match item {
            crate::ast::Item::Type(declaration) => {
                let Some(original) = source.items.iter().find_map(|item| match item {
                    crate::ast::Item::Type(original)
                        if original.name == declaration.name
                            && original.kind == declaration.kind =>
                    {
                        Some(original)
                    }
                    _ => None,
                }) else {
                    continue;
                };
                declaration.span = original.span;
                for member in &mut declaration.members {
                    match member {
                        TypeMember::Field(field) => {
                            if let Some(original) =
                                original.members.iter().find_map(|member| match member {
                                    TypeMember::Field(original) if original.name == field.name => {
                                        Some(original)
                                    }
                                    _ => None,
                                })
                            {
                                field.span = original.span;
                            }
                        }
                        TypeMember::Method(method) => {
                            if let Some(original) =
                                original.members.iter().find_map(|member| match member {
                                    TypeMember::Method(original)
                                        if original.name == method.name
                                            && original.params.len() == method.params.len() =>
                                    {
                                        Some(original)
                                    }
                                    _ => None,
                                })
                            {
                                method.span = original.span;
                            }
                        }
                        TypeMember::Case(case) => {
                            if let Some(original) =
                                original.members.iter().find_map(|member| match member {
                                    TypeMember::Case(original) if original.name == case.name => {
                                        Some(original)
                                    }
                                    _ => None,
                                })
                            {
                                case.span = original.span;
                            }
                        }
                    }
                }
            }
            crate::ast::Item::TypeAlias(alias) => {
                if let Some(original) = source.items.iter().find_map(|item| match item {
                    crate::ast::Item::TypeAlias(original) if original.name == alias.name => {
                        Some(original)
                    }
                    _ => None,
                }) {
                    alias.span = original.span;
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn resolve_path_with_options(
    path: impl AsRef<Path>,
    options: &ModuleLoadOptions,
) -> Result<ResolveResult, String> {
    let (graph, root_path) = load_module_graph_with_options(path, options)?;
    Ok(resolve_graph(&graph, &root_path))
}

pub(crate) fn resolve_graph(graph: &ModuleGraph, root_path: &Path) -> ResolveResult {
    let ambient = default_inline_ambient_registry();

    let mut visited = HashSet::new();
    let mut order = Vec::new();
    collect_module_order(&graph, &root_path, &mut visited, &mut order);

    let mut diagnostics = Vec::new();
    for module_path in order {
        let Some(module) = graph.modules.get(&module_path) else {
            continue;
        };
        let mut resolver = Resolver::new(
            module.display_path.as_str(),
            module,
            &graph.modules,
            &ambient,
        );
        resolver.resolve();
        diagnostics.extend(resolver.into_diagnostics().into_iter().map(|diagnostic| {
            LocatedDiagnostic {
                path: module.display_path.clone(),
                diagnostic,
            }
        }));
    }

    ResolveResult { diagnostics }
}

pub(crate) fn load_module_graph(path: impl AsRef<Path>) -> Result<(ModuleGraph, PathBuf), String> {
    load_module_graph_with_options(path, &ModuleLoadOptions::default())
}

pub(crate) fn load_module_graph_with_options(
    path: impl AsRef<Path>,
    options: &ModuleLoadOptions,
) -> Result<(ModuleGraph, PathBuf), String> {
    let mut graph = ModuleGraph::default();
    let root = path.as_ref();
    let source_root = if options.virtual_sources.is_some() {
        PathBuf::from("/")
    } else {
        source_root_for_path(root)?
    };
    let stdlib_dir = if options.virtual_sources.is_some() {
        PathBuf::from("/<stdlib>")
    } else {
        find_stdlib_dir(root.parent().unwrap_or_else(|| Path::new(".")))?
    };
    let root = load_module_with_options(
        root,
        &source_root,
        &stdlib_dir,
        &mut graph,
        &mut HashSet::new(),
        options,
    )?;
    Ok((graph, root))
}

#[derive(Debug, Clone)]
pub(crate) struct ModuleLoadOptions {
    pub(crate) library_modules: HashMap<String, LibraryModule>,
    pub(crate) source_overrides: HashMap<PathBuf, String>,
    pub(crate) allow_missing_modules: bool,
    /// An isolated virtual filesystem. When present, no source lookup uses OS I/O.
    pub(crate) virtual_sources: Option<HashMap<PathBuf, Program>>,
}

impl Default for ModuleLoadOptions {
    fn default() -> Self {
        Self {
            library_modules: native_library_modules(),
            source_overrides: HashMap::new(),
            allow_missing_modules: false,
            virtual_sources: None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct LibraryModule {
    pub(crate) program: Program,
    pub(crate) typecheck_only_types: HashSet<String>,
    pub(crate) source_path: Option<PathBuf>,
}

fn native_library_modules() -> HashMap<String, LibraryModule> {
    let mut modules = HashMap::new();
    modules.insert(
        "lume/regex".to_string(),
        LibraryModule {
            program: native_regex_program(),
            typecheck_only_types: HashSet::new(),
            source_path: Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/native_regex.lum")),
        },
    );
    modules.insert(
        "lume/json".to_string(),
        LibraryModule {
            program: native_json_program(),
            typecheck_only_types: HashSet::new(),
            source_path: Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/native_json.lum")),
        },
    );
    modules
}

fn native_regex_program() -> Program {
    crate::stdlib::module_declarations("lume/regex")
        .expect("native regex contracts")
        .clone()
}

fn native_json_program() -> Program {
    crate::stdlib::module_declarations("lume/json")
        .expect("native JSON contracts")
        .clone()
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ModuleGraph {
    pub(crate) modules: HashMap<PathBuf, LoadedModule>,
}

#[derive(Debug, Clone)]
pub(crate) struct LoadedModule {
    pub(crate) path: PathBuf,
    pub(crate) display_path: String,
    pub(crate) program: Program,
    pub(crate) source: ModuleSource,
    pub(crate) typecheck_only_types: HashSet<String>,
    pub(crate) imports: HashMap<String, PathBuf>,
    pub(crate) symbol_imports: HashMap<String, ImportedSymbol>,
    pub(crate) extension_imports: Vec<PathBuf>,
    pub(crate) dependencies: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ModuleSource {
    #[default]
    Source,
    Library,
}

#[derive(Debug, Clone)]
pub(crate) struct ImportedSymbol {
    pub(crate) original_name: String,
    pub(crate) object_name: Option<String>,
    pub(crate) kind: ImportedKind,
    pub(crate) module_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImportedKind {
    Function,
    Value,
    Type,
    TypeAlias,
    Interface,
    Object,
    UnionAlternative,
}

#[derive(Debug, Clone, Default)]
struct AmbientRegistry {
    types: HashMap<String, TypeInfo>,
    aliases: HashMap<String, TypeAliasInfo>,
    type_origins: HashMap<String, String>,
    alias_origins: HashMap<String, String>,
    values: HashSet<String>,
    navigation_types: HashMap<String, (String, TypeInfo)>,
    navigation_aliases: HashMap<String, DefinitionTarget>,
}

impl AmbientRegistry {
    fn from_declarations(program: &Program) -> Self {
        let mut registry = AmbientRegistry::default();
        {
            let decls = collect_top_level_decls(program);
            for (name, decl) in &decls.functions {
                if decl.visibility == Visibility::Default {
                    registry.values.insert(name.clone());
                }
            }
            for (name, info) in decls.types {
                if info.visibility == Visibility::Default {
                    registry.values.insert(name.clone());
                    if info.kind == TypeKind::Enum {
                        for case in info.enum_cases.keys() {
                            registry.values.insert(case.clone());
                        }
                    }
                    registry
                        .type_origins
                        .insert(name.clone(), "<stdlib>".to_string());
                    registry.types.entry(name).or_insert(info);
                }
            }
            for (name, info) in decls.objects {
                if info.visibility == Visibility::Default {
                    registry.values.insert(name.clone());
                    registry
                        .type_origins
                        .insert(name.clone(), "<stdlib>".to_string());
                    registry.types.entry(name).or_insert(info);
                }
            }
            for (name, alias) in decls.aliases {
                if alias.visibility == Visibility::Default {
                    registry
                        .alias_origins
                        .insert(name.clone(), "<stdlib>".to_string());
                    registry.aliases.insert(name, alias);
                }
            }
        }

        registry
    }

    fn load_navigation_sources(&mut self, stdlib_dir: &Path) {
        let Ok(entries) = fs::read_dir(stdlib_dir) else {
            return;
        };
        let mut paths = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "lum"))
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            let Ok(program) = parse_program_from_path(&path) else {
                continue;
            };
            let decls = collect_top_level_decls(&program);
            for (name, info) in decls.types.into_iter().chain(decls.objects) {
                if self.types.contains_key(&name) {
                    self.navigation_types
                        .entry(name)
                        .and_modify(|(_, existing)| existing.methods.extend(info.methods.clone()))
                        .or_insert_with(|| (path.display().to_string(), info));
                }
            }
            for (name, alias) in decls.aliases {
                if self.aliases.contains_key(&name) {
                    self.navigation_aliases.insert(
                        name,
                        DefinitionTarget {
                            path: path.display().to_string(),
                            span: alias.span,
                        },
                    );
                }
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
struct TopLevelDecls {
    functions: HashMap<String, DeclSpan>,
    globals: HashMap<String, Symbol>,
    types: HashMap<String, TypeInfo>,
    objects: HashMap<String, TypeInfo>,
    aliases: HashMap<String, TypeAliasInfo>,
}

#[derive(Debug, Clone)]
struct TypeAliasInfo {
    visibility: Visibility,
    arity: usize,
    span: crate::source::Span,
}

#[derive(Debug, Clone)]
struct DeclSpan {
    visibility: Visibility,
    span: crate::source::Span,
    getter: bool,
    return_type: Option<TypeRef>,
}

#[derive(Debug, Clone, Copy)]
struct Symbol {
    span: crate::source::Span,
    visibility: Visibility,
    mutable: bool,
    kind: SymbolKind,
}

#[derive(Debug, Clone, Copy)]
enum SymbolKind {
    MixinAlias,
    Binding,
    GlobalBinding,
    Parameter(ParameterKind),
    This,
    EnumCase,
}

#[derive(Debug, Clone, Copy)]
enum ParameterKind {
    Function,
    Lambda,
    Method,
    Constructor(TypeKind),
}

impl SymbolKind {
    fn shadow_label(self) -> &'static str {
        match self {
            SymbolKind::MixinAlias => "mixin alias",
            SymbolKind::Binding => "local binding",
            SymbolKind::GlobalBinding => "global binding",
            SymbolKind::Parameter(ParameterKind::Function) => "function parameter",
            SymbolKind::Parameter(ParameterKind::Lambda) => "lambda parameter",
            SymbolKind::Parameter(ParameterKind::Method) => "method parameter",
            SymbolKind::Parameter(ParameterKind::Constructor(TypeKind::Class)) => {
                "class constructor parameter"
            }
            SymbolKind::Parameter(ParameterKind::Constructor(TypeKind::Annotation)) => {
                "annotation constructor parameter"
            }
            SymbolKind::Parameter(ParameterKind::Constructor(TypeKind::Record)) => {
                "shape constructor parameter"
            }
            SymbolKind::Parameter(ParameterKind::Constructor(TypeKind::Object)) => {
                "object constructor parameter"
            }
            SymbolKind::Parameter(ParameterKind::Constructor(TypeKind::Enum)) => {
                "declared-union constructor parameter"
            }
            SymbolKind::Parameter(ParameterKind::Constructor(TypeKind::Interface)) => {
                "interface constructor parameter"
            }
            SymbolKind::Parameter(ParameterKind::Constructor(TypeKind::Mixin)) => {
                "mixin constructor parameter"
            }
            SymbolKind::This => "'this' receiver",
            SymbolKind::EnumCase => "union variant",
        }
    }
}

#[derive(Debug, Clone)]
struct FieldHintScope {
    owner_kind: TypeKind,
    fields: HashSet<String>,
}

#[derive(Debug, Clone)]
struct TypeInfo {
    kind: TypeKind,
    visibility: Visibility,
    arity: usize,
    span: crate::source::Span,
    bounds: Vec<String>,
    fields: Vec<SymbolicField>,
    methods: HashMap<String, DeclSpan>,
    enum_cases: HashMap<String, crate::source::Span>,
}

#[derive(Debug, Clone)]
struct SymbolicField {
    name: String,
    mutable: bool,
    visibility: Visibility,
    span: crate::source::Span,
    ty: Option<TypeRef>,
}

impl SymbolicField {
    fn from_field(field: &crate::ast::FieldDecl) -> Self {
        Self {
            name: field.name.clone(),
            mutable: field.mutable,
            visibility: field.visibility,
            span: field.span,
            ty: field.ty.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ModuleNamespace {
    functions: HashMap<String, crate::source::Span>,
    globals: HashMap<String, Symbol>,
    types: HashMap<String, TypeInfo>,
    objects: HashMap<String, TypeInfo>,
    aliases: HashMap<String, TypeAliasInfo>,
}

fn load_module_with_options(
    path: &Path,
    source_root: &Path,
    stdlib_dir: &Path,
    graph: &mut ModuleGraph,
    loading: &mut HashSet<PathBuf>,
    options: &ModuleLoadOptions,
) -> Result<PathBuf, String> {
    let abs = if options.virtual_sources.is_some() {
        path.to_path_buf()
    } else {
        fs::canonicalize(path).map_err(|err| format!("resolve {}: {err}", path.display()))?
    };
    if graph.modules.contains_key(&abs) {
        return Ok(abs);
    }
    if !loading.insert(abs.clone()) {
        return Err(format!("use cycle detected at {}", abs.display()));
    }

    let program = if let Some(sources) = &options.virtual_sources {
        sources
            .get(&abs)
            .ok_or_else(|| format!("module not supplied: {}", abs.display()))?
            .clone()
    } else if let Some(source) = options.source_overrides.get(&abs) {
        parse_program_from_source(&abs, source.clone())?
    } else {
        parse_program_from_path(&abs)?
    };
    let display_path = abs.display().to_string();
    let base_dir = abs
        .parent()
        .ok_or_else(|| format!("resolve module base for {}", abs.display()))?;

    let mut module = LoadedModule {
        path: abs.clone(),
        display_path,
        program,
        source: ModuleSource::Source,
        typecheck_only_types: HashSet::new(),
        imports: HashMap::new(),
        symbol_imports: HashMap::new(),
        extension_imports: Vec::new(),
        dependencies: Vec::new(),
    };

    let mut import_paths = HashMap::<String, String>::new();
    let module_name = module
        .program
        .module
        .as_ref()
        .map(|module| module.name.as_str());
    let imports = module.program.imports.clone();
    for import in imports {
        let child_path = if let Some(sources) = &options.virtual_sources {
            let rooted = source_root.join(format!("{}.lum", import.path));
            let relative = base_dir.join(format!("{}.lum", import.path));
            if sources.contains_key(&rooted) {
                rooted
            } else if sources.contains_key(&relative) {
                relative
            } else {
                rooted
            }
        } else {
            local_module_path(source_root, base_dir, stdlib_dir, &import.path)
        };
        let child_exists = options.virtual_sources.as_ref().map_or_else(
            || child_path.exists(),
            |sources| sources.contains_key(&child_path),
        );
        let library_import = !child_exists && options.library_modules.contains_key(&import.path);
        if !child_exists && !library_import && options.allow_missing_modules {
            continue;
        }
        let child_abs = if library_import {
            ensure_library_module(&import.path, graph, options)?
        } else {
            load_module_with_options(
                &child_path,
                source_root,
                stdlib_dir,
                graph,
                loading,
                options,
            )?
        };
        let child = graph
            .modules
            .get(&child_abs)
            .ok_or_else(|| format!("loaded module missing {}", child_abs.display()))?;

        if !module.dependencies.contains(&child_abs) {
            module.dependencies.push(child_abs.clone());
        }
        if import.object_name.is_none() && import.symbols.is_empty() && !import.wildcard {
            let original_name = module_alias(&import.path);
            let alias = import
                .alias
                .clone()
                .unwrap_or_else(|| original_name.clone());
            if let Some(existing) = import_paths.get(&alias) {
                if existing != &import.path {
                    return Err(format!(
                        "duplicate use alias '{}' for paths '{}' and '{}'",
                        alias, existing, import.path
                    ));
                }
            }
            if module.symbol_imports.contains_key(&alias) {
                return Err(format!(
                    "module use alias '{}' conflicts with used symbol",
                    alias
                ));
            }
            if let Some(child_module) = child.program.module.as_ref() {
                if child_module.name != original_name && child_module.name != import.path {
                    return Err(format!(
                        "use '{}' expected module '{}', got '{}'",
                        import.path, original_name, child_module.name
                    ));
                }
            }
            import_paths.insert(alias.clone(), import.path.clone());
            module.imports.insert(alias, child_abs.clone());
            continue;
        }

        let same_module = module_name.is_some_and(|current| {
            child
                .program
                .module
                .as_ref()
                .is_some_and(|module| module.name == current)
        });
        let mut symbols = import.symbols.clone();
        if let Some(object_name) = import.object_name.as_deref() {
            if import.wildcard {
                symbols = exported_object_members(child, object_name, same_module);
            }
        } else if import.wildcard {
            if !module.extension_imports.contains(&child_abs) {
                module.extension_imports.push(child_abs.clone());
            }
            symbols = exported_symbols(child, same_module);
        }

        for symbol in symbols {
            let resolved = if let Some(object_name) = import.object_name.as_deref() {
                resolve_imported_object_member(
                    child,
                    object_name,
                    symbol.name.as_str(),
                    same_module,
                )
                .ok_or_else(|| {
                    format!(
                        "use '{}' has no visible member '{}' on object '{}'",
                        import.path, symbol.name, object_name
                    )
                })?
            } else {
                resolve_imported_symbol(child, symbol.name.as_str(), same_module)
                    .or_else(|| {
                        symbol
                            .alias
                            .as_deref()
                            .and_then(|alias| resolve_imported_symbol(child, alias, same_module))
                    })
                    .ok_or_else(|| {
                        format!(
                            "use '{}' has no visible symbol '{}'",
                            import.path, symbol.name
                        )
                    })?
            };
            let local_name = symbol.alias.clone().unwrap_or_else(|| {
                if resolved.kind == ImportedKind::UnionAlternative {
                    resolved.original_name.clone()
                } else {
                    symbol.name.clone()
                }
            });

            if module.imports.contains_key(&local_name) {
                return Err(format!(
                    "used symbol '{}' conflicts with module use alias",
                    local_name
                ));
            }
            if let Some(existing) = module.symbol_imports.get(&local_name) {
                if existing.module_path != resolved.module_path
                    || existing.original_name != resolved.original_name
                    || existing.object_name != resolved.object_name
                {
                    return Err(format!("duplicate used symbol '{}'", local_name));
                }
            }
            module.symbol_imports.insert(local_name, resolved);
        }
    }

    loading.remove(&abs);
    graph.modules.insert(abs.clone(), module);
    Ok(abs)
}

fn source_root_for_path(path: &Path) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("resolve module base for {}", path.display()))?;
    fs::canonicalize(parent).map_err(|err| format!("resolve {}: {err}", parent.display()))
}

fn local_module_path(
    source_root: &Path,
    base_dir: &Path,
    stdlib_dir: &Path,
    module_path: &str,
) -> PathBuf {
    let module_file = format!("{module_path}.lum");
    let rooted = source_root.join(&module_file);
    if rooted.exists() {
        return rooted;
    }

    let relative = base_dir.join(&module_file);
    if relative.exists() {
        return relative;
    }

    // Editor features can resolve a nested module as the graph root. Walk up
    // to find the nearest enclosing source root before falling back to stdlib.
    for ancestor in base_dir.ancestors().skip(1) {
        let enclosing = ancestor.join(&module_file);
        if enclosing.exists() {
            return enclosing;
        }
    }

    let stdlib = stdlib_dir.join(&module_file);
    if stdlib.exists() {
        return stdlib;
    }

    rooted
}

pub(crate) fn parse_program_from_path(path: &Path) -> Result<Program, String> {
    let text = fs::read_to_string(path).map_err(|err| format!("read {}: {err}", path.display()))?;
    parse_program_from_source(path, text)
}

fn parse_program_from_source(path: &Path, text: String) -> Result<Program, String> {
    let file = SourceFile::new(path.display().to_string(), text);
    let lexed = lex(&file);
    if !lexed.diagnostics.is_empty() {
        return Err(format_path_diagnostics(
            path,
            Some(&file.text),
            &lexed.diagnostics,
        ));
    }
    let parsed = parse_program(&lexed.tokens);
    if !parsed.diagnostics.is_empty() {
        return Err(format_path_diagnostics(
            path,
            Some(&file.text),
            &parsed.diagnostics,
        ));
    }
    parsed
        .program
        .ok_or_else(|| format!("parse {}: parser did not produce a program", path.display()))
}

fn format_path_diagnostics(
    path: &Path,
    source: Option<&str>,
    diagnostics: &[Diagnostic],
) -> String {
    let display = path.display().to_string();
    diagnostics
        .iter()
        .map(|diagnostic| render_diagnostic(&display, source, diagnostic))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn module_alias(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

fn ensure_library_module(
    module_path: &str,
    graph: &mut ModuleGraph,
    options: &ModuleLoadOptions,
) -> Result<PathBuf, String> {
    let Some(library) = options.library_modules.get(module_path) else {
        return Err(format!("library module '{}' is not available", module_path));
    };
    let path = library_module_path(module_path);
    if !graph.modules.contains_key(&path) {
        graph.modules.insert(
            path.clone(),
            LoadedModule {
                path: path.clone(),
                display_path: library
                    .source_path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| path.display().to_string()),
                program: library.program.clone(),
                source: ModuleSource::Library,
                typecheck_only_types: library.typecheck_only_types.clone(),
                imports: HashMap::new(),
                symbol_imports: HashMap::new(),
                extension_imports: Vec::new(),
                dependencies: Vec::new(),
            },
        );
    }
    Ok(path)
}

fn library_module_path(path: &str) -> PathBuf {
    PathBuf::from(format!("<library:{path}>"))
}

pub(crate) fn find_stdlib_dir(start: &Path) -> Result<PathBuf, String> {
    if let Some(configured) = env::var_os("LUME_STDLIB") {
        let configured = PathBuf::from(configured);
        let resolved = fs::canonicalize(&configured)
            .map_err(|err| format!("resolve LUME_STDLIB {}: {err}", configured.display()))?;
        if !resolved.is_dir() {
            return Err(format!(
                "LUME_STDLIB is not a directory: {}",
                resolved.display()
            ));
        }
        return Ok(resolved);
    }

    let mut dir =
        fs::canonicalize(start).map_err(|err| format!("resolve {}: {err}", start.display()))?;
    let fallback = dir.join("stdlib");
    loop {
        let candidate = dir.join("stdlib");
        if candidate.is_dir() {
            return Ok(candidate);
        }
        let Some(parent) = dir.parent() else {
            return Ok(fallback);
        };
        if parent == dir {
            return Ok(fallback);
        }
        dir = parent.to_path_buf();
    }
}

pub(crate) fn collect_module_order(
    graph: &ModuleGraph,
    root: &Path,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    if !seen.insert(root.to_path_buf()) {
        return;
    }
    let Some(module) = graph.modules.get(root) else {
        return;
    };
    for dependency in &module.dependencies {
        collect_module_order(graph, dependency, seen, out);
    }
    out.push(root.to_path_buf());
}

fn visibility_is_importable(visibility: Visibility, same_module: bool) -> bool {
    match visibility {
        Visibility::Default => true,
        Visibility::Internal => same_module,
        Visibility::Private => false,
    }
}

fn declaration_visibilities(decls: &TopLevelDecls) -> HashMap<String, Visibility> {
    decls
        .types
        .iter()
        .map(|(name, info)| (name.clone(), info.visibility))
        .chain(
            decls
                .objects
                .iter()
                .map(|(name, info)| (name.clone(), info.visibility)),
        )
        .chain(
            decls
                .aliases
                .iter()
                .map(|(name, info)| (name.clone(), info.visibility)),
        )
        .collect()
}

fn declaration_path_is_importable(
    name: &str,
    visibility: Visibility,
    same_module: bool,
    visibilities: &HashMap<String, Visibility>,
) -> bool {
    if !visibility_is_importable(visibility, same_module) {
        return false;
    }
    let mut path = name;
    while let Some((parent, _)) = path.rsplit_once('.') {
        if visibilities
            .get(parent)
            .is_some_and(|visibility| !visibility_is_importable(*visibility, same_module))
        {
            return false;
        }
        path = parent;
    }
    true
}

fn exported_symbols(module: &LoadedModule, same_module: bool) -> Vec<ImportSymbol> {
    let decls = collect_top_level_decls(&module.program);
    let visibilities = declaration_visibilities(&decls);
    let mut out = Vec::new();
    for (name, decl) in decls.functions {
        if visibility_is_importable(decl.visibility, same_module) {
            out.push(ImportSymbol {
                name,
                alias: None,
                span: decl.span,
            });
        }
    }
    for (name, symbol) in decls.globals {
        if symbol.mutable {
            continue;
        }
        if !visibility_is_importable(symbol.visibility, same_module) {
            continue;
        }
        out.push(ImportSymbol {
            name,
            alias: None,
            span: symbol.span,
        });
    }
    for (name, info) in decls.types {
        if declaration_path_is_importable(&name, info.visibility, same_module, &visibilities) {
            out.push(ImportSymbol {
                name,
                alias: None,
                span: info.span,
            });
        }
    }
    for (name, info) in decls.objects {
        if declaration_path_is_importable(&name, info.visibility, same_module, &visibilities) {
            out.push(ImportSymbol {
                name,
                alias: None,
                span: info.span,
            });
        }
    }
    for (name, alias) in decls.aliases {
        if declaration_path_is_importable(&name, alias.visibility, same_module, &visibilities) {
            out.push(ImportSymbol {
                name,
                alias: None,
                span: alias.span,
            });
        }
    }
    out
}

fn exported_object_members(
    module: &LoadedModule,
    object_name: &str,
    same_module: bool,
) -> Vec<ImportSymbol> {
    let decls = collect_top_level_decls(&module.program);
    let Some(info) = decls.objects.get(object_name) else {
        return Vec::new();
    };
    if !visibility_is_importable(info.visibility, same_module) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (name, method) in &info.methods {
        if visibility_is_importable(method.visibility, same_module) {
            out.push(ImportSymbol {
                name: name.clone(),
                alias: None,
                span: method.span,
            });
        }
    }
    out
}

fn resolve_imported_symbol(
    module: &LoadedModule,
    name: &str,
    same_module: bool,
) -> Option<ImportedSymbol> {
    let decls = collect_top_level_decls(&module.program);
    let visibilities = declaration_visibilities(&decls);
    if let Some(decl) = decls.functions.get(name) {
        if visibility_is_importable(decl.visibility, same_module) {
            return Some(ImportedSymbol {
                original_name: name.to_string(),
                object_name: None,
                kind: ImportedKind::Function,
                module_path: module.path.clone(),
            });
        }
    }
    if let Some(symbol) = decls.globals.get(name) {
        if !symbol.mutable && visibility_is_importable(symbol.visibility, same_module) {
            return Some(ImportedSymbol {
                original_name: name.to_string(),
                object_name: None,
                kind: ImportedKind::Value,
                module_path: module.path.clone(),
            });
        }
    }
    if let Some(info) = decls.types.get(name) {
        if declaration_path_is_importable(name, info.visibility, same_module, &visibilities) {
            return Some(ImportedSymbol {
                original_name: name.to_string(),
                object_name: None,
                kind: if info.kind == TypeKind::Interface {
                    ImportedKind::Interface
                } else {
                    ImportedKind::Type
                },
                module_path: module.path.clone(),
            });
        }
    }
    if let Some(info) = decls.objects.get(name) {
        if declaration_path_is_importable(name, info.visibility, same_module, &visibilities) {
            return Some(ImportedSymbol {
                original_name: name.to_string(),
                object_name: None,
                kind: ImportedKind::Object,
                module_path: module.path.clone(),
            });
        }
    }
    if let Some(alias) = decls.aliases.get(name) {
        if declaration_path_is_importable(name, alias.visibility, same_module, &visibilities) {
            return Some(ImportedSymbol {
                original_name: name.to_string(),
                object_name: None,
                kind: ImportedKind::TypeAlias,
                module_path: module.path.clone(),
            });
        }
    }
    let alternatives = if let Some((owner_name, case_name)) = name.rsplit_once('.') {
        decls
            .types
            .get(owner_name)
            .filter(|info| {
                info.kind == TypeKind::Enum
                    && declaration_path_is_importable(
                        owner_name,
                        info.visibility,
                        same_module,
                        &visibilities,
                    )
                    && info.enum_cases.contains_key(case_name)
            })
            .map(|_| vec![(owner_name.to_string(), case_name.to_string())])
            .unwrap_or_default()
    } else {
        decls
            .types
            .iter()
            .filter_map(|(owner_name, info)| {
                (info.kind == TypeKind::Enum
                    && declaration_path_is_importable(
                        owner_name,
                        info.visibility,
                        same_module,
                        &visibilities,
                    )
                    && info.enum_cases.contains_key(name))
                .then_some((owner_name.clone(), name.to_string()))
            })
            .collect::<Vec<_>>()
    };
    if let [(owner_name, case_name)] = alternatives.as_slice() {
        return Some(ImportedSymbol {
            original_name: case_name.clone(),
            object_name: Some(owner_name.clone()),
            kind: ImportedKind::UnionAlternative,
            module_path: module.path.clone(),
        });
    }
    None
}

fn resolve_imported_object_member(
    module: &LoadedModule,
    object_name: &str,
    member_name: &str,
    same_module: bool,
) -> Option<ImportedSymbol> {
    let decls = collect_top_level_decls(&module.program);
    let info = decls.objects.get(object_name)?;
    if !visibility_is_importable(info.visibility, same_module) {
        return None;
    }
    let method = info.methods.get(member_name)?;
    if !visibility_is_importable(method.visibility, same_module) {
        return None;
    }
    Some(ImportedSymbol {
        original_name: member_name.to_string(),
        object_name: Some(object_name.to_string()),
        kind: ImportedKind::Function,
        module_path: module.path.clone(),
    })
}

fn collect_top_level_decls(program: &Program) -> TopLevelDecls {
    let mut decls = TopLevelDecls::default();
    for item in &program.items {
        match item {
            crate::ast::Item::Function(function) => {
                decls.functions.insert(
                    function.name.clone(),
                    DeclSpan {
                        visibility: function.visibility,
                        span: function.span,
                        getter: false,
                        return_type: function.return_type.clone(),
                    },
                );
            }
            crate::ast::Item::Type(decl) => {
                let info = summarize_type(decl);
                if decl.kind == TypeKind::Object {
                    decls.objects.insert(decl.name.clone(), info);
                } else {
                    decls.types.insert(decl.name.clone(), info);
                }
            }
            crate::ast::Item::TypeAlias(alias) => {
                decls.aliases.insert(
                    alias.name.clone(),
                    TypeAliasInfo {
                        visibility: alias.visibility,
                        arity: alias.type_params.len(),
                        span: alias.span,
                    },
                );
            }
            crate::ast::Item::Statement(Stmt::Binding(binding)) => {
                for local in &binding.bindings {
                    if local.name == "_" {
                        continue;
                    }
                    decls.globals.insert(
                        local.name.clone(),
                        Symbol {
                            span: local.span,
                            visibility: binding.visibility,
                            mutable: local.mutable,
                            kind: SymbolKind::GlobalBinding,
                        },
                    );
                }
            }
            _ => {}
        }
    }
    let catalog = decls
        .types
        .iter()
        .chain(decls.objects.iter())
        .map(|(name, info)| (name.clone(), info.clone()))
        .collect::<HashMap<_, _>>();
    for info in decls.types.values_mut().chain(decls.objects.values_mut()) {
        inherit_type_members(info, &catalog, &mut HashSet::new());
    }
    decls
}

fn inherit_type_members(
    info: &mut TypeInfo,
    catalog: &HashMap<String, TypeInfo>,
    seen: &mut HashSet<String>,
) {
    for bound in info.bounds.clone() {
        if !seen.insert(bound.clone()) {
            continue;
        }
        let Some(mut parent) = catalog.get(&bound).cloned() else {
            continue;
        };
        inherit_type_members(&mut parent, catalog, seen);
        for field in parent.fields {
            if !info.fields.iter().any(|own| own.name == field.name) {
                info.fields.push(field);
            }
        }
        for (name, method) in parent.methods {
            info.methods.entry(name).or_insert(method);
        }
    }
}

fn summarize_type(decl: &TypeDecl) -> TypeInfo {
    let mut fields = Vec::new();
    let mut methods = HashMap::new();
    let mut enum_cases = HashMap::new();
    for member in &decl.members {
        match member {
            TypeMember::Field(field) => {
                fields.push(SymbolicField::from_field(field));
            }
            TypeMember::Method(method) => {
                methods.insert(
                    method.name.clone(),
                    DeclSpan {
                        visibility: method.visibility,
                        span: method.span,
                        getter: method.getter,
                        return_type: method.return_type.clone(),
                    },
                );
            }
            TypeMember::Case(case) => {
                enum_cases.insert(case.name.clone(), case.span);
            }
        }
    }
    TypeInfo {
        kind: decl.kind,
        visibility: decl.visibility,
        arity: decl.type_params.len(),
        span: decl.span,
        bounds: decl
            .with_bounds
            .iter()
            .chain(decl.mixins.iter().map(|mixin| &mixin.target))
            .filter_map(type_ref_name)
            .map(str::to_string)
            .collect(),
        fields,
        methods,
        enum_cases,
    }
}

struct Resolver<'a> {
    module: &'a LoadedModule,
    modules: &'a HashMap<PathBuf, LoadedModule>,
    ambient: &'a AmbientRegistry,
    diagnostics: Vec<Diagnostic>,
    scopes: Vec<HashMap<String, Symbol>>,
    type_scopes: Vec<HashMap<String, crate::source::Span>>,
    globals: HashMap<String, Symbol>,
    functions: HashMap<String, crate::source::Span>,
    types: HashMap<String, TypeInfo>,
    objects: HashMap<String, TypeInfo>,
    aliases: HashMap<String, TypeAliasInfo>,
    enum_case_values: HashMap<String, Vec<String>>,
    imported_values: HashMap<String, Symbol>,
    imported_functions: HashMap<String, crate::source::Span>,
    imported_types: HashMap<String, TypeInfo>,
    imported_objects: HashMap<String, TypeInfo>,
    imported_aliases: HashMap<String, TypeAliasInfo>,
    modules_by_alias: HashMap<String, ModuleNamespace>,
    field_hint_scopes: Vec<FieldHintScope>,
    method_hint_scopes: Vec<HashSet<String>>,
    getter_hint_scopes: Vec<HashSet<String>>,
    binding_initializer_names: Vec<HashSet<String>>,
    declared_symbol_types: HashMap<usize, TypeRef>,
    current_type_paths: Vec<String>,
    loop_depth: usize,
    current_constructor: bool,
    definition_offset: Option<usize>,
    definition: Option<DefinitionTarget>,
    definition_references: Option<HashMap<(usize, usize), DefinitionTarget>>,
}

impl<'a> Resolver<'a> {
    fn new(
        _path: &'a str,
        module: &'a LoadedModule,
        modules: &'a HashMap<PathBuf, LoadedModule>,
        ambient: &'a AmbientRegistry,
    ) -> Self {
        Self {
            module,
            modules,
            ambient,
            diagnostics: Vec::new(),
            scopes: Vec::new(),
            type_scopes: Vec::new(),
            globals: HashMap::new(),
            functions: HashMap::new(),
            types: HashMap::new(),
            objects: HashMap::new(),
            aliases: HashMap::new(),
            enum_case_values: HashMap::new(),
            imported_values: HashMap::new(),
            imported_functions: HashMap::new(),
            imported_types: HashMap::new(),
            imported_objects: HashMap::new(),
            imported_aliases: HashMap::new(),
            modules_by_alias: HashMap::new(),
            field_hint_scopes: Vec::new(),
            method_hint_scopes: Vec::new(),
            getter_hint_scopes: Vec::new(),
            binding_initializer_names: Vec::new(),
            declared_symbol_types: HashMap::new(),
            current_type_paths: Vec::new(),
            loop_depth: 0,
            current_constructor: false,
            definition_offset: None,
            definition: None,
            definition_references: None,
        }
    }

    // resolve performs the main structural pass: collect top-level declarations,
    // install imports, resolve globals in declaration order, then walk bodies.
    fn resolve(&mut self) {
        self.install_imports();
        self.collect_top_level_decls();
        self.resolve_import_definitions();
        self.resolve_globals();
        self.resolve_items();
    }

    fn into_diagnostics(self) -> Vec<Diagnostic> {
        self.diagnostics
    }

    fn collect_top_level_decls(&mut self) {
        for item in &self.module.program.items {
            match item {
                crate::ast::Item::Function(function) => {
                    if let Some(previous) = self.functions.get(&function.name) {
                        self.add_duplicate(
                            "duplicate_function",
                            format!("duplicate function '{}'", function.name),
                            function.span,
                            *previous,
                        );
                    } else {
                        self.functions.insert(function.name.clone(), function.span);
                    }
                }
                crate::ast::Item::Type(decl) => {
                    let info = summarize_type(decl);
                    let previous = if decl.kind == TypeKind::Object {
                        self.objects.get(&decl.name).map(|info| info.span)
                    } else {
                        self.types.get(&decl.name).map(|info| info.span)
                    }
                    .or_else(|| self.aliases.get(&decl.name).map(|info| info.span));
                    if let Some(previous) = previous {
                        self.add_duplicate(
                            "duplicate_type",
                            format!("duplicate type '{}'", decl.name),
                            decl.span,
                            previous,
                        );
                    } else {
                        if decl.kind == TypeKind::Object {
                            self.objects.insert(decl.name.clone(), info);
                        } else {
                            if decl.kind == TypeKind::Enum {
                                for member in &decl.members {
                                    if let TypeMember::Case(case) = member {
                                        self.enum_case_values
                                            .entry(case.name.clone())
                                            .or_default()
                                            .push(decl.name.clone());
                                    }
                                }
                            }
                            self.types.insert(decl.name.clone(), info);
                        }
                    }
                }
                crate::ast::Item::TypeAlias(alias) => {
                    let previous = self
                        .aliases
                        .get(&alias.name)
                        .map(|info| info.span)
                        .or_else(|| self.types.get(&alias.name).map(|info| info.span))
                        .or_else(|| self.objects.get(&alias.name).map(|info| info.span));
                    if let Some(previous) = previous {
                        self.add_duplicate(
                            "duplicate_type",
                            format!("duplicate type '{}'", alias.name),
                            alias.span,
                            previous,
                        );
                    } else {
                        self.aliases.insert(
                            alias.name.clone(),
                            TypeAliasInfo {
                                visibility: alias.visibility,
                                arity: alias.type_params.len(),
                                span: alias.span,
                            },
                        );
                    }
                }
                crate::ast::Item::Statement(Stmt::Binding(binding)) => {
                    for annotation_binding in &binding.bindings {
                        self.resolve_type_ref(annotation_binding.ty.as_ref());
                    }
                }
                _ => {}
            }
        }
    }

    // install_imports exposes module aliases and direct imports before
    // resolution so later identifier lookup can treat them as ordinary names.
    fn install_imports(&mut self) {
        for (alias, module_path) in &self.module.imports {
            let Some(module) = self.modules.get(module_path) else {
                continue;
            };
            let same_module = self.module.program.module.as_ref().is_some_and(|current| {
                module
                    .program
                    .module
                    .as_ref()
                    .is_some_and(|imported| imported.name == current.name)
            });
            let decls = collect_top_level_decls(&module.program);
            let visibilities = declaration_visibilities(&decls);
            let namespace = ModuleNamespace {
                functions: decls
                    .functions
                    .into_iter()
                    .filter_map(|(name, decl)| {
                        visibility_is_importable(decl.visibility, same_module)
                            .then_some((name, decl.span))
                    })
                    .collect(),
                globals: decls
                    .globals
                    .into_iter()
                    .filter(|(_, symbol)| {
                        !symbol.mutable && visibility_is_importable(symbol.visibility, same_module)
                    })
                    .collect(),
                types: decls
                    .types
                    .into_iter()
                    .filter(|(name, info)| {
                        declaration_path_is_importable(
                            name,
                            info.visibility,
                            same_module,
                            &visibilities,
                        )
                    })
                    .collect(),
                objects: decls
                    .objects
                    .into_iter()
                    .filter(|(name, info)| {
                        declaration_path_is_importable(
                            name,
                            info.visibility,
                            same_module,
                            &visibilities,
                        )
                    })
                    .collect(),
                aliases: decls
                    .aliases
                    .into_iter()
                    .filter(|(name, info)| {
                        declaration_path_is_importable(
                            name,
                            info.visibility,
                            same_module,
                            &visibilities,
                        )
                    })
                    .collect(),
            };
            self.modules_by_alias.insert(alias.clone(), namespace);
        }

        for (local_name, symbol) in &self.module.symbol_imports {
            let Some(module) = self.modules.get(&symbol.module_path) else {
                continue;
            };
            let decls = collect_top_level_decls(&module.program);
            let same_module = self.module.program.module.as_ref().is_some_and(|current| {
                module
                    .program
                    .module
                    .as_ref()
                    .is_some_and(|imported| imported.name == current.name)
            });
            match symbol.kind {
                ImportedKind::Function => {
                    let span = if let Some(object_name) = symbol.object_name.as_deref() {
                        decls
                            .objects
                            .get(object_name)
                            .and_then(|info| info.methods.get(&symbol.original_name))
                            .map(|decl| decl.span)
                    } else {
                        decls
                            .functions
                            .get(&symbol.original_name)
                            .map(|decl| decl.span)
                    };
                    if let Some(span) = span {
                        self.imported_functions.insert(local_name.clone(), span);
                    }
                }
                ImportedKind::Value => {
                    if let Some(sym) = decls.globals.get(&symbol.original_name) {
                        self.imported_values.insert(local_name.clone(), *sym);
                    }
                }
                ImportedKind::UnionAlternative => {
                    if let Some(owner_name) = symbol.object_name.as_deref()
                        && let Some(span) = decls
                            .types
                            .get(owner_name)
                            .and_then(|info| info.enum_cases.get(&symbol.original_name))
                    {
                        self.imported_values.insert(
                            local_name.clone(),
                            Symbol {
                                span: *span,
                                visibility: Visibility::Default,
                                mutable: false,
                                kind: SymbolKind::EnumCase,
                            },
                        );
                    }
                }
                ImportedKind::Type | ImportedKind::Interface => {
                    if let Some(info) = decls.types.get(&symbol.original_name) {
                        self.imported_types.insert(local_name.clone(), info.clone());
                    }
                    self.install_imported_nested_types(
                        local_name,
                        &symbol.original_name,
                        &decls,
                        same_module,
                    );
                }
                ImportedKind::Object => {
                    if let Some(info) = decls.objects.get(&symbol.original_name) {
                        self.imported_objects
                            .insert(local_name.clone(), info.clone());
                    }
                    self.install_imported_nested_types(
                        local_name,
                        &symbol.original_name,
                        &decls,
                        same_module,
                    );
                }
                ImportedKind::TypeAlias => {
                    if let Some(info) = decls.aliases.get(&symbol.original_name) {
                        self.imported_aliases
                            .insert(local_name.clone(), info.clone());
                    }
                }
            }
        }
    }

    fn resolve_import_definitions(&mut self) {
        for import in &self.module.program.imports {
            for symbol in &import.symbols {
                let local_name = symbol.alias.as_deref().unwrap_or(&symbol.name);
                let target = self.identifier_definition(local_name);
                self.record_definition(symbol.span, target);
            }
        }
    }

    fn install_imported_nested_types(
        &mut self,
        local_name: &str,
        original_name: &str,
        declarations: &TopLevelDecls,
        same_module: bool,
    ) {
        let prefix = format!("{original_name}.");
        let visibilities = declaration_visibilities(declarations);
        for (name, info) in &declarations.types {
            let Some(suffix) = name.strip_prefix(&prefix) else {
                continue;
            };
            if declaration_path_is_importable(name, info.visibility, same_module, &visibilities) {
                self.imported_types
                    .insert(format!("{local_name}.{suffix}"), info.clone());
            }
        }
        for (name, info) in &declarations.objects {
            let Some(suffix) = name.strip_prefix(&prefix) else {
                continue;
            };
            if declaration_path_is_importable(name, info.visibility, same_module, &visibilities) {
                self.imported_objects
                    .insert(format!("{local_name}.{suffix}"), info.clone());
            }
        }
        for (name, info) in &declarations.aliases {
            let Some(suffix) = name.strip_prefix(&prefix) else {
                continue;
            };
            if declaration_path_is_importable(name, info.visibility, same_module, &visibilities) {
                self.imported_aliases
                    .insert(format!("{local_name}.{suffix}"), info.clone());
            }
        }
    }

    // resolve_globals keeps top-level value initializers declaration-ordered so
    // earlier globals are visible and later ones are not.
    fn resolve_globals(&mut self) {
        self.push_scope();
        for item in &self.module.program.items {
            let crate::ast::Item::Statement(Stmt::Binding(binding)) = item else {
                continue;
            };
            for value in &binding.values {
                self.resolve_expr(value);
            }
            self.remember_binding_value_types(&binding.bindings, &binding.values);
            for local in &binding.bindings {
                self.resolve_type_ref(local.ty.as_ref());
                self.remember_declared_type(local.span, local.ty.as_ref());
                if local.name == "_" {
                    continue;
                }
                if let Some(previous) = self.globals.get(&local.name) {
                    self.add_duplicate(
                        "duplicate_binding",
                        format!("duplicate binding '{}'", local.name),
                        local.span,
                        previous.span,
                    );
                    continue;
                }
                self.globals.insert(
                    local.name.clone(),
                    Symbol {
                        span: local.span,
                        visibility: binding.visibility,
                        mutable: local.mutable,
                        kind: SymbolKind::GlobalBinding,
                    },
                );
            }
        }
        self.pop_scope();
    }

    fn resolve_items(&mut self) {
        self.push_scope();
        for item in &self.module.program.items {
            match item {
                crate::ast::Item::Function(function) => self.resolve_function(function),
                crate::ast::Item::TypeAlias(alias) => {
                    if let Some((owner, _)) = alias.name.rsplit_once('.') {
                        self.current_type_paths.push(owner.to_string());
                    }
                    self.push_type_scope();
                    for param in &alias.type_params {
                        self.define_type_param(param);
                    }
                    self.resolve_type_parameter_bounds(&alias.type_params);
                    self.resolve_generic_conditions(&alias.type_conditions);
                    self.resolve_type_ref(Some(&alias.target));
                    self.pop_type_scope();
                    if alias.name.contains('.') {
                        self.current_type_paths.pop();
                    }
                }
                crate::ast::Item::Type(decl) => self.resolve_type_decl(decl),
                crate::ast::Item::Extension(block) => self.resolve_extension(block),
                crate::ast::Item::Statement(Stmt::Binding(_)) => {}
                crate::ast::Item::Statement(statement) => self.resolve_stmt(statement),
            }
        }
        self.pop_scope();
    }

    fn resolve_annotations(&mut self, annotations: &[Annotation]) {
        for annotation in annotations {
            self.validate_annotation_expr(&annotation.value);
            self.resolve_expr(&annotation.value);
        }
    }

    fn validate_annotation_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Call { callee, args, .. } => {
                if member_segments(callee).is_none() {
                    self.add_error(
                        "invalid_annotation",
                        "annotation must name an annotation type",
                        callee.span(),
                    );
                }
                for arg in args {
                    self.validate_annotation_value(&arg.value);
                }
            }
            Expr::Identifier { .. } | Expr::Member { .. } => {}
            Expr::Group { inner, .. } => self.validate_annotation_expr(inner),
            _ => self.add_error(
                "invalid_annotation",
                "annotation must be a name or a call with literal/static arguments",
                expr.span(),
            ),
        }
    }

    fn validate_annotation_value(&mut self, expr: &Expr) {
        if !self.is_annotation_static_value(expr) {
            self.add_error(
                "invalid_annotation_value",
                "annotation arguments must be literals, stable constants, or constant expressions",
                expr.span(),
            );
        }
    }

    fn is_annotation_static_value(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Integer { .. }
            | Expr::Float { .. }
            | Expr::Decimal { .. }
            | Expr::String { .. }
            | Expr::Bool { .. }
            | Expr::Unit { .. } => true,
            Expr::Group { inner, .. } => self.is_annotation_static_value(inner),
            Expr::Spread { .. } => false,
            Expr::ListLiteral { items, .. } | Expr::ExprList { items, .. } => items
                .iter()
                .all(|item| self.is_annotation_static_value(item)),
            Expr::ContextualNew { .. } => false,
            Expr::RecordLiteral { fields, values, .. } => {
                fields
                    .iter()
                    .all(|field| self.is_annotation_static_value(&field.value))
                    && values
                        .iter()
                        .all(|value| self.is_annotation_static_value(value))
            }
            Expr::Identifier { name, .. } => {
                self.lookup_global_value(name)
                    .is_some_and(|symbol| !symbol.mutable)
                    || !self.bare_union_alternative_owners(name).is_empty()
            }
            Expr::Member { .. } => self.is_stable_annotation_member(expr),
            Expr::Unary {
                op: crate::ast::UnaryOp::OptionWrap,
                ..
            } => false,
            Expr::Unary { expr, .. } => self.is_annotation_static_value(expr),
            Expr::Binary {
                left, op, right, ..
            } => {
                is_annotation_constant_binary_op(*op)
                    && self.is_annotation_static_value(left)
                    && self.is_annotation_static_value(right)
            }
            _ => false,
        }
    }

    fn is_stable_annotation_member(&self, expr: &Expr) -> bool {
        let Some(segments) = member_segments(expr) else {
            return false;
        };
        match segments.as_slice() {
            [owner_name, member_name] => {
                if let Some(namespace) = self.modules_by_alias.get(owner_name) {
                    namespace
                        .globals
                        .get(member_name)
                        .is_some_and(|symbol| !symbol.mutable)
                } else {
                    self.lookup_type(owner_name).is_some_and(|info| {
                        info.kind == TypeKind::Enum && info.enum_cases.contains_key(member_name)
                    }) || self
                        .lookup_object_info(owner_name)
                        .and_then(|info| {
                            info.fields
                                .iter()
                                .find(|field| field.name.as_str() == member_name)
                        })
                        .is_some_and(|field| !field.mutable)
                }
            }
            [module_name, object_name, field_name] => {
                self.modules_by_alias
                    .get(module_name)
                    .and_then(|namespace| namespace.objects.get(object_name))
                    .and_then(|info| {
                        info.fields
                            .iter()
                            .find(|field| field.name.as_str() == field_name)
                    })
                    .is_some_and(|field| !field.mutable)
                    || self
                        .modules_by_alias
                        .get(module_name)
                        .and_then(|namespace| namespace.types.get(object_name))
                        .is_some_and(|info| {
                            info.kind == TypeKind::Enum && info.enum_cases.contains_key(field_name)
                        })
            }
            _ => false,
        }
    }

    fn resolve_function(&mut self, function: &FunctionDecl) {
        self.resolve_annotations(&function.annotations);
        self.push_type_scope();
        for param in &function.type_params {
            self.define_type_param(param);
        }
        self.resolve_type_parameter_bounds(&function.type_params);
        self.resolve_generic_conditions(&function.type_conditions);
        self.resolve_type_ref(function.return_type.as_ref());
        self.push_scope();
        for param in &function.params {
            self.resolve_type_ref(param.ty.as_ref());
            self.remember_declared_type(param.span, param.ty.as_ref());
            self.define_value(
                param.name.as_str(),
                param.span,
                false,
                SymbolKind::Parameter(ParameterKind::Function),
                "duplicate_parameter",
                format!("duplicate parameter '{}'", param.name),
                true,
            );
        }
        self.resolve_callable_body(&function.body);
        self.pop_scope();
        self.pop_type_scope();
    }

    fn resolve_type_decl(&mut self, decl: &TypeDecl) {
        self.resolve_annotations(&decl.annotations);
        self.current_type_paths.push(decl.name.clone());
        self.push_type_scope();
        for param in &decl.type_params {
            self.define_type_param(param);
        }
        self.resolve_type_parameter_bounds(&decl.type_params);
        self.resolve_generic_conditions(&decl.type_conditions);
        for bound in &decl.with_bounds {
            self.resolve_type_ref(Some(bound));
        }
        for mixin in &decl.mixins {
            self.resolve_type_ref_with_mixin(Some(&mixin.target), true);
        }
        for member in &decl.members {
            match member {
                TypeMember::Field(field) => {
                    self.resolve_annotations(&field.annotations);
                    self.resolve_type_ref(field.ty.as_ref());
                }
                TypeMember::Case(case) => {
                    self.resolve_annotations(&case.annotations);
                    for field in &case.fields {
                        self.resolve_annotations(&field.annotations);
                        self.resolve_type_ref(field.ty.as_ref());
                        if let Some(initializer) = &field.initializer {
                            self.resolve_expr(initializer);
                        }
                    }
                }
                TypeMember::Method(_) => {}
            }
        }

        self.push_scope();
        self.push_field_hints(
            decl.kind,
            decl.members.iter().filter_map(|member| match member {
                TypeMember::Field(field) => Some(field.name.as_str()),
                _ => None,
            }),
        );
        if decl.kind != TypeKind::Enum {
            self.define_value(
                "this",
                decl.span,
                false,
                SymbolKind::This,
                "duplicate_binding",
                "duplicate binding 'this'".to_string(),
                true,
            );
            for adoption in &decl.mixins {
                if let Some(alias) = &adoption.alias {
                    self.define_value(
                        &alias.name,
                        alias.span,
                        false,
                        SymbolKind::MixinAlias,
                        "duplicate_mixin_alias",
                        format!("duplicate mixin alias '{}'", alias.name),
                        true,
                    );
                    self.remember_declared_type(alias.span, Some(&adoption.target));
                }
            }
            for member in &decl.members {
                if let TypeMember::Field(field) = member {
                    if let Some(initializer) = &field.initializer {
                        self.resolve_expr(initializer);
                    }
                }
            }
            for mixin in &decl.mixins {
                for arg in &mixin.args {
                    self.resolve_expr(&arg.value);
                }
            }
        }
        if decl.kind == TypeKind::Enum {
            for member in &decl.members {
                if let TypeMember::Case(case) = member {
                    self.define_value(
                        case.name.as_str(),
                        case.span,
                        false,
                        SymbolKind::EnumCase,
                        "duplicate_binding",
                        format!("duplicate binding '{}'", case.name),
                        false,
                    );
                }
            }
        }
        let mut inherited_methods = HashMap::new();
        let mut pending = decl
            .with_bounds
            .iter()
            .chain(decl.mixins.iter().map(|mixin| &mixin.target))
            .filter_map(type_ref_name)
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mut seen = HashSet::new();
        while let Some(name) = pending.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            if let Some(info) = self.lookup_type(&name) {
                inherited_methods.extend(info.methods.clone());
                pending.extend(info.bounds.clone());
            }
        }
        let mut method_hints = inherited_methods.keys().cloned().collect::<HashSet<_>>();
        let mut getter_hints = inherited_methods
            .iter()
            .filter(|(_, member)| member.getter)
            .map(|(name, _)| name.clone())
            .collect::<HashSet<_>>();
        method_hints.extend(
            decl.members
                .iter()
                .filter_map(|member| match member {
                    TypeMember::Method(method) => Some(method.name.as_str()),
                    _ => None,
                })
                .map(str::to_string),
        );
        getter_hints.extend(
            decl.members
                .iter()
                .filter_map(|member| match member {
                    TypeMember::Method(method) if method.getter => Some(method.name.as_str()),
                    _ => None,
                })
                .map(str::to_string),
        );
        self.push_method_hints(method_hints.iter().map(String::as_str));
        self.push_getter_hints(getter_hints.iter().map(String::as_str));
        for member in &decl.members {
            match member {
                TypeMember::Method(method) => self.resolve_method(method),
                TypeMember::Case(case) => {
                    if !case.fields.is_empty() {
                        self.push_scope();
                        for field in &case.fields {
                            self.remember_declared_type(field.span, field.ty.as_ref());
                            self.define_value(
                                field.name.as_str(),
                                field.span,
                                field.mutable,
                                SymbolKind::Binding,
                                "duplicate_binding",
                                format!("duplicate binding '{}'", field.name),
                                true,
                            );
                        }
                        self.pop_scope();
                    }
                    if !case.methods.is_empty() {
                        // An alternative's own members resolve like a class body:
                        // its fields are implicit receivers and its methods and
                        // getters join the union-wide hints.
                        self.push_scope();
                        self.push_field_hints(
                            case.kind,
                            case.fields.iter().map(|field| field.name.as_str()),
                        );
                        self.push_method_hints(
                            method_hints
                                .iter()
                                .map(String::as_str)
                                .chain(case.methods.iter().map(|method| method.name.as_str())),
                        );
                        self.push_getter_hints(
                            getter_hints.iter().map(String::as_str).chain(
                                case.methods
                                    .iter()
                                    .filter(|method| method.getter)
                                    .map(|method| method.name.as_str()),
                            ),
                        );
                        for method in &case.methods {
                            self.resolve_method(method);
                        }
                        self.pop_getter_hints();
                        self.pop_method_hints();
                        self.pop_field_hints();
                        self.pop_scope();
                    }
                }
                TypeMember::Field(_) => {}
            }
        }
        self.pop_getter_hints();
        self.pop_method_hints();
        self.pop_field_hints();
        self.pop_scope();
        self.pop_type_scope();
        self.current_type_paths.pop();
    }

    fn resolve_extension(&mut self, block: &ExtensionBlock) {
        self.push_type_scope();
        self.install_extension_target_type_params(&block.target);
        self.resolve_extension_target(block);
        let target_name = type_ref_name(&block.target);
        let target_fields = target_name.and_then(|name| self.lookup_type(name).cloned());

        self.push_scope();
        if let Some(info) = &target_fields {
            self.push_field_hints(
                info.kind,
                info.fields
                    .iter()
                    .filter(|field| field.visibility != Visibility::Private)
                    .map(|field| field.name.as_str()),
            );
        } else {
            self.push_field_hints(TypeKind::Class, std::iter::empty());
        }
        self.push_method_hints(
            target_fields
                .iter()
                .flat_map(|info| info.methods.keys().map(String::as_str)),
        );
        self.push_getter_hints(
            target_fields
                .iter()
                .flat_map(|info| {
                    info.methods
                        .iter()
                        .filter_map(|(name, method)| method.getter.then_some(name.as_str()))
                })
                .chain(
                    block
                        .methods
                        .iter()
                        .filter(|method| method.getter)
                        .map(|method| method.name.as_str()),
                ),
        );
        for method in &block.methods {
            self.resolve_method(method);
        }
        self.pop_getter_hints();
        self.pop_method_hints();
        self.pop_field_hints();
        self.pop_scope();
        self.pop_type_scope();
    }

    fn install_extension_target_type_params(&mut self, target: &TypeRef) {
        if let TypeRef::Named { args, .. } = target {
            for arg in args {
                if let TypeRef::Named { name, args, span } = arg {
                    if args.is_empty() {
                        self.current_type_scope().insert(name.clone(), *span);
                    }
                }
            }
        }
    }

    fn resolve_extension_target(&mut self, block: &ExtensionBlock) {
        let target = &block.target;
        match target {
            TypeRef::Named { name, args, span } => {
                for arg in args {
                    self.resolve_type_ref(Some(arg));
                }
                if is_builtin_extension_target(name) {
                    if !args.is_empty() {
                        self.add_error(
                            "invalid_type_arity",
                            format!("builtin type '{}' expects no type arguments", name),
                            *span,
                        );
                    }
                    return;
                }
                let Some(info) = self.lookup_type(name).cloned() else {
                    self.add_error(
                        "undefined_type",
                        format!("undefined extension target '{}'", name),
                        *span,
                    );
                    return;
                };
                if matches!(info.kind, TypeKind::Annotation | TypeKind::Object) {
                    self.add_error(
                        "invalid_extension_target",
                        format!(
                            "extension target '{}' must be a class, shape, enum, or interface",
                            name
                        ),
                        *span,
                    );
                }
                if args.len() != info.arity {
                    self.add_error(
                        "invalid_type_arity",
                        format!(
                            "type '{}' expects {} type arguments",
                            name,
                            arity_label(info.arity)
                        ),
                        *span,
                    );
                }
            }
            other => self.resolve_type_ref(Some(other)),
        }
    }

    fn define_implicit_this(&mut self, span: Option<crate::source::Span>) {
        if let Some(span) = span {
            self.define_value(
                "this",
                span,
                false,
                SymbolKind::This,
                "duplicate_binding",
                "duplicate binding 'this'".to_string(),
                true,
            );
        }
    }

    fn resolve_method(&mut self, method: &MethodDecl) {
        self.resolve_annotations(&method.annotations);
        let is_constructor = method.name == "new";
        let previous_constructor = self.current_constructor;
        self.current_constructor = is_constructor;
        self.push_type_scope();
        for param in &method.type_params {
            self.define_type_param(param);
        }
        self.resolve_type_parameter_bounds(&method.type_params);
        self.resolve_generic_conditions(&method.type_conditions);
        self.resolve_type_ref(method.return_type.as_ref());
        self.push_scope();
        self.define_implicit_this(Some(method.span));
        let param_kind = self.method_parameter_kind(is_constructor);
        for param in &method.params {
            self.resolve_type_ref(param.ty.as_ref());
            self.remember_declared_type(param.span, param.ty.as_ref());
            self.define_value(
                param.name.as_str(),
                param.span,
                false,
                SymbolKind::Parameter(param_kind),
                "duplicate_parameter",
                format!("duplicate parameter '{}'", param.name),
                is_constructor,
            );
        }
        if let Some(body) = &method.body {
            self.resolve_callable_body(body);
        }
        self.pop_scope();
        self.pop_type_scope();
        self.current_constructor = previous_constructor;
    }

    fn resolve_callable_body(&mut self, body: &CallableBody) {
        match body {
            CallableBody::Block(block) => self.resolve_block(block),
            CallableBody::Expr(expr) => self.resolve_expr(expr),
        }
    }

    fn resolve_block(&mut self, block: &Block) {
        self.push_scope();
        for statement in &block.statements {
            self.resolve_stmt(statement);
        }
        self.pop_scope();
    }

    // resolve_stmt owns lexical-scope creation and the declaration-before-use
    // rules for bindings, loops, match arms, and local functions.
    fn resolve_stmt(&mut self, statement: &Stmt) {
        match statement {
            Stmt::Binding(binding) => {
                self.binding_initializer_names.push(
                    binding
                        .bindings
                        .iter()
                        .map(|local| local.name.clone())
                        .collect(),
                );
                for value in &binding.values {
                    self.resolve_expr(value);
                }
                self.binding_initializer_names.pop();
                self.remember_binding_value_types(&binding.bindings, &binding.values);
                for local in &binding.bindings {
                    self.resolve_type_ref(local.ty.as_ref());
                    self.remember_declared_type(local.span, local.ty.as_ref());
                    self.define_binding(local, "duplicate_binding");
                }
            }
            Stmt::PatternBinding(stmt) => self.resolve_pattern_binding(stmt),
            Stmt::Assignment(assignment) => self.resolve_assignment(assignment),
            Stmt::If(stmt) => self.resolve_if_stmt(stmt),
            Stmt::Match(stmt) => {
                self.resolve_expr(&stmt.value);
                for case in &stmt.cases {
                    self.resolve_match_case(case);
                }
            }
            Stmt::Loop(LoopStmt {
                condition, body, ..
            }) => {
                self.push_scope();
                self.resolve_expr(condition);
                self.loop_depth += 1;
                self.resolve_block(body);
                self.loop_depth -= 1;
                self.pop_scope();
            }
            Stmt::For(ForStmt { bindings, body, .. }) => {
                self.push_scope();
                for binding in bindings {
                    self.resolve_for_binding(binding);
                }
                self.loop_depth += 1;
                self.resolve_block(body);
                self.loop_depth -= 1;
                self.pop_scope();
            }
            Stmt::Defer(stmt) => match &stmt.action {
                crate::ast::DeferAction::Call(expr) => self.resolve_expr(expr),
                crate::ast::DeferAction::Block(block) => self.resolve_block(block),
            },
            Stmt::LetElse(stmt) => self.resolve_let_else(stmt),
            Stmt::Return(return_stmt) => {
                if let Some(value) = &return_stmt.value {
                    self.resolve_expr(value);
                }
            }
            Stmt::Break(break_stmt) => {
                if self.loop_depth == 0 {
                    self.add_error(
                        "invalid_break",
                        "break used outside of a loop",
                        break_stmt.span,
                    );
                }
            }
            Stmt::Continue(continue_stmt) => {
                if self.loop_depth == 0 {
                    self.add_error(
                        "invalid_continue",
                        "continue used outside of a loop",
                        continue_stmt.span,
                    );
                }
            }
            Stmt::Yield(stmt) => {
                if self.loop_depth == 0 {
                    self.add_error("invalid_yield", "yield used outside of a loop", stmt.span);
                }
                self.resolve_expr(&stmt.value);
            }
            Stmt::Expr(ExprStmt { expr, .. }) => self.resolve_expr(expr),
            Stmt::LocalFunction(function) => {
                self.define_local_value(
                    function.name.as_str(),
                    function.span,
                    false,
                    SymbolKind::Binding,
                    "duplicate_binding",
                    format!("duplicate binding '{}'", function.name),
                    false,
                );
                self.resolve_local_function(function);
            }
        }
    }

    fn resolve_local_function(&mut self, function: &FunctionDecl) {
        self.push_type_scope();
        for param in &function.type_params {
            self.define_type_param(param);
        }
        self.resolve_type_parameter_bounds(&function.type_params);
        self.resolve_generic_conditions(&function.type_conditions);
        self.resolve_type_ref(function.return_type.as_ref());
        self.push_scope();
        for param in &function.params {
            self.resolve_type_ref(param.ty.as_ref());
            self.remember_declared_type(param.span, param.ty.as_ref());
            self.define_value(
                param.name.as_str(),
                param.span,
                false,
                SymbolKind::Parameter(ParameterKind::Function),
                "duplicate_parameter",
                format!("duplicate parameter '{}'", param.name),
                false,
            );
        }
        self.resolve_callable_body(&function.body);
        self.pop_scope();
        self.pop_type_scope();
    }

    fn resolve_if_stmt(&mut self, stmt: &IfStmt) {
        if !stmt.condition_clauses.is_empty() {
            self.push_scope();
            for clause in &stmt.condition_clauses {
                match clause {
                    IfConditionClause::Let(clause) => {
                        self.resolve_expr(&clause.value);
                        self.resolve_pattern(&clause.pattern);
                    }
                    IfConditionClause::Expr(condition) => self.resolve_expr(condition),
                }
            }
            for statement in &stmt.then_block.statements {
                self.resolve_stmt(statement);
            }
            self.pop_scope();
        } else if !stmt.pattern_clauses.is_empty() {
            self.push_scope();
            for clause in &stmt.pattern_clauses {
                self.resolve_expr(&clause.value);
                self.resolve_pattern(&clause.pattern);
            }
            for statement in &stmt.then_block.statements {
                self.resolve_stmt(statement);
            }
            self.pop_scope();
        } else if let Some(value) = &stmt.pattern_value {
            self.resolve_expr(value);
            self.push_scope();
            if let Some(pattern) = &stmt.pattern {
                self.resolve_pattern(pattern);
            }
            for statement in &stmt.then_block.statements {
                self.resolve_stmt(statement);
            }
            self.pop_scope();
        } else if let Some(value) = &stmt.binding_value {
            self.resolve_expr(value);
            self.push_scope();
            for binding in &stmt.bindings {
                self.define_binding(binding, "duplicate_binding");
            }
            for statement in &stmt.then_block.statements {
                self.resolve_stmt(statement);
            }
            self.pop_scope();
        } else if let Some(condition) = &stmt.condition {
            self.resolve_expr(condition);
            self.resolve_block(&stmt.then_block);
        }
        if let Some(else_branch) = &stmt.else_branch {
            self.resolve_else_branch(else_branch);
        }
    }

    fn resolve_let_else(&mut self, stmt: &LetElseStmt) {
        self.resolve_block(&stmt.else_block);
        if !stmt.clauses.is_empty() {
            for clause in &stmt.clauses {
                self.resolve_expr(&clause.value);
                self.resolve_pattern(&clause.pattern);
            }
            return;
        }
        self.resolve_expr(&stmt.value);
        self.resolve_pattern(&stmt.pattern);
    }

    fn resolve_pattern_binding(&mut self, stmt: &PatternBindingStmt) {
        if !stmt.clauses.is_empty() {
            for clause in &stmt.clauses {
                self.resolve_expr(&clause.value);
                self.resolve_pattern(&clause.pattern);
            }
            return;
        }
        self.resolve_expr(&stmt.value);
        self.resolve_pattern(&stmt.pattern);
    }

    fn resolve_else_branch(&mut self, branch: &ElseBranch) {
        match branch {
            ElseBranch::If(stmt) => self.resolve_if_stmt(stmt),
            ElseBranch::Block(block) => self.resolve_block(block),
        }
    }

    fn resolve_match_case(&mut self, case: &MatchCase) {
        self.push_scope();
        self.resolve_pattern(&case.pattern);
        if let Some(guard) = &case.guard {
            self.resolve_expr(guard);
        }
        match &case.body {
            MatchCaseBody::Block(block) => {
                for statement in &block.statements {
                    self.resolve_stmt(statement);
                }
            }
            MatchCaseBody::Expr(expr) => self.resolve_expr(expr),
        }
        self.pop_scope();
    }

    fn resolve_for_binding(&mut self, binding: &ForBinding) {
        if let Some(iterable) = &binding.iterable {
            self.resolve_expr(iterable);
        }
        for value in &binding.values {
            self.resolve_expr(value);
        }
        if let Some(pattern) = &binding.pattern {
            self.resolve_pattern(pattern);
            return;
        }
        if let [local] = binding.bindings.as_slice()
            && local.ty.is_none()
            && let Some(item_type) = binding
                .iterable
                .as_ref()
                .and_then(|iterable| self.receiver_type_ref(iterable))
                .and_then(iterable_item_type)
        {
            self.declared_symbol_types
                .insert(local.span.start, item_type);
        }
        for local in &binding.bindings {
            self.resolve_type_ref(local.ty.as_ref());
            self.remember_declared_type(local.span, local.ty.as_ref());
            self.define_binding(local, "duplicate_binding");
        }
    }

    fn resolve_assignment(&mut self, assignment: &AssignmentStmt) {
        for target in &assignment.targets {
            self.resolve_assignment_target(target, assignment.operator);
        }
        for value in &assignment.values {
            self.resolve_expr(value);
        }
    }

    fn resolve_assignment_target(&mut self, target: &Expr, operator: AssignOp) {
        match target {
            Expr::Identifier { name, span } => {
                let target = self.identifier_definition(name);
                self.record_definition(*span, target);
                if let Some(symbol) = self.lookup_scoped_value(name) {
                    if !symbol.mutable {
                        self.add_error(
                            "assign_immutable",
                            self.assign_immutable_message(name),
                            *span,
                        );
                    } else if operator == AssignOp::Reassign {
                        // plain reassign is allowed in the Rust resolver for now;
                        // operator-shape validation stays a later typecheck concern.
                    }
                } else if self.is_field_hint(name) {
                    // Bare field assignment is resolved later once the checker knows
                    // the receiver type and constructor context.
                } else if let Some(symbol) = self.lookup_global_value(name) {
                    if !symbol.mutable {
                        self.add_error(
                            "assign_immutable",
                            format!("cannot assign to immutable binding '{}'", name),
                            *span,
                        );
                    }
                } else {
                    self.add_error("undefined_name", self.undefined_value_message(name), *span);
                }
            }
            Expr::Member { receiver, .. } => self.resolve_expr(receiver),
            Expr::Index {
                receiver, index, ..
            } => {
                self.resolve_expr(receiver);
                self.resolve_expr(index);
            }
            _ => self.add_error(
                "invalid_assignment_target",
                "invalid assignment target",
                target.span(),
            ),
        }
    }

    // resolve_expr validates identifier and type-name usage without attempting
    // to compute final expression types or overload picks.
    fn resolve_expr(&mut self, expr: &Expr) {
        match expr {
            Expr::Identifier { name, span } => {
                let target = self.identifier_definition(name);
                self.record_definition(*span, target);
                if self.lookup_scoped_value(name).is_some()
                    || self.is_field_hint(name)
                    || self.is_getter_hint(name)
                {
                    return;
                }
                if self.lookup_global_value(name).is_none()
                    && !self.functions.contains_key(name)
                    && !self.imported_functions.contains_key(name)
                {
                    let target = self.named_type_definition(name);
                    self.record_definition(*span, target);
                }
                if self.lookup_global_value(name).is_none()
                    && !self.functions.contains_key(name)
                    && !self.imported_functions.contains_key(name)
                    && self.report_ambiguous_union_alternative(name, *span)
                {
                    return;
                }
                if !self.is_name_defined(name) {
                    self.add_error("undefined_name", self.undefined_value_message(name), *span);
                }
            }
            Expr::Placeholder { .. }
            | Expr::Integer { .. }
            | Expr::Float { .. }
            | Expr::Decimal { .. }
            | Expr::String { .. }
            | Expr::Bool { .. }
            | Expr::Unit { .. } => {}
            Expr::Spread { value, .. } => self.resolve_expr(value),
            Expr::ListLiteral { items, .. } | Expr::ExprList { items, .. } => {
                for item in items {
                    self.resolve_expr(item);
                }
            }
            Expr::Call { callee, args, .. } => {
                if let Some((receiver, type_args)) = generic_call_callee_parts(callee)
                    && self.can_use_explicit_type_arguments(receiver)
                    && type_args
                        .iter()
                        .all(|type_arg| self.is_known_type_ref(type_arg))
                {
                    self.resolve_expr(receiver);
                    for type_arg in &type_args {
                        self.resolve_type_ref(Some(type_arg));
                    }
                    for arg in args {
                        self.resolve_expr(&arg.value);
                    }
                    return;
                }
                let skip_init = matches!(
                    callee.as_ref(),
                    Expr::Identifier { name, .. } if self.current_constructor && name == "new"
                );
                let skip_any_widening =
                    matches!(callee.as_ref(), Expr::Identifier { name, .. } if name == "Any");
                let implicit_method_call = self.is_implicit_method_call(callee);
                if implicit_method_call {
                    if let Expr::Identifier { name, span } = callee.as_ref()
                        && self
                            .binding_initializer_names
                            .last()
                            .is_some_and(|names| names.contains(name))
                    {
                        self.add_error(
                            "shadowing_binding",
                            format!(
                                "call '{}()' conflicts with the binding being declared; write 'this.{}()' to call the method",
                                name, name
                            ),
                            *span,
                        );
                    }
                } else if !skip_init && !skip_any_widening {
                    self.resolve_expr(callee);
                }
                for arg in args {
                    self.resolve_expr(&arg.value);
                }
            }
            Expr::ContextualNew { args, .. } => {
                for arg in args {
                    self.resolve_expr(&arg.value);
                }
            }
            Expr::Member {
                receiver,
                name,
                span,
            } => {
                let reference_span = member_reference_span(*span, name);
                if let Some(segments) = member_segments(expr) {
                    let target = self
                        .module_member_definition(&segments)
                        .or_else(|| self.named_type_definition(&segments.join(".")))
                        .or_else(|| self.member_definition(receiver, name));
                    self.record_definition(reference_span, target);
                } else {
                    let target = self.member_definition(receiver, name);
                    self.record_definition(reference_span, target);
                }
                if let Some(result) = self.resolve_module_member_chain(expr) {
                    if let Err(message) = result {
                        self.add_error(
                            "unknown_member",
                            format!("unknown imported member '{}' ({})", name, message),
                            *span,
                        );
                    }
                    return;
                }
                self.resolve_expr(receiver);
            }
            Expr::Index {
                receiver, index, ..
            } => {
                self.resolve_expr(receiver);
                self.resolve_expr(index);
            }
            Expr::RecordLiteral { fields, values, .. } => {
                let mut seen = HashMap::new();
                for field in fields {
                    if let Some(name) = &field.name {
                        if let Some(previous) = seen.get(name) {
                            self.add_duplicate(
                                "duplicate_shape_field",
                                format!("duplicate shape field '{}'", name),
                                field.span,
                                *previous,
                            );
                        } else {
                            seen.insert(name.clone(), field.span);
                        }
                    }
                    self.resolve_expr(&field.value);
                }
                for value in values {
                    self.resolve_expr(value);
                }
            }
            Expr::AnonymousObject {
                kind,
                interfaces,
                fields,
                methods,
                ..
            } => {
                for interface in interfaces {
                    self.resolve_type_ref(Some(interface));
                }
                for field in fields {
                    self.resolve_annotations(&field.annotations);
                    self.resolve_type_ref(field.ty.as_ref());
                    if let Some(initializer) = &field.initializer {
                        self.resolve_expr(initializer);
                    }
                }
                self.push_scope();
                self.push_field_hints(*kind, fields.iter().map(|field| field.name.as_str()));
                self.push_method_hints(methods.iter().map(|method| method.name.as_str()));
                for method in methods {
                    self.resolve_method(method);
                }
                self.pop_method_hints();
                self.pop_field_hints();
                self.pop_scope();
            }
            Expr::Try { value, .. } => {
                self.resolve_expr(value);
            }
            Expr::ExtractOr {
                value, fallback, ..
            } => {
                self.resolve_expr(value);
                self.resolve_expr(fallback);
            }
            Expr::Return { value, .. } => {
                if let Some(value) = value {
                    self.resolve_expr(value);
                }
            }
            Expr::Break { span } => {
                if self.loop_depth == 0 {
                    self.add_error("invalid_break", "break used outside of a loop", *span);
                }
            }
            Expr::Continue { span } => {
                if self.loop_depth == 0 {
                    self.add_error("invalid_continue", "continue used outside of a loop", *span);
                }
            }
            Expr::Unary { expr, .. } => self.resolve_expr(expr),
            Expr::Binary { left, right, .. } => {
                self.resolve_expr(left);
                self.resolve_expr(right);
            }
            Expr::Is { left, target, .. } => {
                self.resolve_expr(left);
                self.resolve_runtime_type_ref(target, "type tests", "invalid_type_test");
            }
            Expr::TypeOf { ty, .. } => {
                self.resolve_type_ref(Some(ty));
            }
            Expr::If {
                condition_clauses,
                then_block,
                else_branch,
                ..
            } => {
                self.push_scope();
                for clause in condition_clauses {
                    match clause {
                        IfConditionClause::Let(clause) => {
                            self.resolve_expr(&clause.value);
                            self.resolve_pattern(&clause.pattern);
                        }
                        IfConditionClause::Expr(condition) => self.resolve_expr(condition),
                    }
                }
                for statement in &then_block.statements {
                    self.resolve_stmt(statement);
                }
                self.pop_scope();
                self.resolve_else_expr_branch(else_branch);
            }
            Expr::Block { body, .. } => self.resolve_block(body),
            Expr::Match { value, cases, .. } => {
                self.resolve_expr(value);
                for case in cases {
                    self.resolve_match_case(case);
                }
            }
            Expr::ForYield {
                bindings,
                condition,
                yield_body,
                ..
            } => {
                if let Some(condition) = condition {
                    self.resolve_expr(condition);
                }
                self.push_scope();
                for binding in bindings {
                    self.resolve_for_binding(binding);
                }
                self.loop_depth += 1;
                self.resolve_block(yield_body);
                self.loop_depth -= 1;
                self.pop_scope();
            }
            Expr::Lambda { params, body, .. } => {
                self.push_scope();
                for param in params {
                    self.resolve_lambda_param(param);
                }
                let previous_loop_depth = self.loop_depth;
                self.loop_depth = 0;
                match body {
                    LambdaBody::Expr(expr) => self.resolve_expr(expr),
                    LambdaBody::Block(block) => self.resolve_block(block),
                }
                self.loop_depth = previous_loop_depth;
                self.pop_scope();
            }
            Expr::Group { inner, .. } => self.resolve_expr(inner),
        }
    }

    fn can_use_explicit_type_arguments(&self, receiver: &Expr) -> bool {
        match receiver {
            Expr::Identifier { name, .. } => {
                if self.lookup_value(name).is_some()
                    || self.is_field_hint(name)
                    || self.is_getter_hint(name)
                {
                    return false;
                }
                self.functions.contains_key(name)
                    || self.imported_functions.contains_key(name)
                    || self.is_implicit_method_call(receiver)
                    || self.lookup_type(name).is_some_and(|info| info.arity > 0)
                    || self
                        .lookup_object_info(name)
                        .is_some_and(|info| info.arity > 0)
                    || self.ambient.values.contains(name)
            }
            // Name and receiver types are finalized during type checking. A member can
            // denote a generic module function, static method, or instance method.
            Expr::Member { .. } => true,
            _ => false,
        }
    }

    fn is_known_type_ref(&self, ty: &TypeRef) -> bool {
        match ty {
            TypeRef::Wildcard { .. } => true,
            TypeRef::Named { name, args, .. } => {
                (self.lookup_type(name).is_some()
                    || self.lookup_alias(name).is_some()
                    || self.is_type_param(name))
                    && args.iter().all(|arg| self.is_known_type_ref(arg))
            }
            TypeRef::Record { fields, .. } => {
                fields.iter().all(|field| self.is_known_type_ref(&field.ty))
            }
            TypeRef::Function { params, ret, .. } => {
                params.iter().all(|param| self.is_known_type_ref(param))
                    && self.is_known_type_ref(ret)
            }
            TypeRef::Union { members, .. } => {
                members.iter().all(|member| self.is_known_type_ref(member))
            }
        }
    }

    fn resolve_lambda_param(&mut self, param: &crate::ast::LambdaParam) {
        self.resolve_type_ref(param.ty.as_ref());
        self.remember_declared_type(param.span, param.ty.as_ref());
        if let Some(destructure) = &param.destructure {
            for binding in &destructure.bindings {
                self.resolve_type_ref(binding.ty.as_ref());
                self.remember_declared_type(binding.span, binding.ty.as_ref());
                self.define_value(
                    binding.name.as_str(),
                    binding.span,
                    false,
                    SymbolKind::Parameter(ParameterKind::Lambda),
                    "duplicate_parameter",
                    format!("duplicate parameter '{}'", binding.name),
                    false,
                );
            }
            return;
        }
        if param.name == "_" {
            return;
        }
        self.define_value(
            param.name.as_str(),
            param.span,
            false,
            SymbolKind::Parameter(ParameterKind::Lambda),
            "duplicate_parameter",
            format!("duplicate parameter '{}'", param.name),
            false,
        );
    }

    fn resolve_else_expr_branch(&mut self, branch: &ElseExprBranch) {
        match branch {
            ElseExprBranch::If(expr) => self.resolve_expr(expr),
            ElseExprBranch::Block(block) => self.resolve_block(block),
        }
    }

    fn resolve_pattern(&mut self, pattern: &Pattern) {
        match pattern {
            Pattern::Wildcard { .. } => {}
            Pattern::Extract { inner, .. } => self.resolve_pattern(inner),
            Pattern::Alias { inner, name, span } => {
                self.resolve_pattern(inner);
                if name != "_" {
                    self.define_local_value(
                        name,
                        *span,
                        false,
                        SymbolKind::Binding,
                        "duplicate_binding",
                        format!("duplicate binding '{}'", name),
                        false,
                    );
                }
            }
            Pattern::Binding { name, span } => {
                if name != "_" {
                    self.define_local_value(
                        name,
                        *span,
                        false,
                        SymbolKind::Binding,
                        "duplicate_binding",
                        format!("duplicate binding '{}'", name),
                        false,
                    );
                }
            }
            Pattern::Type { name, target, span } => {
                self.resolve_type_pattern_ref(target);
                if let Some(name) = name {
                    if name != "_" {
                        self.define_local_value(
                            name,
                            *span,
                            false,
                            SymbolKind::Binding,
                            "duplicate_binding",
                            format!("duplicate binding '{}'", name),
                            false,
                        );
                    }
                }
            }
            Pattern::Literal { value, .. } => self.resolve_expr(value),
            Pattern::Tuple { elements, .. } => {
                for element in elements {
                    self.resolve_pattern(element);
                }
            }
            Pattern::List { elements, rest, .. } => {
                for element in elements {
                    self.resolve_pattern(element);
                }
                if let Some(rest) = rest {
                    if rest.name != "_" {
                        self.define_local_value(
                            &rest.name,
                            rest.span,
                            false,
                            SymbolKind::Binding,
                            "duplicate_binding",
                            format!("duplicate binding '{}'", rest.name),
                            false,
                        );
                    }
                }
            }
            Pattern::Record { path, fields, span } => {
                self.resolve_pattern_path(path, *span);
                for field in fields {
                    self.resolve_pattern(&field.pattern);
                }
            }
            Pattern::Constructor {
                path, args, span, ..
            } => {
                self.resolve_pattern_path(path, *span);
                for arg in args {
                    self.resolve_pattern(arg);
                }
            }
        }
    }

    fn resolve_pattern_path(&mut self, path: &[String], span: crate::source::Span) {
        if path.is_empty() {
            return;
        }
        let target = self.named_type_definition(&path.join("."));
        self.record_definition(span, target);
        if path.len() == 1 && self.report_ambiguous_union_alternative(&path[0], span) {
            return;
        }
        let base = &path[0];
        if self.modules_by_alias.contains_key(base) {
            if let Some(message) = self.validate_module_segments(path) {
                self.add_error("unknown_member", message, span);
            }
            return;
        }
        if !self.is_name_defined(base) {
            self.add_error("undefined_name", format!("undefined name '{}'", base), span);
        }
    }

    // resolve_type_ref validates structural type syntax and generic arity, but
    // intentionally stops short of producing any typed representation.
    fn resolve_type_ref(&mut self, reference: Option<&TypeRef>) {
        self.resolve_type_ref_with_mixin(reference, false);
    }

    fn resolve_type_ref_with_mixin(&mut self, reference: Option<&TypeRef>, allow_mixin: bool) {
        let Some(reference) = reference else {
            return;
        };
        match reference {
            TypeRef::Wildcard { .. } => {}
            TypeRef::Function { params, ret, .. } => {
                for param in params {
                    self.resolve_type_ref(Some(param));
                }
                self.resolve_type_ref(Some(ret));
            }
            TypeRef::Union { members, .. } => {
                for member in members {
                    self.resolve_type_ref(Some(member));
                }
            }
            TypeRef::Record { fields, .. } => {
                let mut seen = HashMap::new();
                for RecordTypeField { name, ty, span } in fields {
                    if let Some(previous) = seen.get(name) {
                        self.add_duplicate(
                            "duplicate_shape_field",
                            format!("duplicate shape field '{}'", name),
                            *span,
                            *previous,
                        );
                    } else {
                        seen.insert(name.clone(), *span);
                    }
                    self.resolve_type_ref(Some(ty));
                }
            }
            TypeRef::Named { name, args, span } => {
                for arg in args {
                    self.resolve_type_ref(Some(arg));
                }
                if self.is_type_param(name) {
                    self.record_definition(*span, self.type_parameter_definition(name));
                    if !args.is_empty() {
                        self.add_error(
                            "invalid_type_arity",
                            format!("type parameter '{}' cannot have type arguments", name),
                            *span,
                        );
                    }
                    return;
                }
                if let Some(arity) = builtin_type_arity(name) {
                    self.record_definition(*span, self.ambient_type_definition(name));
                    if args.len() != arity {
                        self.add_error(
                            "invalid_type_arity",
                            format!(
                                "type '{}' expects {} type arguments",
                                name,
                                arity_label(arity)
                            ),
                            *span,
                        );
                    }
                    return;
                }
                if let Some(alias) = self.lookup_alias(name) {
                    let arity = alias.arity;
                    self.record_definition(*span, self.alias_definition(name));
                    if args.len() != arity {
                        self.add_error(
                            "invalid_type_arity",
                            format!(
                                "type alias '{}' expects {} type arguments",
                                name,
                                arity_label(arity)
                            ),
                            *span,
                        );
                    }
                    return;
                }
                if let Some(info) = self.lookup_type(name) {
                    let arity = info.arity;
                    if info.kind == TypeKind::Mixin && !allow_mixin {
                        self.add_error("mixin_not_a_type", format!("mixin '{name}' is not a value type; adopt it inside a class with 'mix {name}'"), *span);
                    }
                    self.record_definition(*span, self.type_definition(name));
                    if args.len() != arity {
                        self.add_error(
                            "invalid_type_arity",
                            format!(
                                "type '{}' expects {} type arguments",
                                name,
                                arity_label(arity)
                            ),
                            *span,
                        );
                    }
                    return;
                }
                self.add_error(
                    "undefined_type",
                    format!("undefined type '{}'", name),
                    *span,
                );
            }
        }
    }

    fn resolve_type_parameter_bounds(&mut self, params: &[TypeParam]) {
        for param in params {
            for bound in &param.bounds {
                self.resolve_type_ref(Some(bound));
            }
        }
    }

    fn resolve_generic_conditions(&mut self, conditions: &[GenericCondition]) {
        for condition in conditions {
            match condition {
                GenericCondition::Bound { subject, bound, .. } => {
                    self.resolve_type_ref(Some(subject));
                    self.resolve_type_ref(Some(bound));
                }
                GenericCondition::Equal { left, right, .. } => {
                    self.resolve_type_ref(Some(left));
                    self.resolve_type_ref(Some(right));
                }
            }
        }
    }

    fn resolve_type_pattern_ref(&mut self, reference: &TypeRef) {
        self.resolve_runtime_type_ref(reference, "runtime type patterns", "invalid_match_pattern");
    }

    fn resolve_runtime_type_ref(
        &mut self,
        reference: &TypeRef,
        construct: &str,
        diagnostic_code: &'static str,
    ) {
        match reference {
            TypeRef::Wildcard { .. } => {
                self.resolve_type_ref(Some(reference));
            }
            TypeRef::Function { .. } | TypeRef::Record { .. } => {
                self.resolve_type_ref(Some(reference));
            }
            TypeRef::Union { span, .. } => {
                self.resolve_type_ref(Some(reference));
                self.add_error(
                    diagnostic_code,
                    format!(
                        "{construct} require one concrete runtime type; match union alternatives separately"
                    ),
                    *span,
                );
            }
            TypeRef::Named { name, args, span } => {
                for arg in args {
                    self.resolve_type_ref(Some(arg));
                }
                if args.is_empty() && self.report_ambiguous_union_alternative(name, *span) {
                    return;
                }
                if args.is_empty() && self.is_unique_enum_case(name) {
                    return;
                }
                if self.type_pattern_uses_erased_generic(name) {
                    if !args.is_empty() {
                        self.add_error(
                            diagnostic_code,
                            format!(
                                "{construct} cannot specify generic arguments; use the erased outer type"
                            ),
                            *span,
                        );
                    }
                    return;
                }
                self.resolve_type_ref(Some(reference));
            }
        }
    }

    fn type_pattern_uses_erased_generic(&self, name: &str) -> bool {
        if let Some(arity) = builtin_type_arity(name) {
            return arity > 0;
        }
        self.lookup_type(name).is_some_and(|info| info.arity > 0)
    }

    fn is_unique_enum_case(&self, name: &str) -> bool {
        if let Some((owner, case_name)) = name.split_once('.') {
            return self.lookup_type(owner).is_some_and(|info| {
                info.kind == TypeKind::Enum && info.enum_cases.contains_key(case_name)
            });
        }

        self.bare_union_alternative_owners(name).len() == 1
    }

    fn bare_union_alternative_owners(&self, name: &str) -> Vec<String> {
        let mut owners = self
            .types
            .iter()
            .filter_map(|(owner, info)| {
                (info.kind == TypeKind::Enum && info.enum_cases.contains_key(name))
                    .then_some(owner.clone())
            })
            .collect::<Vec<_>>();
        if owners.is_empty()
            && let Some(imported) = self.module.symbol_imports.get(name)
            && imported.kind == ImportedKind::UnionAlternative
            && let Some(owner) = imported.object_name.as_ref()
        {
            owners.push(owner.clone());
        }
        if owners.is_empty() {
            owners.extend(self.ambient.types.iter().filter_map(|(owner, info)| {
                (info.kind == TypeKind::Enum && info.enum_cases.contains_key(name))
                    .then_some(owner.clone())
            }));
        }
        owners.sort();
        owners.dedup();
        owners
    }

    fn report_ambiguous_union_alternative(
        &mut self,
        name: &str,
        span: crate::source::Span,
    ) -> bool {
        let owners = self.bare_union_alternative_owners(name);
        if owners.len() < 2 {
            return false;
        }
        let choices = owners
            .iter()
            .map(|owner| format!("{owner}.{name}"))
            .collect::<Vec<_>>()
            .join(", ");
        self.add_error(
            "ambiguous_union_alternative",
            format!("union alternative '{name}' is ambiguous: {choices}; use a qualified name"),
            span,
        );
        true
    }

    fn define_binding(&mut self, binding: &Binding, code: &'static str) {
        self.remember_declared_type(binding.span, binding.ty.as_ref());
        self.define_local_value(
            binding.name.as_str(),
            binding.span,
            binding.mutable,
            SymbolKind::Binding,
            code,
            format!("duplicate binding '{}'", binding.name),
            false,
        );
    }

    fn define_type_param(&mut self, param: &TypeParam) {
        let previous = self
            .type_scopes
            .last()
            .and_then(|scope| scope.get(&param.name))
            .copied();
        if let Some(previous) = previous {
            self.add_duplicate(
                "duplicate_type_parameter",
                format!("duplicate type parameter '{}'", param.name),
                param.span,
                previous,
            );
            return;
        }
        self.current_type_scope()
            .insert(param.name.clone(), param.span);
    }

    // define_value centralizes duplicate and outer-shadow checks so the many
    // binding forms in the language behave consistently.
    fn define_local_value(
        &mut self,
        name: &str,
        span: crate::source::Span,
        mutable: bool,
        kind: SymbolKind,
        code: &'static str,
        message: String,
        allow_outer_shadow: bool,
    ) {
        if self.reject_receiver_field_shadow(name, span) {
            return;
        }
        self.define_value(name, span, mutable, kind, code, message, allow_outer_shadow);
    }

    fn define_value(
        &mut self,
        name: &str,
        span: crate::source::Span,
        mutable: bool,
        kind: SymbolKind,
        code: &'static str,
        message: String,
        allow_outer_shadow: bool,
    ) {
        if name == "_" {
            return;
        }
        let current_previous = self
            .scopes
            .last()
            .and_then(|scope| scope.get(name))
            .copied();
        if let Some(previous) = current_previous {
            if code == "duplicate_binding" {
                self.add_duplicate(
                    "shadowing_binding",
                    shadowing_binding_message(name, previous.kind.shadow_label()),
                    span,
                    previous.span,
                );
            } else {
                self.add_duplicate(code, message, span, previous.span);
            }
            return;
        }
        if !allow_outer_shadow {
            if let Some(previous) = self.lookup_outer(name)
                && !matches!(previous.kind, SymbolKind::MixinAlias)
            {
                self.add_duplicate(
                    "shadowing_binding",
                    shadowing_binding_message(name, previous.kind.shadow_label()),
                    span,
                    previous.span,
                );
                return;
            }
        }
        self.current_scope().insert(
            name.to_string(),
            Symbol {
                span,
                visibility: Visibility::Default,
                mutable,
                kind,
            },
        );
    }

    fn reject_receiver_field_shadow(&mut self, name: &str, span: crate::source::Span) -> bool {
        if self.lookup_scoped_value(name).is_some() {
            return false;
        }
        let Some(label) = self.field_hint_label(name) else {
            return false;
        };
        let message = if self.current_constructor {
            format!(
                "binding '{}' shadows {} {}; constructor field initialization must write 'this.{} = ...'",
                name,
                article_for(label),
                label,
                name
            )
        } else {
            format!(
                "binding '{}' shadows {} {}; use a different name, or write 'this.{}' to access the field",
                name,
                article_for(label),
                label,
                name
            )
        };
        self.add_error("shadowing_binding", message, span);
        true
    }

    fn lookup_scoped_value(&self, name: &str) -> Option<Symbol> {
        for scope in self.scopes.iter().rev() {
            if let Some(symbol) = scope.get(name) {
                return Some(*symbol);
            }
        }
        None
    }

    fn lookup_value(&self, name: &str) -> Option<Symbol> {
        self.lookup_scoped_value(name)
            .or_else(|| self.lookup_global_value(name))
    }

    fn lookup_global_value(&self, name: &str) -> Option<Symbol> {
        self.globals
            .get(name)
            .copied()
            .or_else(|| self.imported_values.get(name).copied())
    }

    fn lookup_object_info(&self, name: &str) -> Option<&TypeInfo> {
        self.objects
            .get(name)
            .or_else(|| self.lookup_lexical_decl(&self.objects, name))
            .or_else(|| self.imported_objects.get(name))
    }

    fn lookup_outer(&self, name: &str) -> Option<Symbol> {
        if self.scopes.len() > 1 {
            for scope in self.scopes[..self.scopes.len() - 1].iter().rev() {
                if let Some(symbol) = scope.get(name) {
                    return Some(*symbol);
                }
            }
        }
        self.globals
            .get(name)
            .copied()
            .or_else(|| self.imported_values.get(name).copied())
    }

    fn is_name_defined(&self, name: &str) -> bool {
        self.lookup_value(name).is_some()
            || self.functions.contains_key(name)
            || self.lookup_type(name).is_some()
            || self.lookup_object_info(name).is_some()
            || self.enum_case_values.contains_key(name)
            || self.imported_functions.contains_key(name)
            || self.imported_types.contains_key(name)
            || self.imported_objects.contains_key(name)
            || self.aliases.contains_key(name)
            || self.imported_aliases.contains_key(name)
            || self.modules_by_alias.contains_key(name)
            || self.ambient.values.contains(name)
            || self.ambient.types.contains_key(name)
            || self.ambient.aliases.contains_key(name)
    }

    fn push_field_hints<'b>(
        &mut self,
        owner_kind: TypeKind,
        fields: impl Iterator<Item = &'b str>,
    ) {
        self.field_hint_scopes.push(FieldHintScope {
            owner_kind,
            fields: fields.map(|name| name.to_string()).collect(),
        });
    }

    fn pop_field_hints(&mut self) {
        self.field_hint_scopes.pop();
    }

    fn push_method_hints<'b>(&mut self, methods: impl Iterator<Item = &'b str>) {
        self.method_hint_scopes
            .push(methods.map(|name| name.to_string()).collect());
    }

    fn pop_method_hints(&mut self) {
        self.method_hint_scopes.pop();
    }

    fn push_getter_hints<'b>(&mut self, getters: impl Iterator<Item = &'b str>) {
        self.getter_hint_scopes
            .push(getters.map(|name| name.to_string()).collect());
    }

    fn pop_getter_hints(&mut self) {
        self.getter_hint_scopes.pop();
    }

    fn is_getter_hint(&self, name: &str) -> bool {
        !self.is_name_defined(name)
            && self
                .getter_hint_scopes
                .iter()
                .rev()
                .any(|scope| scope.contains(name))
    }

    fn is_implicit_method_call(&self, expr: &Expr) -> bool {
        let Expr::Identifier { name, .. } = expr else {
            return false;
        };
        !self.is_name_defined(name)
            && self
                .method_hint_scopes
                .iter()
                .rev()
                .any(|scope| scope.contains(name))
    }

    fn is_field_hint(&self, name: &str) -> bool {
        self.field_hint_label(name).is_some()
    }

    fn field_hint_label(&self, name: &str) -> Option<&'static str> {
        self.field_hint_scopes
            .iter()
            .rev()
            .find(|scope| scope.fields.contains(name))
            .map(|scope| field_label(scope.owner_kind))
    }

    fn current_receiver_kind(&self) -> Option<TypeKind> {
        self.field_hint_scopes
            .iter()
            .rev()
            .map(|scope| scope.owner_kind)
            .next()
    }

    fn method_parameter_kind(&self, is_constructor: bool) -> ParameterKind {
        let owner_kind = self.current_receiver_kind().unwrap_or(TypeKind::Object);
        if is_constructor {
            ParameterKind::Constructor(owner_kind)
        } else {
            ParameterKind::Method
        }
    }

    fn assign_immutable_message(&self, name: &str) -> String {
        if let Some(label) = self.field_hint_label(name) {
            format!(
                "cannot assign to immutable binding '{}'; {} '{}' is shadowed, use 'this.{}' to access it",
                name, label, name, name
            )
        } else {
            format!("cannot assign to immutable binding '{}'", name)
        }
    }

    fn undefined_value_message(&self, name: &str) -> String {
        if self.is_field_hint(name) {
            format!(
                "undefined name '{}'; if you meant the field, write 'this.{}'",
                name, name
            )
        } else {
            format!("undefined name '{}'", name)
        }
    }

    fn lookup_type(&self, name: &str) -> Option<&TypeInfo> {
        if let Some(info) = self.types.get(name) {
            return Some(info);
        }
        if let Some(info) = self.lookup_lexical_decl(&self.types, name) {
            return Some(info);
        }
        if let Some((module, member)) = qualified_type_parts(name) {
            if let Some(info) = self
                .modules_by_alias
                .get(module)
                .and_then(|namespace| namespace.types.get(member))
            {
                return Some(info);
            }
        }
        self.imported_types
            .get(name)
            .or_else(|| self.ambient.types.get(name))
    }

    fn lookup_lexical_decl<'b>(
        &self,
        declarations: &'b HashMap<String, TypeInfo>,
        name: &str,
    ) -> Option<&'b TypeInfo> {
        if name.contains('.') {
            return None;
        }
        let owner = self.current_type_paths.last()?;
        let mut scope = owner.as_str();
        loop {
            let candidate = format!("{scope}.{name}");
            if let Some(info) = declarations.get(&candidate) {
                return Some(info);
            }
            let Some((parent, _)) = scope.rsplit_once('.') else {
                break;
            };
            scope = parent;
        }
        None
    }

    fn lookup_alias(&self, name: &str) -> Option<&TypeAliasInfo> {
        if let Some(info) = self.aliases.get(name) {
            return Some(info);
        }
        if !name.contains('.')
            && let Some(owner) = self.current_type_paths.last()
        {
            let mut scope = owner.as_str();
            loop {
                let candidate = format!("{scope}.{name}");
                if let Some(info) = self.aliases.get(&candidate) {
                    return Some(info);
                }
                let Some((parent, _)) = scope.rsplit_once('.') else {
                    break;
                };
                scope = parent;
            }
        }
        if let Some((module, member)) = qualified_type_parts(name)
            && let Some(info) = self
                .modules_by_alias
                .get(module)
                .and_then(|namespace| namespace.aliases.get(member))
        {
            return Some(info);
        }
        self.imported_aliases
            .get(name)
            .or_else(|| self.ambient.aliases.get(name))
    }

    fn record_definition(
        &mut self,
        reference_span: crate::source::Span,
        target: Option<DefinitionTarget>,
    ) {
        if let Some(references) = &mut self.definition_references
            && let Some(target) = &target
        {
            references.insert((reference_span.start, reference_span.end), target.clone());
        }
        if self.definition.is_some()
            || !self
                .definition_offset
                .is_some_and(|offset| reference_span.start <= offset && offset < reference_span.end)
        {
            return;
        }
        self.definition = target;
    }

    fn remember_declared_type(&mut self, span: crate::source::Span, ty: Option<&TypeRef>) {
        if let Some(ty) = ty {
            self.declared_symbol_types.insert(span.start, ty.clone());
        }
    }

    fn remember_binding_value_types(&mut self, bindings: &[Binding], values: &[Expr]) {
        if bindings.len() != values.len() {
            return;
        }
        for (binding, value) in bindings.iter().zip(values) {
            if binding.ty.is_none()
                && let Some(ty) = self.receiver_type_ref(value)
            {
                self.declared_symbol_types.insert(binding.span.start, ty);
            }
        }
    }

    fn identifier_definition(&self, name: &str) -> Option<DefinitionTarget> {
        if let Some(symbol) = self.lookup_scoped_value(name) {
            return Some(self.local_definition(symbol.span));
        }
        if (self.is_field_hint(name) || self.is_getter_hint(name))
            && let Some(target) = self.current_member_definition(name)
        {
            return Some(target);
        }
        if let Some(symbol) = self.globals.get(name) {
            return Some(self.local_definition(symbol.span));
        }
        if let Some(symbol) = self.imported_values.get(name) {
            return self.imported_definition(name, symbol.span);
        }
        if let Some(span) = self.functions.get(name) {
            return Some(self.local_definition(*span));
        }
        if let Some(span) = self.imported_functions.get(name) {
            return self.imported_definition(name, *span);
        }
        if let Some(target) = self.current_member_definition(name) {
            return Some(target);
        }
        if let Some(owners) = self.enum_case_values.get(name)
            && let [owner] = owners.as_slice()
            && let Some(span) = self
                .types
                .get(owner)
                .and_then(|info| info.enum_cases.get(name))
        {
            return Some(self.local_definition(*span));
        }
        self.named_type_definition(name)
    }

    fn current_member_definition(&self, name: &str) -> Option<DefinitionTarget> {
        let owner = self.current_type_paths.last()?;
        let info = self.types.get(owner).or_else(|| self.objects.get(owner))?;
        if let Some(field) = info.fields.iter().find(|field| field.name == name) {
            return Some(self.local_definition(field.span));
        }
        info.methods
            .get(name)
            .map(|method| self.local_definition(method.span))
    }

    fn module_member_definition(&self, segments: &[String]) -> Option<DefinitionTarget> {
        let module_alias = segments.first()?;
        let module_path = self.module.imports.get(module_alias)?;
        let namespace = self.modules_by_alias.get(module_alias)?;
        let member_path = segments.get(1..)?.join(".");
        if let Some(span) = namespace.functions.get(&member_path) {
            return self.module_definition(module_path, *span);
        }
        if let Some(symbol) = namespace.globals.get(&member_path) {
            return self.module_definition(module_path, symbol.span);
        }
        if let Some(info) = namespace
            .types
            .get(&member_path)
            .or_else(|| namespace.objects.get(&member_path))
        {
            return self.module_definition(module_path, info.span);
        }
        if let Some(info) = namespace.aliases.get(&member_path) {
            return self.module_definition(module_path, info.span);
        }
        let (owner_path, member) = member_path.rsplit_once('.')?;
        let info = namespace
            .types
            .get(owner_path)
            .or_else(|| namespace.objects.get(owner_path))?;
        if let Some(field) = info.fields.iter().find(|field| field.name == member) {
            return self.module_definition(module_path, field.span);
        }
        if let Some(method) = info.methods.get(member) {
            return self.module_definition(module_path, method.span);
        }
        info.enum_cases
            .get(member)
            .and_then(|span| self.module_definition(module_path, *span))
    }

    fn member_definition(&self, receiver: &Expr, name: &str) -> Option<DefinitionTarget> {
        let owner = self.receiver_type_name(receiver)?;
        self.named_type_member_definition(&owner, name)
    }

    fn named_type_member_definition(&self, owner: &str, name: &str) -> Option<DefinitionTarget> {
        if let Some(info) = self.types.get(owner).or_else(|| self.objects.get(owner)) {
            return self.local_type_member_definition(info, name);
        }
        if !owner.contains('.')
            && let Some(current) = self.current_type_paths.last()
        {
            let mut scope = current.as_str();
            loop {
                let candidate = format!("{scope}.{owner}");
                if let Some(info) = self
                    .types
                    .get(&candidate)
                    .or_else(|| self.objects.get(&candidate))
                {
                    return self.local_type_member_definition(info, name);
                }
                let Some((parent, _)) = scope.rsplit_once('.') else {
                    break;
                };
                scope = parent;
            }
        }
        if let Some((module_alias, member_path)) = qualified_type_parts(owner)
            && let Some(module_path) = self.module.imports.get(module_alias)
            && let Some(namespace) = self.modules_by_alias.get(module_alias)
            && let Some(info) = namespace
                .types
                .get(member_path)
                .or_else(|| namespace.objects.get(member_path))
        {
            return type_member_span(info, name)
                .and_then(|span| self.module_definition(module_path, span));
        }
        if let Some(info) = self
            .imported_types
            .get(owner)
            .or_else(|| self.imported_objects.get(owner))
            && let Some(span) = type_member_span(info, name)
        {
            return self.imported_definition(owner, span);
        }
        if let Some((path, info)) = self.ambient.navigation_types.get(owner)
            && let Some(span) = type_member_span(info, name)
        {
            return Some(DefinitionTarget {
                path: path.clone(),
                span,
            });
        }
        if let Some(info) = self.ambient.types.get(owner)
            && let Some(span) = type_member_span(info, name)
            && let Some(path) = self.ambient.type_origins.get(owner)
        {
            return Some(DefinitionTarget {
                path: path.clone(),
                span,
            });
        }
        None
    }

    fn local_type_member_definition(
        &self,
        info: &TypeInfo,
        name: &str,
    ) -> Option<DefinitionTarget> {
        type_member_span(info, name).map(|span| self.local_definition(span))
    }

    fn receiver_type_name(&self, expr: &Expr) -> Option<String> {
        self.receiver_type_ref(expr)
            .and_then(|ty| type_ref_name(&ty).map(str::to_string))
    }

    fn receiver_type_ref(&self, expr: &Expr) -> Option<TypeRef> {
        match expr {
            Expr::Identifier { name, span } if name == "this" => {
                self.current_type_paths.last().map(|name| TypeRef::Named {
                    name: name.clone(),
                    args: Vec::new(),
                    span: *span,
                })
            }
            Expr::Identifier { name, .. } => self
                .lookup_value(name)
                .and_then(|symbol| self.declared_symbol_types.get(&symbol.span.start).cloned())
                .or_else(|| {
                    (self.lookup_type(name).is_some() || self.lookup_object_info(name).is_some())
                        .then(|| TypeRef::Named {
                            name: name.clone(),
                            args: Vec::new(),
                            span: expr.span(),
                        })
                }),
            Expr::Integer { span, .. } => Some(named_type_ref("Int", *span)),
            Expr::Float { span, .. } => Some(named_type_ref("Float", *span)),
            Expr::Decimal { span, .. } => Some(named_type_ref("Decimal", *span)),
            Expr::String { span, .. } => Some(named_type_ref("Str", *span)),
            Expr::Bool { span, .. } => Some(named_type_ref("Bool", *span)),
            Expr::Unit { span } => Some(named_type_ref("Unit", *span)),
            Expr::ListLiteral { items, span } => {
                let item = items
                    .first()
                    .and_then(|item| self.receiver_type_ref(item))?;
                Some(TypeRef::Named {
                    name: "Vector".to_string(),
                    args: vec![item],
                    span: *span,
                })
            }
            Expr::Group { inner, .. } => self.receiver_type_ref(inner),
            Expr::Member { receiver, name, .. } => {
                let owner = self.receiver_type_name(receiver)?;
                self.named_type_member_type(&owner, name)
            }
            Expr::Call { callee, .. } => {
                if let Some(segments) = member_segments(callee) {
                    let candidate = segments.join(".");
                    if self.lookup_type(&candidate).is_some()
                        || self.lookup_object_info(&candidate).is_some()
                    {
                        return Some(TypeRef::Named {
                            name: candidate,
                            args: Vec::new(),
                            span: expr.span(),
                        });
                    }
                }
                if let Expr::Identifier { name, .. } = callee.as_ref() {
                    if let Some(function) = self.local_function_return_type(name) {
                        return Some(function);
                    }
                }
                let Expr::Member { receiver, name, .. } = callee.as_ref() else {
                    return None;
                };
                let owner = self.receiver_type_name(receiver)?;
                self.named_type_method_return(&owner, name)
            }
            Expr::Index {
                receiver,
                explicit_type_args,
                ..
            } => {
                if explicit_type_args.is_some() {
                    return None;
                }
                let TypeRef::Named { name, args, .. } = self.receiver_type_ref(receiver)? else {
                    return None;
                };
                match name.as_str() {
                    "Vector" | "Array" | "Iterable" | "Option" => args.first().cloned(),
                    "Map" => args.get(1).cloned(),
                    _ => None,
                }
            }
            Expr::Try { value, .. } | Expr::ExtractOr { value, .. } => {
                let ty = self.receiver_type_ref(value)?;
                unwrap_container_type(ty).or_else(|| self.receiver_type_ref(value))
            }
            _ => None,
        }
    }

    fn named_type_member_type(&self, owner: &str, name: &str) -> Option<TypeRef> {
        let info = self
            .lookup_type(owner)
            .or_else(|| self.lookup_object_info(owner))?;
        if let Some(field) = info.fields.iter().find(|field| field.name == name) {
            return field.ty.clone();
        }
        info.methods
            .get(name)
            .and_then(|method| method.getter.then(|| method.return_type.clone()).flatten())
    }

    fn named_type_method_return(&self, owner: &str, name: &str) -> Option<TypeRef> {
        self.lookup_type(owner)
            .or_else(|| self.lookup_object_info(owner))?
            .methods
            .get(name)?
            .return_type
            .clone()
    }

    fn local_function_return_type(&self, name: &str) -> Option<TypeRef> {
        if let Some(function) = self
            .module
            .program
            .items
            .iter()
            .find_map(|item| match item {
                crate::ast::Item::Function(function) if function.name == name => Some(function),
                _ => None,
            })
        {
            return function.return_type.clone();
        }
        if let Some(symbol) = self.module.symbol_imports.get(name) {
            let module = self.modules.get(&symbol.module_path)?;
            let declarations = collect_top_level_decls(&module.program);
            return declarations
                .functions
                .get(&symbol.original_name)
                .and_then(|function| function.return_type.clone());
        }
        None
    }

    fn local_definition(&self, span: crate::source::Span) -> DefinitionTarget {
        DefinitionTarget {
            path: self.module.display_path.clone(),
            span,
        }
    }

    fn module_definition(
        &self,
        module_path: &Path,
        span: crate::source::Span,
    ) -> Option<DefinitionTarget> {
        self.modules
            .get(module_path)
            .map(|module| DefinitionTarget {
                path: module.display_path.clone(),
                span,
            })
    }

    fn imported_definition(
        &self,
        name: &str,
        span: crate::source::Span,
    ) -> Option<DefinitionTarget> {
        let root = name.split('.').next()?;
        let symbol = self.module.symbol_imports.get(root)?;
        self.module_definition(&symbol.module_path, span)
    }

    fn type_parameter_definition(&self, name: &str) -> Option<DefinitionTarget> {
        self.type_scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
            .map(|span| self.local_definition(span))
    }

    fn ambient_type_definition(&self, name: &str) -> Option<DefinitionTarget> {
        if let Some((path, info)) = self.ambient.navigation_types.get(name) {
            return Some(DefinitionTarget {
                path: path.clone(),
                span: info.span,
            });
        }
        let info = self.ambient.types.get(name)?;
        let path = self.ambient.type_origins.get(name)?.clone();
        Some(DefinitionTarget {
            path,
            span: info.span,
        })
    }

    fn type_definition(&self, name: &str) -> Option<DefinitionTarget> {
        if let Some(info) = self.types.get(name) {
            return Some(self.local_definition(info.span));
        }
        if !name.contains('.')
            && let Some(owner) = self.current_type_paths.last()
        {
            let mut scope = owner.as_str();
            loop {
                let candidate = format!("{scope}.{name}");
                if let Some(info) = self.types.get(&candidate) {
                    return Some(self.local_definition(info.span));
                }
                let Some((parent, _)) = scope.rsplit_once('.') else {
                    break;
                };
                scope = parent;
            }
        }
        if let Some((module_alias, member)) = qualified_type_parts(name)
            && let Some(info) = self
                .modules_by_alias
                .get(module_alias)
                .and_then(|namespace| namespace.types.get(member))
            && let Some(module_path) = self.module.imports.get(module_alias)
        {
            return self.module_definition(module_path, info.span);
        }
        if let Some(info) = self.imported_types.get(name) {
            return self.imported_definition(name, info.span);
        }
        self.ambient_type_definition(name)
    }

    fn object_definition(&self, name: &str) -> Option<DefinitionTarget> {
        if let Some(info) = self.objects.get(name) {
            return Some(self.local_definition(info.span));
        }
        if !name.contains('.')
            && let Some(owner) = self.current_type_paths.last()
        {
            let mut scope = owner.as_str();
            loop {
                let candidate = format!("{scope}.{name}");
                if let Some(info) = self.objects.get(&candidate) {
                    return Some(self.local_definition(info.span));
                }
                let Some((parent, _)) = scope.rsplit_once('.') else {
                    break;
                };
                scope = parent;
            }
        }
        if let Some((module_alias, member)) = qualified_type_parts(name)
            && let Some(info) = self
                .modules_by_alias
                .get(module_alias)
                .and_then(|namespace| namespace.objects.get(member))
            && let Some(module_path) = self.module.imports.get(module_alias)
        {
            return self.module_definition(module_path, info.span);
        }
        if let Some(info) = self.imported_objects.get(name) {
            return self.imported_definition(name, info.span);
        }
        None
    }

    fn alias_definition(&self, name: &str) -> Option<DefinitionTarget> {
        if let Some(info) = self.aliases.get(name) {
            return Some(self.local_definition(info.span));
        }
        if !name.contains('.')
            && let Some(owner) = self.current_type_paths.last()
        {
            let mut scope = owner.as_str();
            loop {
                let candidate = format!("{scope}.{name}");
                if let Some(info) = self.aliases.get(&candidate) {
                    return Some(self.local_definition(info.span));
                }
                let Some((parent, _)) = scope.rsplit_once('.') else {
                    break;
                };
                scope = parent;
            }
        }
        if let Some((module_alias, member)) = qualified_type_parts(name)
            && let Some(info) = self
                .modules_by_alias
                .get(module_alias)
                .and_then(|namespace| namespace.aliases.get(member))
            && let Some(module_path) = self.module.imports.get(module_alias)
        {
            return self.module_definition(module_path, info.span);
        }
        if let Some(info) = self.imported_aliases.get(name) {
            return self.imported_definition(name, info.span);
        }
        if let Some(target) = self.ambient.navigation_aliases.get(name) {
            return Some(target.clone());
        }
        let info = self.ambient.aliases.get(name)?;
        let path = self.ambient.alias_origins.get(name)?.clone();
        Some(DefinitionTarget {
            path,
            span: info.span,
        })
    }

    fn named_type_definition(&self, name: &str) -> Option<DefinitionTarget> {
        self.alias_definition(name)
            .or_else(|| self.type_definition(name))
            .or_else(|| self.object_definition(name))
    }

    fn is_type_param(&self, name: &str) -> bool {
        self.type_scopes
            .iter()
            .rev()
            .any(|scope| scope.contains_key(name))
    }

    fn current_scope(&mut self) -> &mut HashMap<String, Symbol> {
        if self.scopes.is_empty() {
            self.push_scope();
        }
        self.scopes.last_mut().expect("scope")
    }

    fn current_type_scope(&mut self) -> &mut HashMap<String, crate::source::Span> {
        if self.type_scopes.is_empty() {
            self.push_type_scope();
        }
        self.type_scopes.last_mut().expect("type scope")
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn push_type_scope(&mut self) {
        self.type_scopes.push(HashMap::new());
    }

    fn pop_type_scope(&mut self) {
        self.type_scopes.pop();
    }

    fn add_error(
        &mut self,
        code: &'static str,
        message: impl Into<String>,
        span: crate::source::Span,
    ) {
        self.diagnostics
            .push(Diagnostic::error(code, message, span));
    }

    fn add_duplicate(
        &mut self,
        code: &'static str,
        message: impl Into<String>,
        span: crate::source::Span,
        previous: crate::source::Span,
    ) {
        self.diagnostics
            .push(Diagnostic::error(code, message, span));
        self.diagnostics.push(Diagnostic::error(
            code,
            "previous declaration here",
            previous,
        ));
    }

    fn resolve_module_member_chain(&mut self, expr: &Expr) -> Option<Result<(), String>> {
        let segments = member_segments(expr)?;
        let first = segments.first()?;
        self.modules_by_alias
            .contains_key(first)
            .then(|| self.validate_module_segments(&segments).map_or(Ok(()), Err))
    }

    fn validate_module_segments(&self, segments: &[String]) -> Option<String> {
        let namespace = self.modules_by_alias.get(segments.first()?)?;
        let member_path = segments.get(1..)?.join(".");
        if namespace.types.contains_key(&member_path)
            || namespace.objects.contains_key(&member_path)
            || namespace.aliases.contains_key(&member_path)
        {
            return None;
        }
        if let Some((owner_path, member)) = member_path.rsplit_once('.') {
            if let Some(object) = namespace.objects.get(owner_path) {
                if object.methods.contains_key(member)
                    || object
                        .fields
                        .iter()
                        .any(|field| field.name.as_str() == member)
                {
                    return None;
                }
                return Some(format!(
                    "object '{}.{}' has no visible field or method '{}'",
                    segments[0], owner_path, member
                ));
            }
            if let Some(ty) = namespace.types.get(owner_path) {
                if ty.kind == TypeKind::Enum && ty.enum_cases.contains_key(member) {
                    return None;
                }
            }
        }
        match segments {
            [module, member] => {
                if namespace.functions.contains_key(member)
                    || namespace.globals.contains_key(member)
                    || namespace.types.contains_key(member)
                    || namespace.objects.contains_key(member)
                    || namespace.aliases.contains_key(member)
                {
                    None
                } else {
                    Some(format!(
                        "module '{}' has no visible member '{}'",
                        module, member
                    ))
                }
            }
            [module, object_name, member] => {
                if let Some(object) = namespace.objects.get(object_name) {
                    if object.methods.contains_key(member)
                        || object
                            .fields
                            .iter()
                            .any(|field| field.name.as_str() == member)
                    {
                        return None;
                    }
                    return Some(format!(
                        "object '{}.{}' has no visible field or method '{}'",
                        module, object_name, member
                    ));
                }
                if let Some(ty) = namespace.types.get(object_name) {
                    if ty.kind == TypeKind::Enum && ty.enum_cases.contains_key(member) {
                        return None;
                    }
                    return Some(format!(
                        "type '{}.{}' has no visible union variant '{}'",
                        module, object_name, member
                    ));
                }
                Some(format!(
                    "module '{}' has no visible member '{}'",
                    module, object_name
                ))
            }
            _ => Some(format!(
                "module '{}' access is only supported for direct members, object members, and union variants",
                segments.first().unwrap_or(&"<unknown>".to_string())
            )),
        }
    }
}

fn generic_call_callee_parts(callee: &Expr) -> Option<(&Expr, Vec<TypeRef>)> {
    let Expr::Index {
        receiver,
        index,
        explicit_type_args,
        ..
    } = callee
    else {
        return None;
    };
    let type_args = explicit_type_args
        .clone()
        .or_else(|| generic_call_type_refs(index))?;
    Some((receiver.as_ref(), type_args))
}

fn generic_call_type_refs(expr: &Expr) -> Option<Vec<TypeRef>> {
    match expr {
        Expr::ExprList { items, .. } => items
            .iter()
            .map(generic_call_type_ref)
            .collect::<Option<Vec<_>>>(),
        _ => Some(vec![generic_call_type_ref(expr)?]),
    }
}

fn generic_call_type_ref(expr: &Expr) -> Option<TypeRef> {
    match expr {
        Expr::ListLiteral { items, span } if items.len() == 1 => Some(TypeRef::Named {
            name: "Vector".to_string(),
            args: vec![generic_call_type_ref(&items[0])?],
            span: *span,
        }),
        Expr::Identifier { name, span } => Some(TypeRef::Named {
            name: name.clone(),
            args: Vec::new(),
            span: *span,
        }),
        Expr::Member { span, .. } => Some(TypeRef::Named {
            name: member_segments(expr)?.join("."),
            args: Vec::new(),
            span: *span,
        }),
        Expr::Placeholder { span } => Some(TypeRef::Wildcard { span: *span }),
        Expr::Index {
            receiver,
            index,
            span,
            ..
        } => {
            let TypeRef::Named { name, .. } = generic_call_type_ref(receiver)? else {
                return None;
            };
            Some(TypeRef::Named {
                name,
                args: generic_call_type_refs(index)?,
                span: *span,
            })
        }
        Expr::Group { inner, .. } => generic_call_type_ref(inner),
        _ => None,
    }
}

fn member_segments(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Identifier { name, .. } => Some(vec![name.clone()]),
        Expr::Member { receiver, name, .. } => {
            let mut parts = member_segments(receiver)?;
            parts.push(name.clone());
            Some(parts)
        }
        _ => None,
    }
}

fn is_annotation_constant_binary_op(op: crate::ast::BinaryOp) -> bool {
    matches!(
        op,
        crate::ast::BinaryOp::Or
            | crate::ast::BinaryOp::And
            | crate::ast::BinaryOp::Eq
            | crate::ast::BinaryOp::NotEq
            | crate::ast::BinaryOp::Less
            | crate::ast::BinaryOp::LessEq
            | crate::ast::BinaryOp::Greater
            | crate::ast::BinaryOp::GreaterEq
            | crate::ast::BinaryOp::Add
            | crate::ast::BinaryOp::Sub
            | crate::ast::BinaryOp::Mul
            | crate::ast::BinaryOp::Div
            | crate::ast::BinaryOp::Mod
    )
}

fn type_ref_name(reference: &TypeRef) -> Option<&str> {
    match reference {
        TypeRef::Named { name, .. } => Some(name.as_str()),
        _ => None,
    }
}

fn named_type_ref(name: &str, span: crate::source::Span) -> TypeRef {
    TypeRef::Named {
        name: name.to_string(),
        args: Vec::new(),
        span,
    }
}

fn unwrap_container_type(ty: TypeRef) -> Option<TypeRef> {
    let TypeRef::Named { name, args, .. } = ty else {
        return None;
    };
    match name.as_str() {
        "Option" | "Result" => args.first().cloned(),
        "Either" => args.get(1).cloned(),
        _ => None,
    }
}

fn iterable_item_type(ty: TypeRef) -> Option<TypeRef> {
    let TypeRef::Named { name, args, .. } = ty else {
        return None;
    };
    matches!(
        name.as_str(),
        "Vector" | "Array" | "Set" | "Iterable" | "LinkedList"
    )
    .then(|| args.first().cloned())
    .flatten()
}

fn qualified_type_parts(name: &str) -> Option<(&str, &str)> {
    let (module, member) = name.split_once('.')?;
    (!module.is_empty() && !member.is_empty()).then_some((module, member))
}

fn type_member_span(info: &TypeInfo, name: &str) -> Option<crate::source::Span> {
    info.fields
        .iter()
        .find(|field| field.name == name)
        .map(|field| field.span)
        .or_else(|| info.methods.get(name).map(|method| method.span))
        .or_else(|| info.enum_cases.get(name).copied())
}

fn member_reference_span(span: crate::source::Span, name: &str) -> crate::source::Span {
    let byte_width = name.len().min(span.end.saturating_sub(span.start));
    let column_width = name.chars().count();
    crate::source::Span::new(
        span.end.saturating_sub(byte_width),
        span.end,
        crate::source::LineColumn::new(
            span.end_pos.line,
            span.end_pos.column.saturating_sub(column_width),
        ),
        span.end_pos,
    )
}

fn builtin_type_arity(name: &str) -> Option<usize> {
    (crate::stdlib::is_primitive(name) || matches!(name, "Any" | "Unit" | "Never")).then_some(0)
}

fn is_builtin_extension_target(name: &str) -> bool {
    crate::stdlib::is_primitive(name)
}

fn arity_label(arity: usize) -> &'static str {
    match arity {
        0 => "0",
        1 => "1",
        2 => "2",
        _ => "multiple",
    }
}

fn field_label(kind: TypeKind) -> &'static str {
    match kind {
        TypeKind::Annotation => "annotation field",
        TypeKind::Class => "class field",
        TypeKind::Record => "shape field",
        TypeKind::Object => "object field",
        TypeKind::Interface => "interface field",
        TypeKind::Mixin => "mixin field",
        TypeKind::Enum => "declared-union field",
    }
}

fn shadowing_binding_message(name: &str, target_label: &str) -> String {
    format!(
        "binding '{}' shadows {} {}; use a different name",
        name,
        article_for(target_label),
        target_label
    )
}

fn article_for(label: &str) -> &'static str {
    if label.starts_with("enum") || label.starts_with("interface") {
        "an"
    } else {
        "a"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::SourceFile;
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    fn workspace_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .canonicalize()
            .expect("workspace root")
    }

    fn parse_inline(src: &str) -> Program {
        let file = SourceFile::new("test.lum", src);
        let lexed = lex(&file);
        assert!(lexed.diagnostics.is_empty(), "{:#?}", lexed.diagnostics);
        let parsed = parse_program(&lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
        parsed.program.expect("program")
    }

    #[test]
    fn ambient_descriptors_preserve_type_arity_with_companion_objects() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    values Vector[Int] = Vector.fill(2, 1)
    array Array[Int] = Array.generate(2, index => index)
    selected Option[Int] = Option.when(true, 1)
}
"#,
        );
        let checked = resolve_program(&program);
        assert!(checked.diagnostics.is_empty(), "{:#?}", checked.diagnostics);
        let registry = default_inline_ambient_registry();
        assert_eq!(registry.types["Vector"].arity, 1);
        assert_eq!(registry.types["Map"].arity, 2);
        assert!(registry.navigation_types.is_empty());
    }

    #[test]
    fn source_without_a_stdlib_directory_uses_rust_contracts() {
        let temp = std::env::temp_dir().join(format!("lume-rust-contracts-{}", std::process::id()));
        fs::create_dir_all(&temp).expect("create temporary source root");
        let path = temp.join("main.lum");
        fs::write(
            &path,
            "fn main() -> Unit { println(Vector.fill(2, 1).size) }\n",
        )
        .expect("write source");
        let result = crate::typecheck::check_path(&path).expect("load without stdlib source");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        fs::remove_dir_all(temp).expect("remove temporary source root");
    }

    #[test]
    fn resolves_generic_transparent_alias_parameters_and_arity() {
        let valid = parse_inline(
            "type Transform[A, B] = fn(A) -> B\nfn useAlias(value Transform[Int, Str]) {}\n",
        );
        let result = resolve_program(&valid);
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        for arguments in ["", "[Int]", "[Int, Str, Bool]"] {
            let source = format!(
                "type Transform[A, B] = fn(A) -> B\nfn bad(value Transform{arguments}) {{}}\n"
            );
            let result = resolve_program(&parse_inline(&source));
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "invalid_type_arity"),
                "{source}: {:?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn reports_undefined_local_name() {
        let program = parse_inline(
            r#"
fn main() -> Int {
    value = missing + 1
    return 0
}
"#,
        );
        let result = resolve_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "undefined_name" && diag.message.contains("missing")),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_binding_initializer_call_that_conflicts_with_method_name() {
        let program = parse_inline(
            r#"
class Tracker {
    fn rollups() -> [Str] = []

    fn allRollups() -> [Str] {
        rollups = rollups()
        rollups
    }
}
"#,
        );
        let result = resolve_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "shadowing_binding" && diag.message.contains("this.rollups()")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_binding_initialized_by_explicit_same_named_method() {
        let program = parse_inline(
            r#"
class Tracker {
    fn rollups() -> [Str] = []

    fn allRollups() -> [Str] {
        rollups = this.rollups()
        rollups
    }
}
"#,
        );
        let result = resolve_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn resolves_nested_types_lexically_and_by_qualified_name() {
        let program = parse_inline(
            r#"
class Namespace {
    shape Point { x Int }

    fn point(x Int) -> Point = Point(x)
}

fn main() -> Namespace.Point = Namespace.Point(1)
"#,
        );
        let result = resolve_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn resolves_nested_aliases_and_declared_unions_lexically() {
        let program = parse_inline(
            r#"
class Parser {
    type Key = Str
    type Outcome =
        class Parsed { text Key }
        | object Empty {}

    fn parse(text Key) -> Outcome = Outcome.Parsed(text)
}

fn main() -> Parser.Outcome = Parser().parse("ok")
"#,
        );
        let result = resolve_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn char_replaces_the_legacy_rune_primitive() {
        let program = parse_inline("fn identity(value Char) -> Char = value");
        let result = resolve_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let program = parse_inline("fn identity(value Rune) -> Rune = value");
        let result = resolve_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "undefined_type" && diagnostic.message.contains("Rune")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn nested_types_do_not_capture_enclosing_type_parameters() {
        let program = parse_inline(
            r#"
class Container[T] {
    shape Entry {
        value T
    }
}
"#,
        );
        let result = resolve_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "undefined_type" && diagnostic.message.contains("T")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_annotation_literals_and_stable_constants() {
        let program = parse_inline(
            r#"
routePath Str = "/health"

annotation Route {
    path Str
}

type RouteKind =
    object External {}
    | object Internal {}

annotation Metadata {
    kind RouteKind
    path Str
    score Int
    nested { name Str, value Int }
}

object Config {
    path Str = "/config"
}

@Route { path: "/literal" }
@Route { path: routePath }
@Route { path: Config.path }
@Metadata {
    kind: RouteKind.External,
    path: "/literal" + routePath,
    score: 1 + 2,
    nested: { name: Config.path, value: 1 }
}
fn main() -> Unit {}
"#,
        );
        let result = resolve_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_runtime_annotation_values() {
        let program = parse_inline(
            r#"
annotation Route {
    path Str
}

object Config {
    var path Str = "/config"
}

fn makePath() -> Str = "/runtime"

@Route { path: Config.path }
@Route { path: makePath() }
fn main() -> Unit {}
"#,
        );
        let result = resolve_program(&program);
        let invalid_values = result
            .diagnostics
            .iter()
            .filter(|diag| diag.code == "invalid_annotation_value")
            .count();
        assert_eq!(
            invalid_values, 2,
            "expected mutable object field and call to be rejected: {:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn resolves_import_forms_example() {
        let result =
            resolve_path(workspace_root().join("examples/import_forms.lum")).expect("resolve");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_ambiguous_bare_union_alternatives() {
        let program = parse_inline(
            r#"
public type ConnectionState = object Ready {} | object Closed {}
public type JobState = object Ready {} | object Running {}

fn main() -> Unit {
    value = Ready
}
"#,
        );
        let result = resolve_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "ambiguous_union_alternative"
                    && diagnostic.message.contains("ConnectionState.Ready")
                    && diagnostic.message.contains("JobState.Ready")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn imports_union_alternatives_only_when_explicitly_requested() {
        let temp = workspace_root().join("rust/target/resolver-union-alternative-import-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            temp.join("states.lum"),
            r#"
module states

public type ConnectionState = object Ready {} | object Closed {}
public type JobState = object Ready {} | object Running {}
"#,
        )
        .expect("write states module");

        let owner_only = temp.join("owner_only.lum");
        fs::write(
            &owner_only,
            r#"
module app
use states/{ConnectionState}

fn main() -> Unit {
    value ConnectionState = Ready
}
"#,
        )
        .expect("write owner-only source");
        let result = resolve_path(&owner_only).expect("resolve owner-only source");
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.diagnostic.code == "undefined_name"
                    && diagnostic.diagnostic.message.contains("Ready")
            }),
            "{:#?}",
            result.diagnostics
        );

        let explicit = temp.join("explicit.lum");
        fs::write(
            &explicit,
            r#"
module app
use states/{ConnectionState, ConnectionState.Ready as ConnectionReady}

fn main() -> ConnectionState = ConnectionReady
"#,
        )
        .expect("write explicit source");
        let result = resolve_path(&explicit).expect("resolve explicit source");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn qualified_union_alternatives_respect_owner_visibility() {
        let temp = workspace_root().join("rust/target/resolver-union-alternative-visibility-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            temp.join("states.lum"),
            r#"
module states

private type SecretState = object Hidden {} | object Revealed {}
"#,
        )
        .expect("write states module");
        let source = temp.join("app.lum");
        fs::write(
            &source,
            r#"
module app
use states/{SecretState.Hidden as Hidden}

fn main() -> Unit {
    value = Hidden
}
"#,
        )
        .expect("write consumer module");

        let error = resolve_path(&source).expect_err("private union alternative import must fail");
        assert!(
            error.contains("no visible symbol 'SecretState.Hidden'"),
            "unexpected error: {error}"
        );

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn resolves_imports_from_library_modules() {
        let temp = workspace_root().join("rust/target/resolver-library-module-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        let source = temp.join("app.lum");
        fs::write(
            &source,
            r#"
use lib/math/{Adder}

fn main() -> Unit {
    value Adder = Adder(1)
}
"#,
        )
        .expect("write source");

        let mut library_modules = HashMap::new();
        library_modules.insert(
            "lib/math".to_string(),
            LibraryModule {
                program: parse_inline(
                    r#"
module lib/math

public class Adder {
    value Int
}
"#,
                ),
                typecheck_only_types: HashSet::new(),
                source_path: None,
            },
        );

        let result = resolve_path_with_options(
            &source,
            &ModuleLoadOptions {
                library_modules,
                ..ModuleLoadOptions::default()
            },
        )
        .expect("resolve");

        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn resolves_nested_types_through_selective_and_module_imports() {
        let temp = workspace_root().join("rust/target/resolver-nested-type-import-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        let source = temp.join("app.lum");
        fs::write(
            &source,
            r#"
use lib/nested
use lib/nested/{Namespace}

fn selected() -> Namespace.Point = Namespace.Point(1)
fn qualified() -> nested.Namespace.Point = nested.Namespace.Point(2)
"#,
        )
        .expect("write source");

        let mut library_modules = HashMap::new();
        library_modules.insert(
            "lib/nested".to_string(),
            LibraryModule {
                program: parse_inline(
                    r#"
module nested

public class Namespace {
    shape Point { x Int }
}
"#,
                ),
                typecheck_only_types: HashSet::new(),
                source_path: None,
            },
        );

        let result = resolve_path_with_options(
            &source,
            &ModuleLoadOptions {
                library_modules,
                ..ModuleLoadOptions::default()
            },
        )
        .expect("resolve");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn inaccessible_parent_hides_public_nested_declarations() {
        let temp = workspace_root().join("rust/target/resolver-nested-parent-visibility-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            temp.join("support.lum"),
            r#"
module support

private class PrivateContainer {
    class Public {}
    type Alias = Str
}
"#,
        )
        .expect("write support module");
        let source = temp.join("app.lum");
        fs::write(
            &source,
            r#"
module app
use support

fn expose(value support.PrivateContainer.Public) -> support.PrivateContainer.Alias = "value"
"#,
        )
        .expect("write consumer module");

        let result = resolve_path(&source).expect("resolve consumer module");
        let undefined = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.diagnostic.code == "undefined_type")
            .count();
        assert_eq!(undefined, 2, "{:#?}", result.diagnostics);

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn internal_symbols_are_importable_only_within_the_declared_module() {
        let temp = workspace_root().join("rust/target/resolver-internal-visibility-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            temp.join("support.lum"),
            r#"
module shared

internal fn answer() -> Int = 42
"#,
        )
        .expect("write support");

        let same_module = temp.join("same.lum");
        fs::write(
            &same_module,
            r#"
module shared
use support/{answer}
fn main() -> Int = answer()
"#,
        )
        .expect("write same-module source");
        let result = resolve_path(&same_module).expect("resolve same module");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let other_module = temp.join("other.lum");
        fs::write(
            &other_module,
            r#"
module app
use support/{answer}
fn main() -> Int = answer()
"#,
        )
        .expect("write cross-module source");
        let error = resolve_path(&other_module).expect_err("internal import must be rejected");
        assert!(
            error.contains("no visible symbol 'answer'"),
            "unexpected error: {error}"
        );

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn mixin_visibility_controls_imports_and_qualified_adoption() {
        let temp = workspace_root().join("rust/target/resolver-mixin-visibility-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            temp.join("support.lum"),
            r#"
module support
private mixin Hidden { fn answer() -> Int = 1 }
internal mixin Shared { fn answer() -> Int = 2 }
public mixin Exported { fn answer() -> Int = 3 }
private class Container { public mixin Nested {} }
public class Box { mix Hidden }
"#,
        )
        .expect("write support");

        let source = temp.join("consumer.lum");
        for (module, name, allowed) in [
            ("support", "Hidden", false),
            ("support", "Shared", true),
            ("other", "Hidden", false),
            ("other", "Shared", false),
            ("other", "Exported", true),
            ("other", "Container.Nested", false),
        ] {
            fs::write(
                &source,
                format!(
                    "module {module}\nuse support/{{{name}}}\nclass Consumer {{ mix {} }}",
                    name.rsplit('.').next().unwrap(),
                ),
            )
            .expect("write selective consumer");
            let result = resolve_path(&source);
            if allowed {
                let result = result.unwrap();
                assert!(
                    result.diagnostics.is_empty(),
                    "{module}/{name}: {:?}",
                    result.diagnostics
                );
            } else {
                assert!(
                    result.is_err(),
                    "{module}/{name}: hidden mixin import succeeded"
                );
            }

            fs::write(
                &source,
                format!("module {module}\nuse support\nclass Consumer {{ mix support.{name} }}",),
            )
            .expect("write qualified consumer");
            let result = resolve_path(&source).expect("resolve qualified consumer");
            assert_eq!(
                result.diagnostics.is_empty(),
                allowed,
                "{module}/{name}: {:?}",
                result.diagnostics
            );
        }
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn mixin_alias_definitions_follow_the_alias_and_original_member() {
        let path = workspace_root().join("examples/features/mixin_aliases.lum");
        let source = fs::read_to_string(&path).unwrap();
        let offset = source.find("first.process(value)").unwrap();
        let alias = definition_at_path(&path, None, offset).unwrap().unwrap();
        assert_eq!(Path::new(&alias.path), path);
        assert_eq!(&source[alias.span.start..alias.span.end], "first");
        assert_eq!(alias.span.start, source.find("as first").unwrap() + 3);

        let method = definition_at_path(&path, None, offset + "first.".len())
            .unwrap()
            .unwrap();
        assert_eq!(Path::new(&method.path), path);
        assert_eq!(
            method.span.start,
            source.find("fn process(value Str)").unwrap()
        );

        let offset = source.find("imported.summary()").unwrap() + "imported.".len();
        let imported = definition_at_path(&path, None, offset).unwrap().unwrap();
        assert!(
            imported
                .path
                .ends_with("examples/features/mixins_support.lum")
        );
    }

    #[test]
    fn top_level_declarations_require_public_for_external_imports() {
        let temp = workspace_root().join("rust/target/resolver-explicit-public-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            temp.join("support.lum"),
            r#"
module support

fn hidden() -> Int = 1
public fn exposed() -> Int = 2

shape HiddenValue {
    value Int
}

public shape ExposedValue {
    value Int
}
"#,
        )
        .expect("write support");

        let visible = temp.join("visible.lum");
        fs::write(
            &visible,
            r#"
module app
use support/{exposed, ExposedValue}

fn main() -> Int = exposed() + ExposedValue(1).value
"#,
        )
        .expect("write visible consumer");
        let result = resolve_path(&visible).expect("resolve explicit public imports");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let hidden = temp.join("hidden.lum");
        fs::write(
            &hidden,
            r#"
module app
use support/{hidden, HiddenValue}

fn main() -> Int = hidden() + HiddenValue(1).value
"#,
        )
        .expect("write hidden consumer");
        let error = resolve_path(&hidden).expect_err("default-private imports must fail");
        assert!(
            error.contains("no visible symbol 'hidden'")
                || error.contains("no visible symbol 'HiddenValue'"),
            "unexpected error: {error}"
        );

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn private_stdlib_helper_types_are_not_ambient_names() {
        let temp = workspace_root().join("rust/target/resolver-private-stdlib-helper-test.lum");
        fs::write(
            &temp,
            r#"
module app

fn consume(value VectorApi[Int]) -> Unit {}
"#,
        )
        .expect("write source");
        let result = resolve_path(&temp).expect("resolve source");
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.diagnostic.code == "undefined_type"
                    && diagnostic.diagnostic.message.contains("VectorApi")
            }),
            "{:#?}",
            result.diagnostics
        );
        let _ = fs::remove_file(&temp);
    }

    #[test]
    fn resolves_selected_repo_sources() {
        let root = workspace_root();
        let files = [
            root.join("stdlib/option.lum"),
            root.join("stdlib/range.lum"),
            root.join("examples/import_forms.lum"),
            root.join("examples/classes.lum"),
            root.join("examples/features/match_enums.lum"),
            root.join("examples/random_code/bumper.lum"),
        ];
        let mut failures = Vec::new();
        for path in files {
            match resolve_path(&path) {
                Ok(result) if result.diagnostics.is_empty() => {}
                Ok(result) => failures.push(format!(
                    "resolve {}: {:#?}",
                    path.strip_prefix(&root).unwrap_or(&path).display(),
                    result.diagnostics
                )),
                Err(err) => failures.push(format!(
                    "load {}: {}",
                    path.strip_prefix(&root).unwrap_or(&path).display(),
                    err
                )),
            }
        }

        assert!(
            failures.is_empty(),
            "repo resolve failures:\n{}",
            failures.join("\n\n")
        );
    }

    #[test]
    fn formats_path_diagnostics_with_blank_separators() {
        let diagnostics = vec![
            Diagnostic::error(
                "first",
                "one",
                crate::source::Span::new(
                    0,
                    1,
                    crate::source::LineColumn::new(2, 3),
                    crate::source::LineColumn::new(2, 4),
                ),
            ),
            Diagnostic::error(
                "second",
                "two",
                crate::source::Span::new(
                    1,
                    2,
                    crate::source::LineColumn::new(4, 5),
                    crate::source::LineColumn::new(4, 6),
                ),
            ),
        ];

        let rendered = format_path_diagnostics(
            Path::new("/tmp/test.lum"),
            Some("abc\n12345\n\n123456\n"),
            &diagnostics,
        );
        assert_eq!(
            rendered,
            "error[first]: one\n  --> /tmp/test.lum:2:3\n  |\n2 | 12345\n  |   ^ one\n\nerror[second]: two\n  --> /tmp/test.lum:4:5\n  |\n4 | 123456\n  |     ^ two"
        );
    }
}
