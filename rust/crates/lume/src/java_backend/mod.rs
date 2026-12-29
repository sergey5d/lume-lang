use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

mod emit;

use crate::{
    Diagnostic,
    ast::{
        FieldDecl, ImportDecl, ImportSymbol, Item, MethodDecl, ModuleDecl, Param, Program,
        TypeDecl, TypeKind, TypeMember, TypeParam, TypeRef, Visibility,
    },
    backend::bundle::build_backend_bundle_with_load_options,
    resolver::{LibraryModule, LocatedDiagnostic, ModuleLoadOptions, parse_program_from_path},
    source::{LineColumn, Span},
};

#[derive(Debug, Clone)]
pub struct JavaBackendOptions {
    pub output_dir: PathBuf,
    pub classpath: Vec<PathBuf>,
}

impl JavaBackendOptions {
    pub fn new(output_dir: impl Into<PathBuf>) -> Self {
        Self {
            output_dir: output_dir.into(),
            classpath: Vec::new(),
        }
    }

    pub fn with_classpath_entry(mut self, entry: impl Into<PathBuf>) -> Self {
        self.classpath.push(entry.into());
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct JavaBackendResult {
    pub diagnostics: Vec<LocatedDiagnostic>,
    pub warnings: Vec<LocatedDiagnostic>,
    pub written_files: Vec<PathBuf>,
}

pub fn generate_java_path(
    path: impl AsRef<Path>,
    options: JavaBackendOptions,
) -> Result<JavaBackendResult, String> {
    let path = path.as_ref();
    let discovered_externals = discover_java_external_symbols(path)?;
    let external_resolution = resolve_external_classes(&discovered_externals, &options)?;
    if !external_resolution.diagnostics.is_empty() {
        return Ok(JavaBackendResult {
            diagnostics: external_resolution.diagnostics,
            warnings: Vec::new(),
            written_files: Vec::new(),
        });
    }

    let mut load_options = ModuleLoadOptions::default();
    load_options
        .library_modules
        .extend(external_resolution.library_modules.clone());
    let bundled = build_backend_bundle_with_load_options(path, &load_options)?;
    if !bundled.diagnostics.is_empty() {
        return Ok(JavaBackendResult {
            diagnostics: bundled.diagnostics,
            warnings: bundled.warnings,
            written_files: Vec::new(),
        });
    }

    let warnings = bundled.warnings;

    let bundle = bundled
        .bundle
        .expect("backend bundle after successful build");
    let sources = emit::render_declaration_skeletons(
        &bundle,
        &external_resolution.classes,
        discovered_externals.native_regex,
    );
    let unsupported_diagnostics =
        unsupported_java_body_diagnostics(&bundle.root_display_path, &sources);
    if !unsupported_diagnostics.is_empty() {
        return Ok(JavaBackendResult {
            diagnostics: unsupported_diagnostics,
            warnings,
            written_files: Vec::new(),
        });
    }

    let mut written_files = Vec::new();
    for source in sources {
        let path = options.output_dir.join(source.relative_path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("create {}: {err}", parent.display()))?;
        }
        fs::write(&path, source.contents)
            .map_err(|err| format!("write {}: {err}", path.display()))?;
        written_files.push(path);
    }

    Ok(JavaBackendResult {
        diagnostics: Vec::new(),
        warnings,
        written_files,
    })
}

fn unsupported_java_body_diagnostics(
    root_display_path: &str,
    sources: &[emit::JavaSource],
) -> Vec<LocatedDiagnostic> {
    sources
        .iter()
        .filter(|source| source.contents.contains(emit::JAVA_UNSUPPORTED_STUB_MARKER))
        .map(|source| LocatedDiagnostic {
            path: root_display_path.to_string(),
            diagnostic: Diagnostic::error(
                "java_backend_unsupported_body",
                format!(
                    "Java backend cannot generate every method body in '{}'",
                    source.relative_path.display()
                ),
                Span::new(0, 0, LineColumn::new(1, 1), LineColumn::new(1, 1)),
            )
            .with_label("Java generation stopped here")
            .with_note("previous versions emitted a runtime UnsupportedOperationException stub; this is now a compile-time error")
            .with_help("simplify the Lume method body or implement the missing Java backend emission path"),
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
struct JavaExternalSymbols {
    symbols: Vec<JavaExternalSymbol>,
    local_type_names: HashMap<String, String>,
    native_regex: bool,
}

#[derive(Debug, Clone)]
struct JavaExternalSymbol {
    module_path: String,
    lume_name: String,
    qualified_name: String,
    source_path: String,
    span: crate::source::Span,
}

#[derive(Debug, Clone, Default)]
struct ExternalClassResolution {
    diagnostics: Vec<LocatedDiagnostic>,
    library_modules: HashMap<String, LibraryModule>,
    classes: HashMap<String, JavaExternalClass>,
}

#[derive(Debug, Clone)]
pub(crate) struct JavaExternalClass {
    pub(crate) qualified_name: String,
    pub(crate) kind: TypeKind,
    pub(crate) type_params: Vec<String>,
    pub(crate) lume_generated: bool,
    pub(crate) retains_type_arguments: bool,
    with_bounds: Vec<TypeRef>,
    inherit_qualified_names: Vec<String>,
    fields: Vec<JavaExternalField>,
    constructors: Vec<JavaExternalCallable>,
    pub(crate) methods: Vec<JavaExternalCallable>,
}

#[derive(Debug, Clone)]
struct JavaExternalField {
    name: String,
    ty: Option<TypeRef>,
    initializer: Option<crate::ast::Expr>,
}

#[derive(Debug, Clone)]
pub(crate) struct JavaExternalCallable {
    pub(crate) name: String,
    type_params: Vec<String>,
    reified_type_params: Vec<String>,
    pub(crate) params: Vec<JavaExternalParam>,
    pub(crate) return_type: Option<TypeRef>,
}

#[derive(Debug, Clone)]
pub(crate) struct JavaExternalParam {
    name: String,
    ty: Option<TypeRef>,
    variadic: bool,
    pub(crate) coercion: Option<JavaPrimitiveCoercion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JavaPrimitiveCoercion {
    Byte,
    Short,
    Int,
    Float,
}

fn discover_java_external_symbols(path: &Path) -> Result<JavaExternalSymbols, String> {
    let mut discovered = JavaExternalSymbols::default();
    let mut visited = HashSet::new();
    let source_root = path
        .parent()
        .ok_or_else(|| format!("resolve module base for {}", path.display()))?
        .to_path_buf();
    discover_java_external_symbols_from_path(path, &source_root, &mut visited, &mut discovered)?;
    Ok(discovered)
}

fn discover_java_external_symbols_from_path(
    path: &Path,
    source_root: &Path,
    visited: &mut HashSet<PathBuf>,
    discovered: &mut JavaExternalSymbols,
) -> Result<(), String> {
    let abs = fs::canonicalize(path).map_err(|err| format!("resolve {}: {err}", path.display()))?;
    if !visited.insert(abs.clone()) {
        return Ok(());
    }

    let program = parse_program_from_path(&abs)?;
    collect_local_lume_type_names(&program, discovered);
    let base_dir = abs
        .parent()
        .ok_or_else(|| format!("resolve module base for {}", abs.display()))?;
    for import in &program.imports {
        if import.path == "lume/regex" {
            discovered.native_regex = true;
            continue;
        }
        let module_file = format!("{}.lum", import.path);
        let rooted_child_path = source_root.join(&module_file);
        let relative_child_path = base_dir.join(&module_file);
        let child_path = if rooted_child_path.exists() {
            Some(rooted_child_path)
        } else if relative_child_path.exists() {
            Some(relative_child_path)
        } else {
            None
        };
        if let Some(child_path) = child_path {
            discover_java_external_symbols_from_path(
                &child_path,
                source_root,
                visited,
                discovered,
            )?;
        } else {
            collect_java_external_symbols_from_import(import, &abs, discovered);
        }
    }
    Ok(())
}

fn collect_local_lume_type_names(program: &Program, discovered: &mut JavaExternalSymbols) {
    let Some(module) = program.module.as_ref() else {
        return;
    };
    let package = module.name.replace('/', ".");
    for item in &program.items {
        let Item::Type(decl) = item else {
            continue;
        };
        discovered
            .local_type_names
            .entry(format!("{package}.{}", decl.name))
            .or_insert_with(|| decl.name.clone());
    }
}

fn collect_java_external_symbols_from_import(
    import: &ImportDecl,
    source_path: &Path,
    discovered: &mut JavaExternalSymbols,
) {
    if import.object_name.is_some() || import.wildcard || import.symbols.is_empty() {
        return;
    }
    let package = import.path.replace('/', ".");
    for symbol in &import.symbols {
        let qualified_name = format!("{package}.{}", symbol.name);
        let lume_name = symbol.alias.clone().unwrap_or_else(|| symbol.name.clone());
        if discovered
            .symbols
            .iter()
            .any(|existing| existing.qualified_name == qualified_name)
        {
            continue;
        }
        discovered.symbols.push(JavaExternalSymbol {
            module_path: import.path.clone(),
            lume_name,
            qualified_name,
            source_path: source_path.display().to_string(),
            span: symbol.span,
        });
    }
}

fn java_library_modules(
    externals: &JavaExternalSymbols,
    classes_by_qualified: &HashMap<String, JavaExternalClass>,
) -> HashMap<String, LibraryModule> {
    let modules_by_name = externals
        .symbols
        .iter()
        .filter(|symbol| classes_by_qualified.contains_key(&symbol.qualified_name))
        .map(|symbol| (symbol.lume_name.clone(), symbol.module_path.clone()))
        .collect::<HashMap<_, _>>();
    let mut exposed_names = modules_by_name.keys().cloned().collect::<HashSet<_>>();
    exposed_names.extend(externals.local_type_names.values().cloned());
    let mut grouped = HashMap::<String, Vec<&JavaExternalSymbol>>::new();
    for symbol in &externals.symbols {
        if classes_by_qualified.contains_key(&symbol.qualified_name) {
            grouped
                .entry(symbol.module_path.clone())
                .or_default()
                .push(symbol);
        }
    }

    grouped
        .into_iter()
        .map(|(module_path, symbols)| {
            let span = symbols
                .first()
                .map(|symbol| symbol.span)
                .expect("grouped java library module has at least one symbol");
            let mut seen = HashSet::new();
            let mut items = symbols
                .into_iter()
                .filter(|symbol| seen.insert(symbol.lume_name.clone()))
                .filter_map(|symbol| {
                    classes_by_qualified
                        .get(&symbol.qualified_name)
                        .map(|class| {
                            Item::Type(java_library_type_decl(
                                &symbol.lume_name,
                                class,
                                &exposed_names,
                                symbol.span,
                            ))
                        })
                })
                .collect::<Vec<_>>();
            let existing_names = items
                .iter()
                .filter_map(|item| match item {
                    Item::Type(decl) => Some(decl.name.clone()),
                    _ => None,
                })
                .collect::<HashSet<_>>();
            let typecheck_only_types =
                java_library_local_placeholder_names(&module_path, externals, &existing_names);
            items.extend(java_library_local_placeholder_items(
                &typecheck_only_types,
                span,
            ));
            let imports = java_library_imports(&module_path, &items, &modules_by_name, span);
            (
                module_path.clone(),
                LibraryModule {
                    program: Program {
                        module: Some(ModuleDecl {
                            name: module_path,
                            span,
                        }),
                        imports,
                        items,
                        span: Some(span),
                    },
                    typecheck_only_types,
                    source_path: None,
                },
            )
        })
        .collect()
}

fn java_library_local_placeholder_names(
    module_path: &str,
    externals: &JavaExternalSymbols,
    existing_names: &HashSet<String>,
) -> HashSet<String> {
    let package = module_path.replace('/', ".");
    let prefix = format!("{package}.");
    externals
        .local_type_names
        .iter()
        .filter_map(|(qualified, name)| {
            (qualified.starts_with(&prefix) && !existing_names.contains(name))
                .then_some(name.clone())
        })
        .collect()
}

fn java_library_local_placeholder_items(
    typecheck_only_types: &HashSet<String>,
    span: crate::source::Span,
) -> Vec<Item> {
    let mut names = typecheck_only_types.iter().cloned().collect::<Vec<_>>();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            Item::Type(TypeDecl {
                annotations: Vec::new(),
                visibility: Visibility::Default,
                kind: TypeKind::Interface,
                name,
                type_params: Vec::new(),
                type_conditions: Vec::new(),
                with_bounds: Vec::new(),
                mixins: Vec::new(),
                mixin_initializers: Vec::new(),
                members: Vec::new(),
                unpack: None,
                span,
            })
        })
        .collect()
}

fn java_library_type_decl(
    name: &str,
    external_class: &JavaExternalClass,
    exposed_names: &HashSet<String>,
    span: crate::source::Span,
) -> TypeDecl {
    TypeDecl {
        annotations: Vec::new(),
        visibility: Visibility::Default,
        kind: external_class.kind,
        name: name.to_string(),
        type_params: external_class
            .type_params
            .iter()
            .map(|name| TypeParam {
                name: name.clone(),
                reified: false,
                bounds: Vec::new(),
                span,
            })
            .collect(),
        type_conditions: Vec::new(),
        with_bounds: external_class
            .with_bounds
            .iter()
            .filter(|bound| java_library_type_ref_is_exposed(bound, exposed_names))
            .cloned()
            .collect(),
        members: java_library_members(external_class, exposed_names, span),
        mixins: Vec::new(),
        mixin_initializers: Vec::new(),
        unpack: None,
        span,
    }
}

fn java_library_type_ref_is_exposed(ty: &TypeRef, exposed_names: &HashSet<String>) -> bool {
    match ty {
        TypeRef::Wildcard { .. } => true,
        TypeRef::Named { name, args, .. } => {
            java_library_name_is_exposed(name, exposed_names)
                && args
                    .iter()
                    .all(|arg| java_library_type_ref_is_exposed(arg, exposed_names))
        }
        TypeRef::Record { fields, .. } => fields
            .iter()
            .all(|field| java_library_type_ref_is_exposed(&field.ty, exposed_names)),
        TypeRef::Function { params, ret, .. } => {
            params
                .iter()
                .all(|param| java_library_type_ref_is_exposed(param, exposed_names))
                && java_library_type_ref_is_exposed(ret, exposed_names)
        }
        TypeRef::Union { members, .. } => members
            .iter()
            .all(|member| java_library_type_ref_is_exposed(member, exposed_names)),
    }
}

fn java_library_name_is_exposed(name: &str, exposed_names: &HashSet<String>) -> bool {
    matches!(
        name,
        "Any"
            | "Bool"
            | "Int"
            | "Float"
            | "Char"
            | "Str"
            | "Unit"
            | "Never"
            | "Array"
            | "Iterator"
            | "Vector"
            | "LinkedList"
            | "Set"
            | "Map"
            | "Option"
            | "Result"
            | "Either"
    ) || exposed_names.contains(name)
}

fn java_library_imports(
    module_path: &str,
    items: &[Item],
    modules_by_name: &HashMap<String, String>,
    span: crate::source::Span,
) -> Vec<ImportDecl> {
    let mut names = HashSet::new();
    for item in items {
        collect_java_library_item_type_refs(item, &mut names);
    }

    let mut grouped = BTreeMap::<String, Vec<String>>::new();
    for name in names {
        let Some(dep_module) = modules_by_name.get(&name) else {
            continue;
        };
        if dep_module == module_path {
            continue;
        }
        grouped
            .entry(dep_module.clone())
            .or_default()
            .push(name.clone());
    }

    grouped
        .into_iter()
        .map(|(path, mut names)| {
            names.sort();
            names.dedup();
            ImportDecl {
                path,
                alias: None,
                object_name: None,
                wildcard: false,
                symbols: names
                    .into_iter()
                    .map(|name| ImportSymbol {
                        name,
                        alias: None,
                        span,
                    })
                    .collect(),
                span,
            }
        })
        .collect()
}

fn collect_java_library_item_type_refs(item: &Item, names: &mut HashSet<String>) {
    let Item::Type(decl) = item else {
        if let Item::Extension(block) = item {
            collect_java_library_type_ref(&block.target, names);
            for method in &block.methods {
                collect_java_library_method_type_refs(method, names);
            }
        }
        return;
    };
    for bound in &decl.with_bounds {
        collect_java_library_type_ref(bound, names);
    }
    for param in &decl.type_params {
        for bound in &param.bounds {
            collect_java_library_type_ref(bound, names);
        }
    }
    for member in &decl.members {
        match member {
            TypeMember::Field(field) => {
                if let Some(ty) = &field.ty {
                    collect_java_library_type_ref(ty, names);
                }
            }
            TypeMember::Method(method) => collect_java_library_method_type_refs(method, names),
            TypeMember::Case(case) => {
                for field in &case.fields {
                    if let Some(ty) = &field.ty {
                        collect_java_library_type_ref(ty, names);
                    }
                }
                for method in &case.methods {
                    collect_java_library_method_type_refs(method, names);
                }
            }
        }
    }
}

fn collect_java_library_method_type_refs(method: &MethodDecl, names: &mut HashSet<String>) {
    for type_param in &method.type_params {
        for bound in &type_param.bounds {
            collect_java_library_type_ref(bound, names);
        }
    }
    for param in &method.params {
        if let Some(ty) = &param.ty {
            collect_java_library_type_ref(ty, names);
        }
    }
    if let Some(ret) = &method.return_type {
        collect_java_library_type_ref(ret, names);
    }
}

fn collect_java_library_type_ref(ty: &TypeRef, names: &mut HashSet<String>) {
    match ty {
        TypeRef::Wildcard { .. } => {}
        TypeRef::Named { name, args, .. } => {
            names.insert(name.clone());
            for arg in args {
                collect_java_library_type_ref(arg, names);
            }
        }
        TypeRef::Record { fields, .. } => {
            for field in fields {
                collect_java_library_type_ref(&field.ty, names);
            }
        }
        TypeRef::Function { params, ret, .. } => {
            for param in params {
                collect_java_library_type_ref(param, names);
            }
            collect_java_library_type_ref(ret, names);
        }
        TypeRef::Union { members, .. } => {
            for member in members {
                collect_java_library_type_ref(member, names);
            }
        }
    }
}

fn java_library_members(
    external_class: &JavaExternalClass,
    exposed_names: &HashSet<String>,
    span: crate::source::Span,
) -> Vec<TypeMember> {
    let mut class_exposed_names = exposed_names.clone();
    class_exposed_names.extend(external_class.type_params.iter().cloned());

    if external_class.kind == TypeKind::Annotation {
        return external_class
            .methods
            .iter()
            .map(|method| sanitize_java_callable_for_library(method, &class_exposed_names, span))
            .filter_map(|method| java_library_annotation_field(&method, span))
            .collect();
    }
    let fields = external_class
        .fields
        .iter()
        .map(|field| java_library_field(field, &class_exposed_names, span));

    fields
        .chain(
            external_class
                .constructors
                .iter()
                .map(|constructor| {
                    let constructor =
                        sanitize_java_callable_for_library(constructor, &class_exposed_names, span);
                    java_library_method("new", &constructor, None, span)
                })
                .chain(external_class.methods.iter().map(|method| {
                    let mut method_exposed_names = class_exposed_names.clone();
                    method_exposed_names.extend(method.type_params.iter().cloned());
                    let method =
                        sanitize_java_callable_for_library(method, &method_exposed_names, span);
                    java_library_method(
                        method.name.as_str(),
                        &method,
                        method.return_type.clone(),
                        span,
                    )
                })),
        )
        .collect()
}

fn sanitize_java_callable_for_library(
    callable: &JavaExternalCallable,
    exposed_names: &HashSet<String>,
    span: crate::source::Span,
) -> JavaExternalCallable {
    JavaExternalCallable {
        name: callable.name.clone(),
        type_params: callable.type_params.clone(),
        reified_type_params: callable.reified_type_params.clone(),
        params: callable
            .params
            .iter()
            .map(|param| JavaExternalParam {
                name: param.name.clone(),
                ty: param
                    .ty
                    .as_ref()
                    .map(|ty| sanitize_java_type_ref_for_library(ty, exposed_names, span)),
                variadic: param.variadic,
                coercion: param.coercion,
            })
            .collect(),
        return_type: callable
            .return_type
            .as_ref()
            .map(|ty| sanitize_java_type_ref_for_library(ty, exposed_names, span)),
    }
}

fn sanitize_java_type_ref_for_library(
    ty: &TypeRef,
    exposed_names: &HashSet<String>,
    fallback_span: crate::source::Span,
) -> TypeRef {
    match ty {
        TypeRef::Wildcard { span } => TypeRef::Wildcard { span: *span },
        TypeRef::Named { name, args, span } => {
            if !java_library_name_is_exposed(name, exposed_names) {
                return TypeRef::Named {
                    name: "Any".to_string(),
                    args: Vec::new(),
                    span: *span,
                };
            }
            TypeRef::Named {
                name: name.clone(),
                args: args
                    .iter()
                    .map(|arg| {
                        sanitize_java_type_ref_for_library(arg, exposed_names, fallback_span)
                    })
                    .collect(),
                span: *span,
            }
        }
        TypeRef::Record { fields, span } => TypeRef::Record {
            fields: fields
                .iter()
                .map(|field| crate::ast::RecordTypeField {
                    name: field.name.clone(),
                    ty: sanitize_java_type_ref_for_library(&field.ty, exposed_names, fallback_span),
                    span: field.span,
                })
                .collect(),
            span: *span,
        },
        TypeRef::Function { params, ret, span } => TypeRef::Function {
            params: params
                .iter()
                .map(|param| {
                    sanitize_java_type_ref_for_library(param, exposed_names, fallback_span)
                })
                .collect(),
            ret: Box::new(sanitize_java_type_ref_for_library(
                ret,
                exposed_names,
                fallback_span,
            )),
            span: *span,
        },
        TypeRef::Union { members, span } => TypeRef::Union {
            members: members
                .iter()
                .map(|member| {
                    sanitize_java_type_ref_for_library(member, exposed_names, fallback_span)
                })
                .collect(),
            span: *span,
        },
    }
}

fn java_library_annotation_field(
    callable: &JavaExternalCallable,
    span: crate::source::Span,
) -> Option<TypeMember> {
    if !callable.params.is_empty() {
        return None;
    }
    Some(TypeMember::Field(FieldDecl {
        from_mixin: false,
        annotations: Vec::new(),
        visibility: Visibility::Default,
        mutable: false,
        name: callable.name.clone(),
        ty: callable.return_type.clone(),
        initializer: None,
        span,
    }))
}

fn java_library_field(
    field: &JavaExternalField,
    exposed_names: &HashSet<String>,
    span: crate::source::Span,
) -> TypeMember {
    TypeMember::Field(FieldDecl {
        from_mixin: false,
        annotations: Vec::new(),
        visibility: Visibility::Default,
        mutable: false,
        name: field.name.clone(),
        ty: field
            .ty
            .as_ref()
            .map(|ty| sanitize_java_type_ref_for_library(ty, exposed_names, span)),
        initializer: field.initializer.clone(),
        span,
    })
}

fn java_library_default_initializer_marker(
    ty: Option<&TypeRef>,
    exposed_names: &HashSet<String>,
    span: crate::source::Span,
) -> crate::ast::Expr {
    let ty = ty.map(|ty| sanitize_java_type_ref_for_library(ty, exposed_names, span));
    match ty.as_ref() {
        Some(TypeRef::Named { name, .. }) if name == "Bool" => {
            crate::ast::Expr::Bool { value: false, span }
        }
        Some(TypeRef::Named { name, .. }) if matches!(name.as_str(), "Int" | "Char") => {
            crate::ast::Expr::Integer {
                raw: "0".to_string(),
                span,
            }
        }
        Some(TypeRef::Named { name, .. }) if name == "Float" => crate::ast::Expr::Float {
            raw: "0.0".to_string(),
            span,
        },
        Some(TypeRef::Named { name, .. }) if name == "Unit" => crate::ast::Expr::Unit { span },
        _ => crate::ast::Expr::String {
            raw: String::new(),
            span,
        },
    }
}

fn java_library_method(
    name: &str,
    callable: &JavaExternalCallable,
    return_type: Option<TypeRef>,
    span: crate::source::Span,
) -> TypeMember {
    let reified_type_params = callable
        .reified_type_params
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    TypeMember::Method(MethodDecl {
        annotations: Vec::new(),
        visibility: Visibility::Default,
        name: name.to_string(),
        getter: false,
        type_params: callable
            .type_params
            .iter()
            .map(|name| TypeParam {
                name: name.clone(),
                reified: reified_type_params.contains(name.as_str()),
                bounds: Vec::new(),
                span,
            })
            .collect(),
        type_conditions: Vec::new(),
        params: callable
            .params
            .iter()
            .map(|param| Param {
                name: param.name.clone(),
                ty: param.ty.clone(),
                initializer: None,
                variadic: param.variadic,
                span,
            })
            .collect(),
        return_type,
        body: None,
        span,
    })
}

fn resolve_external_classes(
    externals: &JavaExternalSymbols,
    options: &JavaBackendOptions,
) -> Result<ExternalClassResolution, String> {
    let classpath_entries = effective_java_classpath(options);
    let index = JavaClasspathIndex::from_entries(&classpath_entries)?;
    let classpath = java_classpath(&classpath_entries)?;
    let mut local_type_names = externals.local_type_names.clone();
    local_type_names.extend(
        externals
            .symbols
            .iter()
            .map(|symbol| (symbol.qualified_name.clone(), symbol.lume_name.clone())),
    );
    let mut diagnostics = Vec::new();
    let mut classes_by_qualified = HashMap::new();
    let mut seen = HashSet::new();
    for symbol in &externals.symbols {
        if !seen.insert(symbol.qualified_name.clone()) {
            continue;
        }
        if !index.could_contain(&symbol.qualified_name) {
            diagnostics.push(missing_java_class_diagnostic(symbol));
            continue;
        }
        let Some(descriptor) = inspect_java_class(
            classpath.as_deref(),
            &symbol.qualified_name,
            &local_type_names,
            symbol.span,
        )?
        else {
            diagnostics.push(missing_java_class_diagnostic(symbol));
            continue;
        };
        classes_by_qualified.insert(symbol.qualified_name.clone(), descriptor.class);
    }
    load_inherited_java_classes(
        &mut classes_by_qualified,
        &mut local_type_names,
        classpath.as_deref(),
        &index,
    )?;
    flatten_inherited_java_methods(&mut classes_by_qualified, &local_type_names);
    let classes = externals
        .symbols
        .iter()
        .filter_map(|symbol| {
            classes_by_qualified
                .get(&symbol.qualified_name)
                .cloned()
                .map(|class| (symbol.lume_name.clone(), class))
        })
        .collect::<HashMap<_, _>>();
    let library_modules = java_library_modules(externals, &classes_by_qualified);
    Ok(ExternalClassResolution {
        diagnostics,
        library_modules,
        classes,
    })
}

fn load_inherited_java_classes(
    classes: &mut HashMap<String, JavaExternalClass>,
    local_type_names: &mut HashMap<String, String>,
    classpath: Option<&std::ffi::OsStr>,
    index: &JavaClasspathIndex,
) -> Result<(), String> {
    let mut inspected = classes.keys().cloned().collect::<HashSet<_>>();
    let mut queue = classes
        .values()
        .flat_map(|class| class.inherit_qualified_names.iter().cloned())
        .collect::<Vec<_>>();

    while let Some(qualified_name) = queue.pop() {
        if !inspected.insert(qualified_name.clone()) {
            continue;
        }
        if !index.could_contain(&qualified_name) {
            continue;
        }

        local_type_names
            .entry(qualified_name.clone())
            .or_insert_with(|| java_simple_name(&qualified_name).to_string());

        let Some(descriptor) = inspect_java_class(
            classpath,
            &qualified_name,
            local_type_names,
            synthetic_java_span(),
        )?
        else {
            continue;
        };

        queue.extend(descriptor.class.inherit_qualified_names.iter().cloned());
        classes.insert(qualified_name, descriptor.class);
    }

    Ok(())
}

fn flatten_inherited_java_methods(
    classes: &mut HashMap<String, JavaExternalClass>,
    local_type_names: &HashMap<String, String>,
) {
    let by_local_name = local_type_names
        .iter()
        .map(|(qualified, local)| (local.clone(), qualified.clone()))
        .collect::<HashMap<_, _>>();
    let snapshot = classes.clone();
    for class in classes.values_mut() {
        let mut seen = HashSet::new();
        let inherited = inherited_java_methods(class, &snapshot, &by_local_name, &mut seen);
        class.methods.extend(inherited);
    }
}

fn inherited_java_methods(
    class: &JavaExternalClass,
    classes: &HashMap<String, JavaExternalClass>,
    by_local_name: &HashMap<String, String>,
    seen: &mut HashSet<String>,
) -> Vec<JavaExternalCallable> {
    let mut methods = Vec::new();
    for bound in &class.with_bounds {
        let TypeRef::Named { name, args, .. } = bound else {
            continue;
        };
        let Some(qualified_name) = by_local_name.get(name) else {
            continue;
        };
        if !seen.insert(qualified_name.clone()) {
            continue;
        }
        let Some(bound_class) = classes.get(qualified_name) else {
            continue;
        };
        let subst = bound_class
            .type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect::<HashMap<_, _>>();
        methods.extend(
            bound_class
                .methods
                .iter()
                .map(|method| substitute_java_callable(method, &subst)),
        );
        methods.extend(
            inherited_java_methods(bound_class, classes, by_local_name, seen)
                .into_iter()
                .map(|method| substitute_java_callable(&method, &subst)),
        );
    }
    methods
}

fn substitute_java_callable(
    callable: &JavaExternalCallable,
    subst: &HashMap<String, TypeRef>,
) -> JavaExternalCallable {
    JavaExternalCallable {
        name: callable.name.clone(),
        type_params: callable.type_params.clone(),
        reified_type_params: callable.reified_type_params.clone(),
        params: callable
            .params
            .iter()
            .map(|param| JavaExternalParam {
                name: param.name.clone(),
                ty: param
                    .ty
                    .as_ref()
                    .map(|ty| substitute_java_type_ref(ty, subst)),
                variadic: param.variadic,
                coercion: param.coercion,
            })
            .collect(),
        return_type: callable
            .return_type
            .as_ref()
            .map(|ty| substitute_java_type_ref(ty, subst)),
    }
}

fn substitute_java_type_ref(ty: &TypeRef, subst: &HashMap<String, TypeRef>) -> TypeRef {
    match ty {
        TypeRef::Wildcard { span } => TypeRef::Wildcard { span: *span },
        TypeRef::Named { name, args, span } if args.is_empty() => {
            subst.get(name).cloned().unwrap_or_else(|| TypeRef::Named {
                name: name.clone(),
                args: Vec::new(),
                span: *span,
            })
        }
        TypeRef::Named { name, args, span } => TypeRef::Named {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| substitute_java_type_ref(arg, subst))
                .collect(),
            span: *span,
        },
        TypeRef::Record { fields, span } => TypeRef::Record {
            fields: fields
                .iter()
                .map(|field| crate::ast::RecordTypeField {
                    name: field.name.clone(),
                    ty: substitute_java_type_ref(&field.ty, subst),
                    span: field.span,
                })
                .collect(),
            span: *span,
        },
        TypeRef::Function { params, ret, span } => TypeRef::Function {
            params: params
                .iter()
                .map(|param| substitute_java_type_ref(param, subst))
                .collect(),
            ret: Box::new(substitute_java_type_ref(ret, subst)),
            span: *span,
        },
        TypeRef::Union { members, span } => TypeRef::Union {
            members: members
                .iter()
                .map(|member| substitute_java_type_ref(member, subst))
                .collect(),
            span: *span,
        },
    }
}

fn missing_java_class_diagnostic(symbol: &JavaExternalSymbol) -> LocatedDiagnostic {
    LocatedDiagnostic {
        path: symbol.source_path.clone(),
        diagnostic: Diagnostic::error(
            "missing_java_class",
            format!(
                "Java class '{}' is not available on the provided classpath",
                symbol.qualified_name
            ),
            symbol.span,
        )
        .with_label("class imported here")
        .with_help("add the jar or classes directory with --classpath <path>"),
    }
}

#[derive(Debug, Clone, Default)]
struct JavaClasspathIndex {
    classes: HashSet<String>,
    indexed_entries: bool,
}

impl JavaClasspathIndex {
    fn from_entries(entries: &[PathBuf]) -> Result<Self, String> {
        let mut index = Self::default();
        for entry in entries {
            index.indexed_entries = true;
            if entry.is_dir() {
                index_class_dir(entry, entry, &mut index.classes)?;
            } else if entry.extension().is_some_and(|ext| ext == "jar") {
                index_jar(entry, &mut index.classes)?;
            }
        }
        Ok(index)
    }

    fn could_contain(&self, qualified_name: &str) -> bool {
        !self.indexed_entries
            || qualified_name.starts_with("java.")
            || self.classes.contains(qualified_name)
    }
}

#[derive(Debug, Clone)]
struct JavaClassDescriptor {
    class: JavaExternalClass,
}

fn inspect_java_class(
    classpath: Option<&std::ffi::OsStr>,
    qualified_name: &str,
    local_type_names: &HashMap<String, String>,
    span: crate::source::Span,
) -> Result<Option<JavaClassDescriptor>, String> {
    let mut command = Command::new("javap");
    if let Some(classpath) = classpath {
        command.arg("-classpath").arg(classpath);
    }
    let output = command
        .arg("-private")
        .arg("-constants")
        .arg(qualified_name)
        .output()
        .map_err(|err| format!("run javap to inspect Java classpath: {err}"))?;
    if !output.status.success() {
        return Ok(None);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !javap_declares_public_type(&stdout, qualified_name) {
        return Ok(None);
    }
    Ok(Some(JavaClassDescriptor {
        class: parse_javap_class(&stdout, qualified_name, local_type_names, span),
    }))
}

fn javap_declares_public_type(output: &str, qualified_name: &str) -> bool {
    output.lines().any(|line| {
        let line = line.trim();
        line.starts_with("public ")
            && (line.contains(" class ") || line.contains(" interface ") || line.contains(" enum "))
            && line.contains(qualified_name)
    })
}

fn java_classpath(entries: &[PathBuf]) -> Result<Option<std::ffi::OsString>, String> {
    if entries.is_empty() {
        return Ok(None);
    }
    env::join_paths(entries)
        .map(Some)
        .map_err(|err| format!("build Java classpath: {err}"))
}

fn effective_java_classpath(options: &JavaBackendOptions) -> Vec<PathBuf> {
    let mut entries = options.classpath.clone();
    if let Some(core_jar) = discover_lume_core_jar() {
        push_unique_classpath_entry(&mut entries, core_jar);
    }
    entries
}

fn push_unique_classpath_entry(entries: &mut Vec<PathBuf>, entry: PathBuf) {
    let normalized = entry.canonicalize().unwrap_or(entry);
    let already_present = entries.iter().any(|existing| {
        existing
            .canonicalize()
            .map(|path| path == normalized)
            .unwrap_or_else(|_| existing == &normalized)
    });
    if !already_present {
        entries.push(normalized);
    }
}

fn discover_lume_core_jar() -> Option<PathBuf> {
    if let Some(path) = env::var_os("LUME_CORE_JAR").map(PathBuf::from) {
        if path.is_file() {
            return Some(path);
        }
    }

    let mut candidates = Vec::new();
    if let Ok(current_dir) = env::current_dir() {
        candidates.extend(lume_core_candidates_from_ancestors(&current_dir));
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("lume-core.jar"));
            if let Some(bin_parent) = parent.parent() {
                candidates.push(bin_parent.join("lib/lume-core.jar"));
            }
            candidates.extend(lume_core_candidates_from_ancestors(parent));
        }
    }
    candidates.push(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../lume/core/build/libs/lume-core.jar"),
    );

    candidates.into_iter().find(|path| path.is_file())
}

fn lume_core_candidates_from_ancestors(path: &Path) -> Vec<PathBuf> {
    path.ancestors()
        .map(|ancestor| ancestor.join("lume/core/build/libs/lume-core.jar"))
        .collect()
}

fn parse_javap_type_params(output: &str, qualified_name: &str) -> Vec<String> {
    let prefix = format!("{qualified_name}<");
    let Some(line) = output
        .lines()
        .find(|line| line.contains(" class ") || line.contains(" interface "))
    else {
        return Vec::new();
    };
    let Some(start) = line.find(&prefix).map(|index| index + prefix.len()) else {
        return Vec::new();
    };
    let Some(end) = line[start..].find('>').map(|index| start + index) else {
        return Vec::new();
    };
    line[start..end]
        .split(',')
        .filter_map(|param| {
            param
                .split_whitespace()
                .next()
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .collect()
}

enum ParsedJavaCallable {
    Constructor(JavaExternalCallable),
    Method(JavaExternalCallable),
}

#[derive(Clone)]
struct JavaTypeContext<'a> {
    local_type_names: &'a HashMap<String, String>,
    type_params: HashSet<String>,
    current_package: &'a str,
    allow_cross_package_refs: bool,
    span: crate::source::Span,
}

fn parse_javap_class(
    output: &str,
    qualified_name: &str,
    local_type_names: &HashMap<String, String>,
    span: crate::source::Span,
) -> JavaExternalClass {
    let type_params = parse_javap_type_params(output, qualified_name);
    let lume_generated = javap_lume_generated(output);
    let retains_type_arguments = lume_generated
        && parse_javap_lume_string_constant(output, "LUME_GENERIC_METADATA").is_some();
    let header = output
        .lines()
        .find(|line| line.contains(" class ") || line.contains(" interface "))
        .unwrap_or_default();
    let kind = if lume_generated {
        parse_javap_lume_kind(output).unwrap_or_else(|| {
            if output.contains("extends java.lang.annotation.Annotation") {
                crate::ast::TypeKind::Annotation
            } else if header.contains(" interface ") {
                crate::ast::TypeKind::Interface
            } else {
                crate::ast::TypeKind::Class
            }
        })
    } else if output.contains("extends java.lang.annotation.Annotation") {
        TypeKind::Annotation
    } else if header.contains(" interface ") {
        TypeKind::Interface
    } else {
        TypeKind::Class
    };
    let current_package = java_package_name(qualified_name);
    let ctx = JavaTypeContext {
        local_type_names,
        type_params: type_params.iter().cloned().collect(),
        current_package,
        allow_cross_package_refs: false,
        span,
    };
    let bounds_ctx = JavaTypeContext {
        allow_cross_package_refs: true,
        ..ctx.clone()
    };
    let with_bounds = parse_javap_bounds(header, kind, &bounds_ctx);
    let default_fields = parse_javap_lume_default_fields(output);
    let default_values = parse_javap_lume_default_field_values(output, span);
    let fields = if lume_generated && kind == TypeKind::Record {
        parse_javap_record_fields(output, &ctx, &default_fields, &default_values, span)
            .into_iter()
            .filter(|field| !retains_type_arguments || field.name != "__lume$type_args")
            .collect()
    } else {
        Vec::new()
    };
    let mut constructors = Vec::new();
    let mut methods = Vec::new();

    for line in output.lines() {
        if retains_type_arguments
            && line.contains(&format!(" {qualified_name}(lume.core.LumeType[]"))
        {
            continue;
        }
        let ctx = JavaTypeContext {
            local_type_names,
            type_params: type_params.iter().cloned().collect(),
            current_package,
            allow_cross_package_refs: false,
            span,
        };
        match parse_javap_callable_line(line, qualified_name, ctx, javap_lume_generated(output)) {
            Some(ParsedJavaCallable::Constructor(constructor)) => constructors.push(constructor),
            Some(ParsedJavaCallable::Method(method)) => methods.push(method),
            None => {}
        }
    }
    if lume_generated && kind == TypeKind::Record {
        constructors.clear();
    }
    if lume_generated {
        methods.retain(|method| {
            method.name != "runtimeType"
                && (!retains_type_arguments || method.name != "__lume$type_args")
        });
    }
    if kind == TypeKind::Record && !fields.is_empty() {
        let field_names = fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<HashSet<_>>();
        methods.retain(|method| {
            !(method.params.is_empty() && field_names.contains(method.name.as_str()))
        });
    }

    JavaExternalClass {
        qualified_name: qualified_name.to_string(),
        kind,
        type_params,
        lume_generated,
        retains_type_arguments,
        with_bounds,
        inherit_qualified_names: parse_javap_bound_qualified_names(header, kind),
        fields,
        constructors,
        methods,
    }
}

fn parse_javap_lume_kind(output: &str) -> Option<TypeKind> {
    match parse_javap_lume_string_constant(output, "LUME_KIND")?.as_str() {
        "annotation" => Some(TypeKind::Annotation),
        "class" => Some(TypeKind::Class),
        "shape" => Some(TypeKind::Record),
        "object" => Some(TypeKind::Object),
        "interface" => Some(TypeKind::Interface),
        "union" => Some(TypeKind::Enum),
        _ => None,
    }
}

fn parse_javap_lume_default_fields(output: &str) -> HashSet<String> {
    parse_javap_lume_string_constant(output, "LUME_DEFAULT_FIELDS")
        .unwrap_or_default()
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_javap_lume_default_field_values(
    output: &str,
    span: crate::source::Span,
) -> HashMap<String, crate::ast::Expr> {
    parse_javap_lume_string_constant(output, "LUME_DEFAULT_FIELD_VALUES")
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let name = metadata_unescape(parts.next()?);
            let tag = parts.next()?;
            let value = metadata_unescape(parts.next().unwrap_or_default());
            parse_lume_default_metadata_expr(tag, &value, span).map(|expr| (name, expr))
        })
        .collect()
}

fn parse_lume_default_metadata_expr(
    tag: &str,
    value: &str,
    span: crate::source::Span,
) -> Option<crate::ast::Expr> {
    match tag {
        "unit" => Some(crate::ast::Expr::Unit { span }),
        "bool" => Some(crate::ast::Expr::Bool {
            value: value == "true",
            span,
        }),
        "int" => Some(crate::ast::Expr::Integer {
            raw: value.to_string(),
            span,
        }),
        "float" => Some(crate::ast::Expr::Float {
            raw: value.to_string(),
            span,
        }),
        "decimal" => Some(crate::ast::Expr::Decimal {
            raw: format!("{value}d"),
            span,
        }),
        "str" => Some(crate::ast::Expr::String {
            raw: value.to_string(),
            span,
        }),
        _ => None,
    }
}

fn parse_javap_lume_string_constant(output: &str, name: &str) -> Option<String> {
    let marker = format!("public static final java.lang.String {name} = ");
    output.lines().find_map(|line| {
        let value = line.trim().strip_prefix(&marker)?.strip_suffix(';')?.trim();
        parse_java_string_constant(value)
    })
}

fn parse_java_string_constant(value: &str) -> Option<String> {
    let body = value.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let escaped = chars.next()?;
        match escaped {
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            other => out.push(other),
        }
    }
    Some(out)
}

