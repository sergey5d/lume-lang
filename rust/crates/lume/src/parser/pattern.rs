use super::*;

impl<'a> Parser<'a> {
    pub(super) fn wrap_extract_pattern(&self, pattern: Pattern) -> Pattern {
        let span = pattern.span();
        Pattern::Extract {
            inner: Box::new(pattern),
            span,
        }
    }

    pub(super) fn pattern_contains_extract(pattern: &Pattern) -> bool {
        match pattern {
            Pattern::Extract { .. } => true,
            Pattern::Alias { inner, .. } => Self::pattern_contains_extract(inner),
            Pattern::Tuple { elements, .. } | Pattern::List { elements, .. } => {
                elements.iter().any(Self::pattern_contains_extract)
            }
            Pattern::Record { fields, .. } => fields
                .iter()
                .any(|field| Self::pattern_contains_extract(&field.pattern)),
            Pattern::Constructor { args, .. } => args.iter().any(Self::pattern_contains_extract),
            Pattern::Wildcard { .. }
            | Pattern::Binding { .. }
            | Pattern::Type { .. }
            | Pattern::Literal { .. } => false,
        }
    }

    pub(super) fn parse_refutable_pattern_head(
        &mut self,
        owner: &'static str,
    ) -> Option<(Pattern, &'static str)> {
        let pattern = self.parse_pattern()?;
        if self.match_token(TokenKind::Eq) {
            return Some((pattern, "="));
        }
        if self.match_token(TokenKind::LeftArrow) {
            return Some((self.wrap_extract_pattern(pattern), "<-"));
        }

        let message = match owner {
            "if let" => "expected '=' or '<-' after if pattern",
            "while let" => "expected '=' or '<-' after while pattern",
            "let" => "expected '=' or '<-' after let pattern",
            _ => "expected '=' or '<-' after pattern",
        };
        self.error_at_current("unexpected_token", message);
        None
    }

    pub(super) fn parse_refutable_clause(
        &mut self,
        owner: &'static str,
    ) -> Option<RefutableClause> {
        let (pattern, _) = self.parse_refutable_pattern_head(owner)?;
        let value = self.parse_expr_without_trailing_block_call()?;
        let span = pattern.span().cover(value.span());
        Some(RefutableClause {
            pattern,
            value,
            span,
        })
    }

    pub(super) fn parse_if_condition_refutable_clause(
        &mut self,
        owner: &'static str,
    ) -> Option<RefutableClause> {
        let (pattern, _) = self.parse_refutable_pattern_head(owner)?;
        let value = self.parse_if_condition_let_value()?;
        let span = pattern.span().cover(value.span());
        Some(RefutableClause {
            pattern,
            value,
            span,
        })
    }

