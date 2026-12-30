use super::*;

/// The head of a loop: a generator or a Boolean condition.
pub(super) enum LoopHead {
    Generator(ForBinding),
    Condition(Expr),
}

impl<'a> Parser<'a> {
    fn at_match_case_body_boundary(&self) -> bool {
        matches!(
            self.next_significant_token().kind,
            TokenKind::Keyword(Keyword::Case) | TokenKind::RBrace | TokenKind::Eof
        )
    }

    pub(super) fn parse_block(&mut self) -> Option<Block> {
        let start = self.consume(TokenKind::LBrace, "expected '{'")?;
        self.skip_newlines();
        let mut statements = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            if let Some(stmt) = self.parse_stmt() {
                statements.push(stmt);
                self.finish_braced_statement();
            } else {
                self.synchronize_stmt();
                self.skip_newlines();
            }
        }
        let end = self.consume(TokenKind::RBrace, "expected '}' after block")?;
        Some(Block {
            statements,
            span: start.cover(end),
        })
    }

    pub(super) fn finish_braced_statement(&mut self) {
        if self.at(TokenKind::Newline) {
            self.skip_newlines();
            return;
        }
        if self.at(TokenKind::RBrace) || self.at(TokenKind::Eof) {
            return;
        }
        self.error_at_current(
            "missing_statement_separator",
            "expected newline or '}' after statement",
        );
        self.synchronize_stmt();
        self.skip_newlines();
    }

    pub(super) fn parse_stmt(&mut self) -> Option<Stmt> {
        self.skip_newlines();
        if self.starts_named_type_declaration_in_callable() {
            self.error_at_current(
                "nested_declaration_in_callable",
                "named type aliases, unions, classes, shapes, interfaces, mixins, objects, and annotations are allowed only at module or declaration scope, not inside a callable body",
            );
            return None;
        }
        match self.current_kind() {
            TokenKind::Keyword(Keyword::Fn) => {
                let function = self.parse_function_decl(Vec::new(), Visibility::Default)?;
                Some(Stmt::LocalFunction(function))
            }
            TokenKind::Keyword(Keyword::Match) => self
                .try_parse_composed_control_flow_expr_stmt(Keyword::Match)
                .or_else(|| self.parse_match_stmt().map(Stmt::Match)),
            TokenKind::Keyword(Keyword::Let) => {
                let checkpoint = self.checkpoint();
                if let Some(expr) = self.try_parse_lambda_expr() {
                    let span = expr.span();
                    return Some(Stmt::Expr(ExprStmt { expr, span }));
                }
                self.restore(checkpoint);
                self.parse_let_stmt()
            }
            TokenKind::Keyword(Keyword::Var) => {
                let stmt = self.parse_binding_stmt_after_var()?;
                Some(Stmt::Binding(stmt))
            }
            TokenKind::Keyword(Keyword::Defer) => self.parse_defer_stmt().map(Stmt::Defer),
            TokenKind::Keyword(Keyword::If) => self
                .try_parse_composed_control_flow_expr_stmt(Keyword::If)
                .or_else(|| self.parse_if_stmt().map(Stmt::If)),
            TokenKind::Keyword(Keyword::While) => self.parse_while_stmt(),
            TokenKind::Keyword(Keyword::For) => {
                if self.is_for_yield_start() {
                    let expr = self.parse_expr()?;
                    let span = expr.span();
                    Some(Stmt::Expr(ExprStmt { expr, span }))
                } else {
                    self.parse_for_stmt()
                }
            }
            TokenKind::Keyword(Keyword::Return) => self.parse_return_stmt().map(Stmt::Return),
            TokenKind::Keyword(Keyword::Break) => self.parse_break_stmt().map(Stmt::Break),
            TokenKind::Keyword(Keyword::Yield) => self.parse_yield_stmt().map(Stmt::Yield),
            TokenKind::Keyword(Keyword::Continue) => self.parse_continue_stmt().map(Stmt::Continue),
            _ => {
                if self.starts_local_callable_decl() {
                    let function = self.parse_function_decl(Vec::new(), Visibility::Default)?;
                    return Some(Stmt::LocalFunction(function));
                }
                if self.starts_function_typed_binding() {
                    let binding = self.parse_function_typed_binding_stmt()?;
                    return Some(Stmt::Binding(binding));
                }
                if let Some(binding) = self.try_parse_binding_stmt() {
                    return Some(Stmt::Binding(binding));
                }
                if let Some(assignment) = self.try_parse_assignment_stmt() {
                    return Some(Stmt::Assignment(assignment));
                }
                let expr = self.parse_expr()?;
                let span = expr.span();
                Some(Stmt::Expr(ExprStmt { expr, span }))
            }
        }
    }

    fn try_parse_composed_control_flow_expr_stmt(&mut self, keyword: Keyword) -> Option<Stmt> {
        let checkpoint = self.checkpoint();
        let Some(expr) = self.parse_expr() else {
            self.restore(checkpoint);
            return None;
        };
        let is_bare_control_flow = match keyword {
            Keyword::If => matches!(expr, Expr::If { .. }),
            Keyword::Match => matches!(expr, Expr::Match { .. }),
            _ => unreachable!("only if and match have statement and expression forms"),
        };
        if is_bare_control_flow {
            self.restore(checkpoint);
            return None;
        }

        let span = expr.span();
        Some(Stmt::Expr(ExprStmt { expr, span }))
    }

    fn starts_named_type_declaration_in_callable(&self) -> bool {
        let mut index = self.index;
        if matches!(
            self.tokens.get(index).map(|token| token.kind),
            Some(TokenKind::Keyword(
                Keyword::Public | Keyword::Private | Keyword::Internal,
            ))
        ) {
            index += 1;
        }
        match self.tokens.get(index).map(|token| token.kind) {
            Some(TokenKind::Keyword(
                Keyword::Annotation
                | Keyword::Class
                | Keyword::Shape
                | Keyword::Interface
                | Keyword::Mixin
                | Keyword::Type,
            )) => true,
            Some(TokenKind::Keyword(Keyword::Object)) => self
                .tokens
                .get(index + 1)
                .is_some_and(|token| token.kind == TokenKind::Identifier),
            _ => false,
        }
    }

    pub(super) fn parse_binding_stmt_after_var(&mut self) -> Option<BindingStmt> {
        let start = self.consume_keyword(Keyword::Var, "expected 'var'")?;
        let (bindings, comma) = self.parse_declaration_head(true)?;
        self.consume(TokenKind::Eq, "expected '=' after binding name")?;
        self.parse_declaration_initializer(start, bindings, comma)
    }

    pub(super) fn parse_defer_stmt(&mut self) -> Option<DeferStmt> {
        let start = self.consume_keyword(Keyword::Defer, "expected 'defer'")?;
        if self.at(TokenKind::LBrace) {
            let block = self.parse_block()?;
            return Some(DeferStmt {
                action: DeferAction::Block(block.clone()),
                span: start.cover(block.span),
            });
        }
        if self.at(TokenKind::Newline) {
            self.error_at_current(
                "expected_expression",
                "expected call expression or block on same line after \"defer\"",
            );
            return None;
        }
        let expr = self.parse_expr()?;
        if !matches!(expr, Expr::Call { .. }) {
            self.diagnostics.push(Diagnostic::error(
                "invalid_defer_target",
                "defer expects a call expression or block",
                expr.span(),
            ));
            return None;
        }
        let end = expr.span();
        Some(DeferStmt {
            action: DeferAction::Call(expr),
            span: start.cover(end),
        })
    }

    pub(super) fn parse_let_stmt(&mut self) -> Option<Stmt> {
        let start = self.consume_keyword(Keyword::Let, "expected 'let'")?;

        if self.at(TokenKind::LBrace) {
            if self.is_headless_record_pattern_assignment_start() {
                return self.parse_single_let_pattern_stmt(start);
            }
            let (clauses, clauses_end) = self.parse_refutable_clause_block("let")?;
            let else_checkpoint = self.checkpoint();
            self.skip_newlines();
            if self.match_keyword(Keyword::Else) {
                let else_block = self.parse_let_else_body()?;
                let end = else_block.span;
                return Some(Stmt::LetElse(LetElseStmt {
                    clauses,
                    pattern: Pattern::Wildcard { span: clauses_end },
                    value: Expr::Unit { span: clauses_end },
                    else_block,
                    span: start.cover(end),
                }));
            }
            self.restore(else_checkpoint);
            if let Some(clause) = clauses
                .iter()
                .find(|clause| Self::pattern_contains_extract(&clause.pattern))
            {
                self.diagnostics.push(Diagnostic::error(
                    "missing_let_extract_fallback",
                    "let '<-' extraction requires an 'else' fallback; write 'let name <- value else ...'",
                    clause.pattern.span(),
                ));
                return None;
            }
            return Some(Stmt::PatternBinding(PatternBindingStmt {
                clauses,
                pattern: Pattern::Wildcard { span: clauses_end },
                value: Expr::Unit { span: clauses_end },
                span: start.cover(clauses_end),
            }));
        }

        self.parse_single_let_pattern_stmt(start)
    }

    fn parse_single_let_pattern_stmt(&mut self, start: Span) -> Option<Stmt> {
        let (pattern, operator) = self.parse_refutable_pattern_head("let")?;
        if operator == "=" && matches!(&pattern, Pattern::Binding { name, .. } if name != "_") {
            self.error_at_current(
                "plain_let_binding",
                "plain 'let name = value' is not supported; use 'name = value' for ordinary bindings, or use 'let' for destructuring/pattern matching",
            );
            return None;
        }
        let value = self.parse_expr()?;
        let else_checkpoint = self.checkpoint();
        self.skip_newlines();
        if self.match_keyword(Keyword::Else) {
            let else_block = self.parse_let_else_body()?;
            let end = else_block.span;
            return Some(Stmt::LetElse(LetElseStmt {
                clauses: Vec::new(),
                pattern,
                value,
                else_block,
                span: start.cover(end),
            }));
        }
        self.restore(else_checkpoint);
        if Self::pattern_contains_extract(&pattern) {
            self.diagnostics.push(Diagnostic::error(
                "missing_let_extract_fallback",
                "let '<-' extraction requires an 'else' fallback; write 'let name <- value else ...'",
                pattern.span(),
            ));
            return None;
        }
        let end = value.span();
        Some(Stmt::PatternBinding(PatternBindingStmt {
            clauses: Vec::new(),
            pattern,
            value,
            span: start.cover(end),
        }))
    }

    /// `name fn` on one line can only begin a binding with a function type,
    /// never an expression, so its parse errors are reported instead of being
    /// discarded by the speculative binding parse.
    fn starts_function_typed_binding(&self) -> bool {
        if !self.at(TokenKind::Identifier) {
            return false;
        }
        let name_line = self.current_span().end_pos.line;
        let Some(next) = self.tokens.get(self.index + 1) else {
            return false;
        };
        next.kind == TokenKind::Keyword(Keyword::Fn) && next.span.start_pos.line == name_line
    }

    fn parse_function_typed_binding_stmt(&mut self) -> Option<BindingStmt> {
        let (bindings, comma) = self.parse_declaration_head(false)?;
        self.consume(TokenKind::Eq, "expected '=' after binding type")?;
        let start = bindings[0].span;
        self.parse_declaration_initializer(start, bindings, comma)
    }

    pub(super) fn try_parse_binding_stmt(&mut self) -> Option<BindingStmt> {
        if !self.is_binding_start() {
            return None;
        }
        let checkpoint = self.checkpoint();
        let Some((bindings, comma)) = self.parse_declaration_head(false) else {
            self.restore(checkpoint);
            return None;
        };
        if !self.match_token(TokenKind::Eq) {
            self.restore(checkpoint);
            return None;
        }
        let start = bindings[0].span;
        self.parse_declaration_initializer(start, bindings, comma)
    }

    fn parse_declaration_initializer(
        &mut self,
        start: Span,
        bindings: Vec<Binding>,
        comma: Option<Span>,
    ) -> Option<BindingStmt> {
        let values = self.parse_expr_list()?;
        // Consume the whole invalid declaration so it does not fall through to
        // assignment parsing or produce a second error at the next statement.
        if let Some(comma) = comma {
            let (code, message) = if bindings.len() > 1 && values.len() == 1 {
                (
                    "unexpected_token",
                    "destructuring bindings require 'let (...) = value' or 'let { ... } = value'",
                )
            } else {
                (
                    "parallel_binding",
                    "comma-separated declarations are not supported; declare each name separately or use 'let (...) = value' to unpack a pair or shape",
                )
            };
            self.diagnostics
                .push(Diagnostic::error(code, message, comma));
        } else if let Some(extra) = values.get(1) {
            self.diagnostics.push(Diagnostic::error(
                "multiple_binding_initializers",
                "a declaration takes one initializer; use parentheses to construct a pair",
                extra.span(),
            ));
        }
        let end = values.last().map(Expr::span).unwrap_or(start);
        Some(BindingStmt {
            visibility: Visibility::Default,
            bindings,
            values,
            destructure: None,
            span: start.cover(end),
        })
    }

    pub(super) fn parse_binding(&mut self, mutable: bool) -> Option<Binding> {
        let (name, start) = self.expect_binding_name("expected binding name")?;
        let ty = if self.binding_type_starts_on_same_line(start) && self.can_start_type_ref() {
            Some(self.parse_type_ref()?)
        } else {
            None
        };
        let span = ty.as_ref().map(TypeRef::span).unwrap_or(start);
        Some(Binding {
            name,
            field_name: None,
            ty,
            mutable,
            span: start.cover(span),
        })
    }

    pub(super) fn parse_brace_destructure_binding(&mut self, mutable: bool) -> Option<Binding> {
        if self.at(TokenKind::At) {
            self.error_at_current(
                "unexpected_token",
                "brace destructuring uses 'field', 'field Type', 'field as local', or 'field Type as local'; '@field' is unsupported",
            );
            return None;
        }

        let (field_name, field_span) =
            self.expect_data_name("expected field name in brace destructuring")?;
        if field_name == "_" {
            self.error_at_current(
                "unexpected_token",
                "brace destructuring matches by field name; omit fields you do not need",
            );
            return None;
        }

        let ty = if self.binding_type_starts_on_same_line(field_span) && self.can_start_type_ref() {
            Some(self.parse_type_ref()?)
        } else {
            None
        };
        let typed_span = ty.as_ref().map(TypeRef::span).unwrap_or(field_span);

        let (name, end) = if self.match_keyword(Keyword::As) {
            let (alias, alias_span) =
                self.expect_binding_name("expected local binding name after 'as'")?;
            if alias == "_" {
                self.error_at_current(
                    "unexpected_token",
                    "brace destructuring matches by field name; omit fields you do not need",
                );
                return None;
            }
            (alias, alias_span)
        } else {
            (field_name.clone(), typed_span)
        };
        Some(Binding {
            name,
            field_name: Some(field_name),
            ty,
            mutable,
            span: field_span.cover(end),
        })
    }

    pub(super) fn parse_brace_destructure_binding_list(
        &mut self,
        mutable: bool,
    ) -> Option<Vec<Binding>> {
        let mut bindings = vec![self.parse_brace_destructure_binding(mutable)?];
        while self.match_token(TokenKind::Comma) {
            self.skip_newlines();
            if self.at(TokenKind::RBrace) {
                break;
            }
            bindings.push(self.parse_brace_destructure_binding(mutable)?);
        }
        Some(bindings)
    }

    fn parse_declaration_head(&mut self, mutable: bool) -> Option<(Vec<Binding>, Option<Span>)> {
        let mut bindings = vec![self.parse_binding(mutable)?];
        let comma = self.at(TokenKind::Comma).then(|| self.current_span());
        while self.match_token(TokenKind::Comma) {
            self.skip_newlines();
            if self.at(TokenKind::Eq) {
                break;
            }
            bindings.push(self.parse_binding(mutable)?);
        }
        Some((bindings, comma))
    }

    pub(super) fn parse_positional_binding_list(&mut self, mutable: bool) -> Option<Vec<Binding>> {
        let mut bindings = vec![self.parse_binding(mutable)?];
        while self.match_token(TokenKind::Comma) {
            self.skip_newlines();
            if self.at(TokenKind::RParen) {
                break;
            }
            bindings.push(self.parse_binding(mutable)?);
        }
        Some(bindings)
    }

    pub(super) fn is_binding_start(&self) -> bool {
        self.at(TokenKind::Identifier)
    }

    /// `yield value` or `yield ...iterable` inside a loop used as an expression.
    pub(super) fn parse_yield_stmt(&mut self) -> Option<YieldStmt> {
        let start = self.consume_keyword(Keyword::Yield, "expected 'yield'")?;
        self.parse_yield_stmt_after_keyword(start)
    }

    pub(super) fn parse_yield_stmt_after_keyword(&mut self, start: Span) -> Option<YieldStmt> {
        self.skip_newlines();
        let spread = self.match_token(TokenKind::Ellipsis);
        let value = self.parse_expr()?;
        let span = start.cover(value.span());
        Some(YieldStmt {
            value,
            spread,
            span,
        })
    }

    pub(super) fn try_parse_assignment_stmt(&mut self) -> Option<AssignmentStmt> {
        let checkpoint = self.checkpoint();
        let Some(targets) = self.parse_expr_list() else {
            self.restore(checkpoint);
            return None;
        };
        let operator = if self.match_token(TokenKind::Eq) {
            AssignOp::Assign
        } else if self.match_token(TokenKind::ColonAssign) {
            AssignOp::Reassign
        } else if self.match_token(TokenKind::PlusEq) {
            AssignOp::AddAssign
        } else if self.match_token(TokenKind::MinusEq) {
            AssignOp::SubAssign
        } else if self.match_token(TokenKind::StarEq) {
            AssignOp::MulAssign
        } else if self.match_token(TokenKind::SlashEq) {
            AssignOp::DivAssign
        } else if self.match_token(TokenKind::PercentEq) {
            AssignOp::ModAssign
        } else {
            self.restore(checkpoint);
            return None;
        };
        let Some(values) = self.parse_expr_list() else {
            self.restore(checkpoint);
            return None;
        };
        if let Some(extra) = targets.get(1).or_else(|| values.get(1)) {
            self.diagnostics.push(Diagnostic::error(
                "parallel_assignment",
                "an assignment takes one target and one value; write separate assignments",
                extra.span(),
            ));
        }
        let start = targets
            .first()
            .map(Expr::span)
            .unwrap_or(self.previous_span());
        let end = values
            .last()
            .map(Expr::span)
            .unwrap_or(self.previous_span());
        Some(AssignmentStmt {
            targets,
            operator,
            values,
            span: start.cover(end),
        })
    }

    pub(super) fn parse_if_stmt(&mut self) -> Option<IfStmt> {
        let start = self.consume_keyword(Keyword::If, "expected 'if'")?;
        let Some(mut parsed_clauses) = self.parse_condition_clauses("if") else {
            self.discard_condition_body();
            return None;
        };
        let (condition, condition_clauses) = if parsed_clauses.len() == 1 {
            match parsed_clauses.pop().expect("one condition clause") {
                IfConditionClause::Expr(condition) => (Some(condition), Vec::new()),
                clause => (None, vec![clause]),
            }
        } else {
            (None, parsed_clauses)
        };
        // `return`, `break`, `continue`, or `yield` on the condition's line
        // already marks the body; it is read before any newline so a body on
        // the next line still needs `then` or braces.
        let keyword_body = self.at_control_keyword_body();
        self.skip_newlines();
        let short_body = keyword_body || self.at_keyword(Keyword::Then);
        let then_block = if keyword_body {
            self.parse_block_or_inline_stmt_body("if condition")?
        } else {
            self.parse_if_body_block(false)?
        };
        let else_branch = if self.match_else_after_body() {
            self.skip_newlines();
            if self.at_keyword(Keyword::If) {
                Some(ElseBranch::If(Box::new(self.parse_if_stmt()?)))
            } else if short_body {
                Some(ElseBranch::Block(
                    self.parse_complete_inline_body("else", false)?,
                ))
            } else {
                let braced = self.at(TokenKind::LBrace);
                let block = self.parse_block_or_inline_stmt_body("else")?;
                if braced && self.reject_if_branch_continuation() {
                    return None;
                }
                Some(ElseBranch::Block(block))
            }
        } else {
            None
        };
        let end = else_branch
            .as_ref()
            .map(|branch| match branch {
                ElseBranch::If(if_stmt) => if_stmt.span,
                ElseBranch::Block(block) => block.span,
            })
            .unwrap_or(then_block.span);
        Some(IfStmt {
            condition,
            condition_clauses,
            pattern: None,
            pattern_value: None,
            pattern_clauses: Vec::new(),
            bindings: Vec::new(),
            binding_value: None,
            then_block,
            else_branch,
            span: start.cover(end),
        })
    }

    /// `while` was replaced by `for condition`; report it and parse the loop
    /// as a `for` so the body still produces its own diagnostics.
    pub(super) fn parse_while_stmt(&mut self) -> Option<Stmt> {
        let start = self.consume_keyword(Keyword::While, "expected 'while'")?;
        self.diagnostics.push(Diagnostic::error(
            "while_loop",
            "'while' loops are written with 'for': 'for condition { ... }'; a 'while let' extraction moves into the body as 'for true { let PATTERN <- source else break ... }'",
            start,
        ));
        self.parse_loop_after_keyword(start)
    }

    /// `for condition { ... }`, `for pattern <- source { ... }`, or either with `do`.
    pub(super) fn parse_for_stmt(&mut self) -> Option<Stmt> {
        let start = self.consume_keyword(Keyword::For, "expected 'for'")?;
        self.parse_loop_after_keyword(start)
    }

    fn parse_loop_after_keyword(&mut self, start: Span) -> Option<Stmt> {
        let head = self.parse_loop_head()?;
        let body = self.parse_loop_body()?;
        let span = start.cover(body.span);
        Some(match head {
            LoopHead::Condition(condition) => Stmt::Loop(LoopStmt {
                condition,
                body,
                span,
            }),
            LoopHead::Generator(binding) => Stmt::For(ForStmt {
                bindings: vec![binding],
                body,
                span,
            }),
        })
    }

    /// What follows `for`: a generator `PATTERN <- source`, or a Boolean
    /// condition. A complete pattern followed by `<-` selects iteration;
    /// anything else is a condition.
    pub(super) fn parse_loop_head(&mut self) -> Option<LoopHead> {
        if self.parenthesized_for_generator_header() {
            self.error_at_current(
                "parenthesized_for_generator",
                "for generator headers cannot be parenthesized; write 'for item <- items { ... }' without parentheses",
            );
            self.discard_parenthesized_for_generator_header();
            return None;
        }
        if self.at_keyword(Keyword::Let) {
            let let_span = self.current_span();
            self.advance();
            self.diagnostics.push(Diagnostic::error(
                "loop_head_let",
                "'let' is not written in a loop head; iterate with 'for PATTERN <- source { ... }', or repeat an extraction with 'for true { let PATTERN <- source else break ... }'",
                let_span,
            ));
            // Recover by reading the old `for let` / `while let` head.
            let pattern = self.parse_pattern()?;
            if !self.match_token(TokenKind::LeftArrow) && !self.match_token(TokenKind::Eq) {
                self.error_at_current(
                    "invalid_for_generator",
                    "expected '<-' after the loop pattern",
                );
                return None;
            }
            let iterable = self.parse_expr_without_trailing_block_call()?;
            return Some(LoopHead::Generator(Self::for_binding_from_pattern(
                pattern, iterable,
            )));
        }
        if self.at(TokenKind::LBrace) && !self.is_headless_record_pattern_assignment_start() {
            self.error_at_current(
                "missing_loop_head",
                "for needs a condition or a generator before its body; write 'for true { ... }' for a loop that stops only at 'break'",
            );
            return None;
        }
        let checkpoint = self.checkpoint();
        if let Some(pattern) = self.parse_pattern()
            && self.match_token(TokenKind::LeftArrow)
        {
            let iterable = self.parse_expr_without_trailing_block_call()?;
            return Some(LoopHead::Generator(Self::for_binding_from_pattern(
                pattern, iterable,
            )));
        }
        self.restore(checkpoint);
        // The condition is read like an `if` condition, so a unary prefix at a
        // line end continues it and a malformed one drops the body with it.
        let end = self.scan_if_condition_expr_end(self.index);
        let Some(condition) = self.parse_condition_expr_until(end) else {
            self.discard_condition_body();
            return None;
        };
        Some(LoopHead::Condition(condition))
    }

    /// A plain name or `_` binds the element directly, as before; any other
    /// pattern destructures it and must be irrefutable for the element type.
    fn for_binding_from_pattern(pattern: Pattern, iterable: Expr) -> ForBinding {
        let span = pattern.span().cover(iterable.span());
        let plain = match &pattern {
            Pattern::Binding { name, span, .. } => Some((name.clone(), *span)),
            Pattern::Wildcard { span } => Some(("_".to_string(), *span)),
            _ => None,
        };
        match plain {
            Some((name, binding_span)) => ForBinding {
                span,
                bindings: vec![Binding {
                    name,
                    field_name: None,
                    ty: None,
                    mutable: false,
                    span: binding_span,
                }],
                destructure: None,
                pattern: None,
                iterable: Some(iterable),
                values: Vec::new(),
            },
            None => ForBinding {
                span,
                bindings: Vec::new(),
                destructure: None,
                pattern: Some(pattern),
                iterable: Some(iterable),
                values: Vec::new(),
            },
        }
    }

    /// A braced body, or `do` followed by one statement or a block.
    fn parse_loop_body(&mut self) -> Option<Block> {
        self.skip_newlines();
        if self.match_keyword(Keyword::Do) {
            return self.parse_block_or_inline_stmt_body("do");
        }
        if self.at(TokenKind::LBrace) {
            return self.parse_block();
        }
        self.error_at_current(
            "for_body_required",
            "expected 'do' or a '{ ... }' block after the loop head",
        );
        None
    }

    pub(super) fn parse_match_stmt(&mut self) -> Option<MatchStmt> {
        let start = self.consume_keyword(Keyword::Match, "expected 'match'")?;
        if self.at(TokenKind::LBrace) {
            self.error_missing_match_value();
            return None;
        }
        let value = self.parse_expr_without_trailing_block_call()?;
        let (cases, end) = self.parse_match_cases()?;
        Some(MatchStmt {
            value,
            cases,
            span: start.cover(end),
        })
    }

    pub(super) fn parse_match_cases(&mut self) -> Option<(Vec<MatchCase>, Span)> {
        if !self.at(TokenKind::LBrace) {
            self.error_at_current(
                "unexpected_token",
                format!(
                    "expected end of expression, got {}",
                    self.next_significant_token_string()
                ),
            );
            return None;
        }
        self.consume(TokenKind::LBrace, "expected '{' after match value")?;
        self.skip_newlines();
        let mut cases = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            if !self.at_keyword(Keyword::Case) {
                self.error_at_current(
                    "unexpected_token",
                    format!(
                        "expected 'case' before match pattern, got {}",
                        self.next_significant_token_string()
                    ),
                );
                return None;
            }
            self.consume_keyword(Keyword::Case, "expected 'case' before match pattern")?;
            let mut patterns = vec![self.parse_match_pattern()?];
            while self.match_token(TokenKind::Pipe) {
                patterns.push(self.parse_match_pattern()?);
            }
            let guard = if self.match_keyword(Keyword::If) {
                Some(self.parse_match_guard_expr()?)
            } else {
                None
            };
            self.consume(TokenKind::FatArrow, "expected '=>' after match pattern")?;
            let body = self.parse_match_case_body()?;
            let end = match &body {
                MatchCaseBody::Block(block) => block.span,
                MatchCaseBody::Expr(expr) => expr.span(),
            };
            let alternative_count = patterns.len();
            for (index, pattern) in patterns.into_iter().enumerate() {
                cases.push(MatchCase {
                    span: pattern.span().cover(end),
                    pattern,
                    guard: guard.clone(),
                    body: body.clone(),
                    remaining_alternatives: alternative_count - index - 1,
                });
            }
            self.skip_newlines();
        }
        let end = self.consume(TokenKind::RBrace, "expected '}' after match cases")?;
        Some((cases, end))
    }

    fn parse_match_case_body(&mut self) -> Option<MatchCaseBody> {
        self.skip_newlines();
        if self.at_match_case_body_boundary() {
            self.error_at_current(
                "expected_match_case_body",
                "expected expression after '=>'; use '()' for a Unit-valued match case",
            );
            return None;
        }

        if self.at(TokenKind::LBrace) {
            return self
                .parse_expression_brace_body_with_continuation()
                .map(|body| match body {
                    ExpressionBraceBody::Expression(expr) => MatchCaseBody::Expr(expr),
                    ExpressionBraceBody::Block(block) => MatchCaseBody::Block(block),
                });
        }

        let checkpoint = self.checkpoint();
        if let Some(expr) = self.parse_expr() {
            if self.at_match_case_body_boundary() {
                return Some(MatchCaseBody::Expr(expr));
            }
        }
        self.restore(checkpoint);

        let stmt = self.parse_stmt()?;
        match stmt {
            Stmt::Expr(expr_stmt) => Some(MatchCaseBody::Expr(expr_stmt.expr)),
            other => {
                let span = other.span();
                Some(MatchCaseBody::Block(Block {
                    statements: vec![other],
                    span,
                }))
            }
        }
    }

    pub(super) fn parse_return_stmt(&mut self) -> Option<ReturnStmt> {
        let start = self.consume_keyword(Keyword::Return, "expected 'return'")?;
        if self.return_expr_value_is_omitted() {
            return Some(ReturnStmt {
                value: None,
                span: start,
            });
        }
        let value = self.parse_expr()?;
        let end = value.span();
        Some(ReturnStmt {
            value: Some(value),
            span: start.cover(end),
        })
    }

    pub(super) fn parse_break_stmt(&mut self) -> Option<BreakStmt> {
        let span = self.consume_keyword(Keyword::Break, "expected 'break'")?;
        Some(BreakStmt { span })
    }

    pub(super) fn parse_continue_stmt(&mut self) -> Option<ContinueStmt> {
        let span = self.consume_keyword(Keyword::Continue, "expected 'continue'")?;
        Some(ContinueStmt { span })
    }
}
