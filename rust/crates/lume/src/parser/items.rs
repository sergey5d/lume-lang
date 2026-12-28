use super::types::ParsedGenericClause;
use super::*;

impl<'a> Parser<'a> {
    pub(super) fn parse_module_decl(&mut self) -> Option<ModuleDecl> {
        let start = self.previous_span();
        let name = self.parse_path_string()?;
        let end = self.last_non_newline_span(start);
        Some(ModuleDecl {
            name,
            span: start.cover(end),
        })
    }

    pub(super) fn parse_import_decl(&mut self) -> Option<ImportDecl> {
        let start = self.previous_span();
        let (segments, mut span) = self.parse_import_segments("expected use path")?;
        let mut import = ImportDecl {
            path: String::new(),
            alias: None,
            object_name: None,
            wildcard: false,
            symbols: Vec::new(),
            span: start,
        };

        match self.current_kind() {
            TokenKind::Slash => {
                self.advance();
                match self.current_kind() {
                    TokenKind::Star => {
                        let end = self.current_span();
                        self.advance();
                        import.path = segments.join("/");
                        import.wildcard = true;
                        span = span.cover(end);
                    }
                    TokenKind::LBrace => {
                        self.advance();
                        import.path = segments.join("/");
                        let (symbols, symbols_span) = self.parse_import_symbol_list()?;
                        import.symbols = symbols;
                        span = span.cover(symbols_span);
                    }
                    TokenKind::Identifier => {
                        let (name, name_span) =
                            self.expect_identifier("expected use symbol, '*', or '{' after '/'")?;
                        if self.match_token(TokenKind::Slash) {
                            import.path = segments.join("/");
                            import.object_name = Some(name);
                            if self.match_token(TokenKind::Star) {
                                import.wildcard = true;
                                span = span.cover(self.previous_span());
                            } else if self.match_token(TokenKind::LBrace) {
                                let (symbols, symbols_span) = self.parse_import_symbol_list()?;
                                import.symbols = symbols;
                                span = span.cover(symbols_span);
                            } else {
                                self.error_at_current(
                                    "unexpected_token",
                                    "expected object member use '*', or '{'",
                                );
                                return None;
                            }
                            span = span.cover(name_span);
                        } else {
                            import.path = segments.join("/");
                            let mut symbol = ImportSymbol {
                                name,
                                alias: None,
                                span: name_span,
                            };
                            if self.match_keyword(Keyword::As) {
                                let (alias, alias_span) =
                                    self.expect_identifier("expected alias after 'as'")?;
                                symbol.alias = Some(alias);
                                symbol.span = symbol.span.cover(alias_span);
                            }
                            span = span.cover(symbol.span);
                            import.symbols.push(symbol);
                        }
                    }
                    _ => {
                        self.error_at_current(
                            "unexpected_token",
                            "expected use symbol, '*', or '{' after '/'",
                        );
                        return None;
                    }
                }
            }
            _ => {
                import.path = segments.join("/");
                if self.match_keyword(Keyword::As) {
                    let (alias, alias_span) =
                        self.expect_identifier("expected module alias after 'as'")?;
                    import.alias = Some(alias);
                    span = span.cover(alias_span);
                }
            }
        }

        import.span = start.cover(span);
        Some(import)
    }

    pub(super) fn parse_item(&mut self) -> Option<Item> {
        let annotations = self.parse_annotations()?;
        let explicit_visibility = self.at_visibility_modifier();
        let visibility = if explicit_visibility {
            self.parse_visibility()
        } else {
            Visibility::Private
        };
        match self.current_kind() {
            TokenKind::Keyword(Keyword::Fn) => {
                let function = self.parse_function_decl(annotations, visibility)?;
                Some(Item::Function(function))
            }
            TokenKind::Keyword(Keyword::Type) => {
                self.parse_type_alias_or_union_decl(annotations, visibility)
            }
            TokenKind::Keyword(Keyword::Annotation)
            | TokenKind::Keyword(Keyword::Class)
            | TokenKind::Keyword(Keyword::Shape)
            | TokenKind::Keyword(Keyword::Object)
            | TokenKind::Keyword(Keyword::Mixin)
            | TokenKind::Keyword(Keyword::Interface) => {
                let decl = self.parse_type_decl(annotations, visibility)?;
                Some(Item::Type(decl))
            }
            TokenKind::Keyword(Keyword::Ext) => {
                if !annotations.is_empty() {
                    self.error_at_current(
                        "unexpected_annotation",
                        "ext blocks do not accept annotations",
                    );
                    return None;
                }
                if explicit_visibility {
                    self.error_at_current(
                        "unexpected_visibility",
                        "ext blocks do not accept visibility modifiers",
                    );
                    return None;
                }
                let block = self.parse_extension_block()?;
                Some(Item::Extension(block))
            }
            _ => {
                if self.starts_callable_decl() {
                    let function = self.parse_function_decl(annotations, visibility)?;
                    return Some(Item::Function(function));
                }
                if self.at_keyword(Keyword::Var) {
                    self.error_at_current(
                        "top_level_mutable_binding",
                        "top-level mutable bindings are not allowed; move mutable module state into an object, class instance, or function local",
                    );
                    return None;
                }
                if self.is_binding_start() {
                    if !annotations.is_empty() {
                        self.error_at_current(
                            "unexpected_annotation",
                            "annotations are not supported on bindings yet",
                        );
                        return None;
                    }
                    if let Some(mut stmt) = self.try_parse_binding_stmt() {
                        stmt.visibility = visibility;
                        return Some(Item::Statement(Stmt::Binding(stmt)));
                    }
                }
                if !annotations.is_empty() {
                    self.error_at_current(
                        "unexpected_annotation",
                        "annotations are only valid on declarations",
                    );
                    return None;
                }
                if explicit_visibility {
                    self.error_at_current(
                        "unexpected_visibility",
                        "visibility modifiers are only valid on declarations",
                    );
                    return None;
                }
                self.error_at_current(
                    "unexpected_top_level_statement",
                    "top-level statements are not allowed; move executable code into a function such as 'fn main { ... }'",
                );
                None
            }
        }
    }