    pub(super) fn parse_refutable_clause_block(
        &mut self,
        owner: &'static str,
    ) -> Option<(Vec<RefutableClause>, Span)> {
        let open_message = match owner {
            "if let" => "expected '{' after if let",
            "let" => "expected '{' after let",
            _ => "expected '{' before clause block",
        };
        let open = self.consume(TokenKind::LBrace, open_message)?;
        self.skip_newlines();
        let mut clauses = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            clauses.push(self.parse_refutable_clause(owner)?);
            self.skip_newlines();
        }
        if clauses.is_empty() {
            self.error_at_current(
                "unexpected_token",
                format!(
                    "{owner} clause block must contain at least one 'PATTERN = value' or 'PATTERN <- value' clause"
                ),
            );
            return None;
        }
        let close_message = match owner {
            "if let" => "expected '}' after if let clause block",
            "let" => "expected '}' after let clause block",
            _ => "expected '}' after clause block",
        };
        let close = self.consume(TokenKind::RBrace, close_message)?;
        Some((clauses, open.cover(close)))
    }

    pub(super) fn parse_condition_clauses(
        &mut self,
        owner: &'static str,
    ) -> Option<Vec<IfConditionClause>> {
        let let_owner = if owner == "while" {
            "while let"
        } else {
            "if let"
        };
        let mut clauses = Vec::new();
        let mut has_extraction_clause = false;
        let mut ungrouped_disjunctions = Vec::new();
        loop {
            if self.match_keyword(Keyword::Let) {
                has_extraction_clause = true;
                if self.at(TokenKind::LBrace) && !self.is_headless_record_pattern_assignment_start()
                {
                    // Grouped clause blocks are a `let ... else` form only. The block is
                    // still consumed so the body parses and no follow-on errors appear.
                    let (grouped, block_span) = self.parse_refutable_clause_block(let_owner)?;
                    self.diagnostics.push(Diagnostic::error(
                        "grouped_condition_clauses",
                        Self::grouped_condition_clauses_message(owner, grouped.len()),
                        block_span,
                    ));
                    clauses.extend(grouped.into_iter().map(IfConditionClause::Let));
                } else {
                    clauses.push(IfConditionClause::Let(
                        self.parse_if_condition_refutable_clause(let_owner)?,
                    ));
                }
            } else if self.pattern_followed_by_refutable_operator(self.index) {
                self.error_at_current(
                    "unexpected_token",
                    format!(
                        "pattern matches in '{owner}' require 'let'; use '{owner} let Pattern = value {{ ... }}' or '{owner} let Pattern <- value {{ ... }}'"
                    ),
                );
                return None;
            } else {
                let start = self.index;
                let end = self.scan_if_condition_expr_end(start);
                if let Some(span) = self.find_top_level_or(start, end) {
                    ungrouped_disjunctions.push(span);
                }
                clauses.push(IfConditionClause::Expr(
                    self.parse_condition_expr_until(end)?,
                ));
            }

            if !self.match_token(TokenKind::AndAnd) {
                break;
            }
            self.skip_newlines();
        }
        if has_extraction_clause {
            for span in ungrouped_disjunctions {
                self.diagnostics.push(Diagnostic::error(
                    "ambiguous_condition_grouping",
                    "disjunctions in conditions with extraction clauses must be parenthesized; group the '||' expression to make the sequential clause boundary explicit",
                    span,
                ));
            }
        }
        Some(clauses)
    }

    fn grouped_condition_clauses_message(owner: &str, clause_count: usize) -> String {
        if clause_count == 1 {
            format!(
                "'{owner}' conditions have no grouped 'let {{ ... }}' form; write the single clause as '{owner} let PATTERN <- value'"
            )
        } else {
            format!(
                "'{owner}' conditions have no grouped 'let {{ ... }}' form; chain the clauses with '&&': '{owner} let a <- first && let b <- second'"
            )
        }
    }

    fn parse_if_condition_let_value(&mut self) -> Option<Expr> {
        self.skip_newlines();
        let end = self.scan_if_condition_let_value_end(self.index);
        self.parse_condition_expr_until(end)
    }

    pub(super) fn parse_condition_expr_until(&mut self, end: usize) -> Option<Expr> {
        if end == self.index {
            self.error_at_current("expected_expression", "expected expression");
            return None;
        }

        let mut owned = self.tokens[self.index..end].to_vec();
        let eof_span = owned
            .last()
            .map(|token| token.span)
            .unwrap_or_else(|| self.current_span());
        owned.push(Token {
            kind: TokenKind::Eof,
            lexeme: String::new(),
            span: eof_span,
        });

        let mut parser = Parser {
            tokens: &owned,
            index: 0,
            diagnostics: Vec::new(),
            allow_trailing_block_call: false,
            type_path: self.type_path.clone(),
            nested_items: Vec::new(),
        };
        // The slice parser's diagnostics are the only record of a malformed
        // condition; a failure must still report them, and the caller then
        // stands at the body so it can be discarded with the statement.
        let expr = parser.parse_expr();
        let consumed = parser.index;
        self.diagnostics.extend(parser.diagnostics);
        if expr.is_none() {
            self.index = end;
        } else {
            self.index += consumed;
        }
        expr
    }

    pub(super) fn parse_match_guard_expr(&mut self) -> Option<Expr> {
        let end = self.scan_match_guard_expr_end(self.index);
        if end == self.index {
            self.error_at_current("expected_expression", "expected match guard expression");
            return None;
        }

        let mut owned = self.tokens[self.index..end].to_vec();
        let eof_span = owned
            .last()
            .map(|token| token.span)
            .unwrap_or_else(|| self.current_span());
        owned.push(Token {
            kind: TokenKind::Eof,
            lexeme: String::new(),
            span: eof_span,
        });

        let mut parser = Parser {
            tokens: &owned,
            index: 0,
            diagnostics: Vec::new(),
            allow_trailing_block_call: self.allow_trailing_block_call,
            type_path: self.type_path.clone(),
            nested_items: Vec::new(),
        };
        let expr = parser.parse_expr();
        parser.skip_newlines();
        if expr.is_some() && !parser.at(TokenKind::Eof) {
            parser.error_at_current(
                "unexpected_token",
                format!(
                    "expected end of match guard expression, got {}",
                    parser.current_token_string()
                ),
            );
        }
        self.diagnostics.extend(parser.diagnostics);
        self.index = end;
        expr
    }

    pub(super) fn parse_pattern(&mut self) -> Option<Pattern> {
        self.parse_pattern_at_depth(0)
    }

    pub(super) fn parse_match_pattern(&mut self) -> Option<Pattern> {
        let pattern = self.parse_pattern()?;
        Some(match pattern {
            Pattern::Binding { name, span } => Pattern::Constructor {
                path: vec![name],
                args: Vec::new(),
                parenthesized: false,
                option_shorthand: false,
                span,
            },
            other => other,
        })
    }

    pub(super) fn parse_pattern_at_depth(&mut self, depth: usize) -> Option<Pattern> {
        let pattern = self.parse_pattern_primary_at_depth(depth)?;
        if self.match_keyword(Keyword::As) {
            let (name, end) = self.expect_binding_name("expected binding name after 'as'")?;
            let span = pattern.span().cover(end);
            return Some(Pattern::Alias {
                inner: Box::new(pattern),
                name,
                span,
            });
        }
        Some(pattern)
    }

    fn parse_pattern_primary_at_depth(&mut self, depth: usize) -> Option<Pattern> {
        self.skip_newlines();
        match self.current_kind() {
            TokenKind::Identifier if self.is_placeholder_identifier() => {
                let start = self.current_span();
                self.advance();
                if self.binding_type_starts_on_same_line(start)
                    && matches!(
                        self.current_kind(),
                        TokenKind::Identifier | TokenKind::LBrace
                    )
                {
                    let target = self.parse_pattern_type_ref()?;
                    return Some(Pattern::Type {
                        name: None,
                        span: start.cover(target.span()),
                        target,
                    });
                }
                Some(Pattern::Wildcard { span: start })
            }
            TokenKind::Integer => {
                let token = self.current().clone();
                self.advance();
                Some(Pattern::Literal {
                    span: token.span,
                    value: Expr::Integer {
                        raw: token.lexeme,
                        span: token.span,
                    },
                })
            }
            TokenKind::Float => {
                let token = self.current().clone();
                self.advance();
                Some(Pattern::Literal {
                    span: token.span,
                    value: Expr::Float {
                        raw: token.lexeme,
                        span: token.span,
                    },
                })
            }
            TokenKind::Minus => {
                let start = self.current_span();
                self.advance();
                let token = self.current().clone();
                let inner = match token.kind {
                    TokenKind::Decimal => Expr::Decimal {
                        raw: token.lexeme,
                        span: token.span,
                    },
                    TokenKind::Integer => Expr::Integer {
                        raw: token.lexeme,
                        span: token.span,
                    },
                    TokenKind::Float => Expr::Float {
                        raw: token.lexeme,
                        span: token.span,
                    },
                    _ => {
                        self.error_at_current(
                            "expected_pattern",
                            "expected numeric literal after '-' in pattern",
                        );
                        return None;
                    }
                };
                self.advance();
                let span = start.cover(token.span);
                Some(Pattern::Literal {
                    value: Expr::Unary {
                        op: crate::ast::UnaryOp::Neg,
                        expr: Box::new(inner),
                        span,
                    },
                    span,
                })
            }
            TokenKind::Decimal => {
                let token = self.current().clone();
                self.advance();
                Some(Pattern::Literal {
                    span: token.span,
                    value: Expr::Decimal {
                        raw: token.lexeme,
                        span: token.span,
                    },
                })
            }
            TokenKind::Caret => {
                let start = self.current_span();
                self.advance();
                let inner = self.parse_pattern_primary_at_depth(depth + 1)?;
                let span = start.cover(inner.span());
                Some(Pattern::Constructor {
                    path: vec!["Option".to_string(), "Some".to_string()],
                    args: vec![inner],
                    parenthesized: true,
                    option_shorthand: true,
                    span,
                })
            }
            TokenKind::String => {
                let token = self.current().clone();
                self.advance();
                Some(Pattern::Literal {
                    span: token.span,
                    value: Expr::String {
                        raw: token.lexeme,
                        span: token.span,
                    },
                })
            }
            TokenKind::Keyword(Keyword::True) | TokenKind::Keyword(Keyword::False) => {
                let span = self.current_span();
                let value = self.at_keyword(Keyword::True);
                self.advance();
                Some(Pattern::Literal {
                    span,
                    value: Expr::Bool { value, span },
                })
            }
            TokenKind::LParen => {
                let start = self.consume(TokenKind::LParen, "expected '('")?;
                if self.match_token(TokenKind::RParen) {
                    let end = self.previous_span();
                    let span = start.cover(end);
                    self.diagnostics.push(Diagnostic::error(
                        "unit_parentheses",
                        "the Unit pattern is written '{}'; '()' is not a value",
                        span,
                    ));
                    return Some(Pattern::Literal {
                        span,
                        value: Expr::Unit { span },
                    });
                }
                let first = self.parse_pattern_at_depth(depth + 1)?;
                if !self.match_token(TokenKind::Comma) {
                    self.consume(TokenKind::RParen, "expected ')' after pattern")?;
                    return Some(first);
                }
                let first_comma = self.previous_span();
                self.skip_newlines();
                if self.at(TokenKind::RParen) {
                    let end =
                        self.consume(TokenKind::RParen, "expected ')' after positional pattern")?;
                    self.diagnostics.push(
                        Diagnostic::error(
                            "singleton_pattern",
                            "a positional pattern needs at least two elements; '(pattern,)' is invalid",
                            first_comma,
                        )
                        .with_help("remove the trailing comma or add a second element pattern"),
                    );
                    return Some(Pattern::Tuple {
                        elements: vec![first],
                        span: start.cover(end),
                    });
                }
                let mut elements = vec![first];
                loop {
                    elements.push(self.parse_pattern_at_depth(depth + 1)?);
                    if !self.match_token(TokenKind::Comma) {
                        break;
                    }
                    self.skip_newlines();
                    if self.at(TokenKind::RParen) {
                        break;
                    }
                }
                let end =
                    self.consume(TokenKind::RParen, "expected ')' after positional pattern")?;
                Some(Pattern::Tuple {
                    elements,
                    span: start.cover(end),
                })
            }
            TokenKind::LBracket => self.parse_list_pattern(depth),
            TokenKind::LBrace => self.parse_record_pattern(Vec::new(), self.current_span(), depth),
            TokenKind::Identifier => {
                let (name, start) = self.expect_identifier("expected match pattern")?;
                if !looks_like_constructor_pattern(&name)
                    && self.binding_type_starts_on_same_line(start)
                    && matches!(
                        self.current_kind(),
                        TokenKind::Identifier | TokenKind::LBrace
                    )
                {
                    let target = self.parse_pattern_type_ref()?;
                    return Some(Pattern::Type {
                        name: Some(name),
                        span: start.cover(target.span()),
                        target,
                    });
                }
                let mut path = vec![name.clone()];
                let mut end = start;
                while self.match_token(TokenKind::Dot) {
                    let (segment, segment_span) =
                        self.expect_identifier("expected identifier after '.'")?;
                    path.push(segment);
                    end = end.cover(segment_span);
                }
                if self.at(TokenKind::LBrace) {
                    return self.parse_record_pattern(path, start, depth);
                }
                if self.match_token(TokenKind::LParen) {
                    let mut args = Vec::new();
                    if !self.at(TokenKind::RParen) {
                        loop {
                            args.push(self.parse_pattern_at_depth(depth + 1)?);
                            if !self.match_token(TokenKind::Comma) {
                                break;
                            }
                            self.skip_newlines();
                            if self.at(TokenKind::RParen) {
                                break;
                            }
                        }
                    }
                    let close =
                        self.consume(TokenKind::RParen, "expected ')' after constructor pattern")?;
                    self.diagnostics
                        .push(crate::typecheck_diagnostics::parenthesized_pattern(
                            &path,
                            start.cover(close),
                        ));
                    return Some(Pattern::Constructor {
                        path,
                        args,
                        parenthesized: true,
                        option_shorthand: false,
                        span: start.cover(close),
                    });
                }
                if path.len() == 1 && !looks_like_constructor_pattern(&name) {
                    Some(Pattern::Binding { name, span: start })
                } else {
                    Some(Pattern::Constructor {
                        path,
                        args: Vec::new(),
                        parenthesized: false,
                        option_shorthand: false,
                        span: start.cover(end),
                    })
                }
            }
            _ => {
                self.error_at_current("expected_pattern", "expected match pattern");
                None
            }
        }
    }

    fn parse_record_pattern(
        &mut self,
        path: Vec<String>,
        start: Span,
        depth: usize,
    ) -> Option<Pattern> {
        self.consume(TokenKind::LBrace, "expected '{' after record pattern type")?;
        self.skip_newlines();
        if path.is_empty() && self.match_token(TokenKind::RBrace) {
            let span = start.cover(self.previous_span());
            return Some(Pattern::Literal {
                value: Expr::Unit { span },
                span,
            });
        }
        let mut fields = Vec::new();
        let mut names = std::collections::HashSet::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            if self.at(TokenKind::At) {
                self.error_at_current(
                    "unexpected_token",
                    "brace destructuring uses 'field', 'field Type', 'field as local', or 'field Type as local'; use 'field: pattern' for nested matching; '@field' is unsupported",
                );
                return None;
            }
            let (name, name_span) =
                self.expect_data_name("expected field name in record pattern")?;
            if name == "_" {
                self.error_at_current(
                    "unexpected_token",
                    "brace destructuring matches by field name; omit fields you do not need",
                );
                return None;
            }
            let pattern = if self.match_keyword(Keyword::As) {
                let (binding, binding_span) =
                    self.expect_binding_name("expected binding name after 'as'")?;
                Pattern::Binding {
                    name: binding,
                    span: binding_span,
                }
            } else if self.match_token(TokenKind::Colon) {
                self.parse_pattern_at_depth(depth + 1)?
            } else if self.binding_type_starts_on_same_line(name_span) && self.can_start_type_ref()
            {
                let target = self.parse_pattern_type_ref()?;
                let (binding, end) = if self.match_keyword(Keyword::As) {
                    self.expect_binding_name("expected binding name after 'as'")?
                } else {
                    (name.clone(), target.span())
                };
                Pattern::Type {
                    name: Some(binding),
                    span: name_span.cover(end),
                    target,
                }
            } else {
                Pattern::Binding {
                    name: name.clone(),
                    span: name_span,
                }
            };
            let field_span = name_span.cover(pattern.span());
            if !names.insert(name.clone()) {
                self.diagnostics.push(Diagnostic::error(
                    "duplicate_pattern_field",
                    format!("record pattern field '{name}' is listed more than once"),
                    name_span,
                ));
            }
            fields.push(RecordPatternField {
                name,
                pattern,
                span: field_span,
            });

            let separated_by_comma = self.match_token(TokenKind::Comma);
            let separated_by_newline = if !separated_by_comma {
                self.match_token(TokenKind::Newline)
            } else {
                false
            };
            self.skip_newlines();
            if separated_by_newline {
                self.match_token(TokenKind::Comma);
                self.skip_newlines();
            }
            if self.at(TokenKind::RBrace) || self.at(TokenKind::Eof) {
                break;
            }
            if !separated_by_comma && !separated_by_newline {
                self.error_at_current(
                    "unexpected_token",
                    "expected ',' or newline between record pattern fields",
                );
                return None;
            }
        }
        let end = self.consume(TokenKind::RBrace, "expected '}' after record pattern")?;
        Some(Pattern::Record {
            path,
            fields,
            span: start.cover(end),
        })
    }

    fn parse_list_pattern(&mut self, depth: usize) -> Option<Pattern> {
        let start = self.consume(TokenKind::LBracket, "expected '['")?;
        self.skip_newlines();
        let mut elements = Vec::new();
        let mut rest = None;
        if !self.at(TokenKind::RBracket) {
            loop {
                self.skip_newlines();
                if self.match_token(TokenKind::Ellipsis) {
                    let rest_start = self.previous_span();
                    let (name, span) = if self.at(TokenKind::RBracket) {
                        ("_".to_string(), rest_start)
                    } else {
                        let (name, name_span) =
                            self.expect_binding_name("expected rest binding name after '...'")?;
                        (name, rest_start.cover(name_span))
                    };
                    rest = Some(ListPatternRest { name, span });
                    self.skip_newlines();
                    if self.match_token(TokenKind::Comma) {
                        self.skip_newlines();
                    }
                    break;
                }

                elements.push(self.parse_pattern_at_depth(depth + 1)?);
                self.skip_newlines();
                if !self.match_token(TokenKind::Comma) {
                    break;
                }
                self.skip_newlines();
                if self.at(TokenKind::RBracket) {
                    break;
                }
            }
        }
        let end = self.consume(TokenKind::RBracket, "expected ']' after sequence pattern")?;
        Some(Pattern::List {
            elements,
            rest,
            span: start.cover(end),
        })
    }
}

fn looks_like_constructor_pattern(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_uppercase())
}
