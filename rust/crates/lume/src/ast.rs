//! Parsed Lume syntax tree.
//!
//! This file defines the high-level source-facing representation produced by
//! the Rust parser. The AST keeps the language's rich surface syntax intact so
//! later phases can resolve names, typecheck, and lower into the simpler IR.

use crate::source::Span;

/// A parsed source file with an optional module header, use declarations, and top-level items.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Program {
    pub module: Option<ModuleDecl>,
    pub imports: Vec<ImportDecl>,
    pub items: Vec<Item>,
    pub span: Option<Span>,
}

/// The file-level `module ...` declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleDecl {
    pub name: String,
    pub span: Span,
}

/// A single `use ...` declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportDecl {
    pub path: String,
    /// The local qualifier for a whole-module import, not a renamed symbol.
    pub alias: Option<String>,
    pub object_name: Option<String>,
    pub wildcard: bool,
    pub symbols: Vec<ImportSymbol>,
    pub span: Span,
}

/// One used symbol inside a selective use list.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportSymbol {
    pub name: String,
    pub alias: Option<String>,
    pub span: Span,
}

/// Source-level annotation attached to a declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct Annotation {
    pub value: Expr,
    pub span: Span,
}

/// A top-level AST item.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Function(FunctionDecl),
    TypeAlias(TypeAliasDecl),
    Type(TypeDecl),
    Extension(ExtensionBlock),
    Statement(Stmt),
}

/// A transparent `type Name[Parameters] = Target` alias.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeAliasDecl {
    pub visibility: Visibility,
    pub name: String,
    pub type_params: Vec<TypeParam>,
    pub type_conditions: Vec<GenericCondition>,
    pub target: TypeRef,
    pub span: Span,
}

/// Visibility modifier carried by declarations and fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Default,
    Internal,
    Private,
}

/// The surface category of a type declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TypeKind {
    Annotation,
    Class,
    Record,
    Object,
    Interface,
    Mixin,
    Enum,
}

impl TypeKind {
    /// The word the diagnostics use for this kind of declaration.
    pub fn label(self) -> &'static str {
        match self {
            TypeKind::Annotation => "annotation",
            TypeKind::Class => "class",
            TypeKind::Record => "shape",
            TypeKind::Object => "object",
            TypeKind::Interface => "interface",
            TypeKind::Mixin => "mixin",
            TypeKind::Enum => "declared union",
        }
    }
}

/// An annotation, class, shape, object, interface, mixin, or declared union.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeDecl {
    pub annotations: Vec<Annotation>,
    pub visibility: Visibility,
    pub kind: TypeKind,
    pub name: String,
    pub type_params: Vec<TypeParam>,
    pub type_conditions: Vec<GenericCondition>,
    pub with_bounds: Vec<TypeRef>,
    /// Mixins adopted by this class, including their constructor arguments.
    pub mixins: Vec<MixinUse>,
    /// Composed initialization calls, executed after class field initialization.
    pub mixin_initializers: Vec<Expr>,
    pub members: Vec<TypeMember>,
    /// `unpack(a, b)`: the members positional patterns read, in order.
    pub unpack: Option<UnpackDecl>,
    pub span: Span,
}

/// The positional destructuring contract of a class or shape.
#[derive(Debug, Clone, PartialEq)]
pub struct UnpackDecl {
    pub names: Vec<UnpackName>,
    pub span: Span,
}

/// One field, getter, or parameterless method named by an `unpack(...)`
/// declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct UnpackName {
    pub name: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MixinUse {
    pub target: TypeRef,
    pub args: Vec<CallArg>,
    pub uses_brace_syntax: bool,
    pub alias: Option<MixinAlias>,
    pub span: Span,
}

/// A class-local selector for an adopted mixin's original implementations.
#[derive(Debug, Clone, PartialEq)]
pub struct MixinAlias {
    pub name: String,
    pub span: Span,
}

/// A member that can appear inside a type declaration.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeMember {
    Field(FieldDecl),
    Method(MethodDecl),
    Case(EnumCaseDecl),
}

