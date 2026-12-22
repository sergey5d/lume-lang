use super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_type_params(&mut self) -> Option<Vec<TypeParam>> {
        self.parse_generic_clause().map(|clause| clause.params)
    }

    pub(super) fn parse_generic_clause(&mut self) -> Option<ParsedGenericClause> {
        if !self.match_token(TokenKind::LBracket) {
            return Some(ParsedGenericClause::default());
        }
        let mut params = Vec::new();
        let mut conditions = Vec::new();
        self.skip_newlines();
        while !self.at(TokenKind::RBracket) && !self.at(TokenKind::Eof) {
            if self.match_keyword(Keyword::When) {
                self.skip_newlines();
                if self.at(TokenKind::RBracket) {
                    self.error_at_current(
                        "missing_generic_condition",
                        "expected a bound or equality condition after 'when'",
                    );
                    return None;
                }
                loop {
                    if self.match_keyword(Keyword::When) {
                        self.diagnostics.push(Diagnostic::error(
                            "duplicate_when_clause",
                            "a generic clause may contain only one 'when'; separate conditions with commas",
                            self.previous_span(),
                        ));
                    }
                    let left = self.parse_type_ref()?;
                    let start = left.span();
                    if self.match_keyword(Keyword::With) {
                        let bound = self.parse_type_ref()?;
                        let span = start.cover(bound.span());
                        conditions.push(GenericCondition::Bound {
                            subject: left,
                            bound,
                            span,
                        });
                    } else if self.match_token(TokenKind::Eq) {
                        let right = self.parse_type_ref()?;
                        let span = start.cover(right.span());
                        conditions.push(GenericCondition::Equal { left, right, span });
                    } else {
                        self.error_at_current(
                            "invalid_generic_condition",
                            "generic conditions use 'Type with Interface' or 'Left = Right'",
                        );
                        return None;
                    }
                    self.skip_newlines();
                    if !self.match_token(TokenKind::Comma) {
                        break;
                    }
                    self.skip_newlines();
                    if self.at(TokenKind::RBracket) {
                        break;
                    }
                }
                break;
            } else {
                let (name, start) = self.expect_identifier("expected type parameter name")?;
                let mut bounds = Vec::new();
                while self.match_keyword(Keyword::With) {
                    bounds.push(self.parse_type_ref()?);
                }
                let end = bounds.last().map(TypeRef::span).unwrap_or(start);
                params.push(TypeParam {
                    name,
                    reified: true,
                    bounds,
                    span: start.cover(end),
                });
                self.skip_newlines();
                if self.at_keyword(Keyword::When) {
                    continue;
                }
                if !self.match_token(TokenKind::Comma) {
                    break;
                }
                self.skip_newlines();
                if self.at(TokenKind::RBracket) {
                    break;
                }
            }
        }
        self.consume(TokenKind::RBracket, "expected ']' after type parameters")?;
        Some(ParsedGenericClause { params, conditions })
    }

    pub(super) fn parse_param_list(&mut self) -> Option<Vec<Param>> {
        self.consume(TokenKind::LParen, "expected '(' before parameter list")?;
        let mut params = Vec::new();
        self.skip_newlines();
        if !self.at(TokenKind::RParen) {
            loop {
                let prefix_vararg = if self.match_keyword(Keyword::Vararg) {
                    let span = self.previous_span();
                    self.diagnostics.push(Diagnostic::error(
                        "invalid_variadic_param",
                        "vararg must follow the parameter type, like 'args [T] vararg'",
                        span,
                    ));
                    Some(span)
                } else {
                    None
                };
                let (name, start) = self.expect_identifier("expected parameter name")?;
                if self.at(TokenKind::FatArrow) {
                    self.error_at_current(
                        "by_name_parameter",
                        "by-name parameters are not supported; use 'name fn -> T' and pass an explicit lambda such as '{ => expression }'",
                    );
                    return None;
                }
                let ty = if self.can_start_type_ref() {
                    Some(self.parse_type_ref()?)
                } else {
                    None
                };
                let postfix_vararg = self.match_keyword(Keyword::Vararg);
                let postfix_span = postfix_vararg.then(|| self.previous_span());
                let variadic = prefix_vararg.is_some() || postfix_vararg;
                let initializer = if self.match_token(TokenKind::Eq) {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                let end = initializer
                    .as_ref()
                    .map(Expr::span)
                    .or(postfix_span)
                    .or_else(|| ty.as_ref().map(TypeRef::span))
                    .unwrap_or(start);
                let span = prefix_vararg.unwrap_or(start).cover(end);
                params.push(Param {
                    name,
                    ty,
                    initializer,
                    variadic,
                    span,
                });
                self.skip_newlines();
                if !self.match_token(TokenKind::Comma) {
                    break;
                }
                self.skip_newlines();
                if self.at(TokenKind::RParen) {
                    break;
                }
            }
        }
        self.consume(TokenKind::RParen, "expected ')' after parameters")?;
        Some(params)
    }

    /// Parses the return type after an explicit `->`, which the caller has
    /// consumed. The type may start on the next line.
    pub(super) fn parse_arrow_return_type(&mut self) -> Option<TypeRef> {
        self.skip_newlines();
        if !self.can_start_type_ref() {
            self.error_at_current(
                "missing_return_type",
                "expected a return type after '->', as in 'fn name(...) -> Str'",
            );
            return None;
        }
        self.parse_type_ref()
    }

    /// Parses a return type written without `->`, the retired spelling that
    /// `missing_return_arrow` reports. It never continues onto the next line:
    /// a declaration ends at the newline and whatever follows, `fn name` or a
    /// getter `name -> Type`, is the next member.
    pub(super) fn parse_optional_return_type(&mut self) -> Option<TypeRef> {
        if self.at(TokenKind::Newline) {
            return None;
        }
        if self.can_start_type_ref() {
            let checkpoint = self.checkpoint();
            let ty = self.parse_type_ref();
            if ty.is_none() {
                self.restore(checkpoint);
            }
            ty
        } else {
            None
        }
    }

    /// A return type written directly after the parameter list, without
    /// `->`. Reported as `missing_return_arrow`; the type is still parsed so
    /// the rest of the declaration and later checks run.
    pub(super) fn parse_return_type_without_arrow(
        &mut self,
        name: &str,
        has_params: bool,
    ) -> Option<TypeRef> {
        let ty = self.parse_optional_return_type()?;
        let shape = if has_params { "(...)" } else { "" };
        let message = format!(
            "return types follow '->'; write `fn {name}{shape} -> Type`, or omit the type for a function that returns Unit"
        );
        self.diagnostics.push(Diagnostic::error(
            "missing_return_arrow",
            message,
            ty.span(),
        ));
        Some(ty)
    }

    pub(super) fn parse_type_ref_list(&mut self) -> Option<Vec<TypeRef>> {
        let mut refs = vec![self.parse_type_ref()?];
        while self.match_token(TokenKind::Comma) {
            self.skip_newlines();
            if self.at(TokenKind::LBrace) {
                break;
            }
            refs.push(self.parse_type_ref()?);
        }
        Some(refs)
    }

    pub(super) fn parse_interface_ref_list_after_with(&mut self) -> Option<Vec<TypeRef>> {
        let mut refs = self.parse_type_ref_list()?;
        while self.match_keyword(Keyword::With) {
            self.diagnostics.push(Diagnostic::error(
                "repeated_interface_with",
                "interface lists use one 'with' followed by comma-separated types",
                self.previous_span(),
            ));
            refs.extend(self.parse_type_ref_list()?);
        }
        Some(refs)
    }

    pub(super) fn parse_type_ref(&mut self) -> Option<TypeRef> {
        let first = self.parse_non_union_type_ref()?;
        if !self.match_token(TokenKind::Pipe) {
            return Some(first);
        }

        let start = first.span();
        let mut members = vec![first];
        loop {
            members.push(self.parse_non_union_type_ref()?);
            if !self.match_token(TokenKind::Pipe) {
                break;
            }
        }
        let span = start.cover(members.last().expect("union has members").span());
        Some(TypeRef::Union { members, span })
    }

    fn parse_non_union_type_ref(&mut self) -> Option<TypeRef> {
        self.skip_newlines();
        let left = if self.at_keyword(Keyword::Fn) {
            self.parse_function_type_ref()?
        } else if self.at(TokenKind::LParen) {
            self.parse_parenthesized_or_function_type_ref()?
        } else {
            self.parse_primary_type_ref()?
        };
        let left = self.parse_optional_type_suffix(left);
        if self.at(TokenKind::FatArrow) {
            self.error_at_current(
                "invalid_function_type",
                "function types use 'fn(...) -> T'; write 'fn(T) -> U'",
            );
            self.advance();
            let ret = self.parse_type_ref()?;
            let span = left.span().cover(ret.span());
            return Some(TypeRef::Function {
                params: vec![left],
                ret: Box::new(ret),
                span,
            });
        }
        Some(left)
    }

    pub(super) fn parse_pattern_type_ref(&mut self) -> Option<TypeRef> {
        self.skip_newlines();
        let ty = if self.at_keyword(Keyword::Fn) {
            self.parse_function_type_ref()?
        } else if self.at(TokenKind::LParen) {
            self.parse_parenthesized_or_function_type_ref()?
        } else {
            self.parse_primary_type_ref()?
        };
        Some(self.parse_optional_type_suffix(ty))
    }

    fn parse_optional_type_suffix(&mut self, ty: TypeRef) -> TypeRef {
        if self.match_token(TokenKind::QuestionQuestion) {
            self.diagnostics.push(Diagnostic::error(
                "double_optional_type",
                "'??' is the extract-or-fallback operator and cannot form an optional type; write 'Option[Int?]' for a nested optional type",
                ty.span().cover(self.previous_span()),
            ));
            return ty;
        }
        if !self.match_token(TokenKind::Question) {
            return ty;
        }

        let span = ty.span().cover(self.previous_span());
        let optional = TypeRef::Named {
            name: "Option".to_string(),
            args: vec![ty],
            span,
        };
        if self.match_token(TokenKind::Question) || self.match_token(TokenKind::QuestionQuestion) {
            self.diagnostics.push(Diagnostic::error(
                "double_optional_type",
                "optional shorthand may be used only once; write 'Option[Int?]' for a nested optional type",
                span.cover(self.previous_span()),
            ));
        }
        optional
    }

    fn parse_function_type_ref(&mut self) -> Option<TypeRef> {
        self.match_keyword(Keyword::Fn);
        let start = self.previous_span();
        // `fn -> Str` is the zero-parameter form and a bare `fn` returns
        // `Unit`; `fn() -> Str` and `fn()` are accepted and formatted to them.
        if !self.at(TokenKind::LParen) {
            let ret = if self.match_token(TokenKind::Arrow) {
                self.parse_arrow_return_type()?
            } else if self.at_return_type_without_arrow(start) {
                self.parse_function_type_return_without_arrow()?
            } else {
                Self::unit_type_ref(start)
            };
            let span = start.cover(ret.span());
            return Some(TypeRef::Function {
                params: Vec::new(),
                ret: Box::new(ret),
                span,
            });
        }
        self.advance();
        self.skip_newlines();

        let mut params = Vec::new();
        if !self.at(TokenKind::RParen) {
            loop {
                self.skip_named_function_type_parameter();
                params.push(self.parse_type_ref()?);
                self.skip_newlines();
                if !self.match_token(TokenKind::Comma) {
                    break;
                }
                self.skip_newlines();
                if self.at(TokenKind::RParen) {
                    break;
                }
            }
        }
        self.consume(
            TokenKind::RParen,
            "expected ')' after function parameter types",
        )?;
        let close = self.previous_span();

        if self.match_token(TokenKind::Arrow) {
            let ret = self.parse_arrow_return_type()?;
            let span = start.cover(ret.span());
            return Some(TypeRef::Function {
                params,
                ret: Box::new(ret),
                span,
            });
        }
        if self.at(TokenKind::FatArrow) {
            self.error_at_current(
                "invalid_function_type",
                "function types use '->' before the return type; write 'fn(...) -> T'",
            );
            return None;
        }
        let ret = if self.at_return_type_without_arrow(close) {
            self.parse_function_type_return_without_arrow()?
        } else {
            Self::unit_type_ref(start.cover(close))
        };
        let span = start.cover(ret.span());
        Some(TypeRef::Function {
            params,
            ret: Box::new(ret),
            span,
        })
    }

    /// `fn(Int) Str` / `fn Str` names a return type right after the parameter
    /// list without `->`. It is recognized, and reported, only when a type
    /// (a name, `shape`, `fn` or `[`) follows on the same line, so that a bare
    /// `fn` or `fn(Int)` followed by `=`, `)`, `{`, a line break or anything
    /// else means a `Unit` callable.
    fn at_return_type_without_arrow(&self, previous: Span) -> bool {
        matches!(
            self.current_kind(),
            TokenKind::Identifier
                | TokenKind::Keyword(Keyword::Shape)
                | TokenKind::Keyword(Keyword::Fn)
                | TokenKind::LBracket
        ) && self.current_span().start_pos.line == previous.end_pos.line
    }

    /// Parses the return type of `fn(Int) Str` and reports the missing `->`.
    fn parse_function_type_return_without_arrow(&mut self) -> Option<TypeRef> {
        let ret = self.parse_type_ref()?;
        self.diagnostics.push(Diagnostic::error(
            "invalid_function_type",
            "function types use '->' before the return type; write 'fn(Int) -> Str' or 'fn -> Str'",
            ret.span(),
        ));
        Some(ret)
    }

    /// The `Unit` a bare `fn` or `fn(...)` type returns. Its span is the
    /// type's own, so the formatter can tell it from a written `Unit`.
    fn unit_type_ref(span: Span) -> TypeRef {
        TypeRef::Named {
            name: "Unit".to_string(),
            args: Vec::new(),
            span,
        }
    }

    fn parse_parenthesized_or_function_type_ref(&mut self) -> Option<TypeRef> {
        let start = self.consume(TokenKind::LParen, "expected '('")?;
        self.skip_newlines();
        let mut fields = Vec::new();
        let mut singleton_comma = None;
        if !self.at(TokenKind::RParen) {
            fields.push(self.parse_parenthesized_type_field()?);
            while self.match_token(TokenKind::Comma) {
                if fields.len() == 1 {
                    singleton_comma = Some(self.previous_span());
                }
                self.skip_newlines();
                if self.at(TokenKind::RParen) {
                    break;
                }
                fields.push(self.parse_parenthesized_type_field()?);
                singleton_comma = None;
            }
        }
        let end = self.consume(TokenKind::RParen, "expected ')' after parenthesized type")?;

        if self.match_token(TokenKind::FatArrow) {
            self.diagnostics.push(Diagnostic::error(
                "parenthesized_function_type",
                "function types use 'fn(...) -> T'; replace the parenthesized parameter-type form",
                start.cover(self.previous_span()),
            ));
            let ret = self.parse_type_ref()?;
            return Some(TypeRef::Function {
                params: fields.into_iter().map(|field| field.ty).collect(),
                ret: Box::new(ret.clone()),
                span: start.cover(ret.span()),
            });
        }

        if fields.len() == 1 {
            if let Some(comma) = singleton_comma {
                self.diagnostics.push(Diagnostic::error(
                    "unexpected_token",
                    "a parenthesized type groups one type; remove the trailing comma",
                    comma,
                ));
            }
            return Some(fields.into_iter().next()?.ty);
        }
        self.diagnostics.push(
            Diagnostic::error(
                "tuple_type",
                "Lume has no tuple types; write 'Pair[A, B]' for a pair, or a shape with named fields",
                start.cover(end),
            )
            .with_help("a parenthesized type groups one type; parameter lists belong to callables"),
        );
        fields.into_iter().next().map(|field| field.ty)
    }

    /// `fn(q Quote) Unit` names a parameter inside a function type. Reports it
    /// and skips the name so the type still parses and later checks still run.
    fn skip_named_function_type_parameter(&mut self) {
        if !self.at(TokenKind::Identifier) {
            return;
        }
        let Some(next) = self.tokens.get(self.index + 1) else {
            return;
        };
        let names_parameter = matches!(
            next.kind,
            TokenKind::Identifier | TokenKind::LBrace | TokenKind::LParen
        ) || (next.kind == TokenKind::Keyword(Keyword::Fn)
            && self
                .tokens
                .get(self.index + 2)
                .is_some_and(|token| token.kind == TokenKind::LParen));
        if !names_parameter {
            return;
        }
        let name = self.current().lexeme.clone();
        let ty = if next.kind == TokenKind::Identifier {
            next.lexeme.clone()
        } else {
            "T".to_string()
        };
        self.error_at_current(
            "invalid_function_type",
            format!(
                "function types list parameter types only; write 'fn({ty}) ...', not 'fn({name} {ty}) ...'. To name the parameter, declare a local function 'fn name({name} {ty}) ...' or write a lambda '{name} => ...'"
            ),
        );
        self.advance();
    }

    pub(super) fn parse_primary_type_ref(&mut self) -> Option<TypeRef> {
        self.skip_newlines();
        if self.at_keyword(Keyword::Fn) {
            return self.parse_function_type_ref();
        }
        if self.match_keyword(Keyword::Shape) {
            let start = self.previous_span();
            self.diagnostics.push(Diagnostic::error(
                "anonymous_shape_type_prefix",
                "anonymous shape types use bare braces; write '{ ... }' without 'shape'",
                start,
            ));
            self.skip_newlines();
            self.consume(TokenKind::LBrace, "expected '{' after 'shape'")?;
            return self.finish_anonymous_shape_type_ref(start);
        }
        if self.match_token(TokenKind::LBracket) {
            let start = self.previous_span();
            let first = self.parse_type_ref()?;
            if self.match_token(TokenKind::Colon) {
                let value = self.parse_type_ref()?;
                let end = self.consume(TokenKind::RBracket, "expected ']' after map type")?;
                return Some(TypeRef::Named {
                    name: "Map".to_string(),
                    args: vec![first, value],
                    span: start.cover(end),
                });
            }
            if self.at(TokenKind::Comma) {
                // `[A, B]` is not a type: brackets hold one element type or a
                // key and value. The pair type is spelled `Pair[A, B]`; the
                // first two elements recover as one so later checks continue.
                let mut elements = vec![first];
                while self.match_token(TokenKind::Comma) {
                    self.skip_newlines();
                    if self.at(TokenKind::RBracket) {
                        break;
                    }
                    elements.push(self.parse_type_ref()?);
                }
                let end = self.consume(TokenKind::RBracket, "expected ']' after bracket type")?;
                let span = start.cover(end);
                let message = if elements.len() == 2 {
                    "brackets hold one element type `[T]` or a key and value `[K: V]`; a pair type is written `Pair[A, B]`"
                } else {
                    "brackets hold one element type `[T]` or a key and value `[K: V]`; a pair type is written `Pair[A, B]`, and three or more values need a shape with named fields"
                };
                self.diagnostics
                    .push(Diagnostic::error("bracket_type_elements", message, span));
                let mut elements = elements.into_iter();
                let first = elements.next().expect("first bracket element");
                let second = elements.next().expect("second bracket element");
                return Some(TypeRef::Named {
                    name: "Pair".to_string(),
                    args: vec![first, second],
                    span,
                });
            }
            let end = self.consume(TokenKind::RBracket, "expected ']' after vector type")?;
            return Some(TypeRef::Named {
                name: "Vector".to_string(),
                args: vec![first],
                span: start.cover(end),
            });
        }
        if self.match_token(TokenKind::LBrace) {
            let start = self.previous_span();
            return self.finish_anonymous_shape_type_ref(start);
        }
        if self.at(TokenKind::LParen) {
            return self.parse_parenthesized_or_function_type_ref();
        }
        if self.is_placeholder_identifier() {
            let span = self.current_span();
            self.advance();
            return Some(TypeRef::Wildcard { span });
        }

        let (first, start) = self.expect_identifier("expected type name")?;
        let mut path = vec![first];
        let mut end = start;
        while self.match_token(TokenKind::Dot) {
            let (segment, segment_span) = self.expect_identifier("expected type name after '.'")?;
            path.push(segment);
            end = segment_span;
        }
        let name = path.join(".");
        let mut args = Vec::new();
        if self.match_token(TokenKind::LBracket) {
            self.skip_newlines();
            if !self.at(TokenKind::RBracket) {
                args.push(self.parse_type_ref()?);
                while self.match_token(TokenKind::Comma) {
                    self.skip_newlines();
                    if self.at(TokenKind::RBracket) {
                        break;
                    }
                    args.push(self.parse_type_ref()?);
                }
            }
            end = self.consume(TokenKind::RBracket, "expected ']' after type arguments")?;
        }
        Some(TypeRef::Named {
            name,
            args,
            span: start.cover(end),
        })
    }

    pub(super) fn finish_anonymous_shape_type_ref(&mut self, start: Span) -> Option<TypeRef> {
        self.skip_newlines();
        let mut fields = Vec::new();
        if !self.at(TokenKind::RBrace) {
            loop {
                let (name, name_span) = self.expect_data_name("expected shape field name")?;
                let ty = self.parse_type_ref()?;
                let span = name_span.cover(ty.span());
                fields.push(RecordTypeField { name, ty, span });
                let separated_by_newline = self.at(TokenKind::Newline);
                self.skip_newlines();
                if self.match_token(TokenKind::Comma) {
                    self.skip_newlines();
                    if self.at(TokenKind::RBrace) {
                        break;
                    }
                    continue;
                }
                if separated_by_newline && !self.at(TokenKind::RBrace) {
                    continue;
                }
                if !self.at(TokenKind::RBrace) {
                    break;
                }
                break;
            }
        }
        let end = self.consume(TokenKind::RBrace, "expected '}' after anonymous shape type")?;
        if fields.is_empty() {
            self.diagnostics.push(Diagnostic::error(
                "empty_shape_type",
                "anonymous shape type '{}' declares no fields; fieldless data is Unit",
                start.cover(end),
            ));
        }
        Some(TypeRef::Record {
            fields,
            span: start.cover(end),
        })
    }

    pub(super) fn parse_parenthesized_type_field(&mut self) -> Option<TupleTypeField> {
        if self.at(TokenKind::Identifier) && self.at_next(TokenKind::Identifier) {
            let name_span = self.current_span();
            self.error_at_current(
                "invalid_parenthesized_type_field",
                "a parenthesized type has no field names; use the anonymous shape type '{ name Type }'",
            );
            self.advance();
            let ty = self.parse_type_ref()?;
            let span = name_span.cover(ty.span());
            return Some(TupleTypeField { ty, span });
        }
        let ty = self.parse_type_ref()?;
        let span = ty.span();
        Some(TupleTypeField { ty, span })
    }

    pub(super) fn can_start_type_ref(&self) -> bool {
        // In type position `fn` always starts a function type (`fn(Int) -> Str`,
        // `fn -> Str`, or a bare `fn` / `fn(Int)` returning `Unit`).
        // Callers that may sit at the start of a line (see
        // `parse_optional_return_type`) rule out `fn name` declarations.
        matches!(
            self.current_kind(),
            TokenKind::Identifier
                | TokenKind::Keyword(Keyword::Shape)
                | TokenKind::Keyword(Keyword::Fn)
                | TokenKind::LParen
                | TokenKind::LBrace
                | TokenKind::LBracket
        )
    }

    pub(super) fn parse_path_string(&mut self) -> Option<String> {
        let (first, _) = self.expect_identifier("expected path segment")?;
        let mut path = first;
        while self.match_token(TokenKind::Slash) {
            let (segment, _) = self.expect_identifier("expected path segment after '/'")?;
            path.push('/');
            path.push_str(&segment);
        }
        Some(path)
    }
}

#[derive(Debug, Default)]
pub(super) struct ParsedGenericClause {
    pub params: Vec<TypeParam>,
    pub conditions: Vec<GenericCondition>,
}