fn metadata_unescape(value: &str) -> String {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

fn parse_javap_record_fields(
    output: &str,
    ctx: &JavaTypeContext<'_>,
    default_fields: &HashSet<String>,
    default_values: &HashMap<String, crate::ast::Expr>,
    span: crate::source::Span,
) -> Vec<JavaExternalField> {
    output
        .lines()
        .filter_map(|line| {
            parse_javap_record_field_line(line, ctx, default_fields, default_values, span)
        })
        .collect()
}

fn parse_javap_record_field_line(
    line: &str,
    ctx: &JavaTypeContext<'_>,
    default_fields: &HashSet<String>,
    default_values: &HashMap<String, crate::ast::Expr>,
    span: crate::source::Span,
) -> Option<JavaExternalField> {
    let line = line.trim().strip_suffix(';')?.trim();
    let rest = line.strip_prefix("private final ")?;
    if rest.contains('(') {
        return None;
    }
    let (raw_ty, raw_name) = split_java_return_and_name(rest)?;
    let name = java_method_name_to_lume(raw_name);
    let ty = java_type_to_lume_type_ref(raw_ty, ctx);
    let initializer = default_values.get(&name).cloned().or_else(|| {
        default_fields
            .contains(&name)
            .then(|| java_library_default_initializer_marker(ty.as_ref(), &HashSet::new(), span))
    });
    Some(JavaExternalField {
        name,
        ty,
        initializer,
    })
}

fn parse_javap_bound_qualified_names(header: &str, kind: crate::ast::TypeKind) -> Vec<String> {
    let header = header.trim().strip_suffix('{').unwrap_or(header).trim();
    let bounds = match kind {
        crate::ast::TypeKind::Class => header
            .split_once(" implements ")
            .map(|(_, rest)| rest)
            .unwrap_or_default(),
        crate::ast::TypeKind::Interface => header
            .split_once(" extends ")
            .map(|(_, rest)| rest)
            .unwrap_or_default(),
        crate::ast::TypeKind::Annotation => "",
        _ => "",
    };

    split_java_signature_list(bounds)
        .into_iter()
        .filter_map(|bound| {
            let (base, _) = split_java_generic_type(bound);
            base.contains('.').then(|| base.to_string())
        })
        .collect()
}

fn parse_javap_bounds(
    header: &str,
    kind: crate::ast::TypeKind,
    ctx: &JavaTypeContext<'_>,
) -> Vec<TypeRef> {
    let header = header.trim().strip_suffix('{').unwrap_or(header).trim();
    let bounds = match kind {
        crate::ast::TypeKind::Class => header
            .split_once(" implements ")
            .map(|(_, rest)| rest)
            .unwrap_or_default(),
        crate::ast::TypeKind::Interface => header
            .split_once(" extends ")
            .map(|(_, rest)| rest)
            .unwrap_or_default(),
        crate::ast::TypeKind::Annotation => "",
        _ => "",
    };
    split_java_signature_list(bounds)
        .into_iter()
        .filter_map(|bound| java_type_to_lume_type_ref(bound, ctx))
        .filter(|bound| {
            !matches!(bound, TypeRef::Named { name, args, .. } if is_lume_builtin_java_bound(name, args))
        })
        .collect()
}

fn is_lume_builtin_java_bound(name: &str, args: &[TypeRef]) -> bool {
    args.is_empty()
        && matches!(
            name,
            "Any" | "Bool" | "Int" | "Float" | "Char" | "Str" | "Unit" | "LumeTyped"
        )
        || matches!(name, "Vector" | "LinkedList" | "Set" | "Map" | "Option")
}

fn parse_javap_callable_line(
    line: &str,
    qualified_name: &str,
    mut ctx: JavaTypeContext<'_>,
    lume_generated: bool,
) -> Option<ParsedJavaCallable> {
    let line = line.trim().strip_suffix(';')?.trim();
    let line = line.strip_prefix("public ")?;
    let open = line.find('(')?;
    let close = line.rfind(')')?;
    if close < open {
        return None;
    }

    let mut before = strip_java_modifiers(line[..open].trim());
    let (method_type_params, rest) = strip_leading_java_generic_decl(before);
    before = strip_java_modifiers(rest);
    ctx.type_params.extend(method_type_params.iter().cloned());

    let raw_param_types = split_java_signature_list(&line[open + 1..close]);
    let mut params = parse_javap_params(&raw_param_types, &ctx);
    let reified_type_params = strip_lume_reified_evidence_params(
        &mut params,
        &raw_param_types,
        &method_type_params,
        lume_generated,
    );
    if java_constructor_name_matches(before, qualified_name) {
        return Some(ParsedJavaCallable::Constructor(JavaExternalCallable {
            name: "new".to_string(),
            type_params: method_type_params,
            reified_type_params,
            params,
            return_type: None,
        }));
    }

    let (return_ty, name) = split_java_return_and_name(before)?;
    let return_type = java_type_to_lume_type_ref(return_ty, &ctx).or_else(|| {
        (return_ty == "void").then(|| TypeRef::Named {
            name: "Unit".to_string(),
            args: Vec::new(),
            span: ctx.span,
        })
    });
    Some(ParsedJavaCallable::Method(JavaExternalCallable {
        name: java_method_name_to_lume(name),
        type_params: method_type_params,
        reified_type_params,
        params,
        return_type,
    }))
}

fn javap_lume_generated(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.trim() == "public static final lume.core.LumeType TYPE;")
}

fn strip_lume_reified_evidence_params(
    params: &mut Vec<JavaExternalParam>,
    raw_param_types: &[&str],
    type_params: &[String],
    lume_generated: bool,
) -> Vec<String> {
    if !lume_generated || type_params.is_empty() || raw_param_types.is_empty() {
        return Vec::new();
    }

    let evidence_count = raw_param_types
        .iter()
        .rev()
        .take_while(|param| java_type_erases_to_lume_type(param))
        .count();
    if evidence_count == 0 || evidence_count > type_params.len() || evidence_count > params.len() {
        return Vec::new();
    }

    params.truncate(params.len() - evidence_count);
    type_params[type_params.len() - evidence_count..].to_vec()
}

fn java_type_erases_to_lume_type(raw: &str) -> bool {
    let (base, _) = split_java_generic_type(raw);
    matches!(base.trim(), "lume.core.LumeType" | "LumeType")
}

fn java_method_name_to_lume(name: &str) -> String {
    match name {
        "toString" => "toStr".to_string(),
        _ => name
            .strip_suffix('_')
            .filter(|base| is_java_reserved(base))
            .unwrap_or(name)
            .to_string(),
    }
}

fn is_java_reserved(name: &str) -> bool {
    matches!(
        name,
        "abstract"
            | "assert"
            | "boolean"
            | "break"
            | "byte"
            | "case"
            | "catch"
            | "char"
            | "class"
            | "const"
            | "continue"
            | "default"
            | "do"
            | "double"
            | "else"
            | "enum"
            | "extends"
            | "final"
            | "finally"
            | "float"
            | "for"
            | "goto"
            | "if"
            | "implements"
            | "import"
            | "instanceof"
            | "int"
            | "interface"
            | "long"
            | "native"
            | "new"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "short"
            | "static"
            | "strictfp"
            | "super"
            | "switch"
            | "synchronized"
            | "this"
            | "throw"
            | "throws"
            | "transient"
            | "try"
            | "void"
            | "volatile"
            | "while"
    )
}

fn parse_javap_params(params: &[&str], ctx: &JavaTypeContext<'_>) -> Vec<JavaExternalParam> {
    if params.is_empty() {
        return Vec::new();
    }
    params
        .iter()
        .enumerate()
        .map(|(index, raw)| {
            let raw = raw.trim();
            let variadic = raw.ends_with("...");
            let raw_ty = raw.strip_suffix("...").map(str::trim).unwrap_or(raw);
            let ty = java_type_to_lume_type_ref(raw_ty, ctx).map(|ty| {
                if variadic {
                    TypeRef::Named {
                        name: "Vector".to_string(),
                        args: vec![ty],
                        span: ctx.span,
                    }
                } else {
                    ty
                }
            });
            JavaExternalParam {
                name: format!("arg{index}"),
                ty,
                variadic,
                coercion: java_primitive_coercion(raw_ty),
            }
        })
        .collect()
}

fn java_primitive_coercion(raw_ty: &str) -> Option<JavaPrimitiveCoercion> {
    match raw_ty {
        "byte" | "java.lang.Byte" | "Byte" => Some(JavaPrimitiveCoercion::Byte),
        "short" | "java.lang.Short" | "Short" => Some(JavaPrimitiveCoercion::Short),
        "int" | "java.lang.Integer" | "Integer" => Some(JavaPrimitiveCoercion::Int),
        "float" | "java.lang.Float" | "Float" => Some(JavaPrimitiveCoercion::Float),
        _ => None,
    }
}

fn strip_java_modifiers(mut value: &str) -> &str {
    loop {
        let trimmed = value.trim_start();
        let Some((head, rest)) = split_first_word(trimmed) else {
            return trimmed;
        };
        if matches!(
            head,
            "abstract"
                | "default"
                | "final"
                | "native"
                | "static"
                | "strictfp"
                | "synchronized"
                | "transient"
        ) {
            value = rest;
        } else {
            return trimmed;
        }
    }
}

fn split_first_word(value: &str) -> Option<(&str, &str)> {
    let value = value.trim_start();
    if value.is_empty() {
        return None;
    }
    let end = value
        .char_indices()
        .find_map(|(index, ch)| ch.is_whitespace().then_some(index))
        .unwrap_or(value.len());
    Some((&value[..end], value[end..].trim_start()))
}

fn strip_leading_java_generic_decl(value: &str) -> (Vec<String>, &str) {
    let value = value.trim_start();
    if !value.starts_with('<') {
        return (Vec::new(), value);
    }
    let Some(end) = find_matching_angle(value, 0) else {
        return (Vec::new(), value);
    };
    let params = split_java_signature_list(&value[1..end])
        .into_iter()
        .filter_map(|param| {
            param
                .trim()
                .split_whitespace()
                .next()
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        })
        .collect();
    (params, value[end + 1..].trim_start())
}

fn java_constructor_name_matches(value: &str, qualified_name: &str) -> bool {
    let simple_name = qualified_name.rsplit('.').next().unwrap_or(qualified_name);
    let erased = erase_java_generic_suffix(value.trim());
    erased == qualified_name || erased == simple_name
}

fn split_java_return_and_name(value: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut split = None;
    for (index, ch) in value.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ch if ch.is_whitespace() && depth == 0 => split = Some(index),
            _ => {}
        }
    }
    let split = split?;
    let return_ty = value[..split].trim();
    let name = value[split..].trim();
    (!return_ty.is_empty() && !name.is_empty()).then_some((return_ty, name))
}

fn java_type_to_lume_type_ref(src: &str, ctx: &JavaTypeContext<'_>) -> Option<TypeRef> {
    let mut src = src.trim();
    while let Some(rest) = src.strip_prefix("final ") {
        src = rest.trim_start();
    }
    if let Some(rest) = src.strip_prefix("? extends ") {
        return java_type_to_lume_type_ref(rest, ctx);
    }
    if let Some(rest) = src.strip_prefix("? super ") {
        return java_type_to_lume_type_ref(rest, ctx);
    }
    if src == "?" {
        return Some(any_type_ref(ctx));
    }

    let mut array_depth = 0usize;
    while let Some(rest) = src.strip_suffix("[]") {
        array_depth += 1;
        src = rest.trim_end();
    }

    let mut ty = java_non_array_type_to_lume_type_ref(src, ctx)?;
    for _ in 0..array_depth {
        ty = TypeRef::Named {
            name: "Array".to_string(),
            args: vec![ty],
            span: ctx.span,
        };
    }
    Some(ty)
}

fn java_non_array_type_to_lume_type_ref(src: &str, ctx: &JavaTypeContext<'_>) -> Option<TypeRef> {
    let (base, arg_sources) = split_java_generic_type(src);
    let args = arg_sources
        .into_iter()
        .map(|arg| java_type_to_lume_type_ref(arg, ctx))
        .collect::<Option<Vec<_>>>()?;
    if args.is_empty() && java_type_erases_to_lume_type(base) {
        return Some(TypeRef::Named {
            name: "Type".to_string(),
            args: vec![TypeRef::Wildcard { span: ctx.span }],
            span: ctx.span,
        });
    }

    if let Some(function) = java_function_type_to_lume_type_ref(base, &args, ctx) {
        return Some(function);
    }

    if let Some(name) = java_builtin_lume_type_name(base, args.len()) {
        return Some(TypeRef::Named {
            name: name.to_string(),
            args,
            span: ctx.span,
        });
    }

    if ctx.type_params.contains(base) && args.is_empty() {
        return Some(TypeRef::Named {
            name: base.to_string(),
            args: Vec::new(),
            span: ctx.span,
        });
    }

    if let Some(local_name) = java_local_type_name(base, ctx) {
        return Some(TypeRef::Named {
            name: local_name,
            args,
            span: ctx.span,
        });
    }

    Some(any_type_ref(ctx))
}

fn java_function_type_to_lume_type_ref(
    base: &str,
    args: &[TypeRef],
    ctx: &JavaTypeContext<'_>,
) -> Option<TypeRef> {
    match (base, args) {
        ("java.util.function.Supplier" | "Supplier", [ret]) => Some(TypeRef::Function {
            params: Vec::new(),
            ret: Box::new(ret.clone()),
            span: ctx.span,
        }),
        ("java.util.function.Function" | "Function", [param, ret]) => Some(TypeRef::Function {
            params: vec![param.clone()],
            ret: Box::new(ret.clone()),
            span: ctx.span,
        }),
        ("java.util.function.BiFunction" | "BiFunction", [left, right, ret]) => {
            Some(TypeRef::Function {
                params: vec![left.clone(), right.clone()],
                ret: Box::new(ret.clone()),
                span: ctx.span,
            })
        }
        _ => {
            let arity = lume_function_type_arity(base)?;
            if args.len() != arity + 1 {
                return None;
            }
            Some(TypeRef::Function {
                params: args[..arity].to_vec(),
                ret: Box::new(args[arity].clone()),
                span: ctx.span,
            })
        }
    }
}

fn lume_function_type_arity(base: &str) -> Option<usize> {
    let short = base.strip_prefix("lume.core.").unwrap_or(base);
    let suffix = short.strip_prefix("Function")?;
    let arity = suffix.parse::<usize>().ok()?;
    (3..=12).contains(&arity).then_some(arity)
}