/// A single enum case declaration, including any payload fields.
#[derive(Debug, Clone, PartialEq)]
pub struct EnumCaseDecl {
    pub annotations: Vec<Annotation>,
    pub kind: TypeKind,
    pub name: String,
    pub fields: Vec<FieldDecl>,
    /// Methods and getters declared by this alternative alone.
    pub methods: Vec<MethodDecl>,
    pub span: Span,
}

/// An `ext Type { ... }` block that makes methods available through imports.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionBlock {
    pub target: TypeRef,
    pub methods: Vec<MethodDecl>,
    pub span: Span,
}

/// A top-level function declaration.
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionDecl {
    pub annotations: Vec<Annotation>,
    pub visibility: Visibility,
    pub name: String,
    pub type_params: Vec<TypeParam>,
    pub type_conditions: Vec<GenericCondition>,
    pub params: Vec<Param>,
    pub return_type: Option<TypeRef>,
    pub body: CallableBody,
    pub span: Span,
}

/// A method declaration that belongs to a type or anonymous interface literal.
#[derive(Debug, Clone, PartialEq)]
pub struct MethodDecl {
    pub annotations: Vec<Annotation>,
    pub visibility: Visibility,
    pub name: String,
    /// True when the method is declared without a parameter list and is read
    /// through member-access syntax.
    pub getter: bool,
    pub type_params: Vec<TypeParam>,
    pub type_conditions: Vec<GenericCondition>,
    pub params: Vec<Param>,
    pub return_type: Option<TypeRef>,
    pub body: Option<CallableBody>,
    pub span: Span,
}

/// The body of a callable, either as a block or a single expression.
#[derive(Debug, Clone, PartialEq)]
pub enum CallableBody {
    Block(Block),
    Expr(Expr),
}

impl CallableBody {
    pub fn span(&self) -> Span {
        match self {
            Self::Block(block) => block.span,
            Self::Expr(expr) => expr.span(),
        }
    }
}

/// A field declared on a type or enum case payload.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldDecl {
    pub annotations: Vec<Annotation>,
    pub visibility: Visibility,
    pub mutable: bool,
    /// Supplied storage is not an input of the consuming class constructor.
    pub from_mixin: bool,
    pub name: String,
    pub ty: Option<TypeRef>,
    pub initializer: Option<Expr>,
    pub span: Span,
}

/// A generic type parameter and its optional bounds.
#[derive(Debug, Clone, PartialEq)]
pub struct TypeParam {
    pub name: String,
    /// Whether this callable parameter uses the hidden metadata ABI. Native
    /// and imported Java signatures can be erased; source Lume is not.
    pub reified: bool,
    pub bounds: Vec<TypeRef>,
    pub span: Span,
}

/// A broader condition in the `when` section of a generic clause.
#[derive(Debug, Clone, PartialEq)]
pub enum GenericCondition {
    Bound {
        subject: TypeRef,
        bound: TypeRef,
        span: Span,
    },
    Equal {
        left: TypeRef,
        right: TypeRef,
        span: Span,
    },
}

impl GenericCondition {
    pub fn span(&self) -> Span {
        match self {
            GenericCondition::Bound { span, .. } | GenericCondition::Equal { span, .. } => *span,
        }
    }
}

/// A named callable parameter.
#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    pub name: String,
    pub ty: Option<TypeRef>,
    pub initializer: Option<Expr>,
    pub variadic: bool,
    pub span: Span,
}

/// A source-level type reference.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeRef {
    Wildcard {
        span: Span,
    },
    Named {
        name: String,
        args: Vec<TypeRef>,
        span: Span,
    },
    Record {
        fields: Vec<RecordTypeField>,
        span: Span,
    },
    Function {
        params: Vec<TypeRef>,
        ret: Box<TypeRef>,
        span: Span,
    },
    Union {
        members: Vec<TypeRef>,
        span: Span,
    },
}

/// One positional element inside a parenthesized type list.
#[derive(Debug, Clone, PartialEq)]
pub struct TupleTypeField {
    pub ty: TypeRef,
    pub span: Span,
}

/// One field inside an anonymous shape type.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordTypeField {
    pub name: String,
    pub ty: TypeRef,
    pub span: Span,
}

impl TypeRef {
    pub fn span(&self) -> Span {
        match self {
            TypeRef::Wildcard { span }
            | TypeRef::Named { span, .. }
            | TypeRef::Record { span, .. }
            | TypeRef::Function { span, .. }
            | TypeRef::Union { span, .. } => *span,
        }
    }
}

