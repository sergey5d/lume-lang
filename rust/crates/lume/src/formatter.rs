use std::collections::{BTreeMap, HashMap};

use crate::{
    Diagnostic, Keyword, SourceFile, Token, TokenKind,
    ast::{
        Annotation, Block, CallableBody, DeferAction, ElseBranch, ElseExprBranch, Expr, ForBinding,
        FunctionDecl, GenericCondition, IfConditionClause, IfStmt, Item, LambdaBody, MatchCase,
        MatchCaseBody, MethodDecl, Pattern, Program, Stmt, TypeMember, TypeParam, TypeRef,
    },
    lex, parse_program,
    source::Span,
};

const INDENT: &str = "    ";

#[derive(Debug, Clone)]
pub struct FormatResult {
    pub text: String,
    pub diagnostics: Vec<Diagnostic>,
}

impl FormatResult {
    pub fn has_errors(&self) -> bool {
        !self.diagnostics.is_empty()
    }
}

/// Formats one syntactically valid Lume source file.
///
/// This preserves comments, literal spelling, and multiline string contents,
/// while applying the language's canonical callable and type spelling. Invalid
/// input is returned unchanged so callers can safely avoid overwriting the source file.
/// A file whose leading comment block contains `# FMT_SKIP` is returned as
/// written; the repository uses this to keep accepted but non-canonical
/// spellings under test.
pub fn format_source(file: &SourceFile) -> FormatResult {
    if has_fmt_skip_header(&file.text) {
        return FormatResult {
            text: file.text.clone(),
            diagnostics: Vec::new(),
        };
    }
    let lexed = lex(file);
    if lexed.has_errors() {
        return FormatResult {
            text: file.text.clone(),
            diagnostics: lexed.diagnostics,
        };
    }

    let parsed = parse_program(&lexed.tokens);
    // `()` for Unit is rewritten to `{}` below, so it does not block formatting.
    if parsed
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.code != "unit_parentheses")
    {
        return FormatResult {
            text: file.text.clone(),
            diagnostics: parsed.diagnostics,
        };
    }

    let program = parsed
        .program
        .expect("a successful parse always produces a program");
    let (canonical_source, mut body_layout) =
        canonicalize_syntax(&file.text, &lexed.tokens, &program);
    let canonical_file = SourceFile::new(file.name.clone(), canonical_source);
    let canonical_lexed = lex(&canonical_file);
    if canonical_lexed.has_errors() {
        return FormatResult {
            text: file.text.clone(),
            diagnostics: canonical_lexed.diagnostics,
        };
    }

    if canonical_file.text != file.text {
        let canonical_parsed = parse_program(&canonical_lexed.tokens);
        if !canonical_parsed.diagnostics.is_empty() {
            return FormatResult {
                text: file.text.clone(),
                diagnostics: canonical_parsed.diagnostics,
            };
        }
        let mut rules = SourceRewrites::new(&canonical_file.text);
        collect_program_rewrites(
            &canonical_parsed
                .program
                .expect("canonical source remains valid"),
            &canonical_lexed.tokens,
            &mut rules,
        );
        body_layout = rules.body_layout;
    }

    FormatResult {
        text: format_valid_source(&canonical_file.text, &canonical_lexed.tokens, &body_layout),
        diagnostics: Vec::new(),
    }
}

struct SourceEdit {
    start: usize,
    end: usize,
    replacement: String,
    speculative_type_argument: bool,
}

struct SourceRewrites<'a> {
    source: &'a str,
    edits: Vec<SourceEdit>,
    speculative_type_argument: bool,
    option_value_declared: bool,
    body_layout: BodyLayout,
    /// Closing braces to insert, by offset. Nested chains can close at the
    /// same offset, so they are counted rather than stored as separate edits.
    brace_closers: BTreeMap<usize, usize>,
}

impl<'a> SourceRewrites<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            edits: Vec::new(),
            speculative_type_argument: false,
            option_value_declared: false,
            body_layout: BodyLayout::default(),
            brace_closers: BTreeMap::new(),
        }
    }

    fn bind_value_name(&mut self, name: &str) {
        self.option_value_declared |= name == "Option";
    }

    fn push(&mut self, span: Span) {
        self.replace(span.start, span.end, "");
    }

    fn close_brace_at(&mut self, offset: usize) {
        *self.brace_closers.entry(offset).or_default() += 1;
    }

    fn replace(&mut self, start: usize, end: usize, replacement: impl Into<String>) {
        self.edits.push(SourceEdit {
            start,
            end,
            replacement: replacement.into(),
            speculative_type_argument: self.speculative_type_argument,
        });
    }
}

fn canonicalize_syntax(source: &str, tokens: &[Token], program: &Program) -> (String, BodyLayout) {
    let mut rewrites = SourceRewrites::new(source);
    collect_program_rewrites(program, tokens, &mut rewrites);
    // Bracket applications can also be indexing. Without name resolution, leave
    // speculative types alone when Option can denote a value in this file.
    if rewrites.option_value_declared {
        rewrites
            .edits
            .retain(|edit| !edit.speculative_type_argument);
    }
    for (offset, count) in std::mem::take(&mut rewrites.brace_closers) {
        rewrites.edits.push(SourceEdit {
            start: offset,
            end: offset,
            replacement: "\n}".repeat(count),
            speculative_type_argument: false,
        });
    }
    rewrites.edits.sort_by_key(|edit| (edit.start, edit.end));
    rewrites.edits.dedup_by_key(|edit| (edit.start, edit.end));

    let mut result = source.to_string();
    for edit in rewrites.edits.into_iter().rev() {
        result.replace_range(edit.start..edit.end, &edit.replacement);
    }
    (result, rewrites.body_layout)
}

#[derive(Default)]
struct BodyLayout {
    owners: BTreeMap<usize, Span>,
    guides: Vec<BodyGuide>,
    else_owners: HashMap<usize, usize>,
    owner_aliases: HashMap<usize, usize>,
}

// A short body adds indentation until its AST boundary, not just its next line.
struct BodyGuide {
    owner: usize,
    marker: Span,
    body: Span,
}

#[derive(Clone, Copy)]
struct IndentAnchor {
    indent: usize,
}

impl BodyLayout {
    fn body(&mut self, tokens: &[Token], owner: Span, body: Span) {
        self.owners.insert(owner.start, owner);
        let Some(marker) = token_immediately_before(tokens, body.start) else {
            return;
        };
        if !matches!(
            marker.kind,
            TokenKind::Keyword(Keyword::Then | Keyword::Do | Keyword::Else)
        ) {
            return;
        }
        let first = tokens.partition_point(|token| token.span.start < body.start);
        let inline_braces = tokens
            .get(first)
            .is_some_and(|token| token.kind == TokenKind::LBrace)
            && body.start_pos.line == marker.span.start_pos.line;
        if !inline_braces {
            self.guides.push(BodyGuide {
                owner: owner.start,
                marker: marker.span,
                body,
            });
        }
    }

    fn else_branch(&mut self, tokens: &[Token], owner: Span, body: Span, else_if: bool) {
        let Some(marker) = token_immediately_before(tokens, body.start)
            .filter(|token| token.kind == TokenKind::Keyword(Keyword::Else))
        else {
            return;
        };
        self.else_owners.insert(marker.span.start, owner.start);
        if else_if && body.start_pos.line == marker.span.start_pos.line {
            self.owner_aliases.insert(body.start, owner.start);
        } else {
            self.body(tokens, owner, body);
        }
    }

    fn enclosing(&self, offset: usize, before_line: Option<usize>) -> Option<&BodyGuide> {
        self.guides
            .iter()
            .filter(|guide| {
                guide.marker.end <= offset
                    && offset <= guide.body.end
                    && before_line.is_none_or(|line| guide.marker.start_pos.line < line)
            })
            .max_by_key(|guide| guide.marker.start)
    }

    fn delta(
        &self,
        guide: &BodyGuide,
        anchors: &HashMap<usize, IndentAnchor>,
        structural_indents: &HashMap<usize, usize>,
    ) -> Option<isize> {
        let owner = anchors.get(&guide.owner)?.indent;
        let structural = structural_indents.get(&guide.marker.start)?;
        Some((owner + 1) as isize - *structural as isize)
    }

    fn register_owners(
        &self,
        start: usize,
        end: usize,
        default_indent: usize,
        structural: usize,
        structural_indents: &HashMap<usize, usize>,
        anchors: &mut HashMap<usize, IndentAnchor>,
    ) {
        for (&offset, _) in self.owners.range(start..end) {
            let indent = if let Some(parent) = self
                .owner_aliases
                .get(&offset)
                .and_then(|parent| anchors.get(parent))
            {
                parent.indent
            } else {
                let at_owner = structural_indents
                    .get(&offset)
                    .copied()
                    .unwrap_or(structural);
                let delta = self
                    .enclosing(offset, None)
                    .and_then(|guide| self.delta(guide, anchors, structural_indents))
                    .unwrap_or(0);
                (default_indent as isize + at_owner as isize - structural as isize + delta).max(0)
                    as usize
            };
            anchors.insert(offset, IndentAnchor { indent });
        }
    }
}

fn collect_type_rewrites(ty: &TypeRef, tokens: &[Token], rewrites: &mut SourceRewrites<'_>) {
    match ty {
        TypeRef::Named { name, args, span } => {
            if name == "Option"
                && let [payload] = args.as_slice()
            {
                collect_optional_shorthand(payload, *span, tokens, rewrites);
            }
            for arg in args {
                collect_type_rewrites(arg, tokens, rewrites);
            }
        }
        TypeRef::Record { fields, .. } => {
            for field in fields {
                collect_type_rewrites(&field.ty, tokens, rewrites);
            }
        }
        TypeRef::Function { params, ret, span } => {
            collect_explicit_unit_return(ret, tokens, rewrites);
            if params.is_empty() {
                collect_empty_function_type_parameter_list(tokens, *span, rewrites);
            }
            for param in params {
                collect_type_rewrites(param, tokens, rewrites);
            }
            collect_type_rewrites(ret, tokens, rewrites);
        }
        TypeRef::Union { members, .. } => {
            for member in members {
                collect_type_rewrites(member, tokens, rewrites);
            }
        }
        TypeRef::Wildcard { .. } => {}
    }
}

/// Removes the empty `()` of a zero-parameter function type: `fn() -> Str` is
/// accepted, `fn -> Str` is canonical.
fn collect_empty_function_type_parameter_list(
    tokens: &[Token],
    span: Span,
    rewrites: &mut SourceRewrites<'_>,
) {
    let first = tokens.partition_point(|token| token.span.start < span.start);
    let (Some(keyword), Some(open), Some(close), Some(next)) = (
        tokens.get(first),
        tokens.get(first + 1),
        tokens.get(first + 2),
        tokens.get(first + 3),
    ) else {
        return;
    };
    if keyword.kind != TokenKind::Keyword(Keyword::Fn)
        || open.kind != TokenKind::LParen
        || close.kind != TokenKind::RParen
    {
        return;
    }
    // `fn()Str` must not become `fnStr`.
    let replacement = if next.span.start == close.span.end {
        " "
    } else {
        ""
    };
    rewrites.replace(open.span.start, close.span.end, replacement);
}

fn collect_optional_shorthand(
    payload: &TypeRef,
    span: Span,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    if matches!(payload, TypeRef::Named { name, args, .. } if name == "Option" && args.len() == 1) {
        return;
    }
    let start = tokens.partition_point(|token| token.span.start < span.start);
    let end = tokens.partition_point(|token| token.span.start < span.end);
    let type_tokens = &tokens[start..end];
    if type_tokens.len() < 4
        || type_tokens[0].lexeme != "Option"
        || type_tokens[1].kind != TokenKind::LBracket
        || type_tokens
            .last()
            .is_none_or(|token| token.kind != TokenKind::RBracket)
        || tokens
            .get(end)
            .is_some_and(|token| token.kind == TokenKind::Question)
    {
        return;
    }
    let payload_tokens = type_tokens[2..type_tokens.len() - 1]
        .iter()
        .filter(|token| token.kind != TokenKind::Newline)
        .collect::<Vec<_>>();
    let Some(first) = payload_tokens.first() else {
        return;
    };
    let last_index = payload_tokens.len()
        - 1
        - usize::from(
            payload_tokens
                .last()
                .is_some_and(|token| token.kind == TokenKind::Comma),
        );
    let last = payload_tokens[last_index];
    let opening = &type_tokens[1];
    let closing = type_tokens.last().unwrap();
    // Keep comments outside the payload in place rather than deleting them.
    if !rewrites.source[type_tokens[0].span.end..opening.span.start]
        .chars()
        .all(char::is_whitespace)
        || !rewrites.source[opening.span.end..first.span.start]
            .chars()
            .all(char::is_whitespace)
        || !rewrites.source[last.span.end..closing.span.start]
            .chars()
            .all(|ch| ch.is_whitespace() || ch == ',')
    {
        return;
    }
    let grouped = first.kind == TokenKind::LParen && first.span.start < payload.span().start;
    let needs_group =
        matches!(payload, TypeRef::Function { .. } | TypeRef::Union { .. }) && !grouped;
    rewrites.replace(
        span.start,
        first.span.start,
        if needs_group { "(" } else { "" },
    );
    rewrites.replace(
        last.span.end,
        span.end,
        if needs_group { ")?" } else { "?" },
    );
}

fn collect_generic_rewrites(
    params: &[TypeParam],
    conditions: &[GenericCondition],
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    for param in params {
        for bound in &param.bounds {
            collect_type_rewrites(bound, tokens, rewrites);
        }
    }
    for condition in conditions {
        match condition {
            GenericCondition::Bound { subject, bound, .. } => {
                collect_type_rewrites(subject, tokens, rewrites);
                collect_type_rewrites(bound, tokens, rewrites);
            }
            GenericCondition::Equal { left, right, .. } => {
                collect_type_rewrites(left, tokens, rewrites);
                collect_type_rewrites(right, tokens, rewrites);
            }
        }
    }
}