fn java_builtin_lume_type_name(base: &str, arg_count: usize) -> Option<&'static str> {
    match base {
        "void" => Some("Unit"),
        "lume.core.LumeUnit" | "LumeUnit" if arg_count == 0 => Some("Unit"),
        "java.lang.Object" | "Object" if arg_count == 0 => Some("Any"),
        "boolean" | "java.lang.Boolean" | "Boolean" => Some("Bool"),
        "byte" | "short" | "int" | "java.lang.Byte" | "java.lang.Short" | "java.lang.Integer"
        | "Byte" | "Short" | "Integer" | "long" | "java.lang.Long" | "Long" => Some("Int"),
        "float" | "java.lang.Float" | "Float" | "double" | "java.lang.Double" | "Double" => {
            Some("Float")
        }
        "lume.core.LumeDecimal" | "LumeDecimal" if arg_count == 0 => Some("Decimal"),
        "lume.core.Rounding" | "Rounding" if arg_count == 0 => Some("Rounding"),
        "char" | "java.lang.Character" | "Character" => Some("Char"),
        "java.lang.String" | "String" => Some("Str"),
        "java.util.List"
        | "java.util.Collection"
        | "java.lang.Iterable"
        | "lume.core.LumeVector"
        | "Vector"
        | "Collection"
        | "Iterable"
            if arg_count == 1 =>
        {
            Some("Vector")
        }
        "lume.core.LumeLinkedList" | "LinkedList" if arg_count == 1 => Some("LinkedList"),
        "lume.core.LumeIterator" | "Iterator" if arg_count == 1 => Some("Iterator"),
        "java.util.Set" | "lume.core.LumeSet" | "Set" if arg_count == 1 => Some("Set"),
        "java.util.Map" | "lume.core.LumeMap" | "Map" if arg_count == 2 => Some("Map"),
        "java.util.Optional" | "lume.core.Option" | "Option" if arg_count == 1 => Some("Option"),
        "lume.core.Result" | "Result" if arg_count == 2 => Some("Result"),
        "lume.core.Pair" | "Pair" if arg_count == 2 => Some("Pair"),
        "lume.core.Entry" | "Entry" if arg_count == 2 => Some("Entry"),
        "lume.core.Zipped" | "Zipped" if arg_count == 2 => Some("Zipped"),
        "lume.core.Indexed" | "Indexed" if arg_count == 1 => Some("Indexed"),
        "lume.core.Either" | "Either" if arg_count == 2 => Some("Either"),
        "lume.core.LumeArray" | "Array" if arg_count == 1 => Some("Array"),
        _ => None,
    }
}

fn any_type_ref(ctx: &JavaTypeContext<'_>) -> TypeRef {
    TypeRef::Named {
        name: "Any".to_string(),
        args: Vec::new(),
        span: ctx.span,
    }
}

fn java_local_type_name(base: &str, ctx: &JavaTypeContext<'_>) -> Option<String> {
    if base.contains('.') {
        let package = java_package_name(base);
        if ctx.allow_cross_package_refs || package == ctx.current_package {
            return ctx.local_type_names.get(base).cloned().or_else(|| {
                ctx.allow_cross_package_refs
                    .then(|| java_simple_name(base).to_string())
            });
        }
        return None;
    }
    let qualified = if ctx.current_package.is_empty() {
        base.to_string()
    } else {
        format!("{}.{}", ctx.current_package, base)
    };
    ctx.local_type_names.get(&qualified).cloned()
}

fn java_simple_name(qualified_name: &str) -> &str {
    qualified_name.rsplit('.').next().unwrap_or(qualified_name)
}

fn synthetic_java_span() -> crate::source::Span {
    crate::source::Span::new(
        0,
        0,
        crate::source::LineColumn::new(1, 1),
        crate::source::LineColumn::new(1, 1),
    )
}

fn split_java_generic_type(src: &str) -> (&str, Vec<&str>) {
    let src = src.trim();
    let Some(start) = src.find('<') else {
        return (src, Vec::new());
    };
    let Some(end) = find_matching_angle(src, start) else {
        return (src, Vec::new());
    };
    let base = src[..start].trim();
    let args = split_java_signature_list(&src[start + 1..end]);
    (base, args)
}

