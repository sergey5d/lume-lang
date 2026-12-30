use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use crate::{
    Diagnostic,
    ast::{
        AssignOp, AssignmentStmt, BinaryOp, BindingStmt, Block, CallableBody, DestructureKind,
        ElseBranch, ElseExprBranch, EnumCaseDecl, Expr, ExtensionBlock, FieldDecl, ForBinding,
        FunctionDecl, GenericCondition, IfConditionClause, IfStmt, Item, LambdaBody, MatchCase,
        MatchCaseBody, MatchStmt, MethodDecl, MixinUse, Param, Pattern, PatternBindingStmt,
        Program, Stmt, TypeAliasDecl, TypeDecl, TypeKind, TypeMember, TypeParam, TypeRef,
        UnpackDecl, Visibility,
    },
    decimal::Decimal,
    numeric::{parse_float_literal, parse_integer_literal},
    resolver::{
        ImportedKind, ImportedSymbol, LoadedModule, ModuleGraph, ModuleLoadOptions,
        collect_module_order, load_module_graph_with_options,
    },
    typecheck_diagnostics,
};

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub diagnostics: Vec<Diagnostic>,
    pub warnings: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Default)]
pub struct PathCheckResult {
    pub diagnostics: Vec<crate::resolver::LocatedDiagnostic>,
    pub warnings: Vec<crate::resolver::LocatedDiagnostic>,
}

/// One compile-time specialization of a local function that omitted
/// parameter types: the complete parameter types and, when the declaration
/// did not fix it, the return type settled for this combination.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SpecializedSignature {
    pub(crate) params: Vec<TypeRef>,
    pub(crate) ret: Option<TypeRef>,
}

/// Facts the checker settles that later phases need, keyed by source span.
#[derive(Debug, Default, Clone)]
pub(crate) struct CheckedTypes {
    /// The item type of a `for` used as an expression, and the inferred
    /// return type of a local function declared with `-> _`.
    pub(crate) types: HashMap<(usize, usize), TypeRef>,
    /// The specializations requested from a local function with omitted
    /// parameter types, keyed by the declaration span, in request order.
    pub(crate) specializations: HashMap<(usize, usize), Vec<SpecializedSignature>>,
    /// Which specialization each use of such a function selected, keyed by
    /// the span of the referencing identifier.
    pub(crate) specialized_uses: HashMap<(usize, usize), usize>,
}

impl CheckedTypes {
    pub(crate) fn is_empty(&self) -> bool {
        self.types.is_empty() && self.specializations.is_empty()
    }
}

/// The runtime name of one specialization of a local function.
pub(crate) fn specialized_local_name(name: &str, index: usize) -> String {
    format!("{name}${index}")
}
pub(crate) type CheckedTypeTable = HashMap<PathBuf, CheckedTypes>;

pub(crate) struct CheckedGraph {
    pub(crate) result: PathCheckResult,
    pub(crate) checked_types: CheckedTypeTable,
}

pub fn check_program(program: &Program) -> CheckResult {
    let world = World::from_program(program);
    let Some(module) = world.root_module.as_ref() else {
        return CheckResult {
            diagnostics: Vec::new(),
            warnings: Vec::new(),
        };
    };
    let mut checker = Checker::new(&world, module);
    checker.check_module();
    CheckResult {
        diagnostics: checker.diagnostics,
        warnings: checker.warnings,
    }
}

pub fn check_path(path: impl AsRef<Path>) -> Result<PathCheckResult, String> {
    check_path_with_load_options(path, &ModuleLoadOptions::default())
}

pub(crate) fn check_path_with_load_options(
    path: impl AsRef<Path>,
    options: &ModuleLoadOptions,
) -> Result<PathCheckResult, String> {
    let (graph, root_path) = load_module_graph_with_options(path.as_ref(), options)?;
    Ok(check_graph(graph, root_path)?.result)
}

pub(crate) fn check_graph(graph: ModuleGraph, root_path: PathBuf) -> Result<CheckedGraph, String> {
    let resolved = crate::resolver::resolve_graph(&graph, &root_path);
    let (resolve_errors, mut warnings): (Vec<_>, Vec<_>) = resolved
        .diagnostics
        .into_iter()
        .partition(|located| located.diagnostic.severity == crate::Severity::Error);
    if !resolve_errors.is_empty() {
        return Ok(CheckedGraph {
            result: PathCheckResult {
                diagnostics: resolve_errors,
                warnings,
            },
            checked_types: HashMap::new(),
        });
    }

    let mut world = World::from_graph(graph, root_path)?;

    let mut diagnostics = Vec::new();
    let mut checked_types = HashMap::new();
    for module_path in world.order.clone() {
        let Some(module) = world.modules.get(&module_path) else {
            continue;
        };
        let display_path = module.display_path.clone();
        let (module_diagnostics, module_warnings, checked_globals, module_checked_types) = {
            let mut checker = Checker::new(&world, module);
            checker.check_module();
            (
                checker.diagnostics,
                checker.warnings,
                checker.globals,
                checker.checked_types,
            )
        };
        world
            .checked_globals
            .insert(module_path.clone(), checked_globals);
        if !module_checked_types.is_empty() {
            checked_types.insert(module_path, module_checked_types);
        }
        diagnostics.extend(module_diagnostics.into_iter().map(|diagnostic| {
            crate::resolver::LocatedDiagnostic {
                path: display_path.clone(),
                diagnostic,
            }
        }));
        warnings.extend(module_warnings.into_iter().map(|diagnostic| {
            crate::resolver::LocatedDiagnostic {
                path: display_path.clone(),
                diagnostic,
            }
        }));
    }

    Ok(CheckedGraph {
        result: PathCheckResult {
            diagnostics,
            warnings,
        },
        checked_types,
    })
}

fn default_inline_ambient() -> AmbientInfo {
    AmbientInfo::from_declarations(crate::stdlib::declarations())
}

fn checked_type_ref(ty: &Ty, span: crate::source::Span) -> TypeRef {
    let convert = |ty| checked_type_ref(ty, span);
    match ty {
        Ty::Unknown | Ty::Wildcard | Ty::Capture(_) => TypeRef::Wildcard { span },
        Ty::Never => TypeRef::Named {
            name: "Never".into(),
            args: Vec::new(),
            span,
        },
        Ty::TypeParam(name) => TypeRef::Named {
            name: name.clone(),
            args: Vec::new(),
            span,
        },
        Ty::Named(name, args) => TypeRef::Named {
            name: enum_case_view_parts(name)
                .map_or(name.as_str(), |(owner, _)| owner)
                .into(),
            args: args.iter().map(convert).collect(),
            span,
        },
        Ty::Record(fields) => TypeRef::Record {
            fields: fields
                .iter()
                .map(|(name, ty)| crate::ast::RecordTypeField {
                    name: name.clone(),
                    ty: convert(ty),
                    span,
                })
                .collect(),
            span,
        },
        Ty::Function(params, ret) => TypeRef::Function {
            params: params.iter().map(convert).collect(),
            ret: Box::new(convert(ret)),
            span,
        },
        Ty::Union(members) => TypeRef::Union {
            members: members.iter().map(convert).collect(),
            span,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ty {
    Unknown,
    Wildcard,
    Capture(usize),
    Never,
    Named(String, Vec<Ty>),
    Union(Vec<Ty>),
    Record(Vec<(String, Ty)>),
    Function(Vec<Ty>, Box<Ty>),
    TypeParam(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// A `for` used as an expression collects the values its body yields. `yield`
/// targets the innermost loop, so it is valid only at the loop depth where the
/// frame was opened.
struct YieldFrame {
    loop_depth: usize,
    contextual: bool,
    item: Option<Ty>,
    saw_yield: bool,
    types: Vec<Ty>,
}

enum ForYieldFamily {
    Iterable,
    Unknown,
}

#[derive(Debug, Clone)]
struct ShapeFieldProvider {
    source: String,
    conflicting_source: Option<String>,
    span: crate::source::Span,
}

impl Ty {
    fn named(name: impl Into<String>) -> Self {
        Self::Named(name.into(), Vec::new())
    }

    fn never() -> Self {
        Self::Never
    }

    fn list(item: Ty) -> Self {
        Self::Named("Vector".to_string(), vec![item])
    }

    fn option(item: Ty) -> Self {
        Self::Named("Option".to_string(), vec![item])
    }

    fn exact_runtime_type(represented: Ty) -> Self {
        Self::Named("Type".to_string(), vec![runtime_type_arg(represented)])
    }

    fn value_runtime_type(represented: Ty) -> Self {
        Self::Named(
            "Type".to_string(),
            vec![runtime_value_type_arg(represented)],
        )
    }

    fn any() -> Self {
        Self::named("Any")
    }

    fn bool() -> Self {
        Self::named("Bool")
    }

    fn int() -> Self {
        Self::named("Int")
    }

    fn float() -> Self {
        Self::named("Float")
    }

    fn str() -> Self {
        Self::named("Str")
    }

    fn unit() -> Self {
        Self::named("Unit")
    }

    fn union(members: impl IntoIterator<Item = Ty>) -> Self {
        let mut normalized = Vec::new();
        for member in members {
            match member {
                Ty::Union(nested) => normalized.extend(nested),
                Ty::Never => {}
                Ty::Unknown => return Ty::Unknown,
                member if member.is_any() => return Ty::any(),
                member => normalized.push(member),
            }
        }
        normalized.sort_by_key(|member| format!("{member:?}"));
        normalized.dedup();
        match normalized.len() {
            0 => Ty::Never,
            1 => normalized.pop().expect("one union member"),
            _ => Ty::Union(normalized),
        }
    }

    fn describe(&self) -> String {
        match self {
            Ty::Unknown => "<unknown>".to_string(),
            Ty::Wildcard => "_".to_string(),
            Ty::Capture(_) => "_".to_string(),
            Ty::Never => "Never".to_string(),
            Ty::Named(name, args) if args.is_empty() => enum_case_view_parts(name)
                .map(|(owner, case)| format!("{owner}.{case}"))
                .unwrap_or_else(|| name.clone()),
            Ty::Named(name, args) => format!(
                "{}[{}]",
                enum_case_view_parts(name)
                    .map(|(owner, case)| format!("{owner}.{case}"))
                    .unwrap_or_else(|| name.clone()),
                args.iter().map(Ty::describe).collect::<Vec<_>>().join(", ")
            ),
            Ty::Union(members) => members
                .iter()
                .map(Ty::describe)
                .collect::<Vec<_>>()
                .join(" | "),
            Ty::Record(fields) => format!(
                "{{{}}}",
                fields
                    .iter()
                    .map(|(name, ty)| format!("{name} {}", ty.describe()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Ty::Function(params, ret) => {
                let ret = if matches!(ret.as_ref(), Ty::Union(_)) {
                    format!("({})", ret.describe())
                } else {
                    ret.describe()
                };
                let params = if params.is_empty() {
                    String::new()
                } else {
                    format!(
                        "({})",
                        params
                            .iter()
                            .map(Ty::describe)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                // A `Unit` result is left implicit, as in the source.
                if ret == "Unit" {
                    format!("fn{params}")
                } else {
                    format!("fn{params} -> {ret}")
                }
            }
            Ty::TypeParam(name) => name.clone(),
        }
    }

    fn is_bool(&self) -> bool {
        matches!(self, Ty::Named(name, args) if name == "Bool" && args.is_empty())
    }

    fn is_any(&self) -> bool {
        matches!(self, Ty::Named(name, args) if name == "Any" && args.is_empty())
    }

    fn is_str(&self) -> bool {
        matches!(self, Ty::Named(name, args) if name == "Str" && args.is_empty())
    }

    fn is_int_like(&self) -> bool {
        matches!(self, Ty::Named(name, args) if args.is_empty() && name == "Int")
    }

    fn is_float_like(&self) -> bool {
        matches!(self, Ty::Named(name, args) if args.is_empty() && name == "Float")
    }

    fn is_numeric(&self) -> bool {
        self.is_int_like() || self.is_float_like() || self.is_decimal()
    }

    fn is_decimal(&self) -> bool {
        matches!(self, Ty::Named(name, args) if name == "Decimal" && args.is_empty())
    }
}

#[derive(Debug, Clone)]
struct ValueInfo {
    ty: Ty,
    mutable: bool,
    stable: bool,
    /// Set when the value is a local function with omitted parameter types,
    /// which is specialized at each use instead of being called directly.
    template: Option<usize>,
    /// Set when the value is a typed local function: a call through its own
    /// name binds arguments by these declared parameters, like a call to a
    /// top-level function, instead of by position alone.
    local_params: Option<std::rc::Rc<Vec<ParamSig>>>,
}

/// A local function with omitted parameter types. Its body is checked once
/// per distinct combination of argument types supplied by its uses.
#[derive(Debug, Clone)]
struct LocalTemplate {
    decl: FunctionDecl,
    /// Number of scopes visible at the declaration, so each specialization
    /// is checked in the lexical environment of the declaration.
    scope_depth: usize,
    in_progress: bool,
    specializations: Vec<TemplateSpecialization>,
}

/// Records how a template body calls one of its parameters while the body
/// is checked on trial, so an argument without a type of its own, such as a
/// lambda with untyped parameters, can take its type from those calls.
struct CallProbe {
    name: String,
    observed: Vec<Vec<Ty>>,
}

/// What a trial check of a template body learned about one parameter.
enum ParameterCalls {
    /// Every complete call passes these argument types.
    Inferred(Vec<Ty>),
    /// The body never calls the parameter with arguments of known types.
    NoCall,
    /// Complete calls disagree on the argument types.
    Conflict(Vec<Vec<Ty>>),
    /// The body recursed into the template; that diagnostic is kept.
    Recursive,
}

#[derive(Debug, Clone)]
struct TemplateSpecialization {
    /// Types bound to the parameters that omitted their type, in order.
    key: Vec<Ty>,
    params: Vec<Ty>,
    ret: Ty,
}

#[derive(Debug, Clone)]
struct MutableBindingUsage {
    name: String,
    span: crate::source::Span,
    reassigned: bool,
}

#[derive(Debug, Clone)]
struct TypeNarrowing {
    name: String,
    ty: Ty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberNamespaceKind {
    Field,
    Getter,
    Method,
}

impl MemberNamespaceKind {
    fn label(self) -> &'static str {
        match self {
            Self::Field => "stored field",
            Self::Getter => "getter",
            Self::Method => "method",
        }
    }

    fn conflicts_with(self, other: Self) -> bool {
        !matches!(
            (self, other),
            (Self::Field, Self::Field) | (Self::Method, Self::Method)
        )
    }
}

#[derive(Debug, Clone)]
struct ParamSig {
    name: String,
    ty: Ty,
    variadic: bool,
    has_initializer: bool,
}

#[derive(Debug, Clone)]
struct FunctionSig {
    type_params: Vec<String>,
    reified_type_params: Vec<String>,
    generic_conditions: Vec<GenericConditionSig>,
    params: Vec<ParamSig>,
    ret: Ty,
    visibility: Visibility,
    has_body: bool,
    getter: bool,
}

/// A method that `unpack` may list: a getter, or a method a positional
/// pattern can call with no arguments and no type arguments.
fn normalized_mixin_signature(sig: &FunctionSig) -> FunctionSig {
    let subst = sig
        .type_params
        .iter()
        .enumerate()
        .map(|(index, name)| (name.clone(), Ty::TypeParam(format!("@{index}"))))
        .collect();
    let mut normalized = instantiate_function_sig(sig.clone(), &subst);
    normalized.reified_type_params = sig
        .reified_type_params
        .iter()
        .map(|name| {
            sig.type_params
                .iter()
                .position(|param| param == name)
                .unwrap()
                .to_string()
        })
        .collect();
    normalized
}

fn mixin_signature_key(name: &str, sig: &FunctionSig) -> String {
    let sig = normalized_mixin_signature(sig);
    format!(
        "{name}:{}:[{}]({})",
        sig.getter,
        sig.type_params.len(),
        sig.params
            .iter()
            .map(|param| format!("{}:{}", param.ty.describe(), param.variadic))
            .collect::<Vec<_>>()
            .join(",")
    )
}

#[derive(Debug, Clone, PartialEq)]
enum GenericConditionSig {
    Bound { subject: Ty, bound: Ty },
    Equal { left: Ty, right: Ty },
}

#[derive(Debug, Clone)]
struct CallableSelection {
    sig: FunctionSig,
    explicit_type_args: Vec<Ty>,
}

#[derive(Debug, Clone)]
struct ConstructorCycleNode {
    method: MethodDecl,
    sig: FunctionSig,
}

#[derive(Debug, Clone, Default)]
struct TypeParamScope {
    names: HashSet<String>,
    conditions: Vec<GenericConditionSig>,
}

fn universal_member_type(name: &str) -> Option<Ty> {
    universal_method_sigs(name).and_then(|methods| {
        let first = methods.into_iter().next()?;
        Some(Ty::Function(
            first.params.into_iter().map(|param| param.ty).collect(),
            Box::new(first.ret),
        ))
    })
}

fn hash_method_sig() -> FunctionSig {
    let declaration =
        crate::stdlib::type_declaration("Hashed", TypeKind::Interface).expect("hashing contract");
    let method = crate::stdlib::member_declarations(declaration, "hash")
        .into_iter()
        .next()
        .expect("hashing method");
    function_sig_from_method(&method, &[])
}

fn universal_method_sigs(name: &str) -> Option<Vec<FunctionSig>> {
    let declaration = crate::stdlib::type_declaration("Any", TypeKind::Interface)?;
    let methods = crate::stdlib::member_declarations(declaration, name)
        .iter()
        .filter(|method| !method.getter)
        .map(|method| function_sig_from_method(method, &[]))
        .collect::<Vec<_>>();
    (!methods.is_empty()).then_some(methods)
}

#[derive(Debug, Clone)]
struct FieldSig {
    from_mixin: bool,
    name: String,
    ty: Ty,
    mutable: bool,
    visibility: Visibility,
    has_initializer: bool,
    variadic: bool,
}

#[derive(Debug, Clone)]
struct EnumCaseSig {
    params: Vec<FieldSig>,
    field_count: usize,
    result: Ty,
    /// Methods and getters this alternative declares for itself; they are
    /// visible only through a receiver narrowed to the alternative.
    methods: HashMap<String, Vec<FunctionSig>>,
}

#[derive(Debug, Clone)]
struct NamedEnumCaseSig {
    owner: String,
    case: EnumCaseSig,
}

fn enum_case_result_owner(case: &EnumCaseSig) -> Option<String> {
    match &case.result {
        Ty::Named(owner, _) => Some(owner.clone()),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct TypeSig {
    kind: TypeKind,
    name: String,
    module_id: String,
    type_params: Vec<String>,
    generic_conditions: Vec<GenericConditionSig>,
    with_bounds: Vec<Ty>,
    fields: Vec<FieldSig>,
    methods: HashMap<String, Vec<FunctionSig>>,
    enum_cases: HashMap<String, EnumCaseSig>,
    /// Members read by positional patterns, in order, when the type
    /// declares `unpack(...)`.
    unpack: Option<Vec<String>>,
}

fn expand_aliases_in_function_sig(sig: &mut FunctionSig, aliases: &HashMap<String, TypeAliasDecl>) {
    for condition in &mut sig.generic_conditions {
        match condition {
            GenericConditionSig::Bound { subject, bound } => {
                *subject = expand_aliases_in_ty(subject, aliases, &mut HashSet::new());
                *bound = expand_aliases_in_ty(bound, aliases, &mut HashSet::new());
            }
            GenericConditionSig::Equal { left, right } => {
                *left = expand_aliases_in_ty(left, aliases, &mut HashSet::new());
                *right = expand_aliases_in_ty(right, aliases, &mut HashSet::new());
            }
        }
    }
    for param in &mut sig.params {
        param.ty = expand_aliases_in_ty(&param.ty, aliases, &mut HashSet::new());
    }
    sig.ret = expand_aliases_in_ty(&sig.ret, aliases, &mut HashSet::new());
}

fn expand_aliases_in_type_sig(sig: &mut TypeSig, aliases: &HashMap<String, TypeAliasDecl>) {
    for condition in &mut sig.generic_conditions {
        match condition {
            GenericConditionSig::Bound { subject, bound } => {
                *subject = expand_aliases_in_ty(subject, aliases, &mut HashSet::new());
                *bound = expand_aliases_in_ty(bound, aliases, &mut HashSet::new());
            }
            GenericConditionSig::Equal { left, right } => {
                *left = expand_aliases_in_ty(left, aliases, &mut HashSet::new());
                *right = expand_aliases_in_ty(right, aliases, &mut HashSet::new());
            }
        }
    }
    for bound in &mut sig.with_bounds {
        *bound = expand_aliases_in_ty(bound, aliases, &mut HashSet::new());
    }
    for field in &mut sig.fields {
        field.ty = expand_aliases_in_ty(&field.ty, aliases, &mut HashSet::new());
    }
    for overloads in sig.methods.values_mut() {
        for method in overloads {
            expand_aliases_in_function_sig(method, aliases);
        }
    }
    for case in sig.enum_cases.values_mut() {
        for param in &mut case.params {
            param.ty = expand_aliases_in_ty(&param.ty, aliases, &mut HashSet::new());
        }
        case.result = expand_aliases_in_ty(&case.result, aliases, &mut HashSet::new());
        for overloads in case.methods.values_mut() {
            for method in overloads {
                expand_aliases_in_function_sig(method, aliases);
            }
        }
    }
}

fn canonicalize_nested_type_sig(sig: &mut TypeSig, names: &HashSet<String>) {
    let owner = sig.name.clone();
    for condition in &mut sig.generic_conditions {
        match condition {
            GenericConditionSig::Bound { subject, bound } => {
                canonicalize_nested_ty(subject, &owner, names);
                canonicalize_nested_ty(bound, &owner, names);
            }
            GenericConditionSig::Equal { left, right } => {
                canonicalize_nested_ty(left, &owner, names);
                canonicalize_nested_ty(right, &owner, names);
            }
        }
    }
    for bound in &mut sig.with_bounds {
        canonicalize_nested_ty(bound, &owner, names);
    }
    for field in &mut sig.fields {
        canonicalize_nested_ty(&mut field.ty, &owner, names);
    }
    for overloads in sig.methods.values_mut() {
        for method in overloads {
            for condition in &mut method.generic_conditions {
                match condition {
                    GenericConditionSig::Bound { subject, bound } => {
                        canonicalize_nested_ty(subject, &owner, names);
                        canonicalize_nested_ty(bound, &owner, names);
                    }
                    GenericConditionSig::Equal { left, right } => {
                        canonicalize_nested_ty(left, &owner, names);
                        canonicalize_nested_ty(right, &owner, names);
                    }
                }
            }
            for param in &mut method.params {
                canonicalize_nested_ty(&mut param.ty, &owner, names);
            }
            canonicalize_nested_ty(&mut method.ret, &owner, names);
        }
    }
    for case in sig.enum_cases.values_mut() {
        for param in &mut case.params {
            canonicalize_nested_ty(&mut param.ty, &owner, names);
        }
        canonicalize_nested_ty(&mut case.result, &owner, names);
        for overloads in case.methods.values_mut() {
            for method in overloads {
                for condition in &mut method.generic_conditions {
                    match condition {
                        GenericConditionSig::Bound { subject, bound } => {
                            canonicalize_nested_ty(subject, &owner, names);
                            canonicalize_nested_ty(bound, &owner, names);
                        }
                        GenericConditionSig::Equal { left, right } => {
                            canonicalize_nested_ty(left, &owner, names);
                            canonicalize_nested_ty(right, &owner, names);
                        }
                    }
                }
                for param in &mut method.params {
                    canonicalize_nested_ty(&mut param.ty, &owner, names);
                }
                canonicalize_nested_ty(&mut method.ret, &owner, names);
            }
        }
    }
}

fn canonicalize_nested_ty(ty: &mut Ty, owner: &str, names: &HashSet<String>) {
    match ty {
        Ty::Named(name, args) => {
            for arg in args {
                canonicalize_nested_ty(arg, owner, names);
            }
            if let Some(canonical) =
                lexical_nested_name(owner, name, |candidate| names.contains(candidate))
            {
                *name = canonical;
            }
        }
        Ty::Union(members) => {
            for member in members {
                canonicalize_nested_ty(member, owner, names);
            }
        }
        Ty::Record(fields) => {
            for (_, field) in fields {
                canonicalize_nested_ty(field, owner, names);
            }
        }
        Ty::Function(params, ret) => {
            for param in params {
                canonicalize_nested_ty(param, owner, names);
            }
            canonicalize_nested_ty(ret, owner, names);
        }
        Ty::Unknown | Ty::Wildcard | Ty::Capture(_) | Ty::Never | Ty::TypeParam(_) => {}
    }
}

fn canonicalize_nested_type_ref(reference: &mut TypeRef, owner: &str, names: &HashSet<String>) {
    match reference {
        TypeRef::Named { name, args, .. } => {
            for arg in args {
                canonicalize_nested_type_ref(arg, owner, names);
            }
            if let Some(canonical) =
                lexical_nested_name(owner, name, |candidate| names.contains(candidate))
            {
                *name = canonical;
            }
        }
        TypeRef::Record { fields, .. } => {
            for field in fields {
                canonicalize_nested_type_ref(&mut field.ty, owner, names);
            }
        }
        TypeRef::Function { params, ret, .. } => {
            for param in params {
                canonicalize_nested_type_ref(param, owner, names);
            }
            canonicalize_nested_type_ref(ret, owner, names);
        }
        TypeRef::Union { members, .. } => {
            for member in members {
                canonicalize_nested_type_ref(member, owner, names);
            }
        }
        TypeRef::Wildcard { .. } => {}
    }
}

fn lexical_nested_name(
    owner: &str,
    name: &str,
    mut exists: impl FnMut(&str) -> bool,
) -> Option<String> {
    if name.contains('.') {
        return exists(name).then(|| name.to_string());
    }
    let mut scope = owner;
    loop {
        let candidate = format!("{scope}.{name}");
        if exists(&candidate) {
            return Some(candidate);
        }
        let Some((parent, _)) = scope.rsplit_once('.') else {
            return None;
        };
        scope = parent;
    }
}

fn canonicalize_qualified_function_sig(
    sig: &mut FunctionSig,
    owner: &ModuleInfo,
    modules: &HashMap<PathBuf, ModuleInfo>,
) {
    for condition in &mut sig.generic_conditions {
        match condition {
            GenericConditionSig::Bound { subject, bound } => {
                canonicalize_qualified_ty(subject, owner, modules);
                canonicalize_qualified_ty(bound, owner, modules);
            }
            GenericConditionSig::Equal { left, right } => {
                canonicalize_qualified_ty(left, owner, modules);
                canonicalize_qualified_ty(right, owner, modules);
            }
        }
    }
    for param in &mut sig.params {
        canonicalize_qualified_ty(&mut param.ty, owner, modules);
    }
    canonicalize_qualified_ty(&mut sig.ret, owner, modules);
}

fn canonicalize_qualified_type_sig(
    sig: &mut TypeSig,
    owner: &ModuleInfo,
    modules: &HashMap<PathBuf, ModuleInfo>,
) {
    for condition in &mut sig.generic_conditions {
        match condition {
            GenericConditionSig::Bound { subject, bound } => {
                canonicalize_qualified_ty(subject, owner, modules);
                canonicalize_qualified_ty(bound, owner, modules);
            }
            GenericConditionSig::Equal { left, right } => {
                canonicalize_qualified_ty(left, owner, modules);
                canonicalize_qualified_ty(right, owner, modules);
            }
        }
    }
    for bound in &mut sig.with_bounds {
        canonicalize_qualified_ty(bound, owner, modules);
    }
    for field in &mut sig.fields {
        canonicalize_qualified_ty(&mut field.ty, owner, modules);
    }
    for overloads in sig.methods.values_mut() {
        for method in overloads {
            canonicalize_qualified_function_sig(method, owner, modules);
        }
    }
    for case in sig.enum_cases.values_mut() {
        for param in &mut case.params {
            canonicalize_qualified_ty(&mut param.ty, owner, modules);
        }
        canonicalize_qualified_ty(&mut case.result, owner, modules);
        for overloads in case.methods.values_mut() {
            for method in overloads {
                canonicalize_qualified_function_sig(method, owner, modules);
            }
        }
    }
}

fn canonicalize_qualified_ty(
    ty: &mut Ty,
    owner: &ModuleInfo,
    modules: &HashMap<PathBuf, ModuleInfo>,
) {
    canonicalize_qualified_ty_inner(ty, owner, modules, &mut HashSet::new());
}

fn canonicalize_qualified_ty_inner(
    ty: &mut Ty,
    owner: &ModuleInfo,
    modules: &HashMap<PathBuf, ModuleInfo>,
    visiting: &mut HashSet<(PathBuf, String)>,
) {
    match ty {
        Ty::Named(name, args) => {
            for arg in args.iter_mut() {
                canonicalize_qualified_ty_inner(arg, owner, modules, visiting);
            }
            let (root, suffix) = name
                .split_once('.')
                .map_or((name.as_str(), None), |(root, suffix)| (root, Some(suffix)));
            let resolved = suffix
                .and_then(|member| {
                    let target = owner.imports.get(root).and_then(|path| modules.get(path))?;
                    Some((target, member.to_string()))
                })
                .or_else(|| {
                    let imported = owner.symbol_imports.get(root)?;
                    let target = modules.get(&imported.module_path)?;
                    let member = suffix
                        .map(|suffix| format!("{}.{suffix}", imported.original_name))
                        .unwrap_or_else(|| imported.original_name.clone());
                    target
                        .aliases
                        .contains_key(&member)
                        .then_some((target, member))
                });
            let Some((target, member)) = resolved else {
                return;
            };
            if let Some(alias) = target.aliases.get(&member)
                && args.len() == alias.type_params.len()
            {
                let key = (target.path.clone(), member.clone());
                if !visiting.insert(key.clone()) {
                    *ty = Ty::Unknown;
                    return;
                }
                let params = alias
                    .type_params
                    .iter()
                    .map(|param| param.name.clone())
                    .collect();
                let subst = alias
                    .type_params
                    .iter()
                    .map(|param| param.name.clone())
                    .zip(args.iter().cloned())
                    .collect();
                let converted = substitute_type(&convert_type_ref(&alias.target, &params), &subst);
                let mut expanded =
                    expand_aliases_in_ty(&converted, &target.aliases, &mut HashSet::new());
                canonicalize_qualified_ty_inner(&mut expanded, target, modules, visiting);
                visiting.remove(&key);
                *ty = expanded;
            } else {
                *name = member;
            }
        }
        Ty::Union(members) => {
            for member in members {
                canonicalize_qualified_ty_inner(member, owner, modules, visiting);
            }
        }
        Ty::Record(fields) => {
            for (_, field) in fields {
                canonicalize_qualified_ty_inner(field, owner, modules, visiting);
            }
        }
        Ty::Function(params, ret) => {
            for param in params {
                canonicalize_qualified_ty_inner(param, owner, modules, visiting);
            }
            canonicalize_qualified_ty_inner(ret, owner, modules, visiting);
        }
        Ty::Unknown | Ty::Wildcard | Ty::Capture(_) | Ty::Never | Ty::TypeParam(_) => {}
    }
}

fn expand_aliases_in_ty(
    ty: &Ty,
    aliases: &HashMap<String, TypeAliasDecl>,
    visiting: &mut HashSet<String>,
) -> Ty {
    match ty {
        Ty::Named(name, args) if aliases.contains_key(name) => {
            let alias = &aliases[name];
            if args.len() != alias.type_params.len() {
                return Ty::Unknown;
            }
            let args = args
                .iter()
                .map(|arg| expand_aliases_in_ty(arg, aliases, visiting))
                .collect::<Vec<_>>();
            if !visiting.insert(name.clone()) {
                return ty.clone();
            }
            let params = alias
                .type_params
                .iter()
                .map(|param| param.name.clone())
                .collect();
            let subst = alias
                .type_params
                .iter()
                .map(|param| param.name.clone())
                .zip(args)
                .collect();
            let target = substitute_type(&convert_type_ref(&alias.target, &params), &subst);
            let expanded = expand_aliases_in_ty(&target, aliases, visiting);
            visiting.remove(name);
            expanded
        }
        Ty::Named(name, args) => Ty::Named(
            name.clone(),
            args.iter()
                .map(|arg| expand_aliases_in_ty(arg, aliases, visiting))
                .collect(),
        ),
        Ty::Union(members) => Ty::union(
            members
                .iter()
                .map(|member| expand_aliases_in_ty(member, aliases, visiting)),
        ),
        Ty::Record(fields) => Ty::Record(
            fields
                .iter()
                .map(|(name, ty)| (name.clone(), expand_aliases_in_ty(ty, aliases, visiting)))
                .collect(),
        ),
        Ty::Function(params, ret) => Ty::Function(
            params
                .iter()
                .map(|param| expand_aliases_in_ty(param, aliases, visiting))
                .collect(),
            Box::new(expand_aliases_in_ty(ret, aliases, visiting)),
        ),
        _ => ty.clone(),
    }
}

fn module_identity(path: &Path, program: &Program) -> String {
    program
        .module
        .as_ref()
        .map(|module| module.name.clone())
        .unwrap_or_else(|| path.display().to_string())
}

#[derive(Debug, Clone, Default)]
struct ModuleInfo {
    path: PathBuf,
    display_path: String,
    module_id: String,
    program: Program,
    source: crate::resolver::ModuleSource,
    imports: HashMap<String, PathBuf>,
    symbol_imports: HashMap<String, ImportedSymbol>,
    extension_imports: Vec<PathBuf>,
    functions: HashMap<String, Vec<FunctionSig>>,
    types: HashMap<String, TypeSig>,
    objects: HashMap<String, TypeSig>,
    aliases: HashMap<String, TypeAliasDecl>,
    type_visibilities: HashMap<String, Visibility>,
    extensions: HashMap<String, HashMap<String, Vec<FunctionSig>>>,
    global_binding_stmts: Vec<crate::ast::BindingStmt>,
}

impl ModuleInfo {
    fn from_loaded(module: &LoadedModule) -> Self {
        let mut info = Self {
            path: module.path.clone(),
            display_path: module.display_path.clone(),
            module_id: module_identity(&module.path, &module.program),
            program: module.program.clone(),
            source: module.source,
            imports: module.imports.clone(),
            symbol_imports: module.symbol_imports.clone(),
            extension_imports: module.extension_imports.clone(),
            functions: HashMap::new(),
            types: HashMap::new(),
            objects: HashMap::new(),
            aliases: HashMap::new(),
            type_visibilities: HashMap::new(),
            extensions: HashMap::new(),
            global_binding_stmts: Vec::new(),
        };
        info.collect_items();
        info
    }

    fn from_program(display_path: &str, program: &Program) -> Self {
        let path = PathBuf::from(display_path);
        let mut info = Self {
            module_id: module_identity(&path, program),
            path,
            display_path: display_path.to_string(),
            program: program.clone(),
            source: crate::resolver::ModuleSource::Source,
            imports: HashMap::new(),
            symbol_imports: HashMap::new(),
            extension_imports: Vec::new(),
            functions: HashMap::new(),
            types: HashMap::new(),
            objects: HashMap::new(),
            aliases: HashMap::new(),
            type_visibilities: HashMap::new(),
            extensions: HashMap::new(),
            global_binding_stmts: Vec::new(),
        };
        info.collect_items();
        info
    }

    fn collect_items(&mut self) {
        let items = self.program.items.clone();

        // Collect aliases first so signatures do not depend on declaration order.
        for item in &items {
            match item {
                Item::TypeAlias(alias) => {
                    self.aliases.insert(alias.name.clone(), alias.clone());
                    self.type_visibilities
                        .insert(alias.name.clone(), alias.visibility);
                }
                Item::Type(decl) => {
                    self.type_visibilities
                        .insert(decl.name.clone(), decl.visibility);
                }
                _ => {}
            }
        }

        for item in &items {
            match item {
                Item::Function(function) => {
                    self.functions
                        .entry(function.name.clone())
                        .or_default()
                        .push(function_sig_from_function(function, &[]));
                }
                Item::Type(decl) => {
                    let mut sig = type_sig_from_decl(decl);
                    sig.module_id = self.module_id.clone();
                    if decl.kind == TypeKind::Object {
                        self.objects.insert(decl.name.clone(), sig);
                    } else {
                        self.types.insert(decl.name.clone(), sig);
                    }
                }
                Item::TypeAlias(_) => {}
                Item::Statement(Stmt::Binding(binding)) => {
                    self.global_binding_stmts.push(binding.clone());
                }
                Item::Extension(block) => {
                    self.collect_extension(block);
                }
                _ => {}
            }
        }

        self.canonicalize_nested_types_in_signatures();
        self.expand_aliases_in_signatures();
    }

    fn effective_type_visibility(&self, name: &str) -> Option<Visibility> {
        let mut visibility = *self.type_visibilities.get(name)?;
        let mut path = name;
        while let Some((parent, _)) = path.rsplit_once('.') {
            let parent_visibility = *self.type_visibilities.get(parent)?;
            visibility = restricted_visibility(visibility, parent_visibility);
            path = parent;
        }
        Some(visibility)
    }

    fn canonicalize_nested_types_in_signatures(&mut self) {
        let names = self
            .types
            .keys()
            .chain(self.objects.keys())
            .chain(self.aliases.keys())
            .cloned()
            .collect::<HashSet<_>>();
        for (name, alias) in &mut self.aliases {
            if let Some((owner, _)) = name.rsplit_once('.') {
                let mut names = names.clone();
                for param in &alias.type_params {
                    names.retain(|name| name.rsplit('.').next() != Some(param.name.as_str()));
                }
                canonicalize_nested_type_ref(&mut alias.target, owner, &names);
                for param in &mut alias.type_params {
                    for bound in &mut param.bounds {
                        canonicalize_nested_type_ref(bound, owner, &names);
                    }
                }
                for condition in &mut alias.type_conditions {
                    match condition {
                        GenericCondition::Bound { subject, bound, .. } => {
                            canonicalize_nested_type_ref(subject, owner, &names);
                            canonicalize_nested_type_ref(bound, owner, &names);
                        }
                        GenericCondition::Equal { left, right, .. } => {
                            canonicalize_nested_type_ref(left, owner, &names);
                            canonicalize_nested_type_ref(right, owner, &names);
                        }
                    }
                }
            }
        }
        for sig in self.types.values_mut().chain(self.objects.values_mut()) {
            canonicalize_nested_type_sig(sig, &names);
        }
    }

    fn expand_aliases_in_signatures(&mut self) {
        let aliases = self.aliases.clone();
        for overloads in self.functions.values_mut() {
            for sig in overloads {
                expand_aliases_in_function_sig(sig, &aliases);
            }
        }
        for sig in self.types.values_mut().chain(self.objects.values_mut()) {
            expand_aliases_in_type_sig(sig, &aliases);
        }
        for methods in self.extensions.values_mut() {
            for overloads in methods.values_mut() {
                for sig in overloads {
                    expand_aliases_in_function_sig(sig, &aliases);
                }
            }
        }
    }

    fn collect_extension(&mut self, block: &ExtensionBlock) {
        let Some(target_name) = type_ref_named_name(&block.target) else {
            return;
        };
        let target_type_params = impl_target_type_params(&block.target);
        let methods = self.extensions.entry(target_name.to_string()).or_default();
        for method in &block.methods {
            methods
                .entry(method.name.clone())
                .or_default()
                .push(function_sig_from_method(method, &target_type_params));
        }
    }

    fn canonicalize_qualified_types_in_signatures(
        &mut self,
        modules: &HashMap<PathBuf, ModuleInfo>,
    ) {
        let owner = self.clone();
        for overloads in self.functions.values_mut() {
            for sig in overloads {
                canonicalize_qualified_function_sig(sig, &owner, modules);
            }
        }
        for sig in self.types.values_mut().chain(self.objects.values_mut()) {
            canonicalize_qualified_type_sig(sig, &owner, modules);
        }

        let mut extensions = HashMap::new();
        for (target, mut methods) in std::mem::take(&mut self.extensions) {
            for overloads in methods.values_mut() {
                for sig in overloads {
                    canonicalize_qualified_function_sig(sig, &owner, modules);
                }
            }
            let mut target_ty = Ty::Named(target.clone(), Vec::new());
            canonicalize_qualified_ty(&mut target_ty, &owner, modules);
            let target = match target_ty {
                Ty::Named(name, _) => name,
                _ => target,
            };
            extensions
                .entry(target)
                .or_insert_with(HashMap::new)
                .extend(methods);
        }
        self.extensions = extensions;
    }
}

#[derive(Debug, Clone, Default)]
struct AmbientInfo {
    functions: HashMap<String, Vec<FunctionSig>>,
    types: HashMap<String, TypeSig>,
    objects: HashMap<String, TypeSig>,
    aliases: HashMap<String, TypeAliasDecl>,
    enum_cases: HashMap<String, Vec<EnumCaseSig>>,
    extensions: HashMap<String, HashMap<String, Vec<FunctionSig>>>,
}

impl AmbientInfo {
    fn from_declarations(program: &Program) -> Self {
        let mut ambient = AmbientInfo::default();
        {
            let module = ModuleInfo::from_program("<stdlib>", program);
            for (name, overloads) in module.functions.clone() {
                let visible = overloads
                    .into_iter()
                    .filter(|function| function.visibility == Visibility::Default)
                    .collect::<Vec<_>>();
                if !visible.is_empty() {
                    ambient.functions.insert(name, visible);
                }
            }
            for (target, methods) in module.extensions.clone() {
                let target_methods = ambient.extensions.entry(target).or_default();
                for (name, overloads) in methods {
                    target_methods.entry(name).or_default().extend(
                        overloads
                            .into_iter()
                            .filter(|method| method.visibility == Visibility::Default),
                    );
                }
            }
            for (name, sig) in module.types {
                for (case_name, case_sig) in &sig.enum_cases {
                    ambient
                        .enum_cases
                        .entry(case_name.clone())
                        .or_default()
                        .push(case_sig.clone());
                }
                ambient.types.insert(name, sig);
            }
            for (name, sig) in module.objects {
                ambient.objects.insert(name, sig);
            }
            ambient.aliases.extend(module.aliases);
        }

        if let Some(os) = ambient.objects.get("OS") {
            for builtin in ["print", "println", "printf"] {
                if let Some(sigs) = os.methods.get(builtin) {
                    ambient.functions.insert(builtin.to_string(), sigs.clone());
                }
            }
        }

        ambient
    }
}

fn type_kind_label(kind: TypeKind) -> &'static str {
    kind.label()
}

fn visibility_label(visibility: Visibility) -> &'static str {
    match visibility {
        Visibility::Default => "public",
        Visibility::Internal => "internal",
        Visibility::Private => "private",
    }
}

fn visibility_rank(visibility: Visibility) -> u8 {
    match visibility {
        Visibility::Private => 0,
        Visibility::Internal => 1,
        Visibility::Default => 2,
    }
}

fn restricted_visibility(left: Visibility, right: Visibility) -> Visibility {
    if visibility_rank(left) <= visibility_rank(right) {
        left
    } else {
        right
    }
}

fn custom_constructor_error(sig: &TypeSig) -> String {
    match sig.kind {
        TypeKind::Mixin => format!("mixin '{}' can declare custom constructors", sig.name),
        TypeKind::Annotation => format!(
            "only classes and mixins can declare custom constructors; annotation '{}' cannot declare constructors",
            sig.name
        ),
        TypeKind::Record => format!(
            "only classes and mixins can declare custom constructors; shape '{}' uses structural brace construction",
            sig.name
        ),
        TypeKind::Enum => format!(
            "only classes and mixins can declare custom constructors; declared union '{}' uses variants for construction",
            sig.name
        ),
        TypeKind::Interface => format!(
            "only classes and mixins can declare custom constructors; interface '{}' cannot declare constructors",
            sig.name
        ),
        TypeKind::Object => format!(
            "only classes and mixins can declare custom constructors; object '{}' declares one object value",
            sig.name
        ),
        TypeKind::Class => format!("class '{}' can declare custom constructors", sig.name),
    }
}

fn is_builtin_primitive_type_name(name: &str) -> bool {
    crate::stdlib::is_primitive(name)
}

fn primitive_implementation_diagnostic(name: &str, span: crate::source::Span) -> Diagnostic {
    Diagnostic::error(
        "invalid_primitive_implementation",
        format!("primitive type '{name}' is closed and cannot be used as an implementation target"),
        span,
    )
    .with_help(format!(
        "remove 'with {name}'; only built-in runtime values can have type '{name}'"
    ))
}

fn builtin_extension_type_sig(name: &str) -> Option<TypeSig> {
    if !is_builtin_primitive_type_name(name) {
        return None;
    }
    let declaration = &crate::stdlib::descriptor(name)?.declaration;
    let mut sig = type_sig_from_decl(declaration);
    sig.module_id = "<stdlib>".to_string();
    Some(sig)
}

#[derive(Debug, Clone, Default)]
struct World {
    modules: HashMap<PathBuf, ModuleInfo>,
    order: Vec<PathBuf>,
    ambient: AmbientInfo,
    checked_globals: HashMap<PathBuf, HashMap<String, ValueInfo>>,
    root_module: Option<ModuleInfo>,
}

impl World {
    fn from_program(program: &Program) -> Self {
        let mut world = Self {
            ambient: default_inline_ambient(),
            root_module: Some(ModuleInfo::from_program("<memory>", program)),
            ..Self::default()
        };
        world.compose_mixin_signatures();
        world
    }

    fn from_graph(graph: ModuleGraph, root: PathBuf) -> Result<Self, String> {
        let ambient = default_inline_ambient();
        let mut modules = HashMap::new();
        for (path, loaded) in graph.modules {
            modules.insert(path, ModuleInfo::from_loaded(&loaded));
        }
        let module_snapshot = modules.clone();
        for module in modules.values_mut() {
            module.canonicalize_qualified_types_in_signatures(&module_snapshot);
        }
        let mut visited = HashSet::new();
        let mut order = Vec::new();
        collect_module_order(
            &ModuleGraph {
                modules: modules
                    .iter()
                    .map(|(path, module)| {
                        (
                            path.clone(),
                            LoadedModule {
                                path: module.path.clone(),
                                display_path: module.display_path.clone(),
                                program: module.program.clone(),
                                source: crate::resolver::ModuleSource::Source,
                                typecheck_only_types: HashSet::new(),
                                imports: module.imports.clone(),
                                symbol_imports: module.symbol_imports.clone(),
                                extension_imports: module.extension_imports.clone(),
                                dependencies: Vec::new(),
                            },
                        )
                    })
                    .collect(),
            },
            &root,
            &mut visited,
            &mut order,
        );
        // The helper above depends on dependency edges on LoadedModule. Rebuild a
        // correct order directly from the already-loaded modules.
        if order.len() != modules.len() {
            order.clear();
            let mut seen = HashSet::new();
            visit_order(&modules, &root, &mut seen, &mut order);
        }
        let mut world = Self {
            modules,
            order,
            ambient,
            checked_globals: HashMap::new(),
            root_module: None,
        };
        world.compose_mixin_signatures();
        Ok(world)
    }

    fn compose_mixin_signatures(&mut self) {
        let mut additions = Vec::new();
        for module in self.modules.values().chain(self.root_module.iter()) {
            let mut checker = Checker::new(self, module);
            for item in &module.program.items {
                let Item::Type(decl) = item else { continue };
                if decl.kind != TypeKind::Class {
                    continue;
                }
                checker.current_type_paths.push(decl.name.clone());
                checker.push_ast_type_params(&decl.type_params, &decl.type_conditions);
                let mut methods = module.types[&decl.name].methods.clone();
                let mut fields = module.types[&decl.name].fields.clone();
                for (adoption, mixin, subst) in checker.mixin_uses(decl) {
                    for mut field in mixin.fields {
                        field.ty = substitute_type(&field.ty, &subst);
                        field.from_mixin = true;
                        field.has_initializer = true;
                        fields.push(field);
                    }
                    for (name, overloads) in mixin.methods {
                        if name == "new" {
                            continue;
                        }
                        for method in overloads {
                            let method = instantiate_function_sig(method, &subst);
                            if let Some(alias) = &adoption.alias {
                                let mut original = method.clone();
                                original.visibility = Visibility::Private;
                                methods
                                    .entry(crate::mixins::aliases::member_name(&alias.name, &name))
                                    .or_default()
                                    .push(original);
                            }
                            let target = methods.entry(name.clone()).or_default();
                            if !target.iter().any(|existing| {
                                mixin_signature_key(&name, existing)
                                    == mixin_signature_key(&name, &method)
                            }) {
                                target.push(method);
                            }
                        }
                    }
                }
                additions.push((module.path.clone(), decl.name.clone(), methods, fields));
                checker.pop_type_params();
                checker.current_type_paths.pop();
            }
        }
        for (path, name, methods, fields) in additions {
            let module = self.modules.get_mut(&path).or_else(|| {
                self.root_module
                    .as_mut()
                    .filter(|module| module.path == path)
            });
            if let Some(sig) = module.and_then(|module| module.types.get_mut(&name)) {
                sig.methods = methods;
                sig.fields = fields;
            }
        }
    }

    fn lookup_module_alias<'a>(
        &'a self,
        module: &ModuleInfo,
        alias: &str,
    ) -> Option<&'a ModuleInfo> {
        let path = module.imports.get(alias)?;
        self.modules.get(path)
    }

    fn lookup_imported_function(
        &self,
        module: &ModuleInfo,
        name: &str,
    ) -> Option<Vec<FunctionSig>> {
        let imported = module.symbol_imports.get(name)?;
        if imported.kind != ImportedKind::Function {
            return None;
        }
        let source = self.modules.get(&imported.module_path)?;
        if let Some(object_name) = imported.object_name.as_deref() {
            let object = source.objects.get(object_name)?;
            return object.methods.get(&imported.original_name).cloned();
        }
        source.functions.get(&imported.original_name).cloned()
    }

    fn lookup_imported_type(&self, module: &ModuleInfo, name: &str) -> Option<TypeSig> {
        let (import_name, suffix) = name
            .split_once('.')
            .map_or((name, None), |(root, suffix)| (root, Some(suffix)));
        let imported = module.symbol_imports.get(import_name)?;
        let original_name = suffix
            .map(|suffix| format!("{}.{}", imported.original_name, suffix))
            .unwrap_or_else(|| imported.original_name.clone());
        if suffix.is_some()
            && matches!(
                imported.kind,
                ImportedKind::Type | ImportedKind::Interface | ImportedKind::Object
            )
        {
            let source = self.modules.get(&imported.module_path)?;
            return source
                .types
                .get(&original_name)
                .cloned()
                .or_else(|| source.objects.get(&original_name).cloned());
        }
        match imported.kind {
            ImportedKind::Type | ImportedKind::Interface => self
                .modules
                .get(&imported.module_path)?
                .types
                .get(&original_name)
                .cloned(),
            ImportedKind::Object => self
                .modules
                .get(&imported.module_path)?
                .objects
                .get(&original_name)
                .cloned(),
            _ => None,
        }
    }

    fn lookup_imported_alias(
        &self,
        module: &ModuleInfo,
        name: &str,
    ) -> Option<(PathBuf, String, TypeAliasDecl)> {
        let (import_name, suffix) = name
            .split_once('.')
            .map_or((name, None), |(root, suffix)| (root, Some(suffix)));
        let imported = module.symbol_imports.get(import_name)?;
        let original_name = suffix
            .map(|suffix| format!("{}.{}", imported.original_name, suffix))
            .unwrap_or_else(|| imported.original_name.clone());
        if suffix.is_some()
            && !matches!(
                imported.kind,
                ImportedKind::Type | ImportedKind::Interface | ImportedKind::Object
            )
            || suffix.is_none() && imported.kind != ImportedKind::TypeAlias
        {
            return None;
        }
        let source = self.modules.get(&imported.module_path)?;
        source
            .aliases
            .get(&original_name)
            .cloned()
            .map(|target| (source.path.clone(), original_name, target))
    }

    fn lookup_imported_global(&self, module: &ModuleInfo, name: &str) -> Option<ValueInfo> {
        let imported = module.symbol_imports.get(name)?;
        if imported.kind != ImportedKind::Value {
            return None;
        }
        self.checked_globals
            .get(&imported.module_path)?
            .get(&imported.original_name)
            .cloned()
    }

    fn lookup_bare_enum_cases(&self, module: &ModuleInfo, name: &str) -> Vec<NamedEnumCaseSig> {
        let mut local = module
            .types
            .values()
            .filter_map(|sig| {
                sig.enum_cases
                    .get(name)
                    .cloned()
                    .map(|case| NamedEnumCaseSig {
                        owner: sig.name.clone(),
                        case,
                    })
            })
            .collect::<Vec<_>>();
        if !local.is_empty() {
            local.sort_by(|left, right| left.owner.cmp(&right.owner));
            return local;
        }

        if let Some(imported) = module.symbol_imports.get(name)
            && imported.kind == ImportedKind::UnionAlternative
            && let Some(owner) = imported.object_name.as_deref()
            && let Some(case) = self
                .modules
                .get(&imported.module_path)
                .and_then(|source| source.types.get(owner))
                .and_then(|sig| sig.enum_cases.get(&imported.original_name))
        {
            return vec![NamedEnumCaseSig {
                owner: owner.to_string(),
                case: case.clone(),
            }];
        }

        let mut ambient = self
            .ambient
            .enum_cases
            .get(name)
            .into_iter()
            .flatten()
            .cloned()
            .map(|case| NamedEnumCaseSig {
                owner: enum_case_result_owner(&case).unwrap_or_default(),
                case,
            })
            .collect::<Vec<_>>();
        ambient.sort_by(|left, right| left.owner.cmp(&right.owner));
        ambient
    }

    fn lookup_enum_case(&self, module: &ModuleInfo, name: &str) -> Option<EnumCaseSig> {
        let mut candidates = self.lookup_bare_enum_cases(module, name);
        (candidates.len() == 1).then(|| candidates.remove(0).case)
    }

    fn ambiguous_enum_case_owners(&self, module: &ModuleInfo, name: &str) -> Vec<String> {
        let candidates = self.lookup_bare_enum_cases(module, name);
        if candidates.len() < 2 {
            return Vec::new();
        }
        candidates
            .into_iter()
            .map(|candidate| candidate.owner)
            .collect()
    }

    fn extension_method_sigs(
        &self,
        module: &ModuleInfo,
        type_name: &str,
        method: &str,
    ) -> Vec<FunctionSig> {
        let mut out = Vec::new();
        if let Some(methods) = self
            .ambient
            .extensions
            .get(type_name)
            .and_then(|methods| methods.get(method))
        {
            out.extend(methods.clone());
        }
        if let Some(methods) = module
            .extensions
            .get(type_name)
            .and_then(|methods| methods.get(method))
        {
            out.extend(methods.clone());
        }
        for import_path in &module.extension_imports {
            let Some(imported) = self.modules.get(import_path) else {
                continue;
            };
            if let Some(methods) = imported
                .extensions
                .get(type_name)
                .and_then(|methods| methods.get(method))
            {
                out.extend(methods.clone());
            }
        }
        out
    }
}

fn visit_order(
    modules: &HashMap<PathBuf, ModuleInfo>,
    root: &Path,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    let root_buf = root.to_path_buf();
    if !seen.insert(root_buf.clone()) {
        return;
    }
    let Some(module) = modules.get(&root_buf) else {
        return;
    };
    for dep in module.imports.values() {
        visit_order(modules, dep, seen, out);
    }
    for imported in module.symbol_imports.values() {
        visit_order(modules, &imported.module_path, seen, out);
    }
    out.push(root_buf);
}

struct Checker<'a> {
    world: &'a World,
    module: &'a ModuleInfo,
    diagnostics: Vec<Diagnostic>,
    warnings: Vec<Diagnostic>,
    scopes: Vec<HashMap<String, ValueInfo>>,
    mutable_bindings: Vec<HashMap<String, MutableBindingUsage>>,
    type_params: Vec<TypeParamScope>,
    current_return: Ty,
    current_owner: Option<TypeSig>,
    current_method: Option<String>,
    current_getter: bool,
    mixin_initialized_fields: Option<(String, HashSet<String>)>,
    current_extension_target: Option<String>,
    callable_depth: usize,
    local_functions_allowed: bool,
    loop_depth: usize,
    defer_depth: usize,
    /// Open loop expressions whose bodies may `yield`; see `YieldFrame`.
    yield_frames: Vec<YieldFrame>,
    checked_types: CheckedTypes,
    /// Local functions with omitted parameter types, specialized per use.
    local_templates: Vec<LocalTemplate>,
    /// Return types seen while checking a local function declared `-> _`;
    /// `None` outside such a function.
    inferred_returns: Option<Vec<Ty>>,
    /// Set by the local function statement just before `check_function` so the
    /// function may spell its return type `_`.
    checking_local_function: bool,
    /// True while a template specialization's body is being checked, so the
    /// per-span return record is not overwritten by each combination.
    specializing_template: bool,
    /// Set while a template body is checked on trial to learn how it calls
    /// one parameter; see `infer_parameter_call_types`.
    call_probe: Option<CallProbe>,
    next_capture_id: usize,
    capture_labels: HashMap<usize, String>,
    globals: HashMap<String, ValueInfo>,
    anonymous_types: HashMap<String, TypeSig>,
    current_type_paths: Vec<String>,
    reported_member_name_collisions: HashSet<String>,
}

impl<'a> Checker<'a> {
    fn new(world: &'a World, module: &'a ModuleInfo) -> Self {
        Self {
            world,
            module,
            diagnostics: Vec::new(),
            warnings: Vec::new(),
            scopes: Vec::new(),
            mutable_bindings: Vec::new(),
            type_params: Vec::new(),
            current_return: Ty::Unknown,
            current_owner: None,
            current_method: None,
            current_getter: false,
            mixin_initialized_fields: None,
            current_extension_target: None,
            callable_depth: 0,
            local_functions_allowed: false,
            loop_depth: 0,
            yield_frames: Vec::new(),
            checked_types: CheckedTypes::default(),
            local_templates: Vec::new(),
            inferred_returns: None,
            checking_local_function: false,
            specializing_template: false,
            call_probe: None,
            defer_depth: 0,
            next_capture_id: 0,
            capture_labels: HashMap::new(),
            globals: HashMap::new(),
            anonymous_types: HashMap::new(),
            current_type_paths: Vec::new(),
            reported_member_name_collisions: HashSet::new(),
        }
    }

    fn check_module(&mut self) {
        if self.module.source == crate::resolver::ModuleSource::Library {
            return;
        }
        self.check_global_bindings();
        self.check_api_type_visibility();
        for item in &self.module.program.items {
            match item {
                Item::Function(function) => {
                    self.check_function(function);
                }
                Item::TypeAlias(alias) => self.check_type_alias(alias),
                Item::Type(decl) => self.check_type_decl(decl),
                Item::Extension(block) => self.check_extension(block),
                _ => {}
            }
        }
        self.check_constructor_delegation_cycles();
    }

    fn check_api_type_visibility(&mut self) {
        let items = self.module.program.items.clone();
        for item in &items {
            match item {
                Item::Function(function) => {
                    self.check_callable_api_type_visibility(
                        function.visibility,
                        &format!("function '{}'", function.name),
                        &function.type_params,
                        &function.type_conditions,
                        &function.params,
                        function.return_type.as_ref(),
                        None,
                    );
                }
                Item::TypeAlias(alias) => {
                    let Some(exposure) = self.module.effective_type_visibility(&alias.name) else {
                        continue;
                    };
                    let names = alias
                        .type_params
                        .iter()
                        .map(|param| param.name.clone())
                        .collect();
                    let api = format!("type alias '{}'", alias.name);
                    let owner = alias.name.rsplit_once('.').map(|(owner, _)| owner);
                    self.check_api_generic_clause(
                        &alias.type_params,
                        &alias.type_conditions,
                        exposure,
                        &api,
                        &names,
                        owner,
                    );
                    self.check_api_type_ref(&alias.target, exposure, &api, &names, owner);
                }
                Item::Type(decl) => self.check_type_api_visibility(decl),
                Item::Statement(Stmt::Binding(binding)) => {
                    if binding.visibility == Visibility::Private {
                        continue;
                    }
                    for local in &binding.bindings {
                        let api = format!("binding '{}'", local.name);
                        if let Some(reference) = &local.ty {
                            self.check_api_type_ref(
                                reference,
                                binding.visibility,
                                &api,
                                &HashSet::new(),
                                None,
                            );
                        } else if let Some(info) = self.globals.get(&local.name) {
                            let ty = info.ty.clone();
                            self.check_api_ty(&ty, binding.visibility, &api, local.span);
                        }
                    }
                }
                Item::Extension(_) | Item::Statement(_) => {}
            }
        }
    }

    fn check_type_api_visibility(&mut self, decl: &TypeDecl) {
        let Some(owner_exposure) = self.module.effective_type_visibility(&decl.name) else {
            return;
        };
        if owner_exposure == Visibility::Private {
            return;
        }

        let owner_type_params = decl
            .type_params
            .iter()
            .map(|param| param.name.clone())
            .collect::<HashSet<_>>();
        let api = format!("{} '{}'", type_kind_label(decl.kind), decl.name);
        self.check_api_generic_clause(
            &decl.type_params,
            &decl.type_conditions,
            owner_exposure,
            &api,
            &owner_type_params,
            Some(&decl.name),
        );
        for member in &decl.members {
            match member {
                TypeMember::Field(field) => {
                    let exposure = restricted_visibility(owner_exposure, field.visibility);
                    if exposure == Visibility::Private {
                        continue;
                    }
                    if let Some(reference) = &field.ty {
                        self.check_api_type_ref(
                            reference,
                            exposure,
                            &format!("field '{}.{}'", decl.name, field.name),
                            &owner_type_params,
                            Some(&decl.name),
                        );
                    }
                }
                TypeMember::Method(method) => {
                    let exposure = restricted_visibility(owner_exposure, method.visibility);
                    let label = if method.name == "new" {
                        format!("constructor for '{}'", decl.name)
                    } else if method.getter {
                        format!("getter '{}.{}'", decl.name, method.name)
                    } else {
                        format!("method '{}.{}'", decl.name, method.name)
                    };
                    self.check_callable_api_type_visibility(
                        exposure,
                        &label,
                        &method.type_params,
                        &method.type_conditions,
                        &method.params,
                        method.return_type.as_ref(),
                        Some((&owner_type_params, decl.name.as_str())),
                    );
                }
                TypeMember::Case(case) => {
                    for field in &case.fields {
                        if let Some(reference) = &field.ty {
                            self.check_api_type_ref(
                                reference,
                                owner_exposure,
                                &format!(
                                    "declared-union alternative '{}.{}'",
                                    decl.name, case.name
                                ),
                                &owner_type_params,
                                Some(&decl.name),
                            );
                        }
                    }
                    for method in &case.methods {
                        let exposure = restricted_visibility(owner_exposure, method.visibility);
                        let label = if method.getter {
                            format!("getter '{}.{}.{}'", decl.name, case.name, method.name)
                        } else {
                            format!("method '{}.{}.{}'", decl.name, case.name, method.name)
                        };
                        self.check_callable_api_type_visibility(
                            exposure,
                            &label,
                            &method.type_params,
                            &method.type_conditions,
                            &method.params,
                            method.return_type.as_ref(),
                            Some((&owner_type_params, decl.name.as_str())),
                        );
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_callable_api_type_visibility(
        &mut self,
        exposure: Visibility,
        api: &str,
        type_params: &[TypeParam],
        conditions: &[GenericCondition],
        params: &[Param],
        return_type: Option<&TypeRef>,
        owner: Option<(&HashSet<String>, &str)>,
    ) {
        if exposure == Visibility::Private {
            return;
        }
        let mut names = owner.map(|(names, _)| names.clone()).unwrap_or_default();
        names.extend(type_params.iter().map(|param| param.name.clone()));
        let owner_name = owner.map(|(_, name)| name);
        self.check_api_generic_clause(type_params, conditions, exposure, api, &names, owner_name);
        for param in params {
            if let Some(reference) = &param.ty {
                self.check_api_type_ref(reference, exposure, api, &names, owner_name);
            }
        }
        if let Some(reference) = return_type {
            self.check_api_type_ref(reference, exposure, api, &names, owner_name);
        }
    }

    fn check_api_generic_clause(
        &mut self,
        params: &[TypeParam],
        conditions: &[GenericCondition],
        exposure: Visibility,
        api: &str,
        type_params: &HashSet<String>,
        owner: Option<&str>,
    ) {
        for param in params {
            for bound in &param.bounds {
                self.check_api_type_ref(bound, exposure, api, type_params, owner);
            }
        }
        for condition in conditions {
            match condition {
                GenericCondition::Bound { subject, bound, .. } => {
                    self.check_api_type_ref(subject, exposure, api, type_params, owner);
                    self.check_api_type_ref(bound, exposure, api, type_params, owner);
                }
                GenericCondition::Equal { left, right, .. } => {
                    self.check_api_type_ref(left, exposure, api, type_params, owner);
                    self.check_api_type_ref(right, exposure, api, type_params, owner);
                }
            }
        }
    }

    fn check_api_type_ref(
        &mut self,
        reference: &TypeRef,
        exposure: Visibility,
        api: &str,
        type_params: &HashSet<String>,
        owner: Option<&str>,
    ) {
        match reference {
            TypeRef::Wildcard { .. } => {}
            TypeRef::Named { name, args, span } => {
                if !type_params.contains(name)
                    && let Some((visibility, declared_name)) =
                        self.named_type_visibility(name, owner)
                    && visibility_rank(visibility) < visibility_rank(exposure)
                {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "inaccessible_type_in_api",
                            format!(
                                "{} API {} exposes {} type '{}'",
                                visibility_label(exposure),
                                api,
                                visibility_label(visibility),
                                declared_name
                            ),
                            *span,
                        )
                        .with_help(format!(
                            "make '{}' at least {}, or reduce the visibility of {}",
                            declared_name,
                            visibility_label(exposure),
                            api
                        )),
                    );
                }
                for arg in args {
                    self.check_api_type_ref(arg, exposure, api, type_params, owner);
                }
            }
            TypeRef::Record { fields, .. } => {
                for field in fields {
                    self.check_api_type_ref(&field.ty, exposure, api, type_params, owner);
                }
            }
            TypeRef::Function { params, ret, .. } => {
                for param in params {
                    self.check_api_type_ref(param, exposure, api, type_params, owner);
                }
                self.check_api_type_ref(ret, exposure, api, type_params, owner);
            }
            TypeRef::Union { members, .. } => {
                for member in members {
                    self.check_api_type_ref(member, exposure, api, type_params, owner);
                }
            }
        }
    }

    fn check_api_ty(
        &mut self,
        ty: &Ty,
        exposure: Visibility,
        api: &str,
        span: crate::source::Span,
    ) {
        match ty {
            Ty::Named(name, args) => {
                if let Some((visibility, declared_name)) = self.named_type_visibility(name, None)
                    && visibility_rank(visibility) < visibility_rank(exposure)
                {
                    self.add_error(
                        "inaccessible_type_in_api",
                        format!(
                            "{} API {} exposes {} type '{}'",
                            visibility_label(exposure),
                            api,
                            visibility_label(visibility),
                            declared_name
                        ),
                        span,
                    );
                }
                for arg in args {
                    self.check_api_ty(arg, exposure, api, span);
                }
            }
            Ty::Union(fields) => {
                for field in fields {
                    self.check_api_ty(field, exposure, api, span);
                }
            }
            Ty::Record(fields) => {
                for (_, field) in fields {
                    self.check_api_ty(field, exposure, api, span);
                }
            }
            Ty::Function(params, ret) => {
                for param in params {
                    self.check_api_ty(param, exposure, api, span);
                }
                self.check_api_ty(ret, exposure, api, span);
            }
            Ty::Wildcard | Ty::Capture(_) | Ty::TypeParam(_) | Ty::Never | Ty::Unknown => {}
        }
    }

    fn named_type_visibility(
        &self,
        name: &str,
        owner: Option<&str>,
    ) -> Option<(Visibility, String)> {
        if let Some(visibility) = self.module.effective_type_visibility(name) {
            return Some((visibility, name.to_string()));
        }

        if !name.contains('.')
            && let Some(owner) = owner
            && let Some(candidate) = lexical_nested_name(owner, name, |candidate| {
                self.module.type_visibilities.contains_key(candidate)
            })
            && let Some(visibility) = self.module.effective_type_visibility(&candidate)
        {
            return Some((visibility, candidate));
        }

        let (root, suffix) = name
            .split_once('.')
            .map_or((name, None), |(root, suffix)| (root, Some(suffix)));
        if let Some(imported) = self.module.symbol_imports.get(root) {
            let source = self.world.modules.get(&imported.module_path)?;
            let declared_name = suffix
                .map(|suffix| format!("{}.{}", imported.original_name, suffix))
                .unwrap_or_else(|| imported.original_name.clone());
            if let Some(visibility) = source.effective_type_visibility(&declared_name) {
                return Some((visibility, declared_name));
            }
        }

        if let Some(suffix) = suffix
            && let Some(path) = self.module.imports.get(root)
            && let Some(source) = self.world.modules.get(path)
            && let Some(visibility) = source.effective_type_visibility(suffix)
        {
            return Some((visibility, suffix.to_string()));
        }

        let mut imported_matches = self.module.symbol_imports.values().filter_map(|imported| {
            (imported.original_name == name).then(|| {
                let source = self.world.modules.get(&imported.module_path)?;
                let visibility = source.effective_type_visibility(&imported.original_name)?;
                Some((visibility, imported.original_name.clone()))
            })?
        });
        let first = imported_matches.next();
        if first.is_some() && imported_matches.next().is_none() {
            return first;
        }

        None
    }

    fn check_type_alias(&mut self, alias: &crate::ast::TypeAliasDecl) {
        if let Some((owner, _)) = alias.name.rsplit_once('.') {
            self.current_type_paths.push(owner.to_string());
        }
        self.push_ast_type_params(&alias.type_params, &alias.type_conditions);
        self.validate_generic_clause(&alias.type_params, &alias.type_conditions);
        let mut visiting = vec![(self.module.path.clone(), alias.name.clone())];
        let params = alias
            .type_params
            .iter()
            .map(|param| param.name.clone())
            .collect();
        if self.type_ref_has_alias_cycle(&alias.target, self.module, &mut visiting, &params) {
            self.add_error(
                "cyclic_type_alias",
                format!("type alias '{}' contains a cycle", alias.name),
                alias.span,
            );
        }
        self.validate_type_ref_generic_applications(&alias.target);
        self.pop_type_params();
        if alias.name.contains('.') {
            self.current_type_paths.pop();
        }
    }

    fn check_global_bindings(&mut self) {
        self.push_scope();
        for binding_stmt in &self.module.global_binding_stmts {
            for binding in &binding_stmt.bindings {
                if let Some(ty) = &binding.ty {
                    self.validate_type_ref_generic_applications(ty);
                }
            }
            let value_types = binding_stmt
                .values
                .iter()
                .enumerate()
                .map(|(index, expr)| {
                    if binding_stmt.bindings.len() == 1 {
                        if let Some(expected) = binding_stmt.bindings[0]
                            .ty
                            .as_ref()
                            .map(|ty| self.ty_from_type_ref(ty))
                        {
                            return self.check_declaration_initializer(expr, &expected);
                        }
                    }
                    if let Some(expected) = binding_stmt
                        .bindings
                        .get(index)
                        .and_then(|binding| binding.ty.as_ref())
                        .map(|ty| self.ty_from_type_ref(ty))
                    {
                        self.check_declaration_initializer(expr, &expected)
                    } else {
                        self.check_expr(expr)
                    }
                })
                .collect::<Vec<_>>();
            let slot_types = self.binding_slot_types(binding_stmt, &value_types);
            for (index, binding) in binding_stmt.bindings.iter().enumerate() {
                let explicit = binding.ty.as_ref().map(|ty| self.ty_from_type_ref(ty));
                let inferred = slot_types.get(index).cloned().unwrap_or(Ty::Unknown);
                let ty = explicit.clone().unwrap_or_else(|| inferred.clone());
                if explicit.is_none() && is_unit_ty(&inferred) {
                    self.add_error(
                        "unit_binding",
                        format!(
                            "binding '{}' would hold a Unit value; call the expression as a statement, or declare it as '{} Unit' if the binding is intended",
                            binding.name, binding.name
                        ),
                        binding.span,
                    );
                }
                if let Some(expected) = explicit {
                    self.require_assignable(
                        &inferred,
                        &expected,
                        binding.span,
                        "invalid_binding_type",
                        format!(
                            "cannot assign value of type {} to binding '{}' of type {}",
                            self.diagnostic_type_phrase(&inferred),
                            binding.name,
                            self.diagnostic_type_phrase(&expected)
                        ),
                    );
                }
                let ty = self.capture_wildcards(ty);
                self.globals.insert(
                    binding.name.clone(),
                    ValueInfo {
                        ty,
                        mutable: binding.mutable,
                        stable: !binding.mutable,
                        template: None,
                        local_params: None,
                    },
                );
            }
        }
        self.pop_scope();
    }

    /// Checks a function body against its declared return type and returns
    /// that type. A local function declared `-> _` has its return type
    /// inferred instead: the result is the join of its reachable returns and
    /// final expression, recorded in `checked_types` for later phases.
    fn check_function(&mut self, function: &FunctionDecl) -> Ty {
        let previous_return = self.current_return.clone();
        let previous_inferred = self.inferred_returns.take();
        let previous_defer_depth = self.defer_depth;
        let previous_callable_depth = self.callable_depth;
        let local = std::mem::take(&mut self.checking_local_function);
        let infer_return = local && matches!(function.return_type, Some(TypeRef::Wildcard { .. }));
        self.push_ast_type_params(&function.type_params, &function.type_conditions);
        self.validate_generic_clause(&function.type_params, &function.type_conditions);
        if let Some(return_type) = &function.return_type {
            self.validate_type_annotation(return_type, infer_return);
        }
        for param in &function.params {
            match &param.ty {
                Some(ty) => self.validate_type_ref_generic_applications(ty),
                None if !local => self.report_missing_parameter_type(param),
                None => {}
            }
        }
        let expected_return = if infer_return {
            self.inferred_returns = Some(Vec::new());
            Ty::Unknown
        } else {
            function
                .return_type
                .as_ref()
                .map(|ty| self.ty_from_type_ref(ty))
                .unwrap_or_else(Ty::unit)
        };
        self.current_return = expected_return.clone();
        self.defer_depth = 0;
        self.callable_depth += 1;
        self.push_scope();
        self.check_param_list_rules(&function.params, false);
        for param in &function.params {
            let elem_ty = param
                .ty
                .as_ref()
                .map(|value| self.ty_from_type_ref(value))
                .unwrap_or(Ty::Unknown);
            if let Some(initializer) = &param.initializer {
                self.check_param_initializer(param, &elem_ty, initializer);
            }
            let ty = self.param_local_type(param, elem_ty);
            self.define_local(&param.name, ty, false);
        }
        let actual = self.check_callable_body(&function.body);
        let result = if infer_return {
            let mut returns = self.inferred_returns.take().unwrap_or_default();
            returns.push(actual);
            let inferred = join_many_types(&returns);
            if self.ty_is_incomplete(&inferred) {
                self.add_error(
                    "unresolved_return_type",
                    format!(
                        "cannot infer the return type of local function '{}'; replace '_' after '->' with the return type",
                        function.name
                    ),
                    function.span,
                );
                Ty::Unknown
            } else {
                if !self.specializing_template {
                    self.checked_types.types.insert(
                        (function.span.start, function.span.end),
                        checked_type_ref(&inferred, function.span),
                    );
                }
                inferred
            }
        } else {
            self.require_assignable(
                &actual,
                &expected_return,
                function.span,
                "invalid_return_type",
                format!(
                    "function '{}' returns '{}' but is declared as '{}'",
                    function.name,
                    actual.describe(),
                    expected_return.describe()
                ),
            );
            expected_return
        };
        self.pop_scope();
        self.pop_type_params();
        self.current_return = previous_return;
        self.inferred_returns = previous_inferred;
        self.defer_depth = previous_defer_depth;
        self.callable_depth = previous_callable_depth;
        result
    }

    fn check_type_decl(&mut self, decl: &TypeDecl) {
        let mut rewritten;
        let decl = if decl.mixins.iter().any(|adoption| adoption.alias.is_some()) {
            rewritten = decl.clone();
            self.diagnostics
                .extend(crate::mixins::aliases::rewrite(&mut rewritten));
            &rewritten
        } else {
            decl
        };
        let Some(type_sig) = self.lookup_type_local(&decl.name) else {
            return;
        };
        self.check_declared_member_name_collisions(decl);
        if let Some(unpack) = &decl.unpack {
            self.check_unpack_decl(decl, unpack, &type_sig);
        }
        for member in &decl.members {
            let (name, span) = match member {
                TypeMember::Method(method) => (&method.name, method.span),
                TypeMember::Field(field) => (&field.name, field.span),
                TypeMember::Case(_) => continue,
            };
            if name.starts_with("__lume_mixin_alias_") {
                self.add_error(
                    "reserved_synthetic_member",
                    "member names beginning with '__lume_mixin_alias_' are reserved for mixin dispatch",
                    span,
                );
            }
        }
        self.current_type_paths.push(decl.name.clone());
        self.push_ast_type_params(&decl.type_params, &decl.type_conditions);
        self.validate_generic_clause(&decl.type_params, &decl.type_conditions);
        self.check_mixin_composition(decl, &type_sig);
        for bound in &decl.with_bounds {
            self.validate_type_ref_generic_applications(bound);
            let Ty::Named(name, args) = self.ty_from_type_ref(bound) else {
                continue;
            };
            if self
                .lookup_any_type(&name)
                .is_some_and(|sig| sig.kind == TypeKind::Mixin)
            {
                self.add_error(
                    "mixin_not_a_type",
                    "mixins are adopted inside classes with 'mix', not listed as interface bounds",
                    bound.span(),
                );
            }
            if args.is_empty() && is_builtin_primitive_type_name(&name) {
                self.diagnostics
                    .push(primitive_implementation_diagnostic(&name, bound.span()));
            }
        }
        for member in &decl.members {
            match member {
                TypeMember::Field(field) => {
                    if field.name == "referenceId" {
                        self.add_error(
                            "reserved_synthetic_member",
                            "'referenceId' is synthetic instance metadata and cannot be declared as a stored field",
                            field.span,
                        );
                    }
                    if let Some(ty) = &field.ty {
                        self.validate_type_ref_generic_applications(ty);
                    }
                }
                TypeMember::Case(case) => {
                    for field in &case.fields {
                        if field.name == "referenceId" {
                            self.add_error(
                                "reserved_synthetic_member",
                                "'referenceId' is synthetic instance metadata and cannot be declared as a stored field",
                                field.span,
                            );
                        }
                        if let Some(ty) = &field.ty {
                            self.validate_type_ref_generic_applications(ty);
                        }
                    }
                }
                TypeMember::Method(method) => {
                    if method.name == "referenceId" {
                        self.add_error(
                            "reserved_synthetic_member",
                            "'referenceId' is synthetic instance metadata and cannot be declared as a method or getter",
                            method.span,
                        );
                    }
                }
            }
        }

        for member in &decl.members {
            match member {
                TypeMember::Field(field) => {
                    if decl.kind == TypeKind::Interface {
                        self.diagnostics
                            .push(typecheck_diagnostics::interface_field(
                                &field.name,
                                field.span,
                            ));
                        continue;
                    }
                    if decl.kind == TypeKind::Annotation {
                        if field.visibility != Visibility::Default {
                            self.add_error(
                                "invalid_annotation_field",
                                format!(
                                    "annotation '{}' cannot declare {} field '{}'; annotation fields are public metadata",
                                    decl.name,
                                    visibility_label(field.visibility),
                                    field.name
                                ),
                                field.span,
                            );
                        }
                        if field.mutable {
                            self.add_error(
                                "invalid_annotation_field",
                                format!(
                                    "annotation '{}' cannot declare mutable field '{}'",
                                    decl.name, field.name
                                ),
                                field.span,
                            );
                        }
                    }
                    if decl.kind == TypeKind::Record {
                        if field.mutable {
                            self.add_error(
                                "invalid_shape_field",
                                format!(
                                    "shape '{}' cannot declare mutable field '{}'",
                                    decl.name, field.name
                                ),
                                field.span,
                            );
                        }
                    }
                }
                TypeMember::Method(method) => {
                    if decl.kind == TypeKind::Interface
                        && let Some(body) = &method.body
                    {
                        self.diagnostics
                            .push(typecheck_diagnostics::interface_member_body(body.span()));
                        continue;
                    }
                    if method.name == "new"
                        && !matches!(decl.kind, TypeKind::Class | TypeKind::Mixin)
                    {
                        self.add_error(
                            "invalid_constructor_decl",
                            custom_constructor_error(&type_sig),
                            method.span,
                        );
                        continue;
                    }
                    if decl.kind == TypeKind::Annotation {
                        self.add_error(
                            "invalid_annotation_method",
                            format!(
                                "annotation '{}': annotations cannot declare methods",
                                decl.name
                            ),
                            method.span,
                        );
                    }
                    self.check_method(method, &type_sig)
                }
                TypeMember::Case(case) => {
                    for field in &case.fields {
                        if case.kind == TypeKind::Record && field.mutable {
                            self.add_error(
                                "invalid_shape_field",
                                format!(
                                    "shape union variant '{}' cannot declare mutable field '{}'",
                                    case.name, field.name
                                ),
                                field.span,
                            );
                        }
                    }
                    if case.methods.is_empty() {
                        continue;
                    }
                    self.check_enum_case_member_name_collisions(&decl.name, case);
                    let Some(case_sig) = self.enum_case_owner_sig(&type_sig, case) else {
                        continue;
                    };
                    for method in &case.methods {
                        if method.name == "referenceId" {
                            self.add_error(
                                "reserved_synthetic_member",
                                "'referenceId' is synthetic instance metadata and cannot be declared as a method or getter",
                                method.span,
                            );
                        }
                        self.check_method(method, &case_sig);
                    }
                }
            }
        }

        self.check_implicit_constructor_contract(decl);
        self.check_interface_implementation(&type_sig, decl.span);
        self.check_type_field_initializers(decl, &type_sig);

        self.pop_type_params();
        self.current_type_paths.pop();
    }

    fn check_declared_member_name_collisions(&mut self, decl: &TypeDecl) {
        let mut members = HashMap::<String, (MemberNamespaceKind, crate::source::Span)>::new();

        for member in &decl.members {
            let entries = match member {
                TypeMember::Field(field) => {
                    vec![(&field.name, MemberNamespaceKind::Field, field.span)]
                }
                TypeMember::Method(method) => vec![(
                    &method.name,
                    if method.getter {
                        MemberNamespaceKind::Getter
                    } else {
                        MemberNamespaceKind::Method
                    },
                    method.span,
                )],
                TypeMember::Case(case) => case
                    .fields
                    .iter()
                    .map(|field| (&field.name, MemberNamespaceKind::Field, field.span))
                    .collect(),
            };

            for (name, kind, span) in entries {
                if let Some((previous_kind, _)) = members.get(name).copied() {
                    if previous_kind.conflicts_with(kind) {
                        self.report_member_name_collision(
                            &decl.name,
                            name,
                            previous_kind,
                            kind,
                            span,
                        );
                    }
                } else {
                    members.insert(name.clone(), (kind, span));
                }
            }
        }
    }

    /// An alternative's own fields, getters and methods share one namespace,
    /// exactly like the members of a class body.
    fn check_enum_case_member_name_collisions(&mut self, union_name: &str, case: &EnumCaseDecl) {
        let owner = format!("{union_name}.{}", case.name);
        let mut members = HashMap::<String, (MemberNamespaceKind, crate::source::Span)>::new();
        let entries = case
            .fields
            .iter()
            .map(|field| (&field.name, MemberNamespaceKind::Field, field.span))
            .chain(case.methods.iter().map(|method| {
                (
                    &method.name,
                    if method.getter {
                        MemberNamespaceKind::Getter
                    } else {
                        MemberNamespaceKind::Method
                    },
                    method.span,
                )
            }));
        for (name, kind, span) in entries {
            if let Some((previous_kind, _)) = members.get(name.as_str()).copied() {
                if previous_kind.conflicts_with(kind) {
                    self.report_member_name_collision(&owner, name, previous_kind, kind, span);
                }
            } else {
                members.insert(name.to_string(), (kind, span));
            }
        }
    }

    fn report_member_name_collision(
        &mut self,
        owner: &str,
        name: &str,
        previous: MemberNamespaceKind,
        current: MemberNamespaceKind,
        span: crate::source::Span,
    ) {
        let key = format!("{owner}::{name}");
        if !self.reported_member_name_collisions.insert(key) {
            return;
        }
        let message = if previous == MemberNamespaceKind::Getter
            && current == MemberNamespaceKind::Getter
        {
            format!(
                "getter '{name}' is declared more than once on '{owner}'; getters cannot be overloaded"
            )
        } else {
            format!(
                "member '{name}' on '{owner}' is declared as both a {} and a {}; stored fields, getters, and methods must use distinct names",
                previous.label(),
                current.label()
            )
        };
        self.add_error("member_name_collision", message, span);
    }

    fn check_implicit_constructor_contract(&mut self, decl: &TypeDecl) {
        let has_explicit_constructor = decl
            .members
            .iter()
            .any(|member| matches!(member, TypeMember::Method(method) if method.name == "new"));

        if matches!(decl.kind, TypeKind::Class | TypeKind::Mixin) && !has_explicit_constructor {
            for member in &decl.members {
                let TypeMember::Field(field) = member else {
                    continue;
                };
                if field.visibility == Visibility::Default || field.initializer.is_some() {
                    continue;
                }
                self.add_error(
                    "missing_non_public_field_initializer",
                    format!(
                        "{} '{}' cannot synthesize an implicit constructor because {} field '{}' has no initializer; add an initializer or declare 'new(...)'",
                        type_kind_label(decl.kind),
                        decl.name,
                        visibility_label(field.visibility),
                        field.name
                    ),
                    field.span,
                );
            }
        }
    }

    fn check_interface_implementation(&mut self, sig: &TypeSig, span: crate::source::Span) {
        if matches!(sig.kind, TypeKind::Interface | TypeKind::Mixin) {
            return;
        }
        if sig
            .methods
            .values()
            .flatten()
            .any(|method| !method.has_body)
        {
            return;
        }

        for bound in &sig.with_bounds {
            let Ty::Named(interface_name, _) = bound else {
                continue;
            };
            if is_builtin_primitive_type_name(interface_name) {
                continue;
            }
            let Some(interface_sig) = self.lookup_any_type(interface_name) else {
                continue;
            };
            if interface_sig.kind != TypeKind::Interface {
                continue;
            }

            self.check_interface_bound_implementation(
                sig,
                bound,
                &interface_sig.name,
                &format!("{} '{}'", type_kind_label(sig.kind), sig.name),
                span,
            );
        }
    }

    fn mixin_uses<'d>(
        &self,
        decl: &'d TypeDecl,
    ) -> Vec<(&'d MixinUse, TypeSig, HashMap<String, Ty>)> {
        decl.mixins
            .iter()
            .filter_map(|target| {
                let Ty::Named(name, args) = self.ty_from_type_ref(&target.target) else {
                    return None;
                };
                let sig = self.lookup_any_type(&name)?;
                if sig.kind != TypeKind::Mixin || sig.type_params.len() != args.len() {
                    return None;
                }
                let subst = sig.type_params.iter().cloned().zip(args).collect();
                Some((target, sig, subst))
            })
            .collect()
    }

    fn check_mixin_composition(&mut self, decl: &TypeDecl, owner: &TypeSig) {
        if decl.kind == TypeKind::Mixin {
            for bound in &decl.with_bounds {
                let ty = self.ty_from_type_ref(bound);
                if !matches!(&ty, Ty::Named(name, _) if self.lookup_any_type(name).is_some_and(|sig| sig.kind == TypeKind::Interface))
                {
                    self.add_error(
                        "invalid_mixin_requirement",
                        "mixin requirements must be interfaces",
                        bound.span(),
                    );
                }
            }
        }
        let previous_owner = self.current_owner.replace(owner.clone());
        self.push_scope();
        self.define_local("this", self.owner_self_ty(owner), false);
        let implicit_constructor = !decl
            .members
            .iter()
            .any(|member| matches!(member, TypeMember::Method(method) if method.name == "new"));
        let initialized = decl
            .members
            .iter()
            .filter_map(|member| match member {
                TypeMember::Field(field)
                    if field.initializer.is_some()
                        || (implicit_constructor && field.visibility == Visibility::Default) =>
                {
                    Some(field.name.clone())
                }
                _ => None,
            })
            .collect();
        let previous_initialized = self
            .mixin_initialized_fields
            .replace((owner.name.clone(), initialized));
        let mut seen = HashSet::new();
        let mut aliases = HashSet::new();
        for target in &decl.mixins {
            if let Some(alias) = &target.alias {
                if !aliases.insert(alias.name.clone()) {
                    self.add_error(
                        "duplicate_mixin_alias",
                        format!("duplicate mixin alias '{}'", alias.name),
                        alias.span,
                    );
                }
                if alias.name == "this"
                    || alias.name == "_"
                    || owner.fields.iter().any(|field| field.name == alias.name)
                    || owner.methods.contains_key(&alias.name)
                {
                    self.add_error("mixin_alias_conflict", format!("mixin alias '{}' conflicts with a class or mixin member, or a reserved receiver name", alias.name), alias.span);
                }
            }
            let ty = self.ty_from_type_ref(&target.target);
            let sig = match &ty {
                Ty::Named(name, _) => self.lookup_any_type(name),
                _ => None,
            };
            if !sig.as_ref().is_some_and(|sig| sig.kind == TypeKind::Mixin) {
                self.add_error(
                    "invalid_mixin_use",
                    "'mix' in a class must name a mixin declaration",
                    target.span,
                );
            } else if let Ty::Named(_, args) = &ty {
                let sig = sig.unwrap();
                if args.len() != sig.type_params.len() {
                    self.add_error(
                        "invalid_type_argument_count",
                        format!(
                            "mixin '{}' expects {} type arguments, got {}",
                            sig.name,
                            sig.type_params.len(),
                            args.len()
                        ),
                        target.span,
                    );
                } else {
                    let args = args.clone();
                    let mut constructor = sig.clone();
                    constructor.kind = TypeKind::Class;
                    let values = crate::mixins::adoption_arguments(target, &mut self.diagnostics);
                    self.check_named_type_constructor(
                        &constructor,
                        if target.uses_brace_syntax {
                            &target.args
                        } else {
                            &values
                        },
                        target.span,
                        target.uses_brace_syntax,
                        target.uses_brace_syntax,
                        &Ty::Unknown,
                        &args,
                    );
                }
                if let Some((_, initialized)) = &mut self.mixin_initialized_fields {
                    initialized.extend(sig.fields.iter().map(|field| field.name.clone()));
                }
            }
            if !seen.insert(ty.describe()) {
                self.add_error(
                    "duplicate_mixin_use",
                    "a class cannot adopt the same mixin more than once",
                    target.span,
                );
            }
        }
        self.pop_scope();
        self.mixin_initialized_fields = previous_initialized;
        self.current_owner = previous_owner;
        let mut storage_names = decl
            .members
            .iter()
            .filter_map(|member| match member {
                TypeMember::Field(field) => Some(field.name.clone()),
                TypeMember::Method(method) if method.name != "new" => Some(method.name.clone()),
                _ => None,
            })
            .collect::<HashSet<_>>();
        let mut candidates =
            HashMap::<String, Vec<(String, String, FunctionSig, crate::source::Span)>>::new();
        for (target, mixin, subst) in self.mixin_uses(decl) {
            for field in &mixin.fields {
                if !storage_names.insert(field.name.clone()) {
                    self.add_error("mixin_member_conflict", format!("stored field '{}' supplied by mixin '{}' conflicts with another class or mixin member", field.name, mixin.name), target.span);
                }
            }
            for requirement in &mixin.with_bounds {
                let required = substitute_type(requirement, &subst);
                if !self.is_assignable(&self.owner_self_ty(owner), &required) {
                    self.add_error(
                        "missing_mixin_requirement",
                        format!(
                            "class '{}' must implement '{}' to use mixin '{}'",
                            decl.name,
                            required.describe(),
                            mixin.name
                        ),
                        target.span,
                    );
                } else if !self.mixin_requirement_members_are_compatible(owner, &required) {
                    self.add_error("incompatible_mixin_requirement", format!("class '{}' does not provide compatible public members for mixin '{}' requirement '{}'", decl.name, mixin.name, required.describe()), target.span);
                }
            }
            self.check_call_generic_conditions(&mixin.generic_conditions, &subst, target.span);
            for (name, overloads) in mixin.methods {
                if name == "new" {
                    continue;
                }
                for method in overloads {
                    let method = instantiate_function_sig(method, &subst);
                    let key = mixin_signature_key(&name, &method);
                    candidates.entry(key).or_default().push((
                        mixin.name.clone(),
                        name.clone(),
                        method,
                        target.span,
                    ));
                }
            }
        }
        let own_methods = decl
            .members
            .iter()
            .filter_map(|member| match member {
                TypeMember::Method(method) => Some(method),
                _ => None,
            })
            .collect::<Vec<_>>();
        for group in candidates.values() {
            let (_, name, supplied, span) = &group[0];
            if owner.fields.iter().any(|field| field.name == *name) {
                self.add_error(
                    "mixin_member_kind_mismatch",
                    format!("stored field '{name}' cannot replace a mixin method or getter"),
                    *span,
                );
            }
            let replacements = own_methods
                .iter()
                .filter_map(|method| {
                    let mut sig = function_sig_from_method(method, &owner.type_params);
                    expand_aliases_in_function_sig(&mut sig, &self.module.aliases);
                    (mixin_signature_key(&method.name, &sig) == mixin_signature_key(name, supplied))
                        .then_some((*method, sig))
                })
                .collect::<Vec<_>>();
            if replacements.is_empty() && group.len() > 1 {
                self.add_error("mixin_member_conflict", format!("mixins {} both supply '{name}'; resolve the conflict with a compatible declaration in class '{}'", group.iter().map(|(owner, _, _, _)| format!("'{owner}'")).collect::<Vec<_>>().join(" and "), decl.name), *span);
            }
            for (method, replacement) in &replacements {
                let replacement = normalized_mixin_signature(replacement);
                for (mixin, _, supplied, _) in group {
                    let supplied = normalized_mixin_signature(supplied);
                    let compatible = replacement.getter == supplied.getter
                        && visibility_rank(replacement.visibility)
                            >= visibility_rank(supplied.visibility)
                        && replacement.params.iter().zip(&supplied.params).all(
                            |(actual, expected)| {
                                actual.name == expected.name
                                    && (!expected.has_initializer || actual.has_initializer)
                            },
                        )
                        && self.is_assignable(&replacement.ret, &supplied.ret)
                        && replacement.generic_conditions == supplied.generic_conditions
                        && replacement.reified_type_params == supplied.reified_type_params;
                    if !compatible {
                        self.add_error("incompatible_mixin_override", format!("member '{name}' on '{}' is incompatible with the declaration supplied by mixin '{mixin}'", decl.name), method.span);
                    }
                }
            }
            if own_methods
                .iter()
                .any(|method| method.name == *name && method.getter != supplied.getter)
                || candidates
                    .values()
                    .any(|other| other[0].1 == *name && other[0].2.getter != supplied.getter)
            {
                self.add_error("mixin_member_kind_mismatch", format!("'{name}' must have the same member kind in the class and all adopted mixins"), *span);
            }
        }
    }

    fn mixin_requirement_members_are_compatible(&self, owner: &TypeSig, requirement: &Ty) -> bool {
        let required = self.effective_interface_methods(requirement, &mut HashSet::new());
        let actual = self.owner_self_ty(owner);
        required.iter().all(|(name, overloads)| {
            overloads.iter().all(|expected| {
                if expected.getter
                    && owner.fields.iter().any(|field| {
                        field.name == *name
                            && field.visibility == Visibility::Default
                            && self.is_assignable(&field.ty, &expected.ret)
                    })
                {
                    return true;
                }
                let methods = if expected.getter {
                    self.member_getter_sig(&actual, name)
                        .map(|method| vec![method])
                } else {
                    self.member_method_sigs(&actual, name)
                };
                methods.is_some_and(|methods| {
                    methods.iter().any(|method| {
                        if method.visibility != Visibility::Default
                            || mixin_signature_key(name, method)
                                != mixin_signature_key(name, expected)
                        {
                            return false;
                        }
                        let method = normalized_mixin_signature(method);
                        let expected = normalized_mixin_signature(expected);
                        self.is_assignable(&method.ret, &expected.ret)
                            && method.generic_conditions == expected.generic_conditions
                            && method.reified_type_params == expected.reified_type_params
                    })
                })
            })
        })
    }

    fn check_mixin_field_read(&mut self, name: &str, span: crate::source::Span) {
        if let Some((owner, initialized)) = &self.mixin_initialized_fields
            && self.current_owner.as_ref().is_some_and(|sig| {
                sig.name == *owner && sig.fields.iter().any(|field| field.name == name)
            })
            && !initialized.contains(name)
        {
            self.add_error("uninitialized_mixin_argument", format!("mixin arguments cannot read field '{name}' before it is initialized; class constructor bodies run after mixin initialization"), span);
        }
    }

    fn check_type_field_initializers(&mut self, decl: &TypeDecl, owner: &TypeSig) {
        if decl.kind == TypeKind::Enum {
            return;
        }

        let previous_owner = self.current_owner.clone();
        self.current_owner = Some(owner.clone());
        self.push_scope();
        self.define_local("this", self.owner_self_ty(owner), false);

        let mut initialized_fields = HashSet::new();
        for member in &decl.members {
            let TypeMember::Field(field) = member else {
                continue;
            };
            if let Some(initializer) = &field.initializer {
                self.check_field_initializer_expr(initializer, owner, &initialized_fields);
                let expected = field.ty.as_ref().map(|ty| self.ty_from_type_ref(ty));
                let actual = match &expected {
                    Some(expected) => self.check_declaration_initializer(initializer, expected),
                    None => self.check_expr(initializer),
                };
                let expected = expected.unwrap_or_else(|| actual.clone());
                self.require_assignable(
                    &actual,
                    &expected,
                    field.span,
                    "invalid_field_initializer",
                    format!(
                        "field '{}' expects '{}' but initializer has type '{}'",
                        field.name,
                        expected.describe(),
                        actual.describe()
                    ),
                );
            }
            initialized_fields.insert(field.name.clone());
        }

        self.pop_scope();
        self.current_owner = previous_owner;
    }

    fn check_constructor_delegation_cycles(&mut self) {
        let class_names = self
            .module
            .types
            .values()
            .filter(|sig| matches!(sig.kind, TypeKind::Class | TypeKind::Mixin))
            .map(|sig| sig.name.clone())
            .collect::<Vec<_>>();

        for class_name in class_names {
            let Some(type_sig) = self.lookup_type_local(&class_name) else {
                continue;
            };
            let nodes = self.constructor_cycle_nodes_for_type(&class_name);
            if nodes.is_empty() {
                continue;
            }
            self.check_constructor_delegation_cycles_for_type(&type_sig, &nodes);
        }
    }

    fn constructor_cycle_nodes_for_type(&self, class_name: &str) -> Vec<ConstructorCycleNode> {
        let mut nodes = Vec::new();
        for item in &self.module.program.items {
            match item {
                Item::Type(decl)
                    if matches!(decl.kind, TypeKind::Class | TypeKind::Mixin)
                        && decl.name == class_name =>
                {
                    let owner_type_params = decl
                        .type_params
                        .iter()
                        .map(|param| param.name.clone())
                        .collect::<Vec<_>>();
                    nodes.extend(
                        decl.members
                            .iter()
                            .filter_map(|member| match member {
                                TypeMember::Method(method) if method.name == "new" => Some(method),
                                _ => None,
                            })
                            .map(|method| ConstructorCycleNode {
                                method: method.clone(),
                                sig: function_sig_from_method(method, &owner_type_params),
                            }),
                    );
                }
                _ => {}
            }
        }
        nodes
    }

    fn check_constructor_delegation_cycles_for_type(
        &mut self,
        owner: &TypeSig,
        nodes: &[ConstructorCycleNode],
    ) {
        let edges = nodes
            .iter()
            .enumerate()
            .map(|(index, _)| self.constructor_delegation_target_index(owner, nodes, index))
            .collect::<Vec<_>>();
        let mut reported = HashSet::new();

        for start in 0..nodes.len() {
            let mut path = Vec::new();
            let mut seen = HashMap::new();
            let mut current = start;

            loop {
                if let Some(cycle_start) = seen.get(&current).copied() {
                    let cycle = path[cycle_start..].to_vec();
                    if cycle.iter().any(|index| !reported.contains(index)) {
                        for index in &cycle {
                            reported.insert(*index);
                        }
                        let mut labels = cycle
                            .iter()
                            .map(|index| constructor_cycle_node_label(&nodes[*index]))
                            .collect::<Vec<_>>();
                        if let Some(first) = labels.first().cloned() {
                            labels.push(first);
                        }
                        self.add_error(
                            "constructor_delegation_cycle",
                            format!(
                                "constructor delegation cycle in class '{}': {}",
                                owner.name,
                                labels.join(" -> ")
                            ),
                            nodes[current].method.span,
                        );
                    }
                    break;
                }

                if reported.contains(&current) {
                    break;
                }

                seen.insert(current, path.len());
                path.push(current);

                let Some(next) = edges[current] else {
                    break;
                };
                current = next;
            }
        }
    }

    fn constructor_delegation_target_index(
        &mut self,
        owner: &TypeSig,
        nodes: &[ConstructorCycleNode],
        node_index: usize,
    ) -> Option<usize> {
        let method = &nodes[node_index].method;
        let body = method.body.as_ref()?;
        let (raw_args, uses_brace_syntax, _) = constructor_delegation_call(body)?;
        let normalized_args;
        let args = if uses_brace_syntax {
            normalized_args =
                brace_record_constructor_args(raw_args).unwrap_or_else(|| raw_args.to_vec());
            normalized_args.as_slice()
        } else {
            raw_args
        };

        let previous_owner = self.current_owner.clone();
        let previous_method = self.current_method.clone();
        self.current_owner = Some(owner.clone());
        self.current_method = Some("new".to_string());
        self.push_scope();
        self.define_local("this", self.owner_self_ty(owner), false);
        for param in &nodes[node_index].sig.params {
            self.define_local(&param.name, param.ty.clone(), false);
        }
        let target = self.choose_constructor_node(nodes, args);
        self.pop_scope();
        self.current_owner = previous_owner;
        self.current_method = previous_method;

        target
    }

    fn choose_constructor_node(
        &self,
        nodes: &[ConstructorCycleNode],
        args: &[crate::ast::CallArg],
    ) -> Option<usize> {
        let arg_types = args
            .iter()
            .map(|arg| self.probe_expr_type(call_arg_value_expr(arg)))
            .collect::<Vec<_>>();
        nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| {
                let arrangement = arrange_param_args(&node.sig.params, args);
                if arrangement.overflow > 0 || arrangement.missing_required > 0 {
                    return None;
                }
                let mut score = 0usize;
                for (param_index, param) in node.sig.params.iter().enumerate() {
                    for arg in arrangement
                        .slots
                        .get(param_index)
                        .map(Vec::as_slice)
                        .unwrap_or(&[])
                    {
                        let arg_index = args
                            .iter()
                            .position(|candidate| std::ptr::eq(candidate, *arg))
                            .unwrap_or(0);
                        let actual = &arg_types[arg_index];
                        let expected = call_arg_expected_ty_for_arg(param.variadic, &param.ty, arg);
                        if !matches!(actual, Ty::Unknown) {
                            if self.arg_matches_expected(arg, actual, &expected) {
                                score += if actual == &expected { 3 } else { 2 };
                            } else if type_contains_type_param(&expected) {
                                score += 1;
                            } else {
                                return None;
                            }
                        }
                        if arg.name.as_deref() == Some(param.name.as_str()) {
                            score += 1;
                        }
                    }
                }
                if !node.sig.params.iter().any(|param| param.variadic) {
                    score += 1;
                }
                Some((score, index))
            })
            .max_by_key(|(score, _)| *score)
            .map(|(_, index)| index)
    }

    fn check_extension(&mut self, block: &ExtensionBlock) {
        let Some(target_name) = type_ref_named_name(&block.target) else {
            return;
        };
        let Some(type_sig) = self
            .lookup_any_type(target_name)
            .or_else(|| builtin_extension_type_sig(target_name))
        else {
            self.add_error(
                "unknown_extension_target",
                format!("unknown extension target '{}'", target_name),
                block.span,
            );
            return;
        };
        if matches!(type_sig.kind, TypeKind::Annotation | TypeKind::Object) {
            self.add_error(
                "invalid_extension_target",
                format!(
                    "extension target '{}' must be a class, shape, enum, or interface",
                    target_name
                ),
                block.span,
            );
            return;
        }
        self.check_extension_member_name_collisions(target_name, &type_sig, block);
        let previous_extension_target = self.current_extension_target.clone();
        self.current_extension_target = Some(target_name.to_string());
        self.push_type_params_with_conditions(
            type_sig.type_params.iter().map(String::as_str),
            type_sig.generic_conditions.clone(),
        );
        for method in &block.methods {
            if method.name == "new" {
                self.add_error(
                    "invalid_extension_constructor",
                    "extension blocks cannot declare constructors",
                    method.span,
                );
                continue;
            }
            self.check_method(method, &type_sig);
        }
        self.pop_type_params();
        self.current_extension_target = previous_extension_target;
    }

    fn check_extension_member_name_collisions(
        &mut self,
        target_name: &str,
        type_sig: &TypeSig,
        block: &ExtensionBlock,
    ) {
        let mut checked = HashSet::new();
        for method in &block.methods {
            if !checked.insert(method.name.as_str()) {
                continue;
            }
            let current_kind = if method.getter {
                MemberNamespaceKind::Getter
            } else {
                MemberNamespaceKind::Method
            };
            if type_sig
                .fields
                .iter()
                .any(|field| field.name == method.name)
            {
                self.report_member_name_collision(
                    target_name,
                    &method.name,
                    MemberNamespaceKind::Field,
                    current_kind,
                    method.span,
                );
                continue;
            }
            // A union extension and the methods and getters alternatives
            // declare share one name space: a shared method must not be
            // shadowed by one alternative, so calls mean the same thing before
            // and after narrowing. Alternative fields are exempt: an extension
            // getter named like a field is the usual shared accessor.
            if type_sig.kind == TypeKind::Enum {
                let mut case_names = type_sig.enum_cases.keys().collect::<Vec<_>>();
                case_names.sort();
                let mut collided = false;
                for case_name in case_names {
                    let case = &type_sig.enum_cases[case_name];
                    let colliding = case
                        .methods
                        .get(&method.name)
                        .and_then(|overloads| overloads.first())
                        .map(|overload| {
                            if overload.getter {
                                MemberNamespaceKind::Getter
                            } else {
                                MemberNamespaceKind::Method
                            }
                        });
                    let Some(colliding) = colliding else {
                        continue;
                    };
                    collided = true;
                    self.add_error(
                        "extension_shadows_alternative_member",
                        format!(
                            "extension {} '{}' on '{}' collides with {} '{}' of alternative '{}'; union extensions and alternative members share one name space",
                            current_kind.label(),
                            method.name,
                            target_name,
                            colliding.label(),
                            method.name,
                            case_name
                        ),
                        method.span,
                    );
                }
                if collided {
                    continue;
                }
            }

            let declared = type_sig.methods.get(&method.name).into_iter().flatten();
            let extensions = self
                .module
                .extensions
                .get(target_name)
                .and_then(|methods| methods.get(&method.name))
                .into_iter()
                .flatten();
            let overloads = declared.chain(extensions).collect::<Vec<_>>();
            if overloads.len() <= 1 || !overloads.iter().any(|candidate| candidate.getter) {
                continue;
            }
            let previous_kind = if current_kind == MemberNamespaceKind::Method
                || overloads.iter().all(|candidate| candidate.getter)
            {
                MemberNamespaceKind::Getter
            } else {
                MemberNamespaceKind::Method
            };
            self.report_member_name_collision(
                target_name,
                &method.name,
                previous_kind,
                current_kind,
                method.span,
            );
        }
    }

    fn check_method(&mut self, method: &MethodDecl, owner: &TypeSig) {
        let previous_return = self.current_return.clone();
        let previous_inferred = self.inferred_returns.take();
        let previous_owner = self.current_owner.clone();
        let previous_method = self.current_method.clone();
        let previous_getter = self.current_getter;
        let previous_defer_depth = self.defer_depth;
        let previous_callable_depth = self.callable_depth;
        self.push_ast_type_params(&method.type_params, &method.type_conditions);
        if method.getter && !method.type_params.is_empty() {
            self.add_error(
                "generic_getter",
                format!(
                    "getter '{}' cannot declare type parameters; a getter has no arguments to infer them from. Use a method, or restrict availability with '[when ...]'",
                    method.name
                ),
                method.span,
            );
        }
        self.validate_generic_clause(&method.type_params, &method.type_conditions);
        if let Some(return_type) = &method.return_type {
            self.validate_type_ref_generic_applications(return_type);
        }
        for param in &method.params {
            match &param.ty {
                Some(ty) => self.validate_type_ref_generic_applications(ty),
                None => self.report_missing_parameter_type(param),
            }
        }
        let expected_return = method
            .return_type
            .as_ref()
            .map(|ty| self.ty_from_type_ref(ty))
            .unwrap_or_else(Ty::unit);
        if method.getter && expected_return == Ty::unit() {
            self.add_error(
                "getter_unit_return",
                format!(
                    "getter '{}' cannot return Unit; use a method for an operation that does not produce a value",
                    method.name
                ),
                method
                    .return_type
                    .as_ref()
                    .map(TypeRef::span)
                    .unwrap_or(method.span),
            );
        }
        self.current_return = expected_return.clone();
        self.defer_depth = 0;
        self.callable_depth += 1;
        self.current_owner = Some(owner.clone());
        self.current_method = Some(method.name.clone());
        self.current_getter = method.getter;
        self.push_scope();
        self.define_local("this", self.owner_self_ty(owner), false);
        self.check_param_list_rules(&method.params, method.name == "new");
        for param in &method.params {
            let elem_ty = param
                .ty
                .as_ref()
                .map(|value| self.ty_from_type_ref(value))
                .unwrap_or(Ty::Unknown);
            if let Some(initializer) = &param.initializer {
                self.check_param_initializer(param, &elem_ty, initializer);
            }
            let ty = self.param_local_type(param, elem_ty);
            self.define_local(&param.name, ty, false);
        }
        if let Some(body) = &method.body {
            let actual = self.check_callable_body(body);
            self.require_assignable(
                &actual,
                &expected_return,
                method.span,
                "invalid_return_type",
                format!(
                    "method '{}' returns '{}' but is declared as '{}'",
                    method.name,
                    actual.describe(),
                    expected_return.describe()
                ),
            );
        }
        self.check_constructor_initializes_required_fields(method, owner);

        self.pop_scope();
        self.pop_type_params();
        self.current_return = previous_return;
        self.inferred_returns = previous_inferred;
        self.current_owner = previous_owner;
        self.current_method = previous_method;
        self.current_getter = previous_getter;
        self.defer_depth = previous_defer_depth;
        self.callable_depth = previous_callable_depth;
    }

    fn check_constructor_initializes_required_fields(
        &mut self,
        method: &MethodDecl,
        owner: &TypeSig,
    ) {
        if method.name != "new" || !matches!(owner.kind, TypeKind::Class | TypeKind::Mixin) {
            return;
        }
        if let Some(body) = &method.body {
            if constructor_body_contains_this_delegation_call(body)
                && !constructor_body_delegates(body)
            {
                self.add_error(
                    "invalid_constructor_delegation",
                    "constructor delegation must be the entire expression body; write `new(...) = this(...)`, `new(...) = this { ... }`, or initialize fields directly",
                    method.span,
                );
            }
        }
        let required_fields = owner
            .fields
            .iter()
            .filter(|field| !field.has_initializer)
            .collect::<Vec<_>>();
        if required_fields.is_empty() {
            return;
        }
        let Some(body) = &method.body else {
            self.report_constructor_missing_fields(owner, &required_fields, method.span);
            return;
        };
        if constructor_body_delegates(body) {
            return;
        }
        if constructor_body_contains_delegation_attempt(body) {
            return;
        }
        let assigned = constructor_assigned_fields(body, owner, method);
        let missing = required_fields
            .into_iter()
            .filter(|field| !assigned.contains(&field.name))
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            self.report_constructor_missing_fields(owner, &missing, method.span);
        }
    }

    fn report_constructor_missing_fields(
        &mut self,
        owner: &TypeSig,
        fields: &[&FieldSig],
        span: crate::source::Span,
    ) {
        let names = fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>()
            .join("', '");
        self.add_error(
            "uninitialized_field",
            format!(
                "constructor 'new' for {} '{}' must initialize field '{}' or delegate to another constructor",
                type_kind_label(owner.kind),
                owner.name,
                names
            ),
            span,
        );
    }

    fn owner_self_ty(&self, owner: &TypeSig) -> Ty {
        Ty::Named(
            owner.name.clone(),
            owner
                .type_params
                .iter()
                .map(|name| Ty::TypeParam(name.clone()))
                .collect(),
        )
    }

    fn param_local_type(&self, _param: &Param, ty: Ty) -> Ty {
        ty
    }

    fn fresh_capture(&mut self) -> Ty {
        self.fresh_capture_with_label(None)
    }

    fn fresh_capture_with_label(&mut self, label: Option<String>) -> Ty {
        let id = self.next_capture_id;
        self.next_capture_id += 1;
        if let Some(label) = label {
            self.capture_labels.insert(id, label);
        }
        Ty::Capture(id)
    }

    fn capture_wildcards(&mut self, ty: Ty) -> Ty {
        match ty {
            Ty::Wildcard => self.fresh_capture(),
            Ty::Named(name, args) => {
                let labels = wildcard_capture_labels(&name, &args);
                Ty::Named(
                    name,
                    args.into_iter()
                        .enumerate()
                        .map(|(index, arg)| match arg {
                            Ty::Wildcard => self
                                .fresh_capture_with_label(labels.get(index).and_then(Clone::clone)),
                            other => self.capture_wildcards(other),
                        })
                        .collect(),
                )
            }
            Ty::Record(fields) => Ty::Record(
                fields
                    .into_iter()
                    .map(|(name, ty)| (name, self.capture_wildcards(ty)))
                    .collect(),
            ),
            Ty::Function(params, ret) => Ty::Function(params, ret),
            other => other,
        }
    }

    fn check_param_list_rules(&mut self, params: &[Param], is_constructor: bool) {
        let mut seen_variadic = false;
        for (index, param) in params.iter().enumerate() {
            if !is_constructor {
                if let Some(ty) = &param.ty {
                    if is_unit_type_ref(ty) {
                        self.add_error(
                            "invalid_parameter_type",
                            format!(
                                "parameter '{}' cannot have type Unit; omit the parameter or use '() => T' for a no-argument callback",
                                param.name
                            ),
                            ty.span(),
                        );
                    } else if let Some(unit_span) = unit_function_param_span(ty) {
                        self.add_error(
                            "invalid_parameter_type",
                            format!(
                                "function parameter '{}' cannot use Unit as a callback parameter; write '() => T' for a no-argument function type",
                                param.name
                            ),
                            unit_span,
                        );
                    }
                }
            }
            if param.variadic && seen_variadic {
                self.add_error(
                    "invalid_variadic_param",
                    if is_constructor {
                        "only one variadic constructor parameter is allowed"
                    } else {
                        "only one variadic parameter is allowed"
                    },
                    param.span,
                );
            }
            if param.variadic && index + 1 != params.len() {
                self.add_error(
                    "invalid_variadic_param",
                    if is_constructor {
                        "variadic constructor parameter must be last"
                    } else {
                        "variadic parameter must be last"
                    },
                    param.span,
                );
            }
            if param.variadic {
                let is_list_type = param.ty.as_ref().is_some_and(is_list_type_ref);
                if !is_list_type {
                    self.add_error(
                        "invalid_variadic_param",
                        if is_constructor {
                            "variadic constructor parameter must use a vector type like 'args [T] vararg'"
                        } else {
                            "variadic parameter must use a vector type like 'args [T] vararg'"
                        },
                        param.span,
                    );
                }
                seen_variadic = true;
            }
        }
    }

    fn check_param_initializer(&mut self, param: &Param, expected: &Ty, initializer: &Expr) {
        let actual = self.check_expr_against(initializer, expected);
        self.require_assignable(
            &actual,
            expected,
            initializer.span(),
            "invalid_argument_type",
            format!(
                "default value for '{}' has type '{}' but expects '{}'",
                param.name,
                actual.describe(),
                expected.describe()
            ),
        );
        let is_none_literal = matches!(initializer, Expr::Identifier { name, .. } if name == "None")
            && matches!(actual, Ty::Named(ref name, ref args) if name == "Option" && args.len() == 1);
        if infer_literal_type(initializer).is_none() && !is_none_literal {
            self.add_error(
                "invalid_constructor_default",
                "parameter defaults must be literal constants or None for now",
                initializer.span(),
            );
        }
    }

    fn check_field_initializer_expr(
        &mut self,
        expr: &Expr,
        owner: &TypeSig,
        initialized_fields: &HashSet<String>,
    ) {
        match expr {
            Expr::Identifier { .. }
            | Expr::Placeholder { .. }
            | Expr::Integer { .. }
            | Expr::Float { .. }
            | Expr::Decimal { .. }
            | Expr::String { .. }
            | Expr::Bool { .. }
            | Expr::Unit { .. } => {}
            Expr::Spread { value, .. } => {
                self.check_field_initializer_expr(value, owner, initialized_fields);
            }
            Expr::ListLiteral { items, .. } | Expr::ExprList { items, .. } => {
                for item in items {
                    self.check_field_initializer_expr(item, owner, initialized_fields);
                }
            }
            Expr::Call {
                callee, args, span, ..
            } => {
                if let Expr::Member { receiver, name, .. } = callee.as_ref() {
                    if matches!(receiver.as_ref(), Expr::Identifier { name: receiver_name, .. } if receiver_name == "this")
                    {
                        self.add_error(
                            "invalid_field_initializer",
                            format!(
                                "field initializer cannot call instance method '{}'; move this logic to 'new()'",
                                name
                            ),
                            *span,
                        );
                        for arg in args {
                            self.check_field_initializer_expr(
                                &arg.value,
                                owner,
                                initialized_fields,
                            );
                        }
                        return;
                    }
                }
                self.check_field_initializer_expr(callee, owner, initialized_fields);
                for arg in args {
                    self.check_field_initializer_expr(&arg.value, owner, initialized_fields);
                }
            }
            Expr::ContextualNew { args, .. } => {
                for arg in args {
                    self.check_field_initializer_expr(&arg.value, owner, initialized_fields);
                }
            }
            Expr::Member {
                receiver,
                name,
                span,
            } => {
                if matches!(receiver.as_ref(), Expr::Identifier { name: receiver_name, .. } if receiver_name == "this")
                    && owner.fields.iter().any(|field| field.name == *name)
                    && !initialized_fields.contains(name)
                {
                    self.add_error(
                        "invalid_field_initializer",
                        format!(
                            "field initializer can read only fields declared earlier; '{}' is not available yet",
                            name
                        ),
                        *span,
                    );
                }
                self.check_field_initializer_expr(receiver, owner, initialized_fields);
            }
            Expr::Index {
                receiver, index, ..
            } => {
                self.check_field_initializer_expr(receiver, owner, initialized_fields);
                self.check_field_initializer_expr(index, owner, initialized_fields);
            }
            Expr::RecordLiteral { fields, values, .. } => {
                for field in fields {
                    self.check_field_initializer_expr(&field.value, owner, initialized_fields);
                }
                for value in values {
                    self.check_field_initializer_expr(value, owner, initialized_fields);
                }
            }
            Expr::AnonymousObject { .. } | Expr::Lambda { .. } => {}
            Expr::Try { value, .. }
            | Expr::Unary { expr: value, .. }
            | Expr::Group { inner: value, .. } => {
                self.check_field_initializer_expr(value, owner, initialized_fields);
            }
            Expr::ExtractOr {
                value, fallback, ..
            } => {
                self.check_field_initializer_expr(value, owner, initialized_fields);
                self.check_field_initializer_expr(fallback, owner, initialized_fields);
            }
            Expr::Return { value, .. } => {
                if let Some(value) = value {
                    self.check_field_initializer_expr(value, owner, initialized_fields);
                }
            }
            Expr::Break { .. } | Expr::Continue { .. } => {}
            Expr::Binary { left, right, .. } => {
                self.check_field_initializer_expr(left, owner, initialized_fields);
                self.check_field_initializer_expr(right, owner, initialized_fields);
            }
            Expr::Is { left, .. } => {
                self.check_field_initializer_expr(left, owner, initialized_fields);
            }
            Expr::TypeOf { .. } => {}
            Expr::If {
                condition_clauses,
                then_block,
                else_branch,
                ..
            } => {
                for clause in condition_clauses {
                    self.check_field_initializer_expr(
                        condition_clause_expr(clause),
                        owner,
                        initialized_fields,
                    );
                }
                self.check_field_initializer_block(then_block, owner, initialized_fields);
                self.check_field_initializer_else_expr_branch(
                    else_branch,
                    owner,
                    initialized_fields,
                );
            }
            Expr::Block { body, .. } => {
                self.check_field_initializer_block(body, owner, initialized_fields);
            }
            Expr::Match { value, cases, .. } => {
                self.check_field_initializer_expr(value, owner, initialized_fields);
                for case in cases {
                    if let Some(guard) = &case.guard {
                        self.check_field_initializer_expr(guard, owner, initialized_fields);
                    }
                    match &case.body {
                        MatchCaseBody::Block(block) => {
                            self.check_field_initializer_block(block, owner, initialized_fields);
                        }
                        MatchCaseBody::Expr(expr) => {
                            self.check_field_initializer_expr(expr, owner, initialized_fields);
                        }
                    }
                }
            }
            Expr::ForYield {
                bindings,
                condition,
                yield_body,
                ..
            } => {
                if let Some(condition) = condition {
                    self.check_field_initializer_expr(condition, owner, initialized_fields);
                }
                for binding in bindings {
                    if let Some(iterable) = &binding.iterable {
                        self.check_field_initializer_expr(iterable, owner, initialized_fields);
                    }
                    for value in &binding.values {
                        self.check_field_initializer_expr(value, owner, initialized_fields);
                    }
                }
                self.check_field_initializer_block(yield_body, owner, initialized_fields);
            }
        }
    }

    fn check_field_initializer_block(
        &mut self,
        block: &Block,
        owner: &TypeSig,
        initialized_fields: &HashSet<String>,
    ) {
        for statement in &block.statements {
            self.check_field_initializer_stmt(statement, owner, initialized_fields);
        }
    }

    fn check_field_initializer_stmt(
        &mut self,
        stmt: &Stmt,
        owner: &TypeSig,
        initialized_fields: &HashSet<String>,
    ) {
        match stmt {
            Stmt::Binding(binding) => {
                for value in &binding.values {
                    self.check_field_initializer_expr(value, owner, initialized_fields);
                }
            }
            Stmt::PatternBinding(stmt) => {
                for clause in &stmt.clauses {
                    self.check_field_initializer_expr(&clause.value, owner, initialized_fields);
                }
                self.check_field_initializer_expr(&stmt.value, owner, initialized_fields);
            }
            Stmt::Assignment(stmt) => {
                for target in &stmt.targets {
                    self.check_field_initializer_expr(target, owner, initialized_fields);
                }
                for value in &stmt.values {
                    self.check_field_initializer_expr(value, owner, initialized_fields);
                }
            }
            Stmt::Defer(stmt) => {
                self.add_error(
                    "invalid_field_initializer",
                    "field initializer block cannot contain 'defer'; move cleanup logic to 'new()'",
                    stmt.span,
                );
                match &stmt.action {
                    crate::ast::DeferAction::Call(expr) => {
                        self.check_field_initializer_expr(expr, owner, initialized_fields);
                    }
                    crate::ast::DeferAction::Block(block) => {
                        self.check_field_initializer_block(block, owner, initialized_fields);
                    }
                }
            }
            Stmt::If(stmt) => {
                self.check_field_initializer_if_stmt(stmt, owner, initialized_fields);
            }
            Stmt::Match(stmt) => {
                self.check_field_initializer_expr(&stmt.value, owner, initialized_fields);
                for case in &stmt.cases {
                    if let Some(guard) = &case.guard {
                        self.check_field_initializer_expr(guard, owner, initialized_fields);
                    }
                    match &case.body {
                        MatchCaseBody::Block(block) => {
                            self.check_field_initializer_block(block, owner, initialized_fields);
                        }
                        MatchCaseBody::Expr(expr) => {
                            self.check_field_initializer_expr(expr, owner, initialized_fields);
                        }
                    }
                }
            }
            Stmt::Loop(stmt) => {
                self.check_field_initializer_expr(&stmt.condition, owner, initialized_fields);
                self.check_field_initializer_block(&stmt.body, owner, initialized_fields);
            }
            Stmt::For(stmt) => {
                for binding in &stmt.bindings {
                    if let Some(iterable) = &binding.iterable {
                        self.check_field_initializer_expr(iterable, owner, initialized_fields);
                    }
                    for value in &binding.values {
                        self.check_field_initializer_expr(value, owner, initialized_fields);
                    }
                }
                self.check_field_initializer_block(&stmt.body, owner, initialized_fields);
            }
            Stmt::LetElse(stmt) => {
                for clause in &stmt.clauses {
                    self.check_field_initializer_expr(&clause.value, owner, initialized_fields);
                }
                self.check_field_initializer_expr(&stmt.value, owner, initialized_fields);
                self.check_field_initializer_block(&stmt.else_block, owner, initialized_fields);
            }
            Stmt::Return(stmt) => {
                if let Some(value) = &stmt.value {
                    self.check_field_initializer_expr(value, owner, initialized_fields);
                }
            }
            Stmt::Break(_) | Stmt::Continue(_) | Stmt::LocalFunction(_) => {}
            Stmt::Yield(stmt) => {
                self.check_field_initializer_expr(&stmt.value, owner, initialized_fields);
            }
            Stmt::Expr(stmt) => {
                self.check_field_initializer_expr(&stmt.expr, owner, initialized_fields);
            }
        }
    }

    fn check_field_initializer_if_stmt(
        &mut self,
        stmt: &IfStmt,
        owner: &TypeSig,
        initialized_fields: &HashSet<String>,
    ) {
        for clause in &stmt.condition_clauses {
            match clause {
                IfConditionClause::Let(clause) => {
                    self.check_field_initializer_expr(&clause.value, owner, initialized_fields);
                }
                IfConditionClause::Expr(expr) => {
                    self.check_field_initializer_expr(expr, owner, initialized_fields);
                }
            }
        }
        for clause in &stmt.pattern_clauses {
            self.check_field_initializer_expr(&clause.value, owner, initialized_fields);
        }
        if let Some(condition) = &stmt.condition {
            self.check_field_initializer_expr(condition, owner, initialized_fields);
        }
        if let Some(value) = &stmt.pattern_value {
            self.check_field_initializer_expr(value, owner, initialized_fields);
        }
        if let Some(value) = &stmt.binding_value {
            self.check_field_initializer_expr(value, owner, initialized_fields);
        }
        self.check_field_initializer_block(&stmt.then_block, owner, initialized_fields);
        if let Some(branch) = &stmt.else_branch {
            self.check_field_initializer_else_branch(branch, owner, initialized_fields);
        }
    }

    fn check_field_initializer_else_branch(
        &mut self,
        branch: &ElseBranch,
        owner: &TypeSig,
        initialized_fields: &HashSet<String>,
    ) {
        match branch {
            ElseBranch::If(stmt) => {
                self.check_field_initializer_if_stmt(stmt, owner, initialized_fields);
            }
            ElseBranch::Block(block) => {
                self.check_field_initializer_block(block, owner, initialized_fields);
            }
        }
    }

    fn check_field_initializer_else_expr_branch(
        &mut self,
        branch: &ElseExprBranch,
        owner: &TypeSig,
        initialized_fields: &HashSet<String>,
    ) {
        match branch {
            ElseExprBranch::If(expr) => {
                self.check_field_initializer_expr(expr, owner, initialized_fields);
            }
            ElseExprBranch::Block(block) => {
                self.check_field_initializer_block(block, owner, initialized_fields);
            }
        }
    }

    fn check_callable_body(&mut self, body: &CallableBody) -> Ty {
        match body {
            CallableBody::Expr(expr) => {
                let actual = self.check_expr_against(expr, &self.current_return.clone());
                if self.current_return == Ty::unit() {
                    self.check_discarded_expr_after_unit_expected(expr);
                    return Ty::unit();
                }
                actual
            }
            CallableBody::Block(block) => {
                let previous = self.local_functions_allowed;
                self.local_functions_allowed = true;
                let result =
                    self.check_block_against_current_scope(block, &self.current_return.clone());
                self.local_functions_allowed = previous;
                result
            }
        }
    }

    fn record_spread_shape_fields(
        &mut self,
        ty: &Ty,
        span: crate::source::Span,
    ) -> Option<Vec<(String, Ty)>> {
        match ty {
            Ty::Record(fields) => Some(fields.clone()),
            Ty::Named(name, args) => {
                let Some(sig) = self.lookup_any_type(name) else {
                    self.add_error(
                        "invalid_shape_spread",
                        format!(
                            "shape spread requires a shape value, got '{}'",
                            ty.describe()
                        ),
                        span,
                    );
                    return None;
                };
                if !matches!(sig.kind, TypeKind::Class | TypeKind::Record) || sig.fields.is_empty()
                {
                    self.add_error(
                        "invalid_shape_spread",
                        format!(
                            "shape spread requires a shape value, got '{}'",
                            ty.describe()
                        ),
                        span,
                    );
                    return None;
                }
                let subst = sig
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect::<HashMap<_, _>>();
                Some(
                    sig.fields
                        .iter()
                        .filter(|field| self.can_access_field(&sig, field))
                        .map(|field| (field.name.clone(), substitute_type(&field.ty, &subst)))
                        .collect(),
                )
            }
            Ty::Unknown => None,
            _ => {
                self.add_error(
                    "invalid_shape_spread",
                    format!(
                        "shape spread requires a shape value, got '{}'",
                        ty.describe()
                    ),
                    span,
                );
                None
            }
        }
    }

    fn check_shape_literal_fields(
        &mut self,
        fields: &[crate::ast::CallArg],
        expected_fields: Option<&[(String, Ty)]>,
    ) -> Vec<(String, Ty)> {
        let explicit_names = fields
            .iter()
            .filter_map(|field| field.name.clone())
            .collect::<HashSet<_>>();
        let mut explicit_seen = HashSet::new();
        let mut providers = HashMap::<String, ShapeFieldProvider>::new();
        let mut actual_fields = Vec::new();
        for field in fields {
            if let Some(name) = &field.name {
                let annotated_ty = field.ty.as_ref().map(|ty| self.ty_from_type_ref(ty));
                if expected_fields.is_some_and(|fields| {
                    !fields
                        .iter()
                        .any(|(expected_name, _)| expected_name == name)
                }) {
                    self.add_error(
                        "invalid_contextual_construction",
                        format!(
                            "anonymous shape target has no construction field '{}'",
                            name
                        ),
                        field.span,
                    );
                }
                let expected_ty = annotated_ty.clone().unwrap_or_else(|| {
                    expected_fields
                        .and_then(|fields| {
                            fields
                                .iter()
                                .find(|(expected_name, _)| expected_name == name)
                        })
                        .map(|(_, ty)| ty.clone())
                        .unwrap_or(Ty::Unknown)
                });
                let actual = self.check_expr_against(&field.value, &expected_ty);
                let field_ty = if let Some(annotated_ty) = annotated_ty {
                    self.require_assignable(
                        &actual,
                        &annotated_ty,
                        field.span,
                        "invalid_field_initializer_type",
                        format!(
                            "field '{}' is annotated as '{}' but initializer has type '{}'",
                            name,
                            annotated_ty.describe(),
                            actual.describe()
                        ),
                    );
                    annotated_ty
                } else {
                    actual
                };
                if !explicit_seen.insert(name.clone()) {
                    self.add_error(
                        "duplicate_shape_field",
                        format!("duplicate shape field '{}'", name),
                        field.span,
                    );
                }
                upsert_shape_field(&mut actual_fields, name.clone(), field_ty);
                providers.insert(
                    name.clone(),
                    ShapeFieldProvider {
                        source: format!("explicit field '{}'", name),
                        conflicting_source: None,
                        span: field.span,
                    },
                );
            } else {
                let Expr::Spread { value, .. } = &field.value else {
                    self.add_error(
                        "invalid_shape_spread",
                        "internal shape spread representation is invalid",
                        field.span,
                    );
                    continue;
                };
                let spread_ty = self.check_expr(value);
                if let Some(spread_fields) = self.record_spread_shape_fields(&spread_ty, field.span)
                {
                    let source = self
                        .describe_member_path(value)
                        .unwrap_or_else(|| "spread expression".to_string());
                    for (name, ty) in spread_fields {
                        if explicit_names.contains(&name) {
                            if !actual_fields.iter().any(|(existing, _)| existing == &name) {
                                actual_fields.push((name, ty));
                            }
                            continue;
                        }

                        if let Some(provider) = providers.get_mut(&name) {
                            provider.conflicting_source = Some(source.clone());
                            provider.span = field.span;
                        } else {
                            actual_fields.push((name.clone(), ty));
                            providers.insert(
                                name,
                                ShapeFieldProvider {
                                    source: source.clone(),
                                    conflicting_source: None,
                                    span: field.span,
                                },
                            );
                        }
                    }
                }
            }
        }
        for (name, provider) in providers {
            if let Some(conflicting_source) = provider.conflicting_source {
                self.add_error(
                    "ambiguous_shape_field",
                    format!(
                        "field '{}' is provided by both '{}' and '{}'; select a value explicitly",
                        name, provider.source, conflicting_source
                    ),
                    provider.span,
                );
            }
        }
        if let Some(expected_fields) = expected_fields {
            // Only an explicit construction may discard spread-provided fields.
            actual_fields
                .retain(|(name, _)| expected_fields.iter().any(|(expected, _)| expected == name));
        }
        actual_fields
    }

    fn check_block(&mut self, block: &Block) -> Ty {
        self.check_block_against(block, &Ty::Unknown)
    }

    fn check_block_against(&mut self, block: &Block, expected: &Ty) -> Ty {
        let previous = self.local_functions_allowed;
        self.local_functions_allowed = false;
        let result = self.check_block_against_current_scope(block, expected);
        self.local_functions_allowed = previous;
        result
    }

    fn check_block_against_current_scope(&mut self, block: &Block, expected: &Ty) -> Ty {
        self.push_scope();
        let mut last = Ty::unit();
        for (index, statement) in block.statements.iter().enumerate() {
            let ty = if index + 1 == block.statements.len() {
                match statement {
                    Stmt::Expr(expr_stmt) => self.check_expr_against(&expr_stmt.expr, expected),
                    Stmt::If(stmt) => self.check_if_stmt_value(stmt, expected),
                    Stmt::Match(stmt) => self.check_match_stmt_value(stmt, expected),
                    _ => self.check_stmt(statement),
                }
            } else {
                self.check_stmt(statement)
            };
            if index + 1 == block.statements.len() {
                if *expected == Ty::unit() {
                    if let Stmt::Expr(expr_stmt) = statement {
                        self.check_discarded_expr_after_unit_expected(&expr_stmt.expr);
                    }
                    last = Ty::unit();
                } else {
                    last = ty;
                }
            }
        }
        self.pop_scope();
        last
    }

    fn check_if_stmt_value(&mut self, stmt: &IfStmt, expected: &Ty) -> Ty {
        if !stmt.condition_clauses.is_empty() {
            self.push_scope();
            for clause in &stmt.condition_clauses {
                match clause {
                    IfConditionClause::Let(clause) => {
                        let value_ty = self.check_expr(&clause.value);
                        self.require_refutable_if_pattern(
                            &clause.pattern,
                            &value_ty,
                            clause.pattern.span(),
                        );
                        self.bind_pattern(&clause.pattern, &value_ty);
                    }
                    IfConditionClause::Expr(condition) => {
                        let condition_ty = self.check_expr(condition);
                        self.require_bool(
                            &condition_ty,
                            condition.span(),
                            "if condition must be Bool",
                        );
                        for narrowing in self.type_narrowings_for_condition(condition, true) {
                            self.define_local(&narrowing.name, narrowing.ty, false);
                        }
                    }
                }
            }
            let then_ty = self.check_block_against(&stmt.then_block, expected);
            self.pop_scope();
            let else_ty = stmt
                .else_branch
                .as_ref()
                .map(|branch| self.check_else_branch_value(branch, expected))
                .unwrap_or_else(Ty::unit);
            return join_types(&then_ty, &else_ty);
        } else if !stmt.pattern_clauses.is_empty() {
            self.push_scope();
            for clause in &stmt.pattern_clauses {
                let value_ty = self.check_expr(&clause.value);
                self.require_refutable_if_pattern(
                    &clause.pattern,
                    &value_ty,
                    clause.pattern.span(),
                );
                self.bind_pattern(&clause.pattern, &value_ty);
            }
            let then_ty = self.check_block_against(&stmt.then_block, expected);
            self.pop_scope();
            let else_ty = stmt
                .else_branch
                .as_ref()
                .map(|branch| self.check_else_branch_value(branch, expected))
                .unwrap_or_else(Ty::unit);
            return join_types(&then_ty, &else_ty);
        }
        if let Some(value) = &stmt.pattern_value {
            let value_ty = self.check_expr(value);
            self.push_scope();
            if let Some(pattern) = &stmt.pattern {
                self.require_refutable_if_pattern(pattern, &value_ty, pattern.span());
                self.bind_pattern(pattern, &value_ty);
            }
            let then_ty = self.check_block_against(&stmt.then_block, expected);
            self.pop_scope();
            let else_ty = stmt
                .else_branch
                .as_ref()
                .map(|branch| self.check_else_branch_value(branch, expected))
                .unwrap_or_else(Ty::unit);
            return join_types(&then_ty, &else_ty);
        }
        if let Some(value) = &stmt.binding_value {
            let value_ty = self.check_expr(value);
            let inner = self.unwrap_inner_type(&value_ty);
            self.check_destructure_source(
                &inner,
                DestructureKind::Tuple,
                stmt.bindings.len(),
                value.span(),
            );
            let slot_types =
                self.destructure_slots(&inner, stmt.bindings.len(), DestructureKind::Tuple);
            self.push_scope();
            for (index, binding) in stmt.bindings.iter().enumerate() {
                let inferred = slot_types.get(index).cloned().unwrap_or(Ty::Unknown);
                let explicit = binding.ty.as_ref().map(|ty| self.ty_from_type_ref(ty));
                let ty = explicit.clone().unwrap_or_else(|| inferred.clone());
                self.define_local(&binding.name, ty, false);
            }
            let then_ty = self.check_block_against(&stmt.then_block, expected);
            self.pop_scope();
            let else_ty = stmt
                .else_branch
                .as_ref()
                .map(|branch| self.check_else_branch_value(branch, expected))
                .unwrap_or_else(Ty::unit);
            return join_types(&then_ty, &else_ty);
        }
        if let Some(condition) = &stmt.condition {
            let condition_ty = self.check_expr(condition);
            self.require_bool(&condition_ty, condition.span(), "if condition must be Bool");
        }
        let then_narrowings = stmt
            .condition
            .as_ref()
            .map(|condition| self.type_narrowings_for_condition(condition, true))
            .unwrap_or_default();
        let else_narrowings = stmt
            .condition
            .as_ref()
            .map(|condition| self.type_narrowings_for_condition(condition, false))
            .unwrap_or_default();
        let then_ty =
            self.check_block_against_with_narrowings(&stmt.then_block, expected, &then_narrowings);
        let else_ty = stmt
            .else_branch
            .as_ref()
            .map(|branch| {
                self.check_else_branch_value_with_narrowings(branch, expected, &else_narrowings)
            })
            .unwrap_or_else(Ty::unit);

        let then_exits = self.block_guarantees_control_exit(&stmt.then_block);
        let else_exits = stmt
            .else_branch
            .as_ref()
            .is_some_and(|branch| self.else_branch_guarantees_control_exit(branch));
        if then_exits && !else_exits {
            for narrowing in else_narrowings {
                self.define_local(&narrowing.name, narrowing.ty, false);
            }
        } else if else_exits && !then_exits {
            for narrowing in then_narrowings {
                self.define_local(&narrowing.name, narrowing.ty, false);
            }
        }

        join_types(&then_ty, &else_ty)
    }

    fn check_block_against_with_narrowings(
        &mut self,
        block: &Block,
        expected: &Ty,
        narrowings: &[TypeNarrowing],
    ) -> Ty {
        self.push_scope();
        for narrowing in narrowings {
            self.define_local(&narrowing.name, narrowing.ty.clone(), false);
        }
        let result = self.check_block_against(block, expected);
        self.pop_scope();
        result
    }

    fn check_else_branch_value(&mut self, branch: &ElseBranch, expected: &Ty) -> Ty {
        match branch {
            ElseBranch::If(stmt) => self.check_if_stmt_value(stmt, expected),
            ElseBranch::Block(block) => self.check_block_against(block, expected),
        }
    }

    fn check_else_branch_value_with_narrowings(
        &mut self,
        branch: &ElseBranch,
        expected: &Ty,
        narrowings: &[TypeNarrowing],
    ) -> Ty {
        self.push_scope();
        for narrowing in narrowings {
            self.define_local(&narrowing.name, narrowing.ty.clone(), false);
        }
        let result = self.check_else_branch_value(branch, expected);
        self.pop_scope();
        result
    }

    fn check_match_stmt_value(&mut self, stmt: &crate::ast::MatchStmt, expected: &Ty) -> Ty {
        let value_ty = self.check_expr(&stmt.value);
        let mut result = Ty::Unknown;
        for case in &stmt.cases {
            self.push_scope();
            self.bind_pattern(&case.pattern, &value_ty);
            if let Some(guard) = &case.guard {
                let guard_ty = self.check_expr(guard);
                self.require_bool(&guard_ty, guard.span(), "match guard must be Bool");
            }
            let ty = match &case.body {
                MatchCaseBody::Block(block) => self.check_block_against(block, expected),
                MatchCaseBody::Expr(expr) => self.check_expr_against(expr, expected),
            };
            self.pop_scope();
            result = join_types(&result, &ty);
        }
        self.check_match_exhaustiveness(&value_ty, &stmt.cases, stmt.span);
        result
    }

    fn check_stmt(&mut self, statement: &Stmt) -> Ty {
        match statement {
            Stmt::Binding(binding_stmt) => {
                for binding in &binding_stmt.bindings {
                    if let Some(ty) = &binding.ty {
                        self.validate_type_ref_generic_applications(ty);
                    }
                }
                let value_types = binding_stmt
                    .values
                    .iter()
                    .enumerate()
                    .map(|(index, expr)| {
                        if binding_stmt.bindings.len() == 1 {
                            if let Some(expected) = binding_stmt.bindings[0]
                                .ty
                                .as_ref()
                                .map(|ty| self.ty_from_type_ref(ty))
                            {
                                return self.check_declaration_initializer(expr, &expected);
                            }
                        }
                        if let Some(expected) = binding_stmt
                            .bindings
                            .get(index)
                            .and_then(|binding| binding.ty.as_ref())
                            .map(|ty| self.ty_from_type_ref(ty))
                        {
                            self.check_declaration_initializer(expr, &expected)
                        } else {
                            self.check_expr(expr)
                        }
                    })
                    .collect::<Vec<_>>();
                let slot_types = self.binding_slot_types(binding_stmt, &value_types);
                for (index, binding) in binding_stmt.bindings.iter().enumerate() {
                    let explicit = binding.ty.as_ref().map(|ty| self.ty_from_type_ref(ty));
                    let inferred = slot_types.get(index).cloned().unwrap_or(Ty::Unknown);
                    let ty = explicit.clone().unwrap_or_else(|| inferred.clone());
                    if explicit.is_none() && is_unit_ty(&inferred) {
                        self.add_error(
                            "unit_binding",
                            format!(
                                "binding '{}' would hold a Unit value; call the expression as a statement, or declare it as '{} Unit' if the binding is intended",
                                binding.name, binding.name
                            ),
                            binding.span,
                        );
                    }
                    if let Some(expected) = explicit {
                        self.require_assignable(
                            &inferred,
                            &expected,
                            binding.span,
                            "invalid_binding_type",
                            format!(
                                "cannot assign value of type {} to binding '{}' of type {}",
                                self.diagnostic_type_phrase(&inferred),
                                binding.name,
                                self.diagnostic_type_phrase(&expected)
                            ),
                        );
                    }
                    self.define_local(&binding.name, ty, binding.mutable);
                    if binding.mutable {
                        self.track_mutable_binding(binding);
                    }
                }
                Ty::unit()
            }
            Stmt::PatternBinding(stmt) => {
                self.check_pattern_binding_stmt(stmt);
                Ty::unit()
            }
            Stmt::Assignment(assignment) => {
                self.check_assignment(assignment);
                Ty::unit()
            }
            Stmt::Defer(stmt) => {
                self.check_defer_stmt(stmt);
                Ty::unit()
            }
            Stmt::If(stmt) => {
                let _ = self.check_if_stmt_value(stmt, &Ty::unit());
                Ty::unit()
            }
            Stmt::Match(stmt) => {
                let _ = self.check_match_stmt_value(stmt, &Ty::unit());
                Ty::unit()
            }
            Stmt::Loop(stmt) => {
                self.push_scope();
                self.check_loop_condition(&stmt.condition);
                self.loop_depth += 1;
                self.check_block(&stmt.body);
                self.loop_depth -= 1;
                self.pop_scope();
                Ty::unit()
            }
            Stmt::For(stmt) => {
                self.push_scope();
                self.loop_depth += 1;
                for binding in &stmt.bindings {
                    self.check_for_binding(binding, false);
                }
                self.check_block(&stmt.body);
                self.loop_depth -= 1;
                self.pop_scope();
                Ty::unit()
            }
            Stmt::LetElse(stmt) => {
                self.check_let_else_stmt(stmt);
                Ty::unit()
            }
            Stmt::Return(return_stmt) => {
                self.check_return_control_expr(return_stmt.value.as_ref(), return_stmt.span)
            }
            Stmt::Break(break_stmt) => self.check_break_control_expr(break_stmt.span),
            Stmt::Continue(continue_stmt) => self.check_continue_control_expr(continue_stmt.span),
            Stmt::Yield(stmt) => {
                self.check_yield_stmt(stmt);
                Ty::unit()
            }
            Stmt::Expr(expr_stmt) => {
                let ty = self.check_expr(&expr_stmt.expr);
                self.check_discarded_expr_in_statement(&expr_stmt.expr);
                ty
            }
            Stmt::LocalFunction(function) => {
                if !self.local_functions_allowed {
                    self.add_error(
                        "invalid_local_function_scope",
                        format!(
                            "local function '{}' must be declared directly in a callable body, not inside a nested block",
                            function.name
                        ),
                        function.span,
                    );
                }
                if function.params.iter().any(|param| param.ty.is_none()) {
                    self.declare_local_template(function);
                    return Ty::unit();
                }
                let sig = function_sig_from_function(function, &[]);
                let params: Vec<Ty> = sig.params.iter().map(|param| param.ty.clone()).collect();
                let infer_return = matches!(function.return_type, Some(TypeRef::Wildcard { .. }));
                // While the body is checked a recursive call has an unknown
                // result, which the join ignores; the binding is refreshed with
                // the inferred type once the body has been checked.
                let provisional = if infer_return {
                    Ty::Unknown
                } else {
                    sig.ret.clone()
                };
                let declared = std::rc::Rc::new(sig.params.clone());
                self.define_local_function(
                    &function.name,
                    Ty::Function(params.clone(), Box::new(provisional)),
                    declared.clone(),
                );
                self.checking_local_function = true;
                let result = self.check_function(function);
                if infer_return {
                    self.define_local_function(
                        &function.name,
                        Ty::Function(params, Box::new(result)),
                        declared,
                    );
                }
                Ty::unit()
            }
        }
    }

    fn check_defer_stmt(&mut self, stmt: &crate::ast::DeferStmt) {
        if self.callable_depth == 0 {
            self.add_error(
                "invalid_defer",
                "defer used outside callable body",
                stmt.span,
            );
            return;
        }
        match &stmt.action {
            crate::ast::DeferAction::Call(expr) => {
                let _ = self.check_expr(expr);
            }
            crate::ast::DeferAction::Block(block) => {
                self.defer_depth += 1;
                let _ = self.check_block_against(block, &Ty::unit());
                self.defer_depth -= 1;
            }
        }
    }

    fn check_let_else_stmt(&mut self, stmt: &crate::ast::LetElseStmt) {
        if self.callable_depth == 0 {
            self.add_error(
                "invalid_let_else",
                "let else used outside callable body",
                stmt.span,
            );
            return;
        }
        let mut binding_names = Vec::new();
        let overlapping_alias = if !stmt.clauses.is_empty() {
            stmt.clauses
                .iter()
                .find_map(|clause| overlapping_whole_pattern_alias(&clause.pattern))
        } else {
            overlapping_whole_pattern_alias(&stmt.pattern)
        };
        let flat_pattern = if stmt.clauses.is_empty() {
            flat_value_fallback_pattern(&stmt.pattern)
        } else {
            stmt.clauses
                .iter()
                .all(|clause| flat_value_fallback_pattern(&clause.pattern))
        };
        if !stmt.clauses.is_empty() {
            for clause in &stmt.clauses {
                let value_ty = self.check_expr(&clause.value);
                self.bind_pattern(&clause.pattern, &value_ty);
                for name in crate::ast::pattern_binding_names(&clause.pattern) {
                    if !binding_names.contains(&name) {
                        binding_names.push(name);
                    }
                }
            }
        } else {
            let value_ty = self.check_expr(&stmt.value);
            self.bind_pattern(&stmt.pattern, &value_ty);
            binding_names = crate::ast::pattern_binding_names(&stmt.pattern);
        }

        let mut bindings = Vec::new();
        if let Some(scope) = self.scopes.last_mut() {
            for name in &binding_names {
                if let Some(value) = scope.remove(name) {
                    bindings.push((name.clone(), value));
                }
            }
        }

        self.check_let_else_fallback(&stmt.else_block, &bindings, overlapping_alias, flat_pattern);

        if let Some(scope) = self.scopes.last_mut() {
            for (name, value) in bindings {
                scope.insert(name, value);
            }
        }
    }

    fn check_let_else_fallback(
        &mut self,
        block: &Block,
        bindings: &[(String, ValueInfo)],
        overlapping_alias: Option<String>,
        flat_pattern: bool,
    ) {
        if self.block_guarantees_control_exit(block) {
            self.check_block(block);
            return;
        }

        if overlapping_alias.is_some() || !flat_pattern {
            if matches!(self.check_block(block), Ty::Never) {
                return;
            }
            let message = match overlapping_alias {
                Some(alias) => format!(
                    "pattern alias '{}' binds a whole value and components inside it; its let else fallback must exit control flow instead of supplying independent replacement bindings",
                    alias
                ),
                None => "nested destructuring requires an exiting let else fallback; value fallbacks are allowed only for flat patterns".to_string(),
            };
            self.add_error("invalid_let_else_fallback", message, block.span);
            return;
        }

        if bindings.is_empty() {
            self.check_block(block);
            self.add_error(
                "invalid_let_else_fallback",
                "let else fallback cannot supply a value because the pattern introduces no bindings; exit control flow instead",
                block.span,
            );
            return;
        }

        if bindings.len() == 1 {
            if !matches!(block.statements.last(), Some(Stmt::Expr(_))) {
                self.check_block(block);
                self.add_error(
                    "invalid_let_else_fallback",
                    "let else fallback must end in a value expression or exit control flow",
                    block.span,
                );
                return;
            }
            let expected = &bindings[0].1.ty;
            let actual = self.check_block_against(block, expected);
            self.require_assignable(
                &actual,
                expected,
                block.span,
                "invalid_let_else_fallback",
                format!(
                    "let else fallback for '{}' has type '{}' but expects '{}'",
                    bindings[0].0,
                    actual.describe(),
                    expected.describe()
                ),
            );
            return;
        }

        // Several bindings: the fallback has to leave this control-flow path.
        // A value could only replace all of them at once, which hides which
        // binding receives what and discards any clause that did match.
        if matches!(self.check_block(block), Ty::Never) {
            return;
        }
        let names = bindings
            .iter()
            .map(|(name, _)| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", ");
        self.add_error(
            "invalid_let_else_fallback",
            format!(
                "let else fallback for {} bindings ({}) must exit control flow; a value can replace only one binding. Select a complete value first, 'whole = source ?? fallback', then destructure it, or exit with 'return'",
                bindings.len(),
                names
            ),
            block.span,
        );
    }

    fn report_missing_parameter_type(&mut self, param: &crate::ast::Param) {
        self.add_error(
            "missing_parameter_type",
            format!(
                "parameter '{}' needs a type; only a local function may omit parameter types, which are then inferred from each call",
                param.name
            ),
            param.span,
        );
    }

    /// Registers a local function with omitted parameter types. Its body is
    /// not checked here; each use supplies the missing types and checks the
    /// body for that combination (see `specialize_local_template`).
    fn declare_local_template(&mut self, function: &FunctionDecl) {
        self.push_ast_type_params(&function.type_params, &function.type_conditions);
        self.validate_generic_clause(&function.type_params, &function.type_conditions);
        if let Some(return_type) = &function.return_type {
            let infer_return = matches!(return_type, TypeRef::Wildcard { .. });
            self.validate_type_annotation(return_type, infer_return);
        }
        for param in &function.params {
            if let Some(ty) = &param.ty {
                self.validate_type_ref_generic_applications(ty);
            }
        }
        self.check_param_list_rules(&function.params, false);
        self.pop_type_params();
        let params = function
            .params
            .iter()
            .map(|param| {
                param
                    .ty
                    .as_ref()
                    .map(|ty| self.ty_from_type_ref(ty))
                    .unwrap_or(Ty::Unknown)
            })
            .collect::<Vec<_>>();
        let ret = match &function.return_type {
            Some(TypeRef::Wildcard { .. }) => Ty::Unknown,
            Some(ty) => self.ty_from_type_ref(ty),
            None => Ty::unit(),
        };
        let template = self.local_templates.len();
        self.local_templates.push(LocalTemplate {
            decl: function.clone(),
            scope_depth: self.scopes.len(),
            in_progress: false,
            specializations: Vec::new(),
        });
        let ty = self.capture_wildcards(Ty::Function(params, Box::new(ret)));
        if self.scopes.is_empty() {
            self.push_scope();
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(
                function.name.clone(),
                ValueInfo {
                    ty,
                    mutable: false,
                    stable: true,
                    template: Some(template),
                    local_params: None,
                },
            );
        }
    }

    /// A call to a local function with omitted parameter types: the argument
    /// types select (and on first use check) the specialization. Arguments
    /// are checked once here; explicit parameters check their argument
    /// against the declared type, omitted ones take the argument's type.
    fn check_template_call(
        &mut self,
        template: usize,
        callee_span: crate::source::Span,
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
    ) -> Ty {
        let decl = self.local_templates[template].decl.clone();
        if self.report_recursive_template(template, callee_span) {
            for arg in args {
                self.check_expr(&arg.value);
            }
            return Ty::Unknown;
        }
        let mut bound: Vec<Option<&crate::ast::CallArg>> = vec![None; decl.params.len()];
        let mut complete = true;
        let mut unknown_names = false;
        // Named arguments bind by declaration name and positional arguments
        // fill the remaining parameters in order, as for any declared
        // function; lowering hands the runtime the declaration order.
        for arg in args {
            let Some(name) = &arg.name else {
                continue;
            };
            match decl.params.iter().position(|param| param.name == *name) {
                Some(index) if bound[index].is_none() => bound[index] = Some(arg),
                Some(_) => {
                    self.check_expr(call_arg_value_expr(arg));
                    self.add_error(
                        "duplicate_argument",
                        format!("parameter '{name}' is supplied more than once explicitly"),
                        arg.span,
                    );
                    complete = false;
                }
                None => {
                    self.check_expr(call_arg_value_expr(arg));
                    self.add_error(
                        "unknown_argument_name",
                        format!(
                            "local function '{}' has no parameter named '{}'",
                            decl.name, name
                        ),
                        arg.span,
                    );
                    complete = false;
                    unknown_names = true;
                }
            }
        }
        let mut positional = 0;
        for arg in args.iter().filter(|arg| arg.name.is_none()) {
            while positional < bound.len() && bound[positional].is_some() {
                positional += 1;
            }
            if positional >= bound.len() {
                self.check_expr(&arg.value);
                self.add_error(
                    "invalid_argument_count",
                    format!(
                        "call expects {} arguments, got {}",
                        decl.params.len(),
                        args.len()
                    ),
                    span,
                );
                complete = false;
                continue;
            }
            bound[positional] = Some(arg);
            positional += 1;
        }

        // Omitted parameters take their types from the arguments. An argument
        // with no type of its own, a lambda with untyped parameters or another
        // local function with omitted parameter types, is deferred: the body
        // is checked on trial to see how it calls that parameter, and the
        // argument is then checked against the function type those calls
        // describe.
        let mut slots: Vec<Option<Ty>> = Vec::new();
        let mut deferred: Vec<(usize, usize, &crate::ast::CallArg)> = Vec::new();
        for (index, (param, arg)) in decl.params.iter().zip(&bound).enumerate() {
            match (arg, &param.ty) {
                (Some(arg), None) if self.argument_needs_expected_type(&arg.value) => {
                    deferred.push((index, slots.len(), arg));
                    slots.push(None);
                    continue;
                }
                (Some(arg), Some(ty)) => {
                    let expected = self.ty_from_type_ref(ty);
                    let actual = self.check_expr_against(&arg.value, &expected);
                    self.require_assignable(
                        &actual,
                        &expected,
                        arg.span,
                        "invalid_argument_type",
                        format!(
                            "argument for '{}' has type '{}' but expects '{}'",
                            param.name,
                            actual.describe(),
                            expected.describe()
                        ),
                    );
                }
                (Some(arg), None) => {
                    let before = self.diagnostics.len();
                    let actual = self.check_expr(&arg.value);
                    if self.ty_is_incomplete(&actual) {
                        // The argument's own diagnostic, such as an empty
                        // collection without a type, already says what is
                        // missing; add the template's view only otherwise.
                        if self.diagnostics.len() == before {
                            self.add_error(
                                "unresolved_argument_type",
                                format!(
                                    "the type of this argument is not known here, so local function '{}' cannot infer its parameter '{}'; write the type on the argument, for example with a typed binding or lambda parameter",
                                    decl.name, param.name
                                ),
                                arg.value.span(),
                            );
                        }
                        complete = false;
                        slots.push(None);
                    } else {
                        slots.push(Some(actual));
                    }
                }
                (None, _) if param.initializer.is_some() => {
                    if param.ty.is_none() {
                        let ty = self.probe_expr_type(param.initializer.as_ref().unwrap());
                        if self.ty_is_incomplete(&ty) {
                            complete = false;
                            slots.push(None);
                        } else {
                            slots.push(Some(ty));
                        }
                    }
                }
                (None, _) => {
                    // A misspelled name was most likely meant for this
                    // parameter; its own error already says so.
                    if !unknown_names {
                        self.add_error(
                            "invalid_argument_count",
                            format!(
                                "call to local function '{}' is missing argument '{}'",
                                decl.name, param.name
                            ),
                            span,
                        );
                    }
                    complete = false;
                    if param.ty.is_none() {
                        slots.push(None);
                    }
                }
            }
        }
        // Deferred arguments may depend on each other (`f(g(1))` learns `g`
        // first), so keep trying until a pass infers nothing new.
        while complete && !deferred.is_empty() {
            let mut progressed = false;
            let mut remaining = Vec::new();
            for (param_index, slot, arg) in deferred {
                let param = &decl.params[param_index];
                let call_types = match self.infer_parameter_call_types(
                    template,
                    &decl,
                    &slots,
                    &param.name,
                ) {
                    ParameterCalls::Inferred(types) => types,
                    ParameterCalls::NoCall => {
                        remaining.push((param_index, slot, arg));
                        continue;
                    }
                    ParameterCalls::Recursive => {
                        complete = false;
                        continue;
                    }
                    ParameterCalls::Conflict(calls) => {
                        let calls = calls
                            .iter()
                            .map(|types| {
                                format!(
                                    "({})",
                                    types
                                        .iter()
                                        .map(|ty| ty.describe())
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(" and ");
                        self.add_error(
                                "unresolved_argument_type",
                                format!(
                                    "local function '{}' calls '{}' with different argument types, {}, so '{}' cannot be inferred from this argument; write the type of '{}' or of the argument",
                                    decl.name, param.name, calls, param.name, param.name
                                ),
                                arg.value.span(),
                            );
                        complete = false;
                        continue;
                    }
                };
                progressed = true;
                if let Expr::Lambda { params, .. } = &arg.value
                    && params.len() != call_types.len()
                {
                    self.add_error(
                        "invalid_argument_type",
                        format!(
                            "this lambda takes {} parameter{}, but local function '{}' calls '{}' with {} argument{}",
                            params.len(),
                            if params.len() == 1 { "" } else { "s" },
                            decl.name,
                            param.name,
                            call_types.len(),
                            if call_types.len() == 1 { "" } else { "s" }
                        ),
                        arg.value.span(),
                    );
                    complete = false;
                    continue;
                }
                let expected = Ty::Function(call_types, Box::new(Ty::Unknown));
                let actual = self.check_expr_against(&arg.value, &expected);
                if self.ty_is_incomplete(&actual) {
                    complete = false;
                } else {
                    slots[slot] = Some(actual);
                }
            }
            deferred = remaining;
            if !progressed {
                break;
            }
        }
        for (param_index, _, arg) in &deferred {
            if !complete {
                break;
            }
            let param = &decl.params[*param_index];
            self.add_error(
                "unresolved_argument_type",
                format!(
                    "the type of this argument is not known here, and local function '{}' does not call '{}' with arguments of known types, so '{}' cannot be inferred; write the type of '{}' or of the argument",
                    decl.name, param.name, param.name, param.name
                ),
                arg.value.span(),
            );
            complete = false;
        }
        if !complete {
            return Ty::Unknown;
        }
        let key = slots
            .into_iter()
            .map(|slot| slot.expect("every omitted parameter has a type once complete"))
            .collect();
        let Some((index, _, ret)) = self.specialize_local_template(template, key, callee_span)
        else {
            return Ty::Unknown;
        };
        self.checked_types
            .specialized_uses
            .insert((callee_span.start, callee_span.end), index);
        ret
    }

    /// True for an argument that has no type of its own and takes it from
    /// the expected type: a lambda with an untyped parameter, or a local
    /// function with omitted parameter types.
    fn argument_needs_expected_type(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Lambda { params, .. } => params.iter().any(|param| param.ty.is_none()),
            Expr::Identifier { name, .. } => self
                .lookup_scoped_value(name)
                .is_some_and(|value| value.template.is_some()),
            Expr::Group { inner, .. } => self.argument_needs_expected_type(inner),
            _ => false,
        }
    }

    /// Learns the argument types a template body passes to its parameter
    /// `name` by checking the body on trial with that parameter unknown and
    /// the other omitted parameters bound to `slots`. Returns the types of
    /// one complete call when every complete call agrees; the trial leaves
    /// no diagnostics or recorded facts behind.
    fn infer_parameter_call_types(
        &mut self,
        template: usize,
        decl: &FunctionDecl,
        slots: &[Option<Ty>],
        name: &str,
    ) -> ParameterCalls {
        let mut trial = decl.clone();
        let mut slot_types = slots.iter();
        for param in &mut trial.params {
            if param.ty.is_none() {
                let ty = slot_types.next().cloned().flatten();
                let ty = if param.name == name { None } else { ty };
                param.ty = Some(checked_type_ref(&ty.unwrap_or(Ty::Unknown), param.span));
            }
        }
        let diagnostics_len = self.diagnostics.len();
        let templates = self.local_templates.clone();
        let checked_types = self.checked_types.clone();
        let previous_probe = self.call_probe.replace(CallProbe {
            name: name.to_string(),
            observed: Vec::new(),
        });
        self.check_in_template_environment(template, &trial);
        let probe = std::mem::replace(&mut self.call_probe, previous_probe)
            .expect("call probe is set for the trial");
        let recursion = self.diagnostics[diagnostics_len..]
            .iter()
            .find(|diagnostic| diagnostic.code == "recursive_local_function_parameters")
            .cloned();
        self.diagnostics.truncate(diagnostics_len);
        self.local_templates = templates;
        self.checked_types = checked_types;
        if let Some(recursion) = recursion {
            self.diagnostics.push(recursion);
            return ParameterCalls::Recursive;
        }

        let mut complete = probe
            .observed
            .into_iter()
            .filter(|types| !types.iter().any(|ty| self.ty_is_incomplete(ty)))
            .collect::<Vec<_>>();
        complete.dedup();
        match complete.len() {
            0 => ParameterCalls::NoCall,
            1 => ParameterCalls::Inferred(complete.remove(0)),
            _ => ParameterCalls::Conflict(complete),
        }
    }

    /// Checks `function` as a body of `template`: in the lexical environment
    /// of the declaration, outside any enclosing loop or yield, and marked in
    /// progress so a recursive call through the template is reported.
    fn check_in_template_environment(&mut self, template: usize, function: &FunctionDecl) -> Ty {
        let scope_depth = self.local_templates[template].scope_depth;
        let inner_scopes = self.scopes.split_off(scope_depth.min(self.scopes.len()));
        let previous_loop_depth = std::mem::take(&mut self.loop_depth);
        let previous_yield_frames = std::mem::take(&mut self.yield_frames);
        let previous_specializing = std::mem::replace(&mut self.specializing_template, true);
        self.local_templates[template].in_progress = true;
        self.checking_local_function = true;
        let ret = self.check_function(function);
        self.local_templates[template].in_progress = false;
        self.specializing_template = previous_specializing;
        self.yield_frames = previous_yield_frames;
        self.loop_depth = previous_loop_depth;
        self.scopes.extend(inner_scopes);
        ret
    }

    /// A local function with omitted parameter types used as a value: the
    /// expected function type supplies the missing parameter types.
    fn check_template_reference(
        &mut self,
        template: usize,
        span: crate::source::Span,
        expected: &Ty,
    ) -> Ty {
        let decl = self.local_templates[template].decl.clone();
        if let Ty::Function(expected_params, _) = expected
            && expected_params.len() != decl.params.len()
        {
            self.add_error(
                "local_function_arity_mismatch",
                format!(
                    "local function '{}' takes {} parameter{}, but this use expects '{}' with {}",
                    decl.name,
                    decl.params.len(),
                    if decl.params.len() == 1 { "" } else { "s" },
                    expected.describe(),
                    expected_params.len()
                ),
                span,
            );
            return Ty::Unknown;
        }
        let key = match expected {
            Ty::Function(expected_params, _) if expected_params.len() == decl.params.len() => {
                let key = decl
                    .params
                    .iter()
                    .zip(expected_params)
                    .filter(|(param, _)| param.ty.is_none())
                    .map(|(_, ty)| ty.clone())
                    .collect::<Vec<_>>();
                (!key.iter().any(|ty| self.ty_is_incomplete(ty))).then_some(key)
            }
            _ => None,
        };
        let Some(key) = key else {
            let example = decl
                .params
                .iter()
                .map(|param| {
                    param
                        .ty
                        .as_ref()
                        .map(|ty| self.ty_from_type_ref(ty).describe())
                        .unwrap_or_else(|| "T".to_string())
                })
                .collect::<Vec<_>>()
                .join(", ");
            self.add_error(
                "unresolved_local_function_type",
                format!(
                    "local function '{}' omits parameter types, so it can only be used where those types are known: call it directly, or use it where a function type such as 'fn({}) -> ...' is expected",
                    decl.name, example
                ),
                span,
            );
            return Ty::Unknown;
        };
        let Ty::Function(expected_params, expected_ret) = expected else {
            unreachable!("template reference key requires an expected function type");
        };
        // Explicit parameters are not part of the key; the expected type must
        // still agree with them, since calls through the expected type pass
        // its parameter types.
        for (param, expected_param) in decl.params.iter().zip(expected_params) {
            let Some(declared) = param.ty.as_ref() else {
                continue;
            };
            let declared = self.ty_from_type_ref(declared);
            if self.ty_is_incomplete(expected_param)
                || self.is_assignable(expected_param, &declared)
            {
                continue;
            }
            self.add_error(
                "local_function_parameter_mismatch",
                format!(
                    "local function '{}' declares parameter '{}' as '{}', but this use expects '{}', where it is '{}'",
                    decl.name,
                    param.name,
                    declared.describe(),
                    expected.describe(),
                    expected_param.describe()
                ),
                span,
            );
            return Ty::Unknown;
        }
        let Some((index, params, ret)) = self.specialize_local_template(template, key, span) else {
            return Ty::Unknown;
        };
        if !self.ty_is_incomplete(expected_ret) && !self.is_assignable(&ret, expected_ret) {
            let with = params
                .iter()
                .map(|param| param.describe())
                .collect::<Vec<_>>()
                .join(", ");
            self.add_error(
                "local_function_return_mismatch",
                format!(
                    "local function '{}' returns '{}' when its parameters are ({}), but this use expects '{}', which returns '{}'",
                    decl.name,
                    ret.describe(),
                    with,
                    expected.describe(),
                    expected_ret.describe()
                ),
                span,
            );
            return Ty::Unknown;
        }
        self.checked_types
            .specialized_uses
            .insert((span.start, span.end), index);
        Ty::Function(params, Box::new(ret))
    }

    /// Reports a use of `template` from inside its own body, which cannot be
    /// specialized because its parameter types would depend on themselves.
    /// Returns true when the use was recursive.
    fn report_recursive_template(
        &mut self,
        template: usize,
        use_span: crate::source::Span,
    ) -> bool {
        if !self.local_templates[template].in_progress {
            return false;
        }
        let decl = &self.local_templates[template].decl;
        let omitted = decl
            .params
            .iter()
            .filter(|param| param.ty.is_none())
            .map(|param| format!("'{}'", param.name))
            .collect::<Vec<_>>();
        let (noun, names) = if omitted.len() == 1 {
            ("type", omitted[0].clone())
        } else {
            ("types", omitted.join(", "))
        };
        self.diagnostics.push(
            Diagnostic::error(
                "recursive_local_function_parameters",
                format!(
                    "local function '{}' calls itself, so its parameter types cannot be inferred from each use; write the {} of {}",
                    decl.name, noun, names
                ),
                use_span,
            )
            .with_note(format!(
                "'{}' is declared at {}:{}",
                decl.name, decl.span.start_pos.line, decl.span.start_pos.column
            )),
        );
        true
    }

    /// Returns the specialization of `template` for `key`, checking the body
    /// in the declaration's lexical environment the first time the
    /// combination is requested.
    fn specialize_local_template(
        &mut self,
        template: usize,
        key: Vec<Ty>,
        use_span: crate::source::Span,
    ) -> Option<(usize, Vec<Ty>, Ty)> {
        if let Some((index, existing)) = self.local_templates[template]
            .specializations
            .iter()
            .enumerate()
            .find(|(_, existing)| existing.key == key)
        {
            return Some((index, existing.params.clone(), existing.ret.clone()));
        }
        let decl = self.local_templates[template].decl.clone();
        if self.report_recursive_template(template, use_span) {
            return None;
        }

        let mut specialized = decl.clone();
        let mut key_types = key.iter();
        let mut params = Vec::with_capacity(decl.params.len());
        for param in &mut specialized.params {
            match &param.ty {
                Some(ty) => params.push(self.ty_from_type_ref(ty)),
                None => {
                    let ty = key_types.next().cloned().unwrap_or(Ty::Unknown);
                    param.ty = Some(checked_type_ref(&ty, param.span));
                    params.push(ty);
                }
            }
        }

        let first_new_diagnostic = self.diagnostics.len();
        let ret = self.check_in_template_environment(template, &specialized);

        let described = decl
            .params
            .iter()
            .zip(&params)
            .map(|(param, ty)| format!("{} {}", param.name, ty.describe()))
            .collect::<Vec<_>>()
            .join(", ");
        for diagnostic in &mut self.diagnostics[first_new_diagnostic..] {
            diagnostic.notes.push(format!(
                "in local function '{}' checked with ({}) for the use at {}:{}",
                decl.name, described, use_span.start_pos.line, use_span.start_pos.column
            ));
        }

        let index = self.local_templates[template].specializations.len();
        self.local_templates[template]
            .specializations
            .push(TemplateSpecialization {
                key,
                params: params.clone(),
                ret: ret.clone(),
            });
        let ret_ref = match &decl.return_type {
            Some(TypeRef::Wildcard { .. }) => Some(checked_type_ref(&ret, decl.span)),
            _ => None,
        };
        self.checked_types
            .specializations
            .entry((decl.span.start, decl.span.end))
            .or_default()
            .push(SpecializedSignature {
                params: specialized
                    .params
                    .iter()
                    .map(|param| param.ty.clone().expect("specialized parameter type"))
                    .collect(),
                ret: ret_ref,
            });
        Some((index, params, ret))
    }

    fn check_pattern_binding_stmt(&mut self, stmt: &PatternBindingStmt) {
        if !stmt.clauses.is_empty() {
            for clause in &stmt.clauses {
                let value_ty = self.check_expr(&clause.value);
                self.require_safe_let_pattern(
                    &clause.pattern,
                    &value_ty,
                    &clause.value,
                    clause.pattern.span(),
                );
                self.bind_pattern(&clause.pattern, &value_ty);
            }
            return;
        }
        let value_ty = self.check_expr(&stmt.value);
        self.require_safe_let_pattern(&stmt.pattern, &value_ty, &stmt.value, stmt.pattern.span());
        self.bind_pattern(&stmt.pattern, &value_ty);
    }

    fn block_guarantees_control_exit(&self, block: &Block) -> bool {
        block
            .statements
            .iter()
            .any(|statement| self.stmt_guarantees_control_exit(statement))
    }

    fn stmt_guarantees_control_exit(&self, stmt: &Stmt) -> bool {
        match stmt {
            Stmt::Return(_) | Stmt::Break(_) | Stmt::Continue(_) => true,
            Stmt::Expr(expr_stmt) => self.expr_guarantees_control_exit(&expr_stmt.expr),
            Stmt::If(stmt) => self.if_stmt_guarantees_control_exit(stmt),
            Stmt::Match(stmt) => self.match_stmt_guarantees_control_exit(stmt),
            _ => false,
        }
    }

    fn expr_guarantees_control_exit(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Group { inner, .. } => self.expr_guarantees_control_exit(inner),
            Expr::Return { .. } | Expr::Break { .. } | Expr::Continue { .. } => true,
            Expr::Call {
                callee,
                args,
                uses_brace_syntax,
                ..
            } => self.call_returns_never(callee, args, *uses_brace_syntax),
            _ => false,
        }
    }

    fn call_returns_never(
        &self,
        callee: &Expr,
        args: &[crate::ast::CallArg],
        uses_brace_syntax: bool,
    ) -> bool {
        if let Some((_, ret)) =
            self.callable_signature_for_args_probe(callee, args, uses_brace_syntax)
        {
            return matches!(ret, Ty::Never);
        }

        matches!(self.probe_expr_type(callee), Ty::Function(_, ret) if matches!(*ret, Ty::Never))
    }

    fn if_stmt_guarantees_control_exit(&self, stmt: &IfStmt) -> bool {
        self.block_guarantees_control_exit(&stmt.then_block)
            && stmt
                .else_branch
                .as_ref()
                .is_some_and(|branch| self.else_branch_guarantees_control_exit(branch))
    }

    fn else_branch_guarantees_control_exit(&self, branch: &ElseBranch) -> bool {
        match branch {
            ElseBranch::If(stmt) => self.if_stmt_guarantees_control_exit(stmt),
            ElseBranch::Block(block) => self.block_guarantees_control_exit(block),
        }
    }

    fn match_stmt_guarantees_control_exit(&self, stmt: &MatchStmt) -> bool {
        stmt.cases
            .iter()
            .all(|case| self.match_case_body_guarantees_control_exit(&case.body))
    }

    fn match_case_body_guarantees_control_exit(&self, body: &MatchCaseBody) -> bool {
        match body {
            MatchCaseBody::Block(block) => self.block_guarantees_control_exit(block),
            MatchCaseBody::Expr(_) => false,
        }
    }

    fn require_refutable_if_pattern(
        &mut self,
        pattern: &Pattern,
        scrutinee: &Ty,
        span: crate::source::Span,
    ) {
        if self.pattern_is_irrefutable(pattern, scrutinee) {
            self.add_error(
                "irrefutable_if_let",
                format!(
                    "if let pattern is irrefutable for value of type '{}'; use 'let' instead",
                    scrutinee.describe()
                ),
                span,
            );
        }
    }

    /// The head of `for condition { ... }`: a Bool whose positive narrowings
    /// are visible in the body.
    fn check_loop_condition(&mut self, condition: &Expr) {
        let condition_ty = self.check_expr(condition);
        self.require_bool(
            &condition_ty,
            condition.span(),
            "loop condition must be Bool",
        );
        for narrowing in self.type_narrowings_for_condition(condition, true) {
            self.define_local(&narrowing.name, narrowing.ty, false);
        }
    }

    fn require_irrefutable_for_pattern(
        &mut self,
        pattern: &Pattern,
        scrutinee: &Ty,
        span: crate::source::Span,
    ) {
        if !self.for_pattern_is_irrefutable(pattern, scrutinee) {
            self.add_error(
                "refutable_for_pattern",
                format!(
                    "for pattern must be irrefutable for value of type '{}'",
                    scrutinee.describe()
                ),
                span,
            );
        }
    }

    fn for_pattern_is_irrefutable(&self, pattern: &Pattern, scrutinee: &Ty) -> bool {
        match pattern {
            Pattern::Wildcard { .. } | Pattern::Binding { .. } => true,
            Pattern::Extract { .. } | Pattern::Literal { .. } => false,
            Pattern::Alias { inner, .. } => self.for_pattern_is_irrefutable(inner, scrutinee),
            Pattern::Type { target, .. } => {
                !matches!(scrutinee, Ty::Unknown)
                    && self.is_assignable(scrutinee, &self.ty_from_type_ref(target))
            }
            Pattern::Tuple { elements, .. } => match self.positional_pattern_items(scrutinee) {
                Some(items) if items.len() == elements.len() => elements
                    .iter()
                    .zip(items.iter())
                    .all(|(pattern, item)| self.for_pattern_is_irrefutable(pattern, item)),
                // No contract or wrong arity is reported when the pattern is
                // bound; a refutability error on top would mislead.
                _ => true,
            },
            Pattern::List { elements, rest, .. } => {
                elements.is_empty() && rest.is_some() && self.list_element_type(scrutinee).is_some()
            }
            Pattern::Record { path, fields, .. } => {
                let Some((is_enum_case, target_ty, target_fields)) =
                    self.lookup_record_pattern_target(path, scrutinee)
                else {
                    return false;
                };
                !is_enum_case
                    && self.is_assignable(scrutinee, &target_ty)
                    && fields.iter().all(|field| {
                        target_fields
                            .iter()
                            .find(|(name, _)| name == &field.name)
                            .is_some_and(|(_, ty)| {
                                self.for_pattern_is_irrefutable(&field.pattern, ty)
                            })
                    })
            }
            Pattern::Constructor { path, args, .. } => {
                if self.lookup_case_by_pattern(path, scrutinee).is_some() {
                    return false;
                }
                let Some((false, destructured_ty, fields)) =
                    self.lookup_record_pattern_target(path, scrutinee)
                else {
                    return false;
                };
                self.is_assignable(scrutinee, &destructured_ty)
                    && fields.len() <= 1
                    && args.len() == fields.len()
                    && args
                        .iter()
                        .zip(fields.iter())
                        .all(|(pattern, (_, ty))| self.for_pattern_is_irrefutable(pattern, ty))
            }
        }
    }

    fn require_safe_let_pattern(
        &mut self,
        pattern: &Pattern,
        scrutinee: &Ty,
        source: &Expr,
        span: crate::source::Span,
    ) {
        if !self.pattern_is_irrefutable(pattern, scrutinee)
            && !self.source_expr_proves_pattern_match(pattern, source)
        {
            self.add_error(
                "refutable_let_pattern",
                format!(
                    "plain 'let' pattern may fail for value of type '{}'; add an 'else' fallback",
                    scrutinee.describe()
                ),
                span,
            );
        }
    }

    fn source_expr_proves_pattern_match(&self, pattern: &Pattern, source: &Expr) -> bool {
        match (pattern, source) {
            (pattern, Expr::Group { inner, .. }) => {
                self.source_expr_proves_pattern_match(pattern, inner)
            }
            (Pattern::Wildcard { .. } | Pattern::Binding { .. }, _) => true,
            (Pattern::Alias { inner, .. }, source) => {
                self.source_expr_proves_pattern_match(inner, source)
            }
            // `<-` extraction always needs an explicit fallback. Otherwise a
            // harmless refactor from `Some(5)` to `value Option[Int] = Some(5)`
            // changes whether control flow is required.
            (Pattern::Extract { .. }, _) => false,
            (Pattern::List { elements, rest, .. }, Expr::ListLiteral { items, .. })
                if !items.iter().any(|item| matches!(item, Expr::Spread { .. }))
                    && (rest.is_some() || elements.len() == items.len()) =>
            {
                items.len() >= elements.len()
                    && elements
                        .iter()
                        .zip(items.iter())
                        .all(|(pattern, item)| self.source_expr_proves_pattern_match(pattern, item))
            }
            (Pattern::Record { .. }, _) => false,
            (Pattern::Constructor { path, args, .. }, source) => {
                let Some((source_path, source_args)) = self.constructor_expr_parts(source) else {
                    return false;
                };
                source_path.as_slice() == path.as_slice()
                    && source_args.len() == args.len()
                    && args
                        .iter()
                        .zip(source_args.iter())
                        .all(|(pattern, item)| self.source_expr_proves_pattern_match(pattern, item))
            }
            (Pattern::Literal { value, .. }, source) => self.literal_exprs_equal(value, source),
            (Pattern::Type { .. }, _) => false,
            _ => false,
        }
    }

    fn constructor_expr_parts<'b>(&self, source: &'b Expr) -> Option<(Vec<String>, Vec<&'b Expr>)> {
        match source {
            Expr::Group { inner, .. } => self.constructor_expr_parts(inner),
            Expr::Call { callee, args, .. } => {
                let path = expr_path_for_known_value(callee)?;
                if self.lookup_case_by_path(&path).is_none()
                    && self.lookup_destructured_type_pattern(&path).is_none()
                {
                    return None;
                }
                Some((path, args.iter().map(|arg| &arg.value).collect()))
            }
            other => {
                let path = expr_path_for_known_value(other)?;
                let case = self.lookup_case_by_path(&path)?;
                case.params.is_empty().then_some((path, Vec::new()))
            }
        }
    }

    fn literal_exprs_equal(&self, left: &Expr, right: &Expr) -> bool {
        match (left, right) {
            (left, Expr::Group { inner, .. }) => self.literal_exprs_equal(left, inner),
            (Expr::Unit { .. }, Expr::Unit { .. }) => true,
            (Expr::Bool { value: left, .. }, Expr::Bool { value: right, .. }) => left == right,
            (Expr::Integer { raw: left, .. }, Expr::Integer { raw: right, .. }) => {
                parse_integer_literal(left, false) == parse_integer_literal(right, false)
            }
            (Expr::Float { raw: left, .. }, Expr::Float { raw: right, .. }) => {
                parse_float_literal(left) == parse_float_literal(right)
            }
            (Expr::Decimal { raw: left, .. }, Expr::Decimal { raw: right, .. }) => {
                Decimal::literal(left) == Decimal::literal(right)
            }
            (Expr::String { raw: left, .. }, Expr::String { raw: right, .. }) => left == right,
            _ => false,
        }
    }

    fn check_match_case_against(&mut self, case: &MatchCase, value_ty: &Ty, expected: &Ty) -> Ty {
        self.push_scope();
        self.bind_pattern(&case.pattern, value_ty);
        if let Some(guard) = &case.guard {
            let guard_ty = self.check_expr(guard);
            self.require_bool(&guard_ty, guard.span(), "match guard must be Bool");
        }
        let ty = match &case.body {
            MatchCaseBody::Block(block) => self.check_block_against(block, expected),
            MatchCaseBody::Expr(expr) => self.check_expr_against(expr, expected),
        };
        self.pop_scope();
        ty
    }

    fn check_for_binding(
        &mut self,
        binding: &ForBinding,
        allow_lifted: bool,
    ) -> Option<ForYieldFamily> {
        if let Some(pattern) = &binding.pattern {
            let (value_ty, family) = if let Some(iterable) = &binding.iterable {
                let iterable_ty = self.check_expr(iterable);
                self.for_generator_source(&iterable_ty, allow_lifted, iterable.span())
            } else {
                (
                    binding
                        .values
                        .first()
                        .map(|expr| self.check_expr(expr))
                        .unwrap_or(Ty::Unknown),
                    None,
                )
            };
            self.require_irrefutable_for_pattern(pattern, &value_ty, pattern.span());
            self.bind_pattern(pattern, &value_ty);
            return family;
        }
        let mut generator_family = None;
        let slot_types = if let Some(iterable) = &binding.iterable {
            let iterable_ty = self.check_expr(iterable);
            let (item_ty, family) =
                self.for_generator_source(&iterable_ty, allow_lifted, iterable.span());
            generator_family = family;
            if let Some(kind) = binding.destructure {
                self.check_destructure_source(&item_ty, kind, binding.bindings.len(), binding.span);
                if kind == DestructureKind::Record {
                    self.record_binding_slot_types(&item_ty, &binding.bindings, binding.span)
                } else {
                    self.destructure_slots(&item_ty, binding.bindings.len(), kind)
                }
            } else {
                vec![item_ty]
            }
        } else {
            let value_types = binding
                .values
                .iter()
                .enumerate()
                .map(|(index, expr)| {
                    if binding.bindings.len() == 1 {
                        if let Some(expected) = binding.bindings[0]
                            .ty
                            .as_ref()
                            .map(|ty| self.ty_from_type_ref(ty))
                        {
                            return self.check_expr_against(expr, &expected);
                        }
                    }
                    if let Some(expected) = binding
                        .bindings
                        .get(index)
                        .and_then(|binding| binding.ty.as_ref())
                        .map(|ty| self.ty_from_type_ref(ty))
                    {
                        self.check_expr_against(expr, &expected)
                    } else {
                        self.check_expr(expr)
                    }
                })
                .collect::<Vec<_>>();
            if let Some(kind) = binding.destructure {
                let value_ty = value_types.first().cloned().unwrap_or(Ty::Unknown);
                self.check_destructure_source(
                    &value_ty,
                    kind,
                    binding.bindings.len(),
                    binding.span,
                );
                if kind == DestructureKind::Record {
                    self.record_binding_slot_types(&value_ty, &binding.bindings, binding.span)
                } else {
                    self.destructure_slots(&value_ty, binding.bindings.len(), kind)
                }
            } else {
                (0..binding.bindings.len())
                    .map(|index| value_types.get(index).cloned().unwrap_or(Ty::Unknown))
                    .collect()
            }
        };
        for (index, local) in binding.bindings.iter().enumerate() {
            let inferred = slot_types.get(index).cloned().unwrap_or(Ty::Unknown);
            let explicit = local.ty.as_ref().map(|ty| self.ty_from_type_ref(ty));
            let ty = explicit.clone().unwrap_or_else(|| inferred.clone());
            self.define_local(&local.name, ty, local.mutable);
        }
        generator_family
    }

    fn for_generator_source(
        &mut self,
        source_ty: &Ty,
        allow_lifted: bool,
        span: crate::source::Span,
    ) -> (Ty, Option<ForYieldFamily>) {
        if let Some(item_ty) = self.known_iterable_item_type(source_ty) {
            return (item_ty, Some(ForYieldFamily::Iterable));
        }
        if matches!(source_ty, Ty::Unknown) {
            return (Ty::Unknown, Some(ForYieldFamily::Unknown));
        }
        let allowed = if allow_lifted {
            "Iterable, Iterator, Option, Result, or Either"
        } else {
            "Iterable or Iterator"
        };
        self.add_error(
            "invalid_for_generator_source",
            format!(
                "for generator source must be {allowed}, got '{}'",
                source_ty.describe()
            ),
            span,
        );
        (Ty::Unknown, None)
    }

    fn binding_slot_types(&mut self, binding_stmt: &BindingStmt, value_types: &[Ty]) -> Vec<Ty> {
        if let Some(kind) = binding_stmt.destructure {
            let value_ty = value_types.first().cloned().unwrap_or(Ty::Unknown);
            self.check_destructure_source(
                &value_ty,
                kind,
                binding_stmt.bindings.len(),
                binding_stmt.span,
            );
            if kind == DestructureKind::Record {
                return self.record_binding_slot_types(
                    &value_ty,
                    &binding_stmt.bindings,
                    binding_stmt.span,
                );
            }
            return self.destructure_slots(&value_ty, binding_stmt.bindings.len(), kind);
        }
        (0..binding_stmt.bindings.len())
            .map(|index| value_types.get(index).cloned().unwrap_or(Ty::Unknown))
            .collect()
    }

    fn record_binding_slot_types(
        &mut self,
        ty: &Ty,
        bindings: &[crate::ast::Binding],
        _span: crate::source::Span,
    ) -> Vec<Ty> {
        if matches!(ty, Ty::Unknown) {
            return vec![Ty::Unknown; bindings.len()];
        }
        let Some(fields) = self.destructure_record_fields(ty) else {
            return vec![Ty::Unknown; bindings.len()];
        };
        let field_map = fields
            .into_iter()
            .map(|(name, ty, inaccessible_visibility)| (name, (ty, inaccessible_visibility)))
            .collect::<HashMap<_, _>>();
        let mut seen = HashSet::new();
        bindings
            .iter()
            .map(|binding| {
                let field_name = binding
                    .field_name
                    .clone()
                    .or_else(|| {
                        if binding.name == "_" {
                            self.add_error(
                                "invalid_destructure",
                                "brace destructuring matches by field name; omit fields you do not need",
                                binding.span,
                            );
                            None
                        } else {
                            Some(binding.name.clone())
                        }
                    });
                let Some(field_name) = field_name else {
                    return Ty::Unknown;
                };
                if !seen.insert(field_name.clone()) {
                    self.add_error(
                        "invalid_destructure",
                        format!("duplicate named destructuring field '{}'", field_name),
                        binding.span,
                    );
                }
                let Some((field_ty, inaccessible)) = field_map.get(&field_name).cloned() else {
                    self.add_error(
                        "invalid_destructure",
                        format!(
                            "type '{}' does not have a field named '{}'",
                            ty.describe(),
                            field_name
                        ),
                        binding.span,
                    );
                    return Ty::Unknown;
                };
                if let Some(visibility) = inaccessible {
                    self.add_error(
                        "invalid_destructure",
                        format!(
                            "cannot destructure {} field '{}' from this scope",
                            visibility_label(visibility),
                            field_name
                        ),
                        binding.span,
                    );
                    return Ty::Unknown;
                }
                field_ty
            })
            .collect()
    }

    fn destructure_record_fields(&self, ty: &Ty) -> Option<Vec<(String, Ty, Option<Visibility>)>> {
        match ty {
            Ty::Record(fields) => Some(
                fields
                    .iter()
                    .map(|(name, ty)| (name.clone(), ty.clone(), None))
                    .collect(),
            ),
            Ty::Named(name, _) => self.lookup_any_type(name).map(|sig| {
                sig.fields
                    .iter()
                    .map(|field| {
                        (
                            field.name.clone(),
                            field.ty.clone(),
                            (!self.can_access_field(&sig, field)).then_some(field.visibility),
                        )
                    })
                    .collect()
            }),
            _ => None,
        }
    }

    fn check_destructure_source(
        &mut self,
        ty: &Ty,
        kind: DestructureKind,
        count: usize,
        span: crate::source::Span,
    ) {
        if count <= 1 || matches!(ty, Ty::Unknown) {
            return;
        }

        let valid = match kind {
            DestructureKind::Tuple => self
                .positional_pattern_items(ty)
                .is_some_and(|items| items.len() == count),
            DestructureKind::Record => matches!(ty, Ty::Record(_) | Ty::Named(_, _)),
        };
        if valid {
            return;
        }

        let message = match kind {
            DestructureKind::Tuple => match self.positional_pattern_items(ty) {
                Some(items) => format!(
                    "positional destructuring binds {count} values, but '{}' has {} visible fields",
                    ty.describe(),
                    items.len()
                ),
                None => format!(
                    "positional destructuring requires a shape or class value, got '{}'",
                    ty.describe()
                ),
            },
            DestructureKind::Record => format!(
                "brace destructuring requires a class or anonymous shape value, got '{}'",
                ty.describe()
            ),
        };
        self.add_error("invalid_destructure", message, span);
    }

    /// The field types a positional pattern such as `(a, b)` binds, in declaration
    /// order: the visible fields of a shape or class, or the fields of an anonymous
    /// shape. Mirrors positional construction with `Type(a, b)`.
    /// The element types a positional pattern reads from `scrutinee`: the
    /// members listed by the type's `unpack(...)`, in order. Anonymous shapes
    /// and types without a contract have no positional form.
    fn positional_pattern_items(&self, scrutinee: &Ty) -> Option<Vec<Ty>> {
        let Ty::Named(name, args) = scrutinee else {
            return None;
        };
        let sig = self.lookup_any_type(name)?;
        let unpack = sig.unpack.as_ref()?;
        let subst = sig
            .type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect::<HashMap<_, _>>();
        Some(
            unpack
                .iter()
                .map(|member| {
                    let ty = sig
                        .fields
                        .iter()
                        .find(|field| field.name == *member)
                        .map(|field| field.ty.clone())
                        .or_else(|| {
                            sig.methods
                                .get(member)?
                                .iter()
                                .find(|method| method.getter)
                                .map(|method| method.ret.clone())
                        })
                        .unwrap_or(Ty::Unknown);
                    substitute_type(&ty, &subst)
                })
                .collect(),
        )
    }

    fn positional_pattern_error(
        &mut self,
        scrutinee: &Ty,
        count: usize,
        span: crate::source::Span,
    ) {
        if matches!(scrutinee, Ty::Unknown) {
            return;
        }
        let described = scrutinee.describe();
        let brace_pattern = |names: &[String]| format!("let {{ {} }} = value", names.join(", "));
        let (code, message) = match scrutinee {
            Ty::Record(fields) => {
                let names = fields
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>();
                (
                    "missing_unpack",
                    format!(
                        "anonymous shape '{described}' has no positional form; destructure it by name: `{}`",
                        brace_pattern(&names)
                    ),
                )
            }
            Ty::Named(name, _) => match self.lookup_any_type(name) {
                Some(sig) if sig.unpack.is_some() => (
                    "invalid_destructure",
                    format!(
                        "positional pattern binds {count} values, but '{described}' unpacks {}",
                        sig.unpack.as_ref().map_or(0, Vec::len)
                    ),
                ),
                Some(sig) if matches!(sig.kind, TypeKind::Record | TypeKind::Class) => {
                    let names = sig
                        .fields
                        .iter()
                        .filter(|field| self.can_access_field(&sig, field))
                        .map(|field| field.name.clone())
                        .collect::<Vec<_>>();
                    (
                        "missing_unpack",
                        format!(
                            "'{described}' declares no unpack; write `{}` or add `unpack({})` to {} '{}'",
                            brace_pattern(&names),
                            names.join(", "),
                            sig.kind.label(),
                            sig.name
                        ),
                    )
                }
                _ => (
                    "invalid_destructure",
                    format!(
                        "positional pattern requires a class or shape that declares unpack, got '{described}'"
                    ),
                ),
            },
            _ => (
                "invalid_destructure",
                format!(
                    "positional pattern requires a class or shape that declares unpack, got '{described}'"
                ),
            ),
        };
        self.add_error(code, message, span);
    }

    /// `unpack(a, b)` names public fields or getters of the declaring type,
    /// each at most once. Methods and the constructor are not members a
    /// pattern may run.
    fn check_unpack_decl(&mut self, decl: &TypeDecl, unpack: &UnpackDecl, sig: &TypeSig) {
        let mut seen = HashSet::new();
        for entry in &unpack.names {
            if !seen.insert(entry.name.as_str()) {
                self.add_error(
                    "duplicate_unpack_member",
                    format!("unpack lists '{}' twice", entry.name),
                    entry.span,
                );
                continue;
            }
            if let Some(field) = sig.fields.iter().find(|field| field.name == entry.name) {
                if field.visibility != Visibility::Default {
                    self.add_error(
                        "private_unpack_member",
                        format!(
                            "unpack cannot list {} field '{}'; positional patterns read it from outside {} '{}'",
                            visibility_label(field.visibility),
                            entry.name,
                            decl.kind.label(),
                            decl.name
                        ),
                        entry.span,
                    );
                }
                continue;
            }
            let overloads = sig
                .methods
                .get(&entry.name)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            match overloads.iter().find(|method| method.getter) {
                Some(getter) => {
                    if getter.visibility != Visibility::Default {
                        self.add_error(
                            "private_unpack_member",
                            format!(
                                "unpack cannot list {} getter '{}'; positional patterns read it from outside {} '{}'",
                                visibility_label(getter.visibility),
                                entry.name,
                                decl.kind.label(),
                                decl.name
                            ),
                            entry.span,
                        );
                    }
                }
                None if !overloads.is_empty() => self.add_error(
                    "invalid_unpack_member",
                    format!(
                        "'{}' is a method; positional patterns read fields and getters only, so unpack lists fields and getters of {} '{}'",
                        entry.name,
                        decl.kind.label(),
                        decl.name
                    ),
                    entry.span,
                ),
                None => self.add_error(
                    "unknown_unpack_member",
                    format!(
                        "{} '{}' has no field or getter named '{}'",
                        decl.kind.label(),
                        decl.name,
                        entry.name
                    ),
                    entry.span,
                ),
            }
        }
    }

    fn destructure_slots(&self, ty: &Ty, count: usize, kind: DestructureKind) -> Vec<Ty> {
        if count <= 1 {
            return vec![ty.clone()];
        }
        let mut slots = match ty {
            _ if kind == DestructureKind::Tuple => self
                .positional_pattern_items(ty)
                .filter(|items| items.len() == count)
                .unwrap_or_else(|| vec![Ty::Unknown; count]),
            Ty::Record(fields) if kind == DestructureKind::Record => {
                fields.iter().map(|(_, ty)| ty.clone()).collect()
            }
            Ty::Named(name, _) if kind == DestructureKind::Record => self
                .lookup_any_type(name)
                .map(|sig| {
                    sig.fields
                        .iter()
                        .filter(|field| self.can_access_field(&sig, field))
                        .map(|field| field.ty.clone())
                        .collect()
                })
                .unwrap_or_default(),
            Ty::Unknown => vec![Ty::Unknown; count],
            _ => Vec::new(),
        };
        if slots.len() < count {
            slots.resize(count, Ty::Unknown);
        }
        slots
    }

    fn check_assignment(&mut self, assignment: &AssignmentStmt) {
        if self.current_getter {
            for target in &assignment.targets {
                if let Some(field_name) = self.getter_mutated_field(target) {
                    self.add_error(
                        "getter_mutation",
                        format!(
                            "getter '{}' cannot mutate field '{}'; getters may only read class or shape state",
                            self.current_method.as_deref().unwrap_or("<getter>"),
                            field_name
                        ),
                        target.span(),
                    );
                }
            }
        }
        let expected_types = assignment
            .targets
            .iter()
            .map(|target| self.assignment_target_type(target, assignment.operator))
            .collect::<Vec<_>>();
        let value_types = assignment
            .values
            .iter()
            .enumerate()
            .map(|(index, expr)| match expected_types.get(index) {
                Some(expected)
                    if matches!(assignment.operator, AssignOp::Assign | AssignOp::Reassign) =>
                {
                    self.check_expr_against(expr, expected)
                }
                _ => self.check_expr(expr),
            })
            .collect::<Vec<_>>();
        for (index, target) in assignment.targets.iter().enumerate() {
            let actual = value_types.get(index).cloned().unwrap_or(Ty::Unknown);
            let expected = expected_types.get(index).cloned().unwrap_or(Ty::Unknown);
            self.require_assignable(
                &actual,
                &expected,
                target.span(),
                "invalid_assignment_type",
                format!(
                    "cannot assign value of type {} to target of type {}",
                    self.diagnostic_type_phrase(&actual),
                    self.diagnostic_type_phrase(&expected)
                ),
            );
            if !matches!(assignment.operator, AssignOp::Assign | AssignOp::Reassign)
                && !expected.is_numeric()
                && !expected.is_str()
                && !matches!(expected, Ty::Unknown)
            {
                self.add_error(
                    "invalid_assignment_operator",
                    "operator assignment currently expects a numeric or string target",
                    target.span(),
                );
            }
        }
    }

    fn getter_mutated_field(&self, target: &Expr) -> Option<String> {
        match target {
            Expr::Identifier { name, .. }
                if self.lookup_scoped_value(name).is_none()
                    && self.lookup_implicit_field(name).is_some() =>
            {
                Some(name.clone())
            }
            Expr::Member { receiver, name, .. } => {
                let receiver_ty = self.probe_expr_type(receiver);
                self.field_sig_for_member(&receiver_ty, name)
                    .map(|_| name.clone())
            }
            Expr::Index { receiver, .. } => self.getter_mutated_field(receiver),
            _ => None,
        }
    }

    fn assignment_target_type(&mut self, target: &Expr, operator: AssignOp) -> Ty {
        match target {
            Expr::Identifier { name, span } => {
                if let Some(value) = self.lookup_scoped_value(name) {
                    if operator == AssignOp::Assign {
                        self.add_error(
                            "unexpected_token",
                            "use ':=' for reassignment; '=' is only for bindings and constructor initialization",
                            *span,
                        );
                    } else if !value.mutable {
                        self.add_error(
                            "assign_immutable",
                            format!("cannot assign to immutable binding '{}'", name),
                            *span,
                        );
                    } else {
                        self.mark_local_reassigned(name);
                    }
                    value.ty
                } else if let Some(field) = self.lookup_implicit_field(name) {
                    let can_initialize = self.current_method.as_deref() == Some("new");
                    if operator == AssignOp::Assign {
                        if !can_initialize {
                            self.add_error(
                                "unexpected_token",
                                "use ':=' for reassignment; '=' is only for bindings and constructor initialization",
                                *span,
                            );
                        }
                    } else if can_initialize {
                        self.add_error(
                            "unexpected_token",
                            "use '=' for field initialization in constructors; reassignment operators are only for mutation after construction",
                            *span,
                        );
                    } else if !field.mutable {
                        self.add_error(
                            "assign_immutable",
                            format!("cannot reassign read-only field '{}'", name),
                            *span,
                        );
                    }
                    field.ty
                } else if let Some(value) = self.lookup_global_value(name) {
                    if operator == AssignOp::Assign {
                        self.add_error(
                            "unexpected_token",
                            "use ':=' for reassignment; '=' is only for bindings and constructor initialization",
                            *span,
                        );
                    } else if !value.mutable {
                        self.add_error(
                            "assign_immutable",
                            format!("cannot assign to immutable binding '{}'", name),
                            *span,
                        );
                    }
                    value.ty
                } else {
                    self.add_error("undefined_name", self.undefined_value_message(name), *span);
                    Ty::Unknown
                }
            }
            Expr::Member {
                receiver,
                name,
                span,
            } => {
                let receiver_ty = self.check_expr(receiver);
                if name == "referenceId" {
                    let ty = self.check_reference_id_access(&receiver_ty, *span);
                    if !matches!(ty, Ty::Unknown) {
                        self.add_error(
                            "assign_synthetic_member",
                            "'referenceId' is read-only synthetic metadata and cannot be assigned",
                            *span,
                        );
                    }
                    return ty;
                }
                if self.reject_inaccessible_member(&receiver_ty, name, *span) {
                    return Ty::Unknown;
                }
                if let Some(field) = self.field_sig_for_member(&receiver_ty, name) {
                    if self.extension_this_private_field(receiver, &receiver_ty, name) {
                        self.add_extension_private_access_error("field", name, *span);
                        return Ty::Unknown;
                    }
                    let can_initialize =
                        self.can_initialize_field_in_constructor(receiver, &receiver_ty, name);
                    if operator == AssignOp::Assign {
                        if !can_initialize {
                            self.add_error(
                                "unexpected_token",
                                "use ':=' for reassignment; '=' is only for bindings and constructor initialization",
                                *span,
                            );
                        }
                    } else if can_initialize {
                        self.add_error(
                            "unexpected_token",
                            "use '=' for field initialization in constructors; reassignment operators are only for mutation after construction",
                            *span,
                        );
                    } else if !field.mutable {
                        self.add_error(
                            "assign_immutable",
                            format!("cannot reassign read-only field '{}'", name),
                            *span,
                        );
                    }
                    return field.ty.clone();
                }
                if self.member_getter_sig(&receiver_ty, name).is_some() {
                    self.add_error(
                        "assign_immutable",
                        format!("getter '{name}' is read-only and cannot be assigned"),
                        *span,
                    );
                }
                self.member_type(&receiver_ty, name).unwrap_or_else(|| {
                    self.add_error(
                        "unknown_member",
                        self.unknown_member_message(receiver, &receiver_ty, name),
                        *span,
                    );
                    Ty::Unknown
                })
            }
            Expr::Index {
                receiver,
                index,
                span,
                ..
            } => {
                if operator == AssignOp::Assign {
                    self.add_error(
                        "unexpected_token",
                        "use ':=' for reassignment; '=' is only for bindings and constructor initialization",
                        *span,
                    );
                }
                let receiver_ty = self.check_expr(receiver);
                let index_ty = self.check_expr(index);
                match &receiver_ty {
                    Ty::Named(name, args) if name == "LinkedList" && args.len() == 1 => {
                        self.add_error(
                            "linked_list_indexed_assignment",
                            "LinkedList does not support indexed assignment; use 'setAt(index, value)'",
                            *span,
                        );
                        Ty::Unknown
                    }
                    Ty::Named(name, args)
                        if (name == "Vector" || name == "Array") && args.len() == 1 =>
                    {
                        if !index_ty.is_int_like() && !matches!(index_ty, Ty::Unknown) {
                            self.add_error(
                                "invalid_index_type",
                                format!(
                                    "index assignment expects Int, got '{}'",
                                    index_ty.describe()
                                ),
                                index.span(),
                            );
                        }
                        args[0].clone()
                    }
                    Ty::Named(name, args) if name == "Map" && args.len() == 2 => {
                        if !self.is_assignable(&index_ty, &args[0])
                            && !matches!(index_ty, Ty::Unknown)
                        {
                            self.add_error(
                                "invalid_index_type",
                                format!(
                                    "map index assignment expects '{}', got '{}'",
                                    args[0].describe(),
                                    index_ty.describe()
                                ),
                                index.span(),
                            );
                        }
                        args[1].clone()
                    }
                    Ty::Unknown => Ty::Unknown,
                    _ => {
                        self.add_error(
                            "invalid_assignment_target",
                            format!(
                                "indexed assignment is not supported for '{}'",
                                receiver_ty.describe()
                            ),
                            *span,
                        );
                        Ty::Unknown
                    }
                }
            }
            other => {
                self.add_error(
                    "invalid_assignment_target",
                    "invalid assignment target",
                    other.span(),
                );
                Ty::Unknown
            }
        }
    }

    fn check_expr(&mut self, expr: &Expr) -> Ty {
        self.check_expr_against(expr, &Ty::Unknown)
    }

    fn check_declaration_initializer(&mut self, expr: &Expr, expected: &Ty) -> Ty {
        if let Expr::Group { inner, .. } = expr {
            return self.check_declaration_initializer(inner, expected);
        }
        if self.is_class_construction_target(expected) {
            match expr {
                Expr::RecordLiteral { .. } => {
                    let args = [crate::ast::CallArg {
                        from_shape_spread: false,
                        name: None,
                        ty: None,
                        value: expr.clone(),
                        span: expr.span(),
                    }];
                    return self.check_contextual_new_expr(&args, true, expr.span(), expected);
                }
                Expr::ContextualNew { args, span } => {
                    return self.check_contextual_new_expr(args, false, *span, expected);
                }
                _ => {}
            }
        }
        self.check_expr_against(expr, expected)
    }

    fn is_class_construction_target(&self, expected: &Ty) -> bool {
        matches!(expected, Ty::Named(name, _) if self.lookup_any_type(name).is_some_and(|sig| sig.kind == TypeKind::Class))
    }

    fn check_expr_against(&mut self, expr: &Expr, expected: &Ty) -> Ty {
        match expr {
            Expr::Identifier { name, span } => {
                if let Some(alias) = crate::mixins::aliases::deferred_value_alias(name) {
                    self.diagnostics
                        .push(crate::mixins::aliases::invalid_value(alias, *span));
                    return Ty::Unknown;
                }
                if let Some(value) = self.lookup_scoped_value(name) {
                    if let Some(template) = value.template {
                        return self.check_template_reference(template, *span, expected);
                    }
                    return value.ty;
                }
                if let Some(field) = self.lookup_implicit_field(name) {
                    self.check_mixin_field_read(name, *span);
                    return field.ty;
                }
                if let Some(getter) = self.lookup_implicit_getter(name) {
                    return getter.ret;
                }
                if let Some(value) = self.lookup_global_value(name) {
                    return value.ty;
                }
                if let Some(functions) = self.lookup_functions(name) {
                    return self.select_callable_reference_type(name, &functions, expected, *span);
                }
                if let Some(methods) = self.lookup_implicit_method_functions(name) {
                    return self.select_callable_reference_type(name, &methods, expected, *span);
                }
                if self.report_ambiguous_union_alternative(name, *span) {
                    return Ty::Unknown;
                }
                if let Some(ty) = self.lookup_bare_enum_case_value_type(name, expected) {
                    return ty;
                }
                if let Some(ty) = self.lookup_named_constructor_type(name) {
                    if self
                        .lookup_any_type(name)
                        .is_some_and(|sig| sig.kind == TypeKind::Mixin)
                    {
                        self.add_error(
                            "mixin_not_a_value",
                            "a mixin is reusable behavior, not a value or constructor",
                            *span,
                        );
                        return Ty::Unknown;
                    }
                    return ty;
                }
                self.add_error("undefined_name", self.undefined_value_message(name), *span);
                Ty::Unknown
            }
            Expr::Placeholder { span } => {
                self.add_error(
                    "invalid_placeholder_expr",
                    "'_' is not a value; it only marks an ignored pattern or explicit lambda parameter slot",
                    *span,
                );
                let _ = expected;
                Ty::Unknown
            }
            Expr::Integer { raw, span } => {
                self.check_integer_literal(raw, false, *span);
                Ty::int()
            }
            Expr::Float { .. } => Ty::float(),
            Expr::Decimal { raw, span } => {
                if Decimal::literal(raw).is_none() {
                    self.add_error("invalid_decimal_literal", "decimal literal has invalid digits or a scale outside the signed 32-bit range", *span);
                }
                Ty::named("Decimal")
            }
            Expr::String { .. } => Ty::str(),
            Expr::Bool { .. } => Ty::bool(),
            Expr::Unit { .. } => Ty::unit(),
            Expr::ListLiteral { items, span } => {
                if items.is_empty() {
                    return match expected {
                        Ty::Named(name, args) if name == "Vector" && args.len() == 1 => {
                            Ty::Named(name.clone(), args.iter().map(materialize_type).collect())
                        }
                        Ty::Named(name, args) if name == "Map" && args.len() == 2 => {
                            Ty::Named(name.clone(), args.iter().map(materialize_type).collect())
                        }
                        Ty::Named(name, args) if name == "Iterable" && args.len() == 1 => {
                            Ty::Named(
                                "Vector".to_string(),
                                args.iter().map(materialize_type).collect(),
                            )
                        }
                        Ty::Unknown => {
                            self.add_error(
                                "cannot_infer_empty_collection_type",
                                "cannot infer the type of empty collection '[]'; add a vector or map type annotation",
                                *span,
                            );
                            Ty::Unknown
                        }
                        other => {
                            self.add_error(
                                "invalid_empty_collection_context",
                                format!(
                                    "empty collection '[]' requires a vector or map type, got '{}'",
                                    other.describe()
                                ),
                                *span,
                            );
                            Ty::Unknown
                        }
                    };
                }
                if let Some(collection_ty) =
                    self.check_spread_only_collection_literal(items, expected)
                {
                    return collection_ty;
                }
                let mut item_ty = Ty::Unknown;
                let expected_item_ty = match expected {
                    Ty::Named(name, args)
                        if matches!(name.as_str(), "Vector" | "Iterable") && args.len() == 1 =>
                    {
                        Some(args[0].clone())
                    }
                    _ => None,
                };
                let mut items_fit_expected = true;
                for item in items {
                    let current = if let Expr::Spread { value, span, .. } = item {
                        let spread_ty = self.check_expr(value);
                        if is_map_ty(&spread_ty) {
                            self.add_error(
                                "invalid_vector_spread",
                                "cannot spread a map into a vector literal",
                                *span,
                            );
                            Ty::Unknown
                        } else if let Some(item_ty) = self.known_iterable_item_type(&spread_ty) {
                            item_ty
                        } else {
                            if !matches!(spread_ty, Ty::Unknown) {
                                self.add_error(
                                    "invalid_vector_spread",
                                    format!(
                                        "vector spread requires an iterable value, got '{}'",
                                        spread_ty.describe()
                                    ),
                                    *span,
                                );
                            }
                            Ty::Unknown
                        }
                    } else {
                        expected_item_ty
                            .as_ref()
                            .map(|expected| self.check_expr_against(item, expected))
                            .unwrap_or_else(|| self.check_expr(item))
                    };
                    if let Some(expected_item) = &expected_item_ty
                        && !self.is_assignable(&current, expected_item)
                    {
                        items_fit_expected = false;
                    }
                    item_ty = join_types(&item_ty, &current);
                }
                if items_fit_expected
                    && let Some(expected_item) = expected_item_ty
                    && !type_contains_unresolved_constructor_type(&expected_item)
                {
                    return Ty::list(materialize_type(&expected_item));
                }
                Ty::list(item_ty)
            }
            Expr::Spread { span, .. } => {
                self.add_error(
                    "invalid_spread",
                    "spread syntax is only valid inside vector or map literals and positional vararg call arguments",
                    *span,
                );
                Ty::Unknown
            }
            Expr::ExprList { span, .. } => {
                self.add_error(
                    "invalid_expression",
                    "a comma-separated list is not a value",
                    *span,
                );
                Ty::Unknown
            }
            Expr::Call {
                callee,
                args,
                uses_brace_syntax,
                span,
            } => self.check_call(callee, args, *uses_brace_syntax, *span, expected),
            Expr::ContextualNew { args, span } => {
                if self.is_class_construction_target(expected) {
                    self.add_error(
                        "class_construction_requires_explicit_target",
                        format!("class construction outside a directly typed declaration must name its target; use '{}(...)'", expected.describe()),
                        *span,
                    );
                }
                self.check_contextual_new_expr(args, false, *span, expected)
            }
            Expr::Member {
                receiver,
                name,
                span,
            } => {
                if matches!(receiver.as_ref(), Expr::Identifier { name, .. } if name == "this") {
                    self.check_mixin_field_read(name, *span);
                }
                if let Some(functions) = self.module_member_functions(expr) {
                    return self.select_callable_reference_type(name, &functions, expected, *span);
                }
                if let Some(ty) = self.module_member_value_type(expr) {
                    return ty;
                }
                if self.reject_inaccessible_static_member(receiver, name, *span) {
                    return Ty::Unknown;
                }
                if let Some(methods) = self.static_callable_reference_sigs(receiver, name) {
                    return self.select_callable_reference_type(name, &methods, expected, *span);
                }
                if let Some(ty) = self.static_member_value_type(receiver, name, expected) {
                    return ty;
                }
                if let Some(sig) = self
                    .brace_call_type_sig(receiver)
                    .filter(|sig| sig.kind != TypeKind::Object)
                    && self
                        .method_sigs_for_type(&sig, name)
                        .is_some_and(|methods| !methods.is_empty())
                {
                    self.add_error(
                        "unbound_method_reference",
                        format!(
                            "cannot take method reference '{}.{}' from {} '{}' without an instance; use an instance receiver or declare the method on a named object",
                            sig.name,
                            name,
                            type_kind_label(sig.kind),
                            sig.name
                        ),
                        *span,
                    );
                    return Ty::Unknown;
                }
                let receiver_ty = self.check_expr(receiver);
                if name == "runtimeType" {
                    return Ty::value_runtime_type(receiver_ty);
                }
                if name == "referenceId" {
                    return self.check_reference_id_access(&receiver_ty, *span);
                }
                if self.extension_this_private_field(receiver, &receiver_ty, name) {
                    self.add_extension_private_access_error("field", name, *span);
                    return Ty::Unknown;
                }
                if self.extension_this_private_method(receiver, &receiver_ty, name) {
                    self.add_extension_private_access_error("method", name, *span);
                    return Ty::Unknown;
                }
                if self.reject_inaccessible_member(&receiver_ty, name, *span) {
                    return Ty::Unknown;
                }
                let getter = self.member_getter_sig(&receiver_ty, name);
                let value_member =
                    self.field_sig_for_member(&receiver_ty, name).is_some() || getter.is_some();
                if !value_member
                    && let Some(methods) = self.member_method_sigs(&receiver_ty, name)
                    && !methods.is_empty()
                {
                    return self.select_callable_reference_type(name, &methods, expected, *span);
                }
                // A getter's `[when ...]` conditions gate its availability on this receiver,
                // exactly as a method's do at a call.
                if let Some(getter) = &getter
                    && !getter.generic_conditions.is_empty()
                {
                    self.check_call_generic_conditions(
                        &getter.generic_conditions,
                        &HashMap::new(),
                        *span,
                    );
                }
                self.member_type(&receiver_ty, name).unwrap_or_else(|| {
                    self.add_error(
                        "unknown_member",
                        self.unknown_member_message(receiver, &receiver_ty, name),
                        *span,
                    );
                    Ty::Unknown
                })
            }
            Expr::Index {
                receiver,
                index,
                span,
                ..
            } => {
                let receiver_ty = self.check_expr(receiver);
                let index_ty = self.check_expr(index);
                if matches!(&receiver_ty, Ty::Named(name, args) if name == "LinkedList" && args.len() == 1)
                {
                    self.add_error(
                        "linked_list_indexed_access",
                        "LinkedList does not support indexed access; use 'at(index)'",
                        *span,
                    );
                    return Ty::Unknown;
                }
                let valid_index = match &receiver_ty {
                    Ty::Named(name, args)
                        if (name == "Vector" || name == "Array") && args.len() == 1 =>
                    {
                        index_ty.is_int_like() || matches!(index_ty, Ty::Unknown)
                    }
                    Ty::Named(name, args) if name == "Map" && args.len() == 2 => {
                        self.is_assignable(&index_ty, &args[0]) || matches!(index_ty, Ty::Unknown)
                    }
                    _ => index_ty.is_int_like() || matches!(index_ty, Ty::Unknown),
                };
                if !valid_index {
                    self.add_error(
                        "invalid_index_type",
                        match &receiver_ty {
                            Ty::Named(name, args) if name == "Map" && args.len() == 2 => format!(
                                "index expression expects '{}', got '{}'",
                                args[0].describe(),
                                index_ty.describe()
                            ),
                            _ => format!(
                                "index expression expects Int, got '{}'",
                                index_ty.describe()
                            ),
                        },
                        index.span(),
                    );
                }
                self.index_result_type(&receiver_ty)
            }
            Expr::RecordLiteral { fields, values, .. } => {
                if let Ty::Named(name, _) = expected
                    && let Some(sig) = self.lookup_any_type(name)
                {
                    let span = expr.span();
                    let args = [crate::ast::CallArg {
                        from_shape_spread: false,
                        name: None,
                        ty: None,
                        value: expr.clone(),
                        span,
                    }];
                    if sig.kind == TypeKind::Class {
                        self.add_error(
                            "class_construction_requires_explicit_target",
                            format!(
                                "bare field braces cannot construct class '{}' outside a directly typed declaration; use '{} {{ ... }}'",
                                sig.name, sig.name
                            ),
                            span,
                        );
                        self.check_contextual_new_expr(&args, true, span, expected);
                        return materialize_type(expected);
                    }
                    if sig.kind == TypeKind::Record {
                        return self.check_contextual_new_expr(&args, true, span, expected);
                    }
                }
                if !fields.is_empty() {
                    let expected_fields = match expected {
                        Ty::Record(fields) => Some(fields.as_slice()),
                        _ => None,
                    };
                    let diagnostics_before = self.diagnostics.len();
                    let actual_fields = self.check_shape_literal_fields(fields, expected_fields);
                    if actual_fields.is_empty() {
                        if self.diagnostics.len() == diagnostics_before {
                            self.add_error(
                                "empty_shape",
                                "anonymous shape construction has no visible fields; add an explicit field or use '{}' for Unit",
                                expr.span(),
                            );
                        }
                        return Ty::Unknown;
                    }
                    return Ty::Record(actual_fields);
                }
                if let Ty::Record(expected_fields) = expected {
                    let mut actual_fields = Vec::new();
                    for (index, value) in values.iter().enumerate() {
                        let expected_ty = expected_fields
                            .get(index)
                            .map(|(_, ty)| ty.clone())
                            .unwrap_or(Ty::Unknown);
                        let actual = self.check_expr_against(value, &expected_ty);
                        let name = expected_fields
                            .get(index)
                            .map(|(name, _)| name.clone())
                            .unwrap_or_else(|| format!("_{}", index + 1));
                        actual_fields.push((name, actual));
                    }
                    Ty::Record(actual_fields)
                } else {
                    for value in values {
                        self.check_expr(value);
                    }
                    if !values.is_empty() {
                        self.add_error(
	                            "missing_shape_context",
                            "anonymous shape literals require field labels; map literals use '[key: value]'",
	                            expr.span(),
	                        );
                    }
                    Ty::Record(Vec::new())
                }
            }
            Expr::AnonymousObject {
                kind,
                interfaces,
                fields,
                methods,
                span,
            } => self.check_anonymous_object_expr(*kind, interfaces, fields, methods, *span),
            Expr::Try { value, span } => self.check_try_expr(value, *span),
            Expr::ExtractOr {
                value,
                fallback,
                span,
            } => self.check_extract_or_expr(value, fallback, *span),
            Expr::Return { value, span } => self.check_return_control_expr(value.as_deref(), *span),
            Expr::Break { span } => self.check_break_control_expr(*span),
            Expr::Continue { span } => self.check_continue_control_expr(*span),
            Expr::Unary {
                op: crate::ast::UnaryOp::OptionWrap,
                expr,
                ..
            } => self.check_option_wrap_expr(expr, expected),
            Expr::Unary {
                op: crate::ast::UnaryOp::Neg,
                expr,
                span,
            } if matches!(expr.as_ref(), Expr::Integer { .. }) => {
                let Expr::Integer { raw, .. } = expr.as_ref() else {
                    unreachable!();
                };
                self.check_integer_literal(raw, true, *span);
                Ty::int()
            }
            Expr::Unary { op, expr, span } => {
                let inner = self.check_expr(expr);
                match op {
                    crate::ast::UnaryOp::Neg => {
                        if matches!(&inner, Ty::Named(name, _) if crate::stdlib::supports_unary_operator(name, *op))
                            || matches!(inner, Ty::Unknown)
                        {
                            inner
                        } else if let Some(methods) = self.member_method_sigs(&inner, "-") {
                            methods
                                .first()
                                .map(|method| method.ret.clone())
                                .unwrap_or(Ty::Unknown)
                        } else {
                            self.add_error(
                                "invalid_unary_operand",
                                format!(
                                    "unary '-' expects numeric operand, got '{}'",
                                    inner.describe()
                                ),
                                *span,
                            );
                            Ty::Unknown
                        }
                    }
                    crate::ast::UnaryOp::Not => {
                        self.require_bool(&inner, *span, "unary '!' expects Bool");
                        Ty::bool()
                    }
                    crate::ast::UnaryOp::OptionWrap => unreachable!(),
                    crate::ast::UnaryOp::UnsafeExtract => {
                        let extracted = self.unwrap_inner_type(&inner);
                        if matches!(extracted, Ty::Unknown) && !matches!(inner, Ty::Unknown) {
                            self.add_error(
                                "invalid_unsafe_extract",
                                format!(
                                    "unsafe extraction '!' requires Option[T], Result[T, E], or Either[L, R], got '{}'",
                                    inner.describe()
                                ),
                                *span,
                            );
                        }
                        extracted
                    }
                }
            }
            Expr::Binary {
                left,
                op,
                right,
                span,
            } => {
                let left_ty = self.check_expr(left);
                let right_narrowings = match op {
                    BinaryOp::And => self.type_narrowings_for_condition(left, true),
                    BinaryOp::Or => self.type_narrowings_for_condition(left, false),
                    _ => Vec::new(),
                };
                let right_ty = if right_narrowings.is_empty() {
                    self.check_expr(right)
                } else {
                    self.push_scope();
                    for narrowing in right_narrowings {
                        self.define_local(&narrowing.name, narrowing.ty, false);
                    }
                    let ty = self.check_expr(right);
                    self.pop_scope();
                    ty
                };
                self.check_binary_expr(&left_ty, *op, &right_ty, *span)
            }
            Expr::Is { left, target, .. } => {
                self.check_expr(left);
                let target_ty = match target {
                    TypeRef::Named { name, args, span } if args.is_empty() => {
                        if self.report_ambiguous_union_alternative(name, *span) {
                            Ty::Unknown
                        } else {
                            self.world
                                .lookup_enum_case(self.module, name)
                                .map(|case| case.result)
                                .unwrap_or_else(|| self.ty_from_type_ref(target))
                        }
                    }
                    _ => self.ty_from_type_ref(target),
                };
                self.validate_runtime_type_ref(target, &target_ty, "type tests");
                Ty::bool()
            }
            Expr::TypeOf { ty, .. } => {
                self.validate_type_ref_generic_applications(ty);
                let represented = self.ty_from_type_ref(ty);
                self.check_typeof_type_ref(ty, &represented);
                Ty::exact_runtime_type(represented)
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
                            let value_ty = self.check_expr(&clause.value);
                            self.require_refutable_if_pattern(
                                &clause.pattern,
                                &value_ty,
                                clause.pattern.span(),
                            );
                            self.bind_pattern(&clause.pattern, &value_ty);
                        }
                        IfConditionClause::Expr(condition) => {
                            let condition_ty = self.check_expr(condition);
                            self.require_bool(
                                &condition_ty,
                                condition.span(),
                                "if condition must be Bool",
                            );
                            for narrowing in self.type_narrowings_for_condition(condition, true) {
                                self.define_local(&narrowing.name, narrowing.ty, false);
                            }
                        }
                    }
                }
                let then_ty = self.check_block_against(then_block, expected);
                self.pop_scope();
                let else_narrowings = match condition_clauses.as_slice() {
                    [IfConditionClause::Expr(condition)] => {
                        self.type_narrowings_for_condition(condition, false)
                    }
                    _ => Vec::new(),
                };
                let else_ty = self.check_else_expr_branch_against_with_narrowings(
                    else_branch,
                    expected,
                    &else_narrowings,
                );
                join_types(&then_ty, &else_ty)
            }
            Expr::Block { body, .. } => self.check_block_against(body, expected),
            Expr::Match { value, cases, span } => {
                let value_ty = self.check_expr(value);
                let mut result = Ty::Unknown;
                for case in cases {
                    let current = self.check_match_case_against(case, &value_ty, expected);
                    result = join_types(&result, &current);
                }
                self.check_match_exhaustiveness(&value_ty, cases, *span);
                result
            }
            Expr::ForYield {
                bindings,
                condition,
                yield_body,
                span,
                ..
            } => {
                self.push_scope();
                if let Some(condition) = condition {
                    self.check_loop_condition(condition);
                }
                self.loop_depth += 1;
                for binding in bindings {
                    self.check_for_binding(binding, false);
                }
                let expected_item = match expected {
                    Ty::Named(name, args)
                        if (name == "Vector" || name == "Iterable")
                            && args.len() == 1
                            && !matches!(args[0], Ty::Unknown | Ty::Wildcard) =>
                    {
                        Some(args[0].clone())
                    }
                    _ => None,
                };
                self.yield_frames.push(YieldFrame {
                    loop_depth: self.loop_depth,
                    contextual: expected_item.is_some(),
                    item: expected_item,
                    saw_yield: false,
                    types: Vec::new(),
                });
                self.check_block(yield_body);
                let frame = self
                    .yield_frames
                    .pop()
                    .expect("the loop expression frame pushed above");
                self.loop_depth -= 1;
                self.pop_scope();
                if !frame.saw_yield {
                    self.add_error(
                        "loop_without_yield",
                        "a loop used as an expression must yield; write 'yield value' in its body, or use a statement loop",
                        *span,
                    );
                }
                let item = frame.item.unwrap_or(Ty::Unknown);
                if !matches!(item, Ty::Unknown) {
                    self.checked_types
                        .types
                        .insert((span.start, span.end), checked_type_ref(&item, *span));
                }
                Ty::list(item)
            }
            Expr::Lambda { params, body, .. } => {
                let initialized = self.mixin_initialized_fields.take();
                let ty = self.check_lambda_expr(params, body, expected);
                self.mixin_initialized_fields = initialized;
                ty
            }
            Expr::Group { inner, .. } => self.check_expr_against(inner, expected),
        }
    }

    fn check_call_arg_expr_against(&mut self, expr: &Expr, expected: &Ty) -> Ty {
        self.check_expr_against(expr, expected)
    }

    fn check_lambda_expr(
        &mut self,
        params: &[crate::ast::LambdaParam],
        body: &LambdaBody,
        expected: &Ty,
    ) -> Ty {
        let (expected_params, expected_ret) = match expected {
            Ty::Function(params, ret) => (Some(params.clone()), Some(ret.as_ref().clone())),
            _ => (None, None),
        };
        let hinted_params = match expected_params {
            Some(ref params_hint) if params_hint.len() == params.len() => params_hint.clone(),
            _ => vec![Ty::Unknown; params.len()],
        };

        self.push_scope();
        let previous_return = self.current_return.clone();
        let previous_inferred = self.inferred_returns.take();
        let previous_callable_depth = self.callable_depth;
        let previous_loop_depth = self.loop_depth;
        self.current_return = expected_ret.clone().unwrap_or(Ty::Unknown);
        self.callable_depth += 1;
        self.loop_depth = 0;
        let previous_yield_frames = std::mem::take(&mut self.yield_frames);
        let mut param_types = Vec::new();
        for (index, param) in params.iter().enumerate() {
            let hint = hinted_params.get(index).cloned().unwrap_or(Ty::Unknown);
            param_types.push(self.check_lambda_param(param, hint));
        }
        let ret = match body {
            LambdaBody::Expr(expr) => expected_ret
                .as_ref()
                .map(|ret| self.check_expr_against(expr, ret))
                .unwrap_or_else(|| self.check_expr(expr)),
            LambdaBody::Block(block) => {
                self.check_block_against(block, expected_ret.as_ref().unwrap_or(&Ty::Unknown))
            }
        };
        if expected_ret.as_ref().is_some_and(|ret| *ret == Ty::unit()) {
            if let LambdaBody::Expr(expr) = body {
                self.check_discarded_expr_after_unit_expected(expr);
            }
        }
        self.current_return = previous_return;
        self.inferred_returns = previous_inferred;
        self.callable_depth = previous_callable_depth;
        self.loop_depth = previous_loop_depth;
        self.yield_frames = previous_yield_frames;
        self.pop_scope();
        let ret = if expected_ret
            .as_ref()
            .is_some_and(|expected| *expected == Ty::unit())
        {
            Ty::unit()
        } else {
            ret
        };
        Ty::Function(param_types, Box::new(ret))
    }

    fn check_lambda_param(&mut self, param: &crate::ast::LambdaParam, hint: Ty) -> Ty {
        if let Some(ty) = &param.ty {
            self.validate_type_ref_generic_applications(ty);
        }
        if let Some(destructure) = &param.destructure {
            let ty = param
                .ty
                .as_ref()
                .map(|ty| self.ty_from_type_ref(ty))
                .unwrap_or_else(|| {
                    if !matches!(hint, Ty::Unknown) {
                        hint
                    } else {
                        self.infer_destructured_lambda_param_type(destructure)
                    }
                });
            self.check_destructure_source(
                &ty,
                destructure.kind,
                destructure.bindings.len(),
                param.span,
            );
            let slot_types = if destructure.kind == DestructureKind::Record {
                self.record_binding_slot_types(&ty, &destructure.bindings, param.span)
            } else {
                self.destructure_slots(&ty, destructure.bindings.len(), destructure.kind)
            };
            for (index, binding) in destructure.bindings.iter().enumerate() {
                let inferred = slot_types.get(index).cloned().unwrap_or(Ty::Unknown);
                let explicit = binding.ty.as_ref().map(|ty| self.ty_from_type_ref(ty));
                let local_ty = explicit.unwrap_or(inferred);
                self.define_local(&binding.name, local_ty, false);
            }
            return ty;
        }

        let ty = param
            .ty
            .as_ref()
            .map(|ty| self.ty_from_type_ref(ty))
            .unwrap_or(hint);
        self.define_local(&param.name, ty.clone(), false);
        ty
    }

    fn infer_destructured_lambda_param_type(
        &mut self,
        destructure: &crate::ast::LambdaParamDestructure,
    ) -> Ty {
        match destructure.kind {
            // A positional pattern names no fields, so it cannot describe a type by itself.
            DestructureKind::Tuple => Ty::Unknown,
            DestructureKind::Record => Ty::Record(
                destructure
                    .bindings
                    .iter()
                    .map(|binding| {
                        let name = binding
                            .field_name
                            .clone()
                            .unwrap_or_else(|| binding.name.clone());
                        let ty = binding
                            .ty
                            .as_ref()
                            .map(|ty| self.ty_from_type_ref(ty))
                            .unwrap_or(Ty::Unknown);
                        (name, ty)
                    })
                    .collect(),
            ),
        }
    }

    fn check_call(
        &mut self,
        callee: &Expr,
        args: &[crate::ast::CallArg],
        uses_brace_syntax: bool,
        span: crate::source::Span,
        expected: &Ty,
    ) -> Ty {
        if let Expr::Index {
            receiver,
            index,
            explicit_type_args,
            ..
        } = callee
            && self.is_explicit_generic_call_target(receiver)
            && let Some(type_args) = explicit_type_args
                .clone()
                .or_else(|| type_arg_refs_from_expr(index))
        {
            for arg in &type_args {
                self.validate_type_ref_generic_applications(arg);
            }
        }
        let member_callee = match callee {
            Expr::Index { receiver, .. } => receiver.as_ref(),
            other => other,
        };
        if let Expr::Member { receiver, .. } = member_callee
            && !matches!(receiver.as_ref(), Expr::Identifier { name, .. } if self.lookup_value(name).is_some())
            && self
                .brace_call_type_sig(receiver)
                .is_some_and(|sig| sig.kind == TypeKind::Mixin)
        {
            self.add_error("mixin_not_a_value", "mixin members are called on a consuming class instance, not on the mixin declaration", span);
            return Ty::Unknown;
        }
        if matches!(callee, Expr::Identifier { name, .. } if name == "Any") {
            return self.check_explicit_any_widening(args, uses_brace_syntax, span);
        }
        if uses_brace_syntax
            && matches!(
                callee,
                Expr::Call {
                    uses_brace_syntax: false,
                    ..
                }
            )
        {
            self.add_error(
                "invalid_trailing_brace_call",
                "trailing block cannot follow an already completed call; pass the callback inside the same argument list",
                span,
            );
            return Ty::Unknown;
        }
        if uses_brace_syntax
            && self.brace_call_type_sig(callee).is_none()
            && !self.brace_call_targets_current_constructor(callee)
            && !self.brace_call_uses_constructor_delegation_syntax(callee)
            && !self.brace_call_targets_enum_case(callee)
            && !trailing_brace_call_has_lambda_arg(args)
        {
            self.add_error(
                "invalid_trailing_brace_call",
                "trailing brace call syntax only accepts lambda arguments; use parentheses for ordinary arguments",
                span,
            );
            return Ty::Unknown;
        }

        let normalized_args =
            self.normalize_trailing_brace_call_args(callee, args, uses_brace_syntax);
        // Bracket map literals are represented as Map calls. Their spreads
        // combine map entries rather than expand named callable arguments.
        if matches!(callee, Expr::Identifier { name, .. } if name == "Map")
            && let Some(ty) = self.try_check_constructor_call(
                callee,
                &normalized_args,
                uses_brace_syntax,
                span,
                expected,
            )
        {
            return ty;
        }
        let source_args = normalized_args;
        let normalized_args = self.expand_shape_call_arguments(&source_args);
        if let Expr::Member { receiver, name, .. } = callee
            && normalized_args.len() == 1
            && name == "equals"
        {
            let left = self.probe_expr_type(receiver);
            let right = self.probe_expr_type(&normalized_args[0].value);
            self.check_equality_operands(&left, &right, span);
        }
        self.check_shape_call_argument_layout(&source_args);
        if self.check_extension_private_method_call(callee, &normalized_args) {
            return Ty::Unknown;
        }
        if let Expr::Member {
            receiver,
            name,
            span: member_span,
        } = callee
        {
            if self.reject_inaccessible_static_member(receiver, name, *member_span) {
                for arg in &normalized_args {
                    self.check_expr(&arg.value);
                }
                return Ty::Unknown;
            }
            let receiver_ty = self.probe_expr_type(receiver);
            if self.reject_inaccessible_member(&receiver_ty, name, *member_span) {
                for arg in &normalized_args {
                    self.check_expr(&arg.value);
                }
                return Ty::Unknown;
            }
            if let Some(getter) = self.member_getter_sig(&receiver_ty, name) {
                if !matches!(&getter.ret, Ty::Function(_, _)) {
                    for arg in &normalized_args {
                        self.check_expr(&arg.value);
                    }
                    self.add_error(
                        "getter_call_syntax",
                        format!(
                            "getter '{}' is called with parentheses; write '{}.{}'",
                            name,
                            self.describe_member_path(receiver)
                                .unwrap_or_else(|| "<value>".to_string()),
                            name
                        ),
                        span,
                    );
                    return getter.ret;
                }
            }
        } else if let Expr::Identifier { name, .. } = callee
            && let Some(getter) = self.lookup_implicit_getter(name)
        {
            if !matches!(&getter.ret, Ty::Function(_, _)) {
                for arg in &normalized_args {
                    self.check_expr(&arg.value);
                }
                self.add_error(
                    "getter_call_syntax",
                    format!(
                        "getter '{}' is called with parentheses; write '{}'",
                        name, name
                    ),
                    span,
                );
                return getter.ret;
            }
        }
        // While a template body is checked on trial, a call through a
        // parameter of unknown type still checks its arguments, so a call
        // nested in them (`f(g(1))`) is observed for `g`; the call to the
        // probed parameter records its argument types.
        if self.call_probe.is_some()
            && let Expr::Identifier { name, .. } = callee
            && self.lookup_scoped_value(name).is_some_and(|value| {
                matches!(value.ty, Ty::Capture(_) | Ty::Unknown | Ty::Wildcard)
            })
        {
            let observed = normalized_args
                .iter()
                .map(|arg| self.check_expr(&arg.value))
                .collect::<Vec<_>>();
            if let Some(probe) = self.call_probe.as_mut()
                && probe.name == *name
            {
                probe.observed.push(observed);
            }
            return Ty::Unknown;
        }
        if let Expr::Identifier {
            name,
            span: callee_span,
        } = callee
            && let Some(template) = self
                .lookup_scoped_value(name)
                .and_then(|value| value.template)
        {
            return self.check_template_call(template, *callee_span, &normalized_args, span);
        }
        if let Some(ty) = self.try_check_constructor_call(
            callee,
            &normalized_args,
            uses_brace_syntax,
            span,
            expected,
        ) {
            return ty;
        }
        if let Some(selection) =
            self.callable_signature_for_args(callee, &normalized_args, uses_brace_syntax, span)
        {
            return self.check_callable_selection_call(
                &selection,
                callee,
                &normalized_args,
                span,
                expected,
            );
        }
        let callee_ty = self.check_expr(callee);
        match callee_ty {
            Ty::Function(params, ret) => {
                // A local function called through its own name binds
                // arguments by declaration name, with its defaults, like a
                // top-level function. Any other function value, a lambda or
                // a parameter of function type, has no parameter names and
                // binds by position.
                let declared = match callee {
                    Expr::Identifier { name, .. } => self
                        .lookup_scoped_value(name)
                        .and_then(|value| value.local_params)
                        .filter(|declared| declared.len() == params.len()),
                    _ => None,
                };
                if let Some(declared) = declared {
                    let sig_params = declared
                        .iter()
                        .zip(params)
                        .map(|(param, ty)| ParamSig {
                            name: param.name.clone(),
                            ty,
                            variadic: param.variadic,
                            has_initializer: param.has_initializer,
                        })
                        .collect::<Vec<_>>();
                    let callee_name = callable_name_for_diagnostic(callee);
                    return self
                        .check_signature_call_with_subst(
                            &sig_params,
                            &ret,
                            &normalized_args,
                            span,
                            HashMap::new(),
                            Some(&callee_name),
                            &[],
                        )
                        .0;
                }
                let sig_params = params
                    .into_iter()
                    .map(|ty| ParamSig {
                        name: String::new(),
                        ty,
                        variadic: false,
                        has_initializer: false,
                    })
                    .collect::<Vec<_>>();
                self.check_signature_call(&sig_params, &ret, &normalized_args, span)
            }
            Ty::Unknown => Ty::Unknown,
            other => {
                self.add_error(
                    "invalid_call_target",
                    format!("cannot call value of type '{}'", other.describe()),
                    span,
                );
                Ty::Unknown
            }
        }
    }

    fn expand_shape_call_arguments(
        &self,
        args: &[crate::ast::CallArg],
    ) -> Vec<crate::ast::CallArg> {
        args.iter()
            .flat_map(|arg| {
                let Expr::Spread { value, .. } = &arg.value else {
                    return vec![arg.clone()];
                };
                let Some(fields) =
                    self.shape_target_fields(&self.probe_shape_argument_source(value))
                else {
                    return vec![arg.clone()];
                };
                fields
                    .into_iter()
                    .map(|field| crate::ast::CallArg {
                        from_shape_spread: true,
                        name: Some(field.name.clone()),
                        ty: None,
                        value: Expr::Member {
                            receiver: value.clone(),
                            name: field.name,
                            span: arg.span,
                        },
                        span: arg.span,
                    })
                    .collect()
            })
            .collect()
    }

    fn check_shape_call_argument_layout(&mut self, args: &[crate::ast::CallArg]) {
        let shapes = args
            .iter()
            .map(|arg| match &arg.value {
                Expr::Spread { value, .. } => {
                    self.shape_target_fields(&self.probe_shape_argument_source(value))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let has_shape = shapes.iter().any(Option::is_some);
        let mut named = false;
        for (arg, fields) in args.iter().zip(shapes) {
            if let Some(fields) = fields {
                named = true;
                if fields.is_empty()
                    && let Expr::Spread { value, .. } = &arg.value
                {
                    self.check_expr(value);
                }
            } else {
                if has_shape && named && arg.name.is_none() {
                    self.add_error(
                        "shape_spread_argument_order",
                        "positional arguments must precede named arguments and shape spreads",
                        arg.span,
                    );
                }
                named |= arg.name.is_some();
                if let Expr::Spread { value, .. } = &arg.value {
                    let ty = self.probe_expr_type(value);
                    if !matches!(&ty, Ty::Named(name, _) if name == "Vector") {
                        self.add_error("invalid_shape_argument_spread", format!("call argument spread requires a statically known shape or a vector vararg value, got '{}'", ty.describe()), arg.span);
                    }
                }
            }
        }
    }

    fn probe_shape_argument_source(&self, source: &Expr) -> Ty {
        match source {
            Expr::Group { inner, .. } => self.probe_shape_argument_source(inner),
            _ => self.probe_expr_type(source),
        }
    }

    fn check_explicit_any_widening(
        &mut self,
        args: &[crate::ast::CallArg],
        uses_brace_syntax: bool,
        span: crate::source::Span,
    ) -> Ty {
        for arg in args {
            self.check_expr(&arg.value);
        }

        if uses_brace_syntax {
            self.add_error(
                "invalid_any_widening_syntax",
                "'Any' is an explicit widening expression, not a constructor; use 'Any(value)'",
                span,
            );
            return Ty::any();
        }

        if args.len() != 1 {
            self.add_error(
                "invalid_any_widening_arity",
                format!("'Any(...)' expects exactly one value, got {}", args.len()),
                span,
            );
        }

        if args
            .iter()
            .any(|arg| arg.name.is_some() || arg.ty.is_some())
        {
            self.add_error(
                "invalid_any_widening_argument",
                "'Any(...)' accepts one positional value; named or typed arguments are not allowed",
                span,
            );
        }

        Ty::any()
    }

    fn validate_anonymous_interfaces(
        &mut self,
        interfaces: &[TypeRef],
        implementation: &TypeSig,
        span: crate::source::Span,
    ) -> Vec<Ty> {
        let mut result_tys = Vec::new();

        for interface in interfaces {
            self.validate_type_ref_generic_applications(interface);
            let interface_ty = self.ty_from_type_ref(interface);
            let Some(interface_sig) = self.interface_sig_from_type_ref(interface) else {
                continue;
            };
            self.check_interface_bound_implementation(
                implementation,
                &interface_ty,
                &interface_sig.name,
                "anonymous implementation",
                span,
            );
            result_tys.push(interface_ty);
        }
        result_tys
    }

    fn check_anonymous_object_expr(
        &mut self,
        kind: TypeKind,
        interfaces: &[TypeRef],
        fields: &[crate::ast::FieldDecl],
        methods: &[MethodDecl],
        span: crate::source::Span,
    ) -> Ty {
        let name = crate::source::anonymous_object_type_name(span);
        let mut field_sigs = Vec::new();

        self.push_scope();
        for field in fields {
            if field.mutable {
                self.add_error(
                    "mutable_anonymous_object_field",
                    format!(
                        "anonymous object field '{}' cannot be mutable; use a named class when the object owns mutable state",
                        field.name
                    ),
                    field.span,
                );
            }
            let declared = field.ty.as_ref().map(|ty| self.ty_from_type_ref(ty));
            let actual = field
                .initializer
                .as_ref()
                .map(|initializer| {
                    declared
                        .as_ref()
                        .map(|expected| self.check_declaration_initializer(initializer, expected))
                        .unwrap_or_else(|| self.check_expr(initializer))
                })
                .unwrap_or(Ty::Unknown);
            let ty = declared.unwrap_or(actual.clone());
            if !matches!(actual, Ty::Unknown) {
                self.require_assignable(
                    &actual,
                    &ty,
                    field.span,
                    "invalid_field_initializer_type",
                    format!(
                        "anonymous object field '{}' has type '{}' but its initializer has type '{}'",
                        field.name,
                        ty.describe(),
                        actual.describe()
                    ),
                );
            }
            field_sigs.push(FieldSig {
                from_mixin: false,
                name: field.name.clone(),
                ty: ty.clone(),
                mutable: false,
                visibility: field.visibility,
                has_initializer: true,
                variadic: false,
            });
            self.define_local(&field.name, ty, false);
        }
        self.pop_scope();

        let mut method_sigs = HashMap::<String, Vec<FunctionSig>>::new();
        for method in methods {
            method_sigs
                .entry(method.name.clone())
                .or_default()
                .push(function_sig_from_method(method, &[]));
        }
        let mut sig = TypeSig {
            kind,
            name: name.clone(),
            module_id: self.module.module_id.clone(),
            type_params: Vec::new(),
            generic_conditions: Vec::new(),
            with_bounds: Vec::new(),
            fields: field_sigs,
            methods: method_sigs,
            enum_cases: HashMap::new(),
            unpack: None,
        };
        sig.with_bounds = self.validate_anonymous_interfaces(interfaces, &sig, span);
        self.anonymous_types.insert(name.clone(), sig.clone());
        for method in methods {
            self.check_method(method, &sig);
        }

        Ty::Named(name, Vec::new())
    }

    fn check_contextual_new_expr(
        &mut self,
        args: &[crate::ast::CallArg],
        uses_brace_syntax: bool,
        span: crate::source::Span,
        expected: &Ty,
    ) -> Ty {
        let reject = |checker: &mut Self, message: String| {
            for arg in args {
                checker.check_expr(call_arg_value_expr(arg));
            }
            checker.add_error("invalid_contextual_construction", message, span);
            Ty::Unknown
        };

        if !uses_brace_syntax
            && (matches!(expected, Ty::Unknown) || expected == &Ty::unit())
            && self.current_method.as_deref() == Some("new")
            && self.current_owner.is_some()
        {
            let replacement = if uses_brace_syntax {
                "`this { ... }`"
            } else {
                "`this(...)`"
            };
            return reject(
                self,
                format!(
                    "constructor delegation uses {replacement}; `new` only declares constructors"
                ),
            );
        }

        if !uses_brace_syntax && expected.is_any() {
            return reject(
                self,
                "contextual 'new(...)' cannot target Any; use an explicit concrete constructor"
                    .to_string(),
            );
        }
        if !uses_brace_syntax && let Ty::Record(fields) = expected {
            if args.iter().any(|arg| arg.name.is_some()) {
                return reject(
                    self,
                    "contextual anonymous-shape construction uses positional arguments; use 'new(value, ...)' or field braces"
                        .to_string(),
                );
            }
            if args.len() != fields.len() {
                for arg in args {
                    self.check_expr(call_arg_value_expr(arg));
                }
                self.add_error(
                    "invalid_argument_count",
                    format!(
                        "anonymous shape construction expects {} argument{}, got {}",
                        fields.len(),
                        if fields.len() == 1 { "" } else { "s" },
                        args.len()
                    ),
                    span,
                );
                return materialize_type(expected);
            }
            for (arg, (name, field_ty)) in args.iter().zip(fields) {
                let actual = self.check_expr_against(call_arg_value_expr(arg), field_ty);
                self.require_assignable(
                    &actual,
                    field_ty,
                    arg.span,
                    "invalid_argument_type",
                    format!(
                        "argument for field '{}' has type '{}' but expects '{}'",
                        name,
                        actual.describe(),
                        field_ty.describe()
                    ),
                );
            }
            return materialize_type(expected);
        }
        let Ty::Named(name, type_args) = expected else {
            let message = match expected {
                Ty::Unknown => "contextual 'new(...)' requires an expected class or shape type"
                    .to_string(),
                Ty::Union(_) => "contextual 'new(...)' cannot choose an alternative from a union; use an explicit constructor"
                    .to_string(),
                Ty::TypeParam(_) => "contextual 'new(...)' requires an exact declared class or shape, not an unconstrained type parameter"
                    .to_string(),
                other => format!(
                    "contextual 'new(...)' requires an expected class or shape type, got '{}'",
                    other.describe()
                ),
            };
            return reject(self, message);
        };
        let Some(mut sig) = self.lookup_any_type(name) else {
            return reject(
                self,
                format!("contextual 'new' target '{}' is not a declared type", name),
            );
        };
        if is_builtin_primitive_type_name(&sig.name) {
            let guidance = match sig.name.as_str() {
                "Int" => {
                    "use value.toInt() for Float input or Int.parse(text) for string input; contextual construction does not perform primitive conversions"
                }
                "Float" => {
                    "use value.toFloat() for Int input or Float.parse(text) for string input; contextual construction does not perform primitive conversions"
                }
                "Str" => "use value.toStr() to convert a value to Str",
                "Decimal" => {
                    "use a decimal literal such as 0.1d, Decimal.parse(text), or an explicit toDecimal() conversion"
                }
                _ => {
                    "use an explicit operation that produces the primitive value; primitive types are not construction targets"
                }
            };
            return reject(
                self,
                format!(
                    "primitive type '{}' is not constructible; {guidance}",
                    sig.name
                ),
            );
        }
        if !matches!(sig.kind, TypeKind::Class | TypeKind::Record) {
            let guidance = if sig.kind == TypeKind::Interface {
                format!(
                    "interface '{}' is not constructible; use 'object with {} {{ ... }}'",
                    sig.name, sig.name
                )
            } else {
                format!(
                    "contextual 'new' target '{}' must be a class or named shape",
                    sig.name
                )
            };
            return reject(self, guidance);
        }

        // Type arguments the context left open, as in an `Entry[K, V]`
        // parameter of a generic call, are settled by the construction itself,
        // so the generic signature stays open for inference.
        let open = type_args.iter().any(|arg| matches!(arg, Ty::Unknown));
        if !open {
            let subst = sig
                .type_params
                .iter()
                .cloned()
                .zip(type_args.iter().cloned())
                .collect::<HashMap<_, _>>();
            for field in &mut sig.fields {
                field.ty = substitute_type(&field.ty, &subst);
            }
            for methods in sig.methods.values_mut() {
                for method in methods {
                    *method = instantiate_function_sig(method.clone(), &subst);
                }
            }
            sig.with_bounds = sig
                .with_bounds
                .iter()
                .map(|bound| substitute_type(bound, &subst))
                .collect();
            sig.generic_conditions = sig
                .generic_conditions
                .iter()
                .map(|condition| substitute_generic_condition(condition, &subst))
                .collect();
            sig.type_params.clear();
        }

        let structural_record_arg = call_uses_structural_record_arg(args, uses_brace_syntax);
        let constructed = self.check_named_type_constructor(
            &sig,
            args,
            span,
            uses_brace_syntax,
            structural_record_arg,
            expected,
            &[],
        );
        if open {
            return constructed;
        }
        materialize_type(expected)
    }

    fn interface_sig_from_type_ref(&mut self, interface: &TypeRef) -> Option<TypeSig> {
        if let Ty::Named(name, args) = self.ty_from_type_ref(interface)
            && args.is_empty()
            && is_builtin_primitive_type_name(&name)
        {
            self.diagnostics
                .push(primitive_implementation_diagnostic(&name, interface.span()));
            return None;
        }
        let TypeRef::Named { name, .. } = interface else {
            self.add_error(
                "invalid_anonymous_interface",
                "anonymous implementation target must be an interface name",
                interface.span(),
            );
            return None;
        };
        let Some(sig) = self.lookup_any_type(name) else {
            self.add_error(
                "unknown_type",
                format!("unknown interface '{}'", name),
                interface.span(),
            );
            return None;
        };
        if sig.kind != TypeKind::Interface {
            self.add_error(
                "invalid_anonymous_interface",
                format!(
                    "anonymous implementation target '{}' must be an interface",
                    sig.name
                ),
                interface.span(),
            );
            return None;
        }
        Some(sig)
    }

    fn effective_interface_methods(
        &self,
        interface_ty: &Ty,
        seen: &mut HashSet<String>,
    ) -> HashMap<String, Vec<FunctionSig>> {
        let Ty::Named(name, args) = interface_ty else {
            return HashMap::new();
        };
        let key = interface_ty.describe();
        if !seen.insert(key.clone()) {
            return HashMap::new();
        }
        let Some(sig) = self.lookup_any_type(name) else {
            seen.remove(&key);
            return HashMap::new();
        };
        if sig.kind != TypeKind::Interface {
            seen.remove(&key);
            return HashMap::new();
        }

        let subst = sig
            .type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect::<HashMap<_, _>>();
        let mut methods = HashMap::<String, Vec<FunctionSig>>::new();
        for bound in &sig.with_bounds {
            let bound = substitute_type(bound, &subst);
            for (name, inherited) in self.effective_interface_methods(&bound, seen) {
                methods.entry(name).or_default().extend(inherited);
            }
        }
        for (name, overloads) in &sig.methods {
            methods.insert(
                name.clone(),
                overloads
                    .iter()
                    .cloned()
                    .map(|method| instantiate_function_sig(method, &subst))
                    .collect(),
            );
        }
        seen.remove(&key);
        methods
    }

    fn check_interface_bound_implementation(
        &mut self,
        implementation: &TypeSig,
        interface_ty: &Ty,
        interface_name: &str,
        implementation_label: &str,
        span: crate::source::Span,
    ) {
        let methods = self.effective_interface_methods(interface_ty, &mut HashSet::new());
        let mut names = methods.keys().cloned().collect::<Vec<_>>();
        names.sort();

        for name in names {
            let requirements = &methods[&name];
            let field = implementation
                .fields
                .iter()
                .find(|field| field.name == name && field.visibility == Visibility::Default);

            if requirements.iter().all(|method| method.getter)
                && let Some(field) = field
            {
                let incompatible = requirements
                    .iter()
                    .find(|getter| !self.is_assignable(&field.ty, &getter.ret));
                if let Some(getter) = incompatible {
                    self.add_error(
                        "invalid_interface_getter_field_type",
                        format!(
                            "public field '{}' on {} has type '{}' but interface '{}' getter '{}' returns '{}'",
                            name,
                            implementation_label,
                            field.ty.describe(),
                            interface_name,
                            name,
                            getter.ret.describe()
                        ),
                        span,
                    );
                }
                continue;
            }

            if requirements.is_empty() {
                continue;
            }
            let implemented = if requirements.iter().all(|method| method.getter) {
                implementation.methods.get(&name).is_some_and(|methods| {
                    methods.iter().any(|method| {
                        method.has_body
                            && method.visibility == Visibility::Default
                            && method.getter
                            && requirements.iter().all(|requirement| {
                                self.is_assignable(&method.ret, &requirement.ret)
                            })
                    })
                })
            } else {
                self.type_declares_method_body(implementation, &name)
            };
            if implemented {
                continue;
            }

            let member_kind = if requirements.iter().all(|method| method.getter) {
                "getter"
            } else {
                "method"
            };
            let message = if implementation_label == "anonymous implementation" {
                format!(
                    "anonymous implementation of interface '{}' is missing {} '{}'",
                    interface_name, member_kind, name
                )
            } else {
                format!(
                    "{} declares interface '{}' but does not implement required {} '{}'",
                    implementation_label, interface_name, member_kind, name
                )
            };
            self.add_error("missing_interface_member", message, span);
        }
    }

    fn type_declares_method_body(&self, sig: &TypeSig, name: &str) -> bool {
        sig.methods.get(name).is_some_and(|methods| {
            methods.iter().any(|method| {
                method.has_body && !method.getter && method.visibility == Visibility::Default
            })
        }) || self
            .module
            .extensions
            .get(&sig.name)
            .and_then(|methods| methods.get(name))
            .is_some_and(|methods| {
                methods.iter().any(|method| {
                    method.has_body && !method.getter && method.visibility == Visibility::Default
                })
            })
    }

    fn reject_parenthesized_constructor_fields(
        &mut self,
        args: &[crate::ast::CallArg],
        uses_brace_syntax: bool,
        span: crate::source::Span,
    ) -> bool {
        if uses_brace_syntax || args.iter().all(|arg| arg.name.is_none()) {
            return false;
        }
        self.add_error(
            "invalid_constructor_call",
            "constructor parentheses accept positional arguments only; use braces for construction fields",
            span,
        );
        true
    }

    fn check_discarded_expr_in_statement(&mut self, expr: &Expr) {
        match expr {
            Expr::Call { .. }
            | Expr::Try { .. }
            | Expr::ExtractOr { .. }
            | Expr::Return { .. }
            | Expr::Break { .. }
            | Expr::Continue { .. }
            | Expr::Unit { .. } => {}
            // `call()!` performs the call and panics on failure; its Unit result may be dropped.
            Expr::Unary {
                op: crate::ast::UnaryOp::UnsafeExtract,
                expr: inner,
                ..
            } => self.check_discarded_expr_in_statement(inner),
            Expr::Group { inner, .. } => self.check_discarded_expr_in_statement(inner),
            Expr::Block { body, .. } => self.check_discarded_block_tail_in_statement(body),
            Expr::If {
                then_block,
                else_branch,
                ..
            } => {
                self.check_discarded_block_tail_in_statement(then_block);
                self.check_discarded_else_expr_branch(else_branch);
            }
            Expr::Match { cases, .. } => {
                for case in cases {
                    match &case.body {
                        MatchCaseBody::Block(block) => {
                            self.check_discarded_block_tail_in_statement(block)
                        }
                        MatchCaseBody::Expr(expr) => self.check_discarded_expr_in_statement(expr),
                    }
                }
            }
            _ => self.add_error(
                "discarded_expression",
                "discarded expression has no effect; did you mean to assign it or return it?",
                expr.span(),
            ),
        }
    }

    fn check_discarded_expr_after_unit_expected(&mut self, expr: &Expr) {
        match expr {
            Expr::Call { .. }
            | Expr::Try { .. }
            | Expr::ExtractOr { .. }
            | Expr::Return { .. }
            | Expr::Break { .. }
            | Expr::Continue { .. }
            | Expr::Unit { .. } => {}
            Expr::Unary {
                op: crate::ast::UnaryOp::UnsafeExtract,
                expr: inner,
                ..
            } => self.check_discarded_expr_in_statement(inner),
            Expr::Group { inner, .. } => self.check_discarded_expr_after_unit_expected(inner),
            Expr::Block { .. } => {}
            Expr::If {
                then_block,
                else_branch,
                ..
            } => {
                self.check_discarded_block_tail_in_statement(then_block);
                self.check_discarded_else_expr_branch(else_branch);
            }
            Expr::Match { cases, .. } => {
                for case in cases {
                    match &case.body {
                        MatchCaseBody::Block(block) => {
                            self.check_discarded_block_tail_in_statement(block)
                        }
                        MatchCaseBody::Expr(expr) => self.check_discarded_expr_in_statement(expr),
                    }
                }
            }
            _ => self.add_error(
                "discarded_expression",
                "discarded expression has no effect; did you mean to assign it or return it?",
                expr.span(),
            ),
        }
    }

    fn check_discarded_block_tail_in_statement(&mut self, block: &Block) {
        let Some(statement) = block.statements.last() else {
            return;
        };
        match statement {
            Stmt::Expr(expr_stmt) => self.check_discarded_expr_in_statement(&expr_stmt.expr),
            Stmt::If(stmt) => self.check_discarded_if_stmt_in_statement(stmt),
            Stmt::Match(stmt) => self.check_discarded_match_stmt_in_statement(stmt),
            _ => {}
        }
    }

    fn check_discarded_if_stmt_in_statement(&mut self, stmt: &IfStmt) {
        self.check_discarded_block_tail_in_statement(&stmt.then_block);
        if let Some(branch) = &stmt.else_branch {
            self.check_discarded_else_branch_in_statement(branch);
        }
    }

    fn check_discarded_else_branch_in_statement(&mut self, branch: &ElseBranch) {
        match branch {
            ElseBranch::If(stmt) => self.check_discarded_if_stmt_in_statement(stmt),
            ElseBranch::Block(block) => self.check_discarded_block_tail_in_statement(block),
        }
    }

    fn check_discarded_match_stmt_in_statement(&mut self, stmt: &crate::ast::MatchStmt) {
        for case in &stmt.cases {
            match &case.body {
                MatchCaseBody::Block(block) => self.check_discarded_block_tail_in_statement(block),
                MatchCaseBody::Expr(expr) => self.check_discarded_expr_in_statement(expr),
            }
        }
    }

    fn check_discarded_else_expr_branch(&mut self, branch: &ElseExprBranch) {
        match branch {
            ElseExprBranch::If(expr) => self.check_discarded_expr_in_statement(expr),
            ElseExprBranch::Block(block) => self.check_discarded_block_tail_in_statement(block),
        }
    }

    fn check_signature_call(
        &mut self,
        params: &[ParamSig],
        ret: &Ty,
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
    ) -> Ty {
        self.check_signature_call_with_subst(params, ret, args, span, HashMap::new(), None, &[])
            .0
    }

    fn check_callable_selection_call(
        &mut self,
        selection: &CallableSelection,
        callee: &Expr,
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
        expected: &Ty,
    ) -> Ty {
        let mut subst = self.explicit_type_arg_subst(
            &selection.sig.type_params,
            &selection.explicit_type_args,
            span,
        );
        self.infer_type_subst_from_generic_conditions(
            &selection.sig.generic_conditions,
            &mut subst,
        );
        // Any accepts the result but provides no concrete type for inference.
        if !matches!(expected, Ty::Unknown) && !expected.is_any() {
            self.infer_type_subst(&selection.sig.ret, expected, &mut subst);
        }
        let callee_name = callable_name_for_diagnostic(callee);
        let (ret, subst, argument_shape_valid) = self.check_signature_call_with_subst(
            &selection.sig.params,
            &selection.sig.ret,
            args,
            span,
            subst,
            Some(&callee_name),
            &selection.sig.generic_conditions,
        );
        if argument_shape_valid {
            self.check_call_generic_conditions(&selection.sig.generic_conditions, &subst, span);
        }
        let missing = if argument_shape_valid {
            selection
                .sig
                .reified_type_params
                .iter()
                .filter(|name| {
                    let ty = subst.get(*name).cloned().unwrap_or(Ty::Unknown);
                    matches!(ty, Ty::Unknown)
                        || matches!(&ty, Ty::TypeParam(name) if !self.is_type_param(name))
                })
                .cloned()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        for name in missing {
            let callee_name = callable_name_for_diagnostic(callee);
            self.add_error(
                "cannot_infer_generic_type_argument",
                format!(
                    "cannot infer type argument '{}'; pass an explicit type argument, for example {}[{}](...)",
                    name, callee_name, name
                ),
                span,
            );
        }
        ret
    }

    fn infer_type_subst(&self, expected: &Ty, actual: &Ty, subst: &mut HashMap<String, Ty>) {
        match expected {
            Ty::Wildcard => {}
            Ty::Capture(_) => {}
            Ty::TypeParam(name) => {
                let actual = materialize_type_with_scope(actual, &|name| self.is_type_param(name));
                if matches!(actual, Ty::Unknown) {
                    return;
                }
                subst
                    .entry(name.clone())
                    .and_modify(|existing| *existing = join_types(existing, &actual))
                    .or_insert(actual);
            }
            Ty::Named(expected_name, expected_args) => {
                if let Ty::Record(actual_fields) = actual {
                    // An anonymous shape converts to a named shape field by
                    // field, so its fields bind the shape's type arguments:
                    // `{ key: "a", value: 1 }` against `Entry[K, V]`.
                    let Some(sig) = self.lookup_any_type(expected_name).filter(|sig| {
                        sig.kind == TypeKind::Record && sig.type_params.len() == expected_args.len()
                    }) else {
                        return;
                    };
                    let shape_subst = sig
                        .type_params
                        .iter()
                        .cloned()
                        .zip(expected_args.iter().cloned())
                        .collect::<HashMap<_, _>>();
                    for field in &sig.fields {
                        if let Some((_, actual_ty)) =
                            actual_fields.iter().find(|(name, _)| *name == field.name)
                        {
                            let expected_ty = substitute_type(&field.ty, &shape_subst);
                            self.infer_type_subst(&expected_ty, actual_ty, subst);
                        }
                    }
                } else if let Some(Ty::Named(actual_name, actual_args)) =
                    self.type_as_supertype(actual, expected_name)
                {
                    if expected_name == &actual_name && expected_args.len() == actual_args.len() {
                        for (expected_arg, actual_arg) in
                            expected_args.iter().zip(actual_args.iter())
                        {
                            self.infer_type_subst(expected_arg, actual_arg, subst);
                        }
                    }
                }
            }
            Ty::Union(expected_members) => {
                if let Ty::Union(actual_members) = actual {
                    for (expected_member, actual_member) in
                        expected_members.iter().zip(actual_members.iter())
                    {
                        self.infer_type_subst(expected_member, actual_member, subst);
                    }
                }
            }
            Ty::Record(expected_fields) => {
                if let Ty::Record(actual_fields) = actual {
                    for (expected_name, expected_ty) in expected_fields {
                        if let Some((_, actual_ty)) = actual_fields
                            .iter()
                            .find(|(actual_name, _)| actual_name == expected_name)
                        {
                            self.infer_type_subst(expected_ty, actual_ty, subst);
                        }
                    }
                }
            }
            Ty::Function(expected_params, expected_ret) => {
                if let Ty::Function(actual_params, actual_ret) = actual {
                    if expected_params.len() == actual_params.len() {
                        for (expected_param, actual_param) in
                            expected_params.iter().zip(actual_params.iter())
                        {
                            self.infer_type_subst(expected_param, actual_param, subst);
                        }
                    }
                    self.infer_type_subst(expected_ret, actual_ret, subst);
                }
            }
            Ty::Never => {}
            Ty::Unknown => {}
        }
    }

    fn infer_type_subst_from_generic_conditions(
        &self,
        conditions: &[GenericConditionSig],
        subst: &mut HashMap<String, Ty>,
    ) {
        for _ in 0..=conditions.len() {
            let before = subst.clone();
            for condition in conditions {
                match substitute_generic_condition(condition, subst) {
                    GenericConditionSig::Bound { subject, bound } => {
                        self.infer_type_subst(&bound, &subject, subst);
                    }
                    GenericConditionSig::Equal { left, right } => {
                        self.infer_type_subst(&left, &right, subst);
                        self.infer_type_subst(&right, &left, subst);
                    }
                }
            }
            if *subst == before {
                break;
            }
        }
    }

    fn type_as_supertype(&self, actual: &Ty, name: &str) -> Option<Ty> {
        self.type_as_supertype_inner(actual, name, &mut HashSet::new())
    }

    fn type_as_supertype_inner(
        &self,
        actual: &Ty,
        name: &str,
        seen: &mut HashSet<String>,
    ) -> Option<Ty> {
        match actual {
            Ty::Named(actual_name, _) if actual_name == name => Some(actual.clone()),
            Ty::Named(actual_name, args)
                if enum_case_view_parts(actual_name).is_some_and(|(owner, _)| owner == name) =>
            {
                Some(Ty::Named(name.to_string(), args.clone()))
            }
            Ty::Named(actual_name, args) => {
                if let Some((owner, _)) = enum_case_view_parts(actual_name) {
                    return self.type_as_supertype_inner(
                        &Ty::Named(owner.to_string(), args.clone()),
                        name,
                        seen,
                    );
                }
                if !seen.insert(actual_name.clone()) {
                    return None;
                }
                let sig = self.lookup_any_type(actual_name)?;
                let subst = sig
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect();
                let projected = sig.with_bounds.iter().find_map(|bound| {
                    self.type_as_supertype_inner(&substitute_type(bound, &subst), name, seen)
                });
                seen.remove(actual_name);
                projected
            }
            Ty::TypeParam(param) => {
                if !seen.insert(param.clone()) {
                    return None;
                }
                let projected = self
                    .type_param_bounds(param)
                    .iter()
                    .find_map(|bound| self.type_as_supertype_inner(bound, name, seen));
                seen.remove(param);
                projected
            }
            _ => None,
        }
    }

    fn check_call_generic_conditions(
        &mut self,
        conditions: &[GenericConditionSig],
        subst: &HashMap<String, Ty>,
        span: crate::source::Span,
    ) {
        for condition in conditions {
            match substitute_generic_condition(condition, subst) {
                GenericConditionSig::Bound { subject, bound } => {
                    if matches!(subject, Ty::Unknown | Ty::TypeParam(_))
                        && !self.is_assignable(&subject, &bound)
                    {
                        self.add_error(
                            "cannot_infer_bounded_type",
                            format!(
                                "cannot prove that generic type '{}' satisfies bound '{}'",
                                subject.describe(),
                                bound.describe()
                            ),
                            span,
                        );
                    } else if !self.is_assignable(&subject, &bound) {
                        self.add_error(
                            "generic_bound_not_satisfied",
                            format!(
                                "type '{}' does not satisfy generic bound '{}'",
                                subject.describe(),
                                bound.describe()
                            ),
                            span,
                        );
                    }
                }
                GenericConditionSig::Equal { left, right } => {
                    if matches!(left, Ty::Unknown) || matches!(right, Ty::Unknown) {
                        self.add_error(
                            "cannot_infer_generic_equality",
                            format!(
                                "cannot prove generic equality condition '{} = {}'",
                                left.describe(),
                                right.describe()
                            ),
                            span,
                        );
                    } else if !self.generic_types_are_equal(&left, &right) {
                        self.add_error(
                            "generic_equality_not_satisfied",
                            format!(
                                "generic equality condition '{} = {}' is not satisfied",
                                left.describe(),
                                right.describe()
                            ),
                            span,
                        );
                    }
                }
            }
        }
    }

    fn generic_types_are_equal(&self, left: &Ty, right: &Ty) -> bool {
        match (left, right) {
            (Ty::TypeParam(left), Ty::TypeParam(right)) => self.type_params_are_equal(left, right),
            _ => left == right,
        }
    }

    fn check_signature_call_with_subst(
        &mut self,
        params: &[ParamSig],
        ret: &Ty,
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
        mut subst: HashMap<String, Ty>,
        callee_name: Option<&str>,
        conditions: &[GenericConditionSig],
    ) -> (Ty, HashMap<String, Ty>, bool) {
        let arrangement = arrange_param_args(params, args);
        let bounds = conditions
            .iter()
            .filter(|condition| matches!(condition, GenericConditionSig::Bound { .. }))
            .cloned()
            .collect::<Vec<_>>();
        let unknown_named_args = args
            .iter()
            .filter(|arg| {
                arg.name
                    .as_ref()
                    .is_some_and(|name| params.iter().all(|param| param.name != *name))
            })
            .collect::<Vec<_>>();
        for arg in &unknown_named_args {
            let name = arg.name.as_deref().unwrap_or("<unknown>");
            self.add_error(
                "unknown_argument_name",
                format!("callable has no parameter named '{name}'"),
                arg.span,
            );
            self.check_expr(call_arg_value_expr(arg));
        }
        let min_required = params
            .iter()
            .filter(|param| !param.variadic && !param.has_initializer)
            .count();
        let max_allowed = if params.last().is_some_and(|param| param.variadic) {
            usize::MAX
        } else {
            params.len()
        };
        for (name, spread, span) in &arrangement.conflicts {
            self.add_error(if *spread { "conflicting_shape_arguments" } else { "duplicate_argument" },
                if *spread { format!("shape argument spreads both supply '{name}'; provide an explicit argument to choose its value") }
                else { format!("parameter '{name}' is supplied more than once explicitly") }, *span);
        }
        let argument_shape_valid = arrangement.overflow == 0 && arrangement.missing_required == 0;
        if !argument_shape_valid && unknown_named_args.is_empty() {
            let prefix_message = args
                .iter()
                .all(|arg| arg.name.is_none())
                .then(|| {
                    positional_callable_prefix_message(
                        callee_name.unwrap_or("callable"),
                        params,
                        args.len(),
                    )
                })
                .flatten();
            self.add_error(
                "invalid_argument_count",
                prefix_message.unwrap_or_else(|| {
                    format!(
                        "call expects {}..{} arguments, got {}",
                        min_required,
                        if max_allowed == usize::MAX {
                            "many".to_string()
                        } else {
                            max_allowed.to_string()
                        },
                        args.len()
                    )
                }),
                span,
            );
        }
        // Independently known values seed inference before contextual spread fields.
        if args.iter().any(|arg| arg.from_shape_spread) {
            for (index, param) in params.iter().enumerate() {
                for arg in &arrangement.slots[index] {
                    let expected = call_arg_expected_ty_for_arg(param.variadic, &param.ty, arg);
                    self.infer_type_subst(
                        &expected,
                        &self.probe_expr_type(call_arg_value_expr(arg)),
                        &mut subst,
                    );
                }
            }
        }
        let mut spread_types = HashMap::new();
        for arg in args.iter().filter(|arg| arg.from_shape_spread) {
            let Expr::Member { receiver, .. } = &arg.value else {
                continue;
            };
            if spread_types.contains_key(&(receiver.span().start, receiver.span().end)) {
                continue;
            }
            let source_ty = self.probe_shape_argument_source(receiver);
            let expected = if matches!(source_ty, Ty::Record(_)) {
                Ty::Record(
                    self.shape_target_fields(&source_ty)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|field| {
                            let active = params.iter().enumerate().find(|(index, param)| {
                                param.name == field.name
                                    && arrangement.slots[*index]
                                        .iter()
                                        .any(|slot| slot.from_shape_spread && slot.span == arg.span)
                            });
                            (
                                field.name,
                                active
                                    .map(|(_, param)| {
                                        materialize_type(&substitute_type(&param.ty, &subst))
                                    })
                                    .unwrap_or(field.ty),
                            )
                        })
                        .collect(),
                )
            } else {
                source_ty
            };
            let actual = self.check_expr_against(receiver, &expected);
            spread_types.insert((receiver.span().start, receiver.span().end), actual);
        }
        let mut checked_args = Vec::new();
        for (index, param) in params.iter().enumerate() {
            let slot = arrangement
                .slots
                .get(index)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            for arg in slot {
                if matches!(arg.value, Expr::Spread { .. })
                    && (!param.variadic || arg.name.is_some())
                {
                    self.add_error(
                        "invalid_spread_argument",
                        "spread arguments are only valid as positional arguments for a vararg parameter",
                        arg.span,
                    );
                }
                let raw_expected = call_arg_expected_ty_for_arg(param.variadic, &param.ty, arg);
                let expected = substitute_type(&raw_expected, &subst);
                // Unresolved call type parameters are inference holes, not concrete
                // contextual types. In particular, a lambda returning `Ok(())`
                // must be able to infer `T = Unit` for a `(…) => Result[T, E]`
                // parameter.
                let check_expected =
                    materialize_type_with_scope(&expected, &|name| self.is_type_param(name));
                let actual = if arg.from_shape_spread {
                    match &arg.value {
                        Expr::Member { receiver, name, .. } => spread_types
                            .get(&(receiver.span().start, receiver.span().end))
                            .and_then(|ty| self.member_type(ty, name))
                            .unwrap_or(Ty::Unknown),
                        _ => Ty::Unknown,
                    }
                } else {
                    self.check_call_arg_expr_against(call_arg_value_expr(arg), &check_expected)
                };
                self.infer_type_subst(&expected, &actual, &mut subst);
                self.infer_type_subst_from_generic_conditions(&bounds, &mut subst);
                checked_args.push((arg.span, actual, raw_expected.clone()));
            }
        }

        self.infer_type_subst_from_generic_conditions(conditions, &mut subst);
        for (arg_span, actual, raw_expected) in checked_args {
            let expected =
                materialize_type_with_scope(&substitute_type(&raw_expected, &subst), &|name| {
                    self.is_type_param(name)
                });
            self.require_assignable(
                &actual,
                &expected,
                arg_span,
                "invalid_argument_type",
                if matches!(actual, Ty::Record(_)) && matches!(expected, Ty::Record(_)) {
                    format!(
                        "cannot pass {} to parameter of type {}",
                        actual.describe(),
                        expected.describe()
                    )
                } else {
                    self.diagnostic_type_mismatch_message(
                        "argument",
                        &actual,
                        "parameter",
                        &expected,
                    )
                },
            );
        }

        let ret = materialize_type_with_scope(&substitute_type(ret, &subst), &|name| {
            self.is_type_param(name)
        });
        (self.capture_wildcards(ret), subst, argument_shape_valid)
    }

    fn explicit_type_arg_subst(
        &mut self,
        type_params: &[String],
        explicit_type_args: &[Ty],
        span: crate::source::Span,
    ) -> HashMap<String, Ty> {
        let mut subst = HashMap::new();
        if explicit_type_args.is_empty() {
            return subst;
        }
        if explicit_type_args.len() != type_params.len() {
            self.add_error(
                "invalid_type_argument_count",
                format!(
                    "call expects {} type arguments, got {}",
                    type_params.len(),
                    explicit_type_args.len()
                ),
                span,
            );
        }
        for (name, ty) in type_params.iter().zip(explicit_type_args.iter()) {
            subst.insert(name.clone(), ty.clone());
        }
        subst
    }

    fn try_check_constructor_call(
        &mut self,
        callee: &Expr,
        args: &[crate::ast::CallArg],
        uses_brace_syntax: bool,
        span: crate::source::Span,
        expected: &Ty,
    ) -> Option<Ty> {
        let original_callee = callee;
        let (callee, explicit_type_args) = self.split_generic_call_callee(callee);
        if matches!(original_callee, Expr::Index { .. })
            && explicit_type_args.is_empty()
            && matches!(callee, Expr::Index { receiver, .. }
                if matches!(receiver.as_ref(), Expr::Identifier { name, .. }
                    if self.lookup_any_type(name).is_some()))
        {
            for arg in args {
                self.check_expr(call_arg_value_expr(arg));
            }
            self.add_error(
                "invalid_constructor_type_arguments",
                "generic construction requires all concrete type arguments or none; omit '[...]' to infer them",
                original_callee.span(),
            );
            return Some(Ty::Unknown);
        }
        let structural_record_arg = call_uses_structural_record_arg(args, uses_brace_syntax);
        match callee {
            Expr::Identifier { name, .. } => {
                if name == "this" {
                    if self.current_method.as_deref() == Some("new") && self.current_owner.is_some()
                    {
                        return self.current_owner.clone().map(|mut owner| {
                            if owner.kind == TypeKind::Mixin {
                                owner.kind = TypeKind::Class;
                            }
                            self.check_named_type_constructor(
                                &owner,
                                args,
                                span,
                                uses_brace_syntax,
                                structural_record_arg,
                                expected,
                                &explicit_type_args,
                            )
                        });
                    }
                    self.add_error(
                        "invalid_constructor_delegation",
                        "constructor delegation with `this(...)` or `this { ... }` is only valid inside a class or mixin constructor",
                        span,
                    );
                    return Some(Ty::Unknown);
                }
                if name == "new"
                    && self.current_method.as_deref() == Some("new")
                    && self.current_owner.is_some()
                {
                    let replacement = if uses_brace_syntax {
                        "`this { ... }`"
                    } else {
                        "`this(...)`"
                    };
                    self.add_error(
                        "invalid_constructor_delegation",
                        format!(
                            "constructor delegation uses {replacement}; `new` only declares constructors"
                        ),
                        span,
                    );
                    return Some(Ty::Unknown);
                }
                if !structural_record_arg
                    && name == "Map"
                    && args
                        .iter()
                        .any(|arg| matches!(arg.value, Expr::Spread { .. }))
                {
                    if let Some(ty) = self.check_map_spread_constructor(
                        name,
                        args,
                        span,
                        uses_brace_syntax,
                        expected,
                        &explicit_type_args,
                    ) {
                        return Some(ty);
                    }
                }
                if self.report_ambiguous_union_alternative(name, callee.span()) {
                    for arg in args {
                        self.check_expr(call_arg_value_expr(arg));
                    }
                    return Some(Ty::Unknown);
                }
                if let Some(case) = self.world.lookup_enum_case(self.module, name) {
                    return Some(self.check_enum_case_constructor_signature(
                        name,
                        &case,
                        args,
                        span,
                        uses_brace_syntax,
                        expected,
                    ));
                }
                if let Some(sig) = self.lookup_type_local(name) {
                    return Some(self.check_named_type_constructor(
                        &sig,
                        args,
                        span,
                        uses_brace_syntax,
                        structural_record_arg,
                        expected,
                        &explicit_type_args,
                    ));
                }
                if let Some(sig) = self.world.lookup_imported_type(self.module, name) {
                    return Some(self.check_named_type_constructor(
                        &sig,
                        args,
                        span,
                        uses_brace_syntax,
                        structural_record_arg,
                        expected,
                        &explicit_type_args,
                    ));
                }
                if let Some(sig) = self.world.ambient.types.get(name).cloned() {
                    return Some(self.check_named_type_constructor(
                        &sig,
                        args,
                        span,
                        uses_brace_syntax,
                        structural_record_arg,
                        expected,
                        &explicit_type_args,
                    ));
                }
                if let Some(sig) = self.lookup_any_object(name) {
                    return Some(self.check_named_type_constructor(
                        &sig,
                        args,
                        span,
                        uses_brace_syntax,
                        structural_record_arg,
                        expected,
                        &explicit_type_args,
                    ));
                }
                None
            }
            Expr::Member { receiver, name, .. } => {
                if let Some(path) = expr_path_for_known_value(callee) {
                    let qualified = path.join(".");
                    if let Some(sig) = self
                        .lookup_type_local(&qualified)
                        .or_else(|| self.world.lookup_imported_type(self.module, &qualified))
                    {
                        return Some(self.check_named_type_constructor(
                            &sig,
                            args,
                            span,
                            uses_brace_syntax,
                            structural_record_arg,
                            expected,
                            &explicit_type_args,
                        ));
                    }
                }
                if let Some(module) = module_alias_and_member(callee).and_then(|(alias, member)| {
                    self.world
                        .lookup_module_alias(self.module, &alias)
                        .map(|module| (module, member))
                }) {
                    let (module_info, member) = module;
                    if let Some(sig) = module_info.types.get(&member).cloned() {
                        return Some(self.check_named_type_constructor(
                            &sig,
                            args,
                            span,
                            uses_brace_syntax,
                            structural_record_arg,
                            expected,
                            &explicit_type_args,
                        ));
                    }
                    if let Some(sig) = module_info.objects.get(&member).cloned() {
                        return Some(self.check_named_type_constructor(
                            &sig,
                            args,
                            span,
                            uses_brace_syntax,
                            structural_record_arg,
                            expected,
                            &explicit_type_args,
                        ));
                    }
                }
                if let Expr::Identifier {
                    name: type_name, ..
                } = receiver.as_ref()
                {
                    if let Some(sig) = self.lookup_type_local(type_name) {
                        if let Some(case) = sig.enum_cases.get(name).cloned() {
                            let display_name = format!("{type_name}.{name}");
                            return Some(self.check_enum_case_constructor_signature(
                                &display_name,
                                &case,
                                args,
                                span,
                                uses_brace_syntax,
                                expected,
                            ));
                        }
                        if sig.kind == TypeKind::Object {
                            return None;
                        }
                    }
                    if let Some(sig) = self.world.lookup_imported_type(self.module, type_name) {
                        if let Some(case) = sig.enum_cases.get(name).cloned() {
                            let display_name = format!("{type_name}.{name}");
                            return Some(self.check_enum_case_constructor_signature(
                                &display_name,
                                &case,
                                args,
                                span,
                                uses_brace_syntax,
                                expected,
                            ));
                        }
                    }
                    if let Some(sig) = self.world.ambient.types.get(type_name) {
                        if let Some(case) = sig.enum_cases.get(name).cloned() {
                            let display_name = format!("{type_name}.{name}");
                            return Some(self.check_enum_case_constructor_signature(
                                &display_name,
                                &case,
                                args,
                                span,
                                uses_brace_syntax,
                                expected,
                            ));
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn check_map_spread_constructor(
        &mut self,
        name: &str,
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
        uses_brace_syntax: bool,
        expected: &Ty,
        explicit_type_args: &[Ty],
    ) -> Option<Ty> {
        let sig = self.lookup_any_non_object_type(name)?;
        self.push_scope();
        let mut normalized = args.to_vec();
        for (index, arg) in normalized.iter_mut().enumerate() {
            let Expr::Spread { value, span } = &arg.value else {
                continue;
            };
            let source = self.check_expr(value);
            let item = if matches!(&source, Ty::Named(owner, _) if owner == name) {
                self.known_iterable_item_type(&source)
                    .unwrap_or(Ty::Unknown)
            } else {
                if !matches!(source, Ty::Unknown) {
                    self.add_error(
                        "invalid_map_spread",
                        format!(
                            "map spread requires a map value, got '{}'",
                            source.describe()
                        ),
                        arg.span,
                    );
                }
                Ty::Unknown
            };
            // A map spread supplies its declared iterable entries to the normal vararg contract.
            let temporary = format!("$map_spread{index}");
            self.define_local(&temporary, Ty::list(item), false);
            arg.value = Expr::Spread {
                value: Box::new(Expr::Identifier {
                    name: temporary,
                    span: *span,
                }),
                span: *span,
            };
        }
        let constructed = self.check_named_type_constructor(
            &sig,
            &normalized,
            span,
            uses_brace_syntax,
            false,
            expected,
            explicit_type_args,
        );
        self.pop_scope();
        Some(constructed)
    }

    fn constructor_type_argument_seed(
        &mut self,
        name: &str,
        arity: usize,
        explicit_type_args: &[Ty],
        expected: &Ty,
        span: crate::source::Span,
    ) -> Vec<Ty> {
        if !explicit_type_args.is_empty() {
            if explicit_type_args.len() != arity {
                self.add_error(
                    "invalid_type_argument_count",
                    format!(
                        "generic type '{}' expects {} type arguments, got {}",
                        name,
                        arity,
                        explicit_type_args.len()
                    ),
                    span,
                );
            }
            if explicit_type_args
                .iter()
                .any(|ty| matches!(ty, Ty::Wildcard))
            {
                self.add_error(
                    "invalid_constructor_type_arguments",
                    "constructor type arguments must be concrete; omit them to request inference",
                    span,
                );
            }
            return (0..arity)
                .map(|index| {
                    explicit_type_args
                        .get(index)
                        .cloned()
                        .unwrap_or(Ty::Unknown)
                })
                .collect();
        }

        if let Ty::Named(expected_name, expected_args) = expected
            && expected_name == name
            && expected_args.len() == arity
        {
            return expected_args
                .iter()
                .map(|ty| {
                    if matches!(ty, Ty::Wildcard | Ty::Capture(_)) {
                        Ty::Unknown
                    } else {
                        ty.clone()
                    }
                })
                .collect();
        }
        vec![Ty::Unknown; arity]
    }

    fn constructor_type_argument_subst(
        &mut self,
        sig: &TypeSig,
        explicit_type_args: &[Ty],
        expected: &Ty,
        span: crate::source::Span,
    ) -> HashMap<String, Ty> {
        let args = self.constructor_type_argument_seed(
            &sig.name,
            sig.type_params.len(),
            explicit_type_args,
            expected,
            span,
        );
        sig.type_params
            .iter()
            .cloned()
            .zip(args)
            .filter(|(_, ty)| !matches!(ty, Ty::Unknown | Ty::Wildcard | Ty::Capture(_)))
            .collect()
    }

    fn check_named_type_constructor(
        &mut self,
        sig: &TypeSig,
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
        uses_brace_syntax: bool,
        structural_record_arg: bool,
        expected: &Ty,
        explicit_type_args: &[Ty],
    ) -> Ty {
        let generic_ret = Ty::Named(
            sig.name.clone(),
            sig.type_params
                .iter()
                .map(|name| Ty::TypeParam(name.clone()))
                .collect(),
        );
        let subst = self.constructor_type_argument_subst(sig, explicit_type_args, expected, span);
        if explicit_type_args.is_empty()
            && !sig.type_params.is_empty()
            && subst.is_empty()
            && args.is_empty()
        {
            self.add_error(
                "cannot_infer_constructor_type",
                format!(
                    "cannot infer type arguments for '{}'; add explicit type arguments or an expected type",
                    sig.name
                ),
                span,
            );
        }
        let ret = substitute_type(&generic_ret, &subst);
        let mut instantiated_sig = sig.clone();
        for field in &mut instantiated_sig.fields {
            field.ty = substitute_type(&field.ty, &subst);
        }
        for methods in instantiated_sig.methods.values_mut() {
            for method in methods {
                *method = instantiate_function_sig(method.clone(), &subst);
            }
        }
        let sig = &instantiated_sig;

        self.reject_parenthesized_constructor_fields(args, uses_brace_syntax, span);

        if is_builtin_primitive_type_name(&sig.name) {
            let help = match sig.name.as_str() {
                "Int" => "use value.toInt() for Float input or Int.parse(text) for string input",
                "Float" => {
                    "use value.toFloat() for Int input or Float.parse(text) for string input"
                }
                "Str" => "use value.toStr() to convert a value to Str",
                "Decimal" => {
                    "use a decimal literal such as 0.1d, Decimal.parse(text), or an explicit toDecimal() conversion"
                }
                _ => {
                    "use an explicit operation that produces the primitive value; primitive types are not constructors"
                }
            };
            self.diagnostics.push(
                Diagnostic::error(
                    "invalid_primitive_conversion",
                    format!(
                        "cannot convert to primitive type '{}' with constructor syntax",
                        sig.name
                    ),
                    span,
                )
                .with_help(help),
            );
            return ret;
        }

        if sig.kind == TypeKind::Annotation {
            self.add_error(
                "invalid_annotation_construction",
                format!(
                    "annotation '{}' cannot be constructed as a value; use '@{} {{ ... }}' as metadata",
                    sig.name, sig.name
                ),
                span,
            );
            return ret;
        }

        if sig.kind == TypeKind::Object {
            self.add_error(
                "invalid_object_construction",
                format!(
                    "object '{}' cannot be constructed; reference '{}' directly",
                    sig.name, sig.name
                ),
                span,
            );
            return ret;
        }

        if sig.kind == TypeKind::Mixin {
            self.add_error(
                "invalid_mixin_construction",
                format!(
                    "mixin '{}' cannot be constructed; adopt it inside a class with 'mix {}'",
                    sig.name, sig.name
                ),
                span,
            );
            return ret;
        }

        if sig.kind == TypeKind::Interface {
            self.add_error(
                "invalid_interface_construction",
                format!(
                    "interface '{}' cannot be constructed directly; use 'object with {} {{ ... }}' and define all required members",
                    sig.name, sig.name
                ),
                span,
            );
            return ret;
        }

        let constructor_overloads = if sig.kind == TypeKind::Record {
            None
        } else {
            sig.methods.get("new")
        };

        let explicit_constructor_args;
        let args = if structural_record_arg && constructor_overloads.is_some() {
            explicit_constructor_args = brace_record_constructor_args(args).unwrap_or_default();
            explicit_constructor_args.as_slice()
        } else {
            args
        };

        if structural_record_arg {
            if constructor_overloads.is_none() {
                let constructed =
                    self.check_record_constructor_conversion(sig, &ret, &args[0].value, span);
                self.check_constructed_type_conditions(sig, &constructed, span);
                return constructed;
            }
        }

        if let Some(overloads) = constructor_overloads {
            let visible = overloads
                .iter()
                .filter(|ctor| self.can_access_constructor(sig, ctor.visibility))
                .cloned()
                .collect::<Vec<_>>();
            let candidates = self
                .best_overload_candidates(&visible, args)
                .into_iter()
                .cloned()
                .collect::<Vec<_>>();
            if !candidates.is_empty() {
                self.diagnose_best_overload_candidates(&candidates, args, span);
                let ctor = &candidates[0];
                let params = constructor_field_sigs_from_params(&ctor.params);
                let constructed = self.check_constructor_signature(&params, &ret, args, span);
                self.check_constructed_type_conditions(sig, &constructed, span);
                return constructed;
            }
            if args.iter().all(|arg| arg.name.is_none()) {
                for ctor in &visible {
                    let params = constructor_field_sigs_from_params(&ctor.params);
                    if let Some(message) =
                        positional_constructor_prefix_message(&sig.name, &params, args.len())
                    {
                        self.add_error("invalid_argument_count", message, span);
                        return ret;
                    }
                }
            }
            let private = overloads
                .iter()
                .filter(|ctor| {
                    ctor.visibility == Visibility::Private
                        && !self.can_access_constructor(sig, ctor.visibility)
                })
                .cloned()
                .collect::<Vec<_>>();
            if !self.best_overload_candidates(&private, args).is_empty() {
                let help = self.private_constructor_factory_help(&sig.name, args);
                self.diagnostics
                    .push(typecheck_diagnostics::private_field_constructor(
                        span, &sig.name, help,
                    ));
                return ret;
            }
            let internal = overloads
                .iter()
                .filter(|ctor| {
                    ctor.visibility == Visibility::Internal
                        && !self.can_access_constructor(sig, ctor.visibility)
                })
                .cloned()
                .collect::<Vec<_>>();
            if !self.best_overload_candidates(&internal, args).is_empty() {
                self.add_error(
                    "inaccessible_constructor",
                    format!(
                        "constructor for '{}' is internal and can be called only from module '{}'",
                        sig.name, sig.module_id
                    ),
                    span,
                );
                return ret;
            }
            self.add_error(
                "no_matching_overload",
                format!(
                    "no constructor overload for {} '{}' matches {} arguments",
                    type_kind_label(sig.kind),
                    sig.name,
                    args.len()
                ),
                span,
            );
            return ret;
        }

        if matches!(sig.kind, TypeKind::Class | TypeKind::Record) {
            if uses_brace_syntax {
                self.add_error(
                    "no_matching_overload",
                    format!(
                        "{} '{}' brace construction requires construction fields",
                        type_kind_label(sig.kind),
                        sig.name
                    ),
                    span,
                );
                return ret;
            }
            let constructed =
                self.check_positional_record_constructor_conversion(sig, &ret, args, span);
            self.check_constructed_type_conditions(sig, &constructed, span);
            return constructed;
        }

        self.add_error(
            "no_matching_overload",
            format!(
                "{} '{}' cannot be constructed with {} arguments{}",
                type_kind_label(sig.kind),
                sig.name,
                args.len(),
                if sig.kind == TypeKind::Record {
                    ""
                } else {
                    " or define 'new'"
                }
            ),
            span,
        );
        ret
    }

    fn check_constructed_type_conditions(
        &mut self,
        sig: &TypeSig,
        constructed: &Ty,
        span: crate::source::Span,
    ) {
        let Ty::Named(name, args) = constructed else {
            return;
        };
        if name != &sig.name || args.len() != sig.type_params.len() {
            return;
        }
        if sig.generic_conditions.is_empty() {
            return;
        }
        let subst = sig
            .type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect::<HashMap<_, _>>();
        self.check_call_generic_conditions(&sig.generic_conditions, &subst, span);
    }

    fn check_constructor_signature(
        &mut self,
        params: &[FieldSig],
        ret: &Ty,
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
    ) -> Ty {
        if args.iter().all(|arg| arg.name.is_none()) {
            if let Some(message) = positional_constructor_prefix_message(
                constructor_target_name(ret).unwrap_or("constructor"),
                params,
                args.len(),
            ) {
                self.add_error("invalid_argument_count", message, span);
                return materialize_type(ret);
            }
            let arrangement = arrange_constructor_args(params, args);
            let min_required = params
                .iter()
                .filter(|param| !param.variadic && !param.has_initializer)
                .count();
            let max_allowed = if params.last().is_some_and(|param| param.variadic) {
                usize::MAX
            } else {
                params.len()
            };
            if arrangement.overflow > 0
                || arrangement.missing_required > 0
                || args.len() < min_required
                || args.len() > max_allowed
            {
                self.add_error(
                    "invalid_argument_count",
                    format!(
                        "call expects {}..{} arguments, got {}",
                        min_required,
                        if max_allowed == usize::MAX {
                            "many".to_string()
                        } else {
                            max_allowed.to_string()
                        },
                        args.len()
                    ),
                    span,
                );
            }
            let mut subst = HashMap::new();
            let mut checked_args = Vec::new();
            for (index, param) in params.iter().enumerate() {
                for arg in arrangement
                    .slots
                    .get(index)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                {
                    if matches!(arg.value, Expr::Spread { .. })
                        && (!param.variadic || arg.name.is_some())
                    {
                        self.add_error(
                            "invalid_spread_argument",
                            "spread arguments are only valid as positional arguments for a vararg parameter",
                            arg.span,
                        );
                    }
                    let raw_expected = call_arg_expected_ty_for_arg(param.variadic, &param.ty, arg);
                    let expected = substitute_type(&raw_expected, &subst);
                    // Unresolved constructor type parameters are inference
                    // holes, so `{ key: "a", value: 1 }` against `Entry[K, V]`
                    // can settle `K` and `V`.
                    let check_expected =
                        materialize_type_with_scope(&expected, &|name| self.is_type_param(name));
                    let actual = self.check_expr_against(call_arg_value_expr(arg), &check_expected);
                    self.infer_type_subst(&expected, &actual, &mut subst);
                    checked_args.push((arg.span, actual, raw_expected, String::new()));
                }
            }
            for (arg_span, actual, raw_expected, _) in checked_args {
                let expected = materialize_type(&substitute_type(&raw_expected, &subst));
                self.require_assignable(
                    &actual,
                    &expected,
                    arg_span,
                    "invalid_argument_type",
                    self.diagnostic_type_mismatch_message(
                        "constructor argument",
                        &actual,
                        "constructor parameter",
                        &expected,
                    ),
                );
            }
            let ret = materialize_type(&substitute_type(ret, &subst));
            return self.capture_wildcards(ret);
        }

        let arrangement = arrange_constructor_args(params, args);
        if arrangement.overflow > 0 || arrangement.missing_required > 0 {
            let min_required = params
                .iter()
                .filter(|param| !param.variadic && !param.has_initializer)
                .count();
            let max_allowed = if params.last().is_some_and(|param| param.variadic) {
                usize::MAX
            } else {
                params.len()
            };
            self.add_error(
                "invalid_argument_count",
                format!(
                    "call expects {}..{} arguments, got {}",
                    min_required,
                    if max_allowed == usize::MAX {
                        "many".to_string()
                    } else {
                        max_allowed.to_string()
                    },
                    args.len()
                ),
                span,
            );
        }
        let mut subst = HashMap::new();
        let mut checked_args = Vec::new();
        for (index, param) in params.iter().enumerate() {
            for arg in arrangement
                .slots
                .get(index)
                .map(Vec::as_slice)
                .unwrap_or(&[])
            {
                if matches!(arg.value, Expr::Spread { .. })
                    && (!param.variadic || arg.name.is_some())
                {
                    self.add_error(
                        "invalid_spread_argument",
                        "spread arguments are only valid as positional arguments for a vararg parameter",
                        arg.span,
                    );
                }
                let raw_expected = call_arg_expected_ty_for_arg(param.variadic, &param.ty, arg);
                let expected = substitute_type(&raw_expected, &subst);
                let actual = self.check_expr_against(call_arg_value_expr(arg), &expected);
                self.infer_type_subst(&expected, &actual, &mut subst);
                checked_args.push((arg.span, actual, expected, param.name.clone()));
            }
        }

        for (arg_span, actual, expected, field_name) in checked_args {
            self.require_assignable(
                &actual,
                &materialize_type(&expected),
                arg_span,
                "invalid_argument_type",
                if field_name.is_empty() {
                    self.diagnostic_type_mismatch_message(
                        "constructor argument",
                        &actual,
                        "constructor parameter",
                        &materialize_type(&expected),
                    )
                } else {
                    format!(
                        "argument for '{}' has type {} but expects {}",
                        field_name,
                        self.diagnostic_type_phrase(&actual),
                        self.diagnostic_type_phrase(&materialize_type(&expected))
                    )
                },
            );
        }

        let ret = materialize_type(&substitute_type(ret, &subst));
        self.capture_wildcards(ret)
    }

    fn check_enum_case_constructor_signature(
        &mut self,
        case_name: &str,
        case: &EnumCaseSig,
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
        uses_brace_syntax: bool,
        expected: &Ty,
    ) -> Ty {
        let (params, ret) = self.materialized_enum_case_signature_against(case, expected);
        if case.field_count == 0 && args.is_empty() {
            self.add_error(
                "invalid_union_variant_call",
                format!(
                    "union variant '{case_name}' does not accept call syntax; use '{case_name}'"
                ),
                span,
            );
            return ret;
        }
        self.reject_parenthesized_constructor_fields(args, uses_brace_syntax, span);
        let constructed = self.check_constructor_signature(&params, &ret, args, span);
        enum_case_constructed_type(case_name, constructed)
    }

    fn materialized_enum_case_signature_against(
        &self,
        case: &EnumCaseSig,
        expected: &Ty,
    ) -> (Vec<FieldSig>, Ty) {
        let mut subst = HashMap::new();
        if !matches!(expected, Ty::Unknown) {
            self.infer_type_subst(&case.result, expected, &mut subst);
        }
        let params = case
            .params
            .iter()
            .map(|param| FieldSig {
                from_mixin: false,
                name: param.name.clone(),
                ty: substitute_type(&param.ty, &subst),
                mutable: param.mutable,
                visibility: param.visibility,
                has_initializer: param.has_initializer,
                variadic: param.variadic,
            })
            .collect();
        // Preserve enum type parameters that the expected type leaves unknown so
        // constructor arguments can still infer them. For example, contextual
        // `Result[<unknown>, E]` plus `Ok(())` must produce `Result[Unit, E]`.
        let ret = substitute_type(&case.result, &subst);
        (params, ret)
    }

    fn callable_signature_for_args(
        &mut self,
        callee: &Expr,
        args: &[crate::ast::CallArg],
        _uses_brace_syntax: bool,
        span: crate::source::Span,
    ) -> Option<CallableSelection> {
        let (callee, explicit_type_args) = self.split_generic_call_callee(callee);
        match callee {
            Expr::Identifier { name, .. } => {
                if let Some(functions) = self.lookup_functions(name) {
                    let sig = self.select_overload_for_call(&functions, args, span)?;
                    return Some(CallableSelection {
                        sig,
                        explicit_type_args,
                    });
                }
                if let Some(methods) = self.lookup_implicit_method_functions(name) {
                    let sig = self.select_overload_for_call(&methods, args, span)?;
                    return Some(CallableSelection {
                        sig,
                        explicit_type_args,
                    });
                }
                None
            }
            Expr::Member { receiver, name, .. } => {
                if let Some((module, member)) =
                    module_alias_and_member(callee).and_then(|(alias, member)| {
                        self.world
                            .lookup_module_alias(self.module, &alias)
                            .map(|module| (module, member))
                    })
                {
                    if let Some(functions) = module.functions.get(&member) {
                        let sig = self.select_overload_for_call(functions, args, span)?;
                        return Some(CallableSelection {
                            sig,
                            explicit_type_args,
                        });
                    }
                }
                if let Some(sigs) = self.static_method_sigs(receiver, name) {
                    let sig = self.select_overload_for_call(&sigs, args, span)?;
                    return Some(CallableSelection {
                        sig,
                        explicit_type_args,
                    });
                }
                let receiver_ty = self.check_expr(receiver);
                let methods = self.member_method_sigs(&receiver_ty, name)?;
                let method = self.select_overload_for_call(&methods, args, span)?;
                Some(CallableSelection {
                    sig: method,
                    explicit_type_args,
                })
            }
            _ => None,
        }
    }

    fn select_overload_for_call(
        &mut self,
        overloads: &[FunctionSig],
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
    ) -> Option<FunctionSig> {
        let candidates = self.best_overload_candidates(overloads, args);
        if candidates.is_empty() {
            return self.closest_overload(overloads, args).cloned();
        }

        let candidates = candidates.into_iter().cloned().collect::<Vec<_>>();
        self.diagnose_best_overload_candidates(&candidates, args, span);

        // Keep checking after an ambiguity so the compiler can report errors in
        // nested argument expressions. The ambiguity diagnostic prevents this
        // recovery choice from becoming observable program behavior.
        candidates.into_iter().next()
    }

    fn diagnose_best_overload_candidates(
        &mut self,
        candidates: &[FunctionSig],
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
    ) {
        let diagnostics_before = self.diagnostics.len();
        self.diagnose_ambiguous_contextual_construction_call(&candidates, args, span);
        if candidates.len() > 1 && self.diagnostics.len() == diagnostics_before {
            let signatures = candidates
                .iter()
                .map(function_sig_type)
                .map(|ty| ty.describe())
                .collect::<Vec<_>>()
                .join(", ");
            self.add_error(
                "ambiguous_overload",
                format!(
                    "call matches multiple overloads: {signatures}; add type information or select the intended overload explicitly"
                ),
                span,
            );
        }
    }

    fn diagnose_ambiguous_contextual_construction_call(
        &mut self,
        overloads: &[FunctionSig],
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
    ) {
        for (contextual_arg, construction) in args.iter().filter_map(|arg| {
            contextual_construction_expr(&arg.value).map(|construction| (arg, construction))
        }) {
            let actual = self.probe_expr_type(&contextual_arg.value);
            let mut targets = HashSet::new();
            for sig in overloads {
                let arrangement = arrange_param_args(&sig.params, args);
                if arrangement.overflow > 0 || arrangement.missing_required > 0 {
                    continue;
                }
                for (index, param) in sig.params.iter().enumerate() {
                    let matches_arg = arrangement
                        .slots
                        .get(index)
                        .into_iter()
                        .flatten()
                        .any(|candidate| std::ptr::eq(*candidate, contextual_arg));
                    if !matches_arg {
                        continue;
                    }
                    let expected =
                        call_arg_expected_ty_for_arg(param.variadic, &param.ty, contextual_arg);
                    if !matches!(actual, Ty::Unknown)
                        && !self.arg_matches_expected(contextual_arg, &actual, &expected)
                    {
                        continue;
                    }
                    let Ty::Named(name, _) = &expected else {
                        continue;
                    };
                    if self.lookup_any_type(name).is_some_and(|target| {
                        matches!(target.kind, TypeKind::Class | TypeKind::Record)
                    }) {
                        targets.insert(expected.describe());
                    }
                }
            }
            if targets.len() > 1 {
                self.add_error(
                    "ambiguous_contextual_construction",
                    "contextual construction matches multiple concrete overload targets; name the target explicitly, for example 'User { ... }' or 'User(...)'",
                    construction.span(),
                );
            }
        }

        let empty_collection_span = args
            .iter()
            .find_map(|arg| empty_collection_literal_span(&arg.value));
        if empty_collection_span.is_none() {
            return;
        }
        let candidate_count = self.shape_context_candidate_count(overloads, args);
        if candidate_count <= 1 {
            return;
        }
        self.add_error(
            "ambiguous_empty_collection",
            "empty collection '[]' matches multiple vector/map overloads; add an intermediate typed binding",
            empty_collection_span.unwrap_or(span),
        );
    }

    fn shape_context_candidate_count(
        &self,
        overloads: &[FunctionSig],
        args: &[crate::ast::CallArg],
    ) -> usize {
        let arg_types = args
            .iter()
            .map(|arg| self.probe_expr_type(call_arg_value_expr(arg)))
            .collect::<Vec<_>>();
        overloads
            .iter()
            .filter(|sig| {
                let arrangement = arrange_param_args(&sig.params, args);
                if arrangement.overflow > 0 || arrangement.missing_required > 0 {
                    return false;
                }
                for (index, param) in sig.params.iter().enumerate() {
                    for arg in arrangement
                        .slots
                        .get(index)
                        .map(Vec::as_slice)
                        .unwrap_or(&[])
                    {
                        let raw_expected =
                            call_arg_expected_ty_for_arg(param.variadic, &param.ty, arg);
                        let arg_index = args
                            .iter()
                            .position(|candidate| std::ptr::eq(candidate, *arg))
                            .unwrap_or(0);
                        if empty_collection_literal_span(&arg.value).is_some() {
                            if !is_list_or_map_ty(&raw_expected) {
                                return false;
                            }
                            continue;
                        }
                        let actual = &arg_types[arg_index];
                        if matches!(actual, Ty::Unknown) {
                            continue;
                        }
                        if !self.arg_matches_expected(arg, actual, &raw_expected)
                            && !type_contains_type_param(&raw_expected)
                        {
                            return false;
                        }
                    }
                }
                true
            })
            .count()
    }

    fn probe_function_signature(
        &self,
        sig: FunctionSig,
        explicit_type_args: &[Ty],
        args: &[crate::ast::CallArg],
        locals: &HashMap<String, Ty>,
    ) -> (Vec<ParamSig>, Ty) {
        let mut subst = sig
            .type_params
            .iter()
            .cloned()
            .zip(explicit_type_args.iter().cloned())
            .collect::<HashMap<_, _>>();
        self.infer_type_subst_from_generic_conditions(&sig.generic_conditions, &mut subst);
        let arrangement = arrange_param_args(&sig.params, args);
        for (index, param) in sig.params.iter().enumerate() {
            for arg in &arrangement.slots[index] {
                let expected = call_arg_expected_ty_for_arg(param.variadic, &param.ty, arg);
                let actual = self.probe_expr_type_with_locals(call_arg_value_expr(arg), locals);
                self.infer_type_subst(&expected, &actual, &mut subst);
                self.infer_type_subst_from_generic_conditions(&sig.generic_conditions, &mut subst);
            }
        }
        let ret = substitute_type(&sig.ret, &subst);
        let params = sig
            .params
            .into_iter()
            .map(|mut param| {
                param.ty = substitute_type(&param.ty, &subst);
                param
            })
            .collect();
        (params, ret)
    }

    fn callable_signature_for_args_probe(
        &self,
        callee: &Expr,
        args: &[crate::ast::CallArg],
        uses_brace_syntax: bool,
    ) -> Option<(Vec<ParamSig>, Ty)> {
        self.callable_signature_for_args_probe_with_locals(
            callee,
            args,
            uses_brace_syntax,
            &HashMap::new(),
        )
    }

    fn callable_signature_for_args_probe_with_locals(
        &self,
        callee: &Expr,
        args: &[crate::ast::CallArg],
        _uses_brace_syntax: bool,
        locals: &HashMap<String, Ty>,
    ) -> Option<(Vec<ParamSig>, Ty)> {
        let (callee, explicit_type_args) = self.split_generic_call_callee(callee);
        match callee {
            Expr::Identifier { name, .. } => {
                if let Some(functions) = self.lookup_functions(name) {
                    let sig = self
                        .choose_overload_with_locals(&functions, args, locals)?
                        .clone();
                    return Some(self.probe_function_signature(
                        sig,
                        &explicit_type_args,
                        args,
                        locals,
                    ));
                }
                let methods = self.lookup_implicit_method_functions(name)?;
                let sig = self
                    .choose_overload_with_locals(&methods, args, locals)?
                    .clone();
                Some(self.probe_function_signature(sig, &explicit_type_args, args, locals))
            }
            Expr::Member { receiver, name, .. } => {
                if let Some((module, member)) =
                    module_alias_and_member(callee).and_then(|(alias, member)| {
                        self.world
                            .lookup_module_alias(self.module, &alias)
                            .map(|module| (module, member))
                    })
                {
                    if let Some(functions) = module.functions.get(&member) {
                        let sig = self
                            .choose_overload_with_locals(functions, args, locals)?
                            .clone();
                        return Some(self.probe_function_signature(
                            sig,
                            &explicit_type_args,
                            args,
                            locals,
                        ));
                    }
                }
                if let Some(sigs) = self.static_method_sigs(receiver, name) {
                    let sig = self
                        .choose_overload_with_locals(&sigs, args, locals)?
                        .clone();
                    return Some(self.probe_function_signature(
                        sig,
                        &explicit_type_args,
                        args,
                        locals,
                    ));
                }
                let receiver_ty = self.probe_expr_type_with_locals(receiver, locals);
                let methods = self.member_method_sigs(&receiver_ty, name)?;
                let method = self
                    .choose_overload_with_locals(&methods, args, locals)?
                    .clone();
                Some(self.probe_function_signature(method, &explicit_type_args, args, locals))
            }
            _ => None,
        }
    }

    fn is_explicit_generic_call_target(&self, callee: &Expr) -> bool {
        match callee {
            Expr::Identifier { name, .. } => {
                if self.lookup_scoped_value(name).is_some()
                    || self.lookup_implicit_field(name).is_some()
                    || self.lookup_implicit_getter(name).is_some()
                    || self.lookup_global_value(name).is_some()
                {
                    return false;
                }
                if self.lookup_functions(name).is_some_and(|functions| {
                    functions.iter().any(|sig| !sig.type_params.is_empty())
                }) || self
                    .lookup_implicit_method_functions(name)
                    .is_some_and(|methods| methods.iter().any(|sig| !sig.type_params.is_empty()))
                {
                    return true;
                }
                self.brace_call_type_sig(callee)
                    .is_some_and(|sig| !sig.type_params.is_empty())
            }
            Expr::Member { receiver, name, .. } => {
                if let Some((module, member)) =
                    module_alias_and_member(callee).and_then(|(alias, member)| {
                        self.world
                            .lookup_module_alias(self.module, &alias)
                            .map(|module| (module, member))
                    })
                    && module.functions.get(&member).is_some_and(|functions| {
                        functions.iter().any(|sig| !sig.type_params.is_empty())
                    })
                {
                    return true;
                }
                if self
                    .static_method_sigs(receiver, name)
                    .is_some_and(|methods| methods.iter().any(|sig| !sig.type_params.is_empty()))
                {
                    return true;
                }
                let receiver_ty = self.probe_expr_type(receiver);
                if self
                    .member_method_sigs(&receiver_ty, name)
                    .is_some_and(|methods| methods.iter().any(|sig| !sig.type_params.is_empty()))
                {
                    return true;
                }
                self.brace_call_type_sig(callee)
                    .is_some_and(|sig| !sig.type_params.is_empty())
            }
            _ => false,
        }
    }

    fn split_generic_call_callee<'expr>(&self, callee: &'expr Expr) -> (&'expr Expr, Vec<Ty>) {
        let Expr::Index {
            receiver,
            index,
            explicit_type_args,
            ..
        } = callee
        else {
            return (callee, Vec::new());
        };
        if !self.is_explicit_generic_call_target(receiver) {
            return (callee, Vec::new());
        }
        let Some(type_args) = explicit_type_args
            .clone()
            .or_else(|| type_arg_refs_from_expr(index))
        else {
            return (callee, Vec::new());
        };
        (
            receiver.as_ref(),
            type_args
                .iter()
                .map(|arg| self.ty_from_type_ref(arg))
                .collect(),
        )
    }

    fn normalize_trailing_brace_call_args(
        &self,
        callee: &Expr,
        args: &[crate::ast::CallArg],
        uses_brace_syntax: bool,
    ) -> Vec<crate::ast::CallArg> {
        if uses_brace_syntax
            && (self.brace_call_targets_explicit_constructor(callee)
                || self.brace_call_targets_current_constructor(callee)
                || self.brace_call_uses_constructor_delegation_syntax(callee)
                || self.brace_call_targets_enum_case(callee))
        {
            if let Some(args) = brace_record_constructor_args(args) {
                return args;
            }
        }
        args.to_vec()
    }

    fn brace_call_targets_explicit_constructor(&self, callee: &Expr) -> bool {
        self.brace_call_type_sig(callee)
            .is_some_and(|sig| sig.kind == TypeKind::Class && sig.methods.contains_key("new"))
    }

    fn brace_call_targets_current_constructor(&self, callee: &Expr) -> bool {
        matches!(callee, Expr::Identifier { name, .. } if name == "this")
            && self.current_method.as_deref() == Some("new")
            && self.current_owner.is_some()
    }

    fn brace_call_uses_constructor_delegation_syntax(&self, callee: &Expr) -> bool {
        matches!(callee, Expr::Identifier { name, .. } if name == "this")
            || (matches!(callee, Expr::Identifier { name, .. } if name == "new")
                && self.current_method.as_deref() == Some("new")
                && self.current_owner.is_some())
    }

    fn brace_call_targets_enum_case(&self, callee: &Expr) -> bool {
        match callee {
            Expr::Identifier { name, .. } => {
                self.world.lookup_enum_case(self.module, name).is_some()
            }
            Expr::Member { receiver, name, .. } => {
                let Expr::Identifier {
                    name: type_name, ..
                } = receiver.as_ref()
                else {
                    return false;
                };
                self.lookup_type_local(type_name)
                    .or_else(|| self.world.lookup_imported_type(self.module, type_name))
                    .or_else(|| self.world.ambient.types.get(type_name).cloned())
                    .is_some_and(|sig| sig.enum_cases.contains_key(name))
            }
            _ => false,
        }
    }

    fn brace_call_type_sig(&self, callee: &Expr) -> Option<TypeSig> {
        let callee = match callee {
            Expr::Index {
                receiver,
                index,
                explicit_type_args,
                ..
            } if explicit_type_args.is_some() || type_arg_refs_from_expr(index).is_some() => {
                receiver.as_ref()
            }
            _ => callee,
        };
        let class_sig = match callee {
            Expr::Identifier { name, .. } => self
                .lookup_type_local(name)
                .or_else(|| self.world.lookup_imported_type(self.module, name))
                .or_else(|| self.lookup_unique_module_type(name))
                .or_else(|| self.world.ambient.types.get(name).cloned())
                .or_else(|| self.lookup_any_object(name)),
            Expr::Member { .. } => expr_path_for_known_value(callee)
                .map(|path| path.join("."))
                .and_then(|name| {
                    self.lookup_type_local(&name)
                        .or_else(|| self.world.lookup_imported_type(self.module, &name))
                })
                .or_else(|| {
                    module_alias_and_member(callee).and_then(|(alias, member)| {
                        self.world
                            .lookup_module_alias(self.module, &alias)
                            .and_then(|module| {
                                module
                                    .types
                                    .get(&member)
                                    .cloned()
                                    .or_else(|| module.objects.get(&member).cloned())
                            })
                    })
                }),
            _ => None,
        };

        class_sig
    }

    fn probe_named_constructor_result_type(&self, callee: &Expr) -> Option<Ty> {
        let (_, explicit_type_args) = self.split_generic_call_callee(callee);
        let sig = self.brace_call_type_sig(callee)?;
        let type_args = if explicit_type_args.is_empty() {
            sig.type_params.iter().map(|_| Ty::Unknown).collect()
        } else {
            explicit_type_args
        };
        Some(Ty::Named(sig.name, type_args))
    }

    fn static_member_value_type(&self, receiver: &Expr, name: &str, expected: &Ty) -> Option<Ty> {
        if let Some(mut path) = expr_path_for_known_value(receiver) {
            path.push(name.to_string());
            let qualified = path.join(".");
            if let Some(sig) = self
                .lookup_object_local(&qualified)
                .or_else(|| self.world.lookup_imported_type(self.module, &qualified))
                .filter(|sig| sig.kind == TypeKind::Object)
            {
                return Some(Ty::Named(sig.name, Vec::new()));
            }
        }
        let Expr::Identifier {
            name: type_name, ..
        } = receiver
        else {
            return None;
        };
        if let Some(sig) = self.lookup_any_object(type_name) {
            if let Some(methods) = self.method_sigs_for_type(&sig, name) {
                let first = methods.first()?;
                return Some(if first.getter {
                    first.ret.clone()
                } else {
                    Ty::Function(
                        first.params.iter().map(|param| param.ty.clone()).collect(),
                        Box::new(first.ret.clone()),
                    )
                });
            }
        }
        let sig = self.lookup_any_non_object_type(type_name)?;
        if let Some(case) = sig.enum_cases.get(name) {
            if case.params.is_empty() {
                return Some(enum_case_constructed_type(
                    name,
                    self.materialize_enum_case_result_against(&case.result, expected),
                ));
            }
        }
        None
    }

    fn static_callable_reference_sigs(
        &self,
        receiver: &Expr,
        name: &str,
    ) -> Option<Vec<FunctionSig>> {
        let Expr::Identifier {
            name: type_name, ..
        } = receiver
        else {
            return None;
        };
        let sig = self.lookup_any_object(type_name)?;
        let methods = self
            .method_sigs_for_type(&sig, name)?
            .into_iter()
            .filter(|method| !method.getter)
            .collect::<Vec<_>>();
        (!methods.is_empty()).then_some(methods)
    }

    fn static_method_sigs(&self, receiver: &Expr, name: &str) -> Option<Vec<FunctionSig>> {
        let Expr::Identifier {
            name: type_name, ..
        } = receiver
        else {
            return None;
        };
        if let Some(sig) = self.lookup_any_object(type_name) {
            return self.method_sigs_for_type(&sig, name);
        }
        let sig = self.lookup_any_non_object_type(type_name)?;
        self.method_sigs_for_type(&sig, name)
    }

    fn private_constructor_factory_help(
        &self,
        class_name: &str,
        args: &[crate::ast::CallArg],
    ) -> Option<String> {
        let object = self.lookup_any_object(class_name)?;
        self.method_sigs_for_type(&object, "create")?;
        let args = format_factory_help_args(args)?;
        Some(format!("use {class_name}.create({args})"))
    }

    fn check_binary_expr(
        &mut self,
        left: &Ty,
        op: BinaryOp,
        right: &Ty,
        span: crate::source::Span,
    ) -> Ty {
        if let Ty::Named(name, _) = left
            && left.is_numeric()
            && matches!(
                op,
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod
            )
            && !(op == BinaryOp::Add && right.is_str())
            && !crate::stdlib::supports_operator(name, op)
        {
            self.add_error(
                "invalid_binary_operand",
                format!("type '{name}' does not support this operator"),
                span,
            );
            return Ty::Unknown;
        }
        if matches!(
            op,
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod
        ) && (left.is_decimal() || right.is_decimal())
            && !(op == BinaryOp::Add && (left.is_str() || right.is_str()))
        {
            if left.is_decimal() && right.is_decimal() {
                return Ty::named("Decimal");
            }
            if !matches!(left, Ty::Unknown) && !matches!(right, Ty::Unknown) {
                self.add_error("invalid_binary_operand", "Decimal arithmetic requires two Decimal operands; use an explicit toDecimal() conversion", span);
            }
            return Ty::Unknown;
        }
        match op {
            BinaryOp::Add => {
                if left.is_str() || right.is_str() {
                    Ty::str()
                } else if left.is_float_like() || right.is_float_like() {
                    if !left.is_numeric() && !matches!(left, Ty::Unknown) {
                        self.add_error(
                            "invalid_binary_operand",
                            "left operand must be numeric",
                            span,
                        );
                    }
                    if !right.is_numeric() && !matches!(right, Ty::Unknown) {
                        self.add_error(
                            "invalid_binary_operand",
                            "right operand must be numeric",
                            span,
                        );
                    }
                    Ty::float()
                } else if left.is_int_like() && right.is_int_like() {
                    Ty::int()
                } else if matches!(left, Ty::Unknown) || matches!(right, Ty::Unknown) {
                    Ty::Unknown
                } else if let Some(ret) = self.binary_operator_method_return_type(left, "+", right)
                {
                    ret
                } else {
                    self.add_error(
                        "invalid_binary_operand",
                        format!(
                            "operator '+' expects numeric operands, a Str operand, or a compatible '+' method; got '{}' and '{}'",
                            left.describe(),
                            right.describe()
                        ),
                        span,
                    );
                    Ty::Unknown
                }
            }
            BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                if !left.is_numeric() && !matches!(left, Ty::Unknown) {
                    self.add_error(
                        "invalid_binary_operand",
                        "left operand must be numeric",
                        span,
                    );
                }
                if !right.is_numeric() && !matches!(right, Ty::Unknown) {
                    self.add_error(
                        "invalid_binary_operand",
                        "right operand must be numeric",
                        span,
                    );
                }
                if left.is_float_like() || right.is_float_like() {
                    Ty::float()
                } else {
                    Ty::int()
                }
            }
            BinaryOp::Eq | BinaryOp::NotEq => {
                self.check_equality_operands(left, right, span);
                Ty::bool()
            }
            BinaryOp::Less | BinaryOp::LessEq | BinaryOp::Greater | BinaryOp::GreaterEq => {
                self.check_ordered_operands(left, right, span);
                Ty::bool()
            }
            BinaryOp::And | BinaryOp::Or => {
                self.require_bool(left, span, "logical operator expects Bool operands");
                self.require_bool(right, span, "logical operator expects Bool operands");
                Ty::bool()
            }
            BinaryOp::Colon => Ty::Unknown,
        }
    }

    fn binary_operator_method_return_type(
        &self,
        receiver: &Ty,
        method_name: &str,
        argument: &Ty,
    ) -> Option<Ty> {
        self.member_method_sigs(receiver, method_name)?
            .into_iter()
            .find(|method| {
                !method.getter
                    && method.params.len() == 1
                    && self.is_assignable(argument, &method.params[0].ty)
            })
            .map(|method| method.ret)
    }

    fn check_ordered_operands(&mut self, left: &Ty, right: &Ty, span: crate::source::Span) {
        if matches!(left, Ty::Unknown) || matches!(right, Ty::Unknown) {
            return;
        }
        if (left.is_numeric() && right.is_numeric() && left.is_decimal() == right.is_decimal())
            || (left.is_str() && right.is_str())
            || self.is_assignable(
                left,
                &Ty::Named("Comparable".to_string(), vec![right.clone()]),
            )
        {
            return;
        }
        self.add_error(
            "invalid_comparison_operands",
            format!(
                "comparison requires numeric values, Str values, or a left operand implementing Comparable[{}]; got '{}' and '{}'",
                right.describe(),
                left.describe(),
                right.describe()
            ),
            span,
        );
    }

    fn check_equality_operands(&mut self, left: &Ty, right: &Ty, span: crate::source::Span) {
        if matches!(left, Ty::Unknown) || matches!(right, Ty::Unknown) {
            return;
        }
        if left.is_any() || right.is_any() {
            self.add_error(
                "any_equality_not_supported",
                format!(
                    "'==' and '!=' do not compare Any values; narrow the value before comparing it (got '{}' and '{}')",
                    left.describe(),
                    right.describe()
                ),
                span,
            );
            return;
        }

        let left_is_shape = self.shape_target_fields(left).is_some();
        let right_is_shape = self.shape_target_fields(right).is_some();
        if left_is_shape || right_is_shape {
            self.check_shape_equality_operands(left, right, span);
            return;
        }

        // Alternatives compare within their union's equality domain.
        let same_domain = enum_case_owner_type(left) == enum_case_owner_type(right)
            || matches!((left, right), (Ty::TypeParam(a), Ty::TypeParam(b)) if self.type_params_are_equal(a, b));
        if !same_domain {
            self.add_error(
                "incompatible_equality_operands",
                format!(
                    "equality requires the same static equality domain; '{}' and '{}' are different types",
                    left.describe(),
                    right.describe()
                ),
                span,
            );
            return;
        }

        if !self.is_equality_type(left, &mut HashSet::new()) {
            self.add_error(
                "missing_equality_contract",
                format!(
                    "type '{}' has no equality contract; every shape field or union member must support Eq, and classes must declare 'with Eq[{}]'",
                    left.describe(),
                    left.describe()
                ),
                span,
            );
        }
    }

    fn check_shape_equality_operands(&mut self, left: &Ty, right: &Ty, span: crate::source::Span) {
        let left_fields = self.shape_target_fields(left);
        let right_fields = self.shape_target_fields(right);
        let unknown = matches!(left, Ty::Unknown) || matches!(right, Ty::Unknown);

        let (Some(left_fields), Some(right_fields)) = (left_fields, right_fields) else {
            if !unknown
                && (self.shape_target_fields(left).is_some()
                    || self.shape_target_fields(right).is_some())
            {
                self.add_error(
                    "incompatible_shape_equality",
                    format!(
                        "shape equality requires matching shape operands; got '{}' and '{}'",
                        left.describe(),
                        right.describe()
                    ),
                    span,
                );
            }
            return;
        };

        if left_fields.len() != right_fields.len() {
            self.add_error(
                "incompatible_shape_equality",
                format!(
                    "shape equality requires identical fields; '{}' has {} field(s) but '{}' has {}",
                    left.describe(),
                    left_fields.len(),
                    right.describe(),
                    right_fields.len()
                ),
                span,
            );
            return;
        }

        for left_field in &left_fields {
            let Some(right_field) = right_fields
                .iter()
                .find(|right_field| right_field.name == left_field.name)
            else {
                self.add_error(
                    "incompatible_shape_equality",
                    format!(
                        "shape equality requires identical fields; '{}' has no field '{}' required by '{}'",
                        right.describe(),
                        left_field.name,
                        left.describe()
                    ),
                    span,
                );
                return;
            };
            if !self.is_assignable(&right_field.ty, &left_field.ty)
                || !self.is_assignable(&left_field.ty, &right_field.ty)
            {
                self.add_error(
                    "incompatible_shape_equality",
                    format!(
                        "shape equality field '{}' has different types: '{}' in '{}' and '{}' in '{}'",
                        left_field.name,
                        left_field.ty.describe(),
                        left.describe(),
                        right_field.ty.describe(),
                        right.describe()
                    ),
                    span,
                );
                return;
            }
        }

        let mut reported = HashSet::new();
        for operand in [left, right] {
            if reported.insert(operand.describe())
                && !self.is_equality_type(operand, &mut HashSet::new())
            {
                self.add_error(
                    "missing_equality_contract",
                    format!(
                        "type '{}' has no equality contract; a shape derives equality only when every field is public and satisfies Eq, otherwise declare 'with Eq[{}]' and implement equals(other)",
                        operand.describe(),
                        operand.describe()
                    ),
                    span,
                );
            }
        }
    }

    fn supports_reference_id(&self, ty: &Ty) -> bool {
        let Ty::Named(name, _) = ty else {
            return false;
        };
        if matches!(
            name.as_str(),
            "Any" | "Bool" | "Decimal" | "Float" | "Int" | "ReferenceId" | "Char" | "Str" | "Unit"
        ) {
            return false;
        }
        self.lookup_any_type(name)
            .is_some_and(|sig| matches!(sig.kind, TypeKind::Class | TypeKind::Object))
    }

    fn check_reference_id_access(&mut self, receiver: &Ty, span: crate::source::Span) -> Ty {
        if matches!(receiver, Ty::Unknown) {
            return Ty::Unknown;
        }
        if self.supports_reference_id(receiver) {
            return Ty::named("ReferenceId");
        }
        self.add_error(
            "invalid_reference_id_receiver",
            format!(
                "'referenceId' is available only on class, object, or concrete collection values; '{}' is not reference-bearing",
                receiver.describe()
            ),
            span,
        );
        Ty::Unknown
    }

    fn check_else_expr_branch_against_with_narrowings(
        &mut self,
        branch: &ElseExprBranch,
        expected: &Ty,
        narrowings: &[TypeNarrowing],
    ) -> Ty {
        self.push_scope();
        for narrowing in narrowings {
            self.define_local(&narrowing.name, narrowing.ty.clone(), false);
        }
        let result = match branch {
            ElseExprBranch::If(expr) => self.check_expr_against(expr, expected),
            ElseExprBranch::Block(block) => self.check_block_against(block, expected),
        };
        self.pop_scope();
        result
    }

    fn type_narrowings_for_condition(
        &self,
        condition: &Expr,
        condition_is_true: bool,
    ) -> Vec<TypeNarrowing> {
        match condition {
            Expr::Group { inner, .. } => {
                self.type_narrowings_for_condition(inner, condition_is_true)
            }
            Expr::Unary {
                op: crate::ast::UnaryOp::Not,
                expr,
                ..
            } => self.type_narrowings_for_condition(expr, !condition_is_true),
            Expr::Is { left, target, .. } if condition_is_true => {
                let Expr::Identifier { name, .. } = left.as_ref() else {
                    return Vec::new();
                };
                let Some(value) = self.lookup_scoped_value(name) else {
                    return Vec::new();
                };
                if !value.stable || runtime_type_ref_has_arguments(target) {
                    return Vec::new();
                }
                // `value is Alternative` narrows to that alternative of the
                // union, so its own fields and members become reachable.
                let alternative = match target {
                    TypeRef::Named { name, args, .. } if args.is_empty() => {
                        self.world.lookup_enum_case(self.module, name).map(|case| {
                            self.enum_case_view_type(std::slice::from_ref(name), &case, &value.ty)
                        })
                    }
                    _ => None,
                };
                let ty = alternative.unwrap_or_else(|| self.ty_from_type_ref(target));
                if matches!(ty, Ty::TypeParam(_) | Ty::Wildcard) {
                    return Vec::new();
                }
                vec![TypeNarrowing {
                    name: name.clone(),
                    ty,
                }]
            }
            Expr::Binary {
                left,
                op: BinaryOp::And,
                right,
                ..
            } if condition_is_true => {
                let mut narrowings = self.type_narrowings_for_condition(left, true);
                narrowings.extend(self.type_narrowings_for_condition(right, true));
                narrowings
            }
            Expr::Binary {
                left,
                op: BinaryOp::Or,
                right,
                ..
            } if !condition_is_true => {
                let mut narrowings = self.type_narrowings_for_condition(left, false);
                narrowings.extend(self.type_narrowings_for_condition(right, false));
                narrowings
            }
            _ => Vec::new(),
        }
    }

    fn validate_runtime_type_ref(&mut self, reference: &TypeRef, ty: &Ty, construct: &str) {
        if let Ty::Named(name, _) = ty
            && self
                .lookup_any_type(name)
                .is_some_and(|sig| sig.kind == TypeKind::Mixin)
        {
            self.add_error(
                "mixin_not_a_type",
                "mixins cannot be used in runtime type tests or patterns",
                reference.span(),
            );
            return;
        }
        match reference {
            TypeRef::Named { args, span, .. } if !args.is_empty() => {
                self.add_error(
                    "erased_runtime_type_arguments",
                    format!(
                        "{construct} cannot specify generic arguments; use the erased outer type"
                    ),
                    *span,
                );
            }
            TypeRef::Named { args, .. } => {
                for arg in args {
                    let arg_ty = self.ty_from_type_ref(arg);
                    self.validate_runtime_type_ref(arg, &arg_ty, construct);
                }
            }
            TypeRef::Record { fields, .. } => {
                for field in fields {
                    let field_ty = self.ty_from_type_ref(&field.ty);
                    self.validate_runtime_type_ref(&field.ty, &field_ty, construct);
                }
            }
            TypeRef::Function { params, ret, .. } => {
                for param in params {
                    let param_ty = self.ty_from_type_ref(param);
                    self.validate_runtime_type_ref(param, &param_ty, construct);
                }
                let ret_ty = self.ty_from_type_ref(ret);
                self.validate_runtime_type_ref(ret, &ret_ty, construct);
            }
            TypeRef::Union { span, .. } => {
                self.add_error(
                    "invalid_runtime_union_type",
                    format!(
                        "{construct} require one concrete runtime type; match union alternatives separately"
                    ),
                    *span,
                );
            }
            TypeRef::Wildcard { .. } => {}
        }

        if let Ty::TypeParam(name) = ty {
            self.add_error(
                "unavailable_runtime_type_parameter",
                format!(
                    "generic type '{}' is not available to {construct}; use a concrete erased outer type",
                    name
                ),
                reference.span(),
            );
        }
    }

    fn bind_pattern(&mut self, pattern: &Pattern, scrutinee: &Ty) {
        match pattern {
            Pattern::Wildcard { .. } => {}
            Pattern::Extract { inner, span } => {
                let inner_ty = self.extract_pattern_inner_type(scrutinee, *span);
                self.bind_pattern(inner, &inner_ty);
            }
            Pattern::Alias { inner, name, .. } => {
                self.bind_pattern(inner, scrutinee);
                if name != "_" {
                    let binding_ty = self.whole_pattern_binding_type(inner, scrutinee);
                    self.define_local(name, binding_ty, false);
                }
            }
            Pattern::Binding { name, .. } => self.define_local(name, scrutinee.clone(), false),
            Pattern::Type { name, target, .. } => {
                let target_ty = self.ty_from_type_ref(target);
                self.validate_runtime_type_ref(target, &target_ty, "runtime type patterns");
                if let Some(name) = name {
                    self.define_local(name, target_ty, false);
                }
            }
            Pattern::Literal { value, .. } => {
                let literal_ty = self.check_expr(value);
                if !self.is_assignable(&literal_ty, scrutinee) {
                    self.add_error(
                        "pattern_type_mismatch",
                        format!(
                            "pattern value has type '{}', but the matched field has type '{}'",
                            literal_ty.describe(),
                            scrutinee.describe()
                        ),
                        pattern.span(),
                    );
                }
            }
            Pattern::Tuple { elements, .. } => match self.positional_pattern_items(scrutinee) {
                Some(items) if items.len() == elements.len() => {
                    for (pattern, item) in elements.iter().zip(items.iter()) {
                        self.bind_pattern(pattern, item);
                    }
                }
                _ => {
                    self.positional_pattern_error(scrutinee, elements.len(), pattern.span());
                    for pattern in elements {
                        self.bind_pattern(pattern, &Ty::Unknown);
                    }
                }
            },
            Pattern::List { elements, rest, .. } => {
                let element_ty = match self.list_element_type(scrutinee) {
                    Some(element_ty) => element_ty,
                    None if matches!(scrutinee, Ty::Unknown) => Ty::Unknown,
                    None => {
                        self.add_error(
                            "invalid_destructure",
                            format!(
                                "sequence pattern requires a Vector or Array value, got '{}'",
                                scrutinee.describe()
                            ),
                            pattern.span(),
                        );
                        Ty::Unknown
                    }
                };
                for element in elements {
                    self.bind_pattern(element, &element_ty);
                }
                if let Some(rest) = rest {
                    if rest.name != "_" {
                        self.define_local(
                            &rest.name,
                            Ty::Named("Vector".to_string(), vec![element_ty]),
                            false,
                        );
                    }
                }
            }
            Pattern::Record { path, fields, .. } => {
                if let [name] = path.as_slice()
                    && self.report_ambiguous_union_alternative(name, pattern.span())
                {
                    for field in fields {
                        self.bind_pattern(&field.pattern, &Ty::Unknown);
                    }
                    return;
                }
                let target_name = if path.is_empty() {
                    scrutinee.describe()
                } else {
                    path.join(".")
                };
                let Some((is_enum_case, _, target_fields)) =
                    self.lookup_record_pattern_target(path, scrutinee)
                else {
                    for field in fields {
                        self.bind_pattern(&field.pattern, &Ty::Unknown);
                    }
                    self.add_error(
                        "unknown_match_case",
                        if path.is_empty() {
                            format!(
                                "headless record pattern requires a concrete class, shape, anonymous shape, or declared-union value; got '{}'",
                                scrutinee.describe()
                            )
                        } else {
                            format!("unknown record pattern '{target_name}'")
                        },
                        pattern.span(),
                    );
                    return;
                };
                if fields.is_empty() {
                    let message = if path.is_empty() {
                        "empty field patterns are redundant; use '_' to ignore the matched value or '_ as value' to bind it".to_string()
                    } else if is_enum_case && target_fields.is_empty() {
                        format!(
                            "empty field pattern '{} {{}}' is redundant; use the bare zero-payload case '{}'",
                            target_name, target_name
                        )
                    } else if is_enum_case {
                        format!(
                            "empty field pattern '{} {{}}' does not select its payload; use '{}(_)' to ignore a unary payload or select fields by name",
                            target_name, target_name
                        )
                    } else {
                        format!(
                            "empty field pattern '{} {{}}' is redundant; use '_ {}' to ignore the matched value or 'value {}' to bind it",
                            target_name, target_name, target_name
                        )
                    };
                    self.add_error("empty_record_pattern", message, pattern.span());
                }
                for field in fields {
                    if let Some((_, field_ty)) =
                        target_fields.iter().find(|(name, _)| name == &field.name)
                    {
                        self.bind_pattern(&field.pattern, field_ty);
                    } else {
                        self.bind_pattern(&field.pattern, &Ty::Unknown);
                        self.add_error(
                            "unknown_pattern_field",
                            format!(
                                "record pattern '{}' has no visible field '{}'",
                                target_name, field.name
                            ),
                            field.span,
                        );
                    }
                }
            }
            Pattern::Constructor {
                path,
                args,
                parenthesized,
                option_shorthand,
                ..
            } => {
                if *parenthesized && !*option_shorthand {
                    self.diagnostics
                        .push(typecheck_diagnostics::parenthesized_pattern(
                            path,
                            pattern.span(),
                        ));
                    for argument in args {
                        self.bind_pattern(argument, &Ty::Unknown);
                    }
                    return;
                }
                if let [name] = path.as_slice()
                    && self.report_ambiguous_union_alternative(name, pattern.span())
                {
                    for pattern in args {
                        self.bind_pattern(pattern, &Ty::Unknown);
                    }
                    return;
                }
                if *option_shorthand
                    && !matches!(scrutinee, Ty::Named(name, args) if name == "Option" && args.len() == 1)
                {
                    for pattern in args {
                        self.bind_pattern(pattern, &Ty::Unknown);
                    }
                    self.add_error(
                        "invalid_option_pattern",
                        format!(
                            "option pattern shorthand '^pattern' requires an Option source, got '{}'",
                            scrutinee.describe()
                        ),
                        pattern.span(),
                    );
                    return;
                }
                let case_name = path.last().cloned().unwrap_or_default();
                if let Some(case) = self.lookup_case_by_pattern(path, scrutinee) {
                    let extractable = self.enum_case_extractable_params(&case);
                    if !*parenthesized && !extractable.is_empty() {
                        self.add_error(
                            "bare_payload_pattern",
                            bare_payload_pattern_diagnostic(
                                &case_name,
                                &extractable
                                    .iter()
                                    .map(|field| field.name.clone())
                                    .collect::<Vec<_>>(),
                            ),
                            pattern.span(),
                        );
                    }
                    let mut subst = HashMap::new();
                    self.infer_type_subst(&case.result, scrutinee, &mut subst);
                    for (pattern, param) in args.iter().zip(extractable.iter()) {
                        self.bind_pattern(
                            pattern,
                            &materialize_type(&substitute_type(&param.ty, &subst)),
                        );
                    }
                } else if let Some(object) = self.lookup_object_pattern(path) {
                    if *parenthesized && !args.is_empty() {
                        self.add_error(
                            "invalid_singleton_pattern",
                            format!(
                                "singleton object '{}' is matched by its bare name",
                                object.name
                            ),
                            pattern.span(),
                        );
                    }
                } else if let Some((false, _, fields)) =
                    self.lookup_record_pattern_target(path, scrutinee)
                {
                    if !*parenthesized {
                        self.add_error(
                            "bare_type_pattern",
                            bare_type_pattern_diagnostic(&case_name),
                            pattern.span(),
                        );
                    }
                    for (pattern, (_, field_ty)) in args.iter().zip(fields.iter()) {
                        self.bind_pattern(pattern, field_ty);
                    }
                } else {
                    for pattern in args {
                        self.bind_pattern(pattern, &Ty::Unknown);
                    }
                    if !case_name.is_empty() {
                        self.add_error(
                            "unknown_match_case",
                            format!("unknown constructor pattern '{}'", case_name),
                            pattern.span(),
                        );
                    }
                }
            }
        }
    }

    fn pattern_is_irrefutable(&self, pattern: &Pattern, scrutinee: &Ty) -> bool {
        match pattern {
            Pattern::Wildcard { .. } | Pattern::Binding { .. } => true,
            Pattern::Extract { .. } => false,
            Pattern::Alias { inner, .. } => self.pattern_is_irrefutable(inner, scrutinee),
            Pattern::Type { target, .. } => {
                !matches!(scrutinee, Ty::Unknown)
                    && self.is_assignable(scrutinee, &self.ty_from_type_ref(target))
            }
            Pattern::Literal { .. } => false,
            Pattern::Tuple { elements, .. } => match self.positional_pattern_items(scrutinee) {
                Some(items) if items.len() == elements.len() => elements
                    .iter()
                    .zip(items.iter())
                    .all(|(pattern, item)| self.pattern_is_irrefutable(pattern, item)),
                // Reported when the pattern is bound; see positional_pattern_error.
                _ => true,
            },
            Pattern::List { elements, rest, .. } => {
                elements.is_empty() && rest.is_some() && self.list_element_type(scrutinee).is_some()
            }
            Pattern::Record { path, fields, .. } => {
                let Some((is_enum_case, target_ty, target_fields)) =
                    self.lookup_record_pattern_target(path, scrutinee)
                else {
                    return false;
                };
                !is_enum_case
                    && self.is_assignable(scrutinee, &target_ty)
                    && fields.iter().all(|field| {
                        target_fields
                            .iter()
                            .find(|(name, _)| name == &field.name)
                            .is_some_and(|(_, ty)| self.pattern_is_irrefutable(&field.pattern, ty))
                    })
            }
            Pattern::Constructor { path, args, .. } => {
                if self.lookup_case_by_pattern(path, scrutinee).is_some() {
                    return false;
                }
                let Some((false, destructured_ty, fields)) =
                    self.lookup_record_pattern_target(path, scrutinee)
                else {
                    return false;
                };
                self.is_assignable(scrutinee, &destructured_ty)
                    && fields.len() <= 1
                    && args.len() == fields.len()
                    && args
                        .iter()
                        .zip(fields.iter())
                        .all(|(pattern, (_, ty))| self.pattern_is_irrefutable(pattern, ty))
            }
        }
    }

    fn check_match_exhaustiveness(
        &mut self,
        value_ty: &Ty,
        cases: &[MatchCase],
        span: crate::source::Span,
    ) {
        let Ty::Named(name, _) = value_ty else {
            return;
        };
        // A scrutinee already narrowed to one alternative only needs that arm.
        let (name, only_case) = match enum_case_view_parts(name) {
            Some((owner, case_name)) => (owner.to_string(), Some(case_name.to_string())),
            None => (name.clone(), None),
        };
        let Some(sig) = self.lookup_any_type(&name) else {
            return;
        };
        if sig.kind != TypeKind::Enum || sig.enum_cases.is_empty() {
            return;
        }

        let mut covered = HashSet::new();
        let mut wildcard = false;
        for case in cases {
            if case.guard.is_some() {
                continue;
            }
            if self.pattern_is_irrefutable(&case.pattern, value_ty) {
                wildcard = true;
                break;
            }
            match pattern_without_alias(&case.pattern) {
                Pattern::Wildcard { .. } | Pattern::Binding { .. } => {
                    wildcard = true;
                    break;
                }
                Pattern::Constructor { path, .. } => {
                    if let Some(case_name) = self.match_case_name_for_enum(path, &sig.name) {
                        covered.insert(case_name);
                    }
                }
                Pattern::Record { path, .. } => {
                    if let Some(case_name) = self.match_case_name_for_enum(path, &sig.name) {
                        covered.insert(case_name);
                    }
                }
                _ => {}
            }
        }
        if wildcard {
            return;
        }
        let missing = sig
            .enum_cases
            .keys()
            .filter(|case_name| !covered.contains(case_name.as_str()))
            .filter(|case_name| only_case.as_ref().is_none_or(|only| only == *case_name))
            .cloned()
            .collect::<Vec<_>>();
        if missing.is_empty() {
            return;
        }
        self.add_error(
            "non_exhaustive_match",
            format!(
                "match does not cover union variants: {}",
                missing.join(", ")
            ),
            span,
        );
    }

    fn match_case_name_for_enum(&self, path: &[String], enum_name: &str) -> Option<String> {
        let case = self.lookup_case_by_path(path)?;
        if !matches!(&case.result, Ty::Named(name, _) if name == enum_name) {
            return None;
        }
        if let [name] = path
            && let Some(imported) = self.module.symbol_imports.get(name)
            && imported.kind == ImportedKind::UnionAlternative
        {
            return Some(imported.original_name.clone());
        }
        path.last().cloned()
    }

    fn lookup_case_by_path(&self, path: &[String]) -> Option<EnumCaseSig> {
        let (case_name, owner_path) = path.split_last()?;
        if owner_path.is_empty() {
            return self.world.lookup_enum_case(self.module, case_name);
        }
        self.lookup_pattern_type_path(owner_path)
            .filter(|sig| sig.kind == TypeKind::Enum)
            .and_then(|sig| sig.enum_cases.get(case_name).cloned())
    }

    fn lookup_case_by_pattern(&self, path: &[String], scrutinee: &Ty) -> Option<EnumCaseSig> {
        let _ = scrutinee;
        self.lookup_case_by_path(path)
    }

    fn lookup_object_pattern(&self, path: &[String]) -> Option<TypeSig> {
        let sig = self.lookup_pattern_type_path(path)?;
        (sig.kind == TypeKind::Object).then_some(sig)
    }

    fn whole_pattern_binding_type(&self, pattern: &Pattern, scrutinee: &Ty) -> Ty {
        match pattern {
            Pattern::Alias { inner, .. } => self.whole_pattern_binding_type(inner, scrutinee),
            Pattern::Type { target, .. } => self.ty_from_type_ref(target),
            Pattern::Record { path, .. } if !path.is_empty() => {
                if let Some(case) = self.lookup_case_by_pattern(path, scrutinee) {
                    return self.enum_case_view_type(path, &case, scrutinee);
                }
                self.lookup_record_pattern_target(path, scrutinee)
                    .map(|(_, target, _)| target)
                    .unwrap_or_else(|| scrutinee.clone())
            }
            Pattern::Constructor { path, .. } => {
                if let Some(case) = self.lookup_case_by_pattern(path, scrutinee) {
                    return self.enum_case_view_type(path, &case, scrutinee);
                }
                if let Some(object) = self.lookup_object_pattern(path) {
                    return Ty::Named(object.name, Vec::new());
                }
                self.lookup_record_pattern_target(path, scrutinee)
                    .map(|(_, target, _)| target)
                    .unwrap_or_else(|| scrutinee.clone())
            }
            _ => scrutinee.clone(),
        }
    }

    fn enum_case_view_type(&self, path: &[String], case: &EnumCaseSig, scrutinee: &Ty) -> Ty {
        let mut subst = HashMap::new();
        self.infer_type_subst(&case.result, scrutinee, &mut subst);
        let result = materialize_type(&substitute_type(&case.result, &subst));
        let Ty::Named(owner, args) = result else {
            return scrutinee.clone();
        };
        let case_name = path.last().cloned().unwrap_or_default();
        Ty::Named(enum_case_view_name(&owner, &case_name), args)
    }

    fn enum_case_extractable_params(&self, case: &EnumCaseSig) -> Vec<FieldSig> {
        let shared_fields = match &case.result {
            Ty::Named(enum_name, _) => self
                .lookup_any_type(enum_name)
                .map(|sig| {
                    sig.fields
                        .iter()
                        .map(|field| field.name.clone())
                        .collect::<HashSet<_>>()
                })
                .unwrap_or_default(),
            _ => HashSet::new(),
        };
        case.params
            .iter()
            .filter(|field| {
                field.visibility != Visibility::Private && !shared_fields.contains(&field.name)
            })
            .cloned()
            .collect()
    }

    fn lookup_destructured_type_pattern(&self, path: &[String]) -> Option<(Ty, Vec<Ty>)> {
        let sig = self.lookup_pattern_type_path(path)?;
        if !matches!(sig.kind, TypeKind::Class | TypeKind::Record) {
            return None;
        }
        let ty = Ty::Named(
            sig.name.clone(),
            sig.type_params.iter().map(|_| Ty::Unknown).collect(),
        );
        let fields = sig
            .fields
            .iter()
            .filter(|field| self.can_access_field(&sig, field))
            .map(|field| field.ty.clone())
            .collect();
        Some((ty, fields))
    }

    fn lookup_record_pattern_target(
        &self,
        path: &[String],
        scrutinee: &Ty,
    ) -> Option<(bool, Ty, Vec<(String, Ty)>)> {
        if path.is_empty() {
            return match scrutinee {
                Ty::Record(fields) => Some((false, scrutinee.clone(), fields.clone())),
                Ty::Named(name, args) => {
                    let sig = self.lookup_any_type(name)?;
                    if !matches!(
                        sig.kind,
                        TypeKind::Class | TypeKind::Record | TypeKind::Enum
                    ) {
                        return None;
                    }
                    let subst = sig
                        .type_params
                        .iter()
                        .cloned()
                        .zip(args.iter().cloned())
                        .collect::<HashMap<_, _>>();
                    Some((
                        false,
                        scrutinee.clone(),
                        sig.fields
                            .iter()
                            .filter(|field| self.can_access_field(&sig, field))
                            .map(|field| {
                                (
                                    field.name.clone(),
                                    materialize_type(&substitute_type(&field.ty, &subst)),
                                )
                            })
                            .collect(),
                    ))
                }
                _ => None,
            };
        }
        if let Some(case) = self.lookup_case_by_pattern(path, scrutinee) {
            let mut subst = HashMap::new();
            self.infer_type_subst(&case.result, scrutinee, &mut subst);
            let fields = case
                .params
                .iter()
                .filter(|field| field.visibility != Visibility::Private)
                .map(|field| {
                    (
                        field.name.clone(),
                        materialize_type(&substitute_type(&field.ty, &subst)),
                    )
                })
                .collect();
            return Some((true, case.result, fields));
        }

        let sig = self.lookup_pattern_type_path(path)?;
        if !matches!(sig.kind, TypeKind::Class | TypeKind::Record) {
            return None;
        }
        let args = match scrutinee {
            Ty::Named(name, args) if name == &sig.name => args.clone(),
            _ => sig.type_params.iter().map(|_| Ty::Unknown).collect(),
        };
        let subst = sig
            .type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect::<HashMap<_, _>>();
        let target = Ty::Named(sig.name.clone(), args);
        let fields = sig
            .fields
            .iter()
            .filter(|field| self.can_access_field(&sig, field))
            .map(|field| {
                (
                    field.name.clone(),
                    materialize_type(&substitute_type(&field.ty, &subst)),
                )
            })
            .collect();
        Some((false, target, fields))
    }

    fn lookup_pattern_type_path(&self, path: &[String]) -> Option<TypeSig> {
        let joined = path.join(".");
        if let Some(sig) = self.lookup_any_type(&joined) {
            return Some(sig);
        }
        let (module_alias, nested_path) = path.split_first()?;
        if nested_path.is_empty() {
            return None;
        }
        let name = nested_path.join(".");
        self.world
            .lookup_module_alias(self.module, module_alias)
            .and_then(|module| {
                module
                    .types
                    .get(&name)
                    .cloned()
                    .or_else(|| module.objects.get(&name).cloned())
            })
    }

    fn unwrap_inner_type(&self, ty: &Ty) -> Ty {
        match ty {
            Ty::Named(name, args) if name == "Option" && args.len() == 1 => args[0].clone(),
            Ty::Named(name, args) if name == "Result" && args.len() >= 1 => args[0].clone(),
            Ty::Named(name, args) if name == "Either" && args.len() == 2 => args[1].clone(),
            _ => Ty::Unknown,
        }
    }

    fn check_option_wrap_expr(&mut self, value: &Expr, expected: &Ty) -> Ty {
        let expected_payload = match expected {
            Ty::Named(name, args) if name == "Option" && args.len() == 1 => args.first().cloned(),
            _ => None,
        };

        let actual = if let Some(payload) = expected_payload.as_ref() {
            self.check_expr_against(value, payload)
        } else {
            self.check_expr(value)
        };

        if let Some(payload) = expected_payload {
            self.require_assignable(
                &actual,
                &payload,
                value.span(),
                "invalid_optional_wrap_value",
                format!(
                    "optional wrapping value has type {} but the expected Option payload type is {}",
                    self.diagnostic_type_phrase(&actual),
                    self.diagnostic_type_phrase(&payload)
                ),
            );
            Ty::option(materialize_type(&payload))
        } else {
            Ty::option(actual)
        }
    }

    fn list_element_type(&self, ty: &Ty) -> Option<Ty> {
        match ty {
            Ty::Named(name, args)
                if matches!(name.as_str(), "Vector" | "Array") && args.len() == 1 =>
            {
                args.first().cloned()
            }
            _ => None,
        }
    }

    fn check_try_expr(&mut self, value: &Expr, span: crate::source::Span) -> Ty {
        if self.current_return == Ty::Unknown {
            if self.inferred_returns.is_some() {
                self.add_error(
                    "invalid_try",
                    "try propagates into the enclosing return type, which a local function declared '-> _' does not have yet; write the return type",
                    span,
                );
            } else {
                self.add_error("invalid_try", "try used outside callable body", span);
            }
            return Ty::Unknown;
        }

        let value_ty = self.check_expr(value);
        let inner = self.unwrap_inner_type(&value_ty);
        if inner == Ty::Unknown && !matches!(value_ty, Ty::Unknown) {
            self.add_error(
                "invalid_try",
                format!(
                    "try requires Option[T], Result[T, E], or Either[L, R], got '{}'",
                    value_ty.describe()
                ),
                span,
            );
            return inner;
        }

        if !self.try_propagates_from(&value_ty, &self.current_return) {
            self.add_error(
                "invalid_try",
                format!(
                    "try on '{}' cannot propagate from enclosing return type '{}'",
                    value_ty.describe(),
                    self.current_return.describe()
                ),
                span,
            );
        }
        inner
    }

    fn check_extract_or_expr(
        &mut self,
        value: &Expr,
        fallback: &Expr,
        span: crate::source::Span,
    ) -> Ty {
        let value_ty = self.check_expr(value);
        let inner = self.unwrap_inner_type(&value_ty);
        let lifted = matches!(
            &value_ty,
            Ty::Named(name, args)
                if (name == "Option" && args.len() == 1)
                    || (name == "Result" && !args.is_empty())
                    || (name == "Either" && args.len() == 2)
        );
        if inner == Ty::Unknown && !matches!(value_ty, Ty::Unknown) && !lifted {
            self.add_error(
                "invalid_extract_or",
                format!(
                    "'??' requires Option[T], Result[T, E], or Either[L, R], got '{}'",
                    value_ty.describe()
                ),
                span,
            );
            self.check_expr(fallback);
            return Ty::Unknown;
        }

        let fallback_ty = if inner == Ty::Unknown {
            self.check_expr(fallback)
        } else {
            self.check_expr_against(fallback, &inner)
        };
        self.require_assignable(
            &fallback_ty,
            &inner,
            fallback.span(),
            "invalid_extract_or_fallback",
            format!(
                "'??' fallback has type {} but extracted success value has type {}",
                self.diagnostic_type_phrase(&fallback_ty),
                self.diagnostic_type_phrase(&inner)
            ),
        );
        if lifted && inner == Ty::Unknown {
            materialize_type(&fallback_ty)
        } else {
            inner
        }
    }

    fn check_return_control_expr(&mut self, value: Option<&Expr>, span: crate::source::Span) -> Ty {
        if self.defer_depth > 0 {
            self.add_error(
                "invalid_defer_control_flow",
                "defer block cannot contain 'return'",
                span,
            );
        }
        if self.callable_depth == 0 {
            self.add_error(
                "invalid_return",
                "return used outside of a callable body",
                span,
            );
            value.map(|expr| self.check_expr(expr));
            return Ty::never();
        }
        let expected = self.current_return.clone();
        let actual = value
            .map(|expr| self.check_expr_against(expr, &expected))
            .unwrap_or_else(Ty::unit);
        if let Some(returns) = &mut self.inferred_returns {
            returns.push(actual.clone());
        }
        self.require_assignable(
            &actual,
            &expected,
            span,
            "invalid_return_type",
            format!(
                "return has type {} but enclosing callable expects {}",
                self.diagnostic_type_phrase(&actual),
                self.diagnostic_type_phrase(&expected)
            ),
        );
        Ty::never()
    }

    fn check_yield_stmt(&mut self, stmt: &crate::ast::YieldStmt) {
        if self.defer_depth > 0 {
            self.add_error(
                "invalid_defer_control_flow",
                "defer block cannot contain 'yield'",
                stmt.span,
            );
        }
        let frame = self
            .yield_frames
            .last()
            .filter(|frame| frame.loop_depth == self.loop_depth)
            .map(|frame| (frame.contextual, frame.item.clone()));
        let Some((contextual, expected_item)) = frame else {
            let message = if self.yield_frames.is_empty() {
                "yield is only valid inside a loop used as an expression, such as 'items = for item <- source { yield item }'"
            } else {
                "yield targets the innermost loop, and that loop is a statement; yield from the outer loop with 'yield ...inner' or make the inner loop an expression"
            };
            self.add_error("invalid_yield", message, stmt.span);
            self.check_expr(&stmt.value);
            return;
        };
        let item = if stmt.spread {
            let source_ty = match &expected_item {
                Some(item) => self.check_expr_against(&stmt.value, &Ty::list(item.clone())),
                None => self.check_expr(&stmt.value),
            };
            match self.known_iterable_item_type(&source_ty) {
                Some(item) => item,
                None => {
                    if !matches!(source_ty, Ty::Unknown) {
                        self.add_error(
                            "invalid_yield_spread",
                            format!(
                                "'yield ...' needs an iterable source, got '{}'",
                                source_ty.describe()
                            ),
                            stmt.value.span(),
                        );
                    }
                    Ty::Unknown
                }
            }
        } else {
            match &expected_item {
                Some(item) => self.check_expr_against(&stmt.value, item),
                None => self.check_expr(&stmt.value),
            }
        };
        let frame = self.yield_frames.last_mut().expect("checked yield frame");
        frame.saw_yield = true;
        if matches!(item, Ty::Unknown | Ty::Never) {
            return;
        }
        let Some(expected) = expected_item else {
            frame.item = Some(item.clone());
            frame.types.push(item);
            return;
        };
        let inferred_any = !contextual && expected.is_any() && !item.is_any();
        if !inferred_any && self.is_assignable(&item, &expected) {
            self.yield_frames.last_mut().unwrap().types.push(item);
            return;
        }
        if !contextual
            && let Some(interface) =
                self.common_yield_interface(&self.yield_frames.last().unwrap().types, &item)
        {
            let frame = self.yield_frames.last_mut().unwrap();
            frame.item = Some(interface);
            frame.types.push(item);
            return;
        }
        self.add_error(
            "invalid_yield_type",
            format!(
                "cannot yield {} in a loop collecting {}",
                self.diagnostic_type_phrase(&item),
                self.diagnostic_type_phrase(&expected)
            ),
            stmt.value.span(),
        );
    }

    fn common_yield_interface(&self, previous: &[Ty], item: &Ty) -> Option<Ty> {
        let mut pending = vec![(previous.first()?.clone(), Vec::<String>::new())];
        let mut visited = Vec::new();
        let mut candidates = Vec::new();
        while let Some((ty, mut path)) = pending.pop() {
            if ty.is_any() || visited.contains(&ty) {
                continue;
            }
            if let Ty::Named(name, _) | Ty::TypeParam(name) = &ty {
                if path.contains(name) {
                    continue;
                }
                path.push(name.clone());
            }
            visited.push(ty.clone());
            match &ty {
                Ty::TypeParam(name) => pending.extend(
                    self.type_param_bounds(name)
                        .into_iter()
                        .map(|bound| (bound, path.clone())),
                ),
                Ty::Named(name, args) => {
                    let Some(sig) = self.lookup_any_type(name) else {
                        continue;
                    };
                    let subst = sig
                        .type_params
                        .iter()
                        .cloned()
                        .zip(args.iter().cloned())
                        .collect();
                    pending.extend(
                        sig.with_bounds
                            .iter()
                            .map(|bound| (substitute_type(bound, &subst), path.clone())),
                    );
                    if sig.kind == TypeKind::Interface
                        && self.is_assignable(item, &ty)
                        && previous
                            .iter()
                            .all(|actual| self.is_assignable(actual, &ty))
                    {
                        candidates.push(ty);
                    }
                }
                _ => {}
            }
        }
        let mut best = candidates.iter().filter(|candidate| {
            candidates
                .iter()
                .all(|other| *candidate == other || self.is_assignable(candidate, other))
        });
        let selected = best.next()?;
        best.next().is_none().then(|| selected.clone())
    }

    fn check_break_control_expr(&mut self, span: crate::source::Span) -> Ty {
        if self.defer_depth > 0 {
            self.add_error(
                "invalid_defer_control_flow",
                "defer block cannot contain 'break'",
                span,
            );
        }
        if self.loop_depth == 0 {
            self.add_error("invalid_break", "break used outside of a loop", span);
        }
        Ty::never()
    }

    fn check_continue_control_expr(&mut self, span: crate::source::Span) -> Ty {
        if self.defer_depth > 0 {
            self.add_error(
                "invalid_defer_control_flow",
                "defer block cannot contain 'continue'",
                span,
            );
        }
        if self.loop_depth == 0 {
            self.add_error("invalid_continue", "continue used outside of a loop", span);
        }
        Ty::never()
    }

    fn extract_pattern_inner_type(&mut self, scrutinee: &Ty, span: crate::source::Span) -> Ty {
        let inner = self.unwrap_inner_type(scrutinee);
        if inner == Ty::Unknown {
            let message = if matches!(scrutinee, Ty::Unknown) {
                "'<-' pattern requires a known source type; add a type annotation or use an explicit pattern like 'Some(x)', 'Ok(x)', or 'Right(x)'".to_string()
            } else {
                format!(
                    "'<-' pattern requires Option[T], Result[T, E], or Either[L, R], got '{}'",
                    scrutinee.describe()
                )
            };
            self.add_error("invalid_extract_pattern", message, span);
        }
        inner
    }

    fn try_propagates_from(&self, source: &Ty, target: &Ty) -> bool {
        match (source, target) {
            (Ty::Unknown, _) | (_, Ty::Unknown) => true,
            (Ty::Named(source_name, source_args), Ty::Named(target_name, target_args))
                if source_name == "Option"
                    && target_name == "Option"
                    && source_args.len() == 1
                    && target_args.len() == 1 =>
            {
                true
            }
            (Ty::Named(source_name, source_args), Ty::Named(target_name, target_args))
                if source_name == "Result"
                    && target_name == "Result"
                    && !source_args.is_empty()
                    && !target_args.is_empty() =>
            {
                match (source_args.get(1), target_args.get(1)) {
                    (Some(source_error), Some(target_error)) => {
                        self.is_assignable(source_error, target_error)
                    }
                    _ => true,
                }
            }
            (Ty::Named(source_name, source_args), Ty::Named(target_name, target_args))
                if source_name == "Either"
                    && target_name == "Either"
                    && source_args.len() == 2
                    && target_args.len() == 2 =>
            {
                self.is_assignable(&source_args[0], &target_args[0])
            }
            _ => false,
        }
    }

    fn known_iterable_item_type(&self, ty: &Ty) -> Option<Ty> {
        self.known_iterable_item_type_inner(ty, &mut HashSet::new())
    }

    fn known_iterable_item_type_inner(&self, ty: &Ty, seen: &mut HashSet<String>) -> Option<Ty> {
        match ty {
            Ty::Named(name, args)
                if matches!(name.as_str(), "Iterable" | "Iterator") && args.len() == 1 =>
            {
                Some(args[0].clone())
            }
            Ty::Named(name, args) => {
                if !seen.insert(name.clone()) {
                    return None;
                }
                let sig = self.lookup_any_type(name)?;
                let subst = sig
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect::<HashMap<_, _>>();
                let item = sig.with_bounds.iter().find_map(|bound| {
                    let bound = substitute_type(bound, &subst);
                    self.known_iterable_item_type_inner(&bound, seen)
                });
                seen.remove(name);
                item
            }
            Ty::TypeParam(name) => self
                .type_param_bounds(name)
                .into_iter()
                .find_map(|bound| self.known_iterable_item_type_inner(&bound, seen)),
            _ => None,
        }
    }

    fn check_spread_only_collection_literal(
        &mut self,
        items: &[Expr],
        expected: &Ty,
    ) -> Option<Ty> {
        if items.is_empty() || !items.iter().all(|item| matches!(item, Expr::Spread { .. })) {
            return None;
        }

        let spread_types = items
            .iter()
            .filter_map(|item| match item {
                Expr::Spread { value, span, .. } => Some((self.check_expr(value), *span)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let expected_is_map = matches!(
            expected,
            Ty::Named(name, args) if name == "Map" && args.len() == 2
        );
        let expected_is_list = matches!(
            expected,
            Ty::Named(name, args) if name == "Vector" && args.len() == 1
        );
        let has_map = spread_types.iter().any(|(ty, _)| is_map_ty(ty));
        let has_known_non_map = spread_types
            .iter()
            .any(|(ty, _)| !matches!(ty, Ty::Unknown) && !is_map_ty(ty));

        if has_map && has_known_non_map {
            let span = spread_types
                .iter()
                .find(|(ty, _)| !matches!(ty, Ty::Unknown) && !is_map_ty(ty))
                .map(|(_, span)| *span)
                .unwrap_or_else(|| items[0].span());
            self.add_error(
                "mixed_collection_spreads",
                "cannot mix map spreads with vector or iterable spreads in the same bracket literal",
                span,
            );
            return Some(Ty::Unknown);
        }

        if has_map {
            if expected_is_list {
                self.add_error(
                    "invalid_vector_spread",
                    "cannot spread a map into a vector literal",
                    items[0].span(),
                );
                return Some(Ty::Unknown);
            }
            return Some(join_spread_map_types(
                expected,
                spread_types.into_iter().map(|part| part.0),
            ));
        }

        if expected_is_map && has_known_non_map {
            let (other, span) = spread_types
                .iter()
                .find(|(ty, _)| !matches!(ty, Ty::Unknown))
                .cloned()
                .unwrap_or((Ty::Unknown, items[0].span()));
            self.add_error(
                "invalid_map_spread",
                format!(
                    "cannot spread '{}' into a map literal; map spread requires a map value",
                    other.describe()
                ),
                span,
            );
            return Some(Ty::Unknown);
        }

        let mut item_ty = Ty::Unknown;
        for (item, (spread_ty, _)) in items.iter().zip(spread_types) {
            if let Some(current) = self.known_iterable_item_type(&spread_ty) {
                item_ty = join_types(&item_ty, &current);
            } else if !matches!(spread_ty, Ty::Unknown) {
                self.add_error(
                    "invalid_vector_spread",
                    format!(
                        "vector spread requires an iterable value, got '{}'",
                        spread_ty.describe()
                    ),
                    item.span(),
                );
            }
        }
        Some(Ty::list(item_ty))
    }

    fn index_result_type(&self, ty: &Ty) -> Ty {
        match ty {
            Ty::Named(name, args) if (name == "Vector" || name == "Array") && args.len() == 1 => {
                args[0].clone()
            }
            Ty::Named(name, args) if name == "Map" && args.len() == 2 => {
                Ty::option(args[1].clone())
            }
            Ty::Unknown => Ty::Unknown,
            _ => Ty::Unknown,
        }
    }

    fn field_sig_for_member(&self, receiver: &Ty, name: &str) -> Option<FieldSig> {
        let Ty::Named(type_name, args) = receiver else {
            return None;
        };
        let sig = self.lookup_any_type(type_name)?;
        let mut field = sig.fields.iter().find(|field| field.name == name)?.clone();
        let subst = sig
            .type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect();
        field.ty = substitute_type(&field.ty, &subst);
        Some(field)
    }

    fn can_access_member_visibility(
        &self,
        owner_name: &str,
        owner_module: &str,
        visibility: Visibility,
    ) -> bool {
        match visibility {
            Visibility::Default => true,
            Visibility::Internal => self.module.module_id == owner_module,
            Visibility::Private => {
                self.current_extension_target.is_none()
                    && self.current_owner.as_ref().is_some_and(|owner| {
                        owner.name == owner_name && owner.module_id == owner_module
                    })
            }
        }
    }

    fn declared_member_access(
        &self,
        sig: &TypeSig,
        name: &str,
        seen: &mut HashSet<String>,
    ) -> Option<(&'static str, Visibility, String, String)> {
        let key = format!("{}::{}", sig.module_id, sig.name);
        if !seen.insert(key) {
            return None;
        }
        if let Some(field) = sig.fields.iter().find(|field| field.name == name) {
            return Some((
                "field",
                field.visibility,
                sig.name.clone(),
                sig.module_id.clone(),
            ));
        }
        if let Some(methods) = sig.methods.get(name) {
            let visibility = methods
                .iter()
                .find(|method| {
                    self.can_access_member_visibility(&sig.name, &sig.module_id, method.visibility)
                })
                .or_else(|| methods.first())
                .map(|method| method.visibility)
                .unwrap_or(Visibility::Default);
            return Some((
                "method",
                visibility,
                sig.name.clone(),
                sig.module_id.clone(),
            ));
        }
        for bound in &sig.with_bounds {
            let Ty::Named(bound_name, _) = bound else {
                continue;
            };
            let Some(bound_sig) = self.lookup_any_type(bound_name) else {
                continue;
            };
            if let Some(access) = self.declared_member_access(&bound_sig, name, seen) {
                return Some(access);
            }
        }
        None
    }

    fn inaccessible_member(
        &self,
        receiver: &Ty,
        name: &str,
    ) -> Option<(&'static str, Visibility, String)> {
        let Ty::Named(type_name, _) = receiver else {
            return None;
        };
        let sig = self.lookup_any_type(type_name)?;
        let (kind, visibility, owner_name, owner_module) =
            self.declared_member_access(&sig, name, &mut HashSet::new())?;
        (!self.can_access_member_visibility(&owner_name, &owner_module, visibility))
            .then_some((kind, visibility, owner_name))
    }

    fn reject_inaccessible_member(
        &mut self,
        receiver: &Ty,
        name: &str,
        span: crate::source::Span,
    ) -> bool {
        let Some((kind, visibility, owner)) = self.inaccessible_member(receiver, name) else {
            return false;
        };
        let scope = match visibility {
            Visibility::Internal => "declaring module",
            Visibility::Private => "declaring type",
            Visibility::Default => return false,
        };
        self.add_error(
            "inaccessible_member",
            format!(
                "cannot access {visibility_name} {kind} '{name}' on '{owner}'; it is accessible only from the {scope}",
                visibility_name = visibility_label(visibility),
            ),
            span,
        );
        true
    }

    fn reject_inaccessible_static_member(
        &mut self,
        receiver: &Expr,
        name: &str,
        span: crate::source::Span,
    ) -> bool {
        let Expr::Identifier {
            name: type_name, ..
        } = receiver
        else {
            return false;
        };
        let Some(sig) = self.lookup_any_object(type_name) else {
            return false;
        };
        self.reject_inaccessible_member(&Ty::Named(sig.name, Vec::new()), name, span)
    }

    fn extension_this_private_field(&self, receiver: &Expr, receiver_ty: &Ty, name: &str) -> bool {
        if !matches!(receiver, Expr::Identifier { name: receiver_name, .. } if receiver_name == "this")
        {
            return false;
        }
        let Some(target_name) = &self.current_extension_target else {
            return false;
        };
        let Ty::Named(receiver_name, _) = receiver_ty else {
            return false;
        };
        if receiver_name != target_name {
            return false;
        }
        self.field_sig_for_member(receiver_ty, name)
            .is_some_and(|field| field.visibility == Visibility::Private)
    }

    fn extension_this_private_method(&self, receiver: &Expr, receiver_ty: &Ty, name: &str) -> bool {
        if !matches!(receiver, Expr::Identifier { name: receiver_name, .. } if receiver_name == "this")
        {
            return false;
        }
        let Some(target_name) = &self.current_extension_target else {
            return false;
        };
        let Ty::Named(receiver_name, _) = receiver_ty else {
            return false;
        };
        if receiver_name != target_name {
            return false;
        }
        self.lookup_any_type(receiver_name).is_some_and(|sig| {
            sig.methods.get(name).is_some_and(|methods| {
                methods
                    .iter()
                    .any(|method| method.visibility == Visibility::Private)
            })
        })
    }

    fn check_extension_private_method_call(
        &mut self,
        callee: &Expr,
        args: &[crate::ast::CallArg],
    ) -> bool {
        let Expr::Member {
            receiver,
            name,
            span,
        } = callee
        else {
            return false;
        };
        if self.current_extension_target.is_none() {
            return false;
        }
        let receiver_ty = self.check_expr(receiver);
        if !self.extension_this_private_method(receiver, &receiver_ty, name) {
            return false;
        }
        self.add_extension_private_access_error("method", name, *span);
        for arg in args {
            self.check_expr(&arg.value);
        }
        true
    }

    fn add_extension_private_access_error(
        &mut self,
        member_kind: &str,
        member_name: &str,
        span: crate::source::Span,
    ) {
        let target_name = self
            .current_extension_target
            .as_deref()
            .unwrap_or("extended type");
        self.add_error(
            "invalid_extension_access",
            format!(
                "extension method cannot access private {member_kind} '{member_name}'; extension methods can access only visible members of '{target_name}'"
            ),
            span,
        );
    }

    fn can_initialize_field_in_constructor(
        &self,
        receiver: &Expr,
        receiver_ty: &Ty,
        field_name: &str,
    ) -> bool {
        if self.current_method.as_deref() != Some("new") {
            return false;
        }
        let Some(owner) = &self.current_owner else {
            return false;
        };
        let Expr::Identifier { name, .. } = receiver else {
            return false;
        };
        if name != "this" {
            return false;
        }
        let Ty::Named(receiver_name, _) = receiver_ty else {
            return false;
        };
        if receiver_name != &owner.name {
            return false;
        }
        owner.fields.iter().any(|field| field.name == field_name)
    }

    fn member_type(&self, receiver: &Ty, name: &str) -> Option<Ty> {
        if name == "equals"
            && !matches!(receiver, Ty::Unknown)
            && !self.is_equality_type(receiver, &mut HashSet::new())
        {
            return None;
        }
        if name == "hash" && self.is_hashable_type(receiver, &mut HashSet::new()) {
            return Some(Ty::Function(Vec::new(), Box::new(Ty::int())));
        }
        match receiver {
            Ty::Named(type_name, args) => {
                if let Some((owner_name, case_name)) = enum_case_view_parts(type_name) {
                    let owner = self.lookup_any_type(owner_name)?;
                    let subst = owner
                        .type_params
                        .iter()
                        .cloned()
                        .zip(args.iter().cloned())
                        .collect::<HashMap<_, _>>();
                    if let Some(field) = owner
                        .enum_cases
                        .get(case_name)
                        .and_then(|case| case.params.iter().find(|field| field.name == name))
                    {
                        return Some(substitute_type(&field.ty, &subst));
                    }
                    if let Some(first) = self
                        .enum_case_method_sigs(&owner, case_name, name)
                        .and_then(|methods| methods.into_iter().next())
                    {
                        return Some(if first.getter {
                            substitute_type(&first.ret, &subst)
                        } else {
                            Ty::Function(
                                first
                                    .params
                                    .iter()
                                    .map(|param| substitute_type(&param.ty, &subst))
                                    .collect(),
                                Box::new(substitute_type(&first.ret, &subst)),
                            )
                        });
                    }
                    return self
                        .member_type(&Ty::Named(owner_name.to_string(), args.clone()), name);
                }
                let Some(sig) = self.lookup_any_type(type_name) else {
                    let extension_methods =
                        self.extension_method_sigs_for_named_type(type_name, args, name);
                    if let Some(first) = extension_methods.first() {
                        return Some(if first.getter {
                            first.ret.clone()
                        } else {
                            Ty::Function(
                                first.params.iter().map(|param| param.ty.clone()).collect(),
                                Box::new(first.ret.clone()),
                            )
                        });
                    }
                    return universal_member_type(name);
                };
                let subst = sig
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect::<HashMap<_, _>>();
                if let Some(case) = sig.enum_cases.get(name) {
                    return Some(enum_case_constructed_type(
                        name,
                        substitute_type(&case.result, &subst),
                    ));
                }
                if let Some(field) = sig.fields.iter().find(|field| field.name == name) {
                    return Some(substitute_type(&field.ty, &subst));
                }
                if let Some(methods) = self.method_sigs_for_type(&sig, name) {
                    let first = methods.first()?;
                    return Some(if first.getter {
                        substitute_type(&first.ret, &subst)
                    } else {
                        Ty::Function(
                            first
                                .params
                                .iter()
                                .map(|param| substitute_type(&param.ty, &subst))
                                .collect(),
                            Box::new(substitute_type(&first.ret, &subst)),
                        )
                    });
                }
                let extension_methods =
                    self.extension_method_sigs_for_named_type(type_name, args, name);
                if let Some(first) = extension_methods.first() {
                    return Some(if first.getter {
                        first.ret.clone()
                    } else {
                        Ty::Function(
                            first.params.iter().map(|param| param.ty.clone()).collect(),
                            Box::new(first.ret.clone()),
                        )
                    });
                }
                universal_member_type(name)
            }
            Ty::Record(fields) => fields
                .iter()
                .find(|(field_name, _)| field_name == name)
                .map(|(_, ty)| ty.clone())
                .or_else(|| universal_member_type(name)),
            Ty::TypeParam(param) => self
                .type_param_method_sigs(param, name)
                .first()
                .map(|method| {
                    if method.getter {
                        method.ret.clone()
                    } else {
                        Ty::Function(
                            method.params.iter().map(|param| param.ty.clone()).collect(),
                            Box::new(method.ret.clone()),
                        )
                    }
                })
                .or_else(|| universal_member_type(name)),
            Ty::Unknown => Some(Ty::Unknown),
            _ => universal_member_type(name),
        }
    }

    fn can_access_constructor(&self, owner: &TypeSig, visibility: Visibility) -> bool {
        self.can_access_member_visibility(&owner.name, &owner.module_id, visibility)
    }

    fn can_access_field(&self, owner: &TypeSig, field: &FieldSig) -> bool {
        self.can_access_member_visibility(&owner.name, &owner.module_id, field.visibility)
    }

    fn member_method_sigs(&self, receiver: &Ty, name: &str) -> Option<Vec<FunctionSig>> {
        if name == "equals"
            && !matches!(receiver, Ty::Unknown)
            && !self.is_equality_type(receiver, &mut HashSet::new())
        {
            return None;
        }
        if name == "hash" && self.is_hashable_type(receiver, &mut HashSet::new()) {
            return Some(vec![hash_method_sig()]);
        }
        match receiver {
            Ty::Named(type_name, args) => {
                if let Some((owner_name, case_name)) = enum_case_view_parts(type_name) {
                    // A narrowed alternative sees its own methods first, then
                    // everything the union offers.
                    if let Some(owner) = self.lookup_any_type(owner_name)
                        && let Some(methods) = self.enum_case_method_sigs(&owner, case_name, name)
                    {
                        let subst = owner
                            .type_params
                            .iter()
                            .cloned()
                            .zip(args.iter().cloned())
                            .collect::<HashMap<_, _>>();
                        let methods = methods
                            .into_iter()
                            .filter(|method| !method.getter)
                            .map(|method| instantiate_function_sig(method, &subst))
                            .collect::<Vec<_>>();
                        if !methods.is_empty() {
                            return Some(methods);
                        }
                    }
                    return self.member_method_sigs(
                        &Ty::Named(owner_name.to_string(), args.clone()),
                        name,
                    );
                }
                let Some(sig) = self.lookup_any_type(type_name) else {
                    let extension_methods =
                        self.extension_method_sigs_for_named_type(type_name, args, name);
                    let extension_methods = extension_methods
                        .into_iter()
                        .filter(|method| !method.getter)
                        .collect::<Vec<_>>();
                    if extension_methods.is_empty() {
                        return universal_method_sigs(name);
                    }
                    return Some(extension_methods);
                };
                let Some(methods) = self.method_sigs_for_type(&sig, name) else {
                    let extension_methods =
                        self.extension_method_sigs_for_named_type(type_name, args, name);
                    let extension_methods = extension_methods
                        .into_iter()
                        .filter(|method| !method.getter)
                        .collect::<Vec<_>>();
                    if extension_methods.is_empty() {
                        return universal_method_sigs(name);
                    }
                    return Some(extension_methods);
                };
                let subst = sig
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect::<HashMap<_, _>>();
                let methods = methods
                    .into_iter()
                    .filter(|method| !method.getter)
                    .map(|method| FunctionSig {
                        type_params: method.type_params,
                        reified_type_params: method.reified_type_params,
                        generic_conditions: method
                            .generic_conditions
                            .into_iter()
                            .map(|condition| substitute_generic_condition(&condition, &subst))
                            .collect(),
                        params: method
                            .params
                            .into_iter()
                            .map(|param| ParamSig {
                                name: param.name,
                                ty: substitute_type(&param.ty, &subst),
                                variadic: param.variadic,
                                has_initializer: param.has_initializer,
                            })
                            .collect(),
                        ret: substitute_type(&method.ret, &subst),
                        visibility: method.visibility,
                        has_body: method.has_body,
                        getter: method.getter,
                    })
                    .collect::<Vec<_>>();
                if methods.is_empty() {
                    let extension_methods = self
                        .extension_method_sigs_for_named_type(type_name, args, name)
                        .into_iter()
                        .filter(|method| !method.getter)
                        .collect::<Vec<_>>();
                    if extension_methods.is_empty() {
                        universal_method_sigs(name)
                    } else {
                        Some(extension_methods)
                    }
                } else {
                    Some(methods)
                }
            }
            Ty::Unknown => universal_method_sigs(name),
            Ty::TypeParam(param) => {
                let methods = self
                    .type_param_method_sigs(param, name)
                    .into_iter()
                    .filter(|method| !method.getter)
                    .collect::<Vec<_>>();
                if methods.is_empty() {
                    universal_method_sigs(name)
                } else {
                    Some(methods)
                }
            }
            _ => universal_method_sigs(name),
        }
    }

    fn member_getter_sig(&self, receiver: &Ty, name: &str) -> Option<FunctionSig> {
        match receiver {
            Ty::Named(type_name, args) => {
                if let Some((owner_name, case_name)) = enum_case_view_parts(type_name) {
                    if let Some(owner) = self.lookup_any_type(owner_name) {
                        let case_has_field = owner
                            .enum_cases
                            .get(case_name)
                            .is_some_and(|case| case.params.iter().any(|field| field.name == name));
                        if case_has_field {
                            return None;
                        }
                        if let Some(getter) = self
                            .enum_case_method_sigs(&owner, case_name, name)
                            .and_then(|methods| methods.into_iter().find(|method| method.getter))
                        {
                            let subst = owner
                                .type_params
                                .iter()
                                .cloned()
                                .zip(args.iter().cloned())
                                .collect::<HashMap<_, _>>();
                            return Some(instantiate_function_sig(getter, &subst));
                        }
                    }
                    return self
                        .member_getter_sig(&Ty::Named(owner_name.to_string(), args.clone()), name);
                }
                if let Some(sig) = self.lookup_any_type(type_name) {
                    if sig.fields.iter().any(|field| field.name == name) {
                        return None;
                    }
                    let subst = sig
                        .type_params
                        .iter()
                        .cloned()
                        .zip(args.iter().cloned())
                        .collect::<HashMap<_, _>>();
                    if let Some(getter) = self
                        .method_sigs_for_type(&sig, name)
                        .and_then(|methods| methods.into_iter().find(|method| method.getter))
                    {
                        return Some(instantiate_function_sig(getter, &subst));
                    }
                }
                self.extension_method_sigs_for_named_type(type_name, args, name)
                    .into_iter()
                    .find(|method| method.getter)
            }
            Ty::TypeParam(param) => self
                .type_param_method_sigs(param, name)
                .into_iter()
                .find(|method| method.getter),
            _ => None,
        }
    }

    fn type_param_method_sigs(&self, param: &str, name: &str) -> Vec<FunctionSig> {
        self.type_param_bounds(param)
            .into_iter()
            .flat_map(|bound| self.method_sigs_for_generic_bound(&bound, name))
            .collect()
    }

    fn method_sigs_for_generic_bound(&self, bound: &Ty, name: &str) -> Vec<FunctionSig> {
        let Ty::Named(bound_name, args) = bound else {
            return Vec::new();
        };
        let Some(sig) = self.lookup_any_type(bound_name) else {
            return Vec::new();
        };
        let Some(methods) = self.method_sigs_for_type(&sig, name) else {
            return Vec::new();
        };
        let subst = sig
            .type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect::<HashMap<_, _>>();
        methods
            .into_iter()
            .map(|method| instantiate_function_sig(method, &subst))
            .collect()
    }

    fn extension_method_sigs_for_named_type(
        &self,
        type_name: &str,
        args: &[Ty],
        name: &str,
    ) -> Vec<FunctionSig> {
        let subst = self
            .lookup_any_type(type_name)
            .map(|sig| {
                sig.type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect::<HashMap<_, _>>()
            })
            .unwrap_or_default();
        self.world
            .extension_method_sigs(self.module, type_name, name)
            .into_iter()
            .map(|method| FunctionSig {
                type_params: method.type_params,
                reified_type_params: method.reified_type_params,
                generic_conditions: method
                    .generic_conditions
                    .into_iter()
                    .map(|condition| substitute_generic_condition(&condition, &subst))
                    .collect(),
                params: method
                    .params
                    .into_iter()
                    .map(|param| ParamSig {
                        name: param.name,
                        ty: substitute_type(&param.ty, &subst),
                        variadic: param.variadic,
                        has_initializer: param.has_initializer,
                    })
                    .collect(),
                ret: substitute_type(&method.ret, &subst),
                visibility: method.visibility,
                has_body: method.has_body,
                getter: method.getter,
            })
            .collect()
    }

    fn method_sigs_for_type(&self, sig: &TypeSig, name: &str) -> Option<Vec<FunctionSig>> {
        let mut seen = HashSet::new();
        self.method_sigs_for_type_inner(sig, name, &mut seen)
    }

    /// Methods and getters one declared-union alternative declares for itself,
    /// filtered by what the current scope may see.
    fn enum_case_method_sigs(
        &self,
        owner: &TypeSig,
        case_name: &str,
        name: &str,
    ) -> Option<Vec<FunctionSig>> {
        let methods = owner.enum_cases.get(case_name)?.methods.get(name)?;
        let view_name = enum_case_view_name(&owner.name, case_name);
        Some(
            methods
                .iter()
                .filter(|method| {
                    self.can_access_member_visibility(
                        &view_name,
                        &owner.module_id,
                        method.visibility,
                    )
                })
                .cloned()
                .collect(),
        )
    }

    /// The signature an alternative's own methods are checked against: `this`
    /// is the narrowed alternative, its fields are the alternative's fields,
    /// and the union's type parameters stay in scope.
    fn enum_case_owner_sig(&self, owner: &TypeSig, case: &EnumCaseDecl) -> Option<TypeSig> {
        let case_sig = owner.enum_cases.get(&case.name)?;
        Some(TypeSig {
            kind: case.kind,
            name: enum_case_view_name(&owner.name, &case.name),
            module_id: owner.module_id.clone(),
            type_params: owner.type_params.clone(),
            generic_conditions: owner.generic_conditions.clone(),
            with_bounds: Vec::new(),
            fields: case_sig.params.clone(),
            methods: case_sig.methods.clone(),
            enum_cases: HashMap::new(),
            unpack: None,
        })
    }

    fn method_sigs_for_type_inner(
        &self,
        sig: &TypeSig,
        name: &str,
        seen: &mut HashSet<String>,
    ) -> Option<Vec<FunctionSig>> {
        if !seen.insert(sig.name.clone()) {
            return None;
        }
        if let Some(methods) = sig.methods.get(name) {
            return Some(
                methods
                    .iter()
                    .filter(|method| {
                        self.can_access_member_visibility(
                            &sig.name,
                            &sig.module_id,
                            method.visibility,
                        )
                    })
                    .cloned()
                    .collect(),
            );
        }
        for bound in &sig.with_bounds {
            let Ty::Named(bound_name, bound_args) = bound else {
                continue;
            };
            let Some(bound_sig) = self.lookup_any_type(bound_name) else {
                continue;
            };
            if let Some(methods) = self.method_sigs_for_type_inner(&bound_sig, name, seen) {
                let subst = bound_sig
                    .type_params
                    .iter()
                    .cloned()
                    .zip(bound_args.iter().cloned())
                    .collect();
                return Some(
                    methods
                        .into_iter()
                        .map(|method| instantiate_function_sig(method, &subst))
                        .collect(),
                );
            }
        }
        None
    }

    fn module_member_value_type(&self, expr: &Expr) -> Option<Ty> {
        let (alias, member) = module_alias_and_member(expr)?;
        let module = self.world.lookup_module_alias(self.module, &alias)?;
        if let Some(functions) = module.functions.get(&member) {
            let sig = functions.first()?;
            return Some(Ty::Function(
                sig.params.iter().map(|param| param.ty.clone()).collect(),
                Box::new(sig.ret.clone()),
            ));
        }
        if let Some(globals) = self.world.checked_globals.get(&module.path) {
            if let Some(value) = globals.get(&member) {
                return Some(value.ty.clone());
            }
        }
        if let Some(sig) = module.types.get(&member) {
            return Some(Ty::Named(
                sig.name.clone(),
                sig.type_params
                    .iter()
                    .map(|param| Ty::TypeParam(param.clone()))
                    .collect(),
            ));
        }
        if let Some(sig) = module.objects.get(&member) {
            return Some(Ty::Named(
                sig.name.clone(),
                sig.type_params
                    .iter()
                    .map(|param| Ty::TypeParam(param.clone()))
                    .collect(),
            ));
        }
        None
    }

    fn module_member_functions(&self, expr: &Expr) -> Option<Vec<FunctionSig>> {
        let (alias, member) = module_alias_and_member(expr)?;
        let module = self.world.lookup_module_alias(self.module, &alias)?;
        module.functions.get(&member).cloned()
    }

    fn lookup_value(&self, name: &str) -> Option<ValueInfo> {
        self.lookup_scoped_value(name)
            .or_else(|| self.lookup_global_value(name))
    }

    fn lookup_scoped_value(&self, name: &str) -> Option<ValueInfo> {
        for scope in self.scopes.iter().rev() {
            if let Some(value) = scope.get(name) {
                return Some(value.clone());
            }
        }
        None
    }

    fn lookup_global_value(&self, name: &str) -> Option<ValueInfo> {
        self.globals
            .get(name)
            .cloned()
            .or_else(|| self.world.lookup_imported_global(self.module, name))
    }

    fn lookup_implicit_field(&self, name: &str) -> Option<FieldSig> {
        let owner = self.current_owner.as_ref()?;
        owner
            .fields
            .iter()
            .find(|field| field.name == name && self.can_access_field(owner, field))
            .cloned()
    }

    fn lookup_implicit_getter(&self, name: &str) -> Option<FunctionSig> {
        if self.lookup_scoped_value(name).is_some()
            || self.lookup_implicit_field(name).is_some()
            || self.lookup_global_value(name).is_some()
        {
            return None;
        }
        let owner = self.current_owner.as_ref()?;
        self.method_sigs_for_type(owner, name)?
            .into_iter()
            .find(|method| method.getter)
    }

    fn undefined_value_message(&self, name: &str) -> String {
        if self
            .current_owner
            .as_ref()
            .is_some_and(|owner| owner.fields.iter().any(|field| field.name == name))
        {
            format!(
                "undefined name '{}'; if you meant the field, write 'this.{}'",
                name, name
            )
        } else {
            format!("undefined name '{}'", name)
        }
    }

    fn unknown_member_message(&self, receiver: &Expr, receiver_ty: &Ty, name: &str) -> String {
        if let Some((alias, member)) = crate::mixins::aliases::member_selector(name) {
            return format!("mixin alias '{alias}' has no method or getter '{member}'");
        }
        if let Ty::Function(_, _) = receiver_ty {
            if let Expr::Member {
                receiver: method_receiver,
                name: method_name,
                ..
            } = receiver
            {
                let access = self
                    .describe_member_path(receiver)
                    .unwrap_or_else(|| format!("<expr>.{method_name}"));
                let base_ty = self.probe_expr_type(method_receiver);
                if !matches!(base_ty, Ty::Unknown) {
                    return format!(
                        "cannot access member '{}' on method '{}'; '{}' on type '{}' is a method value of type '{}', not an instance",
                        name,
                        method_name,
                        access,
                        base_ty.describe(),
                        receiver_ty.describe(),
                    );
                }
                return format!(
                    "cannot access member '{}' on method '{}'; '{}' is a method value of type '{}', not an instance",
                    name,
                    method_name,
                    access,
                    receiver_ty.describe(),
                );
            }
            return format!(
                "cannot access member '{}' on function value of type '{}'",
                name,
                receiver_ty.describe(),
            );
        }

        if is_lifted_ty(receiver_ty) {
            return format!(
                "cannot access member '{}' directly on lifted value '{}'; use map or flatMap explicitly",
                name,
                receiver_ty.describe()
            );
        }

        format!(
            "type '{}' has no field or method '{}'",
            receiver_ty.describe(),
            name
        )
    }

    fn describe_member_path(&self, expr: &Expr) -> Option<String> {
        match expr {
            Expr::Identifier { name, .. } => Some(name.clone()),
            Expr::Member { receiver, name, .. } => {
                Some(format!("{}.{}", self.describe_member_path(receiver)?, name))
            }
            _ => None,
        }
    }

    fn check_typeof_type_ref(&mut self, ty_ref: &TypeRef, represented: &Ty) {
        if let Ty::Named(name, _) = represented
            && self
                .lookup_any_type(name)
                .is_some_and(|sig| sig.kind == TypeKind::Mixin)
        {
            self.add_error(
                "mixin_not_a_type",
                "mixins have no runtime type metadata",
                ty_ref.span(),
            );
            return;
        }
    }

    fn choose_overload_with_locals<'b>(
        &self,
        overloads: &'b [FunctionSig],
        args: &[crate::ast::CallArg],
        locals: &HashMap<String, Ty>,
    ) -> Option<&'b FunctionSig> {
        let candidates = self.best_overload_candidates_with_locals(overloads, args, locals);
        (candidates.len() == 1).then(|| candidates[0])
    }

    fn best_overload_candidates<'b>(
        &self,
        overloads: &'b [FunctionSig],
        args: &[crate::ast::CallArg],
    ) -> Vec<&'b FunctionSig> {
        self.best_overload_candidates_with_locals(overloads, args, &HashMap::new())
    }

    fn best_overload_candidates_with_locals<'b>(
        &self,
        overloads: &'b [FunctionSig],
        args: &[crate::ast::CallArg],
        locals: &HashMap<String, Ty>,
    ) -> Vec<&'b FunctionSig> {
        let arg_types = args
            .iter()
            .map(|arg| self.probe_expr_type_with_locals(call_arg_value_expr(arg), locals))
            .collect::<Vec<_>>();
        let ranked = overloads
            .iter()
            .filter_map(|sig| {
                let arrangement = arrange_param_args(&sig.params, args);
                if arrangement.overflow > 0 || arrangement.missing_required > 0 {
                    return None;
                }
                let mut score = 0usize;
                for (index, param) in sig.params.iter().enumerate() {
                    for arg in arrangement
                        .slots
                        .get(index)
                        .map(Vec::as_slice)
                        .unwrap_or(&[])
                    {
                        let arg_index = args
                            .iter()
                            .position(|candidate| std::ptr::eq(candidate, *arg))
                            .unwrap_or(0);
                        let actual = &arg_types[arg_index];
                        let expected = call_arg_expected_ty_for_arg(param.variadic, &param.ty, arg);
                        if empty_collection_literal_span(&arg.value).is_some() {
                            if is_list_or_map_ty(&expected) {
                                score += 2;
                                continue;
                            }
                            return None;
                        }
                        if !matches!(actual, Ty::Unknown) {
                            if self.arg_matches_expected(arg, actual, &expected) {
                                score += if actual == &expected { 3 } else { 2 };
                            } else if type_contains_type_param(&expected) {
                                score += 1;
                            } else {
                                return None;
                            }
                        }
                        if arg.name.as_deref() == Some(param.name.as_str()) {
                            score += 1;
                        }
                    }
                }
                if !sig.params.iter().any(|param| param.variadic) {
                    score += 1;
                }
                Some((score, sig))
            })
            .collect::<Vec<_>>();
        let Some(best_score) = ranked.iter().map(|(score, _)| *score).max() else {
            return Vec::new();
        };
        let best = ranked
            .into_iter()
            .filter_map(|(score, sig)| (score == best_score).then_some(sig))
            .collect::<Vec<_>>();
        self.collapse_external_signature_duplicates(best)
    }

    fn collapse_external_signature_duplicates<'b>(
        &self,
        candidates: Vec<&'b FunctionSig>,
    ) -> Vec<&'b FunctionSig> {
        let mut collapsed: Vec<&'b FunctionSig> = Vec::new();
        for candidate in candidates {
            let Some(index) = collapsed.iter().position(|existing| {
                !existing.has_body
                    && !candidate.has_body
                    && existing.type_params == candidate.type_params
                    && existing.generic_conditions.is_empty()
                    && candidate.generic_conditions.is_empty()
                    && overload_inputs_are_equivalent(existing, candidate)
            }) else {
                collapsed.push(candidate);
                continue;
            };

            let existing = collapsed[index];
            if candidate.ret == existing.ret {
                continue;
            }
            let candidate_is_narrower = self.is_assignable(&candidate.ret, &existing.ret);
            let existing_is_narrower = self.is_assignable(&existing.ret, &candidate.ret);
            if candidate_is_narrower && !existing_is_narrower {
                collapsed[index] = candidate;
            } else if !existing_is_narrower {
                // Equal inputs with unrelated returns are genuinely ambiguous.
                collapsed.push(candidate);
            }
        }
        collapsed
    }

    fn closest_overload<'b>(
        &self,
        overloads: &'b [FunctionSig],
        args: &[crate::ast::CallArg],
    ) -> Option<&'b FunctionSig> {
        overloads.iter().min_by_key(|sig| {
            let arrangement = arrange_param_args(&sig.params, args);
            arrangement.overflow + arrangement.missing_required
        })
    }

    fn arg_matches_expected(&self, arg: &crate::ast::CallArg, actual: &Ty, expected: &Ty) -> bool {
        if self.is_assignable(actual, expected) {
            return true;
        }
        let Some(Expr::RecordLiteral { fields, values, .. }) =
            contextual_construction_expr(&arg.value)
        else {
            return false;
        };
        let (Some(target_fields), Some(actual_fields)) = (
            self.shape_target_fields(expected),
            self.structural_fields_for_type(actual),
        ) else {
            return false;
        };
        // Overload probes must distinguish constructing from fields from assigning
        // an existing wider value. Full checking still validates the chosen target.
        values.is_empty()
            && fields
                .iter()
                .filter_map(|field| field.name.as_ref())
                .all(|name| target_fields.iter().any(|field| &field.name == name))
            && target_fields.iter().all(|target| {
                actual_fields
                    .iter()
                    .find(|(name, _)| name == &target.name)
                    .map(|(_, actual)| self.is_assignable(actual, &target.ty))
                    .unwrap_or(target.has_initializer)
            })
    }

    fn probe_expr_type(&self, expr: &Expr) -> Ty {
        self.probe_expr_type_with_locals(expr, &HashMap::new())
    }

    fn probe_expr_type_with_locals(&self, expr: &Expr, locals: &HashMap<String, Ty>) -> Ty {
        match expr {
            Expr::ExprList { .. } => Ty::Unknown,
            Expr::Identifier { name, .. } => self
                .probe_local_type(locals, name)
                .or_else(|| self.lookup_scoped_value(name).map(|value| value.ty))
                .or_else(|| self.lookup_implicit_field(name).map(|field| field.ty))
                .or_else(|| self.lookup_implicit_getter(name).map(|getter| getter.ret))
                .or_else(|| self.lookup_global_value(name).map(|value| value.ty))
                .or_else(|| self.lookup_function_type(name))
                .or_else(|| self.lookup_named_constructor_type(name))
                .unwrap_or(Ty::Unknown),
            Expr::Integer { .. } => Ty::int(),
            Expr::Float { .. } => Ty::float(),
            Expr::Decimal { .. } => Ty::named("Decimal"),
            Expr::String { .. } => Ty::str(),
            Expr::Bool { .. } => Ty::bool(),
            Expr::Unit { .. } => Ty::unit(),
            Expr::Spread { value, .. } => self.probe_expr_type_with_locals(value, locals),
            Expr::ListLiteral { items, .. } => {
                if items.is_empty() {
                    return Ty::Unknown;
                }
                if items.iter().all(|item| {
                    matches!(
                        item,
                        Expr::Binary {
                            op: BinaryOp::Colon,
                            ..
                        }
                    )
                }) {
                    let mut keys = Vec::new();
                    let mut values = Vec::new();
                    for item in items {
                        let Expr::Binary { left, right, .. } = item else {
                            unreachable!();
                        };
                        keys.push(self.probe_expr_type_with_locals(left, locals));
                        values.push(self.probe_expr_type_with_locals(right, locals));
                    }
                    return Ty::Named(
                        "Map".to_string(),
                        vec![join_many_types(&keys), join_many_types(&values)],
                    );
                }
                if items.iter().any(|item| {
                    matches!(
                        item,
                        Expr::Binary {
                            op: BinaryOp::Colon,
                            ..
                        }
                    )
                }) {
                    return Ty::Unknown;
                }
                let item_types = items
                    .iter()
                    .map(|item| match item {
                        Expr::Spread { value, .. } => {
                            let spread = self.probe_expr_type_with_locals(value, locals);
                            self.known_iterable_item_type(&spread)
                                .unwrap_or(Ty::Unknown)
                        }
                        _ => self.probe_expr_type_with_locals(item, locals),
                    })
                    .collect::<Vec<_>>();
                Ty::list(join_many_types(&item_types))
            }
            Expr::RecordLiteral { fields, .. } => {
                let explicit_names = fields
                    .iter()
                    .filter_map(|field| field.name.as_ref())
                    .collect::<HashSet<_>>();
                let mut out = Vec::new();
                for field in fields {
                    if let Some(name) = &field.name {
                        let ty = field
                            .ty
                            .as_ref()
                            .map(|ty| self.ty_from_type_ref(ty))
                            .unwrap_or_else(|| {
                                self.probe_expr_type_with_locals(&field.value, locals)
                            });
                        upsert_shape_field(&mut out, name.clone(), ty);
                    } else if let Some(spread_fields) = self.structural_fields_for_type(
                        &self.probe_expr_type_with_locals(&field.value, locals),
                    ) {
                        for (name, ty) in spread_fields {
                            if !explicit_names.contains(&name) {
                                upsert_shape_field(&mut out, name, ty);
                            }
                        }
                    }
                }
                Ty::Record(out)
            }
            Expr::Member { receiver, name, .. } => {
                if let Some(ty) = self.module_member_value_type(expr) {
                    return ty;
                }
                if let Some(ty) = self.static_member_value_type(receiver, name, &Ty::Unknown) {
                    return ty;
                }
                let receiver_ty = self.probe_expr_type_with_locals(receiver, locals);
                if name == "runtimeType" {
                    return Ty::value_runtime_type(receiver_ty);
                }
                if name == "referenceId" {
                    return self
                        .supports_reference_id(&receiver_ty)
                        .then(|| Ty::named("ReferenceId"))
                        .unwrap_or(Ty::Unknown);
                }
                self.member_type(&receiver_ty, name).unwrap_or(Ty::Unknown)
            }
            Expr::Index { receiver, .. } => {
                let receiver_ty = self.probe_expr_type_with_locals(receiver, locals);
                self.index_result_type(&receiver_ty)
            }
            Expr::Call {
                callee,
                args,
                uses_brace_syntax,
                ..
            } => {
                if let Some(ty) = self.probe_named_constructor_result_type(callee) {
                    return ty;
                }
                let normalized_args =
                    self.normalize_trailing_brace_call_args(callee, args, *uses_brace_syntax);
                let normalized_args = self.expand_shape_call_arguments(&normalized_args);
                self.callable_signature_for_args_probe_with_locals(
                    callee,
                    &normalized_args,
                    *uses_brace_syntax,
                    locals,
                )
                .map(|(_, ret)| ret)
                .unwrap_or(Ty::Unknown)
            }
            Expr::ContextualNew { .. } | Expr::AnonymousObject { .. } => Ty::Unknown,
            Expr::Try { value, .. } => {
                self.unwrap_inner_type(&self.probe_expr_type_with_locals(value, locals))
            }
            Expr::ExtractOr {
                value, fallback, ..
            } => {
                let value =
                    self.unwrap_inner_type(&self.probe_expr_type_with_locals(value, locals));
                let fallback = self.probe_expr_type_with_locals(fallback, locals);
                join_types(&value, &fallback)
            }
            Expr::Unary { op, expr, .. } => {
                let inner = self.probe_expr_type_with_locals(expr, locals);
                match op {
                    crate::ast::UnaryOp::Neg if inner.is_numeric() => inner,
                    crate::ast::UnaryOp::Not => Ty::bool(),
                    crate::ast::UnaryOp::OptionWrap => Ty::option(inner),
                    crate::ast::UnaryOp::UnsafeExtract => self.unwrap_inner_type(&inner),
                    crate::ast::UnaryOp::Neg => Ty::Unknown,
                }
            }
            Expr::Binary {
                left, op, right, ..
            } => {
                let left = self.probe_expr_type_with_locals(left, locals);
                let right = self.probe_expr_type_with_locals(right, locals);
                self.probe_binary_expr_type(&left, *op, &right)
            }
            Expr::Is { .. } => Ty::bool(),
            Expr::TypeOf { ty, .. } => Ty::exact_runtime_type(self.ty_from_type_ref(ty)),
            Expr::If {
                condition_clauses,
                then_block,
                else_branch,
                ..
            } => {
                let mut then_locals = locals.clone();
                for clause in condition_clauses {
                    if let IfConditionClause::Let(clause) = clause {
                        let value_ty =
                            self.probe_expr_type_with_locals(&clause.value, &then_locals);
                        self.probe_pattern_bindings(&clause.pattern, &value_ty, &mut then_locals);
                    }
                }
                let then_ty = self.probe_block_result_type_with_locals(then_block, &then_locals);
                let else_ty = match else_branch.as_ref() {
                    ElseExprBranch::If(expr) => self.probe_expr_type_with_locals(expr, locals),
                    ElseExprBranch::Block(block) => {
                        self.probe_block_result_type_with_locals(block, locals)
                    }
                };
                join_types(&then_ty, &else_ty)
            }
            Expr::Block { body, .. } => self.probe_block_result_type_with_locals(body, locals),
            Expr::Match { value, cases, .. } => {
                let value_ty = self.probe_expr_type_with_locals(value, locals);
                self.probe_match_result_type(cases, &value_ty, locals)
            }
            Expr::Lambda { params, body, .. } => {
                let mut body_locals = locals.clone();
                let param_types = params
                    .iter()
                    .map(|param| {
                        let ty = param
                            .ty
                            .as_ref()
                            .map(|ty| self.ty_from_type_ref(ty))
                            .unwrap_or(Ty::Unknown);
                        body_locals.insert(param.name.clone(), ty.clone());
                        ty
                    })
                    .collect::<Vec<_>>();
                let ret = match body {
                    LambdaBody::Expr(expr) => self.probe_expr_type_with_locals(expr, &body_locals),
                    LambdaBody::Block(block) => {
                        self.probe_block_result_type_with_locals(block, &body_locals)
                    }
                };
                Ty::Function(param_types, Box::new(ret))
            }
            Expr::Group { inner, .. } => self.probe_expr_type_with_locals(inner, locals),
            Expr::Placeholder { .. }
            | Expr::Return { .. }
            | Expr::Break { .. }
            | Expr::Continue { .. }
            | Expr::ForYield { .. } => Ty::Unknown,
        }
    }

    fn probe_block_result_type_with_locals(
        &self,
        block: &Block,
        outer_locals: &HashMap<String, Ty>,
    ) -> Ty {
        let mut locals = outer_locals.clone();
        let mut result = Ty::unit();
        for statement in &block.statements {
            result = match statement {
                Stmt::Binding(binding) => {
                    self.probe_binding_stmt(binding, &mut locals);
                    Ty::unit()
                }
                Stmt::PatternBinding(binding) => {
                    if binding.clauses.is_empty() {
                        let value_ty = self.probe_expr_type_with_locals(&binding.value, &locals);
                        self.probe_pattern_bindings(&binding.pattern, &value_ty, &mut locals);
                    } else {
                        for clause in &binding.clauses {
                            let value_ty = self.probe_expr_type_with_locals(&clause.value, &locals);
                            self.probe_pattern_bindings(&clause.pattern, &value_ty, &mut locals);
                        }
                    }
                    Ty::unit()
                }
                Stmt::LetElse(binding) => {
                    if binding.clauses.is_empty() {
                        let value_ty = self.probe_expr_type_with_locals(&binding.value, &locals);
                        self.probe_pattern_bindings(&binding.pattern, &value_ty, &mut locals);
                    } else {
                        for clause in &binding.clauses {
                            let value_ty = self.probe_expr_type_with_locals(&clause.value, &locals);
                            self.probe_pattern_bindings(&clause.pattern, &value_ty, &mut locals);
                        }
                    }
                    Ty::unit()
                }
                Stmt::Expr(statement) => self.probe_expr_type_with_locals(&statement.expr, &locals),
                Stmt::If(statement) => self.probe_if_stmt_type(statement, &locals),
                Stmt::Match(statement) => {
                    let value_ty = self.probe_expr_type_with_locals(&statement.value, &locals);
                    self.probe_match_result_type(&statement.cases, &value_ty, &locals)
                }
                Stmt::LocalFunction(function) => {
                    let mut sig = function_sig_from_function(function, &[]);
                    if matches!(function.return_type, Some(TypeRef::Wildcard { .. })) {
                        sig.ret = self
                            .checked_types
                            .types
                            .get(&(function.span.start, function.span.end))
                            .map(|inferred| convert_type_ref(inferred, &HashSet::new()))
                            .unwrap_or(Ty::Unknown);
                    }
                    locals.insert(function.name.clone(), function_sig_type(&sig));
                    Ty::unit()
                }
                _ => Ty::unit(),
            };
        }
        result
    }

    fn probe_local_type(&self, locals: &HashMap<String, Ty>, name: &str) -> Option<Ty> {
        locals.get(name).cloned()
    }

    fn probe_binding_stmt(&self, binding: &BindingStmt, locals: &mut HashMap<String, Ty>) {
        let value_types = binding
            .values
            .iter()
            .map(|value| self.probe_expr_type_with_locals(value, locals))
            .collect::<Vec<_>>();
        let inferred = match binding.destructure {
            Some(DestructureKind::Tuple) => self.destructure_slots(
                value_types.first().unwrap_or(&Ty::Unknown),
                binding.bindings.len(),
                DestructureKind::Tuple,
            ),
            Some(DestructureKind::Record) => {
                let fields = value_types
                    .first()
                    .and_then(|ty| self.destructure_record_fields(ty))
                    .unwrap_or_default();
                binding
                    .bindings
                    .iter()
                    .map(|binding| {
                        let field_name = binding
                            .field_name
                            .as_deref()
                            .unwrap_or(binding.name.as_str());
                        fields
                            .iter()
                            .find(|(name, _, _)| name == field_name)
                            .map(|(_, ty, _)| ty.clone())
                            .unwrap_or(Ty::Unknown)
                    })
                    .collect()
            }
            None => (0..binding.bindings.len())
                .map(|index| value_types.get(index).cloned().unwrap_or(Ty::Unknown))
                .collect(),
        };
        for (index, binding) in binding.bindings.iter().enumerate() {
            let ty = binding
                .ty
                .as_ref()
                .map(|ty| self.ty_from_type_ref(ty))
                .unwrap_or_else(|| inferred.get(index).cloned().unwrap_or(Ty::Unknown));
            if binding.name != "_" {
                locals.insert(binding.name.clone(), ty);
            }
        }
    }

    fn probe_if_stmt_type(&self, statement: &IfStmt, locals: &HashMap<String, Ty>) -> Ty {
        let mut then_locals = locals.clone();
        for clause in &statement.condition_clauses {
            if let IfConditionClause::Let(clause) = clause {
                let value_ty = self.probe_expr_type_with_locals(&clause.value, &then_locals);
                self.probe_pattern_bindings(&clause.pattern, &value_ty, &mut then_locals);
            }
        }
        let then_ty = self.probe_block_result_type_with_locals(&statement.then_block, &then_locals);
        let else_ty = match statement.else_branch.as_ref() {
            Some(ElseBranch::If(branch)) => self.probe_if_stmt_type(branch, locals),
            Some(ElseBranch::Block(block)) => {
                self.probe_block_result_type_with_locals(block, locals)
            }
            None => Ty::unit(),
        };
        join_types(&then_ty, &else_ty)
    }

    fn probe_match_result_type(
        &self,
        cases: &[MatchCase],
        value_ty: &Ty,
        locals: &HashMap<String, Ty>,
    ) -> Ty {
        let results = cases
            .iter()
            .map(|case| {
                let mut case_locals = locals.clone();
                self.probe_pattern_bindings(&case.pattern, value_ty, &mut case_locals);
                match &case.body {
                    MatchCaseBody::Block(block) => {
                        self.probe_block_result_type_with_locals(block, &case_locals)
                    }
                    MatchCaseBody::Expr(expr) => {
                        self.probe_expr_type_with_locals(expr, &case_locals)
                    }
                }
            })
            .collect::<Vec<_>>();
        join_many_types(&results)
    }

    fn probe_pattern_bindings(
        &self,
        pattern: &Pattern,
        scrutinee: &Ty,
        locals: &mut HashMap<String, Ty>,
    ) {
        match pattern {
            Pattern::Wildcard { .. } | Pattern::Literal { .. } => {}
            Pattern::Extract { inner, .. } => {
                let inner_ty = self.unwrap_inner_type(scrutinee);
                self.probe_pattern_bindings(inner, &inner_ty, locals);
            }
            Pattern::Alias { inner, name, .. } => {
                self.probe_pattern_bindings(inner, scrutinee, locals);
                if name != "_" {
                    locals.insert(
                        name.clone(),
                        self.whole_pattern_binding_type(inner, scrutinee),
                    );
                }
            }
            Pattern::Binding { name, .. } => {
                if name != "_" {
                    locals.insert(name.clone(), scrutinee.clone());
                }
            }
            Pattern::Type { name, target, .. } => {
                if let Some(name) = name
                    && name != "_"
                {
                    locals.insert(name.clone(), self.ty_from_type_ref(target));
                }
            }
            Pattern::Tuple { elements, .. } => {
                let items = match self.positional_pattern_items(scrutinee) {
                    Some(items) if items.len() == elements.len() => items,
                    _ => vec![Ty::Unknown; elements.len()],
                };
                for (pattern, item) in elements.iter().zip(items.iter()) {
                    self.probe_pattern_bindings(pattern, item, locals);
                }
            }
            Pattern::List { elements, rest, .. } => {
                let item = self.list_element_type(scrutinee).unwrap_or(Ty::Unknown);
                for pattern in elements {
                    self.probe_pattern_bindings(pattern, &item, locals);
                }
                if let Some(rest) = rest
                    && rest.name != "_"
                {
                    locals.insert(rest.name.clone(), Ty::list(item));
                }
            }
            Pattern::Record { path, fields, .. } => {
                let target_fields = self
                    .lookup_record_pattern_target(path, scrutinee)
                    .map(|(_, _, fields)| fields)
                    .unwrap_or_default();
                for field in fields {
                    let field_ty = target_fields
                        .iter()
                        .find(|(name, _)| name == &field.name)
                        .map(|(_, ty)| ty.clone())
                        .unwrap_or(Ty::Unknown);
                    self.probe_pattern_bindings(&field.pattern, &field_ty, locals);
                }
            }
            Pattern::Constructor { path, args, .. } => {
                let fields = if let Some(case) = self.lookup_case_by_pattern(path, scrutinee) {
                    let mut subst = HashMap::new();
                    self.infer_type_subst(&case.result, scrutinee, &mut subst);
                    self.enum_case_extractable_params(&case)
                        .into_iter()
                        .map(|field| materialize_type(&substitute_type(&field.ty, &subst)))
                        .collect::<Vec<_>>()
                } else {
                    self.lookup_record_pattern_target(path, scrutinee)
                        .map(|(_, _, fields)| fields.into_iter().map(|(_, ty)| ty).collect())
                        .unwrap_or_default()
                };
                for (pattern, field_ty) in args.iter().zip(fields.iter()) {
                    self.probe_pattern_bindings(pattern, field_ty, locals);
                }
            }
        }
    }

    fn probe_binary_expr_type(&self, left: &Ty, op: BinaryOp, right: &Ty) -> Ty {
        if matches!(left, Ty::Unknown) || matches!(right, Ty::Unknown) {
            return Ty::Unknown;
        }
        match op {
            BinaryOp::Add if left.is_str() || right.is_str() => Ty::str(),
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod
                if left.is_decimal() && right.is_decimal() =>
            {
                Ty::named("Decimal")
            }
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod
                if left.is_decimal() || right.is_decimal() =>
            {
                Ty::Unknown
            }
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod
                if left.is_numeric() && right.is_numeric() =>
            {
                if left.is_float_like() || right.is_float_like() {
                    Ty::float()
                } else {
                    Ty::int()
                }
            }
            BinaryOp::Add => self
                .binary_operator_method_return_type(left, "+", right)
                .unwrap_or(Ty::Unknown),
            BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => Ty::Unknown,
            BinaryOp::Eq
            | BinaryOp::NotEq
            | BinaryOp::Less
            | BinaryOp::LessEq
            | BinaryOp::Greater
            | BinaryOp::GreaterEq
            | BinaryOp::And
            | BinaryOp::Or => Ty::bool(),
            BinaryOp::Colon => Ty::Unknown,
        }
    }

    fn check_record_constructor_conversion(
        &mut self,
        sig: &TypeSig,
        ret: &Ty,
        expr: &Expr,
        span: crate::source::Span,
    ) -> Ty {
        let Expr::RecordLiteral { fields, values, .. } = expr else {
            return materialize_type(ret);
        };
        if !values.is_empty() {
            self.add_error(
                "positional_brace_construction",
                format!(
                    "{} '{}' uses brace field construction; write '{}(...)' for positional construction",
                    type_kind_label(sig.kind),
                    sig.name,
                    sig.name
                ),
                span,
            );
            return materialize_type(ret);
        }
        if sig.kind == TypeKind::Class
            && sig
                .fields
                .iter()
                .any(|field| field.visibility != Visibility::Default && !field.has_initializer)
        {
            return materialize_type(ret);
        }

        let constructor_fields = sig
            .fields
            .iter()
            .filter(|field| {
                if sig.kind == TypeKind::Class {
                    !field.from_mixin && field.visibility == Visibility::Default
                } else {
                    self.can_access_field(sig, field)
                }
            })
            .collect::<Vec<_>>();

        for arg in fields.iter().filter(|arg| arg.name.is_some()) {
            let name = arg.name.as_deref().expect("filtered named field");
            if !constructor_fields.iter().any(|field| field.name == name) {
                self.add_error(
                    "no_matching_overload",
                    format!(
                        "{} '{}' has no public constructor field '{}'",
                        type_kind_label(sig.kind),
                        sig.name,
                        name
                    ),
                    arg.span,
                );
                return materialize_type(ret);
            }
        }

        let expected_fields = constructor_fields
            .iter()
            .map(|field| (field.name.clone(), field.ty.clone()))
            .collect::<Vec<_>>();
        let actual_fields = self.check_shape_literal_fields(fields, Some(&expected_fields));

        // Type arguments the expected type left open come from the field
        // values: `{ key: "a", value: 1 }` builds an `Entry[Str, Int]`.
        let mut inferred = HashMap::new();
        for field in &constructor_fields {
            if let Some((_, actual_ty)) = actual_fields.iter().find(|(name, _)| name == &field.name)
            {
                self.infer_type_subst(&field.ty, actual_ty, &mut inferred);
            }
        }
        // Only the shape's own open parameters; an enclosing generic scope
        // keeps its parameters as they are.
        inferred.retain(|name, _| !self.is_type_param(name));
        let ret = &substitute_type(ret, &inferred);

        for field in &constructor_fields {
            let Some((_, actual_ty)) = actual_fields.iter().find(|(name, _)| name == &field.name)
            else {
                if !field.has_initializer {
                    self.add_error(
                        "no_matching_overload",
                        format!(
                            "{} '{}' brace field construction is missing required field '{}'",
                            type_kind_label(sig.kind),
                            sig.name,
                            field.name
                        ),
                        span,
                    );
                }
                continue;
            };
            let expected_ty = substitute_type(&field.ty, &inferred);
            self.require_assignable(
                actual_ty,
                &expected_ty,
                span,
                "invalid_argument_type",
                format!(
                    "field '{}' in {} '{}' expects '{}' but got '{}'",
                    field.name,
                    type_kind_label(sig.kind),
                    sig.name,
                    expected_ty.describe(),
                    actual_ty.describe()
                ),
            );
        }

        materialize_type(ret)
    }

    fn check_positional_record_constructor_conversion(
        &mut self,
        sig: &TypeSig,
        ret: &Ty,
        args: &[crate::ast::CallArg],
        span: crate::source::Span,
    ) -> Ty {
        if sig.kind == TypeKind::Class
            && sig
                .fields
                .iter()
                .any(|field| field.visibility != Visibility::Default && !field.has_initializer)
        {
            return materialize_type(ret);
        }

        let params = sig
            .fields
            .iter()
            .filter(|field| {
                if sig.kind == TypeKind::Class {
                    !field.from_mixin && field.visibility == Visibility::Default
                } else {
                    self.can_access_field(sig, field)
                }
            })
            .cloned()
            .collect::<Vec<_>>();
        self.check_constructor_signature(&params, ret, args, span)
    }

    fn lookup_functions(&self, name: &str) -> Option<Vec<FunctionSig>> {
        self.module
            .functions
            .get(name)
            .cloned()
            .or_else(|| self.world.lookup_imported_function(self.module, name))
            .or_else(|| self.world.ambient.functions.get(name).cloned())
    }

    fn lookup_implicit_method_functions(&self, name: &str) -> Option<Vec<FunctionSig>> {
        if self.lookup_value(name).is_some()
            || self.lookup_functions(name).is_some()
            || self
                .lookup_bare_enum_case_value_type(name, &Ty::Unknown)
                .is_some()
            || self.lookup_named_constructor_type(name).is_some()
        {
            return None;
        }
        let owner = self.current_owner.as_ref()?;
        let methods = self
            .method_sigs_for_type(owner, name)?
            .into_iter()
            .filter(|method| !method.getter)
            .collect::<Vec<_>>();
        (!methods.is_empty()).then_some(methods)
    }

    fn select_callable_reference_type(
        &mut self,
        name: &str,
        overloads: &[FunctionSig],
        expected: &Ty,
        span: crate::source::Span,
    ) -> Ty {
        let candidates = overloads
            .iter()
            .filter(|sig| !sig.getter)
            .map(function_sig_type)
            .collect::<Vec<_>>();

        if candidates.is_empty() {
            return Ty::Unknown;
        }
        if candidates.len() == 1 {
            return candidates[0].clone();
        }

        if matches!(expected, Ty::Function(_, _)) {
            let exact = candidates
                .iter()
                .filter(|candidate| *candidate == expected)
                .cloned()
                .collect::<Vec<_>>();
            if exact.len() == 1 {
                return exact[0].clone();
            }
            if exact.len() > 1 {
                self.add_ambiguous_callable_reference_error(name, expected, &exact, span);
                return Ty::Unknown;
            }

            let compatible = candidates
                .iter()
                .filter(|candidate| self.is_assignable(candidate, expected))
                .cloned()
                .collect::<Vec<_>>();
            if compatible.len() == 1 {
                return compatible[0].clone();
            }
            if compatible.len() > 1 {
                self.add_ambiguous_callable_reference_error(name, expected, &compatible, span);
                return Ty::Unknown;
            }

            // Preserve the normal assignment diagnostic when no overload can
            // satisfy the requested callable contract.
            return candidates[0].clone();
        }

        self.add_ambiguous_callable_reference_error(name, expected, &candidates, span);
        Ty::Unknown
    }

    fn add_ambiguous_callable_reference_error(
        &mut self,
        name: &str,
        expected: &Ty,
        candidates: &[Ty],
        span: crate::source::Span,
    ) {
        let signatures = candidates
            .iter()
            .map(Ty::describe)
            .collect::<Vec<_>>()
            .join(", ");
        let message = if matches!(expected, Ty::Function(_, _)) {
            format!(
                "callable reference '{name}' is ambiguous for expected type '{}'; matching overloads: {signatures}",
                expected.describe()
            )
        } else {
            format!(
                "callable reference '{name}' is overloaded; add a function type annotation to select one overload: {signatures}"
            )
        };
        self.add_error("ambiguous_callable_reference", message, span);
    }

    fn lookup_function_type(&self, name: &str) -> Option<Ty> {
        let functions = self.lookup_functions(name)?;
        let sig = functions.first()?;
        Some(Ty::Function(
            sig.params.iter().map(|param| param.ty.clone()).collect(),
            Box::new(sig.ret.clone()),
        ))
    }

    fn lookup_named_constructor_type(&self, name: &str) -> Option<Ty> {
        if let Some(sig) = self.lookup_type_local(name) {
            return Some(Ty::Named(
                sig.name.clone(),
                sig.type_params
                    .iter()
                    .map(|param| Ty::TypeParam(param.clone()))
                    .collect(),
            ));
        }
        if let Some(sig) = self.world.lookup_imported_type(self.module, name) {
            return Some(Ty::Named(
                sig.name.clone(),
                sig.type_params
                    .iter()
                    .map(|param| Ty::TypeParam(param.clone()))
                    .collect(),
            ));
        }
        if let Some(sig) = self.world.ambient.types.get(name) {
            return Some(Ty::Named(
                sig.name.clone(),
                sig.type_params
                    .iter()
                    .map(|param| Ty::TypeParam(param.clone()))
                    .collect(),
            ));
        }
        if let Some(sig) = self.world.ambient.objects.get(name) {
            return Some(Ty::Named(
                sig.name.clone(),
                sig.type_params
                    .iter()
                    .map(|param| Ty::TypeParam(param.clone()))
                    .collect(),
            ));
        }
        None
    }

    fn lookup_bare_enum_case_value_type(&self, name: &str, expected: &Ty) -> Option<Ty> {
        let case = self.world.lookup_enum_case(self.module, name)?;
        case.params
            .iter()
            .all(|param| param.has_initializer)
            .then(|| {
                enum_case_constructed_type(
                    name,
                    self.materialize_enum_case_result_against(&case.result, expected),
                )
            })
    }

    fn report_ambiguous_union_alternative(
        &mut self,
        name: &str,
        span: crate::source::Span,
    ) -> bool {
        let owners = self.world.ambiguous_enum_case_owners(self.module, name);
        if owners.is_empty() {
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

    fn materialize_enum_case_result_against(&self, result: &Ty, expected: &Ty) -> Ty {
        match (result, expected) {
            (Ty::Named(result_name, result_args), Ty::Named(expected_name, expected_args))
                if result_name == expected_name && result_args.len() == expected_args.len() =>
            {
                expected.clone()
            }
            _ => result.clone(),
        }
    }

    fn lookup_type_local(&self, name: &str) -> Option<TypeSig> {
        self.module
            .types
            .get(name)
            .cloned()
            .or_else(|| self.module.objects.get(name).cloned())
            .or_else(|| self.lookup_lexical_type(name))
    }

    fn lookup_object_local(&self, name: &str) -> Option<TypeSig> {
        self.module
            .objects
            .get(name)
            .cloned()
            .or_else(|| self.lookup_lexical_object(name))
    }

    fn lookup_lexical_type(&self, name: &str) -> Option<TypeSig> {
        if name.contains('.') {
            return None;
        }
        let owner = self
            .current_type_paths
            .last()
            .or_else(|| self.current_owner.as_ref().map(|owner| &owner.name))?;
        lexical_nested_name(owner, name, |candidate| {
            self.module.types.contains_key(candidate) || self.module.objects.contains_key(candidate)
        })
        .and_then(|candidate| {
            self.module
                .types
                .get(&candidate)
                .cloned()
                .or_else(|| self.module.objects.get(&candidate).cloned())
        })
    }

    fn lookup_lexical_object(&self, name: &str) -> Option<TypeSig> {
        if name.contains('.') {
            return None;
        }
        let owner = self
            .current_type_paths
            .last()
            .or_else(|| self.current_owner.as_ref().map(|owner| &owner.name))?;
        lexical_nested_name(owner, name, |candidate| {
            self.module.objects.contains_key(candidate)
        })
        .and_then(|candidate| self.module.objects.get(&candidate).cloned())
    }

    fn lookup_unique_module_type(&self, name: &str) -> Option<TypeSig> {
        let mut matches = self
            .world
            .modules
            .values()
            .filter_map(|module| {
                module
                    .types
                    .get(name)
                    .cloned()
                    .or_else(|| module.objects.get(name).cloned())
            })
            .collect::<Vec<_>>();
        if matches.len() == 1 {
            matches.pop()
        } else {
            None
        }
    }

    fn lookup_unique_module_object(&self, name: &str) -> Option<TypeSig> {
        let mut matches = self
            .world
            .modules
            .values()
            .filter_map(|module| module.objects.get(name).cloned())
            .collect::<Vec<_>>();
        if matches.len() == 1 {
            matches.pop()
        } else {
            None
        }
    }

    fn lookup_any_object(&self, name: &str) -> Option<TypeSig> {
        self.lookup_object_local(name)
            .or_else(|| {
                self.module.symbol_imports.get(name).and_then(|imported| {
                    (imported.kind == ImportedKind::Object)
                        .then(|| self.world.modules.get(&imported.module_path))
                        .flatten()
                        .and_then(|module| module.objects.get(&imported.original_name).cloned())
                })
            })
            .or_else(|| self.lookup_unique_module_object(name))
            .or_else(|| self.world.ambient.objects.get(name).cloned())
    }

    fn lookup_any_non_object_type(&self, name: &str) -> Option<TypeSig> {
        self.module
            .types
            .get(name)
            .cloned()
            .or_else(|| {
                self.module.symbol_imports.get(name).and_then(|imported| {
                    matches!(imported.kind, ImportedKind::Type | ImportedKind::Interface)
                        .then(|| self.world.modules.get(&imported.module_path))
                        .flatten()
                        .and_then(|module| module.types.get(&imported.original_name).cloned())
                })
            })
            .or_else(|| {
                let mut matches = self
                    .world
                    .modules
                    .values()
                    .filter_map(|module| module.types.get(name).cloned())
                    .collect::<Vec<_>>();
                if matches.len() == 1 {
                    matches.pop()
                } else {
                    None
                }
            })
            .or_else(|| self.world.ambient.types.get(name).cloned())
    }

    fn lookup_any_type(&self, name: &str) -> Option<TypeSig> {
        self.anonymous_types
            .get(name)
            .cloned()
            .or_else(|| self.lookup_type_local(name))
            .or_else(|| self.world.lookup_imported_type(self.module, name))
            .or_else(|| self.lookup_unique_module_type(name))
            .or_else(|| self.world.ambient.types.get(name).cloned())
            .or_else(|| self.world.ambient.objects.get(name).cloned())
    }

    fn resolve_named_type(&self, name: &str, args: Vec<Ty>) -> Ty {
        if name == "Never" && args.is_empty() {
            return Ty::Never;
        }
        if let Some(sig) = self.lookup_any_type(name) {
            return Ty::Named(sig.name.clone(), args);
        }
        Ty::Named(name.to_string(), args)
    }

    fn lookup_alias_target(
        &self,
        module: Option<&ModuleInfo>,
        name: &str,
    ) -> Option<(PathBuf, String, TypeAliasDecl)> {
        if let Some(module) = module {
            if let Some(target) = module.aliases.get(name) {
                return Some((module.path.clone(), name.to_string(), target.clone()));
            }
            if module.path == self.module.path
                && !name.contains('.')
                && let Some(owner) = self
                    .current_type_paths
                    .last()
                    .or_else(|| self.current_owner.as_ref().map(|owner| &owner.name))
                && let Some(canonical) = lexical_nested_name(owner, name, |candidate| {
                    module.aliases.contains_key(candidate)
                })
                && let Some(target) = module.aliases.get(&canonical)
            {
                return Some((module.path.clone(), canonical, target.clone()));
            }
            if let Some(imported) = self.world.lookup_imported_alias(module, name) {
                return Some(imported);
            }
        }
        self.world
            .ambient
            .aliases
            .get(name)
            .cloned()
            .map(|target| (PathBuf::from("<ambient>"), name.to_string(), target))
    }

    fn module_for_alias_path(&self, path: &Path) -> Option<&ModuleInfo> {
        if path == self.module.path {
            Some(self.module)
        } else {
            self.world.modules.get(path)
        }
    }

    fn resolve_named_type_in_module(
        &self,
        module: Option<&ModuleInfo>,
        name: &str,
        args: Vec<Ty>,
    ) -> Ty {
        if module.is_some_and(|module| module.path == self.module.path) {
            return self.resolve_named_type(name, args);
        }
        if name == "Never" && args.is_empty() {
            return Ty::Never;
        }
        let sig = module
            .and_then(|module| {
                module
                    .types
                    .get(name)
                    .or_else(|| module.objects.get(name))
                    .cloned()
                    .or_else(|| self.world.lookup_imported_type(module, name))
            })
            .or_else(|| self.world.ambient.types.get(name).cloned())
            .or_else(|| self.world.ambient.objects.get(name).cloned());
        match sig {
            Some(sig) => Ty::Named(sig.name, args),
            None => Ty::Named(name.to_string(), args),
        }
    }

    fn qualified_type_context<'m, 'n>(
        &'m self,
        module: Option<&'m ModuleInfo>,
        name: &'n str,
    ) -> (Option<&'m ModuleInfo>, &'n str) {
        let Some((module_alias, member)) = name.split_once('.') else {
            return (module, name);
        };
        let Some(owner) =
            module.and_then(|module| self.world.lookup_module_alias(module, module_alias))
        else {
            return (module, name);
        };
        (Some(owner), member)
    }

    fn ty_from_type_ref_in_module(
        &self,
        reference: &TypeRef,
        module: Option<&ModuleInfo>,
        visiting: &mut Vec<(PathBuf, String)>,
    ) -> Ty {
        let subst = if module.is_some_and(|module| module.path == self.module.path) {
            self.type_params
                .iter()
                .flat_map(|scope| scope.names.iter())
                .map(|name| (name.clone(), Ty::TypeParam(name.clone())))
                .collect()
        } else {
            HashMap::new()
        };
        self.ty_from_type_ref_with_subst(reference, module, visiting, &subst)
    }

    fn ty_from_type_ref_with_subst(
        &self,
        reference: &TypeRef,
        module: Option<&ModuleInfo>,
        visiting: &mut Vec<(PathBuf, String)>,
        subst: &HashMap<String, Ty>,
    ) -> Ty {
        match reference {
            TypeRef::Wildcard { .. } => Ty::Wildcard,
            TypeRef::Named { name, args, .. } => {
                let (type_module, type_name) = self.qualified_type_context(module, name);
                if args.is_empty() {
                    if let Some(ty) = subst.get(name) {
                        return ty.clone();
                    }
                }
                let args = args
                    .iter()
                    .map(|arg| self.ty_from_type_ref_with_subst(arg, module, visiting, subst))
                    .collect::<Vec<_>>();
                if let Some((path, alias_name, alias)) =
                    self.lookup_alias_target(type_module, type_name)
                {
                    let key = (path.clone(), alias_name);
                    if visiting.contains(&key) || args.len() != alias.type_params.len() {
                        return Ty::Unknown;
                    }
                    // Arguments belong to the caller's scope; the target belongs to the alias's module.
                    let subst = alias
                        .type_params
                        .iter()
                        .map(|param| param.name.clone())
                        .zip(args)
                        .collect();
                    visiting.push(key);
                    let expanded = self.ty_from_type_ref_with_subst(
                        &alias.target,
                        self.module_for_alias_path(&path),
                        visiting,
                        &subst,
                    );
                    visiting.pop();
                    return expanded;
                }
                self.resolve_named_type_in_module(type_module, type_name, args)
            }
            TypeRef::Record { fields, .. } => Ty::Record(
                fields
                    .iter()
                    .map(|field| {
                        (
                            field.name.clone(),
                            self.ty_from_type_ref_with_subst(&field.ty, module, visiting, subst),
                        )
                    })
                    .collect(),
            ),
            TypeRef::Function { params, ret, .. } => Ty::Function(
                params
                    .iter()
                    .map(|param| self.ty_from_type_ref_with_subst(param, module, visiting, subst))
                    .collect(),
                Box::new(self.ty_from_type_ref_with_subst(ret, module, visiting, subst)),
            ),
            TypeRef::Union { members, .. } => {
                Ty::union(members.iter().map(|member| {
                    self.ty_from_type_ref_with_subst(member, module, visiting, subst)
                }))
            }
        }
    }

    fn type_ref_has_alias_cycle(
        &self,
        reference: &TypeRef,
        module: &ModuleInfo,
        visiting: &mut Vec<(PathBuf, String)>,
        type_params: &HashSet<String>,
    ) -> bool {
        match reference {
            TypeRef::Named { name, args, .. } => {
                if type_params.contains(name) {
                    return false;
                }
                if args
                    .iter()
                    .any(|arg| self.type_ref_has_alias_cycle(arg, module, visiting, type_params))
                {
                    return true;
                }
                let (type_module, type_name) = self.qualified_type_context(Some(module), name);
                let Some((path, alias_name, alias)) =
                    self.lookup_alias_target(type_module, type_name)
                else {
                    return false;
                };
                let key = (path.clone(), alias_name);
                if visiting.contains(&key) {
                    return true;
                }
                let Some(owner) = self.module_for_alias_path(&path) else {
                    return false;
                };
                visiting.push(key);
                let params = alias
                    .type_params
                    .iter()
                    .map(|param| param.name.clone())
                    .collect();
                let cyclic = self.type_ref_has_alias_cycle(&alias.target, owner, visiting, &params);
                visiting.pop();
                cyclic
            }
            TypeRef::Record { fields, .. } => fields.iter().any(|field| {
                self.type_ref_has_alias_cycle(&field.ty, module, visiting, type_params)
            }),
            TypeRef::Function { params, ret, .. } => {
                params.iter().any(|param| {
                    self.type_ref_has_alias_cycle(param, module, visiting, type_params)
                }) || self.type_ref_has_alias_cycle(ret, module, visiting, type_params)
            }
            TypeRef::Union { members, .. } => members
                .iter()
                .any(|member| self.type_ref_has_alias_cycle(member, module, visiting, type_params)),
            TypeRef::Wildcard { .. } => false,
        }
    }

    fn ty_from_type_ref(&self, reference: &TypeRef) -> Ty {
        self.ty_from_type_ref_in_module(reference, Some(self.module), &mut Vec::new())
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
        self.mutable_bindings.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        if let Some(bindings) = self.mutable_bindings.pop() {
            let mut bindings = bindings.into_values().collect::<Vec<_>>();
            bindings.sort_by_key(|binding| binding.span.start);
            for binding in bindings {
                if !binding.reassigned {
                    self.warnings.push(
                        Diagnostic::warning(
                            "unused_mutability",
                            format!(
                                "binding '{}' is declared mutable but never reassigned",
                                binding.name
                            ),
                            binding.span,
                        )
                        .with_label("this binding does not need 'var'")
                        .with_help(format!(
                            "remove 'var' and declare it as '{} = ...'",
                            binding.name
                        )),
                    );
                }
            }
        }
        self.scopes.pop();
    }

    fn track_mutable_binding(&mut self, binding: &crate::ast::Binding) {
        if binding.name == "_" {
            return;
        }
        if self.mutable_bindings.is_empty() {
            self.push_scope();
        }
        if let Some(scope) = self.mutable_bindings.last_mut() {
            scope.insert(
                binding.name.clone(),
                MutableBindingUsage {
                    name: binding.name.clone(),
                    span: binding.span,
                    reassigned: false,
                },
            );
        }
    }

    fn mark_local_reassigned(&mut self, name: &str) {
        for scope in self.mutable_bindings.iter_mut().rev() {
            if let Some(binding) = scope.get_mut(name) {
                binding.reassigned = true;
                return;
            }
        }
    }

    fn define_local(&mut self, name: &str, ty: Ty, mutable: bool) {
        if name == "_" {
            return;
        }
        let ty = self.capture_wildcards(ty);
        if self.scopes.is_empty() {
            self.push_scope();
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(
                name.to_string(),
                ValueInfo {
                    ty,
                    mutable,
                    stable: !mutable,
                    template: None,
                    local_params: None,
                },
            );
        }
    }

    /// Binds a typed local function. Its declared parameters stay with the
    /// binding so a call through the name can bind arguments by name.
    fn define_local_function(&mut self, name: &str, ty: Ty, params: std::rc::Rc<Vec<ParamSig>>) {
        self.define_local(name, ty, false);
        if let Some(value) = self.scopes.last_mut().and_then(|scope| scope.get_mut(name)) {
            value.local_params = Some(params);
        }
    }

    fn push_type_params_with_conditions<'b>(
        &mut self,
        params: impl Iterator<Item = &'b str>,
        conditions: Vec<GenericConditionSig>,
    ) {
        self.type_params.push(TypeParamScope {
            names: params.map(|name| name.to_string()).collect::<HashSet<_>>(),
            conditions,
        });
    }

    fn push_ast_type_params(&mut self, params: &[TypeParam], conditions: &[GenericCondition]) {
        let mut known = self
            .type_params
            .iter()
            .flat_map(|scope| scope.names.iter().cloned())
            .collect::<HashSet<_>>();
        known.extend(params.iter().map(|param| param.name.clone()));
        self.type_params.push(TypeParamScope {
            names: params
                .iter()
                .map(|param| param.name.clone())
                .collect::<HashSet<_>>(),
            conditions: generic_condition_sigs(params, conditions, &known),
        });
    }

    fn validate_generic_clause(&mut self, params: &[TypeParam], conditions: &[GenericCondition]) {
        for param in params {
            for bound in &param.bounds {
                self.validate_interface_generic_bound(bound, bound.span());
            }
        }
        for condition in conditions {
            if let GenericCondition::Bound {
                subject,
                bound,
                span,
            } = condition
            {
                if !matches!(self.ty_from_type_ref(subject), Ty::TypeParam(_)) {
                    self.add_error(
                        "invalid_generic_condition_subject",
                        "the left side of a generic bound condition must be a local or enclosing type parameter",
                        subject.span(),
                    );
                }
                self.validate_interface_generic_bound(bound, *span);
            }
        }
    }

    fn validate_interface_generic_bound(&mut self, bound: &TypeRef, span: crate::source::Span) {
        self.validate_type_ref_generic_applications(bound);
        let Ty::Named(name, _) = self.ty_from_type_ref(bound) else {
            self.add_error(
                "invalid_generic_bound",
                "generic bounds must name an interface",
                span,
            );
            return;
        };
        if is_builtin_primitive_type_name(&name) {
            self.diagnostics
                .push(primitive_implementation_diagnostic(&name, span));
            return;
        }
        let Some(sig) = self.lookup_any_type(&name) else {
            return;
        };
        if sig.kind != TypeKind::Interface {
            self.add_error(
                "invalid_generic_bound",
                format!(
                    "generic bound '{}' is a {}; bounds must name interfaces",
                    name,
                    type_kind_label(sig.kind)
                ),
                span,
            );
        }
    }

    fn validate_type_ref_generic_applications(&mut self, reference: &TypeRef) {
        self.validate_type_annotation(reference, false);
    }

    /// `_` stands for an unknown type argument (`Vector[_]`); as a complete
    /// type it is accepted only where the caller allows it, namely a local
    /// function's inferred return type.
    fn validate_type_annotation(&mut self, reference: &TypeRef, wildcard_allowed: bool) {
        match reference {
            TypeRef::Wildcard { span } => {
                if !wildcard_allowed {
                    self.add_error(
                        "wildcard_type_annotation",
                        "'_' is not a type here; write the type, or use '_' as a type argument such as 'Vector[_]'",
                        *span,
                    );
                }
            }
            TypeRef::Named { name, args, span } => {
                for arg in args {
                    self.validate_type_annotation(arg, true);
                }
                if self.is_type_param(name) {
                    return;
                }
                let (module, alias_name) = self.qualified_type_context(Some(self.module), name);
                if let Some((path, _, alias)) = self.lookup_alias_target(module, alias_name) {
                    if alias.type_params.len() != args.len() {
                        self.add_error(
                            "invalid_type_arity",
                            format!(
                                "type alias '{name}' expects {} type arguments, got {}",
                                alias.type_params.len(),
                                args.len()
                            ),
                            *span,
                        );
                        return;
                    }
                    let subst = alias
                        .type_params
                        .iter()
                        .map(|param| param.name.clone())
                        .zip(args.iter().map(|arg| self.ty_from_type_ref(arg)))
                        .collect();
                    let owner = self.module_for_alias_path(&path);
                    let convert = |reference: &TypeRef| {
                        self.ty_from_type_ref_with_subst(reference, owner, &mut Vec::new(), &subst)
                    };
                    let mut conditions = Vec::new();
                    for param in &alias.type_params {
                        for bound in &param.bounds {
                            conditions.push(GenericConditionSig::Bound {
                                subject: subst[&param.name].clone(),
                                bound: convert(bound),
                            });
                        }
                    }
                    for condition in &alias.type_conditions {
                        conditions.push(match condition {
                            GenericCondition::Bound { subject, bound, .. } => {
                                GenericConditionSig::Bound {
                                    subject: convert(subject),
                                    bound: convert(bound),
                                }
                            }
                            GenericCondition::Equal { left, right, .. } => {
                                GenericConditionSig::Equal {
                                    left: convert(left),
                                    right: convert(right),
                                }
                            }
                        });
                    }
                    conditions.retain(|condition| !generic_condition_contains_wildcard(condition));
                    self.check_call_generic_conditions(&conditions, &HashMap::new(), *span);
                    return;
                }
                let Some(sig) = self.lookup_any_type(name) else {
                    return;
                };
                if sig.kind == TypeKind::Mixin {
                    self.add_error("mixin_not_a_type", format!("mixin '{}' cannot be used as a value's type; use an interface for the contract", sig.name), *span);
                    return;
                }
                if sig.generic_conditions.is_empty() || sig.type_params.len() != args.len() {
                    return;
                }
                let subst = sig
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().map(|arg| self.ty_from_type_ref(arg)))
                    .collect::<HashMap<_, _>>();
                let concrete_conditions = sig
                    .generic_conditions
                    .iter()
                    .filter(|condition| {
                        !generic_condition_contains_wildcard(&substitute_generic_condition(
                            condition, &subst,
                        ))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                self.check_call_generic_conditions(&concrete_conditions, &subst, *span);
            }
            TypeRef::Record { fields, .. } => {
                for field in fields {
                    self.validate_type_annotation(&field.ty, false);
                }
            }
            TypeRef::Function { params, ret, .. } => {
                for param in params {
                    self.validate_type_annotation(param, false);
                }
                self.validate_type_annotation(ret, false);
            }
            TypeRef::Union { members, .. } => {
                for member in members {
                    self.validate_type_annotation(member, false);
                }
            }
        }
    }

    fn pop_type_params(&mut self) {
        self.type_params.pop();
    }

    /// True when a type still holds a placeholder later phases cannot name: an
    /// unknown, a wildcard, an existential capture, or a type parameter that
    /// is not in scope, such as the `T` of a bare `None`.
    fn ty_is_incomplete(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Unknown | Ty::Wildcard | Ty::Capture(_) => true,
            Ty::Never => false,
            Ty::TypeParam(name) => !self.is_type_param(name),
            Ty::Named(_, args) | Ty::Union(args) => {
                args.iter().any(|arg| self.ty_is_incomplete(arg))
            }
            Ty::Record(fields) => fields.iter().any(|(_, ty)| self.ty_is_incomplete(ty)),
            Ty::Function(params, ret) => {
                params.iter().any(|param| self.ty_is_incomplete(param))
                    || self.ty_is_incomplete(ret)
            }
        }
    }

    fn is_type_param(&self, name: &str) -> bool {
        self.type_params
            .iter()
            .rev()
            .any(|scope| scope.names.contains(name))
    }

    fn type_param_bounds(&self, name: &str) -> Vec<Ty> {
        let equivalent = self.equivalent_type_params(name);
        self.type_params
            .iter()
            .flat_map(|scope| scope.conditions.iter())
            .filter_map(|condition| match condition {
                GenericConditionSig::Bound {
                    subject: Ty::TypeParam(subject),
                    bound,
                } if equivalent.contains(subject) => Some(bound.clone()),
                _ => None,
            })
            .collect()
    }

    fn equivalent_type_params(&self, name: &str) -> HashSet<String> {
        let mut equivalent = HashSet::from([name.to_string()]);
        loop {
            let mut changed = false;
            for condition in self
                .type_params
                .iter()
                .flat_map(|scope| scope.conditions.iter())
            {
                let GenericConditionSig::Equal {
                    left: Ty::TypeParam(left),
                    right: Ty::TypeParam(right),
                } = condition
                else {
                    continue;
                };
                if equivalent.contains(left) {
                    changed |= equivalent.insert(right.clone());
                }
                if equivalent.contains(right) {
                    changed |= equivalent.insert(left.clone());
                }
            }
            if !changed {
                return equivalent;
            }
        }
    }

    fn type_params_are_equal(&self, left: &str, right: &str) -> bool {
        self.equivalent_type_params(left).contains(right)
    }

    fn require_assignable(
        &mut self,
        actual: &Ty,
        expected: &Ty,
        span: crate::source::Span,
        code: &'static str,
        message: impl Into<String>,
    ) {
        if let Some(targets) = self.ambiguous_shape_union_projection_targets(actual, expected) {
            let targets = targets
                .iter()
                .map(|target| format!("'{}'", target.describe()))
                .collect::<Vec<_>>()
                .join(", ");
            self.add_error(
                "ambiguous_shape_union_projection",
                format!(
                    "value of type '{}' can project to multiple members of union '{}': {targets}; construct the intended shape explicitly, for example 'Target {{ ...value }}'",
                    actual.describe(),
                    expected.describe(),
                ),
                span,
            );
            return;
        }
        if !self.is_assignable(actual, expected) {
            let mut diagnostic = Diagnostic::error(code, message, span);
            if self.requires_shape_field_projection(actual, expected) {
                diagnostic = diagnostic.with_help(
                    "dropping fields from an existing shape requires explicit construction; use 'Target { ...value }' or a typed initializer such as 'result Target = { ...value }'",
                );
            }
            self.diagnostics.push(diagnostic);
        }
    }

    fn diagnostic_type_phrase(&self, ty: &Ty) -> String {
        match ty {
            Ty::Capture(id) => self
                .capture_labels
                .get(id)
                .cloned()
                .unwrap_or_else(|| "captured unknown type".to_string()),
            _ => format!("'{}'", ty.describe()),
        }
    }

    fn diagnostic_type_mismatch_message(
        &self,
        subject: &str,
        actual: &Ty,
        expected_subject: &str,
        expected: &Ty,
    ) -> String {
        if let (Some(actual_id), Some(expected_id)) = (capture_id(actual), capture_id(expected)) {
            if actual_id != expected_id {
                return format!(
                    "{subject} has {}, but {expected_subject} expects a different {}",
                    self.diagnostic_type_phrase(actual),
                    self.diagnostic_type_phrase(expected)
                );
            }
        }
        format!(
            "{subject} has type {} but {expected_subject} expects {}",
            self.diagnostic_type_phrase(actual),
            self.diagnostic_type_phrase(expected)
        )
    }

    fn require_bool(&mut self, ty: &Ty, span: crate::source::Span, message: &str) {
        if !ty.is_bool() && !matches!(ty, Ty::Unknown) {
            self.add_error("invalid_condition_type", message, span);
        }
    }

    fn check_integer_literal(&mut self, raw: &str, negative: bool, span: crate::source::Span) {
        if parse_integer_literal(raw, negative).is_some() {
            return;
        }
        let spelling = if negative {
            format!("-{raw}")
        } else {
            raw.to_string()
        };
        self.add_error(
            "integer_literal_out_of_range",
            format!("integer literal '{spelling}' is outside the signed 64-bit Int range"),
            span,
        );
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

    fn is_assignable(&self, actual: &Ty, expected: &Ty) -> bool {
        let mut seen = HashSet::new();
        self.is_assignable_inner(actual, expected, &mut seen)
    }

    fn structural_fields_for_type(&self, ty: &Ty) -> Option<Vec<(String, Ty)>> {
        match ty {
            Ty::Record(fields) => Some(fields.clone()),
            Ty::Named(name, args) => {
                let sig = self.lookup_any_type(name)?;
                if !matches!(sig.kind, TypeKind::Class | TypeKind::Record) {
                    return None;
                }
                let subst = sig
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect::<HashMap<_, _>>();
                Some(
                    sig.fields
                        .iter()
                        .filter(|field| self.can_access_field(&sig, field))
                        .map(|field| (field.name.clone(), substitute_type(&field.ty, &subst)))
                        .collect(),
                )
            }
            _ => None,
        }
    }

    fn shape_target_fields(&self, expected: &Ty) -> Option<Vec<FieldSig>> {
        match expected {
            Ty::Record(fields) => Some(
                fields
                    .iter()
                    .map(|(name, ty)| FieldSig {
                        from_mixin: false,
                        name: name.clone(),
                        ty: ty.clone(),
                        mutable: false,
                        visibility: Visibility::Default,
                        has_initializer: false,
                        variadic: false,
                    })
                    .collect(),
            ),
            Ty::Named(name, args) => {
                let sig = self.lookup_any_type(name)?;
                if sig.kind != TypeKind::Record {
                    return None;
                }
                let subst = sig
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect::<HashMap<_, _>>();
                Some(
                    sig.fields
                        .iter()
                        .filter(|field| self.can_access_field(&sig, field))
                        .map(|field| FieldSig {
                            from_mixin: false,
                            name: field.name.clone(),
                            ty: substitute_type(&field.ty, &subst),
                            mutable: field.mutable,
                            visibility: field.visibility,
                            has_initializer: field.has_initializer,
                            variadic: field.variadic,
                        })
                        .collect(),
                )
            }
            _ => None,
        }
    }

    fn structurally_assignable_to_shape(&self, actual: &Ty, expected: &Ty) -> bool {
        let Some(expected_fields) = self.shape_target_fields(expected) else {
            return false;
        };

        if matches!(actual, Ty::Named(name, _) if self
            .lookup_any_type(name)
            .is_some_and(|sig| sig.kind == TypeKind::Class))
        {
            return false;
        }

        let Some(actual_fields) = self.structural_fields_for_type(actual) else {
            return false;
        };

        actual_fields.len() == expected_fields.len()
            && self.shape_field_count(actual) == Some(actual_fields.len())
            && self.shape_field_count(expected) == Some(expected_fields.len())
            && expected_fields.iter().all(|expected| {
                actual_fields
                    .iter()
                    .find(|(actual_name, _)| actual_name == &expected.name)
                    .map(|(_, actual_ty)| self.is_assignable(actual_ty, &expected.ty))
                    .unwrap_or(false)
            })
    }

    fn shape_field_count(&self, ty: &Ty) -> Option<usize> {
        match ty {
            Ty::Record(fields) => Some(fields.len()),
            Ty::Named(name, _) => self
                .lookup_any_type(name)
                .filter(|sig| sig.kind == TypeKind::Record)
                .map(|sig| sig.fields.len()),
            _ => None,
        }
    }

    fn requires_shape_field_projection(&self, actual: &Ty, expected: &Ty) -> bool {
        if let Ty::Union(members) = actual {
            return members
                .iter()
                .any(|member| self.requires_shape_field_projection(member, expected));
        }
        if let Ty::Union(members) = expected {
            return members
                .iter()
                .any(|member| self.requires_shape_field_projection(actual, member));
        }
        let (Some(actual_count), Some(expected_count)) = (
            self.shape_field_count(actual),
            self.shape_field_count(expected),
        ) else {
            return false;
        };
        actual_count > expected_count
            && self
                .structural_fields_for_type(actual)
                .is_some_and(|actual_fields| {
                    self.shape_target_fields(expected)
                        .is_some_and(|expected_fields| {
                            expected_fields.iter().all(|expected| {
                                actual_fields.iter().any(|(name, ty)| {
                                    name == &expected.name && self.is_assignable(ty, &expected.ty)
                                })
                            })
                        })
                })
    }

    fn shape_fields_match_exactly(&self, left: &Ty, right: &Ty) -> bool {
        let Some(left_fields) = self.shape_target_fields(left) else {
            return false;
        };
        let Some(right_fields) = self.shape_target_fields(right) else {
            return false;
        };
        left_fields.len() == right_fields.len()
            && left_fields.iter().all(|left_field| {
                right_fields
                    .iter()
                    .find(|right_field| right_field.name == left_field.name)
                    .is_some_and(|right_field| {
                        self.is_assignable(&left_field.ty, &right_field.ty)
                            && self.is_assignable(&right_field.ty, &left_field.ty)
                    })
            })
    }

    fn shape_union_projection_candidates(&self, actual: &Ty, members: &[Ty]) -> Vec<Ty> {
        members
            .iter()
            .filter(|member| self.structurally_assignable_to_shape(actual, member))
            .cloned()
            .collect()
    }

    fn union_accepts_without_shape_projection(&self, actual: &Ty, members: &[Ty]) -> bool {
        if matches!(actual, Ty::Unknown | Ty::Never)
            || members.iter().any(|member| member == actual)
        {
            return true;
        }
        members.iter().any(|member| {
            self.shape_target_fields(member).is_none() && self.is_assignable(actual, member)
        })
    }

    fn shape_union_projection_targets(&self, actual: &Ty, members: &[Ty]) -> Vec<Ty> {
        if self.union_accepts_without_shape_projection(actual, members) {
            return Vec::new();
        }
        let candidates = self.shape_union_projection_candidates(actual, members);
        let exact = candidates
            .iter()
            .filter(|member| self.shape_fields_match_exactly(actual, member))
            .cloned()
            .collect::<Vec<_>>();
        if exact.is_empty() { candidates } else { exact }
    }

    fn ambiguous_shape_union_projection_targets(
        &self,
        actual: &Ty,
        expected: &Ty,
    ) -> Option<Vec<Ty>> {
        let Ty::Union(members) = expected else {
            return None;
        };
        match actual {
            Ty::Union(actual_members) => actual_members.iter().find_map(|actual_member| {
                self.ambiguous_shape_union_projection_targets(actual_member, expected)
            }),
            actual => {
                let targets = self.shape_union_projection_targets(actual, members);
                (targets.len() > 1).then_some(targets)
            }
        }
    }

    fn is_assignable_to_union(
        &self,
        actual: &Ty,
        members: &[Ty],
        seen: &mut HashSet<(String, String)>,
    ) -> bool {
        if let Ty::Union(actual_members) = actual {
            return actual_members
                .iter()
                .all(|member| self.is_assignable_to_union(member, members, seen));
        }
        if self.union_accepts_without_shape_projection(actual, members) {
            return true;
        }
        let targets = self.shape_union_projection_targets(actual, members);
        if targets.len() == 1 {
            return true;
        }

        // Preserve ordinary non-structural assignability for special and
        // constrained types that cannot be classified as shape projections.
        members.iter().any(|member| {
            let mut branch_seen = seen.clone();
            self.is_assignable_inner(actual, member, &mut branch_seen)
                && self.shape_target_fields(member).is_none()
        })
    }

    fn implicitly_satisfies_value_bound(&self, actual: &Ty, expected: &Ty) -> bool {
        match expected {
            Ty::Named(name, args) if name == "Eq" && args.len() == 1 => {
                (self.generic_types_are_equal(actual, &args[0])
                    || self.shape_fields_match_exactly(actual, &args[0]))
                    && self.is_equality_type(actual, &mut HashSet::new())
            }
            Ty::Named(name, args) if name == "Hashed" && args.len() == 1 => {
                (self.generic_types_are_equal(actual, &args[0])
                    || self.shape_fields_match_exactly(actual, &args[0]))
                    && self.is_hashable_type(actual, &mut HashSet::new())
            }
            _ => false,
        }
    }

    fn is_equality_type(&self, ty: &Ty, seen: &mut HashSet<String>) -> bool {
        match ty {
            Ty::Named(name, args)
                if args.is_empty()
                    && matches!(
                        name.as_str(),
                        "Bool" | "Float" | "Decimal" | "Int" | "Char" | "Str" | "Unit"
                    ) =>
            {
                true
            }
            Ty::Record(fields) => fields
                .iter()
                .all(|(_, field_ty)| self.is_equality_type(field_ty, seen)),
            Ty::Union(items) => items.iter().all(|item| self.is_equality_type(item, seen)),
            Ty::Named(name, args) => {
                if let Some((owner_name, _)) = enum_case_view_parts(name) {
                    return self
                        .lookup_any_type(owner_name)
                        .is_some_and(|sig| sig.kind == TypeKind::Enum);
                }
                let Some(sig) = self.lookup_any_type(name) else {
                    return false;
                };
                match sig.kind {
                    TypeKind::Record => {
                        if self.type_sig_has_equality_bound(&sig, ty, seen) {
                            return true;
                        }
                        let key = format!("shape-equality:{}", ty.describe());
                        if !seen.insert(key.clone()) {
                            return true;
                        }
                        let subst = sig
                            .type_params
                            .iter()
                            .cloned()
                            .zip(args.iter().cloned())
                            .collect::<HashMap<_, _>>();
                        let derives = sig.fields.iter().all(|field| {
                            field.visibility == Visibility::Default
                                && self.is_equality_type(&substitute_type(&field.ty, &subst), seen)
                        });
                        seen.remove(&key);
                        derives
                    }
                    TypeKind::Enum | TypeKind::Object => true,
                    TypeKind::Class | TypeKind::Interface => {
                        self.type_sig_has_equality_bound(&sig, ty, seen)
                    }
                    TypeKind::Annotation | TypeKind::Mixin => false,
                }
            }
            Ty::TypeParam(name) => self.type_param_bounds(name).iter().any(|bound| {
                matches!(
                    bound,
                    Ty::Named(bound_name, args)
                        if matches!(bound_name.as_str(), "Eq" | "Hashed")
                            && args.len() == 1
                            && matches!(&args[0], Ty::TypeParam(bound_param) if bound_param == name)
                )
            }),
            Ty::Unknown | Ty::Wildcard | Ty::Capture(_) | Ty::Never | Ty::Function(_, _) => false,
        }
    }

    fn is_hashable_type(&self, ty: &Ty, seen: &mut HashSet<String>) -> bool {
        match ty {
            Ty::Named(name, args)
                if args.is_empty()
                    && matches!(
                        name.as_str(),
                        "Bool" | "Float" | "Decimal" | "Int" | "Char" | "Str" | "Unit"
                    ) =>
            {
                true
            }
            Ty::Record(fields) => fields
                .iter()
                .all(|(_, field_ty)| self.is_hashable_type(field_ty, seen)),
            Ty::Union(items) => items.iter().all(|item| self.is_hashable_type(item, seen)),
            Ty::Named(name, args) => {
                if let Some((owner_name, case_name)) = enum_case_view_parts(name) {
                    let Some(sig) = self.lookup_any_type(owner_name) else {
                        return false;
                    };
                    return self.enum_sig_is_hashable(&sig, args, Some(case_name), seen);
                }
                let Some(sig) = self.lookup_any_type(name) else {
                    return false;
                };
                match sig.kind {
                    TypeKind::Enum => self.enum_sig_is_hashable(&sig, args, None, seen),
                    TypeKind::Object => true,
                    TypeKind::Record => {
                        if self.type_sig_has_hashed_bound(&sig, ty, seen) {
                            return true;
                        }
                        if self.type_sig_has_equality_bound(&sig, ty, seen) {
                            return false;
                        }
                        let key = ty.describe();
                        if !seen.insert(key.clone()) {
                            return true;
                        }
                        let subst = sig
                            .type_params
                            .iter()
                            .cloned()
                            .zip(args.iter().cloned())
                            .collect::<HashMap<_, _>>();
                        let hashable = sig.fields.iter().all(|field| {
                            field.visibility == Visibility::Default
                                && self.is_hashable_type(&substitute_type(&field.ty, &subst), seen)
                        });
                        seen.remove(&key);
                        hashable
                    }
                    TypeKind::Class => self.type_sig_has_hashed_bound(&sig, ty, seen),
                    TypeKind::Annotation | TypeKind::Interface | TypeKind::Mixin => false,
                }
            }
            Ty::TypeParam(name) => self.type_param_bounds(name).iter().any(|bound| {
                matches!(
                    bound,
                    Ty::Named(bound_name, args)
                        if bound_name == "Hashed"
                            && args.len() == 1
                            && matches!(&args[0], Ty::TypeParam(bound_param) if bound_param == name)
                )
            }),
            Ty::Unknown | Ty::Wildcard | Ty::Capture(_) | Ty::Never | Ty::Function(_, _) => false,
        }
    }

    fn enum_sig_is_hashable(
        &self,
        sig: &TypeSig,
        args: &[Ty],
        case_name: Option<&str>,
        seen: &mut HashSet<String>,
    ) -> bool {
        let key = format!(
            "union:{}<{}>:{}",
            sig.name,
            args.iter().map(Ty::describe).collect::<Vec<_>>().join(","),
            case_name.unwrap_or("*")
        );
        if !seen.insert(key.clone()) {
            return true;
        }
        let subst = sig
            .type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect::<HashMap<_, _>>();
        let shared_fields_hashable = sig
            .fields
            .iter()
            .all(|field| self.is_hashable_type(&substitute_type(&field.ty, &subst), seen));
        let cases_hashable = match case_name {
            Some(case_name) => sig.enum_cases.get(case_name).is_some_and(|case| {
                case.params
                    .iter()
                    .all(|field| self.is_hashable_type(&substitute_type(&field.ty, &subst), seen))
            }),
            None => sig.enum_cases.values().all(|case| {
                case.params
                    .iter()
                    .all(|field| self.is_hashable_type(&substitute_type(&field.ty, &subst), seen))
            }),
        };
        seen.remove(&key);
        shared_fields_hashable && cases_hashable
    }

    fn type_sig_has_equality_bound(
        &self,
        sig: &TypeSig,
        actual: &Ty,
        seen: &mut HashSet<String>,
    ) -> bool {
        let key = format!("equality:{}:{}", sig.name, actual.describe());
        if !seen.insert(key.clone()) {
            return false;
        }
        let subst = match actual {
            Ty::Named(_, args) => sig
                .type_params
                .iter()
                .cloned()
                .zip(args.iter().cloned())
                .collect::<HashMap<_, _>>(),
            _ => HashMap::new(),
        };
        let found = sig.with_bounds.iter().any(|bound| {
            let bound = substitute_type(bound, &subst);
            let Ty::Named(name, args) = &bound else {
                return false;
            };
            if matches!(name.as_str(), "Eq" | "Hashed") {
                return args.len() == 1 && self.generic_types_are_equal(&args[0], actual);
            }
            self.lookup_any_type(name)
                .is_some_and(|parent| self.type_sig_has_equality_bound(&parent, &bound, seen))
        });
        seen.remove(&key);
        found
    }

    fn type_sig_has_hashed_bound(
        &self,
        sig: &TypeSig,
        actual: &Ty,
        seen: &mut HashSet<String>,
    ) -> bool {
        let key = format!("hashed:{}:{}", sig.name, actual.describe());
        if !seen.insert(key.clone()) {
            return false;
        }
        let subst = match actual {
            Ty::Named(_, args) => sig
                .type_params
                .iter()
                .cloned()
                .zip(args.iter().cloned())
                .collect::<HashMap<_, _>>(),
            _ => HashMap::new(),
        };
        let found = sig.with_bounds.iter().any(|bound| {
            let bound = substitute_type(bound, &subst);
            let Ty::Named(name, args) = &bound else {
                return false;
            };
            if name == "Hashed" {
                return args.len() == 1 && self.generic_types_are_equal(&args[0], actual);
            }
            self.lookup_any_type(name)
                .is_some_and(|parent| self.type_sig_has_hashed_bound(&parent, &bound, seen))
        });
        seen.remove(&key);
        found
    }

    fn is_assignable_inner(
        &self,
        actual: &Ty,
        expected: &Ty,
        seen: &mut HashSet<(String, String)>,
    ) -> bool {
        if let (
            Ty::Function(actual_params, actual_ret),
            Ty::Function(expected_params, expected_ret),
        ) = (actual, expected)
        {
            return actual_params.len() == expected_params.len()
                && actual_params
                    .iter()
                    .zip(expected_params)
                    .all(|(actual, expected)| self.is_assignable_inner(expected, actual, seen))
                && self.is_assignable_inner(actual_ret, expected_ret, seen);
        }
        if let Ty::Union(expected_members) = expected {
            return self.is_assignable_to_union(actual, expected_members, seen);
        }
        if let Ty::Union(actual_members) = actual {
            return actual_members
                .iter()
                .all(|actual_member| self.is_assignable(actual_member, expected));
        }
        if is_assignable(actual, expected) {
            return true;
        }
        if let (Ty::TypeParam(left), Ty::TypeParam(right)) = (actual, expected) {
            if self.type_params_are_equal(left, right) {
                return true;
            }
        }
        if let Ty::TypeParam(name) = actual {
            if self
                .type_param_bounds(name)
                .into_iter()
                .any(|bound| self.is_assignable_inner(&bound, expected, seen))
            {
                return true;
            }
        }
        if self.implicitly_satisfies_value_bound(actual, expected) {
            return true;
        }
        if self.structurally_assignable_to_shape(actual, expected) {
            return true;
        }

        let (Ty::Named(actual_name, actual_args), Ty::Named(expected_name, _)) = (actual, expected)
        else {
            return false;
        };

        let key = (actual_name.clone(), expected_name.clone());
        if !seen.insert(key) {
            return false;
        }

        // An alternative satisfies whatever its union satisfies.
        if let Some((owner, _)) = enum_case_view_parts(actual_name) {
            return self.is_assignable_inner(
                &Ty::Named(owner.to_string(), actual_args.clone()),
                expected,
                seen,
            );
        }
        let Some(sig) = self.lookup_any_type(actual_name) else {
            return false;
        };
        let subst = sig
            .type_params
            .iter()
            .cloned()
            .zip(actual_args.iter().cloned())
            .collect::<HashMap<_, _>>();
        sig.with_bounds.iter().any(|bound| {
            let bound_ty = substitute_type(bound, &subst);
            self.is_assignable_inner(&bound_ty, expected, seen)
        })
    }
}

fn bare_payload_pattern_diagnostic(case_name: &str, field_names: &[String]) -> String {
    if field_names.len() == 1 {
        return format!(
            "bare case pattern '{case_name}' has a payload; use '{case_name} {{ {} }}' to unpack it or '{case_name} {{ {}: _ }}' to ignore it",
            field_names[0], field_names[0]
        );
    }
    format!(
        "bare case pattern '{case_name}' has {} payload fields; use '{case_name} {{ {} }}' for named field matching",
        field_names.len(),
        field_names.join(", ")
    )
}

fn bare_type_pattern_diagnostic(type_name: &str) -> String {
    format!(
        "bare type pattern '{type_name}' is not supported; use '_ {type_name}' to ignore the matched value, 'value {type_name}' to bind it, or '{type_name} {{ field }}' to extract fields"
    )
}

fn pattern_without_alias(mut pattern: &Pattern) -> &Pattern {
    while let Pattern::Alias { inner, .. } = pattern {
        pattern = inner;
    }
    pattern
}

fn overlapping_whole_pattern_alias(pattern: &Pattern) -> Option<String> {
    match pattern {
        Pattern::Alias { inner, name, .. } => {
            if name != "_" && !crate::ast::pattern_binding_names(inner).is_empty() {
                return Some(name.clone());
            }
            overlapping_whole_pattern_alias(inner)
        }
        Pattern::Extract { inner, .. } => overlapping_whole_pattern_alias(inner),
        Pattern::Tuple { elements, .. } | Pattern::List { elements, .. } => {
            elements.iter().find_map(overlapping_whole_pattern_alias)
        }
        Pattern::Record { fields, .. } => fields
            .iter()
            .find_map(|field| overlapping_whole_pattern_alias(&field.pattern)),
        Pattern::Constructor { args, .. } => args.iter().find_map(overlapping_whole_pattern_alias),
        Pattern::Wildcard { .. }
        | Pattern::Binding { .. }
        | Pattern::Type { .. }
        | Pattern::Literal { .. } => None,
    }
}

/// Value fallbacks may replace bindings from at most one unpacking layer.
fn flat_value_fallback_pattern(pattern: &Pattern) -> bool {
    fn leaf(pattern: &Pattern) -> bool {
        match pattern_without_alias(pattern) {
            Pattern::Wildcard { .. }
            | Pattern::Binding { .. }
            | Pattern::Type { .. }
            | Pattern::Literal { .. } => true,
            Pattern::Constructor { args, .. } => args.is_empty(),
            _ => false,
        }
    }

    match pattern_without_alias(pattern) {
        Pattern::Extract { inner, .. } => leaf(inner),
        Pattern::Tuple { elements, .. } | Pattern::List { elements, .. } => {
            elements.iter().all(leaf)
        }
        Pattern::Record { fields, .. } => fields.iter().all(|field| leaf(&field.pattern)),
        Pattern::Constructor { args, .. } => args.iter().all(leaf),
        _ => true,
    }
}

fn constructor_field_sigs_from_params(params: &[ParamSig]) -> Vec<FieldSig> {
    params
        .iter()
        .map(|param| FieldSig {
            from_mixin: false,
            name: param.name.clone(),
            ty: param.ty.clone(),
            mutable: false,
            visibility: Visibility::Default,
            has_initializer: param.has_initializer,
            variadic: param.variadic,
        })
        .collect()
}

fn function_sig_type(sig: &FunctionSig) -> Ty {
    Ty::Function(
        sig.params.iter().map(|param| param.ty.clone()).collect(),
        Box::new(sig.ret.clone()),
    )
}

fn overload_inputs_are_equivalent(left: &FunctionSig, right: &FunctionSig) -> bool {
    left.params.len() == right.params.len()
        && left.params.iter().zip(&right.params).all(|(left, right)| {
            left.ty == right.ty
                && left.variadic == right.variadic
                && left.has_initializer == right.has_initializer
        })
}

fn constructor_target_name(ret: &Ty) -> Option<&str> {
    match ret {
        Ty::Named(name, _) => Some(name.as_str()),
        _ => None,
    }
}

struct PositionalPrefixGap {
    supplied: Option<String>,
    required: String,
    defaulted: String,
}

fn positional_prefix_gap<'a>(
    inputs: impl IntoIterator<Item = (&'a str, bool, bool)>,
    arg_count: usize,
) -> Option<PositionalPrefixGap> {
    let inputs = inputs.into_iter().collect::<Vec<_>>();
    if arg_count > inputs.len() {
        return None;
    }
    let (required_index, required) = inputs
        .iter()
        .enumerate()
        .skip(arg_count)
        .find(|(_, (_, has_default, variadic))| !*has_default && !*variadic)?;
    let defaulted = inputs[..required_index]
        .iter()
        .find(|(_, has_default, _)| *has_default)?;
    Some(PositionalPrefixGap {
        supplied: arg_count
            .checked_sub(1)
            .and_then(|index| inputs.get(index))
            .map(|(name, _, _)| (*name).to_string()),
        required: required.0.to_string(),
        defaulted: defaulted.0.to_string(),
    })
}

fn positional_constructor_prefix_message(
    target_name: &str,
    params: &[FieldSig],
    arg_count: usize,
) -> Option<String> {
    let gap = positional_prefix_gap(
        params
            .iter()
            .map(|param| (param.name.as_str(), param.has_initializer, param.variadic)),
        arg_count,
    )?;
    let supplied = gap
        .supplied
        .as_deref()
        .map(|name| format!("the last supplied value initializes construction input '{name}'; "))
        .unwrap_or_else(|| "no construction inputs are supplied; ".to_string());
    Some(format!(
        "positional construction for {target_name} with {arg_count} {} binds a declaration-order prefix: {supplied}required input '{}' remains unset because positional arguments do not skip defaulted input '{}'. Use {target_name} {{ {}: ... }} to omit the defaulted input, or pass the complete positional prefix.",
        if arg_count == 1 {
            "argument"
        } else {
            "arguments"
        },
        gap.required,
        gap.defaulted,
        gap.required,
    ))
}

fn positional_callable_prefix_message(
    callable_name: &str,
    params: &[ParamSig],
    arg_count: usize,
) -> Option<String> {
    let gap = positional_prefix_gap(
        params
            .iter()
            .map(|param| (param.name.as_str(), param.has_initializer, param.variadic)),
        arg_count,
    )?;
    let supplied = gap
        .supplied
        .as_deref()
        .map(|name| format!("the last supplied value initializes parameter '{name}'; "))
        .unwrap_or_else(|| "no parameters are supplied; ".to_string());
    Some(format!(
        "positional call to {callable_name} with {arg_count} {} binds a declaration-order prefix: {supplied}required parameter '{}' remains unset because positional arguments do not skip defaulted parameter '{}'. Use a named argument such as {callable_name}({} = ...), or pass the complete positional prefix.",
        if arg_count == 1 {
            "argument"
        } else {
            "arguments"
        },
        gap.required,
        gap.defaulted,
        gap.required,
    ))
}

fn empty_collection_literal_span(expr: &Expr) -> Option<crate::source::Span> {
    match expr {
        Expr::ListLiteral { items, span } if items.is_empty() => Some(*span),
        Expr::Group { inner, .. } => empty_collection_literal_span(inner),
        _ => None,
    }
}

fn contextual_construction_expr(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Group { inner, .. } => contextual_construction_expr(inner),
        Expr::RecordLiteral { .. } | Expr::ContextualNew { .. } => Some(expr),
        Expr::If {
            then_block,
            else_branch,
            ..
        } => contextual_construction_in_block(then_block).or_else(|| match else_branch.as_ref() {
            ElseExprBranch::If(expr) => contextual_construction_expr(expr),
            ElseExprBranch::Block(block) => contextual_construction_in_block(block),
        }),
        Expr::Block { body, .. } => contextual_construction_in_block(body),
        _ => None,
    }
}

fn contextual_construction_in_block(block: &Block) -> Option<&Expr> {
    block_tail_expr(block).and_then(contextual_construction_expr)
}

fn block_tail_expr(block: &Block) -> Option<&Expr> {
    match block.statements.last() {
        Some(Stmt::Expr(statement)) => Some(&statement.expr),
        _ => None,
    }
}

fn constructor_body_delegates(body: &CallableBody) -> bool {
    match body {
        CallableBody::Expr(expr) => is_constructor_delegation_expr(expr),
        CallableBody::Block(_) => false,
    }
}

fn constructor_delegation_call(
    body: &CallableBody,
) -> Option<(&[crate::ast::CallArg], bool, crate::source::Span)> {
    let CallableBody::Expr(expr) = body else {
        return None;
    };
    constructor_delegation_call_expr(expr)
}

fn constructor_delegation_call_expr(
    expr: &Expr,
) -> Option<(&[crate::ast::CallArg], bool, crate::source::Span)> {
    match expr {
        Expr::Call {
            callee,
            args,
            uses_brace_syntax,
            span,
        } if matches!(callee.as_ref(), Expr::Identifier { name, .. } if name == "this") => {
            Some((args.as_slice(), *uses_brace_syntax, *span))
        }
        Expr::Group { inner, .. } => constructor_delegation_call_expr(inner),
        _ => None,
    }
}

fn constructor_body_contains_this_delegation_call(body: &CallableBody) -> bool {
    match body {
        CallableBody::Expr(expr) => is_constructor_delegation_expr(expr),
        CallableBody::Block(block) => block.statements.iter().any(constructor_stmt_delegates),
    }
}

fn constructor_stmt_delegates(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Expr(stmt) => is_constructor_delegation_expr(&stmt.expr),
        Stmt::Return(stmt) => stmt
            .value
            .as_ref()
            .is_some_and(is_constructor_delegation_expr),
        _ => false,
    }
}

fn constructor_body_contains_delegation_attempt(body: &CallableBody) -> bool {
    match body {
        CallableBody::Expr(expr) => is_constructor_delegation_attempt_expr(expr),
        CallableBody::Block(block) => block
            .statements
            .iter()
            .any(constructor_stmt_contains_delegation_attempt),
    }
}

fn constructor_stmt_contains_delegation_attempt(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Expr(stmt) => is_constructor_delegation_attempt_expr(&stmt.expr),
        Stmt::Return(stmt) => stmt
            .value
            .as_ref()
            .is_some_and(is_constructor_delegation_attempt_expr),
        _ => false,
    }
}

fn condition_clause_expr(clause: &IfConditionClause) -> &Expr {
    match clause {
        IfConditionClause::Let(clause) => &clause.value,
        IfConditionClause::Expr(expr) => expr,
    }
}

fn is_constructor_delegation_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Call { callee, .. } => {
            matches!(callee.as_ref(), Expr::Identifier { name, .. } if name == "this")
        }
        Expr::Group { inner, .. } => is_constructor_delegation_expr(inner),
        _ => false,
    }
}

fn is_constructor_delegation_attempt_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Call { callee, .. } => {
            matches!(callee.as_ref(), Expr::Identifier { name, .. } if name == "this" || name == "new")
        }
        Expr::Group { inner, .. } => is_constructor_delegation_attempt_expr(inner),
        _ => false,
    }
}

fn constructor_cycle_node_label(node: &ConstructorCycleNode) -> String {
    let params = node
        .sig
        .params
        .iter()
        .map(|param| format!("{} {}", param.name, param.ty.describe()))
        .collect::<Vec<_>>()
        .join(", ");
    format!("new({params})")
}

fn constructor_assigned_fields(
    body: &CallableBody,
    owner: &TypeSig,
    method: &MethodDecl,
) -> HashSet<String> {
    let CallableBody::Block(block) = body else {
        return HashSet::new();
    };
    let param_names = method
        .params
        .iter()
        .map(|param| param.name.as_str())
        .collect::<HashSet<_>>();
    let owner_fields = owner
        .fields
        .iter()
        .map(|field| field.name.as_str())
        .collect::<HashSet<_>>();
    let mut assigned = HashSet::new();
    for statement in &block.statements {
        let Stmt::Assignment(statement) = statement else {
            continue;
        };
        if statement.operator != AssignOp::Assign {
            continue;
        }
        for target in &statement.targets {
            if let Some(name) = constructor_assigned_field(target, &owner_fields, &param_names) {
                assigned.insert(name.to_string());
            }
        }
    }
    assigned
}

fn constructor_assigned_field<'a>(
    target: &'a Expr,
    owner_fields: &HashSet<&str>,
    param_names: &HashSet<&str>,
) -> Option<&'a str> {
    match target {
        Expr::Member { receiver, name, .. }
            if matches!(receiver.as_ref(), Expr::Identifier { name, .. } if name == "this")
                && owner_fields.contains(name.as_str()) =>
        {
            Some(name.as_str())
        }
        Expr::Identifier { name, .. }
            if owner_fields.contains(name.as_str()) && !param_names.contains(name.as_str()) =>
        {
            Some(name.as_str())
        }
        Expr::Group { inner, .. } => constructor_assigned_field(inner, owner_fields, param_names),
        _ => None,
    }
}

fn function_sig_from_function(
    function: &FunctionDecl,
    owner_type_params: &[String],
) -> FunctionSig {
    let type_params = function
        .type_params
        .iter()
        .map(|param| param.name.clone())
        .chain(owner_type_params.iter().cloned())
        .collect::<HashSet<_>>();
    FunctionSig {
        type_params: function
            .type_params
            .iter()
            .map(|param| param.name.clone())
            .collect(),
        reified_type_params: function
            .type_params
            .iter()
            .filter(|param| param.reified)
            .map(|param| param.name.clone())
            .collect(),
        generic_conditions: generic_condition_sigs(
            &function.type_params,
            &function.type_conditions,
            &type_params,
        ),
        params: function
            .params
            .iter()
            .map(|param| ParamSig {
                name: param.name.clone(),
                ty: param
                    .ty
                    .as_ref()
                    .map(|ty| convert_type_ref(ty, &type_params))
                    .unwrap_or(Ty::Unknown),
                variadic: param.variadic,
                has_initializer: param.initializer.is_some(),
            })
            .collect(),
        ret: function
            .return_type
            .as_ref()
            .map(|ty| convert_type_ref(ty, &type_params))
            .unwrap_or_else(Ty::unit),
        visibility: function.visibility,
        has_body: true,
        getter: false,
    }
}

fn generic_condition_sigs(
    params: &[TypeParam],
    conditions: &[GenericCondition],
    type_params: &HashSet<String>,
) -> Vec<GenericConditionSig> {
    let mut result = Vec::new();
    for param in params {
        for bound in &param.bounds {
            result.push(GenericConditionSig::Bound {
                subject: Ty::TypeParam(param.name.clone()),
                bound: convert_type_ref(bound, type_params),
            });
        }
    }
    result.extend(conditions.iter().map(|condition| match condition {
        GenericCondition::Bound { subject, bound, .. } => GenericConditionSig::Bound {
            subject: convert_type_ref(subject, type_params),
            bound: convert_type_ref(bound, type_params),
        },
        GenericCondition::Equal { left, right, .. } => GenericConditionSig::Equal {
            left: convert_type_ref(left, type_params),
            right: convert_type_ref(right, type_params),
        },
    }));
    result
}

fn function_sig_from_method(method: &MethodDecl, owner_type_params: &[String]) -> FunctionSig {
    let type_params = method
        .type_params
        .iter()
        .map(|param| param.name.clone())
        .chain(owner_type_params.iter().cloned())
        .collect::<HashSet<_>>();
    FunctionSig {
        type_params: method
            .type_params
            .iter()
            .map(|param| param.name.clone())
            .collect(),
        reified_type_params: method
            .type_params
            .iter()
            .filter(|param| param.reified)
            .map(|param| param.name.clone())
            .collect(),
        generic_conditions: generic_condition_sigs(
            &method.type_params,
            &method.type_conditions,
            &type_params,
        ),
        params: method
            .params
            .iter()
            .map(|param| ParamSig {
                name: param.name.clone(),
                ty: param
                    .ty
                    .as_ref()
                    .map(|ty| convert_type_ref(ty, &type_params))
                    .unwrap_or(Ty::Unknown),
                variadic: param.variadic,
                has_initializer: param.initializer.is_some(),
            })
            .collect(),
        ret: method
            .return_type
            .as_ref()
            .map(|ty| convert_type_ref(ty, &type_params))
            .unwrap_or_else(Ty::unit),
        visibility: method.visibility,
        has_body: method.body.is_some(),
        getter: method.getter,
    }
}

fn enum_case_field_sig_ty(
    field: &FieldDecl,
    owner_fields: &[FieldSig],
    owner_type_params: &HashSet<String>,
) -> Ty {
    field
        .ty
        .as_ref()
        .map(|ty| convert_type_ref(ty, owner_type_params))
        .or_else(|| {
            owner_fields
                .iter()
                .find(|owner_field| owner_field.name == field.name)
                .map(|owner_field| owner_field.ty.clone())
        })
        .or_else(|| field.initializer.as_ref().and_then(infer_literal_type))
        .unwrap_or(Ty::Unknown)
}

fn type_sig_from_decl(decl: &TypeDecl) -> TypeSig {
    let owner_params = decl
        .type_params
        .iter()
        .map(|param| param.name.clone())
        .collect::<HashSet<_>>();

    let mut fields = Vec::new();
    let mut methods = HashMap::new();
    let mut enum_cases = HashMap::new();

    for member in &decl.members {
        match member {
            TypeMember::Field(field) => fields.push(FieldSig {
                from_mixin: false,
                name: field.name.clone(),
                ty: field
                    .ty
                    .as_ref()
                    .map(|ty| convert_type_ref(ty, &owner_params))
                    .or_else(|| field.initializer.as_ref().and_then(infer_literal_type))
                    .unwrap_or(Ty::Unknown),
                mutable: field.mutable,
                visibility: field.visibility,
                has_initializer: field.initializer.is_some(),
                variadic: false,
            }),
            TypeMember::Method(method) => {
                methods
                    .entry(method.name.clone())
                    .or_insert_with(Vec::new)
                    .push(function_sig_from_method(
                        method,
                        &decl
                            .type_params
                            .iter()
                            .map(|param| param.name.clone())
                            .collect::<Vec<_>>(),
                    ));
            }
            TypeMember::Case(case) => {
                let ctor_params = case
                    .fields
                    .iter()
                    .map(|field| FieldSig {
                        from_mixin: false,
                        name: field.name.clone(),
                        ty: enum_case_field_sig_ty(field, &fields, &owner_params),
                        mutable: field.mutable,
                        visibility: field.visibility,
                        has_initializer: field.initializer.is_some(),
                        variadic: false,
                    })
                    .collect::<Vec<_>>();
                let owner_param_names = decl
                    .type_params
                    .iter()
                    .map(|param| param.name.clone())
                    .collect::<Vec<_>>();
                let mut case_methods: HashMap<String, Vec<FunctionSig>> = HashMap::new();
                for method in &case.methods {
                    case_methods
                        .entry(method.name.clone())
                        .or_default()
                        .push(function_sig_from_method(method, &owner_param_names));
                }
                enum_cases.insert(
                    case.name.clone(),
                    EnumCaseSig {
                        params: ctor_params,
                        field_count: case.fields.len(),
                        result: Ty::Named(
                            decl.name.clone(),
                            decl.type_params
                                .iter()
                                .map(|param| Ty::TypeParam(param.name.clone()))
                                .collect(),
                        ),
                        methods: case_methods,
                    },
                );
            }
        }
    }

    TypeSig {
        kind: decl.kind,
        name: decl.name.clone(),
        module_id: String::new(),
        type_params: decl
            .type_params
            .iter()
            .map(|param| param.name.clone())
            .collect(),
        generic_conditions: generic_condition_sigs(
            &decl.type_params,
            &decl.type_conditions,
            &owner_params,
        ),
        with_bounds: decl
            .with_bounds
            .iter()
            .map(|bound| convert_type_ref(bound, &owner_params))
            .collect(),
        fields,
        methods,
        enum_cases,
        unpack: decl
            .unpack
            .as_ref()
            .map(|unpack| unpack.names.iter().map(|name| name.name.clone()).collect()),
    }
}

fn convert_type_ref(reference: &TypeRef, type_params: &HashSet<String>) -> Ty {
    match reference {
        TypeRef::Wildcard { .. } => Ty::Wildcard,
        TypeRef::Named { name, args, .. } => {
            if type_params.contains(name) {
                Ty::TypeParam(name.clone())
            } else if name == "Never" && args.is_empty() {
                Ty::Never
            } else {
                Ty::Named(
                    name.clone(),
                    args.iter()
                        .map(|arg| convert_type_ref(arg, type_params))
                        .collect(),
                )
            }
        }
        TypeRef::Record { fields, .. } => Ty::Record(
            fields
                .iter()
                .map(|field| (field.name.clone(), convert_type_ref(&field.ty, type_params)))
                .collect(),
        ),
        TypeRef::Function { params, ret, .. } => Ty::Function(
            params
                .iter()
                .map(|param| convert_type_ref(param, type_params))
                .collect(),
            Box::new(convert_type_ref(ret, type_params)),
        ),
        TypeRef::Union { members, .. } => Ty::union(
            members
                .iter()
                .map(|member| convert_type_ref(member, type_params)),
        ),
    }
}

fn infer_literal_type(expr: &Expr) -> Option<Ty> {
    match expr {
        Expr::Group { inner, .. } => infer_literal_type(inner),
        Expr::Integer { .. } => Some(Ty::int()),
        Expr::Float { .. } => Some(Ty::float()),
        Expr::Decimal { .. } => Some(Ty::named("Decimal")),
        Expr::String { .. } => Some(Ty::str()),
        Expr::Bool { .. } => Some(Ty::bool()),
        Expr::Unit { .. } => Some(Ty::unit()),
        Expr::ListLiteral { items, .. } => {
            let item = items.iter().fold(Ty::Unknown, |acc, item| {
                join_types(&acc, &infer_literal_type(item).unwrap_or(Ty::Unknown))
            });
            Some(Ty::Named("Vector".to_string(), vec![item]))
        }
        _ => None,
    }
}

fn type_ref_named_name(reference: &TypeRef) -> Option<&str> {
    match reference {
        TypeRef::Named { name, .. } => Some(name.as_str()),
        _ => None,
    }
}

fn is_list_type_ref(reference: &TypeRef) -> bool {
    matches!(reference, TypeRef::Named { name, args, .. } if name == "Vector" && args.len() == 1)
}

fn is_map_ty(ty: &Ty) -> bool {
    matches!(ty, Ty::Named(name, args) if name == "Map" && args.len() == 2)
}

fn is_list_or_map_ty(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::Named(name, args)
            if (name == "Vector" && args.len() == 1) || (name == "Map" && args.len() == 2)
    )
}

fn join_spread_map_types(expected: &Ty, spread_types: impl IntoIterator<Item = Ty>) -> Ty {
    let (mut key, mut value) = match expected {
        Ty::Named(name, args) if name == "Map" && args.len() == 2 => {
            (args[0].clone(), args[1].clone())
        }
        _ => (Ty::Unknown, Ty::Unknown),
    };
    for ty in spread_types {
        if let Ty::Named(name, args) = ty {
            if name == "Map" && args.len() == 2 {
                key = join_types(&key, &args[0]);
                value = join_types(&value, &args[1]);
            }
        }
    }
    Ty::Named("Map".to_string(), vec![key, value])
}

fn is_lifted_ty(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::Named(name, args)
            if (name == "Option" && args.len() == 1)
                || ((name == "Result" || name == "Either") && args.len() == 2)
    )
}

fn is_unit_ty(ty: &Ty) -> bool {
    matches!(ty, Ty::Named(name, args) if name == "Unit" && args.is_empty())
}

fn is_unit_type_ref(reference: &TypeRef) -> bool {
    matches!(reference, TypeRef::Named { name, args, .. } if name == "Unit" && args.is_empty())
}

fn unit_function_param_span(reference: &TypeRef) -> Option<crate::source::Span> {
    match reference {
        TypeRef::Function { params, .. } => params.iter().find_map(|param| {
            if is_unit_type_ref(param) {
                Some(param.span())
            } else {
                unit_function_param_span(param)
            }
        }),
        TypeRef::Named { args, .. } => args.iter().find_map(unit_function_param_span),
        TypeRef::Record { fields, .. } => fields
            .iter()
            .find_map(|field| unit_function_param_span(&field.ty)),
        TypeRef::Union { members, .. } => members.iter().find_map(unit_function_param_span),
        TypeRef::Wildcard { .. } => None,
    }
}

fn variadic_arg_ty(ty: &Ty) -> Option<Ty> {
    match ty {
        Ty::Named(name, args) if name == "Vector" && args.len() == 1 => args.first().cloned(),
        Ty::Unknown => Some(Ty::Unknown),
        _ => None,
    }
}

fn call_arg_expected_ty(variadic: bool, param_ty: &Ty, is_named_arg: bool) -> Ty {
    if variadic && !is_named_arg {
        variadic_arg_ty(param_ty).unwrap_or(Ty::Unknown)
    } else {
        param_ty.clone()
    }
}

fn call_arg_expected_ty_for_arg(variadic: bool, param_ty: &Ty, arg: &crate::ast::CallArg) -> Ty {
    if variadic && arg.name.is_none() && matches!(arg.value, Expr::Spread { .. }) {
        param_ty.clone()
    } else {
        call_arg_expected_ty(variadic, param_ty, arg.name.is_some())
    }
}

fn call_arg_value_expr(arg: &crate::ast::CallArg) -> &Expr {
    match &arg.value {
        Expr::Spread { value, .. } => value,
        _ => &arg.value,
    }
}

fn impl_target_type_params(reference: &TypeRef) -> Vec<String> {
    match reference {
        TypeRef::Named { args, .. } => args
            .iter()
            .filter_map(|arg| match arg {
                TypeRef::Named { name, args, .. } if args.is_empty() => Some(name.clone()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

struct ArgArrangement<'a> {
    slots: Vec<Vec<&'a crate::ast::CallArg>>,
    overflow: usize,
    missing_required: usize,
    conflicts: Vec<(String, bool, crate::source::Span)>,
}

fn arrange_param_args<'a>(
    params: &[ParamSig],
    args: &'a [crate::ast::CallArg],
) -> ArgArrangement<'a> {
    let mut slots = vec![Vec::new(); params.len()];
    let mut positional_index = 0usize;
    let mut overflow = 0usize;
    let mut conflicts = Vec::new();
    // Resolve explicit winners first; evaluation still follows the source arguments.
    for arg in args
        .iter()
        .filter(|arg| !arg.from_shape_spread)
        .chain(args.iter().filter(|arg| arg.from_shape_spread))
    {
        if let Some(name) = &arg.name {
            if let Some(index) = params.iter().position(|param| param.name == *name) {
                if slots[index].is_empty() {
                    slots[index].push(arg);
                } else if arg.from_shape_spread && !slots[index][0].from_shape_spread {
                    // Explicit arguments take precedence over every shape source.
                } else {
                    overflow += 1;
                    conflicts.push((
                        name.clone(),
                        arg.from_shape_spread && slots[index][0].from_shape_spread,
                        arg.span,
                    ));
                }
            } else {
                overflow += 1;
            }
            continue;
        }

        while positional_index < params.len()
            && !params[positional_index].variadic
            && !slots[positional_index].is_empty()
        {
            positional_index += 1;
        }
        if params.last().is_some_and(|param| param.variadic)
            && positional_index >= params.len().saturating_sub(1)
        {
            if let Some(slot) = slots.last_mut() {
                if slot.first().is_some_and(|arg| arg.name.is_some()) {
                    overflow += 1;
                } else {
                    slot.push(arg);
                }
            } else {
                overflow += 1;
            }
        } else if positional_index < params.len() {
            slots[positional_index].push(arg);
            if !params[positional_index].variadic {
                positional_index += 1;
            }
        } else {
            overflow += 1;
        }
    }

    let missing_required = params
        .iter()
        .enumerate()
        .filter(|(index, param)| {
            !param.variadic && !param.has_initializer && slots[*index].is_empty()
        })
        .count();

    ArgArrangement {
        slots,
        overflow,
        missing_required,
        conflicts,
    }
}

fn arrange_constructor_args<'a>(
    params: &[FieldSig],
    args: &'a [crate::ast::CallArg],
) -> ArgArrangement<'a> {
    let mut slots = vec![Vec::new(); params.len()];
    let mut positional_index = 0usize;
    let mut overflow = 0usize;
    let mut conflicts = Vec::new();
    for arg in args
        .iter()
        .filter(|arg| !arg.from_shape_spread)
        .chain(args.iter().filter(|arg| arg.from_shape_spread))
    {
        if let Some(name) = &arg.name {
            if let Some(index) = params.iter().position(|param| param.name == *name) {
                if slots[index].is_empty() {
                    slots[index].push(arg);
                } else if arg.from_shape_spread && !slots[index][0].from_shape_spread {
                } else {
                    overflow += 1;
                    conflicts.push((
                        name.clone(),
                        arg.from_shape_spread && slots[index][0].from_shape_spread,
                        arg.span,
                    ));
                }
            } else {
                overflow += 1;
            }
            continue;
        }

        while positional_index < params.len()
            && !params[positional_index].variadic
            && !slots[positional_index].is_empty()
        {
            positional_index += 1;
        }
        if params.last().is_some_and(|param| param.variadic)
            && positional_index >= params.len().saturating_sub(1)
        {
            if let Some(slot) = slots.last_mut() {
                if slot.first().is_some_and(|arg| arg.name.is_some()) {
                    overflow += 1;
                } else {
                    slot.push(arg);
                }
            } else {
                overflow += 1;
            }
        } else if positional_index < params.len() {
            slots[positional_index].push(arg);
            if !params[positional_index].variadic {
                positional_index += 1;
            }
        } else {
            overflow += 1;
        }
    }

    let missing_required = params
        .iter()
        .enumerate()
        .filter(|(index, param)| {
            !param.variadic && !param.has_initializer && slots[*index].is_empty()
        })
        .count();

    ArgArrangement {
        slots,
        overflow,
        missing_required,
        conflicts,
    }
}

fn call_uses_structural_record_arg(args: &[crate::ast::CallArg], uses_brace_syntax: bool) -> bool {
    uses_brace_syntax && has_single_record_literal_arg(args)
}

fn has_single_record_literal_arg(args: &[crate::ast::CallArg]) -> bool {
    matches!(
        args,
        [crate::ast::CallArg {
            from_shape_spread: false,
            name: None,
            value: Expr::RecordLiteral { .. },
            ..
        }]
    )
}

fn brace_record_constructor_args(args: &[crate::ast::CallArg]) -> Option<Vec<crate::ast::CallArg>> {
    let [
        crate::ast::CallArg {
            from_shape_spread: false,
            name: None,
            value: Expr::RecordLiteral { fields, values, .. },
            ..
        },
    ] = args
    else {
        return None;
    };

    if values.is_empty() && fields.iter().all(|field| field.name.is_some()) {
        return Some(fields.clone());
    }

    None
}

fn trailing_brace_call_has_lambda_arg(args: &[crate::ast::CallArg]) -> bool {
    let [
        crate::ast::CallArg {
            from_shape_spread: false,
            name: None,
            value,
            ..
        },
    ] = args
    else {
        return false;
    };

    match value {
        Expr::Lambda { .. } => true,
        Expr::Block { body, .. } => matches!(
            body.statements.as_slice(),
            [Stmt::Expr(crate::ast::ExprStmt {
                expr: Expr::Lambda { .. },
                ..
            })]
        ),
        _ => false,
    }
}

fn format_factory_help_args(args: &[crate::ast::CallArg]) -> Option<String> {
    if let [
        crate::ast::CallArg {
            from_shape_spread: false,
            name: None,
            value: Expr::RecordLiteral { fields, values, .. },
            ..
        },
    ] = args
    {
        if !fields.is_empty() {
            return fields
                .iter()
                .map(|field| {
                    Some(format!(
                        "{}: {}",
                        field.name.as_ref()?,
                        format_help_expr(&field.value)
                    ))
                })
                .collect::<Option<Vec<_>>>()
                .map(|items| items.join(", "));
        }
        return Some(
            values
                .iter()
                .map(format_help_expr)
                .collect::<Vec<_>>()
                .join(", "),
        );
    }

    args.iter()
        .map(|arg| {
            Some(match &arg.name {
                Some(name) => format!("{name}: {}", format_help_expr(&arg.value)),
                None => format_help_expr(&arg.value),
            })
        })
        .collect::<Option<Vec<_>>>()
        .map(|items| items.join(", "))
}

fn format_help_expr(expr: &Expr) -> String {
    match expr {
        Expr::Identifier { name, .. } => name.clone(),
        Expr::Integer { raw, .. } | Expr::Float { raw, .. } | Expr::Decimal { raw, .. } => {
            raw.clone()
        }
        Expr::String { raw, .. } if raw.starts_with('"') || raw.starts_with("raw\"") => raw.clone(),
        Expr::String { raw, .. } => format!("{raw:?}"),
        Expr::Bool { value, .. } => value.to_string(),
        Expr::Unit { .. } => "{}".to_string(),
        _ => "...".to_string(),
    }
}

fn expr_path_for_known_value(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Identifier { name, .. } => Some(vec![name.clone()]),
        Expr::Member { receiver, name, .. } => {
            let mut path = expr_path_for_known_value(receiver)?;
            path.push(name.clone());
            Some(path)
        }
        Expr::Group { inner, .. } => expr_path_for_known_value(inner),
        _ => None,
    }
}

fn substitute_type(ty: &Ty, subst: &HashMap<String, Ty>) -> Ty {
    match ty {
        Ty::Wildcard => Ty::Wildcard,
        Ty::Capture(id) => Ty::Capture(*id),
        Ty::TypeParam(name) => subst.get(name).cloned().unwrap_or_else(|| ty.clone()),
        Ty::Never => Ty::Never,
        Ty::Named(name, args) => Ty::Named(
            name.clone(),
            args.iter().map(|arg| substitute_type(arg, subst)).collect(),
        ),
        Ty::Union(members) => {
            Ty::union(members.iter().map(|member| substitute_type(member, subst)))
        }
        Ty::Record(fields) => Ty::Record(
            fields
                .iter()
                .map(|(name, ty)| (name.clone(), substitute_type(ty, subst)))
                .collect(),
        ),
        Ty::Function(params, ret) => Ty::Function(
            params
                .iter()
                .map(|param| substitute_type(param, subst))
                .collect(),
            Box::new(substitute_type(ret, subst)),
        ),
        Ty::Unknown => Ty::Unknown,
    }
}

fn substitute_generic_condition(
    condition: &GenericConditionSig,
    subst: &HashMap<String, Ty>,
) -> GenericConditionSig {
    match condition {
        GenericConditionSig::Bound { subject, bound } => GenericConditionSig::Bound {
            subject: substitute_type(subject, subst),
            bound: substitute_type(bound, subst),
        },
        GenericConditionSig::Equal { left, right } => GenericConditionSig::Equal {
            left: substitute_type(left, subst),
            right: substitute_type(right, subst),
        },
    }
}

fn generic_condition_contains_wildcard(condition: &GenericConditionSig) -> bool {
    match condition {
        GenericConditionSig::Bound { subject, bound } => {
            type_contains_wildcard(subject) || type_contains_wildcard(bound)
        }
        GenericConditionSig::Equal { left, right } => {
            type_contains_wildcard(left) || type_contains_wildcard(right)
        }
    }
}

fn type_contains_wildcard(ty: &Ty) -> bool {
    match ty {
        Ty::Wildcard | Ty::Capture(_) => true,
        Ty::Named(_, args) | Ty::Union(args) => args.iter().any(type_contains_wildcard),
        Ty::Record(fields) => fields.iter().any(|(_, ty)| type_contains_wildcard(ty)),
        Ty::Function(params, ret) => {
            params.iter().any(type_contains_wildcard) || type_contains_wildcard(ret)
        }
        Ty::TypeParam(_) | Ty::Never | Ty::Unknown => false,
    }
}

fn instantiate_function_sig(method: FunctionSig, subst: &HashMap<String, Ty>) -> FunctionSig {
    FunctionSig {
        type_params: method.type_params,
        reified_type_params: method.reified_type_params,
        generic_conditions: method
            .generic_conditions
            .into_iter()
            .map(|condition| substitute_generic_condition(&condition, subst))
            .collect(),
        params: method
            .params
            .into_iter()
            .map(|param| ParamSig {
                name: param.name,
                ty: substitute_type(&param.ty, subst),
                variadic: param.variadic,
                has_initializer: param.has_initializer,
            })
            .collect(),
        ret: substitute_type(&method.ret, subst),
        visibility: method.visibility,
        has_body: method.has_body,
        getter: method.getter,
    }
}

fn runtime_type_arg(ty: Ty) -> Ty {
    match ty {
        Ty::Unknown | Ty::Never => Ty::Wildcard,
        Ty::Capture(_) => Ty::Wildcard,
        other => other,
    }
}

fn runtime_value_type_arg(ty: Ty) -> Ty {
    match ty {
        Ty::Unknown | Ty::Never => Ty::Wildcard,
        Ty::Capture(_) => Ty::Wildcard,
        ty if ty.is_any() => Ty::Wildcard,
        other => other,
    }
}

fn type_contains_type_param(ty: &Ty) -> bool {
    match ty {
        Ty::Wildcard => false,
        Ty::Capture(_) => false,
        Ty::TypeParam(_) => true,
        Ty::Named(_, args) | Ty::Union(args) => args.iter().any(type_contains_type_param),
        Ty::Record(fields) => fields.iter().any(|(_, ty)| type_contains_type_param(ty)),
        Ty::Function(params, ret) => {
            params.iter().any(type_contains_type_param) || type_contains_type_param(ret)
        }
        Ty::Never | Ty::Unknown => false,
    }
}

fn type_contains_unresolved_constructor_type(ty: &Ty) -> bool {
    match ty {
        Ty::Unknown | Ty::Wildcard | Ty::Capture(_) => true,
        Ty::Named(_, args) | Ty::Union(args) => {
            args.iter().any(type_contains_unresolved_constructor_type)
        }
        Ty::Record(fields) => fields
            .iter()
            .any(|(_, ty)| type_contains_unresolved_constructor_type(ty)),
        Ty::Function(params, ret) => {
            params.iter().any(type_contains_unresolved_constructor_type)
                || type_contains_unresolved_constructor_type(ret)
        }
        Ty::Never | Ty::TypeParam(_) => false,
    }
}

fn materialize_type(ty: &Ty) -> Ty {
    materialize_type_with_scope(ty, &|_| false)
}

fn materialize_type_with_scope(ty: &Ty, in_scope: &impl Fn(&str) -> bool) -> Ty {
    let materialize = |ty: &Ty| materialize_type_with_scope(ty, in_scope);
    match ty {
        Ty::Wildcard => Ty::Wildcard,
        Ty::Capture(id) => Ty::Capture(*id),
        Ty::TypeParam(name) if in_scope(name) => ty.clone(),
        Ty::TypeParam(_) => Ty::Unknown,
        Ty::Never => Ty::Never,
        Ty::Named(name, args) => Ty::Named(name.clone(), args.iter().map(materialize).collect()),
        Ty::Union(members) => Ty::union(members.iter().map(materialize)),
        Ty::Record(fields) => Ty::Record(
            fields
                .iter()
                .map(|(name, ty)| (name.clone(), materialize(ty)))
                .collect(),
        ),
        Ty::Function(params, ret) => Ty::Function(
            params.iter().map(materialize).collect(),
            Box::new(materialize(ret)),
        ),
        Ty::Unknown => Ty::Unknown,
    }
}

fn type_arg_refs_from_expr(expr: &Expr) -> Option<Vec<TypeRef>> {
    match expr {
        Expr::ExprList { items, .. } => items.iter().map(type_ref_from_expr).collect(),
        Expr::Group { inner, .. } => type_arg_refs_from_expr(inner),
        _ => Some(vec![type_ref_from_expr(expr)?]),
    }
}

fn type_ref_from_expr(expr: &Expr) -> Option<TypeRef> {
    match expr {
        Expr::ListLiteral { items, span } if items.len() == 1 => Some(TypeRef::Named {
            name: "Vector".to_string(),
            args: vec![type_ref_from_expr(&items[0])?],
            span: *span,
        }),
        Expr::Identifier { name, span } => Some(TypeRef::Named {
            name: name.clone(),
            args: Vec::new(),
            span: *span,
        }),
        Expr::Member { span, .. } => Some(TypeRef::Named {
            name: expr_path_for_known_value(expr)?.join("."),
            args: Vec::new(),
            span: *span,
        }),
        Expr::Index {
            receiver,
            index,
            span,
            ..
        } => {
            let TypeRef::Named { name, .. } = type_ref_from_expr(receiver)? else {
                return None;
            };
            Some(TypeRef::Named {
                name,
                args: type_arg_refs_from_expr(index)?,
                span: *span,
            })
        }
        Expr::Group { inner, .. } => type_ref_from_expr(inner),
        _ => None,
    }
}

fn callable_name_for_diagnostic(expr: &Expr) -> String {
    match expr {
        Expr::Identifier { name, .. } => name.clone(),
        Expr::Member { name, .. } => name.clone(),
        Expr::Index { receiver, .. } => callable_name_for_diagnostic(receiver),
        Expr::Group { inner, .. } => callable_name_for_diagnostic(inner),
        _ => "callee".to_string(),
    }
}

fn is_assignable(actual: &Ty, expected: &Ty) -> bool {
    if matches!(expected, Ty::Wildcard) {
        return true;
    }
    if matches!(actual, Ty::Unknown) || matches!(expected, Ty::Unknown) {
        return true;
    }
    if expected.is_any() {
        return true;
    }
    if matches!(actual, Ty::Never) {
        return true;
    }
    if actual == expected {
        return true;
    }
    if let Ty::Union(expected_members) = expected {
        return match actual {
            Ty::Union(actual_members) => actual_members.iter().all(|actual_member| {
                expected_members
                    .iter()
                    .any(|expected_member| is_assignable(actual_member, expected_member))
            }),
            actual => expected_members
                .iter()
                .any(|expected_member| is_assignable(actual, expected_member)),
        };
    }
    if let Ty::Union(actual_members) = actual {
        return actual_members
            .iter()
            .all(|actual_member| is_assignable(actual_member, expected));
    }
    match (actual, expected) {
        (Ty::Never, Ty::Never) => true,
        (Ty::Wildcard, Ty::Wildcard) => true,
        (Ty::Capture(left), Ty::Capture(right)) => left == right,
        (Ty::TypeParam(left), Ty::TypeParam(right)) => left == right,
        (Ty::Named(left, left_args), Ty::Named(right, right_args)) => {
            (left == right
                && left_args.len() == right_args.len()
                && type_args_assignable(left, left_args, right_args))
                || enum_case_view_parts(left).is_some_and(|(owner, _)| {
                    owner == right
                        && left_args.len() == right_args.len()
                        && type_args_assignable(owner, left_args, right_args)
                })
        }
        (Ty::Record(left), Ty::Record(right)) => {
            left.len() == right.len()
                && right.iter().all(|(name, right_ty)| {
                    left.iter()
                        .find(|(left_name, _)| left_name == name)
                        .is_some_and(|(_, left_ty)| is_assignable(left_ty, right_ty))
                })
        }
        (Ty::Function(left_params, left_ret), Ty::Function(right_params, right_ret)) => {
            left_params.len() == right_params.len()
                && left_params
                    .iter()
                    .zip(right_params.iter())
                    .all(|(left, right)| is_assignable(right, left))
                && is_assignable(left_ret, right_ret)
        }
        _ => false,
    }
}

/// The static type of a freshly constructed alternative: the alternative
/// itself, so its fields and members are reachable without narrowing. The
/// lifted core unions keep their union type, because `Some`, `Ok`, `Left` and
/// their siblings are the literals of `T?`, `Result` and `Either`, which the
/// lifting operators consume as a whole.
fn enum_case_constructed_type(case_name: &str, result: Ty) -> Ty {
    match result {
        Ty::Named(owner, args) if !is_lifted_union_name(&owner) => {
            let case_name = case_name.rsplit('.').next().unwrap_or(case_name);
            Ty::Named(enum_case_view_name(&owner, case_name), args)
        }
        other => other,
    }
}

fn is_lifted_union_name(name: &str) -> bool {
    matches!(name, "Option" | "Result" | "Either")
}

/// The union an alternative view belongs to; other types are returned as is.
fn enum_case_owner_type(ty: &Ty) -> Ty {
    match ty {
        Ty::Named(name, args) => match enum_case_view_parts(name) {
            Some((owner, _)) => Ty::Named(owner.to_string(), args.clone()),
            None => ty.clone(),
        },
        other => other.clone(),
    }
}

fn enum_case_view_name(owner: &str, case_name: &str) -> String {
    format!("{owner}::{case_name}")
}

fn enum_case_view_parts(name: &str) -> Option<(&str, &str)> {
    let (owner, case_name) = name.split_once("::")?;
    (!owner.is_empty() && !case_name.is_empty()).then_some((owner, case_name))
}

fn capture_id(ty: &Ty) -> Option<usize> {
    match ty {
        Ty::Capture(id) => Some(*id),
        _ => None,
    }
}

fn wildcard_capture_labels(type_name: &str, args: &[Ty]) -> Vec<Option<String>> {
    let rendered_args = args.iter().map(Ty::describe).collect::<Vec<_>>();
    let rendered = |index: usize| -> String {
        let mut parts = rendered_args.clone();
        if let Some(slot) = parts.get_mut(index) {
            *slot = "_".to_string();
        }
        format!("{type_name}[{}]", parts.join(", "))
    };

    args.iter()
        .enumerate()
        .map(|(index, arg)| {
            if !matches!(arg, Ty::Wildcard) {
                return None;
            }
            match (type_name, index, args.len()) {
                ("Vector" | "LinkedList" | "Array" | "Set", 0, 1) => {
                    Some(format!("captured element type of {}", rendered(index)))
                }
                ("Map", 0, 2) => Some(format!("captured key type of {}", rendered(index))),
                ("Map", 1, 2) => Some(format!("captured value type of {}", rendered(index))),
                _ => Some(format!(
                    "captured type argument {} of {}",
                    index + 1,
                    rendered(index)
                )),
            }
        })
        .collect()
}

fn type_args_assignable(type_name: &str, actual_args: &[Ty], expected_args: &[Ty]) -> bool {
    if is_reflection_metadata_type(type_name) {
        return actual_args
            .iter()
            .zip(expected_args.iter())
            .all(|(actual, expected)| matches!(expected, Ty::Wildcard) || actual == expected);
    }

    if generic_type_is_covariant(type_name) {
        return actual_args
            .iter()
            .zip(expected_args.iter())
            .all(|(actual, expected)| is_assignable(actual, expected));
    }

    // A generic value may expose mutation through its own API. Keep type
    // arguments invariant unless the type has an explicitly audited read-only
    // contract, so aliases cannot widen the type of writable storage.
    actual_args
        .iter()
        .zip(expected_args.iter())
        .all(|(actual, expected)| {
            matches!(expected, Ty::Wildcard)
                || (is_assignable(actual, expected) && is_assignable(expected, actual))
        })
}

fn generic_type_is_covariant(type_name: &str) -> bool {
    matches!(
        type_name,
        "Iterable" | "Iterator" | "Option" | "Result" | "Either"
    )
}

fn upsert_shape_field(fields: &mut Vec<(String, Ty)>, name: String, ty: Ty) {
    if let Some((_, existing_ty)) = fields.iter_mut().find(|(field, _)| field == &name) {
        *existing_ty = ty;
    } else {
        fields.push((name, ty));
    }
}

fn is_reflection_metadata_type(name: &str) -> bool {
    matches!(
        name,
        "Type"
            | "ClassType"
            | "ShapeType"
            | "UnionType"
            | "InterfaceType"
            | "ObjectType"
            | "AnnotationType"
    )
}

fn join_types(left: &Ty, right: &Ty) -> Ty {
    if matches!(left, Ty::Unknown) {
        return right.clone();
    }
    if matches!(right, Ty::Unknown) {
        return left.clone();
    }
    if is_assignable(left, right) {
        return right.clone();
    }
    if is_assignable(right, left) {
        return left.clone();
    }
    // Two alternatives of one union meet at the union itself.
    if let (Ty::Named(left_name, left_args), Ty::Named(right_name, right_args)) = (left, right)
        && let Some((left_owner, _)) = enum_case_view_parts(left_name)
        && let Some((right_owner, _)) = enum_case_view_parts(right_name)
        && left_owner == right_owner
        && left_args.len() == right_args.len()
    {
        return Ty::Named(
            left_owner.to_string(),
            left_args
                .iter()
                .zip(right_args.iter())
                .map(|(left, right)| join_types(left, right))
                .collect(),
        );
    }
    Ty::union([left.clone(), right.clone()])
}

fn join_many_types(items: &[Ty]) -> Ty {
    let mut out = Ty::Unknown;
    for item in items {
        out = join_types(&out, item);
    }
    out
}

fn runtime_type_ref_has_arguments(reference: &TypeRef) -> bool {
    match reference {
        TypeRef::Named { args, .. } => !args.is_empty(),
        TypeRef::Record { fields, .. } => fields
            .iter()
            .any(|field| runtime_type_ref_has_arguments(&field.ty)),
        TypeRef::Function { params, ret, .. } => {
            params.iter().any(runtime_type_ref_has_arguments) || runtime_type_ref_has_arguments(ret)
        }
        TypeRef::Union { .. } => true,
        TypeRef::Wildcard { .. } => false,
    }
}

fn module_alias_and_member(expr: &Expr) -> Option<(String, String)> {
    let path = expr_path_for_known_value(expr)?;
    let (alias, member) = path.split_first()?;
    (!member.is_empty()).then(|| (alias.clone(), member.join(".")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SourceFile, lex, parse_program};
    use std::fs;

    fn parse_inline(src: &str) -> Program {
        let file = SourceFile::new("test.lum", src);
        let lexed = lex(&file);
        assert!(lexed.diagnostics.is_empty(), "{:#?}", lexed.diagnostics);
        let parsed = parse_program(&lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
        parsed.program.expect("program")
    }

    fn workspace_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .canonicalize()
            .expect("workspace root")
    }

    #[test]
    fn generic_collection_construction_prefers_type_over_companion() {
        let program = parse_inline(
            r#"
fn iterator[T]() -> Iterator[T] = Vector[T]().iterator()
fn main() -> Unit {
    values = Vector[Int]()
    selected = Set[Int]()
    println(values.size, selected.size)
}
"#,
        );
        let checked = check_program(&program);
        assert!(checked.diagnostics.is_empty(), "{:#?}", checked.diagnostics);
    }

    #[test]
    fn ordinary_stdlib_factories_infer_declared_supertypes() {
        let program = parse_inline(
            r#"
interface Parent[T] {}
interface Child[T] with Parent[T] {}
class Concrete with Child[Int] {}
fn convert[T](value Parent[T]) -> Vector[T] = Vector[T]()
fn dependent[S, T when S with Parent[T]](value S) -> Vector[T] = Vector[T]()
fn main() -> Unit {}
"#,
        );
        let world = World::from_program(&program);
        let mut checker = Checker::new(&world, world.root_module.as_ref().unwrap());
        for (source, expected) in [
            ("Vector.from([1, 2])", Ty::list(Ty::int())),
            (
                "Array.from([1, 2])",
                Ty::Named("Array".into(), vec![Ty::int()]),
            ),
            (
                "Set.from(Some(1))",
                Ty::Named("Set".into(), vec![Ty::int()]),
            ),
            (
                "Vector.from([\"one\": 1])",
                Ty::list(Ty::Named("Entry".into(), vec![Ty::str(), Ty::int()])),
            ),
            ("convert(Concrete())", Ty::list(Ty::int())),
            ("dependent(Concrete())", Ty::list(Ty::int())),
            (
                "Vector.from([1]).map(value => value.toStr())",
                Ty::list(Ty::str()),
            ),
        ] {
            let expression = parse_inline(&format!("fn expression() = {source}"));
            let Item::Function(function) = &expression.items[0] else {
                panic!("expression")
            };
            let CallableBody::Expr(expression) = &function.body else {
                panic!("expression body")
            };
            assert_eq!(checker.check_expr(expression), expected, "{source}");
            assert!(
                checker.diagnostics.is_empty(),
                "{source}: {:#?}",
                checker.diagnostics
            );
        }
    }

    #[test]
    fn collection_results_are_stdlib_shapes_with_unpack_contracts() {
        let program = parse_inline(
            r#"
fn take[K, V](entry Entry[K, V]) -> K = entry.key
fn main {
    let (name, number) = ["a", "b"].zip([1, 2])[0]
    let (item, index) = ["a"].zipWithIndex()[0]
    for (key, value) <- ["x": 1] {
        println(key, value, name, number, item, index)
    }
    let { left, right } = Zipped(1, "one")
    println(left, right)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let world = World::from_program(&program);
        let mut checker = Checker::new(&world, world.root_module.as_ref().unwrap());
        let entry = Ty::Named("Entry".into(), vec![Ty::str(), Ty::int()]);
        for (source, expected) in [
            (
                "[\"a\"].zip([1])",
                Ty::list(Ty::Named("Zipped".into(), vec![Ty::str(), Ty::int()])),
            ),
            (
                "[\"a\"].zipWithIndex()",
                Ty::list(Ty::Named("Indexed".into(), vec![Ty::str()])),
            ),
            ("[\"a\": 1].entries()", Ty::list(entry.clone())),
            (
                "[\"a\": 1]",
                Ty::Named("Map".into(), vec![Ty::str(), Ty::int()]),
            ),
            // An anonymous shape binds the open type arguments of a shape.
            (
                "Map({ key: \"a\", value: 1 })",
                Ty::Named("Map".into(), vec![Ty::str(), Ty::int()]),
            ),
            ("take({ key: \"a\", value: 1 })", Ty::str()),
            ("Entry(\"a\", 1)", entry.clone()),
        ] {
            let expression = parse_inline(&format!("fn expression() = {source}"));
            let Item::Function(function) = &expression.items[0] else {
                panic!("expression")
            };
            let CallableBody::Expr(expression) = &function.body else {
                panic!("expression body")
            };
            assert_eq!(checker.check_expr(expression), expected, "{source}");
            assert!(
                checker.diagnostics.is_empty(),
                "{source}: {:#?}",
                checker.diagnostics
            );
        }
    }

    #[test]
    fn ordinary_stdlib_factories_preserve_context_and_named_arguments() {
        let program = parse_inline(
            r#"
fn consume(values [[Int]]) -> Unit = {}
fn main() -> Unit {
    nested [[Int]] = Vector.fill(value: [], length: 2)
    generated Array[[Int]] = Array.generate(generator: (index => []), length: 2)
    conditional [Int]? = Option.when(value: [], condition: true)
    copied [Int] = Vector.from(values: [])
    consume(Vector.generate(2, index => []))
    println(1, true, nested)
    print(value: [1, true])
}
"#,
        );
        let checked = check_program(&program);
        assert!(checked.diagnostics.is_empty(), "{:#?}", checked.diagnostics);
    }

    #[test]
    fn ordinary_stdlib_calls_validate_names_counts_and_types() {
        for source in [
            "fn main() -> Unit { Vector.fill(misspelled: 1, value: 2) }",
            "fn main() -> Unit { Vector.generate(1) }",
            "fn main() -> Unit { Vector.fill(\"bad\", 2) }",
            "fn main() -> Unit { Option.when(1, 2) }",
            "fn main() -> Unit { panic(misspelled: 1) }",
            "fn main() -> Unit { println(misspelled: 1) }",
        ] {
            let checked = check_program(&parse_inline(source));
            assert!(
                checked.diagnostics.iter().any(|diagnostic| matches!(
                    diagnostic.code,
                    "unknown_argument_name" | "invalid_argument_count" | "invalid_argument_type"
                )),
                "{source}: {:#?}",
                checked.diagnostics
            );
        }
    }

    #[test]
    fn checks_simple_function_program() {
        let program = parse_inline(
            r#"
fn add(left Int, right Int) -> Int = left + right

fn main() -> Int {
    value Int = add(1, 2)
    return value
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_stateless_mixins_and_rejects_unsafe_composition() {
        let accepted = check_path(workspace_root().join("examples/features/mixins.lum")).unwrap();
        assert!(
            accepted.diagnostics.is_empty(),
            "{:#?}",
            accepted.diagnostics
        );
        let cases = [
            (
                "mixin_member_conflict",
                "mixin A { value -> Int = 1 }\nmixin B { value -> Int = 2 }\nclass C { mix A\nmix B }",
            ),
            (
                "incompatible_mixin_override",
                "mixin A { value -> Bool = true }\nclass C { mix A\nvalue -> Int = 1 }",
            ),
            (
                "mixin_member_kind_mismatch",
                "mixin A { value -> Int = 1 }\nclass C { mix A\nfn value() -> Int = 2 }",
            ),
            (
                "mixin_member_kind_mismatch",
                "mixin A { value -> Int = 1 }\nclass C { mix A\nvalue Int }",
            ),
            (
                "missing_mixin_requirement",
                "interface Sized { size -> Int }\nmixin A with Sized { nonEmpty -> Bool = this.size > 0 }\nclass C { mix A }",
            ),
            ("invalid_mixin_use", "class A {}\nclass C { mix A }"),
            (
                "duplicate_mixin_use",
                "mixin A {}\nclass C { mix A\nmix A }",
            ),
            ("mixin_not_a_type", "mixin A {}\nfn f(value A) {}"),
            ("mixin_not_a_type", "mixin A {}\ntype Alias = A"),
            (
                "invalid_mixin_construction",
                "mixin A {}\nfn main() { value = A() }",
            ),
            (
                "mixin_not_a_type",
                "mixin A {}\nfn main() { value = typeOf[A] }",
            ),
            (
                "invalid_type_argument_count",
                "mixin A[T] {}\nclass C { mix A }",
            ),
            (
                "incompatible_mixin_requirement",
                "interface Readable { fn read() -> Str }\nmixin A with Readable { fn text() -> Str = this.read() }\nclass C with Readable { mix A\nfn read() -> Int = 1 }",
            ),
            (
                "assign_immutable",
                "interface Sized { size -> Int }\nmixin A with Sized { fn update() { this.size := 1 } }",
            ),
            (
                "mixin_not_a_type",
                "mixin A {}\nfn main() { callback = (value A) => value }",
            ),
            (
                "mixin_not_a_value",
                "mixin A { fn value() -> Int = 1 }\nfn main() { value = A.value() }",
            ),
        ];
        for (code, source) in cases {
            let result = check_program(&parse_inline(source));
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == code),
                "expected {code} for {source}: {:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn checks_mixin_aliases_and_keeps_conflict_resolution_explicit() {
        let accepted =
            check_path(workspace_root().join("examples/features/mixin_aliases.lum")).unwrap();
        assert!(
            accepted.diagnostics.is_empty(),
            "{:#?}",
            accepted.diagnostics
        );
        for (code, source) in [
            (
                "duplicate_mixin_alias",
                "mixin A {}\nmixin B {}\nclass C { mix A as parts\nmix B as parts }",
            ),
            (
                "mixin_alias_conflict",
                "mixin A {}\nclass C { mix A as parts\nparts Int = 1 }",
            ),
            (
                "mixin_alias_conflict",
                "mixin A { fn parts() {} }\nclass C { mix A as parts }",
            ),
            (
                "mixin_alias_conflict",
                "mixin A {}\nclass C { mix A as this }",
            ),
            (
                "unknown_member",
                "mixin A {}\nclass C { mix A as parts\nfn f() -> Int = parts.missing() }",
            ),
            (
                "invalid_mixin_alias_value",
                "mixin A {}\nclass C { mix A as parts\nfn f() -> Any = parts }",
            ),
            (
                "unknown_member",
                "mixin A {}\nclass C { mix A as parts }\nfn f(value C) -> Any = value.parts",
            ),
            (
                "mixin_member_conflict",
                "mixin A { fn f() -> Int = 1 }\nmixin B { fn f() -> Int = 2 }\nclass C { mix A as a\nmix B as b }",
            ),
        ] {
            let result = check_program(&parse_inline(source));
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == code),
                "expected {code} for {source}: {:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn mixin_aliases_do_not_capture_explicit_type_arguments() {
        let accepted =
            check_path(workspace_root().join("examples/issues/mixin_alias_type_arguments.lum"))
                .unwrap();
        assert!(
            accepted.diagnostics.is_empty(),
            "{:#?}",
            accepted.diagnostics
        );
        let ordinary_name = check_program(&parse_inline(
            "fn main() {\n__lume_mixin_alias_value_Int = 42\nassert(__lume_mixin_alias_value_Int == 42)\n}",
        ));
        assert!(
            ordinary_name.diagnostics.is_empty(),
            "{:#?}",
            ordinary_name.diagnostics
        );
    }

    #[test]
    fn mixin_aliases_are_not_values_in_ambiguous_bracket_expressions() {
        for source in [
            "mixin Parts {}\nclass Host {\nmix Parts as Int\nfn run() -> Int = [42][Int]\n}",
            "mixin Parts {}\nclass Host {\nmix Parts as T\nfn run() {\nvalues = [42]\nvalues[T] := 0\n}\n}",
            "mixin Parts {}\nclass Host {\nmix Parts as Int\nfn run() -> Int {\nhandlers [fn() -> Int] = [{ => 42 }]\nhandlers[Int]()\n}\n}",
            "mixin Parts { fn identity[T](value T) -> T = value }\nclass Host {\nmix Parts as Int\nfn run() -> Int = Int.identity[Int](Int)\n}",
        ] {
            let result = check_program(&parse_inline(source));
            let diagnostic = result
                .diagnostics
                .iter()
                .find(|diagnostic| diagnostic.code == "invalid_mixin_alias_value")
                .unwrap_or_else(|| {
                    panic!(
                        "expected alias-value error for {source}: {:#?}",
                        result.diagnostics
                    )
                });
            assert!(!diagnostic.message.contains("__lume_mixin_alias_value:"));
        }
    }

    #[test]
    fn anonymous_object_members_shadow_enclosing_mixin_aliases() {
        let accepted = check_path(
            workspace_root().join("examples/issues/mixin_alias_anonymous_object_members.lum"),
        )
        .unwrap();
        assert!(
            accepted.diagnostics.is_empty(),
            "{:#?}",
            accepted.diagnostics
        );

        for source in [
            "mixin Parts {}\nclass Host {\nmix Parts as p\nfn run() -> Int {\nobj = object {\np Int = 40\ncopy Int = p + 2\nfn read() -> Int = copy\n}\nobj.read()\n}\n}",
            "mixin Parts {}\nclass Host {\nmix Parts as p\nfn run() {\nobj = object {\np Int = 1\nfn read() -> Int {\nnested = object {\np Int = 42\nfn read() -> Int = p\n}\nnested.read()\n}\n}\n}\n}",
        ] {
            let result = check_program(&parse_inline(source));
            assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        }

        for source in [
            "mixin Parts {}\nclass Host {\nmix Parts as p\nfn run() {\nobj = object { fn read() -> Any = p }\n}\n}",
            "mixin Parts {}\nclass Host {\nmix Parts as p\nfn run() {\nobj = object { p Int = p }\n}\n}",
            "mixin Parts {}\nclass Host {\nmix Parts as p\nfn run() {\nobj = object {\ncopy Int = p\np Int = 42\n}\n}\n}",
            "mixin Parts {}\nclass Host {\nmix Parts as p\nfn run() {\nobj = object { p Int = 42 }\nvalue = p\n}\n}",
        ] {
            let result = check_program(&parse_inline(source));
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "invalid_mixin_alias_value"),
                "expected invalid_mixin_alias_value for {source}: {:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn checks_mixin_constructor_contracts_and_initialization_boundaries() {
        let accepted =
            check_path(workspace_root().join("examples/features/mixin_constructors.lum")).unwrap();
        assert!(
            accepted.diagnostics.is_empty(),
            "{:#?}",
            accepted.diagnostics
        );
        for (code, source) in [
            (
                "invalid_argument_count",
                "mixin Parts { value Int }\nclass Owner { mix Parts }",
            ),
            (
                "invalid_argument_type",
                "mixin Parts { value Int }\nclass Owner { mix Parts(\"wrong\") }",
            ),
            (
                "invalid_argument_count",
                "mixin Parts { first Int = 1\nlast Int }\nclass Owner { mix Parts(2) }",
            ),
            (
                "no_matching_overload",
                "mixin Parts { value Int }\nclass Owner { mix Parts { typo: 1 } }",
            ),
            (
                "missing_non_public_field_initializer",
                "mixin Parts { private value Int }\nclass Owner { mix Parts }",
            ),
            (
                "uninitialized_field",
                "mixin Parts { private value Int\nnew() {} }\nclass Owner { mix Parts }",
            ),
            (
                "mixin_member_conflict",
                "mixin Parts { value Int = 1 }\nclass Owner { value Int = 2\nmix Parts }",
            ),
            (
                "mixin_member_conflict",
                "mixin First { value Int = 1 }\nmixin Second { value Int = 2 }\nclass Owner { mix First\nmix Second }",
            ),
            (
                "uninitialized_mixin_argument",
                "mixin Parts { value Int }\nclass Owner { base Int\nmix Parts(this.base)\nnew() { this.base = 1 } }",
            ),
            (
                "uninitialized_mixin_argument",
                "mixin First { value Int }\nmixin Second { later Int = 2 }\nclass Owner { mix First(this.later)\nmix Second }",
            ),
            (
                "constructor_delegation_cycle",
                "mixin Parts { new() = this() }\nclass Owner { mix Parts }",
            ),
            (
                "invalid_mixin_construction",
                "mixin Parts { value Int }\nfn main() { parts = Parts(1) }",
            ),
            (
                "invalid_argument_count",
                "mixin Parts { value Int = 1 }\nclass Owner { mix Parts }\nfn main() { owner = Owner(2) }",
            ),
        ] {
            let result = check_program(&parse_inline(source));
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == code),
                "expected {code} for {source}: {:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn bare_union_alternatives_require_unique_scope_resolution() {
        let ambiguous = parse_inline(
            r#"
type ConnectionState = object Ready {} | object Closed {}
type JobState = object Ready {} | object Running {}

fn main() -> Unit {
    value ConnectionState = ConnectionState.Ready
    other = Ready
    match value {
        case Ready => {}
        case ConnectionState.Closed => {}
    }
}
"#,
        );
        let result = check_program(&ambiguous);
        let ambiguities = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "ambiguous_union_alternative")
            .count();
        assert_eq!(ambiguities, 2, "{:#?}", result.diagnostics);

        let qualified = parse_inline(
            r#"
type ConnectionState = object Ready {} | object Closed {}
type JobState = object Ready {} | object Running {}

fn main() -> Unit {
    connection ConnectionState = ConnectionState.Ready
    job JobState = JobState.Ready
    match connection {
        case ConnectionState.Ready => {}
        case ConnectionState.Closed => {}
    }
}
"#,
        );
        let result = check_program(&qualified);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_invalid_known_addition_operands_without_cascading_unknowns() {
        let invalid = parse_inline(
            r#"
fn broken() -> Int = true + false
"#,
        );
        let invalid_result = check_program(&invalid);
        assert_eq!(
            invalid_result.diagnostics.len(),
            1,
            "{:#?}",
            invalid_result.diagnostics
        );
        assert!(
            invalid_result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_binary_operand"
                    && diagnostic.message.contains("Bool")
                    && diagnostic.message.contains("operator '+'")
            }),
            "{:#?}",
            invalid_result.diagnostics
        );

        let unknown = parse_inline(
            r#"
fn broken() -> Int = missing + false
"#,
        );
        let unknown_result = check_program(&unknown);
        assert!(
            unknown_result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "undefined_name"),
            "{:#?}",
            unknown_result.diagnostics
        );
        assert!(
            unknown_result
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != "invalid_binary_operand"),
            "{:#?}",
            unknown_result.diagnostics
        );
    }

    #[test]
    fn checks_complete_signed_integer_literal_boundary() {
        let valid = parse_inline(
            r#"
fn maximum() -> Int = 9223372036854775807
fn minimum() -> Int = -9223372036854775808
"#,
        );
        let valid_result = check_program(&valid);
        assert!(
            valid_result.diagnostics.is_empty(),
            "{:#?}",
            valid_result.diagnostics
        );

        let invalid = parse_inline(
            r#"
fn tooHigh() -> Int = 9223372036854775808
fn tooLow() -> Int = -9223372036854775809
"#,
        );
        let invalid_result = check_program(&invalid);
        let range_errors = invalid_result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "integer_literal_out_of_range")
            .collect::<Vec<_>>();
        assert_eq!(range_errors.len(), 2, "{:#?}", invalid_result.diagnostics);
        assert!(
            range_errors
                .iter()
                .any(|diagnostic| diagnostic.message.contains("9223372036854775808")),
            "{:#?}",
            invalid_result.diagnostics
        );
        assert!(
            range_errors
                .iter()
                .any(|diagnostic| diagnostic.message.contains("-9223372036854775809")),
            "{:#?}",
            invalid_result.diagnostics
        );
    }

    #[test]
    fn preserves_compatible_user_defined_addition() {
        let program = parse_inline(
            r#"
class Pair {
    left Int
    right Int

    fn +(other Pair) -> Pair = Pair(left + other.left, right + other.right)
}

fn combine(left Pair, right Pair) -> Pair = left + right
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn function_parameters_are_contravariant_and_returns_are_covariant() {
        let program = parse_inline(
            r#"
fn ignore(value Any) -> Str = "ignored"

fn main() -> Unit {
    acceptsAny fn(Any) -> Str = ignore
    acceptsStr fn(Str) -> Any = acceptsAny
    result Any = acceptsStr("value")
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_function_assignment_with_a_narrower_actual_parameter() {
        let program = parse_inline(
            r#"
fn textLength(value Str) -> Int = value.size

fn main() -> Unit {
    onlyText fn(Str) -> Int = textLength
    anyValue fn(Any) -> Int = onlyText
    println(anyValue(123))
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(result.diagnostics.len(), 1, "{:#?}", result.diagnostics);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_binding_type"
                    && diagnostic.message.contains("fn(Str) -> Int")
                    && diagnostic.message.contains("fn(Any) -> Int")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_unsafe_function_parameter_variance_inside_a_collection() {
        let program = parse_inline(
            r#"
fn textLength(value Str) -> Int = value.size

fn main() -> Unit {
    onlyText [fn(Str) -> Int] = [textLength]
    anyValue [fn(Any) -> Int] = onlyText
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(result.diagnostics.len(), 1, "{:#?}", result.diagnostics);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_binding_type"
                    && diagnostic.message.contains("Vector[fn(Str) -> Int]")
                    && diagnostic.message.contains("Vector[fn(Any) -> Int]")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_widening_existing_mutable_generic_aliases() {
        let program = parse_inline(
            r#"
class Cell[T] {
    var value T
}

fn main() -> Unit {
    integers [Int] = [1]
    arbitrary [Any] = integers

    original Cell[Int] = Cell(1)
    widened Cell[Any] = original
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(result.diagnostics.len(), 2, "{:#?}", result.diagnostics);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_binding_type"
                    && diagnostic.message.contains("Vector[Int]")
                    && diagnostic.message.contains("Vector[Any]")
            }),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_binding_type"
                    && diagnostic.message.contains("Cell[Int]")
                    && diagnostic.message.contains("Cell[Any]")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_fresh_wider_generic_values_and_read_only_views() {
        let program = parse_inline(
            r#"
class Cell[T] {
    var value T
}

fn main() -> Unit {
    arbitrary [Any] = [1]
    arbitrary.add("valid")

    fresh Cell[Any] = Cell(1)

    integers [Int] = [1]
    exact Iterable[Int] = integers
    wider Iterable[Any] = integers
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_api_signatures_that_expose_less_visible_types() {
        let program = parse_inline(
            r#"
class FileDetails {
    value Int
}

internal class ModuleDetails {
    value Int
}

public fn inspect(value ModuleDetails) -> FileDetails = FileDetails(value.value)
internal fn share(value ModuleDetails) -> ModuleDetails = value
internal fn leak(value FileDetails) -> FileDetails = value

public type ExposedDetails = FileDetails

public class Api {
    details ModuleDetails
    private cached FileDetails = FileDetails(0)

    fn read(value ModuleDetails) -> ModuleDetails = value
    private fn helper(value FileDetails) -> FileDetails = value
}

class LocalApi {
    fn read(value FileDetails) -> FileDetails = value
}
"#,
        );
        let result = check_program(&program);
        let visibility_errors = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "inaccessible_type_in_api")
            .collect::<Vec<_>>();
        assert_eq!(visibility_errors.len(), 8, "{:#?}", result.diagnostics);
        assert!(
            visibility_errors.iter().any(|diagnostic| {
                diagnostic.message.contains("public API function 'inspect'")
                    && diagnostic.message.contains("internal type 'ModuleDetails'")
            }),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            visibility_errors.iter().any(|diagnostic| {
                diagnostic.message.contains("internal API function 'leak'")
                    && diagnostic.message.contains("private type 'FileDetails'")
            }),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            !visibility_errors
                .iter()
                .any(|diagnostic| diagnostic.message.contains("function 'share'")),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn reports_the_conflicting_yield_instead_of_inventing_a_union() {
        for (first, second, expected, actual) in [
            ("1", "\"text\"", "Int", "Str"),
            ("\"text\"", "1", "Str", "Int"),
            ("1", "...[\"text\"]", "Int", "Str"),
        ] {
            let program = parse_inline(&format!(
                "fn main() {{\n    values = for _ <- [1] {{\n        yield {first}\n        yield {second}\n    }}\n    println(values)\n}}"
            ));
            let result = check_program(&program);
            assert_eq!(result.diagnostics.len(), 1, "{:?}", result.diagnostics);
            let error = &result.diagnostics[0];
            assert_eq!(error.code, "invalid_yield_type");
            assert_eq!(error.span.start_pos.line, 4);
            assert!(error.message.contains(&format!(
                "cannot yield '{actual}' in a loop collecting '{expected}'"
            )));
        }
    }

    #[test]
    fn propagates_expected_types_through_groups_pairs_and_for_yield() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Int
}

fn main() -> Unit {
    grouped [Str] = ([])
    groupedPoint Point = (new(1, 2))
    configuration Pair[[Str], Bool] = Pair([], false)
    pair Pair[Point, Point] = Pair(new(1, 2), new(3, 4))
    points [Point] = for value <- [1, 2] yield new(value, 0)
    rows [[Int]] = for value <- [1, 2] yield []
    filtered [Point] = for value <- [1, 2] {
        if value > 1 { continue }
        yield new(value, 0)
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_local_functions_inside_nested_executable_blocks() {
        let program = parse_inline(
            r#"
fn main(flag Bool) -> Unit {
    fn direct(value Int) -> Int = value

    if flag {
        fn inIf(value Int) -> Int = value
        println(inIf(1))
    }

    for flag {
        fn inWhile(value Int) -> Int = value
        println(inWhile(1))
        break
    }

    for value <- [1] {
        fn inFor(input Int) -> Int = input
        println(inFor(value))
    }

    match flag {
        case true => {
            fn inMatch(value Int) -> Int = value
            println(inMatch(1))
        }
        case false => {}
    }

    println(direct(1))
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "invalid_local_function_scope")
                .count(),
            4,
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_semantic_equality_and_reference_ids() {
        let program = parse_inline(
            r#"
class Box with Eq[Box] {
    value Int

    fn equals(other Box) -> Bool = this.value == other.value
}

object Shared {
}

interface Identified with Eq[Identified] {
    fn code() -> Int
}

class Entry with Identified {
    value Int

    fn code() -> Int = this.value
    fn equals(other Identified) -> Bool = this.value == other.code()
}

class AlternateEntry with Identified {
    value Int

    fn code() -> Int = this.value
    fn equals(other Identified) -> Bool = this.value == other.code()
}

shape Point {
    x Int
}

fn main() -> Unit {
    first = Box(1)
    alias = first
    sameValue = first == Box(1)
    differentValue = first != Box(2)
    sameInstance = first.referenceId == alias.referenceId

    values = [1, 2]
    valuesAlias = values
    sameVectorReference = values.referenceId == valuesAlias.referenceId
    sameObject = Shared == Shared
    objectReference ReferenceId = Shared.referenceId

    left Identified = Entry(1)
    right Identified = AlternateEntry(1)
    interfaceEquality = left == right

    sameInt = 1 == 1
    sameShape = Point(1) == Point(1)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn equality_requires_an_equality_contract_and_valid_reference_receivers() {
        let program = parse_inline(
            r#"
class Box {
    value Int
}

interface Named {
    fn name() -> Str
}

class Person with Named {
    label Str
    fn name() -> Str = this.label
}

shape Point {
    x Int
}

fn main() -> Unit {
    missingClassContract = Box(1) == Box(1)
    left Named = Person("Ada")
    right Named = left
    missingInterfaceContract = left == right
    unknown Any = Any(Box(1))
    anyEquality = unknown == unknown
    number = 1
    invalidPrimitiveReference = number.referenceId
    invalidShapeReference = Point(1).referenceId
    invalidInterfaceReference = left.referenceId
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "missing_equality_contract")
                .count(),
            2,
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == "any_equality_not_supported" })
        );
        assert!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "invalid_reference_id_receiver")
                .count()
                == 3
        );
    }

    #[test]
    fn rejects_equality_between_unrelated_equality_domains() {
        let program = parse_inline(
            r#"
class FirstBox with Eq[FirstBox] {
    fn equals(other FirstBox) -> Bool = true
}

class SecondBox with Eq[SecondBox] {
    fn equals(other SecondBox) -> Bool = true
}

fn main() -> Unit {
    same = FirstBox {} == SecondBox {}
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "incompatible_equality_operands"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_structural_equality_between_distinct_matching_shapes() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Str
}

shape ReorderedPoint {
    y Str
    x Int
}

fn main() -> Unit {
    left = Point(1, "one")
    right = ReorderedPoint("one", 1)
    same = left == right
    different = left != right
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_shape_equality_with_different_fields_or_types() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Str
}

shape MissingField {
    x Int
}

shape DifferentType {
    x Int
    y Int
}

fn main() -> Unit {
    missing = Point(1, "one") == MissingField(1)
    wrongType = Point(1, "one") == DifferentType(1, 1)
    nonShape = Point(1, "one") == 1
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "incompatible_shape_equality")
                .count(),
            3,
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_any_and_uncontracted_class_equality() {
        let program = parse_inline(
            r#"
class Account {
    id Int
}

fn main() -> Unit {
    unknown Any = 1
    dynamic = unknown == 1
    classValue = Account(1) == Account(1)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "any_equality_not_supported"),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "missing_equality_contract"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn accepts_explicit_and_implicit_widening_to_any() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Int
}

fn consume(value Any) -> Unit = {}

fn main() -> Unit {
    number Any = Any(42)
    text Any = Any("hello")
    point Any = Any(Point(1, 2))
    again Any = Any(point)
    implicit Any = "hello"
    consume("implicit")
    consume(Any("explicit"))
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_invalid_explicit_any_widening_forms() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    missing = Any()
    multiple = Any(1, 2)
    braced = Any { value: 1 }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_any_widening_arity"
                    && diagnostic.message.contains("got 0")
            }),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_any_widening_arity"
                    && diagnostic.message.contains("got 2")
            }),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "invalid_any_widening_syntax"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn accepts_class_equality_with_explicit_eq_contract() {
        let program = parse_inline(
            r#"
class Account with Eq[Account] {
    id Int

    fn equals(other Account) -> Bool = this.id == other.id
}

interface Identified with Eq[Identified] {
    fn code() -> Int
}

class Entry with Identified {
    value Int

    fn code() -> Int = this.value
    fn equals(other Identified) -> Bool = this.value == other.code()
}

class AlternateEntry with Identified {
    value Int

    fn code() -> Int = this.value
    fn equals(other Identified) -> Bool = this.value == other.code()
}

fn main() -> Unit {
    same = Account(1) == Account(1)
    different = Account(1) != Account(2)
    left Identified = Entry(1)
    right Identified = AlternateEntry(1)
    interfaceEqual = left == right
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn derives_eq_and_hashed_bounds_for_eligible_shapes() {
        let program = parse_inline(
            r#"
type State =
    object Ready {}
    | object Busy {}

object Marker {
}

class StableReference with Hashed[StableReference] {
    id Int

    fn equals(other StableReference) -> Bool = this.id == other.id
    fn hash() -> Int = this.id
}

shape Coordinate {
    x Int
    y Int
}

shape CacheKey {
    coordinate Coordinate
    state State
    marker Marker
    reference StableReference
}

fn requireEq[T with Eq[T]](value T) -> Unit = {}
fn requireHash[T with Hashed[T]](value T) -> Unit = {}

fn main() -> Unit {
    key = CacheKey(Coordinate(1, 2), State.Ready, Marker, StableReference(3))
    requireEq(key)
    requireHash(key)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn derives_shape_equality_only_from_public_equality_fields() {
        let program = parse_inline(
            r#"
class Token {
    value Int
}

shape Entry {
    token Token
}

shape Nested {
    entry Entry
}

shape Box[T] {
    value T
}

shape PrivateEntry {
    value Int
    private marker Int = 0
}

shape InternalEntry {
    value Int
    internal marker Int = 0
}

fn requireEq[T with Eq[T]](value T) -> Unit = {}

fn main() -> Unit {
    entry = Entry(Token(1))
    nested = Nested(entry)
    privateEntry = PrivateEntry(1)
    internalEntry = InternalEntry(1)

    _ = entry == entry
    _ = nested == nested
    _ = privateEntry == privateEntry
    _ = internalEntry == internalEntry
    requireEq(Box(1))
    requireEq(Box(Token(1)))
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "missing_equality_contract")
                .count(),
            4,
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "generic_bound_not_satisfied"
                    && diagnostic.message.contains("Box[Token]")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn explicit_shape_equality_allows_non_public_and_non_equality_fields() {
        let program = parse_inline(
            r#"
class Token {
    value Int
}

shape Entry with Eq[Entry] {
    token Token
    private marker Int = 0

    fn equals(other Entry) -> Bool =
        this.token.referenceId == other.token.referenceId
}

fn requireEq[T with Eq[T]](value T) -> Unit = {}

fn main() -> Unit {
    token = Token(1)
    first = Entry(token)
    alias = Entry(token)
    other = Entry(Token(1))

    requireEq(first)
    _ = first == alias
    _ = first != other
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn derives_shape_hashing_only_from_public_hashed_fields() {
        let program = parse_inline(
            r#"
shape PublicKey {
    id Int
}

shape PrivateKey {
    id Int
    private marker Int = 0
}

shape CustomEquality with Eq[CustomEquality] {
    id Int
    note Str

    fn equals(other CustomEquality) -> Bool = this.id == other.id
}

shape ExplicitKey with Hashed[ExplicitKey] {
    id Int
    private marker Int = 0

    fn equals(other ExplicitKey) -> Bool = this.id == other.id
    fn hash() -> Int = this.id
}

fn requireHash[T with Hashed[T]](value T) -> Unit = {}

fn main() -> Unit {
    requireHash(PublicKey(1))
    requireHash(PrivateKey(1))
    requireHash(CustomEquality(1, "one"))
    requireHash(ExplicitKey(1))
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "generic_bound_not_satisfied")
                .count(),
            2,
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn derives_equality_and_hashing_recursively_for_pairs_and_declared_unions() {
        let program = parse_inline(
            r#"
type LookupKey =
    class Number { value Int }
    | object Default {}

fn requireEq[T with Eq[T]](value T) -> Unit = {}
fn requireHash[T with Hashed[T]](value T) -> Unit = {}

fn main() -> Unit {
    pair = Pair(10, "ten")
    requireEq(pair)
    requireHash(pair)
    _ [Pair[Int, Str]: Str] = [pair: "pair"]

    key LookupKey = LookupKey.Number(10)
    requireEq(key)
    requireHash(key)
    _ = [key: "union"]
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_pair_and_declared_union_hashing_when_a_payload_is_not_hashable() {
        let program = parse_inline(
            r#"
class MutableReference {
    id Int
}

type UnsafeKey =
    class Wrapped { value MutableReference }
    | object Missing {}

fn requireHash[T with Hashed[T]](value T) -> Unit = {}

fn main() -> Unit {
    pair = Pair(MutableReference(1), 2)
    _ = pair == Pair(MutableReference(1), 2)
    requireHash(pair)

    key UnsafeKey = UnsafeKey.Wrapped(MutableReference(1))
    requireHash(key)
}
"#,
        );
        let result = check_program(&program);
        let failures = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "generic_bound_not_satisfied")
            .count();
        assert_eq!(failures, 2, "{:#?}", result.diagnostics);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "missing_equality_contract"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_equality_and_hashed_bounds_for_shape_with_uncontracted_class_field() {
        let program = parse_inline(
            r#"
class MutableReference {
    id Int
}

shape Snapshot {
    reference MutableReference
}

fn requireEq[T with Eq[T]](value T) -> Unit = {}
fn requireHash[T with Hashed[T]](value T) -> Unit = {}

fn main() -> Unit {
    snapshot = Snapshot(MutableReference(1))
    requireEq(snapshot)
    requireHash(snapshot)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| diagnostic.code
                == "generic_bound_not_satisfied"
                && diagnostic.message.contains("Hashed")),
            "{:#?}",
            result.diagnostics
        );
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "generic_bound_not_satisfied")
                .count(),
            2,
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_unhashable_map_keys() {
        let program = parse_inline(
            r#"
class MutableKey {
    id Int
}

fn main() -> Unit {
    values = [MutableKey(1): "one"]
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "generic_bound_not_satisfied"
                    && diagnostic.message.contains("Hashed[MutableKey]")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_unhashable_explicit_map_key_types() {
        let program = parse_inline(
            r#"
class MutableKey {
    id Int
}

fn main() -> Unit {
    values [MutableKey: Str] = []
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "generic_bound_not_satisfied"
                    && diagnostic.message.contains("Hashed[MutableKey]")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn hashed_classes_must_implement_equality_and_hashing() {
        let program = parse_inline(
            r#"
class IncompleteKey with Hashed[IncompleteKey] {
    id Int

    fn equals(other IncompleteKey) -> Bool = this.id == other.id
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "missing_interface_member" && diagnostic.message.contains("hash")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn interface_implementations_cannot_reduce_member_visibility() {
        let program = parse_inline(
            r#"
interface Reader {
    fn read() -> Str
}

class PrivateReader with Reader {
    private fn read() -> Str = "private"
}

class InternalReader with Reader {
    internal fn read() -> Str = "internal"
}

class PublicReader with Reader {
    fn read() -> Str = "public"
}
"#,
        );
        let result = check_program(&program);
        let missing = result
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.code == "missing_interface_member" && diagnostic.message.contains("read")
            })
            .count();
        assert_eq!(missing, 2, "{:#?}", result.diagnostics);
    }

    #[test]
    fn public_fields_satisfy_read_only_interface_getters() {
        let program = parse_inline(
            r#"
interface Identified[T] {
    id -> T
}

class User with Identified[Int] {
    id Int
    name Str
}

class MutableUser with Identified[Int] {
    var id Int
}

shape UserSnapshot with Identified[Int] {
    id Int
}

fn main() -> Unit {
    user Identified[Int] = User(7, "Ada")
    mutable Identified[Int] = MutableUser(8)
    snapshot Identified[Int] = UserSnapshot(9)
    anonymous Identified[Int] = object with Identified[Int] {
        id Int = 10
    }
    println(user.id + mutable.id + snapshot.id + anonymous.id)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn concrete_types_can_implement_interface_getters_with_fields_or_getters() {
        let result = check_path(
            workspace_root().join("examples/features/interface_getter_implementations.lum"),
        )
        .unwrap();
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);

        for owner in ["class", "shape", "object"] {
            for (requirement, implementation, code) in [
                (
                    "id -> Int",
                    "private id Int = 1",
                    "missing_interface_member",
                ),
                (
                    "id -> Int",
                    "internal id Int = 1",
                    "missing_interface_member",
                ),
                (
                    "id -> Int",
                    "id Str = \"bad\"",
                    "invalid_interface_getter_field_type",
                ),
                (
                    "id -> Int",
                    "id -> Str = \"bad\"",
                    "missing_interface_member",
                ),
                (
                    "id -> Int",
                    "private id -> Int = 1",
                    "missing_interface_member",
                ),
                (
                    "id -> Int",
                    "internal id -> Int = 1",
                    "missing_interface_member",
                ),
                (
                    "id -> Int",
                    "fn id() -> Int = 1",
                    "missing_interface_member",
                ),
                (
                    "fn id() -> Int",
                    "id -> Int = 1",
                    "missing_interface_member",
                ),
                ("fn id() -> Int", "id Int = 1", "missing_interface_member"),
            ] {
                let field = if owner == "shape" { "value Int\n" } else { "" };
                let source = format!(
                    "interface Contract {{ {requirement} }}\n{owner} Implementation with Contract {{ {field}{implementation} }}"
                );
                let checked = check_program(&parse_inline(&source));
                assert!(
                    checked
                        .diagnostics
                        .iter()
                        .any(|diagnostic| diagnostic.code == code),
                    "expected {code} for {source}: {:?}",
                    checked.diagnostics
                );
            }
        }
    }

    #[test]
    fn fields_must_be_public_and_compatible_to_satisfy_interface_getters() {
        let program = parse_inline(
            r#"
interface Identified {
    id -> Int
}

class HiddenId with Identified {
    private id Int = 1
}

class WrongId with Identified {
    id Str
}

class MethodId with Identified {
    fn id() -> Int = 1
}
"#,
        );
        let result = check_program(&program);
        let missing = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "missing_interface_member")
            .count();
        assert_eq!(missing, 2, "{:#?}", result.diagnostics);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_interface_getter_field_type"
                    && diagnostic.message.contains("WrongId")
                    && diagnostic.message.contains("Str")
                    && diagnostic.message.contains("Int")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn field_backed_interface_getters_remain_read_only() {
        let program = parse_inline(
            r#"
            interface Identified { id -> Int }
            class User with Identified { var id Int }
            fn main() {
                user Identified = User(1)
                user.id := 2
            }
            "#,
        );
        let checked = check_program(&program);
        assert!(
            checked
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "assign_immutable"),
            "{:?}",
            checked.diagnostics
        );
    }

    #[test]
    fn checks_shape_argument_spread_precedence() {
        let program = parse_inline(
            r#"
fn consume(first Int, second Str = "default") -> Int = first
fn main() {
    options = { first: "ignored", second: "spread" }
    consume(1, ...options)
    consume(first: 1, ...options)
    consume(...options, first: 1)
    consume(...{ first: false }, first: 1, ...options)
    consume(...options, ...{ first: false }, first: 1)
    consume(...options, second: "explicit", first: 1)
    consume(1, "explicit", ...options, ...{ first: false })
    consume(...{ first: 1 })
}
"#,
        );
        let checked = check_program(&program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    }

    #[test]
    fn rejects_invalid_shape_argument_spreads() {
        for (body, code) in [
            ("consume(...{ value: 1 }, 2)", "shape_spread_argument_order"),
            (
                "consume(value: 1, ...{}, 2)",
                "invalid_shape_argument_spread",
            ),
            (
                "consume(...{ value: 1 }, ...{ value: 2 })",
                "conflicting_shape_arguments",
            ),
            (
                "consume(1, value: 2, ...{ value: 3 })",
                "duplicate_argument",
            ),
            (
                "consume(value: 1, ...{ value: 3 }, value: 2)",
                "duplicate_argument",
            ),
            (
                "consume(...{ value: 3 }, value: 1, value: 2)",
                "duplicate_argument",
            ),
            ("consume(...{ value: 1, typo: 2 })", "unknown_argument_name"),
            ("consume(...{ value: \"wrong\" })", "invalid_argument_type"),
            ("consume(...Options(1))", "invalid_shape_argument_spread"),
            (
                "consume(...[\"value\": 1])",
                "invalid_shape_argument_spread",
            ),
            ("consume(...{ unrelated: 1 })", "unknown_argument_name"),
        ] {
            let program = parse_inline(&format!(
                "class Options {{ value Int }}\nfn consume(value Int) {{}}\nfn main() {{ {body} }}"
            ));
            let checked = check_program(&program);
            assert!(
                checked
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == code),
                "expected {code} for {body}: {:?}",
                checked.diagnostics
            );
        }
    }

    #[test]
    fn shape_argument_spreads_require_static_fields_and_parameter_names() {
        for source in [
            "fn consume(value Int) {}\nfn bad(options Any) { consume(...options) }",
            "fn consume(value Int) {}\nfn bad(options { value Int } | { other Int }) { consume(...options) }",
            "fn bad(consume fn(Int) -> Int) -> Int = consume(...{ value: 1 })",
        ] {
            let checked = check_program(&parse_inline(source));
            assert!(
                checked.diagnostics.iter().any(|diagnostic| matches!(
                    diagnostic.code,
                    "invalid_shape_argument_spread" | "unknown_argument_name"
                )),
                "{source}: {:?}",
                checked.diagnostics
            );
        }
    }

    #[test]
    fn reports_argument_mismatch() {
        let program = parse_inline(
            r#"
fn add(left Int, right Int) -> Int = left + right

fn main() -> Int {
    return add(1)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_argument_count"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn checks_import_forms_example() {
        let result =
            check_path(workspace_root().join("examples/import_forms.lum")).expect("typecheck");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_punned_qualified_and_generic_constructors() {
        let temp = workspace_root().join("rust/target/typecheck-constructor-target-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            temp.join("models.lum"),
            r#"
module models

public shape Point {
    x Int
    y Int
}

public class Box[T] {
    value T
}
"#,
        )
        .expect("write models");
        let source = temp.join("app.lum");
        fs::write(
            &source,
            r#"
module app

use models
use models/{Point as ModelPoint, Box as ModelBox}

shape Point {
    x Int
    y Int
}

class Outer {
    shape Point {
        x Int
        y Int
    }
}

class Box[T] {
    value T
}

fn main() -> Unit {
    x = 1
    y = 2
    value = 3

    local = Point { x, y }
    qualified = models.Point { x, y }
    nested = Outer.Point { x, y }
    generic = Box[Int] { value }
    qualifiedGeneric = models.Box[Int] { value }
    aliased = ModelPoint { x, y }
    aliasedGeneric = ModelBox[Int] { value }
}
"#,
        )
        .expect("write source");

        let result = check_path(&source).expect("typecheck");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn checks_imported_nested_aliases_and_declared_unions() {
        let temp = workspace_root().join("rust/target/typecheck-nested-alias-import-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            temp.join("model.lum"),
            r#"
module model

public class Parser {
    type Text = Str
    type Outcome =
        class Parsed { text Text }
        | object Empty {}

    fn parse(text Text) -> Outcome = Outcome.Parsed(text)
}
"#,
        )
        .expect("write model");
        let source = temp.join("app.lum");
        fs::write(
            &source,
            r#"
module app

use model/{Parser}

fn main() -> Str {
    outcome Parser.Outcome = Parser().parse("ok")
    return match outcome {
        case Parser.Outcome.Parsed { text } => text
        case Parser.Outcome.Empty => "empty"
    }
}
"#,
        )
        .expect("write source");

        let result = check_path(&source).expect("typecheck");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn checks_explicitly_imported_union_alternative_aliases() {
        let temp = workspace_root().join("rust/target/typecheck-union-alternative-import-test");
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
        let source = temp.join("app.lum");
        fs::write(
            &source,
            r#"
module app

use states/{ConnectionState, ConnectionState.Ready as ConnectionReady}

fn isReady(value ConnectionState) -> Bool = match value {
    case ConnectionReady => true
    case ConnectionState.Closed => false
}

fn main() -> Bool {
    value ConnectionState = ConnectionReady
    isReady(value)
}
"#,
        )
        .expect("write source");

        let result = check_path(&source).expect("typecheck");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn allows_internal_members_across_files_in_the_same_module() {
        let temp = workspace_root().join("rust/target/typecheck-internal-same-module-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            temp.join("support.lum"),
            r#"
module shared

internal class Box {
    internal var value Int = 1

    internal fn increment() -> Unit = this.value += 1
}

internal fn moduleValue() -> Int = 7
"#,
        )
        .expect("write support");
        let source = temp.join("main.lum");
        fs::write(
            &source,
            r#"
module shared

use support/{Box, moduleValue}

fn main() -> Int {
    box = Box {}
    box.increment()
    box.value := box.value + moduleValue()
    box.value
}
"#,
        )
        .expect("write source");

        let result = check_path(&source).expect("typecheck");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn rejects_internal_members_from_another_module() {
        let temp = workspace_root().join("rust/target/typecheck-internal-cross-module-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            temp.join("model.lum"),
            r#"
module model

public class Box {
    internal var value Int = 1

    internal fn increment() -> Unit = this.value += 1
}
"#,
        )
        .expect("write model");
        let source = temp.join("app.lum");
        fs::write(
            &source,
            r#"
module app

use model/{Box}

fn main() -> Unit {
    box = Box {}
    box.increment()
    box.value := 3
}
"#,
        )
        .expect("write source");

        let result = check_path(&source).expect("typecheck");
        let inaccessible = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.diagnostic.code == "inaccessible_member")
            .count();
        assert_eq!(inaccessible, 2, "{:#?}", result.diagnostics);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn keeps_implicit_class_constructor_contract_stable_across_modules() {
        let temp = workspace_root().join("rust/target/typecheck-stable-constructor-test");
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).expect("create temp dir");
        fs::write(
            temp.join("model.lum"),
            r#"
module model

public class Account {
    owner Str
    internal region Str = "US"
    balance Int
    private cache Int = 0
}

public fn localAccount() -> Account = Account("local", 1)
"#,
        )
        .expect("write model");
        let source = temp.join("app.lum");
        fs::write(
            &source,
            r#"
module app

use model/{Account, localAccount}

fn main() -> Unit {
    _ Account = localAccount()
    _ Account = Account("external", 2)
    _ Account = Account { owner: "named", balance: 3 }
}
"#,
        )
        .expect("write source");

        let result = check_path(&source).expect("typecheck");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn checks_bumper_example() {
        let result = check_path(workspace_root().join("examples/random_code/bumper.lum"))
            .expect("typecheck");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_extension_methods_example() {
        let result =
            check_path(workspace_root().join("examples/extension_methods.lum")).expect("typecheck");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_extension_methods_on_objects() {
        let program = parse_inline(
            r#"
object Tools {
}

ext Tools {
    fn label() -> Str = "tools"
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_extension_target"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_extension_methods_on_annotations() {
        let program = parse_inline(
            r#"
annotation Route {
    path Str
}

ext Route {
    fn label() -> Str = this.path
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_extension_target"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_extension_methods_reading_private_fields() {
        let program = parse_inline(
            r#"
class User {
    private token Str = "secret"
    name Str
}

ext User {
    fn reveal() -> Str = this.token
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_extension_access"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_extension_methods_calling_private_methods() {
        let program = parse_inline(
            r#"
class User {
    name Str

    private fn secret() -> Str = this.name
}

ext User {
    fn reveal() -> Str = this.secret()
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_extension_access"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn selects_public_overload_when_same_named_overload_is_private() {
        let program = parse_inline(
            r#"
class RecordAggregator {
    private fn get_rollup(key Str, range Int?) -> Int = 2
    fn get_rollup(key Str) -> Int = 1
}

fn main() -> Int {
    aggregator = RecordAggregator {}
    aggregator.get_rollup("alice")
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_parenthesized_class_constructor_call() {
        let program = parse_inline(
            r#"
class User {
    name Str
}

fn main() -> Unit {
    _ User = User("Ada")
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_implicit_empty_brace_constructor_when_all_fields_initialized() {
        let program = parse_inline(
            r#"
class OrderManager {
    private map Map[Int, Str] = Map()
    private var currentTick Int = 0
    private queue [Str] = []
}

fn main() -> Unit {
    _ OrderManager = OrderManager {}
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_implicit_constructor_when_non_public_field_lacks_initializer() {
        let program = parse_inline(
            r#"
class SecretUser {
    name Str
    private token Str
    internal region Str
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.iter().any(|diag| {
            diag.code == "missing_non_public_field_initializer"
                && diag.message.contains(
                    "private field 'token' has no initializer; add an initializer or declare 'new(...)'",
                )
        }), "{:#?}", result.diagnostics);
        assert!(result.diagnostics.iter().any(|diag| {
            diag.code == "missing_non_public_field_initializer"
                && diag.message.contains(
                    "internal field 'region' has no initializer; add an initializer or declare 'new(...)'",
                )
        }), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_explicit_constructor_when_private_field_lacks_initializer() {
        let program = parse_inline(
            r#"
class SecretUser {
    name Str
    private token Str

    new(name Str) {
        this.name = name
        this.token = "secret"
    }
}


fn main() -> Unit {
    _ SecretUser = SecretUser { name: "Ada" }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_explicit_constructor_that_leaves_required_field_uninitialized() {
        let program = parse_inline(
            r#"
class SecretUser {
    name Str
    private token Str

    new(name Str) {
        this.name = name
    }
}

"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "uninitialized_field"
                    && diag.message.contains("must initialize field 'token'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_positional_class_construction_with_trailing_defaults() {
        let program = parse_inline(
            r#"
class User {
    name Str
    age Int
    city Str = "NYC"
    private score Int = 5

    fn scoreValue() -> Int = this.score
}


fn main() -> Int {
    user User = User("Ada", 10)
    return user.scoreValue()
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_intermingled_defaults_for_constructor_inputs() {
        let program = parse_inline(
            r#"
class Page {
    body Str = "body"
    title Str
}

class Article {
    body Str
    title Str

    new(body Str = "body", title Str) {
        this.body = body
        this.title = title
    }
}

shape Response {
    status Int = 200
    body Str
}

type Outcome =
    shape Success {
        code Int = 200
        message Str
    }
    | object Cancelled {}

fn main() -> Unit {
    _ Page = Page("custom body", "Intro")
    _ Page = Page { title: "Intro" }
    _ Article = Article("custom body", "Intro")
    _ Article = Article { title: "Intro" }
    _ Response = Response(201, "created")
    _ Response = Response { body: "ok" }
    _ Outcome = Success(201, "created")
    _ Outcome = Success { message: "ok" }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_positional_constructor_prefix_that_leaves_required_input_unset() {
        let program = parse_inline(
            r#"
class X1 {
    a Str = ""
    b Str
}

class X3 {
    a Str
    b Str = ""
    c Str
}

fn main() -> Unit {
    _ X1 = X1("b")
    _ X3 = X3("a", "c")
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(result.diagnostics.len(), 2, "{:#?}", result.diagnostics);
        assert!(result.diagnostics.iter().all(|diag| {
            diag.code == "invalid_argument_count"
                && diag.message.contains("required input")
                && diag.message.contains("remains unset")
                && diag.message.contains("declaration-order prefix")
                && diag.message.contains("do not skip defaulted input")
        }));
    }

    #[test]
    fn allows_named_callable_arguments_to_omit_intermingled_defaults() {
        let program = parse_inline(
            r#"
fn connect(protocol Str = "https", host Str, port Int = 443) -> Str =
    protocol + "://" + host + ":" + port.toStr()

class Client {
    fn connect(protocol Str = "https", host Str, port Int = 443) -> Str =
        protocol + "://" + host + ":" + port.toStr()
}

fn main() -> Unit {
    _ Str = connect("http", "example.com")
    _ Str = connect(host: "example.com")
    client = Client {}
    _ Str = client.connect("http", "example.com")
    _ Str = client.connect(host: "example.com", port: 8443)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_positional_callable_prefix_that_leaves_required_parameter_unset() {
        let program = parse_inline(
            r#"
fn connect(protocol Str = "https", host Str, port Int = 443) -> Str = host

class Client {
    fn connect(protocol Str = "https", host Str, port Int = 443) -> Str = host
}

fn main() -> Unit {
    _ Str = connect("example.com")
    client = Client {}
    _ Str = client.connect("example.com")
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(result.diagnostics.len(), 2, "{:#?}", result.diagnostics);
        assert!(
            result.diagnostics.iter().all(|diag| {
                diag.code == "invalid_argument_count"
                    && diag
                        .message
                        .contains("required parameter 'host' remains unset")
                    && diag.message.contains("named argument")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn reports_named_brace_field_type_mismatch() {
        let program = parse_inline(
            r#"
class Order {
    quantity Int
}

fn main() -> Unit {
    _ Order = Order { quantity: "oops" }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_argument_type"
                    && diag
                        .message
                        .contains("field 'quantity' in class 'Order' expects 'Int'")
                    && diag.message.contains("got 'Str'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_parenthesized_enum_constructor_with_brace_class_payload() {
        let program = parse_inline(
            r#"
class Order {
    quantity Int
}

fn main() -> Option[Order] {
    Some(
        Order {
            quantity: 7
        }
    )
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_named_brace_enum_constructor_payload() {
        let program = parse_inline(
            r#"
class Order {
    quantity Int
}

fn main() -> Option[Order] {
    Some {
        value: Order {
            quantity: 7
        }
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_trailing_brace_call_for_non_lambda_argument() {
        let program = parse_inline(
            r#"
fn wrap(value Int) -> Int = value

fn main() -> Int {
    wrap { value: 7 }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_trailing_brace_call"
                    && diag.message.contains("only accepts lambda arguments")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_trailing_brace_call_for_lambda_argument() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    items = Vector(1, 2, 3)
    mapped = items.map { item => item + 1 }
    OS.println(mapped.size)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_trailing_block_call_for_explicit_zero_arg_lambda_argument() {
        let program = parse_inline(
            r#"
fn process(f fn() -> Unit) -> Unit = f()
fn compute(f fn() -> Int) -> Int = f()

fn main() -> Unit {
    process { () => println("hehe") }

    value Int = compute { () => 42 }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn infers_generic_result_type_from_trailing_lambda_body() {
        let program = parse_inline(
            r#"
fn transactionally[T](work fn() -> Result[T, Str]) -> Result[T, Str] = work()

fn run() -> Result[Unit, Str] {
    try transactionally { () => Ok({}) }
    Ok({})
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_bare_method_calls_inside_declaration_bodies() {
        let program = parse_inline(
            r#"
class Counter {
    value Int

    fn add(delta Int) -> Int = this.value + delta
    fn twice(delta Int) -> Int = add(delta) + add(delta)
}


fn main() -> Int {
    counter Counter = Counter(5)
    return counter.twice(2)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_inline_constructors_receiver_calls_and_contextual_map_assignments() {
        let program = parse_inline(
            r#"
class Cache {
    private var values [Str: Int] = []

    new() {}

    fn currentValue() -> Int = 7

    fn store(key Str) -> Unit {
        values[key] := currentValue()
        values[key] += 5
        values[key] -= 2
        values[key] *= 3
        values[key] /= 2
        values[key] %= 4
    }

    fn reset() -> Unit {
        this.values := []
    }
}

fn main() -> Unit {
    cache = Cache()
    cache.store("answer")
    cache.reset()
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_bare_field_access_inside_impls_when_not_shadowed() {
        let program = parse_inline(
            r#"
class Counter {
    var count Int

    new(initial Int) {
        this.count = initial
    }

    fn value() -> Int = count

    fn bump() -> Unit {
        count := count + 1
    }

    fn shadow(count Int) -> Int = this.count + count
}


fn main() -> Unit {
    counter = Counter(5)
    counter.bump()
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_option_when_static_helper() {
        let program = parse_inline(
            r#"
fn consume(value [Int]?) -> Unit = {}

fn main() -> Unit {
    number Option[Int] = Option.when(true, 7)
    optional [Int]? = Option.when(true, [])
    consume(Option.when(true, []))
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_int_and_float_parse_static_helpers() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    whole Option[Int] = Int.parse("7")
    decimal Option[Float] = Float.parse("1.2")
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn numeric_static_api_is_declared_on_same_named_objects() {
        let ambient = default_inline_ambient();
        for name in ["Int", "Float"] {
            let primitive = ambient
                .types
                .get(name)
                .unwrap_or_else(|| panic!("missing primitive interface {name}"));
            assert!(
                !primitive.methods.contains_key("parse"),
                "{name}.parse must not be an instance method"
            );

            let static_object = ambient
                .objects
                .get(name)
                .unwrap_or_else(|| panic!("missing same-named object {name}"));
            assert!(static_object.methods.contains_key("parse"));
            assert!(static_object.methods.contains_key("MIN"));
            assert!(static_object.methods.contains_key("MAX"));
        }
    }

    #[test]
    fn allows_intrinsic_numeric_limit_members() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    smallestInt Int = Int.MIN
    largestInt Int = Int.MAX
    mostNegativeFloat Float = Float.MIN
    largestFloat Float = Float.MAX
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_get_as_a_contextual_local_name() {
        let program = parse_inline(
            r#"
fn identity(get Int) -> Int = get

fn main() -> Unit {
    get = identity(41)
    named Int = identity(get: 42)
    println(get)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_primitive_types_as_implementation_targets() {
        let program = parse_inline(
            r#"
class FakeInt with Int {}
shape FakeFloat with Float { value Int }
interface FakeStr with Str {}
object FakeBool with Bool {}
annotation FakeChar with Char {}

fn invalid[T with Int](value T) -> Unit = {}

fn main() -> Unit {
    fake = object with Str {}
}
"#,
        );
        let result = check_program(&program);
        let diagnostics = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "invalid_primitive_implementation")
            .collect::<Vec<_>>();
        assert_eq!(diagnostics.len(), 7, "{:#?}", result.diagnostics);
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.message.contains("is closed")),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn primitive_constructor_error_recommends_conversion_apis() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    converted = Int(3.7)
    contextual Int = new(3.7)
}
"#,
        );
        let result = check_program(&program);
        let diagnostic = result
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "invalid_primitive_conversion")
            .expect("primitive construction should be rejected");
        assert!(diagnostic.message.contains("cannot convert"));
        assert!(
            diagnostic
                .helps
                .iter()
                .any(|help| help.contains("Int.parse"))
        );
        assert!(
            diagnostic
                .helps
                .iter()
                .all(|help| !help.contains("object with"))
        );
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_contextual_construction"
                    && diagnostic.message.contains("value.toInt()")
            }),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result
                .diagnostics
                .iter()
                .all(|diagnostic| !diagnostic.message.contains("object with Int")),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn intrinsic_static_parse_is_not_an_instance_method() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    invalid = (1).parse("2")
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "unknown_member"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_array_fill_for_primitive_defaults() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    nul Char = "\0".charAt(0)!
    ints Array[Int] = Array.fill(3, 0)
    floats Array[Float] = Array.fill(3, 0.0)
    bools Array[Bool] = Array.fill(3, false)
    texts Array[Str] = Array.fill(3, "")
    characters Array[Char] = Array.fill(3, nul)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_array_fill_static_helper() {
        let program = parse_inline(
            r#"
fn consume(values Array[[Int]]) -> Unit = {}

fn main() -> Unit {
    values Array[Int] = Array.fill(3, 7)
    nested Array[[Int]] = Array.fill(2, [])
    consume(Array.fill(2, []))
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_builtin_factory_payloads_incompatible_with_expected_types() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    array Array[[Int]] = Array.fill(2, ["wrong"])
    optional [Int]? = Option.when(true, ["wrong"])
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "invalid_argument_type")
                .count(),
            2,
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_array_generate_static_helper() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    values Array[Int] = Array.generate(3, idx => idx + 1)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_vector_fill_and_generate_static_helpers() {
        let program = parse_inline(
            r#"
fn consume(values [[Int]]) -> Unit = {}

fn main() -> Unit {
    filled [Int] = Vector.fill(3, 7)
    generated [Int] = Vector.generate(3, idx => idx + 1)
    nestedFill [[Int]] = Vector.fill(2, [])
    nestedGenerate [[Int]] = Vector.generate(2, idx => [])
    consume(Vector.fill(2, []))
    consume(Vector.generate(2, idx => []))
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_assert_runtime_calls() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    assert(1 + 2 == 3)
    assert(true, "still true")
    assert(condition: true)
    assert(message: "still true", condition: true)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn validates_assert_with_the_ordinary_callable_contract() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    assert(misspelled: true)
    assert(true, "first", "second")
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(result.diagnostics.len(), 2, "{:#?}", result.diagnostics);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "unknown_argument_name"
                    && diag.message.contains("no parameter named 'misspelled'")
            }),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_argument_count"
                    && diag.message.contains("expects 1..2 arguments, got 3")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_annotation_decl_with_default_field_values() {
        let program = parse_inline(
            r#"
annotation Route {
    path Str
    method Str = "GET"
}

@Route { path: "/health" }
fn health() -> Str = "ok"
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_annotation_mutable_and_private_fields() {
        let program = parse_inline(
            r#"
annotation Route {
    private path Str
    var method Str = "GET"
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_annotation_field"
                    && diag.message.contains("private field 'path'")),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_annotation_field"
                    && diag.message.contains("mutable field 'method'")),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_single_statement_match_arms_without_braces() {
        let program = parse_inline(
            r#"
fn main(flag Bool) -> Unit {
    var total Int = 0
    match flag {
        case true => total += 1
        case false => total += 2
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_list_remove_first_and_seeded_fold() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    values = Vector(1, 2, 3)
    removed Option[Int] = values.removeFirst()
    total Int = values.fold(0, (acc, value) => acc + value)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn any_call_context_preserves_generic_argument_inference() {
        let program = parse_inline(
            r#"
fn same[L, R when L = R](left L, right R) -> L = right
fn consume(value Any) {}
fn main() {
    println([1, 2, 3].fold(0, (sum, value) => sum + value))
    println(same(1, 2))
    consume([1, 2].fold(0, (sum, value) => sum + value))
    total Any = [1, 2].fold(0, (sum, value) => sum + value)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_non_bool_assert_condition() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    assert(1)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_argument_type"
                    && diag
                        .message
                        .contains("argument has type 'Int' but parameter expects 'Bool'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_try_with_same_option_family_and_different_success_type() {
        let program = parse_inline(
            r#"
fn main(source Option[Int]) -> Option[Str] {
    value = try source
    panic("done")
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_try_with_same_result_family_and_different_success_type() {
        let program = parse_inline(
            r#"
fn main(source Result[Int, Str]) -> Result[Str, Str] {
    value = try source
    panic("done")
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_try_with_mismatched_container_family() {
        let program = parse_inline(
            r#"
fn main(source Result[Int, Str]) -> Option[Int] {
    value = try source
    panic("done")
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_try"
                    && diag
                        .message
                        .contains("cannot propagate from enclosing return type 'Option[Int]'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_try_with_mismatched_result_error_type() {
        let program = parse_inline(
            r#"
fn main(source Result[Int, Int]) -> Result[Str, Str] {
    value = try source
    panic("done")
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_try"
                    && diag
                        .message
                        .contains("cannot propagate from enclosing return type 'Result[Str, Str]'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_try_with_mismatched_either_left_type() {
        let program = parse_inline(
            r#"
fn main(source Either[Int, Int]) -> Either[Str, Str] {
    value = try source
    panic("done")
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_try"
                    && diag
                        .message
                        .contains("cannot propagate from enclosing return type 'Either[Str, Str]'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_brace_call_when_explicit_new_exists() {
        let program = parse_inline(
            r#"
class User {
    name Str

    new(name Str) {
        this.name = name
    }
}


fn main() -> Unit {
    _ User = User("Ada")
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_defaulted_constructor_parameters() {
        let program = parse_inline(
            r#"
class User {
    name Str
    age Int

    new(name Str, age Int = 0) {
        this.name = name
        this.age = age
    }
}


fn main() -> Unit {
    _ User = User("Ada")
    _ User = User { age: 12, name: "Ben" }
    _ User = User { name: "Cara" }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_variadic_constructor_parameters() {
        let program = parse_inline(
            r#"
class Path {
    segments [Str]

    new(segments [Str] vararg) {
        this.segments = segments
    }
}


fn main() -> Unit {
    _ Path = Path()
    _ Path = Path("usr", "local", "bin")
    _ Path = Path { segments: ["etc", "hosts"] }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_defaulted_variadic_constructor_parameters() {
        let program = parse_inline(
            r#"
class Path {
    segments [Str]

    new(segments [Str] vararg = ["tmp"]) {
        this.segments = segments
    }
}


fn main() -> Unit {
    _ Path = Path()
    _ Path = Path("usr")
    _ Path = Path { segments: ["etc"] }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_variadic_constructor_parameter_not_last() {
        let program = parse_inline(
            r#"
class Bad {
    items [Int]
    suffix Int

    new(items [Int] vararg, suffix Int) {
        this.items = items
        this.suffix = suffix
    }
}

"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_variadic_param"
                    && diag
                        .message
                        .contains("variadic constructor parameter must be last")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_multiple_variadic_constructor_parameters() {
        let program = parse_inline(
            r#"
class Bad {
    left [Int]
    right [Int]

    new(left [Int] vararg, right [Int] vararg) {
        this.left = left
        this.right = right
    }
}

"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_variadic_param"
                    && diag
                        .message
                        .contains("only one variadic constructor parameter is allowed")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_multiple_variadic_function_parameters() {
        let program = parse_inline(
            r#"
fn bad(left [Int] vararg, right [Int] vararg) -> Unit = {}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_variadic_param"
                    && diag
                        .message
                        .contains("only one variadic parameter is allowed")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_variadic_constructor_parameter_after_default() {
        let program = parse_inline(
            r#"
class Bucket {
    items [Int]

    new(prefix Int = 0, items [Int] vararg) {
        this.items = items
    }
}


fn main() -> Unit {
    _ Bucket = Bucket(1, 2, 3)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_variadic_constructor_parameter_without_list_type() {
        let program = parse_inline(
            r#"
class Bad {
    items [Int]

    new(items Int vararg) {
        this.items = items
    }
}

"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_variadic_param"
                    && diag
                        .message
                        .contains("variadic constructor parameter must use a vector type")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_named_argument_for_variadic_constructor_parameter() {
        let program = parse_inline(
            r#"
class Path {
    segments [Str]

    new(segments [Str] vararg) {
        this.segments = segments
    }
}


fn main() -> Unit {
    _ Path = Path { segments: ["usr"] }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn reports_private_field_constructor_with_factory_help() {
        let program = parse_inline(
            r#"
class User {
    name Str

    private new(name Str) {
        this.name = name
    }
}

object User {
    fn create(name Str) -> User = User { name: name }
}


fn main() -> Unit {
    user = User { name: "Ada" }
}
"#,
        );
        let result = check_program(&program);
        let diagnostic = result
            .diagnostics
            .iter()
            .find(|diag| diag.code == "constructor_unavailable")
            .expect("constructor diagnostic");
        assert_eq!(diagnostic.message, "constructor is not available");
        assert_eq!(
            diagnostic.label.as_deref(),
            Some("field construction is private")
        );
        assert_eq!(
            diagnostic.notes,
            vec!["User declares a private primary constructor"]
        );
        assert_eq!(diagnostic.helps, vec!["use User.create(name: \"Ada\")"]);
    }

    #[test]
    fn allows_constructor_equals_for_field_initialization() {
        let program = parse_inline(
            r#"
class Counter {
    private var count Int = 0
    name Str = "unknown"

    new(count Int, name Str) {
        this.count = count
        this.name = name
    }
}


fn main() -> Unit {
    _ Counter = Counter(1, "Ada")
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_reassign_operator_on_field_inside_constructor() {
        let program = parse_inline(
            r#"
class Counter {
    private var count Int = 0

    new(count Int) {
        this.count := count
    }
}

"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "unexpected_token"
                    && diag
                        .message
                        .contains("use '=' for field initialization in constructors")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_parenthesized_anonymous_shape_constructor_arguments() {
        let program = parse_inline(
            r#"
class Holder {
    payload { x Int }
}

fn main() -> Unit {
    payload = { x: 7 }
    fromValue Holder = Holder(payload)
    fromLiteral Holder = Holder({ x: 8 })
    println(fromValue.payload.x, fromLiteral.payload.x)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_anonymous_shape_fields_typed_by_context() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    value = "Ada"
    user { name Str, age Int } = {
        name: value
        age: 42
    }
    typed { name Str, age Int } = user
    OS.println(typed.name)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_field_punning_in_named_and_anonymous_construction() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Int
}

class ClassPoint {
    x Int
    y Int
}

fn main() -> Unit {
    x = 4
    y = 5
    named Point = Point { x, y }
    instance ClassPoint = ClassPoint { x, y }
    anonymous { x Int, y Int } = { x: x, y: y }
    explicit Point = Point { x, y }
    OS.println(named.x + instance.y + anonymous.x + explicit.y)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn field_punning_matches_anonymous_shape_fields_by_name() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    x = 4
    y = 5
    point { x Int, z Int } = { x: x, y: y }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_contextual_construction"
                    && diagnostic.message.contains("no construction field 'y'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn accepts_explicit_member_expressions_in_construction_fields() {
        let accepted = parse_inline(
            r#"
shape StoredRollup {
    count Int
    total Int
    internalId Int
}

shape Rollup {
    count Int
    total Int
}

fn main() -> Unit {
    source = StoredRollup { count: 2, total: 7, internalId: 99 }
    named Rollup = Rollup { count: source.count, total: source.total }
    explicit Rollup = { count: source.count, total: source.total }
    contextual Rollup = { count: source.count, total: source.total }
}
"#,
        );
        let accepted_result = check_program(&accepted);
        assert!(
            accepted_result.diagnostics.is_empty(),
            "{:#?}",
            accepted_result.diagnostics
        );
    }

    #[test]
    fn allows_anonymous_shape_spread_copy_and_extend() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    base = { name: "Ada", age: 10 }
    aged = { ...base, age: 42 }
    updated = { ...aged, city: "Tampa" }
    name Str = updated.name
    age Int = updated.age
    city Str = updated.city
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_spread_copy_for_named_shapes() {
        let program = parse_inline(
            r#"
shape Amount {
    value Int
}

fn main() -> Unit {
    original = Amount(10)
    updated Amount = { ...original, value: 42 }
    value Int = updated.value
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn shape_spread_literals_receive_field_types_from_the_target() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Int
}

shape Batch {
    items [Int]
    position Point
}

fn main() -> Unit {
    original = Batch([1, 2], Point(3, 4))
    updated Batch = {
        ...original
        items: []
        position: new(0, 0)
    }
    items [Int] = updated.items
    position Point = updated.position
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn shape_fields_are_shallowly_read_only() {
        let program = parse_inline(
            r#"
shape Batch {
    items [Int]
}

fn main() -> Unit {
    batch Batch = Batch([1])
    batch.items.add(42)
    batch.items := [3]
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(result.diagnostics.len(), 1, "{:#?}", result.diagnostics);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "assign_immutable"
                    && diagnostic
                        .message
                        .contains("cannot reassign read-only field 'items'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn explicit_shape_field_resolves_spread_overlap() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    point = { x: 1, y: 2 }
    dot = { x: 3, time: 4 }
    merged = {
        ...point
        ...dot
        x: point.x
    }
    x Int = merged.x
    y Int = merged.y
    time Int = merged.time
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_unresolved_shape_spread_overlap() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    point = { x: 1, y: 2 }
    dot = { x: 3, time: 4 }
    merged = { ...point, ...dot }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "ambiguous_shape_field"
                    && diag.message.contains("field 'x'")
                    && diag.message.contains("point")
                    && diag.message.contains("dot")
                    && diag.message.contains("select a value explicitly")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_non_shape_spread() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    value = { ...10, age: 42 }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_shape_spread"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_duplicate_explicit_shape_fields() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    value = { age: 10, age: 42 }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "duplicate_shape_field"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn ignores_initialized_non_public_fields_in_implicit_constructor_order() {
        let program = parse_inline(
            r#"
class Account {
    name Str
    internal region Str = "US"
    age Int
    private score Int = 5
}

fn main() -> Unit {
    _ Account = Account("Ada", 10)
    _ Account = Account { name: "Ada", age: 10 }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_field_initializer_calling_instance_method() {
        let program = parse_inline(
            r#"
class AssetPrices {
    assets [Str] = this.makeAssets()

    fn makeAssets() -> [Str] = []
}

"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_field_initializer"
                    && diag
                        .message
                        .contains("field initializer cannot call instance method 'makeAssets'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_field_initializer_reading_later_field() {
        let program = parse_inline(
            r#"
class Pair {
    right Int = this.left
    left Int = 1
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_field_initializer"
                    && diag.message.contains(
                        "field initializer can read only fields declared earlier; 'left' is not available yet",
                    )
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_positional_destructuring_of_class_values() {
        let program = parse_inline(
            r#"
class Box {
    value Int
    label Str

    unpack(value, label)
}

fn main() -> Unit {
    let (a, b) = Box(1, "x")
    println(a + 1, b.size)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_positional_pattern_arity_and_non_shape_values() {
        for (source, message) in [
            (
                "class Box {\n    value Int\n    label Str\n    unpack(value, label)\n}\nfn main() -> Unit {\n    let (a, b, c) = Box(1, \"x\")\n}",
                "positional pattern binds 3 values, but 'Box' unpacks 2",
            ),
            (
                "fn main() -> Unit {\n    let (a, b) = 5\n}",
                "positional pattern requires a class or shape that declares unpack, got 'Int'",
            ),
        ] {
            let program = parse_inline(source);
            let result = check_program(&program);
            assert!(
                result.diagnostics.iter().any(|diag| {
                    diag.code == "invalid_destructure" && diag.message.contains(message)
                }),
                "{source}\n{:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn allows_named_class_destructuring_by_field() {
        let program = parse_inline(
            r#"
class User {
    name Str
    location Str
    age Int
}

fn main() -> Str {
    user User = User { name: "Mira", location: "Portland", age: 29 }
    let { location Str as loc, name } = user
    return name + " from " + loc
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_plain_class_destructuring_by_field_name_in_any_order() {
        let program = parse_inline(
            r#"
class User {
    name Str
    location Str
}

fn main() -> Str {
    user User = User { name: "Mira", location: "Portland" }
    let { location, name } = user
    return name + " from " + location
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn named_class_destructuring_skips_private_fields() {
        let program = parse_inline(
            r#"
class SecretUser {
    name Str
    private token Str
    location Str

    new(name Str, token Str, location Str) {
        this.name = name
        this.token = token
        this.location = location
    }
}


fn main() -> Str {
    let { location, name } = SecretUser("Mira", "secret", "Portland")
    return name + " from " + location
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_unknown_named_destructure_field() {
        let program = parse_inline(
            r#"
class User {
    name Str
    location Str
}

fn main() -> Unit {
    user User = User { name: "Mira", location: "Portland" }
    let { missing } = user
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "unknown_pattern_field"
                    && diag.message.contains("has no visible field 'missing'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_partial_brace_destructuring_by_omission() {
        let program = parse_inline(
            r#"
class User {
    name Str
    location Str
}

fn main() -> Str {
    user User = User { name: "Mira", location: "Portland" }
    let { location } = user
    return location
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_class_to_pair_assignment() {
        let program = parse_inline(
            r#"
class Box {
    value Int
    label Str
}

fn main() -> Unit {
    pair Pair[Int, Str] = Box(1, "x")
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_binding_type"
                    && diag.message.contains(
                        "cannot assign value of type 'Box' to binding 'pair' of type 'Pair[Int, Str]'",
                    )
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_named_anonymous_shape_assignment() {
        let program = parse_inline(
            r#"
fn main() -> Int {
    point { x Int, y Int } = { x: 4, y: 5 }
    point.x + point.y
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_named_shape_positional_construction() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Int
}

fn main() -> Int {
    point Point = Point(4, 5)
    point.x + point.y
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_pair_to_anonymous_shape_assignment() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    point { x Int, y Int } = Pair(4, 5)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_binding_type"
                    && diag
                        .message
                        .contains("cannot assign value of type 'Pair[Int, Int]' to binding 'point'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_contextual_new_for_named_shape() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Int
}

fn main() -> Unit {
    point Point = new(4, 5)
    anonymous { x Int, y Int } = new(4, 5)
    reversed { y Int, x Int } = new(4, 5)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_contextual_new_for_class_and_named_alias() {
        let program = parse_inline(
            r#"
class Worker {
    name Str
    age Int
}

shape Point {
    x Int
    y Int
}

type Position = Point

fn main() -> Unit {
    worker Worker = new("Ada", 42)
    point Position = { x: 4, y: 5 }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_explicit_construction_preserving_declared_defaults() {
        let program = parse_inline(
            r#"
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

shape Point {
    x Int
    y Int
}

shape Settings {
    label Str = "kept"
    enabled Bool
    retries RetrySettings
    explicit ExplicitSettings
    nested NestedDefaults
    note Str?
    files [Str]
    counts [Str: Int]
}

fn main() -> Unit {
    settings Settings = {
        enabled: false
        retries: RetrySettings()
        explicit: ExplicitSettings()
        nested: NestedDefaults()
        note: None
        files: []
        counts: []
    }
    overridden Settings = { ...settings, label: "changed" }
    anonymous { enabled Bool, files [Str] } = { enabled: false, files: [] }
    point Point = { x: 1, y: 2 }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_omitted_fields_without_declared_defaults() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Int
}

shape State {
    origin Point
    files [Str]
}

fn main() -> Unit {
    state State = new()
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| { diagnostic.code == "invalid_argument_count" }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn checks_zero_argument_constructor_forms() {
        let program = parse_inline(
            r#"
class EmptyClass {}

class DefaultedClass {
    value Int = 7

    fn noop() {}
}

class ExplicitEmpty {
    new() {}
}

class Holder {
    instance EmptyClass = new()
}

globalInstance EmptyClass = new()

fn noop() -> Unit {}
fn noop2() = {}

fn makeEmpty() -> EmptyClass = EmptyClass {}

fn accept(value EmptyClass) -> Unit = {}

fn main() -> Unit {
    instance EmptyClass = new()
    defaulted DefaultedClass = new()
    explicit = ExplicitEmpty()
    values Vector[Str] = new()
    lookup Map[Str, Int] = new()
    set Set[Str] = new()
    nothing Unit = {}
    widened Any = nothing
    accept(EmptyClass {})
    result Unit = noop2()
    methodResult Unit = defaulted.noop()
    callback fn() -> Unit = () => {}
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn accepts_empty_braces_as_the_unit_value() {
        let program = parse_inline(
            r#"
class Legacy {
    new() = {}

    fn method() -> Unit = {}
}

fn inferred() = {}
fn explicit() -> Unit = {}
fn returned() -> Unit {
    return {}
}

fn main() -> Unit {
    nothing Unit = {}
    callback fn() -> Unit = () => {}
    explicit()
    returned()
    callback()
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn empty_braces_without_a_target_are_unit_not_a_construction() {
        let program = parse_inline(
            r#"
interface Marker {}

fn main() -> Unit {
    untyped = {}
    widened Any = {}
    abstract Marker = {}
}
"#,
        );
        let result = check_program(&program);
        let codes = result
            .diagnostics
            .iter()
            .map(|diagnostic| &*diagnostic.code)
            .collect::<Vec<_>>();
        assert_eq!(
            codes,
            vec!["unit_binding", "invalid_binding_type"],
            "{:#?}",
            result.diagnostics
        );
        assert!(result.diagnostics[1].message.contains("'Unit'"));
    }

    #[test]
    fn rejects_binding_a_unit_value_without_an_explicit_type() {
        let program = parse_inline(
            r#"
fn noop() {}

fn main() -> Unit {
    value = noop()
    explicit Unit = noop()
    println(explicit)
}
"#,
        );
        let result = check_program(&program);
        let codes = result
            .diagnostics
            .iter()
            .map(|diagnostic| &*diagnostic.code)
            .collect::<Vec<_>>();
        assert_eq!(codes, vec!["unit_binding"], "{:#?}", result.diagnostics);
    }

    #[test]
    fn contextual_zero_argument_construction_requires_a_permitted_target() {
        let program = parse_inline(
            r#"
interface Marker {}
type Choice = class Left {} | object Right {}
class Cache { value Int = 7 }

fn generic[T]() -> T = new()
fn invalidReturn() -> Cache = new()

fn main() {
    unknown = new()
    arbitrary Any = new()
    marker Marker = new()
    choice Choice = new()
}
"#,
        );
        let result = check_program(&program);
        let codes = result
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>();
        assert_eq!(
            codes,
            [
                "invalid_contextual_construction",
                "class_construction_requires_explicit_target",
                "invalid_contextual_construction",
                "invalid_contextual_construction",
                "invalid_contextual_construction",
                "invalid_contextual_construction",
            ],
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn empty_braces_do_not_construct_classes_or_shapes() {
        let program = parse_inline(
            r#"
class Defaulted {
    value Int = 1
}

shape Settings {
    retries Int = 3
}

fn returnedClass() -> Defaulted = {}
fn returnedShape() -> Settings = {}
fn body() -> Defaulted {}

fn main() {
    instance Defaulted = ({})
    settings Settings = {}
    values [Int] = {}
}
"#,
        );
        let result = check_program(&program);
        let codes = result
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>();
        assert_eq!(
            codes,
            ["invalid_return_type"; 3]
                .into_iter()
                .chain(["invalid_binding_type"; 3])
                .collect::<Vec<_>>(),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.message.contains("Unit"))
        );
    }

    #[test]
    fn allows_declaration_braces_and_contextual_shape_fields() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Int
}

class User {
    name Str
    age Int

    new(name Str, age Int) {
        this.name = name
        this.age = age
    }
}

shape Rollup {
    count Int
    total Int
}

fn makePoint(x Int, y Int) -> Point = {
    x: x
    y: y
}

fn save(user User) -> Unit = {}

fn main() -> Unit {
    x = 4
    y = 5
    name = "Ada"
    age = 42

    point Point = { x: 1, y: 2 }
    punned Point = { x: x, y: y }
    user User = User { name: "Ada", age: 42 }
    other User = { name: name, age: age }
    _ Point = makePoint(6, 7)
    save(User { name: "Ben", age: 30 })

    rollups [Str: Rollup] = []
    rollups["main"] := { count: 0, total: 0 }

    anonymous = { x: x, y: y }
    widened Any = { x: x, y: y }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn distinguishes_fresh_class_construction_from_existing_shape_assignment() {
        let program = parse_inline(
            r#"
class User {
    name Str
}

shape UserData {
    name Str
}

fn main() -> Unit {
    fresh User = { name: "Ada" }
    data = UserData { name: "Grace" }
    explicit User = User { ...data }
    existing User = data
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(result.diagnostics.len(), 1, "{:#?}", result.diagnostics);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_binding_type"
                    && diagnostic
                        .message
                        .contains("cannot assign value of type 'UserData'")
                    && diagnostic
                        .message
                        .contains("to binding 'existing' of type 'User'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_wider_construction_spreads_but_rejects_extra_explicit_fields() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Int
}

fn main() -> Unit {
    larger = { x: 1, y: 2, yy: 3 }
    projected Point = { ...larger }
    forcedProjection Point = { ...larger }

    typo Point = { x: 1, y: 2, yy: 3 }
    forcedTypo Point = { x: 1, y: 2, yy: 3 }
}
"#,
        );
        let result = check_program(&program);
        let unknown_fields = result
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.code == "no_matching_overload"
                    && diagnostic
                        .message
                        .contains("has no public constructor field 'yy'")
            })
            .count();
        assert_eq!(unknown_fields, 2, "{:#?}", result.diagnostics);
        assert_eq!(result.diagnostics.len(), 2, "{:#?}", result.diagnostics);
    }

    #[test]
    fn anonymous_shape_targets_reject_extra_explicit_fields_but_allow_projection() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    wider = { x: 1, y: 2, z: 3 }
    assigned { x Int, y Int } = { ...wider }
    spread { x Int, y Int } = { ...wider }

    typo { x Int, y Int } = { x: 1, y: 2, yy: 3 }
    forcedTypo { x Int, y Int } = { x: 1, y: 2, yy: 3 }
}
"#,
        );
        let result = check_program(&program);
        let unknown_fields = result
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.code == "invalid_contextual_construction"
                    && diagnostic
                        .message
                        .contains("anonymous shape target has no construction field 'yy'")
            })
            .count();
        assert_eq!(unknown_fields, 2, "{:#?}", result.diagnostics);
        assert_eq!(result.diagnostics.len(), 2, "{:#?}", result.diagnostics);
    }

    #[test]
    fn shape_width_changes_require_explicit_construction_at_value_boundaries() {
        let declarations = r#"
shape Point {
    x Int
    y Int
}
shape Point3D {
    x Int
    y Int
    z Int
}
shape Label { label Str }
fn consume(value Point) -> Int = value.x
fn consumeAnonymous(value { x Int, y Int }) -> Int = value.x
"#;
        for source in [
            "fn main() { original = Point3D(1, 2, 3)\npoint Point = original }",
            "fn main() { point Point = Point3D(1, 2, 3) }",
            "fn main() { original = { x: 1, y: 2, z: 3 }\npoint Point = original }",
            "fn main() { original = Point3D(1, 2, 3)\npoint { x Int, y Int } = original }",
            "fn main() { original = { x: 1, y: 2, z: 3 }\npoint { x Int, y Int } = original }",
            "fn main() { original = Point3D(1, 2, 3)\nvar point = Point(0, 0)\npoint := original }",
            "fn main() { consume(Point3D(1, 2, 3)) }",
            "fn main() { consumeAnonymous(Point3D(1, 2, 3)) }",
            "fn project(value Point3D) -> Point = value",
            "fn project(value Point3D) -> { x Int, y Int } = value",
            "fn main() { points [Point] = [Point3D(1, 2, 3)] }",
            "fn main() { points Set[Point] = Set()\npoints.add(Point3D(1, 2, 3)) }",
            "fn main() { values [Point: Str] = []\nvalues[Point3D(1, 2, 3)] := \"invalid\" }",
            "fn main() { original = Point3D(1, 2, 3)\npoint Point | Label = original }",
            "fn main() { original = Point3D(1, 2, 3)\npair Pair[Point, Int] = Pair(original, 0) }",
            "fn main() { original = Point3D(1, 2, 3)\ncontainer { point { x Int, y Int } } = { point: original } }",
        ] {
            let result = check_program(&parse_inline(&format!("{declarations}\n{source}")));
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.message.contains("Point3D")
                        || diagnostic.message.contains("z Int")),
                "expected a shape-width type error for {source}: {:#?}",
                result.diagnostics,
            );
        }

        let accepted = check_program(&parse_inline(&format!(
            r#"{declarations}
shape Position {{
    y Int
    x Int
}}
class Consumer {{
    fn consume(value Str) -> Int = 0
    fn consume(value Point) -> Int = value.x
}}
fn project(value Point3D) -> Point = {{ ...value }}
fn main() {{
    original = Point3D(1, 2, 3)
    named = Point {{ ...original }}
    typed Point = {{ ...original }}
    forced Point = {{ ...original }}
    anonymous {{ x Int, y Int }} = {{ ...original }}
    identical Point = Position(2, 1)
    anonymousSource = {{ y: 2, x: 1 }}
    anonymousSame {{ x Int, y Int }} = anonymousSource
    namedSame Point = anonymousSource
    consume({{ ...original }})
    consumer = Consumer()
    consumer.consume({{ ...original }})
    anonymousWide = {{ x: 1, y: 2, z: 3 }}
    consumer.consume(({{ ...anonymousWide }}))
    consumeAnonymous({{ ...original }})
    points [Point] = [{{ ...original }}]
}}
"#
        )));
        assert!(
            accepted.diagnostics.is_empty(),
            "{:#?}",
            accepted.diagnostics
        );
    }

    #[test]
    fn shape_assignment_does_not_apply_target_field_initializers() {
        let program = parse_inline(
            r#"
shape Small {
    x Int
}

shape Full {
    x Int
    y Int = 42
}

fn main() -> Unit {
    source = Small(1)
    invalid Full = source
    constructed Full = Full { ...source }
    _ Int = constructed.y
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(result.diagnostics.len(), 1, "{:#?}", result.diagnostics);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_binding_type"
                    && diagnostic
                        .message
                        .contains("cannot assign value of type 'Small'")
                    && diagnostic
                        .message
                        .contains("to binding 'invalid' of type 'Full'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_directly_typed_class_and_shape_initializers() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Int
}

class User {
    name Str
}

fn main() -> Unit {
    point Point = { x: 1, y: 2 }
    explicitPoint Point = { x: 3, y: 4 }
    user User = User { name: "Ada" }
    explicitUser User = { name: "Grace" }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn class_targets_are_local_to_direct_declaration_initializers() {
        let accepted =
            check_path(workspace_root().join("examples/features/declaration_construction.lum"))
                .unwrap();
        assert!(
            accepted.diagnostics.is_empty(),
            "{:#?}",
            accepted.diagnostics
        );
        for body in [
            "fn build() -> User = new(\"Ada\")",
            "fn build() -> User = { name: \"Ada\" }",
            "fn main() { accept(new(\"Ada\")) }",
            "fn main() { accept(({ name: \"Ada\" })) }",
            "fn main() { team Team = { leader: new(\"Ada\") } }",
            "fn main() { team Team = { leader: { name: \"Ada\" } } }",
            "fn main() { users [User] = [{ name: \"Ada\" }] }",
            "fn main() { pair Pair[User, User] = Pair(new(\"Ada\"), new(\"Lin\")) }",
            "fn main() { user User = if true { { name: \"Ada\" } } else { User(\"Lin\") } }",
            "fn main() { values [Str: User] = []\nvalues[\"key\"] := new(\"Ada\") }",
            "fn other(user User = { name: \"Ada\" }) {}",
        ] {
            let source = format!(
                "class User {{ name Str }}\nclass Team {{ leader User }}\nfn accept(user User) {{}}\n{body}"
            );
            let result = check_program(&parse_inline(&source));
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code
                        == "class_construction_requires_explicit_target"),
                "{body}: {:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn rejects_class_construction_outside_directly_typed_initializers() {
        let program = parse_inline(
            r#"
class User {
    name Str
}

shape Profile {
    name Str
}

class Team {
    leader User
}

fn makeInvalid() -> User = { name: "Return" }

fn accept(user User) -> Unit = {}

fn main() -> Unit {
    profile Profile = { name: "Ada" }
    contextual User = { name: "Ada" }
    explicit User = User { name: "Ada" }
    invalid User = { name: "Ada" }
    accept({ name: "Argument" })
    team Team = { leader: { name: "Nested" } }
    users [Str: User] = []
    users["indexed"] := { name: "Indexed" }
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(result.diagnostics.len(), 4, "{:#?}", result.diagnostics);
        assert!(
            result.diagnostics.iter().all(|diagnostic| {
                diagnostic.code == "class_construction_requires_explicit_target"
                    && diagnostic
                        .message
                        .contains("bare field braces cannot construct class 'User'")
                    && diagnostic.message.contains("{ ... }")
                    && diagnostic.message.contains("User { ... }")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_parenthesized_contextual_new_for_non_constructible_expected_types() {
        let program = parse_inline(
            r#"
interface Reader {
    fn read() -> Str
}

class Success {}
class Failure {}

fn generic[T]() -> T = new()

fn main() -> Unit {
    reader Reader = new()
    anything Any = new()
    outcome Success | Failure = new()
}
"#,
        );
        let result = check_program(&program);
        let diagnostics = result
            .diagnostics
            .iter()
            .filter(|diag| diag.code == "invalid_contextual_construction")
            .collect::<Vec<_>>();
        assert_eq!(diagnostics.len(), 4, "{:#?}", result.diagnostics);
        assert!(
            diagnostics
                .iter()
                .any(|diag| diag.message.contains("object with Reader")),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_forced_braces_for_interface_and_union_targets() {
        let program = parse_inline(
            r#"
interface Named {
    name -> Str
}

class Success { message Str }
class Failure { message Str }

fn main() -> Unit {
    value Named = { name: "Ada" }
    result Success | Failure = { message: "no target" }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "invalid_binding_type")
                .count()
                >= 2,
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_contextual_construction_that_would_choose_an_overload_target() {
        let program = parse_inline(
            r#"
shape User { name Str }
shape Admin { name Str }

class Saver {
    fn save(user User) -> Unit = {}
    fn save(admin Admin) -> Unit = {}
}

fn main(ready Bool) -> Unit {
    saver = Saver()
    saver.save({ name: "Ada" })
    saver.save(({ name: "Grace" }))
    saver.save(new("Linus"))
    saver.save((new("Margaret")))
    saver.save(if ready {
        { name: "Barbara" }
    } else {
        { name: "Evelyn" }
    })
    saver.save({
        { name: "Annie" }
    })
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "ambiguous_contextual_construction")
                .count(),
            6,
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_explicit_construction_to_resolve_an_overload_target() {
        let program = parse_inline(
            r#"
class User { name Str }
class Admin { name Str }

class Saver {
    fn save(user User) -> Unit = {}
    fn save(admin Admin) -> Unit = {}
}

fn main(ready Bool) -> Unit {
    saver = Saver()
    saver.save(User { name: "Ada" })
    saver.save(User("Grace"))
    saver.save(if ready {
        User { name: "Barbara" }
    } else {
        User { name: "Evelyn" }
    })
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_contextual_new_without_expected_type() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    point = new(4, 5)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_contextual_construction"
                    && diag.message.contains("requires an expected class or shape")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_anonymous_shape_as_named_shape_enum_payload() {
        let program = parse_inline(
            r#"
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

fn route() -> Result[HttpResponse, HttpError] {
    Err({ status: 400, body: "bad request" })
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn requires_explicit_construction_from_class_to_shape() {
        let program = parse_inline(
            r#"
class Pixel {
    x Int
    y Int
}

shape Point {
    x Int
    y Int
}

fn main() -> Int {
    pixel Pixel = Pixel(4, 5)
    implicit Point = pixel
    explicit Point = { ...pixel }
    roundTrip Pixel = Pixel { ...explicit }
    explicit.x + explicit.y + roundTrip.x + roundTrip.y
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(result.diagnostics.len(), 1, "{:#?}", result.diagnostics);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_binding_type"
                    && diagnostic
                        .message
                        .contains("cannot assign value of type 'Pixel'")
                    && diagnostic
                        .message
                        .contains("to binding 'implicit' of type 'Point'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_shape_with_interface_after_explicit_shape_projection() {
        let program = parse_inline(
            r#"
interface Named {
    fn label() -> Str
}

shape PointView with Named {
    x Int
    y Int

    fn label() -> Str = this.x + "," + this.y
}


class Pixel {
    x Int
    y Int
}

fn main() -> Unit {
    pixel Pixel = Pixel(4, 5)
    view PointView = { ...pixel }
    named Named = view
    _ Str = named.label()
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_class_to_interface_through_shape_without_explicit_shape_projection() {
        let program = parse_inline(
            r#"
interface Named {
    fn label() -> Str
}

shape PointView with Named {
    x Int
    y Int

    fn label() -> Str = this.x + "," + this.y
}


class Pixel {
    x Int
    y Int
}

fn main() -> Unit {
    pixel Pixel = Pixel(4, 5)
    named Named = pixel
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_binding_type"
                    && diag.message.contains("cannot assign value of type 'Pixel'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_pair_to_class_assignment() {
        let program = parse_inline(
            r#"
class User {
    name Str
    age Int
}

fn main() -> Unit {
    user User = Pair("Ada", 42)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_binding_type"
                    && diag
                        .message
                        .contains("cannot assign value of type 'Pair[Str, Int]' to binding 'user' of type 'User'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_contextual_new_with_wrong_field_type() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Str
}

fn main() -> Unit {
    point Point = { x: 4, y: 5 }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_argument_type"
                    && diag.message.contains("field 'y' in shape 'Point'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_positional_pattern_against_class_value() {
        let program = parse_inline(
            r#"
class Box {
    value Int
    label Str

    unpack(value, label)
}

fn main() -> Unit {
    box Box = Box(1, "x")
    match box {
        case (a, b) => OS.println(a, b)
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_irrefutable_if_let_positional_pattern() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    pair Pair[Int, Str] = Pair(1, "x")
    if let (left, right) = pair {
        OS.println(left, right)
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "irrefutable_if_let"
                    && diag.message.contains(
                        "if let pattern is irrefutable for value of type 'Pair[Int, Str]'",
                    )
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_irrefutable_if_let_type_pattern() {
        let program = parse_inline(
            r#"
class Worker {
}

fn main() -> Unit {
    worker Worker = Worker {}
    if let item Worker = worker {
        OS.println(item)
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "irrefutable_if_let"
                    && diag
                        .message
                        .contains("if let pattern is irrefutable for value of type 'Worker'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_incompatible_let_else_fallback() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    value Option[Int] = Some(1)
    let Some { value as item } = value else {
        {}
    }
    OS.println(item)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_let_else_fallback"
                    && diag
                        .message
                        .contains("fallback for 'item' has type 'Unit' but expects 'Int'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_single_binding_let_else_value_fallbacks() {
        let program = parse_inline(
            r#"
class User {
    name Str
    value Int
}

fn main() -> Unit {
    maybePair Option[Pair[Int, Int]] = None
    let Some { value as pair } = maybePair else Pair(1, 2)

    candidate Any = 0
    let User { name as customerName } = candidate else "Unknown"

    values [Int] = []
    let [first, _] = values else 0

    OS.println(pair, customerName, first)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_pair_fallback_for_multiple_let_else_bindings() {
        let program = parse_inline(
            r#"
class User {
    name Str
    value Int
}

fn main() -> Unit {
    candidate Any = 0
    let User { name, value } = candidate else Pair("fallback", 22)
    OS.println(name, value)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_let_else_fallback"
                    && diag.message.contains(
                        "fallback for 2 bindings ('name', 'value') must exit control flow",
                    )
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_value_fallback_for_whole_pattern_alias_with_component_bindings() {
        let program = parse_inline(
            r#"
class User {
    name Str
}

fn main() -> Unit {
    candidate Any = 0
    let User { name } as user = candidate else {
        name: "Unknown"
        user: User("Ada")
    }
    OS.println(name, user.name)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_let_else_fallback"
                    && diag.message.contains(
                        "pattern alias 'user' binds a whole value and components inside it",
                    )
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_exiting_alias_and_nested_pattern_fallbacks() {
        let program = parse_inline(
            r#"
class User {
    name Str
}

fn read(candidate Any) -> Str {
    let User { name } as user = candidate else return "missing"
    name + user.name
}

fn readWrapped(candidate User?) -> Str {
    let Some { value: User { name } } = candidate else return "Unknown"
    name
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_value_fallbacks_for_nested_patterns() {
        for (ty, head, fallback) in [
            (
                "User?",
                "Some { value: User { name } } = candidate",
                "\"Unknown\"",
            ),
            (
                "User?",
                "Some { value: User { name, age } } = candidate",
                "{ name: \"Unknown\", age: 0 }",
            ),
            (
                "User?",
                "Some { value: User { name as displayName } } = candidate",
                "\"Unknown\"",
            ),
            ("User?", "^User { name } = candidate", "\"Unknown\""),
            ("User?", "User { name } <- candidate", "\"Unknown\""),
            (
                "Any",
                "Envelope { user: User { name } } = candidate",
                "\"Unknown\"",
            ),
            (
                "Pair[Pair[Str, Int], Int]",
                "((name, _), _) = candidate",
                "\"Unknown\"",
            ),
            ("[[Str]]", "[[name], _] = candidate", "\"Unknown\""),
            (
                "Option[Pair[Str, Int]]",
                "Some { value: (name, _) } = candidate",
                "\"Unknown\"",
            ),
            (
                "Option[[Str]]",
                "Some { value: [name] } = candidate",
                "\"Unknown\"",
            ),
            ("Option[Int?]", "^^number = candidate", "0"),
        ] {
            let source = format!(
                "class User {{\n    name Str\n    age Int\n}}\nclass Envelope {{ user User }}\nfn read(candidate {ty}) {{\n    let {head} else {fallback}\n}}"
            );
            let result = check_program(&parse_inline(&source));
            assert!(
                result.diagnostics.iter().any(|diagnostic| {
                    diagnostic.code == "invalid_let_else_fallback"
                        && diagnostic
                            .message
                            .contains("nested destructuring requires an exiting")
                }),
                "{source}\n{:#?}",
                result.diagnostics
            );
            assert!(
                result
                    .diagnostics
                    .iter()
                    .all(|diagnostic| diagnostic.code == "invalid_let_else_fallback"),
                "{source}\n{:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn rejects_nested_value_fallbacks_in_any_grouped_clause() {
        for clauses in [
            "item <- other\nSome { value: User { name } } = candidate",
            "Some { value: User { name } } = candidate\nitem <- other",
        ] {
            let source = format!(
                "class User {{ name Str }}\nfn read(candidate User?, other Int?) {{\nlet {{\n{clauses}\n}} else {{ name: \"Unknown\", item: 0 }}\n}}"
            );
            let result = check_program(&parse_inline(&source));
            assert_eq!(
                result.diagnostics.len(),
                1,
                "{source}\n{:#?}",
                result.diagnostics
            );
            assert_eq!(result.diagnostics[0].code, "invalid_let_else_fallback");
            assert!(
                result.diagnostics[0]
                    .message
                    .contains("nested destructuring requires an exiting")
            );
        }
    }

    #[test]
    fn allows_flat_typed_and_sequence_value_fallbacks() {
        let program = parse_inline(
            r#"
class User { name Str }

fn read(candidate Any, maybe Int?, items [Any]) {
    let user User = candidate else User("Unknown")
    let User { name as displayName } = candidate else "Unknown"
    let Some { value Int as number } = maybe else 0
    let ^short = maybe else 0
    let [first Int, ...] = items else 0
    let (left, _) = Pair(1, 2) else 0
    let Some { value: _ as renamed } = maybe else 0
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_value_fallbacks_for_multiple_bindings() {
        for (head, fallback) in [
            (
                "User { name, age } = candidate",
                "{ name: \"Unknown\", age: 0 }",
            ),
            (
                "User { name as customerName, age } = candidate",
                "{ customerName: \"Unknown\", age: 0 }",
            ),
            ("User { name, age } = candidate", "defaults"),
            ("User { name, age } = candidate", "makeDefaults()"),
            ("User { name, age } = candidate", "User(\"Unknown\", 0)"),
            ("[first, ...rest] = items", "{ first: 0, rest: [] }"),
            ("(left, right) = pair", "{ left: 0, right: 0 }"),
            (
                "{\n        a <- maybeA\n        b <- maybeB\n    }",
                "{ a: 1, b: 2 }",
            ),
            (
                "{\n        a <- maybeA\n        b <- maybeB\n    }",
                "defaults",
            ),
        ] {
            let source = format!(
                "class User {{\n    name Str\n    age Int\n}}\nshape Defaults {{\n    name Str\n    age Int\n}}\nfn makeDefaults() -> Defaults = Defaults(\"Unknown\", 0)\nfn read(candidate Any, items [Int], pair Pair[Int, Int]?, maybeA Int?, maybeB Int?, defaults Defaults) {{\n    let {head} else {fallback}\n}}"
            );
            let result = check_program(&parse_inline(&source));
            let found: Vec<_> = result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "invalid_let_else_fallback")
                .collect();
            assert_eq!(found.len(), 1, "{source}\n{:#?}", result.diagnostics);
            assert!(
                found[0]
                    .message
                    .contains("must exit control flow; a value can replace only one binding"),
                "{source}\n{:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn allows_exiting_fallbacks_for_multiple_bindings() {
        let program = parse_inline(
            r#"
class User {
    name Str
    age Int
}

fn read(candidate Any, maybeA Int?, maybeB Int?) -> Str {
    let User { name, age } = candidate else return "Unknown"
    let {
        a <- maybeA
        b <- maybeB
    } else return "missing"
    name + age.toStr() + a.toStr() + b.toStr()
}

fn sum(values [Int?]) -> Int {
    var total = 0
    for value <- values {
        let {
            left <- value
            right <- value
        } else continue
        total += left + right
    }
    total
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn nested_record_patterns_bind_only_inner_names_unless_aliased() {
        let without_alias = parse_inline(
            r#"
class Address { city Str }
class User { address Address }

fn read(candidate Any) -> Str {
    let User { address: Address { city } } = candidate else return "Unknown"
    city + address.city
}
"#,
        );
        let result = check_program(&without_alias);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "undefined_name" && diagnostic.message.contains("address")
            }),
            "{:#?}",
            result.diagnostics
        );

        let with_alias = parse_inline(
            r#"
class Address { city Str }
class User { address Address }

fn read(candidate Any) -> Str {
    let User { address: Address { city } as address } = candidate else return "Unknown"
    city + address.city
}
"#,
        );
        let result = check_program(&with_alias);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_never_expression_fallbacks_for_nested_patterns() {
        let program = parse_inline(
            r#"
class User { name Str }
fn stop() -> Never = panic("missing")

fn read(candidate User?, flag Bool) {
    let Some { value: User { name } } = candidate else if flag { stop() } else { stop() }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_placeholder_lambda_shorthand() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    items = Vector(1, 2, 3)
    mapped = items.map(_ + 1)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_placeholder_expr"
                    && diag.message.contains("'_' is not a value")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_ignored_lambda_parameter_slots() {
        let program = parse_inline(
            r#"
fn consumeOne(f fn(Int) -> Int) -> Int = f(10)

fn consumeTwo(f fn(Int, Int) -> Int) -> Int = f(20, 3)

fn main() -> Unit {
    one = consumeOne((_) => 1)
    bare = consumeOne(_ => 1)
    left = consumeTwo((x, _) => x)
    right = consumeTwo((_, value) => value + 1)
    typed = consumeTwo((_ Int, value Int) => value + 2)
    both = consumeTwo((_, _) => 1)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_reading_ignored_lambda_parameter_slot() {
        let program = parse_inline(
            r#"
fn consumeTwo(f fn(Int, Int) -> Int) -> Int = f(20, 3)

fn main() -> Unit {
    value = consumeTwo((_, item) => _ + item)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_placeholder_expr"
                    && diag.message.contains("'_' is not a value")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn accepts_explicit_callback_parameters_and_forwarding() {
        let program = parse_inline(
            r#"
fn inner(value fn() -> Int) -> Int = value()

fn outer(value fn() -> Int) -> Int =
    inner(value)

fn main() -> Unit {
    result Int = outer { => 5 }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_implicit_wrapping_of_callback_arguments() {
        let program = parse_inline(
            r#"
fn consume(value fn() -> Int) -> Int = value()

fn main() {
    consume(5)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_argument_type"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_bare_values_in_all_callback_fallback_apis() {
        let result =
            check_path(workspace_root().join("examples/failures/fallback_requires_callback.lum"))
                .unwrap();
        let invalid_arguments = result
            .diagnostics
            .iter()
            .filter(|diag| diag.diagnostic.code == "invalid_argument_type")
            .count();
        assert_eq!(invalid_arguments, 6, "{:#?}", result.diagnostics);
    }

    #[test]
    fn permits_try_within_callback_return_boundary() {
        let program = parse_inline(
            r#"
fn delayed(value fn() -> Int?) -> Int? = value()

fn load() -> Option[Int] = Some(1)

fn main() -> Unit {
    result Int? = delayed { =>
        value = try load()
        Some(value)
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_diverging_let_else_with_continue() {
        let program = parse_inline(
            r#"
type MaybeInt =
    object NoneX {}
    | class SomeX { value Int }

fn main() -> Unit {
    values Vector[MaybeInt] = [MaybeInt.SomeX(1), MaybeInt.NoneX]
    for value <- values {
        let SomeX { value as item } = value else continue
        OS.println(item)
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_let_else_with_never_call_fallback() {
        let program = parse_inline(
            r#"
type MaybeInt =
    object NoneX {}
    | class SomeX { value Int }

fn fail() -> Never = panic("boom")

fn main(value MaybeInt) -> Unit {
    let SomeX { value as item } = value else fail()
    OS.println(item)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_let_else_inside_explicitly_typed_local_function() {
        let program = parse_inline(
            r#"
class IntRange {
    start Int
    end Int
}

fn contains(range Option[IntRange], value Int) -> Bool {
    fn outside(candidate Int) -> Bool {
        let bounds <- range else return false
        candidate < bounds.start || candidate > bounds.end
    }

    !outside(value)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_value_return_inside_implicit_unit_local_function() {
        let program = parse_inline(
            r#"
fn contains(range Option[Int], value Int) -> Bool {
    fn present() {
        let item <- range else return false
        item == value
    }

    true
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_return_type"
                    && diagnostic
                        .message
                        .contains("enclosing callable expects 'Unit'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn unannotated_equals_block_local_function_returns_unit() {
        let program = parse_inline(
            r#"
fn contains(range Option[Int], value Int) -> Bool {
    fn report() = {
        let item <- range else return
        println(item == value)
    }

    report()
    true
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn specializes_local_functions_with_omitted_parameter_types() {
        let program = parse_inline(
            r#"
class SomeService { fn invoke -> Str = "first" }
class AnotherService { fn invoke -> Str = "second" }
class IntSink { fn send(value Int) -> Str = "int" }
class StrSink { fn send(value Str) -> Str = "str" }

fn services -> Str {
    fn invoke(b) -> Str = b.invoke()
    first = invoke(SomeService {})
    second = invoke(AnotherService {})
    again = invoke(SomeService {})
    first + second + again
}

fn sinks -> Str {
    fn send(target, value) -> Str = target.send(value)
    send(IntSink(), 1) + send(StrSink(), "ok") + send(IntSink(), 2)
}

fn block(flag Bool) -> Int {
    fn pick(x, y) -> Int {
        if flag {
            return x.size
        }
        y.size
    }
    pick("ab", [1, 2]) + pick([true], "c")
}

fn identities -> Str {
    fn identity(x) -> _ = x
    n Int = identity(1)
    s Str = identity("hi")
    f fn(Int) -> Int = identity
    fn pair(x, count Int) -> Str = x.toStr() + count.toStr()
    typed fn(Str, Int) -> Str = pair
    s + n.toStr() + f(2).toStr() + pair(1, 2) + pair("a", 3) + typed("b", 4)
}

fn unitHelper -> Int {
    fn log(x) { println(x) }
    log(1)
    log("two")
    0
}

fn unused -> Int {
    fn never(x) -> Int = x.whatever()
    1
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn specialization_errors_name_the_requesting_use() {
        let program = parse_inline(
            r#"
class SomeService { fn invoke -> Str = "first" }

fn run -> Str {
    fn invoke(b) -> Str = b.invoke()
    first = invoke(SomeService {})
    third = invoke(42)
    first + third
}
"#,
        );
        let result = check_program(&program);
        let errors = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "unknown_member")
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 1, "{:#?}", result.diagnostics);
        assert!(
            errors[0]
                .message
                .contains("type 'Int' has no field or method 'invoke'")
        );
        assert_eq!(errors[0].span.start_pos.line, 5, "points at the body");
        assert!(
            errors[0].notes.iter().any(|note| note
                == "in local function 'invoke' checked with (b Int) for the use at 7:13"),
            "{:#?}",
            errors[0].notes
        );
        assert_eq!(result.diagnostics.len(), 1, "{:#?}", result.diagnostics);
    }

    #[test]
    fn specializations_check_explicit_returns_and_parameters() {
        for (source, code, needle) in [
            (
                "fn run -> Int {\n    fn size(x) -> Int = x\n    size(\"text\")\n}",
                "invalid_return_type",
                "function 'size' returns 'Str' but is declared as 'Int'",
            ),
            (
                "fn run -> Str {\n    fn tag(x, count Int) -> Str = x.toStr()\n    tag(1, \"two\")\n}",
                "invalid_argument_type",
                "argument for 'count' has type 'Str' but expects 'Int'",
            ),
            (
                "fn run -> Str {\n    fn tag(x) -> Str = x.toStr()\n    tag(1, 2)\n}",
                "invalid_argument_count",
                "call expects 1 arguments, got 2",
            ),
            (
                "fn run -> Str {\n    fn tag(x, count Int) -> Str = x.toStr()\n    tag(1)\n}",
                "invalid_argument_count",
                "missing argument 'count'",
            ),
        ] {
            let result = check_program(&parse_inline(source));
            assert!(
                result.diagnostics.iter().any(|diagnostic| {
                    diagnostic.code == code && diagnostic.message.contains(needle)
                }),
                "{source}\n{:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn rejects_context_dependent_arguments_and_bare_template_values() {
        let empty = check_program(&parse_inline(
            "fn run -> Int {\n    fn size(items) -> Int = items.size\n    size([])\n}",
        ));
        assert_eq!(empty.diagnostics.len(), 1, "{:#?}", empty.diagnostics);
        assert_eq!(
            empty.diagnostics[0].code,
            "cannot_infer_empty_collection_type"
        );

        let lambda = check_program(&parse_inline(
            "fn run -> Int {\n    fn size(items) -> Int = items.size\n    size(index => index + 1)\n}",
        ));
        assert_eq!(lambda.diagnostics.len(), 1, "{:#?}", lambda.diagnostics);
        assert_eq!(lambda.diagnostics[0].code, "unresolved_argument_type");
        assert_eq!(
            lambda.diagnostics[0].message,
            "the type of this argument is not known here, and local function 'size' does not call 'items' with arguments of known types, so 'items' cannot be inferred; write the type of 'items' or of the argument"
        );

        let bare = check_program(&parse_inline(
            "fn run -> Int {\n    fn identity(x) -> _ = x\n    g = identity\n    g(1)\n}",
        ));
        assert!(
            bare.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "unresolved_local_function_type"
                    && diagnostic.message.contains("fn(T) -> ...' is expected")
            }),
            "{:#?}",
            bare.diagnostics
        );

        let arity = check_program(&parse_inline(
            "fn run -> Int {\n    fn identity(x) -> _ = x\n    g fn(Int, Int) -> Int = identity\n    g(1, 2)\n}",
        ));
        assert_eq!(arity.diagnostics.len(), 1, "{:#?}", arity.diagnostics);
        assert_eq!(arity.diagnostics[0].code, "local_function_arity_mismatch");
        assert_eq!(
            arity.diagnostics[0].message,
            "local function 'identity' takes 1 parameter, but this use expects 'fn(Int, Int) -> Int' with 2"
        );

        let any = check_program(&parse_inline(
            "fn run {\n    fn identity(x) -> _ = x\n    println(identity)\n}",
        ));
        assert_eq!(any.diagnostics.len(), 1, "{:#?}", any.diagnostics);
        assert_eq!(any.diagnostics[0].code, "unresolved_local_function_type");

        let ret = check_program(&parse_inline(
            "fn run -> Bool {\n    fn identity(x) -> _ = x\n    g fn(Int) -> Bool = identity\n    g(1)\n}",
        ));
        assert_eq!(ret.diagnostics.len(), 1, "{:#?}", ret.diagnostics);
        assert_eq!(ret.diagnostics[0].code, "local_function_return_mismatch");
        assert_eq!(
            ret.diagnostics[0].message,
            "local function 'identity' returns 'Int' when its parameters are (Int), but this use expects 'fn(Int) -> Bool', which returns 'Bool'"
        );

        let param = check_program(&parse_inline(
            "fn run -> Str {\n    fn tag(x, count Int) -> Str = x.toStr() + count.toStr()\n    g fn(Str, Str) -> Str = tag\n    g(\"a\", \"b\")\n}",
        ));
        assert_eq!(param.diagnostics.len(), 1, "{:#?}", param.diagnostics);
        assert_eq!(
            param.diagnostics[0].code,
            "local_function_parameter_mismatch"
        );
        assert_eq!(
            param.diagnostics[0].message,
            "local function 'tag' declares parameter 'count' as 'Int', but this use expects 'fn(Str, Str) -> Str', where it is 'Str'"
        );

        let explicit_ok = check_program(&parse_inline(
            "fn run -> Str {\n    fn tag(x, count Int) -> Str = x.toStr() + count.toStr()\n    g fn(Str, Int) -> Str = tag\n    g(\"a\", 1)\n}",
        ));
        assert!(
            explicit_ok.diagnostics.is_empty(),
            "{:#?}",
            explicit_ok.diagnostics
        );
    }

    #[test]
    fn binds_named_arguments_to_local_functions_by_declaration_name() {
        let result = check_program(&parse_inline(
            "fn run -> Str {\n    fn label(a, b) -> _ = a\n    x Int = label(b: \"str\", a: 42)\n    y Str = label(\"pos\", b: 2)\n    fn typed(a Int, b Str) -> Str = b + a.toStr()\n    z = typed(b: \"n\", a: x)\n    w = [1, 2].map(n => typed(b: y, a: n))\n    z + w.size.toStr()\n}",
        ));
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        // An unknown or repeated name is reported once, without a follow-on
        // count error.
        let unknown = check_program(&parse_inline(
            "fn run -> Int {\n    fn label(a, b) -> _ = a\n    label(c: 1, a: 2)\n}",
        ));
        let codes = unknown
            .diagnostics
            .iter()
            .map(|diagnostic| &*diagnostic.code)
            .collect::<Vec<_>>();
        assert_eq!(
            codes,
            ["unknown_argument_name"],
            "{:#?}",
            unknown.diagnostics
        );
        assert_eq!(
            unknown.diagnostics[0].message,
            "local function 'label' has no parameter named 'c'"
        );
        let repeated = check_program(&parse_inline(
            "fn run -> Int {\n    fn label(a, b) -> _ = a\n    label(a: 1, a: 2, b: 3)\n}",
        ));
        let codes = repeated
            .diagnostics
            .iter()
            .map(|diagnostic| &*diagnostic.code)
            .collect::<Vec<_>>();
        assert_eq!(codes, ["duplicate_argument"], "{:#?}", repeated.diagnostics);

        // Typed local functions bind by name too; a value of function type
        // has no parameter names and binds by position.
        let typed = check_program(&parse_inline(
            "fn run -> Int {\n    fn label(a Int, b Str) -> Int = a\n    g fn(Int, Str) -> Int = label\n    label(c: 1, b: \"x\") + g(a: 1, b: \"x\")\n}",
        ));
        let messages = typed
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            [
                "callable has no parameter named 'c'",
                "callable has no parameter named 'a'",
                "callable has no parameter named 'b'",
            ],
            "{:#?}",
            typed.diagnostics
        );
    }

    #[test]
    fn infers_callback_parameters_from_how_the_body_calls_them() {
        let result = check_program(&parse_inline(
            "fn run -> Str {\n    fn identity(x) -> _ = x\n    fn apply(g, value Int) -> Int = g(value)\n    a = apply(identity, 1)\n    fn first(items) -> Int = items(0)\n    b = first(index => index + 1)\n    fn applyBoth(g, x) -> Int = g(x)\n    c = applyBoth(n => n * 2, 21)\n    fn pick(f, g) -> Int = f(g(1))\n    d = pick(a => a + 1, b => b * 10)\n    fn twice(f, x Int) -> Int {\n        y = f(x)\n        f(y)\n    }\n    e = twice(n => n + 5, 0)\n    fn viaSibling(h, value Int) -> Str {\n        fn show(x) -> Str = x.toStr()\n        show(h(value))\n    }\n    f = viaSibling(n => n + 0.5, 1)\n    (a + b + c + d + e).toStr() + f\n}",
        ));
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

        let conflict = check_program(&parse_inline(
            "fn run -> Int {\n    fn mixed(f) -> Int = f(1) + f(\"a\")\n    mixed(x => 1)\n}",
        ));
        assert_eq!(conflict.diagnostics.len(), 1, "{:#?}", conflict.diagnostics);
        assert_eq!(conflict.diagnostics[0].code, "unresolved_argument_type");
        assert_eq!(
            conflict.diagnostics[0].message,
            "local function 'mixed' calls 'f' with different argument types, (Int) and (Str), so 'f' cannot be inferred from this argument; write the type of 'f' or of the argument"
        );

        let arity = check_program(&parse_inline(
            "fn run -> Int {\n    fn first(items) -> Int = items(0)\n    first((a, b) => a + b)\n}",
        ));
        assert_eq!(arity.diagnostics.len(), 1, "{:#?}", arity.diagnostics);
        assert_eq!(arity.diagnostics[0].code, "invalid_argument_type");
        assert_eq!(
            arity.diagnostics[0].message,
            "this lambda takes 2 parameters, but local function 'first' calls 'items' with 1 argument"
        );

        let body = check_program(&parse_inline(
            "fn run -> Int {\n    fn first(items) -> Int = items(0)\n    first(index => index + \"a\")\n}",
        ));
        assert_eq!(body.diagnostics.len(), 1, "{:#?}", body.diagnostics);
        assert_eq!(body.diagnostics[0].code, "invalid_return_type");
        assert!(
            body.diagnostics[0]
                .notes
                .iter()
                .any(|note| note.contains("checked with (items fn(Int) -> Str)")),
            "{:#?}",
            body.diagnostics
        );

        let recursive = check_program(&parse_inline(
            "fn run -> Int {\n    fn selfish(g) -> Int = selfish(g)\n    selfish(x => x)\n}",
        ));
        assert_eq!(
            recursive.diagnostics.len(),
            1,
            "{:#?}",
            recursive.diagnostics
        );
        assert_eq!(
            recursive.diagnostics[0].code,
            "recursive_local_function_parameters"
        );
    }

    #[test]
    fn rejects_recursive_local_functions_with_omitted_parameter_types() {
        for source in [
            "fn run -> Int {\n    fn countDown(n) -> Int = if n == 0 then 0 else countDown(n - 1)\n    countDown(3)\n}",
            "fn run {\n    fn grow(x, remaining Int) {\n        if remaining > 0 {\n            grow([x], remaining - 1)\n        }\n    }\n    grow(1, 3)\n}",
            "fn run -> Int {\n    fn outer(n) -> Int {\n        fn inner(m Int) -> Int = outer(m)\n        inner(n)\n    }\n    outer(1)\n}",
        ] {
            let result = check_program(&parse_inline(source));
            let errors = result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "recursive_local_function_parameters")
                .collect::<Vec<_>>();
            assert_eq!(errors.len(), 1, "{source}\n{:#?}", result.diagnostics);
            assert!(
                errors[0]
                    .message
                    .contains("calls itself, so its parameter types cannot be inferred"),
                "{source}"
            );
            assert!(
                errors[0]
                    .notes
                    .iter()
                    .any(|note| note.contains("is declared at")),
                "{source}\n{:#?}",
                errors[0].notes
            );
        }
        let typed = check_program(&parse_inline(
            "fn run -> Int {\n    fn countDownTyped(n Int) -> Int = if n == 0 then 0 else countDownTyped(n - 1)\n    countDownTyped(3)\n}",
        ));
        assert!(typed.diagnostics.is_empty(), "{:#?}", typed.diagnostics);
    }

    #[test]
    fn requires_parameter_types_outside_local_functions() {
        let result = check_program(&parse_inline(
            r#"
fn top(a) -> Int = a

class Account {
    fn deposit(amount, note Str) { println(note) }
}

fn main -> Int {
    fn local(x) -> Int = 1
    local(2) + top(1)
}
"#,
        ));
        let errors = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "missing_parameter_type")
            .map(|diagnostic| diagnostic.message.clone())
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 2, "{:#?}", result.diagnostics);
        assert!(errors[0].contains("parameter 'a' needs a type"));
        assert!(errors[1].contains("parameter 'amount' needs a type"));
    }

    #[test]
    fn infers_local_function_return_types() {
        let program = parse_inline(
            r#"
fn lookup(id Int) -> Str? = if id == 1 then Some("one") else None

class Handler {
    fn shouldRetry(status Int, attempts Int) -> Bool {
        fn policy(code Int) -> _ = {
            retryable: code == 429
            limit: 3
        }

        rule = policy(status)
        rule.retryable && attempts < rule.limit
    }
}

fn main {
    fn find(id Int) -> _ = lookup(id)
    fn classify(n Int) -> _ {
        if n < 0 {
            return "negative"
        }
        if n == 0 then return "zero"
        "positive"
    }
    fn pairUp(a Int, b Str) -> _ = Pair(a, b)
    found Str = find(1) ?? "none"
    label Str = classify(0)
    second Str = pairUp(1, "x").second
    println(found, label, second)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_wildcard_as_a_complete_type_outside_local_function_returns() {
        for source in [
            "fn f -> _ = 1",
            "class A {\n    fn f -> _ = 1\n}",
            "class A {\n    g -> _ = 1\n}",
            "interface I {\n    fn f -> _\n}",
            "fn f(x _) -> Int = 1",
            "fn main {\n    x _ = 1\n}",
            "shape S { x _ }",
            "fn main {\n    fn h(cb fn(_) -> Int) -> Int = 1\n}",
            "fn main {\n    fn h(cb fn(Int) -> _) -> Int = 1\n}",
            "fn main {\n    fn h -> { x _ } = { x: 1 }\n}",
        ] {
            let program = parse_inline(source);
            let result = check_program(&program);
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "wildcard_type_annotation"),
                "{source}\n{:#?}",
                result.diagnostics
            );
        }
        for source in [
            "fn main {\n    values [_] = [1, 2]\n    println(values.size)\n}",
            "fn main {\n    fn helper -> _ = 1\n    println(helper())\n}",
        ] {
            let program = parse_inline(source);
            let result = check_program(&program);
            assert!(
                result.diagnostics.is_empty(),
                "{source}\n{:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn reports_local_function_return_types_that_cannot_be_inferred() {
        for (source, code) in [
            (
                "fn main {\n    fn left -> _ = Left(5)\n    println(left())\n}",
                "unresolved_return_type",
            ),
            (
                "fn main {\n    fn spin -> _ = spin()\n    println(spin())\n}",
                "unresolved_return_type",
            ),
            (
                "fn main {\n    fn maybe(flag Bool) -> _ = if flag then Some(1) else None\n    println(maybe(true))\n}",
                "unresolved_return_type",
            ),
            (
                "fn risky(value Int?) -> Int? {\n    fn inner -> _ = try value\n    inner()\n}",
                "invalid_try",
            ),
        ] {
            let program = parse_inline(source);
            let result = check_program(&program);
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == code),
                "{source}\n{:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn explicit_local_function_return_types_are_still_enforced() {
        let program =
            parse_inline("fn main {\n    fn helper -> Int = \"x\"\n    println(helper())\n}");
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "invalid_return_type"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_value_body_when_return_type_is_omitted() {
        let program = parse_inline(
            r#"
fn isMissing(value Option[Int]) = {
    value is None
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "discarded_expression"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_extract_shorthand_forms() {
        let program = parse_inline(
            r#"
fn main(
    optionValue Option[Int],
    resultValue Result[Int, Str],
    eitherValue Either[Str, Int]
) -> Int {
    let optionItem <- optionValue else return 0
    let resultItem <- resultValue else return 1
    let eitherItem <- eitherValue else return 2
    let {
        left <- optionValue
        middle <- resultValue
        right <- eitherValue
    } else return 3
    if let branch <- optionValue {
        return optionItem + resultItem + eitherItem + left + middle + right + branch
    }
    return optionItem + resultItem + eitherItem
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_extraction_loops_built_from_let_else() {
        let program = parse_inline(
            r#"
fn sum(start Option[Int]) -> Int {
    var current = start
    var total = 0
    for true {
        let value <- current else break
        if value <= 0 {
            break
        }
        total += value
        current := None
    }
    total
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_non_bool_loop_conditions() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    for 1 {
        break
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_condition_type"
                    && diagnostic.message == "loop condition must be Bool"
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_bare_zero_payload_union_variants() {
        let program = parse_inline(
            r#"
type MaybeInt =
    object Missing {}
    | class Present { value Int }

fn main() -> Unit {
    first MaybeInt = Missing
    second MaybeInt = MaybeInt.Missing
    third MaybeInt = Present(1)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn materializes_bare_zero_payload_variant_patterns() {
        let program = parse_inline(
            r#"
fn mapOption[X](value Option[Int], f fn(Int) -> X) -> Option[X] {
    match value {
        case Some { value as item } => Some(f(item))
        case None => None
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_bare_union_variants_with_payloads() {
        let program = parse_inline(
            r#"
fn main(value Option[Int]) -> Int {
    match value {
        case Some => 1
        case None => 0
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "bare_payload_pattern"
                    && diag
                        .message
                        .contains("bare case pattern 'Some' has a payload")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_bare_zero_cases_singletons_and_whole_pattern_aliases() {
        let program = parse_inline(
            r#"
class User {
    name Str
}

type Status =
    object Pending {}
    | object Complete {}

type Payload =
    class Item { value Int }
    | object Empty {}

object Ready {}

fn main(value Any, status Status, maybe Option[Int], payload Payload) -> Unit {
    match status {
        case Pending => {}
        case Complete => {}
    }
    match value {
        case User { name } as user => println(name, user.name)
        case _ as other => println(other)
    }
    match Ready {
        case Ready => {}
    }
    match maybe {
        case Some { value as item } as some => println(item, some.value)
        case None => {}
    }
    match payload {
        case Payload.Item { value as item } as whole => println(item, whole.value)
        case Payload.Empty => {}
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_union_variant_default_constructor_shapes() {
        let program = parse_inline(
            r#"
type Outcome =
    class Left {
        value Str
        tag Str = "left"
    }
    | object Empty {}

fn main() -> Unit {
    omitted Outcome = Outcome.Left("bad")
    explicit Outcome = Outcome.Left("bad", "custom")
    namedOmitted Outcome = Outcome.Left { value: "named" }
    namedExplicit Outcome = Outcome.Left { value: "named", tag: "custom" }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn constructed_union_alternatives_keep_their_concrete_type() {
        let program = parse_inline(
            r#"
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

fn identity[T](value T) -> T = value

fn main() -> Unit {
    circle = Circle(10)
    println(circle.diameter, circle.radius, circle.kind(), describe(circle))
    println(Shape.Circle(12).diameter)
    println(Circle { diameter: 4 }.diameter)
    widened Shape = Circle(3)
    println(widened.kind())
    boxed = Box(7)
    println(boxed.value + 1)
    generic Boxed[Int] = Box(7)
    println(identity(Circle(4)).diameter)
    println(Empty.label(), Shape.Empty.label())
    figures = [Circle(1), Rect(1, 2)]
    println(figures.size)
    either = if true then Circle(1) else Rect(1, 2)
    println(either.kind())
    println(Circle(1) == Circle(1), widened == Empty)
    match Circle(7) {
        case Circle { diameter } => println(diameter)
    }
    var current = Circle(1)
    current := Circle(2)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn widened_union_alternatives_need_narrowing_again() {
        let program = parse_inline(
            r#"
type Shape =
    class Rect {
        width Int
        height Int
    }
    | class Circle {
        diameter Int
    }

fn main() -> Unit {
    figure Shape = Circle(10)
    println(figure.diameter)
    var current = Circle(1)
    current := Rect(1, 2)
    figures = [Circle(1), Rect(1, 2)]
    println(figures[0].diameter)
}
"#,
        );
        let result = check_program(&program);
        let messages = result
            .diagnostics
            .iter()
            .map(|diag| (&*diag.code, diag.message.clone()))
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            vec![
                (
                    "unknown_member",
                    "type 'Shape' has no field or method 'diameter'".to_string()
                ),
                (
                    "invalid_assignment_type",
                    "cannot assign value of type 'Shape.Rect' to target of type 'Shape.Circle'"
                        .to_string()
                ),
                (
                    "unknown_member",
                    "type 'Shape' has no field or method 'diameter'".to_string()
                ),
            ],
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn lifted_core_constructors_keep_their_union_type() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    some = Some(5)
    println(some ?? 0)
    none Int? = None
    println(none ?? 1)
    ok = Ok(5)
    println(ok.toOption() ?? 0)
    println(Some(5) == some)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_members_declared_by_union_alternatives() {
        let program = parse_inline(
            r#"
type Shape =
    class Rect {
        width Int
        height Int

        area -> Int = this.width * this.height
    }
    | shape Circle {
        diameter Int

        radius -> Int = this.diameter / 2

        fn fits(limit Int) -> Bool = diameter <= limit

        private fn half -> Int = this.diameter / 2

        fn describe -> Str = "r=" + radius.toStr() + " half=" + half().toStr()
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
    case Circle { diameter: _ } as c => c.describe() + c.kind() + c.radius.toStr() + c.fits(3).toStr()
    case Rect { width } as r => width.toStr() + r.area.toStr()
    case Empty as e => e.label()
}

fn main() -> Unit {
    first Shape = Circle(12)
    if first is Circle {
        println(first.diameter, first.radius, first.fits(12), first.kind())
    }
    if first is Rect then println(first.area)
    boxed Boxed[Int] = Box(7)
    if boxed is Box then println(boxed.unwrapOr(0))
    missing Boxed[Int] = Missing
    if missing is Missing then println(missing.unwrapOr(3))
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_alternative_members_outside_their_alternative() {
        let program = parse_inline(
            r#"
type Shape =
    class Rect {
        width Int
        height Int
    }
    | class Circle {
        diameter Int

        radius -> Int = this.diameter / 2

        fn fits(limit Int) -> Bool = this.diameter <= limit

        private fn half -> Int = this.diameter / 2
    }

fn main() -> Unit {
    figure Shape = Circle(10)
    println(figure.radius)
    println(figure.fits(3))
    if figure is Rect {
        println(figure.radius)
    }
    if figure is Circle {
        println(figure.half())
    }
}
"#,
        );
        let result = check_program(&program);
        let messages = result
            .diagnostics
            .iter()
            .filter(|diag| diag.code == "unknown_member")
            .map(|diag| diag.message.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            messages,
            vec![
                "type 'Shape' has no field or method 'radius'",
                "type 'Shape' has no field or method 'fits'",
                "type 'Shape.Rect' has no field or method 'radius'",
                "type 'Shape.Circle' has no field or method 'half'",
            ],
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_alternative_member_collisions_and_shadowing_extensions() {
        let program = parse_inline(
            r#"
type Shape =
    class Rect {
        width Int
        height Int

        fn label -> Str = "rect"
    }
    | class Circle {
        diameter Int

        diameter -> Int = 4
    }

ext Shape {
    fn label -> Str = "shape"
    fn diameter -> Int = 0
    fn width -> Int = 0
}

fn main() -> Unit {}
"#,
        );
        let result = check_program(&program);
        let codes = result
            .diagnostics
            .iter()
            .map(|diag| (&*diag.code, diag.message.as_str()))
            .collect::<Vec<_>>();
        assert!(
            codes.contains(&(
                "member_name_collision",
                "member 'diameter' on 'Shape.Circle' is declared as both a stored field and a getter; stored fields, getters, and methods must use distinct names"
            )),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            codes.contains(&(
                "extension_shadows_alternative_member",
                "extension method 'label' on 'Shape' collides with method 'label' of alternative 'Rect'; union extensions and alternative members share one name space"
            )),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            codes.contains(&(
                "extension_shadows_alternative_member",
                "extension method 'diameter' on 'Shape' collides with getter 'diameter' of alternative 'Circle'; union extensions and alternative members share one name space"
            )),
            "{:#?}",
            result.diagnostics
        );
        // Extension members named like alternative fields are the usual shared
        // accessors, so `width` never collides.
        assert!(
            !codes.iter().any(
                |(code, message)| *code == "extension_shadows_alternative_member"
                    && message.contains("'width'")
            ),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn materializes_bare_union_variant_in_expected_shape_field() {
        let program = parse_inline(
            r#"
class Node {
    value Int
}

fn missing() -> { node Option[Node] } {
    return { node: None }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_zero_payload_union_variant_call_syntax() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    value Option[Int] = None()
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_union_variant_call"
                    && diag
                        .message
                        .contains("union variant 'None' does not accept call syntax")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_plain_let_only_for_irrefutable_patterns() {
        let program = parse_inline(
            r#"
fn main() -> Int {
    pair Pair[Int, Int] = Pair(4, 5)
    let (left, right) = pair
    return left + right
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_refutable_plain_let_patterns_without_else() {
        let program = parse_inline(
            r#"
fn main(optionValue Option[Int]) -> Int {
    knownOption = Some(4)
    let Some { value as optionItem } = optionValue
    let {
        Some { value as knownItem } = knownOption
    }
    return 0
}
"#,
        );
        let result = check_program(&program);
        let matches = result
            .diagnostics
            .iter()
            .filter(|diag| {
                diag.code == "refutable_let_pattern"
                    && diag.message.contains("add an 'else' fallback")
            })
            .count();
        assert_eq!(matches, 2, "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_extract_shorthand_for_unknown_source_type() {
        let program = parse_inline(
            r#"
fn main(value) -> Int {
    let item <- value else return 0
    return 0
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_extract_pattern"
                    && diag.message.contains("requires a known source type")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_refutable_pattern_in_short_for_yield_generator() {
        let program = parse_inline(
            r#"
fn values(options [Int?]) -> [Int] =
    for Some { value } <- options yield value
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "refutable_for_pattern"
                    && diag
                        .message
                        .contains("for pattern must be irrefutable for value of type 'Option[Int]'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_discarded_pure_trailing_expression_in_unit_callable() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    value Int = 10
    value + 5
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "discarded_expression"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_discarded_identifier_statement() {
        let program = parse_inline(
            r#"
fn main() -> Int {
    value Int = 10
    value
    return 0
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "discarded_expression"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_discarded_call_expression_in_unit_callable() {
        let program = parse_inline(
            r#"
fn sideEffect() -> Int = 5

fn main() -> Unit {
    sideEffect()
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_discarded_pure_expression_in_if_branch() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    if true {
        1 + 2
    } else {
        3 + 4
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "discarded_expression"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_defer_call_and_block() {
        let program = parse_inline(
            r#"
fn cleanup() -> Unit {}

fn main() -> Unit {
    defer cleanup()
    defer {
        OS.println("later")
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_control_flow_inside_defer_block() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    defer {
        return {}
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_defer_control_flow"
                    && diag.message.contains("defer block cannot contain 'return'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_generic_reflection_type_annotations() {
        let program = parse_inline(
            r#"
class User {
    name Str
}

type Status =
    object Pending {}
    | object Complete {}

fn main() -> Unit {
    user User = User("Ada")
    declared Type[User] = typeOf[User]
    actual Type[User] = user.runtimeType
    unknown Type[_] = declared
    anyMetadata Type[Any] = typeOf[Any]
    classType ClassType[User] = declared.asClass() !
    unknownClass ClassType[_] = classType
    unionType UnionType[Status] = typeOf[Status].asUnion() !
    fieldType Type[_] = (classType.fields.at(0) !).fieldType
    OS.println(actual.name !, unknown.name !, anyMetadata.kind, unknownClass.name !, unionType.name !, fieldType.name !)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_existential_type_erasure_and_capture_reads() {
        let program = parse_inline(
            r#"
fn speak(values Vector[_]) -> Unit {
    OS.println(values.size)
}

fn intStrMap() -> Map[Int, Str] = Map()
fn strIntMap() -> Map[Str, Int] = Map()

fn main() -> Unit {
    a Vector[_] = Vector(1, 2, 3)
    b Map[_, Str] = intStrMap()
    c Map[_, _] = strIntMap()

    first Any = a[0]
    captured = a[0]
    sameCapture = captured

    speak(a)
    OS.println(a.size, b.size, c.size, first, sameCapture)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_writes_through_existential_list_capture() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    values Vector[_] = Vector(1, 2, 3)
    values.add(7)
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_argument_type"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_writes_through_existential_map_captures() {
        let program = parse_inline(
            r#"
fn intStrMap() -> Map[Int, Str] = Map()
fn strIntMap() -> Map[Str, Int] = Map()

fn main() -> Unit {
    keyErased Map[_, Str] = intStrMap()
    valueErased Map[Str, _] = strIntMap()

    keyErased.put(1, "one")
    valueErased.put("one", 1)
}
"#,
        );
        let result = check_program(&program);
        let count = result
            .diagnostics
            .iter()
            .filter(|diag| diag.code == "invalid_argument_type")
            .count();
        assert!(count >= 2, "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_assigning_existential_capture_to_concrete_type() {
        let program = parse_inline(
            r#"
class SomeType {
    value Int
}

fn main() -> Unit {
    values Vector[_] = Vector(1, 2, 3)
    concrete SomeType = values[0]
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_binding_type"
                    && diag
                        .message
                        .contains("binding 'concrete' of type 'SomeType'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn keeps_existential_captures_equal_only_within_same_source() {
        let accepted = parse_inline(
            r#"
fn same[T](left T, right T) -> Unit {}

fn main() -> Unit {
    values Vector[_] = Vector(1, 2, 3)
    same(values[0], values[1])
}
"#,
        );
        let accepted_result = check_program(&accepted);
        assert!(
            accepted_result.diagnostics.is_empty(),
            "{:#?}",
            accepted_result.diagnostics
        );

        let rejected = parse_inline(
            r#"
fn same[T](left T, right T) -> Unit {}

fn main() -> Unit {
    left Vector[_] = Vector(1)
    right Vector[_] = Vector(2)
    same(left[0], right[0])
}
"#,
        );
        let rejected_result = check_program(&rejected);
        assert!(
            rejected_result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_argument_type"),
            "{:#?}",
            rejected_result.diagnostics
        );
    }

    #[test]
    fn rejects_exact_any_reflection_metadata_for_non_any_type() {
        let program = parse_inline(
            r#"
class User {
    name Str
}

fn main() -> Unit {
    metadata Type[Any] = typeOf[User]
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_binding_type"
                    && diag
                        .message
                        .contains("cannot assign value of type 'Type[User]'")
                    && diag
                        .message
                        .contains("binding 'metadata' of type 'Type[Any]'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn treats_runtime_type_of_any_as_unknown_metadata() {
        let program = parse_inline(
            r#"
fn inspect(value Any) -> Unit {
    metadata Type[_] = value.runtimeType
    exactAny Type[Any] = value.runtimeType
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_binding_type"
                    && diag
                        .message
                        .contains("cannot assign value of type 'Type[_]'")
                    && diag
                        .message
                        .contains("binding 'exactAny' of type 'Type[Any]'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_raw_reflection_type_annotations() {
        let program = parse_inline(
            r#"
class User {
    name Str
}

fn main() -> Unit {
    declared Type = typeOf[User]
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_binding_type"
                    && diag
                        .message
                        .contains("cannot assign value of type 'Type[User]'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn checks_empty_collection_literal_from_expected_type() {
        let program = parse_inline(
            r#"
fn countMap(values [Str: Int]) -> Int = values.size
fn countArray(values [Str]) -> Int = values.size
fn consume(rows Iterable[[Int]]) -> Unit = {}
fn emptyMap() -> [Str: Int] = []
fn emptyArray() -> [Str] = []

fn main() -> Int {
    directMap [Str: Int] = []
    directArray [Str] = []
    emptyIterable Iterable[[Int]] = []
    nestedVector [[Int]] = [[]]
    nestedIterable Iterable[[Int]] = [[]]
    consume([[]])
    return directMap.size + directArray.size + countMap([]) + countArray([]) + emptyMap().size + emptyArray().size
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_nested_vector_elements_incompatible_with_iterable_context() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    rows Iterable[[Int]] = [["wrong"]]
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "invalid_binding_type"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_declared_union_to_implement_iterable_through_shared_extension() {
        let program = parse_inline(
            r#"
type Maybe[T] with Iterable[T] =
    class Present { value T }
    | object Missing {}

ext Maybe[T] {
    fn iterator() -> Iterator[T] = match this {
        case Present { value } => [value].iterator()
        case Missing => Vector[T]().iterator()
    }
}

fn count(values Iterable[Int]) -> Int = {
    var result = 0
    for _ <- values {
        result += 1
    }
    result
}

fn main() -> Int {
    present Maybe[Int] = Present(1)
    missing Maybe[Int] = Missing
    count(present) + count(missing)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_vector_flat_map_callback_to_return_option() {
        let program = parse_inline(
            r#"
fn keepOdd(value Int) -> Int? = if value % 2 == 1 { Some(value) } else { None }

fn main() -> [Int] =
    [1, 2, 3].flatMap(value => keepOdd(value))
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_list_and_map_spread_literals() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    first = [1, 2]
    second = [3, 4]
    values [Int] = [0, ...first, ...second, 5]

    defaults [Str: Int] = ["one": 1, "shared": 2]
    overrides [Str: Int] = ["shared": 20, "three": 3]
    copy [Str: Int] = [...defaults]
    merged [Str: Int] = [...defaults, "two": 2, ...overrides]
    entries [Entry[Str, Int]] = [...merged.entries()]

    println(values.size, copy.size, merged.size, entries.size)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_cross_family_collection_spreads() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    values = [1, 2]
    entries [Str: Int] = ["one": 1]
    mixed = [...values, ...entries]
    invalidList = [0, ...entries]
    invalidMap [Str: Int] = [...values]
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "mixed_collection_spreads"),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_vector_spread"),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_map_spread"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_empty_collection_literal_without_expected_type() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    values = []
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "cannot_infer_empty_collection_type"
                    && diag
                        .message
                        .contains("cannot infer the type of empty collection '[]'")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_empty_collection_literal_for_non_bracket_collection_types() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    values Set[Int] = []
    array Array[Int] = []
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diag| diag.code == "invalid_empty_collection_context")
                .count(),
            2,
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_ambiguous_empty_collection_overload() {
        let program = parse_inline(
            r#"
class Consumer {

    new(values [Str]) {}
    new(values [Str: Int]) {}
}


fn main() -> Unit {
    consumer = Consumer([])
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "ambiguous_empty_collection"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn checks_unsafe_extract_for_lifted_values_and_linked_list_access() {
        let program = parse_inline(
            r#"
shape User {
    name Str
}

fn fromOption(value Option[User]) -> Str = value!.name
fn fromResult(value Result[Int, Str]) -> Int = value !
fn fromEither(value Either[Str, Int]) -> Int = value !
fn invoke(value Option[fn() -> Str]) -> Str = value!()
fn indexed(value Option[[Str: Int]]) -> Int = value!["first"]!
fn nested(value Option[Option[Int]]) -> Int = value!!

fn main() -> Unit {
    values LinkedList[Int] = LinkedList()
    values.add(5)
    first Int = values.at(0) !
    println(first)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_option_wrap_as_some_only() {
        let program = parse_inline(
            r#"
shape Point {
    x Int
    y Int
}

fn optionValue() -> Option[Int] = ^5
fn nestedValue() -> Option[Option[Int]] = ^^9
fn nestedNone() -> Option[Option[Int]] = ^None
fn choose(flag Bool) -> Option[Int] = if flag { ^1 } else { ^2 }
fn consume(value Option[Int]) -> Int = value ?? 0
fn inferred(values [Int]) -> Int = values.flatMap(value => [value]).at(0) ?? 0

fn main() -> Unit {
    inferred = ^1
    println(inferred! + 1)
    option Option[Int] = ^1
    point Point? = ^new(2, 3)
    result Result[Int, Str] = Ok(2)
    either Either[Str, Int] = Right(3)
    println(consume(^4))
    println(point!.x)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_option_wrap_outside_option_contexts_and_wrong_payloads() {
        let program = parse_inline(
            r#"
fn plainContext() -> Int = ^5
fn resultContext() -> Result[Int, Str] = ^5
fn eitherContext() -> Either[Str, Int] = ^5
fn wrongValue() -> Option[Int] = ^"five"
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "invalid_return_type")
                .count(),
            3,
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "invalid_optional_wrap_value"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_option_pattern_shorthand_for_non_option_union() {
        let program = parse_inline(
            r#"
type Other =
    class Some { value Int }
    | object Missing {}

fn read(value Other) -> Int = match value {
    case ^item => item
    case _ => 0
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "invalid_option_pattern"
                    && diagnostic.message.contains("requires an Option source")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn narrows_stable_identifier_inside_successful_is_branch() {
        let program = parse_inline(
            r#"
fn textSize(value Any) -> Int {
    if value is Str {
        return value.size
    }
    0
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn narrows_logical_right_operands_and_successful_and_branches() {
        let program = parse_inline(
            r#"
fn hasTextSize(value Any) -> Bool = value is Str && value.size == 4

fn textSize(value Any, enabled Bool) -> Int {
    if enabled && value is Str && value.size == 4 {
        return value.size
    }
    0
}

fn combinedSize(left Any, right Any) -> Int {
    if left is Str && right is Str && left.size > 0 && right.size > 0 {
        return left.size + right.size
    }
    0
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn preserves_positive_is_narrowing_after_early_exit() {
        let program = parse_inline(
            r#"
fn textSize(value Any) -> Int {
    if !(value is Str) {
        return 0
    }
    value.size
}

fn textSizeIsNot(value Any) -> Int {
    if value is not Str {
        return 0
    }
    value.size
}

fn textSizeInElse(value Any) -> Int {
    if value is not Str {
        return 0
    } else {
        return value.size
    }
}

fn textSizeWithElse(value Any) -> Int {
    if value is Str {
    } else {
        return 0
    }
    value.size
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn does_not_narrow_mutable_identifiers() {
        let program = parse_inline(
            r#"
fn textSize(source Any) -> Int {
    var value Any = source
    if value is Str {
        return value.size
    }
    0
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "unknown_member"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn models_runtime_collections_as_concrete_classes() {
        let ambient = default_inline_ambient();
        for name in ["Vector", "Map", "Array", "Set", "LinkedList"] {
            let ty = ambient
                .types
                .get(name)
                .unwrap_or_else(|| panic!("missing stdlib type {name}"));
            assert_eq!(ty.kind, TypeKind::Class, "{name} should be a class");
            assert!(
                ty.methods.contains_key("new"),
                "{name} should declare construction"
            );
        }
    }

    #[test]
    fn constructs_runtime_collection_classes_with_normal_class_syntax() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    vector Vector[Int] = Vector {}
    map Map[Str, Int] = Map {}
    array Array[Int] = Array(1, 2)
    set Set[Int] = Set(1, 2)
    linked LinkedList[Int] = LinkedList {}
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn infers_generic_constructor_arguments_from_values_and_expected_types() {
        let program = parse_inline(
            r#"
class Box[T] {
    value T

    new(value T) {
        this.value = value
    }
}

fn main() -> Unit {
    explicitSet Set[Str] = Set[Str]()
    contextualSet Set[Str] = Set()
    contextualNewSet Set[Str] = new()
    namedBraceSet = Set[Str] {}
    inferredSet = Set[Str]()
    anySet Set[Any] = Set[Any]()

    explicitMap Map[Str, Int] = Map[Str, Int]()
    contextualMap Map[Str, Int] = Map()
    contextualVector Vector[Int] = Vector()

    expectedBox Box[Str] = Box("hello")
    inferredBox = Box("world")
    explicitBox Box[Any] = Box[Any]("wide")
    contextualNew Box[Str] = new("new")

    println(
        explicitSet.size,
        contextualSet.size,
        contextualNewSet.size,
        namedBraceSet.size,
        inferredSet.size,
        anySet.size,
        explicitMap.size,
        contextualMap.size,
        contextualVector.size,
        expectedBox.value,
        inferredBox.value,
        explicitBox.value,
        contextualNew.value
    )
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_contextual_collection_braces_with_named_fields() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    values Set[Str] = { item: "Ada" }
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "no_matching_overload"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_uninferable_partial_and_wildcard_generic_construction() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    missing = Set()
    partial = Map[Str]()
    wildcard = Set[_]()
}
"#,
        );
        let result = check_program(&program);
        let codes = result
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code)
            .collect::<Vec<_>>();
        assert!(
            codes.contains(&"cannot_infer_constructor_type"),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            codes.contains(&"invalid_type_argument_count"),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            codes.contains(&"invalid_constructor_type_arguments"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn checks_direct_generic_bounds_and_cross_parameter_equality() {
        let program = parse_inline(
            r#"
interface Callable {
    fn call() -> Unit
}

class Action with Callable {
    fn call() -> Unit = {}
}

fn invoke[T with Callable](value T) -> Unit = value.call()

fn same[L, R when L = R](left L, right R) -> L = right

fn main() -> Unit {
    invoke(Action {})
    value Int = same(1, 2)
    println(value)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_conditions_on_generic_type_applications() {
        let program = parse_inline(
            r#"
interface Callable {
    fn call() -> Unit
}

class Action with Callable {
    fn call() -> Unit = {}
}

class Plain {}

class Box[T with Callable] {
    value T
}

class Pair[L, R when L = R] {
    left L
    right R
}

fn valid(value Box[Action]) -> Unit = value.value.call()
fn invalid(value Box[Plain]) -> Unit = {}
fn validPair(value Pair[Int, Int]) -> Unit = {}
fn invalidPair(value Pair[Int, Str]) -> Unit = {}
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "generic_bound_not_satisfied")
                .count(),
            1,
            "{:#?}",
            result.diagnostics
        );
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "generic_equality_not_satisfied")
                .count(),
            1,
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_unsatisfied_generic_bounds_and_equalities() {
        let program = parse_inline(
            r#"
interface Callable {
    fn call() -> Unit
}

class Plain {}

fn invoke[T with Callable](value T) -> Unit = value.call()
fn same[L, R when L = R](left L, right R) -> L = right

fn main() -> Unit {
    invoke(Plain {})
    _ = same(1, "two")
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "generic_bound_not_satisfied"),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "generic_equality_not_satisfied"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn checks_owner_type_conditions_on_generic_methods() {
        let program = parse_inline(
            r#"
interface Callable {
    fn call() -> Unit
}

class Action with Callable {
    fn call() -> Unit = {}
}

class Context[L, R] {
    fn invoke[when L with Callable](value L) -> Unit = value.call()
    fn merge[when L = R](value R) -> L = value
}

fn useContext(context Context[Action, Action], action Action) -> Action {
    context.invoke(action)
    return context.merge(action)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_unsatisfied_owner_type_conditions() {
        let program = parse_inline(
            r#"
interface Callable {
    fn call() -> Unit
}

class Plain {}

class Context[L, R] {
    fn invoke[when L with Callable](value L) -> Unit = value.call()
    fn merge[when L = R](value R) -> L = value
}

fn invalid(context Context[Plain, Str], plain Plain) -> Unit {
    context.invoke(plain)
    _ = context.merge("value")
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "generic_bound_not_satisfied"),
            "{:#?}",
            result.diagnostics
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "generic_equality_not_satisfied"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_unsafe_extract_from_plain_values() {
        let program = parse_inline(
            r#"
fn invalid(value Int) -> Int = value !
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diag| diag.code == "invalid_unsafe_extract"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn treats_unions_as_unordered_sets_and_allows_widening() {
        let program = parse_inline(
            r#"
class Cat {}
class Dog {}
class Bird {}

type Pet = Cat | Dog

fn fromAlias(value Pet) -> Dog | Cat = value
fn widen(value Cat | Dog) -> Cat | Dog | Bird = value
fn reorderAndWiden(value Cat | Dog) -> Bird | Dog | Cat = value
fn flatten(value Cat | Dog) -> Cat | (Dog | Cat) = value
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_general_transparent_type_aliases() {
        let program = parse_inline(
            r#"
shape User {
    name Str
}

class Cat {}
class Dog {}

type UserId = Int
type Handler = fn(UserId) -> Str
type Users = [User]
type Scores = [Str: Int]
type Companion = Pet
type Pet = Cat | Dog

fn apply(handler Handler, id UserId) -> Str = handler(id)
fn companion(value Companion) -> Pet = value

fn main() -> Unit {
    id UserId = 7
    handler Handler = (value Int) => value.toStr()
    users Users = [User("Ada")]
    scores Scores = ["Ada": 10]
    pet Companion = Cat()

    println(apply(handler, id))
    println(users[0].name)
    println(scores["Ada"]!)
    _ = companion(pet)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_generic_transparent_aliases() {
        let result =
            check_path(workspace_root().join("examples/features/generic_type_aliases.lum"))
                .unwrap();
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_invalid_generic_alias_applications() {
        for (source, code) in [
            (
                "type Id[T] = T\nfn invalid(value Id) {}",
                "invalid_type_arity",
            ),
            (
                "type Id[T] = T\nfn invalid(value Id[Int, Str]) {}",
                "invalid_type_arity",
            ),
            (
                "class Token {}\ntype Key[T with Hashed[T]] = T\nfn invalid(value Key[Token]) {}",
                "generic_bound_not_satisfied",
            ),
            ("type Loop[T] = Loop[[T]]", "cyclic_type_alias"),
            (
                "type Left[T] = Right[T]\ntype Right[T] = Left[[T]]",
                "cyclic_type_alias",
            ),
            ("type Id[T] = T\ntype Loop = Id[Loop]", "cyclic_type_alias"),
            (
                "class Token {}\ninterface Marker[T] {}\ntype Checked[T with Hashed[T]] = Marker[T]\nclass Invalid with Checked[Token] {}",
                "generic_bound_not_satisfied",
            ),
            (
                "class Token {}\ntype Key[T with Hashed[T]] = T\nfn main() { println(typeOf[Key[Token]]) }",
                "generic_bound_not_satisfied",
            ),
            (
                "class Token {}\ntype Key[T with Hashed[T]] = T\nfn keep[T](value T) -> T = value\nfn main() { _ = keep[Key[Token]](Token()) }",
                "generic_bound_not_satisfied",
            ),
            (
                "type Same[A, B when A = B] = Pair[A, B]\nfn invalid(value Same[Int, Str]) {}",
                "generic_equality_not_satisfied",
            ),
        ] {
            let result = check_program(&parse_inline(source));
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == code),
                "{source}: {:?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn allows_anonymous_shape_types_in_inline_positions() {
        let program = parse_inline(
            r#"
shape Session {
    position Str
    start Int
    end Int

    fn duration() -> Int = this.end - this.start
}

fn project(value { position Str, start Int }) -> { position Str } =
    { position: value.position }

fn copy(value { position Str }) -> { position Str } = value

fn main() -> Unit {
    session Session = Session("engineer", 10, 30)
    view { position Str } = project({ ...session })
    copied { position Str } = copy(view)
    println(copied.position, session.duration())
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_union_assignment_when_a_source_alternative_is_uncovered() {
        let program = parse_inline(
            r#"
class Cat {}
class Dog {}
class Bird {}

fn narrow(value Cat | Dog) -> Dog | Bird = value
"#,
        );
        let result = check_program(&program);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.message.contains("Cat | Dog")
                    && diagnostic.message.contains("Bird | Dog")
            }),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_implicit_width_projection_into_union() {
        let program = parse_inline(
            r#"
shape XY {
    x Int
    y Int
}

shape XZ {
    x Int
    z Int
}

shape XYZ {
    x Int
    y Int
    z Int
}

fn main() -> Unit {
    original = XYZ(1, 2, 3)
    selected XY | XZ = original
    reordered XZ | XY = original
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "invalid_binding_type")
                .count(),
            2,
            "{:#?}",
            result.diagnostics
        );
        let diagnostic = result
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "invalid_binding_type")
            .expect("implicit projection diagnostic");
        assert!(diagnostic.message.contains("XYZ"), "{diagnostic:#?}");
        assert!(diagnostic.message.contains("XY"), "{diagnostic:#?}");
        assert!(diagnostic.message.contains("XZ"), "{diagnostic:#?}");
        assert!(
            diagnostic
                .helps
                .iter()
                .any(|help| help.contains("requires explicit construction")),
            "{diagnostic:#?}"
        );
    }

    #[test]
    fn selects_exact_or_explicit_shape_construction_into_union() {
        let program = parse_inline(
            r#"
shape X {
    x Int
}

shape XY {
    x Int
    y Int
}

shape XZ {
    x Int
    z Int
}

shape XYZ {
    x Int
    y Int
    z Int
}

shape Position {
    y Int
    x Int
}

shape Label {
    label Str
}

fn project(value XYZ | Label) -> XY | Label = match value {
    case XYZ { x, y } => XY { x, y }
    case label Label => label
}

fn main() -> Unit {
    original = XYZ(1, 2, 3)
    unique XY | Label = XY { ...original }
    exact XY | X = Position(2, 1)
    resolved XY | XZ = XY { ...original }
    dynamic XY | Label = project(original)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_cyclic_type_aliases() {
        let program = parse_inline(
            r#"
type First = Second
type Second = First
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "cyclic_type_alias"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn checks_getter_access_as_a_value() {
        let program = parse_inline(
            r#"
interface Named {
    label -> Str
}

class Item with Named {
    name Str

    label -> Str = this.name
    repeated -> Str = label + this.label
}

shape Point {
    x Int
    y Int

    total -> Int = this.x + this.y
}

fn main() -> Unit {
    item Item = Item("Ada")
    point Point = Point(2, 3)
    label Str = item.label
    total Int = point.total
    println(label, total, item.repeated)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_getters_with_collection_function_and_anonymous_shape_return_types() {
        let program = parse_inline(
            r#"
interface Accessors {
    counts -> [Str: Int]
    rows -> [[Int]]
    optionalValues -> [Int?]
    callbacks -> [fn(Int) -> Int]
    position -> { x Int, y Int }
}

class Values with Accessors {
    private storedCounts [Str: Int] = []
    private storedRows [[Int]] = []
    private storedOptionalValues [Int?] = []
    private storedCallbacks [fn(Int) -> Int] = []

    counts -> [Str: Int] = this.storedCounts
    rows -> [[Int]] = this.storedRows
    optionalValues -> [Int?] = this.storedOptionalValues
    callbacks -> [fn(Int) -> Int] = this.storedCallbacks
    position -> { x Int, y Int } = { x: 1, y: 2 }
}

fn read(values Accessors) -> Unit {
    counts [Str: Int] = values.counts
    rows [[Int]] = values.rows
    optionalValues [Int?] = values.optionalValues
    callbacks [fn(Int) -> Int] = values.callbacks
    position { x Int, y Int } = values.position
    println(counts.size, rows.size, optionalValues.size, callbacks.size, position.x)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_getters_that_return_unit_directly_or_through_an_alias() {
        let program = parse_inline(
            r#"
type Nothing = Unit

interface InvalidAccessors {
    ignored -> Unit
}

class Worker {
    cleanup -> Unit = {}
}

shape Marker {
    value Int

    empty -> Nothing = {}
}
"#,
        );
        let result = check_program(&program);
        let unit_getters = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "getter_unit_return")
            .count();
        assert_eq!(unit_getters, 3, "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_anonymous_shape_method_signature_before_following_member() {
        let program = parse_inline(
            r#"
interface Positioned {
    fn position() -> { x Int, y Int }
    label -> Str
}

class Located with Positioned {
    fn position() -> { x Int, y Int } = { x: 3, y: 4 }
    label -> Str = "point"
}

fn coordinate(value Positioned) -> Int = value.position().x

fn main() -> Unit {
    value Positioned = Located()
    println(value.label, coordinate(value))
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_member_names_shared_across_fields_getters_and_methods() {
        let program = parse_inline(
            r#"
class FieldAndMethod {
    label Str
    fn label() -> Str = this.label
}

class FieldAndGetter {
    value Int
    value -> Int = this.value
}

class GetterAndMethod {
    status -> Str = "ready"
    fn status(verbose Bool) -> Str = if verbose { "ready" } else { "" }
}

class RepeatedGetter {
    name -> Str = "first"
    name -> Str = "second"
}
"#,
        );
        let result = check_program(&program);
        let collisions = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "member_name_collision")
            .count();
        assert_eq!(collisions, 4, "{:#?}", result.diagnostics);
    }

    #[test]
    fn allows_ordinary_method_overloads_with_the_same_name() {
        let program = parse_inline(
            r#"
class Formatter {
    fn format(value Int) -> Str = value.toStr()
    fn format(value Str) -> Str = value
}

fn main(formatter Formatter) -> Unit {
    println(formatter.format(1), formatter.format("one"))
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn selects_overloads_from_expression_result_types() {
        let program = parse_inline(
            r#"
class Formatter {
    fn render(value Int) -> Str = value.toStr()
    fn render(value Str) -> Str = value

    fn classify(value Str) -> Str = "text"
    fn classify(value Any) -> Int = 1
}

fn render(value Int) -> Str = value.toStr()
fn render(value Str) -> Str = value

fn main(formatter Formatter) -> Unit {
    numbers = [1]
    literal Str = formatter.render(3)
    arithmetic Str = formatter.render(1 + 2)
    grouped Str = formatter.render((1 + 2))
    negative Str = formatter.render(-1)
    indexed Str = formatter.render(numbers[0])
    matched Str = formatter.render(match true {
        case true => 1
        case false => 2
    })
    blockLocal Str = formatter.render({
        value = numbers[0]
        value
    })
    topLevel Str = render(1 + 2)
    exact Str = formatter.classify("value")
    println(
        literal,
        arithmetic,
        grouped,
        negative,
        indexed,
        matched,
        blockLocal,
        topLevel,
        exact
    )
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn filters_contextual_construction_targets_using_other_arguments() {
        let program = parse_inline(
            r#"
shape User {
    name Str
}

shape Admin {
    name Str
}

class Saver {
    fn save(tag Int, value User) -> Str = "user"
    fn save(tag Str, value Admin) -> Str = "admin"
}

class Wrapper {
    new(tag Int, value User) {}
    new(tag Str, value Admin) {}
}

fn main() -> Unit {
    saver = Saver()
    result Str = saver.save(1, { name: "Ada" })
    wrapped = Wrapper(1, { name: "Grace" })
    println(result)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn selects_overloaded_callable_references_from_expected_function_types() {
        let program = parse_inline(
            r#"
fn render(value Int) -> Str = value.toStr()
fn render(value Str) -> Str = value

class Formatter {
    fn render(value Int) -> Str = value.toStr()
    fn render(value Str) -> Str = value

    fn selected() -> fn(Str) -> Str = render
}

object SharedFormatter {
    fn render(value Int) -> Str = value.toStr()
    fn render(value Str) -> Str = value
}

fn main(formatter Formatter) -> Unit {
    topLevel fn(Str) -> Str = render
    instance fn(Str) -> Str = formatter.render
    shared fn(Str) -> Str = SharedFormatter.render
    println(topLevel("top"), instance("instance"), shared("shared"))
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn rejects_unbound_class_method_references() {
        let program = parse_inline(
            r#"
class User {
    name Str

    fn toDto(user User) -> Str = user.name
}

fn main() -> Unit {
    convert fn(User) -> Str = User.toDto
}
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "unbound_method_reference"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_callable_references_when_expected_type_does_not_select_one_overload() {
        let program = parse_inline(
            r#"
class Formatter {
    fn render(value Any) -> Str = "any"
    fn render(value Str) -> Str = value
}

fn main(formatter Formatter) -> Unit {
    untyped = formatter.render
    compatible fn(Str) -> Any = formatter.render
}
"#,
        );
        let result = check_program(&program);
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.code == "ambiguous_callable_reference")
                .count(),
            2,
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_extension_members_that_collide_with_fields_or_getters() {
        let program = parse_inline(
            r#"
class Item {
    label Str
    status -> Str = "ready"
}

ext Item {
    fn label() -> Str = this.label
    fn status(verbose Bool) -> Str = if verbose { this.status } else { "" }
}
"#,
        );
        let result = check_program(&program);
        let collisions = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "member_name_collision")
            .count();
        assert_eq!(collisions, 2, "{:#?}", result.diagnostics);
    }

    #[test]
    fn getters_may_restrict_availability_with_when_conditions() {
        let program = parse_inline(
            r#"
interface Named {
    fn label() -> Str
}

class Pair[L, R] {
    left L
    right R

    same[when L = R] -> L = left
    leftLabel[when L with Named] -> Str = left.label()
}

fn main() -> Unit {
    println(Pair(1, 1).same)
    println(Pair(1, "x").same)
    println(Pair(1, 2).leftLabel)
}
"#,
        );
        let result = check_program(&program);
        let codes = result
            .diagnostics
            .iter()
            .map(|diagnostic| &*diagnostic.code)
            .collect::<Vec<_>>();
        assert_eq!(
            codes,
            vec![
                "generic_equality_not_satisfied",
                "generic_bound_not_satisfied"
            ],
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn rejects_call_syntax_for_getters() {
        let program = parse_inline(
            r#"
class Item {
    name Str
    label -> Str = this.name
}

fn read(item Item) -> Str = item.label()
"#,
        );
        let result = check_program(&program);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "getter_call_syntax"),
            "{:#?}",
            result.diagnostics
        );
    }

    #[test]
    fn allows_calling_function_values_returned_by_getters() {
        let program = parse_inline(
            r#"
class Factory {
    creator -> fn(Int) -> Int = (value Int) => value + 1
    implicitCall -> Int = creator(4)
}

fn read(factory Factory) -> Int = factory.creator(5)
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn warns_when_a_mutable_local_is_never_reassigned() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    var count = 1
    println(count)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(result.warnings.len(), 1, "{:#?}", result.warnings);
        assert_eq!(result.warnings[0].code, "unused_mutability");
        assert!(
            result.warnings[0]
                .message
                .contains("'count' is declared mutable but never reassigned"),
            "{:#?}",
            result.warnings
        );
    }

    #[test]
    fn mutable_local_warning_tracks_binding_reassignment_only() {
        let program = parse_inline(
            r#"
fn main() -> Unit {
    var count = 0
    if true {
        count += 1
    }

    var label = "before"
    label := "after"

    var values = [1]
    values.add(2)
    println(count, label, values.size)
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(result.warnings.len(), 1, "{:#?}", result.warnings);
        assert!(
            result.warnings[0].message.contains("'values'"),
            "{:#?}",
            result.warnings
        );
    }

    #[test]
    fn mutable_fields_do_not_produce_local_binding_warnings() {
        let program = parse_inline(
            r#"
class Counter {
    var value Int = 0
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert!(result.warnings.is_empty(), "{:#?}", result.warnings);
    }

    #[test]
    fn rejects_direct_field_mutation_in_getters() {
        let program = parse_inline(
            r#"
class Counter {
    var count Int
    values [Int]

    incremented -> Int {
        this.count += 1
        this.count
    }

    replaced -> Int {
        this.values[0] := 2
        this.values[0]
    }
}
"#,
        );
        let result = check_program(&program);
        let mutations = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "getter_mutation")
            .count();
        assert_eq!(mutations, 2, "{:#?}", result.diagnostics);
    }

    #[test]
    fn checks_parity_examples() {
        let root = workspace_root();
        let paths = [
            "examples/classes.lum",
            "examples/pair_destructuring.lum",
            "examples/shape_destructuring.lum",
            "examples/class_destructuring.lum",
            "examples/enums.lum",
            "examples/enum_object_same_name.lum",
            "examples/imports.lum",
            "examples/mixin_interface_implementations.lum",
            "examples/vector_hof.lum",
            "examples/set_map_hof.lum",
            "examples/placeholder_lambda.lum",
            "examples/zip.lum",
        ];

        for path in paths {
            let result = check_path(root.join(path)).unwrap_or_else(|err| panic!("{path}: {err}"));
            assert!(
                result.diagnostics.is_empty(),
                "{path}: {:#?}",
                result.diagnostics
            );
        }
    }

    #[test]
    fn positional_patterns_follow_unpack_contracts() {
        let program = parse_inline(
            r#"
class User {
    id Int
    firstName Str
    private passwordHash Str = ""
    fullName -> Str = firstName
    unpack(id, fullName)
}
shape Point {
    x Int
    y Int
    unpack(y, x)
}
fn main {
    let (id Int, name Str) = User(1, "Ada")
    let (second Int, first Int) = Point(1, 2)
    let (a, b) = Pair(1, "x")
    match Point(1, 2) {
        case (0, _) => println("axis")
        case (_, _) => println(id, name, second, first, a, b)
    }
}
"#,
        );
        let result = check_program(&program);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }

    #[test]
    fn reports_positional_patterns_without_unpack() {
        for (source, code, fragment) in [
            (
                "class Customer {\n    id Int\n    name Str\n}\nfn main {\n    let (id, name) = Customer(1, \"a\")\n    println(id, name)\n}\n",
                "missing_unpack",
                "write `let { id, name } = value` or add `unpack(id, name)` to class 'Customer'",
            ),
            (
                "fn main {\n    let (p, q) = { p: 1, q: 2 }\n    println(p, q)\n}\n",
                "missing_unpack",
                "anonymous shape '{p Int, q Int}' has no positional form",
            ),
            (
                "fn main {\n    let (a, b, c) = Pair(1, 2) else return {}\n    println(a, b, c)\n}\n",
                "invalid_destructure",
                "binds 3 values, but 'Pair[Int, Int]' unpacks 2",
            ),
            (
                "shape Point {\n    x Int\n    unpack(x, z)\n}\nfn main {}\n",
                "unknown_unpack_member",
                "shape 'Point' has no field or getter named 'z'",
            ),
            (
                "class Account {\n    id Int\n    private secret Str = \"\"\n    unpack(id, secret)\n}\nfn main {}\n",
                "private_unpack_member",
                "unpack cannot list private field 'secret'",
            ),
            (
                "class Tag {\n    id Int\n    fn label -> Str = \"\"\n    unpack(id, label)\n}\nfn main {}\n",
                "invalid_unpack_member",
                "'label' is a method; positional patterns read fields and getters only",
            ),
            (
                "class Tag {\n    id Int\n    fn label(prefix Str) -> Str = prefix\n    unpack(id, label)\n}\nfn main {}\n",
                "invalid_unpack_member",
                "'label' is a method",
            ),
            (
                "class Tag {\n    id Int\n    private secret -> Int = id\n    unpack(id, secret)\n}\nfn main {}\n",
                "private_unpack_member",
                "unpack cannot list private getter 'secret'",
            ),
            (
                "shape Point {\n    x Int\n    unpack(x, x)\n}\nfn main {}\n",
                "duplicate_unpack_member",
                "unpack lists 'x' twice",
            ),
        ] {
            let result = check_program(&parse_inline(source));
            let codes: Vec<&str> = result.diagnostics.iter().map(|d| d.code).collect();
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|diag| diag.code == code && diag.message.contains(fragment)),
                "{source}: {:#?}",
                result.diagnostics
            );
            // The contract error stands alone; no refutability error piles on.
            assert!(
                !codes.iter().any(|c| c.starts_with("refutable_")),
                "{source}: {codes:?}"
            );
        }
    }
}