fn collect_program_rewrites(
    program: &Program,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    for item in &program.items {
        match item {
            Item::Function(function) => {
                collect_redundant_visibility(
                    tokens,
                    function.span.start,
                    Keyword::Private,
                    rewrites,
                );
                collect_function_rewrites(function, tokens, rewrites);
            }
            Item::Type(decl) => {
                if decl.kind == crate::ast::TypeKind::Object {
                    rewrites.bind_value_name(&decl.name);
                }
                collect_generic_rewrites(
                    &decl.type_params,
                    &decl.type_conditions,
                    tokens,
                    rewrites,
                );
                for bound in &decl.with_bounds {
                    collect_type_rewrites(bound, tokens, rewrites);
                }
                collect_redundant_visibility(
                    tokens,
                    decl.span.start,
                    if decl.name.contains('.') {
                        Keyword::Public
                    } else {
                        Keyword::Private
                    },
                    rewrites,
                );
                for annotation in &decl.annotations {
                    collect_annotation_rewrites(annotation, tokens, rewrites);
                }
                for mixin in &decl.mixins {
                    collect_type_rewrites(&mixin.target, tokens, rewrites);
                    for arg in &mixin.args {
                        collect_expr_rewrites(&arg.value, tokens, rewrites);
                    }
                }
                for member in &decl.members {
                    match member {
                        TypeMember::Field(field) => {
                            rewrites.bind_value_name(&field.name);
                            if let Some(ty) = &field.ty {
                                collect_type_rewrites(ty, tokens, rewrites);
                            }
                            collect_redundant_visibility(
                                tokens,
                                field.span.start,
                                Keyword::Public,
                                rewrites,
                            );
                            for annotation in &field.annotations {
                                collect_annotation_rewrites(annotation, tokens, rewrites);
                            }
                            if let Some(initializer) = &field.initializer {
                                collect_expr_rewrites(initializer, tokens, rewrites);
                            }
                        }
                        TypeMember::Method(method) => {
                            collect_method_rewrites(method, tokens, rewrites)
                        }
                        TypeMember::Case(case) => {
                            for annotation in &case.annotations {
                                collect_annotation_rewrites(annotation, tokens, rewrites);
                            }
                            for method in &case.methods {
                                collect_method_rewrites(method, tokens, rewrites);
                            }
                            for field in &case.fields {
                                rewrites.bind_value_name(&field.name);
                                if let Some(ty) = &field.ty {
                                    collect_type_rewrites(ty, tokens, rewrites);
                                }
                                collect_redundant_visibility(
                                    tokens,
                                    field.span.start,
                                    Keyword::Public,
                                    rewrites,
                                );
                                for annotation in &field.annotations {
                                    collect_annotation_rewrites(annotation, tokens, rewrites);
                                }
                                if let Some(initializer) = &field.initializer {
                                    collect_expr_rewrites(initializer, tokens, rewrites);
                                }
                            }
                        }
                    }
                }
            }
            Item::Extension(extension) => {
                collect_type_rewrites(&extension.target, tokens, rewrites);
                for method in &extension.methods {
                    collect_method_rewrites(method, tokens, rewrites);
                }
            }
            Item::Statement(stmt) => {
                if let Stmt::Binding(binding) = stmt {
                    collect_redundant_visibility(
                        tokens,
                        binding.span.start,
                        Keyword::Private,
                        rewrites,
                    );
                }
                collect_stmt_rewrites(stmt, tokens, rewrites);
            }
            Item::TypeAlias(alias) => {
                collect_redundant_visibility(
                    tokens,
                    alias.span.start,
                    if alias.name.contains('.') {
                        Keyword::Public
                    } else {
                        Keyword::Private
                    },
                    rewrites,
                );
                collect_type_rewrites(&alias.target, tokens, rewrites);
                collect_generic_rewrites(
                    &alias.type_params,
                    &alias.type_conditions,
                    tokens,
                    rewrites,
                );
            }
        }
    }
}

fn collect_redundant_visibility(
    tokens: &[Token],
    declaration_start: usize,
    default_keyword: Keyword,
    rewrites: &mut SourceRewrites<'_>,
) {
    if let Some(token) = token_immediately_before(tokens, declaration_start)
        && token.kind == TokenKind::Keyword(default_keyword)
    {
        rewrites.push(token.span);
    }
}

fn collect_annotation_rewrites(
    annotation: &Annotation,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    collect_expr_rewrites(&annotation.value, tokens, rewrites);
}

fn collect_function_rewrites(
    function: &FunctionDecl,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    rewrites.bind_value_name(&function.name);
    collect_generic_rewrites(
        &function.type_params,
        &function.type_conditions,
        tokens,
        rewrites,
    );
    if let Some(ty) = &function.return_type {
        collect_type_rewrites(ty, tokens, rewrites);
        collect_explicit_unit_return(ty, tokens, rewrites);
    }
    if function.params.is_empty() {
        collect_empty_parameter_list(tokens, function.span.start, rewrites);
    }
    for annotation in &function.annotations {
        collect_annotation_rewrites(annotation, tokens, rewrites);
    }
    for param in &function.params {
        rewrites.bind_value_name(&param.name);
        if let Some(ty) = &param.ty {
            collect_type_rewrites(ty, tokens, rewrites);
        }
        if let Some(initializer) = &param.initializer {
            collect_expr_rewrites(initializer, tokens, rewrites);
        }
    }
    collect_callable_body_rewrites(&function.body, function.span, tokens, rewrites);
}

fn collect_method_rewrites(
    method: &MethodDecl,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    rewrites.bind_value_name(&method.name);
    collect_generic_rewrites(
        &method.type_params,
        &method.type_conditions,
        tokens,
        rewrites,
    );
    if let Some(ty) = &method.return_type {
        collect_type_rewrites(ty, tokens, rewrites);
        if !method.getter {
            collect_explicit_unit_return(ty, tokens, rewrites);
        }
    }
    collect_redundant_visibility(tokens, method.span.start, Keyword::Public, rewrites);
    if !method.getter && method.params.is_empty() {
        collect_empty_parameter_list(tokens, method.span.start, rewrites);
    }
    for annotation in &method.annotations {
        collect_annotation_rewrites(annotation, tokens, rewrites);
    }
    for param in &method.params {
        rewrites.bind_value_name(&param.name);
        if let Some(ty) = &param.ty {
            collect_type_rewrites(ty, tokens, rewrites);
        }
        if let Some(initializer) = &param.initializer {
            collect_expr_rewrites(initializer, tokens, rewrites);
        }
    }
    if let Some(body) = &method.body {
        collect_callable_body_rewrites(body, method.span, tokens, rewrites);
    }
}