    pub(super) fn parse_visibility(&mut self) -> Visibility {
        if self.match_keyword(Keyword::Public) {
            Visibility::Default
        } else if self.match_keyword(Keyword::Internal) {
            Visibility::Internal
        } else if self.match_keyword(Keyword::Private) {
            Visibility::Private
        } else {
            Visibility::Default
        }
    }

    pub(super) fn at_visibility_modifier(&self) -> bool {
        matches!(
            self.current_kind(),
            TokenKind::Keyword(Keyword::Public | Keyword::Internal | Keyword::Private)
        )
    }

    fn parse_type_alias_or_union_decl(
        &mut self,
        annotations: Vec<Annotation>,
        visibility: Visibility,
    ) -> Option<Item> {
        let start = self.consume(
            TokenKind::Keyword(Keyword::Type),
            "expected 'type' before type declaration",
        )?;
        let (simple_name, _) = self.expect_identifier("expected type alias name")?;
        let name = self
            .type_path
            .last()
            .map(|owner| format!("{owner}.{simple_name}"))
            .unwrap_or(simple_name);
        let generic_clause = self.parse_generic_clause()?;
        let union_with_bounds = if self.match_keyword(Keyword::With) {
            self.parse_interface_ref_list_after_with()?
        } else {
            Vec::new()
        };
        self.consume(TokenKind::Eq, "expected '=' after type alias name")?;
        self.skip_newlines();
        let first_variant_annotations = self.parse_annotations()?;
        let removed_type_decl_kind = match self.current_kind() {
            TokenKind::Keyword(Keyword::Annotation) => Some((TypeKind::Annotation, "annotation")),
            TokenKind::Keyword(Keyword::Class) => Some((TypeKind::Class, "class")),
            TokenKind::Keyword(Keyword::Object) => Some((TypeKind::Object, "object")),
            TokenKind::Keyword(Keyword::Interface) => Some((TypeKind::Interface, "interface")),
            TokenKind::Keyword(Keyword::Shape) => Some((TypeKind::Record, "shape")),
            _ => None,
        };
        let removed_type_decl_kind = removed_type_decl_kind.filter(|_| {
            let mut lookahead = self.index + 1;
            while self
                .tokens
                .get(lookahead)
                .is_some_and(|token| token.kind == TokenKind::Newline)
            {
                lookahead += 1;
            }
            matches!(
                self.tokens.get(lookahead).map(|token| token.kind),
                Some(TokenKind::LBrace) | Some(TokenKind::Keyword(Keyword::With))
            )
        });
        if let Some((kind, keyword)) = removed_type_decl_kind {
            self.diagnostics.push(
                Diagnostic::error(
                    "type_alias_declaration",
                    format!(
                        "'type {name} = {keyword} {{ ... }}' does not declare a {keyword}; declare it directly"
                    ),
                    start.cover(self.current_span()),
                )
                .with_help(format!("write '{keyword} {name} {{ ... }}'")),
            );
            if !union_with_bounds.is_empty() {
                self.error_at_current(
                    "invalid_type_alias_bound",
                    "direct declarations place interface bounds after the type name, for example 'class A with Printable { ... }'",
                );
            }
            self.advance();
            let with_bounds = if self.match_keyword(Keyword::With) {
                self.parse_interface_ref_list_after_with()?
            } else {
                Vec::new()
            };
            self.skip_newlines();
            self.consume(
                TokenKind::LBrace,
                "expected '{' after type declaration kind",
            )?;
            self.type_path.push(name.clone());
            let decl = self.finish_type_decl_body(
                annotations.clone(),
                visibility,
                kind,
                name,
                generic_clause,
                with_bounds,
                start,
            );
            self.type_path.pop();
            return decl.map(Item::Type);
        }
        if matches!(
            self.current_kind(),
            TokenKind::Keyword(Keyword::Class) | TokenKind::Keyword(Keyword::Object)
        ) || self.at_keyword(Keyword::Shape)
        {
            return self.parse_inline_union_decl(
                annotations,
                first_variant_annotations,
                visibility,
                name,
                generic_clause,
                union_with_bounds,
                start,
            );
        }
        if !first_variant_annotations.is_empty() {
            self.diagnostics.push(
                Diagnostic::error(
                    "unexpected_annotation",
                    "annotations after '=' are valid only on declared-union alternatives",
                    first_variant_annotations[0].span,
                )
                .with_help(
                    "place the annotation before a 'class', 'shape', or 'object' union alternative",
                ),
            );
        }
        if !annotations.is_empty() {
            self.diagnostics.push(
                Diagnostic::error(
                    "invalid_alias_annotation",
                    format!(
                        "transparent type alias '{}' cannot be annotated because it introduces no runtime metadata",
                        name
                    ),
                    annotations[0].span,
                )
                .with_help("annotate a declared union or a class, shape, object, interface, or annotation declaration instead"),
            );
        }
        if !union_with_bounds.is_empty() {
            self.error_at_current(
                "invalid_type_alias_bound",
                "interface bounds on 'type' require an inline declared union",
            );
        }
        let target = self.parse_type_ref()?;
        if matches!(target, TypeRef::Record { .. }) {
            self.diagnostics.push(
                Diagnostic::error(
                    "anonymous_shape_alias",
                    format!(
                        "'type {name} = {{ ... }}' cannot alias an anonymous shape; declare a named shape"
                    ),
                    start.cover(target.span()),
                )
                .with_help(format!("write 'shape {name} {{ ... }}'")),
            );
        }
        let span = start.cover(target.span());
        Some(Item::TypeAlias(TypeAliasDecl {
            visibility,
            name,
            type_params: generic_clause.params,
            type_conditions: generic_clause.conditions,
            target,
            span,
        }))
    }