/// A block of statements delimited by braces.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub statements: Vec<Stmt>,
    pub span: Span,
}

/// A statement form that can appear inside a block.
#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    Binding(BindingStmt),
    PatternBinding(PatternBindingStmt),
    Assignment(AssignmentStmt),
    Defer(DeferStmt),
    If(IfStmt),
    Match(MatchStmt),
    Loop(LoopStmt),
    For(ForStmt),
    LetElse(LetElseStmt),
    Return(ReturnStmt),
    Break(BreakStmt),
    Continue(ContinueStmt),
    Yield(YieldStmt),
    Expr(ExprStmt),
    LocalFunction(FunctionDecl),
}

impl Stmt {
    pub fn span(&self) -> Span {
        match self {
            Stmt::Binding(stmt) => stmt.span,
            Stmt::PatternBinding(stmt) => stmt.span,
            Stmt::Assignment(stmt) => stmt.span,
            Stmt::Defer(stmt) => stmt.span,
            Stmt::If(stmt) => stmt.span,
            Stmt::Match(stmt) => stmt.span,
            Stmt::Loop(stmt) => stmt.span,
            Stmt::For(stmt) => stmt.span,
            Stmt::LetElse(stmt) => stmt.span,
            Stmt::Return(stmt) => stmt.span,
            Stmt::Break(stmt) => stmt.span,
            Stmt::Yield(stmt) => stmt.span,
            Stmt::Continue(stmt) => stmt.span,
            Stmt::Expr(stmt) => stmt.span,
            Stmt::LocalFunction(function) => function.span,
        }
    }
}

/// A `var`/`fn`-style binding statement that introduces one or more names.
#[derive(Debug, Clone, PartialEq)]
pub struct BindingStmt {
    pub visibility: Visibility,
    pub bindings: Vec<Binding>,
    pub values: Vec<Expr>,
    pub destructure: Option<DestructureKind>,
    pub span: Span,
}

/// Which surface syntax introduced a destructuring binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestructureKind {
    Tuple,
    Record,
}

/// A single binding introduced by a binding statement or loop form.
#[derive(Debug, Clone, PartialEq)]
pub struct Binding {
    pub name: String,
    pub field_name: Option<String>,
    pub ty: Option<TypeRef>,
    pub mutable: bool,
    pub span: Span,
}

/// One `PATTERN = value` clause inside grouped `let { ... } else ...` or
/// `if let { ... } { ... }` syntax.
#[derive(Debug, Clone, PartialEq)]
pub struct RefutableClause {
    pub pattern: Pattern,
    pub value: Expr,
    pub span: Span,
}

/// Supported assignment operators after parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    Assign,
    Reassign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
    ModAssign,
}

/// An assignment statement, including compound assignments.
#[derive(Debug, Clone, PartialEq)]
pub struct AssignmentStmt {
    pub targets: Vec<Expr>,
    pub operator: AssignOp,
    pub values: Vec<Expr>,
    pub span: Span,
}

/// A `defer` statement that runs a call or block when the current scope exits.
#[derive(Debug, Clone, PartialEq)]
pub struct DeferStmt {
    pub action: DeferAction,
    pub span: Span,
}

/// The deferred action recorded by a `defer` statement.
#[derive(Debug, Clone, PartialEq)]
pub enum DeferAction {
    Call(Expr),
    Block(Block),
}

/// A conditional clause used by `if` and `while` statements.
#[derive(Debug, Clone, PartialEq)]
pub enum IfConditionClause {
    Let(RefutableClause),
    Expr(Expr),
}

/// An `if` statement, including `if let` pattern bindings.
#[derive(Debug, Clone, PartialEq)]
pub struct IfStmt {
    pub condition: Option<Expr>,
    pub condition_clauses: Vec<IfConditionClause>,
    pub pattern: Option<Pattern>,
    pub pattern_value: Option<Expr>,
    pub pattern_clauses: Vec<RefutableClause>,
    pub bindings: Vec<Binding>,
    pub binding_value: Option<Expr>,
    pub then_block: Block,
    pub else_branch: Option<ElseBranch>,
    pub span: Span,
}