fn split_java_signature_list(src: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (index, ch) in src.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(src[start..index].trim());
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    let tail = src[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn find_matching_angle(src: &str, open_index: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (index, ch) in src
        .char_indices()
        .skip_while(|(index, _)| *index < open_index)
    {
        match ch {
            '<' => depth += 1,
            '>' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

fn erase_java_generic_suffix(value: &str) -> &str {
    let Some(start) = value.find('<') else {
        return value;
    };
    value[..start].trim_end()
}

fn java_package_name(qualified_name: &str) -> &str {
    qualified_name
        .rsplit_once('.')
        .map(|(package, _)| package)
        .unwrap_or("")
}

fn index_jar(path: &Path, classes: &mut HashSet<String>) -> Result<(), String> {
    let output = Command::new("jar")
        .arg("tf")
        .arg(path)
        .output()
        .map_err(|err| format!("run jar to inspect {}: {err}", path.display()))?;
    if !output.status.success() {
        return Err(format!(
            "inspect jar {}\n{}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(class_name) = class_name_from_relative_path(line) {
            classes.insert(class_name);
        }
    }
    Ok(())
}

fn index_class_dir(root: &Path, dir: &Path, classes: &mut HashSet<String>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|err| format!("read {}: {err}", dir.display()))? {
        let entry = entry.map_err(|err| format!("read {} entry: {err}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            index_class_dir(root, &path, classes)?;
        } else if path.extension().is_some_and(|ext| ext == "class") {
            let relative = path
                .strip_prefix(root)
                .map_err(|err| format!("index class {}: {err}", path.display()))?;
            let relative = relative.to_string_lossy().replace('\\', "/");
            if let Some(class_name) = class_name_from_relative_path(&relative) {
                classes.insert(class_name);
            }
        }
    }
    Ok(())
}

fn class_name_from_relative_path(path: &str) -> Option<String> {
    let path = path.strip_suffix(".class")?;
    if path == "module-info" || path.ends_with("/module-info") {
        return None;
    }
    Some(path.replace('/', "."))
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        path::{Path, PathBuf},
        process::Command,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;
    use crate::{
        run_path, run_path_with_args,
        source::{LineColumn, Span},
    };

    #[test]
    fn runs_mixins_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .canonicalize()
            .unwrap();
        for (path, entrypoint, expected) in [
            (
                "examples/features/short_bodies.lum",
                "examples.short_bodies.Short_bodiesMain",
                "short bodies ok\n",
            ),
            (
                "examples/features/declaration_construction.lum",
                "examples.declaration_construction.Declaration_constructionMain",
                "declaration construction ok\n",
            ),
            (
                "examples/features/mixin_aliases.lum",
                "examples.mixin_aliases.Mixin_aliasesMain",
                "mixin aliases ok\n",
            ),
            (
                "examples/issues/mixin_alias_anonymous_object_members.lum",
                "examples.issues.mixin_alias_anonymous_object_members.Mixin_alias_anonymous_object_membersMain",
                "mixin alias anonymous object scope ok\n",
            ),
            (
                "examples/issues/mixin_alias_type_arguments.lum",
                "examples.issues.mixin_alias_type_arguments.Mixin_alias_type_argumentsMain",
                "mixin alias type arguments ok\n",
            ),
            (
                "examples/features/mixin_constructors.lum",
                "examples.mixin_constructors.Mixin_constructorsMain",
                "mixin constructors ok\n",
            ),
            (
                "examples/features/mixins.lum",
                "examples.mixins.MixinsMain",
                "mixins ok\n",
            ),
            (
                "examples/features/mixin_collections.lum",
                "examples.mixin_collections.Mixin_collectionsMain",
                "collection mixins ok\n",
            ),
            (
                "examples/features/collection_shapes.lum",
                "examples.collection_shapes.Collection_shapesMain",
                "a 1\nb 2\n0 x\n1 y\nk1 10\nk2 20\n3 three\nz 9\np 5\n2 three\n",
            ),
            (
                "examples/features/unpack.lum",
                "examples.unpack.UnpackMain",
                "7 Ada Lovelace\n30\nat 10 20\n1 one\n2 two\n12\nmatched getter\n3 10 7\n[3,7]\n",
            ),
            (
                "examples/features/unified_loops.lum",
                "examples.unified_loops.Unified_loopsMain",
                "count 1\ncount 2\ncount 3\nitem 10\nitem 20\npair 1 one\npair 2 two\nuser Ada 36\nuser Bob 42\nname Ada\nname Bob\nalias Ada Ada\ntick\ntick\noption 7\noption 7\noption read 1\nloop read 1\nloop read 2\nloop read 3\nloop reads 4\nqueue 1\nqueue 2\nqueue 3\ndoubled [2,4,6]\nevens [2,4]\ncountdown [3,2,1]\nfirst five [1,2,3,4,5]\nshort 3\n",
            ),
        ] {
            let source = root.join(path);
            let interpreted = run_path(&source, None).expect("run mixins");
            assert!(
                interpreted.diagnostics.is_empty(),
                "{:?}",
                interpreted.diagnostics
            );
            assert_eq!(interpreted.output, expected);
            let temp = temp_path("lume-java-mixins");
            let out = temp.join("out");
            let classes = temp.join("classes");
            let result = generate_java_path(&source, JavaBackendOptions::new(&out))
                .expect("generate mixins");
            assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
            assert!(!out.join("examples/mixins/CollectionParts.java").exists());
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).unwrap();
            fs::create_dir_all(&classes).unwrap();
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac mixins",
            );
            let result = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg(entrypoint),
                "java mixins",
            );
            assert_eq!(String::from_utf8(result.stdout).unwrap(), expected);
            let _ = fs::remove_dir_all(temp);
        }
    }

    #[test]
    fn runs_short_if_expression_block_bodies_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .canonicalize()
            .unwrap();
        let source = root.join("examples/issues/short_if_expression_block_body.lum");
        let interpreted = run_path(&source, None).expect("run short if block bodies");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreted.output, "short if block bodies ok\n");

        let temp = temp_path("lume-java-short-if-block-bodies");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate short if block bodies");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac short if block bodies",
        );
        let result = run_checked(
            Command::new("java").arg("-cp").arg(&classes).arg(
                "examples.issues.short_if_expression_block_body.Short_if_expression_block_bodyMain",
            ),
            "java short if block bodies",
        );
        assert_eq!(
            String::from_utf8(result.stdout).unwrap(),
            interpreted.output
        );
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn runs_match_value_bindings_with_exiting_arms_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .canonicalize()
            .unwrap();
        let source = root.join("examples/features/match_value_exits.lum");
        let interpreted = run_path(&source, None).expect("run match value exits");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:?}",
            interpreted.diagnostics
        );
        let expected = interpreted.output;
        let temp = temp_path("lume-java-match-value-exits");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate match value exits");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac match value exits",
        );
        let result = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("examples.match_value_exits.Match_value_exitsMain"),
            "java match value exits",
        );
        assert_eq!(String::from_utf8(result.stdout).unwrap(), expected);
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn maps_lume_core_java_boundary_types_back_to_lume_types() {
        let span = Span::new(0, 0, LineColumn::new(1, 1), LineColumn::new(1, 1));
        let local_type_names = HashMap::from([
            ("lume.db.DbError".to_string(), "DbError".to_string()),
            ("lume.db.Row".to_string(), "Row".to_string()),
        ]);
        let ctx = JavaTypeContext {
            type_params: HashSet::from(["T".to_string()]),
            local_type_names: &local_type_names,
            current_package: "lume.db",
            allow_cross_package_refs: false,
            span,
        };

        let rows = java_type_to_lume_type_ref(
            "lume.core.Result<lume.core.LumeVector<lume.db.Row>, lume.db.DbError>",
            &ctx,
        )
        .expect("rows result type");
        assert_eq!(
            rows,
            TypeRef::Named {
                name: "Result".to_string(),
                args: vec![
                    TypeRef::Named {
                        name: "Vector".to_string(),
                        args: vec![TypeRef::Named {
                            name: "Row".to_string(),
                            args: Vec::new(),
                            span,
                        }],
                        span,
                    },
                    TypeRef::Named {
                        name: "DbError".to_string(),
                        args: Vec::new(),
                        span,
                    },
                ],
                span,
            }
        );

        let mapper = java_type_to_lume_type_ref(
            "java.util.function.Function<lume.db.Row, lume.core.Result<T, lume.db.DbError>>",
            &ctx,
        )
        .expect("mapper type");
        assert!(matches!(
            mapper,
            TypeRef::Function {
                params,
                ret,
                ..
            } if params.len() == 1 && matches!(ret.as_ref(), TypeRef::Named { name, .. } if name == "Result")
        ));

        let pair =
            java_type_to_lume_type_ref("lume.core.Pair<java.lang.Long, java.lang.String>", &ctx)
                .expect("pair type");
        assert!(matches!(
            pair,
            TypeRef::Named { name, args, .. }
                if name == "Pair"
                    && args.len() == 2
                    && matches!(args[0], TypeRef::Named { ref name, .. } if name == "Int")
                    && matches!(args[1], TypeRef::Named { ref name, .. } if name == "Str")
        ));
    }

    #[test]
    fn imports_generated_lume_reified_methods_without_visible_evidence_params() {
        let span = Span::new(0, 0, LineColumn::new(1, 1), LineColumn::new(1, 1));
        let local_type_names = HashMap::from([
            ("lume.db.DbError".to_string(), "DbError".to_string()),
            ("lume.db.Row".to_string(), "Row".to_string()),
        ]);
        let ctx = JavaTypeContext {
            type_params: HashSet::new(),
            local_type_names: &local_type_names,
            current_package: "lume.db",
            allow_cross_package_refs: false,
            span,
        };

        let parsed = parse_javap_callable_line(
            "public abstract <T extends java.lang.Object> lume.core.Result<lume.core.LumeVector<T>, lume.db.DbError> decodeAll(lume.core.LumeType);",
            "lume.db.Query",
            ctx,
            true,
        );
        let Some(ParsedJavaCallable::Method(method)) = parsed else {
            panic!("expected generated Lume method");
        };

        assert_eq!(method.name, "decodeAll");
        assert_eq!(method.type_params, vec!["T"]);
        assert_eq!(method.reified_type_params, vec!["T"]);
        assert!(method.params.is_empty());
        assert!(matches!(
            method.return_type,
            Some(TypeRef::Named { ref name, .. }) if name == "Result"
        ));
        let TypeMember::Method(declaration) =
            java_library_method(&method.name, &method, method.return_type.clone(), span)
        else {
            panic!("expected normalized Java stub method");
        };
        assert_eq!(declaration.type_params[0].name, "T");
        assert!(declaration.type_params[0].reified);
        assert!(declaration.params.is_empty());
    }

    #[test]
    fn hides_java_runtime_marker_from_imported_lume_interfaces() {
        let span = Span::new(0, 0, LineColumn::new(1, 1), LineColumn::new(1, 1));
        let local_type_names = HashMap::new();
        let ctx = JavaTypeContext {
            type_params: HashSet::new(),
            local_type_names: &local_type_names,
            current_package: "lume.http",
            allow_cross_package_refs: true,
            span,
        };

        let bounds = parse_javap_bounds(
            "public interface lume.http.Context extends lume.core.LumeTyped {",
            TypeKind::Interface,
            &ctx,
        );

        assert!(bounds.is_empty());
    }

    #[test]
    fn keeps_lume_type_params_visible_for_plain_java_methods() {
        let span = Span::new(0, 0, LineColumn::new(1, 1), LineColumn::new(1, 1));
        let local_type_names = HashMap::new();
        let ctx = JavaTypeContext {
            type_params: HashSet::new(),
            local_type_names: &local_type_names,
            current_package: "third.party",
            allow_cross_package_refs: false,
            span,
        };

        let parsed = parse_javap_callable_line(
            "public abstract <T extends java.lang.Object> T inspect(lume.core.LumeType);",
            "third.party.Inspector",
            ctx,
            false,
        );
        let Some(ParsedJavaCallable::Method(method)) = parsed else {
            panic!("expected plain Java method");
        };

        assert_eq!(method.name, "inspect");
        assert!(method.reified_type_params.is_empty());
        assert_eq!(method.params.len(), 1);
    }

    #[test]
    fn generates_declaration_skeletons_for_checked_program() {
        let temp = temp_path("lume-java-generate");
        let source = temp.join("main.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/app

shape Point {
    x Int
    y Int
}

class User {
    name Str
    age Int
}

class RuntimeBox {
    items [Int]
    names Set[Str]
    index Map[Str, [Int]]
    maybe Option[Str]
    result Result[Int, Str]
    either Either[Str, Int]
    pair Pair[Int, Str]
}

object Routes {
    health Str = "/health"

    fn healthPath() -> Str = this.health
}

interface Named {
    fn name() -> Str
}

type Maybe[T] =
    object None {}
    | class Some { value T }

annotation Route {
    path Str
}

fn main() -> Unit {
    println("hello")
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(
            result
                .written_files
                .iter()
                .any(|path| path.ends_with("demo/app/AppModule.java"))
        );
        assert!(
            result
                .written_files
                .iter()
                .any(|path| path.ends_with("demo/app/AppMain.java"))
        );
        assert!(
            result
                .written_files
                .iter()
                .any(|path| path.ends_with("demo/app/Point.java"))
        );
        assert!(
            result
                .written_files
                .iter()
                .any(|path| path.ends_with("demo/app/User.java"))
        );
        assert!(
            result
                .written_files
                .iter()
                .any(|path| path.ends_with("demo/app/RuntimeBox.java"))
        );
        assert!(
            result
                .written_files
                .iter()
                .any(|path| path.ends_with("demo/app/Routes.java"))
        );
        assert!(
            result
                .written_files
                .iter()
                .any(|path| path.ends_with("demo/app/Named.java"))
        );
        assert!(
            result
                .written_files
                .iter()
                .any(|path| path.ends_with("demo/app/Maybe.java"))
        );
        assert!(
            result
                .written_files
                .iter()
                .any(|path| path.ends_with("demo/app/Route.java"))
        );

        let module = fs::read_to_string(out.join("demo/app/AppModule.java")).expect("read module");
        assert!(module.contains("package demo.app;"));
        assert!(module.contains("final class AppModule"));
        assert!(module.contains("static void main()"));

        let runner = fs::read_to_string(out.join("demo/app/AppMain.java")).expect("read runner");
        assert!(runner.contains("public static void main(String[] args)"));
        assert!(runner.contains("LumeRuntime.setArgs(args);"));
        assert!(runner.contains("AppModule.main();"));

        let shape = fs::read_to_string(out.join("demo/app/Point.java")).expect("read shape");
        assert!(shape.contains("record Point(Long x, Long y)"));
        assert!(shape.contains("import lume.core.LumeType;"));
        assert!(shape.contains("public LumeType runtimeType()"));
        assert!(!shape.contains("default LumeType runtimeType()"));

        let class = fs::read_to_string(out.join("demo/app/User.java")).expect("read class");
        assert!(class.contains("class User"));
        assert!(class.contains("String name;"));
        assert!(class.contains("Long age;"));

        let runtime_box =
            fs::read_to_string(out.join("demo/app/RuntimeBox.java")).expect("read runtime box");
        assert!(runtime_box.contains("import lume.core.LumeVector;"));
        assert!(runtime_box.contains("LumeVector<Long> items;"));
        assert!(runtime_box.contains("LumeSet<String> names;"));
        assert!(runtime_box.contains("LumeMap<String, LumeVector<Long>> index;"));
        assert!(runtime_box.contains("Option<String> maybe;"));
        assert!(runtime_box.contains("Result<Long, String> result;"));
        assert!(runtime_box.contains("Either<String, Long> either;"));
        assert!(runtime_box.contains("Pair<Long, String> pair;"));

        let object = fs::read_to_string(out.join("demo/app/Routes.java")).expect("read object");
        assert!(object.contains("final class Routes"));
        assert!(object.contains("static final Routes INSTANCE"));
        assert!(object.contains("String healthPath()"));

        let interface =
            fs::read_to_string(out.join("demo/app/Named.java")).expect("read interface");
        assert!(interface.contains("interface Named"));
        assert!(interface.contains("String name();"));

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_forwards_program_arguments_to_os_args() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping program-argument Java test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-program-args");
        let source = temp.join("program_args.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/args

fn main() -> Unit {
    received = OS.args
    received.add("local-only")
    fresh = OS.args
    println(fresh.size, fresh[0], fresh[1])
}
"#,
        )
        .expect("write source");

        let arguments = vec!["alpha".to_string(), "two words".to_string()];
        let interpreted =
            run_path_with_args(&source, None, &arguments).expect("run interpreter with arguments");
        assert!(interpreted.diagnostics.is_empty());
        let expected = interpreter_stdout(interpreted);
        assert_eq!(expected, "2 alpha two words\n");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let module = fs::read_to_string(out.join("demo/args/ArgsModule.java"))
            .expect("read generated module");
        assert!(module.contains("LumeRuntime.args()"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.args.ArgsMain")
                .arg("alpha")
                .arg("two words"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            expected
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_supports_synchronous_file_io() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping file I/O Java test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-file-io");
        let source = temp.join("file_io.lum");
        let data = temp.join("input.txt");
        let invalid = temp.join("invalid.txt");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(&data, "alpha\n\nomega").expect("write input file");
        fs::write(&invalid, [0xff]).expect("write invalid input file");
        fs::write(
            &source,
            r#"
module demo/files

fn main() -> Unit {
    path = OS.args[0]
    println(File.readText(path)!.size)

    stream = File.open(path)!
    println(stream.path == path, stream.position, stream.closed)
    println(stream.read(5)!.size, stream.position)
    println(stream.seek(-5, SeekFrom.End)!, stream.readToEnd()!.size)
    stream.close()!
    println(stream.closed)
    match stream.read(1) {
        case Ok { value: _ } => println("open")
        case Err { error: Closed { path: _ } } => println("closed")
        case Err { error: _ } => println("error")
    }

    reader = File.openText(path)!
    first = reader.readLine()!!
    blank = reader.readLine()!!
    last = reader.readLine()!!
    end = reader.readLine()!
    println(first, blank.size, last, end.isEmpty)
    reader.close()!

    match File.readText(OS.args[1]) {
        case Err { error: InvalidEncoding { offset } } => println("invalid", offset)
        case _ => println("unexpected")
    }

    invalidReader = File.openText(OS.args[1])!
    match invalidReader.readLine() {
        case Err { error: InvalidEncoding { offset } } => println("stream invalid", offset)
        case _ => println("unexpected stream")
    }
}
"#,
        )
        .expect("write source");

        let arguments = vec![
            data.to_string_lossy().into_owned(),
            invalid.to_string_lossy().into_owned(),
        ];
        let interpreted =
            run_path_with_args(&source, None, &arguments).expect("run interpreter with file");
        assert!(interpreted.diagnostics.is_empty());
        let expected = interpreter_stdout(interpreted);
        assert_eq!(
            expected,
            "12\ntrue 0 false\n5 5\n7 5\ntrue\nclosed\nalpha 0 omega true\ninvalid 0\nstream invalid 0\n"
        );

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let module = fs::read_to_string(out.join("demo/files/FilesModule.java"))
            .expect("read generated module");
        assert!(module.contains("LumeFile.readText(path)"));
        assert!(module.contains("LumeFile.open(path)"));
        assert!(module.contains("LumeFile.openText(path)"));
        assert!(module.contains("SeekFrom.End.INSTANCE"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.files.FilesMain")
                .arg(&data)
                .arg(&invalid),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            expected
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn discovers_nested_local_imports_from_source_root() {
        let temp = temp_path("lume-java-nested-imports");
        let source = temp.join("main.lum");
        let out = temp.join("out");
        let feature_dir = temp.join("feature");
        fs::create_dir_all(&feature_dir).expect("create feature dir");
        fs::write(
            &source,
            r#"
module demo/app

use common/{Shared}
use feature/repo/{FeatureRepo}

fn main() -> Unit {
    repo FeatureRepo = FeatureRepo(Shared("ok"))
    println(repo.shared.name)
}
"#,
        )
        .expect("write main source");
        fs::write(
            temp.join("common.lum"),
            r#"
module common

public class Shared {
    name Str
}
"#,
        )
        .expect("write common source");
        fs::write(
            feature_dir.join("repo.lum"),
            r#"
module feature/repo

use common/{Shared}

public class FeatureRepo {
    shared Shared
}
"#,
        )
        .expect("write repo source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty());
        assert!(
            result
                .written_files
                .iter()
                .any(|path| path.ends_with("FeatureRepo.java"))
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn preserves_conditional_option_to_result_callback_in_generated_java() {
        if !command_available("javac") || !command_available("java") {
            eprintln!(
                "skipping lazy Option.toResult Java test because a JDK tool is not available"
            );
            return;
        }

        let temp = temp_path("lume-java-lazy-option-to-result");
        let source = temp.join("lazy_option_to_result.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/lazyoption

fn fail() -> Str {
    println("eager")
    "bad"
}

fn main() -> Unit {
    maybe Option[Int] = Some(5)
    result Result[Int, Str] = maybe.toResult { => fail() }
    parsed Result[Int, Str] = Int.parse("7").toResult { => fail() }

    match result {
        case Ok { value } => println("ok")
        case Err { error } => println(error)
    }

    match parsed {
        case Ok { value } => println("parsed")
        case Err { error } => println(error)
    }
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty());

        let module = fs::read_to_string(out.join("demo/lazyoption/LazyoptionModule.java"))
            .expect("read module");
        assert!(module.contains(".toResult("));
        assert!(
            module.contains("() ->") && module.contains(".fail();"),
            "{module}"
        );

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.lazyoption.LazyoptionMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "ok\nparsed\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_predef_parse_calls_for_java_backend() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping predef parse Java test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-predef-parse");
        let source = temp.join("predef_parse.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/predefparse

fn main() -> Unit {
    parsedInt Option[Int] = Int.parse("41")
    parsedFloat Option[Float] = Float.parse("1.5")

    println((parsedInt !) + 1)
    println((parsedFloat !) + 0.5)
    println(Int.parse("oops").isEmpty)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty());

        let module = fs::read_to_string(out.join("demo/predefparse/PredefparseModule.java"))
            .expect("read module");
        assert!(module.contains("import lume.core.LumeRuntime;"));
        assert!(module.contains("LumeRuntime.parseInt("));
        assert!(module.contains("LumeRuntime.parseFloat("));
        assert!(!module.contains("__block"), "{module}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.predefparse.PredefparseMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "42\n2.0\ntrue\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_map_literal_for_java_backend() {
        let temp = temp_path("lume-java-map-literal");
        let source = temp.join("map_literal.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/mapliteral

fn main() -> Unit {
    entries [Str: Int] = ["one": 1, "two": 2]
    copy [Str: Int] = [...entries]
    merged [Str: Int] = [...copy, "three": 3]
    entryList [Entry[Str, Int]] = [...merged.entries()]
    keys [Str] = merged.keys()
    empty [Str: Int] = []
    println(entries.size, copy.size, merged.size, entryList.size, keys.size, empty.size)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/mapliteral/MapliteralModule.java"))
            .expect("read module");
        assert!(module.contains("import lume.core.LumeMap;"));
        assert!(module.contains("LumeMap.fromParts("));
        assert!(
            module.contains("LumeShape.of(\"key\", \"one\", \"value\", 1L)"),
            "{module}"
        );
        assert!(module.contains(".entries()"));
        assert!(module.contains(".keys()"));
        assert!(module.contains("LumeMap.empty()"));

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_compiles_pair_destructuring() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping pair destructuring Java test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-pair-destructuring");
        let source = temp.join("pair_destructuring.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/pairdestructuring

fn pick(flag Bool) -> Pair[Int, Int] =
    if flag {
        Pair(1, 2)
    } else {
        Pair(3, 4)
    }

fn main() -> Unit {
    let (left Int, right Int) = pick(true)
    println(left + right)

    pair Pair[Int, Str] = Pair(5, "right")
    number Int = pair.first
    text Str = pair.second
    println(number, text)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module =
            fs::read_to_string(out.join("demo/pairdestructuring/PairdestructuringModule.java"))
                .expect("read module");
        assert!(module.contains(".first()"));
        assert!(module.contains(".second()"));
        assert!(module.contains("Long number = pair.first();"));
        assert!(module.contains("String text = pair.second();"));
        assert!(!module.contains("__block"), "{module}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.pairdestructuring.PairdestructuringMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "3\n5 right\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_record_destructuring_structured() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping record destructuring Java test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-record-destructuring");
        let source = temp.join("record_destructuring.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/recorddestructuring

shape User {
    name Str
    age Int
}

fn main() -> Unit {
    user User = User { name: "Ada", age: 3 }
    let User { name as userName, age } as wholeUser = user
    var total Int = age + wholeUser.age
    for User { age as nextAge } as nextUser <- [user] {
        total += nextAge + nextUser.age
    }
    unknown Any = user
    if let User { age as ifAge } as ifUser = unknown {
        total += ifAge + ifUser.age
    }
    current User? = Some(user)
    for true {
        let Some { value as nextUser } as some = current else break
        total += nextUser.age + some.value.age
        break
    }
    println(userName, wholeUser.name, total)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module =
            fs::read_to_string(out.join("demo/recorddestructuring/RecorddestructuringModule.java"))
                .expect("read module");
        assert!(module.contains(".name()"), "{module}");
        assert!(module.contains(".age()"), "{module}");
        assert!(!module.contains("__block"), "{module}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.recorddestructuring.RecorddestructuringMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "Ada Ada 24\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_compiles_zip_with_index_loop_destructuring() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping zipWithIndex Java test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-zip-with-index");
        let source = temp.join("zip_with_index.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/zipwithindex

fn main() -> Unit {
    values [Str] = ["first", "second"]
    for (value, index) <- values.zipWithIndex() {
        println(index, value)
    }
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/zipwithindex/ZipwithindexModule.java"))
            .expect("read module");
        assert!(module.contains(".zipWithIndex()"));
        assert!(module.contains(".item()"), "{module}");
        assert!(module.contains(".index()"), "{module}");
        assert!(!module.contains("__block"), "{module}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.zipwithindex.ZipwithindexMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "0 first\n1 second\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_compares_getter_values_in_sort_callbacks() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping getter comparison Java test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-getter-sort");
        let source = temp.join("getter_sort.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/gettersort

class Candidate {
    score Float
    id Int
    label Str

    confidence -> Float = score
    priority -> Int = id
    name -> Str = label
}

fn orderedCandidates(candidates [Candidate]) -> [Candidate] {
    ordered [Candidate] = candidates.slice()
    ordered.sort((left, right) => right.confidence.compareTo(left.confidence))
    println(ordered[0].label, ordered[1].label, ordered[2].label)
    ordered.sort((left, right) => left.priority.compareTo(right.priority))
    println(ordered[0].id, ordered[1].id, ordered[2].id)
    ordered.sort((left, right) => left.name.compareTo(right.name))
    ordered
}

fn main() {
    ordered = orderedCandidates([
        Candidate(0.5, 2, "low"),
        Candidate(0.9, 1, "high"),
        Candidate(0.7, 3, "middle")
    ])
    println(ordered[0].label, ordered[1].label, ordered[2].label)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.gettersort.GettersortMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "high middle low\n1 2 3\nhigh low middle\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_compiles_negative_numeric_comparison() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping negative comparison Java test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-negative-comparison");
        let source = temp.join("negative_comparison.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/negativecomparison

fn main() -> Unit {
    value Float = -0.005
    println(value < 0.0)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.negativecomparison.NegativecomparisonMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "true\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_matches_interpreter_float_rendering() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping float rendering Java test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-float-rendering");
        let source = temp.join("float_rendering.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/floatrendering

fn main() {
    values [Float] = [
        0.0, -0.0, 1.0, -1.25,
        0.001, 0.0001, -0.0001,
        9999999.0, 1e7, 1.25e20, 1e-9,
        Float.MIN, Float.MAX,
        2.2250738585072014e-308, 5e-324, 1e-323, 771558860699787.25,
        1.0 / 0.0, -1.0 / 0.0, 0.0 / 0.0
    ]
    for value <- values {
        println(value, value.toStr(), "${value}", "" + value)
    }
}
"#,
        )
        .expect("write source");

        let expected = [
            "0.0",
            "-0.0",
            "1.0",
            "-1.25",
            "0.001",
            "1.0E-4",
            "-1.0E-4",
            "9999999.0",
            "1.0E7",
            "1.25E20",
            "1.0E-9",
            "-1.7976931348623157E308",
            "1.7976931348623157E308",
            "2.2250738585072014E-308",
            "4.9E-324",
            "9.9E-324",
            "7.715588606997872E14",
            "Infinity",
            "-Infinity",
            "NaN",
        ]
        .map(|value| format!("{value} {value} {value} {value}\n"))
        .concat();
        let interpreted = run_path(&source, None).expect("run interpreter");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:#?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreter_stdout(interpreted), expected);

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate Java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:?}",
            generated.diagnostics
        );

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated Java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.floatrendering.FloatrenderingMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("Java stdout utf8"),
            expected
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_numeric_separators_and_scientific_notation() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping numeric-literal Java test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-numeric-literals");
        let source = temp.join("numeric_literals.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/numericliterals

fn main() -> Unit {
    integer = 5_000_000_000
    fraction = 12.345_678
    tolerance = 1e-9
    scale = 2.5e6
    println(
        integer == 5000000000,
        fraction == 12.345678,
        tolerance == 0.000000001,
        scale == 2500000.0
    )
}
"#,
        )
        .expect("write source");

        let interpreted = run_path(&source, None).expect("run interpreter");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:#?}",
            interpreted.diagnostics
        );
        let expected = interpreter_stdout(interpreted);
        assert_eq!(expected, "true true true true\n");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.numericliterals.NumericliteralsMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            expected
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_option_wrap_operator() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping option wrap Java test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-option-wrap-operator");
        let source = temp.join("option_wrap.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/option_wrap

shape Point {
    x Int
    y Int
}

fn optionValue() -> Option[Int] = ^5
fn resultValue() -> Result[Str, Str] = Ok("ready")
fn eitherValue() -> Either[Str, Int] = Right(9)
fn nestedValue() -> Option[Option[Int]] = ^^11
fn pointValue() -> Point? = ^new(2, 3)
fn choose(flag Bool) -> Option[Int] = if flag { ^12 } else { ^0 }
fn consume(value Option[Int]) -> Int = value ?? 0
fn read(value Option[Int]) -> Int {
    let {
        ^item = value
    } else return 0
    item
}

fn main() -> Unit {
    inferred = ^6
    println(optionValue()!)
    println(inferred!)
    println(resultValue()!)
    println(eitherValue()!)
    println(nestedValue()!!)
    println(pointValue()!.x)
    println(choose(true)!)
    println(consume(^13))
    println(read(^14))
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/option_wrap/Option_wrapModule.java"))
            .expect("read module");
        assert!(module.contains("new Option.Some"), "{module}");
        assert!(module.contains("new Result.Ok"), "{module}");
        assert!(module.contains("new Either.Right"), "{module}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.option_wrap.Option_wrapMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "5\n6\nready\n9\n11\n2\n12\n13\n14\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn unit_calls_materialize_a_value_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let source = root.join("examples/features/unit_value.lum");
        let interpreted = run_path(&source, None).expect("run Unit example");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreted.output, "{}\n{}\ntrue\n7\n{} unit\ndone\n");
        if !command_available("javac") || !command_available("java") {
            return;
        }

        let temp = temp_path("lume-java-unit-value");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:?}",
            generated.diagnostics
        );
        let module = fs::read_to_string(out.join("Unit_valueModule.java")).unwrap();
        assert!(module.contains("static void noop()"), "{module}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac Unit example",
        );
        let java = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("Unit_valueMain"),
            "java Unit example",
        );
        assert_eq!(String::from_utf8_lossy(&java.stdout), interpreted.output);
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_defaults_unannotated_equals_block_to_unit() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping implicit Unit Java test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-implicit-unit");
        let source = temp.join("implicit_unit.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/implicitunit

fn announce() = {
    println("ok")
}

fn main() -> Unit {
    announce()
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/implicitunit/ImplicitunitModule.java"))
            .expect("read module");
        assert!(module.contains("static void announce()"), "{module}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.implicitunit.ImplicitunitMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "ok\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_structured_java_for_simple_union_match_methods() {
        let temp = temp_path("lume-java-union-match-methods");
        let source = temp.join("maybe.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/maybe

type Maybe[T] =
    object None {}
    | class Some { value T }

ext Maybe[T] {
    fn isDefined() -> Bool = match this {
        case Some { value: _ } => true
        case None => false
    }

    fn unsafeValue() -> T = match this {
        case Some { value } => value
        case None => panic("expected Maybe.Some")
    }
}

"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty());
        let maybe = fs::read_to_string(out.join("demo/maybe/Maybe.java")).expect("read maybe");
        assert!(!maybe.contains("__block"));
        assert!(!maybe.contains("while (true)"));
        assert!(!maybe.contains("variantField"));
        assert!(maybe.contains("switch (__match1)"));
        assert!(maybe.contains("case Some<?> __case"));
        assert!(maybe.contains("case None<?> __case"));
        assert!(maybe.contains("return ((T) __case"));

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generates_readable_java() {
        let temp = temp_path("lume-java-readable");
        let source = temp.join("readable.lum");
        let out = temp.join("generated");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/readable

fn add(left Int, right Int) -> Int {
    total Int = left + right
    total
}

fn twice(value Int) -> Int = add(value, value)

fn choose(flag Bool) -> Int = if flag {
    10
} else {
    20
}

fn sumEven(limit Int) -> Int {
    var total Int = 0
    var index Int = 0
    for index < limit {
        if index % 2 == 0 {
            total += index
        } else {
            total += 1
        }
        index += 1
    }
    total
}

fn incrementer() -> fn(Int) -> Int = (value Int) => value + 1

fn classify(value Int) -> Int {
    var result Int = 0
    match value {
        case 1 => { result := 10 }
        case _ => { result := 20 }
    }
    result
}

fn main() -> Int = twice(3) + choose(true) + sumEven(4) + classify(1)
"#,
        )
        .expect("write source");

        let readable = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(
            readable.diagnostics.is_empty(),
            "{:?}",
            readable.diagnostics
        );

        let relative = Path::new("demo/readable/ReadableModule.java");
        let readable_java = fs::read_to_string(out.join(relative)).expect("read readable Java");

        assert!(readable_java.contains("Long total = LumeRuntime.addInt(left, right);"));
        assert!(readable_java.contains("return total;"));
        assert!(readable_java.contains("return add(value, value);"));
        assert!(readable_java.contains("if (flag) {"));
        assert!(readable_java.contains("return 10L;"));
        assert!(readable_java.contains("return 20L;"));
        assert!(readable_java.contains("while ((index < limit)) {"));
        assert!(readable_java.contains("total = LumeRuntime.addInt(total, index);"));
        assert!(readable_java.contains("return (value) -> LumeRuntime.addInt(value, 1L);"));
        assert!(readable_java.contains("Objects.equals(__match"));
        assert!(readable_java.contains("result = 10L;"));
        assert!(!readable_java.contains("__block"));
        assert!(!readable_java.contains("while (true)"));

        if command_available("javac") {
            let classes = out.join("classes");
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).expect("collect generated Java");
            fs::create_dir_all(&classes).expect("create classes dir");
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg("demo.readable.ReadableMain"),
                "java",
            );
            assert_eq!(
                String::from_utf8(output.stdout).expect("Java stdout utf8"),
                "30\n"
            );
        }

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_emits_getter_reads_as_zero_argument_calls() {
        let temp = temp_path("lume-java-readable-getters");
        let source = temp.join("getters.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/getters

class Item {
    name Str

    label -> Str = this.name
    repeated -> Str = label + this.label
}

class Factory {
    creator -> fn(Int) -> Int = (value Int) => value + 1
}

fn read(item Item) -> Str = item.repeated

fn main() -> Unit {
    println(read(Item("Ada")))
    println(Factory().creator(5))
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let item = fs::read_to_string(out.join("demo/getters/Item.java")).expect("read Item");
        let module =
            fs::read_to_string(out.join("demo/getters/GettersModule.java")).expect("read module");
        assert!(item.contains("return (this.label() + this.label());"));
        assert!(module.contains("return item.repeated();"));

        if command_available("javac") && command_available("java") {
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).expect("collect generated Java");
            fs::create_dir_all(&classes).expect("create classes dir");
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg("demo.getters.GettersMain"),
                "java",
            );
            assert_eq!(
                String::from_utf8(output.stdout).expect("Java stdout utf8"),
                "AdaAda\n6\n"
            );
        }

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_bridges_public_fields_to_interface_getters() {
        let temp = temp_path("lume-java-interface-field-getters");
        let source = temp.join("field_getters.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/fieldgetters

interface Identified[T] {
    id -> T
}

interface Labeled {
    label -> Str
}

class User with Identified[Int] {
    id Int
    name Str
}

shape Snapshot with Identified[Int] {
    id Int
}

class LabeledUser with Labeled {
    label Str
}

fn readId(value Identified[Int]) -> Int = value.id
fn readLabel(value Labeled) -> Str = value.label

fn main() -> Unit {
    println(readId(User(7, "Ada")))
    println(readId(Snapshot(8)))
    println(readLabel(LabeledUser("stored")))
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let user = fs::read_to_string(out.join("demo/fieldgetters/User.java")).expect("read User");
        assert!(user.contains("public Long id()"), "{user}");
        assert!(user.contains("return this.id;"), "{user}");

        if command_available("javac") && command_available("java") {
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).expect("collect generated Java");
            fs::create_dir_all(&classes).expect("create classes dir");
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg("demo.fieldgetters.FieldgettersMain"),
                "java",
            );
            assert_eq!(
                String::from_utf8(output.stdout).expect("Java stdout utf8"),
                "7\n8\nstored\n"
            );
        }

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn runs_interface_getter_implementations_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let source = root.join("examples/features/interface_getter_implementations.lum");
        let interpreted = run_path(&source, None).expect("run interface getters");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreted.output, "interface getters ok\n");
        if !command_available("javac") || !command_available("java") {
            return;
        }
        let temp = temp_path("lume-java-interface-getter-implementations");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:?}",
            generated.diagnostics
        );
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac interface getters",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("examples.interfacegetters.InterfacegettersMain"),
            "java interface getters",
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            interpreted.output
        );
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn runs_explicit_callbacks_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        for (file, main_class) in [
            (
                "features/zero_argument_lambdas.lum",
                "examples.zerolambdas.ZerolambdasMain",
            ),
            ("callback_parameters.lum", "Callback_parametersMain"),
            ("callback_fallbacks.lum", "Callback_fallbacksMain"),
            ("ensure.lum", "EnsureMain"),
        ] {
            let source = root.join("examples").join(file);
            let interpreted = run_path(&source, None).expect("run explicit callbacks");
            assert!(
                interpreted.diagnostics.is_empty(),
                "{file}: {:?}",
                interpreted.diagnostics
            );
            let source_text = fs::read_to_string(&source).unwrap();
            let expected = source_text
                .lines()
                .skip(1)
                .take_while(|line| line.starts_with("# "))
                .map(|line| format!("{}\n", &line[2..]))
                .collect::<String>();
            assert_eq!(interpreted.output, expected, "{file}");
            if !command_available("javac") || !command_available("java") {
                continue;
            }
            let temp = temp_path("lume-java-explicit-callbacks");
            let out = temp.join("out");
            let classes = temp.join("classes");
            let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
            assert!(
                generated.diagnostics.is_empty(),
                "{file}: {:?}",
                generated.diagnostics
            );
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).unwrap();
            fs::create_dir_all(&classes).unwrap();
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac explicit callbacks",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg(main_class),
                "java explicit callbacks",
            );
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                expected,
                "{file}"
            );
            let _ = fs::remove_dir_all(temp);
        }
    }

    #[test]
    fn generic_type_metadata_matches_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let source = root.join("examples/features/generic_type_metadata.lum");
        let interpreted = run_path(&source, None).unwrap();
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:#?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreted.output, "generic type metadata ok\n");
        if !command_available("javac") || !command_available("java") {
            return;
        }
        let temp = temp_path("lume-java-generic-type-metadata");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac generic type metadata",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("examples.generic_type_metadata.Generic_type_metadataMain"),
            "java generic type metadata",
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), interpreted.output);
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generic_metadata_survives_separate_java_compilation() {
        if !command_available("javac") || !command_available("javap") || !command_available("java")
        {
            return;
        }
        let temp = temp_path("lume-java-metadata-library");
        let library = temp.join("library.lum");
        let app = temp.join("app.lum");
        let classes = temp.join("classes");
        let library_java = temp.join("library-java");
        let app_java = temp.join("app-java");
        fs::create_dir_all(&classes).unwrap();
        fs::write(
            &library,
            r#"
module demo/library

public interface Reader {
    fn typeName[T]() -> Str
}

public class Box[A] with Reader {
    fn ownerName() -> Str = typeOf[A].name!
    fn typeName[T]() -> Str = typeOf[T].name!
}
"#,
        )
        .unwrap();
        let generated =
            generate_java_path(&library, JavaBackendOptions::new(&library_java)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );
        let mut sources = core_runtime_sources();
        collect_java_sources(&library_java, &mut sources).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac metadata library",
        );

        fs::write(
            &app,
            r#"
module demo/app

use demo/library/{Box, Reader}

fn nameThroughInterface[T](reader Reader) -> Str = reader.typeName[T]()

fn main() {
    box = Box[Int]()
    println(box.ownerName(), nameThroughInterface[Str](box))
}
"#,
        )
        .unwrap();
        let generated = generate_java_path(
            &app,
            JavaBackendOptions::new(&app_java).with_classpath_entry(&classes),
        )
        .unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );
        let mut sources = Vec::new();
        collect_java_sources(&app_java, &mut sources).unwrap();
        run_checked(
            Command::new("javac")
                .arg("-cp")
                .arg(&classes)
                .arg("-d")
                .arg(&classes)
                .args(&sources),
            "javac metadata library consumer",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.app.AppMain"),
            "java metadata library consumer",
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), "Int Str\n");
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generic_constructor_callbacks_match_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let source = root.join("examples/issues/generic_constructor_callbacks.lum");
        let interpreted = run_path(&source, None).expect("run generic constructor callbacks");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreted.output, "generic constructor callbacks ok\n");
        if !command_available("javac") || !command_available("java") {
            return;
        }
        let temp = temp_path("lume-java-generic-constructor-callbacks");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:?}",
            generated.diagnostics
        );
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac generic constructor callbacks",
        );
        let output = run_checked(
            Command::new("java").arg("-cp").arg(&classes).arg(
                "examples.issues.generic_constructor_callbacks.Generic_constructor_callbacksMain",
            ),
            "java generic constructor callbacks",
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), interpreted.output);
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn collecting_loop_values_match_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        for (name, main, expected) in [
            (
                "collecting_loop_control_flow",
                "Collecting_loop_control_flowMain",
                "77\n2 3\n2 5\n2 4\nfirst 77\n4 99\n",
            ),
            (
                "collecting_loop_element_type",
                "Collecting_loop_element_typeMain",
                "Int 5\nNamed 2\nNamed 2\n2\n2\nInt\n",
            ),
            (
                "yield_spread_expected_type",
                "Yield_spread_expected_typeMain",
                "1 0\n2 3\n4 5\n6 7\n8 9\n",
            ),
        ] {
            let source = root.join(format!("examples/issues/{name}.lum"));
            let interpreted = run_path(&source, None).expect("run collecting loop");
            assert!(
                interpreted.diagnostics.is_empty(),
                "{:?}",
                interpreted.diagnostics
            );
            assert_eq!(interpreted.output, expected);
            if !command_available("javac") || !command_available("java") {
                continue;
            }
            let temp = temp_path(name);
            let out = temp.join("out");
            let classes = temp.join("classes");
            let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
            assert!(
                generated.diagnostics.is_empty(),
                "{:?}",
                generated.diagnostics
            );
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).unwrap();
            fs::create_dir_all(&classes).unwrap();
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac collecting loop",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg(format!("examples.issues.{name}.{main}")),
                "java collecting loop",
            );
            assert_eq!(String::from_utf8_lossy(&output.stdout), interpreted.output);
            let _ = fs::remove_dir_all(temp);
        }
    }

    #[test]
    fn brace_construction_preserves_nonconstant_class_defaults() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let source = root.join("examples/issues/brace_constructor_defaults.lum");
        let interpreted = run_path(&source, None).expect("run brace defaults");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreted.output, "3 3 3\nbrace constructor defaults ok\n");
        if !command_available("javac") || !command_available("java") {
            return;
        }
        let temp = temp_path("lume-java-brace-defaults");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:?}",
            generated.diagnostics
        );
        let module = fs::read_to_string(out.join(
            "examples/issues/brace_constructor_defaults/Brace_constructor_defaultsModule.java",
        ))
        .unwrap();
        assert!(module.contains("Config cfg = new Config();"), "{module}");
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac brace defaults",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("examples.issues.brace_constructor_defaults.Brace_constructor_defaultsMain"),
            "java brace defaults",
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), interpreted.output);
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn declared_defaults_and_default_identifiers_match_backends() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        for (file, main_class) in [
            ("declared_field_defaults.lum", "Declared_field_defaultsMain"),
            ("default_identifier.lum", "Default_identifierMain"),
            ("empty_construction.lum", "Empty_constructionMain"),
        ] {
            let source = root.join("examples/features").join(file);
            let interpreted = run_path(&source, None).expect("run ordinary construction");
            assert!(
                interpreted.diagnostics.is_empty(),
                "{file}: {:?}",
                interpreted.diagnostics
            );
            if !command_available("javac") || !command_available("java") {
                continue;
            }
            let temp = temp_path("lume-java-declared-defaults");
            let out = temp.join("out");
            let classes = temp.join("classes");
            let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
            assert!(
                generated.diagnostics.is_empty(),
                "{file}: {:?}",
                generated.diagnostics
            );
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).unwrap();
            fs::create_dir_all(&classes).unwrap();
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac ordinary construction",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg(main_class),
                "java ordinary construction",
            );
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                interpreted.output,
                "{file}"
            );
            let _ = fs::remove_dir_all(temp);
        }
    }

    #[test]
    fn runs_shape_argument_spreads_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let source = root.join("examples/features/shape_argument_spreads.lum");
        let interpreted = run_path(&source, None).expect("run shape arguments");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreted.output, "shape arguments ok\n");
        if !command_available("javac") || !command_available("java") {
            return;
        }
        let temp = temp_path("lume-java-shape-argument-spreads");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:?}",
            generated.diagnostics
        );
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac shape arguments",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("examples.shapearguments.ShapeargumentsMain"),
            "java shape arguments",
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            interpreted.output
        );
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_simple_for_loops_structured() {
        let temp = temp_path("lume-java-readable-for-loop");
        let source = temp.join("for_loop.lum");
        let out = temp.join("generated");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/for_loop

fn sum(items [Int]) -> Int {
    var total Int = 0
    for item <- items {
        total += item
    }
    total
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/for_loop/For_loopModule.java"))
            .expect("read module Java");
        assert!(module.contains("LumeIterator<?> __iterator1"), "{module}");
        assert!(module.contains("Long item ="), "{module}");
        assert!(module.contains("while (__iterator"), "{module}");
        assert!(!module.contains("__block"), "{module}");

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_nests_for_loops() {
        let temp = temp_path("lume-java-readable-grouped-for-loop");
        let source = temp.join("grouped_for_loop.lum");
        let out = temp.join("generated");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/grouped_for_loop

fn products(left [Int], right [Int]) -> [Int] {
    result [Int] = []
    for x <- left {
        for y <- right do result.add(x * y)
    }
    result
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module =
            fs::read_to_string(out.join("demo/grouped_for_loop/Grouped_for_loopModule.java"))
                .expect("read module Java");
        assert_eq!(module.matches("LumeIterator<?> __iterator").count(), 2);
        assert_eq!(module.matches("while (__iterator").count(), 2);
        assert!(module.contains("Long x ="), "{module}");
        assert!(module.contains("Long y ="), "{module}");

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn java_range_defaults_to_positive_direction() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Range Java test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-range-direction");
        let source = temp.join("range_direction.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/range_direction

fn main() -> Unit {
    var emptyCount = 0
    for _ <- Range(0, -1) {
        emptyCount += 1
    }
    println(emptyCount)

    for item <- Range(3, 0, -1) {
        println(item)
    }
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated Java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.range_direction.Range_directionMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("Java stdout utf8"),
            "0\n3\n2\n1\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_explicit_constructors_structured() {
        let temp = temp_path("lume-java-readable-constructor");
        let source = temp.join("constructor.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/constructor

class Account {
    name Str
    count Int = 1

    new(name Str) {
        this.name = name
    }
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let account =
            fs::read_to_string(out.join("demo/constructor/Account.java")).expect("read class");
        assert!(account.contains("this.__lume_field_init();"), "{account}");
        assert!(account.contains("this.name = name;"), "{account}");
        assert!(!account.contains("__block"), "{account}");

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_implicit_constructor_uses_only_public_fields() {
        let temp = temp_path("lume-java-stable-implicit-constructor");
        let source = temp.join("constructor.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/stableconstructor

class Account {
    owner Str
    internal region Str = "US"
    balance Int
    private cache Int = 7
}

fn account() -> Account = Account("Ada", 10)
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let account = fs::read_to_string(out.join("demo/stableconstructor/Account.java"))
            .expect("read class");
        assert!(
            account.contains("public Account(String owner, Long balance)"),
            "{account}"
        );
        assert!(account.contains("this.__lume_field_init();"), "{account}");
        assert!(account.contains("this.owner = owner;"), "{account}");
        assert!(account.contains("this.balance = balance;"), "{account}");

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_emits_variadic_reified_and_primitive_coercion_calls() {
        let temp = temp_path("lume-java-readable-call-boundaries");
        let source = temp.join("calls.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/calls

use java/lang/StringBuilder

fn collect(values [Int] vararg) -> [Int] = values

fn forwarded(values [Int]) -> Int = collect(...values).size

fn direct() -> Int = collect(1, 2, 3).size

fn typeName[T]() -> Str = typeOf[T].name ?? "?"

fn concreteTypeName() -> Str = typeName[Int]()

fn inserted() -> Str {
    builder StringBuilder = StringBuilder("bc")
    builder.insert(0, "a")
    builder.toStr()
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module =
            fs::read_to_string(out.join("demo/calls/CallsModule.java")).expect("read module");
        assert!(module.contains("collect(values)"), "{module}");
        assert!(
            module.contains("collect(LumeVector.of(1L, 2L, 3L))"),
            "{module}"
        );
        assert!(
            module.contains("typeName(LumeType.primitive(\"Int\"))"),
            "{module}"
        );
        assert!(
            module.contains(".insert(((Number) (0L)).intValue(), \"a\")"),
            "{module}"
        );
        assert!(!module.contains("__block"), "{module}");

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_early_control_transfer_structured() {
        let temp = temp_path("lume-java-readable-early-control-transfer");
        let source = temp.join("early.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/early

fn valueOrZero(value Option[Int]) -> Int {
    if let Some { value as item } = value {
        return item
    }
    0
}

fn firstPositive(values [Int]) -> Int {
    for value <- values {
        if value <= 0 {
            continue
        }
        return value
    }
    0
}

fn cached(values Map[Str, Int], key Str) -> Int {
    if let Some { value } = values.get(key) {
        return value
    }
    0
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module =
            fs::read_to_string(out.join("demo/early/EarlyModule.java")).expect("read module");
        assert!(module.contains("return ((Long) __case"), "{module}");
        assert!(module.contains("continue;"), "{module}");
        assert!(module.contains("return value;"), "{module}");
        assert!(module.contains("values.get(key)"), "{module}");
        assert!(!module.contains("__block"), "{module}");

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_anonymous_object_methods_structured() {
        let temp = temp_path("lume-java-readable-anonymous-interface");
        let source = temp.join("anonymous_interface.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/anonymousinterface

interface Handler {
    fn handle(value Int) -> Int
}

fn handler(offset Int) -> Handler = object with Handler {
    source Int = offset

    fn handle(value Int) -> Int {
        if value > 0 {
            return value + source
        }
        source
    }
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module =
            fs::read_to_string(out.join("demo/anonymousinterface/AnonymousinterfaceModule.java"))
                .expect("read module");
        assert!(module.contains("new __LumeObject_"), "{module}");
        assert!(
            module.contains("private final Long __field_source = offset;"),
            "{module}"
        );
        assert!(module.contains("if ((value > 0L))"), "{module}");
        assert!(
            module.contains("return LumeRuntime.addInt(value, this.source());"),
            "{module}"
        );
        assert!(!module.contains("__block"), "{module}");

        if command_available("javac") {
            let classes = temp.join("classes");
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).expect("collect generated Java");
            fs::create_dir_all(&classes).expect("create classes dir");
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac",
            );
        }

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_contextual_new_and_behavioral_shapes() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping contextual construction test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-contextual-new");
        let source = temp.join("contextual_new.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/contextual_new

shape Point {
    x Int
    y Int
}

type Position = Point

class Worker {
    name Str
    age Int
}

class LabeledWorker {
    name Str

    new(label Str) {
        this.name = label + "!"
    }
}

class EmptyWorker {
    value Int

    new() {
        this.value = 9
    }
}

class RetrySettings {
    attempts Int = 3
}

class ExplicitSettings {
    attempts Int

    new(attempts Int = 4) {
        this.attempts = attempts
    }
}

shape NestedDefaults {
    value Str = "nested"
}

class DefaultConfig {
    label Str = "kept"
    enabled Bool
    retries RetrySettings
    explicit ExplicitSettings
    nested NestedDefaults
    note Str?
    files [Str]
}

shape DefaultShape {
    name Str = "Alex"
    family Str
}

interface Printable {
    fn print() -> Str
}

fn main() -> Unit {
    point Point = { x: 10, y: 20 }
    x = 3
    y = 4
    punned Point = { x: x, y: y }
    worker Worker = { name: "Ada", age: 42 }
    labeled LabeledWorker = { label: "Ben" }
    position Position = new(3, 4)
    anonymous = { x: x, y: y }
    positional { x Int, y Int } = new(1, 2)
    reversed { y Int, x Int } = new(3, 4)
    emptyWorker EmptyWorker = new()
    emptySet Set[Str] = new()
    nothing Unit = {}
    callback fn() -> Unit = () => {}
    callback()
    widened Any = { x: x, y: y }
    defaults DefaultConfig = {
        enabled: false
        retries: RetrySettings()
        explicit: ExplicitSettings()
        nested: NestedDefaults()
        note: None
        files: []
    }
    changed DefaultConfig = { ...defaults, label: "changed" }
    person DefaultShape = { family: "" }
    flags { enabled Bool, files [Str] } = { enabled: false, files: [] }
    base = 10
    printable Printable = object with Printable {
        x Int = base
        y Int = 12

        fn print() -> Str = "${this.x}:${this.y}"
    }

    println(point.x + point.y)
    println(worker.name, worker.age)
    println(labeled.name)
    println(position.x + position.y)
    println(printable.print())
    println(punned.x + anonymous.y)
    println(emptyWorker.value, emptySet.size, 4)
    println(positional.x, positional.y, reversed.x, reversed.y)
    println(
        defaults.label,
        defaults.enabled,
        defaults.retries.attempts,
        defaults.explicit.attempts,
        defaults.nested.value,
        defaults.note is None,
        defaults.files.size
    )
    println(changed.label, person.name, person.family, flags.enabled, flags.files.size)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/contextual_new/Contextual_newModule.java"))
            .expect("read module Java");
        assert!(
            module.contains("Point point = new Point(10L, 20L)"),
            "{module}"
        );
        assert!(
            module.contains("Worker worker = new Worker(\"Ada\", 42L)"),
            "{module}"
        );
        assert!(
            module.contains("LabeledWorker labeled = new LabeledWorker(\"Ben\")"),
            "{module}"
        );
        assert!(
            module.contains("EmptyWorker emptyWorker = new EmptyWorker()"),
            "{module}"
        );
        assert!(
            module.contains("LumeSet<String> emptySet = LumeSet.empty()"),
            "{module}"
        );
        assert!(
            module.contains("Object anonymous = LumeShape.of"),
            "{module}"
        );
        assert!(
            module.contains("LumeShape.of(\"x\", 1L, \"y\", 2L)"),
            "{module}"
        );
        assert!(
            module.contains("LumeShape.of(\"y\", 3L, \"x\", 4L)"),
            "{module}"
        );
        assert!(
            module.contains("private final Long __field_x = base"),
            "{module}"
        );
        assert!(
            module.contains("private final Long __field_y = 12L"),
            "{module}"
        );
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated Java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.contextual_new.Contextual_newMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("Java stdout utf8"),
            "30\nAda 42\nBen!\n7\n10:12\n7\n9 0 4\n1 2 4 3\nkept false 3 4 nested true 0\nchanged Alex  false 0\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_block_lambdas_structured() {
        let temp = temp_path("lume-java-readable-block-lambda");
        let source = temp.join("block_lambda.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/block_lambda

fn apply(value Int, mapper fn(Int) -> Int) -> Int = mapper(value)

fn withOffset(offset Int) -> Int {
    mapper fn(Int) -> Int = (value Int) => {
        doubled Int = value * 2
        doubled + offset
    }
    apply(3, mapper)
}

fn main() -> Int = withOffset(4)
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/block_lambda/Block_lambdaModule.java"))
            .expect("read module Java");
        assert!(module.contains("(value) -> {"), "{module}");
        assert!(module.contains("Long doubled"), "{module}");
        assert!(
            module.contains("return LumeRuntime.addInt(doubled, offset);"),
            "{module}"
        );
        assert!(!module.contains("__block"), "{module}");

        if command_available("javac") && command_available("java") {
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).expect("collect generated Java");
            fs::create_dir_all(&classes).expect("create classes dir");
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg("demo.block_lambda.Block_lambdaMain"),
                "java",
            );
            assert_eq!(
                String::from_utf8(output.stdout).expect("Java stdout utf8"),
                "10\n"
            );
        }

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_uses_method_local_temporary_names_across_nested_lambdas() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping nested lambda temporary test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-readable-nested-lambda-temporaries");
        let source = temp.join("nested_lambda_temporaries.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/nested_lambda_temporaries

fn succeed(value Int) -> Result[Int, Str] = Ok(value)

fn apply(value Int, mapper fn(Int) -> Result[Int, Str]) -> Result[Int, Str] =
    mapper(value)

fn calculate(value Int) -> Result[Int, Str] = {
    outer Int = try succeed(value)
    apply(outer, current => {
        inner Int = try succeed(current + 1)
        Ok(inner)
    })
}

fn main() -> Int = calculate(4) ?? 0
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(
            out.join("demo/nested_lambda_temporaries/Nested_lambda_temporariesModule.java"),
        )
        .expect("read module Java");
        assert!(module.contains("var __try1"), "{module}");
        assert!(module.contains("var __try2"), "{module}");
        assert!(module.contains("(current) -> {"), "{module}");
        assert!(module.contains("Long outer"), "{module}");
        assert!(module.contains("Long inner"), "{module}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated Java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.nested_lambda_temporaries.Nested_lambda_temporariesMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("Java stdout utf8"),
            "5\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_mixed_let_conditions_structured() {
        let temp = temp_path("lume-java-readable-let-conditions");
        let source = temp.join("let_conditions.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/let_conditions

fn positive(ready Bool, value Int?) -> Int {
    if ready && let Some { value as item } = value && item > 0 {
        return item
    }
    0
}

fn sum(items [Int]) -> Int {
    var index Int = 0
    var total Int = 0
    for true {
        let item <- items.at(index) else break
        if item >= 4 {
            break
        }
        total += item
        index += 1
    }
    total
}

fn main() -> Int = positive(true, Some(2)) + sum([1, 2, 5])
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/let_conditions/Let_conditionsModule.java"))
            .expect("read module Java");
        assert!(module.contains("if (ready && value instanceof"), "{module}");
        assert!(module.contains("while (true)"), "{module}");
        assert!(
            module.contains("instanceof Option.Some<?> __extract"),
            "{module}"
        );
        assert!(!module.contains("__block"), "{module}");

        if command_available("javac") && command_available("java") {
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).expect("collect generated Java");
            fs::create_dir_all(&classes).expect("create classes dir");
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg("demo.let_conditions.Let_conditionsMain"),
                "java",
            );
            assert_eq!(
                String::from_utf8(output.stdout).expect("Java stdout utf8"),
                "5\n"
            );
        }

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_preserves_explicit_callbacks_and_forwarding() {
        let temp = temp_path("lume-java-readable-callbacks");
        let source = temp.join("callbacks.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/callbacks

fn fallback() -> Int {
    println("fallback")
    9
}

fn choose(useFallback Bool, value fn() -> Int) -> Int =
    if useFallback { value() } else { 5 }

fn forward(useFallback Bool, value fn() -> Int) -> Int =
    choose(useFallback, value)

fn direct(useFallback Bool) -> Int =
    forward(useFallback, { => fallback() })

fn optionValue() -> Int {
    present Int? = Some(3)
    present ?? fallback()
}

fn main() -> Unit {
    println(direct(false))
    println(direct(true))
    println(optionValue())
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/callbacks/CallbacksModule.java"))
            .expect("read module Java");
        assert!(
            module.contains("choose(useFallback,") && module.contains("(value)"),
            "{module}"
        );
        assert!(
            module.contains("() ->") && module.contains(".fallback();"),
            "{module}"
        );
        assert!(module.contains("instanceof Option.Some"), "{module}");

        if command_available("javac") && command_available("java") {
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).expect("collect generated Java");
            fs::create_dir_all(&classes).expect("create classes dir");
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg("demo.callbacks.CallbacksMain"),
                "java",
            );
            assert_eq!(
                String::from_utf8(output.stdout).expect("Java stdout utf8"),
                "5\nfallback\n9\n3\n"
            );
        }

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_let_else_extraction_structured() {
        let temp = temp_path("lume-java-readable-let-else");
        let source = temp.join("let_else.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/let_else

fn explicit(value Int?) -> Int {
    let Some { value as item } = value else return 0
    item
}

fn pair(left Int?, right Int?) -> Int {
    let {
        a <- left
        b <- right
    } else return -1
    a + b
}

fn prefix(values [Int?]) -> Int {
    var total Int = 0
    for value <- values {
        let item <- value else break
        total += item
    }
    total
}

fn scalarFallback(value Int?) -> Int {
    let item <- value else 7
    item
}

fn pairFallback(value Option[Pair[Int, Int]]) -> Int {
    let Some { value as pair } = value else Pair(5, 6)
    pair.first + pair.second
}

fn main() -> Int =
    explicit(Some(4)) + pair(Some(2), Some(3)) + pair(Some(2), None) +
        prefix([Some(1), Some(2), None, Some(9)]) + scalarFallback(None) +
        pairFallback(None)
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/let_else/Let_elseModule.java"))
            .expect("read module Java");
        assert!(module.contains("if (!(__let"), "{module}");
        assert!(module.contains("instanceof Option.Some<?>"), "{module}");
        assert!(module.contains("boolean __letMatched"), "{module}");
        assert!(module.contains("break;"), "{module}");
        assert!(!module.contains("__block"), "{module}");

        if command_available("javac") && command_available("java") {
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).expect("collect generated Java");
            fs::create_dir_all(&classes).expect("create classes dir");
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg("demo.let_else.Let_elseMain"),
                "java",
            );
            assert_eq!(
                String::from_utf8(output.stdout).expect("Java stdout utf8"),
                "29\n"
            );
        }

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn runs_flat_let_else_fallbacks_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        for (file, main_class) in [
            (
                "flat_let_else_fallbacks.lum",
                "examples.flat_fallbacks.Flat_fallbacksMain",
            ),
            (
                "let_else_fallback_values.lum",
                "Let_else_fallback_valuesMain",
            ),
        ] {
            let source = root.join("examples/features").join(file);
            let interpreted = run_path(&source, None).expect("run let else fallbacks");
            assert!(
                interpreted.diagnostics.is_empty(),
                "{file}: {:?}",
                interpreted.diagnostics
            );
            let source_text = fs::read_to_string(&source).unwrap();
            let expected = source_text
                .lines()
                .skip(1)
                .take_while(|line| line.starts_with("# "))
                .map(|line| format!("{}\n", &line[2..]))
                .collect::<String>();
            assert_eq!(interpreted.output, expected, "{file}");
            if !command_available("javac") || !command_available("java") {
                continue;
            }
            let temp = temp_path("lume-java-flat-let-else");
            let out = temp.join("out");
            let classes = temp.join("classes");
            let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
            assert!(
                generated.diagnostics.is_empty(),
                "{file}: {:?}",
                generated.diagnostics
            );
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).unwrap();
            fs::create_dir_all(&classes).unwrap();
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac flat let else",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg(main_class),
                "java flat let else",
            );
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                expected,
                "{file}"
            );
            let _ = fs::remove_dir_all(temp);
        }
    }

    #[test]
    fn rejects_nested_value_fallbacks_before_java_emission() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let temp = temp_path("lume-java-reject-nested-fallbacks");
        for file in [
            "let_else_nested_pattern_value_fallback.lum",
            "let_else_grouped_nested_pattern_value_fallback.lum",
            "let_else_nested_extract_value_fallback.lum",
        ] {
            let source = root.join("examples/failures").join(file);
            let generated = generate_java_path(&source, JavaBackendOptions::new(&temp)).unwrap();
            assert!(
                generated.diagnostics.iter().any(|diagnostic| {
                    diagnostic.diagnostic.code == "invalid_let_else_fallback"
                        && diagnostic
                            .diagnostic
                            .message
                            .contains("nested destructuring")
                }),
                "{file}: {:?}",
                generated.diagnostics
            );
            assert!(generated.written_files.is_empty(), "{file}");
        }
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_extract_or_defaults_structured_and_lazy() {
        let temp = temp_path("lume-java-readable-extract-or");
        let source = temp.join("extract_or.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/extract_or

fn fallback(label Str, value Int) -> Int {
    println(label)
    value
}

fn increment(value Int?) -> Int? {
    present = value ?? return None
    Some(present + 1)
}

fn main() -> Unit {
    some Int? = Some(5)
    none Int? = None
    ok Result[Int, Str] = Ok(7)
    left Either[Str, Int] = Left("missing")

    println(some ?? fallback("some fallback", 10))
    println(none ?? fallback("none fallback", 11))
    println(ok ?? fallback("ok fallback", 12))
    println(left ?? fallback("left fallback", 13))
    println(increment(Some(4))!)
    println(increment(None).isEmpty)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/extract_or/Extract_orModule.java"))
            .expect("read module Java");
        assert!(module.contains("instanceof Option.Some<?>"), "{module}");
        assert!(module.contains("instanceof Result.Ok<?, ?>"), "{module}");
        assert!(module.contains("instanceof Either.Right<?, ?>"), "{module}");
        assert!(!module.contains("__block"), "{module}");

        if command_available("javac") && command_available("java") {
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).expect("collect generated Java");
            fs::create_dir_all(&classes).expect("create classes dir");
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg("demo.extract_or.Extract_orMain"),
                "java",
            );
            assert_eq!(
                String::from_utf8(output.stdout).expect("Java stdout utf8"),
                "5\nnone fallback\n11\n7\nleft fallback\n13\n5\ntrue\n"
            );
        }

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_try_bindings_structured() {
        let temp = temp_path("lume-java-readable-try-binding");
        let source = temp.join("try_binding.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/try_binding

fn parse(value Str) -> Result[Int, Str] =
    if value == "4" { Ok(4) } else { Err("invalid Int: " + value) }

fn increment(value Str) -> Result[Int, Str] {
    number Int = try parse(value)
    Ok(number + 1)
}

fn main() -> Unit {
    println(increment("4") ?? 0)
    println(increment("bad").expectErr())
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/try_binding/Try_bindingModule.java"))
            .expect("read module Java");
        assert!(module.contains("instanceof Result.Ok<?, ?>"), "{module}");
        assert!(
            module.contains("return (Result<Long, String>) (Object) __try1"),
            "{module}"
        );
        assert!(!module.contains("__block"), "{module}");

        if command_available("javac") && command_available("java") {
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).expect("collect generated Java");
            fs::create_dir_all(&classes).expect("create classes dir");
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg("demo.try_binding.Try_bindingMain"),
                "java",
            );
            assert_eq!(
                String::from_utf8(output.stdout).expect("Java stdout utf8"),
                "5\ninvalid Int: bad\n"
            );
        }

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_nested_try_and_union_flow_structured() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping nested try Java test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-readable-nested-try");
        let source = temp.join("nested_try.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/nested_try

class Box {
    value Int

    new(value Int) = {
        this.value = value
    }
}

type Choice =
    class First { value Int }
    | class Second { value Int }

fn succeed(value Int) -> Result[Int, Str] = Ok(value)

fn checked(value Int) -> Result[Bool, Str] = Ok(value > 0)

fn choiceValue(choice Choice) -> Int = match choice {
    case Choice.First { value } if value > 0 => value
    case Choice.First { value } => -value
    case Choice.Second { value } => value
}

fn observe(value Option[Int]) -> Unit = {
    match value {
        case Some { value: _ } => {}
        case None => {}
    }
}

fn captured(flag Bool, value Option[Int]) -> Int = {
    let Some { value as item } = value else return 0
    selected Int = if flag { item } else if item > 0 { item + 1 } else { item - 1 }
    result Option[Int] = Some(0).map(_ => selected + item)
    result ?? 0
}

fn compute(flag Bool) -> Result[Int, Str] = {
    box Box = Box(try succeed(4))
    let (left Int, right Int) = if flag { Pair(box.value, 2) } else { Pair(1, 3) }
    selected Int = if flag {
        value Int = try succeed(left)
        value
    } else {
        value Int = try succeed(right)
        value
    }
    positive Bool = flag && try checked(selected)
    var total Int = selected
    for index <- Range(0, 2) {
        total += index
    }
    try checked(total)
    if positive { Ok(total) } else { Ok(total + 10) }
}

fn main() -> Unit = {
    observe(None)
    println(compute(true) ?? 0)
    println(compute(false) ?? 0)
    println(choiceValue(Choice.First(7)))
    println(captured(true, Some(3)))
    println(captured(false, Some(3)))
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/nested_try/Nested_tryModule.java"))
            .expect("read module Java");
        assert!(!module.contains("__block"), "{module}");
        assert!(!module.contains("LumeUnit.INSTANCE;"), "{module}");
        assert!(module.contains("if (flag)"), "{module}");
        assert!(module.contains("instanceof Result.Ok<?, ?>"), "{module}");
        assert!(module.contains("switch (__match"), "{module}");
        assert!(module.contains(" when "), "{module}");
        let choice =
            fs::read_to_string(out.join("demo/nested_try/Choice.java")).expect("read union Java");
        assert!(choice.contains("final class First"), "{choice}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated Java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.nested_try.Nested_tryMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("Java stdout utf8"),
            "5\n14\n7\n6\n7\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_uses_resolved_metadata_for_member_calls() {
        let temp = temp_path("lume-java-readable-resolved-member-call");
        let source = temp.join("member_call.lum");
        let out = temp.join("generated");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/member_call

interface Calculator {
    fn addOne(value Int) -> Int
}

fn through(calc Calculator, value Int) -> Int = calc.addOne(value)
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/member_call/Member_callModule.java"))
            .expect("read module Java");
        assert!(module.contains("return calc.addOne(value);"), "{module}");
        assert!(!module.contains("__block"), "{module}");

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_keeps_intrinsic_calls_source_shaped() {
        let temp = temp_path("lume-java-readable-intrinsics");
        let source = temp.join("intrinsics.lum");
        let out = temp.join("generated");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/intrinsics

fn echo(value Int) -> Int = identity(value)

fn report(value Int) -> Unit {
    println("value", value)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/intrinsics/IntrinsicsModule.java"))
            .expect("read module Java");
        assert!(module.contains("return value;"), "{module}");
        assert!(
            module.contains("LumeRuntime.println(\"value\", value);"),
            "{module}"
        );
        assert!(!module.contains("__block"), "{module}");

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_emits_builtin_math_calls() {
        let temp = temp_path("lume-java-readable-math");
        let source = temp.join("math.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/math

fn main() -> Unit {
    println(Math.min(-3, 8), Math.max(-3, 8))
    println(Math.min(1.25, 7.5), Math.max(1.25, 7.5))
    whole Int = 9
    fraction Float = 2.25
    one Float = 1.0
    println(whole.sqrt() == 3.0, fraction.sqrt() == 1.5, one.log() == 0.0)
    println((-9).abs() == 9, (-2.25).abs() == 2.25)
    println(3.pow(4) == 81, 2.0.pow(3) == 8.0, 9.0.pow(0.5) == 3.0)
    println(2.75.floor() == 2.0, 2.25.ceil() == 3.0)
    println(2.5.round() == 3.0, (-2.5).round() == -3.0)
    println(whole.toFloat() == 9.0, fraction.toInt() == 2, (-2.25).toInt() == -2)
    println(Int.MIN, Int.MAX)
    println(Float.MIN < 0.0, Float.MAX > 0.0, Float.MIN == -Float.MAX)
    println(OS.env.size >= 0)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module =
            fs::read_to_string(out.join("demo/math/MathModule.java")).expect("read module Java");
        assert!(module.contains("Math.min((-3L), 8L)"), "{module}");
        assert!(module.contains("Math.max((-3L), 8L)"), "{module}");
        assert!(module.contains("Math.min(1.25, 7.5)"), "{module}");
        assert!(module.contains("Math.max(1.25, 7.5)"), "{module}");
        assert!(module.contains("LumeRuntime.sqrt(whole)"), "{module}");
        assert!(module.contains("LumeRuntime.sqrt(fraction)"), "{module}");
        assert!(module.contains("LumeRuntime.log(one)"), "{module}");
        assert!(module.contains("LumeRuntime.abs((-9L))"), "{module}");
        assert!(module.contains("LumeRuntime.abs((-2.25))"), "{module}");
        assert!(module.contains("LumeRuntime.pow(3L, 4L)"), "{module}");
        assert!(module.contains("LumeRuntime.pow(9.0, 0.5)"), "{module}");
        assert!(module.contains("LumeRuntime.floor(2.75)"), "{module}");
        assert!(module.contains("LumeRuntime.ceil(2.25)"), "{module}");
        assert!(module.contains("LumeRuntime.round(2.5)"), "{module}");
        assert!(module.contains("LumeRuntime.toFloat(whole)"), "{module}");
        assert!(module.contains("LumeRuntime.toInt(fraction)"), "{module}");
        assert!(module.contains("Long.MIN_VALUE"), "{module}");
        assert!(module.contains("Long.MAX_VALUE"), "{module}");
        assert!(module.contains("-Double.MAX_VALUE"), "{module}");
        assert!(module.contains("Double.MAX_VALUE"), "{module}");
        assert!(module.contains("LumeRuntime.env().size()"), "{module}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated Java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.math.MathMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("Java stdout utf8"),
            "-3 8\n1.25 7.5\ntrue true true\ntrue true\ntrue true true\ntrue true\ntrue true\ntrue true true\n-9223372036854775808 9223372036854775807\ntrue true true\ntrue\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn decimal_examples_have_java_interpreter_parity() {
        if !command_available("javac") || !command_available("java") {
            return;
        }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let temp = temp_path("lume-java-decimal");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).unwrap();
        let success = root.join("examples/features/decimal.lum");
        let interpreted = run_path(&success, None).expect("run decimal example");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:#?}",
            interpreted.diagnostics
        );
        let expected = interpreter_stdout(interpreted);
        let generated = generate_java_path(&success, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );
        let mut failures = Vec::new();
        for stem in [
            "decimal_exact_division",
            "decimal_zero_division",
            "decimal_rounding_necessary",
            "decimal_resource_limit",
            "decimal_zero_remainder",
            "decimal_arithmetic_scale_overflow",
            "decimal_round_scale_overflow",
        ] {
            let source = temp.join(format!("{stem}.lum"));
            fs::write(
                &source,
                format!(
                    "module demo/decimal/{stem}\n{}",
                    fs::read_to_string(root.join(format!("examples/failures/{stem}.lum"))).unwrap()
                ),
            )
            .unwrap();
            let interpreted = run_path(&source, None).unwrap();
            assert_eq!(
                interpreted.diagnostics.len(),
                1,
                "{stem}: {:#?}",
                interpreted.diagnostics
            );
            let diagnostic = &interpreted.diagnostics[0].diagnostic;
            assert_eq!(diagnostic.code, "runtime_error", "{stem}: {diagnostic:?}");
            let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
            assert!(
                generated.diagnostics.is_empty(),
                "{stem}: {:#?}",
                generated.diagnostics
            );
            let mut chars = stem.chars();
            let class_name =
                chars.next().unwrap().to_uppercase().collect::<String>() + chars.as_str();
            failures.push((
                format!("demo.decimal.{stem}.{class_name}Main"),
                diagnostic.message.clone(),
            ));
        }
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac decimal",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("examples.decimal.DecimalMain"),
            "java decimal",
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        for (main, message) in failures {
            let output = Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg(&main)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{main} must fail");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.lines().next(),
                Some(
                    format!("Exception in thread \"main\" lume.core.LumePanic: {message}").as_str()
                ),
                "{main}: {stderr}"
            );
        }
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn native_regex_names_do_not_replace_unrelated_local_declarations() {
        let temp = temp_path("lume-java-local-regex-names");
        let out = temp.join("generated");
        fs::create_dir_all(&temp).unwrap();
        let source = temp.join("main.lum");
        fs::write(
            &source,
            r#"
module demo/regex_names

class Regex { value Str }
class RegexMatch { value Int }
shape RegexError { message Str }

fn main() {
    pattern = Regex("local")
    hit = RegexMatch(3)
    error = RegexError("local")
    println(pattern.value, hit.value, error.message)
}
"#,
        )
        .unwrap();
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );
        for name in ["Regex", "RegexMatch", "RegexError"] {
            assert!(out.join(format!("demo/regex_names/{name}.java")).is_file());
        }
        let module =
            fs::read_to_string(out.join("demo/regex_names/Regex_namesModule.java")).unwrap();
        assert!(!module.contains("LumeRegex"), "{module}");
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn native_regex_captures_have_java_interpreter_parity() {
        if !command_available("javac") || !command_available("java") {
            return;
        }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let temp = temp_path("lume-java-regex-captures");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        let source = root.join("examples/features/regex_captures.lum");
        let interpreted = run_path(&source, None).expect("run regex capture example");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:#?}",
            interpreted.diagnostics
        );
        let expected = interpreter_stdout(interpreted);
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac regex captures",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("examples.regex_captures.Regex_capturesMain"),
            "java regex captures",
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn decimal_json_preserves_precision_in_both_backends() {
        if !command_available("javac") || !command_available("java") {
            return;
        }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let temp = temp_path("lume-java-decimal-json");
        let classes = temp.join("classes");
        let api = temp.join("api");
        let out = temp.join("generated");
        fs::create_dir_all(&classes).unwrap();
        fs::create_dir_all(&api).unwrap();
        run_checked(
            Command::new("javac")
                .arg("-d")
                .arg(&classes)
                .args(core_runtime_sources()),
            "javac core for decimal JSON",
        );
        let mut stubs = Vec::new();
        collect_java_sources(&root.join("lume/json/src/main/java-api"), &mut stubs).unwrap();
        run_checked(
            Command::new("javac")
                .arg("-cp")
                .arg(&classes)
                .arg("-d")
                .arg(&api)
                .args(stubs),
            "javac JSON descriptors",
        );
        let generated = generate_java_path(
            root.join("lume/json/src/main/lume/lume/json/Json.lum"),
            JavaBackendOptions::new(&out)
                .with_classpath_entry(&classes)
                .with_classpath_entry(&api),
        )
        .unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );
        let mut sources = vec![root.join("lume/json/src/main/java/lume/json/JsonRuntime.java")];
        collect_java_sources(&out, &mut sources).unwrap();
        run_checked(
            Command::new("javac")
                .arg("-cp")
                .arg(&classes)
                .arg("-d")
                .arg(&classes)
                .args(sources),
            "javac JSON runtime",
        );
        for (index, (file, entrypoint)) in [
            (
                "features/decimal_json.lum",
                "examples.decimal_json.Decimal_jsonMain",
            ),
            (
                "readme_order_report.lum",
                "examples.readme_order_report.Readme_order_reportMain",
            ),
            (
                "features/generic_json_forwarding.lum",
                "examples.generic_json_forwarding.Generic_json_forwardingMain",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let source = root.join("examples").join(file);
            let interpreted = run_path(&source, None).unwrap();
            assert!(
                interpreted.diagnostics.is_empty(),
                "{file}: {:#?}",
                interpreted.diagnostics
            );
            let expected = interpreter_stdout(interpreted);
            let app = temp.join(format!("app-{index}"));
            let generated = generate_java_path(
                &source,
                JavaBackendOptions::new(&app).with_classpath_entry(&classes),
            )
            .unwrap();
            assert!(
                generated.diagnostics.is_empty(),
                "{file}: {:#?}",
                generated.diagnostics
            );
            let mut sources = Vec::new();
            collect_java_sources(&app, &mut sources).unwrap();
            run_checked(
                Command::new("javac")
                    .arg("-cp")
                    .arg(&classes)
                    .arg("-d")
                    .arg(&classes)
                    .args(sources),
                "javac decimal JSON example",
            );
            let output = run_checked(
                Command::new("java")
                    .arg("-cp")
                    .arg(&classes)
                    .arg(entrypoint),
                "java decimal JSON example",
            );
            assert_eq!(
                String::from_utf8(output.stdout).unwrap(),
                expected,
                "{file}"
            );
        }
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn int_overflow_examples_have_java_interpreter_parity() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping integer overflow Java test because a JDK tool is not available");
            return;
        }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let temp = temp_path("lume-java-int-overflow");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");

        let success = root.join("examples/features/int_overflow_explicit.lum");
        let interpreted = run_path(&success, None).expect("run interpreter");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:#?}",
            interpreted.diagnostics
        );
        let expected = interpreter_stdout(interpreted);
        let generated =
            generate_java_path(&success, JavaBackendOptions::new(&out)).expect("generate Java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let mut cases = Vec::new();
        for entry in fs::read_dir(root.join("examples/failures")).expect("read failure fixtures") {
            let path = entry.expect("fixture entry").path();
            let Some(stem) = path.file_stem().and_then(|name| name.to_str()) else {
                continue;
            };
            if !stem.starts_with("int_overflow_")
                && !matches!(
                    stem,
                    "int_division_by_zero"
                        | "int_remainder_by_zero"
                        | "int_compound_division_by_zero"
                        | "int_compound_remainder_by_zero"
                )
            {
                continue;
            }
            let source = temp.join(path.file_name().unwrap());
            fs::write(
                &source,
                format!(
                    "module demo/overflow/{stem}\n{}",
                    fs::read_to_string(&path).expect("read fixture")
                ),
            )
            .expect("write fixture module");
            let interpreted = run_path(&source, None).expect("run failing interpreter fixture");
            assert_eq!(
                interpreted.diagnostics.len(),
                1,
                "{stem}: {:#?}",
                interpreted.diagnostics
            );
            let diagnostic = &interpreted.diagnostics[0].diagnostic;
            assert_eq!(diagnostic.code, "runtime_error", "{stem}: {diagnostic:?}");
            let generated = generate_java_path(&source, JavaBackendOptions::new(&out))
                .expect("generate failing Java fixture");
            assert!(
                generated.diagnostics.is_empty(),
                "{stem}: {:#?}",
                generated.diagnostics
            );
            let mut chars = stem.chars();
            let class_name =
                chars.next().unwrap().to_uppercase().collect::<String>() + chars.as_str();
            cases.push((
                format!("demo.overflow.{stem}.{class_name}Main"),
                diagnostic.message.clone(),
            ));
        }
        assert!(cases.len() >= 14, "missing integer overflow fixtures");
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated Java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("examples.int_overflow_explicit.Int_overflow_explicitMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("Java stdout utf8"),
            expected
        );
        for (main, message) in cases {
            let output = Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg(&main)
                .output()
                .expect("run failing Java fixture");
            assert!(!output.status.success(), "{main} must panic");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                stderr.lines().next(),
                Some(
                    format!("Exception in thread \"main\" lume.core.LumePanic: {message}").as_str()
                ),
                "{main}: {stderr}"
            );
            assert!(!stderr.contains("ArithmeticException"), "{main}: {stderr}");
        }
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn readable_java_emits_typed_source_expressions() {
        let temp = temp_path("lume-java-readable-source-expressions");
        let source = temp.join("expressions.lum");
        let out = temp.join("generated");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/expressions

shape Point {
    x Int
    y Int
}

class Cat {
    name Str
}

class Dog {
    name Str
}

type Pet = Cat | Dog

fn pointX(point Point) -> Int = point.x
fn makePoint() -> Point = Point { y: 2, x: 1 }
fn at(values [Int], index Int) -> Int = values[index]
fn isText(value Any) -> Bool = value is Str
fn pair() -> Pair[Int, Str] = Pair(1, "one")
fn mapping() -> [Str: Int] = ["one": 1]
fn required(value Int?) -> Int = value!
fn text(value Int) -> Str = value.toStr()
fn widen(value Int) -> Any = Any(value)
fn describe(value Int) -> Str = match value {
    case -1 => "missing"
    case 0 => "zero"
    case _ as other => other.toStr()
}
fn optionValue(value Int?) -> Int = match value {
    case Some { value as item } => item
    case None => 0
}
fn petName(value Pet) -> Str = match value {
    case Cat { name } => name
    case Dog { name } => name
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate readable Java");
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/expressions/ExpressionsModule.java"))
            .expect("read module Java");
        assert!(module.contains("return point.x();"), "{module}");
        assert!(module.contains("Long __argument1 = 2L;"), "{module}");
        assert!(module.contains("Long __argument2 = 1L;"), "{module}");
        assert!(
            module.contains("return new Point(__argument2, __argument1);"),
            "{module}"
        );
        assert!(
            module.contains("LumeRuntime.indexValue(values, index)"),
            "{module}"
        );
        assert!(module.contains("value instanceof String"), "{module}");
        assert!(
            module.contains("return new Pair<>(1L, \"one\");")
                || module.contains("return new lume.core.Pair<>(1L, \"one\");"),
            "{module}"
        );
        assert!(
            module.contains("LumeMap.fromParts(LumeShape.of(\"key\", \"one\", \"value\", 1L))"),
            "{module}"
        );
        assert!(
            module.contains("LumeRuntime.extractSuccessValue(value)"),
            "{module}"
        );
        assert!(module.contains("return String.valueOf(value);"), "{module}");
        assert!(module.contains("return value;"), "{module}");
        assert!(module.contains("Objects.equals(__match1"), "{module}");
        assert!(module.contains("switch (__match1)"), "{module}");
        assert!(module.contains("case Option.Some<?> __case"), "{module}");
        assert!(module.contains("case Option.None<?> __case"), "{module}");
        assert!(module.contains("case Cat __case"), "{module}");
        assert!(module.contains("case Dog __case"), "{module}");
        assert!(!module.contains("__block"), "{module}");

        if command_available("javac") {
            let mut sources = core_runtime_sources();
            collect_java_sources(&out, &mut sources).expect("collect generated Java");
            fs::create_dir_all(&classes).expect("create classes dir");
            run_checked(
                Command::new("javac").arg("-d").arg(&classes).args(&sources),
                "javac",
            );
        }

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_typed_enum_payload_pattern_bindings() {
        let temp = temp_path("lume-java-typed-enum-pattern-bindings");
        let source = temp.join("main.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/extract

fn length(maybe Option[Str]) -> Int {
    let Some { value as text } = maybe else return 0
    text.size
}

fn keepUnit(result Result[Unit, Str]) -> Result[Unit, Str] {
    let Ok { value } = result else return result
    Ok(value)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty());
        let module =
            fs::read_to_string(out.join("demo/extract/ExtractModule.java")).expect("read module");
        assert!(module.contains("String text"));
        assert!(!module.contains("Object text"));
        assert!(module.contains("LumeUnit value"));
        assert!(module.contains("new Result.Ok<>(value"));

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_structured_java_for_core_option_result_and_either() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir
            .parent()
            .and_then(|crates_dir| crates_dir.parent())
            .and_then(|rust_dir| rust_dir.parent())
            .expect("repo root");

        for (source_name, expected_lines) in [
            (
                "Option",
                vec![
                    "switch (__match1)",
                    "case Some<?> __case",
                    "case None<?> __case",
                    "default <X> Option<X> map(Function<T, X> f)",
                    "default <X> Option<X> flatMap(Function<T, Option<X>> f)",
                    "default LumeIterator<T> iterator()",
                    "return None.instance();",
                ],
            ),
            (
                "Result",
                vec![
                    "switch (__match1)",
                    "case Ok<?, ?> __case",
                    "case Err<?, ?> __case",
                    "default <X> Result<X, E> map(Function<T, X> f)",
                    "default <X> Result<X, E> flatMap(Function<T, Result<X, E>> f)",
                    "default E expectErr()",
                ],
            ),
            (
                "Either",
                vec![
                    "switch (__match1)",
                    "case Left<?, ?> __case",
                    "case Right<?, ?> __case",
                    "default <X> Either<L, X> map(Function<R, X> f)",
                    "default <X> Either<L, X> flatMap(Function<R, Either<L, X>> f)",
                    "default L merge()",
                    "return ((R) __case",
                    "return ((L) ((Object) ((R) __case",
                ],
            ),
        ] {
            let temp = temp_path(&format!("lume-java-core-{}", source_name.to_lowercase()));
            let source = repo_root.join(format!(
                "lume/core/src/main/lume/lume/core/{source_name}.lum"
            ));
            let out = temp.join("out");
            fs::create_dir_all(&temp).expect("create temp dir");

            let result =
                generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

            assert!(result.diagnostics.is_empty());
            let generated = fs::read_to_string(out.join(format!("lume/core/{source_name}.java")))
                .expect("read generated core enum");
            assert!(!generated.contains("__block"));
            assert!(!generated.contains("while (true)"));
            assert!(!generated.contains("variantField"));
            for expected in expected_lines {
                assert!(
                    generated.contains(expected),
                    "generated {source_name}.java did not contain {expected:?}\n{generated}"
                );
            }

            let _ = fs::remove_dir_all(temp);
        }
    }

    #[test]
    fn does_not_write_java_when_lume_has_diagnostics() {
        let temp = temp_path("lume-java-invalid");
        let source = temp.join("broken.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(&source, "fn main() { missing() }").expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(!result.diagnostics.is_empty());
        assert!(result.written_files.is_empty());
        assert!(!out.exists());

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn resolves_java_type_imports_for_generation() {
        let temp = temp_path("lume-java-imports");
        let source = temp.join("external.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/external

use java/time/Instant
use java/time/{Duration as JDuration}

class Event {
    at Instant
    duration JDuration
}

fn main() -> Unit {
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty());
        let event = fs::read_to_string(out.join("demo/external/Event.java")).expect("read event");
        assert!(event.contains("import java.time.Duration;"));
        assert!(event.contains("import java.time.Instant;"));
        assert!(event.contains("Instant at;"));
        assert!(event.contains("Duration duration;"));
        assert!(event.contains("Event(Instant at, Duration duration)"));
        assert!(!out.join("demo/external/Instant.java").exists());
        assert!(!out.join("demo/external/JDuration.java").exists());

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn resolves_java_overload_from_nested_call_return_type() {
        let temp = temp_path("lume-java-overload-nested-call");
        let source = temp.join("string_builder.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/builder

use java/lang/StringBuilder

fn text() -> Str = "value"

fn main() -> Unit {
    builder StringBuilder = StringBuilder()
    builder.append(text())
    println(builder.toStr())
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let module =
            fs::read_to_string(out.join("demo/builder/BuilderModule.java")).expect("read module");
        assert!(module.contains("builder.append(text());"));
        assert!(!module.contains("__block"));

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn validates_and_compiles_third_party_jar_imports() {
        if !command_available("javac")
            || !command_available("java")
            || !command_available("jar")
            || !command_available("javap")
        {
            eprintln!("skipping Java jar import test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-jar-import");
        let source = temp.join("jar_import.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        let jar = create_widget_jar(&temp);
        fs::write(
            &source,
            r#"
module demo/jaruse

use java/util/ArrayList
use third/party/{Widget, GenericBox}

class Holder {
    widget Widget
    generic GenericBox[Str]
    list ArrayList[Str]
}

fn main() -> Unit {
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(
            &source,
            JavaBackendOptions::new(&out).with_classpath_entry(&jar),
        )
        .expect("generate java");

        assert!(result.diagnostics.is_empty());
        let holder = fs::read_to_string(out.join("demo/jaruse/Holder.java")).expect("read holder");
        assert!(holder.contains("import third.party.Widget;"));
        assert!(holder.contains("import third.party.GenericBox;"));
        assert!(holder.contains("import java.util.ArrayList;"));
        assert!(holder.contains("Widget widget;"));
        assert!(holder.contains("GenericBox<String> generic;"));
        assert!(holder.contains("ArrayList<String> list;"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac")
                .arg("-cp")
                .arg(&jar)
                .arg("-d")
                .arg(&classes)
                .args(&sources),
            "javac",
        );

        let runtime_classpath =
            env::join_paths([classes.as_path(), jar.as_path()]).expect("join runtime classpath");
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(runtime_classpath)
                .arg("demo.jaruse.JaruseMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            ""
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn validates_java_constructor_and_method_signatures_from_jar() {
        if !command_available("javac")
            || !command_available("java")
            || !command_available("jar")
            || !command_available("javap")
        {
            eprintln!("skipping Java signature test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-signatures");
        let source = temp.join("java_signatures.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        let jar = create_widget_jar(&temp);
        fs::write(
            &source,
            r#"
module demo/javasigs

use third/party/{Widget, GenericBox}

fn main() -> Unit {
    widget Widget = Widget("Ada", 7)
    label Str = widget.label()
    count Int = widget.count()
    made Widget = Widget.create("Bob")
    boxed GenericBox[Str] = GenericBox("hello")
    boxedValue Str = boxed.value()
    println(label)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(
            &source,
            JavaBackendOptions::new(&out).with_classpath_entry(&jar),
        )
        .expect("generate java");

        assert!(result.diagnostics.is_empty());
        let module =
            fs::read_to_string(out.join("demo/javasigs/JavasigsModule.java")).expect("read module");
        assert!(module.contains("import third.party.Widget;"));
        assert!(module.contains("new Widget(\"Ada\", 7L)"));
        assert!(module.contains(".label()"));
        assert!(module.contains(".count()"));
        assert!(module.contains("Widget.create(\"Bob\")"));
        assert!(module.contains("new GenericBox<>(\"hello\")"));
        assert!(!out.join("demo/javasigs/Widget.java").exists());
        assert!(!out.join("demo/javasigs/GenericBox.java").exists());

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac")
                .arg("-cp")
                .arg(&jar)
                .arg("-d")
                .arg(&classes)
                .args(&sources),
            "javac",
        );

        let runtime_classpath =
            env::join_paths([classes.as_path(), jar.as_path()]).expect("join runtime classpath");
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(runtime_classpath)
                .arg("demo.javasigs.JavasigsMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "Ada\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn packs_external_lume_vararg_calls_from_jar() {
        if !command_available("javac") || !command_available("jar") || !command_available("javap") {
            eprintln!("skipping external Lume vararg test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-external-vararg");
        let lib_source = temp.join("lib.lum");
        let app_source = temp.join("app.lum");
        let lib_out = temp.join("lib-out");
        let lib_classes = temp.join("lib-classes");
        let app_out = temp.join("app-out");
        let app_classes = temp.join("app-classes");
        let jar = temp.join("lume-lib.jar");
        fs::create_dir_all(&temp).expect("create temp dir");

        fs::write(
            &lib_source,
            r#"
module demo/lib

public interface Binder {
    fn queryRow(sql Str, values [Any] vararg) -> Int
}
"#,
        )
        .expect("write lib source");

        let generated_lib = generate_java_path(&lib_source, JavaBackendOptions::new(&lib_out))
            .expect("generate lib");
        assert!(generated_lib.diagnostics.is_empty());
        let mut lib_sources = core_runtime_sources();
        collect_java_sources(&lib_out, &mut lib_sources).expect("collect lib java");
        fs::create_dir_all(&lib_classes).expect("create lib classes dir");
        run_checked(
            Command::new("javac")
                .arg("-d")
                .arg(&lib_classes)
                .args(&lib_sources),
            "javac",
        );
        run_checked(
            Command::new("jar")
                .arg("cf")
                .arg(&jar)
                .arg("-C")
                .arg(&lib_classes)
                .arg("."),
            "jar",
        );

        fs::write(
            &app_source,
            r#"
module demo/app

use demo/lib/{Binder}

class Client {
    binder Binder

    fn run(sub Str) -> Int {
        this.binder.queryRow("select ?", sub)
    }
}

"#,
        )
        .expect("write app source");

        let generated_app = generate_java_path(
            &app_source,
            JavaBackendOptions::new(&app_out).with_classpath_entry(&jar),
        )
        .expect("generate app");
        assert!(generated_app.diagnostics.is_empty());
        let client = fs::read_to_string(app_out.join("demo/app/Client.java")).expect("read client");
        assert!(client.contains("queryRow(\"select ?\", LumeVector.of(sub"));
        assert!(!client.contains("((LumeVector<Object>) ((Object) sub"));

        let mut app_sources = core_runtime_sources();
        collect_java_sources(&app_out, &mut app_sources).expect("collect app java");
        fs::create_dir_all(&app_classes).expect("create app classes dir");
        run_checked(
            Command::new("javac")
                .arg("-cp")
                .arg(&jar)
                .arg("-d")
                .arg(&app_classes)
                .args(&app_sources),
            "javac",
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn validates_java_inherited_interface_methods_from_jar() {
        if !command_available("javac")
            || !command_available("java")
            || !command_available("jar")
            || !command_available("javap")
        {
            eprintln!("skipping Java inherited method test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-inherited-methods");
        let source = temp.join("java_inherited_methods.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        let jar = create_router_jar(&temp);
        fs::write(
            &source,
            r#"
module demo/javainherit

use third/party/Router

fn main() -> Unit {
    router Router = Router()
    again Router = router.ping()
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(
            &source,
            JavaBackendOptions::new(&out).with_classpath_entry(&jar),
        )
        .expect("generate java");

        assert!(result.diagnostics.is_empty());
        let module = fs::read_to_string(out.join("demo/javainherit/JavainheritModule.java"))
            .expect("read module");
        assert!(module.contains(".ping()"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac")
                .arg("-cp")
                .arg(&jar)
                .arg("-d")
                .arg(&classes)
                .args(&sources),
            "javac",
        );

        let runtime_classpath =
            env::join_paths([classes.as_path(), jar.as_path()]).expect("join runtime classpath");
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(runtime_classpath)
                .arg("demo.javainherit.JavainheritMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            ""
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn rejects_java_constructor_signature_mismatch_from_jar() {
        if !command_available("javac") || !command_available("jar") || !command_available("javap") {
            eprintln!("skipping Java signature mismatch test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-signature-mismatch");
        let source = temp.join("java_signature_mismatch.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        let jar = create_widget_jar(&temp);
        fs::write(
            &source,
            r#"
module demo/javamismatch

use third/party/Widget

fn main() -> Unit {
    widget Widget = Widget(5, "bad")
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(
            &source,
            JavaBackendOptions::new(&out).with_classpath_entry(&jar),
        )
        .expect("generate java");

        assert!(result.written_files.is_empty());
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.diagnostic.code == "no_matching_overload"
                    || diag.diagnostic.code == "invalid_argument_type"),
            "expected constructor mismatch diagnostic, got {:#?}",
            result.diagnostics
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn java_stub_overlay_uses_normal_member_type_checking() {
        if !command_available("javac") || !command_available("jar") || !command_available("javap") {
            eprintln!("skipping Java stub checking test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-stub-checking");
        fs::create_dir_all(&temp).expect("create temp dir");
        let jar = create_widget_jar(&temp);
        for (name, statement, expected_codes) in [
            (
                "instance",
                "widget.count(1)",
                &["no_matching_overload", "invalid_argument_count"][..],
            ),
            (
                "static",
                "Widget.create(1)",
                &["no_matching_overload", "invalid_argument_type"][..],
            ),
            (
                "generic",
                "value Int = boxed.value()",
                &["invalid_binding_type"][..],
            ),
        ] {
            let source = temp.join(format!("{name}.lum"));
            let out = temp.join(format!("{name}-out"));
            fs::write(
                &source,
                format!(
                    r#"
module demo/stubchecking
use third/party/{{Widget, GenericBox}}
fn main() -> Unit {{
    widget Widget = Widget("Ada", 7)
    boxed GenericBox[Str] = GenericBox("hello")
    {statement}
}}
"#
                ),
            )
            .expect("write source");

            let result = generate_java_path(
                &source,
                JavaBackendOptions::new(&out).with_classpath_entry(&jar),
            )
            .expect("check Java stub overlay");
            assert!(result.written_files.is_empty(), "{name}");
            assert!(!out.exists(), "{name}");
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diagnostic| { expected_codes.contains(&diagnostic.diagnostic.code) }),
                "{name}: {:#?}",
                result.diagnostics
            );
        }
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn rejects_missing_java_method_from_jar() {
        if !command_available("javac") || !command_available("jar") || !command_available("javap") {
            eprintln!("skipping Java missing method test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-missing-method");
        let source = temp.join("java_missing_method.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        let jar = create_widget_jar(&temp);
        fs::write(
            &source,
            r#"
module demo/javamissingmethod

use third/party/Widget

fn main() -> Unit {
    widget Widget = Widget("Ada", 7)
    widget.nope()
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(
            &source,
            JavaBackendOptions::new(&out).with_classpath_entry(&jar),
        )
        .expect("generate java");

        assert!(result.written_files.is_empty());
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.diagnostic.code == "unknown_member"),
            "expected missing Java method diagnostic, got {:#?}",
            result.diagnostics
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn reports_missing_java_class_from_classpath() {
        if !command_available("javap") || !command_available("javac") || !command_available("jar") {
            eprintln!("skipping missing Java class test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-missing-class");
        let source = temp.join("missing_import.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        let jar = create_widget_jar(&temp);
        fs::write(
            &source,
            r#"
module demo/missing

use third/party/Missing

class Holder {
    missing Missing
}

fn main() -> Unit {
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(
            &source,
            JavaBackendOptions::new(&out).with_classpath_entry(&jar),
        )
        .expect("generate java");

        assert!(result.written_files.is_empty());
        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(result.diagnostics[0].diagnostic.code, "missing_java_class");
        assert!(
            result.diagnostics[0]
                .diagnostic
                .message
                .contains("third.party.Missing")
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_runtime_type_narrowing() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java type-narrowing test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-type-narrowing");
        let source = temp.join("type_narrowing.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/typenarrowing

class Worker {
    name Str

    fn label() -> Str = this.name
}

fn workerLabel(value Any) -> Str {
    if value is not Worker {
        return "other"
    }
    value.label()
}

fn directWorkerLabel(value Any) -> Str {
    if value is Worker {
        return value.label()
    }
    "other"
}

fn main() -> Unit {
    println(workerLabel(Worker("Ada")))
    println(workerLabel("text"))
    println(directWorkerLabel(Worker("Bob")))
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/typenarrowing/TypenarrowingModule.java"))
            .expect("read module");
        assert!(module.contains("instanceof Worker"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.typenarrowing.TypenarrowingMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "Ada\nother\nBob\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_named_record_patterns() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java record-pattern test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-record-patterns");
        let source = temp.join("record_patterns.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/recordpatterns

shape Location {
    city Str
}

class User {
    name Str
    location Location
    age Int
}

object Ready {}

type ReviewState =
    class Approved { label Str = "approved" }
    | class Rejected { label Str = "rejected" }

type Payload =
    class Item { value Int }
    | object Empty {}

fn describe(value Any) -> Str = match value {
    case User {
        location as home
        age: 18
        name
    } as user => name + " " + home.city + " " + user.name
    case _ => "other"
}

fn describeSingleton(value Any) -> Str = match value {
    case Ready => "ready"
    case _ as other => "other " + other.toStr()
}

fn describeReview(value ReviewState) -> Str = match value {
    case Approved { label } => label
    case Rejected { label } => label
}

fn describeMaybe(value Option[Int]) -> Str = match value {
    case Some { value as item } as some => some.value.toStr() + " " + item.toStr()
    case None => "none"
}

fn describeNoneAlias(value Option[Int]) -> Str = match value {
    case Some { value: _ } => "error"
    case None as none => none.toStr()
}

fn describePayload(value Payload) -> Str = match value {
    case Payload.Item { value as item } as whole => whole.value.toStr() + " " + item.toStr()
    case Payload.Empty => "empty"
}

fn describeList(values [Int]) -> Str = match values {
    case [first, second, ...rest] as list =>
        first.toStr() + " " + second.toStr() + " " + rest.size.toStr() + " " + list.size.toStr()
    case _ => "short"
}

fn describeArray(values Array[Int]) -> Str = match values {
    case [first, second, ...rest] =>
        "array " + first + " " + second + " " + rest.size + " " + values[2]
    case _ => "short"
}

fn leadingPair(values [Int]) -> Int {
    let [first, second, ...] = values else return -1
    first + second
}

fn leadingArrayPair(values Array[Int]) -> Int {
    let [first, second, ...] = values else return -1
    first + second
}

fn arrayTail(values Array[Int]) -> [Int] {
    let [_, ...rest] = values else return []
    rest.add(99)
    rest
}

fn main() -> Unit {
    println(describe(User { name: "Ada", location: Location { city: "Tampa" }, age: 18 }))
    println(describe(User { name: "Bob", location: Location { city: "Miami" }, age: 19 }))
    println(describe("not a user"))
    println(describeReview(ReviewState.Approved { label: "approved" }))
    println(describeSingleton(Ready))
    println(describeMaybe(Some(5)))
    println(describeNoneAlias(None))
    println(describePayload(Payload.Item(7)))
    println(describeList([10, 20, 30, 40]))
    println(describeArray(Array.fill(4, 10)))
    println(leadingPair([10, 20, 30]))
    println(leadingPair([10]))
    println(leadingArrayPair(Array.fill(3, 10)))
    println(leadingArrayPair(Array.fill(1, 10)))
    tail = arrayTail(Array.fill(3, 10))
    println(tail.size, tail[0], tail[2])
}
"#,
        )
        .expect("write source");

        let bundled =
            build_backend_bundle_with_load_options(&source, &ModuleLoadOptions::default())
                .expect("build backend bundle");
        assert!(bundled.diagnostics.is_empty(), "{:#?}", bundled.diagnostics);
        let ir = &bundled.bundle.expect("backend bundle").ir;
        let describe_payload = ir
            .functions
            .iter()
            .find(|function| function.name == "describePayload")
            .expect("describePayload function");
        let whole = describe_payload
            .locals
            .iter()
            .find(|local| local.name == "whole")
            .expect("whole alias local");
        assert_eq!(
            whole.ty,
            crate::ir::Type::Named {
                name: "Payload::Item".to_string(),
                args: Vec::new(),
            }
        );

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let module = fs::read_to_string(out.join("demo/recordpatterns/RecordpatternsModule.java"))
            .expect("read module");
        assert!(module.contains("case User __case"));
        assert!(module.contains(" when "));
        assert!(module.contains("LumeRuntime.listLen"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.recordpatterns.RecordpatternsMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "Ada Tampa Ada\nother\nother\napproved\nready\n5 5\nNone\n7 7\n10 20 2 4\narray 10 10 2 10\n30\n-1\n20\n-1\n3 10 99\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_semantic_equality_and_reference_ids() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java equality test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-equality");
        let source = temp.join("equality.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/equality

class Box with Eq[Box] {
    value Int

    fn equals(other Box) -> Bool = this.value == other.value
}

fn main() -> Unit {
    first = Box(1)
    alias = first
    separate = Box(1)
    different = Box(2)

    println(first == alias)
    println(first == separate)
    println(first != different)
    println(first.referenceId == alias.referenceId)
    println(first.referenceId == separate.referenceId)

    visited Set[ReferenceId] = Set()
    visited.add(first.referenceId)
    println(visited.contains(alias.referenceId))
    println(visited.contains(separate.referenceId))
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let module =
            fs::read_to_string(out.join("demo/equality/EqualityModule.java")).expect("read module");
        assert!(!module.contains("LumeRuntime.strictEquals"));
        assert!(module.contains("LumeRuntime.referenceIdOf"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.equality.EqualityMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "true\ntrue\ntrue\ntrue\nfalse\ntrue\nfalse\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn runs_fn_declarations_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let source = root.join("examples/features/function_declarations.lum");
        let interpreted = run_path(&source, None).expect("run fn declarations");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreted.output, "fn declarations ok\n");
        if !command_available("javac") || !command_available("java") {
            return;
        }
        let temp = temp_path("lume-java-fn-declarations");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:?}",
            generated.diagnostics
        );
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac fn declarations",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("Function_declarationsMain"),
            "java fn declarations",
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            interpreted.output
        );
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn runs_module_aliases_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let source = root.join("examples/features/module_aliases.lum");
        let interpreted = run_path(&source, None).expect("run module aliases");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreted.output, "module aliases ok\n");
        if !command_available("javac") || !command_available("java") {
            return;
        }
        let temp = temp_path("lume-java-module-aliases");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:?}",
            generated.diagnostics
        );
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac module aliases",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("Module_aliasesMain"),
            "java module aliases",
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            interpreted.output
        );
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn runs_generic_transparent_aliases_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let source = root.join("examples/features/generic_type_aliases.lum");
        let interpreted = run_path(&source, None).expect("run generic aliases");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreted.output, "generic aliases ok\n");
        if !command_available("javac") || !command_available("java") {
            return;
        }
        let temp = temp_path("lume-java-generic-aliases");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out)).unwrap();
        assert!(
            generated.diagnostics.is_empty(),
            "{:?}",
            generated.diagnostics
        );
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac generic aliases",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("Generic_type_aliasesMain"),
            "java generic aliases",
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            interpreted.output
        );
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_transparent_aliases_and_union_widening() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java union test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-unions");
        let source = temp.join("unions.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/unions

class Cat {
    name Str
}

class Dog {
    name Str
}

class Bird {
    name Str
}

type Companion = Pet
type Pet = Cat | Dog
type Names = [Str]
type Labeler = fn(Str) -> Str
shape Span {
    start Int
    end Int
}

fn describe(value Companion) -> Str = match value {
    case Cat { name } => "cat " + name
    case Dog { name } => "dog " + name
}

fn widen(value Pet) -> Bird | Dog | Cat = value

fn view() -> { name Str } = { name: "Milo" }
fn copyView(value { name Str }) -> { name Str } = value

fn main() -> Unit {
    pet Companion = Cat("Milo")
    reordered Dog | Cat = pet
    widened Bird | Dog | Cat = reordered
    names Names = ["Milo"]
    label Labeler = value => "name " + value
    span Span = Span(10, 30)
    println(describe(reordered))
    println(label(names[0]))
    println(match widened {
        case Cat { name } => name
        case Dog { name } => name
        case Bird { name } => name
    })
    println(copyView(view()).name)
    println(span.end - span.start)
    println("alice".compareTo("bob") < 0)
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let module = fs::read_to_string(out.join("demo/unions/UnionsModule.java"))
            .expect("read generated module");
        assert!(module.contains("static String describe(Object"));
        assert!(module.contains("static Object widen(Object"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.unions.UnionsMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "cat Milo\nname Milo\nMilo\nMilo\n20\ntrue\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_declared_union_variants() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java declared-union test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-declared-union");
        let source = temp.join("declared_union.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/declared_union

type Outcome =
    class Success { value Str }
    | shape Failure { message Str }
    | object Cancelled {}

ext Outcome {
    fn result() -> Str = match this {
        case Success { value } => value
        case Failure { message } => "Failed: " + message
        case Cancelled => "Cancelled"
    }
}

fn main() -> Unit {
    success Outcome = Success { value: "Great" }
    failure Outcome = Failure { message: "nope" }
    cancelled Outcome = Cancelled
    println(success.result())
    println(failure.result())
    println(cancelled.result())
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let union = fs::read_to_string(out.join("demo/declared_union/Outcome.java"))
            .expect("read generated union");
        assert!(union.contains("final class Success implements Outcome"));
        assert!(union.contains("record Failure(String message) implements Outcome"));
        assert!(union.contains("final class Cancelled implements Outcome"));
        assert!(union.contains("public static Cancelled instance()"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.declared_union.Declared_unionMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "Great\nFailed: nope\nCancelled\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_keeps_constructed_union_alternative_types() {
        if !command_available("javac") || !command_available("java") {
            eprintln!(
                "skipping Java alternative constructor test because javac/java is not available"
            );
            return;
        }

        let temp = temp_path("lume-java-union-alternative-constructors");
        let source = temp.join("alternative_constructors.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/alternative_constructors

type Shape =
    class Rect {
        width Int
        height Int
    }
    | class Circle {
        diameter Int

        radius -> Int = this.diameter / 2
    }
    | object Empty {
        fn label -> Str = "nothing"
    }

type Boxed[T] =
    class Box {
        value T
    }
    | object Missing {}

ext Shape {
    fn kind -> Str = match this {
        case Rect { width: _, height: _ } => "rect"
        case Circle { diameter: _ } => "circle"
        case Empty => "empty"
    }
}

fn describe(value Shape) -> Str = value.kind()

fn pick(flag Bool) -> Shape = if flag then Circle(1) else Rect(1, 2)

fn main {
    circle = Circle(10)
    println(circle.diameter, circle.radius, describe(circle))
    println(Shape.Circle(12).diameter)
    widened Shape = Circle(3)
    println(widened.kind())
    boxed = Box(7)
    println(boxed.value)
    empty = Empty
    println(empty.label())
    figures = [Circle(1), Rect(1, 2)]
    either = if figures.size == 2 then Circle(1) else Rect(1, 2)
    println(figures.size, either.kind(), pick(false).kind())
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let module = fs::read_to_string(
            out.join("demo/alternative_constructors/Alternative_constructorsModule.java"),
        )
        .expect("read generated module");
        assert!(module.contains("Shape.Circle circle = new Shape.Circle(10L);"));
        assert!(module.contains("Shape widened = new Shape.Circle(3L);"));
        assert!(module.contains("Boxed.Box<Long> boxed = new Boxed.Box<>(7L);"));
        assert!(module.contains("LumeVector<Shape> figures"));
        assert!(module.contains("Shape either ="));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.alternative_constructors.Alternative_constructorsMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "10 5 circle\n12\ncircle\n7\nnothing\n2 circle rect\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_union_alternative_members() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java alternative members test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-union-alternative-members");
        let source = temp.join("alternative_members.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/alternative_members

type Shape =
    class Rect {
        width Int
        height Int

        area -> Int = this.width * this.height
    }
    | shape Circle {
        diameter Int

        radius -> Int = this.diameter / 2

        fn fits(limit Int) -> Bool = this.diameter <= limit

        fn describe -> Str = "circle r=" + this.radius.toStr() + " fits10=" + this.fits(10).toStr()
    }
    | object Empty {
        fn label -> Str = "nothing"
    }

type Boxed[T] =
    class Box {
        value T

        fn unwrapOr(fallback T) -> T = this.value
    }
    | object Missing {
        fn unwrapOr(fallback T) -> T = fallback
    }

ext Shape {
    fn kind -> Str = match this {
        case Rect { width: _, height: _ } => "rect"
        case Circle { diameter: _ } => "circle"
        case Empty => "empty"
    }
}

fn describe(value Shape) -> Str = match value {
    case Circle { diameter: _ } as c => c.describe() + " " + c.kind()
    case Rect { width } as r => "rect " + width.toStr() + " area=" + r.area.toStr()
    case Empty as e => e.label()
}

fn main() -> Unit {
    figures [Shape] = [Circle(10), Rect(2, 3), Empty]
    for figure <- figures do println(describe(figure))
    first Shape = Circle(12)
    if first is Circle {
        println(first.diameter, first.radius, first.fits(12), first.kind())
    }
    if first is Rect then println(first.area)
    boxed Boxed[Int] = Box(7)
    if boxed is Box then println(boxed.unwrapOr(0))
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let union = fs::read_to_string(out.join("demo/alternative_members/Shape.java"))
            .expect("read generated union");
        assert!(union.contains("final class Rect implements Shape"));
        assert!(union.contains("record Circle(Long diameter) implements Shape {"));
        assert!(union.contains("public Boolean fits(Long limit)"));
        assert!(union.contains("public String label()"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.alternative_members.Alternative_membersMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "circle r=5 fits10=true circle\nrect 2 area=6\nnothing\n12 6 true circle\n7\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_shapes_define_structural_equals_and_hash_code() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java shape equality test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-shape-value-methods");
        let source = temp.join("shape_value_methods.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/shapevalue

shape Point {
    x Int
    label Str
}

shape ReorderedPoint {
    label Str
    x Int
}

class StableReference with Hashed[StableReference] {
    value Int

    fn equals(other StableReference) -> Bool = this.value == other.value
    fn hash() -> Int = this.value
}

class Account with Eq[Account] {
    id Int

    fn equals(other Account) -> Bool = this.id == other.id
}

interface Identified with Eq[Identified] {
    fn code() -> Int
}

class Ticket with Identified {
    value Int

    fn code() -> Int = this.value
    fn equals(other Identified) -> Bool = this.value == other.code()
}

class AlternateTicket with Identified {
    value Int

    fn code() -> Int = this.value
    fn equals(other Identified) -> Bool = this.value == other.code()
}

shape Box[T] {
    value T
}

shape PrivateTicket with Eq[PrivateTicket] {
    id Int
    private note Str = "hidden"

    fn equals(other PrivateTicket) -> Bool = this.id == other.id
}

shape PrivateHashKey with Hashed[PrivateHashKey] {
    id Int
    note Str
    private marker Int = 0

    fn equals(other PrivateHashKey) -> Bool = this.id == other.id
    fn hash() -> Int = this.id
}

fn main() -> Unit {
    x = 1
    label = "one"
    first = Point { x, label }
    same = Point(1, "one")
    different = Point(2, "two")

    println(first == same)
    println(first == different)

    points [Point: Str] = [first: "found"]
    println(points[same] !)

    reordered = ReorderedPoint("one", 1)
    println(first == reordered)
    println(reordered == first)
    println(first.equals(reordered))
    println(first == reordered)
    println(Point(1, "one") == ReorderedPoint("one", 1))

    println(PrivateTicket(1) == PrivateTicket(1))
    println(PrivateTicket(1) != PrivateTicket(2))
    hashKeys [PrivateHashKey: Str] = []
    hashKeys[PrivateHashKey(7, "left")] := "found"
    println(hashKeys[PrivateHashKey(7, "right")] !)

    println(Account(1) == Account(1))
    println(Account(1) != Account(2))
    left Identified = Ticket(1)
    right Identified = AlternateTicket(1)
    sameClass Identified = Ticket(1)
    println(left == right)
    println(left == right)
    println(left == sameClass)

    id = 3
    account = Account { id }
    widenedAccount Any = Any(account)
    if let recovered Account = widenedAccount {
        println(recovered == account)
    }
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let point = fs::read_to_string(out.join("demo/shapevalue/Point.java"))
            .expect("read generated Point");
        assert!(point.contains("public boolean equals(Object other)"));
        assert!(point.contains("other instanceof Point that"));
        assert!(point.contains("import java.util.Objects;"));
        assert!(point.contains("Objects.equals(this.x, that.x)"));
        assert!(point.contains("Objects.equals(this.label, that.label)"));
        assert!(point.contains("public int hashCode()"));
        assert!(point.contains("Objects.hash(this.label, this.x)"));
        assert!(point.contains("implements Hashed<Point>, LumeTyped"));

        let generic =
            fs::read_to_string(out.join("demo/shapevalue/Box.java")).expect("read generated Box");
        assert!(generic.contains("other instanceof Box<?> that"));
        assert!(!generic.contains("Eq<Box<T>>"));
        assert!(!generic.contains("Hashed<"));

        let private_ticket = fs::read_to_string(out.join("demo/shapevalue/PrivateTicket.java"))
            .expect("read generated PrivateTicket");
        assert!(private_ticket.contains("implements Eq<PrivateTicket>, LumeTyped"));
        assert!(private_ticket.contains("public Boolean equals(PrivateTicket "));
        assert!(private_ticket.contains("return Boolean.TRUE.equals(this.equals(that))"));
        assert!(!private_ticket.contains("Objects.equals(this.note, that.note)"));
        assert!(private_ticket.contains("public int hashCode()"));
        assert!(private_ticket.contains("return 0;"));

        let private_hash_key = fs::read_to_string(out.join("demo/shapevalue/PrivateHashKey.java"))
            .expect("read generated PrivateHashKey");
        assert!(private_hash_key.contains("implements Hashed<PrivateHashKey>, LumeTyped"));
        assert!(private_hash_key.contains("return Boolean.TRUE.equals(this.equals(that))"));
        assert!(!private_hash_key.contains("Objects.equals(this.note, that.note)"));
        assert!(private_hash_key.contains("return Long.hashCode(this.hash())"));
        assert!(!private_hash_key.contains("Objects.hash(this.id, this.marker, this.note)"));

        let reordered = fs::read_to_string(out.join("demo/shapevalue/ReorderedPoint.java"))
            .expect("read generated ReorderedPoint");
        assert!(reordered.contains("Objects.hash(this.label, this.x)"));

        let stable = fs::read_to_string(out.join("demo/shapevalue/StableReference.java"))
            .expect("read generated StableReference");
        assert!(stable.contains("implements Hashed<StableReference>"));
        assert!(stable.contains("public int hashCode()"));
        assert!(stable.contains("return Long.hashCode(this.hash())"));

        let account = fs::read_to_string(out.join("demo/shapevalue/Account.java"))
            .expect("read generated Account");
        assert!(account.contains("implements Eq<Account>, LumeTyped"));
        assert!(account.contains("public Boolean equals(Account "));
        assert!(account.contains("public boolean equals(Object other)"));

        let ticket = fs::read_to_string(out.join("demo/shapevalue/Ticket.java"))
            .expect("read generated Ticket");
        assert!(ticket.contains("public boolean equals(Object other)"));

        let module = fs::read_to_string(out.join("demo/shapevalue/ShapevalueModule.java"))
            .expect("read generated module");
        assert!(module.contains("new Point("));
        assert!(module.contains("new ReorderedPoint("));
        assert!(!module.contains("Any("));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.shapevalue.ShapevalueMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "true\nfalse\nfound\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\nfound\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_pair_and_declared_union_map_keys() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java pair/union hashing test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-pair-union-hashing");
        let source = temp.join("pair_union_hashing.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/pairunionhashing

type LookupKey =
    class Number { value Int }
    | object Default {}

fn main() -> Unit {
    positions [Pair[Int, Int]: Str] = [Pair(10, 20): "start"]
    println(positions[Pair(10, 20)]!)

    number LookupKey = LookupKey.Number(7)
    sameNumber LookupKey = LookupKey.Number(7)
    labels [LookupKey: Str] = [number: "seven"]
    println(labels[sameNumber]!)
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let key = fs::read_to_string(out.join("demo/pairunionhashing/LookupKey.java"))
            .expect("read generated union");
        assert!(key.contains("public boolean equals(Object other)"), "{key}");
        assert!(key.contains("public int hashCode()"), "{key}");
        assert!(key.contains("Objects.hash(this.value)"), "{key}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.pairunionhashing.PairunionhashingMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "start\nseven\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_executable_runs_array_fill_with_char() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java executable test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-array-char");
        let source = temp.join("array_char.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/runarray

fn main() -> Int {
    nul Char = "\0".charAt(0)!
    characters Array[Char] = Array.fill(2, nul)
    0
}
"#,
        )
        .expect("write source");

        let interpreted = run_path(&source, None).expect("run interpreter");
        assert!(interpreted.diagnostics.is_empty());
        let expected = interpreter_stdout(interpreted);

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let module =
            fs::read_to_string(out.join("demo/runarray/RunarrayModule.java")).expect("read module");
        assert!(!module.contains("UnsupportedOperationException"));
        assert!(module.contains("LumeArray.fill(2L"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.runarray.RunarrayMain"),
            "java",
        );
        let actual = String::from_utf8(output.stdout).expect("java stdout utf8");
        assert_eq!(actual, expected);

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_readable_function_bodies() {
        let temp = temp_path("lume-java-bodies");
        let source = temp.join("body.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/body

fn add(left Int, right Int) -> Int {
    result Int = left + right
    result
}

fn choose(flag Bool) -> Int {
    if flag {
        10
    } else {
        20
    }
}

fn main() -> Unit {
    value Int = add(2, 3)
    println(value)
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty());
        let module =
            fs::read_to_string(out.join("demo/body/BodyModule.java")).expect("read module");
        assert!(!module.contains("UnsupportedOperationException"));
        assert!(module.contains("static Long add(Long left, Long right)"));
        assert!(module.contains("Long result = LumeRuntime.addInt(left, right);"));
        assert!(module.contains("return result;"));
        assert!(module.contains("if (flag)"));
        assert!(module.contains("return 10L;"));
        assert!(module.contains("Long value = add(2L, 3L);"));
        assert!(module.contains("LumeRuntime.println(value)"));

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn lowers_tail_if_let_value_inside_lambda_body() {
        let temp = temp_path("lume-java-tail-if-let-lambda");
        let source = temp.join("tail_if_let_lambda.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/tail_if_let_lambda

fn applyMaybe(work fn(Option[Int]) -> Result[Int, Str]) -> Result[Int, Str] {
    work(Some(5))
}

fn main() -> Unit {
    result Result[Int, Str] = applyMaybe((existing Option[Int]) => {
        if let None = existing {
            Ok(0)
        } else {
            Ok(1)
        }
    })
    println("ok")
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty());
        let module =
            fs::read_to_string(out.join("demo/tail_if_let_lambda/Tail_if_let_lambdaModule.java"))
                .expect("read module");
        assert!(!module.contains(
            "return ((lume.core.Result<Object, String>) ((Object) lume.core.LumeUnit.INSTANCE));"
        ));
        assert!(module.contains("new Result.Ok<>(0L)"));
        assert!(module.contains("new Result.Ok<>(1L)"));

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_named_shape_payloads_for_result_cases() {
        let temp = temp_path("lume-java-result-shape-payload");
        let source = temp.join("result_shape.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/result_shape

shape HttpResponse {
    status Int = 200
    body Str
    contentType Str = "application/json"
}

shape HttpError {
    status Int
    body Str
    contentType Str = "application/json"
}

type Status =
    object Pending {}
    | object Complete {}

fn ok() -> Result[HttpResponse, HttpError] =
    Ok({ body: "ok" })

fn err() -> Result[HttpResponse, HttpError] =
    Err({ status: 400, body: "bad" })

fn pending() -> Option[Status] =
    Some(Status.Pending)
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty());
        let module = fs::read_to_string(out.join("demo/result_shape/Result_shapeModule.java"))
            .expect("read module");
        assert!(!module.contains("UnsupportedOperationException"));
        assert!(module.contains("new HttpResponse(200L, \"ok\""));
        assert!(module.contains("new HttpError(400L"));
        assert!(module.contains("new Option.Some<>(Status.Pending.instance())"));
        assert!(module.contains("\"application/json\""));
        assert!(!module.contains("__block"), "{module}");

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_named_object_calls_from_reified_methods() {
        let temp = temp_path("lume-java-object-reified-call");
        let source = temp.join("object_reified.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/object_reified

object Cache {

    fn label(targetType Type[_]) -> Str =
        targetType.name ?? "?"

    fn reifiedLabel[T]() -> Str =
        typeOf[T].name ?? "?"
}


class Reader {

    fn read[T]() -> Str {
        Cache.label(typeOf[T])
    }
}

fn concrete() -> Str = Cache.reifiedLabel[Int]()

"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        let reader =
            fs::read_to_string(out.join("demo/object_reified/Reader.java")).expect("read reader");
        assert!(!reader.contains("UnsupportedOperationException"));
        assert!(reader.contains("Cache.INSTANCE.label"));
        assert!(reader.contains("__type_T"));
        let module = fs::read_to_string(out.join("demo/object_reified/Object_reifiedModule.java"))
            .expect("read module");
        assert!(
            module.contains("Cache.INSTANCE.reifiedLabel(LumeType.primitive(\"Int\"))"),
            "{module}"
        );
        assert!(!reader.contains("__block"), "{reader}");
        assert!(!module.contains("__block"), "{module}");

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_object_field_initializers() {
        let temp = temp_path("lume-java-object-field-init");
        let source = temp.join("object_field_init.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/object_field_init

object Cache {
    private var values Map[Str, Str] = Map()

    fn remember(key Str, value Str) -> Unit {
        updated Map[Str, Str] = this.values.put(key, value)
        this.values := updated
    }
}

"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty());
        let cache =
            fs::read_to_string(out.join("demo/object_field_init/Cache.java")).expect("read cache");
        assert!(!cache.contains("UnsupportedOperationException"));
        assert!(cache.contains("this.values ="));
        assert!(cache.contains("import lume.core.LumeMap;"));

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_core_enum_constructors_and_indirect_calls_in_block_methods() {
        if !command_available("javac") {
            eprintln!("skipping Java callback test because javac is not available");
            return;
        }

        let temp = temp_path("lume-java-callback-blocks");
        let source = temp.join("callbacks.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/callbacks

class Runner {

    fn call(value Int, mapper fn(Int) -> Result[Int, Str]) -> Result[Int, Str] {
        mapped Result[Int, Str] = mapper(value)
        match mapped {
            case Ok { value as item } => Ok(item)
            case Err { error } => Err(error)
        }
    }

    fn maybe(flag Bool) -> Result[Option[Int], Str] {
        if flag {
            Ok(Some(5))
        } else {
            Ok(None)
        }
    }
}

"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty());
        let runner =
            fs::read_to_string(out.join("demo/callbacks/Runner.java")).expect("read runner");
        assert!(!runner.contains("UnsupportedOperationException"));
        assert!(runner.contains("mapper.apply"));
        assert!(runner.contains("new Result.Ok<>"));
        assert!(runner.contains("new Result.Err<>"));
        assert!(runner.contains("new Option.Some<>"));
        assert!(runner.contains("Option.None.instance()"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_lume_positional_constructor_calls() {
        let temp = temp_path("lume-java-lume-constructors");
        let source = temp.join("constructors.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/constructors

class Greeter {
    fn hello() -> Str = "hi"
}

fn main() -> Unit {
    greeter Greeter = Greeter()
    println(greeter.hello())
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty());
        let module = fs::read_to_string(out.join("demo/constructors/ConstructorsModule.java"))
            .expect("read module");
        assert!(!module.contains("UnsupportedOperationException"));
        assert!(module.contains("new Greeter()"));
        assert!(module.contains("Greeter greeter = new Greeter();"));
        assert!(!module.contains("__block"));

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn emits_nested_named_declarations_and_qualified_object_access() {
        let temp = temp_path("lume-java-nested-declarations");
        let source = temp.join("nested_declarations.lum");
        let out = temp.join("out");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/nested

class Namespace {
    shape Point { x Int }
    class Worker { name Str }
    interface Reader { fn read() -> Str }
    object Defaults { prefix Str = "worker:" }
    annotation Label { value Str }
    type Name = Str
    type Outcome =
        class Present { value Name }
        | object Missing {}

    fn worker(name Str) -> Worker = Worker(name)
    fn outcome(name Name) -> Outcome = Outcome.Present(name)
}

class TextReader with Namespace.Reader {
    fn read() -> Str = "!"
}

@Namespace.Label { value: "entry" }
fn run() -> Str {
    namespace = Namespace()
    worker Namespace.Worker = namespace.worker("Ada")
    point Namespace.Point = Namespace.Point(7)
    outcome Namespace.Outcome = namespace.outcome("ok")
    text = match outcome {
        case Present { value } => value
        case Missing => "missing"
    }
    return Namespace.Defaults.prefix + worker.name + point.x.toStr() + text + TextReader().read()
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");

        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let module =
            fs::read_to_string(out.join("demo/nested/NestedModule.java")).expect("read module");
        assert!(module.contains("NamespaceDefaults.INSTANCE.prefix"));
        assert!(out.join("demo/nested/NamespacePoint.java").exists());
        assert!(out.join("demo/nested/NamespaceWorker.java").exists());
        assert!(out.join("demo/nested/NamespaceReader.java").exists());
        assert!(out.join("demo/nested/NamespaceLabel.java").exists());
        assert!(out.join("demo/nested/NamespaceOutcome.java").exists());

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn native_reflection_varargs_keep_java_calling_convention() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java reflection vararg test because javac/java is unavailable");
            return;
        }
        let temp = temp_path("lume-java-reflection-varargs");
        let source = temp.join("reflection_varargs.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/reflectionvarargs
public shape Pair {
    left Int
    right Int
}
public class Counter {
    base Int
    fn sum(extra Int) -> Int = this.base + extra
}
fn main() -> Unit {
    pairType = typeOf[Pair].asShape()!
    pair Pair = pairType.construct(2, 3)!
    println(pair.left + pair.right)
    counter Counter = Counter(2)
    method = typeOf[Counter].asClass()!.method("sum")!
    println(method.call(counter, 3)!)
}
"#,
        )
        .expect("write source");
        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let module =
            fs::read_to_string(out.join("demo/reflectionvarargs/ReflectionvarargsModule.java"))
                .expect("read module");
        assert!(module.contains(".construct(2L, 3L)"), "{module}");
        assert!(module.contains(".call(counter, 3L)"), "{module}");
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated Java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.reflectionvarargs.ReflectionvarargsMain"),
            "java",
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "5\n5\n");
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_exposes_lume_type_descriptors() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java metadata test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-metadata");
        let source = temp.join("metadata.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/metadata

annotation Route {
    path Str
}

@Route { path: "/users" }
class User {
    name Str
    age Int
}

type Status =
    object Pending {}
    | class Done { label Str }

fn main() -> Unit {
    user User = User("Ada", 42)

    declared Type[User] = typeOf[User]
    actual Type[User] = user.runtimeType

    println(declared.name !)
    println(actual.qualifiedName !)
    println(declared.kind)

    classType ClassType[User] = declared.asClass() !
    fields [Field] = classType.fields
    println(fields.size)

    nameField Field = fields.at(0) !
    ageField Field = fields.at(1) !

    println(nameField.name)
    println(nameField.fieldType.name !)
    println(ageField.name)
    println(ageField.fieldType.name !)

    unionType UnionType[Status] = typeOf[Status].asUnion() !
    println(unionType.name !)
    println(unionType.kind)
    println((unionType.alternative("Pending") !).name)
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(generated.diagnostics.is_empty());

        let user = fs::read_to_string(out.join("demo/metadata/User.java")).expect("read user");
        assert!(user.contains("static final LumeType TYPE"));
        assert!(user.contains("LumeField.of(\"name\""));
        assert!(user.contains("LumeAnnotationField.of(\"path\", \"/users\")"));

        let module =
            fs::read_to_string(out.join("demo/metadata/MetadataModule.java")).expect("read module");
        assert!(!module.contains("UnsupportedOperationException"));
        assert!(module.contains("= User.TYPE;"));
        assert!(module.contains("LumeRuntime.runtimeTypeOf(user"));
        assert!(!module.contains("__block"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.metadata.MetadataMain"),
            "java",
        );
        let actual = String::from_utf8(output.stdout).expect("java stdout utf8");
        assert_eq!(
            actual,
            "User\ndemo.metadata.User\nClass\n2\nname\nStr\nage\nInt\nStatus\nUnion\nPending\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_explicit_and_contextual_generic_construction() {
        if !command_available("javac") || !command_available("java") {
            eprintln!(
                "skipping Java generic construction test because javac/java is not available"
            );
            return;
        }

        let temp = temp_path("lume-java-generic-construction");
        let source = temp.join("generic_construction.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/genericconstruct

class Box[T] {
    value T

    new(value T) {
        this.value = value
    }
}

fn main() -> Unit {
    set Set[Str] = new()
    map Map[Str, Int] = Map[Str, Int]()
    inferred = Box("hello")
    contextual Box[Str] = new("world")

    println(set.isEmpty, set.nonEmpty)
    println(map.isEmpty, map.nonEmpty)
    set.add("Ada")
    set.addAll(["Ada", "Lin"])
    copy Set[Str] = Set()
    copy.addAll(set)
    maybe Str? = ^"Sam"
    copy.addAll(maybe)
    map["one"] := 1
    println(set.isEmpty, set.nonEmpty, set.size, copy.size, map.isEmpty, map.nonEmpty, map.size, inferred.value, contextual.value)
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let module =
            fs::read_to_string(out.join("demo/genericconstruct/GenericconstructModule.java"))
                .expect("read module");
        assert!(module.contains("LumeSet<String> set = LumeSet.empty()"));
        assert!(module.contains("LumeMap<String, Long> map = LumeMap.empty()"));
        assert!(module.contains("Box<String> inferred = new Box<>(new LumeType[] { LumeType.primitive(\"Str\") }, \"hello\")"), "{module}");
        assert!(module.contains("Box<String> contextual = new Box<>(new LumeType[] { LumeType.primitive(\"Str\") }, \"world\")"), "{module}");

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.genericconstruct.GenericconstructMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "true false\ntrue false\nfalse true 2 3 false true 1 hello world\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_collection_flat_map_accepts_any_iterable_result() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java collection flatMap test because javac/java is unavailable");
            return;
        }

        let temp = temp_path("lume-java-collection-flat-map-iterable");
        let source = temp.join("collection_flat_map.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/collectionflatmap

fn main() -> Unit {
    vector [Int] = [1, 2].flatMap(value => Some(value))
    setSource Set[Int] = Set()
    setSource.add(1)
    setSource.add(2)
    set Set[Int] = setSource.flatMap(value => [value, value + 10])
    map [Str: Int] = ["one": 1, "two": 2]
    mapped [Int] = map.flatMap((key, value) => Some(value))
    linked LinkedList[Int] = LinkedList(1, 2).flatMap(value => [value, value + 10])

    println(vector.makeStr(","))
    println(set.makeStr(","))
    println(mapped.makeStr(","))
    println(linked.makeStr(","))
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.collectionflatmap.CollectionflatmapMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "1,2\n1,11,2,12\n1,2\n1,11,2,12\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_contextual_shape_projection_inside_generic_map() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java shape projection test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-contextual-shape-projection");
        let source = temp.join("shape_projection.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/shapeprojection

shape StoredRollup {
    total Int
    label Str
    internalId Int
}

shape Rollup {
    total Int
    label Str
}

fn source() -> StoredRollup? = Some(StoredRollup {
    total: 7
    label: "week"
    internalId: 99
})

fn named() -> Rollup? = source().map(r => Rollup { ...r })
fn bareFields() -> Rollup? = source().map(r => { ...r })
fn implicitShape() -> Rollup? = source().map(r => { ...r })
fn contextualNew() -> Rollup? = source().map(r => { ...r })
fn namedMembers() -> Rollup? = source().map(r => Rollup { total: r.total, label: r.label })
fn bareFieldMembers() -> Rollup? = source().map(r => { total: r.total, label: r.label })
fn contextualNewMembers() -> Rollup? = source().map(r => { total: r.total, label: r.label })

fn main() -> Unit {
    println(named()!.total)
    println(bareFields()!.total)
    println(implicitShape()!.total)
    println(contextualNew()!.total)
    println(namedMembers()!.total)
    println(bareFieldMembers()!.total)
    println(contextualNewMembers()!.total)
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );
        let module =
            fs::read_to_string(out.join("demo/shapeprojection/ShapeprojectionModule.java"))
                .expect("read module");
        assert_eq!(module.matches("new Rollup(").count(), 7);

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.shapeprojection.ShapeprojectionMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "7\n7\n7\n7\n7\n7\n7\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_materializes_explicit_shape_projection() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java shape-projection test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-shape-projection-copy");
        let source = temp.join("shape_projection_copy.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/shapeprojectioncopy

shape Point {
    x Int
    y Int
}

shape Point3D {
    x Int
    y Int
    z Int
}

shape WiderItems {
    x Int
    items [Int]
    z Int
}

shape Items {
    x Int
    items [Int]
}

shape Small {
    x Int
}

shape Full {
    x Int
    y Int = 42
}

shape X {
    x Int
}

shape Position {
    y Int
    x Int
}

shape Label {
    label Str
}

fn view(point Point) -> Point = point
fn project(value Point3D | Label) -> Point | Label = match value {
    case Point3D { x, y } => Point { x, y }
    case label Label => label
}

fn main() -> Unit {
    first3d = Point3D(1, 2, 3)
    second3d = Point3D(1, 2, 99)
    first Point = view(Point { ...first3d })
    second Point = { ...second3d }
    concrete = Point(1, 2)

    println(first == second)
    println(first == second)
    println(first == concrete)
    println(first == concrete)
    println(first.runtimeType.name !)
    match first {
        case Point3D { z } => println(z)
        case _ => println("missing")
    }
    if first is Point3D {
        println(first.z)
    }

    values [Point: Str] = []
    values[Point { ...first3d }] := "first"
    values[Point { ...second3d }] := "second"
    println(values.size, values[Point { ...first3d }]!)

    points Set[Point] = Set()
    points.add(Point { ...first3d })
    points.add(Point { ...second3d })
    println(points.size)
    println(values.contains(Point { ...first3d }))

    projected Point = Point { ...first }
    contextual Point = { ...first }
    forced Point = { ...first }
    updated Point = { ...first, x: 4 }
    println(projected == concrete)
    println(contextual == concrete)
    println(forced == concrete)
    println(updated == Point(4, 2))

    wider = WiderItems(1, [1], 3)
    items Items = { ...wider }
    wider.items.add(2)
    println(items.items.size)

    source = Small(7)
    full Full = Full { ...source }
    println(full.x, full.y)

    unique Point | Label = Point { ...first3d }
    exact Point | X = Position(4, 5)
    dynamic = project(first3d)
    match unique {
        case Point { x, y } => println("unique", x, y)
        case Label { label } => println(label)
    }
    match exact {
        case Point { x, y } => println("exact", x, y)
        case X { x } => println("x", x)
    }
    match dynamic {
        case Point { x, y } => println("dynamic", x, y)
        case Label { label } => println(label)
    }
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.shapeprojectioncopy.ShapeprojectioncopyMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "true\ntrue\ntrue\ntrue\nPoint\nmissing\n1 second\n1\ntrue\ntrue\ntrue\ntrue\ntrue\n2\n7 42\nunique 1 2\nexact 5 4\ndynamic 1 2\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_compiles_generic_list_adds() {
        if !command_available("javac") {
            eprintln!("skipping Java generic list add test because javac is not available");
            return;
        }

        let temp = temp_path("lume-java-generic-list-add");
        let source = temp.join("generic_list_add.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/genericadd

fn mapItems[T](items [T], mapper fn(T) -> T) -> [T] {
    out [T] = []

    for item <- items {
        out.add(mapper(item))
    }

    out
}

fn main() -> Unit {
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(generated.diagnostics.is_empty());

        let module = fs::read_to_string(out.join("demo/genericadd/GenericaddModule.java"))
            .expect("read module");
        assert!(module.contains("LumeVector<T> out"));
        assert!(module.contains(".add(mapper.apply(item"));
        assert!(!module.contains("__block"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_canonical_vector_operations() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java vector vocabulary test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-vector-vocabulary");
        let source = temp.join("vector_vocabulary.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/vectorvocabulary

fn main() -> Unit {
    values = Vector(3, 1, 2)
    mapped = values.map(value => value * 10)
    filtered = values.filter(value => value > 1)
    folded = values.fold(0, (sum, value) => sum + value)
    reduced = values.reduce((left, right) => left + right)
    returned = values.sort((left, right) => left - right)

    println(
        values.first!,
        returned.first!,
        mapped.first!,
        filtered.first!,
        folded,
        reduced!,
        values.indexOf(2)!,
        values.indexOf(9).isEmpty
    )
}
"#,
        )
        .expect("write source");

        let result = generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.vectorvocabulary.VectorvocabularyMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "1 1 30 3 6 6 1 true\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_indexed_callable_invocation() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java indexed callable test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-indexed-callable");
        let source = temp.join("indexed_callable.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/indexedcall

class User {}

class HandlerService {
    stored [fn() -> Int]

    handlers -> [fn() -> Int] = stored

    fn echo[T](value T) -> T = value
}

fn metadata[T]() -> Type[T] = typeOf[T]

fn main() -> Unit {
    handlers [fn() -> Int] = [() => 26]
    index = 0
    service = HandlerService(handlers)

    println(metadata[User]().name!)
    println(handlers[0]())
    println(handlers[index]())
    println(service.handlers[index]())
    println(service.echo[Int](27))
}
"#,
        )
        .expect("write source");

        let interpreted = run_path(&source, None).expect("run interpreter");
        assert!(interpreted.diagnostics.is_empty());
        let expected = interpreter_stdout(interpreted);

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.indexedcall.IndexedcallMain"),
            "java",
        );
        let actual = String::from_utf8(output.stdout).expect("java stdout utf8");
        assert_eq!(actual, expected);

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_indexed_collection_methods() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java LinkedList test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-linked-list-unsafe-extract");
        let source = temp.join("linked_list.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/linkedlist

shape User {
    name Str
    cost Int
}

fn main() -> Unit {
    users LinkedList[User] = LinkedList {}
    users.add(User { name: "Ada", cost: 3 })
    inserted Unit = users.insertAt(0, User { name: "Bob", cost: 2 }) !
    println(users.at(0)!.name)
    println(users.setAt(0, User { name: "Cara", cost: 4 })!.name)
    println(users.removeAt(1)!.name)
    println(users.fold(0, (cost, user) => cost + user.cost))
    println(users.indexOf(users.at(0)!)!)
    println(users.indexOf(User { name: "missing", cost: 0 }).isEmpty)

    values [Int] = [1, 2]
    println(values.setAt(0, 3) !)
    vectorInserted Unit = values.insertAt(1, 4) !
    println(values.removeAt(2) !)
    println(values[0])
    println(values.contains(4))
    println(values.contains(2))
    println(values.first ?? 0)
    println(values.last ?? 0)
    println(values.indexOf(4)!)
    println(values.indexOf(9).isEmpty)
    empty [Int] = []
    println(empty.last ?? -1)
    match values.removeAt(9) {
        case Err { error } => {
            println(error.index)
            println(error.size)
        }
        case Ok { value: _ } => {}
    }

    array Array[Int] = Array.fill(2, 5)
    println(array.at(1) !)
    println(array.setAt(1, 7) !)
    println(array[1])
    println(array.indexOf(7)!)
    println(array.indexOf(9).isEmpty)

    filled [Int] = Vector.fill(2, 6)
    filled.add(8)
    println(filled.makeStr(","))
    generated [Int] = Vector.generate(3, index => index * 2)
    println(generated.makeStr(","))

    result Result[Int, Str] = Ok(7)
    println(result !)
    nested Option[Result[Int, Str]] = Some(Ok(11))
    println(nested!!)
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let module = fs::read_to_string(out.join("demo/linkedlist/LinkedlistModule.java"))
            .expect("read module");
        assert!(module.contains("import lume.core.LumeLinkedList;"));
        assert!(module.contains("LumeRuntime.extractSuccessValue"));
        assert!(module.contains("values.last()"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.linkedlist.LinkedlistMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "Bob\nBob\nAda\n4\n0\ntrue\n1\n2\n3\ntrue\nfalse\n3\n4\n1\ntrue\n-1\n9\n2\n5\n5\n7\n1\ntrue\n6,6,8\n0,2,4\n7\n11\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_string_split_and_trim() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java string methods test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-string-methods");
        let source = temp.join("string_methods.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r##"
module demo/stringmethods

fn main() -> Unit {
    literal Vector[Str] = "a.b".split(".")
    parts Vector[Str] = "  alpha, beta  ".trim().splitRegex("\s*,\s*")
    parts.add("gamma")
    println(literal.size)
    println(literal[0])
    println(literal[1])
    println(parts.size)
    println(parts[0])
    println(parts[1])
    println(parts[2])
    println("".isEmpty)
    println("lume".nonEmpty)
    println("".nonEmpty)
    println("lume".isEmpty)
    println("😀a".size)
    println("😀a".charAt(1)! == "a".charAt(0)!)
    text = "  LuMe  "
    println("[${text.trim()}]")
    println("[${text.trimLeft()}]")
    println("[${text.trimRight()}]")
    println(text.toLower().trim())
    println(text.toUpper().trim())
    println(text.contains("LuMe"))
    println(text.contains("missing"))
    println("😀ab".indexOf("a") ?? -1)
    println("😀ab".indexOf("missing").isEmpty)
    println("a1 b22".replaceFirstRegex("\d+", "#"))
    println("a1 b22".replaceAllRegex("\d+", "#"))
    sliceText Str = "a😀bc"
    println(sliceText[:])
    println(sliceText[:2])
    println(sliceText[1:3])
    println(sliceText[2:])
    println(sliceText.slice(1, 3))
    println(sliceText.startsWith("a😀"))
    println(sliceText.endsWith("bc"))
    println(sliceText.startsWith("😀"))
    println(sliceText.endsWith("b"))
    println("a.b.a".replaceFirst(".", "#"))
    println("a.b.a".replaceAll(".", "#"))
}
"##,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let module = fs::read_to_string(out.join("demo/stringmethods/StringmethodsModule.java"))
            .expect("read module");
        assert!(module.contains("LumeRuntime.stringSplit"));
        assert!(module.contains("LumeRuntime.stringSplitRegex"));
        assert!(module.contains("LumeRuntime.stringCharAt"));
        assert!(module.contains("LumeRuntime.stringSize"));
        assert!(module.contains("LumeRuntime.stringTrimLeft"));
        assert!(module.contains("LumeRuntime.stringTrimRight"));
        assert!(module.contains("LumeRuntime.stringToLower"));
        assert!(module.contains("LumeRuntime.stringToUpper"));
        assert!(module.contains("LumeRuntime.stringContains"));
        assert!(module.contains("LumeRuntime.stringIndexOf"));
        assert!(module.contains("LumeRuntime.stringReplaceFirstRegex"));
        assert!(module.contains("LumeRuntime.stringReplaceAllRegex"));
        assert!(module.contains("LumeRuntime.stringSlice"));
        assert!(module.contains("LumeRuntime.stringStartsWith"));
        assert!(module.contains("LumeRuntime.stringEndsWith"));
        assert!(module.contains("LumeRuntime.stringReplaceFirst"));
        assert!(module.contains("LumeRuntime.stringReplaceAll"));
        assert!(module.contains("LumeVector<String> parts"));
        assert!(module.contains("(\"\").isEmpty()"));
        assert!(module.contains("!(\"lume\").isEmpty()"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.stringmethods.StringmethodsMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "2\na\nb\n3\nalpha\nbeta\ngamma\ntrue\ntrue\nfalse\nfalse\n2\ntrue\n[LuMe]\n[LuMe  ]\n[  LuMe]\nlume\nLUME\ntrue\nfalse\n1\ntrue\na# b22\na# b#\na😀bc\na😀\n😀b\nbc\n😀b\ntrue\ntrue\nfalse\nfalse\na#b.a\na#b#a\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn runs_string_utilities_on_java_and_interpreter() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .canonicalize()
            .unwrap();
        let source = root.join("examples/features/string_utilities.lum");
        let interpreted = run_path(&source, None).expect("run string utilities");
        assert!(
            interpreted.diagnostics.is_empty(),
            "{:?}",
            interpreted.diagnostics
        );
        assert_eq!(interpreted.output, "string utilities ok\n");
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java string utilities test because javac/java is not available");
            return;
        }
        let temp = temp_path("lume-java-string-utilities");
        let out = temp.join("out");
        let classes = temp.join("classes");
        let generated = generate_java_path(&source, JavaBackendOptions::new(&out))
            .expect("generate string utilities");
        assert!(
            generated.diagnostics.is_empty(),
            "{:?}",
            generated.diagnostics
        );
        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).unwrap();
        fs::create_dir_all(&classes).unwrap();
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac string utilities",
        );
        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("examples.string_utilities.String_utilitiesMain"),
            "java string utilities",
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            interpreted.output
        );

        let probe = temp.join("RepeatErrors.java");
        fs::write(&probe, r#"
public class RepeatErrors {
    public static void main(String[] args) {
        check(() -> lume.core.LumeRuntime.stringRepeat("x", -1), "Str.repeat count must be non-negative");
        check(() -> lume.core.LumeRuntime.stringRepeat("", -1), "Str.repeat count must be non-negative");
        check(() -> lume.core.LumeRuntime.charRepeat('x', -1), "Char.repeat count must be non-negative");
        check(() -> lume.core.LumeRuntime.stringRepeat("xx", Long.MAX_VALUE), "repeated string is too large");
        check(() -> lume.core.LumeRuntime.charRepeat(0x1f600, Long.MAX_VALUE), "repeated string is too large");
    }
    private static void check(Runnable action, String expected) {
        try {
            action.run();
            throw new AssertionError("expected failure: " + expected);
        } catch (lume.core.LumePanic error) {
            if (!expected.equals(error.getMessage())) throw new AssertionError(error);
        }
    }
}
"#).unwrap();
        run_checked(
            Command::new("javac")
                .arg("-cp")
                .arg(&classes)
                .arg("-d")
                .arg(&classes)
                .arg(&probe),
            "javac repeat errors",
        );
        run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("RepeatErrors"),
            "java repeat errors",
        );
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_supports_inline_constructors_and_map_index_assignment() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java map assignment test because a JDK tool is unavailable");
            return;
        }

        let temp = temp_path("lume-java-map-index-assignment");
        let source = temp.join("map_index_assignment.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/mapassignment

fn emptyMap() -> [Str: Int] = []
fn mapSize(values [Str: Int]) -> Int = values.size

class Cache {
    private var values [Str: Int] = []

    new() {}

    fn currentValue() -> Int = 7

    fn empty() -> [Str: Int] = []

    fn store(key Str) -> Unit {
        values[key] := currentValue()
    }

    fn adjust(key Str) -> Unit {
        values[key] += 5
        values[key] -= 2
    }

    fn reset() -> Unit {
        this.values := empty()
    }

    fn lookup(key Str) -> Int = values[key] ?? -1
}

fn main() -> Unit {
    cache = Cache()
    cache.store("answer")
    cache.adjust("answer")
    println(cache.lookup("answer"))
    cache.reset()
    println(cache.lookup("answer"))
    println(emptyMap().size)
    println(mapSize([]))
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.mapassignment.MapassignmentMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "10\n-1\n0\n0\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_supports_high_arity_lambdas() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java high-arity lambda test because a JDK tool is not available");
            return;
        }

        let temp = temp_path("lume-java-high-arity-lambda");
        let source = temp.join("high_arity_lambda.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/higharity

fn apply7(f fn(Int, Int, Int, Int, Int, Int, Int) -> Int) -> Int {
    f(1, 2, 3, 4, 5, 6, 7)
}

fn main() -> Unit {
    total Int = apply7((a, b, c, d, e, g, h) => a + b + c + d + e + g + h)
    println(total)
}
"#,
        )
        .expect("write source");

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(generated.diagnostics.is_empty());

        let module = fs::read_to_string(out.join("demo/higharity/HigharityModule.java"))
            .expect("read module");
        assert!(module.contains("Function7<"));
        assert!(module.contains(".apply(1L, 2L, 3L, 4L, 5L, 6L, 7L)"));
        assert!(module.contains("(a, b, c, d, e, g, h) ->"));
        assert!(!module.contains("__block"));

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.higharity.HigharityMain"),
            "java",
        );
        assert_eq!(
            String::from_utf8(output.stdout).expect("java stdout utf8"),
            "28\n"
        );

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_runs_intermingled_defaults() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java default-prefix test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-default-prefix");
        let source = temp.join("default_prefix.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/defaultprefix

class X1 {
    a Str = "A"
    b Str
}

class X2 {
    b Str
    a Str = "A"
}

class X3 {
    a Str
    b Str = "B"
    c Str
}

class X4 {
    a Str = "A"
    b Str = "B"
}

class Article {
    body Str
    title Str

    new(body Str = "body", title Str) {
        this.body = body
        this.title = title
    }
}

class Client {
    fn connect(protocol Str = "https", host Str, port Int = 443) -> Str =
        protocol + "://" + host + ":" + port.toStr()
}

fn connect(protocol Str = "https", host Str, port Int = 443) -> Str =
    protocol + "://" + host + ":" + port.toStr()

fn main() -> Int {
    x1 X1 = X1 { b: "one" }
    x2 X2 = X2("two")
    x3 X3 = X3 { a: "three", c: "four" }
    x3Full X3 = X3("five", "six", "seven")
    x4Empty X4 = X4()
    x4One X4 = X4("eight")
    x4Full X4 = X4("nine", "ten")
    article Article = Article { title: "Intro" }
    client = Client {}
    println(x1.a, x1.b)
    println(x2.b, x2.a)
    println(x3.a, x3.b, x3.c)
    println(x3Full.a, x3Full.b, x3Full.c)
    println(x4Empty.a, x4Empty.b)
    println(x4One.a, x4One.b)
    println(x4Full.a, x4Full.b)
    println(article.body, article.title)
    println(connect(host: "example.com"))
    println(client.connect(host: "example.com", port: 8443))
    0
}
"#,
        )
        .expect("write source");

        let interpreted = run_path(&source, None).expect("run interpreter");
        assert!(interpreted.diagnostics.is_empty());
        let expected = interpreter_stdout(interpreted);

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.defaultprefix.DefaultprefixMain"),
            "java",
        );
        let actual = String::from_utf8(output.stdout).expect("java stdout utf8");
        assert_eq!(actual, expected);

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_preserves_source_evaluation_order_for_named_arguments() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java argument-order test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-argument-order");
        let source = temp.join("argument_order.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/argumentorder

class Recorder {
    values [Int] = []

    fn mark(value Int) -> Int {
        this.values.add(value)
        value
    }
}

class Pair {
    first Int
    second Int
}

class ExplicitPair {
    first Int
    second Int

    new(first Int, second Int) {
        this.first = first
        this.second = second
    }
}

class Service {
    recorder Recorder

    fn send(request Int) -> Int {
        this.recorder.mark(3)
        request
    }

    fn combine(first Int, second Int) -> Int {
        this.recorder.mark(4)
        first * 10 + second
    }
}

class Harness {
    recorder Recorder

    fn makeService() -> Service {
        this.recorder.mark(1)
        Service(this.recorder)
    }

    fn makeRequest() -> Int = this.recorder.mark(2)
}

fn combine(first Int, second Int) -> Int = first * 10 + second

fn collect(prefix Int, values [Int] vararg) -> Int =
    prefix + values.fold(0, (sum, value) => sum + value)

fn keep(first Int, second fn() -> Int) -> Int = first

fn main() -> Int {
    callRecorder = Recorder {}
    combined = combine(
        second: callRecorder.mark(2),
        first: callRecorder.mark(1)
    )
    println(combined, callRecorder.values[0], callRecorder.values[1])

    explicitRecorder = Recorder {}
    explicit Pair = Pair {
        second: explicitRecorder.mark(2)
        first: explicitRecorder.mark(1)
    }
    println(explicit.first, explicit.second,
        explicitRecorder.values[0], explicitRecorder.values[1])

    contextualRecorder = Recorder {}
    contextual Pair = {
        second: contextualRecorder.mark(2)
        first: contextualRecorder.mark(1)
    }
    println(contextual.first, contextual.second,
        contextualRecorder.values[0], contextualRecorder.values[1])

    constructorRecorder = Recorder {}
    constructed ExplicitPair = ExplicitPair {
        second: constructorRecorder.mark(2)
        first: constructorRecorder.mark(1)
    }
    println(constructed.first, constructed.second,
        constructorRecorder.values[0], constructorRecorder.values[1])

    receiverRecorder = Recorder {}
    harness = Harness(receiverRecorder)
    sent = harness.makeService().send(harness.makeRequest())
    println(sent, receiverRecorder.values[0], receiverRecorder.values[1],
        receiverRecorder.values[2])

    namedReceiverRecorder = Recorder {}
    namedHarness = Harness(namedReceiverRecorder)
    namedResult = namedHarness.makeService().combine(
        second: namedHarness.makeRequest(),
        first: namedReceiverRecorder.mark(3)
    )
    println(namedResult, namedReceiverRecorder.values[0],
        namedReceiverRecorder.values[1], namedReceiverRecorder.values[2],
        namedReceiverRecorder.values[3])

    variadicRecorder = Recorder {}
    variadicResult = collect(
        values: [variadicRecorder.mark(2), variadicRecorder.mark(3)],
        prefix: variadicRecorder.mark(1)
    )
    println(variadicResult, variadicRecorder.values[0],
        variadicRecorder.values[1], variadicRecorder.values[2])

    callbackRecorder = Recorder {}
    callbackResult = keep(
        second: { => panic("callback must not run") },
        first: callbackRecorder.mark(1)
    )
    println(callbackResult, callbackRecorder.values[0])
    0
}
"#,
        )
        .expect("write source");

        let interpreted = run_path(&source, None).expect("run interpreter");
        assert!(interpreted.diagnostics.is_empty());
        let expected = interpreter_stdout(interpreted);

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(
            generated.diagnostics.is_empty(),
            "{:#?}",
            generated.diagnostics
        );

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.argumentorder.ArgumentorderMain"),
            "java",
        );
        let actual = String::from_utf8(output.stdout).expect("java stdout utf8");
        assert_eq!(actual, expected);

        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn generated_java_matches_interpreter_for_supported_program() {
        if !command_available("javac") || !command_available("java") {
            eprintln!("skipping Java parity test because javac/java is not available");
            return;
        }

        let temp = temp_path("lume-java-parity");
        let source = temp.join("parity.lum");
        let out = temp.join("out");
        let classes = temp.join("classes");
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            &source,
            r#"
module demo/parity

class Holder {
    payload { x Int }
}

class Rank with Comparable[Rank] {
    value Int

    fn compareTo(other Rank) -> Int = value.compareTo(other.value)
}

class GuardTracker {
    var calls Int = 0

    fn allowed() -> Bool {
        this.calls += 1
        false
    }
}

fn add(left Int, right Int) -> Int {
    result Int = left + right
    result
}

fn choose(tracker GuardTracker) -> Str = match Pair(0, 0) {
    case (0, _) | (_, 0) if tracker.allowed() => "accepted"
    case _ => "rejected"
}

fn main() -> Int {
    value Int = add(2, 3)
    println(value)

    if value > 4 {
        println("bigger")
    } else {
        println("smaller")
    }

    rankLow = Rank(1)
    rankHigh = Rank(2)
    println(rankLow < rankHigh, rankHigh >= rankLow)
    ranks = [rankHigh, rankLow]
    ranks.sort()
    println(ranks[0].value, ranks[1].value)

    var next Option[Int] = Some(2)
    for true {
        let item <- next else break
        if item != 2 {
            break
        }
        println(item)
        next := None
    }

    next := Some(3)
    for true {
        let Some { value as item } = next else break
        println(item)
        next := None
    }

    println(match -1 {
        case -1 => "negative int"
        case _ => "other"
    })

    println(match -3.5 {
        case -3.5 => "negative float"
        case _ => "other"
    })

    low Int = 9007199254740992
    high Int = 9007199254740993
    println(low < high, high > low, high <= low)

    maximum Int = 9223372036854775807
    minimum Int = maximum.wrappingAdd(1)
    println(minimum, minimum / 1, minimum % -1)
    println(maximum.compareTo(minimum), minimum.compareTo(maximum))
    boundaries = [maximum, minimum]
    boundaries.sort()
    println(boundaries[0], boundaries[1])
    println(1.5.compareTo(2.5), "alice".compareTo("bob"))

    println(1.0 / 0.0 > 0.0, 0.0 / 0.0 < 0.0, 5.5 % 2.0)
    println(high > 9007199254740992.0)

    payload { x Int } = { x: 7 }
    fromValue Holder = Holder(payload)
    fromLiteral Holder = Holder({ x: 8 })
    println(fromValue.payload.x, fromLiteral.payload.x)

    expressionTracker = GuardTracker {}
    expressionResult = match Pair(0, 0) {
        case (0, _) | (_, 0) if expressionTracker.allowed() => "accepted"
        case _ => "rejected"
    }
    println(expressionResult, expressionTracker.calls)

    returnTracker = GuardTracker {}
    println(choose(returnTracker), returnTracker.calls)

    statementTracker = GuardTracker {}
    match Pair(0, 0) {
        case (0, _) | (_, 0) if statementTracker.allowed() => println("accepted")
        case _ => println("statement rejected", statementTracker.calls)
    }

    0
}
"#,
        )
        .expect("write source");

        let interpreted = run_path(&source, None).expect("run interpreter");
        assert!(interpreted.diagnostics.is_empty());
        let expected = interpreter_stdout(interpreted);

        let generated =
            generate_java_path(&source, JavaBackendOptions::new(&out)).expect("generate java");
        assert!(generated.diagnostics.is_empty());

        let mut sources = core_runtime_sources();
        collect_java_sources(&out, &mut sources).expect("collect generated java");
        fs::create_dir_all(&classes).expect("create classes dir");
        run_checked(
            Command::new("javac").arg("-d").arg(&classes).args(&sources),
            "javac",
        );

        let output = run_checked(
            Command::new("java")
                .arg("-cp")
                .arg(&classes)
                .arg("demo.parity.ParityMain"),
            "java",
        );
        let actual = String::from_utf8(output.stdout).expect("java stdout utf8");
        assert_eq!(actual, expected);

        let _ = fs::remove_dir_all(temp);
    }

    fn temp_path(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time after epoch")
            .as_nanos();
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        manifest_dir
            .parent()
            .and_then(|crates_dir| crates_dir.parent())
            .expect("rust workspace root")
            .join("target")
            .join(format!("{prefix}-{nanos}"))
    }

    fn interpreter_stdout(result: crate::PathRunResult) -> String {
        let mut output = result.output;
        if let Some(value) = result.return_value {
            output.push_str(&value);
            output.push('\n');
        }
        output
    }

    fn command_available(name: &str) -> bool {
        Command::new(name).arg("--version").output().is_ok()
            || Command::new(name).arg("-version").output().is_ok()
    }

    fn create_widget_jar(temp: &Path) -> PathBuf {
        let src_dir = temp.join("java-src/third/party");
        let classes = temp.join("java-classes");
        let jar = temp.join("widget.jar");
        fs::create_dir_all(&src_dir).expect("create java src dir");
        fs::create_dir_all(&classes).expect("create java classes dir");
        let source = src_dir.join("Widget.java");
        fs::write(
            &source,
            r#"
package third.party;

public final class Widget {
    private final String label;
    private final long count;

    public Widget(String label, long count) {
        this.label = label;
        this.count = count;
    }

    public static Widget create(String label) {
        return new Widget(label, 0L);
    }

    public String label() {
        return label;
    }

    public long count() {
        return count;
    }
}
"#,
        )
        .expect("write widget java source");
        let generic_source = src_dir.join("GenericBox.java");
        fs::write(
            &generic_source,
            r#"
package third.party;

public final class GenericBox<T> {
    private final T value;

    public GenericBox(T value) {
        this.value = value;
    }

    public T value() {
        return value;
    }
}
"#,
        )
        .expect("write generic box java source");
        run_checked(
            Command::new("javac")
                .arg("-d")
                .arg(&classes)
                .arg(&source)
                .arg(&generic_source),
            "javac",
        );
        run_checked(
            Command::new("jar")
                .arg("cf")
                .arg(&jar)
                .arg("-C")
                .arg(&classes)
                .arg("."),
            "jar",
        );
        jar
    }

    fn create_router_jar(temp: &Path) -> PathBuf {
        let src_dir = temp.join("java-src/third/party");
        let classes = temp.join("java-classes");
        let jar = temp.join("router.jar");
        fs::create_dir_all(&src_dir).expect("create java src dir");
        fs::create_dir_all(&classes).expect("create java classes dir");

        let api_source = src_dir.join("RoutingApi.java");
        fs::write(
            &api_source,
            r#"
package third.party;

public interface RoutingApi<API extends RoutingApi<API>> {
    @SuppressWarnings("unchecked")
    default API ping() {
        return (API) this;
    }
}
"#,
        )
        .expect("write routing api java source");

        let router_source = src_dir.join("Router.java");
        fs::write(
            &router_source,
            r#"
package third.party;

public final class Router implements RoutingApi<Router> {
    public Router() {
    }
}
"#,
        )
        .expect("write router java source");

        run_checked(
            Command::new("javac")
                .arg("-d")
                .arg(&classes)
                .arg(&api_source)
                .arg(&router_source),
            "javac",
        );
        run_checked(
            Command::new("jar")
                .arg("cf")
                .arg(&jar)
                .arg("-C")
                .arg(&classes)
                .arg("."),
            "jar",
        );
        jar
    }

    fn core_runtime_sources() -> Vec<PathBuf> {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let repo_root = manifest_dir
            .parent()
            .and_then(|crates_dir| crates_dir.parent())
            .and_then(|rust_dir| rust_dir.parent())
            .expect("repo root");
        let runtime_dir = repo_root.join("lume/core/src/main/java/lume/core");
        let mut sources = Vec::new();
        collect_java_source_files(&runtime_dir, &mut sources).expect("collect core java");

        for source_name in [
            "Option", "Result", "Either", "Pair", "Entry", "Indexed", "Zipped",
        ] {
            let source = repo_root.join(format!(
                "lume/core/src/main/lume/lume/core/{source_name}.lum"
            ));
            let generated_core =
                temp_path(&format!("lume-java-core-{}", source_name.to_lowercase()));
            let result = generate_java_path(&source, JavaBackendOptions::new(&generated_core))
                .unwrap_or_else(|err| panic!("generate core {source_name} java: {err}"));
            assert!(
                result.diagnostics.is_empty(),
                "core {source_name} java generation produced diagnostics: {:?}",
                result.diagnostics
            );
            let expected_file_name = format!("{source_name}.java");
            sources.extend(result.written_files.into_iter().filter(|path| {
                path.file_name()
                    .is_some_and(|name| name == expected_file_name.as_str())
            }));
        }
        sources
    }

    fn collect_java_source_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "java") {
                out.push(path);
            }
        }
        Ok(())
    }

    fn collect_java_sources(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                collect_java_sources(&path, out)?;
            } else if path.extension().is_some_and(|ext| ext == "java") {
                out.push(path);
            }
        }
        Ok(())
    }

    fn run_checked(command: &mut Command, name: &str) -> std::process::Output {
        let output = command
            .output()
            .unwrap_or_else(|err| panic!("run {name}: {err}"));
        if !output.status.success() {
            panic!(
                "{name} failed\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        output
    }
}