    fn parse_inline_union_decl(
        &mut self,
        annotations: Vec<Annotation>,
        first_variant_annotations: Vec<Annotation>,
        visibility: Visibility,
        name: String,
        generic_clause: ParsedGenericClause,
        with_bounds: Vec<TypeRef>,
        start: Span,
    ) -> Option<Item> {
        let mut members = Vec::new();
        let mut next_variant_annotations = Some(first_variant_annotations);
        loop {
            self.skip_newlines();
            let variant_annotations = match next_variant_annotations.take() {
                Some(annotations) => annotations,
                None => self.parse_annotations()?,
            };
            let (kind, variant_start) = match self.current_kind() {
                TokenKind::Keyword(Keyword::Class) => {
                    let span = self.current_span();
                    self.advance();
                    (TypeKind::Class, span)
                }
                TokenKind::Keyword(Keyword::Shape) => {
                    let span = self.current_span();
                    self.advance();
                    (TypeKind::Record, span)
                }
                TokenKind::Keyword(Keyword::Object) => {
                    let span = self.current_span();
                    self.advance();
                    (TypeKind::Object, span)
                }
                _ => {
                    self.error_at_current(
                        "expected_union_variant",
                        "expected 'class', 'shape', or 'object' union variant",
                    );
                    return None;
                }
            };
            let (variant_name, _) = self.expect_identifier("expected union variant name")?;
            self.skip_newlines();
            self.consume(TokenKind::LBrace, "expected '{' after union variant name")?;
            self.skip_newlines();
            let mut fields = Vec::new();
            let mut methods = Vec::new();
            while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
                let annotations = self.parse_annotations()?;
                let member_visibility = self.parse_visibility();
                if self.at(TokenKind::Identifier)
                    && self.current().lexeme == "new"
                    && (self.at_next(TokenKind::LParen) || self.at_next(TokenKind::LBrace))
                {
                    let constructor =
                        self.parse_constructor_decl(annotations, member_visibility)?;
                    self.diagnostics.push(Diagnostic::error(
                        "union_variant_constructor",
                        "union variants cannot declare constructors; they construct from their fields",
                        constructor.span,
                    ));
                    self.skip_newlines();
                    continue;
                }
                if self.at_keyword(Keyword::Fn)
                    || self.starts_getter_decl()
                    || self.starts_callable_decl()
                {
                    let method = self.parse_method_decl(annotations, member_visibility, false)?;
                    if method.name == "new" {
                        self.diagnostics.push(Diagnostic::error(
                            "union_variant_constructor",
                            "union variants cannot declare constructors; they construct from their fields",
                            method.span,
                        ));
                        self.skip_newlines();
                        continue;
                    }
                    methods.push(method);
                    self.skip_newlines();
                    continue;
                }
                fields.push(self.parse_field_decl(annotations, member_visibility)?);
                self.skip_newlines();
            }
            let end = self.consume(TokenKind::RBrace, "expected '}' after union variant")?;
            let span = variant_start.cover(end);
            self.check_shape_has_fields(kind, &variant_name, !fields.is_empty(), span);
            if kind == TypeKind::Object && !fields.is_empty() {
                self.diagnostics.push(Diagnostic::error(
                    "object_union_variant_fields",
                    format!(
                        "object union variant '{}' cannot declare instance fields; use 'class' or 'shape'",
                        variant_name
                    ),
                    span,
                ));
            }
            members.push(TypeMember::Case(EnumCaseDecl {
                annotations: variant_annotations,
                kind,
                name: variant_name,
                fields,
                methods,
                span,
            }));
            self.skip_newlines();
            if !self.match_token(TokenKind::Pipe) {
                break;
            }
        }