/// The alternative branch of an `if` statement.
#[derive(Debug, Clone, PartialEq)]
pub enum ElseBranch {
    If(Box<IfStmt>),
    Block(Block),
}

/// A `match` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchStmt {
    pub value: Expr,
    pub cases: Vec<MatchCase>,
    pub span: Span,
}

/// One `case` arm inside a match statement or expression.
#[derive(Debug, Clone, PartialEq)]
pub struct MatchCase {
    pub pattern: Pattern,
    pub guard: Option<Expr>,
    pub body: MatchCaseBody,
    /// Number of `|` alternatives after this pattern in the same written case.
    pub remaining_alternatives: usize,
    pub span: Span,
}

/// The body attached to a single match arm.
#[derive(Debug, Clone, PartialEq)]
pub enum MatchCaseBody {
    Block(Block),
    Expr(Expr),
}

/// A `while` loop statement.
#[derive(Debug, Clone, PartialEq)]
/// A condition-controlled loop: `for condition { ... }`. The condition is
/// evaluated before each iteration; `for true` loops until `break`.
pub struct LoopStmt {
    pub condition: Expr,
    pub body: Block,
    pub span: Span,
}

/// A `for` loop statement.
#[derive(Debug, Clone, PartialEq)]
pub struct ForStmt {
    pub bindings: Vec<ForBinding>,
    pub body: Block,
    pub span: Span,
}

/// A `let PATTERN = expr else ...` statement, or grouped `let { ... } else ...`.
/// The fallback either exits the current control-flow path or supplies values
/// for every binding produced by a flat pattern (or flat grouped clauses).
#[derive(Debug, Clone, PartialEq)]
pub struct LetElseStmt {
    pub clauses: Vec<RefutableClause>,
    pub pattern: Pattern,
    pub value: Expr,
    pub else_block: Block,
    pub span: Span,
}

/// A `let PATTERN = expr` statement, or grouped `let { ... }`.
/// Plain `let` without `else` is only valid when the pattern is irrefutable.
#[derive(Debug, Clone, PartialEq)]
pub struct PatternBindingStmt {
    pub clauses: Vec<RefutableClause>,
    pub pattern: Pattern,
    pub value: Expr,
    pub span: Span,
}

/// One generator/binding clause inside a `for` loop or `for ... yield`.
#[derive(Debug, Clone, PartialEq)]
pub struct ForBinding {
    pub bindings: Vec<Binding>,
    pub destructure: Option<DestructureKind>,
    pub pattern: Option<Pattern>,
    pub iterable: Option<Expr>,
    pub values: Vec<Expr>,
    pub span: Span,
}

/// A `return` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct ReturnStmt {
    pub value: Option<Expr>,
    pub span: Span,
}

/// A `yield` statement inside a loop used as an expression. `yield ...iterable`
/// yields every element of the iterable.
#[derive(Debug, Clone, PartialEq)]
pub struct YieldStmt {
    pub value: Expr,
    pub spread: bool,
    pub span: Span,
}

/// A `break` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct BreakStmt {
    pub span: Span,
}

/// A `continue` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct ContinueStmt {
    pub span: Span,
}

/// An expression used as a statement.
#[derive(Debug, Clone, PartialEq)]
pub struct ExprStmt {
    pub expr: Expr,
    pub span: Span,
}

/// A pattern used by `match` and related destructuring forms.
#[derive(Debug, Clone, PartialEq)]
pub enum Pattern {
    Wildcard {
        span: Span,
    },
    Extract {
        inner: Box<Pattern>,
        span: Span,
    },
    Alias {
        inner: Box<Pattern>,
        name: String,
        span: Span,
    },
    Binding {
        name: String,
        span: Span,
    },
    Type {
        name: Option<String>,
        target: TypeRef,
        span: Span,
    },
    Literal {
        value: Expr,
        span: Span,
    },
    Tuple {
        elements: Vec<Pattern>,
        span: Span,
    },
    List {
        elements: Vec<Pattern>,
        rest: Option<ListPatternRest>,
        span: Span,
    },
    Record {
        path: Vec<String>,
        fields: Vec<RecordPatternField>,
        span: Span,
    },
    Constructor {
        path: Vec<String>,
        args: Vec<Pattern>,
        parenthesized: bool,
        option_shorthand: bool,
        span: Span,
    },
}