/// Removes the empty `()` after a named zero-parameter function or method:
/// `fn name() T` is accepted, `fn name T` is canonical. Operator methods such
/// as `fn -() Vec` keep their parentheses because `fn - Vec` reads as a type.
fn collect_empty_parameter_list(
    tokens: &[Token],
    declaration_start: usize,
    rewrites: &mut SourceRewrites<'_>,
) {
    let Some(keyword) = tokens
        .iter()
        .position(|token| token.span.start == declaration_start)
    else {
        return;
    };
    let mut index = keyword + 1;
    if tokens.get(index).map(|token| token.kind) != Some(TokenKind::Identifier) {
        return;
    }
    index += 1;
    if tokens.get(index).map(|token| token.kind) == Some(TokenKind::LBracket) {
        let mut depth = 0usize;
        loop {
            let Some(token) = tokens.get(index) else {
                return;
            };
            index += 1;
            match token.kind {
                TokenKind::LBracket => depth += 1,
                TokenKind::RBracket => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    if let (Some(open), Some(close)) = (tokens.get(index), tokens.get(index + 1))
        && open.kind == TokenKind::LParen
        && close.kind == TokenKind::RParen
    {
        rewrites.replace(open.span.start, close.span.end, "");
    }
}

/// Omits an explicit `Unit` return from a declaration or function type.
fn collect_explicit_unit_return(
    return_type: &TypeRef,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    let TypeRef::Named { name, args, span } = return_type else {
        return;
    };
    if name != "Unit" || !args.is_empty() {
        return;
    }
    let unit = tokens.partition_point(|token| token.span.start < span.start);
    if !tokens.get(unit).is_some_and(|token| token.lexeme == "Unit") {
        return;
    }

    // Grouped types have the span of the inner type, not their parentheses.
    let mut after = unit + 1;
    let mut before = tokens[..unit]
        .iter()
        .rev()
        .filter(|token| token.kind != TokenKind::Newline);
    let arrow = loop {
        match before.next() {
            Some(token) if token.kind == TokenKind::LParen => {
                while tokens
                    .get(after)
                    .is_some_and(|token| token.kind == TokenKind::Newline)
                {
                    after += 1;
                }
                if !tokens
                    .get(after)
                    .is_some_and(|token| token.kind == TokenKind::RParen)
                {
                    return;
                }
                after += 1;
            }
            Some(token) if token.kind == TokenKind::Arrow => break token,
            _ => return,
        }
    };
    let start = arrow.span.start;
    let end = tokens[after - 1].span.end;
    // Comments are not tokens. Keep the annotation when it contains one.
    if rewrites.source[start..end].contains('#') {
        return;
    }

    let replacement = match tokens.get(after) {
        // A following member on the same line can look like a return type
        // without its arrow, e.g. `fn start fn stop` or `callback fn count Int`.
        // Visibility modifiers in front of that member may also be removed.
        Some(token)
            if matches!(
                token.kind,
                TokenKind::Identifier
                    | TokenKind::Keyword(
                        Keyword::Fn | Keyword::Shape | Keyword::Public | Keyword::Private
                    )
                    | TokenKind::LBracket
            ) =>
        {
            if rewrites.source.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            }
        }
        Some(token) if token.span.start == end && matches!(token.kind, TokenKind::Keyword(_)) => {
            " "
        }
        _ => "",
    };
    rewrites.replace(start, end, replacement);
}

fn collect_callable_body_rewrites(
    body: &CallableBody,
    callable_span: Span,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    match body {
        CallableBody::Block(block) => {
            // Assignment-style bodies also use Block internally, without source braces.
            let first = tokens.partition_point(|token| token.span.start < block.span.start);
            if tokens
                .get(first)
                .is_some_and(|token| token.kind == TokenKind::LBrace)
                && let Some(equals) = token_immediately_before(tokens, block.span.start)
                && equals.kind == TokenKind::Eq
                && equals.span.start >= callable_span.start
            {
                rewrites.push(equals.span);
            }
            collect_block_rewrites(block, tokens, rewrites);
        }
        CallableBody::Expr(expr) => collect_expr_rewrites(expr, tokens, rewrites),
    }
}

fn token_immediately_before(tokens: &[Token], offset: usize) -> Option<&Token> {
    let end = tokens.partition_point(|token| token.span.end <= offset);
    tokens[..end]
        .iter()
        .rev()
        .find(|token| !matches!(token.kind, TokenKind::Newline | TokenKind::Eof))
}

fn starts_with_brace(block: &Block, tokens: &[Token]) -> bool {
    let first = tokens.partition_point(|token| token.span.start < block.span.start);
    tokens
        .get(first)
        .is_some_and(|token| token.kind == TokenKind::LBrace)
}

fn is_braced_block(block: &Block, tokens: &[Token]) -> bool {
    // The parser also wraps short branch expressions in a Block. In that
    // case the statement spans the body rather than sitting inside braces.
    starts_with_brace(block, tokens)
        && block.statements.iter().all(|statement| {
            let span = statement.span();
            block.span.start < span.start && span.end < block.span.end
        })
}

fn collect_redundant_body_marker(
    block: &Block,
    keyword: Keyword,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    if !is_braced_block(block, tokens) {
        return;
    }
    let Some(marker) = token_immediately_before(tokens, block.span.start)
        .filter(|token| token.kind == TokenKind::Keyword(keyword))
    else {
        return;
    };
    let Some(header_end) = token_immediately_before(tokens, marker.span.start) else {
        return;
    };
    let before_marker = &rewrites.source[header_end.span.end..marker.span.start];
    if before_marker.chars().all(char::is_whitespace)
        && rewrites.source[marker.span.end..block.span.start]
            .chars()
            .all(char::is_whitespace)
    {
        rewrites.replace(header_end.span.end, block.span.start, " ");
    } else if before_marker.chars().all(|ch| matches!(ch, ' ' | '\t')) {
        rewrites.replace(header_end.span.end, marker.span.end, "");
    } else {
        rewrites.push(marker.span);
    }
}

fn collect_redundant_then(
    then_block: &Block,
    else_block: Option<&Block>,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    // Removing 'then' also selects the long-form parser for a final 'else'.
    if else_block
        .is_some_and(|block| starts_with_brace(block, tokens) && !is_braced_block(block, tokens))
    {
        return;
    }
    collect_redundant_body_marker(then_block, Keyword::Then, tokens, rewrites);
}

/// `if c then return` reads as `if c return`: a control-flow keyword on the
/// condition's line already marks a statement body. The marker is dropped only
/// when the condition, `then`, and the keyword share a line, since the parser
/// accepts the shorthand only there.
fn collect_redundant_then_before_control_keyword(
    then_block: &Block,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) -> bool {
    if !matches!(
        then_block.statements.as_slice(),
        [Stmt::Return(_) | Stmt::Break(_) | Stmt::Continue(_) | Stmt::Yield(_)]
    ) || starts_with_brace(then_block, tokens)
    {
        return false;
    }
    let Some(marker) = token_immediately_before(tokens, then_block.span.start)
        .filter(|token| token.kind == TokenKind::Keyword(Keyword::Then))
    else {
        return false;
    };
    let Some(header_end) = token_immediately_before(tokens, marker.span.start) else {
        return false;
    };
    let same_line = header_end.span.end_pos.line == marker.span.start_pos.line
        && marker.span.end_pos.line == then_block.span.start_pos.line;
    let only_spaces = |range: &str| range.chars().all(|ch| matches!(ch, ' ' | '\t'));
    if !same_line
        || !only_spaces(&rewrites.source[header_end.span.end..marker.span.start])
        || !only_spaces(&rewrites.source[marker.span.end..then_block.span.start])
    {
        return false;
    }
    rewrites.replace(header_end.span.end, then_block.span.start, " ");
    true
}

/// `chain` is `None` for the first `if` of a chain and carries the chain's
/// layout decision into each `else if`.
fn collect_if_stmt_rewrites(
    stmt: &IfStmt,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
    chain: Option<ChainLayout>,
) {
    let layout = chain
        .unwrap_or_else(|| layout_if_chain(&stmt_if_chain_bodies(stmt), true, tokens, rewrites));
    let else_block = match &stmt.else_branch {
        Some(ElseBranch::Block(block)) => Some(block),
        _ => None,
    };
    let braced_then = starts_with_brace(&stmt.then_block, tokens);
    match layout {
        // A chain that gained braces has no short bodies left to shorten; the
        // `then` of a body that already had braces is still redundant.
        ChainLayout::Braced => {
            if braced_then {
                collect_redundant_then(&stmt.then_block, else_block, tokens, rewrites);
            }
        }
        // Braced one-line bodies were rewritten whole; a body that was
        // already inline may still drop `then` before a control keyword.
        ChainLayout::Inline => {
            if !braced_then {
                collect_redundant_then_before_control_keyword(&stmt.then_block, tokens, rewrites);
            }
        }
        ChainLayout::Kept => {
            if !collect_redundant_then_before_control_keyword(&stmt.then_block, tokens, rewrites) {
                collect_redundant_then(&stmt.then_block, else_block, tokens, rewrites);
            }
        }
    }
    rewrites
        .body_layout
        .body(tokens, stmt.span, stmt.then_block.span);
    if let Some(branch) = &stmt.else_branch {
        match branch {
            ElseBranch::If(next) => rewrites
                .body_layout
                .else_branch(tokens, stmt.span, next.span, true),
            ElseBranch::Block(block) => rewrites
                .body_layout
                .else_branch(tokens, stmt.span, block.span, false),
        }
    }
    if let Some(pattern) = &stmt.pattern {
        collect_pattern_rewrites(pattern, tokens, rewrites);
    }
    for binding in &stmt.bindings {
        rewrites.bind_value_name(&binding.name);
        if let Some(ty) = &binding.ty {
            collect_type_rewrites(ty, tokens, rewrites);
        }
    }
    if let Some(condition) = &stmt.condition {
        collect_expr_rewrites(condition, tokens, rewrites);
    }
    for clause in &stmt.condition_clauses {
        collect_condition_clause_rewrites(clause, tokens, rewrites);
    }
    if let Some(value) = &stmt.pattern_value {
        collect_expr_rewrites(value, tokens, rewrites);
    }
    for clause in &stmt.pattern_clauses {
        collect_clause_rewrites(clause, tokens, rewrites);
    }
    if let Some(value) = &stmt.binding_value {
        collect_expr_rewrites(value, tokens, rewrites);
    }
    collect_block_rewrites(&stmt.then_block, tokens, rewrites);
    if let Some(branch) = &stmt.else_branch {
        match branch {
            ElseBranch::If(next) => collect_if_stmt_rewrites(next, tokens, rewrites, Some(layout)),
            ElseBranch::Block(block) => collect_block_rewrites(block, tokens, rewrites),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ChainLayout {
    /// One body was multiline, so every unbraced branch gained braces.
    Braced,
    /// Every body is inline and the one-line braced ones lost their braces.
    Inline,
    /// Neither rule applied; the short-body rules run branch by branch.
    Kept,
}

/// The bodies of an `if` / `else if` / `else` chain in order, each with
/// whether an `else` follows it.
fn stmt_if_chain_bodies(head: &IfStmt) -> Vec<(&Block, bool)> {
    let mut bodies = Vec::new();
    let mut current = head;
    loop {
        bodies.push((&current.then_block, current.else_branch.is_some()));
        match &current.else_branch {
            Some(ElseBranch::If(next)) => current = next,
            Some(ElseBranch::Block(block)) => {
                bodies.push((block, false));
                break;
            }
            None => break,
        }
    }
    bodies
}

fn expr_if_chain_bodies<'a>(
    then_block: &'a Block,
    else_branch: &'a ElseExprBranch,
) -> Vec<(&'a Block, bool)> {
    let mut bodies = vec![(then_block, true)];
    let mut current = else_branch;
    loop {
        match current {
            ElseExprBranch::If(next) => {
                let Expr::If {
                    then_block,
                    else_branch,
                    ..
                } = next.as_ref()
                else {
                    break;
                };
                bodies.push((then_block, true));
                current = else_branch;
            }
            ElseExprBranch::Block(block) => {
                bodies.push((block, false));
                break;
            }
        }
    }
    bodies
}

/// Braces mean multiline: when any body of the chain is multiline, every
/// unbraced branch gains braces; when every body is inline, one-line braced
/// bodies lose theirs. Bodies that construct a value, such as `then { x: 1 }`,
/// keep their braces either way. The whole chain is planned before any edit
/// is recorded, so a body that cannot be rewritten cleanly leaves every
/// branch in its current form.
fn layout_if_chain(
    bodies: &[(&Block, bool)],
    statement_chain: bool,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) -> ChainLayout {
    let mut plan = Vec::new();
    let layout = if bodies
        .iter()
        .any(|(block, _)| body_is_multiline(block, tokens))
    {
        let wrapped = bodies.iter().all(|(block, followed_by_else)| {
            starts_with_brace(block, tokens)
                || plan_brace_wrap(block, *followed_by_else, tokens, rewrites.source, &mut plan)
        });
        if !wrapped {
            return ChainLayout::Kept;
        }
        ChainLayout::Braced
    } else {
        let collapsed = bodies.iter().all(|(block, _)| {
            !starts_with_brace(block, tokens)
                || plan_brace_collapse(block, statement_chain, tokens, rewrites.source, &mut plan)
        });
        if !collapsed || plan.is_empty() {
            return ChainLayout::Kept;
        }
        ChainLayout::Inline
    };
    for edit in plan {
        match edit {
            BraceEdit::Replace(start, end, text) => rewrites.replace(start, end, text),
            BraceEdit::Close(offset) => rewrites.close_brace_at(offset),
        }
    }
    layout
}

/// Plans `if c { x() }` as `if c then x()`, `if c { return }` as
/// `if c return` in a statement chain, and `else { y() }` as `else y()`.
/// Only a one-line block holding a single expression, assignment, or
/// control statement qualifies; a statement that itself starts with a brace
/// would read as a construction or lambda once the block's braces are gone.
fn plan_brace_collapse(
    block: &Block,
    statement_chain: bool,
    tokens: &[Token],
    source: &str,
    plan: &mut Vec<BraceEdit>,
) -> bool {
    if !is_braced_block(block, tokens) || block.span.start_pos.line != block.span.end_pos.line {
        return false;
    }
    let [stmt] = block.statements.as_slice() else {
        return false;
    };
    let control = matches!(
        stmt,
        Stmt::Return(_) | Stmt::Break(_) | Stmt::Continue(_) | Stmt::Yield(_)
    );
    if !control && !matches!(stmt, Stmt::Expr(_) | Stmt::Assignment(_)) {
        return false;
    }
    let stmt_span = stmt.span();
    let first = tokens.partition_point(|token| token.span.start < stmt_span.start);
    if tokens
        .get(first)
        .is_none_or(|token| token.kind == TokenKind::LBrace)
    {
        return false;
    }
    let is_whitespace =
        |start: usize, end: usize| source[start..end].chars().all(char::is_whitespace);
    if !is_whitespace(block.span.start + 1, stmt_span.start)
        || !is_whitespace(stmt_span.end, block.span.end - 1)
    {
        return false;
    }
    let Some(marker) = token_immediately_before(tokens, block.span.start) else {
        return false;
    };
    if !is_whitespace(marker.span.end, block.span.start) {
        return false;
    }
    let introducer = if statement_chain && control {
        " "
    } else {
        " then "
    };
    let (open_start, introducer) = match marker.kind {
        TokenKind::Keyword(Keyword::Then) => {
            let Some(header_end) = token_immediately_before(tokens, marker.span.start) else {
                return false;
            };
            if !is_whitespace(header_end.span.end, marker.span.start) {
                return false;
            }
            (header_end.span.end, introducer)
        }
        TokenKind::Keyword(Keyword::Else) => (marker.span.end, " "),
        _ => (marker.span.end, introducer),
    };
    plan.push(BraceEdit::Replace(open_start, stmt_span.start, introducer));
    plan.push(BraceEdit::Replace(stmt_span.end, block.span.end, ""));
    true
}

enum BraceEdit {
    Replace(usize, usize, &'static str),
    Close(usize),
}

fn body_is_multiline(block: &Block, tokens: &[Token]) -> bool {
    let span = block.span;
    span.start_pos.line != span.end_pos.line
        || token_immediately_before(tokens, span.start)
            .is_some_and(|marker| marker.span.end_pos.line < span.start_pos.line)
}

/// Plans `{` after the branch header and `}` after the body. Comments between
/// the marker and a body on a later line stay inside the new block; the
/// closing brace goes after a trailing comment on the body's last line.
fn plan_brace_wrap(
    block: &Block,
    followed_by_else: bool,
    tokens: &[Token],
    source: &str,
    plan: &mut Vec<BraceEdit>,
) -> bool {
    let Some(marker) = token_immediately_before(tokens, block.span.start) else {
        return false;
    };
    let is_whitespace =
        |start: usize, end: usize| source[start..end].chars().all(char::is_whitespace);
    let same_line = marker.span.end_pos.line == block.span.start_pos.line;
    if marker.kind == TokenKind::Keyword(Keyword::Then) {
        let Some(header_end) = token_immediately_before(tokens, marker.span.start) else {
            return false;
        };
        if !is_whitespace(header_end.span.end, marker.span.start) {
            return false;
        }
        if same_line {
            plan.push(BraceEdit::Replace(
                header_end.span.end,
                block.span.start,
                " {\n",
            ));
        } else {
            plan.push(BraceEdit::Replace(
                header_end.span.end,
                marker.span.end,
                " {",
            ));
        }
    } else if same_line {
        plan.push(BraceEdit::Replace(
            marker.span.end,
            block.span.start,
            " {\n",
        ));
    } else {
        plan.push(BraceEdit::Replace(marker.span.end, marker.span.end, " {"));
    }

    let next = tokens
        .iter()
        .find(|token| token.span.start >= block.span.end && token.kind != TokenKind::Newline);
    if followed_by_else
        && let Some(next) = next
        && next.kind == TokenKind::Keyword(Keyword::Else)
        && is_whitespace(block.span.end, next.span.start)
    {
        plan.push(BraceEdit::Replace(block.span.end, next.span.start, "\n} "));
    } else {
        let line_end = line_end_offset(source, block.span.end);
        let rest = source[block.span.end..line_end].trim();
        let offset = if rest.is_empty() || rest.starts_with('#') {
            line_end
        } else {
            block.span.end
        };
        plan.push(BraceEdit::Close(offset));
    }
    true
}

fn line_end_offset(source: &str, from: usize) -> usize {
    let end = source[from..]
        .find('\n')
        .map_or(source.len(), |index| from + index);
    if end > from && source.as_bytes()[end - 1] == b'\r' {
        end - 1
    } else {
        end
    }
}

fn has_grouped_for_header(span: Span, tokens: &[Token]) -> bool {
    let after_for = tokens.partition_point(|token| token.span.start <= span.start);
    tokens[after_for..]
        .iter()
        .find(|token| token.kind != TokenKind::Newline)
        .is_some_and(|token| token.kind == TokenKind::LBrace)
}

fn collect_block_rewrites(
    block: &crate::ast::Block,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    for statement in &block.statements {
        collect_stmt_rewrites(statement, tokens, rewrites);
    }
}

fn collect_clause_rewrites(
    clause: &crate::ast::RefutableClause,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    collect_pattern_rewrites(&clause.pattern, tokens, rewrites);
    collect_expr_rewrites(&clause.value, tokens, rewrites);
}

fn collect_pattern_rewrites(
    pattern: &Pattern,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    for name in crate::ast::pattern_binding_names(pattern) {
        rewrites.bind_value_name(&name);
    }
    match pattern {
        Pattern::Type { target, .. } => collect_type_rewrites(target, tokens, rewrites),
        Pattern::Extract { inner, .. } | Pattern::Alias { inner, .. } => {
            collect_pattern_rewrites(inner, tokens, rewrites);
        }
        Pattern::Tuple { elements, .. } | Pattern::List { elements, .. } => {
            for element in elements {
                collect_pattern_rewrites(element, tokens, rewrites);
            }
        }
        Pattern::Record { fields, .. } => {
            for field in fields {
                collect_pattern_rewrites(&field.pattern, tokens, rewrites);
            }
        }
        Pattern::Constructor { args, .. } => {
            for arg in args {
                collect_pattern_rewrites(arg, tokens, rewrites);
            }
        }
        Pattern::Literal { value, .. } => collect_expr_rewrites(value, tokens, rewrites),
        Pattern::Wildcard { .. } | Pattern::Binding { .. } => {}
    }
}

fn collect_condition_clause_rewrites(
    clause: &IfConditionClause,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    match clause {
        IfConditionClause::Let(clause) => collect_clause_rewrites(clause, tokens, rewrites),
        IfConditionClause::Expr(expr) => collect_expr_rewrites(expr, tokens, rewrites),
    }
}

fn collect_match_case_rewrites(
    case: &MatchCase,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    collect_pattern_rewrites(&case.pattern, tokens, rewrites);
    if let Some(guard) = &case.guard {
        collect_expr_rewrites(guard, tokens, rewrites);
    }
    match &case.body {
        MatchCaseBody::Block(block) => collect_block_rewrites(block, tokens, rewrites),
        MatchCaseBody::Expr(expr) => collect_expr_rewrites(expr, tokens, rewrites),
    }
}

fn collect_for_binding_rewrites(
    binding: &ForBinding,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    for item in &binding.bindings {
        rewrites.bind_value_name(&item.name);
        if let Some(ty) = &item.ty {
            collect_type_rewrites(ty, tokens, rewrites);
        }
    }
    if let Some(pattern) = &binding.pattern {
        collect_pattern_rewrites(pattern, tokens, rewrites);
    }
    if let Some(iterable) = &binding.iterable {
        collect_expr_rewrites(iterable, tokens, rewrites);
    }
    for value in &binding.values {
        collect_expr_rewrites(value, tokens, rewrites);
    }
}

fn collect_extraction_binding_rewrite(
    stmt: &crate::ast::LetElseStmt,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
) {
    if !stmt.clauses.is_empty() {
        return;
    }
    let Pattern::Extract { inner, .. } = &stmt.pattern else {
        return;
    };
    let Pattern::Binding { name, .. } = inner.as_ref() else {
        return;
    };
    let value_span = stmt.value.span();
    let start = tokens.partition_point(|token| token.span.start < stmt.span.start);
    let value_start = tokens.partition_point(|token| token.span.start < value_span.start);
    let head = tokens[start..value_start]
        .iter()
        .filter(|token| token.kind != TokenKind::Newline)
        .collect::<Vec<_>>();
    let [keyword, binding, arrow] = head.as_slice() else {
        return;
    };
    if keyword.kind != TokenKind::Keyword(Keyword::Let)
        || binding.lexeme != *name
        || arrow.kind != TokenKind::LeftArrow
    {
        return;
    }
    let value_end = tokens.partition_point(|token| token.span.start < value_span.end);
    let fallback_start =
        tokens.partition_point(|token| token.span.start < stmt.else_block.span.start);
    let Some(fallback) = tokens.get(fallback_start) else {
        return;
    };
    if fallback.kind != TokenKind::LBrace
        && !matches!(
            stmt.else_block.statements.as_slice(),
            [Stmt::Return(_) | Stmt::Break(_) | Stmt::Continue(_) | Stmt::Expr(_)]
        )
    {
        return;
    }
    let Some(otherwise) = tokens[value_end..fallback_start]
        .iter()
        .find(|token| token.kind == TokenKind::Keyword(Keyword::Else))
    else {
        return;
    };
    let needs_group = matches!(
        stmt.value,
        Expr::ExtractOr { .. }
            | Expr::If { .. }
            | Expr::ForYield { .. }
            | Expr::Lambda { .. }
            | Expr::Binary { .. }
            | Expr::Unary { .. }
            | Expr::Try { .. }
            | Expr::Return { .. }
    );
    rewrites.push(keyword.span);
    rewrites.replace(arrow.span.start, arrow.span.end, "=");
    rewrites.push(otherwise.span);
    if needs_group {
        rewrites.replace(value_span.start, value_span.start, "(");
    }
    // Attach ?? before any trailing comments/newlines, which may precede else.
    rewrites.replace(
        value_span.end,
        value_span.end,
        if needs_group { ") ??" } else { " ??" },
    );
}

fn collect_stmt_rewrites(stmt: &Stmt, tokens: &[Token], rewrites: &mut SourceRewrites<'_>) {
    match stmt {
        Stmt::Binding(stmt) => {
            for binding in &stmt.bindings {
                rewrites.bind_value_name(&binding.name);
                if let Some(ty) = &binding.ty {
                    collect_type_rewrites(ty, tokens, rewrites);
                }
            }
            for value in &stmt.values {
                collect_expr_rewrites(value, tokens, rewrites);
            }
        }
        Stmt::PatternBinding(stmt) => {
            collect_pattern_rewrites(&stmt.pattern, tokens, rewrites);
            for clause in &stmt.clauses {
                collect_clause_rewrites(clause, tokens, rewrites);
            }
            collect_expr_rewrites(&stmt.value, tokens, rewrites);
        }
        Stmt::Assignment(stmt) => {
            for target in &stmt.targets {
                collect_expr_rewrites(target, tokens, rewrites);
            }
            for value in &stmt.values {
                collect_expr_rewrites(value, tokens, rewrites);
            }
        }
        Stmt::Defer(stmt) => match &stmt.action {
            DeferAction::Call(expr) => collect_expr_rewrites(expr, tokens, rewrites),
            DeferAction::Block(block) => collect_block_rewrites(block, tokens, rewrites),
        },
        Stmt::If(stmt) => collect_if_stmt_rewrites(stmt, tokens, rewrites, None),
        Stmt::Match(stmt) => {
            collect_expr_rewrites(&stmt.value, tokens, rewrites);
            for case in &stmt.cases {
                collect_match_case_rewrites(case, tokens, rewrites);
            }
        }
        Stmt::Loop(stmt) => {
            collect_redundant_body_marker(&stmt.body, Keyword::Do, tokens, rewrites);
            rewrites.body_layout.body(tokens, stmt.span, stmt.body.span);
            collect_expr_rewrites(&stmt.condition, tokens, rewrites);
            collect_block_rewrites(&stmt.body, tokens, rewrites);
        }
        Stmt::For(stmt) => {
            if !has_grouped_for_header(stmt.span, tokens) {
                collect_redundant_body_marker(&stmt.body, Keyword::Do, tokens, rewrites);
            }
            rewrites.body_layout.body(tokens, stmt.span, stmt.body.span);
            for binding in &stmt.bindings {
                collect_for_binding_rewrites(binding, tokens, rewrites);
            }
            collect_block_rewrites(&stmt.body, tokens, rewrites);
        }
        Stmt::LetElse(stmt) => {
            rewrites
                .body_layout
                .else_branch(tokens, stmt.span, stmt.else_block.span, false);
            collect_extraction_binding_rewrite(stmt, tokens, rewrites);
            collect_pattern_rewrites(&stmt.pattern, tokens, rewrites);
            for clause in &stmt.clauses {
                collect_clause_rewrites(clause, tokens, rewrites);
            }
            collect_expr_rewrites(&stmt.value, tokens, rewrites);
            collect_block_rewrites(&stmt.else_block, tokens, rewrites);
        }
        Stmt::Return(stmt) => {
            if let Some(value) = &stmt.value {
                collect_expr_rewrites(value, tokens, rewrites);
            }
        }
        Stmt::Expr(stmt) => collect_expr_rewrites(&stmt.expr, tokens, rewrites),
        Stmt::LocalFunction(function) => collect_function_rewrites(function, tokens, rewrites),
        Stmt::Yield(stmt) => collect_expr_rewrites(&stmt.value, tokens, rewrites),
        Stmt::Break(_) | Stmt::Continue(_) => {}
    }
}

/// `chain` is `None` for the first `if` of an expression chain and carries
/// the chain's layout decision into each `else if`.
fn collect_if_expr_rewrites(
    condition_clauses: &[IfConditionClause],
    then_block: &Block,
    else_branch: &ElseExprBranch,
    span: Span,
    tokens: &[Token],
    rewrites: &mut SourceRewrites<'_>,
    chain: Option<ChainLayout>,
) {
    let layout = chain.unwrap_or_else(|| {
        layout_if_chain(
            &expr_if_chain_bodies(then_block, else_branch),
            false,
            tokens,
            rewrites,
        )
    });
    let else_block = match else_branch {
        ElseExprBranch::Block(block) => Some(block),
        _ => None,
    };
    let keep_then_rule = match layout {
        ChainLayout::Braced => starts_with_brace(then_block, tokens),
        ChainLayout::Inline => false,
        ChainLayout::Kept => true,
    };
    if keep_then_rule {
        collect_redundant_then(then_block, else_block, tokens, rewrites);
    }
    rewrites.body_layout.body(tokens, span, then_block.span);
    match else_branch {
        ElseExprBranch::If(next) => {
            rewrites
                .body_layout
                .else_branch(tokens, span, next.span(), true)
        }
        ElseExprBranch::Block(block) => rewrites
            .body_layout
            .else_branch(tokens, span, block.span, false),
    }
    for clause in condition_clauses {
        collect_condition_clause_rewrites(clause, tokens, rewrites);
    }
    collect_block_rewrites(then_block, tokens, rewrites);
    match else_branch {
        ElseExprBranch::If(next) => match next.as_ref() {
            Expr::If {
                condition_clauses,
                then_block,
                else_branch,
                span,
            } => collect_if_expr_rewrites(
                condition_clauses,
                then_block,
                else_branch,
                *span,
                tokens,
                rewrites,
                Some(layout),
            ),
            other => collect_expr_rewrites(other, tokens, rewrites),
        },
        ElseExprBranch::Block(block) => collect_block_rewrites(block, tokens, rewrites),
    }
}

fn collect_expr_rewrites(expr: &Expr, tokens: &[Token], rewrites: &mut SourceRewrites<'_>) {
    match expr {
        Expr::Identifier { .. }
        | Expr::Placeholder { .. }
        | Expr::Integer { .. }
        | Expr::Float { .. }
        | Expr::Decimal { .. }
        | Expr::String { .. }
        | Expr::Bool { .. }
        | Expr::Break { .. }
        | Expr::Continue { .. } => {}
        Expr::Unit { span } => {
            // The Unit value is written `{}`; rewrite the former `()` spelling.
            if rewrites
                .source
                .get(span.start..span.end)
                .is_some_and(|text| text.starts_with('('))
            {
                rewrites.replace(span.start, span.end, "{}");
            }
        }
        Expr::TypeOf { ty, .. } => collect_type_rewrites(ty, tokens, rewrites),
        Expr::Spread { value, .. } | Expr::Try { value, .. } => {
            collect_expr_rewrites(value, tokens, rewrites)
        }
        Expr::ListLiteral { items, .. } | Expr::ExprList { items, .. } => {
            for item in items {
                collect_expr_rewrites(item, tokens, rewrites);
            }
        }
        Expr::Call { callee, args, .. } => {
            collect_expr_rewrites(callee, tokens, rewrites);
            for arg in args {
                if let Some(ty) = &arg.ty {
                    collect_type_rewrites(ty, tokens, rewrites);
                }
                collect_expr_rewrites(&arg.value, tokens, rewrites);
            }
        }
        Expr::ContextualNew { args, .. } => {
            for arg in args {
                if let Some(ty) = &arg.ty {
                    collect_type_rewrites(ty, tokens, rewrites);
                }
                collect_expr_rewrites(&arg.value, tokens, rewrites);
            }
        }
        Expr::Member { receiver, .. } => collect_expr_rewrites(receiver, tokens, rewrites),
        Expr::Index {
            receiver,
            index,
            explicit_type_args,
            ..
        } => {
            collect_expr_rewrites(receiver, tokens, rewrites);
            collect_expr_rewrites(index, tokens, rewrites);
            if let Some(args) = explicit_type_args {
                let previous = rewrites.speculative_type_argument;
                rewrites.speculative_type_argument |= !matches!(index.as_ref(), Expr::Unit { .. });
                for arg in args {
                    collect_type_rewrites(arg, tokens, rewrites);
                }
                rewrites.speculative_type_argument = previous;
            }
        }
        Expr::RecordLiteral { fields, values, .. } => {
            for field in fields {
                if let Some(ty) = &field.ty {
                    collect_type_rewrites(ty, tokens, rewrites);
                }
                collect_expr_rewrites(&field.value, tokens, rewrites);
            }
            for value in values {
                collect_expr_rewrites(value, tokens, rewrites);
            }
        }
        Expr::AnonymousObject {
            fields,
            methods,
            interfaces,
            ..
        } => {
            for interface in interfaces {
                collect_type_rewrites(interface, tokens, rewrites);
            }
            for field in fields {
                rewrites.bind_value_name(&field.name);
                if let Some(ty) = &field.ty {
                    collect_type_rewrites(ty, tokens, rewrites);
                }
                for annotation in &field.annotations {
                    collect_annotation_rewrites(annotation, tokens, rewrites);
                }
                if let Some(initializer) = &field.initializer {
                    collect_expr_rewrites(initializer, tokens, rewrites);
                }
            }
            for method in methods {
                collect_method_rewrites(method, tokens, rewrites);
            }
        }
        Expr::ExtractOr {
            value, fallback, ..
        } => {
            collect_expr_rewrites(value, tokens, rewrites);
            collect_expr_rewrites(fallback, tokens, rewrites);
        }
        Expr::Return { value, .. } => {
            if let Some(value) = value {
                collect_expr_rewrites(value, tokens, rewrites);
            }
        }
        Expr::Unary { expr, .. } | Expr::Group { inner: expr, .. } => {
            collect_expr_rewrites(expr, tokens, rewrites)
        }
        Expr::Binary { left, right, .. } => {
            collect_expr_rewrites(left, tokens, rewrites);
            collect_expr_rewrites(right, tokens, rewrites);
        }
        Expr::Is { left, target, .. } => {
            collect_expr_rewrites(left, tokens, rewrites);
            collect_type_rewrites(target, tokens, rewrites);
        }
        Expr::If {
            condition_clauses,
            then_block,
            else_branch,
            span,
        } => collect_if_expr_rewrites(
            condition_clauses,
            then_block,
            else_branch,
            *span,
            tokens,
            rewrites,
            None,
        ),
        Expr::Block { body, .. } => collect_block_rewrites(body, tokens, rewrites),
        Expr::Match { value, cases, .. } => {
            collect_expr_rewrites(value, tokens, rewrites);
            for case in cases {
                collect_match_case_rewrites(case, tokens, rewrites);
            }
        }
        Expr::ForYield {
            bindings,
            condition,
            yield_body,
            ..
        } => {
            if let Some(condition) = condition {
                collect_expr_rewrites(condition, tokens, rewrites);
            }
            for binding in bindings {
                collect_for_binding_rewrites(binding, tokens, rewrites);
            }
            collect_block_rewrites(yield_body, tokens, rewrites);
        }
        Expr::Lambda { params, body, .. } => {
            for param in params {
                rewrites.bind_value_name(&param.name);
                if let Some(ty) = &param.ty {
                    collect_type_rewrites(ty, tokens, rewrites);
                }
                if let Some(destructure) = &param.destructure {
                    for binding in &destructure.bindings {
                        rewrites.bind_value_name(&binding.name);
                        if let Some(ty) = &binding.ty {
                            collect_type_rewrites(ty, tokens, rewrites);
                        }
                    }
                }
            }
            match body {
                LambdaBody::Expr(expr) => collect_expr_rewrites(expr, tokens, rewrites),
                LambdaBody::Block(block) => collect_block_rewrites(block, tokens, rewrites),
            }
        }
    }
}

#[derive(Clone, Copy)]
struct SourceLine<'a> {
    start: usize,
    content: &'a str,
    ending: &'a str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DelimiterKind {
    Parenthesis,
    Bracket,
}

#[derive(Clone, Copy)]
struct OpenDelimiter {
    kind: DelimiterKind,
    opened_line: usize,
    suspended_by_brace_depth: Option<usize>,
    carries_continuation: bool,
}

/// `# FMT_SKIP` on its own line in the leading comment block, before any
/// code, turns formatting off for the whole file.
pub fn has_fmt_skip_header(source: &str) -> bool {
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "# FMT_SKIP" {
            return true;
        }
        if !trimmed.starts_with('#') {
            return false;
        }
    }
    false
}

fn format_valid_source(source: &str, tokens: &[Token], body_layout: &BodyLayout) -> String {
    let lines = source_lines(source);
    if lines.is_empty() {
        return String::new();
    }

    let mut tokens_by_line = vec![Vec::new(); lines.len()];
    let mut protected_lines = vec![false; lines.len()];
    for token in tokens {
        if matches!(token.kind, TokenKind::Newline | TokenKind::Eof) {
            continue;
        }

        let line_index = token.span.start_pos.line.saturating_sub(1);
        if let Some(line_tokens) = tokens_by_line.get_mut(line_index) {
            line_tokens.push(token);
        }

        if token.kind == TokenKind::String && token.span.end_pos.line > token.span.start_pos.line {
            let start = token.span.start_pos.line.saturating_sub(1);
            let end = token.span.end_pos.line.min(lines.len());
            for protected in &mut protected_lines[start..end] {
                *protected = true;
            }
        }
    }

    let final_newline = lines
        .iter()
        .find_map(|line| (!line.ending.is_empty()).then_some(line.ending))
        .unwrap_or("\n");
    let mut output = String::with_capacity(source.len() + INDENT.len());
    let mut brace_depth = 0usize;
    let mut brace_continuations = Vec::new();
    let mut delimiters = Vec::new();
    let mut continuation_pending = false;
    let mut structural_indents = HashMap::new();
    let mut anchors = HashMap::new();

    for (index, line) in lines.iter().enumerate() {
        let line_tokens = &tokens_by_line[index];

        if protected_lines[index] {
            let structural = structural_indent(brace_depth, &brace_continuations, &delimiters);
            output.push_str(line.content);
            output.push_str(line.ending);
            update_nesting(
                line_tokens,
                index,
                false,
                &mut brace_depth,
                &mut brace_continuations,
                &mut delimiters,
                &mut structural_indents,
            );
            body_layout.register_owners(
                line.start,
                line.start + line.content.len(),
                line.content
                    .len()
                    .saturating_sub(line.content.trim_start().len())
                    / INDENT.len(),
                structural,
                &structural_indents,
                &mut anchors,
            );
            continuation_pending = line_requests_continuation(line_tokens);
            continue;
        }

        let without_indent = line.content.trim_start_matches([' ', '\t']);
        let body = without_indent.trim_end_matches([' ', '\t']);
        if body.is_empty() {
            output.push_str(line.ending);
            continue;
        }
        let body_start = line.start + line.content.len() - without_indent.len();
        let body_end = body_start + body.len();
        let body = normalize_horizontal_spacing(source, body_start, body_end, line_tokens);

        let (line_brace_depth, line_delimiters) =
            nesting_after_leading_closers(line_tokens, brace_depth, &delimiters);
        let has_active_delimiter = line_delimiters.iter().any(|delimiter| {
            delimiter
                .suspended_by_brace_depth
                .is_none_or(|depth| brace_depth < depth)
        });
        let starts_continuation = line_tokens
            .first()
            .is_some_and(|token| starts_with_continuation(token.kind));
        let starts_with_closer = line_tokens.first().is_some_and(|token| {
            matches!(
                token.kind,
                TokenKind::RBrace | TokenKind::RParen | TokenKind::RBracket
            )
        });
        let continuation = has_active_delimiter
            || (!starts_with_closer && (continuation_pending || starts_continuation));
        let carries_delimiter_continuation = delimiters.iter().any(|delimiter| {
            delimiter.carries_continuation
                && delimiter
                    .suspended_by_brace_depth
                    .is_none_or(|depth| brace_depth < depth)
        });

        let carried_continuations = brace_continuations
            .iter()
            .filter(|carried| **carried)
            .count();
        let structural = line_brace_depth
            + carried_continuations
            + usize::from(carries_delimiter_continuation)
            + usize::from(has_active_delimiter);
        let default_indent = line_brace_depth
            + carried_continuations
            + usize::from(carries_delimiter_continuation)
            + usize::from(continuation);

        update_nesting(
            line_tokens,
            index,
            continuation,
            &mut brace_depth,
            &mut brace_continuations,
            &mut delimiters,
            &mut structural_indents,
        );
        body_layout.register_owners(
            line.start,
            line.start + line.content.len(),
            default_indent,
            structural,
            &structural_indents,
            &mut anchors,
        );
        let delta = body_layout
            .enclosing(body_start, Some(index + 1))
            .and_then(|guide| body_layout.delta(guide, &anchors, &structural_indents))
            .unwrap_or(0);
        let mut indent = (default_indent as isize + delta).max(0) as usize;
        // A bare `else` line aligns with its owning `if`; a `} else` line is
        // placed by the brace it closes.
        if let Some(first) = line_tokens.first()
            && first.kind == TokenKind::Keyword(Keyword::Else)
            && let Some(owner) = body_layout.else_owners.get(&first.span.start)
            && let Some(anchor) = anchors.get(owner)
        {
            indent = anchor.indent;
        }
        for _ in 0..indent {
            output.push_str(INDENT);
        }
        output.push_str(&body);
        output.push_str(line.ending);
        if !line_tokens.is_empty() {
            continuation_pending = line_requests_continuation(line_tokens);
        }
    }

    if !output.is_empty() && !output.ends_with(['\n', '\r']) {
        output.push_str(final_newline);
    }
    output
}

fn source_lines(source: &str) -> Vec<SourceLine<'_>> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (newline, _) in source.match_indices('\n') {
        let (content_end, ending_start) =
            if newline > start && source.as_bytes()[newline - 1] == b'\r' {
                (newline - 1, newline - 1)
            } else {
                (newline, newline)
            };
        lines.push(SourceLine {
            start,
            content: &source[start..content_end],
            ending: &source[ending_start..=newline],
        });
        start = newline + 1;
    }
    if start < source.len() {
        lines.push(SourceLine {
            start,
            content: &source[start..],
            ending: "",
        });
    }
    lines
}

fn normalize_horizontal_spacing(
    source: &str,
    start: usize,
    end: usize,
    tokens: &[&Token],
) -> String {
    let mut output = String::with_capacity(end.saturating_sub(start));
    let mut cursor = start;
    let mut previous_token = None;

    for (index, token) in tokens.iter().enumerate() {
        if token.span.start < start || token.span.end > end {
            continue;
        }

        let gap = &source[cursor..token.span.start];
        if gap.chars().all(|ch| matches!(ch, ' ' | '\t')) {
            if should_write_horizontal_space(previous_token, token, tokens, index, !gap.is_empty())
            {
                output.push(' ');
            }
        } else {
            output.push_str(gap);
        }
        output.push_str(&source[token.span.start..token.span.end]);
        cursor = token.span.end;
        previous_token = Some(*token);
    }

    output.push_str(&source[cursor..end]);
    output
}

fn should_write_horizontal_space(
    previous: Option<&Token>,
    current: &Token,
    tokens: &[&Token],
    current_index: usize,
    had_space: bool,
) -> bool {
    let Some(previous) = previous else {
        return false;
    };

    if tokens
        .first()
        .is_some_and(|token| token.kind == TokenKind::Keyword(Keyword::Use))
        && (previous.kind == TokenKind::Slash || current.kind == TokenKind::Slash)
    {
        return false;
    }
    if is_selective_import_line(tokens)
        && (previous.kind == TokenKind::LBrace || current.kind == TokenKind::RBrace)
    {
        return false;
    }

    if matches!(
        current.kind,
        TokenKind::RParen
            | TokenKind::RBracket
            | TokenKind::Comma
            | TokenKind::Dot
            | TokenKind::Colon
    ) || matches!(
        previous.kind,
        TokenKind::LParen | TokenKind::LBracket | TokenKind::Dot | TokenKind::Caret
    ) {
        return false;
    }

    if current.kind == TokenKind::LParen && previous.kind == TokenKind::Keyword(Keyword::Fn) {
        return false;
    }

    if current.kind == TokenKind::LParen && can_end_callee(previous.kind) {
        return had_space && is_declaration_grouped_type_start(tokens, current_index);
    }

    if current.kind == TokenKind::LBracket {
        return had_space && !is_declaration_generic_clause(tokens, current_index);
    }

    had_space || requires_horizontal_space(previous.kind, current.kind)
}

/// `fn id [T]`, `class Box [T]` and `same [when L = R] -> L` are generic
/// clauses written with a space; the touching form is canonical. A field's
/// bracketed type (`values [Int] = []`) keeps its space: no declaration
/// keyword precedes the name and no return arrow follows the bracket.
fn is_declaration_generic_clause(tokens: &[&Token], lbracket_index: usize) -> bool {
    if lbracket_index < 1 || tokens[lbracket_index - 1].kind != TokenKind::Identifier {
        return false;
    }
    if lbracket_index >= 2
        && matches!(
            tokens[lbracket_index - 2].kind,
            TokenKind::Keyword(
                Keyword::Fn
                    | Keyword::Class
                    | Keyword::Shape
                    | Keyword::Interface
                    | Keyword::Mixin
                    | Keyword::Object
                    | Keyword::Type
                    | Keyword::Ext
            )
        )
    {
        return true;
    }
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(lbracket_index) {
        match token.kind {
            TokenKind::LBracket => depth += 1,
            TokenKind::RBracket => {
                depth -= 1;
                if depth == 0 {
                    return tokens
                        .get(index + 1)
                        .is_some_and(|next| next.kind == TokenKind::Arrow);
                }
            }
            _ => {}
        }
    }
    false
}

fn is_selective_import_line(tokens: &[&Token]) -> bool {
    tokens
        .first()
        .is_some_and(|token| token.kind == TokenKind::Keyword(Keyword::Use))
        && tokens
            .windows(2)
            .any(|pair| pair[0].kind == TokenKind::Slash && pair[1].kind == TokenKind::LBrace)
}

fn requires_horizontal_space(previous: TokenKind, current: TokenKind) -> bool {
    matches!(previous, TokenKind::LBrace) && current != TokenKind::RBrace
        || matches!(current, TokenKind::LBrace) && previous != TokenKind::LBrace
        || matches!(current, TokenKind::RBrace) && previous != TokenKind::LBrace
        || matches!(previous, TokenKind::Comma | TokenKind::Colon)
        || horizontal_operator(previous)
        || horizontal_operator(current)
}

fn horizontal_operator(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Eq
            | TokenKind::FatArrow
            | TokenKind::LeftArrow
            | TokenKind::Arrow
            | TokenKind::QuestionQuestion
            | TokenKind::ColonAssign
            | TokenKind::EqEq
            | TokenKind::NotEq
            | TokenKind::Less
            | TokenKind::LessEq
            | TokenKind::Greater
            | TokenKind::GreaterEq
            | TokenKind::PlusEq
            | TokenKind::MinusEq
            | TokenKind::StarEq
            | TokenKind::SlashEq
            | TokenKind::PercentEq
            | TokenKind::AndAnd
            | TokenKind::OrOr
            | TokenKind::Pipe
    )
}