        if members.len() < 2 {
            self.diagnostics.push(Diagnostic::error(
                "union_variant_count",
                format!("union type '{}' requires at least two variants", name),
                start.cover(self.previous_span()),
            ));
        }
        let end = members
            .last()
            .map(|member| match member {
                TypeMember::Field(field) => field.span,
                TypeMember::Method(method) => method.span,
                TypeMember::Case(case) => case.span,
            })
            .unwrap_or(start);
        Some(Item::Type(TypeDecl {
            annotations,
            visibility,
            kind: TypeKind::Enum,
            name,
            type_params: generic_clause.params,
            type_conditions: generic_clause.conditions,
            with_bounds,
            mixins: Vec::new(),
            mixin_initializers: Vec::new(),
            members,
            unpack: None,
            span: start.cover(end),
        }))
    }

    pub(super) fn parse_annotations(&mut self) -> Option<Vec<Annotation>> {
        let mut annotations = Vec::new();
        loop {
            self.skip_newlines();
            if !self.match_token(TokenKind::At) {
                break;
            }
            let start = self.previous_span();
            let value = self.parse_expr()?;
            annotations.push(Annotation {
                span: start.cover(value.span()),
                value,
            });
        }
        Some(annotations)
    }

    pub(super) fn parse_import_segments(
        &mut self,
        message: &'static str,
    ) -> Option<(Vec<String>, Span)> {
        let (first, start) = self.expect_identifier(message)?;
        let mut segments = vec![first];
        let mut span = start;
        while self.at(TokenKind::Slash)
            && self
                .tokens
                .get(self.index + 1)
                .is_some_and(|token| token.kind == TokenKind::Identifier)
            && self
                .tokens
                .get(self.index + 1)
                .is_some_and(|token| starts_lower(&token.lexeme))
        {
            self.advance();
            let (segment, next_span) = self.expect_identifier("expected path segment after '/'")?;
            segments.push(segment);
            span = span.cover(next_span);
        }
        Some((segments, span))
    }

    pub(super) fn parse_import_symbol_list(&mut self) -> Option<(Vec<ImportSymbol>, Span)> {
        let open = self.previous_span();
        let mut symbols = Vec::new();
        loop {
            let (first, mut name_span) = self.expect_identifier("expected use symbol")?;
            let mut name = first;
            while self.match_token(TokenKind::Dot) {
                let (segment, segment_span) =
                    self.expect_identifier("expected name after '.' in use symbol")?;
                name.push('.');
                name.push_str(&segment);
                name_span = name_span.cover(segment_span);
            }
            let mut symbol = ImportSymbol {
                name,
                alias: None,
                span: name_span,
            };
            if self.match_keyword(Keyword::As) {
                let (alias, alias_span) = self.expect_identifier("expected alias after 'as'")?;
                symbol.alias = Some(alias);
                symbol.span = symbol.span.cover(alias_span);
            }
            symbols.push(symbol);
            if !self.match_token(TokenKind::Comma) {
                break;
            }
            self.skip_newlines();
            if self.at(TokenKind::RBrace) {
                break;
            }
        }
        let end = self.consume(TokenKind::RBrace, "expected '}' after use symbol list")?;
        Some((symbols, open.cover(end)))
    }

    pub(super) fn parse_function_decl(
        &mut self,
        annotations: Vec<Annotation>,
        visibility: Visibility,
    ) -> Option<FunctionDecl> {
        let start = if self.match_function_keyword() {
            self.previous_span()
        } else {
            let span = self.current_span();
            self.error_at_current(
                "missing_fn",
                "function declarations require 'fn'; write `fn name(...) ...`",
            );
            span
        };
        let (name, _) = self.parse_callable_name("expected function name")?;
        // A bracket after the name is the generic clause, with or without a
        // space: return types follow `->`, so nothing else can start here.
        let generic_clause = if self.at(TokenKind::LBracket) {
            self.parse_generic_clause()?
        } else {
            ParsedGenericClause::default()
        };
        // The empty parameter list is optional on declarations: `fn name T`.
        let params = if self.at(TokenKind::LParen) {
            self.parse_param_list()?
        } else {
            Vec::new()
        };
        let return_type = if self.match_token(TokenKind::Arrow) {
            Some(self.parse_arrow_return_type()?)
        } else if self.callable_body_starts_here(false, false) {
            None
        } else {
            self.parse_return_type_without_arrow(&name, !params.is_empty())
        };
        let body = self.parse_callable_body()?;
        let end = body.span();
        Some(FunctionDecl {
            annotations,
            visibility,
            name,
            type_params: generic_clause.params,
            type_conditions: generic_clause.conditions,
            params,
            return_type,
            body,
            span: start.cover(end),
        })
    }

    pub(super) fn parse_type_decl(
        &mut self,
        annotations: Vec<Annotation>,
        visibility: Visibility,
    ) -> Option<TypeDecl> {
        let (kind, start) = match self.current_kind() {
            TokenKind::Keyword(Keyword::Annotation) => {
                let span = self.current_span();
                self.advance();
                (TypeKind::Annotation, span)
            }
            TokenKind::Keyword(Keyword::Class) => {
                let span = self.current_span();
                self.advance();
                (TypeKind::Class, span)
            }
            TokenKind::Keyword(Keyword::Shape) => {
                let span = self.current_span();
                self.advance();
                (TypeKind::Record, span)
            }
            TokenKind::Keyword(Keyword::Object) => {
                let span = self.current_span();
                self.advance();
                (TypeKind::Object, span)
            }
            TokenKind::Keyword(Keyword::Interface) => {
                let span = self.current_span();
                self.advance();
                (TypeKind::Interface, span)
            }
            TokenKind::Keyword(Keyword::Mixin) => {
                let span = self.current_span();
                self.advance();
                (TypeKind::Mixin, span)
            }
            _ => {
                self.error_at_current(
                    "expected_type_decl",
                    "expected annotation, class, shape, object, or interface",
                );
                return None;
            }
        };

        let (simple_name, _) = self.expect_identifier("expected type name")?;
        if kind == TypeKind::Mixin && !annotations.is_empty() {
            self.diagnostics.push(Diagnostic::error(
                "invalid_mixin_annotation",
                "mixins have no runtime metadata and cannot be annotated",
                annotations[0].span,
            ));
        }
        let name = self
            .type_path
            .last()
            .map(|owner| format!("{owner}.{simple_name}"))
            .unwrap_or(simple_name);
        let generic_clause = self.parse_generic_clause()?;
        let with_bounds = if self.match_keyword(Keyword::With) {
            self.parse_interface_ref_list_after_with()?
        } else {
            Vec::new()
        };
        self.skip_newlines();
        self.consume(TokenKind::LBrace, "expected '{' after type declaration")?;
        self.type_path.push(name.clone());
        let decl = self.finish_type_decl_body(
            annotations,
            visibility,
            kind,
            name,
            generic_clause,
            with_bounds,
            start,
        );
        self.type_path.pop();
        decl
    }

    fn finish_type_decl_body(
        &mut self,
        annotations: Vec<Annotation>,
        visibility: Visibility,
        kind: TypeKind,
        name: String,
        generic_clause: ParsedGenericClause,
        with_bounds: Vec<TypeRef>,
        start: Span,
    ) -> Option<TypeDecl> {
        self.skip_newlines();

        let mut members = Vec::new();
        let mut mixins = Vec::new();
        let mut invalid_constructors = Vec::new();
        let mut unpack: Option<UnpackDecl> = None;
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            self.skip_newlines();
            if self.at(TokenKind::RBrace) {
                break;
            }

            let member_annotations = self.parse_annotations()?;

            let member_visibility = self.parse_visibility();
            if kind == TypeKind::Interface && member_visibility != Visibility::Default {
                self.diagnostics.push(Diagnostic::error(
                    "interface_member_visibility",
                    "interface members are always public and cannot be declared private or internal",
                    self.previous_span(),
                ));
            }
            self.consume_retired_get_keyword();
            match self.current_kind() {
                TokenKind::Keyword(Keyword::Mix | Keyword::Use) => {
                    let start = self.current_span();
                    if self.at_keyword(Keyword::Use) {
                        self.error_at_current(
                            "mixin_use_renamed",
                            "mixin adoption uses 'mix', not 'use'; write 'mix MixinName'",
                        );
                    }
                    self.advance();
                    if kind != TypeKind::Class {
                        self.diagnostics.push(Diagnostic::error(
                            "invalid_mixin_use",
                            "only classes may adopt mixins with 'mix'",
                            start,
                        ));
                    }
                    let target = self.parse_type_ref()?;
                    let (args, uses_brace_syntax, mut end) = if self.match_token(TokenKind::LParen)
                    {
                        let args = self.parse_call_args()?;
                        let end =
                            self.consume(TokenKind::RParen, "expected ')' after mixin arguments")?;
                        (args, false, end)
                    } else if self.at(TokenKind::LBrace) {
                        let value = self.parse_brace_record_literal_expr()?;
                        let end = value.span();
                        (
                            vec![CallArg {
                                from_shape_spread: false,
                                name: None,
                                ty: None,
                                span: end,
                                value,
                            }],
                            true,
                            end,
                        )
                    } else {
                        (Vec::new(), false, target.span())
                    };
                    let alias = if self.match_keyword(Keyword::As) {
                        let (name, span) = self.expect_identifier("expected alias after 'as'")?;
                        end = span;
                        Some(MixinAlias { name, span })
                    } else {
                        None
                    };
                    if member_visibility != Visibility::Default || !member_annotations.is_empty() {
                        self.diagnostics.push(Diagnostic::error(
                            "invalid_mixin_modifier",
                            "mixin adoption cannot have visibility modifiers or annotations",
                            start,
                        ));
                    }
                    mixins.push(MixinUse {
                        target,
                        args,
                        uses_brace_syntax,
                        alias,
                        span: start.cover(end),
                    });
                }
                TokenKind::Keyword(Keyword::Type) if self.starts_type_alias_decl() => {
                    if kind == TypeKind::Interface {
                        self.diagnostics.push(
                            crate::typecheck_diagnostics::interface_nested_declaration(
                                self.current_span(),
                            ),
                        );
                    }
                    if kind == TypeKind::Mixin {
                        self.error_at_current(
                            "mixin_nested_declaration",
                            "mixins cannot contain nested declarations",
                        );
                    }
                    let nested =
                        self.parse_type_alias_or_union_decl(member_annotations, member_visibility)?;
                    self.nested_items.push(nested);
                }
                TokenKind::Keyword(Keyword::Annotation)
                | TokenKind::Keyword(Keyword::Class)
                | TokenKind::Keyword(Keyword::Shape)
                | TokenKind::Keyword(Keyword::Object)
                | TokenKind::Keyword(Keyword::Mixin)
                | TokenKind::Keyword(Keyword::Interface) => {
                    if kind == TypeKind::Interface {
                        self.diagnostics.push(
                            crate::typecheck_diagnostics::interface_nested_declaration(
                                self.current_span(),
                            ),
                        );
                    }
                    if kind == TypeKind::Mixin {
                        self.error_at_current(
                            "mixin_nested_declaration",
                            "mixins cannot contain nested declarations",
                        );
                    }
                    let nested = self.parse_type_decl(member_annotations, member_visibility)?;
                    self.nested_items.push(Item::Type(nested));
                }
                TokenKind::Identifier
                    if self.current().lexeme == "new"
                        && (self.at_next(TokenKind::LParen) || self.at_next(TokenKind::LBrace)) =>
                {
                    let constructor =
                        self.parse_constructor_decl(member_annotations, member_visibility)?;
                    if !matches!(kind, TypeKind::Class | TypeKind::Mixin) {
                        invalid_constructors.push(constructor.span);
                    }
                    members.push(TypeMember::Method(constructor));
                }
                TokenKind::Identifier
                    if self.current().lexeme == "unpack" && self.at_next(TokenKind::LParen) =>
                {
                    let decl = self.parse_unpack_decl(kind, &name, member_visibility)?;
                    if unpack.is_some() {
                        self.diagnostics.push(Diagnostic::error(
                            "duplicate_unpack",
                            format!("'{name}' already declares unpack; a type has one positional contract"),
                            decl.span,
                        ));
                    } else {
                        unpack = Some(decl);
                    }
                }
                TokenKind::Keyword(Keyword::Fn) | TokenKind::Identifier
                    if self.at_keyword(Keyword::Fn) || self.starts_getter_decl() =>
                {
                    let body_method_error = match kind {
                        TypeKind::Annotation => Some(format!(
                            "annotation '{}' cannot declare methods; annotations are data-only metadata shapes",
                            name
                        )),
                        _ => None,
                    };
                    if let Some(message) = body_method_error {
                        self.error_at_current("unexpected_method_decl", message);
                        return None;
                    }
                    let method = self.parse_method_decl(
                        member_annotations,
                        member_visibility,
                        kind == TypeKind::Interface,
                    )?;
                    if method.name == "new" {
                        self.diagnostics.push(Diagnostic::error(
                            "old_constructor_syntax",
                            "constructors omit 'fn'; use `new(params) { body }` or `new(params) = expression`",
                            method.span,
                        ));
                    }
                    members.push(TypeMember::Method(method));
                }
                _ if self.starts_callable_decl() => {
                    let body_method_error = match kind {
                        TypeKind::Annotation => Some(format!(
                            "annotation '{}' cannot declare methods; annotations are data-only metadata shapes",
                            name
                        )),
                        _ => None,
                    };
                    if let Some(message) = body_method_error {
                        self.error_at_current("unexpected_method_decl", message);
                        return None;
                    }
                    let method = self.parse_method_decl(
                        member_annotations,
                        member_visibility,
                        kind == TypeKind::Interface,
                    )?;
                    if method.name == "new" {
                        self.diagnostics.push(Diagnostic::error(
                            "old_constructor_syntax",
                            "constructors omit 'fn'; use `new(params) { body }` or `new(params) = expression`",
                            method.span,
                        ));
                    }
                    members.push(TypeMember::Method(method));
                }
                _ => {
                    let field = self.parse_field_decl(member_annotations, member_visibility)?;
                    if kind == TypeKind::Interface {
                        self.diagnostics
                            .push(crate::typecheck_diagnostics::interface_field(
                                &field.name,
                                field.span,
                            ));
                    }
                    members.push(TypeMember::Field(field));
                }
            }
            self.skip_newlines();
        }

        for span in invalid_constructors {
            self.diagnostics.push(Diagnostic::error(
                "invalid_constructor_decl",
                type_body_constructor_message(kind, &name),
                span,
            ));
        }

        let end = self.consume(TokenKind::RBrace, "expected '}' after type body")?;
        let span = start.cover(end);
        self.check_shape_has_fields(
            kind,
            &name,
            members
                .iter()
                .any(|member| matches!(member, TypeMember::Field(_))),
            span,
        );
        Some(TypeDecl {
            annotations,
            visibility,
            kind,
            name,
            type_params: generic_clause.params,
            type_conditions: generic_clause.conditions,
            with_bounds,
            mixins,
            mixin_initializers: Vec::new(),
            members,
            unpack,
            span,
        })
    }

    /// `unpack(a, b)`: the fields and getters positional patterns read, in
    /// order. Only classes and shapes declare one; methods and the
    /// constructor are not members a pattern may run.
    fn parse_unpack_decl(
        &mut self,
        kind: TypeKind,
        type_name: &str,
        visibility: Visibility,
    ) -> Option<UnpackDecl> {
        let start = self.current_span();
        self.advance();
        if visibility != Visibility::Default {
            self.diagnostics.push(Diagnostic::error(
                "unpack_visibility",
                "unpack has no visibility; positional patterns are available wherever the type is",
                start,
            ));
        }
        if !matches!(kind, TypeKind::Class | TypeKind::Record) {
            self.diagnostics.push(Diagnostic::error(
                "invalid_unpack",
                format!(
                    "only classes and shapes declare unpack; {} '{type_name}' has no positional form",
                    kind.label()
                ),
                start,
            ));
        }
        self.consume(TokenKind::LParen, "expected '(' after unpack")?;
        let mut names = Vec::new();
        loop {
            self.skip_newlines();
            if self.at(TokenKind::RParen) {
                break;
            }
            let (name, span) =
                self.expect_data_name("expected a field or getter name in unpack")?;
            if name == "new" {
                self.diagnostics.push(Diagnostic::error(
                    "unpack_constructor",
                    "unpack cannot list the constructor; it lists the fields and getters a positional pattern reads",
                    span,
                ));
            }
            if self.at(TokenKind::LParen) && self.at_next(TokenKind::RParen) {
                let open = self.current_span();
                self.advance();
                let close = self.current_span();
                self.advance();
                self.diagnostics.push(Diagnostic::error(
                    "unpack_call_syntax",
                    format!(
                        "unpack lists fields and getters by name; write `{name}`, not `{name}()`"
                    ),
                    open.cover(close),
                ));
            }
            names.push(UnpackName { name, span });
            self.skip_newlines();
            if !self.match_token(TokenKind::Comma) {
                break;
            }
        }
        self.skip_newlines();
        let end = self.consume(TokenKind::RParen, "expected ')' to close unpack")?;
        let span = start.cover(end);
        if names.is_empty() {
            self.diagnostics.push(Diagnostic::error(
                "empty_unpack",
                "unpack lists at least one field or getter, as in `unpack(x, y)`",
                span,
            ));
        }
        Some(UnpackDecl { names, span })
    }

    fn check_shape_has_fields(&mut self, kind: TypeKind, name: &str, has_fields: bool, span: Span) {
        if kind == TypeKind::Record && !has_fields {
            self.diagnostics.push(Diagnostic::error(
                "empty_shape",
                format!(
                    "shape '{name}' declares no fields; fieldless data is Unit, and a nominal marker is a class or object"
                ),
                span,
            ));
        }
    }

    fn starts_type_alias_decl(&self) -> bool {
        let mut index = self.index + 1;
        if !matches!(
            self.tokens.get(index).map(|token| token.kind),
            Some(TokenKind::Identifier)
        ) {
            return false;
        }
        index += 1;

        if matches!(
            self.tokens.get(index).map(|token| token.kind),
            Some(TokenKind::LBracket)
        ) {
            let mut depth = 0usize;
            while let Some(token) = self.tokens.get(index) {
                match token.kind {
                    TokenKind::LBracket => depth += 1,
                    TokenKind::RBracket => {
                        depth -= 1;
                        if depth == 0 {
                            index += 1;
                            break;
                        }
                    }
                    TokenKind::Eof => return false,
                    _ => {}
                }
                index += 1;
            }
        }

        if matches!(
            self.tokens.get(index).map(|token| token.kind),
            Some(TokenKind::Keyword(Keyword::With))
        ) {
            index += 1;
            let mut bracket_depth = 0usize;
            let mut paren_depth = 0usize;
            while let Some(token) = self.tokens.get(index) {
                match token.kind {
                    TokenKind::LBracket => bracket_depth += 1,
                    TokenKind::RBracket => bracket_depth = bracket_depth.saturating_sub(1),
                    TokenKind::LParen => paren_depth += 1,
                    TokenKind::RParen => paren_depth = paren_depth.saturating_sub(1),
                    TokenKind::Eq if bracket_depth == 0 && paren_depth == 0 => return true,
                    TokenKind::Newline | TokenKind::RBrace | TokenKind::Eof
                        if bracket_depth == 0 && paren_depth == 0 =>
                    {
                        return false;
                    }
                    _ => {}
                }
                index += 1;
            }
            return false;
        }

        matches!(
            self.tokens.get(index).map(|token| token.kind),
            Some(TokenKind::Eq)
        )
    }

    pub(super) fn parse_extension_block(&mut self) -> Option<ExtensionBlock> {
        let start = self.consume_keyword(Keyword::Ext, "expected 'ext'")?;
        let target = self.parse_type_ref()?;
        if self.match_token(TokenKind::Dot) {
            let _ = self.expect_identifier("expected union variant name after '.'")?;
            let owner = match &target {
                TypeRef::Named { name, .. } => name.as_str(),
                _ => "declared union",
            };
            self.error_at_current(
                "unexpected_extension_target",
                format!(
                    "union variants cannot be extended directly; put extension methods on declared union '{}'",
                    owner
                ),
            );
            return None;
        }
        self.skip_newlines();
        self.consume(TokenKind::LBrace, "expected '{' after ext target")?;
        self.skip_newlines();

        let mut methods = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            self.skip_newlines();
            if self.at(TokenKind::RBrace) {
                break;
            }
            let annotations = self.parse_annotations()?;
            let visibility = self.parse_visibility();
            if self.at(TokenKind::Identifier)
                && self.current().lexeme == "new"
                && (self.at_next(TokenKind::LParen) || self.at_next(TokenKind::LBrace))
            {
                self.error_at_current(
                    "invalid_extension_constructor",
                    "extension blocks cannot declare constructors",
                );
                return None;
            }
            let method = self.parse_method_decl(annotations, visibility, false)?;
            if method.name == "new" {
                self.diagnostics.push(Diagnostic::error(
                    "invalid_extension_constructor",
                    "extension blocks cannot declare constructors",
                    method.span,
                ));
            }
            methods.push(method);
            self.skip_newlines();
        }
        let end = self.consume(TokenKind::RBrace, "expected '}' after ext body")?;
        Some(ExtensionBlock {
            target,
            methods,
            span: start.cover(end),
        })
    }

    pub(super) fn parse_constructor_decl(
        &mut self,
        annotations: Vec<Annotation>,
        visibility: Visibility,
    ) -> Option<MethodDecl> {
        let (name, start) = self.expect_identifier("expected constructor name")?;
        if name != "new" {
            self.error_at_current("expected_constructor", "expected 'new'");
            return None;
        }
        let params = if self.at(TokenKind::LBrace) {
            self.diagnostics.push(Diagnostic::error(
                "old_constructor_syntax",
                "constructors use `new(params) = expression` or `new(params) = { body }`; replace `new { ... }` with `new(...)`",
                self.current_span(),
            ));
            self.parse_constructor_param_block()?
        } else {
            self.parse_constructor_param_list()?
        };
        let body = self.parse_callable_body()?;
        let end = body.span();
        Some(MethodDecl {
            annotations,
            visibility,
            name,
            getter: false,
            type_params: Vec::new(),
            type_conditions: Vec::new(),
            params,
            return_type: None,
            body: Some(body),
            span: start.cover(end),
        })
    }

    fn parse_constructor_param_list(&mut self) -> Option<Vec<Param>> {
        self.consume(
            TokenKind::LParen,
            "expected '(' before constructor parameters",
        )?;
        let mut params = Vec::new();
        self.skip_newlines();
        if !self.at(TokenKind::RParen) {
            loop {
                params.push(self.parse_constructor_param(TokenKind::RParen)?);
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
            "expected ')' after constructor parameters",
        )?;
        Some(params)
    }

    fn parse_constructor_param_block(&mut self) -> Option<Vec<Param>> {
        self.consume(
            TokenKind::LBrace,
            "expected '{' before constructor parameters",
        )?;
        let mut params = Vec::new();
        self.skip_newlines();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            params.push(self.parse_constructor_param(TokenKind::RBrace)?);
            self.skip_newlines();
            if self.match_token(TokenKind::Comma) {
                self.skip_newlines();
                if self.at(TokenKind::RBrace) {
                    break;
                }
            }
        }
        self.consume(
            TokenKind::RBrace,
            "expected '}' after constructor parameters",
        )?;
        Some(params)
    }

    fn parse_constructor_param(&mut self, terminator: TokenKind) -> Option<Param> {
        let prefix_vararg = if self.match_keyword(Keyword::Vararg) {
            let span = self.previous_span();
            self.diagnostics.push(Diagnostic::error(
                "invalid_variadic_param",
                "vararg must follow the constructor parameter type, like 'args [T] vararg'",
                span,
            ));
            Some(span)
        } else {
            None
        };
        let (name, start) = self.expect_identifier("expected constructor parameter name")?;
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
            self.error_at_current("expected_type", "expected constructor parameter type");
            return None;
        };
        let postfix_vararg = self.match_keyword(Keyword::Vararg);
        let postfix_span = postfix_vararg.then(|| self.previous_span());
        let variadic = prefix_vararg.is_some() || postfix_vararg;
        let initializer = if self.match_token(TokenKind::Eq) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        if !self.at(TokenKind::Comma) && !self.at(terminator) && !self.at(TokenKind::Newline) {
            self.error_at_current(
                "unexpected_token",
                "expected ',' between constructor parameters",
            );
            return None;
        }
        let end = initializer
            .as_ref()
            .map(Expr::span)
            .or(postfix_span)
            .or_else(|| ty.as_ref().map(TypeRef::span))
            .unwrap_or(start);
        Some(Param {
            name,
            ty,
            initializer,
            variadic,
            span: prefix_vararg.unwrap_or(start).cover(end),
        })
    }

    pub(super) fn parse_method_decl(
        &mut self,
        annotations: Vec<Annotation>,
        visibility: Visibility,
        signature_only: bool,
    ) -> Option<MethodDecl> {
        let (start, getter) = if self.match_function_keyword() {
            (self.previous_span(), false)
        } else if self.starts_getter_decl() {
            (self.current_span(), true)
        } else {
            let span = self.current_span();
            self.error_at_current(
                "missing_fn",
                "method declarations require 'fn'; write `fn name(...) -> Type`, or `name -> Type` for a getter",
            );
            (span, false)
        };
        let (name, name_span) = self.parse_callable_name("expected method name")?;
        // A bracket after the name is the generic clause, spaced or not; a
        // field's bracketed type never reaches here because fields have no
        // `fn` and no return arrow.
        let generic_clause = if self.at(TokenKind::LBracket) {
            self.parse_generic_clause()?
        } else {
            ParsedGenericClause::default()
        };
        let has_generic_clause =
            !generic_clause.params.is_empty() || !generic_clause.conditions.is_empty();
        let head_end = if has_generic_clause {
            self.previous_span()
        } else {
            name_span
        };
        let has_parameter_list = self.at(TokenKind::LParen);
        let _ = head_end;
        // A method's empty parameter list is optional on declarations:
        // `fn name -> T` declares a zero-parameter method, called as `name()`.
        // A getter is recognized by the arrow after its name and never has one.
        let params = if getter || !has_parameter_list {
            Vec::new()
        } else {
            self.parse_param_list()?
        };
        let return_type = if self.at(TokenKind::Arrow) {
            self.advance();
            Some(self.parse_arrow_return_type()?)
        } else if self.callable_body_starts_here(signature_only, getter) {
            None
        } else {
            self.parse_return_type_without_arrow(&name, has_parameter_list)
        };
        if getter && !generic_clause.params.is_empty() {
            self.diagnostics.push(Diagnostic::error(
                "generic_getter",
                format!(
                    "getter '{}' cannot declare type parameters; a getter has no arguments to infer them from. Use a method, or restrict availability with '[when ...]'",
                    name
                ),
                start,
            ));
        }
        let body = if self.at(TokenKind::LBrace) || self.at(TokenKind::Eq) {
            let body = self.parse_callable_body()?;
            if signature_only {
                self.diagnostics
                    .push(crate::typecheck_diagnostics::interface_member_body(
                        body.span(),
                    ));
            }
            Some(body)
        } else if signature_only {
            None
        } else if getter {
            self.error_at_current(
                "expected_getter_body",
                format!("getter '{name}' needs a body; write `{name} -> Type = expression` or a `{{ ... }}` block"),
            );
            return None;
        } else {
            self.error_at_current("expected_method_body", "expected method body");
            return None;
        };
        let end = body
            .as_ref()
            .map(CallableBody::span)
            .or_else(|| return_type.as_ref().map(TypeRef::span))
            .unwrap_or(start);
        Some(MethodDecl {
            annotations,
            visibility,
            name,
            getter,
            type_params: generic_clause.params,
            type_conditions: generic_clause.conditions,
            params,
            return_type,
            body,
            span: start.cover(end),
        })
    }

    pub(super) fn parse_field_decl(
        &mut self,
        annotations: Vec<Annotation>,
        visibility: Visibility,
    ) -> Option<FieldDecl> {
        let start = self.current_span();
        let mutable = self.match_keyword(Keyword::Var);
        let (name, name_span) = self.expect_data_name("expected field name")?;
        if mutable && self.at(TokenKind::Arrow) {
            self.diagnostics.push(Diagnostic::error(
                "mutable_getter",
                format!("a getter is read-only; remove 'var' from `{name} -> Type`"),
                start.cover(name_span),
            ));
            return None;
        }

        let ty = if self.can_start_type_ref() {
            Some(self.parse_type_ref()?)
        } else {
            None
        };

        let (initializer, end) = if self.match_token(TokenKind::Eq) {
            let assign_span = self.previous_span();
            let expr = self.parse_expr()?;
            let end = expr.span();
            (Some(expr), assign_span.cover(end))
        } else if self.match_token(TokenKind::ColonAssign) {
            let assign_span = self.previous_span();
            let _ = self.parse_expr();
            self.diagnostics.push(Diagnostic::error(
                "unexpected_token",
                "use '=' for field initializers; ':=' is only for reassignment statements",
                assign_span,
            ));
            return None;
        } else {
            (None, ty.as_ref().map(TypeRef::span).unwrap_or(start))
        };

        Some(FieldDecl {
            from_mixin: false,
            annotations,
            visibility,
            mutable,
            name,
            ty,
            initializer,
            span: start.cover(end),
        })
    }

    pub(super) fn parse_callable_body(&mut self) -> Option<CallableBody> {
        self.skip_newlines();
        if self.at(TokenKind::LBrace) {
            return self.parse_block().map(CallableBody::Block);
        }
        self.consume(TokenKind::Eq, "expected '=' or '{' before callable body")?;
        self.skip_newlines();
        if self.at(TokenKind::LBrace) {
            return self
                .parse_expression_brace_body_with_continuation()
                .map(|body| match body {
                    ExpressionBraceBody::Expression(expr) => CallableBody::Expr(expr),
                    ExpressionBraceBody::Block(block) => CallableBody::Block(block),
                });
        }
        if let Some(assignment) = self.try_parse_assignment_stmt() {
            let span = assignment.span;
            return Some(CallableBody::Block(Block {
                statements: vec![Stmt::Assignment(assignment)],
                span,
            }));
        }
        let expr = self.parse_expr()?;
        Some(CallableBody::Expr(expr))
    }

    fn callable_body_starts_here(&self, allow_signature_only_return: bool, getter: bool) -> bool {
        match self.next_significant_token().kind {
            TokenKind::Eq => true,
            TokenKind::LBrace => {
                let mut parser = Parser {
                    tokens: self.tokens,
                    index: self.index,
                    diagnostics: Vec::new(),
                    allow_trailing_block_call: self.allow_trailing_block_call,
                    type_path: self.type_path.clone(),
                    nested_items: Vec::new(),
                };
                if let Some(return_type) = parser.parse_type_ref()
                    && parser.diagnostics.is_empty()
                {
                    if matches!(parser.current_kind(), TokenKind::Eq | TokenKind::LBrace) {
                        return false;
                    }
                    let empty_record_method = !getter
                        && matches!(return_type, TypeRef::Record { ref fields, .. } if fields.is_empty());
                    if allow_signature_only_return
                        && !empty_record_method
                        && matches!(
                            parser.current_kind(),
                            TokenKind::Newline | TokenKind::RBrace | TokenKind::Eof
                        )
                    {
                        return false;
                    }
                }
                true
            }
            _ => false,
        }
    }
}

fn type_body_constructor_message(kind: TypeKind, name: &str) -> String {
    match kind {
        TypeKind::Annotation => {
            format!(
                "only classes and mixins can declare custom constructors; annotation '{name}' cannot declare constructors"
            )
        }
        TypeKind::Class | TypeKind::Mixin => unreachable!("constructors are valid here"),
        TypeKind::Record => {
            format!(
                "only classes and mixins can declare custom constructors; shape '{name}' uses structural brace construction"
            )
        }
        TypeKind::Object => {
            format!(
                "only classes and mixins can declare custom constructors; object '{name}' declares one object value"
            )
        }
        TypeKind::Interface => {
            format!(
                "only classes and mixins can declare custom constructors; interface '{name}' cannot declare constructors"
            )
        }
        TypeKind::Enum => {
            format!(
                "only classes and mixins can declare custom constructors; declared union '{name}' uses variants for construction"
            )
        }
    }
}

fn starts_lower(value: &str) -> bool {
    value
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_lowercase())
}