/// One named field matched inside a class, shape, or enum-case record pattern.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordPatternField {
    pub name: String,
    pub pattern: Pattern,
    pub span: Span,
}

/// The `...rest`, `..._`, or bare `...` tail in a list pattern.
#[derive(Debug, Clone, PartialEq)]
pub struct ListPatternRest {
    pub name: String,
    pub span: Span,
}

impl Pattern {
    pub fn span(&self) -> Span {
        match self {
            Pattern::Wildcard { span }
            | Pattern::Extract { span, .. }
            | Pattern::Alias { span, .. }
            | Pattern::Binding { span, .. }
            | Pattern::Type { span, .. }
            | Pattern::Literal { span, .. }
            | Pattern::Tuple { span, .. }
            | Pattern::List { span, .. }
            | Pattern::Record { span, .. }
            | Pattern::Constructor { span, .. } => *span,
        }
    }
}

/// Returns the user-visible bindings introduced by a pattern in structural
/// order. Whole-pattern aliases follow the bindings nested inside the pattern.
pub(crate) fn pattern_binding_names(pattern: &Pattern) -> Vec<String> {
    fn collect(pattern: &Pattern, names: &mut Vec<String>) {
        match pattern {
            Pattern::Wildcard { .. } | Pattern::Literal { .. } => {}
            Pattern::Extract { inner, .. } => collect(inner, names),
            Pattern::Alias { inner, name, .. } => {
                collect(inner, names);
                if name != "_" && !names.contains(name) {
                    names.push(name.clone());
                }
            }
            Pattern::Binding { name, .. } => {
                if name != "_" && !names.contains(name) {
                    names.push(name.clone());
                }
            }
            Pattern::Type { name, .. } => {
                if let Some(name) = name
                    && name != "_"
                    && !names.contains(name)
                {
                    names.push(name.clone());
                }
            }
            Pattern::Tuple { elements, .. } | Pattern::List { elements, .. } => {
                for element in elements {
                    collect(element, names);
                }
                if let Pattern::List {
                    rest: Some(rest), ..
                } = pattern
                    && rest.name != "_"
                    && !names.contains(&rest.name)
                {
                    names.push(rest.name.clone());
                }
            }
            Pattern::Record { fields, .. } => {
                for field in fields {
                    collect(&field.pattern, names);
                }
            }
            Pattern::Constructor { args, .. } => {
                for argument in args {
                    collect(argument, names);
                }
            }
        }
    }

    let mut names = Vec::new();
    collect(pattern, &mut names);
    names
}