fn can_end_callee(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Identifier | TokenKind::RParen | TokenKind::RBracket | TokenKind::Bang
    )
}

/// `name (fn(Int) Str)?` in a binding, field, or parameter declaration opens a
/// grouped type, not a call; the parser tells them apart by the space, so the
/// formatter keeps it.
fn is_declaration_grouped_type_start(tokens: &[&Token], lparen_index: usize) -> bool {
    lparen_index >= 1
        && tokens[lparen_index - 1].kind == TokenKind::Identifier
        && (lparen_index == 1
            || matches!(
                tokens[lparen_index - 2].kind,
                TokenKind::LBrace
                    | TokenKind::LParen
                    | TokenKind::Comma
                    | TokenKind::Keyword(Keyword::Var)
                    | TokenKind::Keyword(Keyword::Private)
                    | TokenKind::Keyword(Keyword::Internal)
                    | TokenKind::Keyword(Keyword::Public)
            ))
}

fn nesting_after_leading_closers(
    tokens: &[&Token],
    mut braces: usize,
    delimiters: &[OpenDelimiter],
) -> (usize, Vec<OpenDelimiter>) {
    let mut delimiters = delimiters.to_vec();
    for token in tokens {
        match token.kind {
            TokenKind::RBrace => braces = braces.saturating_sub(1),
            TokenKind::RParen => pop_delimiter(&mut delimiters, DelimiterKind::Parenthesis),
            TokenKind::RBracket => pop_delimiter(&mut delimiters, DelimiterKind::Bracket),
            _ => break,
        }
    }
    (braces, delimiters)
}

fn update_nesting(
    tokens: &[&Token],
    line: usize,
    carry_continuation: bool,
    braces: &mut usize,
    brace_continuations: &mut Vec<bool>,
    delimiters: &mut Vec<OpenDelimiter>,
    structural_indents: &mut HashMap<usize, usize>,
) {
    let mut carry_continuation = carry_continuation;
    for (index, token) in tokens.iter().enumerate() {
        structural_indents.insert(
            token.span.start,
            structural_indent(*braces, brace_continuations, delimiters),
        );
        match token.kind {
            TokenKind::LBrace => {
                let closes_on_line = matching_brace_closes_on_line(tokens, index);
                *braces += 1;
                brace_continuations.push(carry_continuation && !closes_on_line);
                if !closes_on_line {
                    carry_continuation = false;
                    for delimiter in delimiters.iter_mut().rev() {
                        if delimiter.opened_line != line {
                            break;
                        }
                        delimiter.suspended_by_brace_depth.get_or_insert(*braces);
                    }
                }
            }
            TokenKind::RBrace => {
                *braces = braces.saturating_sub(1);
                // A brace opened later on this line, as in `} else {`, stays
                // inside the continuation the closed brace carried.
                if brace_continuations.pop() == Some(true) {
                    carry_continuation = true;
                }
            }
            TokenKind::LParen => delimiters.push(OpenDelimiter {
                kind: DelimiterKind::Parenthesis,
                opened_line: line,
                suspended_by_brace_depth: None,
                carries_continuation: carry_continuation,
            }),
            TokenKind::RParen => pop_delimiter(delimiters, DelimiterKind::Parenthesis),
            TokenKind::LBracket => delimiters.push(OpenDelimiter {
                kind: DelimiterKind::Bracket,
                opened_line: line,
                suspended_by_brace_depth: None,
                carries_continuation: carry_continuation,
            }),
            TokenKind::RBracket => pop_delimiter(delimiters, DelimiterKind::Bracket),
            _ => {}
        }
    }
}

fn structural_indent(
    braces: usize,
    brace_continuations: &[bool],
    delimiters: &[OpenDelimiter],
) -> usize {
    let active = |delimiter: &&OpenDelimiter| {
        delimiter
            .suspended_by_brace_depth
            .is_none_or(|depth| braces < depth)
    };
    braces
        + brace_continuations
            .iter()
            .filter(|carried| **carried)
            .count()
        + usize::from(delimiters.iter().filter(active).next().is_some())
        + usize::from(
            delimiters
                .iter()
                .filter(active)
                .any(|delimiter| delimiter.carries_continuation),
        )
}