/// A source-level expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Identifier {
        name: String,
        span: Span,
    },
    Placeholder {
        span: Span,
    },
    Integer {
        raw: String,
        span: Span,
    },
    Float {
        raw: String,
        span: Span,
    },
    Decimal {
        raw: String,
        span: Span,
    },
    String {
        raw: String,
        span: Span,
    },
    Bool {
        value: bool,
        span: Span,
    },
    Unit {
        span: Span,
    },
    Spread {
        value: Box<Expr>,
        span: Span,
    },
    ListLiteral {
        items: Vec<Expr>,
        span: Span,
    },
    /// A comma-separated list that is not a value: the explicit type-argument
    /// list of `f[A, B](...)`, kept until the typechecker reads it as types.
    ExprList {
        items: Vec<Expr>,
        span: Span,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<CallArg>,
        uses_brace_syntax: bool,
        span: Span,
    },
    ContextualNew {
        args: Vec<CallArg>,
        span: Span,
    },
    Member {
        receiver: Box<Expr>,
        name: String,
        span: Span,
    },
    Index {
        receiver: Box<Expr>,
        index: Box<Expr>,
        explicit_type_args: Option<Vec<TypeRef>>,
        span: Span,
    },
    RecordLiteral {
        fields: Vec<CallArg>,
        values: Vec<Expr>,
        span: Span,
    },
    AnonymousObject {
        kind: TypeKind,
        interfaces: Vec<TypeRef>,
        fields: Vec<FieldDecl>,
        methods: Vec<MethodDecl>,
        span: Span,
    },
    Try {
        value: Box<Expr>,
        span: Span,
    },
    ExtractOr {
        value: Box<Expr>,
        fallback: Box<Expr>,
        span: Span,
    },
    Return {
        value: Option<Box<Expr>>,
        span: Span,
    },
    Break {
        span: Span,
    },
    Continue {
        span: Span,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
        span: Span,
    },
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
        span: Span,
    },
    Is {
        left: Box<Expr>,
        target: TypeRef,
        span: Span,
    },
    TypeOf {
        ty: TypeRef,
        span: Span,
    },
    If {
        condition_clauses: Vec<IfConditionClause>,
        then_block: Block,
        else_branch: Box<ElseExprBranch>,
        span: Span,
    },
    Block {
        body: Block,
        span: Span,
    },
    Match {
        value: Box<Expr>,
        cases: Vec<MatchCase>,
        span: Span,
    },
    /// A loop used as an expression. Either `bindings` holds the generator of
    /// `for pattern <- source { ... yield ... }`, or `condition` holds the
    /// Boolean head of `for condition { ... yield ... }`.
    ForYield {
        bindings: Vec<ForBinding>,
        condition: Option<Box<Expr>>,
        yield_body: Block,
        // Filled from the checker when preparing a program for lowering.
        checked_item: Option<TypeRef>,
        span: Span,
    },
    Lambda {
        params: Vec<LambdaParam>,
        body: LambdaBody,
        span: Span,
    },
    Group {
        inner: Box<Expr>,
        span: Span,
    },
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Expr::Identifier { span, .. }
            | Expr::Placeholder { span }
            | Expr::Integer { span, .. }
            | Expr::Float { span, .. }
            | Expr::Decimal { span, .. }
            | Expr::String { span, .. }
            | Expr::Bool { span, .. }
            | Expr::Unit { span }
            | Expr::Spread { span, .. }
            | Expr::ListLiteral { span, .. }
            | Expr::ExprList { span, .. }
            | Expr::Call { span, .. }
            | Expr::ContextualNew { span, .. }
            | Expr::Member { span, .. }
            | Expr::Index { span, .. }
            | Expr::RecordLiteral { span, .. }
            | Expr::AnonymousObject { span, .. }
            | Expr::Try { span, .. }
            | Expr::ExtractOr { span, .. }
            | Expr::Return { span, .. }
            | Expr::Break { span }
            | Expr::Continue { span }
            | Expr::Unary { span, .. }
            | Expr::Binary { span, .. }
            | Expr::Is { span, .. }
            | Expr::TypeOf { span, .. }
            | Expr::If { span, .. }
            | Expr::Block { span, .. }
            | Expr::Match { span, .. }
            | Expr::ForYield { span, .. }
            | Expr::Lambda { span, .. }
            | Expr::Group { span, .. } => *span,
        }
    }
}

/// The alternative branch of an expression-form `if`.
#[derive(Debug, Clone, PartialEq)]
pub enum ElseExprBranch {
    If(Box<Expr>),
    Block(Block),
}

/// A single lambda parameter.
#[derive(Debug, Clone, PartialEq)]
pub struct LambdaParam {
    pub name: String,
    pub ty: Option<TypeRef>,
    pub destructure: Option<LambdaParamDestructure>,
    pub span: Span,
}

/// A recovered destructured lambda parameter used only for diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct LambdaParamDestructure {
    pub kind: DestructureKind,
    pub bindings: Vec<Binding>,
}

/// The body of a lambda expression.
#[derive(Debug, Clone, PartialEq)]
pub enum LambdaBody {
    Expr(Box<Expr>),
    Block(Block),
}

/// A call argument, optionally carrying a source-level name.
#[derive(Debug, Clone, PartialEq)]
pub struct CallArg {
    /// Internal named field projection produced by call-site shape expansion.
    pub from_shape_spread: bool,
    pub name: Option<String>,
    pub ty: Option<TypeRef>,
    pub value: Expr,
    pub span: Span,
}

/// Supported unary operators in source syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
    OptionWrap,
    UnsafeExtract,
}

/// Supported binary operators in source syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Colon,
    Or,
    And,
    Eq,
    NotEq,
    Less,
    LessEq,
    Greater,
    GreaterEq,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}