fn matching_brace_closes_on_line(tokens: &[&Token], opening: usize) -> bool {
    let mut depth = 0usize;
    for token in &tokens[opening..] {
        match token.kind {
            TokenKind::LBrace => depth += 1,
            TokenKind::RBrace => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn pop_delimiter(delimiters: &mut Vec<OpenDelimiter>, kind: DelimiterKind) {
    if delimiters
        .last()
        .is_some_and(|delimiter| delimiter.kind == kind)
    {
        delimiters.pop();
    }
}

fn line_requests_continuation(tokens: &[&Token]) -> bool {
    let Some(last) = tokens.last() else {
        return false;
    };
    if tokens
        .first()
        .is_some_and(|token| token.kind == TokenKind::Keyword(crate::Keyword::Use))
        && last.kind == TokenKind::Star
    {
        return false;
    }
    ends_with_continuation(last.kind) && !ends_with_braced_lambda_head(tokens)
}

fn ends_with_braced_lambda_head(tokens: &[&Token]) -> bool {
    if !tokens
        .last()
        .is_some_and(|token| token.kind == TokenKind::FatArrow)
    {
        return false;
    }
    let Some(brace) = tokens
        .iter()
        .rposition(|token| token.kind == TokenKind::LBrace)
    else {
        return false;
    };
    !tokens[brace + 1..]
        .iter()
        .any(|token| token.kind == TokenKind::Keyword(crate::Keyword::Case))
}

fn starts_with_continuation(kind: TokenKind) -> bool {
    matches!(kind, TokenKind::Dot | TokenKind::Pipe)
}

fn ends_with_continuation(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Dot
            | TokenKind::Colon
            | TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Percent
            | TokenKind::Eq
            | TokenKind::FatArrow
            | TokenKind::LeftArrow
            | TokenKind::Arrow
            | TokenKind::QuestionQuestion
            | TokenKind::ColonAssign
            | TokenKind::EqEq
            | TokenKind::NotEq
            | TokenKind::Less
            | TokenKind::LessEq
            | TokenKind::Greater
            | TokenKind::GreaterEq
            | TokenKind::PlusEq
            | TokenKind::MinusEq
            | TokenKind::StarEq
            | TokenKind::SlashEq
            | TokenKind::PercentEq
            | TokenKind::AndAnd
            | TokenKind::OrOr
            | TokenKind::Pipe
            | TokenKind::Keyword(crate::Keyword::As)
            | TokenKind::Keyword(crate::Keyword::Is)
            | TokenKind::Keyword(crate::Keyword::When)
            | TokenKind::Keyword(crate::Keyword::With)
            | TokenKind::Keyword(crate::Keyword::Yield)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(text: &str) -> FormatResult {
        format_source(&SourceFile::new("test.lum", text))
    }

    fn assert_formatted(source: &str, expected: &str) {
        let result = format(source);
        assert!(!result.has_errors(), "{:#?}", result.diagnostics);
        assert_eq!(result.text, expected);
        let file = SourceFile::new("formatted.lum", result.text.clone());
        let lexed = lex(&file);
        assert!(!lexed.has_errors(), "{:#?}", lexed.diagnostics);
        let parsed = parse_program(&lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
        let second = format(&result.text);
        assert!(!second.has_errors(), "{:#?}", second.diagnostics);
        assert_eq!(second.text, result.text);
    }

    fn run(source: &str) -> String {
        let file = SourceFile::new("test.lum", source);
        let lexed = lex(&file);
        assert!(!lexed.has_errors(), "{:#?}", lexed.diagnostics);
        let parsed = parse_program(&lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
        let program = parsed.program.unwrap();
        let checked = crate::check_program(&program);
        assert!(checked.diagnostics.is_empty(), "{:#?}", checked.diagnostics);
        let lowered = crate::lower_program(&program);
        assert!(lowered.diagnostics.is_empty(), "{:#?}", lowered.diagnostics);
        let result = crate::run_program(&lowered.program.unwrap());
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        result.output
    }

    #[test]
    fn strips_unit_and_empty_parameter_lists_from_declarations_and_function_types() {
        let source = "fn add(left Int, right Int) -> Int = left + right\nfn zero -> Str = \"zero\"\nfn run -> Unit { println(\"run\") }\nfn run2 -> Unit { println(\"run2\") }\nfn callback -> fn() -> Str = { => \"cb\" }\nfn callback2 -> fn -> Str = { => \"cb2\" }\nfn callback3 -> fn() -> Str = { => \"cb3\" }\nclass Box {\n    value Int\n    doubled -> Int = value * 2\n    fn describe(prefix Str) -> Str = prefix\n}\ninterface Worker {\n    fn start\n    fn status -> Str\n}\nfn main {\n    mapper fn(Int) -> Int = x => x + 1\n    thunks [fn -> Int] = [{ => 1 }]\n    optional (fn(Int) -> Str)? = None\n}\n";
        let expected = "fn add(left Int, right Int) -> Int = left + right\nfn zero -> Str = \"zero\"\nfn run { println(\"run\") }\nfn run2 { println(\"run2\") }\nfn callback -> fn -> Str = { => \"cb\" }\nfn callback2 -> fn -> Str = { => \"cb2\" }\nfn callback3 -> fn -> Str = { => \"cb3\" }\nclass Box {\n    value Int\n    doubled -> Int = value * 2\n    fn describe(prefix Str) -> Str = prefix\n}\ninterface Worker {\n    fn start\n    fn status -> Str\n}\nfn main {\n    mapper fn(Int) -> Int = x => x + 1\n    thunks [fn -> Int] = [{ => 1 }]\n    optional (fn(Int) -> Str)? = None\n}\n";
        assert_formatted(source, expected);
        assert_formatted(expected, expected);
    }

    #[test]
    fn normalizes_empty_parameter_lists_on_declarations() {
        assert_formatted(
            "fn status() -> Str = \"ok\"\nfn empty[T]() -> [T] = []\nfn run() {\nprintln(status())\n}\nclass Vec {\nx Int\nfn -() -> Vec = Vec(-this.x)\nfn label() -> Str = \"vec\"\nfn make[T]() -> [T] = []\nsize -> Int = 1\n}\ninterface Labeled {\nfn label() -> Str\n}\n",
            "fn status -> Str = \"ok\"\nfn empty[T] -> [T] = []\nfn run {\n    println(status())\n}\nclass Vec {\n    x Int\n    fn -() -> Vec = Vec(-this.x)\n    fn label -> Str = \"vec\"\n    fn make[T] -> [T] = []\n    size -> Int = 1\n}\ninterface Labeled {\n    fn label -> Str\n}\n",
        );
    }

    #[test]
    fn removes_whitespace_before_declaration_generic_clauses() {
        assert_formatted(
            "fn id [T](value T) -> T = value\nclass Box [L, R] {\nleft L\nvalues [Int] = []\nfn pick [U](value U) -> U = value\nsame [when L = R] -> L = left\n}\ntype Twin [T] = Pair[T, T]\n",
            "fn id[T](value T) -> T = value\nclass Box[L, R] {\n    left L\n    values [Int] = []\n    fn pick[U](value U) -> U = value\n    same[when L = R] -> L = left\n}\ntype Twin[T] = Pair[T, T]\n",
        );
    }

    #[test]
    fn normalizes_empty_parameter_lists_on_function_types() {
        assert_formatted(
            "fn invoke(work fn() -> Int) -> Int = work()\ninterface Factory {\nfn create() -> fn() -> Str\n}\nfn main {\nwork fn() -> Int = { => 1 }\ncallbacks [fn() -> Int] = [work]\ntight fn() -> Str = { => \"x\" }\nnested fn() -> fn() -> Int = { => work }\n}\n",
            "fn invoke(work fn -> Int) -> Int = work()\ninterface Factory {\n    fn create -> fn -> Str\n}\nfn main {\n    work fn -> Int = { => 1 }\n    callbacks [fn -> Int] = [work]\n    tight fn -> Str = { => \"x\" }\n    nested fn -> fn -> Int = { => work }\n}\n",
        );
    }

    #[test]
    fn canonicalizes_option_type_annotations() {
        assert_formatted(
            "type MaybeId = Option[Int]\nshape Envelope {\nvalue Option[Str]\noptionalValue -> Option[Str] = value\nfn echo(input Option[Int]) -> Option[Int] = input\n}\nfn keep[T](value T) -> T = value\nfn main {\nvalues [Option[Int]] = [None]\nlocal Option[Int] = keep[Option[Int]](values[0])\nreader fn(Option[Int]) -> Option[Str] =\n(item Option[Int]) => None\nprintln(typeOf[Option[Int]])\n}\n",
            "type MaybeId = Int?\nshape Envelope {\n    value Str?\n    optionalValue -> Str? = value\n    fn echo(input Int?) -> Int? = input\n}\nfn keep[T](value T) -> T = value\nfn main {\n    values [Int?] = [None]\n    local Int? = keep[Int?](values[0])\n    reader fn(Int?) -> Str? =\n        (item Int?) => None\n    println(typeOf[Int?])\n}\n",
        );
    }

    #[test]
    fn canonicalizes_simple_extraction_bindings_to_extract_or() {
        assert_formatted(
            "fn parse(minutesText Str) -> Int? {\nlet minutes <- Int.parse(minutesText) else return None\nSome(minutes)\n}\nfn fallback(value Int?) -> Int {\nlet item <- value else 42\nitem\n}\nfn main {\nfor value <- [Some(1), None] {\nlet item <- value else continue\nlet next <- value else break\nprintln(item, next)\n}\n}\n",
            "fn parse(minutesText Str) -> Int? {\n    minutes = Int.parse(minutesText) ?? return None\n    Some(minutes)\n}\nfn fallback(value Int?) -> Int {\n    item = value ?? 42\n    item\n}\nfn main {\n    for value <- [Some(1), None] {\n        item = value ?? continue\n        next = value ?? break\n        println(item, next)\n    }\n}\n",
        );
    }

    #[test]
    fn extraction_rewrites_preserve_comments_and_fallback_blocks() {
        assert_formatted(
            "fn parse(text Str) -> Int? {\nlet minutes <-\nInt.parse(text) # source comment\n# fallback comment\nelse return None # exit comment\nlet next <- Int.parse(text) else {\nprintln(\"missing\")\nreturn None\n}\nSome(minutes + next)\n}\n",
            "fn parse(text Str) -> Int? {\n    minutes =\n        Int.parse(text) ?? # source comment\n        # fallback comment\n        return None # exit comment\n    next = Int.parse(text) ?? {\n        println(\"missing\")\n        return None\n    }\n    Some(minutes + next)\n}\n",
        );
    }

    #[test]
    fn extraction_rewrites_keep_the_complete_source_expression() {
        assert_formatted(
            "fn nested(left Option[Int?], right Int?, ready Bool) -> Int {\nlet first <- left ?? right else return -1\nlet second <- if ready { right } else right else 2\nlet third <- for value <- right yield value + 1 else 3\nfirst + second + third\n}\n",
            "fn nested(left Option[Int?], right Int?, ready Bool) -> Int {\n    first = (left ?? right) ?? return -1\n    second = (if ready then right else right) ?? 2\n    third = (for value <- right yield value + 1) ?? 3\n    first + second + third\n}\n",
        );
    }

    #[test]
    fn keeps_destructuring_typed_and_grouped_extractions_as_patterns() {
        assert_formatted(
            "type Twin = Pair[Int, Int]\nfn patterns(value Int?, pair Twin?, left Int?, right Int?) {\nlet item Int <- value else return\nlet Some { value as item } = left else return\nlet (a, b) <- pair else return\nlet _ <- left else return\nlet {\nx <- left\ny <- right\n} else return\n}\n",
            "type Twin = Pair[Int, Int]\nfn patterns(value Int?, pair Twin?, left Int?, right Int?) {\n    let item Int <- value else return\n    let Some { value as item } = left else return\n    let (a, b) <- pair else return\n    let _ <- left else return\n    let {\n        x <- left\n        y <- right\n    } else return\n}\n",
        );
    }

    #[test]
    fn rejects_parenthesized_unpacking_without_overwriting_source() {
        let source = "fn run(result Result[Int, Str]) {\nlet Ok(value) = result else return\nprintln(value)\n}\n";
        let result = format(source);
        assert_eq!(result.text, source);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "parenthesized_pattern")
        );
        assert_formatted(
            "fn run(result Result[Int, Str]) {\nlet Ok { value } = result else return\nprintln(value)\n}\n",
            "fn run(result Result[Int, Str]) {\n    let Ok { value } = result else return\n    println(value)\n}\n",
        );
    }

    #[test]
    fn extraction_rewrites_preserve_runtime_behavior() {
        let source = r#"
fn early(value Int?) -> Int {
    let item <- value else return -1
    item
}
fn resultValue(value Result[Int, Str]) -> Int {
    let item <- value else 42
    item
}
fn eitherValue(value Either[Str, Int]) -> Int {
    let item <- value else 0
    item
}
fn nested(left Option[Int?], right Int?) -> Int {
    let item <- left ?? right else return -1
    item
}
fn conditional(ready Bool, left Int?, right Int?) -> Int {
    let item <- if ready { left } else right else 7
    item
}
fn yielded(value Int?) -> Int {
    let item <- value.map(number => number + 1) else 0
    item
}
fn loops(values [Int?]) -> Int {
    var total = 0
    for value <- values {
        let item <- value else continue
        total += item
    }
    for value <- values {
        let item <- value else break
        total += item
    }
    total
}
fn main {
    println(
        early(None), early(Some(5)), resultValue(Err("missing")),
        eitherValue(Right(3)), nested(Some(None), Some(9)),
        conditional(true, None, Some(9)), yielded(Some(2)),
        loops([Some(1), None, Some(3)])
    )
}
"#;
        let formatted = format(source);
        assert!(!formatted.has_errors(), "{:#?}", formatted.diagnostics);
        let expected = "-1 5 42 3 -1 7 3 5\n";
        assert_eq!(run(source), expected);
        assert_eq!(run(&formatted.text), expected);
    }

    #[test]
    fn optional_shorthand_preserves_type_grouping_and_nesting() {
        for (source, expected) in [
            ("Option[fn(Int) -> Str]", "(fn(Int) -> Str)?"),
            (
                "Option[fn(Option[Int]) -> Option[Str]]",
                "(fn(Int?) -> Str?)?",
            ),
            ("Option[(fn() -> Int)]", "(fn -> Int)?"),
            ("Option[Int | Str]", "(Int | Str)?"),
            ("Option[(Int | Str)]", "(Int | Str)?"),
            (
                "Option[Pair[Option[Int], Option[Str]]]",
                "Pair[Int?, Str?]?",
            ),
            ("Option[[Option[Int]]]", "[Int?]?"),
            ("Option[{ value Option[Int] }]", "{ value Int? }?"),
            ("Option[Option[Int]]", "Option[Int?]"),
            ("Option[Option[Option[Int]]]", "Option[Option[Int?]]"),
            ("Option[Int]?", "Option[Int]?"),
            ("Option[Int?]", "Option[Int?]"),
            ("Option[Unit]", "Unit?"),
            ("Option[Int,]", "Int?"),
            ("models.Option[Int]", "models.Option[Int]"),
        ] {
            assert_formatted(
                &format!("type Value = {source}"),
                &format!("type Value = {expected}\n"),
            );
        }
    }

    #[test]
    fn optional_shorthand_preserves_comments_and_literal_text() {
        assert_formatted(
            "# Option[Int] stays in this comment\ntype Multiline = Option[\nInt,\n]\ntype Commented = Option[\n# payload comment\nInt,\n]\nfn text -> Str = \"Option[Int]\"\n",
            "# Option[Int] stays in this comment\ntype Multiline = Int?\ntype Commented = Option[\n    # payload comment\n    Int,\n]\nfn text -> Str = \"Option[Int]\"\n",
        );
    }

    #[test]
    fn optional_shorthand_does_not_rewrite_value_indexing() {
        assert_formatted(
            "fn main {\nOption = [0]\nInt = 0\nhandlers = [() => 5]\nvalue Option[Str] = None\nprintln(handlers[Option[Int]]())\n}\n",
            "fn main {\n    Option = [0]\n    Int = 0\n    handlers = [() => 5]\n    value Str? = None\n    println(handlers[Option[Int]]())\n}\n",
        );
    }

    #[test]
    fn formats_blocks_continuations_and_trailing_whitespace() {
        let result = format(
            "fn main -> Unit {\nprintln(\"start\")  \nvalue = 1 +\n2\nif true {\nprintln(value)\n}\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn main {\n    println(\"start\")\n    value = 1 +\n        2\n    if true {\n        println(value)\n    }\n}\n"
        );
    }

    #[test]
    fn canonicalizes_spaces_before_callable_parameter_lists() {
        let result = format(
            "fn calculate (input Int) -> Int = input\nfn identity[T] (input T) -> T = input\nclass Calculator {\nfn calculate (input Int) -> Int = input\nfn convert[T] () -> T = panic(\"missing\")\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn calculate(input Int) -> Int = input\nfn identity[T](input T) -> T = input\nclass Calculator {\n    fn calculate(input Int) -> Int = input\n    fn convert[T] -> T = panic(\"missing\")\n}\n"
        );
    }

    #[test]
    fn diagnoses_renamed_def_without_overwriting_source() {
        let source = "def main() {}\n";
        let result = format(source);
        assert_eq!(result.text, source);
        assert_eq!(result.diagnostics.len(), 1);
        assert_eq!(result.diagnostics[0].code, "renamed_def_keyword");
        assert_eq!(result.diagnostics[0].message, "def was renamed to fn");
    }

    #[test]
    fn formats_fn_declarations_and_function_types() {
        assert_formatted(
            "interface Worker {\nfn start\nfn status -> Str\nfn callback -> fn () -> Str\n}\nfn normalize (value Str) -> Str=value.trim()\nfn main {\ncallback fn (Str) -> Str=normalize\n}\n",
            "interface Worker {\n    fn start\n    fn status -> Str\n    fn callback -> fn -> Str\n}\nfn normalize(value Str) -> Str = value.trim()\nfn main {\n    callback fn(Str) -> Str = normalize\n}\n",
        );
    }

    #[test]
    fn indentation_does_not_extend_an_unbraced_lambda() {
        let result = format(
            "fn main -> Unit {\nmapper fn(Int) -> Int = value =>\n        value + 1\n        next = 2\nprintln(mapper(next))\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn main {\n    mapper fn(Int) -> Int = value =>\n        value + 1\n    next = 2\n    println(mapper(next))\n}\n"
        );
    }

    #[test]
    fn preserves_multiline_string_contents() {
        let result = format(
            "fn main -> Unit {\n    text = \"\"\"first\n  second   \nthird\"\"\"\nprintln(text)\n}",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn main {\n    text = \"\"\"first\n  second   \nthird\"\"\"\n    println(text)\n}\n"
        );
    }

    #[test]
    fn aligns_comma_separated_entries_and_closing_delimiters() {
        let result =
            format("fn main -> Unit {\nvalues = [\n1,\n2\n]\npoint = {\nx: 1,\ny: 2\n}\n}\n");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn main {\n    values = [\n        1,\n        2\n    ]\n    point = {\n        x: 1,\n        y: 2\n    }\n}\n"
        );
    }

    #[test]
    fn preserves_trailing_commas_in_multiline_lists() {
        let result = format(
            "fn combine(\nleft Int,\nright Int,\n) -> Int {\npair = Pair(\nleft,\nright,\n)\npair[0] + pair[1]\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn combine(\n    left Int,\n    right Int,\n) -> Int {\n    pair = Pair(\n        left,\n        right,\n    )\n    pair[0] + pair[1]\n}\n"
        );
    }

    #[test]
    fn normalizes_map_type_colon_spacing() {
        let result =
            format("fn main -> Unit {\nspaced [Str : Int] = []\ncompact [Str:Int] = []\n}\n");
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn main {\n    spaced [Str: Int] = []\n    compact [Str: Int] = []\n}\n"
        );
    }

    #[test]
    fn formats_mixin_adoption_and_generic_type_arguments() {
        let source = "private mixin Parts[T] {\nfn keep(value Option[T]) -> Option[T] = value\n}\nclass Box {\nmix Parts[Option[Int]]\n}\n";
        let result = format(source);
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(result.text.contains("mixin Parts[T]"));
        assert!(!result.text.contains("private mixin"));
        assert!(result.text.contains("    mix Parts[Int?]"));
        assert_eq!(format(&result.text).text, result.text);
    }

    #[test]
    fn formats_mixin_aliases_without_import_spacing() {
        let source = "class Owner {\nmix First[Option[Int]]( 1 ) as first\nmix Second {value:2} as second\nfn process(value Str) -> Str = second.process(first.process(value))\n}\n";
        let result = format(source);
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert!(
            result.text.contains("    mix First[Int?](1) as first"),
            "{}",
            result.text
        );
        assert!(
            result
                .text
                .contains("    mix Second { value: 2 } as second"),
            "{}",
            result.text
        );
    }

    #[test]
    fn formats_direct_declaration_construction() {
        assert_formatted(
            "class User {name Str}\nfn main(){\nuser User={name:\"Ada\"}\n}\n",
            "class User { name Str }\nfn main {\n    user User = { name: \"Ada\" }\n}\n",
        );
    }

    #[test]
    fn formats_mixin_constructor_arguments() {
        assert_formatted(
            "class Owner {\nmix Parts(1,2)\nmix Named {value:calculate( 3 )}\nmix Generic[Option[Int]](None)\n}\n",
            "class Owner {\n    mix Parts(1, 2)\n    mix Named { value: calculate(3) }\n    mix Generic[Int?](None)\n}\n",
        );
    }

    #[test]
    fn formats_generic_transparent_aliases() {
        assert_formatted(
            "type Lookup[K with Hashed[K],V]=Map[K,Option[V]]\ntype Transform[A,B]=fn(A) -> Option[B]\n",
            "type Lookup[K with Hashed[K], V] = Map[K, V?]\ntype Transform[A, B] = fn(A) -> B?\n",
        );
    }

    #[test]
    fn preserves_interleaved_named_argument_and_shape_spread_order() {
        assert_formatted(
            "fn main {\nreport(\"ready\",...options(),error:mark(5),...more())\nreport(\n\"ready\",\n...options(),\nerror:mark(5),\n...more(),\namount:mark(11)\n)\n}\n",
            "fn main {\n    report(\"ready\", ...options(), error: mark(5), ...more())\n    report(\n        \"ready\",\n        ...options(),\n        error: mark(5),\n        ...more(),\n        amount: mark(11)\n    )\n}\n",
        );
    }

    #[test]
    fn formats_zero_argument_braced_lambdas() {
        let result = format(
            "fn invoke(work fn() -> Int) -> Int = work()\nfn main {\nwork fn() -> Int={=>\nfirst=1\nfirst + 2\n}\ninvoke {=>\nwork()\n}\ninvoke({=>4})\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn invoke(work fn -> Int) -> Int = work()\nfn main {\n    work fn -> Int = { =>\n        first = 1\n        first + 2\n    }\n    invoke { =>\n        work()\n    }\n    invoke({ => 4 })\n}\n"
        );
        assert_eq!(format(&result.text).text, result.text);
    }

    #[test]
    fn formats_nested_trailing_lambdas_inside_calls() {
        let result = format(
            "class Aggregator {\nprivate fn get_rollup(key Str, range IntRange?) -> Rollup? = {\nfn notInRange(record Record) = {\nlet r <- range else return false\nrecord.timestamp < r.start || record.timestamp >= r.end\n}\nmaybeRollup = rollupMap[key].map { records =>\nrecords.fold(Rollup(0, 0), (acc, record) => {\nif record.void || notInRange(record) {\nreturn acc\n}\nRollup {\ntotal: record.amount + acc.total\ncount: acc.count + 1\n}\n})\n}\nif let rollup <- maybeRollup && rollup.count == 0 {\nreturn None\n}\nreturn maybeRollup\n}\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "class Aggregator {\n    private fn get_rollup(key Str, range IntRange?) -> Rollup? {\n        fn notInRange(record Record) {\n            r = range ?? return false\n            record.timestamp < r.start || record.timestamp >= r.end\n        }\n        maybeRollup = rollupMap[key].map { records =>\n            records.fold(Rollup(0, 0), (acc, record) => {\n                if record.void || notInRange(record) {\n                    return acc\n                }\n                Rollup {\n                    total: record.amount + acc.total\n                    count: acc.count + 1\n                }\n            })\n        }\n        if let rollup <- maybeRollup && rollup.count == 0 {\n            return None\n        }\n        return maybeRollup\n    }\n}\n"
        );
    }

    #[test]
    fn formats_braced_lambda_arguments_without_extra_call_indentation() {
        let result = format(
            "class Aggregator {\nfn all_rollups(range IntRange? = None) -> [Str] {\nrollups = this.rollups(range)\nrollups.sort((x, y) => {\nxRollup = x[1]\nyRollup = y[1]\nif xRollup.total == yRollup.total {\nreturn x[0].compareTo(y[0])\n}\nreturn yRollup.total.compareTo(xRollup.total)\n})\nrollups.map(x => \"${x[0]}(${x[1].count},${x[1].total})\")\n}\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "class Aggregator {\n    fn all_rollups(range IntRange? = None) -> [Str] {\n        rollups = this.rollups(range)\n        rollups.sort((x, y) => {\n            xRollup = x[1]\n            yRollup = y[1]\n            if xRollup.total == yRollup.total {\n                return x[0].compareTo(y[0])\n            }\n            return yRollup.total.compareTo(xRollup.total)\n        })\n        rollups.map(x => \"${x[0]}(${x[1].count},${x[1].total})\")\n    }\n}\n"
        );
    }

    #[test]
    fn carries_expression_continuation_through_a_trailing_lambda() {
        let result = format(
            "fn readString(path Str) -> Result[Str, Str] =\nFile.readText(path).mapError { err =>\nfileErrorMessage(err)\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn readString(path Str) -> Result[Str, Str] =\n    File.readText(path).mapError { err =>\n        fileErrorMessage(err)\n    }\n"
        );
    }

    #[test]
    fn formats_import_wildcards_multiline_calls_and_nested_for() {
        let result = format(
            "use Models/*\nuse runtime/EventRuntime\n\nprivate fn category(value Str?) -> Bool =\nEventRuntime.containsRegex(\nvalue ?? \"\",\nraw\"(?i)crypto\"\n)\n\nfn pairs(left [Int], right [Int]) -> Unit {\nfor item <- left {\nfor other <- right {\nprintln(item, other)\n}\n}\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "use Models/*\nuse runtime/EventRuntime\n\nfn category(value Str?) -> Bool =\n    EventRuntime.containsRegex(\n        value ?? \"\",\n        raw\"(?i)crypto\"\n    )\n\nfn pairs(left [Int], right [Int]) {\n    for item <- left {\n        for other <- right {\n            println(item, other)\n        }\n    }\n}\n"
        );
    }

    #[test]
    fn removes_only_visibility_modifiers_that_match_the_scope_default() {
        let result = format(
            "private fn helper -> Unit {}\npublic fn api -> Unit {}\nprivate type Name = Str\nprivate class Hidden {\npublic value Int\nprivate secret Int\npublic visible -> Int = value\npublic fn read -> Int = value\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn helper {}\npublic fn api {}\ntype Name = Str\nclass Hidden {\n    value Int\n    private secret Int\n    visible -> Int = value\n    fn read -> Int = value\n}\n"
        );
    }

    #[test]
    fn preserves_whole_module_aliases() {
        assert_formatted(
            "use customers / storage  as  customerStore\nuse audit/storage as auditStore\nuse models/User as Customer\nfn main {\ncustomerStore.load(1)\n}\n",
            "use customers/storage as customerStore\nuse audit/storage as auditStore\nuse models/User as Customer\nfn main {\n    customerStore.load(1)\n}\n",
        );
    }

    #[test]
    fn preserves_selective_import_syntax() {
        let result = format(
            "use providers / common / { canonicalResolution, canonicalStatus, SourceIngestor }\nuse lume/json/{Json, JsonValue}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "use providers/common/{canonicalResolution, canonicalStatus, SourceIngestor}\nuse lume/json/{Json, JsonValue}\n"
        );

        let reparsed_file = SourceFile::new("formatted.lum", result.text.clone());
        let reparsed_tokens = lex(&reparsed_file);
        assert!(
            reparsed_tokens.diagnostics.is_empty(),
            "{:#?}",
            reparsed_tokens.diagnostics
        );
        let reparsed = parse_program(&reparsed_tokens.tokens);
        assert!(
            reparsed.diagnostics.is_empty(),
            "{:#?}",
            reparsed.diagnostics
        );

        let reformatted = format(&result.text);
        assert_eq!(reformatted.text, result.text);
    }

    #[test]
    fn formats_single_statement_for_body_without_extending_its_scope() {
        let result = format(
            "fn pairs(left [Int], right [Int]) -> Unit {\nfor source <- left do\nif source != right.size {\nprintln(source)\n}\nprintln(\"done\")\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn pairs(left [Int], right [Int]) {\n    for source <- left do\n        if source != right.size {\n            println(source)\n        }\n    println(\"done\")\n}\n"
        );
    }

    #[test]
    fn formats_then_and_do_bodies_without_changing_scope() {
        assert_formatted(
            "fn run(flag Bool) -> Unit {\nif flag then println( 1 ) else if !flag then println(2) else println(3)\nfor flag do\nif flag then break\nprintln(4)\nif flag then\nprintln(5)\nelse println(6)\nprintln(7)\n}\nfn choose(flag Bool) -> Int = if flag then 1 else 2\n",
            "fn run(flag Bool) {\n    if flag then println(1) else if !flag then println(2) else println(3)\n    for flag do\n        if flag break\n    println(4)\n    if flag {\n        println(5)\n    } else {\n        println(6)\n    }\n    println(7)\n}\nfn choose(flag Bool) -> Int = if flag then 1 else 2\n",
        );
        assert_formatted(
            "fn nested(a Bool, b Bool) {\nif a then if b then println(1) else println(2)\nprintln(3)\n}\n",
            "fn nested(a Bool, b Bool) {\n    if a then if b then println(1) else println(2)\n    println(3)\n}\n",
        );
    }

    #[test]
    fn drops_then_before_control_keyword_bodies_on_one_line() {
        assert_formatted(
            "fn run(flag Bool, value Int?, values [Int]) -> Int {\nif flag then return 1\nif flag then return else println(2)\nif let item <- value then return item\nif value.isNone then return 3\nelse if flag then return 4\nelse return 5\npicked = for item <- values {\nif item < 0 then continue\nif item > 9 then break\nif item > 0 then yield item\n}\nif flag then\nreturn 6\nif flag then { return 7 }\nchosen = if flag then 1 else 2\nchosen + picked.size\n}\n",
            "fn run(flag Bool, value Int?, values [Int]) -> Int {\n    if flag return 1\n    if flag return else println(2)\n    if let item <- value return item\n    if value.isNone return 3\n    else if flag return 4\n    else return 5\n    picked = for item <- values {\n        if item < 0 continue\n        if item > 9 break\n        if item > 0 yield item\n    }\n    if flag {\n        return 6\n    }\n    if flag return 7\n    chosen = if flag then 1 else 2\n    chosen + picked.size\n}\n",
        );
        // Already-short spellings are stable, and `then` stays before a
        // non-keyword body.
        assert_formatted(
            "fn run(flag Bool) {\n    if flag return\n    if flag then println(1)\n    for flag do if flag break\n}\n",
            "fn run(flag Bool) {\n    if flag return\n    if flag then println(1)\n    for flag do if flag break\n}\n",
        );
    }

    #[test]
    fn braces_every_branch_when_any_body_is_multiline() {
        // A multiline middle branch braces the inline first and last branches.
        assert_formatted(
            "fn run(cached Bool, online Bool) {\nif cached then useCache()\nelse if online {\nrefreshCache()\nuseCache()\n} else useDefault()\n}\n",
            "fn run(cached Bool, online Bool) {\n    if cached {\n        useCache()\n    } else if online {\n        refreshCache()\n        useCache()\n    } else {\n        useDefault()\n    }\n}\n",
        );
        // A multiline final else braces the first branch of a plain pair.
        assert_formatted(
            "fn run(ready Bool) {\nif ready then start() else {\nlogDelay()\nretry()\n}\n}\n",
            "fn run(ready Bool) {\n    if ready {\n        start()\n    } else {\n        logDelay()\n        retry()\n    }\n}\n",
        );
        // A multiline first body, a chain without a final else, and a body on
        // the line after its marker all trigger the rule; a control keyword
        // body is braced like any other.
        assert_formatted(
            "fn run(a Bool, b Bool) {\nif a {\nx()\ny()\n} else z()\nif a then x()\nelse if b {\ny()\nz()\n}\nif a then\nx()\nif a return else {\ny()\nz()\n}\n}\n",
            "fn run(a Bool, b Bool) {\n    if a {\n        x()\n        y()\n    } else {\n        z()\n    }\n    if a {\n        x()\n    } else if b {\n        y()\n        z()\n    }\n    if a {\n        x()\n    }\n    if a {\n        return\n    } else {\n        y()\n        z()\n    }\n}\n",
        );
    }

    #[test]
    fn keeps_short_forms_when_every_body_is_inline() {
        // An all-inline chain and a wrapped condition keep the short forms;
        // a nested inline chain inside a braced chain is judged on its own.
        assert_formatted(
            "fn run(a Bool, b Bool) {\nif a then x() else if b then y() else z()\nif a &&\nb then x()\nif (a ||\nb) then x() else y()\nif a {\nif b then x() else y()\n} else z()\n}\n",
            "fn run(a Bool, b Bool) {\n    if a then x() else if b then y() else z()\n    if a &&\n        b then x()\n    if (a ||\n        b) then x() else y()\n    if a {\n        if b then x() else y()\n    } else {\n        z()\n    }\n}\n",
        );
    }

    #[test]
    fn braced_chains_keep_comments_and_behavior() {
        // A trailing comment stays on its statement; the closing brace follows
        // it and the else keeps its own line.
        assert_formatted(
            "fn run(a Bool, b Bool) {\nif a then start() # note\nelse if b then\n# why\nretry()\n}\n",
            "fn run(a Bool, b Bool) {\n    if a {\n        start() # note\n    }\n    else if b {\n        # why\n        retry()\n    }\n}\n",
        );
        let source = "fn main {\nfor cached <- [true, false] do\nfor online <- [true, false] do\nif cached then println(\"cache\")\nelse if online {\nprintln(\"refresh\")\nprintln(\"cache\")\n} else println(\"default\")\n}\n";
        assert_formatted(
            source,
            "fn main {\n    for cached <- [true, false] do\n        for online <- [true, false] do\n            if cached {\n                println(\"cache\")\n            } else if online {\n                println(\"refresh\")\n                println(\"cache\")\n            } else {\n                println(\"default\")\n            }\n}\n",
        );
        assert_eq!(run(source), "cache\ncache\nrefresh\ncache\ndefault\n");
        assert_eq!(run(&format(source).text), run(source));
    }

    #[test]
    fn collapses_one_line_braced_if_bodies() {
        assert_formatted(
            "fn run(a Bool, b Bool) -> Int {\nif a { x() }\nif a { return 2 }\nif a { x() } else { y() }\nif a then { x() } else if b { y() } else { z() }\nif a { x() } else y()\nif a then x() else { y() }\nif a { x := 1 } else { return }\nlabel = if a { \"yes\" } else { \"no\" }\ncount = if a { 1 } else if b { 2 } else { 3 }\ntotal = (if a { 1 } else { 2 }) + 3\nf(if a { 1 } else { 2 }, count)\n}\n",
            "fn run(a Bool, b Bool) -> Int {\n    if a then x()\n    if a return 2\n    if a then x() else y()\n    if a then x() else if b then y() else z()\n    if a then x() else y()\n    if a then x() else y()\n    if a then x := 1 else return\n    label = if a then \"yes\" else \"no\"\n    count = if a then 1 else if b then 2 else 3\n    total = (if a then 1 else 2) + 3\n    f(if a then 1 else 2, count)\n}\n",
        );
        let source = "fn main {\nfor value <- [0, 1, 2] do\nif value == 0 { println(\"zero\") } else if value == 1 { println(\"one\") } else { println(\"many\") }\n}\n";
        assert_eq!(run(source), "zero\none\nmany\n");
        assert_eq!(run(&format(source).text), run(source));
    }

    #[test]
    fn keeps_braces_that_carry_meaning() {
        // Constructions, empty bodies, declarations, nested conditionals, and
        // one-line braces inside a multiline chain keep their braces.
        assert_formatted(
            "fn run(a Bool, b Bool) {\nif a then { x: 1 } else { x: 2 }\nif a {}\nif a { v = 1 }\nif a { if b then x() } else y()\nif a { x() } else {\ny()\nz()\n}\nchosen = if a then { x: 1 } else { x: 2 }\n}\n",
            "fn run(a Bool, b Bool) {\n    if a then { x: 1 } else { x: 2 }\n    if a {}\n    if a { v = 1 }\n    if a { if b then x() } else y()\n    if a { x() } else {\n        y()\n        z()\n    }\n    chosen = if a then { x: 1 } else { x: 2 }\n}\n",
        );
    }

    #[test]
    fn braces_multiline_expression_if_chains() {
        assert_formatted(
            "fn run(a Bool, b Bool, text Str) -> Int {\nvalue =\nif a then\nif b then\n1\nelse\n2\nelse\n3\nlabel = if text == \"\" then \"empty\"\nelse if a then\n\"a\"\nelse \"other\"\nwidth = f(if a then\n1\nelse 2, value)\nvalue + width\n}\n",
            "fn run(a Bool, b Bool, text Str) -> Int {\n    value =\n        if a {\n            if b {\n                1\n            } else {\n                2\n            }\n        } else {\n            3\n        }\n    label = if text == \"\" {\n        \"empty\"\n    } else if a {\n        \"a\"\n    } else {\n        \"other\"\n    }\n    width = f(if a {\n        1\n    } else {\n        2\n    }, value)\n    value + width\n}\n",
        );
    }

    #[test]
    fn preserves_omitted_local_parameter_types() {
        assert_formatted(
            "fn run -> Int {\nfn helper(x,   count   Int) -> _ = x\nfn pair(a,b)->Int=1\nhelper(1, 2) + pair(1, 2)\n}\n",
            "fn run -> Int {\n    fn helper(x, count Int) -> _ = x\n    fn pair(a, b) -> Int = 1\n    helper(1, 2) + pair(1, 2)\n}\n",
        );
    }

    #[test]
    fn preserves_inferred_local_function_return_types() {
        assert_formatted(
            "fn main {\nfn helper   ->   _ = 1\nfn box -> _={x:1}\nprintln(helper(), box().x)\n}\n",
            "fn main {\n    fn helper -> _ = 1\n    fn box -> _ = { x: 1 }\n    println(helper(), box().x)\n}\n",
        );
    }

    #[test]
    fn formats_complete_short_if_branches_in_block_tails() {
        assert_formatted(
            "fn choose(flag Bool) -> {x Int} {\nif flag then {x:1} else {x:2}\n}\nfn answer(flag Bool) -> Int {\nif flag then {40} else {0}\n}\nfn fallback(flag Bool) -> Int = (if flag then {1} else {2}) + 3\n",
            "fn choose(flag Bool) -> { x Int } {\n    if flag then { x: 1 } else { x: 2 }\n}\nfn answer(flag Bool) -> Int {\n    if flag then 40 else 0\n}\nfn fallback(flag Bool) -> Int = (if flag then 1 else 2) + 3\n",
        );
    }

    #[test]
    fn indents_nested_short_if_bodies_and_their_owning_else() {
        assert_formatted(
            "fn main {\nif true then\nif false then\nprintln(\"inner true\")\nelse\nprintln(\"inner else\")\nprintln(\"after\")\n}\n",
            "fn main {\n    if true {\n        if false {\n            println(\"inner true\")\n        } else {\n            println(\"inner else\")\n        }\n    }\n    println(\"after\")\n}\n",
        );
    }

    #[test]
    fn nested_short_if_formatting_preserves_execution() {
        let expected = include_str!("../../../../examples/issues/nested_short_if_formatting.lum");
        let source = expected
            .lines()
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        assert_formatted(&source, expected);
        assert_eq!(run(&source), "inner else\nafter\n");
        assert_eq!(run(&format(&source).text), run(&source));
    }

    #[test]
    fn aligns_nested_else_if_chains_with_their_owning_if() {
        assert_formatted(
            "fn run(a Bool, b Bool, c Bool) {\nif a then\nif b then\nprintln(1)\nelse if c then\nprintln(2)\nelse\nprintln(3)\nprintln(4)\n}\n",
            "fn run(a Bool, b Bool, c Bool) {\n    if a {\n        if b {\n            println(1)\n        } else if c {\n            println(2)\n        } else {\n            println(3)\n        }\n    }\n    println(4)\n}\n",
        );
        assert_formatted(
            "fn run(a Bool, b Bool) {\nif a then if b then\nprintln(1)\nelse\nprintln(2)\nprintln(3)\n}\n",
            "fn run(a Bool, b Bool) {\n    if a {\n        if b {\n            println(1)\n        } else {\n            println(2)\n        }\n    }\n    println(3)\n}\n",
        );
    }

    #[test]
    fn indents_nested_short_loop_bodies_without_extending_their_scope() {
        assert_formatted(
            "fn run(values [Int]) {\nfor true do\nfor value <- values do\nif value == 0 then\ncontinue\nelse\nbreak\nprintln(\"after\")\nfor value <- values do\nif value > 0 then\nprintln(value)\nelse\nprintln(0)\nprintln(\"done\")\n}\n",
            "fn run(values [Int]) {\n    for true do\n        for value <- values do\n            if value == 0 {\n                continue\n            } else {\n                break\n            }\n    println(\"after\")\n    for value <- values do\n        if value > 0 {\n            println(value)\n        } else {\n            println(0)\n        }\n    println(\"done\")\n}\n",
        );
    }

    #[test]
    fn anchors_short_expression_branches_to_their_continued_initializer() {
        assert_formatted(
            "private fn choose(a Bool, b Bool) -> Int {\nvalue =\nif a then\nif b then\n1\nelse\n2\nelse\n3\nvalue\n}\n",
            "fn choose(a Bool, b Bool) -> Int {\n    value =\n        if a {\n            if b {\n                1\n            } else {\n                2\n            }\n        } else {\n            3\n        }\n    value\n}\n",
        );
    }

    #[test]
    fn keeps_comments_and_call_continuations_inside_short_bodies() {
        assert_formatted(
            "fn run(a Bool, b Bool) {\nif a then\n# belongs to the outer body\nif b then\nprintln(\n\"yes\"\n)\nelse\nprintln(\n\"no\"\n)\nprintln(\"done\")\n}\n",
            "fn run(a Bool, b Bool) {\n    if a {\n        # belongs to the outer body\n        if b {\n            println(\n                \"yes\"\n            )\n        } else {\n            println(\n                \"no\"\n            )\n        }\n    }\n    println(\"done\")\n}\n",
        );
    }

    #[test]
    fn joins_braced_bodies_to_their_control_headers() {
        assert_formatted(
            "fn run(a Bool, b Bool) {\nif a then\n{\nif b then\nprintln(1)\nelse\nprintln(2)\n}\nprintln(3)\n}\n",
            "fn run(a Bool, b Bool) {\n    if a {\n        if b {\n            println(1)\n        } else {\n            println(2)\n        }\n    }\n    println(3)\n}\n",
        );
    }

    #[test]
    fn formats_single_generator_do_bodies() {
        let result = format(
            "fn visit(values [Int]) -> Unit {\nfor value <- values do\nprintln(value)\nfor value <- values do {\nprintln(value)\n}\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn visit(values [Int]) {\n    for value <- values do\n        println(value)\n    for value <- values {\n        println(value)\n    }\n}\n"
        );
    }

    #[test]
    fn canonicalizes_optional_brace_body_markers_without_changing_execution() {
        let source = r#"fn describe(value Int) -> Str =
if value == 0 then { "zero" } else if value > 0 then { "positive" } else "negative"

fn main {
for value <- [-1, 0, 1] do { println(describe(value)) }
var count = 0
for count < 2 do
{ count += 1 }
if count == 0 then { println("zero") } else if count == 2 then { println("done") }
for value <- [3] do { println(value) }
}
"#;
        let expected = r#"fn describe(value Int) -> Str =
    if value == 0 then "zero" else if value > 0 then "positive" else "negative"

fn main {
    for value <- [-1, 0, 1] { println(describe(value)) }
    var count = 0
    for count < 2 { count += 1 }
    if count == 0 then println("zero") else if count == 2 then println("done")
    for value <- [3] { println(value) }
}
"#;
        assert_formatted(source, expected);
        assert_eq!(run(expected), "negative\nzero\npositive\ndone\n3\n");
        assert_eq!(run(expected), run(source));
    }

    #[test]
    fn removes_braced_body_markers_without_deleting_comments() {
        assert_formatted(
            "fn visit(rows [Pair[Int, Int]]) {\nfor (a,b) <- rows do # one pair\n{\nprintln(a,b)\n}\n}\n",
            "fn visit(rows [Pair[Int, Int]]) {\n    for (a, b) <- rows # one pair\n    {\n        println(a, b)\n    }\n}\n",
        );
    }

    #[test]
    fn inline_record_argument_does_not_consume_lambda_indentation() {
        let result = format(
            "fn main -> Unit {\nargs { verbose Bool, help Bool }=\nOS.args.fold({verbose: false, help : false}, (acc, arg) => {\nif arg == \"--verbose\" {\n{...acc, verbose: true}\n} else if arg == \"--help\" {\n{...acc, help: true}\n} else {\nacc\n}\n})\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "fn main {\n    args { verbose Bool, help Bool } =\n        OS.args.fold({ verbose: false, help: false }, (acc, arg) => {\n            if arg == \"--verbose\" {\n                { ...acc, verbose: true }\n            } else if arg == \"--help\" {\n                { ...acc, help: true }\n            } else {\n                acc\n            }\n        })\n}\n"
        );
    }

    #[test]
    fn normalizes_horizontal_spacing_without_changing_literals_or_comments() {
        let result = format(
            "class Aggregator {\nprivate rollupMap [Str :  [Record]] = []\nprivate  recordMap [Str: Record] = []\ncoordinates  -> Pair[Int, Int] = Pair( 1, 2 )\nfn label -> Str {\nmessage  =  \"keep  spaces\" # keep  comment spacing\nprintln( \"kind\", message )\nmessage\n}\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "class Aggregator {\n    private rollupMap [Str: [Record]] = []\n    private recordMap [Str: Record] = []\n    coordinates -> Pair[Int, Int] = Pair(1, 2)\n    fn label -> Str {\n        message = \"keep  spaces\" # keep  comment spacing\n        println(\"kind\", message)\n        message\n    }\n}\n"
        );
    }

    #[test]
    fn preserves_equals_before_assignment_style_callable_body() {
        let result = format(
            "class Counter {\nprivate var value Int = 0\nfn reset -> Unit =\nthis.value := 0\n}\n",
        );
        assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
        assert_eq!(
            result.text,
            "class Counter {\n    private var value Int = 0\n    fn reset =\n        this.value := 0\n}\n"
        );
        assert_eq!(format(&result.text).text, result.text);
        assert!(format(&result.text).diagnostics.is_empty());
    }

    #[test]
    fn fmt_skip_header_leaves_the_file_as_written() {
        let source = "# FMT_SKIP\n# EXPECT:\n# ok\n\nfn status() -> Str = \"ok\"\nfn main() -> Unit {\n  println(status())\n}\n";
        let result = format(source);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(result.text, source);

        // The directive only counts in the leading comment block.
        let late = "fn main {\n    # FMT_SKIP\n    println(1)\n}\n";
        assert_eq!(
            format(late).text,
            "fn main {\n    # FMT_SKIP\n    println(1)\n}\n"
        );
        assert!(!has_fmt_skip_header(late));
        assert!(!has_fmt_skip_header("# FMT_SKIPPED\nfn main {}\n"));
    }

    /// Every example and stdlib file is either canonical or opts out with
    /// `# FMT_SKIP`; files that do not parse are the failure examples' job.
    #[test]
    fn examples_and_stdlib_are_formatted() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .canonicalize()
            .expect("repo root");
        let mut files = Vec::new();
        for dir in ["examples", "stdlib"] {
            collect_lum_files(&root.join(dir), &mut files);
        }
        files.sort();
        assert!(
            files.len() > 100,
            "expected the example corpus, found {}",
            files.len()
        );

        let mut unformatted = Vec::new();
        for path in files {
            let text = std::fs::read_to_string(&path).expect("source text");
            let file = SourceFile::new(path.display().to_string(), text.clone());
            let result = format_source(&file);
            if result.has_errors() {
                continue;
            }
            if result.text != text {
                unformatted.push(
                    path.strip_prefix(&root)
                        .unwrap_or(&path)
                        .display()
                        .to_string(),
                );
            }
        }
        assert!(
            unformatted.is_empty(),
            "run `lume fmt` on these files, or add `# FMT_SKIP` to keep them as written:\n{}",
            unformatted.join("\n")
        );
    }

    fn collect_lum_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                collect_lum_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "lum") {
                out.push(path);
            }
        }
    }

    #[test]
    fn removes_unit_results_from_function_types() {
        let source = "fn invoke(work fn -> Unit) = work()\nfn say(log fn(Str) -> Unit, n Int) = log(\"\")\nfn legacy(a fn -> Unit, b fn() -> Unit, c fn(Int) -> Unit, d fn() -> Unit, e fn()) {}\nfn make -> fn(Int) -> Unit = (n Int) => {}\nclass Button {\n    onClick fn -> Unit\n    onKey (fn(Str) -> Unit)?\n}\nfn main {\n    work fn -> Unit = { => println(\"x\") }\n    handlers [fn(Int, Str) -> Unit] = []\n    work()\n}\n";
        let expected = "fn invoke(work fn) = work()\nfn say(log fn(Str), n Int) = log(\"\")\nfn legacy(a fn, b fn, c fn(Int), d fn, e fn) {}\nfn make -> fn(Int) = (n Int) => {}\nclass Button {\n    onClick fn\n    onKey (fn(Str))?\n}\nfn main {\n    work fn = { => println(\"x\") }\n    handlers [fn(Int, Str)] = []\n    work()\n}\n";
        assert_formatted(source, expected);
        assert_formatted(expected, expected);
    }

    #[test]
    fn canonicalizes_unit_returns_and_callable_block_bodies() {
        let result = format(
            "interface Action {\nfn run -> Unit\ninvalid -> Unit\n}\nclass Worker {\nfn run -> Unit = {\nprintln(\"run\")\n}\nfn answer -> Int = {\n42\n}\ncount -> Int = {\n1\n}\nnew() = {\nprintln(\"new\")\n}\n}\nfn callback -> fn() -> Unit = () => {}\nfn make -> { x Int } = { x: 1 }\n",
        );
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        assert_eq!(
            result.text,
            "interface Action {\n    fn run\n    invalid -> Unit\n}\nclass Worker {\n    fn run {\n        println(\"run\")\n    }\n    fn answer -> Int {\n        42\n    }\n    count -> Int {\n        1\n    }\n    new() {\n        println(\"new\")\n    }\n}\nfn callback -> fn = () => {}\nfn make -> { x Int } = { x: 1 }\n"
        );
    }

    #[test]
    fn preserves_comments_in_explicit_unit_returns() {
        assert_formatted(
            "fn main {\n    work fn(Int) -> # receives audit events\n        Unit = n => println(n)\n\n    work(1)\n}\n",
            "fn main {\n    work fn(Int) -> # receives audit events\n        Unit = n => println(n)\n\n    work(1)\n}\n",
        );
        assert_formatted(
            "fn noop() -> ( # keep this return explicit\nUnit) {}\n",
            "fn noop -> ( # keep this return explicit\n    Unit) {}\n",
        );
    }

    #[test]
    fn omits_grouped_unit_returns() {
        assert_formatted(
            "fn noop -> (Unit) {}\nclass Config {\n    callback fn() -> ((Unit))\n    handler fn(Int) -> (Unit)\n    optional Option[fn -> (Unit)]\n}\n",
            "fn noop {}\nclass Config {\n    callback fn\n    handler fn(Int)\n    optional (fn)?\n}\n",
        );
    }

    #[test]
    fn separates_adjacent_members_when_omitting_unit_returns() {
        assert_formatted(
            "interface Actions { fn start() -> Unit fn stop() -> Unit }\nclass Config { callback fn() -> Unit number Int }\n",
            "interface Actions { fn start\n    fn stop }\nclass Config { callback fn\n    number Int }\n",
        );
        assert_formatted(
            "interface Actions { fn start() -> (Unit) public fn stop() -> Unit }\r\nclass Config { callback fn() -> (Unit) public number Int }\r\n",
            "interface Actions { fn start\r\n    fn stop }\r\nclass Config { callback fn\r\n    number Int }\r\n",
        );
    }

    #[test]
    fn invalid_source_is_not_rewritten() {
        let source = "fn main( Unit {\n";
        let result = format(source);
        assert!(result.has_errors());
        assert_eq!(result.text, source);
    }

    #[test]
    fn formatting_is_idempotent() {
        let first = format("fn main -> Unit {\nprintln(\"ok\")\n}");
        assert!(!first.has_errors());
        let second = format(&first.text);
        assert!(!second.has_errors());
        assert_eq!(second.text, first.text);
    }
}
