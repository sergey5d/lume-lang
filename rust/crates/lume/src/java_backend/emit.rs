use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
};

use crate::{
    ast::{self, TypeKind, TypeRef, Visibility},
    backend::BackendBundle,
    core,
    ir::{self, FunctionKind},
    java_backend::{JavaExternalClass, JavaPrimitiveCoercion},
    numeric::parse_integer_literal,
};

pub(crate) struct JavaSource {
    pub(crate) relative_path: PathBuf,
    pub(crate) contents: String,
}

pub(crate) const JAVA_UNSUPPORTED_STUB_MARKER: &str = "unsupported Lume Java backend method body";
const MAX_JAVA_FUNCTION_ARITY: usize = 12;

pub(crate) fn render_declaration_skeletons(
    bundle: &BackendBundle,
    external_classes: &HashMap<String, JavaExternalClass>,
    native_regex: bool,
) -> Vec<JavaSource> {
    let package = JavaPackage::from_module(bundle.ir.module.as_deref());
    let mut names = JavaNames::from_external_classes(external_classes);
    // Stdlib shapes backed by generated `lume.core` records, unless the
    // program declares its own type with that name.
    for name in ["Pair", "Entry", "Indexed", "Zipped"] {
        if !bundle.ir.types.iter().any(|ty| ty.name == name) && !names.java_types.contains_key(name)
        {
            names
                .java_types
                .insert(name.to_string(), format!("lume.core.{name}"));
        }
    }
    if native_regex {
        for (name, java_name) in [
            ("Regex", "lume.core.LumeRegex"),
            ("RegexMatch", "lume.core.LumeRegexMatch"),
            ("RegexError", "lume.core.RegexError"),
        ] {
            names
                .java_types
                .insert(name.to_string(), java_name.to_string());
        }
    }
    let mut sources = Vec::new();
    let mut source_indexes = HashMap::new();

    let module_path = package.relative_file(&format!("{}.java", module_class_name(bundle)));
    push_java_source(
        &mut sources,
        &mut source_indexes,
        JavaSource {
            relative_path: module_path,
            contents: render_module_wrapper(bundle, &package, &names),
        },
        false,
    );

    if let Some(entrypoint) = render_entrypoint_runner(bundle, &package) {
        push_java_source(&mut sources, &mut source_indexes, entrypoint, false);
    }

    for ty in &bundle.ir.types {
        if names.is_java_type(&ty.name) {
            continue;
        }
        let relative_path = package.relative_file(&format!("{}.java", java_type_name(&ty.name)));
        push_java_source(
            &mut sources,
            &mut source_indexes,
            JavaSource {
                relative_path,
                contents: render_type_shell(bundle, ty, &package, &names),
            },
            is_java_library_placeholder_type(ty),
        );
    }

    let mut local_type_names = bundle
        .ir
        .types
        .iter()
        .filter(|ty| !names.is_java_type(&ty.name))
        .map(|ty| java_type_name(&ty.name))
        .chain(std::iter::once(module_class_name(bundle)))
        .chain(bundle.ir.entry.map(|_| runner_class_name(bundle)))
        .collect::<HashSet<_>>();
    local_type_names.extend(
        [
            "Boolean",
            "Class",
            "Double",
            "Exception",
            "IllegalStateException",
            "Iterable",
            "Long",
            "Number",
            "Object",
            "RuntimeException",
            "String",
            "System",
            "UnsupportedOperationException",
        ]
        .into_iter()
        .map(str::to_string),
    );
    for source in &mut sources {
        source.contents =
            use_java_imports(&source.contents, package.name.as_deref(), &local_type_names);
    }

    sources
}

fn push_java_source(
    sources: &mut Vec<JavaSource>,
    indexes: &mut HashMap<PathBuf, (usize, bool)>,
    source: JavaSource,
    placeholder: bool,
) {
    let key = source.relative_path.clone();
    match indexes.get(&key).copied() {
        Some((index, existing_placeholder)) if existing_placeholder && !placeholder => {
            sources[index] = source;
            indexes.insert(key, (index, placeholder));
        }
        Some(_) => {}
        None => {
            indexes.insert(key, (sources.len(), placeholder));
            sources.push(source);
        }
    }
}

fn is_java_library_placeholder_type(ty: &ir::TypeDef) -> bool {
    ty.kind == TypeKind::Interface
        && ty.type_params.is_empty()
        && ty.with_bounds.is_empty()
        && ty.fields.is_empty()
        && ty.field_init.is_none()
        && ty.mixin_init.is_none()
        && ty.methods.is_empty()
        && ty.enum_cases.is_empty()
}

fn render_module_wrapper(
    bundle: &BackendBundle,
    package: &JavaPackage,
    names: &JavaNames,
) -> String {
    let mut out = String::new();
    push_header(&mut out, package);
    out.push_str(&format!("final class {} {{\n", module_class_name(bundle)));
    out.push_str("    private ");
    out.push_str(&module_class_name(bundle));
    out.push_str("() {}\n");

    for global in &bundle.ir.globals {
        out.push('\n');
        out.push_str("    static ");
        out.push_str(&names.value_type(&global.ty));
        out.push(' ');
        out.push_str(&java_member_name(&global.name));
        out.push_str(";\n");
    }

    for function in bundle
        .ir
        .functions
        .iter()
        .filter(|function| matches!(function.kind, FunctionKind::TopLevel))
    {
        out.push('\n');
        out.push_str("    static ");
        push_function_signature(&mut out, function, names);
        push_function_body(&mut out, bundle, function, names);
        let has_fixed_overload = variadic_fixed_arity(function).is_some_and(|arity| {
            bundle.ir.functions.iter().any(|other| {
                other.id != function.id
                    && matches!(other.kind, FunctionKind::TopLevel)
                    && other.name == function.name
                    && other.params.len() == arity
            })
        });
        push_variadic_bridge_method(
            &mut out,
            function,
            names,
            "    static ",
            &function.name,
            has_fixed_overload,
        );
    }

    out.push_str("}\n");
    out
}

fn render_entrypoint_runner(bundle: &BackendBundle, package: &JavaPackage) -> Option<JavaSource> {
    let entry = bundle.ir.entry.and_then(|id| bundle.ir.function(id))?;
    if !matches!(entry.kind, FunctionKind::TopLevel) {
        return None;
    }

    let class_name = runner_class_name(bundle);
    let module_name = module_class_name(bundle);
    let method_name = java_member_name(&entry.name);
    let mut out = String::new();
    push_header(&mut out, package);
    out.push_str(&format!("final class {class_name} {{\n"));
    out.push_str(&format!("    private {class_name}() {{}}\n\n"));
    out.push_str("    public static void main(String[] args) {\n");
    out.push_str("        lume.core.LumeRuntime.setArgs(args);\n");
    if is_java_void_type(&entry.return_ty) {
        out.push_str(&format!("        {module_name}.{method_name}();\n"));
    } else {
        out.push_str(&format!(
            "        System.out.println({module_name}.{method_name}());\n"
        ));
    }
    out.push_str("    }\n");
    out.push_str("}\n");

    Some(JavaSource {
        relative_path: package.relative_file(&format!("{class_name}.java")),
        contents: out,
    })
}

fn render_type_shell(
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    package: &JavaPackage,
    names: &JavaNames,
) -> String {
    if is_anonymous_object_type(ty) {
        return render_interface(bundle, ty, package, names);
    }
    match ty.kind {
        TypeKind::Annotation => render_annotation(bundle, ty, package, names),
        TypeKind::Class => render_class(bundle, ty, package, names),
        TypeKind::Record => render_shape(bundle, ty, package, names),
        TypeKind::Object => render_single(bundle, ty, package, names),
        TypeKind::Interface => render_interface(bundle, ty, package, names),
        TypeKind::Enum => render_enum(bundle, ty, package, names),
        TypeKind::Mixin => unreachable!("mixins are composed before lowering"),
    }
}

fn render_class(
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    package: &JavaPackage,
    names: &JavaNames,
) -> String {
    let mut out = String::new();
    push_header(&mut out, package);
    out.push_str(&format!(
        "{}class {}{}{} {{\n",
        java_type_visibility(ty),
        java_type_name(&ty.name),
        java_type_params(&ty.type_params),
        java_implements_clause(ty, names)
    ));
    push_type_descriptor(&mut out, bundle, ty, package, names);
    push_instance_runtime_type_method(&mut out, ty);
    if !ty.type_params.is_empty() {
        out.push_str("    private final lume.core.LumeType[] __lume$type_args;\n");
    }
    push_fields(&mut out, ty, names);
    push_class_field_initializer(&mut out, bundle, ty, names);
    push_class_mixin_initializer(&mut out, bundle, ty, names);
    push_class_constructors(&mut out, bundle, ty, names);
    push_instance_methods(&mut out, bundle, ty, MethodShell::StubBody, names);
    push_class_equality_bridge(&mut out, bundle, ty, names);
    push_class_hash_bridge(&mut out, bundle, ty);
    out.push_str("}\n");
    out
}

fn push_class_hash_bridge(out: &mut String, bundle: &BackendBundle, ty: &ir::TypeDef) {
    if !java_type_has_bound(bundle, ty, "Hashed", &mut HashSet::new()) {
        return;
    }
    let has_hash_method = ty.methods.iter().any(|method| {
        bundle
            .ir
            .function(*method)
            .is_some_and(|function| function.name == "hash" && function.params.is_empty())
    });
    if !has_hash_method {
        return;
    }

    out.push_str("\n    @Override\n");
    out.push_str("    public int hashCode() {\n");
    out.push_str("        return Long.hashCode(this.hash());\n");
    out.push_str("    }\n");
}

fn push_class_equality_bridge(
    out: &mut String,
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    names: &JavaNames,
) {
    let equality_param = ty.methods.iter().find_map(|method| {
        let Some(function) = bundle.ir.function(*method) else {
            return None;
        };
        if function.name != "equals" || function.params.len() != 1 {
            return None;
        }
        let Some(param) = function
            .params
            .first()
            .and_then(|param| function.locals.get(param.0))
        else {
            return None;
        };
        match &param.ty {
            ir::Type::Named { name, .. } => (name == &ty.name
                || java_type_has_bound(bundle, ty, name, &mut HashSet::new()))
            .then_some(param.ty.clone()),
            _ => None,
        }
    });
    let Some(ir::Type::Named {
        name: domain_name,
        args: domain_args,
    }) = equality_param
    else {
        return;
    };

    let domain_name = names.named_type(&domain_name);
    let pattern_type = if domain_args.is_empty() {
        domain_name.clone()
    } else {
        format!(
            "{}<{}>",
            domain_name,
            std::iter::repeat_n("?", domain_args.len())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let argument = if domain_args.is_empty() {
        "that".to_string()
    } else {
        format!("({domain_name}) that")
    };

    out.push_str("\n    @Override\n");
    out.push_str("    public boolean equals(Object other) {\n");
    out.push_str("        if (this == other) return true;\n");
    out.push_str(&format!(
        "        if (!(other instanceof {pattern_type} that)) return false;\n"
    ));
    out.push_str(&format!(
        "        return Boolean.TRUE.equals(this.equals({argument}));\n"
    ));
    out.push_str("    }\n");
}

fn java_type_has_bound(
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    expected: &str,
    seen: &mut HashSet<ir::TypeId>,
) -> bool {
    if !seen.insert(ty.id) {
        return false;
    }
    ty.with_bounds.iter().any(|bound| {
        let ir::Type::Named { name, .. } = bound else {
            return false;
        };
        name == expected
            || bundle
                .ir
                .types
                .iter()
                .find(|candidate| candidate.name == *name)
                .is_some_and(|parent| java_type_has_bound(bundle, parent, expected, seen))
    })
}

fn render_shape(
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    package: &JavaPackage,
    names: &JavaNames,
) -> String {
    let mut out = String::new();
    push_header(&mut out, package);
    let fields = ty
        .fields
        .iter()
        .map(|field| {
            format!(
                "{} {}",
                names.value_type(&field.ty),
                java_member_name(&field.name)
            )
        })
        .collect::<Vec<_>>();
    let mut components = fields.clone();
    if !ty.type_params.is_empty() {
        components.insert(0, "lume.core.LumeType[] __lume$type_args".to_string());
    }
    out.push_str(&format!(
        "{}record {}{}({}){} {{\n",
        java_type_visibility(ty),
        java_type_name(&ty.name),
        java_type_params(&ty.type_params),
        components.join(", "),
        java_implements_clause(ty, names)
    ));
    push_type_descriptor(&mut out, bundle, ty, package, names);
    push_instance_runtime_type_method(&mut out, ty);
    if !ty.type_params.is_empty() {
        out.push_str(&format!(
            "\n    public {} {{\n        __lume$type_args = __lume$type_args.clone();\n    }}\n",
            java_type_name(&ty.name)
        ));
        out.push_str("\n    public lume.core.LumeType[] __lume$type_args() {\n");
        out.push_str("        return __lume$type_args.clone();\n    }\n");
        push_erased_constructor(
            &mut out,
            ty,
            "public ",
            &fields.join(", "),
            ty.fields
                .iter()
                .map(|field| java_member_name(&field.name))
                .collect(),
        );
    }
    push_shape_value_methods(&mut out, bundle, ty, names);
    push_instance_methods(&mut out, bundle, ty, MethodShell::StubBody, names);
    out.push_str("}\n");
    out
}

fn push_shape_value_methods(
    out: &mut String,
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    names: &JavaNames,
) {
    let shape_name = java_type_name(&ty.name);
    let pattern_type = if ty.type_params.is_empty() {
        shape_name.clone()
    } else {
        format!(
            "{}<{}>",
            shape_name,
            std::iter::repeat_n("?", ty.type_params.len())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };

    let declares_equality = (java_type_has_bound(bundle, ty, "Eq", &mut HashSet::new())
        || java_type_has_bound(bundle, ty, "Hashed", &mut HashSet::new()))
        && ty.methods.iter().any(|method| {
            bundle
                .ir
                .function(*method)
                .is_some_and(|function| function.name == "equals" && function.params.len() == 1)
        });
    if declares_equality {
        push_class_equality_bridge(out, bundle, ty, names);
    } else {
        out.push_str("\n    @Override\n");
        out.push_str("    public boolean equals(Object other) {\n");
        out.push_str("        if (this == other) return true;\n");
        out.push_str(&format!(
            "        if (!(other instanceof {pattern_type} that)) return false;\n"
        ));
        if ty.fields.is_empty() {
            out.push_str("        return true;\n");
        } else {
            out.push_str("        return ");
            for (index, field) in ty.fields.iter().enumerate() {
                if index > 0 {
                    out.push_str("\n            && ");
                }
                let field_name = java_member_name(&field.name);
                out.push_str(&format!(
                    "java.util.Objects.equals(this.{field_name}, that.{field_name})"
                ));
            }
            out.push_str(";\n");
        }
        out.push_str("    }\n");
    }

    let declares_hash = java_type_has_bound(bundle, ty, "Hashed", &mut HashSet::new())
        && ty.methods.iter().any(|method| {
            bundle
                .ir
                .function(*method)
                .is_some_and(|function| function.name == "hash" && function.params.is_empty())
        });
    if declares_hash {
        push_class_hash_bridge(out, bundle, ty);
    } else if declares_equality {
        // Lume does not expose this shape as Hashed, but Java still requires
        // equal record instances to have matching Object hash codes.
        out.push_str("\n    @Override\n");
        out.push_str("    public int hashCode() {\n");
        out.push_str("        return 0;\n");
        out.push_str("    }\n");
    } else {
        out.push_str("\n    @Override\n");
        out.push_str("    public int hashCode() {\n");
        out.push_str("        return java.util.Objects.hash(");
        let mut hash_fields = ty.fields.iter().collect::<Vec<_>>();
        hash_fields.sort_by(|left, right| left.name.cmp(&right.name));
        out.push_str(
            &hash_fields
                .iter()
                .map(|field| format!("this.{}", java_member_name(&field.name)))
                .collect::<Vec<_>>()
                .join(", "),
        );
        out.push_str(");\n");
        out.push_str("    }\n");
    }
}

fn render_single(
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    package: &JavaPackage,
    names: &JavaNames,
) -> String {
    let mut out = String::new();
    let name = java_type_name(&ty.name);
    push_header(&mut out, package);
    out.push_str(&format!(
        "{}final class {name}{} {{\n",
        java_type_visibility(ty),
        java_implements_clause(ty, names)
    ));
    out.push_str(&format!(
        "    public static final {name} INSTANCE = new {name}();\n"
    ));
    push_type_descriptor(&mut out, bundle, ty, package, names);
    push_runtime_type_method(&mut out, false);
    out.push_str(&format!("    private {name}()"));
    if let Some(field_init) = ty
        .field_init
        .and_then(|id| bundle.ir.function(id))
        .and_then(|function| emit_field_initializer_constructor_body(bundle, function, names))
    {
        out.push_str(&field_init);
    } else {
        out.push_str(" {}\n");
    }
    push_fields(&mut out, ty, names);
    push_instance_methods(&mut out, bundle, ty, MethodShell::StubBody, names);
    out.push_str("}\n");
    out
}

fn render_interface(
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    package: &JavaPackage,
    names: &JavaNames,
) -> String {
    let mut out = String::new();
    push_header(&mut out, package);
    out.push_str(&format!(
        "{}interface {}{}{} {{\n",
        java_type_visibility(ty),
        java_type_name(&ty.name),
        java_type_params(&ty.type_params),
        java_extends_clause(ty, names)
    ));
    push_type_descriptor(&mut out, bundle, ty, package, names);
    push_runtime_type_method(&mut out, true);
    push_instance_methods(&mut out, bundle, ty, MethodShell::Abstract, names);
    out.push_str("}\n");
    out
}

fn render_annotation(
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    package: &JavaPackage,
    names: &JavaNames,
) -> String {
    let mut out = String::new();
    push_header(&mut out, package);
    out.push_str(&format!(
        "{}@interface {} {{\n",
        java_type_visibility(ty),
        java_type_name(&ty.name)
    ));
    push_type_descriptor(&mut out, bundle, ty, package, names);
    for field in &ty.fields {
        out.push_str("    ");
        out.push_str(&names.annotation_type(&field.ty));
        out.push(' ');
        out.push_str(&java_member_name(&field.name));
        out.push_str("();\n");
    }
    out.push_str("}\n");
    out
}

fn render_enum(
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    package: &JavaPackage,
    names: &JavaNames,
) -> String {
    let mut out = String::new();
    let enum_name = java_type_name(&ty.name);
    let type_params = java_type_params(&ty.type_params);
    let type_args = java_type_args(&ty.type_params);
    push_header(&mut out, package);

    if ty.enum_cases.is_empty() {
        out.push_str(&format!(
            "{}interface {enum_name}{type_params}{} {{\n",
            java_type_visibility(ty),
            java_extends_clause(ty, names)
        ));
    } else {
        let permits = ty
            .enum_cases
            .iter()
            .map(|case| format!("{enum_name}.{}", java_type_name(&case.name)))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "{}sealed interface {enum_name}{type_params}{} permits {permits} {{\n",
            java_type_visibility(ty),
            java_extends_clause(ty, names)
        ));
    }

    push_type_descriptor(&mut out, bundle, ty, package, names);
    push_runtime_type_method(&mut out, true);
    push_instance_methods(&mut out, bundle, ty, MethodShell::DefaultBody, names);

    for case in &ty.enum_cases {
        out.push('\n');
        push_union_variant(
            &mut out,
            bundle,
            case,
            &enum_name,
            &type_params,
            &type_args,
            &ty.type_params,
            names,
        );
    }

    out.push_str("}\n");
    out
}

fn push_union_variant(
    out: &mut String,
    bundle: &BackendBundle,
    case: &ir::EnumCase,
    union_name: &str,
    type_params: &str,
    type_args: &str,
    type_param_names: &[String],
    names: &JavaNames,
) {
    let case_name = java_type_name(&case.name);
    match case.kind {
        TypeKind::Object => {
            out.push_str(&format!(
                "    final class {case_name}{type_params} implements {union_name}{type_args} {{\n"
            ));
            let wildcards = java_wildcard_type_args(type_param_names.len());
            let constructor_args = if type_param_names.is_empty() {
                ""
            } else {
                "<>"
            };
            out.push_str(&format!(
                "        private static final {case_name}{wildcards} INSTANCE = new {case_name}{constructor_args}();\n"
            ));
            out.push_str(&format!("        private {case_name}() {{}}\n"));
            if type_param_names.is_empty() {
                out.push_str(&format!(
                    "        public static {case_name} instance() {{ return INSTANCE; }}\n"
                ));
            } else {
                out.push_str("        @SuppressWarnings(\"unchecked\")\n");
                out.push_str(&format!(
                    "        public static {type_params} {case_name}{type_args} instance() {{ return ({case_name}{type_args}) INSTANCE; }}\n"
                ));
            }
            out.push_str(&format!(
                "        @Override public String toString() {{ return \"{case_name}\"; }}\n"
            ));
            push_case_methods(out, bundle, case, names);
            out.push_str("    }\n");
        }
        TypeKind::Class => {
            out.push_str(&format!(
                "    final class {case_name}{type_params} implements {union_name}{type_args} {{\n"
            ));
            for field in &case.fields {
                let final_modifier = if field.mutable { "" } else { "final " };
                out.push_str(&format!(
                    "        {final_modifier}{} {};\n",
                    names.value_type(&field.ty),
                    java_member_name(&field.name)
                ));
            }
            out.push_str(&format!("        public {case_name}("));
            out.push_str(
                &case
                    .fields
                    .iter()
                    .map(|field| {
                        format!(
                            "{} {}",
                            names.value_type(&field.ty),
                            java_member_name(&field.name)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            out.push_str(") {\n");
            for field in &case.fields {
                let name = java_member_name(&field.name);
                out.push_str(&format!("            this.{name} = {name};\n"));
            }
            out.push_str("        }\n");
            for field in &case.fields {
                let name = java_member_name(&field.name);
                out.push_str(&format!(
                    "        public {} {name}() {{ return {name}; }}\n",
                    names.value_type(&field.ty)
                ));
            }
            push_union_class_value_methods(out, case, &case_name, type_param_names);
            push_case_methods(out, bundle, case, names);
            out.push_str("    }\n");
        }
        TypeKind::Record | TypeKind::Enum => {
            out.push_str("    record ");
            out.push_str(&case_name);
            out.push_str(type_params);
            out.push('(');
            out.push_str(
                &case
                    .fields
                    .iter()
                    .map(|field| {
                        format!(
                            "{} {}",
                            names.value_type(&field.ty),
                            java_member_name(&field.name)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            out.push_str(") implements ");
            out.push_str(union_name);
            out.push_str(type_args);
            if case.methods.is_empty() {
                out.push_str(" {}\n");
            } else {
                out.push_str(" {\n");
                push_case_methods(out, bundle, case, names);
                out.push_str("    }\n");
            }
        }
        _ => unreachable!("unsupported declared union variant kind"),
    }
}

/// Methods and getters one declared-union alternative declares for itself,
/// nested inside the variant's Java class or record.
fn push_case_methods(
    out: &mut String,
    bundle: &BackendBundle,
    case: &ir::EnumCase,
    names: &JavaNames,
) {
    for method_id in &case.methods {
        let Some(function) = bundle.ir.function(*method_id) else {
            continue;
        };
        out.push('\n');
        out.push_str("        ");
        out.push_str(java_member_visibility(function.visibility));
        push_function_signature(out, function, names);
        push_function_body(out, bundle, function, names);
        let prefix = match function.visibility {
            Visibility::Default => "        public ",
            Visibility::Internal => "        ",
            Visibility::Private => "        private ",
        };
        let has_fixed_overload = variadic_fixed_arity(function).is_some_and(|arity| {
            case.methods
                .iter()
                .filter_map(|id| bundle.ir.function(*id))
                .any(|other| {
                    other.id != function.id
                        && other.name == function.name
                        && other.params.len() == arity
                })
        });
        push_variadic_bridge_method(
            out,
            function,
            names,
            prefix,
            &function.name,
            has_fixed_overload,
        );
    }
}

fn push_union_class_value_methods(
    out: &mut String,
    case: &ir::EnumCase,
    case_name: &str,
    type_param_names: &[String],
) {
    let pattern_type = if type_param_names.is_empty() {
        case_name.to_string()
    } else {
        format!(
            "{}<{}>",
            case_name,
            std::iter::repeat_n("?", type_param_names.len())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    out.push_str("\n        @Override\n");
    out.push_str("        public boolean equals(Object other) {\n");
    out.push_str("            if (this == other) return true;\n");
    out.push_str(&format!(
        "            if (!(other instanceof {pattern_type} that)) return false;\n"
    ));
    if case.fields.is_empty() {
        out.push_str("            return true;\n");
    } else {
        out.push_str("            return ");
        for (index, field) in case.fields.iter().enumerate() {
            if index > 0 {
                out.push_str("\n                && ");
            }
            let field_name = java_member_name(&field.name);
            out.push_str(&format!(
                "java.util.Objects.equals(this.{field_name}, that.{field_name})"
            ));
        }
        out.push_str(";\n");
    }
    out.push_str("        }\n");

    let mut fields = case.fields.iter().collect::<Vec<_>>();
    fields.sort_by(|left, right| left.name.cmp(&right.name));
    out.push_str("\n        @Override\n");
    out.push_str("        public int hashCode() {\n");
    out.push_str("            return java.util.Objects.hash(");
    out.push_str(
        &fields
            .iter()
            .map(|field| format!("this.{}", java_member_name(&field.name)))
            .collect::<Vec<_>>()
            .join(", "),
    );
    out.push_str(");\n");
    out.push_str("        }\n");
}

fn java_type_visibility(ty: &ir::TypeDef) -> &'static str {
    match ty.visibility {
        ast::Visibility::Private | ast::Visibility::Internal => "",
        ast::Visibility::Default => "public ",
    }
}

fn java_member_visibility(visibility: Visibility) -> &'static str {
    match visibility {
        Visibility::Default => "public ",
        Visibility::Internal => "",
        Visibility::Private => "private ",
    }
}

fn is_anonymous_object_type(ty: &ir::TypeDef) -> bool {
    ty.name.starts_with("__LumeObject_")
}

fn java_implements_clause(ty: &ir::TypeDef, names: &JavaNames) -> String {
    java_bound_clause(" implements ", ty, names)
}

fn java_extends_clause(ty: &ir::TypeDef, names: &JavaNames) -> String {
    java_bound_clause(" extends ", ty, names)
}

fn java_bound_clause(prefix: &str, ty: &ir::TypeDef, names: &JavaNames) -> String {
    let mut bounds = ty
        .with_bounds
        .iter()
        .filter_map(|bound| java_bound_type(bound, names))
        .collect::<Vec<_>>();
    if ty.kind != TypeKind::Annotation && !bounds.iter().any(|bound| bound == "lume.core.LumeTyped")
    {
        bounds.push("lume.core.LumeTyped".to_string());
    }
    if bounds.is_empty() {
        String::new()
    } else {
        format!("{prefix}{}", bounds.join(", "))
    }
}

fn java_bound_type(bound: &ir::Type, names: &JavaNames) -> Option<String> {
    match bound {
        ir::Type::Named { .. } => Some(names.value_type(bound)),
        _ => None,
    }
}

fn push_header(out: &mut String, package: &JavaPackage) {
    out.push_str("// Generated by Lume Java backend.\n");
    if let Some(name) = &package.name {
        out.push_str("package ");
        out.push_str(name);
        out.push_str(";\n\n");
    }
}

#[derive(Debug, Clone)]
struct JavaQualifiedTypeReference {
    start: usize,
    end: usize,
    qualified_name: String,
    simple_name: String,
}

fn use_java_imports(
    source: &str,
    current_package: Option<&str>,
    local_type_names: &HashSet<String>,
) -> String {
    let references = java_qualified_type_references(source);
    if references.is_empty() {
        return source.to_string();
    }

    let mut qualified_by_simple: HashMap<String, HashSet<String>> = HashMap::new();
    for reference in &references {
        qualified_by_simple
            .entry(reference.simple_name.clone())
            .or_default()
            .insert(reference.qualified_name.clone());
    }

    let mut shortened = HashSet::new();
    let mut imports = Vec::new();
    for (simple_name, qualified_names) in qualified_by_simple {
        if local_type_names.contains(&simple_name) {
            for qualified_name in qualified_names {
                let package = qualified_name
                    .rsplit_once('.')
                    .map(|(package, _)| package)
                    .unwrap_or_default();
                if Some(package) == current_package {
                    shortened.insert(qualified_name);
                }
            }
            continue;
        }
        if qualified_names.len() != 1 {
            continue;
        }
        let qualified_name = qualified_names
            .into_iter()
            .next()
            .expect("one qualified Java type name");
        shortened.insert(qualified_name.clone());
        let package = qualified_name
            .rsplit_once('.')
            .map(|(package, _)| package)
            .unwrap_or_default();
        if Some(package) != current_package && package != "java.lang" {
            imports.push(qualified_name);
        }
    }
    if shortened.is_empty() {
        return source.to_string();
    }

    let mut rewritten = String::with_capacity(source.len());
    let mut cursor = 0;
    for reference in references {
        if !shortened.contains(&reference.qualified_name) {
            continue;
        }
        rewritten.push_str(&source[cursor..reference.start]);
        rewritten.push_str(&reference.simple_name);
        cursor = reference.end;
    }
    rewritten.push_str(&source[cursor..]);

    imports.sort();
    imports.dedup();
    if imports.is_empty() {
        return rewritten;
    }
    let import_block = imports
        .iter()
        .map(|name| format!("import {name};"))
        .collect::<Vec<_>>()
        .join("\n");
    let insertion = if let Some(package_start) = rewritten.find("\npackage ") {
        rewritten[package_start + 1..]
            .find(";\n")
            .map(|index| package_start + 1 + index + 2)
            .unwrap_or(package_start + 1)
    } else {
        rewritten.find('\n').map(|index| index + 1).unwrap_or(0)
    };
    let mut with_imports = String::with_capacity(rewritten.len() + import_block.len() + 2);
    with_imports.push_str(&rewritten[..insertion]);
    with_imports.push('\n');
    with_imports.push_str(&import_block);
    with_imports.push_str("\n\n");
    with_imports.push_str(rewritten[insertion..].trim_start_matches('\n'));
    with_imports
}

fn java_qualified_type_references(source: &str) -> Vec<JavaQualifiedTypeReference> {
    let bytes = source.as_bytes();
    let mut references = Vec::new();
    let mut index = 0;
    let mut in_string = false;
    let mut in_char = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    while index < bytes.len() {
        if in_string {
            if bytes[index] == b'\\' {
                index = (index + 2).min(bytes.len());
            } else {
                in_string = bytes[index] != b'"';
                index += 1;
            }
            continue;
        }
        if in_char {
            if bytes[index] == b'\\' {
                index = (index + 2).min(bytes.len());
            } else {
                in_char = bytes[index] != b'\'';
                index += 1;
            }
            continue;
        }
        if in_line_comment {
            in_line_comment = bytes[index] != b'\n';
            index += 1;
            continue;
        }
        if in_block_comment {
            if bytes[index..].starts_with(b"*/") {
                in_block_comment = false;
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if bytes[index..].starts_with(b"//") {
            in_line_comment = true;
            index += 2;
            continue;
        }
        if bytes[index..].starts_with(b"/*") {
            in_block_comment = true;
            index += 2;
            continue;
        }
        if bytes[index] == b'"' {
            in_string = true;
            index += 1;
            continue;
        }
        if bytes[index] == b'\'' {
            in_char = true;
            index += 1;
            continue;
        }
        if !is_java_identifier_start(bytes[index]) {
            index += 1;
            continue;
        }

        let start = index;
        let mut segments = Vec::new();
        loop {
            let segment_start = index;
            index += 1;
            while index < bytes.len() && is_java_identifier_part(bytes[index]) {
                index += 1;
            }
            segments.push((segment_start, index));
            if index + 1 >= bytes.len()
                || bytes[index] != b'.'
                || !is_java_identifier_start(bytes[index + 1])
            {
                break;
            }
            index += 1;
        }
        let Some(type_index) = segments
            .iter()
            .position(|(start, _)| bytes[*start].is_ascii_uppercase())
        else {
            continue;
        };
        if type_index == 0 {
            continue;
        }
        let type_end = segments[type_index].1;
        let qualified_name = source[start..type_end].to_string();
        let simple_name = source[segments[type_index].0..type_end].to_string();
        references.push(JavaQualifiedTypeReference {
            start,
            end: type_end,
            qualified_name,
            simple_name,
        });
    }
    references
}

fn is_java_identifier_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$')
}

fn is_java_identifier_part(byte: u8) -> bool {
    is_java_identifier_start(byte) || byte.is_ascii_digit()
}

fn annotate_java_lines(out: &mut String, start: usize, source_line: usize) {
    if start >= out.len() {
        return;
    }
    let generated = out[start..].to_string();
    let mut annotated = String::with_capacity(generated.len() + 24);
    for line in generated.split_inclusive('\n') {
        let (contents, newline) = line
            .strip_suffix('\n')
            .map(|contents| (contents, "\n"))
            .unwrap_or((line, ""));
        annotated.push_str(contents);
        if !contents.trim().is_empty() && !contents.contains("// line:") {
            annotated.push_str(&format!(" // line: {source_line}"));
        }
        annotated.push_str(newline);
    }
    out.truncate(start);
    out.push_str(&annotated);
}

fn push_fields(out: &mut String, ty: &ir::TypeDef, names: &JavaNames) {
    for field in &ty.fields {
        out.push_str("    ");
        out.push_str(java_member_visibility(field.visibility));
        out.push_str(&names.value_type(&field.ty));
        out.push(' ');
        out.push_str(&java_member_name(&field.name));
        out.push_str(";\n");
    }
}

fn push_type_descriptor(
    out: &mut String,
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    package: &JavaPackage,
    names: &JavaNames,
) {
    out.push_str("    public static final lume.core.LumeType TYPE = ");
    out.push_str(&type_descriptor_expr(bundle, ty, package, names));
    out.push_str(";\n");
    if matches!(ty.kind, TypeKind::Class | TypeKind::Record) && !ty.type_params.is_empty() {
        out.push_str("    public static final String LUME_GENERIC_METADATA = \"constructor\";\n");
    }
    out.push_str("    public static final String LUME_KIND = ");
    out.push_str(&java_string_literal(lume_type_kind_name(ty.kind)));
    out.push_str(";\n");
    out.push_str("    public static final String LUME_DEFAULT_FIELDS = ");
    out.push_str(&java_string_literal(
        &ty.fields
            .iter()
            .filter(|field| field.initializer.is_some())
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>()
            .join(","),
    ));
    out.push_str(";\n");
    out.push_str("    public static final String LUME_DEFAULT_FIELD_VALUES = ");
    out.push_str(&java_string_literal(&lume_default_field_values(&ty.fields)));
    out.push_str(";\n");
}

fn lume_type_kind_name(kind: TypeKind) -> &'static str {
    match kind {
        TypeKind::Annotation => "annotation",
        TypeKind::Class => "class",
        TypeKind::Record => "shape",
        TypeKind::Object => "object",
        TypeKind::Interface => "interface",
        TypeKind::Mixin => "mixin",
        TypeKind::Enum => "union",
    }
}

fn lume_default_field_values(fields: &[ir::Field]) -> String {
    fields
        .iter()
        .filter_map(|field| {
            field.initializer.as_ref().and_then(|initializer| {
                lume_constant_metadata(initializer)
                    .map(|value| format!("{}\t{}", metadata_escape(&field.name), value))
            })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn lume_constant_metadata(value: &ir::Constant) -> Option<String> {
    let (tag, body) = match value {
        ir::Constant::Unit => ("unit", String::new()),
        ir::Constant::OptionNone => return None,
        ir::Constant::Bool(value) => ("bool", value.to_string()),
        ir::Constant::Int(value) => ("int", value.to_string()),
        ir::Constant::Float(value) => ("float", value.to_string()),
        ir::Constant::Decimal(value) => ("decimal", value.clone()),
        ir::Constant::String(value) => ("str", metadata_escape(&decode_lume_string_literal(value))),
        ir::Constant::List(_) => return None,
    };
    Some(format!("{tag}\t{body}"))
}

fn metadata_escape(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            ch => out.push(ch),
        }
    }
    out
}

fn push_runtime_type_method(out: &mut String, default_method: bool) {
    out.push('\n');
    out.push_str("    ");
    if default_method {
        out.push_str("default ");
    } else {
        out.push_str("public ");
    }
    out.push_str("lume.core.LumeType runtimeType() {\n");
    out.push_str("        return TYPE;\n");
    out.push_str("    }\n");
}

fn push_instance_runtime_type_method(out: &mut String, ty: &ir::TypeDef) {
    if ty.type_params.is_empty() {
        push_runtime_type_method(out, false);
        return;
    }
    out.push_str("\n    public lume.core.LumeType runtimeType() {\n");
    out.push_str("        return this.__lume$type_args.length == 0 ? TYPE : lume.core.LumeType.applied(TYPE, this.__lume$type_args);\n");
    out.push_str("    }\n");
}

fn type_descriptor_expr(
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    package: &JavaPackage,
    names: &JavaNames,
) -> String {
    let name = java_string_literal(&ty.name);
    let qualified_name = qualified_type_name(ty, package);
    let qualified = java_string_literal(&qualified_name);
    let fields = type_field_array_expr(&ty.fields, names, &ty.type_params);
    let methods = type_method_array_expr(bundle, ty, names);
    let annotations = annotation_array_expr(&ty.annotations);
    match ty.kind {
        TypeKind::Annotation => {
            format!(
                "lume.core.LumeType.annotationType({name}, {qualified}, {fields}, {annotations})"
            )
        }
        TypeKind::Class => {
            format!(
                "lume.core.LumeType.classType({name}, {qualified}, {fields}, {methods}, {annotations})"
            )
        }
        TypeKind::Record => {
            format!(
                "lume.core.LumeType.shapeType({name}, {qualified}, {fields}, {methods}, {annotations})"
            )
        }
        TypeKind::Object => {
            format!(
                "lume.core.LumeType.objectType({name}, {qualified}, {fields}, {methods}, {annotations})"
            )
        }
        TypeKind::Interface => {
            format!(
                "lume.core.LumeType.interfaceType({name}, {qualified}, {methods}, {annotations})"
            )
        }
        TypeKind::Enum => format!(
            "lume.core.LumeType.unionType({}, {}, {}, {}, {})",
            name,
            qualified,
            enum_case_array_expr(ty, names, &qualified_name),
            methods,
            annotations
        ),
        TypeKind::Mixin => unreachable!("mixins have no runtime type descriptor"),
    }
}

fn qualified_type_name(ty: &ir::TypeDef, package: &JavaPackage) -> String {
    package
        .name
        .as_ref()
        .map(|package| format!("{}.{}", package, java_type_name(&ty.name)))
        .unwrap_or_else(|| java_type_name(&ty.name))
}

fn type_field_array_expr(
    fields: &[ir::Field],
    names: &JavaNames,
    type_params: &[String],
) -> String {
    let parameters = type_params
        .iter()
        .enumerate()
        .map(|(index, name)| {
            (
                name.clone(),
                format!(
                    "lume.core.LumeType.parameter({}, {index})",
                    java_string_literal(name)
                ),
            )
        })
        .collect::<HashMap<_, _>>();
    let items = fields
        .iter()
        .map(|field| {
            format!(
                "lume.core.LumeField.of({}, {}, {}, {})",
                java_string_literal(&field.name),
                if ir_type_uses_type_parameter(&field.ty, &parameters) {
                    type_value_expr_impl(&field.ty, names, &parameters, true)
                } else {
                    type_value_expr_with_params(&field.ty, names, type_params)
                },
                annotation_array_expr(&field.annotations),
                !matches!(field.visibility, Visibility::Default)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("new lume.core.LumeField[] {{{items}}}")
}

fn type_method_array_expr(bundle: &BackendBundle, ty: &ir::TypeDef, names: &JavaNames) -> String {
    let items = ty
        .methods
        .iter()
        .filter_map(|method_id| bundle.ir.function(*method_id))
        .filter(|method| method.name != "new" && method.visibility == Visibility::Default)
        .map(|method| method_descriptor_expr(ty, method, names))
        .collect::<Vec<_>>()
        .join(", ");
    format!("new lume.core.LumeMethod[] {{{items}}}")
}

fn method_descriptor_expr(owner: &ir::TypeDef, method: &ir::Function, names: &JavaNames) -> String {
    let type_params = owner
        .type_params
        .iter()
        .chain(method.type_params.iter())
        .cloned()
        .collect::<Vec<_>>();
    let params = method
        .params
        .iter()
        .filter_map(|param| method.locals.get(param.0))
        .filter(|local| !is_reified_type_param_local(&local.name))
        .map(|local| {
            format!(
                "lume.core.LumeParam.of({}, {})",
                java_string_literal(&local.name),
                type_value_expr_with_params(&local.ty, names, &type_params)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "lume.core.LumeMethod.of({}, {}, new lume.core.LumeParam[] {{{}}}, {}, {})",
        java_string_literal(&method.name),
        type_value_expr_with_params(&method.return_ty, names, &type_params),
        params,
        annotation_array_expr(&method.annotations),
        method_invoker_expr(owner, method, names)
    )
}

fn method_invoker_expr(owner: &ir::TypeDef, method: &ir::Function, names: &JavaNames) -> String {
    if matches!(owner.kind, TypeKind::Interface | TypeKind::Annotation) {
        return "null".to_string();
    }

    let type_params = owner
        .type_params
        .iter()
        .chain(method.type_params.iter())
        .cloned()
        .collect::<Vec<_>>();
    let owner_type = java_type_name(&owner.name);
    let receiver = format!("(({owner_type}) receiver)");
    let args = method
        .params
        .iter()
        .filter_map(|param| method.locals.get(param.0))
        .enumerate()
        .map(|(index, local)| {
            format!(
                "(({}) args[{}])",
                invoker_erased_value_type(&local.ty, names, &type_params),
                index
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let call = format!("{}.{}({})", receiver, java_member_name(&method.name), args);
    if is_java_void_type(&method.return_ty) {
        format!("(receiver, args) -> {{ {call}; return lume.core.LumeUnit.INSTANCE; }}")
    } else {
        format!("(receiver, args) -> {call}")
    }
}

fn invoker_erased_value_type(ty: &ir::Type, names: &JavaNames, type_params: &[String]) -> String {
    match ty {
        ir::Type::TypeParam(_) | ir::Type::Unknown | ir::Type::Union(_) => "Object".to_string(),
        ir::Type::Never => "lume.core.LumePanic".to_string(),
        ir::Type::Unit => "lume.core.LumeUnit".to_string(),
        ir::Type::Bool => "Boolean".to_string(),
        ir::Type::Int => "Long".to_string(),
        ir::Type::Float => "Double".to_string(),
        ir::Type::Str => "String".to_string(),
        ir::Type::Function { params, .. } => erased_function_type_name(params.len()),
        ir::Type::Named { name, .. } if is_reflection_type(name) => {
            "lume.core.LumeType".to_string()
        }
        ir::Type::Named { name, args } if is_builtin_container(name) && !args.is_empty() => {
            invoker_erased_container_type(name, names)
        }
        ir::Type::Named { name, args }
            if args.is_empty() && type_params.iter().any(|param| param == name) =>
        {
            "Object".to_string()
        }
        ir::Type::Named { name, args } if args.is_empty() => java_named_builtin_value(name)
            .or_else(|| names.java_types.get(name).cloned())
            .unwrap_or_else(|| java_type_name(name)),
        ir::Type::Named { name, .. } => names.named_type(name),
        ir::Type::Record(_) => "Object".to_string(),
    }
}

fn erased_function_type_name(arity: usize) -> String {
    match arity {
        0 => "java.util.function.Supplier".to_string(),
        1 => "java.util.function.Function".to_string(),
        2 => "java.util.function.BiFunction".to_string(),
        3..=MAX_JAVA_FUNCTION_ARITY => format!("lume.core.Function{arity}"),
        _ => "Object".to_string(),
    }
}

fn emit_functional_call(target: &str, args: &[String]) -> Option<String> {
    if args.len() > MAX_JAVA_FUNCTION_ARITY {
        return None;
    }
    if args.is_empty() {
        Some(format!("{target}.get()"))
    } else {
        Some(format!("{target}.apply({})", args.join(", ")))
    }
}

fn is_reified_type_param_local(name: &str) -> bool {
    name.starts_with(ir::TYPE_METADATA_PREFIX)
}

fn invoker_erased_container_type(name: &str, names: &JavaNames) -> String {
    match name {
        "Array" => "lume.core.LumeArray".to_string(),
        "Either" => "lume.core.Either".to_string(),
        "Pair" => "lume.core.Pair".to_string(),
        "Entry" => "lume.core.Entry".to_string(),
        "Indexed" => "lume.core.Indexed".to_string(),
        "Zipped" => "lume.core.Zipped".to_string(),
        "Iterator" => "lume.core.LumeIterator".to_string(),
        "Vector" => "lume.core.LumeVector".to_string(),
        "LinkedList" => "lume.core.LumeLinkedList".to_string(),
        "Map" => "lume.core.LumeMap".to_string(),
        "Option" => "lume.core.Option".to_string(),
        "Result" => "lume.core.Result".to_string(),
        "Set" => "lume.core.LumeSet".to_string(),
        _ => names.named_type(name),
    }
}

fn enum_case_array_expr(ty: &ir::TypeDef, names: &JavaNames, owner_qualified_name: &str) -> String {
    let items = ty
        .enum_cases
        .iter()
        .map(|case| {
            format!(
                "lume.core.LumeUnionAlternative.of({}, {}, {}, {})",
                java_string_literal(owner_qualified_name),
                java_string_literal(&case.name),
                type_field_array_expr(&case.fields, names, &ty.type_params),
                annotation_array_expr(&case.annotations)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("new lume.core.LumeUnionAlternative[] {{{items}}}")
}

fn annotation_array_expr(annotations: &[ir::Annotation]) -> String {
    let items = annotations
        .iter()
        .map(annotation_expr)
        .collect::<Vec<_>>()
        .join(", ");
    format!("new lume.core.LumeAnnotation[] {{{items}}}")
}

fn annotation_expr(annotation: &ir::Annotation) -> String {
    let fields = annotation
        .fields
        .iter()
        .map(|field| {
            format!(
                "lume.core.LumeAnnotationField.of({}, {})",
                java_string_literal(&field.name),
                annotation_value_expr(&field.value)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "lume.core.LumeAnnotation.of({}, new lume.core.LumeAnnotationField[] {{{}}})",
        java_string_literal(&annotation.name),
        fields
    )
}

fn annotation_value_expr(value: &ir::AnnotationValue) -> String {
    match value {
        ir::AnnotationValue::Bool(value) => value.to_string(),
        ir::AnnotationValue::Int(value) => format!("{value}L"),
        ir::AnnotationValue::Float(value) => java_float_literal(*value),
        ir::AnnotationValue::Decimal(value) => format!(
            "lume.core.LumeDecimal.literal({})",
            java_string_literal(value)
        ),
        ir::AnnotationValue::String(value) => java_string_literal(value),
        ir::AnnotationValue::List(items) => format!(
            "lume.core.LumeVector.of({})",
            items
                .iter()
                .map(annotation_value_expr)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ir::AnnotationValue::Record(fields) => {
            let entries = fields
                .iter()
                .map(|field| {
                    format!(
                        "lume.core.LumeShape.of(\"key\", {}, \"value\", {})",
                        java_string_literal(&field.name),
                        annotation_value_expr(&field.value)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("lume.core.LumeMap.fromParts({entries})")
        }
        ir::AnnotationValue::EnumCase(path) => java_string_literal(&path.join(".")),
        ir::AnnotationValue::Unresolved(value) => java_string_literal(value),
    }
}

fn type_value_expr(ty: &ir::Type, names: &JavaNames) -> String {
    type_value_expr_with_params(ty, names, &[])
}

fn type_value_expr_with_evidence(
    ty: &ir::Type,
    names: &JavaNames,
    evidence: &HashMap<String, String>,
) -> String {
    type_value_expr_impl(ty, names, evidence, false)
}

fn ir_type_uses_type_parameter(ty: &ir::Type, parameters: &HashMap<String, String>) -> bool {
    match ty {
        ir::Type::TypeParam(name) => parameters.contains_key(name),
        ir::Type::Named { name, args } => {
            parameters.contains_key(name)
                || args
                    .iter()
                    .any(|arg| ir_type_uses_type_parameter(arg, parameters))
        }
        ir::Type::Union(items) => items
            .iter()
            .any(|item| ir_type_uses_type_parameter(item, parameters)),
        ir::Type::Function { params, ret } => {
            ir_type_uses_type_parameter(ret, parameters)
                || params
                    .iter()
                    .any(|param| ir_type_uses_type_parameter(param, parameters))
        }
        ir::Type::Record(fields) => fields
            .iter()
            .any(|field| ir_type_uses_type_parameter(&field.ty, parameters)),
        _ => false,
    }
}

fn type_value_expr_impl(
    ty: &ir::Type,
    names: &JavaNames,
    evidence: &HashMap<String, String>,
    template: bool,
) -> String {
    let item_expr = |item: &ir::Type| type_value_expr_impl(item, names, evidence, template);
    match ty {
        ir::Type::TypeParam(name) => evidence
            .get(name)
            .cloned()
            .unwrap_or_else(|| type_value_expr(ty, names)),
        ir::Type::Named { name, args } if args.is_empty() => evidence
            .get(name)
            .cloned()
            .unwrap_or_else(|| type_value_expr(ty, names)),
        ir::Type::Named { name, args } => {
            let base = if template
                || is_builtin_container(name)
                || is_reflection_type(name)
                || matches!(name.as_str(), "Iterable" | "Eq" | "Hashed" | "Comparable")
            {
                format!(
                    "lume.core.LumeType.primitive({})",
                    java_string_literal(name)
                )
            } else {
                type_value_expr(&ir::Type::named(name), names)
            };
            let arguments = args.iter().map(item_expr).collect::<Vec<_>>().join(", ");
            format!("lume.core.LumeType.applied({base}, {arguments})")
        }
        ir::Type::Union(items) => {
            let arguments = items.iter().map(item_expr).collect::<Vec<_>>().join(", ");
            format!("lume.core.LumeType.union({arguments})")
        }
        ir::Type::Function { params, ret } => {
            let arguments = params
                .iter()
                .chain(std::iter::once(ret.as_ref()))
                .map(item_expr)
                .collect::<Vec<_>>()
                .join(", ");
            format!("lume.core.LumeType.function({arguments})")
        }
        ir::Type::Record(fields) => {
            let arguments = fields
                .iter()
                .map(|field| {
                    format!(
                        "lume.core.LumeField.of({}, {})",
                        java_string_literal(&field.name),
                        item_expr(&field.ty)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("lume.core.LumeType.anonymousShape({arguments})")
        }
        _ => type_value_expr(ty, names),
    }
}

fn type_value_expr_with_params(ty: &ir::Type, names: &JavaNames, type_params: &[String]) -> String {
    match ty {
        ir::Type::Unknown => "lume.core.LumeType.primitive(\"Unknown\")".to_string(),
        ir::Type::Never => "lume.core.LumeType.primitive(\"Never\")".to_string(),
        ir::Type::Unit => "lume.core.LumeType.primitive(\"Unit\")".to_string(),
        ir::Type::Bool => "lume.core.LumeType.primitive(\"Bool\")".to_string(),
        ir::Type::Int => "lume.core.LumeType.primitive(\"Int\")".to_string(),
        ir::Type::Float => "lume.core.LumeType.primitive(\"Float\")".to_string(),
        ir::Type::Str => "lume.core.LumeType.primitive(\"Str\")".to_string(),
        ir::Type::Named { name, args }
            if args.is_empty() && java_named_builtin_value(name).is_some() =>
        {
            format!(
                "lume.core.LumeType.primitive({})",
                java_string_literal(name)
            )
        }
        ir::Type::Named { name, args } if args.is_empty() && type_params.contains(name) => {
            format!(
                "lume.core.LumeType.primitive({})",
                java_string_literal(name)
            )
        }
        ir::Type::Named { name, args } if args.is_empty() && names.is_java_type(name) => {
            if names.java_generated_types.contains(name) {
                return format!("{}.TYPE", names.named_type(name));
            }
            format!(
                "lume.core.LumeType.classType({}, {}, new lume.core.LumeField[] {{}}, new lume.core.LumeMethod[] {{}})",
                java_string_literal(name),
                java_string_literal(&names.named_type(name))
            )
        }
        ir::Type::Named { name, args } if args.is_empty() => {
            format!("{}.TYPE", java_type_name(name))
        }
        ir::Type::Named { name, args } => {
            let rendered = format!(
                "{}[{}]",
                name,
                args.iter()
                    .map(|arg| type_descriptor_name(arg))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            format!(
                "lume.core.LumeType.primitive({})",
                java_string_literal(&rendered)
            )
        }
        ir::Type::Union(members) => format!(
            "lume.core.LumeType.primitive({})",
            java_string_literal(
                &members
                    .iter()
                    .map(type_descriptor_name)
                    .collect::<Vec<_>>()
                    .join(" | ")
            )
        ),
        ir::Type::Record(_) => "lume.core.LumeType.primitive(\"AnonymousShape\")".to_string(),
        ir::Type::Function { .. } => "lume.core.LumeType.primitive(\"Function\")".to_string(),
        ir::Type::TypeParam(name) => {
            format!(
                "lume.core.LumeType.primitive({})",
                java_string_literal(name)
            )
        }
    }
}

fn type_descriptor_name(ty: &ir::Type) -> String {
    match ty {
        ir::Type::Unknown => "Unknown".to_string(),
        ir::Type::Never => "Never".to_string(),
        ir::Type::Unit => "Unit".to_string(),
        ir::Type::Bool => "Bool".to_string(),
        ir::Type::Int => "Int".to_string(),
        ir::Type::Float => "Float".to_string(),
        ir::Type::Str => "Str".to_string(),
        ir::Type::Named { name, args } if args.is_empty() => name.clone(),
        ir::Type::Named { name, args } => format!(
            "{}[{}]",
            name,
            args.iter()
                .map(type_descriptor_name)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ir::Type::Union(members) => members
            .iter()
            .map(type_descriptor_name)
            .collect::<Vec<_>>()
            .join(" | "),
        ir::Type::Record(_) => "AnonymousShape".to_string(),
        ir::Type::Function { .. } => "Function".to_string(),
        ir::Type::TypeParam(name) => name.clone(),
    }
}

fn push_instance_methods(
    out: &mut String,
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    shell: MethodShell,
    names: &JavaNames,
) {
    for method_id in &ty.methods {
        let Some(function) = bundle.ir.function(*method_id) else {
            continue;
        };
        if function.name == "new" {
            continue;
        }
        out.push('\n');
        out.push_str("    ");
        match shell {
            MethodShell::DefaultBody => out.push_str("default "),
            MethodShell::StubBody => out.push_str(java_member_visibility(function.visibility)),
            MethodShell::Abstract => {}
        }
        push_function_signature(out, function, names);
        match shell {
            MethodShell::Abstract => {
                out.push_str(";\n");
                let has_fixed_overload = variadic_fixed_arity(function).is_some_and(|arity| {
                    ty.methods
                        .iter()
                        .filter_map(|id| bundle.ir.function(*id))
                        .any(|other| {
                            other.id != function.id
                                && other.name == function.name
                                && other.params.len() == arity
                        })
                });
                push_variadic_bridge_method(
                    out,
                    function,
                    names,
                    "    default ",
                    &function.name,
                    has_fixed_overload,
                );
            }
            MethodShell::DefaultBody | MethodShell::StubBody => {
                push_function_body(out, bundle, function, names);
                let prefix = match shell {
                    MethodShell::DefaultBody => "    default ",
                    MethodShell::StubBody => match function.visibility {
                        Visibility::Default => "    public ",
                        Visibility::Internal => "    ",
                        Visibility::Private => "    private ",
                    },
                    MethodShell::Abstract => unreachable!(),
                };
                let has_fixed_overload = variadic_fixed_arity(function).is_some_and(|arity| {
                    ty.methods
                        .iter()
                        .filter_map(|id| bundle.ir.function(*id))
                        .any(|other| {
                            other.id != function.id
                                && other.name == function.name
                                && other.params.len() == arity
                        })
                });
                push_variadic_bridge_method(
                    out,
                    function,
                    names,
                    prefix,
                    &function.name,
                    has_fixed_overload,
                );
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MethodShell {
    Abstract,
    DefaultBody,
    StubBody,
}

fn push_function_signature(out: &mut String, function: &ir::Function, names: &JavaNames) {
    push_function_signature_named(out, function, names, &function.name);
}

fn push_function_signature_named(
    out: &mut String,
    function: &ir::Function,
    names: &JavaNames,
    name: &str,
) {
    if !function.type_params.is_empty() {
        out.push_str(&java_type_params(&function.type_params));
        out.push(' ');
    }
    out.push_str(&names.return_type(&function.return_ty));
    out.push(' ');
    out.push_str(&java_member_name(name));
    out.push('(');
    out.push_str(&java_param_list(function, names, false));
    out.push(')');
}

fn java_param_list(function: &ir::Function, names: &JavaNames, skip_receiver: bool) -> String {
    function
        .params
        .iter()
        .filter_map(|param| function.locals.get(param.0))
        .filter(|local| {
            !(skip_receiver && matches!(local.kind, ir::LocalKind::Param) && local.name == "this")
        })
        .map(|local| {
            format!(
                "{} {}",
                names.value_type(&local.ty),
                java_local_name(function, local)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn variadic_element_type(ty: &ir::Type) -> Option<&ir::Type> {
    match ty {
        ir::Type::Named { name, args } if name == "Vector" && args.len() == 1 => args.first(),
        _ => None,
    }
}

fn variadic_fixed_arity(function: &ir::Function) -> Option<usize> {
    let index = function
        .param_variadic
        .iter()
        .position(|variadic| *variadic)?;
    (index + 1 == function.params.len()).then_some(index)
}

fn push_variadic_bridge_method(
    out: &mut String,
    function: &ir::Function,
    names: &JavaNames,
    prefix: &str,
    method_name: &str,
    has_fixed_overload: bool,
) {
    let Some(variadic_index) = function
        .param_variadic
        .iter()
        .position(|variadic| *variadic)
    else {
        return;
    };
    if variadic_index + 1 != function.params.len() {
        return;
    }
    let Some(variadic_local) = function
        .params
        .get(variadic_index)
        .and_then(|param| function.locals.get(param.0))
    else {
        return;
    };
    let Some(element_ty) = variadic_element_type(&variadic_local.ty) else {
        return;
    };

    let fixed_params = function
        .params
        .iter()
        .take(variadic_index)
        .filter_map(|param| function.locals.get(param.0))
        .collect::<Vec<_>>();
    let fixed_decl = fixed_params
        .iter()
        .map(|local| {
            format!(
                "{} {}",
                names.value_type(&local.ty),
                java_local_name(function, local)
            )
        })
        .collect::<Vec<_>>();
    let fixed_args = fixed_params
        .iter()
        .map(|local| java_local_name(function, local))
        .collect::<Vec<_>>();

    if !has_fixed_overload {
        let omitted_variadic_arg = function
            .param_defaults
            .get(variadic_index)
            .and_then(|default| default.as_ref())
            .map(java_constant)
            .unwrap_or_else(|| "lume.core.LumeVector.of()".to_string());
        push_variadic_bridge_overload(
            out,
            function,
            names,
            prefix,
            method_name,
            &fixed_decl,
            &fixed_args,
            omitted_variadic_arg,
        );
    }

    let mut variadic_decl = fixed_decl;
    variadic_decl.push(format!(
        "{}... {}",
        names.value_type(element_ty),
        java_local_name(function, variadic_local)
    ));
    push_variadic_bridge_overload(
        out,
        function,
        names,
        prefix,
        method_name,
        &variadic_decl,
        &fixed_args,
        format!(
            "lume.core.LumeVector.of({})",
            java_local_name(function, variadic_local)
        ),
    );
}

fn push_variadic_bridge_overload(
    out: &mut String,
    function: &ir::Function,
    names: &JavaNames,
    prefix: &str,
    method_name: &str,
    params: &[String],
    fixed_args: &[String],
    variadic_arg: String,
) {
    out.push('\n');
    out.push_str(prefix);
    if !function.type_params.is_empty() {
        out.push_str(&java_type_params(&function.type_params));
        out.push(' ');
    }
    out.push_str(&names.return_type(&function.return_ty));
    out.push(' ');
    out.push_str(&java_member_name(method_name));
    out.push('(');
    out.push_str(&params.join(", "));
    out.push_str(") {\n");
    out.push_str("        ");
    if !is_java_void_type(&function.return_ty) {
        out.push_str("return ");
    }
    let mut args = fixed_args.to_vec();
    args.push(variadic_arg);
    out.push_str(&java_member_name(method_name));
    out.push('(');
    out.push_str(&args.join(", "));
    out.push_str(");\n");
    out.push_str("    }\n");
}

#[derive(Debug, Clone)]
struct JavaParamSpec {
    name: Option<String>,
    ty: ir::Type,
    variadic: bool,
    default: Option<ir::Constant>,
    coercion: Option<JavaPrimitiveCoercion>,
}

fn function_param_specs(function: &ir::Function) -> Vec<JavaParamSpec> {
    function
        .params
        .iter()
        .enumerate()
        .filter_map(|(index, param)| {
            let local = function.locals.get(param.0)?;
            Some(JavaParamSpec {
                name: Some(local.name.clone()),
                ty: local.ty.clone(),
                variadic: function.param_variadic.get(index).copied().unwrap_or(false),
                default: function.param_defaults.get(index).cloned().flatten(),
                coercion: None,
            })
        })
        .collect()
}

fn source_function_param_specs(function: &ir::Function) -> Vec<JavaParamSpec> {
    function
        .params
        .iter()
        .enumerate()
        .filter_map(|(index, param)| {
            let local = function.locals.get(param.0)?;
            (local.name != "this" && !is_reified_type_param_local(&local.name)).then(|| {
                JavaParamSpec {
                    name: Some(local.name.clone()),
                    ty: local.ty.clone(),
                    variadic: function.param_variadic.get(index).copied().unwrap_or(false),
                    default: function.param_defaults.get(index).cloned().flatten(),
                    coercion: None,
                }
            })
        })
        .collect()
}

fn function_accepts_arg_len(function: &ir::Function, arg_len: usize) -> bool {
    param_specs_accept_arg_len(&function_param_specs(function), arg_len)
}

fn param_specs_accept_arg_len(params: &[JavaParamSpec], arg_len: usize) -> bool {
    match params.iter().position(|param| param.variadic) {
        Some(variadic_index) => arg_len >= variadic_index,
        None => params.len() == arg_len,
    }
}

fn push_function_body(
    out: &mut String,
    bundle: &BackendBundle,
    function: &ir::Function,
    names: &JavaNames,
) {
    match structured_source_function_body(bundle, function, names) {
        Some(body) => out.push_str(&body),
        None => {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!("readable java cannot emit function '{}'", function.name);
            }
            push_stub_body(out);
        }
    }
}

fn structured_source_function_body(
    bundle: &BackendBundle,
    function: &ir::Function,
    names: &JavaNames,
) -> Option<String> {
    let body = bundle.core_bodies.get(&function.id)?;
    let owner = match function.kind {
        FunctionKind::Method { owner } => bundle.ir.types.get(owner.0),
        FunctionKind::TopLevel => None,
        FunctionKind::Local { .. } | FunctionKind::Lambda | FunctionKind::Synthetic => {
            return None;
        }
    };
    SourceBodyEmitter {
        bundle,
        function,
        names,
        owner,
        synthetic_names: Rc::new(RefCell::new(HashMap::new())),
        yield_targets: Rc::new(RefCell::new(Vec::new())),
    }
    .emit_body(body)
}

fn structured_source_function_body_with_local_overrides(
    bundle: &BackendBundle,
    function: &ir::Function,
    names: &JavaNames,
    local_overrides: &HashMap<ir::LocalId, String>,
) -> Option<String> {
    let body = bundle.core_bodies.get(&function.id)?;
    let owner = match function.kind {
        FunctionKind::Method { owner } => bundle.ir.types.get(owner.0),
        FunctionKind::TopLevel | FunctionKind::Local { .. } | FunctionKind::Lambda => None,
        FunctionKind::Synthetic => return None,
    };
    let mut bindings = HashMap::new();
    let mut binding_types = HashMap::new();
    for (local_id, java_name) in local_overrides {
        let local = function.locals.get(local_id.0)?;
        bindings.insert(local.name.clone(), java_name.clone());
        binding_types.insert(local.name.clone(), local.ty.clone());
    }
    SourceBodyEmitter {
        bundle,
        function,
        names,
        owner,
        synthetic_names: Rc::new(RefCell::new(HashMap::new())),
        yield_targets: Rc::new(RefCell::new(Vec::new())),
    }
    .emit_body_with_bindings(body, bindings, binding_types)
}

fn structured_source_constructor_body(
    bundle: &BackendBundle,
    function: &ir::Function,
    names: &JavaNames,
    prologue: Option<&str>,
) -> Option<String> {
    let body = bundle.core_bodies.get(&function.id)?;
    let FunctionKind::Method { owner } = function.kind else {
        return None;
    };
    let owner = bundle.ir.types.get(owner.0)?;
    let emitter = SourceBodyEmitter {
        bundle,
        function,
        names,
        owner: Some(owner),
        synthetic_names: Rc::new(RefCell::new(HashMap::new())),
        yield_targets: Rc::new(RefCell::new(Vec::new())),
    };
    if let core::CallableBody::Expr(expr) = body {
        if let core::Expr::Call {
            callee, args, span, ..
        } = expr
            && matches!(callee.as_ref(), core::Expr::Identifier { name, .. } if name == "this")
        {
            let call = emitter.source_call(*span)?;
            let ordered = emitter.ordered_source_args(args, call)?;
            let mut specs = JavaIrSupport::new(bundle, function, names)
                .constructor_param_specs(&owner.name, &call.lowered_args)?;
            for (spec, source) in specs.iter_mut().zip(&call.param_specs) {
                if let Some(source) = source {
                    spec.ty = source.ty.clone();
                }
            }
            let mut arguments =
                emitter.emit_source_args_for_param_specs(&ordered, &specs, &HashMap::new())?;
            if !owner.type_params.is_empty() {
                arguments.insert(0, "__lume$type_args".to_string());
            }
            let arguments = arguments.join(", ");
            return Some(format!(" {{\n        this({arguments});\n    }}\n"));
        }
    }
    let mut emitted = emitter.emit_body(body)?;
    if let Some(prologue) = prologue {
        emitted.insert_str(3, &format!("        {prologue}\n"));
    }
    Some(emitted)
}

struct SourceBodyEmitter<'a> {
    bundle: &'a BackendBundle,
    function: &'a ir::Function,
    names: &'a JavaNames,
    owner: Option<&'a ir::TypeDef>,
    synthetic_names: Rc<RefCell<HashMap<&'static str, SyntheticNameGroup>>>,
    /// Java locals collecting the values yielded by the enclosing loop expressions.
    yield_targets: Rc<RefCell<Vec<String>>>,
}

#[derive(Default)]
struct SyntheticNameGroup {
    next: usize,
    by_source: HashMap<usize, usize>,
}

fn source_member_segments(expr: &core::Expr) -> Option<Vec<String>> {
    match expr {
        core::Expr::Identifier { name, .. } => Some(vec![name.clone()]),
        core::Expr::Member { receiver, name, .. } => {
            let mut segments = source_member_segments(receiver)?;
            segments.push(name.clone());
            Some(segments)
        }
        _ => None,
    }
}

impl<'a> SourceBodyEmitter<'a> {
    fn lexical_type_evidence(&self, bindings: &HashMap<String, String>) -> HashMap<String, String> {
        let mut evidence = HashMap::new();
        if let Some(owner) = self.owner
            && matches!(owner.kind, TypeKind::Class | TypeKind::Record)
        {
            for (index, name) in owner.type_params.iter().enumerate() {
                evidence.insert(name.clone(), java_owner_type_argument("this", index));
            }
        }
        for local in &self.function.locals {
            if let Some(name) = local.name.strip_prefix(ir::TYPE_METADATA_PREFIX) {
                let value = bindings
                    .get(&local.name)
                    .cloned()
                    .unwrap_or_else(|| java_local_name(self.function, local));
                evidence.insert(name.to_string(), value);
            }
        }
        evidence
    }

    fn synthetic_id(&self, group: &'static str, source_id: usize) -> usize {
        let mut groups = self.synthetic_names.borrow_mut();
        let group = groups.entry(group).or_default();
        if let Some(id) = group.by_source.get(&source_id) {
            return *id;
        }
        group.next += 1;
        let id = group.next;
        group.by_source.insert(source_id, id);
        id
    }

    fn synthetic_name(
        &self,
        group: &'static str,
        prefix: &'static str,
        source_id: usize,
    ) -> String {
        format!("__{prefix}{}", self.synthetic_id(group, source_id))
    }

    fn fresh_synthetic_name(&self, prefix: &'static str) -> String {
        let mut names = self.synthetic_names.borrow_mut();
        let group = names.entry(prefix).or_default();
        group.next += 1;
        format!("__{prefix}{}", group.next)
    }

    fn emit_body(&self, body: &core::CallableBody) -> Option<String> {
        self.emit_body_with_bindings(body, HashMap::new(), HashMap::new())
    }

    fn emit_body_with_bindings(
        &self,
        body: &core::CallableBody,
        mut bindings: HashMap<String, String>,
        mut binding_types: HashMap<String, ir::Type>,
    ) -> Option<String> {
        let mut out = String::new();
        out.push_str(" {\n");
        match body {
            core::CallableBody::Expr(expr) => {
                let start = out.len();
                self.emit_returning_expr(&mut out, expr, "        ", &bindings, &binding_types)?;
                annotate_java_lines(&mut out, start, expr.span().start_pos.line);
            }
            core::CallableBody::Block(block) => self.emit_statement_block(
                &mut out,
                block,
                "        ",
                &mut bindings,
                &mut binding_types,
                &mut HashSet::new(),
                true,
                0,
            )?,
        }
        out.push_str("    }\n");
        Some(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_statement_block(
        &self,
        out: &mut String,
        block: &core::Block,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        returns_tail: bool,
        loop_depth: usize,
    ) -> Option<()> {
        for (index, statement) in block.statements.iter().enumerate() {
            let emitted_start = out.len();
            let is_tail = index + 1 == block.statements.len();
            match statement {
                core::Stmt::PatternBinding(statement) => {
                    self.emit_pattern_binding_statement(
                        out,
                        statement,
                        indent,
                        bindings,
                        binding_types,
                        used_locals,
                    )?;
                }
                core::Stmt::Binding(binding)
                    if binding.destructure.is_none()
                        && binding.bindings.len() == 1
                        && matches!(binding.values.as_slice(), [core::Expr::Try { .. }]) =>
                {
                    let core::Expr::Try { value, span } = &binding.values[0] else {
                        unreachable!();
                    };
                    self.emit_try_binding(
                        out,
                        &binding.bindings[0],
                        value,
                        *span,
                        indent,
                        bindings,
                        binding_types,
                        used_locals,
                    )?;
                }
                core::Stmt::Binding(binding) if binding.destructure.is_some() => {
                    if matches!(binding.values.as_slice(), [core::Expr::If { .. }]) {
                        self.emit_if_destructuring_binding(
                            out,
                            binding,
                            indent,
                            bindings,
                            binding_types,
                            used_locals,
                        )?;
                    } else {
                        self.emit_flat_destructuring_binding(
                            out,
                            binding.destructure?,
                            &binding.bindings,
                            binding.values.as_slice(),
                            binding.span,
                            indent,
                            bindings,
                            binding_types,
                            used_locals,
                        )?;
                    }
                }
                core::Stmt::Binding(binding)
                    if binding.destructure.is_none()
                        && binding.bindings.len() == 1
                        && matches!(binding.values.as_slice(), [core::Expr::If { .. }]) =>
                {
                    let [value] = binding.values.as_slice() else {
                        unreachable!();
                    };
                    self.emit_if_value_binding(
                        out,
                        &binding.bindings[0],
                        value,
                        indent,
                        bindings,
                        binding_types,
                        used_locals,
                        loop_depth,
                    )?;
                }
                core::Stmt::Binding(binding)
                    if binding.destructure.is_none()
                        && binding.bindings.len() == 1
                        && binding.bindings[0].name != "_"
                        && matches!(
                            binding.values.as_slice(),
                            [core::Expr::Match { cases, .. }] if match_needs_statement_form(cases)
                        ) =>
                {
                    self.emit_match_value_binding(
                        out,
                        &binding.bindings[0],
                        &binding.values[0],
                        indent,
                        bindings,
                        binding_types,
                        used_locals,
                        loop_depth,
                    )?;
                }
                core::Stmt::Binding(binding)
                    if binding.destructure.is_none()
                        && binding.bindings.len() == binding.values.len() =>
                {
                    for (binding, value) in binding.bindings.iter().zip(&binding.values) {
                        if binding.name == "_" {
                            self.emit_effect_statement(out, value, indent, bindings)?;
                            continue;
                        }
                        let local = self.source_binding_local(&binding.name, &used_locals)?;
                        let local_ty = if matches!(local.ty, ir::Type::Unknown) {
                            self.expr_type_with_binding_types(value, bindings, binding_types)
                                .filter(|ty| !matches!(ty, ir::Type::Unknown))
                                .or_else(|| {
                                    self.source_expr_type(value.span())
                                        .filter(|ty| !matches!(ty, ir::Type::Unknown))
                                })
                                .or_else(|| self.match_arm_value_type(value))
                                .unwrap_or(ir::Type::Unknown)
                        } else {
                            local.ty.clone()
                        };
                        used_locals.insert(local.id);
                        let java_name = java_local_name(self.function, local);
                        if let Some(Some(call)) =
                            self.emit_call_with_hoisted_try_args(out, value, indent, bindings)
                        {
                            out.push_str(indent);
                            out.push_str(&self.names.value_type(&local_ty));
                            out.push(' ');
                            out.push_str(&java_name);
                            out.push_str(" = ");
                            out.push_str(&call);
                            out.push_str(";\n");
                            bindings.insert(binding.name.clone(), java_name);
                            binding_types.insert(binding.name.clone(), local_ty);
                            continue;
                        }
                        if self.emit_short_circuit_try_binding(
                            out, value, &java_name, &local_ty, indent, bindings,
                        )? {
                            bindings.insert(binding.name.clone(), java_name);
                            binding_types.insert(binding.name.clone(), local_ty);
                            continue;
                        }
                        if self.emit_control_flow_extract_or_binding(
                            out, value, &java_name, &local_ty, indent, bindings, loop_depth,
                        )? {
                            bindings.insert(binding.name.clone(), java_name);
                            binding_types.insert(binding.name.clone(), local_ty);
                            continue;
                        }
                        let emitted = self.emit_statement_value(
                            out,
                            value,
                            Some(&local_ty),
                            indent,
                            bindings,
                            binding_types,
                            used_locals,
                            loop_depth,
                        )?;
                        out.push_str(indent);
                        out.push_str(&self.names.value_type(&local_ty));
                        out.push(' ');
                        out.push_str(&java_name);
                        out.push_str(" = ");
                        out.push_str(&emitted);
                        out.push_str(";\n");
                        bindings.insert(binding.name.clone(), java_name);
                        binding_types.insert(binding.name.clone(), local_ty);
                    }
                }
                core::Stmt::Return(statement) => {
                    self.emit_explicit_return(
                        out,
                        statement.value.as_ref(),
                        indent,
                        bindings,
                        binding_types,
                        used_locals,
                        loop_depth,
                    )?;
                }
                core::Stmt::Assignment(statement)
                    if statement.targets.len() == 1
                        && statement.values.len() == 1
                        && !matches!(
                            statement.operator,
                            ast::AssignOp::Assign | ast::AssignOp::Reassign
                        )
                        && matches!(statement.targets.as_slice(), [core::Expr::Index { .. }]) =>
                {
                    let core::Expr::Index {
                        receiver, index, ..
                    } = &statement.targets[0]
                    else {
                        unreachable!();
                    };
                    let ir::Type::Named { name, args } = self.expr_type(receiver, bindings)? else {
                        return None;
                    };
                    let (key_ty, value_ty) = match (name.as_str(), args.as_slice()) {
                        ("Map", [key, value]) => (key.clone(), value.clone()),
                        ("Vector" | "Array", [value]) => (ir::Type::Int, value.clone()),
                        _ => return None,
                    };
                    let receiver = self.emit_expr(receiver, bindings)?;
                    let index = self.emit_expr_against(index, bindings, &key_ty)?;
                    let value =
                        self.emit_expr_against(&statement.values[0], bindings, &value_ty)?;
                    let current =
                        self.synthetic_name("mapCompoundValue", "mapValue", statement.span.start);
                    let operator = match statement.operator {
                        ast::AssignOp::AddAssign => "+",
                        ast::AssignOp::SubAssign => "-",
                        ast::AssignOp::MulAssign => "*",
                        ast::AssignOp::DivAssign => "/",
                        ast::AssignOp::ModAssign => "%",
                        ast::AssignOp::Assign | ast::AssignOp::Reassign => unreachable!(),
                    };
                    let operation = intrinsic_numeric_binary_expr(
                        &value_ty, &value_ty, operator, &current, &value,
                    )
                    .unwrap_or_else(|| format!("({current} {operator} {value})"));
                    if name != "Map" {
                        let base = self.synthetic_name(
                            "compoundCollection",
                            "collection",
                            statement.span.start,
                        );
                        let key =
                            self.synthetic_name("compoundIndex", "index", statement.span.start);
                        out.push_str(&format!("{indent}var {base} = {receiver};\n"));
                        out.push_str(&format!("{indent}long {key} = {index};\n"));
                        out.push_str(&format!(
                            "{indent}{} {current} = ({}) lume.core.LumeRuntime.listGet({base}, {key});\n",
                            self.names.value_type(&value_ty),
                            self.names.value_type(&value_ty)
                        ));
                        out.push_str(&format!("{indent}{base}.set({key}, {operation});\n"));
                        continue;
                    }
                    out.push_str(indent);
                    out.push_str(&receiver);
                    out.push_str(".update(");
                    out.push_str(&index);
                    out.push_str(", ");
                    out.push_str(&current);
                    out.push_str(" -> ");
                    out.push_str(&operation);
                    out.push_str(");\n");
                }
                core::Stmt::Assignment(statement)
                    if statement.targets.len() == 1
                        && statement.values.len() == 1
                        && matches!(
                            statement.operator,
                            ast::AssignOp::Assign | ast::AssignOp::Reassign
                        )
                        && matches!(statement.targets.as_slice(), [core::Expr::Index { .. }]) =>
                {
                    let core::Expr::Index {
                        receiver, index, ..
                    } = &statement.targets[0]
                    else {
                        unreachable!();
                    };
                    let receiver_ty = self.expr_type(receiver, bindings).or_else(|| {
                        if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                            eprintln!(
                                "readable java cannot infer indexed assignment receiver in '{}': {receiver:?}",
                                self.function.name
                            );
                        }
                        None
                    })?;
                    let ir::Type::Named { name, args } = receiver_ty else {
                        if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                            eprintln!(
                                "readable java cannot emit indexed assignment receiver type in '{}': {receiver_ty:?}",
                                self.function.name
                            );
                        }
                        return None;
                    };
                    if name != "Map" || args.len() != 2 {
                        if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                            eprintln!(
                                "readable java indexed assignment requires Map in '{}', got {name}{args:?}",
                                self.function.name
                            );
                        }
                        return None;
                    }
                    if collecting_value(&statement.values[0]) {
                        let receiver = self.emit_expr(receiver, bindings)?;
                        let index = self.emit_expr_against(index, bindings, &args[0])?;
                        let base =
                            self.synthetic_name("assignmentMap", "map", statement.span.start);
                        let key = self.synthetic_name("assignmentKey", "key", statement.span.start);
                        out.push_str(&format!("{indent}var {base} = {receiver};\n"));
                        out.push_str(&format!(
                            "{indent}{} {key} = {index};\n",
                            self.names.value_type(&args[0])
                        ));
                        let value = self.emit_statement_value(
                            out,
                            &statement.values[0],
                            Some(&args[1]),
                            indent,
                            bindings,
                            binding_types,
                            used_locals,
                            loop_depth,
                        )?;
                        out.push_str(&format!("{indent}{base}.set({key}, {value});\n"));
                        continue;
                    }
                    out.push_str(indent);
                    out.push_str(&self.emit_expr(receiver, bindings).or_else(|| {
                        if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                            eprintln!(
                                "readable java cannot emit indexed assignment receiver in '{}': {receiver:?}",
                                self.function.name
                            );
                        }
                        None
                    })?);
                    out.push_str(".set(");
                    out.push_str(&self.emit_expr_against(index, bindings, &args[0]).or_else(|| {
                        if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                            eprintln!(
                                "readable java cannot emit indexed assignment key in '{}': {index:?}",
                                self.function.name
                            );
                        }
                        None
                    })?);
                    out.push_str(", ");
                    out.push_str(&self.emit_expr_against(
                        &statement.values[0],
                        bindings,
                        &args[1],
                    ).or_else(|| {
                        if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                            eprintln!(
                                "readable java cannot emit indexed assignment value in '{}': {:?}",
                                self.function.name, statement.values[0]
                            );
                        }
                        None
                    })?);
                    out.push_str(");\n");
                }
                core::Stmt::Assignment(statement)
                    if statement.targets.len() == 1
                        && statement.values.len() == 1
                        && matches!(statement.values.as_slice(), [core::Expr::Try { .. }])
                        && matches!(
                            statement.operator,
                            ast::AssignOp::Assign | ast::AssignOp::Reassign
                        ) =>
                {
                    let core::Expr::Try { value, span } = &statement.values[0] else {
                        unreachable!();
                    };
                    let target = self.emit_assignment_target(&statement.targets[0], bindings)?;
                    let target_ty = self.assignment_target_type(
                        &statement.targets[0],
                        bindings,
                        binding_types,
                    )?;
                    self.emit_try_assignment(
                        out, &target, &target_ty, value, *span, indent, bindings,
                    )?;
                }
                core::Stmt::Assignment(statement)
                    if statement.targets.len() == 1 && statement.values.len() == 1 =>
                {
                    let mut target =
                        self.emit_assignment_target(&statement.targets[0], &bindings)?;
                    if collecting_value(&statement.values[0])
                        && let core::Expr::Member { receiver, name, .. } = &statement.targets[0]
                    {
                        let local = self.synthetic_name(
                            "assignmentReceiver",
                            "receiver",
                            statement.span.start,
                        );
                        out.push_str(&format!(
                            "{indent}var {local} = {};\n",
                            self.emit_expr(receiver, bindings)?
                        ));
                        target = format!("{local}.{}", java_member_name(name));
                    }
                    let value = match statement.operator {
                        ast::AssignOp::Assign | ast::AssignOp::Reassign => {
                            let target_ty = self.assignment_target_type(
                                &statement.targets[0],
                                bindings,
                                binding_types,
                            );
                            let value = &statement.values[0];
                            if collecting_value(value) {
                                self.emit_statement_value(
                                    out,
                                    value,
                                    target_ty.as_ref(),
                                    indent,
                                    bindings,
                                    binding_types,
                                    used_locals,
                                    loop_depth,
                                )?
                            } else {
                                target_ty
                                    .as_ref()
                                    .and_then(|ty| self.emit_expr_against(value, bindings, ty))
                                    .or_else(|| self.emit_expr(value, bindings))?
                            }
                        }
                        _ => self.emit_expr(&statement.values[0], &bindings)?,
                    };
                    let operator = match statement.operator {
                        ast::AssignOp::Assign | ast::AssignOp::Reassign => "=",
                        ast::AssignOp::AddAssign => "+=",
                        ast::AssignOp::SubAssign => "-=",
                        ast::AssignOp::MulAssign => "*=",
                        ast::AssignOp::DivAssign => "/=",
                        ast::AssignOp::ModAssign => "%=",
                    };
                    if operator != "=" {
                        let target_ty = self.assignment_target_type(
                            &statement.targets[0],
                            bindings,
                            binding_types,
                        )?;
                        let value_ty = self.expr_type_with_binding_types(
                            &statement.values[0],
                            bindings,
                            binding_types,
                        )?;
                        if (type_is_int_like(&target_ty) && type_is_int_like(&value_ty))
                            || (is_named_builtin(&target_ty, "Decimal")
                                && is_named_builtin(&value_ty, "Decimal"))
                        {
                            // Keep effectful member receivers single-evaluation, as with Java's +=.
                            if let core::Expr::Member { receiver, name, .. } = &statement.targets[0]
                            {
                                let local = self.synthetic_name(
                                    "compoundReceiver",
                                    "receiver",
                                    statement.span.start,
                                );
                                out.push_str(&format!(
                                    "{indent}var {local} = {};\n",
                                    self.emit_expr(receiver, bindings)?
                                ));
                                target = format!("{local}.{}", java_member_name(name));
                            }
                            let operation = intrinsic_numeric_binary_expr(
                                &target_ty,
                                &value_ty,
                                &operator[..1],
                                &target,
                                &value,
                            )?;
                            out.push_str(&format!("{indent}{target} = {operation};\n"));
                            continue;
                        }
                    }
                    out.push_str(indent);
                    out.push_str(&target);
                    out.push(' ');
                    out.push_str(operator);
                    out.push(' ');
                    out.push_str(&value);
                    out.push_str(";\n");
                }
                core::Stmt::LetElse(statement) => self.emit_let_else_statement(
                    out,
                    statement,
                    indent,
                    bindings,
                    binding_types,
                    used_locals,
                    loop_depth,
                )?,
                core::Stmt::If(statement) => {
                    let branches_return =
                        is_tail && returns_tail && !is_java_void_type(&self.function.return_ty);
                    self.emit_if_statement(
                        out,
                        statement,
                        indent,
                        bindings,
                        binding_types,
                        used_locals,
                        loop_depth,
                        branches_return,
                    )?;
                }
                core::Stmt::Match(statement) => {
                    let branches_return =
                        is_tail && returns_tail && !is_java_void_type(&self.function.return_ty);
                    self.emit_match_statement(
                        out,
                        statement,
                        indent,
                        bindings,
                        binding_types,
                        used_locals,
                        loop_depth,
                        branches_return,
                    )?;
                }
                core::Stmt::Loop(statement) => self.emit_loop_statement(
                    out,
                    statement,
                    indent,
                    bindings,
                    binding_types,
                    used_locals,
                    loop_depth,
                )?,
                core::Stmt::For(statement) => self.emit_for_statement(
                    out,
                    statement,
                    indent,
                    bindings,
                    binding_types,
                    used_locals,
                    loop_depth,
                )?,
                core::Stmt::Yield(statement) => {
                    let target = self.yield_targets.borrow().last().cloned()?;
                    let value = self.emit_statement_value(
                        out,
                        &statement.value,
                        None,
                        indent,
                        bindings,
                        binding_types,
                        used_locals,
                        loop_depth,
                    )?;
                    let method = if statement.spread { "addAll" } else { "add" };
                    out.push_str(indent);
                    out.push_str(&format!("{target}.{method}({value});\n"));
                }
                core::Stmt::Break(_) if loop_depth > 0 => {
                    out.push_str(indent);
                    out.push_str("break;\n");
                }
                core::Stmt::Continue(_) if loop_depth > 0 => {
                    out.push_str(indent);
                    out.push_str("continue;\n");
                }
                core::Stmt::Expr(statement)
                    if matches!(statement.expr, core::Expr::Try { .. })
                        && !(is_tail && returns_tail) =>
                {
                    let core::Expr::Try { value, span } = &statement.expr else {
                        unreachable!();
                    };
                    self.emit_try_statement(out, value, *span, indent, bindings)?;
                }
                core::Stmt::Expr(statement) if is_tail && returns_tail => {
                    if collecting_value(&statement.expr) {
                        self.emit_explicit_return(
                            out,
                            Some(&statement.expr),
                            indent,
                            bindings,
                            binding_types,
                            used_locals,
                            loop_depth,
                        )?;
                    } else {
                        self.emit_returning_expr(
                            out,
                            &statement.expr,
                            indent,
                            bindings,
                            binding_types,
                        )?;
                    }
                }
                core::Stmt::Expr(statement) if is_unit_literal(&statement.expr) => {}
                core::Stmt::Expr(statement) if collecting_value(&statement.expr) => {
                    let value = self.emit_statement_value(
                        out,
                        &statement.expr,
                        None,
                        indent,
                        bindings,
                        binding_types,
                        used_locals,
                        loop_depth,
                    )?;
                    self.discard_emitted_value(out, &value, indent, statement.span.start);
                }
                core::Stmt::Expr(statement) => {
                    self.emit_effect_statement(out, &statement.expr, indent, bindings)?;
                }
                unsupported => {
                    if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        eprintln!(
                            "readable java cannot emit statement in '{}': {:?}",
                            self.function.name, unsupported
                        );
                    }
                    return None;
                }
            }
            annotate_java_lines(out, emitted_start, statement.span().start_pos.line);
        }
        Some(())
    }

    fn emit_pattern_binding_statement(
        &self,
        out: &mut String,
        statement: &core::PatternBindingStmt,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
    ) -> Option<()> {
        if statement.clauses.is_empty() {
            return self.emit_irrefutable_pattern_binding(
                out,
                &statement.pattern,
                &statement.value,
                statement.span.start,
                indent,
                bindings,
                binding_types,
                used_locals,
            );
        }

        for (index, clause) in statement.clauses.iter().enumerate() {
            self.emit_irrefutable_pattern_binding(
                out,
                &clause.pattern,
                &clause.value,
                clause.span.start + index,
                indent,
                bindings,
                binding_types,
                used_locals,
            )?;
        }
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_irrefutable_pattern_binding(
        &self,
        out: &mut String,
        pattern: &ast::Pattern,
        value: &core::Expr,
        source_id: usize,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
    ) -> Option<()> {
        let value_ty = self
            .expr_type_with_binding_types(value, bindings, binding_types)
            .or_else(|| self.pattern_declared_type(pattern))?;
        let temp = self.synthetic_name("pattern", "pattern", source_id);
        out.push_str(indent);
        out.push_str(&self.names.value_type(&value_ty));
        out.push(' ');
        out.push_str(&temp);
        if matches!(value, core::Expr::If { .. }) || collecting_value(value) {
            out.push_str(" = ");
            out.push_str(&java_default_value(&value_ty));
            out.push_str(";\n");
            self.emit_assigning_expr(
                out,
                &temp,
                &value_ty,
                value,
                indent,
                bindings,
                binding_types,
                used_locals,
                0,
            )?;
        } else {
            out.push_str(" = ");
            out.push_str(&self.emit_expr_against(value, bindings, &value_ty)?);
            out.push_str(";\n");
        }

        let matched = self.match_case_pattern(
            pattern,
            &temp,
            &value_ty,
            source_id,
            bindings,
            binding_types,
        )?;
        if matched.condition != "true" {
            out.push_str(indent);
            out.push_str("if (!(");
            out.push_str(&matched.condition);
            out.push_str(")) {\n");
            out.push_str(indent);
            out.push_str(
                "    throw new IllegalStateException(\"irrefutable Lume pattern did not match\");\n",
            );
            out.push_str(indent);
            out.push_str("}\n");
        }
        *bindings = matched.bindings;
        *binding_types = matched.binding_types;
        Some(())
    }

    fn pattern_declared_type(&self, pattern: &ast::Pattern) -> Option<ir::Type> {
        match pattern {
            ast::Pattern::Alias { inner, .. } | ast::Pattern::Extract { inner, .. } => {
                self.pattern_declared_type(inner)
            }
            ast::Pattern::Type { target, .. } => Some(type_ref_to_ir(target)),
            // A positional pattern names no fields, so it declares no type by itself.
            ast::Pattern::Tuple { .. } => None,
            ast::Pattern::Record { path, .. } | ast::Pattern::Constructor { path, .. }
                if !path.is_empty() =>
            {
                Some(ir::Type::Named {
                    name: path.join("."),
                    args: Vec::new(),
                })
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_if_destructuring_binding(
        &self,
        out: &mut String,
        binding: &core::BindingStmt,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
    ) -> Option<()> {
        let [value @ core::Expr::If { .. }] = binding.values.as_slice() else {
            return None;
        };
        let value_ty = self.expr_type_with_binding_types(value, bindings, binding_types)?;
        let temp = self.synthetic_name("destructure", "destructure", binding.span.start);
        out.push_str(indent);
        out.push_str(&self.names.value_type(&value_ty));
        out.push(' ');
        out.push_str(&temp);
        out.push_str(" = ");
        out.push_str(&java_default_value(&value_ty));
        out.push_str(";\n");
        self.emit_assigning_expr(
            out,
            &temp,
            &value_ty,
            value,
            indent,
            bindings,
            binding_types,
            used_locals,
            0,
        )?;
        self.emit_flat_destructure(
            out,
            binding.destructure?,
            &binding.bindings,
            &temp,
            &value_ty,
            indent,
            bindings,
            binding_types,
            used_locals,
        )
    }

    fn emit_call_with_hoisted_try_args(
        &self,
        out: &mut String,
        expr: &core::Expr,
        indent: &str,
        bindings: &HashMap<String, String>,
    ) -> Option<Option<String>> {
        let core::Expr::Call {
            callee,
            args,
            style,
            span,
        } = expr
        else {
            return Some(None);
        };
        if !args
            .iter()
            .any(|arg| matches!(arg.value, core::Expr::Try { .. }))
        {
            return Some(None);
        }

        let mut rewritten = args.clone();
        let mut rewritten_bindings = bindings.clone();
        for arg in &mut rewritten {
            let core::Expr::Try {
                value,
                span: try_span,
            } = &arg.value
            else {
                continue;
            };
            let wrapped_ty = self.expr_type(value, &rewritten_bindings)?;
            let success_ty = lifted_success_type(&wrapped_ty)?;
            let try_id = self.synthetic_id("try", try_span.start);
            let java_temp = format!("__tryValue{try_id}");
            let source_temp = format!("__try_arg_{try_id}");
            out.push_str(indent);
            out.push_str(&self.names.value_type(&success_ty));
            out.push(' ');
            out.push_str(&java_temp);
            out.push_str(" = ");
            out.push_str(&java_default_value(&success_ty));
            out.push_str(";\n");
            self.emit_try_assignment(
                out,
                &java_temp,
                &success_ty,
                value,
                *try_span,
                indent,
                &rewritten_bindings,
            )?;
            rewritten_bindings.insert(source_temp.clone(), java_temp);
            arg.value = core::Expr::Identifier {
                name: source_temp,
                span: *try_span,
            };
        }

        let invocation = self.emit_call(callee, &rewritten, *span, *style, &rewritten_bindings)?;
        Some(Some(
            self.emit_call_result_value(expr, invocation, bindings),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_short_circuit_try_binding(
        &self,
        out: &mut String,
        value: &core::Expr,
        java_name: &str,
        target_ty: &ir::Type,
        indent: &str,
        bindings: &HashMap<String, String>,
    ) -> Option<bool> {
        let core::Expr::Binary {
            left, op, right, ..
        } = value
        else {
            return Some(false);
        };
        let core::Expr::Try {
            value: wrapped,
            span,
        } = right.as_ref()
        else {
            return Some(false);
        };
        let initial = match op {
            ast::BinaryOp::And => "false",
            ast::BinaryOp::Or => "true",
            _ => return Some(false),
        };
        let condition = self.emit_expr(left, bindings)?;
        out.push_str(indent);
        out.push_str(&self.names.value_type(target_ty));
        out.push(' ');
        out.push_str(java_name);
        out.push_str(" = ");
        out.push_str(initial);
        out.push_str(";\n");
        out.push_str(indent);
        out.push_str("if (");
        if matches!(op, ast::BinaryOp::Or) {
            out.push_str("!(");
            out.push_str(&condition);
            out.push(')');
        } else {
            out.push_str(&condition);
        }
        out.push_str(") {\n");
        self.emit_try_assignment(
            out,
            java_name,
            target_ty,
            wrapped,
            *span,
            &format!("{indent}    "),
            bindings,
        )?;
        out.push_str(indent);
        out.push_str("}\n");
        Some(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_control_flow_extract_or_binding(
        &self,
        out: &mut String,
        value: &core::Expr,
        java_name: &str,
        target_ty: &ir::Type,
        indent: &str,
        bindings: &HashMap<String, String>,
        loop_depth: usize,
    ) -> Option<bool> {
        let core::Expr::ExtractOr {
            value: wrapped,
            fallback,
            span,
        } = value
        else {
            return Some(false);
        };
        if !matches!(
            fallback.as_ref(),
            core::Expr::Return { .. } | core::Expr::Break { .. } | core::Expr::Continue { .. }
        ) {
            return Some(false);
        }

        let wrapped_ty = self.expr_type(wrapped, bindings)?;
        let (case_type, accessor) = match &wrapped_ty {
            ir::Type::Named { name, .. } if name == "Option" => {
                ("lume.core.Option.Some<?>".to_string(), "value")
            }
            ir::Type::Named { name, .. } if name == "Result" => {
                ("lume.core.Result.Ok<?, ?>".to_string(), "value")
            }
            ir::Type::Named { name, .. } if name == "Either" => {
                ("lume.core.Either.Right<?, ?>".to_string(), "value")
            }
            _ => return None,
        };
        let source = self.synthetic_name("extractOrSource", "extractOrSource", span.start);
        out.push_str(indent);
        out.push_str("var ");
        out.push_str(&source);
        out.push_str(" = ");
        out.push_str(&self.emit_expr(wrapped, bindings)?);
        out.push_str(";\n");
        out.push_str(indent);
        out.push_str("if (!(");
        out.push_str(&source);
        out.push_str(" instanceof ");
        out.push_str(&case_type);
        out.push_str(")) {\n");
        out.push_str(indent);
        out.push_str("    ");
        match fallback.as_ref() {
            core::Expr::Return { value, .. } => {
                out.push_str("return");
                if let Some(value) = value {
                    out.push(' ');
                    out.push_str(&self.emit_expr_against(
                        value,
                        bindings,
                        &self.function.return_ty,
                    )?);
                }
                out.push_str(";\n");
            }
            core::Expr::Break { .. } if loop_depth > 0 => out.push_str("break;\n"),
            core::Expr::Continue { .. } if loop_depth > 0 => out.push_str("continue;\n"),
            core::Expr::Break { .. } | core::Expr::Continue { .. } => return None,
            _ => unreachable!(),
        }
        out.push_str(indent);
        out.push_str("}\n");
        out.push_str(indent);
        out.push_str(&self.names.value_type(target_ty));
        out.push(' ');
        out.push_str(java_name);
        out.push_str(" = (");
        out.push_str(&self.names.value_type(target_ty));
        out.push_str(") ((");
        out.push_str(&case_type);
        out.push_str(") ");
        out.push_str(&source);
        out.push_str(").");
        out.push_str(accessor);
        out.push_str("();\n");
        Some(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_if_value_binding(
        &self,
        out: &mut String,
        binding: &ast::Binding,
        value: &core::Expr,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<()> {
        if binding.name == "_" {
            return None;
        }
        let local = self.source_binding_local(&binding.name, used_locals)?;
        used_locals.insert(local.id);
        let java_name = java_local_name(self.function, local);

        if matches!(value, core::Expr::If { .. })
            && let Some(inline_value) =
                self.emit_inline_value_expr(value, &local.ty, bindings, binding_types)
        {
            out.push_str(indent);
            out.push_str(&self.names.value_type(&local.ty));
            out.push(' ');
            out.push_str(&java_name);
            out.push_str(" = ");
            out.push_str(&inline_value);
            out.push_str(";\n");
            bindings.insert(binding.name.clone(), java_name);
            binding_types.insert(binding.name.clone(), local.ty.clone());
            return Some(());
        }

        out.push_str(indent);
        out.push_str(&self.names.value_type(&local.ty));
        out.push(' ');
        out.push_str(&java_name);
        out.push_str(" = ");
        out.push_str(&java_default_value(&local.ty));
        out.push_str(";\n");
        self.emit_assigning_expr(
            out,
            &java_name,
            &local.ty,
            value,
            indent,
            bindings,
            binding_types,
            used_locals,
            loop_depth,
        )?;
        bindings.insert(binding.name.clone(), java_name);
        binding_types.insert(binding.name.clone(), local.ty.clone());
        Some(())
    }

    /// Emits `name = match ...` as statements when an arm has a block body or
    /// exits with `return`, `break`, or `continue`. A `Supplier` lambda cannot
    /// leave the enclosing method, so the arms assign the local instead.
    #[allow(clippy::too_many_arguments)]
    fn emit_match_value_binding(
        &self,
        out: &mut String,
        binding: &ast::Binding,
        value: &core::Expr,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<()> {
        let local = self.source_binding_local(&binding.name, used_locals)?;
        let local_ty = if matches!(local.ty, ir::Type::Unknown) {
            self.source_expr_type(value.span())
                .or_else(|| self.expr_type_with_binding_types(value, bindings, binding_types))
                .filter(|ty| !matches!(ty, ir::Type::Unknown))
                .or_else(|| self.match_arm_value_type(value))
                .or_else(|| {
                    if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        eprintln!(
                            "readable java cannot infer match binding type in '{}': {}",
                            self.function.name, binding.name
                        );
                    }
                    None
                })?
        } else {
            local.ty.clone()
        };
        used_locals.insert(local.id);
        let java_name = java_local_name(self.function, local);

        // Declared without an initializer so it stays effectively final; every
        // arm either assigns it or leaves the enclosing labeled block.
        out.push_str(indent);
        out.push_str(&self.names.value_type(&local_ty));
        out.push(' ');
        out.push_str(&java_name);
        out.push_str(";\n");
        self.emit_assigning_expr(
            out,
            &java_name,
            &local_ty,
            value,
            indent,
            bindings,
            binding_types,
            used_locals,
            loop_depth,
        )?;
        bindings.insert(binding.name.clone(), java_name);
        binding_types.insert(binding.name.clone(), local_ty);
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    /// The type of the first `match` arm that produces a value. The typechecker
    /// may record no type for a `match` whose other arms exit.
    fn match_arm_value_type(&self, value: &core::Expr) -> Option<ir::Type> {
        let core::Expr::Match { cases, .. } = value else {
            return None;
        };
        cases.iter().find_map(|case| {
            let expr = match &case.body {
                core::MatchCaseBody::Expr(expr) => expr,
                core::MatchCaseBody::Block(block) => match block.statements.last()? {
                    core::Stmt::Expr(statement) => &statement.expr,
                    _ => return None,
                },
            };
            if expr_is_jump(expr) {
                return None;
            }
            self.source_expr_type(expr.span())
                .filter(|ty| !matches!(ty, ir::Type::Unknown | ir::Type::Never))
        })
    }

    /// Passes `value` through, reporting a `None` when `LUME_JAVA_DEBUG_STUBS` is set.
    fn traced<T>(&self, what: &str, value: Option<T>) -> Option<T> {
        if value.is_none() && std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
            eprintln!(
                "readable java cannot emit {what} in '{}'",
                self.function.name
            );
        }
        value
    }

    fn emit_match_assignment(
        &self,
        out: &mut String,
        target: &str,
        target_ty: &ir::Type,
        value: &core::Expr,
        cases: &[core::MatchCase],
        span: crate::source::Span,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<()> {
        let value_ty = self.traced(
            "match value type",
            self.expr_type_with_binding_types(value, bindings, binding_types)
                .filter(|ty| !matches!(ty, ir::Type::Unknown))
                .or_else(|| self.source_expr_type(value.span())),
        )?;
        let match_local = self.synthetic_name("match", "match", span.start);
        let label = self.synthetic_name("matchAssign", "matchAssign", span.start);
        out.push_str(indent);
        out.push_str(&self.names.value_type(&value_ty));
        out.push(' ');
        out.push_str(&match_local);
        out.push_str(" = ");
        out.push_str(&self.traced("match value", self.emit_expr(value, bindings))?);
        out.push_str(";\n");
        out.push_str(indent);
        out.push_str(&label);
        out.push_str(": {\n");
        let group_indent = format!("{indent}    ");
        let mut any_arm_assigns = false;
        let mut group_start = 0;
        while group_start < cases.len() {
            let group_end = match_case_group_end(cases, group_start);
            for (offset, case) in cases[group_start..group_end].iter().enumerate() {
                let index = group_start + offset;
                let matched = self.traced(
                    "match pattern",
                    self.match_case_pattern(
                        &case.pattern,
                        &match_local,
                        &value_ty,
                        span.start + index,
                        bindings,
                        binding_types,
                    ),
                )?;
                out.push_str(&group_indent);
                if offset > 0 {
                    out.push_str("else ");
                }
                out.push_str("if (");
                out.push_str(&matched.condition);
                out.push_str(") {\n");
                let action_indent = format!("{group_indent}    ");
                let body_indent = if let Some(guard) = &case.guard {
                    out.push_str(&action_indent);
                    out.push_str("if (");
                    out.push_str(
                        &self.traced("match guard", self.emit_expr(guard, &matched.bindings))?,
                    );
                    out.push_str(") {\n");
                    format!("{action_indent}    ")
                } else {
                    action_indent.clone()
                };
                let (emitted, exits) = match &case.body {
                    core::MatchCaseBody::Expr(body) => (
                        self.emit_assigning_expr(
                            out,
                            target,
                            target_ty,
                            body,
                            &body_indent,
                            &matched.bindings,
                            &matched.binding_types,
                            used_locals,
                            loop_depth,
                        ),
                        expr_is_jump(body),
                    ),
                    core::MatchCaseBody::Block(block) => (
                        self.emit_assigning_block(
                            out,
                            target,
                            target_ty,
                            block,
                            &body_indent,
                            &matched.bindings,
                            &matched.binding_types,
                            used_locals,
                            loop_depth,
                        ),
                        block_tail_is_jump(block),
                    ),
                };
                if emitted.is_none() {
                    if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        eprintln!(
                            "readable java cannot emit assigning match arm in '{}': {:?}",
                            self.function.name, case.body
                        );
                    }
                    return None;
                }
                // Java rejects a statement after `return`, so only arms that
                // assign need to leave the labeled block.
                if !exits {
                    any_arm_assigns = true;
                    out.push_str(&body_indent);
                    out.push_str("break ");
                    out.push_str(&label);
                    out.push_str(";\n");
                }
                if case.guard.is_some() {
                    out.push_str(&action_indent);
                    out.push_str("}\n");
                }
                out.push_str(&group_indent);
                out.push_str("}\n");
            }
            group_start = group_end;
        }
        // If no arm assigns, code after the labeled block would be unreachable
        // Java.
        if !any_arm_assigns {
            return None;
        }
        out.push_str(&group_indent);
        out.push_str("throw new IllegalStateException(\"non-exhaustive Lume match\");\n");
        out.push_str(indent);
        out.push_str("}\n");
        Some(())
    }

    /// Emits a `return`, `break`, or `continue` expression as a Java statement.
    fn emit_jump_expr(
        &self,
        out: &mut String,
        expr: &core::Expr,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        loop_depth: usize,
    ) -> Option<()> {
        match expr {
            core::Expr::Return { value, .. } => self.emit_explicit_return(
                out,
                value.as_deref(),
                indent,
                bindings,
                binding_types,
                &mut HashSet::new(),
                loop_depth,
            ),
            core::Expr::Break { .. } if loop_depth > 0 => {
                out.push_str(indent);
                out.push_str("break;\n");
                Some(())
            }
            core::Expr::Continue { .. } if loop_depth > 0 => {
                out.push_str(indent);
                out.push_str("continue;\n");
                Some(())
            }
            _ => None,
        }
    }

    fn emit_inline_value_expr(
        &self,
        expr: &core::Expr,
        target_ty: &ir::Type,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<String> {
        if collecting_value(expr) {
            return None;
        }
        let core::Expr::If {
            condition_clauses,
            then_block,
            else_branch,
            ..
        } = expr
        else {
            return self.emit_expr_against(expr, bindings, target_ty);
        };
        let [core::Stmt::Expr(then_expr)] = then_block.statements.as_slice() else {
            return None;
        };
        let (condition, then_bindings, then_types) =
            self.emit_condition_clauses(None, condition_clauses, bindings, binding_types)?;
        let then_value =
            self.emit_inline_value_expr(&then_expr.expr, target_ty, &then_bindings, &then_types)?;
        let else_value = match else_branch.as_ref() {
            core::ElseExprBranch::If(next) => {
                self.emit_inline_value_expr(next, target_ty, bindings, binding_types)?
            }
            core::ElseExprBranch::Block(block) => {
                let [core::Stmt::Expr(else_expr)] = block.statements.as_slice() else {
                    return None;
                };
                self.emit_inline_value_expr(&else_expr.expr, target_ty, bindings, binding_types)?
            }
        };
        Some(format!("({condition}) ? {then_value} : {else_value}"))
    }

    fn emit_assigning_expr(
        &self,
        out: &mut String,
        target: &str,
        target_ty: &ir::Type,
        expr: &core::Expr,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<()> {
        match expr {
            core::Expr::If {
                condition_clauses,
                then_block,
                else_branch,
                ..
            } => {
                let (condition, then_bindings, then_types) =
                    self.emit_condition_clauses(None, condition_clauses, bindings, binding_types)?;
                out.push_str(indent);
                out.push_str("if (");
                out.push_str(&condition);
                out.push_str(") {\n");
                self.emit_assigning_block(
                    out,
                    target,
                    target_ty,
                    then_block,
                    &format!("{indent}    "),
                    &then_bindings,
                    &then_types,
                    used_locals,
                    loop_depth,
                )?;
                out.push_str(indent);
                out.push_str("} else {\n");
                match else_branch.as_ref() {
                    core::ElseExprBranch::If(next) => self.emit_assigning_expr(
                        out,
                        target,
                        target_ty,
                        next,
                        &format!("{indent}    "),
                        bindings,
                        binding_types,
                        used_locals,
                        loop_depth,
                    )?,
                    core::ElseExprBranch::Block(block) => self.emit_assigning_block(
                        out,
                        target,
                        target_ty,
                        block,
                        &format!("{indent}    "),
                        bindings,
                        binding_types,
                        used_locals,
                        loop_depth,
                    )?,
                }
                out.push_str(indent);
                out.push_str("}\n");
                Some(())
            }
            core::Expr::Match { value, cases, span } => self.emit_match_assignment(
                out,
                target,
                target_ty,
                value,
                cases,
                *span,
                indent,
                bindings,
                binding_types,
                used_locals,
                loop_depth,
            ),
            core::Expr::Try { value, span } => {
                self.emit_try_assignment(out, target, target_ty, value, *span, indent, bindings)
            }
            core::Expr::Return { .. } | core::Expr::Break { .. } | core::Expr::Continue { .. } => {
                self.emit_jump_expr(out, expr, indent, bindings, binding_types, loop_depth)
            }
            core::Expr::Block { body, .. } if collecting_value(expr) => {
                out.push_str(&format!("{indent}{{\n"));
                self.emit_assigning_block(
                    out,
                    target,
                    target_ty,
                    body,
                    &format!("{indent}    "),
                    bindings,
                    binding_types,
                    used_locals,
                    loop_depth,
                )?;
                out.push_str(&format!("{indent}}}\n"));
                Some(())
            }
            core::Expr::ForYield { .. } => {
                let local = self.emit_collecting_loop(
                    out,
                    expr,
                    indent,
                    bindings,
                    binding_types,
                    used_locals,
                    loop_depth,
                )?;
                out.push_str(&format!("{indent}{target} = {local};\n"));
                Some(())
            }
            _ => {
                let value = self.emit_statement_value(
                    out,
                    expr,
                    Some(target_ty),
                    indent,
                    bindings,
                    binding_types,
                    used_locals,
                    loop_depth,
                )?;
                out.push_str(indent);
                out.push_str(target);
                out.push_str(" = ");
                out.push_str(&value);
                out.push_str(";\n");
                Some(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_statement_value(
        &self,
        out: &mut String,
        expr: &core::Expr,
        expected: Option<&ir::Type>,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<String> {
        if !collecting_value(expr) {
            return match expected {
                Some(ty) => self.emit_expr_against(expr, bindings, ty),
                None => self.emit_expr(expr, bindings),
            };
        }
        if matches!(expr, core::Expr::ForYield { .. }) {
            return self.emit_collecting_loop(
                out,
                expr,
                indent,
                bindings,
                binding_types,
                used_locals,
                loop_depth,
            );
        }
        if let core::Expr::ListLiteral { items, span } = expr {
            let item_ty = expected
                .and_then(vector_element_type)
                .cloned()
                .or_else(|| {
                    self.source_expr_expected(*span)
                        .filter(|ty| vector_element_type(ty).is_some())
                        .or_else(|| self.source_expr_type(*span))
                        .or_else(|| self.expr_type(expr, bindings))
                        .as_ref()
                        .and_then(vector_element_type)
                        .cloned()
                })?;
            let ty = ir::Type::list(item_ty.clone());
            let local = self.synthetic_name("loopList", "loopList", span.start);
            out.push_str(&format!(
                "{indent}{} {local} = lume.core.LumeVector.of();\n",
                self.names.value_type(&ty)
            ));
            for item in items {
                let (method, value, expected) = match item {
                    core::Expr::Spread { value, .. } => ("addAll", value.as_ref(), None),
                    value => ("add", value, Some(&item_ty)),
                };
                let emitted = self.emit_statement_value(
                    out,
                    value,
                    expected,
                    indent,
                    bindings,
                    binding_types,
                    used_locals,
                    loop_depth,
                )?;
                out.push_str(&format!("{indent}{local}.{method}({emitted});\n"));
            }
            return Some(local);
        }
        if matches!(
            expr,
            core::Expr::Call { .. }
                | core::Expr::ExprList { .. }
                | core::Expr::Member { .. }
                | core::Expr::Index { .. }
        ) {
            let mut rewritten = expr.clone();
            let mut rewritten_bindings = bindings.clone();
            let mut snapshot = |operand: &mut core::Expr| -> Option<()> {
                let ty = self.source_expr_type(operand.span()).or_else(|| {
                    self.expr_type_with_binding_types(operand, bindings, binding_types)
                })?;
                let value = self.emit_statement_value(
                    out,
                    operand,
                    Some(&ty),
                    indent,
                    bindings,
                    binding_types,
                    used_locals,
                    loop_depth,
                )?;
                let span = operand.span();
                let local = self.fresh_synthetic_name("beforeLoop");
                out.push_str(&format!(
                    "{indent}{} {local} = {value};\n",
                    self.names.value_type(&ty)
                ));
                rewritten_bindings.insert(local.clone(), local.clone());
                *operand = core::Expr::Identifier { name: local, span };
                Some(())
            };
            // Snapshot preceding operands too: moving only the loop would reorder effects.
            match &mut rewritten {
                core::Expr::Call {
                    callee, args, span, ..
                } => {
                    let callee_only = !args
                        .iter()
                        .any(|arg| collecting_value(spread_value(&arg.value)));
                    let call = self.source_call(*span);
                    if call.is_some_and(|call| matches!(call.callee, ir::Callee::Indirect(_))) {
                        snapshot(callee)?;
                    } else {
                        let target = match callee.as_mut() {
                            core::Expr::Index {
                                receiver,
                                explicit_type_args: Some(_),
                                ..
                            } => receiver.as_mut(),
                            target => target,
                        };
                        if let core::Expr::Member { receiver, .. } = target
                            && (collecting_value(receiver)
                                || !callee_only
                                    && call.is_some_and(|call| {
                                        matches!(call.callee, ir::Callee::Method { .. })
                                    }))
                        {
                            snapshot(receiver)?;
                        }
                    }
                    if let Some(last) = args
                        .iter()
                        .rposition(|arg| collecting_value(spread_value(&arg.value)))
                    {
                        for arg in &mut args[..=last] {
                            snapshot(spread_value_mut(&mut arg.value))?;
                        }
                    }
                }
                core::Expr::ExprList { items, .. } => {
                    let last = items
                        .iter()
                        .rposition(|item| collecting_value(spread_value(item)))?;
                    for item in &mut items[..=last] {
                        snapshot(spread_value_mut(item))?;
                    }
                }
                core::Expr::Member { receiver, .. } => snapshot(receiver)?,
                core::Expr::Index {
                    receiver,
                    index,
                    explicit_type_args,
                    ..
                } => {
                    snapshot(receiver)?;
                    if explicit_type_args.is_none() && collecting_value(index) {
                        snapshot(index)?;
                    }
                }
                _ => unreachable!(),
            }
            return match expected {
                Some(ty) => self.emit_expr_against(&rewritten, &rewritten_bindings, ty),
                None => self.emit_expr(&rewritten, &rewritten_bindings),
            };
        }
        let ty = expected
            .cloned()
            .or_else(|| self.source_expr_type(expr.span()))
            .or_else(|| self.expr_type_with_binding_types(expr, bindings, binding_types))?;
        let local = self.synthetic_name("collectedValue", "collectedValue", expr.span().start);
        out.push_str(&format!(
            "{indent}{} {local};\n",
            self.names.value_type(&ty)
        ));
        self.emit_assigning_expr(
            out,
            &local,
            &ty,
            expr,
            indent,
            bindings,
            binding_types,
            used_locals,
            loop_depth,
        )?;
        Some(local)
    }

    fn emit_assigning_block(
        &self,
        out: &mut String,
        target: &str,
        target_ty: &ir::Type,
        block: &core::Block,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<()> {
        let (tail, prefix) = block.statements.split_last()?;
        let mut branch_bindings = bindings.clone();
        let mut branch_types = binding_types.clone();
        // A branch ending in `return`, `break`, or `continue` leaves the
        // binding unassigned, so emit it as ordinary statements.
        let statement_tail = matches!(
            tail,
            core::Stmt::Return(_) | core::Stmt::Break(_) | core::Stmt::Continue(_)
        );
        let emitted_prefix: &[core::Stmt] = if statement_tail {
            &block.statements
        } else {
            prefix
        };
        if !emitted_prefix.is_empty() {
            self.emit_statement_block(
                out,
                &core::Block {
                    statements: emitted_prefix.to_vec(),
                    span: block.span,
                },
                indent,
                &mut branch_bindings,
                &mut branch_types,
                used_locals,
                false,
                loop_depth,
            )?;
        }
        if statement_tail {
            return Some(());
        }
        let core::Stmt::Expr(statement) = tail else {
            return None;
        };
        self.emit_assigning_expr(
            out,
            target,
            target_ty,
            &statement.expr,
            indent,
            &branch_bindings,
            &branch_types,
            used_locals,
            loop_depth,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_try_assignment(
        &self,
        out: &mut String,
        target: &str,
        target_ty: &ir::Type,
        value: &core::Expr,
        span: crate::source::Span,
        indent: &str,
        bindings: &HashMap<String, String>,
    ) -> Option<()> {
        let wrapped_ty = self.expr_type(value, bindings)?;
        let (case_type, accessor) = match &wrapped_ty {
            ir::Type::Named { name, .. } if name == "Option" => {
                ("lume.core.Option.Some<?>".to_string(), "value")
            }
            ir::Type::Named { name, .. } if name == "Result" => {
                ("lume.core.Result.Ok<?, ?>".to_string(), "value")
            }
            ir::Type::Named { name, .. } if name == "Either" => {
                ("lume.core.Either.Right<?, ?>".to_string(), "value")
            }
            _ => return None,
        };
        let try_id = self.synthetic_id("try", span.start);
        let wrapped = format!("__try{try_id}");
        let success = format!("__success{try_id}");
        out.push_str(indent);
        out.push_str("var ");
        out.push_str(&wrapped);
        out.push_str(" = ");
        out.push_str(&self.emit_expr(value, bindings)?);
        out.push_str(";\n");
        out.push_str(indent);
        out.push_str("if (!(");
        out.push_str(&wrapped);
        out.push_str(" instanceof ");
        out.push_str(&case_type);
        out.push(' ');
        out.push_str(&success);
        out.push_str(")) {\n");
        out.push_str(indent);
        out.push_str("    return (");
        out.push_str(&self.names.value_type(&self.function.return_ty));
        out.push_str(") (Object) ");
        out.push_str(&wrapped);
        out.push_str(";\n");
        out.push_str(indent);
        out.push_str("}\n");
        out.push_str(indent);
        out.push_str(target);
        out.push_str(" = (");
        out.push_str(&self.names.value_type(target_ty));
        out.push_str(") ");
        out.push_str(&success);
        out.push('.');
        out.push_str(accessor);
        out.push_str("();\n");
        Some(())
    }

    fn emit_try_statement(
        &self,
        out: &mut String,
        value: &core::Expr,
        span: crate::source::Span,
        indent: &str,
        bindings: &HashMap<String, String>,
    ) -> Option<()> {
        let wrapped_ty = self.expr_type(value, bindings)?;
        let success_case = match &wrapped_ty {
            ir::Type::Named { name, .. } if name == "Option" => "lume.core.Option.Some<?>",
            ir::Type::Named { name, .. } if name == "Result" => "lume.core.Result.Ok<?, ?>",
            ir::Type::Named { name, .. } if name == "Either" => "lume.core.Either.Right<?, ?>",
            _ => return None,
        };
        let wrapped = self.synthetic_name("try", "try", span.start);
        out.push_str(indent);
        out.push_str("var ");
        out.push_str(&wrapped);
        out.push_str(" = ");
        out.push_str(&self.emit_expr(value, bindings)?);
        out.push_str(";\n");
        out.push_str(indent);
        out.push_str("if (!(");
        out.push_str(&wrapped);
        out.push_str(" instanceof ");
        out.push_str(success_case);
        out.push_str(")) {\n");
        out.push_str(indent);
        out.push_str("    return (");
        out.push_str(&self.names.value_type(&self.function.return_ty));
        out.push_str(") (Object) ");
        out.push_str(&wrapped);
        out.push_str(";\n");
        out.push_str(indent);
        out.push_str("}\n");
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_try_binding(
        &self,
        out: &mut String,
        binding: &ast::Binding,
        value: &core::Expr,
        span: crate::source::Span,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
    ) -> Option<()> {
        if binding.name == "_" {
            return None;
        }
        let wrapped_ty = self.expr_type(value, bindings)?;
        let success_ty = lifted_success_type(&wrapped_ty)?;
        let (case_type, accessor) = match &wrapped_ty {
            ir::Type::Named { name, .. } if name == "Option" => {
                ("lume.core.Option.Some<?>".to_string(), "value")
            }
            ir::Type::Named { name, .. } if name == "Result" => {
                ("lume.core.Result.Ok<?, ?>".to_string(), "value")
            }
            ir::Type::Named { name, .. } if name == "Either" => {
                ("lume.core.Either.Right<?, ?>".to_string(), "value")
            }
            _ => return None,
        };
        let local = self.source_binding_local(&binding.name, used_locals)?;
        used_locals.insert(local.id);
        let local_ty = if matches!(local.ty, ir::Type::Unknown) {
            success_ty
        } else {
            local.ty.clone()
        };
        let java_name = java_local_name(self.function, local);
        let try_id = self.synthetic_id("try", span.start);
        let wrapped = format!("__try{try_id}");
        let success = format!("__success{try_id}");

        out.push_str(indent);
        out.push_str("var ");
        out.push_str(&wrapped);
        out.push_str(" = ");
        out.push_str(&self.emit_expr(value, bindings)?);
        out.push_str(";\n");
        out.push_str(indent);
        out.push_str("if (!(");
        out.push_str(&wrapped);
        out.push_str(" instanceof ");
        out.push_str(&case_type);
        out.push(' ');
        out.push_str(&success);
        out.push_str(")) {\n");
        out.push_str(indent);
        out.push_str("    return (");
        out.push_str(&self.names.value_type(&self.function.return_ty));
        out.push_str(") (Object) ");
        out.push_str(&wrapped);
        out.push_str(";\n");
        out.push_str(indent);
        out.push_str("}\n");
        out.push_str(indent);
        out.push_str(&self.names.value_type(&local_ty));
        out.push(' ');
        out.push_str(&java_name);
        out.push_str(" = (");
        out.push_str(&self.names.value_type(&local_ty));
        out.push_str(") ");
        out.push_str(&success);
        out.push('.');
        out.push_str(accessor);
        out.push_str("();\n");

        bindings.insert(binding.name.clone(), java_name);
        binding_types.insert(binding.name.clone(), local_ty);
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_let_else_statement(
        &self,
        out: &mut String,
        statement: &core::LetElseStmt,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<()> {
        if self.let_else_value_fallback(&statement.else_block, bindings, binding_types) {
            return self.emit_value_let_else_statement(
                out,
                statement,
                indent,
                bindings,
                binding_types,
                used_locals,
                loop_depth,
            );
        }
        if statement.clauses.is_empty() {
            return self.emit_let_else_clause(
                out,
                &statement.pattern,
                &statement.value,
                &statement.else_block,
                statement.span.start,
                indent,
                bindings,
                binding_types,
                used_locals,
                loop_depth,
            );
        }

        for (index, clause) in statement.clauses.iter().enumerate() {
            self.emit_let_else_clause(
                out,
                &clause.pattern,
                &clause.value,
                &statement.else_block,
                statement.span.start + index,
                indent,
                bindings,
                binding_types,
                used_locals,
                loop_depth,
            )?;
        }
        Some(())
    }

    fn let_else_value_fallback(
        &self,
        block: &core::Block,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> bool {
        let Some(core::Stmt::Expr(statement)) = block.statements.last() else {
            return false;
        };
        !matches!(
            self.expr_type_with_binding_types(&statement.expr, bindings, binding_types),
            Some(ir::Type::Never)
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_value_let_else_statement(
        &self,
        out: &mut String,
        statement: &core::LetElseStmt,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<()> {
        let fallback_bindings = bindings.clone();
        let fallback_types = binding_types.clone();
        let matched_name = self.synthetic_name("letMatched", "letMatched", statement.span.start);
        out.push_str(indent);
        out.push_str("boolean ");
        out.push_str(&matched_name);
        out.push_str(" = true;\n");

        let mut success_bindings = bindings.clone();
        let mut success_types = binding_types.clone();
        let mut materialized = Vec::<(String, String, ir::Type)>::new();

        if statement.clauses.is_empty() {
            self.emit_value_let_else_clause(
                out,
                &statement.pattern,
                &statement.value,
                statement.span.start,
                &matched_name,
                indent,
                &mut success_bindings,
                &mut success_types,
                &mut materialized,
                used_locals,
            )?;
        } else {
            for (index, clause) in statement.clauses.iter().enumerate() {
                self.emit_value_let_else_clause(
                    out,
                    &clause.pattern,
                    &clause.value,
                    statement.span.start + index,
                    &matched_name,
                    indent,
                    &mut success_bindings,
                    &mut success_types,
                    &mut materialized,
                    used_locals,
                )?;
            }
        }

        out.push_str(indent);
        out.push_str("if (!");
        out.push_str(&matched_name);
        out.push_str(") {\n");
        let fallback_indent = format!("{indent}    ");
        let mut active_fallback_bindings = fallback_bindings;
        let mut active_fallback_types = fallback_types;
        let tail_index = statement.else_block.statements.len().checked_sub(1)?;
        if tail_index > 0 {
            let prefix = core::Block {
                statements: statement.else_block.statements[..tail_index].to_vec(),
                span: statement.else_block.span,
            };
            self.emit_statement_block(
                out,
                &prefix,
                &fallback_indent,
                &mut active_fallback_bindings,
                &mut active_fallback_types,
                used_locals,
                false,
                loop_depth,
            )?;
        }
        let core::Stmt::Expr(tail) = &statement.else_block.statements[tail_index] else {
            return None;
        };

        // The checker admits a value fallback only for exactly one binding.
        let [(_, java_name, ty)] = materialized.as_slice() else {
            return None;
        };
        let value = self
            .emit_expr_against(&tail.expr, &active_fallback_bindings, ty)
            .or_else(|| self.emit_expr(&tail.expr, &active_fallback_bindings))?;
        out.push_str(&fallback_indent);
        out.push_str(java_name);
        out.push_str(" = ");
        out.push_str(&value);
        out.push_str(";\n");
        out.push_str(indent);
        out.push_str("}\n");

        for (name, java_name, ty) in materialized {
            bindings.insert(name.clone(), java_name);
            binding_types.insert(name, ty);
        }
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_value_let_else_clause(
        &self,
        out: &mut String,
        pattern: &ast::Pattern,
        value: &core::Expr,
        unique: usize,
        matched_name: &str,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        materialized: &mut Vec<(String, String, ir::Type)>,
        used_locals: &mut HashSet<ir::LocalId>,
    ) -> Option<()> {
        let value_ty = self.expr_type_with_binding_types(value, bindings, binding_types)?;
        let value_expr = self.emit_expr(value, bindings)?;
        let value_local = self.synthetic_name("let", "let", unique);
        let matched = self.match_case_pattern(
            pattern,
            &value_local,
            &value_ty,
            unique,
            bindings,
            binding_types,
        )?;

        let mut clause_bindings = Vec::new();
        for name in crate::ast::pattern_binding_names(pattern) {
            if materialized
                .iter()
                .any(|(existing, _, _)| existing == &name)
            {
                continue;
            }
            let local = self.source_binding_local(&name, used_locals)?;
            used_locals.insert(local.id);
            let java_name = java_local_name(self.function, local);
            let ty = matched.binding_types.get(&name)?.clone();
            let matched_value = matched.bindings.get(&name)?.clone();
            out.push_str(indent);
            out.push_str(&self.names.value_type(&ty));
            out.push(' ');
            out.push_str(&java_name);
            out.push_str(" = ");
            out.push_str(&java_default_value(&ty));
            out.push_str(";\n");
            clause_bindings.push((name, java_name, ty, matched_value));
        }

        out.push_str(indent);
        out.push_str("if (");
        out.push_str(matched_name);
        out.push_str(") {\n");
        out.push_str(indent);
        out.push_str("    var ");
        out.push_str(&value_local);
        out.push_str(" = ");
        out.push_str(&value_expr);
        out.push_str(";\n");
        out.push_str(indent);
        out.push_str("    if (");
        out.push_str(&matched.condition);
        out.push_str(") {\n");
        for (_, java_name, _, matched_value) in &clause_bindings {
            out.push_str(indent);
            out.push_str("        ");
            out.push_str(java_name);
            out.push_str(" = ");
            out.push_str(matched_value);
            out.push_str(";\n");
        }
        out.push_str(indent);
        out.push_str("    } else {\n");
        out.push_str(indent);
        out.push_str("        ");
        out.push_str(matched_name);
        out.push_str(" = false;\n");
        out.push_str(indent);
        out.push_str("    }\n");
        out.push_str(indent);
        out.push_str("}\n");

        for (name, java_name, ty, _) in clause_bindings {
            bindings.insert(name.clone(), java_name.clone());
            binding_types.insert(name.clone(), ty.clone());
            materialized.push((name, java_name, ty));
        }
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_let_else_clause(
        &self,
        out: &mut String,
        pattern: &ast::Pattern,
        value: &core::Expr,
        else_block: &core::Block,
        unique: usize,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<()> {
        let value_ty = self.expr_type_with_binding_types(value, bindings, binding_types)?;
        let value_expr = self.emit_expr(value, bindings)?;
        let value_local = self.synthetic_name("let", "let", unique);
        out.push_str(indent);
        out.push_str("var ");
        out.push_str(&value_local);
        out.push_str(" = ");
        out.push_str(&value_expr);
        out.push_str(";\n");

        let matched = self.match_case_pattern(
            pattern,
            &value_local,
            &value_ty,
            unique,
            bindings,
            binding_types,
        )?;
        let mut new_bindings = matched
            .bindings
            .iter()
            .filter(|(name, value)| bindings.get(*name) != Some(*value))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<Vec<_>>();
        new_bindings.sort_by(|left, right| left.0.cmp(&right.0));

        let mut materialized = Vec::new();
        for (name, value) in new_bindings {
            let local = self.source_binding_local(&name, used_locals)?;
            used_locals.insert(local.id);
            let java_name = java_local_name(self.function, local);
            let ty = matched.binding_types.get(&name)?.clone();
            materialized.push((name, java_name, ty, value));
        }

        out.push_str(indent);
        out.push_str("if (!(");
        out.push_str(&matched.condition);
        out.push_str(")) {\n");
        let mut fallback_bindings = bindings.clone();
        let mut fallback_types = binding_types.clone();
        self.emit_statement_block(
            out,
            else_block,
            &format!("{indent}    "),
            &mut fallback_bindings,
            &mut fallback_types,
            used_locals,
            false,
            loop_depth,
        )?;
        out.push_str(indent);
        out.push_str("}\n");

        for (_, java_name, ty, value) in &materialized {
            out.push_str(indent);
            out.push_str(&self.names.value_type(ty));
            out.push(' ');
            out.push_str(java_name);
            out.push_str(" = ");
            out.push_str(value);
            out.push_str(";\n");
        }

        for (name, java_name, ty, _) in materialized {
            bindings.insert(name.clone(), java_name);
            binding_types.insert(name, ty);
        }
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_match_statement(
        &self,
        out: &mut String,
        statement: &core::MatchStmt,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
        branches_return: bool,
    ) -> Option<()> {
        let value_ty = self.expr_type(&statement.value, bindings)?;
        let value = self.emit_expr(&statement.value, bindings)?;
        let match_local = self.synthetic_name("match", "match", statement.span.start);
        out.push_str(indent);
        out.push_str(&self.names.value_type(&value_ty));
        out.push(' ');
        out.push_str(&match_local);
        out.push_str(" = ");
        out.push_str(&value);
        out.push_str(";\n");

        if let Some(switch_cases) = self.java_switch_cases(
            &statement.cases,
            &match_local,
            &value_ty,
            statement.span.start,
            bindings,
            binding_types,
        ) {
            let has_fallback = switch_cases
                .iter()
                .any(|case| case.label == "default" || case.total);
            out.push_str(indent);
            out.push_str("switch (");
            out.push_str(&match_local);
            out.push_str(") {\n");
            for (switch_case, case) in switch_cases.iter().zip(&statement.cases) {
                out.push_str(indent);
                if switch_case.label == "default" {
                    out.push_str("    default");
                } else {
                    out.push_str("    case ");
                    out.push_str(&switch_case.label);
                }
                if let Some(guard) = &switch_case.guard {
                    out.push_str(" when ");
                    out.push_str(guard);
                }
                out.push_str(" -> {\n");
                let branch_indent = format!("{indent}        ");
                let mut branch_bindings = switch_case.matched.bindings.clone();
                let mut branch_types = switch_case.matched.binding_types.clone();
                match &case.body {
                    core::MatchCaseBody::Expr(expr) if branches_return => self
                        .emit_returning_expr(
                            out,
                            expr,
                            &branch_indent,
                            &branch_bindings,
                            &branch_types,
                        )?,
                    core::MatchCaseBody::Expr(expr) if is_unit_literal(expr) => {}
                    core::MatchCaseBody::Expr(expr) => {
                        self.emit_effect_statement(out, expr, &branch_indent, &branch_bindings)?;
                    }
                    core::MatchCaseBody::Block(block) => self.emit_statement_block(
                        out,
                        block,
                        &branch_indent,
                        &mut branch_bindings,
                        &mut branch_types,
                        used_locals,
                        branches_return,
                        loop_depth,
                    )?,
                }
                out.push_str(indent);
                out.push_str("    }\n");
            }
            if !has_fallback {
                out.push_str(indent);
                out.push_str("    default -> throw new IllegalStateException(\"non-exhaustive Lume match\");\n");
            }
            out.push_str(indent);
            out.push_str("}\n");
            return Some(());
        }

        if statement
            .cases
            .iter()
            .any(|case| case.remaining_alternatives > 0)
        {
            return self.emit_match_statement_with_alternatives(
                out,
                statement,
                &match_local,
                &value_ty,
                indent,
                bindings,
                binding_types,
                used_locals,
                loop_depth,
                branches_return,
            );
        }

        for (index, case) in statement.cases.iter().enumerate() {
            let matched = self.match_case_pattern(
                &case.pattern,
                &match_local,
                &value_ty,
                statement.span.start + index,
                bindings,
                binding_types,
            )
            .or_else(|| {
                if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                    eprintln!(
                        "readable java cannot emit match pattern in '{}': pattern={:?}, value_type={value_ty:?}",
                        self.function.name, case.pattern
                    );
                }
                None
            })?;
            let condition = match &case.guard {
                Some(guard) => format!(
                    "({}) && ({})",
                    matched.condition,
                    self.emit_expr(guard, &matched.bindings)?
                ),
                None => matched.condition,
            };
            out.push_str(indent);
            if index > 0 {
                out.push_str("else ");
            }
            out.push_str("if (");
            out.push_str(&condition);
            out.push_str(") {\n");
            let branch_indent = format!("{indent}    ");
            let mut branch_bindings = matched.bindings;
            let mut branch_types = matched.binding_types;
            match &case.body {
                core::MatchCaseBody::Expr(expr) if branches_return => self.emit_returning_expr(
                    out,
                    expr,
                    &branch_indent,
                    &branch_bindings,
                    &branch_types,
                )?,
                core::MatchCaseBody::Expr(expr) if is_unit_literal(expr) => {}
                core::MatchCaseBody::Expr(expr) => {
                    self.emit_effect_statement(out, expr, &branch_indent, &branch_bindings)?;
                }
                core::MatchCaseBody::Block(block) => self.emit_statement_block(
                    out,
                    block,
                    &branch_indent,
                    &mut branch_bindings,
                    &mut branch_types,
                    used_locals,
                    branches_return,
                    loop_depth,
                )?,
            }
            out.push_str(indent);
            out.push_str("} ");
        }
        if statement.cases.is_empty() {
            return None;
        }
        out.push_str("else {\n");
        out.push_str(&format!(
            "{indent}    throw new IllegalStateException(\"non-exhaustive Lume match\");\n"
        ));
        out.push_str(indent);
        out.push_str("}\n");
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_match_statement_with_alternatives(
        &self,
        out: &mut String,
        statement: &core::MatchStmt,
        match_local: &str,
        value_ty: &ir::Type,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
        branches_return: bool,
    ) -> Option<()> {
        let done = self.synthetic_name("match", "done", statement.span.start);
        out.push_str(indent);
        out.push_str("boolean ");
        out.push_str(&done);
        out.push_str(" = false;\n");

        let mut group_start = 0;
        while group_start < statement.cases.len() {
            let group_end = match_case_group_end(&statement.cases, group_start);
            out.push_str(indent);
            out.push_str("if (!");
            out.push_str(&done);
            out.push_str(") {\n");

            for (offset, case) in statement.cases[group_start..group_end].iter().enumerate() {
                let index = group_start + offset;
                let matched = self.match_case_pattern(
                    &case.pattern,
                    match_local,
                    value_ty,
                    statement.span.start + index,
                    bindings,
                    binding_types,
                )?;
                let pattern_indent = format!("{indent}    ");
                out.push_str(&pattern_indent);
                if offset > 0 {
                    out.push_str("else ");
                }
                out.push_str("if (");
                out.push_str(&matched.condition);
                out.push_str(") {\n");

                let action_indent = format!("{pattern_indent}    ");
                let body_indent = if let Some(guard) = &case.guard {
                    out.push_str(&action_indent);
                    out.push_str("if (");
                    out.push_str(&self.emit_expr(guard, &matched.bindings)?);
                    out.push_str(") {\n");
                    format!("{action_indent}    ")
                } else {
                    action_indent.clone()
                };

                out.push_str(&body_indent);
                out.push_str(&done);
                out.push_str(" = true;\n");
                self.emit_match_statement_case_body(
                    out,
                    case,
                    &body_indent,
                    &matched.bindings,
                    &matched.binding_types,
                    used_locals,
                    loop_depth,
                    branches_return,
                )?;

                if case.guard.is_some() {
                    out.push_str(&action_indent);
                    out.push_str("}\n");
                }
                out.push_str(&pattern_indent);
                out.push_str("}\n");
            }

            out.push_str(indent);
            out.push_str("}\n");
            group_start = group_end;
        }

        out.push_str(indent);
        out.push_str("if (!");
        out.push_str(&done);
        out.push_str(") {\n");
        out.push_str(&format!(
            "{indent}    throw new IllegalStateException(\"non-exhaustive Lume match\");\n"
        ));
        out.push_str(indent);
        out.push_str("}\n");
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_match_statement_case_body(
        &self,
        out: &mut String,
        case: &core::MatchCase,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
        branches_return: bool,
    ) -> Option<()> {
        let mut branch_bindings = bindings.clone();
        let mut branch_types = binding_types.clone();
        match &case.body {
            core::MatchCaseBody::Expr(expr) if branches_return => {
                self.emit_returning_expr(out, expr, indent, &branch_bindings, &branch_types)
            }
            core::MatchCaseBody::Expr(expr) if is_unit_literal(expr) => Some(()),
            core::MatchCaseBody::Expr(expr) => {
                self.emit_effect_statement(out, expr, indent, &branch_bindings)
            }
            core::MatchCaseBody::Block(block) => self.emit_statement_block(
                out,
                block,
                indent,
                &mut branch_bindings,
                &mut branch_types,
                used_locals,
                branches_return,
                loop_depth,
            ),
        }
    }

    /// Collect into a fresh local so the source assignment happens only after
    /// the loop completes, even if the generator reads the assignment target.
    #[allow(clippy::too_many_arguments)]
    fn emit_collecting_loop(
        &self,
        out: &mut String,
        expr: &core::Expr,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<String> {
        let core::Expr::ForYield {
            bindings: generators,
            condition,
            yield_body,
            span,
            ..
        } = expr
        else {
            return None;
        };
        let ty = self
            .source_expr_type(*span)
            .or_else(|| self.expr_type(expr, bindings))?;
        let target = self.synthetic_name("loopResult", "loopResult", span.start);
        out.push_str(&format!(
            "{indent}{} {target} = lume.core.LumeVector.of();\n",
            self.names.value_type(&ty)
        ));
        self.yield_targets.borrow_mut().push(target.clone());
        let result = match condition {
            Some(condition) => self.emit_loop_statement(
                out,
                &core::LoopStmt {
                    condition: (**condition).clone(),
                    body: yield_body.clone(),
                    span: *span,
                },
                indent,
                bindings,
                binding_types,
                used_locals,
                loop_depth,
            ),
            None => self.emit_for_statement(
                out,
                &core::ForStmt {
                    bindings: generators.to_vec(),
                    body: yield_body.clone(),
                    span: *span,
                },
                indent,
                bindings,
                binding_types,
                used_locals,
                loop_depth,
            ),
        };
        self.yield_targets.borrow_mut().pop();
        result.map(|()| target)
    }

    fn emit_for_statement(
        &self,
        out: &mut String,
        statement: &core::ForStmt,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<()> {
        let Some((generator, remaining_generators)) = statement.bindings.split_first() else {
            return None;
        };
        if !generator.values.is_empty() {
            return None;
        }
        if generator.pattern.is_some()
            && (generator.destructure.is_some() || !generator.bindings.is_empty())
        {
            return None;
        }
        if generator.pattern.is_none()
            && generator.destructure.is_none()
            && generator.bindings.len() != 1
        {
            return None;
        }
        let iterable_source = generator.iterable.as_ref()?;
        let item_ty = self
            .iterable_item_type(iterable_source, bindings, binding_types)
            .or_else(|| {
                generator
                    .bindings
                    .iter()
                    .find(|binding| binding.name != "_")
                    .and_then(|binding| self.source_binding_local(&binding.name, used_locals))
                    .map(|local| local.ty.clone())
            })?;
        let iterable = self.emit_statement_value(
            out,
            iterable_source,
            None,
            indent,
            bindings,
            binding_types,
            used_locals,
            loop_depth,
        )?;
        let iterator = self.synthetic_name("iterator", "iterator", generator.span.start);

        out.push_str(indent);
        out.push_str("lume.core.LumeIterator<?> ");
        out.push_str(&iterator);
        out.push_str(" = lume.core.LumeIterator.from(");
        out.push_str(&iterable);
        out.push_str(");\n");
        out.push_str(indent);
        out.push_str("while (");
        out.push_str(&iterator);
        out.push_str(".hasNext()) {\n");

        let mut body_bindings = bindings.clone();
        let mut body_types = binding_types.clone();
        let mut typed_locals = Vec::new();
        if let Some(pattern) = &generator.pattern {
            let item = self.synthetic_name("item", "item", generator.span.start);
            let java_type = self.names.value_type(&item_ty);
            out.push_str(&format!(
                "{indent}    {java_type} {item} = ({java_type}) {iterator}.next();\n"
            ));
            let matched = self.match_case_pattern(
                pattern,
                &item,
                &item_ty,
                generator.span.start,
                &body_bindings,
                &body_types,
            )?;
            if matched.condition != "true" {
                out.push_str(indent);
                out.push_str("    if (!(");
                out.push_str(&matched.condition);
                out.push_str(")) {\n");
                out.push_str(indent);
                out.push_str(
                    "        throw new IllegalStateException(\"irrefutable Lume pattern did not match\");\n",
                );
                out.push_str(indent);
                out.push_str("    }\n");
            }
            body_bindings = matched.bindings;
            body_types = matched.binding_types;
        } else if let Some(destructure) = generator.destructure {
            let item = self.synthetic_name("item", "item", generator.span.start);
            let java_type = self.names.value_type(&item_ty);
            out.push_str(&format!(
                "{indent}    {java_type} {item} = ({java_type}) {iterator}.next();\n"
            ));
            self.emit_flat_destructure(
                out,
                destructure,
                &generator.bindings,
                &item,
                &item_ty,
                &format!("{indent}    "),
                &mut body_bindings,
                &mut body_types,
                used_locals,
            )?;
        } else {
            let binding = &generator.bindings[0];
            if binding.name == "_" {
                out.push_str(&format!("{indent}    {iterator}.next();\n"));
            } else {
                let local = self.source_binding_local(&binding.name, used_locals)?;
                used_locals.insert(local.id);
                let java_name = java_local_name(self.function, local);
                let binding_ty = if matches!(local.ty, ir::Type::Unknown) {
                    item_ty
                } else {
                    local.ty.clone()
                };
                let java_type = self.names.value_type(&binding_ty);
                out.push_str(&format!(
                    "{indent}    {java_type} {java_name} = ({java_type}) {iterator}.next();\n"
                ));
                body_bindings.insert(binding.name.clone(), java_name);
                body_types.insert(binding.name.clone(), binding_ty.clone());
                typed_locals.push((local.id, binding_ty));
            }
        }

        let mut typed_function = self.function.clone();
        for (local, ty) in typed_locals {
            typed_function.locals[local.0].ty = ty;
        }
        for (source_name, java_name) in &body_bindings {
            let Some(binding_ty) = body_types
                .get(source_name)
                .filter(|ty| !matches!(ty, ir::Type::Unknown))
            else {
                continue;
            };
            if let Some(local) = typed_function
                .locals
                .iter_mut()
                .find(|local| java_local_name(self.function, local) == *java_name)
            {
                local.ty = binding_ty.clone();
            }
        }
        let body_emitter = SourceBodyEmitter {
            bundle: self.bundle,
            function: &typed_function,
            names: self.names,
            owner: self.owner,
            synthetic_names: Rc::clone(&self.synthetic_names),
            yield_targets: Rc::clone(&self.yield_targets),
        };
        let nested_indent = format!("{indent}    ");
        if remaining_generators.is_empty() {
            body_emitter.emit_statement_block(
                out,
                &statement.body,
                &nested_indent,
                &mut body_bindings,
                &mut body_types,
                used_locals,
                false,
                loop_depth + 1,
            )?;
        } else {
            let nested = core::ForStmt {
                bindings: remaining_generators.to_vec(),
                body: statement.body.clone(),
                span: statement.span,
            };
            body_emitter.emit_for_statement(
                out,
                &nested,
                &nested_indent,
                &body_bindings,
                &body_types,
                used_locals,
                loop_depth + 1,
            )?;
        }
        out.push_str(indent);
        out.push_str("}\n");
        Some(())
    }

    fn iterable_item_type(
        &self,
        iterable: &core::Expr,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<ir::Type> {
        if matches!(
            iterable,
            core::Expr::Call { callee, .. }
                if matches!(callee.as_ref(), core::Expr::Identifier { name, .. } if name == "Range")
        ) {
            return Some(ir::Type::Int);
        }
        let iterable_ty = self
            .expr_type(iterable, bindings)
            .filter(|ty| !matches!(ty, ir::Type::Unknown))
            .or_else(|| match iterable {
                core::Expr::Identifier { name, .. } => {
                    binding_types.get(name).cloned().or_else(|| {
                        self.function
                            .params
                            .iter()
                            .filter_map(|param| self.function.locals.get(param.0))
                            .find(|local| local.name == *name)
                            .map(|local| local.ty.clone())
                    })
                }
                core::Expr::ListLiteral { items, .. } => {
                    let element = items
                        .iter()
                        .filter_map(source_literal_type)
                        .find(|ty| !matches!(ty, ir::Type::Unknown))
                        .unwrap_or(ir::Type::Unknown);
                    Some(ir::Type::list(element))
                }
                core::Expr::Call {
                    callee,
                    args,
                    style: core::CallStyle::Paren,
                    ..
                } if args.is_empty() => {
                    let core::Expr::Member { receiver, name, .. } = callee.as_ref() else {
                        return None;
                    };
                    if name != "zipWithIndex" {
                        return None;
                    }
                    let receiver_ty =
                        self.expr_type(receiver, bindings)
                            .or_else(|| match receiver.as_ref() {
                                core::Expr::Identifier { name, .. } => {
                                    binding_types.get(name).cloned()
                                }
                                _ => None,
                            })?;
                    let item_ty = iterable_item_type(&receiver_ty)?;
                    Some(ir::Type::list(ir::Type::Named {
                        name: "Indexed".to_string(),
                        args: vec![item_ty],
                    }))
                }
                _ => None,
            })?;
        match iterable_ty {
            ir::Type::Named { name, args }
                if matches!(
                    name.as_str(),
                    "Vector" | "Iterable" | "Iterator" | "Array" | "LinkedList" | "Set"
                ) && args.len() == 1 =>
            {
                args.into_iter().next()
            }
            ir::Type::Named { name, mut args } if name == "Map" && args.len() == 2 => {
                let value = args.pop()?;
                let key = args.pop()?;
                Some(map_entry_ir_type(key, value))
            }
            ir::Type::Named { name, args }
                if matches!(name.as_str(), "IntRange" | "Range") && args.is_empty() =>
            {
                Some(ir::Type::Int)
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_flat_destructuring_binding(
        &self,
        out: &mut String,
        destructure: ast::DestructureKind,
        declared_bindings: &[ast::Binding],
        values: &[core::Expr],
        span: crate::source::Span,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
    ) -> Option<()> {
        let [value] = values else {
            return None;
        };
        let value_ty = self.expr_type_with_binding_types(value, bindings, binding_types)?;
        let temp = self.synthetic_name("destructure", "destructure", span.start);
        out.push_str(indent);
        out.push_str(&self.names.value_type(&value_ty));
        out.push(' ');
        out.push_str(&temp);
        out.push_str(" = ");
        out.push_str(&self.emit_expr_against(value, bindings, &value_ty)?);
        out.push_str(";\n");
        self.emit_flat_destructure(
            out,
            destructure,
            declared_bindings,
            &temp,
            &value_ty,
            indent,
            bindings,
            binding_types,
            used_locals,
        )
    }

    #[allow(clippy::too_many_arguments)]
    /// `let { left as a, right } = zipped` over a stdlib shape such as
    /// `Zipped`, which is a generated `lume.core` record with accessors.
    #[allow(clippy::too_many_arguments)]
    fn emit_ambient_shape_destructure(
        &self,
        out: &mut String,
        declared_bindings: &[ast::Binding],
        value: &str,
        name: &str,
        args: &[ir::Type],
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
    ) -> Option<()> {
        let declaration = crate::stdlib::type_declaration(name, TypeKind::Record)?;
        let subst = declaration
            .type_params
            .iter()
            .map(|param| param.name.clone())
            .zip(args.iter().cloned())
            .collect::<HashMap<_, _>>();
        let fields = ambient_declaration_fields(&declaration);
        for binding in declared_bindings {
            if binding.name == "_" {
                continue;
            }
            let field_name = binding.field_name.as_deref().unwrap_or(&binding.name);
            let (_, field_ty) = fields.iter().find(|(name, _)| name == field_name)?;
            let field_ty = substitute_java_emit_type(field_ty, &subst);
            let local = self.source_binding_local(&binding.name, used_locals)?;
            used_locals.insert(local.id);
            let local_ty = if matches!(local.ty, ir::Type::Unknown) {
                field_ty
            } else {
                local.ty.clone()
            };
            let java_name = java_local_name(self.function, local);
            let java_type = self.names.value_type(&local_ty);
            out.push_str(&format!(
                "{indent}{java_type} {java_name} = ({java_type}) {value}.{}();\n",
                java_member_name(field_name)
            ));
            bindings.insert(binding.name.clone(), java_name);
            binding_types.insert(binding.name.clone(), local_ty);
        }
        Some(())
    }

    fn emit_flat_destructure(
        &self,
        out: &mut String,
        destructure: ast::DestructureKind,
        declared_bindings: &[ast::Binding],
        value: &str,
        value_ty: &ir::Type,
        indent: &str,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
    ) -> Option<()> {
        let fields = match destructure {
            ast::DestructureKind::Tuple => {
                let fields = self.positional_pattern_fields(value, value_ty)?;
                if fields.len() != declared_bindings.len() {
                    return None;
                }
                declared_bindings
                    .iter()
                    .zip(fields)
                    .map(|(binding, (ty, access))| (binding, ty, access))
                    .collect::<Vec<_>>()
            }
            // An anonymous shape is a LumeShape at runtime; read its fields by name.
            ast::DestructureKind::Record if matches!(value_ty, ir::Type::Record(_)) => {
                let ir::Type::Record(fields) = value_ty else {
                    return None;
                };
                declared_bindings
                    .iter()
                    .map(|binding| {
                        let field_name = binding.field_name.as_deref().unwrap_or(&binding.name);
                        let field = fields.iter().find(|field| field.name == field_name)?;
                        let access = format!(
                            "(({}) ((lume.core.LumeShape) {value}).get({}))",
                            self.names.value_type(&field.ty),
                            java_string_literal(&field.name)
                        );
                        Some((binding, field.ty.clone(), access))
                    })
                    .collect::<Option<Vec<_>>>()?
            }
            ast::DestructureKind::Record => {
                let ir::Type::Named { name, args } = value_ty else {
                    return None;
                };
                let Some(ty) = self.bundle.ir.types.iter().find(|ty| ty.name == *name) else {
                    return self.emit_ambient_shape_destructure(
                        out,
                        declared_bindings,
                        value,
                        name,
                        args,
                        indent,
                        bindings,
                        binding_types,
                        used_locals,
                    );
                };
                declared_bindings
                    .iter()
                    .map(|binding| {
                        let field_name = binding.field_name.as_deref().unwrap_or(&binding.name);
                        let field = ty.fields.iter().find(|field| field.name == field_name)?;
                        let member = java_member_name(field_name);
                        let access = if ty.kind == TypeKind::Record
                            || ty.kind == TypeKind::Interface
                            || is_anonymous_object_type(ty)
                        {
                            format!("{value}.{member}()")
                        } else {
                            format!("{value}.{member}")
                        };
                        Some((binding, field.ty.clone(), access))
                    })
                    .collect::<Option<Vec<_>>>()?
            }
        };

        for (binding, field_ty, access) in fields {
            if binding.name == "_" {
                continue;
            }
            let local = self.source_binding_local(&binding.name, used_locals)?;
            used_locals.insert(local.id);
            let local_ty = if matches!(local.ty, ir::Type::Unknown) {
                field_ty
            } else {
                local.ty.clone()
            };
            let java_name = java_local_name(self.function, local);
            let java_type = self.names.value_type(&local_ty);
            out.push_str(indent);
            out.push_str(&java_type);
            out.push(' ');
            out.push_str(&java_name);
            out.push_str(" = (");
            out.push_str(&java_type);
            out.push_str(") ");
            out.push_str(&access);
            out.push_str(";\n");
            bindings.insert(binding.name.clone(), java_name);
            binding_types.insert(binding.name.clone(), local_ty);
        }
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_if_statement(
        &self,
        out: &mut String,
        statement: &core::IfStmt,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
        branches_return: bool,
    ) -> Option<()> {
        if !statement.bindings.is_empty() || statement.binding_value.is_some() {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!(
                    "readable java cannot emit legacy if bindings in '{}': {:?}",
                    self.function.name, statement
                );
            }
            return None;
        }
        let mut conditions = Vec::new();
        let mut then_bindings = bindings.clone();
        let mut then_types = binding_types.clone();
        if statement.condition.is_some() || !statement.condition_clauses.is_empty() {
            let (condition, next_bindings, next_types) = self.emit_condition_clauses(
                statement.condition.as_ref(),
                &statement.condition_clauses,
                &then_bindings,
                &then_types,
            )?;
            conditions.push(condition);
            then_bindings = next_bindings;
            then_types = next_types;
        }
        if let (Some(pattern), Some(value)) = (&statement.pattern, &statement.pattern_value) {
            let (condition, next_bindings, next_types) = self.emit_refutable_condition(
                pattern,
                value,
                statement.span.start,
                &then_bindings,
                &then_types,
            )?;
            conditions.push(condition);
            then_bindings = next_bindings;
            then_types = next_types;
        } else if statement.pattern.is_some() || statement.pattern_value.is_some() {
            return None;
        }
        for (index, clause) in statement.pattern_clauses.iter().enumerate() {
            let (condition, next_bindings, next_types) = self.emit_refutable_condition(
                &clause.pattern,
                &clause.value,
                clause.span.start + index,
                &then_bindings,
                &then_types,
            )?;
            conditions.push(condition);
            then_bindings = next_bindings;
            then_types = next_types;
        }
        let condition = (!conditions.is_empty()).then(|| conditions.join(" && "))?;
        if branches_return && statement.else_branch.is_none() {
            return None;
        }
        out.push_str(indent);
        out.push_str("if (");
        out.push_str(&condition);
        out.push_str(") {\n");
        self.emit_statement_block(
            out,
            &statement.then_block,
            &format!("{indent}    "),
            &mut then_bindings,
            &mut then_types,
            used_locals,
            branches_return,
            loop_depth,
        )?;
        out.push_str(indent);
        match &statement.else_branch {
            Some(core::ElseBranch::If(next)) => {
                out.push_str("} else ");
                self.emit_if_statement_after_else(
                    out,
                    next,
                    indent,
                    bindings,
                    binding_types,
                    used_locals,
                    loop_depth,
                    branches_return,
                )?;
            }
            Some(core::ElseBranch::Block(block)) => {
                out.push_str("} else {\n");
                let mut else_bindings = bindings.clone();
                let mut else_types = binding_types.clone();
                self.emit_statement_block(
                    out,
                    block,
                    &format!("{indent}    "),
                    &mut else_bindings,
                    &mut else_types,
                    used_locals,
                    branches_return,
                    loop_depth,
                )?;
                out.push_str(indent);
                out.push_str("}\n");
            }
            None => out.push_str("}\n"),
        }
        Some(())
    }

    fn emit_refutable_condition(
        &self,
        pattern: &ast::Pattern,
        value: &core::Expr,
        unique: usize,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<(String, HashMap<String, String>, HashMap<String, ir::Type>)> {
        let value_ty = self.expr_type(value, bindings)?;
        let value = self.emit_expr(value, bindings)?;
        let matched =
            self.match_case_pattern(pattern, &value, &value_ty, unique, bindings, binding_types)?;
        Some((matched.condition, matched.bindings, matched.binding_types))
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_if_statement_after_else(
        &self,
        out: &mut String,
        statement: &core::IfStmt,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
        branches_return: bool,
    ) -> Option<()> {
        let mut nested = String::new();
        self.emit_if_statement(
            &mut nested,
            statement,
            indent,
            bindings,
            binding_types,
            used_locals,
            loop_depth,
            branches_return,
        )?;
        out.push_str(nested.trim_start());
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_loop_statement(
        &self,
        out: &mut String,
        statement: &core::LoopStmt,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<()> {
        let (condition, mut body_bindings, mut body_types) =
            self.emit_condition_clauses(Some(&statement.condition), &[], bindings, binding_types)?;
        out.push_str(indent);
        out.push_str("while (");
        // Lume permits zero-iteration loops; Java rejects a constant-false body.
        if matches!(statement.condition, core::Expr::Bool { value: false, .. }) {
            out.push_str("Boolean.FALSE");
        } else {
            out.push_str(&condition);
        }
        out.push_str(") {\n");
        self.emit_statement_block(
            out,
            &statement.body,
            &format!("{indent}    "),
            &mut body_bindings,
            &mut body_types,
            used_locals,
            false,
            loop_depth + 1,
        )?;
        out.push_str(indent);
        out.push_str("}\n");
        Some(())
    }

    fn emit_condition_clauses(
        &self,
        legacy_condition: Option<&core::Expr>,
        clauses: &[core::IfConditionClause],
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<(String, HashMap<String, String>, HashMap<String, ir::Type>)> {
        if let Some(condition) = legacy_condition {
            if !clauses.is_empty() {
                return None;
            }
            let emitted = self.emit_expr(condition, bindings)?;
            let mut next_bindings = bindings.clone();
            let mut next_types = binding_types.clone();
            self.apply_positive_condition_narrowing(
                condition,
                &mut next_bindings,
                &mut next_types,
            )?;
            return Some((emitted, next_bindings, next_types));
        }

        let mut conditions = Vec::new();
        let mut clause_bindings = bindings.clone();
        let mut clause_types = binding_types.clone();
        for (index, clause) in clauses.iter().enumerate() {
            match clause {
                core::IfConditionClause::Expr(condition) => {
                    conditions.push(self.emit_expr(condition, &clause_bindings)?);
                    self.apply_positive_condition_narrowing(
                        condition,
                        &mut clause_bindings,
                        &mut clause_types,
                    )?;
                }
                core::IfConditionClause::Let(clause) => {
                    let value_ty = match self.expr_type_with_binding_types(
                        &clause.value,
                        &clause_bindings,
                        &clause_types,
                    ) {
                        Some(value_ty) => value_ty,
                        None => {
                            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                                eprintln!(
                                    "readable java cannot determine refutable condition value type in '{}': span={:?}",
                                    self.function.name,
                                    clause.value.span()
                                );
                            }
                            return None;
                        }
                    };
                    let value = match self.emit_expr(&clause.value, &clause_bindings) {
                        Some(value) => value,
                        None => {
                            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                                eprintln!(
                                    "readable java cannot emit refutable condition value in '{}'",
                                    self.function.name
                                );
                            }
                            return None;
                        }
                    };
                    let matched = match self.match_case_pattern(
                        &clause.pattern,
                        &value,
                        &value_ty,
                        clause.span.start + index,
                        &clause_bindings,
                        &clause_types,
                    ) {
                        Some(matched) => matched,
                        None => {
                            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                                eprintln!(
                                    "readable java cannot emit refutable condition pattern in '{}': pattern={:?}, value_type={value_ty:?}",
                                    self.function.name, clause.pattern
                                );
                            }
                            return None;
                        }
                    };
                    conditions.push(matched.condition);
                    clause_bindings = matched.bindings;
                    clause_types = matched.binding_types;
                }
            }
        }
        if conditions.is_empty() {
            return None;
        }
        Some((conditions.join(" && "), clause_bindings, clause_types))
    }

    fn apply_positive_condition_narrowing(
        &self,
        condition: &core::Expr,
        bindings: &mut HashMap<String, String>,
        binding_types: &mut HashMap<String, ir::Type>,
    ) -> Option<()> {
        let core::Expr::Is { left, target, .. } = condition else {
            return Some(());
        };
        let core::Expr::Identifier { name, .. } = left.as_ref() else {
            return Some(());
        };
        let mut target_ty = type_ref_to_ir(target);
        if matches!(target_ty, ir::Type::Unknown | ir::Type::Never)
            || is_named_builtin(&target_ty, "Any")
        {
            return Some(());
        }
        let source_ty = self.expr_type_with_binding_types(left, bindings, binding_types)?;
        // `value is Alternative` narrows to that alternative of the union.
        if let ir::Type::Named { name, args } = &target_ty
            && args.is_empty()
            && let Some((owner, enum_case)) =
                self.declared_enum_case_for_pattern(std::slice::from_ref(name), &source_ty)
        {
            let args = match &source_ty {
                ir::Type::Named { name, args } if *name == owner.name => args.clone(),
                _ => vec![ir::Type::Unknown; owner.type_params.len()],
            };
            target_ty = ir::Type::Named {
                name: format!("{}::{}", owner.name, enum_case.name),
                args,
            };
        }
        let source = self.emit_expr(left, bindings)?;
        let tested = self.pattern_test_value(&source, &source_ty, &target_ty);
        bindings.insert(
            name.clone(),
            format!("(({}) {tested})", self.names.value_type(&target_ty)),
        );
        binding_types.insert(name.clone(), target_ty);
        Some(())
    }

    fn emit_assignment_target(
        &self,
        target: &core::Expr,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        match target {
            core::Expr::Identifier { name, .. } => bindings
                .get(name)
                .cloned()
                .or_else(|| self.param_reference(name))
                .or_else(|| self.implicit_field_reference(name)),
            core::Expr::Member { receiver, name, .. } if matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "this") => {
                Some(format!("this.{}", java_member_name(name)))
            }
            core::Expr::Member { receiver, name, .. } => Some(format!(
                "{}.{}",
                self.emit_expr(receiver, bindings)?,
                java_member_name(name)
            )),
            _ => None,
        }
    }

    fn assignment_target_type(
        &self,
        target: &core::Expr,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<ir::Type> {
        match target {
            core::Expr::Identifier { name, .. } => binding_types
                .get(name)
                .cloned()
                .or_else(|| self.expr_type(target, bindings)),
            core::Expr::Member { receiver, name, .. }
                if matches!(
                    receiver.as_ref(),
                    core::Expr::Identifier { name, .. } if name == "this"
                ) =>
            {
                self.owner.and_then(|owner| {
                    owner
                        .fields
                        .iter()
                        .find(|field| field.name == *name)
                        .map(|field| field.ty.clone())
                })
            }
            _ => self.expr_type(target, bindings),
        }
    }

    fn source_binding_local(
        &self,
        name: &str,
        used_locals: &HashSet<ir::LocalId>,
    ) -> Option<&'a ir::Local> {
        self.function.locals.iter().find(|local| {
            local.name == name
                && local.kind == ir::LocalKind::Binding
                && !used_locals.contains(&local.id)
        })
    }

    fn discard_emitted_value(&self, out: &mut String, value: &str, indent: &str, source_id: usize) {
        let ignored = self.synthetic_name("unitResult", "ignored", source_id);
        out.push_str(&format!("{indent}Object {ignored} = {value};\n"));
    }

    fn emit_effect_statement(
        &self,
        out: &mut String,
        expr: &core::Expr,
        indent: &str,
        bindings: &HashMap<String, String>,
    ) -> Option<()> {
        match expr {
            expr if is_unit_literal(expr) => {}
            core::Expr::Block { body, .. } => {
                let [core::Stmt::Expr(statement)] = body.statements.as_slice() else {
                    return None;
                };
                return self.emit_effect_statement(out, &statement.expr, indent, bindings);
            }
            core::Expr::Call {
                callee,
                args,
                span,
                style,
            } if !matches!(callee.as_ref(), core::Expr::Identifier { name, .. } if name == "Any") =>
            {
                let call = self.emit_call(callee, args, *span, *style, bindings)?;
                out.push_str(&format!("{indent}{call};\n"));
            }
            _ => self.discard_emitted_value(
                out,
                &self.emit_expr(expr, bindings)?,
                indent,
                expr.span().start,
            ),
        }
        Some(())
    }

    fn emit_returning_expr(
        &self,
        out: &mut String,
        expr: &core::Expr,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<()> {
        if collecting_value(expr) {
            return self.emit_explicit_return(
                out,
                Some(expr),
                indent,
                bindings,
                binding_types,
                &mut HashSet::new(),
                0,
            );
        }
        if self.lambda_returns_unit() {
            self.emit_effect_statement(out, expr, indent, bindings)?;
            out.push_str(indent);
            out.push_str("return lume.core.LumeUnit.INSTANCE;\n");
            return Some(());
        }
        match expr {
            core::Expr::If {
                condition_clauses,
                then_block,
                else_branch,
                ..
            } => self.emit_if_return(
                out,
                condition_clauses,
                then_block,
                else_branch,
                indent,
                bindings,
                binding_types,
            ),
            core::Expr::Match { value, cases, span } => {
                self.emit_match_return(out, value, cases, *span, indent, bindings, binding_types)
            }
            _ => {
                if is_java_void_type(&self.function.return_ty) {
                    return self.emit_effect_statement(out, expr, indent, bindings);
                }
                out.push_str(indent);
                let source_ty = self
                    .expr_type(expr, bindings)
                    .or_else(|| self.pattern_binding_expr_type(expr, binding_types));
                let mut emitted =
                    self.emit_expr_against(expr, bindings, &self.function.return_ty)?;
                if let Some(source_ty) = source_ty
                    && source_ty != self.function.return_ty
                    && self.generic_types_are_equal(&source_ty, &self.function.return_ty)
                {
                    emitted = format!(
                        "(({}) ((Object) {}))",
                        self.names.value_type(&self.function.return_ty),
                        emitted
                    );
                }
                out.push_str("return ");
                out.push_str(&emitted);
                out.push_str(";\n");
                Some(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_explicit_return(
        &self,
        out: &mut String,
        value: Option<&core::Expr>,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
        used_locals: &mut HashSet<ir::LocalId>,
        loop_depth: usize,
    ) -> Option<()> {
        if self.lambda_returns_unit()
            && let Some(value) = value
            && !collecting_value(value)
        {
            return self.emit_returning_expr(out, value, indent, bindings, binding_types);
        }
        if is_java_void_type(&self.function.return_ty) {
            if let Some(value) = value {
                if collecting_value(value) {
                    let emitted = self.emit_statement_value(
                        out,
                        value,
                        None,
                        indent,
                        bindings,
                        binding_types,
                        used_locals,
                        loop_depth,
                    )?;
                    self.discard_emitted_value(out, &emitted, indent, value.span().start);
                } else {
                    self.emit_effect_statement(out, value, indent, bindings)?;
                }
            }
            let unit = if self.lambda_returns_unit() {
                " lume.core.LumeUnit.INSTANCE"
            } else {
                ""
            };
            out.push_str(&format!("{indent}return{unit};\n"));
        } else if let Some(value) = value {
            let emitted = self.emit_statement_value(
                out,
                value,
                Some(&self.function.return_ty),
                indent,
                bindings,
                binding_types,
                used_locals,
                loop_depth,
            )?;
            out.push_str(&format!("{indent}return {emitted};\n"));
        } else {
            out.push_str(&format!("{indent}return;\n"));
        }
        Some(())
    }

    fn emit_if_return(
        &self,
        out: &mut String,
        condition_clauses: &[core::IfConditionClause],
        then_block: &core::Block,
        else_branch: &core::ElseExprBranch,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<()> {
        let (condition, then_bindings, then_types) =
            self.emit_condition_clauses(None, condition_clauses, bindings, binding_types)?;

        out.push_str(indent);
        out.push_str("if (");
        out.push_str(&condition);
        out.push_str(") {\n");
        self.emit_simple_returning_block(
            out,
            then_block,
            &format!("{indent}    "),
            &then_bindings,
            &then_types,
        )?;
        out.push_str(indent);
        out.push_str("} else {\n");
        match else_branch {
            core::ElseExprBranch::If(expr) => self.emit_returning_expr(
                out,
                expr,
                &format!("{indent}    "),
                bindings,
                binding_types,
            )?,
            core::ElseExprBranch::Block(block) => self.emit_simple_returning_block(
                out,
                block,
                &format!("{indent}    "),
                bindings,
                binding_types,
            )?,
        }
        out.push_str(indent);
        out.push_str("}\n");
        Some(())
    }

    fn emit_simple_returning_block(
        &self,
        out: &mut String,
        block: &core::Block,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<()> {
        let [statement] = block.statements.as_slice() else {
            return None;
        };
        match statement {
            core::Stmt::Expr(statement) => {
                self.emit_returning_expr(out, &statement.expr, indent, bindings, binding_types)
            }
            core::Stmt::Return(statement) => self.emit_explicit_return(
                out,
                statement.value.as_ref(),
                indent,
                bindings,
                binding_types,
                &mut HashSet::new(),
                0,
            ),
            _ => None,
        }
    }

    fn emit_match_return(
        &self,
        out: &mut String,
        value: &core::Expr,
        cases: &[core::MatchCase],
        span: crate::source::Span,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<()> {
        let value_ty = self.expr_type(value, bindings).or_else(|| {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!(
                    "readable java cannot infer returning match value type in '{}': {value:?}",
                    self.function.name
                );
            }
            None
        })?;
        let value = self.emit_expr(value, bindings).or_else(|| {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!(
                    "readable java cannot emit returning match value in '{}': {value:?}",
                    self.function.name
                );
            }
            None
        })?;
        let match_local = self.synthetic_name("match", "match", span.start);
        out.push_str(indent);
        out.push_str(&self.names.value_type(&value_ty));
        out.push(' ');
        out.push_str(&match_local);
        out.push_str(" = ");
        out.push_str(&value);
        out.push_str(";\n");
        if let Some(switch_cases) = self.java_switch_cases(
            cases,
            &match_local,
            &value_ty,
            span.start,
            bindings,
            binding_types,
        ) {
            let has_fallback = switch_cases
                .iter()
                .any(|case| case.label == "default" || case.total);
            out.push_str(indent);
            out.push_str("switch (");
            out.push_str(&match_local);
            out.push_str(") {\n");
            for (switch_case, case) in switch_cases.iter().zip(cases) {
                out.push_str(indent);
                if switch_case.label == "default" {
                    out.push_str("    default");
                } else {
                    out.push_str("    case ");
                    out.push_str(&switch_case.label);
                }
                if let Some(guard) = &switch_case.guard {
                    out.push_str(" when ");
                    out.push_str(guard);
                }
                out.push_str(" -> {\n");
                self.emit_match_case_body(
                    out,
                    &case.body,
                    &format!("{indent}        "),
                    &switch_case.matched.bindings,
                    &switch_case.matched.binding_types,
                )?;
                out.push_str(indent);
                out.push_str("    }\n");
            }
            if !has_fallback {
                out.push_str(indent);
                out.push_str("    default -> throw new IllegalStateException(\"non-exhaustive Lume match\");\n");
            }
            out.push_str(indent);
            out.push_str("}\n");
            return Some(());
        }
        if cases.iter().any(|case| case.remaining_alternatives > 0) {
            return self.emit_match_return_with_alternatives(
                out,
                cases,
                &match_local,
                &value_ty,
                span,
                indent,
                bindings,
                binding_types,
            );
        }
        for (index, case) in cases.iter().enumerate() {
            let matched = self.match_case_pattern(
                &case.pattern,
                &match_local,
                &value_ty,
                span.start + index,
                bindings,
                binding_types,
            )
            .or_else(|| {
                if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                    eprintln!(
                        "readable java cannot emit returning match pattern in '{}': pattern={:?}, value_type={value_ty:?}",
                        self.function.name, case.pattern
                    );
                }
                None
            })?;
            let condition = match &case.guard {
                Some(guard) => format!(
                    "({}) && ({})",
                    matched.condition,
                    self.emit_expr(guard, &matched.bindings)?
                ),
                None => matched.condition.clone(),
            };
            out.push_str(indent);
            out.push_str("if (");
            out.push_str(&condition);
            out.push_str(") {\n");
            self.emit_match_case_body(
                out,
                &case.body,
                &format!("{indent}    "),
                &matched.bindings,
                &matched.binding_types,
            )
            .or_else(|| {
                if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                    eprintln!(
                        "readable java cannot emit returning match body in '{}': {:?}",
                        self.function.name, case.body
                    );
                }
                None
            })?;
            out.push_str(indent);
            out.push_str("}\n");
        }
        out.push_str(indent);
        out.push_str("throw new IllegalStateException(\"non-exhaustive Lume match\");\n");
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_match_return_with_alternatives(
        &self,
        out: &mut String,
        cases: &[core::MatchCase],
        match_local: &str,
        value_ty: &ir::Type,
        span: crate::source::Span,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<()> {
        let mut group_start = 0;
        while group_start < cases.len() {
            let group_end = match_case_group_end(cases, group_start);
            for (offset, case) in cases[group_start..group_end].iter().enumerate() {
                let index = group_start + offset;
                let matched = self.match_case_pattern(
                    &case.pattern,
                    match_local,
                    value_ty,
                    span.start + index,
                    bindings,
                    binding_types,
                )?;
                out.push_str(indent);
                if offset > 0 {
                    out.push_str("else ");
                }
                out.push_str("if (");
                out.push_str(&matched.condition);
                out.push_str(") {\n");
                let action_indent = format!("{indent}    ");
                let body_indent = if let Some(guard) = &case.guard {
                    out.push_str(&action_indent);
                    out.push_str("if (");
                    out.push_str(&self.emit_expr(guard, &matched.bindings)?);
                    out.push_str(") {\n");
                    format!("{action_indent}    ")
                } else {
                    action_indent.clone()
                };
                self.emit_match_case_body(
                    out,
                    &case.body,
                    &body_indent,
                    &matched.bindings,
                    &matched.binding_types,
                )?;
                if case.guard.is_some() {
                    out.push_str(&action_indent);
                    out.push_str("}\n");
                }
                out.push_str(indent);
                out.push_str("}\n");
            }
            group_start = group_end;
        }
        out.push_str(indent);
        out.push_str("throw new IllegalStateException(\"non-exhaustive Lume match\");\n");
        Some(())
    }

    fn emit_match_case_body(
        &self,
        out: &mut String,
        body: &core::MatchCaseBody,
        indent: &str,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<()> {
        match body {
            core::MatchCaseBody::Expr(expr) => {
                self.emit_returning_expr(out, expr, indent, bindings, binding_types)
            }
            core::MatchCaseBody::Block(_) => None,
        }
    }

    fn match_case_pattern(
        &self,
        pattern: &ast::Pattern,
        value: &str,
        value_ty: &ir::Type,
        index: usize,
        parent_bindings: &HashMap<String, String>,
        parent_binding_types: &HashMap<String, ir::Type>,
    ) -> Option<MatchedCase> {
        match pattern {
            ast::Pattern::Wildcard { .. } => Some(MatchedCase {
                condition: "true".to_string(),
                bindings: parent_bindings.clone(),
                binding_types: parent_binding_types.clone(),
            }),
            ast::Pattern::Alias { inner, name, .. } => {
                let mut matched = self.match_case_pattern(
                    inner,
                    value,
                    value_ty,
                    index,
                    parent_bindings,
                    parent_binding_types,
                )?;
                if name != "_" {
                    let (alias_value, alias_ty) = self.pattern_alias_value(inner, value, value_ty);
                    matched.bindings.insert(name.clone(), alias_value);
                    matched.binding_types.insert(name.clone(), alias_ty);
                }
                Some(matched)
            }
            ast::Pattern::Extract { inner, .. } => {
                let inner_ty = lifted_success_type(value_ty)?;
                let (case_type, accessor) = match value_ty {
                    ir::Type::Named { name, .. } if name == "Option" => {
                        ("lume.core.Option.Some<?>".to_string(), "value")
                    }
                    ir::Type::Named { name, .. } if name == "Result" => {
                        ("lume.core.Result.Ok<?, ?>".to_string(), "value")
                    }
                    ir::Type::Named { name, .. } if name == "Either" => {
                        ("lume.core.Either.Right<?, ?>".to_string(), "value")
                    }
                    _ => return None,
                };
                let extracted_local = self.synthetic_name("extract", "extract", index);
                let extracted = format!(
                    "(({}) {extracted_local}.{accessor}())",
                    self.names.value_type(&inner_ty),
                );
                let mut matched = self.match_case_pattern(
                    inner,
                    &extracted,
                    &inner_ty,
                    index,
                    parent_bindings,
                    parent_binding_types,
                )?;
                matched.condition = format!(
                    "{value} instanceof {case_type} {extracted_local} && ({})",
                    matched.condition
                );
                Some(matched)
            }
            ast::Pattern::Literal { value: literal, .. } => Some(MatchedCase {
                condition: format!(
                    "java.util.Objects.equals({value}, {})",
                    emit_pattern_literal(literal)?
                ),
                bindings: parent_bindings.clone(),
                binding_types: parent_binding_types.clone(),
            }),
            ast::Pattern::Type { name, target, .. } => {
                let target = type_ref_to_ir(target);
                let java_type = self.names.value_type(&target);
                let raw_java_type = java_type.split('<').next().unwrap_or(&java_type);
                let tested_value = self.pattern_test_value(value, value_ty, &target);
                let mut bindings = parent_bindings.clone();
                let mut binding_types = parent_binding_types.clone();
                if let Some(name) = name.as_ref().filter(|name| name.as_str() != "_") {
                    let binding = if target == *value_ty {
                        value.to_string()
                    } else {
                        format!("(({java_type}) {tested_value})")
                    };
                    bindings.insert(name.clone(), binding);
                    binding_types.insert(name.clone(), target.clone());
                }
                Some(MatchedCase {
                    condition: if target == *value_ty {
                        "true".to_string()
                    } else {
                        format!("{tested_value} instanceof {raw_java_type}")
                    },
                    bindings,
                    binding_types,
                })
            }
            // `{ a, b as c }` over an anonymous shape: a LumeShape at runtime,
            // read field by field, each nested pattern matched in turn.
            ast::Pattern::Record { path, fields, .. }
                if path.is_empty() && matches!(value_ty, ir::Type::Record(_)) =>
            {
                let ir::Type::Record(shape_fields) = value_ty else {
                    return None;
                };
                let mut matched = MatchedCase {
                    condition: "true".to_string(),
                    bindings: parent_bindings.clone(),
                    binding_types: parent_binding_types.clone(),
                };
                for (field_index, field) in fields.iter().enumerate() {
                    let shape_field = shape_fields
                        .iter()
                        .find(|candidate| candidate.name == field.name)?;
                    let access = format!(
                        "(({}) ((lume.core.LumeShape) {value}).get({}))",
                        self.names.value_type(&shape_field.ty),
                        java_string_literal(&shape_field.name)
                    );
                    let nested = self.match_case_pattern(
                        &field.pattern,
                        &access,
                        &shape_field.ty,
                        index + field_index + 1,
                        &matched.bindings,
                        &matched.binding_types,
                    )?;
                    if nested.condition != "true" {
                        matched.condition = if matched.condition == "true" {
                            nested.condition
                        } else {
                            format!("({}) && ({})", matched.condition, nested.condition)
                        };
                    }
                    matched.bindings = nested.bindings;
                    matched.binding_types = nested.binding_types;
                }
                Some(matched)
            }
            ast::Pattern::Record { path, fields, .. } => {
                let case_name = path.last().map(String::as_str).or_else(|| match value_ty {
                    ir::Type::Named { name, .. } => Some(name.as_str()),
                    _ => None,
                })?;
                if let Some((owner, enum_case)) =
                    self.declared_enum_case_for_pattern(path, value_ty)
                {
                    self.enum_record_case_match(
                        owner,
                        enum_case,
                        fields,
                        value,
                        index,
                        parent_bindings,
                        parent_binding_types,
                    )
                } else if core_enum_case_owner(case_name).is_some() {
                    self.core_enum_record_case_match(
                        case_name,
                        fields,
                        value,
                        value_ty,
                        index,
                        parent_bindings,
                        parent_binding_types,
                    )
                } else {
                    self.declared_record_pattern_match(
                        case_name,
                        fields,
                        value,
                        value_ty,
                        index,
                        parent_bindings,
                        parent_binding_types,
                    )
                }
            }
            ast::Pattern::Constructor { path, args, .. } => {
                let case_name = path.last()?;
                if let Some((owner, enum_case)) =
                    self.declared_enum_case_for_pattern(path, value_ty)
                {
                    self.enum_case_match(
                        owner,
                        enum_case,
                        args,
                        value,
                        index,
                        parent_bindings,
                        parent_binding_types,
                    )
                } else if core_enum_case_owner(case_name).is_some() {
                    self.core_enum_case_match(
                        case_name,
                        args,
                        value,
                        value_ty,
                        index,
                        parent_bindings,
                        parent_binding_types,
                    )
                } else if args.is_empty()
                    && self
                        .bundle
                        .ir
                        .types
                        .iter()
                        .any(|ty| ty.name == *case_name && ty.kind == TypeKind::Object)
                {
                    Some(MatchedCase {
                        condition: format!(
                            "{value} instanceof {}",
                            self.names.named_type(case_name)
                        ),
                        bindings: parent_bindings.clone(),
                        binding_types: parent_binding_types.clone(),
                    })
                } else {
                    None
                }
            }
            ast::Pattern::Binding { name, .. }
                if self
                    .declared_enum_case_for_pattern(std::slice::from_ref(name), value_ty)
                    .is_some() =>
            {
                let (owner, enum_case) =
                    self.declared_enum_case_for_pattern(std::slice::from_ref(name), value_ty)?;
                self.enum_case_match(
                    owner,
                    enum_case,
                    &[],
                    value,
                    index,
                    parent_bindings,
                    parent_binding_types,
                )
            }
            ast::Pattern::Binding { name, .. } if core_enum_case_owner(name).is_some() => self
                .core_enum_case_match(
                    name,
                    &[],
                    value,
                    value_ty,
                    index,
                    parent_bindings,
                    parent_binding_types,
                ),
            ast::Pattern::Binding { name, .. }
                if self
                    .bundle
                    .ir
                    .types
                    .iter()
                    .any(|ty| ty.name == *name && ty.kind == TypeKind::Object) =>
            {
                Some(MatchedCase {
                    condition: format!("{value} instanceof {}", self.names.named_type(name)),
                    bindings: parent_bindings.clone(),
                    binding_types: parent_binding_types.clone(),
                })
            }
            ast::Pattern::Binding { name, .. } => {
                let mut bindings = parent_bindings.clone();
                let mut binding_types = parent_binding_types.clone();
                bindings.insert(name.clone(), value.to_string());
                binding_types.insert(name.clone(), value_ty.clone());
                Some(MatchedCase {
                    condition: "true".to_string(),
                    bindings,
                    binding_types,
                })
            }
            ast::Pattern::Tuple { elements, .. } => {
                let fields = self.positional_pattern_fields(&format!("({value})"), value_ty)?;
                if elements.len() != fields.len() {
                    return None;
                }
                let mut matched = MatchedCase {
                    condition: "true".to_string(),
                    bindings: parent_bindings.clone(),
                    binding_types: parent_binding_types.clone(),
                };
                for (field_index, (element, (item_ty, access))) in
                    elements.iter().zip(fields).enumerate()
                {
                    let nested = self.match_case_pattern(
                        element,
                        &access,
                        &item_ty,
                        index + field_index + 1,
                        &matched.bindings,
                        &matched.binding_types,
                    )?;
                    if nested.condition != "true" {
                        matched.condition = if matched.condition == "true" {
                            nested.condition
                        } else {
                            format!("({}) && ({})", matched.condition, nested.condition)
                        };
                    }
                    matched.bindings = nested.bindings;
                    matched.binding_types = nested.binding_types;
                }
                Some(matched)
            }
            ast::Pattern::List { elements, rest, .. } => self.list_pattern_match(
                elements,
                rest.as_ref(),
                value,
                value_ty,
                index,
                parent_bindings,
                parent_binding_types,
            ),
        }
    }

    /// The fields a positional pattern such as `(a, b)` reads from `value`, in
    /// declaration order: each visible field's type and the Java expression that
    /// reads it. Mirrors positional construction with `Type(a, b)`.
    fn positional_pattern_fields(
        &self,
        value: &str,
        value_ty: &ir::Type,
    ) -> Option<Vec<(ir::Type, String)>> {
        match value_ty {
            ir::Type::Record(fields) => Some(
                fields
                    .iter()
                    .map(|field| {
                        let access = format!(
                            "(({}) ((lume.core.LumeShape) {value}).get({}))",
                            self.names.value_type(&field.ty),
                            java_string_literal(&field.name)
                        );
                        (field.ty.clone(), access)
                    })
                    .collect(),
            ),
            ir::Type::Named { name, args } => {
                let Some(ty) = self.bundle.ir.types.iter().find(|ty| ty.name == *name) else {
                    return self.ambient_positional_pattern_fields(value, name, args);
                };
                if ty.kind != TypeKind::Record && ty.kind != TypeKind::Class {
                    return None;
                }
                let subst = ty
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect::<HashMap<_, _>>();
                let members = if ty.unpack.is_empty() {
                    ty.fields
                        .iter()
                        .filter(|field| field.visibility == Visibility::Default)
                        .map(|field| field.name.clone())
                        .collect::<Vec<_>>()
                } else {
                    ty.unpack.clone()
                };
                let support = JavaIrSupport::new(self.bundle, self.function, self.names);
                Some(
                    members
                        .iter()
                        .map(|member_name| {
                            let member = java_member_name(member_name);
                            match ty.fields.iter().find(|field| field.name == *member_name) {
                                Some(field) => {
                                    let access = if ty.kind == TypeKind::Record {
                                        format!("{value}.{member}()")
                                    } else {
                                        format!("{value}.{member}")
                                    };
                                    (substitute_java_emit_type(&field.ty, &subst), access)
                                }
                                // A getter listed by `unpack`.
                                None => {
                                    let return_ty = ty
                                        .methods
                                        .iter()
                                        .filter_map(|id| self.bundle.ir.function(*id))
                                        .find(|function| {
                                            function.name == *member_name && function.getter
                                        })
                                        .map(|function| {
                                            substitute_java_emit_type(&function.return_ty, &subst)
                                        })
                                        .or_else(|| {
                                            support.getter_return_type_for_receiver(
                                                value_ty,
                                                member_name,
                                            )
                                        })
                                        .unwrap_or(ir::Type::Unknown);
                                    (return_ty, format!("{value}.{member}()"))
                                }
                            }
                        })
                        .collect(),
                )
            }
            _ => None,
        }
    }

    /// Positional fields of a stdlib shape such as `Pair`, which has an
    /// ambient declaration but no entry in the bundle's types.
    fn ambient_positional_pattern_fields(
        &self,
        value: &str,
        name: &str,
        args: &[ir::Type],
    ) -> Option<Vec<(ir::Type, String)>> {
        let declaration = crate::stdlib::type_declaration(name, TypeKind::Record)?;
        let subst = declaration
            .type_params
            .iter()
            .map(|param| param.name.clone())
            .zip(args.iter().cloned())
            .collect::<HashMap<_, _>>();
        let fields = ambient_declaration_fields(declaration);
        let ordered = match &declaration.unpack {
            Some(unpack) => unpack
                .names
                .iter()
                .filter_map(|name| {
                    fields
                        .iter()
                        .find(|(field, _)| *field == name.name)
                        .cloned()
                })
                .collect(),
            None => fields,
        };
        Some(
            ordered
                .into_iter()
                .map(|(field_name, ty)| {
                    (
                        substitute_java_emit_type(&ty, &subst),
                        format!("{value}.{}()", java_member_name(&field_name)),
                    )
                })
                .collect(),
        )
    }

    fn declares_type(&self, name: &str) -> bool {
        self.bundle.ir.types.iter().any(|ty| ty.name == name)
    }

    /// Stdlib types whose Java representation exposes fields through record
    /// accessors, unless the program declares its own type with that name.
    fn is_ambient_accessor_backed_type(&self, name: &str) -> bool {
        is_core_accessor_backed_type(name) && !self.declares_type(name)
    }

    #[allow(clippy::too_many_arguments)]
    fn java_switch_cases(
        &self,
        cases: &[core::MatchCase],
        value: &str,
        value_ty: &ir::Type,
        source_id: usize,
        parent_bindings: &HashMap<String, String>,
        parent_binding_types: &HashMap<String, ir::Type>,
    ) -> Option<Vec<JavaSwitchCase>> {
        if cases.is_empty() || cases.iter().any(|case| case.remaining_alternatives > 0) {
            return None;
        }

        let mut emitted = Vec::with_capacity(cases.len());
        for (index, case) in cases.iter().enumerate() {
            let pattern_id = source_id + index;
            let matched = self.match_case_pattern(
                &case.pattern,
                value,
                value_ty,
                pattern_id,
                parent_bindings,
                parent_binding_types,
            )?;
            if matched.condition == "true" {
                if let Some(guard) = &case.guard {
                    emitted.push(JavaSwitchCase {
                        label: self.java_switch_value_pattern(value_ty, pattern_id),
                        guard: Some(self.emit_expr(guard, &matched.bindings)?),
                        total: false,
                        matched,
                    });
                    continue;
                }
                if index + 1 != cases.len() {
                    return None;
                }
                emitted.push(JavaSwitchCase {
                    label: "default".to_string(),
                    guard: None,
                    total: true,
                    matched,
                });
                continue;
            }

            let prefix = format!("{value} instanceof ");
            let (label, structural_guard) =
                if let Some(instance_pattern) = matched.condition.strip_prefix(&prefix) {
                    let (instance_pattern, guard) = instance_pattern
                        .split_once(" && ")
                        .map_or((instance_pattern, None), |(pattern, guard)| {
                            (pattern, Some(guard.to_string()))
                        });
                    let has_binding = instance_pattern
                        .rsplit_once(' ')
                        .is_some_and(|(_, binding)| binding.starts_with("__case"));
                    let label = if has_binding {
                        instance_pattern.to_string()
                    } else {
                        format!(
                            "{instance_pattern} {}",
                            self.synthetic_name("match", "case", pattern_id)
                        )
                    };
                    (label, guard)
                } else {
                    (
                        self.java_switch_value_pattern(value_ty, pattern_id),
                        Some(matched.condition.clone()),
                    )
                };
            let source_guard = match &case.guard {
                Some(guard) => Some(self.emit_expr(guard, &matched.bindings)?),
                None => None,
            };
            let guard = match (structural_guard, source_guard) {
                (Some(structural), Some(source)) => Some(format!("({structural}) && ({source})")),
                (Some(guard), None) | (None, Some(guard)) => Some(guard),
                (None, None) => None,
            };
            let total = guard.is_none() && self.java_switch_pattern_is_total(&label, value_ty);
            emitted.push(JavaSwitchCase {
                label,
                guard,
                total,
                matched,
            });
        }
        Some(emitted)
    }

    fn java_switch_value_pattern(&self, value_ty: &ir::Type, source_id: usize) -> String {
        let java_type = self.names.value_type(value_ty);
        let raw_type = java_type.split('<').next().unwrap_or(&java_type);
        format!(
            "{raw_type} {}",
            self.synthetic_name("match", "subject", source_id)
        )
    }

    fn java_switch_pattern_is_total(&self, label: &str, value_ty: &ir::Type) -> bool {
        let Some((pattern_type, _)) = label.rsplit_once(' ') else {
            return false;
        };
        let pattern_type = pattern_type.split('<').next().unwrap_or(pattern_type);
        let value_type = self.names.value_type(value_ty);
        let value_type = value_type.split('<').next().unwrap_or(&value_type);
        pattern_type == value_type
    }

    fn pattern_alias_value(
        &self,
        pattern: &ast::Pattern,
        value: &str,
        value_ty: &ir::Type,
    ) -> (String, ir::Type) {
        let declared_path = match pattern {
            ast::Pattern::Record { path, .. } | ast::Pattern::Constructor { path, .. } => {
                Some(path.as_slice())
            }
            ast::Pattern::Binding { name, .. } => Some(std::slice::from_ref(name)),
            _ => None,
        };
        if let Some(path) = declared_path
            && let Some((owner, enum_case)) = self.declared_enum_case_for_pattern(path, value_ty)
        {
            let case_type = format!(
                "{}.{}{}",
                self.names.named_type(&owner.name),
                java_type_name(&enum_case.name),
                java_wildcard_type_args(owner.type_params.len())
            );
            let args = match value_ty {
                ir::Type::Named { name, args } if name == &owner.name => args.clone(),
                _ => vec![ir::Type::Unknown; owner.type_params.len()],
            };
            return (
                format!("(({case_type}) {value})"),
                ir::Type::Named {
                    name: format!("{}::{}", owner.name, enum_case.name),
                    args,
                },
            );
        }

        let named_pattern = match pattern {
            ast::Pattern::Record { path, .. } | ast::Pattern::Constructor { path, .. } => {
                path.last().map(String::as_str)
            }
            ast::Pattern::Binding { name, .. }
                if core_enum_case_owner(name).is_some() || self.enum_case(name).is_some() =>
            {
                Some(name.as_str())
            }
            _ => None,
        };

        if let Some(case_name) = named_pattern
            && self.enum_case(case_name).is_some()
        {
            let case_type = format!(
                "{}{}",
                java_type_name(case_name),
                java_wildcard_type_args(
                    self.owner.map(|owner| owner.type_params.len()).unwrap_or(0)
                )
            );
            return (format!("(({case_type}) {value})"), value_ty.clone());
        }

        if let Some(case_name) = named_pattern
            && let Some(owner) = core_enum_case_owner(case_name)
        {
            let arity = core_enum_owner_type_arity(owner)
                .expect("every core enum case owner has a Java type arity");
            let args = match value_ty {
                ir::Type::Named { name, args } if name == owner => args.clone(),
                _ => vec![ir::Type::Unknown; arity],
            };
            let alias_ty = ir::Type::Named {
                name: format!("{owner}::{case_name}"),
                args,
            };
            let case_type = self.names.value_type(&alias_ty);
            return (format!("(({case_type}) {value})"), alias_ty);
        }

        if let Some(type_name) = named_pattern {
            if self.bundle.ir.types.iter().any(|ty| ty.name == type_name) {
                let java_type = self.names.named_type(type_name);
                return (
                    format!("(({java_type}) {value})"),
                    ir::Type::Named {
                        name: type_name.to_string(),
                        args: Vec::new(),
                    },
                );
            }
        }

        if let ast::Pattern::Type { target, .. } = pattern {
            let target = type_ref_to_ir(target);
            return (
                format!("(({}) {value})", self.names.value_type(&target)),
                target,
            );
        }

        (value.to_string(), value_ty.clone())
    }

    #[allow(clippy::too_many_arguments)]
    fn list_pattern_match(
        &self,
        elements: &[ast::Pattern],
        rest: Option<&ast::ListPatternRest>,
        value: &str,
        value_ty: &ir::Type,
        index: usize,
        parent_bindings: &HashMap<String, String>,
        parent_binding_types: &HashMap<String, ir::Type>,
    ) -> Option<MatchedCase> {
        let ir::Type::Named { name, args } = value_ty else {
            return None;
        };
        if !matches!(name.as_str(), "Vector" | "Array") || args.len() != 1 {
            return None;
        }
        let element_ty = &args[0];
        let comparison = if rest.is_some() { ">=" } else { "==" };
        let mut conditions = vec![format!(
            "lume.core.LumeRuntime.listLen({value}) {comparison} {}L",
            elements.len()
        )];
        let mut bindings = parent_bindings.clone();
        let mut binding_types = parent_binding_types.clone();
        for (offset, pattern) in elements.iter().enumerate() {
            let item = format!(
                "(({}) lume.core.LumeRuntime.listGet({value}, {offset}L))",
                self.names.value_type(element_ty)
            );
            let matched = self.match_case_pattern(
                pattern,
                &item,
                element_ty,
                index + offset + 1,
                &bindings,
                &binding_types,
            )?;
            if matched.condition != "true" {
                conditions.push(format!("({})", matched.condition));
            }
            bindings = matched.bindings;
            binding_types = matched.binding_types;
        }
        if let Some(rest) = rest
            && rest.name != "_"
        {
            bindings.insert(
                rest.name.clone(),
                format!(
                    "((lume.core.LumeVector<{}>) lume.core.LumeRuntime.listSlice({value}, {}L))",
                    self.names.value_type(element_ty),
                    elements.len()
                ),
            );
            binding_types.insert(
                rest.name.clone(),
                ir::Type::Named {
                    name: "Vector".to_string(),
                    args: vec![element_ty.clone()],
                },
            );
        }
        Some(MatchedCase {
            condition: conditions.join(" && "),
            bindings,
            binding_types,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn declared_record_pattern_match(
        &self,
        type_name: &str,
        fields: &[ast::RecordPatternField],
        value: &str,
        value_ty: &ir::Type,
        index: usize,
        parent_bindings: &HashMap<String, String>,
        parent_binding_types: &HashMap<String, ir::Type>,
    ) -> Option<MatchedCase> {
        let (kind, type_param_count, ty_fields) =
            match self.bundle.ir.types.iter().find(|ty| ty.name == type_name) {
                Some(ty) => {
                    if !matches!(
                        ty.kind,
                        TypeKind::Class | TypeKind::Record | TypeKind::Object | TypeKind::Enum
                    ) {
                        return None;
                    }
                    (
                        ty.kind,
                        ty.type_params.len(),
                        ty.fields
                            .iter()
                            .map(|field| (field.name.clone(), field.ty.clone()))
                            .collect::<Vec<_>>(),
                    )
                }
                // `{ left, right }` over a stdlib shape such as `Zipped`: a
                // generated `lume.core` record whose fields are accessors.
                None => {
                    let declaration = crate::stdlib::type_declaration(type_name, TypeKind::Record)?;
                    let subst = match value_ty {
                        ir::Type::Named { name, args } if name == type_name => declaration
                            .type_params
                            .iter()
                            .map(|param| param.name.clone())
                            .zip(args.iter().cloned())
                            .collect::<HashMap<_, _>>(),
                        _ => HashMap::new(),
                    };
                    (
                        TypeKind::Record,
                        declaration.type_params.len(),
                        ambient_declaration_fields(&declaration)
                            .into_iter()
                            .map(|(name, ty)| (name, substitute_java_emit_type(&ty, &subst)))
                            .collect(),
                    )
                }
            };
        let java_type = self.names.named_type(type_name);
        let target_ty = ir::Type::Named {
            name: type_name.to_string(),
            args: vec![ir::Type::Unknown; type_param_count],
        };
        let value = self.pattern_test_value(value, value_ty, &target_ty);
        let case_local = self.synthetic_name("match", "case", index);
        let needs_case_local = fields
            .iter()
            .any(|field| !matches!(field.pattern, ast::Pattern::Wildcard { .. }));
        let mut conditions = vec![if needs_case_local {
            format!("{value} instanceof {java_type} {case_local}")
        } else {
            format!("{value} instanceof {java_type}")
        }];
        let mut bindings = parent_bindings.clone();
        let mut binding_types = parent_binding_types.clone();
        for field_pattern in fields {
            let (field_name, field_ty) = ty_fields
                .iter()
                .find(|(name, _)| *name == field_pattern.name)?;
            let member = java_member_name(field_name);
            let access = match kind {
                TypeKind::Record => format!("{case_local}.{member}()"),
                TypeKind::Enum => format!(
                    "(({}) lume.core.LumeRuntime.patternField({}, {}))",
                    self.names.value_type(field_ty),
                    case_local,
                    java_string_literal(field_name)
                ),
                _ => format!("{case_local}.{member}"),
            };
            match &field_pattern.pattern {
                ast::Pattern::Wildcard { .. } => {}
                ast::Pattern::Binding { name, .. } => {
                    if name != "_" {
                        bindings.insert(name.clone(), access);
                        binding_types.insert(name.clone(), field_ty.clone());
                    }
                }
                ast::Pattern::Literal { value, .. } => conditions.push(format!(
                    "java.util.Objects.equals({access}, {})",
                    emit_pattern_literal(value)?
                )),
                pattern => {
                    let matched = self.match_case_pattern(
                        pattern,
                        &access,
                        field_ty,
                        index + conditions.len(),
                        &bindings,
                        &binding_types,
                    )?;
                    if matched.condition != "true" {
                        conditions.push(format!("({})", matched.condition));
                    }
                    bindings = matched.bindings;
                    binding_types = matched.binding_types;
                }
            }
        }
        Some(MatchedCase {
            condition: conditions.join(" && "),
            bindings,
            binding_types,
        })
    }

    fn pattern_test_value(&self, value: &str, source: &ir::Type, target: &ir::Type) -> String {
        if source != target && self.is_shape_type(source) && self.is_shape_type(target) {
            format!("((Object) {value})")
        } else {
            value.to_string()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn core_enum_record_case_match(
        &self,
        case_name: &str,
        fields: &[ast::RecordPatternField],
        value: &str,
        value_ty: &ir::Type,
        index: usize,
        parent_bindings: &HashMap<String, String>,
        parent_binding_types: &HashMap<String, ir::Type>,
    ) -> Option<MatchedCase> {
        let field_defs = core_enum_case_fields(case_name, value_ty)?;
        let patterns = fields
            .iter()
            .map(|field| {
                field_defs
                    .iter()
                    .find(|(name, _)| name == &field.name)
                    .map(|(_, ty)| (&field.pattern, field.name.as_str(), ty.clone()))
            })
            .collect::<Option<Vec<_>>>()?;
        self.core_enum_case_pattern_match(
            case_name,
            &patterns,
            value,
            index,
            parent_bindings,
            parent_binding_types,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn core_enum_case_match(
        &self,
        case_name: &str,
        args: &[ast::Pattern],
        value: &str,
        value_ty: &ir::Type,
        index: usize,
        parent_bindings: &HashMap<String, String>,
        parent_binding_types: &HashMap<String, ir::Type>,
    ) -> Option<MatchedCase> {
        let fields = core_enum_case_fields(case_name, value_ty)?;
        if fields.len() != args.len() {
            return None;
        }
        let patterns = args
            .iter()
            .zip(fields)
            .map(|(pattern, (name, ty))| (pattern, name, ty))
            .collect::<Vec<_>>();
        self.core_enum_case_pattern_match(
            case_name,
            &patterns,
            value,
            index,
            parent_bindings,
            parent_binding_types,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn core_enum_case_pattern_match(
        &self,
        case_name: &str,
        patterns: &[(&ast::Pattern, &str, ir::Type)],
        value: &str,
        index: usize,
        parent_bindings: &HashMap<String, String>,
        parent_binding_types: &HashMap<String, ir::Type>,
    ) -> Option<MatchedCase> {
        let owner = core_enum_case_owner(case_name)?;
        let case_local = self.synthetic_name("match", "case", index);
        let arity = core_enum_owner_type_arity(owner)?;
        let case_type = format!(
            "lume.core.{owner}.{}{}",
            java_type_name(case_name),
            java_wildcard_type_args(arity)
        );
        let needs_case_local = patterns
            .iter()
            .any(|(pattern, _, _)| !matches!(pattern, ast::Pattern::Wildcard { .. }));
        let condition = if needs_case_local {
            format!("{value} instanceof {case_type} {case_local}")
        } else {
            format!("{value} instanceof {case_type}")
        };
        let mut conditions = vec![condition];
        let mut bindings = parent_bindings.clone();
        let mut binding_types = parent_binding_types.clone();
        for (pattern, field_name, field_ty) in patterns {
            let access = format!(
                "(({}) {case_local}.{}())",
                self.names.value_type(field_ty),
                java_member_name(field_name)
            );
            match pattern {
                ast::Pattern::Wildcard { .. } => {}
                ast::Pattern::Binding { name, .. } => {
                    if name == "_" {
                        continue;
                    }
                    bindings.insert(name.clone(), access);
                    binding_types.insert(name.clone(), field_ty.clone());
                }
                ast::Pattern::Literal { value, .. } => conditions.push(format!(
                    "java.util.Objects.equals({access}, {})",
                    emit_pattern_literal(value)?
                )),
                pattern => {
                    let matched = self.match_case_pattern(
                        pattern,
                        &access,
                        field_ty,
                        index + conditions.len(),
                        &bindings,
                        &binding_types,
                    )?;
                    if matched.condition != "true" {
                        conditions.push(format!("({})", matched.condition));
                    }
                    bindings = matched.bindings;
                    binding_types = matched.binding_types;
                }
            }
        }
        Some(MatchedCase {
            condition: conditions.join(" && "),
            bindings,
            binding_types,
        })
    }

    fn enum_record_case_match(
        &self,
        owner: &ir::TypeDef,
        enum_case: &ir::EnumCase,
        fields: &[ast::RecordPatternField],
        value: &str,
        index: usize,
        parent_bindings: &HashMap<String, String>,
        parent_binding_types: &HashMap<String, ir::Type>,
    ) -> Option<MatchedCase> {
        let java_case = java_type_name(&enum_case.name);
        let case_local = self.synthetic_name("match", "case", index);
        let owner_prefix = if self.owner.is_some_and(|current| current.name == owner.name) {
            String::new()
        } else {
            format!("{}.", self.names.named_type(&owner.name))
        };
        let case_type = format!(
            "{owner_prefix}{java_case}{}",
            java_wildcard_type_args(owner.type_params.len())
        );
        let needs_case_local = fields
            .iter()
            .any(|field| matches!(field.pattern, ast::Pattern::Binding { .. }));
        let condition = if needs_case_local {
            format!("{value} instanceof {case_type} {case_local}")
        } else {
            format!("{value} instanceof {case_type}")
        };
        let mut bindings = parent_bindings.clone();
        let mut binding_types = parent_binding_types.clone();
        for field_pattern in fields {
            let field = enum_case
                .fields
                .iter()
                .find(|field| field.name == field_pattern.name)?;
            match &field_pattern.pattern {
                ast::Pattern::Wildcard { .. } => {}
                ast::Pattern::Binding { name, .. } => {
                    if name == "_" {
                        continue;
                    }
                    bindings.insert(
                        name.clone(),
                        format!(
                            "(({}) {}.{}())",
                            self.names.value_type(&field.ty),
                            case_local,
                            java_member_name(&field.name)
                        ),
                    );
                    binding_types.insert(name.clone(), field.ty.clone());
                }
                _ => return None,
            }
        }

        Some(MatchedCase {
            condition,
            bindings,
            binding_types,
        })
    }

    fn enum_case_match(
        &self,
        owner: &ir::TypeDef,
        enum_case: &ir::EnumCase,
        args: &[ast::Pattern],
        value: &str,
        index: usize,
        parent_bindings: &HashMap<String, String>,
        parent_binding_types: &HashMap<String, ir::Type>,
    ) -> Option<MatchedCase> {
        if enum_case.fields.len() != args.len() {
            return None;
        }

        let java_case = java_type_name(&enum_case.name);
        let case_local = self.synthetic_name("match", "case", index);
        let owner_prefix = if self.owner.is_some_and(|current| current.name == owner.name) {
            String::new()
        } else {
            format!("{}.", self.names.named_type(&owner.name))
        };
        let case_type = format!(
            "{owner_prefix}{java_case}{}",
            java_wildcard_type_args(owner.type_params.len())
        );
        let needs_case_local = args
            .iter()
            .any(|arg| matches!(arg, ast::Pattern::Binding { .. }));
        let condition = if needs_case_local {
            format!("{value} instanceof {case_type} {case_local}")
        } else {
            format!("{value} instanceof {case_type}")
        };
        let mut bindings = parent_bindings.clone();
        let mut binding_types = parent_binding_types.clone();
        for (arg, field) in args.iter().zip(&enum_case.fields) {
            match arg {
                ast::Pattern::Wildcard { .. } => {}
                ast::Pattern::Binding { name, .. } => {
                    bindings.insert(
                        name.clone(),
                        format!(
                            "(({}) {}.{}())",
                            self.names.value_type(&field.ty),
                            case_local,
                            java_member_name(&field.name)
                        ),
                    );
                    binding_types.insert(name.clone(), field.ty.clone());
                }
                ast::Pattern::List { .. } => return None,
                _ => return None,
            }
        }

        Some(MatchedCase {
            condition,
            bindings,
            binding_types,
        })
    }

    fn declared_enum_case_for_pattern<'b>(
        &'b self,
        path: &[String],
        value_ty: &ir::Type,
    ) -> Option<(&'b ir::TypeDef, &'b ir::EnumCase)> {
        let case_name = path.last()?;
        let owner_name = if path.len() > 1 {
            path.get(path.len() - 2).map(String::as_str)
        } else if let ir::Type::Named { name, .. } = value_ty {
            Some(name.as_str())
        } else {
            self.owner.map(|owner| owner.name.as_str())
        }?;
        let owner = self
            .bundle
            .ir
            .types
            .iter()
            .find(|ty| ty.name == owner_name)?;
        let enum_case = owner
            .enum_cases
            .iter()
            .find(|enum_case| enum_case.name == *case_name)?;
        Some((owner, enum_case))
    }

    fn enum_case(&self, name: &str) -> Option<&'a ir::EnumCase> {
        self.owner?.enum_cases.iter().find(|case| case.name == name)
    }

    fn emit_expr(&self, expr: &core::Expr, bindings: &HashMap<String, String>) -> Option<String> {
        if let Some(limit) = java_numeric_limit(expr) {
            return Some(limit.to_string());
        }
        match expr {
            core::Expr::Identifier { name, .. } if name == "this" => Some("this".to_string()),
            core::Expr::Identifier { name, .. } if self.enum_case(name).is_some() => {
                if self.enum_case(name)?.kind == TypeKind::Object {
                    Some(format!("{}.instance()", java_type_name(name)))
                } else {
                    Some(format!("new {}<>()", java_type_name(name)))
                }
            }
            core::Expr::Identifier { name, .. } if core_enum_case_owner(name).is_some() => {
                self.emit_core_enum_case(name, &[])
            }
            core::Expr::Identifier { name, .. }
                if self
                    .bundle
                    .ir
                    .types
                    .iter()
                    .filter(|owner| {
                        owner
                            .enum_cases
                            .iter()
                            .any(|case| case.name == *name && case.kind == TypeKind::Object)
                    })
                    .count()
                    == 1 =>
            {
                let owner = self.bundle.ir.types.iter().find(|owner| {
                    owner
                        .enum_cases
                        .iter()
                        .any(|case| case.name == *name && case.kind == TypeKind::Object)
                })?;
                JavaIrSupport::new(self.bundle, self.function, self.names)
                    .emit_enum_case_call(&owner.name, name, &[])
            }
            core::Expr::Identifier { name, .. }
                if self
                    .bundle
                    .ir
                    .types
                    .iter()
                    .any(|ty| ty.name == *name && ty.kind == TypeKind::Object) =>
            {
                Some(format!("{}.INSTANCE", self.names.named_type(name)))
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(receiver.as_ref(), core::Expr::Identifier { name: owner, .. } if owner == "Rounding")
                    && crate::decimal::is_rounding_name(name) => self.emit_core_enum_case(name, &[]),
            core::Expr::Member { receiver, name, .. }
                if matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "SeekFrom")
                    && matches!(name.as_str(), "Start" | "Current" | "End") =>
            {
                Some(format!("lume.core.SeekFrom.{}.INSTANCE", java_type_name(name)))
            }
            core::Expr::Member { .. }
                if source_member_segments(expr).is_some_and(|segments| {
                    let name = segments.join(".");
                    self.bundle
                        .ir
                        .types
                        .iter()
                        .any(|ty| ty.name == name && ty.kind == TypeKind::Object)
                }) =>
            {
                let name = source_member_segments(expr)?.join(".");
                Some(format!("{}.INSTANCE", self.names.named_type(&name)))
            }
            core::Expr::Identifier { name, .. } => bindings
                .get(name)
                .cloned()
                .or_else(|| self.param_reference(name))
                .or_else(|| self.implicit_field_reference(name))
                .or_else(|| self.implicit_getter_reference(name))
                .or_else(|| {
                    if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        let mut visible = bindings.keys().cloned().collect::<Vec<_>>();
                        visible.sort();
                        eprintln!(
                            "readable java cannot resolve identifier '{name}' in '{}'; bindings={visible:?}, params={:?}",
                            self.function.name,
                            self.function
                                .params
                                .iter()
                                .filter_map(|id| self.function.locals.get(id.0))
                                .map(|local| local.name.as_str())
                                .collect::<Vec<_>>()
                        );
                    }
                    None
                }),
            core::Expr::Member {
                receiver, name, ..
            } if matches!(
                receiver.as_ref(),
                core::Expr::Identifier { name: owner, .. }
                    if self.bundle.ir.types.iter().any(|ty| {
                        ty.name == *owner && ty.enum_cases.iter().any(|case| case.name == *name)
                    })
            ) => {
                let core::Expr::Identifier { name: owner, .. } = receiver.as_ref() else {
                    unreachable!();
                };
                let case = self
                    .bundle
                    .ir
                    .types
                    .iter()
                    .find(|ty| ty.name == *owner)?
                    .enum_cases
                    .iter()
                    .find(|case| case.name == *name)?;
                if !case.fields.is_empty() {
                    return None;
                }
                if case.kind == TypeKind::Object {
                    Some(format!(
                        "{}.{}.instance()",
                        self.names.named_type(owner),
                        java_type_name(name)
                    ))
                } else {
                    let generic = self
                        .bundle
                        .ir
                        .types
                        .iter()
                        .find(|ty| ty.name == *owner)
                        .is_some_and(|ty| !ty.type_params.is_empty())
                        .then_some("<>")
                        .unwrap_or("");
                    Some(format!(
                        "new {}.{}{generic}()",
                        self.names.named_type(owner),
                        java_type_name(name)
                    ))
                }
            }
            core::Expr::Bool { value, .. } => Some(value.to_string()),
            core::Expr::Integer { raw, .. } => Some(format!("{raw}L")),
            core::Expr::Float { raw, .. } => Some(raw.clone()),
            core::Expr::Decimal { raw, .. } => Some(format!("lume.core.LumeDecimal.literal({})", java_string_literal(&raw.trim_end_matches('d').replace('_', "")))),
            core::Expr::String { raw, .. } => {
                Some(java_string_literal(&decode_lume_string_literal(raw)))
            }
            core::Expr::Unit { .. } => Some("lume.core.LumeUnit.INSTANCE".to_string()),
            core::Expr::Block { body, .. } => {
                // A single expression needs no synthetic callable or new control-flow boundary.
                let [core::Stmt::Expr(statement)] = body.statements.as_slice() else {
                    return None;
                };
                self.emit_expr(&statement.expr, bindings)
            }
            core::Expr::ForYield { span, .. } => {
                // Expression-only sites cannot use a synthetic callable when
                // a return in this loop must leave the surrounding callable.
                if self.function.blocks.iter().any(|block| {
                    matches!(block.terminator.kind, ir::TerminatorKind::Return(_))
                        && block.terminator.span.is_some_and(|ret| ret.start >= span.start && ret.end <= span.end && ret != *span)
                }) {
                    return None;
                }
                let ty = self.expr_type(expr, bindings)?;
                let java_ty = self.names.value_type(&ty);
                let mut body = String::new();
                let local = self.emit_collecting_loop(
                    &mut body,
                    expr,
                    "            ",
                    bindings,
                    &HashMap::new(),
                    &mut HashSet::new(),
                    0,
                )?;
                Some(format!(
                    "((java.util.function.Supplier<{java_ty}>) () -> {{\n{body}            return {local};\n        }}).get()"
                ))
            }
            core::Expr::RecordLiteral { .. } => {
                let ty = self.expr_type(expr, bindings)?;
                self.emit_expr_against(expr, bindings, &ty)
            }
            core::Expr::ListLiteral { items, .. }
                if matches!(
                    self.expr_type(expr, bindings),
                    Some(ir::Type::Named { name, args }) if name == "Map" && args.len() == 2
                ) =>
            {
                let parts = items
                    .iter()
                    .map(|item| match item {
                        core::Expr::Spread { value, .. } => self.emit_expr(value, bindings),
                        entry @ core::Expr::RecordLiteral { .. } => self.emit_expr(entry, bindings),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?;
                if parts.is_empty() {
                    Some("lume.core.LumeMap.empty()".to_string())
                } else {
                    Some(format!("lume.core.LumeMap.fromParts({})", parts.join(", ")))
                }
            }
            core::Expr::ListLiteral { items, .. } => {
                if items
                    .iter()
                    .any(|item| matches!(item, core::Expr::Spread { .. }))
                {
                    let mut out = "lume.core.LumeVector.empty()".to_string();
                    for item in items {
                        match item {
                            core::Expr::Spread { value, .. } => {
                                out =
                                    format!("{}.addAll({})", out, self.emit_expr(value, bindings)?);
                            }
                            _ => {
                                out = format!("{}.add({})", out, self.emit_expr(item, bindings)?);
                            }
                        }
                    }
                    Some(out)
                } else {
                    let items = items
                        .iter()
                        .map(|item| self.emit_expr(item, bindings))
                        .collect::<Option<Vec<_>>>()?;
                    Some(format!("lume.core.LumeVector.of({})", items.join(", ")))
                }
            }
            core::Expr::Spread { value, .. } => self.emit_expr(value, bindings),
            core::Expr::Member { receiver, name, .. } if name == "runtimeType" => Some(format!(
                "lume.core.LumeRuntime.runtimeTypeOf({})",
                self.emit_expr(receiver, bindings)?
            )),
            core::Expr::Member { receiver, name, .. } if name == "referenceId" => Some(format!(
                "lume.core.LumeRuntime.referenceIdOf({})",
                self.emit_expr(receiver, bindings)?
            )),
            core::Expr::Member { receiver, name, .. }
                if name == "args"
                    && matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "OS") =>
            {
                Some("lume.core.LumeRuntime.args()".to_string())
            }
            core::Expr::Member { receiver, name, .. }
                if name == "env"
                    && matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "OS") =>
            {
                Some("lume.core.LumeRuntime.env()".to_string())
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(name.as_str(), "size" | "isEmpty" | "nonEmpty" | "isBlank")
                    && self.is_java_string_receiver(receiver, bindings) =>
            {
                let receiver = self.emit_receiver_expr(receiver, bindings)?;
                match name.as_str() {
                    "size" => Some(format!("lume.core.LumeRuntime.stringSize({receiver})")),
                    "isEmpty" => Some(format!("({receiver}).isEmpty()")),
                    "nonEmpty" => Some(format!("!({receiver}).isEmpty()")),
                    "isBlank" => Some(format!("lume.core.LumeRuntime.stringIsBlank({receiver})")),
                    _ => unreachable!(),
                }
            }
            core::Expr::Member { receiver, name, .. } if matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "this") =>
            {
                let receiver_expr = receiver;
                let receiver = self.emit_expr(receiver, bindings)?;
                let member = java_member_name(name);
                // Variant fields and getters are both accessor methods in Java.
                if let Some(ir::Type::Named { name: this_name, .. }) =
                    self.expr_type(receiver_expr, bindings)
                    && enum_case_view_parts(&this_name).is_some()
                {
                    return Some(format!("{receiver}.{member}()"));
                }
                if self.owner.is_some_and(|owner| {
                    (is_anonymous_object_type(owner)
                        && owner.fields.iter().any(|field| field.name == *name))
                        || JavaIrSupport::new(self.bundle, self.function, self.names)
                            .type_has_getter(owner, name)
                }) {
                    return Some(format!("{receiver}.{member}()"));
                }
                if self
                    .owner
                    .is_some_and(|owner| owner.kind == TypeKind::Record)
                {
                    Some(format!("{receiver}.{member}()"))
                } else {
                    Some(format!("{receiver}.{member}"))
                }
            }
            core::Expr::Member { receiver, name, .. } => {
                if let core::Expr::Identifier {
                    name: owner_name, ..
                } = receiver.as_ref()
                {
                    let emitter = JavaIrSupport::new(self.bundle, self.function, self.names);
                    if emitter.enum_case(owner_name, name).is_some() {
                        return emitter.emit_enum_case_call(owner_name, name, &[]);
                    }
                }
                if let Some(receiver_ty) = self.expr_type(receiver, bindings)
                    && JavaIrSupport::new(self.bundle, self.function, self.names)
                        .type_has_getter_for_receiver(&receiver_ty, name)
                {
                    let receiver = self.emit_receiver_expr(receiver, bindings)?;
                    return Some(format!("{receiver}.{}()", java_member_name(name)));
                }
                if matches!(
                    self.expr_type(expr, bindings),
                    Some(ir::Type::Function { .. })
                ) && !self.expr_type(receiver, bindings).is_some_and(|receiver_ty| {
                    JavaIrSupport::new(self.bundle, self.function, self.names)
                        .field_type(&receiver_ty, name).is_some()
                }) {
                    if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        eprintln!(
                            "readable java classified member '{name}' as a function in '{}': {expr:?}",
                            self.function.name
                        );
                    }
                    return None;
                }
                let receiver_expr = self.emit_receiver_expr(receiver, bindings)?;
                let member = java_member_name(name);
                let receiver_ty = self.expr_type(receiver, bindings).or_else(|| {
                    if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        eprintln!(
                            "readable java cannot infer receiver type for member '{name}' in '{}': {receiver:?}",
                            self.function.name
                        );
                    }
                    None
                })?;
                if JavaIrSupport::new(self.bundle, self.function, self.names)
                    .type_has_getter_for_receiver(&receiver_ty, name)
                {
                    return Some(format!("{receiver_expr}.{member}()"));
                }
                if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some()
                    && !matches!(receiver_ty, ir::Type::Named { .. } | ir::Type::Record(_))
                {
                    eprintln!(
                        "readable java has unsupported receiver type for member '{name}' in '{}': {receiver_ty:?}, expr={expr:?}",
                        self.function.name,
                    );
                }
                match receiver_ty {
                    ir::Type::Record(fields) => {
                        let field = fields.iter().find(|field| field.name == *name)?;
                        Some(format!(
                            "(({}) ((lume.core.LumeShape) {receiver_expr}).get({}))",
                            self.names.value_type(&field.ty),
                            java_string_literal(name)
                        ))
                    }
                    ir::Type::Named {
                        name: type_name, ..
                    } if enum_case_view_parts(&type_name).is_some()
                        || self.is_ambient_accessor_backed_type(&type_name)
                        || self.bundle.ir.types.iter().any(|ty| {
                            ty.name == type_name
                                && (ty.kind == TypeKind::Record
                                    || ((ty.kind == TypeKind::Interface
                                        || is_anonymous_object_type(ty))
                                        && ty.fields.iter().any(|field| field.name == *name)))
                        }) =>
                    {
                        Some(format!("{receiver_expr}.{member}()"))
                    }
                    ir::Type::Named { .. } => Some(format!("{receiver_expr}.{member}")),
                    _ => None,
                }
            }
            core::Expr::Index {
                receiver, index, ..
            } => {
                let receiver_expr = self.emit_expr(receiver, bindings)?;
                match self.expr_type(receiver, bindings)? {
                    ir::Type::Named { name, args }
                        if matches!(name.as_str(), "Vector" | "Array") && args.len() == 1 =>
                    {
                        let index_expr = self.emit_expr(index, bindings)?;
                        let result_ty = self
                            .expr_type(expr, bindings)
                            .unwrap_or_else(|| args[0].clone());
                        Some(format!(
                            "(({}) lume.core.LumeRuntime.indexValue({receiver_expr}, {index_expr}))",
                            self.names.value_type(&result_ty)
                        ))
                    }
                    ir::Type::Named { name, args } if name == "Map" && args.len() == 2 => {
                        let index_expr = self.emit_expr_against(index, bindings, &args[0])?;
                        Some(format!("{receiver_expr}.get({index_expr})"))
                    }
                    _ => None,
                }
            }
            core::Expr::Is { left, target, .. } => {
                let value = self.emit_expr(left, bindings)?;
                let source_ty = self.expr_type(left, bindings)?;
                if let TypeRef::Named { name, args, .. } = target
                    && args.is_empty()
                {
                    if let Some(owner) = core_enum_case_owner(name) {
                        let arity = core_enum_owner_type_arity(owner)?;
                        return Some(format!(
                            "{value} instanceof lume.core.{owner}.{}{}",
                            java_type_name(name),
                            java_wildcard_type_args(arity)
                        ));
                    }

                    let matching = self
                        .bundle
                        .ir
                        .types
                        .iter()
                        .filter(|owner| owner.enum_cases.iter().any(|case| case.name == *name))
                        .collect::<Vec<_>>();
                    if let [owner] = matching.as_slice() {
                        return Some(format!(
                            "{value} instanceof {}.{}{}",
                            self.names.named_type(&owner.name),
                            java_type_name(name),
                            java_wildcard_type_args(owner.type_params.len())
                        ));
                    }
                }
                let target = type_ref_to_ir(target);
                if matches!(target, ir::Type::Never) {
                    return Some("false".to_string());
                }
                if matches!(target, ir::Type::Unknown) || is_named_builtin(&target, "Any") {
                    return Some(format!("{value} != null"));
                }
                if matches!(target, ir::Type::Record(_)) {
                    return None;
                }
                let tested_value = self.pattern_test_value(&value, &source_ty, &target);
                let erased = match target {
                    ir::Type::Named { name, .. } => ir::Type::Named {
                        name,
                        args: Vec::new(),
                    },
                    ir::Type::Function { params, .. } => ir::Type::Function {
                        params: vec![ir::Type::Unknown; params.len()],
                        ret: Box::new(ir::Type::Unknown),
                    },
                    other => other,
                };
                let java_type = self.names.value_type(&erased);
                let raw_java_type = java_type.split('<').next().unwrap_or(&java_type);
                Some(format!("{tested_value} instanceof {raw_java_type}"))
            }
            core::Expr::TypeOf { ty, span } => {
                let represented = match self.source_expr_type(*span) {
                    Some(ir::Type::Named { name, mut args }) if name == "Type" && args.len() == 1 => args.remove(0),
                    _ => type_ref_to_ir(ty),
                };
                Some(type_value_expr_with_evidence(
                    &represented, self.names, &self.lexical_type_evidence(bindings),
                ))
            }
            core::Expr::Lambda { params, body, span }
                if params.iter().all(|param| param.destructure.is_none()) =>
            {
                self.emit_lambda_expr(params, body, *span, bindings, None)
            }
            core::Expr::AnonymousObject {
                fields: source_fields,
                ..
            } => {
                let ty = self.expr_type(expr, bindings).or_else(|| {
                    if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        eprintln!(
                            "readable java cannot determine anonymous object type in '{}' at {:?}",
                            self.function.name,
                            expr.span()
                        );
                    }
                    None
                })?;
                let lowered = self.function.blocks.iter().find_map(|block| {
                    block.statements.iter().find_map(|statement| {
                        let ir::StatementKind::Assign {
                            value:
                                ir::RValue::AnonymousObject {
                                    ty: object_ty,
                                    fields,
                                    methods,
                                },
                            ..
                        } = &statement.kind
                        else {
                            return None;
                        };
                        (object_ty == &ty).then_some((object_ty, fields, methods))
                    })
                }).or_else(|| {
                    if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        eprintln!(
                            "readable java cannot find lowered anonymous object in '{}': type={ty:?}",
                            self.function.name
                        );
                    }
                    None
                })?;
                let ir::Type::Named { name, .. } = &ty else {
                    return None;
                };
                let type_def = self.bundle.ir.types.iter().find(|item| item.name == *name)?;
                let mut field_bindings = bindings.clone();
                let mut field_initializers = Vec::with_capacity(source_fields.len());
                for field in source_fields {
                    let initializer = field.initializer.as_ref()?;
                    let field_def = type_def
                        .fields
                        .iter()
                        .find(|item| item.name == field.name)?;
                    field_initializers.push(self.emit_expr_against(
                        initializer,
                        &field_bindings,
                        &field_def.ty,
                    )?);
                    field_bindings.insert(
                        field.name.clone(),
                        format!("__field_{}", java_member_name(&field.name)),
                    );
                }
                JavaIrSupport::new(self.bundle, self.function, self.names)
                    .emit_anonymous_object(
                        lowered.0,
                        lowered.1,
                        lowered.2,
                        Some(&field_initializers),
                    )
                    .or_else(|| {
                        if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                            eprintln!(
                                "readable java cannot emit lowered anonymous object in '{}'",
                                self.function.name
                            );
                        }
                        None
                    })
            }
            core::Expr::ContextualNew { span, .. } => {
                self.emit_expr_against(expr, bindings, &self.source_expr_expected(*span)?)
            }
            core::Expr::ExtractOr {
                value,
                fallback,
                span,
            } => {
                let source_ty = self.expr_type(value, bindings)?;
                let mut success_ty = lifted_success_type(&source_ty)?;
                if success_ty == ir::Type::Unknown {
                    success_ty = self.expr_type(fallback, bindings)?;
                }
                let (case_type, accessor) = match &source_ty {
                    ir::Type::Named { name, .. } if name == "Option" => {
                        ("lume.core.Option.Some<?>".to_string(), "value")
                    }
                    ir::Type::Named { name, .. } if name == "Result" => {
                        ("lume.core.Result.Ok<?, ?>".to_string(), "value")
                    }
                    ir::Type::Named { name, .. } if name == "Either" => {
                        ("lume.core.Either.Right<?, ?>".to_string(), "value")
                    }
                    _ => return None,
                };
                let source = self.emit_expr(value, bindings)?;
                let fallback = self.emit_expr_against(fallback, bindings, &success_ty)?;
                let local = self.synthetic_name("extractOr", "extractOr", span.start);
                Some(format!(
                    "({source} instanceof {case_type} {local} ? (({}) {local}.{accessor}()) : {fallback})",
                    self.names.value_type(&success_ty)
                ))
            }
            core::Expr::Unary {
                op,
                expr: operand,
                span,
            } => {
                match op {
                    ast::UnaryOp::OptionWrap => {
                        let option_ty = self
                            .source_expr_expected(*span)
                            .filter(|ty| {
                                matches!(
                                    ty,
                                    ir::Type::Named { name, args }
                                        if name == "Option" && args.len() == 1
                                )
                            })
                            .or_else(|| self.source_expr_type(*span))?;
                        self.emit_option_wrap_expr(operand, bindings, &option_ty)
                    }
                    ast::UnaryOp::Neg => {
                        if let core::Expr::Integer { raw, .. } = operand.as_ref() {
                            return parse_integer_literal(raw, true).map(|value| format!("({value}L)"));
                        }
                        let value = self.emit_expr(operand, bindings)?;
                        if self.expr_type(operand, bindings).as_ref().is_some_and(type_is_int_like) {
                            Some(format!("lume.core.LumeRuntime.negInt({value})"))
                        } else if self.expr_type(operand, bindings).as_ref().is_some_and(|ty| is_named_builtin(ty, "Decimal")) {
                            Some(format!("{value}.neg()"))
                        } else {
                            Some(format!("(-{value})"))
                        }
                    }
                    ast::UnaryOp::Not => {
                        let value = self.emit_expr(operand, bindings)?;
                        Some(format!("(!({value}))"))
                    }
                    ast::UnaryOp::UnsafeExtract => {
                        let value = self.emit_expr(operand, bindings)?;
                        let result_ty = self
                            .expr_type(expr, bindings)
                            .or_else(|| self.source_expr_expected(*span))
                            .unwrap_or(ir::Type::Unknown);
                        Some(format!(
                            "(({}) lume.core.LumeRuntime.extractSuccessValue({value}))",
                            self.names.value_type(&result_ty)
                        ))
                    }
                }
            }
            core::Expr::Binary {
                left, op, right, ..
            } => match op {
                ast::BinaryOp::Eq => self.emit_equality(left, right, bindings, false),
                ast::BinaryOp::NotEq => self.emit_equality(left, right, bindings, true),
                ast::BinaryOp::Less
                | ast::BinaryOp::LessEq
                | ast::BinaryOp::Greater
                | ast::BinaryOp::GreaterEq => {
                    self.emit_ordered_comparison(left, *op, right, bindings)
                }
                ast::BinaryOp::Colon => None,
                _ => {
                    let left_ty = self.expr_type(left, bindings);
                    let right_ty = self.expr_type(right, bindings);
                    let left = self.emit_expr(left, bindings)?;
                    let right = self.emit_expr(right, bindings)?;
                    let operator = match op {
                        ast::BinaryOp::Or => "||",
                        ast::BinaryOp::And => "&&",
                        ast::BinaryOp::Add => "+",
                        ast::BinaryOp::Sub => "-",
                        ast::BinaryOp::Mul => "*",
                        ast::BinaryOp::Div => "/",
                        ast::BinaryOp::Mod => "%",
                        ast::BinaryOp::Colon
                        | ast::BinaryOp::Eq
                        | ast::BinaryOp::NotEq
                        | ast::BinaryOp::Less
                        | ast::BinaryOp::LessEq
                        | ast::BinaryOp::Greater
                        | ast::BinaryOp::GreaterEq => unreachable!(),
                    };
                    if let (Some(left_ty), Some(right_ty)) = (&left_ty, &right_ty)
                        && let Some(checked) = intrinsic_numeric_binary_expr(left_ty, right_ty, operator, &left, &right)
                    {
                        return Some(checked);
                    }
                    Some(format!("({left} {operator} {right})"))
                }
            },
            core::Expr::Match {
                value,
                cases,
                span,
            } => self.emit_match_expression(value, cases, *span, bindings),
            core::Expr::Call {
                callee,
                args,
                style,
                span,
            } => {
                let emitted = self.emit_call(callee, args, *span, *style, bindings);
                if emitted.is_none() && std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                    eprintln!(
                        "readable java cannot emit call in '{}': {:?}",
                        self.function.name, callee
                    );
                }
                emitted.map(|call| self.emit_call_result_value(expr, call, bindings))
            }
            _ => None,
        }
    }

    fn emit_call_result_value(
        &self,
        expr: &core::Expr,
        call: String,
        bindings: &HashMap<String, String>,
    ) -> String {
        if self.source_call(expr.span()).is_some_and(|source| {
            matches!(
                source.callee,
                ir::Callee::Direct(_) | ir::Callee::Method { .. } | ir::Callee::Named { .. }
            )
        }) && self
            .expr_type(expr, bindings)
            .as_ref()
            .is_some_and(is_java_void_type)
        {
            // A switch expression sequences the call and its Unit result without
            // capturing the source operands in a synthetic lambda.
            return format!(
                "(switch (0) {{ default -> {{ {call}; yield lume.core.LumeUnit.INSTANCE; }} }})"
            );
        }
        call
    }

    fn emit_match_expression(
        &self,
        value: &core::Expr,
        cases: &[core::MatchCase],
        span: crate::source::Span,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let value_ty = self.expr_type(value, bindings).or_else(|| {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!(
                    "readable java cannot infer match value type in '{}': {value:?}",
                    self.function.name
                );
            }
            None
        })?;
        let result_ty = self
            .source_expr_type(span)
            .or_else(|| {
                cases.iter().find_map(|case| match &case.body {
                    core::MatchCaseBody::Expr(expr) => self.source_expr_type(expr.span()),
                    core::MatchCaseBody::Block(_) => None,
                })
            })
            .or_else(|| {
                if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                    eprintln!(
                        "readable java cannot infer match result type in '{}': span={span:?}",
                        self.function.name
                    );
                }
                None
            })?;
        let match_local = self.synthetic_name("match", "match", span.start);
        if let Some(switch_cases) = self.java_switch_cases(
            cases,
            &match_local,
            &value_ty,
            span.start,
            bindings,
            &HashMap::new(),
        ) {
            let has_fallback = switch_cases
                .iter()
                .any(|case| case.label == "default" || case.total);
            let mut out = format!(
                "((java.util.function.Supplier<{}>) () -> {{\n            {} {match_local} = {};\n            return switch ({match_local}) {{\n",
                self.names.value_type(&result_ty),
                self.names.value_type(&value_ty),
                self.emit_expr(value, bindings)?
            );
            for (switch_case, case) in switch_cases.iter().zip(cases) {
                out.push_str("                ");
                if switch_case.label == "default" {
                    out.push_str("default");
                } else {
                    out.push_str("case ");
                    out.push_str(&switch_case.label);
                }
                if let Some(guard) = &switch_case.guard {
                    out.push_str(" when ");
                    out.push_str(guard);
                }
                let core::MatchCaseBody::Expr(body) = &case.body else {
                    return None;
                };
                out.push_str(" -> ");
                out.push_str(&self.emit_expr_against(
                    body,
                    &switch_case.matched.bindings,
                    &result_ty,
                )?);
                out.push_str(";\n");
            }
            if !has_fallback {
                out.push_str("                default -> throw new IllegalStateException(\"non-exhaustive Lume match\");\n");
            }
            out.push_str("            };\n        }).get()");
            return Some(out);
        }
        if cases.iter().any(|case| case.remaining_alternatives > 0) {
            return self.emit_match_expression_with_alternatives(
                value,
                cases,
                span,
                bindings,
                &value_ty,
                &result_ty,
                &match_local,
            );
        }
        let mut out = format!(
            "((java.util.function.Supplier<{}>) () -> {{\n            {} {match_local} = {};\n",
            self.names.value_type(&result_ty),
            self.names.value_type(&value_ty),
            self.emit_expr(value, bindings)?
        );
        for (index, case) in cases.iter().enumerate() {
            let matched = self
                .match_case_pattern(
                    &case.pattern,
                    &match_local,
                    &value_ty,
                    span.start + index,
                    bindings,
                    &HashMap::new(),
                )
                .or_else(|| {
                    if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        eprintln!(
                            "readable java cannot emit match-expression pattern in '{}': {:?}",
                            self.function.name, case.pattern
                        );
                    }
                    None
                })?;
            let condition = match &case.guard {
                Some(guard) => format!(
                    "({}) && ({})",
                    matched.condition,
                    self.emit_expr(guard, &matched.bindings)?
                ),
                None => matched.condition,
            };
            let core::MatchCaseBody::Expr(body) = &case.body else {
                return None;
            };
            out.push_str("            if (");
            out.push_str(&condition);
            out.push_str(") {\n                return ");
            out.push_str(
                &self
                    .emit_expr_against(body, &matched.bindings, &result_ty)
                    .or_else(|| {
                        if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                            eprintln!(
                                "readable java cannot emit match-expression body in '{}': {body:?}",
                                self.function.name
                            );
                        }
                        None
                    })?,
            );
            out.push_str(";\n            }\n");
        }
        out.push_str(
            "            throw new IllegalStateException(\"non-exhaustive Lume match\");\n        }).get()",
        );
        Some(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_match_expression_with_alternatives(
        &self,
        value: &core::Expr,
        cases: &[core::MatchCase],
        span: crate::source::Span,
        bindings: &HashMap<String, String>,
        value_ty: &ir::Type,
        result_ty: &ir::Type,
        match_local: &str,
    ) -> Option<String> {
        let mut out = format!(
            "((java.util.function.Supplier<{}>) () -> {{\n            {} {match_local} = {};\n",
            self.names.value_type(result_ty),
            self.names.value_type(value_ty),
            self.emit_expr(value, bindings)?
        );
        let mut group_start = 0;
        while group_start < cases.len() {
            let group_end = match_case_group_end(cases, group_start);
            for (offset, case) in cases[group_start..group_end].iter().enumerate() {
                let index = group_start + offset;
                let matched = self.match_case_pattern(
                    &case.pattern,
                    match_local,
                    value_ty,
                    span.start + index,
                    bindings,
                    &HashMap::new(),
                )?;
                out.push_str("            ");
                if offset > 0 {
                    out.push_str("else ");
                }
                out.push_str("if (");
                out.push_str(&matched.condition);
                out.push_str(") {\n");
                let body_indent = if let Some(guard) = &case.guard {
                    out.push_str("                if (");
                    out.push_str(&self.emit_expr(guard, &matched.bindings)?);
                    out.push_str(") {\n");
                    "                    "
                } else {
                    "                "
                };
                let core::MatchCaseBody::Expr(body) = &case.body else {
                    return None;
                };
                out.push_str(body_indent);
                out.push_str("return ");
                out.push_str(&self.emit_expr_against(body, &matched.bindings, result_ty)?);
                out.push_str(";\n");
                if case.guard.is_some() {
                    out.push_str("                }\n");
                }
                out.push_str("            }\n");
            }
            group_start = group_end;
        }
        out.push_str(
            "            throw new IllegalStateException(\"non-exhaustive Lume match\");\n        }).get()",
        );
        Some(out)
    }

    fn implicit_field_reference(&self, name: &str) -> Option<String> {
        let owner = self.owner?;
        // Inside an alternative's own method the implicit receiver is the
        // alternative; its fields are accessor methods in Java.
        if let Some((_, case_name)) = self.this_alternative_view()
            && owner
                .enum_cases
                .iter()
                .find(|case| case.name == case_name)
                .is_some_and(|case| case.fields.iter().any(|field| field.name == name))
        {
            return Some(format!("this.{}()", java_member_name(name)));
        }
        owner.fields.iter().find(|field| field.name == name)?;
        let member = java_member_name(name);
        Some(
            if matches!(owner.kind, TypeKind::Record | TypeKind::Enum)
                || is_anonymous_object_type(owner)
            {
                format!("this.{member}()")
            } else {
                format!("this.{member}")
            },
        )
    }

    fn implicit_getter_reference(&self, name: &str) -> Option<String> {
        let owner = self.owner?;
        let support = JavaIrSupport::new(self.bundle, self.function, self.names);
        if let Some((_, case_name)) = self.this_alternative_view()
            && owner
                .enum_cases
                .iter()
                .find(|case| case.name == case_name)
                .is_some_and(|case| support.case_functions_named(case, name).any(|f| f.getter))
        {
            return Some(format!("this.{}()", java_member_name(name)));
        }
        support
            .type_has_getter(owner, name)
            .then(|| format!("this.{}()", java_member_name(name)))
    }

    /// The `(owner, alternative)` pair when this function is a method declared
    /// by one declared-union alternative.
    fn this_alternative_view(&self) -> Option<(String, String)> {
        self.function
            .locals
            .iter()
            .find(|local| {
                matches!(local.kind, ir::LocalKind::Capture | ir::LocalKind::Param)
                    && local.name == "this"
            })
            .and_then(|local| match &local.ty {
                ir::Type::Named { name, .. } => enum_case_view_parts(name)
                    .map(|(owner, case)| (owner.to_string(), case.to_string())),
                _ => None,
            })
    }

    fn emit_equality(
        &self,
        left: &core::Expr,
        right: &core::Expr,
        bindings: &HashMap<String, String>,
        negated: bool,
    ) -> Option<String> {
        let left_expr = self.emit_expr(left, bindings).or_else(|| {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!("readable java cannot emit equality left operand: {left:?}");
            }
            None
        })?;
        let mut right_expr = self.emit_expr(right, bindings).or_else(|| {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!("readable java cannot emit equality right operand: {right:?}");
            }
            None
        })?;
        if let (Some(left_ty), Some(right_ty)) = (
            self.expr_type(left, bindings),
            self.expr_type(right, bindings),
        ) && left_ty != right_ty
            && let Some(projected) =
                self.emit_shape_equality_projection(&left_ty, right, &right_ty, bindings)
        {
            right_expr = projected;
        }
        let equality = format!("java.util.Objects.equals({left_expr}, {right_expr})");
        Some(if negated {
            format!("!{equality}")
        } else {
            equality
        })
    }

    fn emit_ordered_comparison(
        &self,
        left: &core::Expr,
        op: ast::BinaryOp,
        right: &core::Expr,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let left_ty = self.expr_type(left, bindings)?;
        let right_ty = self.expr_type(right, bindings)?;
        let left_expr = self.emit_expr(left, bindings)?;
        let right_expr = self.emit_expr(right, bindings)?;
        let operator = match op {
            ast::BinaryOp::Less => "<",
            ast::BinaryOp::LessEq => "<=",
            ast::BinaryOp::Greater => ">",
            ast::BinaryOp::GreaterEq => ">=",
            _ => return None,
        };
        if type_is_numeric(&left_ty) && type_is_numeric(&right_ty) {
            return Some(format!("({left_expr} {operator} {right_expr})"));
        }
        let comparison = format!("{left_expr}.compareTo({right_expr})");
        Some(format!("({comparison} {operator} 0L)"))
    }

    fn is_shape_type(&self, ty: &ir::Type) -> bool {
        match ty {
            ir::Type::Record(_) => true,
            ir::Type::Named { name, .. } => self
                .bundle
                .ir
                .types
                .iter()
                .any(|candidate| candidate.name == *name && candidate.kind == TypeKind::Record),
            _ => false,
        }
    }

    fn emit_shape_equality_projection(
        &self,
        target: &ir::Type,
        source: &core::Expr,
        source_ty: &ir::Type,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let ir::Type::Named {
            name: target_name,
            args: target_args,
        } = target
        else {
            return None;
        };
        let ir::Type::Named {
            name: source_name,
            args: source_args,
        } = source_ty
        else {
            return None;
        };
        let target_def = self
            .bundle
            .ir
            .types
            .iter()
            .find(|ty| ty.name == *target_name && ty.kind == TypeKind::Record)?;
        let source_def = self
            .bundle
            .ir
            .types
            .iter()
            .find(|ty| ty.name == *source_name && ty.kind == TypeKind::Record)?;
        let target_subst = target_def
            .type_params
            .iter()
            .cloned()
            .zip(target_args.iter().cloned())
            .collect::<HashMap<_, _>>();
        let source_subst = source_def
            .type_params
            .iter()
            .cloned()
            .zip(source_args.iter().cloned())
            .collect::<HashMap<_, _>>();
        let source_fields = source_def
            .fields
            .iter()
            .filter(|field| field.visibility != Visibility::Private)
            .map(|field| {
                (
                    field.name.as_str(),
                    substitute_java_emit_type(&field.ty, &source_subst),
                )
            })
            .collect::<HashMap<_, _>>();
        let target_fields = target_def
            .fields
            .iter()
            .filter(|field| field.visibility != Visibility::Private)
            .collect::<Vec<_>>();
        if target_fields.len() != source_fields.len()
            || target_fields.iter().any(|field| {
                source_fields.get(field.name.as_str())
                    != Some(&substitute_java_emit_type(&field.ty, &target_subst))
            })
        {
            return None;
        }

        let source_expr = self.emit_expr(source, bindings)?;
        let source_local = self.synthetic_name("shapeEquality", "shape", source.span().start);
        let access_base = if matches!(source, core::Expr::Identifier { .. }) {
            source_expr.clone()
        } else {
            source_local.clone()
        };
        let args = target_fields
            .iter()
            .map(|field| format!("{access_base}.{}()", java_member_name(&field.name)))
            .collect::<Vec<_>>();
        let projected = self.emit_shape_constructor(target_name, target_args, args, bindings);
        if matches!(source, core::Expr::Identifier { .. }) {
            return Some(projected);
        }

        Some(format!(
            "((java.util.function.Supplier<{}>) () -> {{ {} {source_local} = {source_expr}; return {projected}; }}).get()",
            self.names.value_type(target),
            self.names.value_type(source_ty)
        ))
    }

    fn emit_lambda_expr(
        &self,
        params: &[core::LambdaParam],
        body: &core::Expr,
        span: crate::source::Span,
        bindings: &HashMap<String, String>,
        expected: Option<&ir::Type>,
    ) -> Option<String> {
        let lambda_function = self.bundle.ir.functions.iter().find(|function| {
            matches!(function.kind, FunctionKind::Lambda)
                && function.span == Some(span)
                && function.params.len() == params.len()
        })?;
        let mut typed_lambda = lambda_function.clone();
        if let Some(ir::Type::Function {
            params: expected_params,
            ret,
        }) = expected
            && expected_params.len() == typed_lambda.params.len()
        {
            for (param, expected_ty) in typed_lambda.params.iter().zip(expected_params.iter()) {
                typed_lambda.locals[param.0].ty = expected_ty.clone();
            }
            typed_lambda.return_ty = ret.as_ref().clone();
        }

        let mut lambda_bindings = bindings.clone();
        for param in &self.function.params {
            if let Some(local) = self.function.locals.get(param.0) {
                lambda_bindings
                    .entry(local.name.clone())
                    .or_insert_with(|| java_local_name(self.function, local));
            }
        }
        let java_params = params
            .iter()
            .enumerate()
            .map(|(index, param)| {
                let name = if param.name == "_" {
                    format!("__ignored{}", index + 1)
                } else {
                    java_member_name(&param.name)
                };
                if param.name != "_" {
                    lambda_bindings.insert(param.name.clone(), name.clone());
                }
                name
            })
            .collect::<Vec<_>>();
        let lambda_emitter = SourceBodyEmitter {
            bundle: self.bundle,
            function: &typed_lambda,
            names: self.names,
            owner: self.owner,
            synthetic_names: Rc::clone(&self.synthetic_names),
            yield_targets: Rc::new(RefCell::new(Vec::new())),
        };

        let emitted_body = if let core::Expr::Block { body, .. } = body {
            let mut lambda_types = HashMap::new();
            for name in lambda_bindings.keys() {
                if let Some(local) = self
                    .function
                    .locals
                    .iter()
                    .find(|local| local.name == *name)
                {
                    lambda_types.insert(name.clone(), local.ty.clone());
                }
            }
            for (index, param) in params.iter().enumerate() {
                if param.name == "_" {
                    continue;
                }
                if let Some(local) = typed_lambda
                    .params
                    .get(index)
                    .and_then(|param| typed_lambda.locals.get(param.0))
                {
                    lambda_types.insert(param.name.clone(), local.ty.clone());
                }
            }
            lambda_emitter.emit_inline_block(body, lambda_bindings, lambda_types, true)?
        } else if collecting_value(body) {
            let mut emitted = "{\n".to_string();
            lambda_emitter.emit_returning_expr(
                &mut emitted,
                body,
                "            ",
                &lambda_bindings,
                &HashMap::new(),
            )?;
            emitted.push_str("        }");
            emitted
        } else {
            lambda_emitter.emit_expr_against(body, &lambda_bindings, &typed_lambda.return_ty)?
        };
        Some(format!("({}) -> {emitted_body}", java_params.join(", ")))
    }

    fn infer_lambda_type(
        &self,
        params: &[core::LambdaParam],
        body: &core::Expr,
        span: crate::source::Span,
        bindings: &HashMap<String, String>,
        expected: &ir::Type,
    ) -> Option<ir::Type> {
        let ir::Type::Function {
            params: expected_params,
            ..
        } = expected
        else {
            return None;
        };
        if params.len() != expected_params.len() {
            return None;
        }
        let mut lambda_function = self
            .bundle
            .ir
            .functions
            .iter()
            .find(|function| {
                matches!(function.kind, FunctionKind::Lambda)
                    && function.span == Some(span)
                    && function.params.len() == params.len()
            })?
            .clone();
        for (param, expected_ty) in lambda_function.params.iter().zip(expected_params) {
            lambda_function.locals[param.0].ty = expected_ty.clone();
        }
        let mut lambda_bindings = bindings.clone();
        for (index, param) in params.iter().enumerate() {
            if param.name != "_" {
                let local = lambda_function
                    .params
                    .get(index)
                    .and_then(|param| lambda_function.locals.get(param.0))?;
                lambda_bindings
                    .insert(param.name.clone(), java_local_name(&lambda_function, local));
            }
        }
        let lambda_emitter = SourceBodyEmitter {
            bundle: self.bundle,
            function: &lambda_function,
            names: self.names,
            owner: self.owner,
            synthetic_names: Rc::clone(&self.synthetic_names),
            yield_targets: Rc::clone(&self.yield_targets),
        };
        let ret = lambda_emitter
            .expr_type(body, &lambda_bindings)
            .filter(|ty| !matches!(ty, ir::Type::Unknown))?;
        Some(ir::Type::Function {
            params: expected_params.clone(),
            ret: Box::new(ret),
        })
    }

    fn emit_expr_against(
        &self,
        expr: &core::Expr,
        bindings: &HashMap<String, String>,
        expected: &ir::Type,
    ) -> Option<String> {
        if let core::Expr::Identifier { name, .. } = expr
            && let ir::Type::Function { params, .. } = expected
            && !bindings.contains_key(name)
            && self.param_reference(name).is_none()
            && self.implicit_field_reference(name).is_none()
            && self.implicit_getter_reference(name).is_none()
            && self.bundle.ir.functions.iter().any(|function| {
                matches!(function.kind, FunctionKind::TopLevel)
                    && function.name == *name
                    && function.params.len() == params.len()
            })
        {
            return Some(format!(
                "{}::{}",
                module_class_name(self.bundle),
                java_member_name(name)
            ));
        }
        if let core::Expr::Member { receiver, name, .. } = expr
            && let ir::Type::Function { params, .. } = expected
            && let Some(receiver_ty @ ir::Type::Named { .. }) = self.expr_type(receiver, bindings)
        {
            let support = JavaIrSupport::new(self.bundle, self.function, self.names);
            let ir::Type::Named {
                name: owner_name, ..
            } = &receiver_ty
            else {
                unreachable!()
            };
            if !support.receiver_has_field(&receiver_ty, name)
                && !support.type_has_getter_for_receiver(&receiver_ty, name)
                && let Some(owner) = support.type_def(owner_name)
                && support
                    .function_named_for_arg_len(owner, name, params.len())
                    .is_some()
            {
                return Some(format!(
                    "{}::{}",
                    self.emit_receiver_expr(receiver, bindings)?,
                    java_member_name(name)
                ));
            }
        }
        if let Some(source_ty) = self
            .source_expr_type(expr.span())
            .or_else(|| self.expr_type(expr, bindings))
            && let Some(projection) =
                self.emit_union_shape_projection(expected, expr, &source_ty, bindings)
        {
            return Some(projection);
        }
        if let Some(source_ty) = self
            .source_expr_type(expr.span())
            .or_else(|| self.expr_type(expr, bindings))
            && let Some(target) = self.shape_union_projection_target(&source_ty, expected)
            && let Some(projection) =
                self.emit_shape_projection(&target, expr, &source_ty, bindings)
        {
            return Some(projection);
        }
        match expr {
            core::Expr::Block { body, .. } => {
                let [core::Stmt::Expr(statement)] = body.statements.as_slice() else {
                    return None;
                };
                self.emit_expr_against(&statement.expr, bindings, expected)
            }
            core::Expr::Unary {
                op: ast::UnaryOp::OptionWrap,
                expr: value,
                ..
            } => self.emit_option_wrap_expr(value, bindings, expected),
            core::Expr::Lambda { params, body, span }
                if params.iter().all(|param| param.destructure.is_none())
                    && matches!(expected, ir::Type::Function { .. }) =>
            {
                self.emit_lambda_expr(params, body, *span, bindings, Some(expected))
            }
            core::Expr::Call { callee, args, .. } if matches!(callee.as_ref(), core::Expr::Identifier { name, .. } if core_enum_case_owner(name).is_some()) =>
            {
                let core::Expr::Identifier { name, .. } = callee.as_ref() else {
                    unreachable!()
                };
                let payload_ty = core_enum_case_payload_type(name, expected);
                let emitted = args
                    .iter()
                    .enumerate()
                    .map(|(index, arg)| {
                        if index == 0
                            && let Some(payload_ty) = payload_ty.as_ref()
                        {
                            self.emit_expr_against(&arg.value, bindings, payload_ty)
                        } else {
                            self.emit_call_arg(arg, bindings)
                        }
                    })
                    .collect::<Option<Vec<_>>>()?;
                self.emit_core_enum_case(name, &emitted)
            }
            core::Expr::ListLiteral { items, .. }
                if items.is_empty()
                    && matches!(
                        expected,
                        ir::Type::Named { name, args } if name == "Map" && args.len() == 2
                    ) =>
            {
                Some("lume.core.LumeMap.empty()".to_string())
            }
            core::Expr::RecordLiteral {
                fields,
                values,
                span,
            } => {
                if let Some(emitted) =
                    self.emit_record_literal_against(fields, values, bindings, expected)
                {
                    return Some(emitted);
                }
                let expected_is_declared_constructible = match expected {
                    ir::Type::Named { name, .. } => self.bundle.ir.types.iter().any(|ty| {
                        ty.name == *name && matches!(ty.kind, TypeKind::Class | TypeKind::Record)
                    }),
                    _ => false,
                };
                if !expected_is_declared_constructible {
                    let inferred = self
                        .source_expr_type(*span)
                        .or_else(|| self.expr_type(expr, bindings));
                    if let Some(inferred) = inferred
                        && inferred != *expected
                        && let Some(emitted) =
                            self.emit_record_literal_against(fields, values, bindings, &inferred)
                    {
                        return Some(emitted);
                    }
                }
                let ir::Type::Named { name, .. } = expected else {
                    return None;
                };
                let callee = core::Expr::Identifier {
                    name: name.clone(),
                    span: *span,
                };
                let args = [core::CallArg {
                    from_shape_spread: false,
                    name: None,
                    ty: None,
                    value: expr.clone(),
                    span: *span,
                }];
                self.emit_call(&callee, &args, *span, core::CallStyle::Brace, bindings)
            }
            core::Expr::ContextualNew { args, span } => {
                if let ir::Type::Record(fields) = expected {
                    if fields.len() != args.len() || args.iter().any(|arg| arg.name.is_some()) {
                        return None;
                    }
                    let mut parts = Vec::with_capacity(fields.len() * 2);
                    for (field, arg) in fields.iter().zip(args) {
                        parts.push(java_string_literal(&field.name));
                        parts.push(self.emit_expr_against(&arg.value, bindings, &field.ty)?);
                    }
                    return Some(format!("lume.core.LumeShape.of({})", parts.join(", ")));
                }
                let ir::Type::Named { name, .. } = expected else {
                    return None;
                };
                let call = core::Expr::Call {
                    callee: Box::new(core::Expr::Identifier {
                        name: name.clone(),
                        span: *span,
                    }),
                    args: args.clone(),
                    style: core::CallStyle::Paren,
                    span: *span,
                };
                self.emit_expr(&call, bindings)
            }
            _ => {
                if let Some(source_ty) = self.expr_type(expr, bindings)
                    && source_ty != *expected
                    && let Some(projection) =
                        self.emit_shape_projection(expected, expr, &source_ty, bindings)
                {
                    return Some(projection);
                }
                self.emit_expr(expr, bindings)
            }
        }
    }

    fn emit_shape_projection(
        &self,
        target: &ir::Type,
        source: &core::Expr,
        source_ty: &ir::Type,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let ir::Type::Named {
            name: target_name,
            args: target_args,
        } = target
        else {
            return None;
        };
        let target_def = self
            .bundle
            .ir
            .types
            .iter()
            .find(|ty| ty.name == *target_name && ty.kind == TypeKind::Record)?;
        let target_subst = target_def
            .type_params
            .iter()
            .cloned()
            .zip(target_args.iter().cloned())
            .collect::<HashMap<_, _>>();
        let target_fields = target_def
            .fields
            .iter()
            .filter(|field| field.visibility != Visibility::Private)
            .collect::<Vec<_>>();

        let source_fields = match source_ty {
            ir::Type::Named {
                name: source_name,
                args: source_args,
            } => {
                let source_def = self
                    .bundle
                    .ir
                    .types
                    .iter()
                    .find(|ty| ty.name == *source_name && ty.kind == TypeKind::Record)?;
                let source_subst = source_def
                    .type_params
                    .iter()
                    .cloned()
                    .zip(source_args.iter().cloned())
                    .collect::<HashMap<_, _>>();
                source_def
                    .fields
                    .iter()
                    .filter(|field| field.visibility != Visibility::Private)
                    .map(|field| {
                        (
                            field.name.clone(),
                            substitute_java_emit_type(&field.ty, &source_subst),
                        )
                    })
                    .collect::<HashMap<_, _>>()
            }
            ir::Type::Record(fields) => fields
                .iter()
                .map(|field| (field.name.clone(), field.ty.clone()))
                .collect::<HashMap<_, _>>(),
            _ => return None,
        };
        if target_fields.iter().any(|field| {
            source_fields.get(&field.name)
                != Some(&substitute_java_emit_type(&field.ty, &target_subst))
        }) {
            return None;
        }

        let source_expr = self.emit_expr(source, bindings)?;
        let source_local = self.synthetic_name("shapeProjection", "shape", source.span().start);
        let direct = matches!(source, core::Expr::Identifier { .. });
        let access_base = if direct {
            source_expr.clone()
        } else {
            source_local.clone()
        };
        let args = target_fields
            .iter()
            .map(|field| {
                let field_ty = substitute_java_emit_type(&field.ty, &target_subst);
                match source_ty {
                    ir::Type::Record(_) => format!(
                        "(({}) ((lume.core.LumeShape) {access_base}).get({}))",
                        self.names.value_type(&field_ty),
                        java_string_literal(&field.name)
                    ),
                    ir::Type::Named { .. } => {
                        format!("({access_base}).{}()", java_member_name(&field.name))
                    }
                    _ => unreachable!("shape projection source checked above"),
                }
            })
            .collect::<Vec<_>>();
        let projection = self.emit_shape_constructor(target_name, target_args, args, bindings);
        if direct {
            return Some(projection);
        }
        Some(format!(
            "((java.util.function.Supplier<{}>) () -> {{ {} {source_local} = {source_expr}; return {projection}; }}).get()",
            self.names.value_type(target),
            self.names.value_type(source_ty)
        ))
    }

    fn emit_shape_constructor(
        &self,
        name: &str,
        type_arguments: &[ir::Type],
        mut args: Vec<String>,
        bindings: &HashMap<String, String>,
    ) -> String {
        if !type_arguments.is_empty()
            && (!self.names.is_java_type(name)
                || self.names.java_retained_type_arguments.contains(name))
        {
            let evidence = self.lexical_type_evidence(bindings);
            args.insert(
                0,
                java_constructor_type_evidence(
                    type_arguments
                        .iter()
                        .map(|ty| type_value_expr_with_evidence(ty, self.names, &evidence)),
                ),
            );
        }
        let generic = if type_arguments.is_empty() { "" } else { "<>" };
        format!(
            "new {}{generic}({})",
            self.names.named_type(name),
            args.join(", ")
        )
    }

    fn shape_union_projection_target(
        &self,
        source: &ir::Type,
        expected: &ir::Type,
    ) -> Option<ir::Type> {
        let ir::Type::Union(members) = expected else {
            return None;
        };
        if matches!(source, ir::Type::Union(_))
            || members.iter().any(|member| member == source)
            || members.iter().any(|member| {
                self.shape_fields(member).is_none()
                    && self.ir_type_satisfies_nominal_member(source, member)
            })
        {
            return None;
        }
        let source_fields = self.shape_fields(source)?;
        let candidates = members
            .iter()
            .filter_map(|member| {
                let target_fields = self.shape_fields(member)?;
                target_fields
                    .iter()
                    .all(|target| {
                        source_fields
                            .iter()
                            .any(|source| source.name == target.name && source.ty == target.ty)
                    })
                    .then_some((member.clone(), target_fields))
            })
            .collect::<Vec<_>>();
        let exact = candidates
            .iter()
            .filter(|(_, fields)| fields.len() == source_fields.len())
            .map(|(member, _)| member.clone())
            .collect::<Vec<_>>();
        if exact.len() == 1 {
            return exact.into_iter().next();
        }
        if exact.is_empty() && candidates.len() == 1 {
            return candidates.into_iter().next().map(|(member, _)| member);
        }
        None
    }

    fn emit_union_shape_projection(
        &self,
        expected: &ir::Type,
        source: &core::Expr,
        source_ty: &ir::Type,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let ir::Type::Union(source_members) = source_ty else {
            return None;
        };
        let projections = source_members
            .iter()
            .filter_map(|member| {
                self.shape_union_projection_target(member, expected)
                    .map(|target| (member, target))
            })
            .collect::<Vec<_>>();
        if projections.is_empty() {
            return None;
        }

        let source_expr = self.emit_expr(source, bindings)?;
        let source_local =
            self.synthetic_name("unionShapeProjection", "value", source.span().start);
        let mut body = format!("Object {source_local} = {source_expr}; ");
        for (index, (member, target)) in projections.iter().enumerate() {
            let ir::Type::Named { name, .. } = member else {
                return None;
            };
            let case_local = format!("{source_local}Case{}", index + 1);
            let mut case_bindings = bindings.clone();
            case_bindings.insert(case_local.clone(), case_local.clone());
            let case_expr = core::Expr::Identifier {
                name: case_local.clone(),
                span: source.span(),
            };
            let projected =
                self.emit_shape_projection(target, &case_expr, member, &case_bindings)?;
            body.push_str(&format!(
                "if ({source_local} instanceof {} {case_local}) return {projected}; ",
                self.names.named_type(name)
            ));
        }
        body.push_str(&format!("return {source_local};"));
        Some(format!(
            "((java.util.function.Supplier<Object>) () -> {{ {body} }}).get()"
        ))
    }

    fn shape_fields(&self, ty: &ir::Type) -> Option<Vec<ir::NamedType>> {
        match ty {
            ir::Type::Record(fields) => Some(fields.clone()),
            ir::Type::Named { name, args } => {
                let shape = self
                    .bundle
                    .ir
                    .types
                    .iter()
                    .find(|ty| ty.name == *name && ty.kind == TypeKind::Record)?;
                let subst = shape
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect::<HashMap<_, _>>();
                Some(
                    shape
                        .fields
                        .iter()
                        .filter(|field| field.visibility != Visibility::Private)
                        .map(|field| ir::NamedType {
                            name: field.name.clone(),
                            ty: substitute_java_emit_type(&field.ty, &subst),
                        })
                        .collect(),
                )
            }
            _ => None,
        }
    }

    fn ir_type_satisfies_nominal_member(&self, source: &ir::Type, target: &ir::Type) -> bool {
        if source == target {
            return true;
        }
        let (
            ir::Type::Named {
                name: source_name,
                args: source_args,
            },
            ir::Type::Named {
                name: target_name, ..
            },
        ) = (source, target)
        else {
            return false;
        };
        let Some(source_def) = self
            .bundle
            .ir
            .types
            .iter()
            .find(|ty| ty.name == *source_name)
        else {
            return false;
        };
        let subst = source_def
            .type_params
            .iter()
            .cloned()
            .zip(source_args.iter().cloned())
            .collect::<HashMap<_, _>>();
        source_def.with_bounds.iter().any(|bound| {
            let bound = substitute_java_emit_type(bound, &subst);
            matches!(&bound, ir::Type::Named { name, .. } if name == target_name)
                || self.ir_type_satisfies_nominal_member(&bound, target)
        })
    }

    fn emit_record_literal_against(
        &self,
        fields: &[core::CallArg],
        values: &[core::Expr],
        bindings: &HashMap<String, String>,
        expected: &ir::Type,
    ) -> Option<String> {
        if let Some(wrapped) =
            self.emit_reordered_record_literal(fields, values, bindings, expected)
        {
            return Some(wrapped);
        }
        self.emit_record_literal_against_direct(fields, values, bindings, expected)
    }

    fn complete_shape_positional_args(
        &self,
        name: &str,
        supplied: &[String],
    ) -> Option<Vec<String>> {
        let Some(shape) = self
            .bundle
            .ir
            .types
            .iter()
            .find(|ty| ty.name == name && ty.kind == TypeKind::Record)
        else {
            return Some(supplied.to_vec());
        };
        if supplied.len() == shape.fields.len() {
            return Some(supplied.to_vec());
        }

        let construction_fields = shape
            .fields
            .iter()
            .filter(|field| field.visibility != Visibility::Private)
            .collect::<Vec<_>>();
        if supplied.len() > construction_fields.len() {
            return None;
        }
        let supplied_by_name = construction_fields
            .iter()
            .zip(supplied)
            .map(|(field, value)| (field.name.as_str(), value.clone()))
            .collect::<HashMap<_, _>>();

        shape
            .fields
            .iter()
            .map(|field| {
                supplied_by_name
                    .get(field.name.as_str())
                    .cloned()
                    .or_else(|| field.initializer.as_ref().map(java_constant))
                    .or_else(|| field.has_initializer.then(|| java_default_value(&field.ty)))
            })
            .collect()
    }

    fn emit_reordered_record_literal(
        &self,
        fields: &[core::CallArg],
        values: &[core::Expr],
        bindings: &HashMap<String, String>,
        expected: &ir::Type,
    ) -> Option<String> {
        if fields.is_empty() || !values.is_empty() {
            return None;
        }
        let target_fields = match expected {
            ir::Type::Record(fields) => fields
                .iter()
                .map(|field| (field.name.clone(), field.ty.clone()))
                .collect::<Vec<_>>(),
            ir::Type::Named { name, args } => {
                let type_def = self.bundle.ir.types.iter().find(|ty| {
                    ty.name == *name
                        && matches!(ty.kind, TypeKind::Class | TypeKind::Record)
                        && !(ty.kind == TypeKind::Class
                            && ty.methods.iter().copied().any(|id| {
                                self.bundle
                                    .ir
                                    .function(id)
                                    .is_some_and(|function| function.name == "new")
                            }))
                })?;
                let substitution = type_def
                    .type_params
                    .iter()
                    .cloned()
                    .zip(args.iter().cloned())
                    .collect::<HashMap<_, _>>();
                type_def
                    .fields
                    .iter()
                    .filter(|field| {
                        type_def.kind != TypeKind::Class
                            || (!field.from_mixin && field.visibility == ast::Visibility::Default)
                    })
                    .map(|field| {
                        (
                            field.name.clone(),
                            substitute_java_emit_type(&field.ty, &substitution),
                        )
                    })
                    .collect::<Vec<_>>()
            }
            _ => return None,
        };
        let source_positions = fields
            .iter()
            .filter_map(|field| {
                field
                    .name
                    .as_ref()
                    .and_then(|name| target_fields.iter().position(|(target, _)| target == name))
            })
            .collect::<Vec<_>>();
        let has_spread = fields
            .iter()
            .any(|field| matches!(field.value, core::Expr::Spread { .. }));
        if !has_spread && source_positions.windows(2).all(|pair| pair[0] < pair[1]) {
            return None;
        }

        let mut rewritten_bindings = bindings.clone();
        let mut rewritten_fields = fields.to_vec();
        let mut preamble = Vec::new();
        for (index, field) in fields.iter().enumerate() {
            let source_id = field.span.start;
            let argument_name = self.synthetic_name("recordArgument", "argument", source_id);
            match &field.value {
                core::Expr::Spread { value, span } => {
                    let source_ty = self.expr_type(value, bindings)?;
                    preamble.push(format!(
                        "{} {argument_name} = {};",
                        self.names.value_type(&source_ty),
                        self.emit_expr_against(value, bindings, &source_ty)?
                    ));
                    rewritten_fields[index].value = core::Expr::Spread {
                        value: Box::new(core::Expr::Identifier {
                            name: argument_name.clone(),
                            span: value.span(),
                        }),
                        span: *span,
                    };
                }
                value => {
                    let name = field.name.as_ref()?;
                    let field_ty = target_fields
                        .iter()
                        .find(|(target, _)| target == name)
                        .map(|(_, ty)| ty)?;
                    preamble.push(format!(
                        "{} {argument_name} = {};",
                        self.names.value_type(field_ty),
                        self.emit_expr_against(value, bindings, field_ty)?
                    ));
                    rewritten_fields[index].value = core::Expr::Identifier {
                        name: argument_name.clone(),
                        span: value.span(),
                    };
                }
            }
            rewritten_bindings.insert(argument_name.clone(), argument_name);
        }
        let construction = self.emit_record_literal_against_direct(
            &rewritten_fields,
            values,
            &rewritten_bindings,
            expected,
        )?;
        let mut body = preamble.join(" ");
        if !body.is_empty() {
            body.push(' ');
        }
        body.push_str("return ");
        body.push_str(&construction);
        body.push(';');
        Some(format!(
            "((java.util.function.Supplier<{}>) () -> {{ {body} }}).get()",
            self.names.value_type(expected)
        ))
    }

    fn emit_record_literal_against_direct(
        &self,
        fields: &[core::CallArg],
        values: &[core::Expr],
        bindings: &HashMap<String, String>,
        expected: &ir::Type,
    ) -> Option<String> {
        if let ir::Type::Record(expected_fields) = expected {
            if expected_fields.is_empty() {
                return None;
            }
            let emit_value = |value: &core::Expr, ty: &ir::Type| {
                let value = self.emit_expr_against(value, bindings, ty)?;
                // LumeShape.of accepts Object values, so Java lambdas need an
                // explicit functional-interface target before being boxed.
                Some(if matches!(ty, ir::Type::Function { .. }) {
                    format!("(({}) ({value}))", self.names.value_type(ty))
                } else {
                    value
                })
            };
            let mut parts = Vec::with_capacity(expected_fields.len() * 2);
            if fields.is_empty() && !values.is_empty() {
                if values.len() != expected_fields.len() {
                    return None;
                }
                for (field, value) in expected_fields.iter().zip(values) {
                    parts.push(java_string_literal(&field.name));
                    parts.push(emit_value(value, &field.ty)?);
                }
            } else {
                for field in expected_fields {
                    parts.push(java_string_literal(&field.name));
                    if let Some(value) = fields
                        .iter()
                        .find(|value| value.name.as_deref() == Some(field.name.as_str()))
                    {
                        parts.push(emit_value(&value.value, &field.ty)?);
                    } else {
                        let spread = fields.iter().rev().find_map(|value| {
                            let core::Expr::Spread { value, .. } = &value.value else {
                                return None;
                            };
                            self.record_spread_has_field(value, &field.name, bindings)
                                .then_some(value.as_ref())
                        })?;
                        parts.push(self.emit_record_spread_field(
                            spread,
                            &field.name,
                            &field.ty,
                            bindings,
                        )?);
                    }
                }
            }
            return Some(format!("lume.core.LumeShape.of({})", parts.join(", ")));
        }

        let ir::Type::Named { name, args } = expected else {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!(
                    "readable java cannot construct record literal against non-named type: {expected:?}"
                );
            }
            return None;
        };
        let type_def =
            self.bundle.ir.types.iter().find(|ty| {
                ty.name == *name && matches!(ty.kind, TypeKind::Class | TypeKind::Record)
            })?;
        if type_def.kind == TypeKind::Class
            && type_def.methods.iter().copied().any(|id| {
                self.bundle
                    .ir
                    .function(id)
                    .is_some_and(|function| function.name == "new")
            })
        {
            return None;
        }
        let substitution = type_def
            .type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect::<HashMap<_, _>>();

        let constructor_fields = type_def
            .fields
            .iter()
            .filter(|field| {
                type_def.kind != TypeKind::Class
                    || (!field.from_mixin && field.visibility == ast::Visibility::Default)
            })
            .collect::<Vec<_>>();
        let mut constructor_args = Vec::with_capacity(constructor_fields.len());
        if fields.is_empty() && !values.is_empty() {
            if values.len() != constructor_fields.len() {
                return None;
            }
            for (field, value) in constructor_fields.iter().zip(values) {
                let field_ty = substitute_java_emit_type(&field.ty, &substitution);
                constructor_args.push(Some(self.emit_expr_against(value, bindings, &field_ty)?));
            }
        } else {
            for field in &constructor_fields {
                let field_ty = substitute_java_emit_type(&field.ty, &substitution);
                if let Some(value) = fields
                    .iter()
                    .find(|value| value.name.as_deref() == Some(field.name.as_str()))
                {
                    constructor_args.push(Some(self.emit_expr_against(
                        &value.value,
                        bindings,
                        &field_ty,
                    )?));
                } else if let Some(spread) = fields.iter().rev().find_map(|value| {
                    let core::Expr::Spread { value, .. } = &value.value else {
                        return None;
                    };
                    self.record_spread_has_field(value, &field.name, bindings)
                        .then_some(value.as_ref())
                }) {
                    constructor_args.push(Some(self.emit_record_spread_field(
                        spread,
                        &field.name,
                        &field_ty,
                        bindings,
                    )?));
                } else if type_def.kind == TypeKind::Class && field.has_initializer {
                    constructor_args.push(None);
                } else if let Some(initializer) = &field.initializer {
                    constructor_args.push(Some(java_constant(initializer)));
                } else if field.has_initializer {
                    constructor_args.push(Some(java_default_value(&field_ty)));
                } else {
                    return None;
                }
            }
        }

        let supplied_count = constructor_args
            .iter()
            .rposition(Option::is_some)
            .map_or(0, |index| index + 1);
        let mut constructor_args =
            if constructor_args[..supplied_count]
                .iter()
                .all(Option::is_some)
            {
                constructor_args
                    .into_iter()
                    .take(supplied_count)
                    .flatten()
                    .collect::<Vec<_>>()
            } else {
                // A sparse named call must preserve omission independently of the
                // placeholder value, including explicit zero, false, and None.
                let presence = constructor_args
                    .iter()
                    .map(|arg| if arg.is_some() { "true" } else { "false" })
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut emitted = vec![format!("new boolean[] {{ {presence} }}")];
                emitted.extend(constructor_fields.iter().zip(constructor_args).map(
                    |(field, arg)| {
                        arg.unwrap_or_else(|| {
                            java_default_value(&substitute_java_emit_type(&field.ty, &substitution))
                        })
                    },
                ));
                emitted
            };
        let generic = if type_def.type_params.is_empty() {
            ""
        } else {
            let evidence = self.lexical_type_evidence(bindings);
            constructor_args.insert(
                0,
                java_constructor_type_evidence(
                    args.iter()
                        .map(|ty| type_value_expr_with_evidence(ty, self.names, &evidence)),
                ),
            );
            "<>"
        };
        Some(format!(
            "new {}{generic}({})",
            self.names.named_type(name),
            constructor_args.join(", ")
        ))
    }

    fn record_spread_has_field(
        &self,
        value: &core::Expr,
        field_name: &str,
        bindings: &HashMap<String, String>,
    ) -> bool {
        match self.expr_type(value, bindings) {
            Some(ir::Type::Record(fields)) => fields.iter().any(|field| field.name == field_name),
            Some(ir::Type::Named { name, .. }) => self
                .bundle
                .ir
                .types
                .iter()
                .find(|ty| ty.name == name)
                .is_some_and(|ty| {
                    ty.fields.iter().any(|field| {
                        field.name == field_name && field.visibility != ast::Visibility::Private
                    })
                }),
            _ => false,
        }
    }

    fn emit_record_spread_field(
        &self,
        value: &core::Expr,
        field_name: &str,
        field_ty: &ir::Type,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let receiver = self.emit_expr(value, bindings)?;
        let member = java_member_name(field_name);
        match self.expr_type(value, bindings)? {
            ir::Type::Record(_) => Some(format!(
                "(({}) ((lume.core.LumeShape) {receiver}).get({}))",
                self.names.value_type(field_ty),
                java_string_literal(field_name)
            )),
            ir::Type::Named { name, .. }
                if self
                    .bundle
                    .ir
                    .types
                    .iter()
                    .any(|ty| ty.name == name && ty.kind == TypeKind::Record) =>
            {
                Some(format!("({receiver}).{member}()"))
            }
            ir::Type::Named { .. } => Some(format!("({receiver}).{member}")),
            _ => None,
        }
    }

    fn emit_call(
        &self,
        callee: &core::Expr,
        args: &[core::CallArg],
        span: crate::source::Span,
        style: core::CallStyle,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        if style == core::CallStyle::Brace
            && let core::Expr::Identifier { name, .. } = callee
            && let [
                core::CallArg {
                    from_shape_spread: false,
                    value: core::Expr::RecordLiteral { fields, values, .. },
                    ..
                },
            ] = args
            && values.is_empty()
            && fields.iter().all(|field| field.name.is_some())
            && self.bundle.ir.types.iter().any(|ty| {
                ty.name == *name
                    && ty.kind == TypeKind::Class
                    && ty.methods.iter().copied().any(|id| {
                        self.bundle
                            .ir
                            .function(id)
                            .is_some_and(|function| function.name == "new")
                    })
            })
        {
            return self.emit_call(callee, fields, span, core::CallStyle::Paren, bindings);
        }
        if self
            .source_call(span)
            .is_some_and(|call| call.argument_expansion.is_some())
        {
            return self.emit_shape_argument_call(callee, args, span, style, bindings);
        }
        if let Some(wrapped) = self.emit_reordered_call(callee, args, span, style, bindings) {
            return Some(wrapped);
        }
        self.emit_call_direct(callee, args, span, style, bindings)
    }

    fn emit_shape_argument_call(
        &self,
        callee: &core::Expr,
        args: &[core::CallArg],
        span: crate::source::Span,
        style: core::CallStyle,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let call = self.source_call(span)?;
        let expansion = call.argument_expansion.as_ref()?;
        let function = self.bundle.ir.function(call.function)?;
        let cache = self.synthetic_name("shapeArguments", "arguments", span.start);
        let mut values = Vec::new();
        let mut declarations = Vec::new();
        let mut rewritten_bindings = bindings.clone();
        let mut rewritten_callee = callee.clone();
        let target = match callee {
            core::Expr::Index { receiver, .. } => receiver.as_ref(),
            target => target,
        };
        if matches!(call.callee, ir::Callee::Method { .. })
            && let core::Expr::Member {
                receiver,
                name,
                span: member_span,
            } = target
        {
            let ty = self.expr_type(receiver, bindings)?;
            let java_name = self.synthetic_name("shapeCallReceiver", "receiver", span.start);
            values.push(self.emit_receiver_expr(receiver, bindings)?);
            declarations.push(format!(
                "{} {java_name} = ({}) {cache}[0];",
                self.names.value_type(&ty),
                self.names.value_type(&ty)
            ));
            rewritten_bindings.insert(java_name.clone(), java_name.clone());
            let member = core::Expr::Member {
                receiver: Box::new(core::Expr::Identifier {
                    name: java_name,
                    span: receiver.span(),
                }),
                name: name.clone(),
                span: *member_span,
            };
            if let core::Expr::Index { receiver, .. } = &mut rewritten_callee {
                *receiver = Box::new(member);
            } else {
                rewritten_callee = member;
            }
        }
        let mut expanded_args = Vec::new();
        for (index, arg) in args.iter().enumerate() {
            let Some(local_id) = *expansion.prepared.get(index)? else {
                expanded_args.push(arg.clone());
                continue;
            };
            let local = function.locals.get(local_id.0)?;
            let java_name = java_local_name(function, local);
            let value = match &arg.value {
                core::Expr::Spread { value, .. } => value.as_ref(),
                other => other,
            };
            let mut emitted = self.emit_expr_against(value, bindings, &local.ty)?;
            if matches!(local.ty, ir::Type::Function { .. }) {
                emitted = format!("(({}) ({emitted}))", self.names.value_type(&local.ty));
            }
            let position = values.len();
            values.push(emitted);
            declarations.push(format!(
                "{} {java_name} = ({}) {cache}[{position}];",
                self.names.value_type(&local.ty),
                self.names.value_type(&local.ty)
            ));
            rewritten_bindings.insert(local.name.clone(), java_name);
            let identifier = core::Expr::Identifier {
                name: local.name.clone(),
                span: value.span(),
            };
            if let Some(fields) = expansion.fields.get(index)?.as_ref() {
                for field in fields {
                    expanded_args.push(core::CallArg {
                        from_shape_spread: true,
                        name: Some(field.clone()),
                        ty: None,
                        value: core::Expr::Member {
                            receiver: Box::new(identifier.clone()),
                            name: field.clone(),
                            span: arg.span,
                        },
                        span: arg.span,
                    });
                }
            } else {
                let mut rewritten = arg.clone();
                rewritten.value = if let core::Expr::Spread { span, .. } = &arg.value {
                    core::Expr::Spread {
                        value: Box::new(identifier),
                        span: *span,
                    }
                } else {
                    identifier
                };
                expanded_args.push(rewritten);
            }
        }
        let invocation = self.emit_call_direct(
            &rewritten_callee,
            &expanded_args,
            span,
            style,
            &rewritten_bindings,
        )?;
        let result_ty = self
            .source_expr_type(span)
            .or_else(|| self.source_call_return_type(span))?;
        let tail = if is_java_void_type(&result_ty) {
            format!("{invocation}; return lume.core.LumeUnit.INSTANCE;")
        } else {
            format!("return {invocation};")
        };
        // Evaluate the receiver and eager sources outside the closure, in source order.
        // This also avoids capturing reassigned caller locals in generated Java.
        Some(format!(
            "((java.util.function.Function<Object[], {}>) {cache} -> {{ {} {tail} }}).apply(new Object[] {{ {} }})",
            self.names.value_type(&result_ty),
            declarations.join(" "),
            values.join(", ")
        ))
    }

    fn emit_reordered_call(
        &self,
        callee: &core::Expr,
        args: &[core::CallArg],
        span: crate::source::Span,
        style: core::CallStyle,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let call = self.source_call(span)?;
        if args.len() != call.ordered_arg_spans.len() {
            return None;
        }
        let source_spans = args.iter().map(|arg| arg.span).collect::<Vec<_>>();
        if source_spans == call.ordered_arg_spans {
            return None;
        }
        let ordered_positions = source_spans
            .iter()
            .map(|source| {
                call.ordered_arg_spans
                    .iter()
                    .position(|ordered| ordered == source)
            })
            .collect::<Option<Vec<_>>>()?;
        let variadic_index = call
            .param_specs
            .iter()
            .position(|spec| spec.as_ref().is_some_and(|spec| spec.variadic));
        let source_specs = ordered_positions
            .iter()
            .map(|position| {
                call.param_specs
                    .get(*position)
                    .or_else(|| {
                        variadic_index
                            .filter(|variadic| position >= variadic)
                            .and_then(|variadic| call.param_specs.get(variadic))
                    })?
                    .as_ref()
            })
            .collect::<Option<Vec<_>>>()?;

        let mut rewritten_bindings = bindings.clone();
        let mut rewritten_args = args.to_vec();
        let mut preamble = Vec::new();
        let rewritten_callee = if let core::Expr::Member {
            receiver,
            name,
            span: member_span,
        } = callee
        {
            let receiver_ty = self.expr_type(receiver, bindings)?;
            let receiver_name = self.synthetic_name("callReceiver", "receiver", span.start);
            preamble.push(format!(
                "{} {receiver_name} = {};",
                self.names.value_type(&receiver_ty),
                self.emit_receiver_expr(receiver, bindings)?
            ));
            rewritten_bindings.insert(receiver_name.clone(), receiver_name.clone());
            core::Expr::Member {
                receiver: Box::new(core::Expr::Identifier {
                    name: receiver_name,
                    span: receiver.span(),
                }),
                name: name.clone(),
                span: *member_span,
            }
        } else {
            callee.clone()
        };

        for (index, (arg, spec)) in args.iter().zip(source_specs).enumerate() {
            let argument_name = self.synthetic_name("callArgument", "argument", arg.span.start);
            let (value_expr, argument_ty) = if spec.variadic
                && arg.name.is_none()
                && !matches!(arg.value, core::Expr::Spread { .. })
            {
                (&arg.value, variadic_element_type(&spec.ty)?.clone())
            } else if let core::Expr::Spread { value, .. } = &arg.value {
                (value.as_ref(), spec.ty.clone())
            } else {
                (&arg.value, spec.ty.clone())
            };
            let value = self.emit_expr_against(value_expr, bindings, &argument_ty)?;
            preamble.push(format!(
                "{} {argument_name} = {value};",
                self.names.value_type(&argument_ty)
            ));
            rewritten_bindings.insert(argument_name.clone(), argument_name.clone());
            let identifier = core::Expr::Identifier {
                name: argument_name,
                span: value_expr.span(),
            };
            rewritten_args[index].value = match &arg.value {
                core::Expr::Spread { span, .. } => core::Expr::Spread {
                    value: Box::new(identifier),
                    span: *span,
                },
                _ => identifier,
            };
        }

        let call = self.emit_call_direct(
            &rewritten_callee,
            &rewritten_args,
            span,
            style,
            &rewritten_bindings,
        )?;
        let result_ty = self.source_expr_type(span)?;
        let mut body = preamble.join(" ");
        if !body.is_empty() {
            body.push(' ');
        }
        if matches!(result_ty, ir::Type::Unit)
            || matches!(&result_ty, ir::Type::Named { name, args } if name == "Unit" && args.is_empty())
        {
            body.push_str(&call);
            body.push_str("; return lume.core.LumeUnit.INSTANCE;");
        } else {
            body.push_str("return ");
            body.push_str(&call);
            body.push(';');
        }
        Some(format!(
            "((java.util.function.Supplier<{}>) () -> {{ {body} }}).get()",
            self.names.value_type(&result_ty)
        ))
    }

    fn emit_call_direct(
        &self,
        callee: &core::Expr,
        args: &[core::CallArg],
        span: crate::source::Span,
        style: core::CallStyle,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        if self
            .source_call(span)
            .is_some_and(|call| matches!(call.callee, ir::Callee::Indirect(_)))
        {
            let target = self.emit_expr(callee, bindings)?;
            let args = args
                .iter()
                .map(|arg| self.emit_call_arg(arg, bindings))
                .collect::<Option<Vec<_>>>()?;
            return emit_functional_call(&target, &args);
        }
        match callee {
            core::Expr::Identifier {
                name: callee_name, ..
            } if style == core::CallStyle::Brace
                && matches!(
                    args,
                    [core::CallArg {
                        from_shape_spread: false,
                        value: core::Expr::RecordLiteral { .. },
                        ..
                    }]
                )
                && matches!(
                    self.source_expr_type(span),
                    Some(ir::Type::Named { ref name, .. }) if name == callee_name
                )
                && self.bundle.ir.types.iter().any(|ty| {
                    ty.name == *callee_name
                        && (ty.kind == TypeKind::Record
                            || (ty.kind == TypeKind::Class
                                && !ty.methods.iter().copied().any(|id| {
                                    self.bundle
                                        .ir
                                        .function(id)
                                        .is_some_and(|function| function.name == "new")
                                })))
                }) =>
            {
                let [
                    core::CallArg {
                        from_shape_spread: false,
                        value: core::Expr::RecordLiteral { fields, values, .. },
                        ..
                    },
                ] = args
                else {
                    unreachable!()
                };
                let expected = self.source_expr_type(span)?;
                self.emit_record_literal_against(fields, values, bindings, &expected)
            }
            core::Expr::Index { receiver, .. }
                if self.source_call(span).is_some_and(|call| {
                    matches!(
                        call.callee,
                        ir::Callee::Direct(_)
                            | ir::Callee::Named { .. }
                            | ir::Callee::Method { .. }
                    )
                }) =>
            {
                self.emit_call_direct(receiver, args, span, style, bindings)
            }
            core::Expr::Identifier { name, .. } if name == "Any" && args.len() == 1 => {
                self.emit_call_arg(&args[0], bindings)
            }
            core::Expr::Identifier { .. }
                if self.source_call(span).is_none()
                    && matches!(self.source_expr_type(span), Some(ir::Type::Record(_))) =>
            {
                let Some(ir::Type::Record(fields)) = self.source_expr_type(span) else {
                    unreachable!()
                };
                let ordered_args = if args.iter().all(|arg| arg.name.is_none()) {
                    args.iter().collect::<Vec<_>>()
                } else {
                    fields
                        .iter()
                        .map(|field| {
                            args.iter()
                                .find(|arg| arg.name.as_deref() == Some(field.name.as_str()))
                        })
                        .collect::<Option<Vec<_>>>()?
                };
                if ordered_args.len() != fields.len() {
                    return None;
                }
                let mut parts = Vec::with_capacity(fields.len() * 2);
                for (field, arg) in fields.iter().zip(ordered_args) {
                    parts.push(java_string_literal(&field.name));
                    parts.push(self.emit_expr_against(&arg.value, bindings, &field.ty)?);
                }
                Some(format!("lume.core.LumeShape.of({})", parts.join(", ")))
            }
            core::Expr::Identifier { name, .. } if name == "panic" => {
                let message = match args.first() {
                    Some(arg) => self.emit_expr(&arg.value, bindings)?,
                    None => java_string_literal("panic"),
                };
                Some(format!("lume.core.LumePanic.panic({message})"))
            }
            core::Expr::Identifier { name, .. } if self.enum_case(name).is_some() => {
                let args = args
                    .iter()
                    .map(|arg| self.emit_call_arg(arg, bindings))
                    .collect::<Option<Vec<_>>>()?;
                if self.enum_case(name)?.kind == TypeKind::Object {
                    return args
                        .is_empty()
                        .then(|| format!("{}.instance()", java_type_name(name)));
                }
                Some(format!(
                    "new {}<>({})",
                    java_type_name(name),
                    args.join(", ")
                ))
            }
            core::Expr::Identifier { name, .. } if core_enum_case_owner(name).is_some() => {
                let source_ty = self.source_expr_type(span);
                let payload_ty = source_ty
                    .as_ref()
                    .and_then(|ty| core_enum_case_payload_type(name, ty));
                if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() && payload_ty.is_none() {
                    eprintln!(
                        "readable java has no payload type for core case '{name}' in '{}': {source_ty:?}",
                        self.function.name
                    );
                }
                let args = args
                    .iter()
                    .enumerate()
                    .map(|(index, arg)| {
                        if index == 0
                            && let Some(expected) = payload_ty.as_ref()
                        {
                            self.emit_expr_against(&arg.value, bindings, expected)
                        } else {
                            self.emit_call_arg(arg, bindings)
                        }
                    })
                    .collect::<Option<Vec<_>>>()?;
                self.emit_core_enum_case(name, &args)
            }
            core::Expr::Identifier { name, .. } if self.function_param(name).is_some() => {
                let args = args
                    .iter()
                    .map(|arg| self.emit_call_arg(arg, bindings))
                    .collect::<Option<Vec<_>>>()?;
                let target = self.param_reference(name)?;
                emit_functional_call(&target, &args)
            }
            core::Expr::Identifier { name, .. } if bindings.contains_key(name) => {
                let args = args
                    .iter()
                    .map(|arg| self.emit_call_arg(arg, bindings))
                    .collect::<Option<Vec<_>>>()?;
                emit_functional_call(bindings.get(name)?, &args)
            }
            core::Expr::Identifier { name, .. }
                if self.owner.is_some_and(|owner| {
                    owner.methods.iter().any(|method| {
                        self.bundle.ir.function(*method).is_some_and(|function| {
                            function.name == *name
                                && param_specs_accept_arg_len(
                                    &source_function_param_specs(function),
                                    args.len(),
                                )
                        })
                    })
                }) =>
            {
                let target = self.owner?.methods.iter().find_map(|method| {
                    let function = self.bundle.ir.function(*method)?;
                    (function.name == *name
                        && param_specs_accept_arg_len(
                            &source_function_param_specs(function),
                            args.len(),
                        ))
                    .then_some(function)
                })?;
                let emitted = self.emit_source_args_for_param_specs(
                    &args.iter().collect::<Vec<_>>(),
                    &source_function_param_specs(target),
                    bindings,
                )?;
                Some(format!(
                    "this.{}({})",
                    java_member_name(name),
                    emitted.join(", ")
                ))
            }
            core::Expr::Identifier { name, .. } => {
                let call = self.source_call(span)?;
                if let ir::Callee::Intrinsic(intrinsic) = &call.callee {
                    return self.emit_source_intrinsic_call(intrinsic, args, call, bindings);
                }
                if let ir::Callee::Named { path, .. } = &call.callee {
                    return self.emit_source_named_call(path, args, call, bindings);
                }
                if let ir::Callee::Method { method, .. } = &call.callee {
                    let target = self.bundle.ir.function(call.function)?;
                    let ordered_args = self.ordered_source_args(args, call)?;
                    let param_specs = source_function_param_specs(target);
                    let mut emitted = self.emit_source_args_for_param_specs(
                        &ordered_args,
                        &param_specs,
                        bindings,
                    )?;
                    emitted.extend(
                        self.emit_source_reified_evidence(call, target.reified_type_params.len())?,
                    );
                    return Some(format!(
                        "this.{}({})",
                        java_member_name(method),
                        emitted.join(", ")
                    ));
                }
                let ir::Callee::Direct(target) = call.callee else {
                    return None;
                };
                let target = self.bundle.ir.function(target)?;
                if target.name != *name {
                    return None;
                }
                let ordered_args = self.ordered_source_args(args, call)?;
                let param_specs = source_function_param_specs(target);
                let mut args =
                    self.emit_source_args_for_param_specs(&ordered_args, &param_specs, bindings)?;
                args.extend(
                    self.emit_source_reified_evidence(call, target.reified_type_params.len())?,
                );
                let method = java_member_name(&target.name);
                match target.kind {
                    FunctionKind::Method { .. } => {
                        Some(format!("this.{method}({})", args.join(", ")))
                    }
                    FunctionKind::TopLevel
                        if matches!(self.function.kind, FunctionKind::TopLevel) =>
                    {
                        Some(format!("{method}({})", args.join(", ")))
                    }
                    FunctionKind::TopLevel => Some(format!(
                        "{}.{}({})",
                        module_class_name(self.bundle),
                        method,
                        args.join(", ")
                    )),
                    FunctionKind::Local { .. } | FunctionKind::Lambda | FunctionKind::Synthetic => {
                        None
                    }
                }
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(
                    receiver.as_ref(),
                    core::Expr::Identifier { name: owner, .. }
                        if (owner == "Array"
                            && matches!(
                                name.as_str(),
                                "fill" | "generate"
                            ))
                            || (owner == "Vector"
                                && matches!(name.as_str(), "fill" | "generate"))
                ) =>
            {
                let args = args
                    .iter()
                    .map(|arg| self.emit_call_arg(arg, bindings))
                    .collect::<Option<Vec<_>>>()?;
                let runtime_type = match receiver.as_ref() {
                    core::Expr::Identifier { name, .. } if name == "Vector" => "LumeVector",
                    _ => "LumeArray",
                };
                Some(format!(
                    "lume.core.{runtime_type}.{}({})",
                    java_member_name(name),
                    args.join(", ")
                ))
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "Math")
                    && matches!(name.as_str(), "min" | "max")
                    && args.len() == 2 =>
            {
                let args = args
                    .iter()
                    .map(|arg| self.emit_call_arg(arg, bindings))
                    .collect::<Option<Vec<_>>>()?;
                Some(format!("java.lang.Math.{name}({})", args.join(", ")))
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "File")
                    && matches!(
                        name.as_str(),
                        "readBytes" | "readText" | "open" | "openText"
                    )
                    && args.len() == 1 =>
            {
                let arg = self.emit_call_arg(&args[0], bindings)?;
                Some(format!("lume.core.LumeFile.{name}({arg})"))
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "Regex")
                    && self.names.has_native_regex()
                    && matches!(name.as_str(), "compile" | "escape")
                    && args.len() == 1 =>
            {
                let arg = self.emit_call_arg(&args[0], bindings)?;
                Some(format!("lume.core.LumeRegex.{name}({arg})"))
            }
            core::Expr::Member { receiver, name, .. }
                if name == "iterator"
                    && args.is_empty()
                    && matches!(
                        receiver.as_ref(),
                        core::Expr::ListLiteral { items, .. } if items.is_empty()
                    ) =>
            {
                Some("lume.core.LumeIterator.from(lume.core.LumeVector.of())".to_string())
            }
            core::Expr::Member { receiver, name, .. }
                if name == "iterator"
                    && args.is_empty()
                    && matches!(
                        receiver.as_ref(),
                        core::Expr::Call {
                            callee,
                            args,
                            style: core::CallStyle::Paren,
                            ..
                        } if args.is_empty()
                            && matches!(
                                callee.as_ref(),
                                core::Expr::Identifier { name, .. } if name == "Vector"
                            )
                                || matches!(
                                    callee.as_ref(),
                                    core::Expr::Index { receiver, .. }
                                        if matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "Vector")
                            )
                    ) =>
            {
                let vector = match self.source_expr_type(receiver.span()) {
                    Some(ir::Type::Named { name, args }) if name == "Vector" && args.len() == 1 => {
                        format!(
                            "lume.core.LumeVector.<{}>of()",
                            self.names.value_type(&args[0])
                        )
                    }
                    _ => "lume.core.LumeVector.of()".to_string(),
                };
                Some(format!("lume.core.LumeIterator.from({vector})"))
            }
            core::Expr::Member { receiver, name, .. }
                if name == "parse"
                    && matches!(
                        receiver.as_ref(),
                        core::Expr::Identifier { name, .. } if matches!(name.as_str(), "Int" | "Float" | "Decimal")
                    ) =>
            {
                let core::Expr::Identifier { name: owner, .. } = receiver.as_ref() else {
                    unreachable!()
                };
                let ordered_args = self
                    .source_call(span)
                    .and_then(|call| self.ordered_source_args(args, call))
                    .unwrap_or_else(|| args.iter().collect());
                let [arg] = ordered_args.as_slice() else {
                    return None;
                };
                let value = self.emit_call_arg(arg, bindings)?;
                if owner == "Decimal" {
                    return Some(format!("lume.core.LumeDecimal.parse({value})"));
                }
                let method = if owner == "Int" {
                    "parseInt"
                } else {
                    "parseFloat"
                };
                Some(format!("lume.core.LumeRuntime.{method}({value})"))
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(name.as_str(), "split" | "splitRegex")
                    && args.len() == 1
                    && self.is_java_string_receiver(receiver, bindings) =>
            {
                let helper = if name == "split" {
                    "stringSplit"
                } else {
                    "stringSplitRegex"
                };
                Some(format!(
                    "lume.core.LumeRuntime.{helper}({}, {})",
                    self.emit_receiver_expr(receiver, bindings)?,
                    self.emit_call_arg(&args[0], bindings)?
                ))
            }
            core::Expr::Member { receiver, name, .. }
                if name == "repeat"
                    && args.len() == 1
                    && (self.is_java_string_receiver(receiver, bindings)
                        || self
                            .expr_type(receiver, bindings)
                            .as_ref()
                            .is_some_and(|ty| is_named_builtin(ty, "Char"))) =>
            {
                let helper = if self.is_java_string_receiver(receiver, bindings) {
                    "stringRepeat"
                } else {
                    "charRepeat"
                };
                Some(format!(
                    "lume.core.LumeRuntime.{helper}({}, {})",
                    self.emit_receiver_expr(receiver, bindings)?,
                    self.emit_call_arg(&args[0], bindings)?
                ))
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(
                    name.as_str(),
                    "trim" | "trimLeft" | "trimRight" | "toLower" | "toUpper" | "lines"
                ) && args.is_empty()
                    && self.is_java_string_receiver(receiver, bindings) =>
            {
                let helper = match name.as_str() {
                    "trim" => "stringTrim",
                    "trimLeft" => "stringTrimLeft",
                    "trimRight" => "stringTrimRight",
                    "toLower" => "stringToLower",
                    "toUpper" => "stringToUpper",
                    "lines" => "stringLines",
                    _ => unreachable!(),
                };
                Some(format!(
                    "lume.core.LumeRuntime.{helper}({})",
                    self.emit_receiver_expr(receiver, bindings)?
                ))
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(
                    name.as_str(),
                    "contains" | "startsWith" | "endsWith" | "indexOf" | "lastIndexOf"
                ) && args.len() == 1
                    && self.is_java_string_receiver(receiver, bindings) =>
            {
                let helper = match name.as_str() {
                    "contains" => "stringContains",
                    "startsWith" => "stringStartsWith",
                    "endsWith" => "stringEndsWith",
                    "indexOf" => "stringIndexOf",
                    "lastIndexOf" => "stringLastIndexOf",
                    _ => unreachable!(),
                };
                Some(format!(
                    "lume.core.LumeRuntime.{helper}({}, {})",
                    self.emit_receiver_expr(receiver, bindings)?,
                    self.emit_call_arg(&args[0], bindings)?
                ))
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(
                    name.as_str(),
                    "replaceFirst" | "replaceAll" | "replaceFirstRegex" | "replaceAllRegex"
                ) && args.len() == 2
                    && self.is_java_string_receiver(receiver, bindings) =>
            {
                let helper = match name.as_str() {
                    "replaceFirst" => "stringReplaceFirst",
                    "replaceAll" => "stringReplaceAll",
                    "replaceFirstRegex" => "stringReplaceFirstRegex",
                    "replaceAllRegex" => "stringReplaceAllRegex",
                    _ => unreachable!(),
                };
                Some(format!(
                    "lume.core.LumeRuntime.{helper}({}, {}, {})",
                    self.emit_receiver_expr(receiver, bindings)?,
                    self.emit_call_arg(&args[0], bindings)?,
                    self.emit_call_arg(&args[1], bindings)?
                ))
            }
            core::Expr::Member { receiver, name, .. }
                if name == "charAt"
                    && args.len() == 1
                    && self.is_java_string_receiver(receiver, bindings) =>
            {
                Some(format!(
                    "lume.core.LumeRuntime.stringCharAt({}, {})",
                    self.emit_receiver_expr(receiver, bindings)?,
                    self.emit_call_arg(&args[0], bindings)?
                ))
            }
            core::Expr::Member { receiver, name, .. }
                if name == "slice"
                    && args.len() <= 2
                    && self.is_java_string_receiver(receiver, bindings) =>
            {
                let receiver = self.emit_receiver_expr(receiver, bindings)?;
                let args = args
                    .iter()
                    .map(|arg| self.emit_call_arg(arg, bindings))
                    .collect::<Option<Vec<_>>>()?;
                let suffix = if args.is_empty() {
                    String::new()
                } else {
                    format!(", {}", args.join(", "))
                };
                Some(format!(
                    "lume.core.LumeRuntime.stringSlice({receiver}{suffix})"
                ))
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(name.as_str(), "isEmpty" | "nonEmpty" | "isBlank")
                    && args.is_empty()
                    && self.is_java_string_receiver(receiver, bindings) =>
            {
                let receiver = self.emit_receiver_expr(receiver, bindings)?;
                if name == "isEmpty" {
                    Some(format!("({receiver}).isEmpty()"))
                } else if name == "isBlank" {
                    Some(format!("lume.core.LumeRuntime.stringIsBlank({receiver})"))
                } else {
                    Some(format!("!({receiver}).isEmpty()"))
                }
            }
            core::Expr::Member { receiver, name, .. } if name == "toStr" && args.is_empty() => {
                Some(format!(
                    "String.valueOf({})",
                    self.emit_expr(receiver, bindings)?
                ))
            }
            core::Expr::Member { receiver, name, .. } if name == "equals" && args.len() == 1 => {
                self.emit_equality(receiver, &args[0].value, bindings, false)
            }
            core::Expr::Member { receiver, name, .. } if name == "hash" && args.is_empty() => {
                Some(format!(
                    "lume.core.LumeRuntime.hashValue({})",
                    self.emit_expr(receiver, bindings)?
                ))
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(name.as_str(), "isSuccess" | "isSet" | "isDefined")
                    && args.is_empty() =>
            {
                Some(format!(
                    "lume.core.LumeRuntime.extractSuccessIsSet({})",
                    self.emit_expr(receiver, bindings)?
                ))
            }
            core::Expr::Member { receiver, name, .. }
                if matches!(
                    receiver.as_ref(),
                    core::Expr::Member {
                        receiver: owner,
                        name: case,
                        ..
                    } if matches!(owner.as_ref(), core::Expr::Identifier { name: owner_name, .. }
                        if self.bundle.ir.types.iter().any(|ty| {
                            ty.name == *owner_name
                                && ty.enum_cases.iter().any(|item| item.name == *case)
                        }))
                ) =>
            {
                let receiver = self.emit_expr(receiver, bindings)?;
                let args = args
                    .iter()
                    .map(|arg| self.emit_call_arg(arg, bindings))
                    .collect::<Option<Vec<_>>>()?;
                Some(format!(
                    "{receiver}.{}({})",
                    java_member_name(name),
                    args.join(", ")
                ))
            }
            core::Expr::Member { receiver, name, .. } => {
                if let Some(call) = self.source_call(span)
                    && let ir::Callee::Named { path, .. } = &call.callee
                {
                    let emitted = self.emit_source_named_call(path, args, call, bindings);
                    if emitted.is_none() && std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        eprintln!(
                            "readable java cannot emit named member call '{}': specs={:?}",
                            path.join("."),
                            call.param_specs
                        );
                    }
                    return emitted;
                }
                if self.source_call(span).is_some_and(|call| {
                    matches!(
                        &call.callee,
                        ir::Callee::Method { method, .. } if method == name
                    )
                }) {
                    let emitted =
                        self.emit_resolved_member_call(receiver, name, args, span, bindings);
                    if emitted.is_none() && std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        eprintln!(
                            "readable java cannot emit resolved member call '{name}': specs={:?}",
                            self.source_call(span).map(|call| &call.param_specs)
                        );
                    }
                    return emitted;
                }
                let receiver_expr = self.emit_receiver_expr(receiver, bindings)?;
                let receiver_ty = self.expr_type(receiver, bindings);
                let args = args
                    .iter()
                    .map(|arg| self.emit_call_arg(arg, bindings))
                    .collect::<Option<Vec<_>>>()?;
                if let Some(call) = format_java_intrinsic_member_call(
                    receiver_ty.as_ref(),
                    &receiver_expr,
                    name,
                    &args,
                ) {
                    return Some(call);
                }
                let method = self.java_instance_method_name(receiver, name, bindings);
                Some(format_java_instance_call(&receiver_expr, &method, &args))
            }
            core::Expr::Index { .. } => {
                if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                    eprintln!(
                        "readable java cannot classify indexed callee in '{}': {:?}",
                        self.function.name,
                        self.source_call(span).map(|call| &call.callee)
                    );
                }
                None
            }
            _ => None,
        }
    }

    fn emit_source_named_call(
        &self,
        path: &[String],
        args: &[core::CallArg],
        call: &ir::SourceCall,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let ordered_args = self.ordered_source_args(args, call).or_else(|| {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!(
                    "readable java cannot order source arguments for '{}': source={:?}, lowered={:?}",
                    path.join("."),
                    args.iter().map(|arg| arg.span).collect::<Vec<_>>(),
                    call.ordered_arg_spans
                );
            }
            None
        })?;
        let emitter = JavaIrSupport::new(self.bundle, self.function, self.names);
        let mut param_specs = match path {
            [owner]
                if self.names.is_java_type(owner) || emitter.is_lume_constructible_type(owner) =>
            {
                emitter.constructor_param_specs(owner, &call.lowered_args)
            }
            [owner, method] => emitter
                .external_method_param_specs(owner, method, &call.lowered_args)
                .or_else(|| emitter.type_method_param_specs(owner, method, &call.lowered_args)),
            _ => None,
        };
        if let Some(param_specs) = &mut param_specs {
            for (spec, source_spec) in param_specs.iter_mut().zip(call.param_specs.iter()) {
                if let Some(source_spec) = source_spec
                    && !matches!(source_spec.ty, ir::Type::Unknown)
                {
                    spec.ty = source_spec.ty.clone();
                }
            }
        }
        let emitted = match param_specs.as_deref() {
            Some(specs) => {
                let source_param_count = if call.param_specs.is_empty() {
                    ordered_args.len()
                } else {
                    call.param_specs.len()
                };
                let metadata_evidence_count = specs.len().saturating_sub(source_param_count);
                let source_specs = &specs[..specs.len().saturating_sub(metadata_evidence_count)];
                let mut emitted =
                    self.emit_source_args_for_param_specs(&ordered_args, source_specs, bindings)?;
                emitted.extend(self.emit_source_reified_evidence(
                    call,
                    metadata_evidence_count.max(call.reified_arg_count),
                )?);
                emitted
            }
            None => {
                let mut emitted = ordered_args
                    .iter()
                    .map(|arg| self.emit_call_arg(arg, bindings))
                    .collect::<Option<Vec<_>>>()?;
                emitted.extend(self.emit_source_reified_evidence(call, call.reified_arg_count)?);
                emitted
            }
        };
        let joined = emitted.join(", ");

        match path {
            [case] if core_enum_case_owner(case).is_some() => {
                self.emit_core_enum_case(case, &emitted)
            }
            [owner, case]
                if core_enum_case_owner(case).is_some_and(|expected| expected == owner) =>
            {
                self.emit_core_enum_case(case, &emitted)
            }
            [owner, case] if emitter.enum_case(owner, case).is_some() => {
                let generic = self
                    .bundle
                    .ir
                    .types
                    .iter()
                    .find(|ty| ty.name == *owner)
                    .is_some_and(|ty| !ty.type_params.is_empty())
                    .then_some("<>")
                    .unwrap_or("");
                Some(format!(
                    "new {}.{}{generic}({joined})",
                    self.names.named_type(owner),
                    java_type_name(case)
                ))
            }
            [owner]
                if matches!(owner.as_str(), "Pair" | "Entry" | "Indexed" | "Zipped")
                    && !self.declares_type(owner) =>
            {
                Some(format!("new lume.core.{owner}<>({joined})"))
            }
            [owner] if owner == "Vector" => Some(format!("lume.core.LumeVector.of({joined})")),
            [owner] if owner == "LinkedList" => {
                Some(format!("lume.core.LumeLinkedList.of({joined})"))
            }
            [owner] if owner == "Map" => {
                if emitted.is_empty() {
                    Some("lume.core.LumeMap.empty()".to_string())
                } else {
                    Some(format!("lume.core.LumeMap.fromParts({joined})"))
                }
            }
            [owner] if owner == "Set" => Some(if emitted.is_empty() {
                "lume.core.LumeSet.empty()".to_string()
            } else {
                format!("lume.core.LumeSet.from(lume.core.LumeVector.of({joined}))")
            }),
            [owner] if owner == "Range" && matches!(emitted.len(), 2 | 3) => {
                Some(format!("new lume.core.IntRange({joined})"))
            }
            [owner] if owner == "IntRange" && emitted.len() == 3 => {
                Some(format!("new lume.core.IntRange({joined})"))
            }
            [owner, method]
                if owner == "Math"
                    && matches!(method.as_str(), "min" | "max")
                    && emitted.len() == 2 =>
            {
                Some(format!("java.lang.Math.{method}({joined})"))
            }
            [owner, method]
                if owner == "File"
                    && matches!(
                        method.as_str(),
                        "readBytes" | "readText" | "open" | "openText"
                    ) =>
            {
                Some(format!("lume.core.LumeFile.{method}({joined})"))
            }
            [owner, method]
                if owner == "Regex"
                    && self.names.has_native_regex()
                    && matches!(method.as_str(), "compile" | "escape") =>
            {
                Some(format!("lume.core.LumeRegex.{method}({joined})"))
            }
            [owner]
                if self.names.is_java_type(owner) || emitter.is_lume_constructible_type(owner) =>
            {
                let is_external = self.names.is_java_type(owner);
                let (generic, mut emitted) = if is_external {
                    (self.names.java_constructor_type_args(owner), emitted)
                } else {
                    (
                        emitter.lume_constructor_type_args(owner),
                        self.complete_shape_positional_args(owner, &emitted)?,
                    )
                };
                if let ir::Callee::Named {
                    construction_types, ..
                } = &call.callee
                    && !construction_types.is_empty()
                    && (!is_external || self.names.java_retained_type_arguments.contains(owner))
                {
                    let function = self.bundle.ir.function(call.function)?;
                    let evidence = construction_types
                        .iter()
                        .map(|arg| self.emit_lowered_type_evidence(function, arg))
                        .collect::<Option<Vec<_>>>()?;
                    emitted.insert(0, java_constructor_type_evidence(evidence));
                }
                Some(format!(
                    "new {}{generic}({})",
                    self.names.named_type(owner),
                    emitted.join(", ")
                ))
            }
            [owner, method] if self.names.is_java_single_type(owner) => Some(format!(
                "{}.INSTANCE.{}({joined})",
                self.names.named_type(owner),
                java_member_name(method)
            )),
            [owner, method] if self.names.is_java_type(owner) => Some(format!(
                "{}.{}({joined})",
                self.names.named_type(owner),
                java_member_name(method)
            )),
            [owner, method] if emitter.is_lume_single_type(owner) => Some(format!(
                "{}.INSTANCE.{}({joined})",
                self.names.named_type(owner),
                java_member_name(method)
            )),
            _ => None,
        }
    }

    fn emit_source_intrinsic_call(
        &self,
        intrinsic: &ir::Intrinsic,
        args: &[core::CallArg],
        call: &ir::SourceCall,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let ordered_args = self.ordered_source_args(args, call)?;
        let emitted = ordered_args
            .iter()
            .enumerate()
            .map(|(index, arg)| {
                if matches!(intrinsic, ir::Intrinsic::Ensure) && index == 1 {
                    let spec = call.param_specs.get(index)?.as_ref()?;
                    self.emit_expr_against(&arg.value, bindings, &spec.ty)
                } else {
                    self.emit_call_arg(arg, bindings)
                }
            })
            .collect::<Option<Vec<_>>>()?;

        match intrinsic {
            ir::Intrinsic::ProgramArgs if emitted.is_empty() => {
                Some("lume.core.LumeRuntime.args()".to_string())
            }
            ir::Intrinsic::ProgramEnv if emitted.is_empty() => {
                Some("lume.core.LumeRuntime.env()".to_string())
            }
            ir::Intrinsic::Print => Some(format!(
                "lume.core.LumeRuntime.print({})",
                emitted.join(", ")
            )),
            ir::Intrinsic::Println => Some(format!(
                "lume.core.LumeRuntime.println({})",
                emitted.join(", ")
            )),
            ir::Intrinsic::Printf => Some(format!(
                "lume.core.LumeRuntime.printf({})",
                emitted.join(", ")
            )),
            ir::Intrinsic::Panic => Some(format!(
                "lume.core.LumePanic.panic({})",
                emitted
                    .first()
                    .cloned()
                    .unwrap_or_else(|| java_string_literal("panic"))
            )),
            ir::Intrinsic::Assert => {
                let condition = emitted.first()?;
                let message = emitted
                    .get(1)
                    .cloned()
                    .unwrap_or_else(|| java_string_literal(crate::DEFAULT_ASSERT_MESSAGE));
                Some(format!(
                    "lume.core.LumeRuntime.assertTrue({condition}, {message})"
                ))
            }
            ir::Intrinsic::Ensure if emitted.len() == 2 => Some(format!(
                "lume.core.LumeRuntime.ensure({}, {})",
                emitted[0], emitted[1]
            )),
            ir::Intrinsic::Identity if emitted.len() == 1 => emitted.first().cloned(),
            _ => None,
        }
    }

    fn source_call(&self, span: crate::source::Span) -> Option<&ir::SourceCall> {
        self.bundle
            .ir
            .source_calls
            .iter()
            .find(|call| call.function == self.function.id && call.span == span)
            .or_else(|| {
                let mut matches = self
                    .bundle
                    .ir
                    .source_calls
                    .iter()
                    .filter(|call| call.span == span);
                let call = matches.next()?;
                matches.next().is_none().then_some(call)
            })
    }

    fn source_expr_type(&self, span: crate::source::Span) -> Option<ir::Type> {
        self.bundle
            .ir
            .source_exprs
            .iter()
            .find(|source| source.function == self.function.id && source.span == span)
            .or_else(|| {
                let mut matches = self
                    .bundle
                    .ir
                    .source_exprs
                    .iter()
                    .filter(|source| source.span == span);
                let source = matches.next()?;
                matches.next().is_none().then_some(source)
            })
            .filter(|source| !matches!(source.ty, ir::Type::Unknown))
            .map(|source| source.ty.clone())
    }

    fn source_expr_expected(&self, span: crate::source::Span) -> Option<ir::Type> {
        self.bundle
            .ir
            .source_exprs
            .iter()
            .find(|source| source.function == self.function.id && source.span == span)
            .or_else(|| {
                let mut matches = self
                    .bundle
                    .ir
                    .source_exprs
                    .iter()
                    .filter(|source| source.span == span);
                let source = matches.next()?;
                matches.next().is_none().then_some(source)
            })
            .and_then(|source| source.expected.clone())
    }

    fn ordered_source_args<'call>(
        &self,
        args: &'call [core::CallArg],
        call: &ir::SourceCall,
    ) -> Option<Vec<&'call core::CallArg>> {
        call.ordered_arg_spans
            .iter()
            .zip(&call.ordered_arg_names)
            .map(|(span, name)| {
                args.iter()
                    .find(|arg| arg.span == *span && arg.name == *name)
                    .or_else(|| find_source_call_arg(args, *span))
            })
            .collect()
    }

    fn emit_resolved_member_call(
        &self,
        receiver: &core::Expr,
        name: &str,
        args: &[core::CallArg],
        span: crate::source::Span,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let call = self.source_call(span).or_else(|| {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!("readable java has no resolved call metadata for member '{name}'");
            }
            None
        })?;
        let ir::Callee::Method {
            receiver: lowered_receiver,
            method,
        } = &call.callee
        else {
            return None;
        };
        if method != name {
            return None;
        }
        let resolved_function = self
            .bundle
            .ir
            .function(call.function)
            .unwrap_or(self.function);
        let receiver_ty = self
            .expr_type(receiver, bindings)
            .filter(|ty| !matches!(ty, ir::Type::Unknown))
            .or_else(|| {
                // Callback receiver operands belong to the lowered callback's locals.
                JavaIrSupport::new(self.bundle, resolved_function, self.names)
                    .operand_type(lowered_receiver)
            });
        let java_method = self.java_instance_method_name(receiver, name, bindings);
        let ordered_args = self.ordered_source_args(args, call).or_else(|| {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!(
                    "readable java cannot order source arguments for member '{name}': source={:?}, lowered={:?}",
                    args.iter().map(|arg| arg.span).collect::<Vec<_>>(),
                    call.ordered_arg_spans
                );
            }
            None
        })?;
        let native_signature = receiver_ty.as_ref().and_then(|receiver| {
            self.names
                .native_method_signature(receiver, method, call.lowered_args.len())
        });
        if native_signature
            .as_ref()
            .is_some_and(|signature| signature.variadic)
            && matches!(
                receiver_ty.as_ref(),
                Some(ir::Type::Named { name: owner, .. })
                    if matches!((owner.as_str(), method.as_str()),
                        ("ClassType" | "ShapeType" | "UnionAlternative", "construct")
                            | ("Method", "call"))
            )
        {
            // Reflection runtime entrypoints use Java Object..., not Lume vector packing.
            let mut args = ordered_args
                .iter()
                .map(|arg| self.emit_call_arg(arg, bindings))
                .collect::<Option<Vec<_>>>()?;
            args.extend(self.emit_source_reified_evidence(call, call.reified_arg_count)?);
            return Some(format_java_instance_call(
                &self.emit_receiver_expr(receiver, bindings)?,
                &java_method,
                &args,
            ));
        }
        let param_specs = JavaIrSupport::new(self.bundle, resolved_function, self.names)
            .method_param_specs_for_receiver(lowered_receiver, method, &call.lowered_args)
            .or_else(|| {
                if call.param_specs.is_empty() {
                    return None;
                }
                call.param_specs
                    .iter()
                    .map(|spec| {
                        let spec = spec.as_ref()?;
                        Some(JavaParamSpec {
                            name: spec.name.clone(),
                            ty: spec.ty.clone(),
                            variadic: spec.variadic,
                            default: spec.default.clone(),
                            coercion: None,
                        })
                    })
                    .collect::<Option<Vec<_>>>()
            });
        let Some(mut param_specs) = param_specs else {
            let mut emitted_args = ordered_args
                .iter()
                .map(|arg| self.emit_call_arg(arg, bindings))
                .collect::<Option<Vec<_>>>()?;
            emitted_args.extend(self.emit_source_reified_evidence(call, call.reified_arg_count)?);
            let receiver_expr = self.emit_receiver_expr(receiver, bindings)?;
            if let Some(call) = format_java_intrinsic_member_call(
                receiver_ty.as_ref(),
                &receiver_expr,
                name,
                &emitted_args,
            ) {
                return Some(call);
            }
            return Some(format_java_instance_call(
                &receiver_expr,
                &java_method,
                &emitted_args,
            ));
        };
        let native_call = native_signature.is_some();
        for (spec, source_spec) in param_specs.iter_mut().zip(call.param_specs.iter()) {
            if let Some(source_spec) = source_spec
                && !matches!(source_spec.ty, ir::Type::Unknown)
            {
                spec.ty = source_spec.ty.clone();
            }
            if native_call {
                spec.ty = java_native_param_type(spec.ty.clone());
            }
        }
        let source_param_count = if call.param_specs.is_empty() {
            ordered_args.len()
        } else {
            call.param_specs.len()
        };
        let metadata_evidence_count = param_specs.len().saturating_sub(source_param_count);
        let evidence_count = metadata_evidence_count.max(call.reified_arg_count);
        if name == "fold"
            && ordered_args.len() == 2
            && let Some(accumulator_ty) = self.expr_type(&ordered_args[0].value, bindings)
            && let Some(first) = param_specs.first_mut()
        {
            first.ty = accumulator_ty.clone();
            if let Some(second) = param_specs.get_mut(1)
                && let ir::Type::Function { params, ret } = &mut second.ty
                && params.len() == 2
            {
                params[0] = accumulator_ty.clone();
                *ret = Box::new(accumulator_ty);
            }
        }
        let source_param_specs =
            &param_specs[..param_specs.len().saturating_sub(metadata_evidence_count)];
        if source_param_specs.is_empty() && !ordered_args.is_empty() {
            return None;
        }
        if evidence_count == 0
            && source_param_specs.len() == ordered_args.len()
            && source_param_specs
                .iter()
                .all(|spec| !spec.variadic && spec.coercion.is_none())
        {
            let mut emitted_args = Vec::with_capacity(ordered_args.len());
            for (index, (arg, spec)) in ordered_args.iter().zip(source_param_specs).enumerate() {
                let value = self
                    .emit_source_arg_for_param_spec(arg, bindings, spec)
                    .or_else(|| {
                        if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                            eprintln!(
                                "readable java cannot emit argument {index} for member '{name}': span={:?}, target={:?}",
                                arg.span, spec.ty
                            );
                        }
                        None
                    })?;
                emitted_args.push(value);
            }
            let receiver_expr = self.emit_receiver_expr(receiver, bindings)?;
            if let Some(call) = format_java_intrinsic_member_call(
                receiver_ty.as_ref(),
                &receiver_expr,
                name,
                &emitted_args,
            ) {
                return Some(call);
            }
            return Some(format_java_instance_call(
                &receiver_expr,
                &java_method,
                &emitted_args,
            ));
        }
        let mut args = self
            .emit_source_args_for_param_specs(&ordered_args, source_param_specs, bindings)
            .or_else(|| {
                if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                    eprintln!(
                        "readable java cannot emit source arguments for member '{name}': specs={source_param_specs:?}"
                    );
                }
                None
            })?;
        let evidence = self
            .emit_source_reified_evidence(call, evidence_count)
            .or_else(|| {
                if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                    eprintln!(
                        "readable java cannot emit {evidence_count} reified arguments for member '{name}': lowered={:?}",
                        call.lowered_args
                    );
                }
                None
            })?;
        args.extend(evidence);
        let receiver_expr = self.emit_receiver_expr(receiver, bindings).or_else(|| {
            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                eprintln!("readable java cannot emit receiver for member '{name}': {receiver:?}");
            }
            None
        })?;
        if let Some(call) =
            format_java_intrinsic_member_call(receiver_ty.as_ref(), &receiver_expr, name, &args)
        {
            return Some(call);
        }
        Some(format_java_instance_call(
            &receiver_expr,
            &java_method,
            &args,
        ))
    }

    fn java_instance_method_name(
        &self,
        receiver: &core::Expr,
        name: &str,
        bindings: &HashMap<String, String>,
    ) -> String {
        if self.is_java_string_receiver(receiver, bindings) {
            match name {
                "trimLeft" => return "stripLeading".to_string(),
                "trimRight" => return "stripTrailing".to_string(),
                "toLower" => return "toLowerCase".to_string(),
                "toUpper" => return "toUpperCase".to_string(),
                "replaceFirstRegex" => return "replaceFirst".to_string(),
                "replaceAllRegex" => return "replaceAll".to_string(),
                _ => {}
            }
        }
        java_member_name(name)
    }

    fn is_java_string_receiver(
        &self,
        receiver: &core::Expr,
        bindings: &HashMap<String, String>,
    ) -> bool {
        self.expr_type(receiver, bindings)
            .as_ref()
            .is_some_and(|ty| {
                type_is_named_or_primitive(ty, "Str", |ty| matches!(ty, ir::Type::Str))
            })
    }

    fn emit_source_arg_for_param_spec(
        &self,
        arg: &core::CallArg,
        bindings: &HashMap<String, String>,
        spec: &JavaParamSpec,
    ) -> Option<String> {
        let source = match &arg.value {
            core::Expr::Spread { value, .. } => value.as_ref(),
            value => value,
        };
        let actual_ty = match source {
            core::Expr::Lambda {
                params, body, span, ..
            } => {
                let inferred = self
                    .infer_lambda_type(params, body, *span, bindings, &spec.ty)
                    .or_else(|| self.expr_type(source, bindings));
                let inferred_ret = self
                    .source_expr_type(body.span())
                    .or_else(|| self.expr_type(body, bindings));
                match (inferred, inferred_ret) {
                    (Some(ir::Type::Function { params, ret }), Some(inferred_ret))
                        if matches!(ret.as_ref(), ir::Type::Unknown) =>
                    {
                        Some(ir::Type::Function {
                            params,
                            ret: Box::new(inferred_ret),
                        })
                    }
                    (inferred, _) => inferred,
                }
            }
            _ => self.expr_type(source, bindings),
        };
        let target_ty = actual_ty
            .map(|actual| refine_java_expected_type(&spec.ty, &actual))
            .unwrap_or_else(|| spec.ty.clone());
        let value = self
                .emit_expr_against(source, bindings, &target_ty)
                .or_else(|| {
                    if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                        eprintln!(
                            "readable java cannot emit source argument {source:?} against {target_ty:?}",
                        );
                    }
                    None
                })?;
        if matches!(source, core::Expr::Lambda { .. })
            && matches!(target_ty, ir::Type::Function { .. })
        {
            return Some(format!(
                "(({}) ({value}))",
                self.names.value_type(&target_ty)
            ));
        }
        let emitter = JavaIrSupport::new(self.bundle, self.function, self.names);
        let value =
            emitter.coerce_to_target_type(value, self.expr_type(source, bindings), &target_ty);
        Some(coerce_to_java_primitive(value, spec.coercion))
    }

    fn emit_source_args_for_param_specs(
        &self,
        args: &[&core::CallArg],
        specs: &[JavaParamSpec],
        bindings: &HashMap<String, String>,
    ) -> Option<Vec<String>> {
        let Some(variadic_index) = specs.iter().position(|spec| spec.variadic) else {
            let mut emitted = Vec::with_capacity(specs.len());
            let mut arg_index = 0usize;
            for spec in specs {
                let arg = args.get(arg_index).copied();
                let consumes_arg = arg.is_some_and(|arg| {
                    arg.name.is_none() || spec.name.as_deref() == arg.name.as_deref()
                });
                if consumes_arg {
                    emitted.push(self.emit_source_arg_for_param_spec(
                        arg.expect("checked source argument"),
                        bindings,
                        spec,
                    )?);
                    arg_index += 1;
                } else {
                    emitted.push(java_constant(spec.default.as_ref()?));
                }
            }
            return (arg_index == args.len()).then_some(emitted);
        };

        let mut emitted = Vec::with_capacity(specs.len());
        let mut arg_index = 0usize;
        for spec in specs.iter().take(variadic_index) {
            let arg = args.get(arg_index).copied();
            let consumes_arg = arg.is_some_and(|arg| {
                arg.name.is_none() || spec.name.as_deref() == arg.name.as_deref()
            });
            if consumes_arg {
                emitted.push(self.emit_source_arg_for_param_spec(
                    arg.expect("checked source argument"),
                    bindings,
                    spec,
                )?);
                arg_index += 1;
            } else {
                emitted.push(java_constant(spec.default.as_ref()?));
            }
        }
        let variadic = specs.get(variadic_index)?;
        let rest = &args[arg_index..];
        if rest.is_empty() {
            emitted.push(
                variadic
                    .default
                    .as_ref()
                    .map(java_constant)
                    .unwrap_or_else(|| "lume.core.LumeVector.of()".to_string()),
            );
            return Some(emitted);
        }

        if rest.len() == 1 {
            let arg = rest[0];
            let value = match &arg.value {
                core::Expr::Spread { value, .. } => value.as_ref(),
                value => value,
            };
            if matches!(arg.value, core::Expr::Spread { .. })
                || (arg.name.is_some() && arg.name == variadic.name)
                || self.expr_type(value, bindings).as_ref() == Some(&variadic.ty)
            {
                emitted.push(self.emit_source_arg_for_param_spec(arg, bindings, variadic)?);
                return Some(emitted);
            }
        }

        let element_ty = variadic_element_type(&variadic.ty)?;
        let has_spread = rest
            .iter()
            .any(|arg| matches!(arg.value, core::Expr::Spread { .. }));
        if !has_spread {
            let items = rest
                .iter()
                .map(|arg| {
                    self.emit_expr_against(&arg.value, bindings, element_ty)
                        .or_else(|| {
                            if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
                                eprintln!(
                                    "readable java cannot emit variadic argument {:?} against {element_ty:?}",
                                    arg.value
                                );
                            }
                            None
                        })
                })
                .collect::<Option<Vec<_>>>()?;
            emitted.push(format!("lume.core.LumeVector.of({})", items.join(", ")));
            return Some(emitted);
        }

        let mut packed = format!(
            "lume.core.LumeVector.<{}>empty()",
            self.names.value_type(element_ty)
        );
        for arg in rest {
            packed = match &arg.value {
                core::Expr::Spread { value, .. } => format!(
                    "{packed}.addAll({})",
                    self.emit_expr_against(value, bindings, &variadic.ty)?
                ),
                value => format!(
                    "{packed}.add({})",
                    self.emit_expr_against(value, bindings, element_ty)?
                ),
            };
        }
        emitted.push(packed);
        Some(emitted)
    }

    fn emit_source_reified_evidence(
        &self,
        call: &ir::SourceCall,
        count: usize,
    ) -> Option<Vec<String>> {
        if count == 0 {
            return Some(Vec::new());
        }
        let resolved_function = self
            .bundle
            .ir
            .function(call.function)
            .unwrap_or(self.function);
        call.lowered_args
            .iter()
            .rev()
            .take(count)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|operand| self.emit_lowered_type_evidence(resolved_function, operand))
            .collect()
    }

    fn emit_lowered_type_evidence(
        &self,
        function: &ir::Function,
        operand: &ir::Operand,
    ) -> Option<String> {
        let emitter = JavaIrSupport::new(self.bundle, function, self.names);
        if let Some(local_id) = operand_local_id(operand) {
            if let Some(local) = function.locals.get(local_id.0)
                && is_reified_type_param_local(&local.name)
            {
                return Some(java_local_name(function, local));
            }
            if let Some((ty, evidence)) = function
                .blocks
                .iter()
                .flat_map(|block| &block.statements)
                .find_map(|statement| match &statement.kind {
                    ir::StatementKind::Assign {
                        target: ir::Place::Local(id),
                        value: ir::RValue::TypeOf { ty, evidence },
                    } if *id == local_id => Some((ty, evidence)),
                    _ => None,
                })
            {
                let evidence = evidence
                    .iter()
                    .map(|item| Some((item.name.clone(), emitter.emit_operand(&item.value)?)))
                    .collect::<Option<HashMap<_, _>>>()?;
                return Some(type_value_expr_with_evidence(ty, self.names, &evidence));
            }
        }
        emitter.emit_operand(operand)
    }

    fn emit_call_arg(
        &self,
        arg: &core::CallArg,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        match &arg.value {
            core::Expr::Spread { value, .. } => self.emit_expr(value, bindings),
            _ => self.emit_expr(&arg.value, bindings),
        }
    }

    fn emit_core_enum_case(&self, case: &str, args: &[String]) -> Option<String> {
        let owner = core_enum_case_owner(case)?;
        if case == "None" {
            return args
                .is_empty()
                .then(|| "lume.core.Option.None.instance()".to_string());
        }
        if matches!(owner, "SeekFrom" | "Rounding") {
            return args
                .is_empty()
                .then(|| format!("lume.core.{owner}.{}.INSTANCE", java_type_name(case)));
        }
        if owner == "FileError" {
            return Some(format!(
                "new lume.core.FileError.{}({})",
                java_type_name(case),
                args.join(", ")
            ));
        }
        Some(format!(
            "new lume.core.{}.{}<>({})",
            java_type_name(owner),
            java_type_name(case),
            args.join(", ")
        ))
    }

    fn emit_option_wrap_expr(
        &self,
        value: &core::Expr,
        bindings: &HashMap<String, String>,
        expected: &ir::Type,
    ) -> Option<String> {
        let ir::Type::Named { name, args } = expected else {
            return None;
        };
        if name != "Option" || args.len() != 1 {
            return None;
        }
        let value = self.emit_expr_against(value, bindings, &args[0])?;
        self.emit_core_enum_case("Some", &[value])
    }

    fn param_reference(&self, name: &str) -> Option<String> {
        self.function
            .params
            .iter()
            .filter_map(|param| self.function.locals.get(param.0))
            .find(|local| local.name == name)
            .map(|local| java_local_name(self.function, local))
    }

    fn function_param(&self, name: &str) -> Option<&'a ir::Local> {
        self.function
            .params
            .iter()
            .filter_map(|param| self.function.locals.get(param.0))
            .find(|local| local.name == name && matches!(local.ty, ir::Type::Function { .. }))
    }

    fn expr_type(&self, expr: &core::Expr, bindings: &HashMap<String, String>) -> Option<ir::Type> {
        if let Some(ty) = java_numeric_limit_type(expr) {
            return Some(ty);
        }
        if matches!(expr, core::Expr::Identifier { name, .. } if name == "this") {
            // Inside an alternative's own method `this` is the narrowed
            // alternative, not the whole union.
            if let Some(local) = self.function.locals.iter().find(|local| {
                matches!(local.kind, ir::LocalKind::Capture | ir::LocalKind::Param)
                    && local.name == "this"
            }) && matches!(&local.ty, ir::Type::Named { name, .. } if enum_case_view_parts(name).is_some())
            {
                return Some(local.ty.clone());
            }
            return self.owner.map(|owner| ir::Type::Named {
                name: owner.name.clone(),
                args: owner
                    .type_params
                    .iter()
                    .map(|param| ir::Type::TypeParam(param.clone()))
                    .collect(),
            });
        }
        if matches!(
            expr,
            core::Expr::Member { receiver, name, .. }
                if name == "args"
                    && matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "OS")
        ) {
            return Some(ir::Type::list(ir::Type::Str));
        }
        if matches!(
            expr,
            core::Expr::Member { receiver, name, .. }
                if name == "env"
                    && matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "OS")
        ) {
            return Some(ir::Type::Named {
                name: "Map".to_string(),
                args: vec![ir::Type::Str, ir::Type::Str],
            });
        }
        if let Some(segments) = source_member_segments(expr) {
            let name = segments.join(".");
            if self.bundle.ir.types.iter().any(|ty| ty.name == name) {
                return Some(ir::Type::named(name));
            }
        }
        if let core::Expr::Identifier { name, .. } = expr {
            if let Some(local) = bindings.get(name).and_then(|reference| {
                self.function
                    .locals
                    .iter()
                    .find(|local| java_local_name(self.function, local) == *reference)
            }) {
                if !matches!(local.ty, ir::Type::Unknown) {
                    return Some(local.ty.clone());
                }
                let support = JavaIrSupport::new(self.bundle, self.function, self.names);
                if let Some(ty) = support
                    .place_type(&ir::Place::Local(local.id))
                    .filter(|ty| !matches!(ty, ir::Type::Unknown))
                {
                    return Some(ty);
                }
            }
        }
        if let core::Expr::Member { receiver, name, .. } = expr {
            let receiver_ty = self.expr_type(receiver, bindings)?;
            let support = JavaIrSupport::new(self.bundle, self.function, self.names);
            if let Some(ty) = support.field_type(&receiver_ty, name) {
                return Some(ty);
            }
            if support.type_has_getter_for_receiver(&receiver_ty, name) {
                return support.getter_return_type_for_receiver(&receiver_ty, name);
            }
        }
        self.bundle
            .ir
            .source_exprs
            .iter()
            .find(|source| source.function == self.function.id && source.span == expr.span())
            .or_else(|| {
                let mut matches = self
                    .bundle
                    .ir
                    .source_exprs
                    .iter()
                    .filter(|source| source.span == expr.span());
                let source = matches.next()?;
                matches.next().is_none().then_some(source)
            })
            .filter(|source| !matches!(source.ty, ir::Type::Unknown))
            .map(|source| source.ty.clone())
            .or_else(|| self.source_call_return_type(expr.span()))
            .or_else(|| match expr {
                core::Expr::Bool { .. } => Some(ir::Type::Bool),
                core::Expr::Integer { .. } => Some(ir::Type::Int),
                core::Expr::Float { .. } => Some(ir::Type::Float),
                core::Expr::Decimal { .. } => Some(ir::Type::named("Decimal")),
                core::Expr::String { .. } => Some(ir::Type::Str),
                core::Expr::Unit { .. } => Some(ir::Type::Unit),
                core::Expr::Unary { op: ast::UnaryOp::UnsafeExtract, expr, .. } => {
                    lifted_success_type(&self.expr_type(expr, bindings)?)
                }
                core::Expr::Unary { expr, .. } => self.expr_type(expr, bindings),
                core::Expr::Member { receiver, name, .. }
                    if matches!(receiver.as_ref(), core::Expr::Identifier { name, .. } if name == "this") =>
                {
                    self.owner.and_then(|owner| {
                        owner
                            .fields
                            .iter()
                            .find(|field| field.name == *name)
                        .map(|field| field.ty.clone())
                    })
                }
                core::Expr::Member { receiver, name, .. } => {
                    let receiver_ty = self.expr_type(receiver, bindings)?;
                    let support = JavaIrSupport::new(self.bundle, self.function, self.names);
                    support
                        .field_type(&receiver_ty, name)
                        .or_else(|| support.getter_return_type_for_receiver(&receiver_ty, name))
                }
                core::Expr::Call { callee, args, .. } => {
                    if let Some(ir::Type::Function { ret, .. }) = self.expr_type(callee, bindings) {
                        return Some(*ret);
                    }
                    if let core::Expr::Identifier { name, .. } = callee.as_ref()
                        && !self.declares_type(name)
                        && let Some(ty) = ambient_shape_construction_type(name, args, |arg| {
                            self.expr_type(arg, bindings)
                        })
                    {
                        return Some(ty);
                    }
                    let core::Expr::Member { receiver, name, .. } = callee.as_ref() else {
                        return None;
                    };
                    let receiver_ty = self.expr_type(receiver, bindings)?;
                    if let Some(ret) = builtin_method_return_type(&receiver_ty, name, args.len(), self.names) {
                        return Some(ret);
                    }
                    let ir::Type::Named {
                        name: receiver_name,
                        args: receiver_args,
                    } = receiver_ty
                    else {
                        return None;
                    };
                    let emitter = JavaIrSupport::new(self.bundle, self.function, self.names);
                    let ret = emitter.type_method_return_type(&receiver_name, name, args.len())?;
                    Some(emitter.substitute_receiver_type_args(
                        &receiver_name,
                        &receiver_args,
                        &ret,
                    ))
                }
                core::Expr::Identifier { name, .. } => self
                    .function
                    .params
                    .iter()
                    .filter_map(|param| self.function.locals.get(param.0))
                    .find(|local| local.name == *name)
                    .map(|local| local.ty.clone())
                    .or_else(|| {
                        let reference = bindings.get(name)?;
                        self.function
                            .locals
                            .iter()
                            .find(|local| java_local_name(self.function, local) == *reference)
                            .map(|local| local.ty.clone())
                    })
                    .or_else(|| {
                        self.owner.and_then(|owner| {
                            owner
                                .fields
                                .iter()
                                .find(|field| field.name == *name)
                                .map(|field| field.ty.clone())
                        })
                    }),
                _ => None,
            })
    }

    fn source_call_return_type(&self, span: crate::source::Span) -> Option<ir::Type> {
        let call = self.source_call(span)?;
        let resolved_function = self
            .bundle
            .ir
            .function(call.function)
            .unwrap_or(self.function);
        let emitter = JavaIrSupport::new(self.bundle, resolved_function, self.names);
        match &call.callee {
            ir::Callee::Direct(id) => self
                .bundle
                .ir
                .function(*id)
                .map(|function| function.return_ty.clone()),
            ir::Callee::Method { receiver, method } => {
                emitter.method_return_type_for_receiver(receiver, method, call.lowered_args.len())
            }
            ir::Callee::Named { path, .. } => {
                emitter.named_runtime_call_return_type(path, call.lowered_args.len())
            }
            ir::Callee::Intrinsic(ir::Intrinsic::Identity) => call
                .lowered_args
                .first()
                .and_then(|arg| emitter.operand_type(arg)),
            ir::Callee::Intrinsic(ir::Intrinsic::ProgramArgs) => {
                Some(ir::Type::list(ir::Type::Str))
            }
            ir::Callee::Intrinsic(ir::Intrinsic::ProgramEnv) => Some(ir::Type::Named {
                name: "Map".to_string(),
                args: vec![ir::Type::Str, ir::Type::Str],
            }),
            ir::Callee::Intrinsic(
                ir::Intrinsic::Print
                | ir::Intrinsic::Println
                | ir::Intrinsic::Printf
                | ir::Intrinsic::Assert,
            ) => Some(ir::Type::Unit),
            ir::Callee::Intrinsic(ir::Intrinsic::Ensure) => Some(ir::Type::Named {
                name: "Result".to_string(),
                args: vec![ir::Type::Unit, ir::Type::Unknown],
            }),
            _ => None,
        }
    }

    fn expr_type_with_binding_types(
        &self,
        expr: &core::Expr,
        bindings: &HashMap<String, String>,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<ir::Type> {
        if let Some(ty) = self
            .expr_type(expr, bindings)
            .filter(|ty| !matches!(ty, ir::Type::Unknown))
        {
            return Some(ty);
        }
        match expr {
            core::Expr::Identifier { name, .. } => binding_types.get(name).cloned(),
            core::Expr::Call { callee, args, .. } => {
                if let core::Expr::Identifier { name, .. } = callee.as_ref()
                    && !self.declares_type(name)
                    && let Some(ty) = ambient_shape_construction_type(name, args, |arg| {
                        self.expr_type_with_binding_types(arg, bindings, binding_types)
                    })
                {
                    return Some(ty);
                }
                let member = match callee.as_ref() {
                    core::Expr::Member { .. } => callee.as_ref(),
                    core::Expr::Index { receiver, .. }
                        if matches!(receiver.as_ref(), core::Expr::Member { .. }) =>
                    {
                        receiver.as_ref()
                    }
                    _ => return None,
                };
                let core::Expr::Member { receiver, name, .. } = member else {
                    unreachable!();
                };
                let receiver_ty =
                    self.expr_type_with_binding_types(receiver, bindings, binding_types)?;
                if let Some(ret) =
                    builtin_method_return_type(&receiver_ty, name, args.len(), self.names)
                {
                    return Some(ret);
                }
                let ir::Type::Named {
                    name: receiver_name,
                    args: receiver_args,
                } = receiver_ty
                else {
                    return None;
                };
                let emitter = JavaIrSupport::new(self.bundle, self.function, self.names);
                let ret = emitter
                    .type_method_return_type(&receiver_name, name, args.len())
                    .or_else(|| {
                        self.names
                            .java_method_return_type(&receiver_name, name, args.len())
                    })?;
                Some(emitter.substitute_receiver_type_args(&receiver_name, &receiver_args, &ret))
            }
            // Operands bound by patterns are typed only through `binding_types`,
            // which `expr_type` cannot see.
            core::Expr::Binary {
                left, op, right, ..
            } => match op {
                ast::BinaryOp::Add
                | ast::BinaryOp::Sub
                | ast::BinaryOp::Mul
                | ast::BinaryOp::Div
                | ast::BinaryOp::Mod => {
                    let left = primitive_type(self.expr_type_with_binding_types(
                        left,
                        bindings,
                        binding_types,
                    )?);
                    let right = primitive_type(self.expr_type_with_binding_types(
                        right,
                        bindings,
                        binding_types,
                    )?);
                    match (left, right) {
                        (ir::Type::Str, _) | (_, ir::Type::Str)
                            if matches!(op, ast::BinaryOp::Add) =>
                        {
                            Some(ir::Type::Str)
                        }
                        (ir::Type::Int, ir::Type::Int) => Some(ir::Type::Int),
                        (ir::Type::Float | ir::Type::Int, ir::Type::Float | ir::Type::Int) => {
                            Some(ir::Type::Float)
                        }
                        _ => None,
                    }
                }
                ast::BinaryOp::Eq
                | ast::BinaryOp::NotEq
                | ast::BinaryOp::Less
                | ast::BinaryOp::LessEq
                | ast::BinaryOp::Greater
                | ast::BinaryOp::GreaterEq
                | ast::BinaryOp::And
                | ast::BinaryOp::Or => Some(ir::Type::Bool),
                ast::BinaryOp::Colon => None,
            },
            core::Expr::Unary {
                op: ast::UnaryOp::Neg,
                expr,
                ..
            } => self
                .expr_type_with_binding_types(expr, bindings, binding_types)
                .map(primitive_type),
            core::Expr::Unary {
                op: ast::UnaryOp::Not,
                ..
            } => Some(ir::Type::Bool),
            _ => None,
        }
    }

    fn emit_receiver_expr(
        &self,
        receiver: &core::Expr,
        bindings: &HashMap<String, String>,
    ) -> Option<String> {
        let mut receiver_expr = self.emit_expr(receiver, bindings)?;
        let Some(mut receiver_ty) = self.expr_type(receiver, bindings) else {
            return Some(receiver_expr);
        };

        if let Some(param) = self.type_param_name(&receiver_ty)
            && let Some(bound) = self.generic_bound_for_type_param(param)
        {
            receiver_ty = bound;
        }

        let declared_ty = match receiver {
            core::Expr::Identifier { name, .. } => {
                let reference = bindings
                    .get(name)
                    .cloned()
                    .or_else(|| self.param_reference(name));
                reference.and_then(|reference| {
                    self.function
                        .locals
                        .iter()
                        .find(|local| java_local_name(self.function, local) == reference)
                        .map(|local| local.ty.clone())
                })
            }
            _ => None,
        };
        let receiver_java_type = self.names.value_type(&receiver_ty);
        let needs_cast = declared_ty
            .as_ref()
            .map(|declared| self.names.value_type(declared) != receiver_java_type)
            .unwrap_or_else(|| {
                self.type_param_name(
                    &self
                        .expr_type(receiver, bindings)
                        .unwrap_or(ir::Type::Unknown),
                )
                .is_some()
            });
        if needs_cast && receiver_java_type != "Object" {
            receiver_expr = format!("(({receiver_java_type}) {receiver_expr})");
        }
        Some(receiver_expr)
    }

    fn emit_inline_block(
        &self,
        block: &core::Block,
        mut bindings: HashMap<String, String>,
        mut binding_types: HashMap<String, ir::Type>,
        returns_tail: bool,
    ) -> Option<String> {
        let mut out = String::from("{\n");
        self.emit_statement_block(
            &mut out,
            block,
            "            ",
            &mut bindings,
            &mut binding_types,
            &mut HashSet::new(),
            returns_tail,
            0,
        )?;
        if returns_tail
            && self.lambda_returns_unit()
            && !matches!(
                block.statements.last(),
                Some(core::Stmt::Return(_) | core::Stmt::Expr(_))
            )
        {
            out.push_str("            return lume.core.LumeUnit.INSTANCE;\n");
        }
        out.push_str("        }");
        Some(out)
    }

    fn lambda_returns_unit(&self) -> bool {
        matches!(self.function.kind, FunctionKind::Lambda)
            && is_java_void_type(&self.function.return_ty)
    }

    fn pattern_binding_expr_type(
        &self,
        expr: &core::Expr,
        binding_types: &HashMap<String, ir::Type>,
    ) -> Option<ir::Type> {
        match expr {
            core::Expr::Identifier { name, .. } => binding_types.get(name).cloned(),
            _ => None,
        }
    }

    fn type_param_name<'ty>(&self, ty: &'ty ir::Type) -> Option<&'ty str> {
        match ty {
            ir::Type::TypeParam(name) => Some(name),
            ir::Type::Named { name, args }
                if args.is_empty()
                    && (self.function.type_params.contains(name)
                        || self
                            .owner
                            .is_some_and(|owner| owner.type_params.contains(name))) =>
            {
                Some(name)
            }
            _ => None,
        }
    }

    fn generic_conditions(&self) -> impl Iterator<Item = &ir::GenericCondition> {
        self.function.generic_conditions.iter().chain(
            self.owner
                .into_iter()
                .flat_map(|owner| owner.generic_conditions.iter()),
        )
    }

    fn generic_bound_for_type_param(&self, name: &str) -> Option<ir::Type> {
        self.generic_conditions()
            .find_map(|condition| match condition {
                ir::GenericCondition::Bound {
                    subject: ir::Type::TypeParam(subject),
                    bound,
                } if subject == name => Some(bound.clone()),
                _ => None,
            })
    }

    fn generic_types_are_equal(&self, left: &ir::Type, right: &ir::Type) -> bool {
        let (Some(left), Some(right)) = (self.type_param_name(left), self.type_param_name(right))
        else {
            return false;
        };
        if left == right {
            return false;
        }
        let mut equivalent = HashSet::from([left.to_string()]);
        loop {
            let mut changed = false;
            for condition in self.generic_conditions() {
                let ir::GenericCondition::Equal { left, right } = condition else {
                    continue;
                };
                let (Some(left), Some(right)) =
                    (self.type_param_name(left), self.type_param_name(right))
                else {
                    continue;
                };
                if equivalent.contains(left) {
                    changed |= equivalent.insert(right.to_string());
                }
                if equivalent.contains(right) {
                    changed |= equivalent.insert(left.to_string());
                }
            }
            if !changed {
                return equivalent.contains(right);
            }
        }
    }
}

struct MatchedCase {
    condition: String,
    bindings: HashMap<String, String>,
    binding_types: HashMap<String, ir::Type>,
}

struct JavaSwitchCase {
    label: String,
    guard: Option<String>,
    total: bool,
    matched: MatchedCase,
}

fn match_case_group_end(cases: &[core::MatchCase], start: usize) -> usize {
    (start + cases[start].remaining_alternatives + 1).min(cases.len())
}

/// Generic arguments carry primitives as `Named` types (`Option[Int]` holds
/// `Named("Int")`); arithmetic typing needs the primitive form.
fn primitive_type(ty: ir::Type) -> ir::Type {
    match &ty {
        ir::Type::Named { name, args } if args.is_empty() => match name.as_str() {
            "Int" => ir::Type::Int,
            "Float" => ir::Type::Float,
            "Str" => ir::Type::Str,
            "Bool" => ir::Type::Bool,
            _ => ty,
        },
        _ => ty,
    }
}

fn expr_is_jump(expr: &core::Expr) -> bool {
    matches!(
        expr,
        core::Expr::Return { .. } | core::Expr::Break { .. } | core::Expr::Continue { .. }
    )
}

fn block_tail_is_jump(block: &core::Block) -> bool {
    match block.statements.last() {
        Some(core::Stmt::Return(_) | core::Stmt::Break(_) | core::Stmt::Continue(_)) => true,
        Some(core::Stmt::Expr(statement)) => expr_is_jump(&statement.expr),
        _ => false,
    }
}

/// A `match` bound to a local needs statement emission when an arm has a block
/// body or exits; the expression form is a `Supplier` lambda, which supports
/// neither.
fn match_needs_statement_form(cases: &[core::MatchCase]) -> bool {
    cases.iter().any(|case| match &case.body {
        core::MatchCaseBody::Block(_) => true,
        core::MatchCaseBody::Expr(expr) => expr_is_jump(expr) || collecting_value(expr),
    })
}

fn collecting_value(expr: &core::Expr) -> bool {
    fn collecting_tail(block: &core::Block) -> bool {
        matches!(block.statements.last(), Some(core::Stmt::Expr(stmt)) if collecting_value(&stmt.expr))
    }
    match expr {
        core::Expr::ForYield { .. } => true,
        core::Expr::Block { body, .. } => collecting_tail(body),
        core::Expr::If {
            then_block,
            else_branch,
            ..
        } => {
            collecting_tail(then_block)
                || match else_branch.as_ref() {
                    core::ElseExprBranch::If(expr) => collecting_value(expr),
                    core::ElseExprBranch::Block(block) => collecting_tail(block),
                }
        }
        core::Expr::Match { cases, .. } => cases.iter().any(|case| match &case.body {
            core::MatchCaseBody::Expr(expr) => collecting_value(expr),
            core::MatchCaseBody::Block(block) => collecting_tail(block),
        }),
        core::Expr::Call { callee, args, .. } => {
            collecting_value(callee)
                || args
                    .iter()
                    .any(|arg| collecting_value(spread_value(&arg.value)))
        }
        core::Expr::ListLiteral { items, .. } | core::Expr::ExprList { items, .. } => items
            .iter()
            .any(|item| collecting_value(spread_value(item))),
        core::Expr::Member { receiver, .. } => collecting_value(receiver),
        core::Expr::Index {
            receiver,
            index,
            explicit_type_args,
            ..
        } => collecting_value(receiver) || explicit_type_args.is_none() && collecting_value(index),
        _ => false,
    }
}

fn spread_value(expr: &core::Expr) -> &core::Expr {
    match expr {
        core::Expr::Spread { value, .. } => value,
        expr => expr,
    }
}

fn spread_value_mut(expr: &mut core::Expr) -> &mut core::Expr {
    match expr {
        core::Expr::Spread { value, .. } => value,
        expr => expr,
    }
}

fn vector_element_type(ty: &ir::Type) -> Option<&ir::Type> {
    match ty {
        ir::Type::Named { name, args } if name == "Vector" || name == "Iterable" => args.first(),
        _ => None,
    }
}

fn java_wildcard_type_args(count: usize) -> String {
    if count == 0 {
        String::new()
    } else {
        format!(
            "<{}>",
            std::iter::repeat_n("?", count)
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

fn push_stub_body(out: &mut String) {
    out.push_str(" {\n");
    out.push_str("        throw new UnsupportedOperationException(\"");
    out.push_str(JAVA_UNSUPPORTED_STUB_MARKER);
    out.push_str("\");\n");
    out.push_str("    }\n");
}

fn emit_field_initializer_constructor_body(
    bundle: &BackendBundle,
    function: &ir::Function,
    names: &JavaNames,
) -> Option<String> {
    structured_source_function_body(bundle, function, names)
}

fn push_class_field_initializer(
    out: &mut String,
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    names: &JavaNames,
) {
    let Some(function) = ty.field_init.and_then(|id| bundle.ir.function(id)) else {
        return;
    };
    let body = structured_source_function_body(bundle, function, names).unwrap_or_else(|| {
        let mut body = String::new();
        push_stub_body(&mut body);
        body
    });
    out.push('\n');
    out.push_str("    private void __lume_field_init()");
    out.push_str(&body);
}

fn push_class_constructors(
    out: &mut String,
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    names: &JavaNames,
) {
    let explicit_constructors = ty
        .methods
        .iter()
        .filter_map(|method_id| bundle.ir.function(*method_id))
        .filter(|function| function.name == "new")
        .collect::<Vec<_>>();
    if !explicit_constructors.is_empty() {
        for constructor in explicit_constructors {
            push_explicit_class_constructor(out, bundle, ty, constructor, names);
        }
        return;
    }
    push_implicit_class_constructors(out, ty, names);
}

fn push_class_mixin_initializer(
    out: &mut String,
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    names: &JavaNames,
) {
    let Some(function) = ty.mixin_init.and_then(|id| bundle.ir.function(id)) else {
        return;
    };
    out.push_str("\n    private void __lume_mixin_init()");
    if let Some(body) = structured_source_function_body(bundle, function, names) {
        out.push_str(&body);
    } else {
        push_stub_body(out);
    }
}

fn push_explicit_class_constructor(
    out: &mut String,
    bundle: &BackendBundle,
    ty: &ir::TypeDef,
    function: &ir::Function,
    names: &JavaNames,
) {
    let generics = !ty.type_params.is_empty();
    let params = java_param_list(function, names, true);
    let visibility = java_member_visibility(function.visibility);
    if generics {
        let args = function
            .params
            .iter()
            .filter_map(|id| function.locals.get(id.0))
            .map(|local| java_local_name(function, local))
            .collect();
        push_erased_constructor(out, ty, visibility, &params, args);
    }
    out.push('\n');
    out.push_str("    ");
    out.push_str(visibility);
    out.push_str(&java_type_name(&ty.name));
    out.push('(');
    out.push_str(&java_constructor_param_list(generics, &params));
    out.push(')');
    let initialization = [
        generics.then_some("this.__lume$type_args = __lume$type_args.clone();"),
        ty.field_init.map(|_| "this.__lume_field_init();"),
        ty.mixin_init.map(|_| "this.__lume_mixin_init();"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("\n        ");
    match structured_source_constructor_body(
        bundle,
        function,
        names,
        (!initialization.is_empty()).then_some(initialization.as_str()),
    ) {
        Some(body) => out.push_str(&body),
        None => push_stub_body(out),
    }
}

fn java_constructor_type_evidence(evidence: impl IntoIterator<Item = String>) -> String {
    format!(
        "new lume.core.LumeType[] {{ {} }}",
        evidence.into_iter().collect::<Vec<_>>().join(", ")
    )
}

fn java_owner_type_argument(receiver: &str, index: usize) -> String {
    format!("lume.core.LumeType.requireArgument({receiver}.__lume$type_args, {index})")
}

fn java_constructor_param_list(generics: bool, params: &str) -> String {
    if !generics {
        params.to_string()
    } else if params.is_empty() {
        "lume.core.LumeType[] __lume$type_args".to_string()
    } else {
        format!("lume.core.LumeType[] __lume$type_args, {params}")
    }
}

fn push_erased_constructor(
    out: &mut String,
    ty: &ir::TypeDef,
    visibility: &str,
    params: &str,
    mut args: Vec<String>,
) {
    args.insert(0, "new lume.core.LumeType[0]".to_string());
    out.push_str(&format!(
        "\n    {visibility}{}({params}) {{\n        this({});\n    }}\n",
        java_type_name(&ty.name),
        args.join(", ")
    ));
}

fn push_implicit_class_constructors(out: &mut String, ty: &ir::TypeDef, names: &JavaNames) {
    let name = java_type_name(&ty.name);
    let has_field_init = ty.field_init.is_some();
    let generics = !ty.type_params.is_empty();
    let public_fields = ty
        .fields
        .iter()
        .filter(|field| !field.from_mixin && field.visibility == Visibility::Default)
        .collect::<Vec<_>>();
    for arity in 0..=public_fields.len() {
        if public_fields[arity..]
            .iter()
            .any(|field| !field.has_initializer)
        {
            continue;
        }
        let params = public_fields[..arity]
            .iter()
            .enumerate()
            .map(|(index, field)| {
                format!(
                    "{} {}",
                    names.value_type(&field.ty),
                    constructor_param_name(field, index)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        if generics {
            let args = public_fields[..arity]
                .iter()
                .enumerate()
                .map(|(index, field)| constructor_param_name(field, index))
                .collect();
            push_erased_constructor(out, ty, "public ", &params, args);
        }
        out.push_str(&format!(
            "\n    public {name}({}",
            java_constructor_param_list(generics, &params)
        ));
        out.push_str(") {\n");
        if generics {
            out.push_str("        this.__lume$type_args = __lume$type_args.clone();\n");
        }
        if has_field_init {
            out.push_str("        this.__lume_field_init();\n");
        }
        for (index, field) in public_fields.iter().take(arity).enumerate() {
            out.push_str("        this.");
            out.push_str(&java_member_name(&field.name));
            out.push_str(" = ");
            out.push_str(&constructor_param_name(field, index));
            out.push_str(";\n");
        }
        if ty.mixin_init.is_some() {
            out.push_str("        this.__lume_mixin_init();\n");
        }
        out.push_str("    }\n");
    }

    if public_fields.iter().any(|field| field.has_initializer) {
        let mut presence_name = "__lume_supplied".to_string();
        while public_fields
            .iter()
            .any(|field| java_member_name(&field.name) == presence_name)
        {
            presence_name.push('_');
        }
        out.push_str(&format!(
            "\n    public {name}({}",
            java_constructor_param_list(generics, &format!("boolean[] {presence_name}"),)
        ));
        for (index, field) in public_fields.iter().enumerate() {
            out.push_str(&format!(
                ", {} {}",
                names.value_type(&field.ty),
                constructor_param_name(field, index)
            ));
        }
        out.push_str(") {\n");
        if generics {
            out.push_str("        this.__lume$type_args = __lume$type_args.clone();\n");
        }
        if has_field_init {
            out.push_str("        this.__lume_field_init();\n");
        }
        for (index, field) in public_fields.iter().enumerate() {
            out.push_str(&format!(
                "        if ({presence_name}[{index}]) this.{} = {};\n",
                java_member_name(&field.name),
                constructor_param_name(field, index)
            ));
        }
        if ty.mixin_init.is_some() {
            out.push_str("        this.__lume_mixin_init();\n");
        }
        out.push_str("    }\n");
    }
}

fn constructor_param_name(field: &ir::Field, _index: usize) -> String {
    java_member_name(&field.name)
}

struct JavaIrSupport<'a> {
    bundle: &'a BackendBundle,
    function: &'a ir::Function,
    names: &'a JavaNames,
    inferred_local_types: HashMap<ir::LocalId, ir::Type>,
}

impl<'a> JavaIrSupport<'a> {
    fn new(bundle: &'a BackendBundle, function: &'a ir::Function, names: &'a JavaNames) -> Self {
        let mut emitter = Self {
            bundle,
            function,
            names,
            inferred_local_types: HashMap::new(),
        };
        emitter.infer_local_types();
        emitter
    }

    fn infer_local_types(&mut self) {
        let mut changed = true;
        while changed {
            changed = false;
            for block in &self.function.blocks {
                for statement in &block.statements {
                    let ir::StatementKind::Assign { target, value } = &statement.kind else {
                        continue;
                    };
                    let ir::Place::Local(local_id) = target else {
                        continue;
                    };
                    let Some(local) = self.function.locals.get(local_id.0) else {
                        continue;
                    };
                    if !matches!(local.ty, ir::Type::Unknown)
                        || self.inferred_local_types.contains_key(local_id)
                    {
                        continue;
                    }
                    let Some(inferred) = self.rvalue_type(value) else {
                        continue;
                    };
                    if matches!(inferred, ir::Type::Unknown) {
                        continue;
                    }
                    if self.type_has_unbound_type_params(&inferred) {
                        continue;
                    }
                    self.inferred_local_types.insert(*local_id, inferred);
                    changed = true;
                }
            }
        }
    }

    fn emit_enum_case_call(
        &self,
        enum_name: &str,
        case_name: &str,
        operands: &[ir::Operand],
    ) -> Option<String> {
        let args = self.emit_operands(operands)?;
        if self.enum_case(enum_name, case_name)?.kind == TypeKind::Object {
            return args.is_empty().then(|| {
                format!(
                    "{}.{}.instance()",
                    self.names.named_type(enum_name),
                    java_type_name(case_name)
                )
            });
        }
        Some(format!(
            "new {}.{}{}({})",
            self.names.named_type(enum_name),
            java_type_name(case_name),
            self.lume_constructor_type_args(enum_name),
            args.join(", ")
        ))
    }

    fn enum_case(&self, enum_name: &str, case_name: &str) -> Option<&ir::EnumCase> {
        self.type_def(enum_name)?
            .enum_cases
            .iter()
            .find(|case| case.name == case_name)
    }

    fn is_lume_constructible_type(&self, name: &str) -> bool {
        self.bundle.ir.types.iter().any(|ty| {
            ty.name == name
                && matches!(ty.kind, TypeKind::Class | TypeKind::Record | TypeKind::Enum)
        })
    }

    fn lume_constructor_type_args(&self, name: &str) -> &'static str {
        if self
            .type_def(name)
            .is_some_and(|ty| !ty.type_params.is_empty())
        {
            "<>"
        } else {
            ""
        }
    }

    fn is_lume_single_type(&self, name: &str) -> bool {
        self.type_def(name)
            .is_some_and(|ty| ty.kind == TypeKind::Object)
    }

    fn emit_anonymous_object(
        &self,
        ty: &ir::Type,
        fields: &[ir::NamedOperand],
        methods: &[ir::AnonymousObjectMethod],
        field_initializers: Option<&[String]>,
    ) -> Option<String> {
        let ir::Type::Named { name, .. } = ty else {
            return None;
        };
        let type_def = self.type_def(name)?;
        let mut out = format!("new {}() {{\n", self.names.named_type(name));

        for (field_index, field) in fields.iter().enumerate() {
            let field_def = type_def
                .fields
                .iter()
                .find(|item| item.name == field.name)?;
            let java_field = format!("__field_{}", java_member_name(&field.name));
            let value = field_initializers
                .and_then(|values| values.get(field_index).cloned())
                .unwrap_or(self.coerce_to_target_type(
                    self.emit_operand(&field.value)?,
                    self.operand_type(&field.value),
                    &field_def.ty,
                ));
            out.push_str("        private final ");
            out.push_str(&self.names.value_type(&field_def.ty));
            out.push(' ');
            out.push_str(&java_field);
            out.push_str(" = ");
            out.push_str(&value);
            out.push_str(";\n\n        @Override\n        public ");
            out.push_str(&self.names.return_type(&field_def.ty));
            out.push(' ');
            out.push_str(&java_member_name(&field.name));
            out.push_str("() { return ");
            out.push_str(&java_field);
            out.push_str("; }\n");
        }

        for method in methods {
            let function = self.bundle.ir.function(method.function)?;
            let capture_overrides =
                self.push_anonymous_interface_capture_fields(&mut out, method, function, None)?;
            out.push_str("        @Override\n        public ");
            push_function_signature_named(&mut out, function, self.names, &method.name);
            let body = structured_source_function_body_with_local_overrides(
                self.bundle,
                function,
                self.names,
                &capture_overrides,
            )?;
            out.push_str(&body);
        }

        out.push_str("    }");
        Some(out)
    }

    fn push_anonymous_interface_capture_fields(
        &self,
        out: &mut String,
        method: &ir::AnonymousObjectMethod,
        function: &ir::Function,
        capture_initializers: Option<&[String]>,
    ) -> Option<HashMap<ir::LocalId, String>> {
        let capture_locals = function
            .locals
            .iter()
            .filter(|local| {
                matches!(local.kind, ir::LocalKind::Capture)
                    && !(matches!(function.kind, ir::FunctionKind::Method { .. })
                        && local.name == "this")
            })
            .collect::<Vec<_>>();
        if capture_locals.len() != method.captures.len() {
            return None;
        }

        let mut overrides = HashMap::new();
        for (index, (local, capture)) in capture_locals.iter().zip(&method.captures).enumerate() {
            let field_name = format!(
                "__capture_{}_{}_{}",
                java_member_name(&method.name),
                local.id.0,
                index
            );
            out.push_str("        private final ");
            out.push_str(&self.local_value_type(&local.ty));
            out.push(' ');
            out.push_str(&field_name);
            out.push_str(" = ");
            if let Some(initializer) = capture_initializers.and_then(|values| values.get(index)) {
                out.push_str(initializer);
            } else {
                out.push_str(&self.emit_capture_initializer(capture)?);
            }
            out.push_str(";\n");
            overrides.insert(local.id, field_name);
        }
        if !capture_locals.is_empty() {
            out.push('\n');
        }
        Some(overrides)
    }

    fn emit_capture_initializer(&self, capture: &ir::Operand) -> Option<String> {
        let local = match capture {
            ir::Operand::Copy(place) | ir::Operand::Move(place) => match place.as_ref() {
                ir::Place::Local(id) => self.function.locals.get(id.0),
                _ => None,
            },
            _ => None,
        };
        if local.is_some_and(|local| local.name == "this") {
            if let ir::FunctionKind::Method { owner } = self.function.kind {
                let owner = self.bundle.ir.types.get(owner.0)?;
                return Some(format!("{}.this", java_type_name(&owner.name)));
            }
        }
        self.emit_operand(capture)
    }

    fn emit_operands(&self, operands: &[ir::Operand]) -> Option<Vec<String>> {
        operands
            .iter()
            .map(|operand| self.emit_operand(operand))
            .collect()
    }

    fn emit_operand(&self, operand: &ir::Operand) -> Option<String> {
        match operand {
            ir::Operand::Copy(place) | ir::Operand::Move(place) => self.emit_place(place),
            ir::Operand::Const(constant) => Some(java_constant(constant)),
        }
    }

    fn emit_place(&self, place: &ir::Place) -> Option<String> {
        match place {
            ir::Place::Local(id) => self
                .function
                .locals
                .get(id.0)
                .map(|local| self.local_reference(local)),
            ir::Place::Global(id) => self
                .bundle
                .ir
                .globals
                .get(id.0)
                .map(|global| java_member_name(&global.name)),
            ir::Place::Field { base, name } => {
                let base_expr = self.emit_operand(base)?;
                if let Some(parameter) = name.strip_prefix(ir::TYPE_METADATA_PREFIX) {
                    let ir::Type::Named { name: owner, .. } = self.operand_type(base)? else {
                        return None;
                    };
                    let def = self.bundle.ir.types.iter().find(|ty| ty.name == owner)?;
                    let index = def.type_params.iter().position(|name| name == parameter)?;
                    return Some(java_owner_type_argument(&base_expr, index));
                }
                match self.operand_type(base) {
                    Some(ir::Type::Named {
                        name: ref type_name,
                        ..
                    }) if (is_core_accessor_backed_type(type_name)
                        && !self.bundle.ir.types.iter().any(|ty| ty.name == *type_name))
                        || self.bundle.ir.types.iter().any(|ty| {
                            ty.name == *type_name
                                && (ty.kind == TypeKind::Interface || is_anonymous_object_type(ty))
                                && ty.fields.iter().any(|field| field.name == *name)
                        }) =>
                    {
                        Some(format!("{base_expr}.{}()", java_member_name(name)))
                    }
                    _ => Some(format!("{base_expr}.{}", java_member_name(name))),
                }
            }
            ir::Place::Index { .. } => self.unsupported("indexed assignment target"),
        }
    }

    fn unsupported<T>(&self, reason: &str) -> Option<T> {
        if std::env::var_os("LUME_JAVA_DEBUG_STUBS").is_some() {
            eprintln!(
                "java backend cannot emit '{}': {reason}",
                self.function.name
            );
        }
        None
    }

    fn place_type(&self, place: &ir::Place) -> Option<ir::Type> {
        match place {
            ir::Place::Local(id) => self
                .inferred_local_types
                .get(id)
                .cloned()
                .or_else(|| self.function.locals.get(id.0).map(|local| local.ty.clone())),
            ir::Place::Global(id) => self
                .bundle
                .ir
                .globals
                .get(id.0)
                .map(|global| global.ty.clone()),
            ir::Place::Field { base, name } => {
                let base_ty = self.operand_type(base)?;
                self.field_type(&base_ty, name)
            }
            ir::Place::Index { base, .. } => {
                let base_ty = self.operand_type(base)?;
                self.index_assignment_type(&base_ty)
            }
        }
    }

    fn operand_type(&self, operand: &ir::Operand) -> Option<ir::Type> {
        match operand {
            ir::Operand::Copy(place) | ir::Operand::Move(place) => self.place_type(place),
            ir::Operand::Const(value) => Some(constant_type(value)),
        }
    }

    fn operand_type_is_variadic_list(&self, operand: &ir::Operand, target_ty: &ir::Type) -> bool {
        let Some(source_ty) = self.operand_type(operand) else {
            return false;
        };
        matches!(
            (&source_ty, target_ty),
            (
                ir::Type::Named {
                    name: source_name,
                    args: source_args,
                },
                ir::Type::Named {
                    name: target_name,
                    args: target_args,
                },
            ) if source_name == "Vector"
                && target_name == "Vector"
                && source_args.len() == target_args.len()
        )
    }

    fn field_type(&self, ty: &ir::Type, field_name: &str) -> Option<ir::Type> {
        match ty {
            ir::Type::Named { name, .. } => self
                .type_def(name)?
                .fields
                .iter()
                .find(|field| field.name == field_name)
                .map(|field| field.ty.clone()),
            ir::Type::Record(fields) => fields
                .iter()
                .find(|field| field.name == field_name)
                .map(|field| field.ty.clone()),
            _ => None,
        }
    }

    fn index_assignment_type(&self, ty: &ir::Type) -> Option<ir::Type> {
        match ty {
            ir::Type::Named { name, args }
                if (name == "Array" || name == "Vector") && args.len() == 1 =>
            {
                args.first().cloned()
            }
            ir::Type::Named { name, args } if name == "Map" && args.len() == 2 => {
                args.get(1).cloned()
            }
            ir::Type::Unknown => Some(ir::Type::Unknown),
            _ => None,
        }
    }

    fn constructor_param_specs(
        &self,
        type_name: &str,
        operands: &[ir::Operand],
    ) -> Option<Vec<JavaParamSpec>> {
        let ty = self.type_def(type_name)?;
        if let Some(function) = self.function_named_for_operands(ty, "new", operands) {
            return Some(function_param_specs(function));
        }
        if ty.methods.iter().any(|function_id| {
            self.bundle
                .ir
                .function(*function_id)
                .is_some_and(|f| f.name == "new")
        }) {
            return None;
        }
        let params = ty
            .fields
            .iter()
            .filter(|field| {
                if ty.kind == TypeKind::Class {
                    !field.from_mixin && field.visibility == Visibility::Default
                } else {
                    field.visibility != Visibility::Private
                }
            })
            .map(|field| JavaParamSpec {
                name: Some(field.name.clone()),
                ty: field.ty.clone(),
                variadic: false,
                default: field.initializer.clone(),
                coercion: None,
            })
            .collect::<Vec<_>>();
        if param_specs_accept_arg_len(&params, operands.len()) {
            Some(params)
        } else {
            None
        }
    }

    fn method_param_specs_for_receiver(
        &self,
        receiver: &ir::Operand,
        method: &str,
        operands: &[ir::Operand],
    ) -> Option<Vec<JavaParamSpec>> {
        let receiver_ty = self.operand_type(receiver)?;
        if method == "transactionally" && operands.len() == 1 {
            if let ir::Type::Named { name, .. } = &receiver_ty {
                if name == "Database" {
                    return self.operand_type(&operands[0]).map(|ty| {
                        vec![JavaParamSpec {
                            name: None,
                            ty,
                            variadic: false,
                            default: None,
                            coercion: None,
                        }]
                    });
                }
            }
        }
        if let Some(params) =
            builtin_method_param_specs(&receiver_ty, method, operands.len(), self.names)
        {
            return Some(params);
        }
        let ir::Type::Named { name, args } = receiver_ty else {
            return None;
        };
        let params = if self.names.is_java_type(&name) {
            self.external_method_param_specs(&name, method, operands)
                .or_else(|| self.type_method_param_specs(&name, method, operands))?
        } else {
            self.type_method_param_specs(&name, method, operands)?
        };
        Some(
            params
                .into_iter()
                .map(|param| JavaParamSpec {
                    name: param.name.clone(),
                    ty: self.substitute_receiver_type_args(&name, &args, &param.ty),
                    variadic: param.variadic,
                    default: param.default.clone(),
                    coercion: param.coercion,
                })
                .collect(),
        )
    }

    fn type_method_param_specs(
        &self,
        type_name: &str,
        method: &str,
        operands: &[ir::Operand],
    ) -> Option<Vec<JavaParamSpec>> {
        let ty = self.type_def(type_name)?;
        self.function_named_for_operands(ty, method, operands)
            .map(function_param_specs)
    }

    fn method_return_type_for_receiver(
        &self,
        receiver: &ir::Operand,
        method: &str,
        arg_len: usize,
    ) -> Option<ir::Type> {
        let receiver_ty = self.operand_type(receiver)?;
        if let Some(ret) = builtin_method_return_type(&receiver_ty, method, arg_len, self.names) {
            return Some(ret);
        }
        let ir::Type::Named { name, args } = receiver_ty else {
            return None;
        };
        let ret = self.type_method_return_type(&name, method, arg_len)?;
        Some(self.substitute_receiver_type_args(&name, &args, &ret))
    }

    fn type_method_return_type(
        &self,
        type_name: &str,
        method: &str,
        arg_len: usize,
    ) -> Option<ir::Type> {
        if let Some((owner, case_name)) = enum_case_view_parts(type_name) {
            // A narrowed alternative answers with its own method first, then
            // with the union's shared methods.
            if let Some(function) = self
                .enum_case(owner, case_name)
                .and_then(|case| self.case_function_named_for_arg_len(case, method, arg_len))
            {
                return Some(function.return_ty.clone());
            }
            return self.type_method_return_type(owner, method, arg_len);
        }
        let ty = self.type_def(type_name)?;
        self.function_named_for_arg_len(ty, method, arg_len)
            .map(|function| function.return_ty.clone())
    }

    fn case_functions_named<'b>(
        &'b self,
        case: &'b ir::EnumCase,
        name: &'b str,
    ) -> impl Iterator<Item = &'b ir::Function> + 'b {
        case.methods.iter().filter_map(move |id| {
            let function = self.bundle.ir.function(*id)?;
            (function.name == name).then_some(function)
        })
    }

    fn case_function_named_for_arg_len<'b>(
        &'b self,
        case: &'b ir::EnumCase,
        name: &'b str,
        arg_len: usize,
    ) -> Option<&'b ir::Function> {
        let mut variadic_candidate = None;
        for function in self.case_functions_named(case, name) {
            if function.params.len() == arg_len
                && !function.param_variadic.iter().any(|variadic| *variadic)
            {
                return Some(function);
            }
            if function_accepts_arg_len(function, arg_len) && variadic_candidate.is_none() {
                variadic_candidate = Some(function);
            }
        }
        variadic_candidate
    }

    fn named_runtime_call_return_type(&self, path: &[String], arg_len: usize) -> Option<ir::Type> {
        if let [owner, method] = path {
            let native_owner = if owner == "Regex" {
                self.names.has_native_regex()
            } else {
                !self.names.is_java_type(owner)
            };
            if native_owner
                && let Some(signature) =
                    crate::stdlib::static_method_signature(owner, method, arg_len)
            {
                return Some(signature.return_ty);
            }
        }
        match path {
            [case] if core_enum_case_owner(case).is_some() => self.core_enum_case_type(case),
            [owner, case]
                if core_enum_case_owner(case).is_some_and(|expected| expected == owner) =>
            {
                self.core_enum_case_type(case)
            }
            [owner, case] if self.enum_case(owner, case).is_some() => Some(ir::Type::Named {
                name: owner.clone(),
                args: Vec::new(),
            }),
            [owner, case, method] if self.enum_case(owner, case).is_some() => {
                self.type_method_return_type(owner, method, arg_len)
            }
            [owner] if owner == "Vector" => Some(ir::Type::Named {
                name: "Vector".to_string(),
                args: vec![ir::Type::Unknown],
            }),
            [owner] if owner == "Map" => Some(ir::Type::Named {
                name: "Map".to_string(),
                args: vec![ir::Type::Unknown, ir::Type::Unknown],
            }),
            [owner] if owner == "Set" => Some(ir::Type::Named {
                name: "Set".to_string(),
                args: vec![ir::Type::Unknown],
            }),
            [owner] if owner == "Range" && matches!(arg_len, 2 | 3) => Some(ir::Type::Named {
                name: "IntRange".to_string(),
                args: Vec::new(),
            }),
            [owner] if owner == "IntRange" && arg_len == 3 => Some(ir::Type::Named {
                name: "IntRange".to_string(),
                args: Vec::new(),
            }),
            [owner] if self.names.is_java_type(owner) || self.is_lume_constructible_type(owner) => {
                Some(ir::Type::Named {
                    name: owner.clone(),
                    args: Vec::new(),
                })
            }
            [owner, method]
                if self.names.is_java_single_type(owner) || self.is_lume_single_type(owner) =>
            {
                self.type_method_return_type(owner, method, arg_len)
                    .or_else(|| self.names.java_method_return_type(owner, method, arg_len))
            }
            [owner, method] if self.names.is_java_type(owner) => self
                .type_method_return_type(owner, method, arg_len)
                .or_else(|| self.names.java_method_return_type(owner, method, arg_len)),
            _ => None,
        }
    }

    fn core_enum_case_type(&self, case: &str) -> Option<ir::Type> {
        core_enum_case_owner(case).map(|owner| ir::Type::Named {
            name: owner.to_string(),
            args: vec![ir::Type::Unknown],
        })
    }

    fn substitute_receiver_type_args(
        &self,
        type_name: &str,
        args: &[ir::Type],
        ty: &ir::Type,
    ) -> ir::Type {
        let Some(type_def) = self.type_def(type_name).or_else(|| {
            enum_case_view_parts(type_name).and_then(|(owner, _)| self.type_def(owner))
        }) else {
            return ty.clone();
        };
        if args.is_empty() {
            return ty.clone();
        }
        if type_def.type_params.is_empty() {
            return match ty {
                ir::Type::TypeParam(_) if args.len() == 1 => args[0].clone(),
                _ => ty.clone(),
            };
        }
        let subst = type_def
            .type_params
            .iter()
            .cloned()
            .zip(args.iter().cloned())
            .collect::<HashMap<_, _>>();
        substitute_java_emit_type(ty, &subst)
    }

    fn type_def(&self, name: &str) -> Option<&ir::TypeDef> {
        self.bundle.ir.types.iter().find(|ty| ty.name == name)
    }

    fn type_has_getter_for_receiver(&self, receiver: &ir::Type, name: &str) -> bool {
        if self.receiver_has_field(receiver, name) {
            return false;
        }
        if java_builtin_getter_type(receiver, name, self.names).is_some() {
            return true;
        }
        let ir::Type::Named {
            name: type_name, ..
        } = receiver
        else {
            return false;
        };
        if let Some((owner, case_name)) = enum_case_view_parts(type_name) {
            return self
                .enum_case(owner, case_name)
                .is_some_and(|case| self.case_functions_named(case, name).any(|f| f.getter))
                || self
                    .type_def(owner)
                    .is_some_and(|ty| self.type_has_getter(ty, name));
        }
        self.type_def(type_name)
            .is_some_and(|ty| self.type_has_getter(ty, name))
    }

    fn receiver_has_field(&self, receiver: &ir::Type, name: &str) -> bool {
        match receiver {
            ir::Type::Named {
                name: type_name, ..
            } => self
                .type_def(type_name)
                .is_some_and(|ty| ty.fields.iter().any(|field| field.name == name)),
            ir::Type::Record(fields) => fields.iter().any(|field| field.name == name),
            _ => false,
        }
    }

    fn type_has_getter(&self, ty: &ir::TypeDef, name: &str) -> bool {
        self.type_has_getter_inner(ty, name, &mut HashSet::new())
    }

    fn type_has_getter_inner(
        &self,
        ty: &ir::TypeDef,
        name: &str,
        seen: &mut HashSet<String>,
    ) -> bool {
        if !seen.insert(ty.name.clone()) || ty.fields.iter().any(|field| field.name == name) {
            return false;
        }
        if self
            .functions_named(ty, name)
            .any(|function| function.getter)
        {
            return true;
        }
        ty.with_bounds.iter().any(|bound| {
            let ir::Type::Named { name: bound, .. } = bound else {
                return false;
            };
            self.type_def(bound)
                .is_some_and(|bound| self.type_has_getter_inner(bound, name, seen))
        })
    }

    fn getter_return_type_for_receiver(&self, receiver: &ir::Type, name: &str) -> Option<ir::Type> {
        if self.receiver_has_field(receiver, name) {
            return None;
        }
        if let Some(ty) = java_builtin_getter_type(receiver, name, self.names) {
            return Some(ty);
        }
        let ir::Type::Named {
            name: type_name,
            args,
        } = receiver
        else {
            return None;
        };
        if let Some((owner, case_name)) = enum_case_view_parts(type_name) {
            if let Some(function) = self
                .enum_case(owner, case_name)
                .and_then(|case| self.case_functions_named(case, name).find(|f| f.getter))
            {
                return Some(self.substitute_receiver_type_args(owner, args, &function.return_ty));
            }
            return self.getter_return_type_for_receiver(
                &ir::Type::Named {
                    name: owner.to_string(),
                    args: args.clone(),
                },
                name,
            );
        }
        let ty = self.type_def(type_name)?;
        if ty.fields.iter().any(|field| field.name == name) {
            return None;
        }
        let function = self
            .functions_named(ty, name)
            .find(|function| function.getter)?;
        Some(self.substitute_receiver_type_args(type_name, args, &function.return_ty))
    }

    fn functions_named<'b>(
        &'b self,
        ty: &'b ir::TypeDef,
        name: &'b str,
    ) -> impl Iterator<Item = &'b ir::Function> + 'b {
        ty.methods.iter().filter_map(move |id| {
            let function = self.bundle.ir.function(*id)?;
            (function.name == name).then_some(function)
        })
    }

    fn function_named_for_arg_len<'b>(
        &'b self,
        ty: &'b ir::TypeDef,
        name: &'b str,
        arg_len: usize,
    ) -> Option<&'b ir::Function> {
        let mut variadic_candidate = None;
        for function in self.functions_named(ty, name) {
            if function.params.len() == arg_len
                && !function.param_variadic.iter().any(|variadic| *variadic)
            {
                return Some(function);
            }
            if function_accepts_arg_len(function, arg_len) && variadic_candidate.is_none() {
                variadic_candidate = Some(function);
            }
        }
        variadic_candidate
    }

    fn function_named_for_operands<'b>(
        &'b self,
        ty: &'b ir::TypeDef,
        name: &'b str,
        operands: &[ir::Operand],
    ) -> Option<&'b ir::Function> {
        let mut compatible_variadic = None;
        let mut fallback_exact = None;
        let mut fallback_variadic = None;

        for function in self.functions_named(ty, name) {
            if !function_accepts_arg_len(function, operands.len()) {
                continue;
            }

            let is_variadic = function.param_variadic.iter().any(|variadic| *variadic);
            let compatible = self.operands_match_function(function, operands);

            if !is_variadic && function.params.len() == operands.len() {
                if compatible {
                    return Some(function);
                }
                fallback_exact.get_or_insert(function);
            } else if is_variadic {
                if compatible {
                    compatible_variadic.get_or_insert(function);
                }
                fallback_variadic.get_or_insert(function);
            }
        }

        compatible_variadic.or(fallback_exact).or(fallback_variadic)
    }

    fn operands_match_function(&self, function: &ir::Function, operands: &[ir::Operand]) -> bool {
        self.param_specs_match_operands(&function_param_specs(function), operands)
    }

    fn external_method_param_specs(
        &self,
        owner: &str,
        method: &str,
        operands: &[ir::Operand],
    ) -> Option<Vec<JavaParamSpec>> {
        let candidates = self.names.java_method_param_candidates(owner, method)?;
        self.param_specs_for_operands(candidates, operands)
    }

    fn param_specs_for_operands(
        &self,
        candidates: &[Vec<JavaParamSpec>],
        operands: &[ir::Operand],
    ) -> Option<Vec<JavaParamSpec>> {
        let mut compatible_variadic = None;
        let mut fallback_exact = None;
        let mut fallback_variadic = None;

        for params in candidates {
            if !param_specs_accept_arg_len(params, operands.len()) {
                continue;
            }
            let is_variadic = params.iter().any(|param| param.variadic);
            let compatible = self.param_specs_match_operands(params, operands);

            if !is_variadic && params.len() == operands.len() {
                if compatible {
                    return Some(params.clone());
                }
                fallback_exact.get_or_insert_with(|| params.clone());
            } else if is_variadic {
                if compatible {
                    compatible_variadic.get_or_insert_with(|| params.clone());
                }
                fallback_variadic.get_or_insert_with(|| params.clone());
            }
        }

        compatible_variadic.or(fallback_exact).or(fallback_variadic)
    }

    fn param_specs_match_operands(
        &self,
        params: &[JavaParamSpec],
        operands: &[ir::Operand],
    ) -> bool {
        let Some(variadic_index) = params.iter().position(|param| param.variadic) else {
            return params.len() == operands.len()
                && operands
                    .iter()
                    .zip(params.iter())
                    .all(|(operand, param)| self.operand_matches_target(operand, &param.ty));
        };

        if operands.len() < variadic_index {
            return false;
        }
        if !operands
            .iter()
            .take(variadic_index)
            .zip(params.iter())
            .all(|(operand, param)| self.operand_matches_target(operand, &param.ty))
        {
            return false;
        }

        let Some(variadic_target) = params.get(variadic_index) else {
            return false;
        };
        if operands.len() == params.len()
            && operands.get(variadic_index).is_some_and(|operand| {
                self.operand_type_is_variadic_list(operand, &variadic_target.ty)
            })
        {
            return true;
        }

        let Some(element_ty) = variadic_element_type(&variadic_target.ty) else {
            return true;
        };
        operands
            .iter()
            .skip(variadic_index)
            .all(|operand| self.operand_matches_target(operand, element_ty))
    }

    fn operand_matches_target(&self, operand: &ir::Operand, target_ty: &ir::Type) -> bool {
        if matches!(target_ty, ir::Type::Unknown | ir::Type::Never)
            || is_named_builtin(target_ty, "Any")
        {
            return true;
        }
        let Some(source_ty) = self.operand_type(operand) else {
            return !matches!(target_ty, ir::Type::Named { name, .. } if name == "Vector");
        };
        match target_ty {
            ir::Type::Named { name, .. } if name == "Vector" => {
                matches!(source_ty, ir::Type::Named { name, .. } if name == "Vector")
            }
            ir::Type::Function { .. } => {
                matches!(source_ty, ir::Type::Function { .. } | ir::Type::Unknown)
            }
            _ => true,
        }
    }

    fn rvalue_type(&self, value: &ir::RValue) -> Option<ir::Type> {
        match value {
            ir::RValue::Use(operand) => self.operand_type(operand),
            ir::RValue::Unary { op, operand } => match op {
                ir::UnaryOp::Neg => self.operand_type(operand),
                ir::UnaryOp::Not => Some(ir::Type::Bool),
            },
            ir::RValue::Call { callee, args, .. } => match callee {
                ir::Callee::Direct(id) => self
                    .bundle
                    .ir
                    .function(*id)
                    .map(|function| function.return_ty.clone()),
                ir::Callee::Intrinsic(ir::Intrinsic::Ensure) => Some(ir::Type::Named {
                    name: "Result".to_string(),
                    args: vec![ir::Type::Unit, ir::Type::Unknown],
                }),
                ir::Callee::Intrinsic(ir::Intrinsic::ProgramArgs) => {
                    Some(ir::Type::list(ir::Type::Str))
                }
                ir::Callee::Intrinsic(ir::Intrinsic::ProgramEnv) => Some(ir::Type::Named {
                    name: "Map".to_string(),
                    args: vec![ir::Type::Str, ir::Type::Str],
                }),
                ir::Callee::Intrinsic(
                    ir::Intrinsic::Print
                    | ir::Intrinsic::Println
                    | ir::Intrinsic::Printf
                    | ir::Intrinsic::Assert,
                ) => Some(ir::Type::Unit),
                ir::Callee::Intrinsic(ir::Intrinsic::Identity) => {
                    args.first().and_then(|arg| self.operand_type(arg))
                }
                ir::Callee::Intrinsic(ir::Intrinsic::ListAppend)
                | ir::Callee::Intrinsic(ir::Intrinsic::ListExtend) => {
                    args.first().and_then(|arg| self.operand_type(arg))
                }
                ir::Callee::Intrinsic(ir::Intrinsic::ListLen) => Some(ir::Type::Int),
                // These runtime helpers return Object/LumeVector<?> at the Java ABI.
                // Keep the source unknown so assignment emits the typed IR cast.
                ir::Callee::Intrinsic(ir::Intrinsic::ListGet | ir::Intrinsic::ListSlice) => {
                    Some(ir::Type::Unknown)
                }
                ir::Callee::Intrinsic(ir::Intrinsic::IterInit) => args
                    .first()
                    .and_then(|arg| self.operand_type(arg))
                    .and_then(|ty| iterable_item_type(&ty))
                    .map(|item| ir::Type::Named {
                        name: "Iterator".to_string(),
                        args: vec![item],
                    }),
                ir::Callee::Intrinsic(ir::Intrinsic::IterNext) => args
                    .first()
                    .and_then(|arg| self.operand_type(arg))
                    .and_then(|ty| iterable_item_type(&ty)),
                ir::Callee::Intrinsic(ir::Intrinsic::ExtractSuccessValue)
                | ir::Callee::Intrinsic(ir::Intrinsic::UnsafeExtractSuccessValue)
                | ir::Callee::Intrinsic(ir::Intrinsic::VariantField(_))
                | ir::Callee::Intrinsic(ir::Intrinsic::PatternField(_)) => Some(ir::Type::Unknown),
                ir::Callee::Intrinsic(ir::Intrinsic::ExtractSuccessIsSet)
                | ir::Callee::Intrinsic(ir::Intrinsic::VariantIs(_))
                | ir::Callee::Intrinsic(ir::Intrinsic::IterHasNext) => Some(ir::Type::Bool),
                ir::Callee::Method { receiver, method } => {
                    self.method_return_type_for_receiver(receiver, method, args.len())
                }
                ir::Callee::Named { path, .. } => {
                    self.named_runtime_call_return_type(path, args.len())
                }
                _ => None,
            },
            ir::RValue::Closure { function, .. } => {
                let function = self.bundle.ir.function(*function)?;
                Some(ir::Type::Function {
                    params: function
                        .params
                        .iter()
                        .filter_map(|param| function.locals.get(param.0))
                        .map(|local| local.ty.clone())
                        .collect(),
                    ret: Box::new(function.return_ty.clone()),
                })
            }
            ir::RValue::Construct { ty, .. } => Some(ty.clone()),
            ir::RValue::Binary { op, left, right } => self.binary_value_type(*op, left, right),
            ir::RValue::List(items) => {
                let element_ty = items
                    .iter()
                    .filter_map(|item| self.operand_type(item))
                    .find(|ty| !matches!(ty, ir::Type::Unknown))
                    .unwrap_or(ir::Type::Unknown);
                Some(ir::Type::Named {
                    name: "Vector".to_string(),
                    args: vec![element_ty],
                })
            }
            ir::RValue::AnonymousObject { ty, .. } => Some(ty.clone()),
            ir::RValue::Cast { ty, .. } => Some(ty.clone()),
            ir::RValue::Field { base, name } => {
                let base_ty = self.operand_type(base)?;
                self.field_type(&base_ty, name)
            }
            ir::RValue::Index { base, .. } => {
                let base_ty = self.operand_type(base)?;
                self.index_result_type(&base_ty)
            }
            ir::RValue::TypeOf { ty, .. } => Some(runtime_ir_type(ty.clone())),
            ir::RValue::TypeTest { .. } => Some(ir::Type::Bool),
            _ => None,
        }
    }

    fn index_result_type(&self, ty: &ir::Type) -> Option<ir::Type> {
        match ty {
            ir::Type::Named { name, args }
                if (name == "Array" || name == "Vector") && args.len() == 1 =>
            {
                args.first().cloned()
            }
            ir::Type::Named { name, args } if name == "Map" && args.len() == 2 => {
                Some(ir::Type::Named {
                    name: "Option".to_string(),
                    args: vec![args[1].clone()],
                })
            }
            ir::Type::Unknown => Some(ir::Type::Unknown),
            _ => None,
        }
    }

    fn binary_value_type(
        &self,
        op: ir::BinaryOp,
        left: &ir::Operand,
        right: &ir::Operand,
    ) -> Option<ir::Type> {
        match op {
            ir::BinaryOp::Eq
            | ir::BinaryOp::NotEq
            | ir::BinaryOp::Less
            | ir::BinaryOp::LessEq
            | ir::BinaryOp::Greater
            | ir::BinaryOp::GreaterEq
            | ir::BinaryOp::And
            | ir::BinaryOp::Or => Some(ir::Type::Bool),
            ir::BinaryOp::Add => {
                let left_ty = self.operand_type(left);
                let right_ty = self.operand_type(right);
                if left_ty.as_ref().is_some_and(type_is_str)
                    || right_ty.as_ref().is_some_and(type_is_str)
                {
                    return Some(ir::Type::Str);
                }
                if left_ty.as_ref().is_some_and(type_is_float_like)
                    || right_ty.as_ref().is_some_and(type_is_float_like)
                {
                    return Some(ir::Type::Float);
                }
                left_ty.or(right_ty)
            }
            ir::BinaryOp::Sub | ir::BinaryOp::Mul | ir::BinaryOp::Div | ir::BinaryOp::Mod => {
                let left_ty = self.operand_type(left);
                let right_ty = self.operand_type(right);
                if left_ty.as_ref().is_some_and(type_is_float_like)
                    || right_ty.as_ref().is_some_and(type_is_float_like)
                {
                    return Some(ir::Type::Float);
                }
                left_ty.or(right_ty)
            }
        }
    }

    fn coerce_to_target_type(
        &self,
        expr: String,
        source_ty: Option<ir::Type>,
        target_ty: &ir::Type,
    ) -> String {
        if is_java_void_type(target_ty) {
            return "lume.core.LumeUnit.INSTANCE".to_string();
        }
        if matches!(target_ty, ir::Type::Unknown)
            || matches!(target_ty, ir::Type::Named { name, args } if name == "Any" && args.is_empty())
        {
            return expr;
        }
        if matches!(target_ty, ir::Type::Function { .. })
            && source_ty.as_ref().is_some_and(|source| {
                matches!(source, ir::Type::Function { .. } | ir::Type::Unknown)
            })
        {
            return format!("(({}) ({expr}))", self.names.value_type(target_ty));
        }
        if source_ty
            .as_ref()
            .is_some_and(|source| self.names.value_type(source) == self.names.value_type(target_ty))
        {
            return expr;
        }
        if source_ty.as_ref().is_some_and(|source| source != target_ty)
            && self.target_type_needs_reference_cast(target_ty)
        {
            return self.unchecked_reference_cast(expr, target_ty);
        }
        if source_ty.as_ref().is_some_and(|source| {
            java_type_contains_unknown(source) || self.is_unbound_named_type(source)
        }) && self.target_type_needs_reference_cast(target_ty)
        {
            return self.unchecked_reference_cast(expr, target_ty);
        }
        if source_ty.as_ref().is_some_and(|source| {
            java_type_contains_type_param(source) || self.is_unbound_named_type(source)
        }) && !java_type_contains_type_param(target_ty)
        {
            return self.unchecked_reference_cast(expr, target_ty);
        }
        if source_ty.is_none() && self.target_type_needs_reference_cast(target_ty) {
            return self.unchecked_reference_cast(expr, target_ty);
        }
        if !matches!(source_ty, Some(ir::Type::Unknown)) || matches!(target_ty, ir::Type::Unknown) {
            return expr;
        }
        if !self.target_type_can_be_unchecked_cast(target_ty) {
            return expr;
        }
        self.unchecked_reference_cast(expr, target_ty)
    }

    fn target_type_needs_reference_cast(&self, ty: &ir::Type) -> bool {
        if is_java_void_type(ty) {
            return false;
        }
        if self.type_param_is_unbound(ty) {
            return false;
        }
        if self.is_unbound_named_type(ty) {
            return false;
        }
        if java_type_contains_type_param(ty) && !self.type_params_are_bound(ty) {
            return false;
        }
        java_type_needs_reference_cast(ty)
    }

    fn target_type_can_be_unchecked_cast(&self, ty: &ir::Type) -> bool {
        if self.type_param_is_unbound(ty) {
            return false;
        }
        if self.is_unbound_named_type(ty) {
            return false;
        }
        if java_type_contains_type_param(ty) && !self.type_params_are_bound(ty) {
            return false;
        }
        !matches!(ty, ir::Type::Unknown | ir::Type::Never | ir::Type::Unit)
    }

    fn unchecked_reference_cast(&self, expr: String, target_ty: &ir::Type) -> String {
        if self.type_param_is_unbound(target_ty) || self.is_unbound_named_type(target_ty) {
            return expr;
        }
        format!("(({}) ((Object) {expr}))", self.names.value_type(target_ty))
    }

    fn local_value_type(&self, ty: &ir::Type) -> String {
        if java_type_contains_type_param(ty) && !self.type_params_are_bound(ty) {
            return "Object".to_string();
        }
        if self.is_unbound_named_type(ty) {
            return "Object".to_string();
        }
        self.names.value_type(ty)
    }

    fn type_param_is_unbound(&self, ty: &ir::Type) -> bool {
        matches!(ty, ir::Type::TypeParam(name) if !self.type_param_is_bound(name))
    }

    fn type_has_unbound_type_params(&self, ty: &ir::Type) -> bool {
        java_type_contains_type_param(ty) && !self.type_params_are_bound(ty)
    }

    fn is_unbound_named_type(&self, ty: &ir::Type) -> bool {
        let ir::Type::Named { name, args } = ty else {
            return false;
        };
        if enum_case_view_parts(name).is_some() {
            return false;
        }
        args.is_empty()
            && !self.type_param_is_bound(name)
            && java_named_builtin_value(name).is_none()
            && !is_builtin_container(name)
            && !self.names.is_java_type(name)
            && !self.bundle.ir.types.iter().any(|ty| ty.name == *name)
    }

    fn type_param_is_bound(&self, name: &str) -> bool {
        self.function.type_params.iter().any(|param| param == name)
            || match self.function.kind {
                ir::FunctionKind::Method { owner } => self
                    .bundle
                    .ir
                    .types
                    .get(owner.0)
                    .is_some_and(|ty| ty.type_params.iter().any(|param| param == name)),
                _ => false,
            }
    }

    fn type_params_are_bound(&self, ty: &ir::Type) -> bool {
        let mut bound = self.function.type_params.clone();
        if let ir::FunctionKind::Method { owner } = self.function.kind
            && let Some(owner) = self.bundle.ir.types.get(owner.0)
        {
            bound.extend(owner.type_params.iter().cloned());
        }
        java_type_params_are_bound(ty, &bound)
    }

    fn local_reference(&self, local: &ir::Local) -> String {
        if matches!(local.kind, ir::LocalKind::Capture) && local.name == "this" {
            "this".to_string()
        } else {
            java_local_name(self.function, local)
        }
    }
}

fn operand_local_id(operand: &ir::Operand) -> Option<ir::LocalId> {
    match operand {
        ir::Operand::Copy(place) | ir::Operand::Move(place) => match place.as_ref() {
            ir::Place::Local(id) => Some(*id),
            _ => None,
        },
        ir::Operand::Const(_) => None,
    }
}

fn module_class_name(bundle: &BackendBundle) -> String {
    format!("{}Module", module_base_name(bundle))
}

fn runner_class_name(bundle: &BackendBundle) -> String {
    format!("{}Main", module_base_name(bundle))
}

fn module_base_name(bundle: &BackendBundle) -> String {
    let raw = bundle
        .ir
        .module
        .as_deref()
        .and_then(|module| module.split('/').next_back())
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
        .or_else(|| {
            bundle
                .root_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| "Main".to_string());
    java_type_name(&raw)
}

struct JavaNames {
    java_types: HashMap<String, String>,
    java_type_kinds: HashMap<String, TypeKind>,
    java_type_param_counts: HashMap<String, usize>,
    java_generated_types: HashSet<String>,
    java_retained_type_arguments: HashSet<String>,
    java_method_params: HashMap<(String, String), Vec<Vec<JavaParamSpec>>>,
    java_method_returns: HashMap<(String, String, usize), ir::Type>,
}

impl JavaNames {
    fn from_external_classes(external_classes: &HashMap<String, JavaExternalClass>) -> Self {
        let java_types = external_classes
            .iter()
            .map(|(name, class)| (name.clone(), class.qualified_name.clone()))
            .collect();
        let java_type_kinds = external_classes
            .iter()
            .map(|(name, class)| (name.clone(), class.kind))
            .collect();
        let java_type_param_counts = external_classes
            .iter()
            .map(|(name, class)| (name.clone(), class.type_params.len()))
            .collect();
        let mut java_method_params: HashMap<(String, String), Vec<Vec<JavaParamSpec>>> =
            HashMap::new();
        for (owner, class) in external_classes {
            for method in &class.methods {
                let params = method
                    .params
                    .iter()
                    .map(|param| JavaParamSpec {
                        name: Some(param.name.clone()),
                        ty: param
                            .ty
                            .as_ref()
                            .map(type_ref_to_ir)
                            .unwrap_or(ir::Type::Unknown),
                        variadic: param.variadic,
                        default: None,
                        coercion: param.coercion,
                    })
                    .collect::<Vec<_>>();
                java_method_params
                    .entry((owner.clone(), method.name.clone()))
                    .or_default()
                    .push(params);
            }
        }
        let java_method_returns = external_classes
            .iter()
            .flat_map(|(owner, class)| {
                class.methods.iter().filter_map(move |method| {
                    let ret = method.return_type.as_ref().map(type_ref_to_ir)?;
                    Some((
                        (owner.clone(), method.name.clone(), method.params.len()),
                        ret,
                    ))
                })
            })
            .collect();
        Self {
            java_types,
            java_type_kinds,
            java_type_param_counts,
            java_generated_types: external_classes
                .iter()
                .filter(|(_, class)| class.lume_generated)
                .map(|(name, _)| name.clone())
                .collect(),
            java_retained_type_arguments: external_classes
                .iter()
                .filter(|(_, class)| class.retains_type_arguments)
                .map(|(name, _)| name.clone())
                .collect(),
            java_method_params,
            java_method_returns,
        }
    }

    fn return_type(&self, ty: &ir::Type) -> String {
        match ty {
            ir::Type::Unit => "void".to_string(),
            ir::Type::Named { name, args } if name == "Unit" && args.is_empty() => {
                "void".to_string()
            }
            _ => self.value_type(ty),
        }
    }

    fn value_type(&self, ty: &ir::Type) -> String {
        match ty {
            ir::Type::Unknown => "Object".to_string(),
            ir::Type::Never => "lume.core.LumePanic".to_string(),
            ir::Type::Unit => "lume.core.LumeUnit".to_string(),
            ir::Type::Bool => "Boolean".to_string(),
            ir::Type::Int => "Long".to_string(),
            ir::Type::Float => "Double".to_string(),
            ir::Type::Str => "String".to_string(),
            ir::Type::Union(_) => "Object".to_string(),
            ir::Type::Function { params, ret } => self.function_type(params, ret),
            ir::Type::Named { name, args } if enum_case_view_parts(name).is_some() => {
                self.enum_case_view_type(name, args)
            }
            ir::Type::Named { name, .. } if is_reflection_type(name) => {
                "lume.core.LumeType".to_string()
            }
            ir::Type::Named { name, args } if args.is_empty() => java_named_builtin_value(name)
                .or_else(|| self.java_types.get(name).cloned())
                .unwrap_or_else(|| java_type_name(name)),
            ir::Type::Named { name, args } if name == "Eq" => format!(
                "lume.core.Eq<{}>",
                args.iter()
                    .map(|arg| self.value_type(arg))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            ir::Type::Named { name, args } if name == "Hashed" => format!(
                "lume.core.Hashed<{}>",
                args.iter()
                    .map(|arg| self.value_type(arg))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            ir::Type::Named { name, args } if name == "Comparable" => format!(
                "lume.core.Comparable<{}>",
                args.iter()
                    .map(|arg| self.value_type(arg))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            ir::Type::Named { name, args } if is_builtin_container(name) => {
                self.builtin_container(name, args)
            }
            ir::Type::Named { name, args } => {
                let args = args
                    .iter()
                    .map(|arg| self.value_type(arg))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}<{args}>", self.named_type(name))
            }
            ir::Type::Record(_) => "Object".to_string(),
            ir::Type::TypeParam(name) => java_type_name(name),
        }
    }

    fn annotation_type(&self, ty: &ir::Type) -> String {
        match ty {
            ir::Type::Bool => "boolean".to_string(),
            ir::Type::Int => "long".to_string(),
            ir::Type::Float => "double".to_string(),
            ir::Type::Str => "String".to_string(),
            ir::Type::Named { name, args } if args.is_empty() => {
                java_named_builtin_annotation(name)
                    .or_else(|| self.java_types.get(name).cloned())
                    .unwrap_or_else(|| java_type_name(name))
            }
            ir::Type::Named { name, args } if name == "Vector" && args.len() == 1 => {
                format!("{}[]", self.annotation_type(&args[0]))
            }
            _ => "String".to_string(),
        }
    }

    fn named_type(&self, name: &str) -> String {
        self.java_types
            .get(name)
            .cloned()
            .unwrap_or_else(|| java_type_name(name))
    }

    fn enum_case_view_type(&self, name: &str, args: &[ir::Type]) -> String {
        let (owner, case_name) = enum_case_view_parts(name)
            .expect("enum case view type checked before Java type rendering");
        let owner = match owner {
            "Option" | "Result" | "Either" => format!("lume.core.{owner}"),
            _ => self.named_type(owner),
        };
        let args = args
            .iter()
            .map(|arg| self.value_type(arg))
            .collect::<Vec<_>>()
            .join(", ");
        if args.is_empty() {
            format!("{owner}.{}", java_type_name(case_name))
        } else {
            format!("{owner}.{}<{args}>", java_type_name(case_name))
        }
    }

    fn is_java_type(&self, name: &str) -> bool {
        self.java_types.contains_key(name)
    }

    fn has_native_regex(&self) -> bool {
        self.java_types
            .get("Regex")
            .is_some_and(|name| name == "lume.core.LumeRegex")
    }

    fn native_method_signature(
        &self,
        receiver: &ir::Type,
        method: &str,
        arity: usize,
    ) -> Option<crate::stdlib::NativeSignature> {
        if let ir::Type::Named { name, .. } = receiver
            && self.is_java_type(name)
            && !(self.has_native_regex()
                && matches!(name.as_str(), "Regex" | "RegexMatch" | "RegexError"))
        {
            return None;
        }
        crate::stdlib::method_signature(receiver, method, arity)
    }

    fn is_java_single_type(&self, name: &str) -> bool {
        self.java_type_kinds
            .get(name)
            .is_some_and(|kind| *kind == TypeKind::Object)
    }

    fn java_constructor_type_args(&self, name: &str) -> &'static str {
        if self
            .java_type_param_counts
            .get(name)
            .is_some_and(|count| *count > 0)
        {
            "<>"
        } else {
            ""
        }
    }

    fn java_method_return_type(
        &self,
        owner: &str,
        method: &str,
        arg_len: usize,
    ) -> Option<ir::Type> {
        self.java_method_returns
            .get(&(owner.to_string(), method.to_string(), arg_len))
            .cloned()
    }

    fn java_method_param_candidates(
        &self,
        owner: &str,
        method: &str,
    ) -> Option<&[Vec<JavaParamSpec>]> {
        self.java_method_params
            .get(&(owner.to_string(), method.to_string()))
            .map(Vec::as_slice)
    }

    fn builtin_container(&self, name: &str, args: &[ir::Type]) -> String {
        match name {
            "Array" if args.len() == 1 => {
                format!("lume.core.LumeArray<{}>", self.value_type(&args[0]))
            }
            "Either" if args.len() == 2 => format!(
                "lume.core.Either<{}, {}>",
                self.value_type(&args[0]),
                self.value_type(&args[1])
            ),
            "Vector" if args.len() == 1 => {
                format!("lume.core.LumeVector<{}>", self.value_type(&args[0]))
            }
            "LinkedList" if args.len() == 1 => {
                format!("lume.core.LumeLinkedList<{}>", self.value_type(&args[0]))
            }
            "Iterator" if args.len() == 1 => {
                format!("lume.core.LumeIterator<{}>", self.value_type(&args[0]))
            }
            "Map" if args.len() == 2 => format!(
                "lume.core.LumeMap<{}, {}>",
                self.value_type(&args[0]),
                self.value_type(&args[1])
            ),
            "Option" if args.len() == 1 => {
                format!("lume.core.Option<{}>", self.value_type(&args[0]))
            }
            "Result" if args.len() == 2 => format!(
                "lume.core.Result<{}, {}>",
                self.value_type(&args[0]),
                self.value_type(&args[1])
            ),
            "Set" if args.len() == 1 => {
                format!("lume.core.LumeSet<{}>", self.value_type(&args[0]))
            }
            _ => "Object".to_string(),
        }
    }

    fn function_type(&self, params: &[ir::Type], ret: &ir::Type) -> String {
        match params.len() {
            0 => format!("java.util.function.Supplier<{}>", self.value_type(ret)),
            1 => format!(
                "java.util.function.Function<{}, {}>",
                self.value_type(&params[0]),
                self.value_type(ret)
            ),
            2 => format!(
                "java.util.function.BiFunction<{}, {}, {}>",
                self.value_type(&params[0]),
                self.value_type(&params[1]),
                self.value_type(ret)
            ),
            3..=MAX_JAVA_FUNCTION_ARITY => {
                let args = params
                    .iter()
                    .map(|param| self.value_type(param))
                    .chain(std::iter::once(self.value_type(ret)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("lume.core.Function{}<{}>", params.len(), args)
            }
            _ => "Object".to_string(),
        }
    }
}

fn java_named_builtin_value(name: &str) -> Option<String> {
    match name {
        "Any" => Some("Object".to_string()),
        "Unit" => Some("lume.core.LumeUnit".to_string()),
        "Bool" => Some("Boolean".to_string()),
        "Int" => Some("Long".to_string()),
        "Float" => Some("Double".to_string()),
        "Decimal" => Some("lume.core.LumeDecimal".to_string()),
        "Rounding" => Some("lume.core.Rounding".to_string()),
        "Str" => Some("String".to_string()),
        "Char" => Some("Integer".to_string()),
        "Eq" => Some("lume.core.Eq".to_string()),
        "Hashed" => Some("lume.core.Hashed".to_string()),
        "Comparable" => Some("lume.core.Comparable".to_string()),
        "Type" | "ClassType" | "ShapeType" | "UnionType" | "InterfaceType" | "ObjectType"
        | "AnnotationType" => Some("lume.core.LumeType".to_string()),
        "TypeKind" => Some("lume.core.LumeTypeKind".to_string()),
        "AnnotationValue" => Some("lume.core.LumeAnnotation".to_string()),
        "Field" => Some("lume.core.LumeField".to_string()),
        "Method" => Some("lume.core.LumeMethod".to_string()),
        "Param" => Some("lume.core.LumeParam".to_string()),
        "UnionAlternative" => Some("lume.core.LumeUnionAlternative".to_string()),
        "ReflectionError" => Some("lume.core.ReflectionError".to_string()),
        "ReferenceId" => Some("lume.core.ReferenceId".to_string()),
        "InvalidIndex" => Some("lume.core.InvalidIndex".to_string()),
        "IntRange" => Some("lume.core.IntRange".to_string()),
        "FileError" => Some("lume.core.FileError".to_string()),
        "SeekFrom" => Some("lume.core.SeekFrom".to_string()),
        "Closeable" => Some("lume.core.LumeCloseable".to_string()),
        "ByteReader" => Some("lume.core.LumeByteReader".to_string()),
        "Seekable" => Some("lume.core.LumeSeekable".to_string()),
        "TextReader" => Some("lume.core.LumeTextReader".to_string()),
        "FileStream" => Some("lume.core.LumeFileStream".to_string()),
        "TextFileReader" => Some("lume.core.LumeTextFileReader".to_string()),
        _ => None,
    }
}

fn is_core_accessor_backed_type(name: &str) -> bool {
    matches!(
        name,
        "InvalidIndex" | "ReflectionError" | "Pair" | "Entry" | "Indexed" | "Zipped"
    )
}

/// The `Entry[K, V]` shape a map yields.
fn map_entry_ir_type(key: ir::Type, value: ir::Type) -> ir::Type {
    ir::Type::Named {
        name: "Entry".to_string(),
        args: vec![key, value],
    }
}

fn is_reflection_type(name: &str) -> bool {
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

fn runtime_ir_type(represented: ir::Type) -> ir::Type {
    ir::Type::Named {
        name: "Type".to_string(),
        args: vec![match represented {
            ir::Type::Unknown | ir::Type::Never => ir::Type::named("Any"),
            other => other,
        }],
    }
}

fn java_named_builtin_annotation(name: &str) -> Option<String> {
    match name {
        "Bool" => Some("boolean".to_string()),
        "Int" => Some("long".to_string()),
        "Float" => Some("double".to_string()),
        "Str" => Some("String".to_string()),
        "Char" => Some("int".to_string()),
        _ => None,
    }
}

fn is_builtin_container(name: &str) -> bool {
    matches!(
        name,
        "Array"
            | "Either"
            | "Iterator"
            | "Vector"
            | "LinkedList"
            | "Map"
            | "Option"
            | "Result"
            | "Set"
    )
}

fn core_enum_case_owner(case: &str) -> Option<&'static str> {
    match case {
        "Some" | "None" => Some("Option"),
        "Ok" | "Err" => Some("Result"),
        "Left" | "Right" => Some("Either"),
        "NotFound" | "AccessDenied" | "Closed" | "InvalidEncoding" | "IoFailure" => {
            Some("FileError")
        }
        "Start" | "Current" | "End" => Some("SeekFrom"),
        "Up" | "Down" | "Ceiling" | "Floor" | "HalfUp" | "HalfDown" | "HalfEven"
        | "Unnecessary" => Some("Rounding"),
        _ => None,
    }
}

fn core_enum_owner_type_arity(owner: &str) -> Option<usize> {
    match owner {
        "Option" => Some(1),
        "Result" | "Either" => Some(2),
        "FileError" | "SeekFrom" | "Rounding" => Some(0),
        _ => None,
    }
}

fn core_enum_case_payload_type(case: &str, ty: &ir::Type) -> Option<ir::Type> {
    let ir::Type::Named { name, args } = ty else {
        return None;
    };
    match (case, name.as_str(), args.as_slice()) {
        ("Some", "Option", [value]) => Some(value.clone()),
        ("Ok", "Result", [value, _]) => Some(value.clone()),
        ("Err", "Result", [_, error]) => Some(error.clone()),
        ("Left", "Either", [left, _]) => Some(left.clone()),
        ("Right", "Either", [_, right]) => Some(right.clone()),
        _ => None,
    }
}

fn builtin_method_return_type(
    receiver: &ir::Type,
    method: &str,
    arg_len: usize,
    names: &JavaNames,
) -> Option<ir::Type> {
    names
        .native_method_signature(receiver, method, arg_len)
        .map(|signature| signature.return_ty)
}

fn iterable_item_type(ty: &ir::Type) -> Option<ir::Type> {
    match ty {
        ir::Type::Named { name, args }
            if matches!(
                name.as_str(),
                "Array" | "Iterator" | "Vector" | "LinkedList" | "Option" | "Set"
            ) && args.len() == 1 =>
        {
            args.first().cloned()
        }
        ir::Type::Named { name, args }
            if matches!(name.as_str(), "IntRange" | "Range") && args.is_empty() =>
        {
            Some(ir::Type::Int)
        }
        _ => None,
    }
}

fn builtin_method_param_specs(
    receiver: &ir::Type,
    method: &str,
    arg_len: usize,
    names: &JavaNames,
) -> Option<Vec<JavaParamSpec>> {
    names
        .native_method_signature(receiver, method, arg_len)
        .map(native_signature_param_specs)
}

fn native_signature_param_specs(signature: crate::stdlib::NativeSignature) -> Vec<JavaParamSpec> {
    let param_count = signature.params.len();
    signature
        .param_names
        .into_iter()
        .zip(signature.params)
        .enumerate()
        .map(|(index, (name, ty))| JavaParamSpec {
            name: Some(name),
            ty: java_native_param_type(ty),
            variadic: signature.variadic && index + 1 == param_count,
            default: None,
            coercion: None,
        })
        .collect()
}

fn java_native_param_type(ty: ir::Type) -> ir::Type {
    // Lume Iterable includes values such as Option, which are not Java Iterables.
    // Keep runtime adapter erasure even after refining from source-call metadata.
    match ty {
        ir::Type::Named { name, .. } if name == "Iterable" => ir::Type::Unknown,
        ir::Type::Function { params, ret } if matches!(ret.as_ref(), ir::Type::Named { name, .. } if name == "Iterable") => {
            ir::Type::Function {
                params,
                ret: Box::new(ir::Type::Unknown),
            }
        }
        other => other,
    }
}

fn java_type_params(params: &[String]) -> String {
    if params.is_empty() {
        String::new()
    } else {
        format!(
            "<{}>",
            params
                .iter()
                .map(|param| java_type_name(param))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

fn java_type_args(params: &[String]) -> String {
    if params.is_empty() {
        String::new()
    } else {
        format!(
            "<{}>",
            params
                .iter()
                .map(|param| java_type_name(param))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

fn java_type_name(name: &str) -> String {
    sanitize_identifier(name, IdentifierStyle::Type)
}

fn enum_case_view_parts(name: &str) -> Option<(&str, &str)> {
    let (owner, case_name) = name.split_once("::")?;
    (!owner.is_empty() && !case_name.is_empty()).then_some((owner, case_name))
}

fn coerce_to_java_primitive(expr: String, coercion: Option<JavaPrimitiveCoercion>) -> String {
    match coercion {
        Some(JavaPrimitiveCoercion::Byte) => format!("((Number) ({expr})).byteValue()"),
        Some(JavaPrimitiveCoercion::Short) => format!("((Number) ({expr})).shortValue()"),
        Some(JavaPrimitiveCoercion::Int) => format!("((Number) ({expr})).intValue()"),
        Some(JavaPrimitiveCoercion::Float) => format!("((Number) ({expr})).floatValue()"),
        None => expr,
    }
}

fn java_member_name(name: &str) -> String {
    if name.starts_with("$module") {
        return name.to_string();
    }
    sanitize_identifier(name, IdentifierStyle::Member)
}

fn format_java_instance_call(receiver: &str, method: &str, args: &[String]) -> String {
    format!("{receiver}.{method}({})", args.join(", "))
}

fn format_java_intrinsic_member_call(
    receiver_ty: Option<&ir::Type>,
    receiver: &str,
    method: &str,
    args: &[String],
) -> Option<String> {
    let receiver_ty = receiver_ty?;
    let is_int = type_is_named_or_primitive(receiver_ty, "Int", |ty| matches!(ty, ir::Type::Int));
    let is_float =
        type_is_named_or_primitive(receiver_ty, "Float", |ty| matches!(ty, ir::Type::Float));
    if args.is_empty() && method == "toDecimal" && (is_int || is_float) {
        let helper = if is_int { "fromInt" } else { "fromFloat" };
        return Some(format!("lume.core.LumeDecimal.{helper}({receiver})"));
    }
    if args.is_empty() && method == "sqrt" && (is_int || is_float) {
        return Some(format!("lume.core.LumeRuntime.sqrt({receiver})"));
    }
    if args.is_empty() && method == "log" && is_float {
        return Some(format!("lume.core.LumeRuntime.log({receiver})"));
    }
    if args.is_empty() && method == "abs" && (is_int || is_float) {
        return Some(format!("lume.core.LumeRuntime.abs({receiver})"));
    }
    if args.len() == 1 && method == "pow" && (is_int || is_float) {
        return Some(format!(
            "lume.core.LumeRuntime.pow({receiver}, {})",
            args[0]
        ));
    }
    if is_int
        && ((args.is_empty() && method == "wrappingNeg")
            || (args.len() == 1
                && matches!(
                    method,
                    "wrappingAdd"
                        | "wrappingSub"
                        | "wrappingMul"
                        | "checkedAdd"
                        | "checkedSub"
                        | "checkedMul"
                        | "checkedPow"
                )))
    {
        let suffix = if args.is_empty() {
            String::new()
        } else {
            format!(", {}", args[0])
        };
        return Some(format!(
            "lume.core.LumeRuntime.{method}({receiver}{suffix})"
        ));
    }
    if args.is_empty() && matches!(method, "floor" | "ceil" | "round") && is_float {
        return Some(format!("lume.core.LumeRuntime.{method}({receiver})"));
    }
    if args.is_empty() && method == "toInt" && is_float {
        return Some(format!("lume.core.LumeRuntime.toInt({receiver})"));
    }
    if args.is_empty() && method == "toFloat" && is_int {
        return Some(format!("lume.core.LumeRuntime.toFloat({receiver})"));
    }
    if method != "compareTo" {
        return None;
    }
    let [other] = args else {
        return None;
    };
    if is_int {
        return Some(format!(
            "((long) java.lang.Long.compare({receiver}, {other}))"
        ));
    }
    if is_float {
        return Some(format!(
            "((long) java.lang.Double.compare({receiver}, {other}))"
        ));
    }
    if type_is_named_or_primitive(receiver_ty, "Str", |ty| matches!(ty, ir::Type::Str)) {
        return Some(format!("((long) {receiver}.compareTo({other}))"));
    }
    None
}

fn java_local_name(function: &ir::Function, local: &ir::Local) -> String {
    let emitted_name = |name: &str| {
        name.strip_prefix(ir::TYPE_METADATA_PREFIX)
            .map(|parameter| format!("__type_{}", java_member_name(parameter)))
            .unwrap_or_else(|| java_member_name(name))
    };
    let base = emitted_name(&local.name);
    let ordinal = function
        .locals
        .iter()
        .take_while(|candidate| candidate.id != local.id)
        .filter(|candidate| emitted_name(&candidate.name) == base)
        .count()
        + 1;
    if ordinal == 1 {
        base
    } else {
        format!("{base}{ordinal}")
    }
}

fn java_default_value(ty: &ir::Type) -> String {
    if is_java_void_type(ty) {
        return "lume.core.LumeUnit.INSTANCE".to_string();
    }
    if type_is_named_or_primitive(ty, "Bool", |ty| matches!(ty, ir::Type::Bool)) {
        "false".to_string()
    } else if type_is_named_or_primitive(ty, "Int", |ty| matches!(ty, ir::Type::Int)) {
        "0L".to_string()
    } else if type_is_named_or_primitive(ty, "Float", |ty| matches!(ty, ir::Type::Float)) {
        "0.0".to_string()
    } else if is_named_builtin(ty, "Decimal") {
        "lume.core.LumeDecimal.fromInt(0L)".to_string()
    } else if type_is_named_or_primitive(ty, "Str", |ty| matches!(ty, ir::Type::Str)) {
        java_string_literal("")
    } else {
        "null".to_string()
    }
}

fn type_is_named_or_primitive(
    ty: &ir::Type,
    name: &str,
    primitive: impl FnOnce(&ir::Type) -> bool,
) -> bool {
    primitive(ty)
        || matches!(ty, ir::Type::Named { name: ty_name, args } if ty_name == name && args.is_empty())
}

fn is_java_void_type(ty: &ir::Type) -> bool {
    matches!(ty, ir::Type::Unit)
        || matches!(ty, ir::Type::Named { name, args } if name == "Unit" && args.is_empty())
}

fn source_literal_type(expr: &core::Expr) -> Option<ir::Type> {
    match expr {
        core::Expr::Integer { .. } => Some(ir::Type::Int),
        core::Expr::Float { .. } => Some(ir::Type::Float),
        core::Expr::Decimal { .. } => Some(ir::Type::named("Decimal")),
        core::Expr::String { .. } => Some(ir::Type::Str),
        core::Expr::Bool { .. } => Some(ir::Type::Bool),
        core::Expr::Unit { .. } => Some(ir::Type::Unit),
        core::Expr::Spread { value, .. } => source_literal_type(value),
        _ => None,
    }
}

fn type_is_int_like(ty: &ir::Type) -> bool {
    type_is_named_or_primitive(ty, "Int", |ty| matches!(ty, ir::Type::Int))
}

fn intrinsic_numeric_binary_expr(
    left_ty: &ir::Type,
    right_ty: &ir::Type,
    operator: &str,
    left: &str,
    right: &str,
) -> Option<String> {
    if is_named_builtin(left_ty, "Decimal") && is_named_builtin(right_ty, "Decimal") {
        let method = match operator {
            "+" => "add",
            "-" => "sub",
            "*" => "mul",
            "/" => "div",
            "%" => "rem",
            _ => return None,
        };
        return Some(format!("{left}.{method}({right})"));
    }
    if !type_is_int_like(left_ty) || !type_is_int_like(right_ty) {
        return None;
    }
    let helper = match operator {
        "+" => "addInt",
        "-" => "subInt",
        "*" => "mulInt",
        "/" => "divInt",
        "%" => "remInt",
        _ => return None,
    };
    Some(format!("lume.core.LumeRuntime.{helper}({left}, {right})"))
}

fn emit_pattern_literal(expr: &ast::Expr) -> Option<String> {
    match expr {
        ast::Expr::Integer { raw, .. } => Some(format!("{raw}L")),
        ast::Expr::Float { raw, .. } => Some(raw.clone()),
        ast::Expr::Decimal { raw, .. } => Some(format!(
            "lume.core.LumeDecimal.literal({})",
            java_string_literal(&raw.trim_end_matches('d').replace('_', ""))
        )),
        ast::Expr::String { raw, .. } => {
            Some(java_string_literal(&decode_lume_string_literal(raw)))
        }
        ast::Expr::Bool { value, .. } => Some(value.to_string()),
        ast::Expr::Unit { .. } => Some("lume.core.LumeUnit.INSTANCE".to_string()),
        ast::Expr::Unary {
            op: ast::UnaryOp::Neg,
            expr,
            ..
        } => {
            let literal = emit_pattern_literal(expr)?;
            Some(if matches!(expr.as_ref(), ast::Expr::Decimal { .. }) {
                format!("{literal}.neg()")
            } else {
                format!("(-{literal})")
            })
        }
        ast::Expr::Group { inner, .. } => emit_pattern_literal(inner),
        _ => None,
    }
}

fn core_enum_case_fields(
    case_name: &str,
    value_ty: &ir::Type,
) -> Option<Vec<(&'static str, ir::Type)>> {
    let owner = core_enum_case_owner(case_name)?;
    let ir::Type::Named { name, args } = value_ty else {
        return None;
    };
    if name != owner {
        return None;
    }
    match (owner, case_name, args.as_slice()) {
        ("Option", "Some", [value]) => Some(vec![("value", value.clone())]),
        ("Option", "None", [_]) => Some(Vec::new()),
        ("Result", "Ok", [value, _]) => Some(vec![("value", value.clone())]),
        ("Result", "Err", [_, error]) => Some(vec![("error", error.clone())]),
        ("Either", "Left", [left, _]) => Some(vec![("value", left.clone())]),
        ("Either", "Right", [_, right]) => Some(vec![("value", right.clone())]),
        ("FileError", "NotFound" | "AccessDenied" | "Closed", []) => {
            Some(vec![("path", ir::Type::Str)])
        }
        ("FileError", "InvalidEncoding", []) => {
            Some(vec![("path", ir::Type::Str), ("offset", ir::Type::Int)])
        }
        ("FileError", "IoFailure", []) => Some(vec![
            ("operation", ir::Type::Str),
            ("path", ir::Type::Str),
            ("message", ir::Type::Str),
        ]),
        ("SeekFrom", "Start" | "Current" | "End", []) => Some(Vec::new()),
        ("Rounding", name, []) if crate::decimal::is_rounding_name(name) => Some(Vec::new()),
        _ => None,
    }
}

fn lifted_success_type(ty: &ir::Type) -> Option<ir::Type> {
    match ty {
        ir::Type::Named { name, args } if name == "Option" && args.len() == 1 => {
            args.first().cloned()
        }
        ir::Type::Named { name, args } if name == "Result" && args.len() == 2 => {
            args.first().cloned()
        }
        ir::Type::Named { name, args } if name == "Either" && args.len() == 2 => {
            args.get(1).cloned()
        }
        _ => None,
    }
}

fn find_source_call_arg(
    args: &[core::CallArg],
    span: crate::source::Span,
) -> Option<&core::CallArg> {
    args.iter().find_map(|arg| {
        if arg.span == span {
            return Some(arg);
        }
        match &arg.value {
            core::Expr::RecordLiteral { fields, .. }
            | core::Expr::ContextualNew { args: fields, .. } => find_source_call_arg(fields, span),
            _ => None,
        }
    })
}

fn is_unit_literal(expr: &core::Expr) -> bool {
    matches!(expr, core::Expr::Unit { .. })
}

fn is_named_builtin(ty: &ir::Type, expected: &str) -> bool {
    matches!(ty, ir::Type::Named { name, args } if name == expected && args.is_empty())
}

fn type_is_str(ty: &ir::Type) -> bool {
    type_is_named_or_primitive(ty, "Str", |ty| matches!(ty, ir::Type::Str))
}

fn type_is_numeric(ty: &ir::Type) -> bool {
    type_is_named_or_primitive(ty, "Int", |ty| matches!(ty, ir::Type::Int))
        || type_is_float_like(ty)
}

fn type_is_float_like(ty: &ir::Type) -> bool {
    type_is_named_or_primitive(ty, "Float", |ty| matches!(ty, ir::Type::Float))
}

fn java_type_contains_type_param(ty: &ir::Type) -> bool {
    match ty {
        ir::Type::TypeParam(_) => true,
        ir::Type::Named { args, .. } | ir::Type::Union(args) => {
            args.iter().any(java_type_contains_type_param)
        }
        ir::Type::Record(fields) => fields
            .iter()
            .any(|field| java_type_contains_type_param(&field.ty)),
        ir::Type::Function { params, ret } => {
            params.iter().any(java_type_contains_type_param) || java_type_contains_type_param(ret)
        }
        ir::Type::Unknown
        | ir::Type::Never
        | ir::Type::Unit
        | ir::Type::Bool
        | ir::Type::Int
        | ir::Type::Float
        | ir::Type::Str => false,
    }
}

fn java_type_contains_unknown(ty: &ir::Type) -> bool {
    match ty {
        ir::Type::Unknown => true,
        ir::Type::Named { args, .. } | ir::Type::Union(args) => {
            args.iter().any(java_type_contains_unknown)
        }
        ir::Type::Record(fields) => fields
            .iter()
            .any(|field| java_type_contains_unknown(&field.ty)),
        ir::Type::Function { params, ret } => {
            params.iter().any(java_type_contains_unknown) || java_type_contains_unknown(ret)
        }
        ir::Type::TypeParam(_)
        | ir::Type::Never
        | ir::Type::Unit
        | ir::Type::Bool
        | ir::Type::Int
        | ir::Type::Float
        | ir::Type::Str => false,
    }
}

fn java_type_needs_reference_cast(ty: &ir::Type) -> bool {
    match ty {
        ir::Type::Named { name, args } => {
            !args.is_empty()
                || (java_named_builtin_value(name).is_none() && !is_reflection_type(name))
        }
        ir::Type::TypeParam(_)
        | ir::Type::Union(_)
        | ir::Type::Record(_)
        | ir::Type::Function { .. } => true,
        ir::Type::Unknown
        | ir::Type::Never
        | ir::Type::Unit
        | ir::Type::Bool
        | ir::Type::Int
        | ir::Type::Float
        | ir::Type::Str => false,
    }
}

fn java_type_params_are_bound(ty: &ir::Type, bound: &[String]) -> bool {
    match ty {
        ir::Type::TypeParam(name) => bound.iter().any(|param| param == name),
        ir::Type::Named { args, .. } | ir::Type::Union(args) => args
            .iter()
            .all(|arg| java_type_params_are_bound(arg, bound)),
        ir::Type::Record(fields) => fields
            .iter()
            .all(|field| java_type_params_are_bound(&field.ty, bound)),
        ir::Type::Function { params, ret } => {
            params
                .iter()
                .all(|param| java_type_params_are_bound(param, bound))
                && java_type_params_are_bound(ret, bound)
        }
        ir::Type::Unknown
        | ir::Type::Never
        | ir::Type::Unit
        | ir::Type::Bool
        | ir::Type::Int
        | ir::Type::Float
        | ir::Type::Str => true,
    }
}

fn refine_java_expected_type(expected: &ir::Type, actual: &ir::Type) -> ir::Type {
    match (expected, actual) {
        (ir::Type::Unknown, actual) => actual.clone(),
        (
            ir::Type::Named {
                name: expected_name,
                args: expected_args,
            },
            ir::Type::Named {
                name: actual_name,
                args: actual_args,
            },
        ) if expected_name == actual_name && expected_args.len() == actual_args.len() => {
            ir::Type::Named {
                name: expected_name.clone(),
                args: expected_args
                    .iter()
                    .zip(actual_args)
                    .map(|(expected, actual)| refine_java_expected_type(expected, actual))
                    .collect(),
            }
        }
        (
            ir::Type::Function {
                params: expected_params,
                ret: expected_ret,
            },
            ir::Type::Function {
                params: actual_params,
                ret: actual_ret,
            },
        ) if expected_params.len() == actual_params.len() => ir::Type::Function {
            params: expected_params
                .iter()
                .zip(actual_params)
                .map(|(expected, actual)| refine_java_expected_type(expected, actual))
                .collect(),
            ret: Box::new(refine_java_expected_type(expected_ret, actual_ret)),
        },
        _ => expected.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_member_signatures_follow_shared_descriptors() {
        let names = JavaNames::from_external_classes(&HashMap::new());
        let map = ir::Type::Named {
            name: "Map".into(),
            args: vec![ir::Type::Str, ir::Type::Int],
        };
        for (receiver, method, arity) in [
            (ir::Type::Int, "checkedAdd", 1),
            (ir::Type::Float, "toDecimal", 0),
            (ir::Type::Str, "replaceAll", 2),
            (ir::Type::named("Char"), "repeat", 1),
            (ir::Type::list(ir::Type::Int), "map", 1),
            (map, "get", 1),
            (ir::Type::option(ir::Type::Str), "orElse", 1),
            (ir::Type::option(ir::Type::Str), "toResult", 1),
            (ir::Type::named("Type"), "annotation", 0),
        ] {
            let signature = crate::stdlib::method_signature(&receiver, method, arity)
                .unwrap_or_else(|| panic!("missing descriptor for {receiver:?}.{method}"));
            assert_eq!(
                builtin_method_return_type(&receiver, method, arity, &names),
                Some(signature.return_ty)
            );
            let specs = builtin_method_param_specs(&receiver, method, arity, &names).unwrap();
            assert_eq!(specs.len(), signature.params.len());
            for (index, spec) in specs.iter().enumerate() {
                assert_eq!(spec.name.as_ref(), signature.param_names.get(index));
                assert_eq!(spec.ty, signature.params[index]);
                assert_eq!(
                    spec.variadic,
                    signature.variadic && index + 1 == specs.len()
                );
            }
        }
        assert!(builtin_method_param_specs(&ir::Type::Int, "checkedAdd", 0, &names).is_none());
        assert!(
            builtin_method_return_type(&ir::Type::Str, "notAStdlibMethod", 0, &names).is_none()
        );
    }

    #[test]
    fn native_getters_follow_descriptor_flags_and_owner_generics() {
        let names = JavaNames::from_external_classes(&HashMap::new());
        for (receiver, name) in [
            (ir::Type::Str, "size"),
            (ir::Type::named("Decimal"), "scale"),
            (ir::Type::list(ir::Type::Str), "first"),
            (ir::Type::option(ir::Type::Int), "isSet"),
            (ir::Type::named("Type"), "name"),
            (ir::Type::named("Field"), "isPrivate"),
            (ir::Type::named("FileStream"), "position"),
        ] {
            let signature = crate::stdlib::method_signature(&receiver, name, 0).unwrap();
            assert!(signature.getter, "{receiver:?}.{name}");
            assert_eq!(
                java_builtin_getter_type(&receiver, name, &names),
                Some(signature.return_ty)
            );
        }
        assert_eq!(
            java_builtin_getter_type(&ir::Type::list(ir::Type::Str), "first", &names),
            Some(ir::Type::option(ir::Type::Str))
        );
        assert!(java_builtin_getter_type(&ir::Type::Str, "trim", &names).is_none());
        assert!(java_builtin_getter_type(&ir::Type::named("Unrelated"), "size", &names).is_none());
    }

    #[test]
    fn native_static_returns_follow_shared_descriptors() {
        let bundle = BackendBundle {
            root_path: PathBuf::new(),
            root_display_path: String::new(),
            core_bodies: HashMap::new(),
            ir: ir::Program::default(),
            descriptors: Default::default(),
            function_source_paths: HashMap::new(),
        };
        let function = ir::Function::new("test", FunctionKind::TopLevel, ir::Type::Unit);
        let names = JavaNames::from_external_classes(&HashMap::new());
        let support = JavaIrSupport::new(&bundle, &function, &names);
        for (owner, method, arity) in [
            ("Int", "parse", 1),
            ("Float", "parse", 1),
            ("Decimal", "parse", 1),
            ("Math", "min", 2),
            ("Vector", "fill", 2),
            ("File", "readText", 1),
        ] {
            let signature = crate::stdlib::static_method_signature(owner, method, arity).unwrap();
            assert_eq!(
                support.named_runtime_call_return_type(&[owner.into(), method.into()], arity),
                Some(signature.return_ty)
            );
        }

        let mut names = names;
        names
            .java_types
            .insert("Regex".into(), "lume.core.LumeRegex".into());
        let support = JavaIrSupport::new(&bundle, &function, &names);
        for method in ["compile", "escape"] {
            let signature = crate::stdlib::static_method_signature("Regex", method, 1).unwrap();
            assert_eq!(
                support.named_runtime_call_return_type(&["Regex".into(), method.into()], 1),
                Some(signature.return_ty)
            );
        }
        names
            .java_types
            .insert("Regex".into(), "third.party.Regex".into());
        let support = JavaIrSupport::new(&bundle, &function, &names);
        assert!(
            support
                .named_runtime_call_return_type(&["Regex".into(), "compile".into()], 1)
                .is_none()
        );
    }

    #[test]
    fn foreign_java_types_keep_stub_signatures_instead_of_native_namesakes() {
        let mut names = JavaNames::from_external_classes(&HashMap::new());
        let receiver = ir::Type::list(ir::Type::Int);
        assert!(builtin_method_param_specs(&receiver, "add", 1, &names).is_some());
        names
            .java_types
            .insert("Vector".into(), "third.party.Vector".into());
        assert!(builtin_method_param_specs(&receiver, "add", 1, &names).is_none());
        assert!(builtin_method_return_type(&receiver, "add", 1, &names).is_none());
        assert!(java_builtin_getter_type(&receiver, "size", &names).is_none());
    }

    #[test]
    fn native_parameter_adapters_preserve_java_iterable_erasure_and_varargs() {
        let names = JavaNames::from_external_classes(&HashMap::new());
        let receiver = ir::Type::list(ir::Type::Int);
        let params = builtin_method_param_specs(&receiver, "addAll", 1, &names).unwrap();
        assert_eq!(params[0].ty, ir::Type::Unknown);
        let params = builtin_method_param_specs(&receiver, "flatMap", 1, &names).unwrap();
        assert_eq!(
            params[0].ty,
            ir::Type::Function {
                params: vec![ir::Type::Int],
                ret: Box::new(ir::Type::Unknown),
            }
        );

        let signature = crate::stdlib::method_signature(&receiver, "new", 3).unwrap();
        assert!(signature.variadic);
        let expected_names = signature.param_names.clone();
        let expected_types = signature.params.clone();
        let params = native_signature_param_specs(signature);
        assert!(params.last().unwrap().variadic);
        assert_eq!(params[0].name.as_ref(), expected_names.first());
        assert_eq!(params[0].ty, expected_types[0]);
    }

    #[test]
    fn java_imports_shorten_only_unambiguous_type_names() {
        let source = r#"// Generated by Lume Java backend.
package demo;

final class Example {
    java.time.Instant created;
    first.library.Widget first;
    second.library.Widget second;
    demo.Local local;
    String descriptor = "java.time.Instant";
}
"#;
        let local_types = HashSet::from(["Example".to_string(), "Local".to_string()]);

        let actual = use_java_imports(source, Some("demo"), &local_types);

        assert!(actual.contains("import java.time.Instant;"));
        assert!(actual.contains("Instant created;"));
        assert!(actual.contains("first.library.Widget first;"));
        assert!(actual.contains("second.library.Widget second;"));
        assert!(actual.contains("Local local;"));
        assert!(!actual.contains("import demo.Local;"));
        assert!(actual.contains("\"java.time.Instant\""));
    }
}

fn substitute_java_emit_type(ty: &ir::Type, subst: &HashMap<String, ir::Type>) -> ir::Type {
    match ty {
        ir::Type::TypeParam(name) => subst.get(name).cloned().unwrap_or_else(|| ty.clone()),
        ir::Type::Named { name, args } => ir::Type::Named {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| substitute_java_emit_type(arg, subst))
                .collect(),
        },
        ir::Type::Record(fields) => ir::Type::Record(
            fields
                .iter()
                .map(|field| ir::NamedType {
                    name: field.name.clone(),
                    ty: substitute_java_emit_type(&field.ty, subst),
                })
                .collect(),
        ),
        ir::Type::Function { params, ret } => ir::Type::Function {
            params: params
                .iter()
                .map(|param| substitute_java_emit_type(param, subst))
                .collect(),
            ret: Box::new(substitute_java_emit_type(ret, subst)),
        },
        _ => ty.clone(),
    }
}

fn java_constant(constant: &ir::Constant) -> String {
    match constant {
        ir::Constant::Unit => "lume.core.LumeUnit.INSTANCE".to_string(),
        ir::Constant::OptionNone => "lume.core.LumeRuntime.optionNone()".to_string(),
        ir::Constant::Bool(value) => value.to_string(),
        ir::Constant::Int(value) => format!("{value}L"),
        ir::Constant::Float(value) => java_float_literal(*value),
        ir::Constant::Decimal(value) => format!(
            "lume.core.LumeDecimal.literal({})",
            java_string_literal(value)
        ),
        ir::Constant::String(value) => java_string_literal(&decode_lume_string_literal(value)),
        ir::Constant::List(items) => {
            let items = items
                .iter()
                .map(java_constant)
                .collect::<Vec<_>>()
                .join(", ");
            format!("lume.core.LumeVector.of({items})")
        }
    }
}

fn java_numeric_limit(expr: &core::Expr) -> Option<&'static str> {
    let core::Expr::Member { receiver, name, .. } = expr else {
        return None;
    };
    let core::Expr::Identifier {
        name: type_name, ..
    } = receiver.as_ref()
    else {
        return None;
    };
    match (type_name.as_str(), name.as_str()) {
        ("Int", "MIN") => Some("Long.MIN_VALUE"),
        ("Int", "MAX") => Some("Long.MAX_VALUE"),
        ("Float", "MIN") => Some("-Double.MAX_VALUE"),
        ("Float", "MAX") => Some("Double.MAX_VALUE"),
        _ => None,
    }
}

fn java_numeric_limit_type(expr: &core::Expr) -> Option<ir::Type> {
    let core::Expr::Member { receiver, name, .. } = expr else {
        return None;
    };
    let core::Expr::Identifier {
        name: type_name, ..
    } = receiver.as_ref()
    else {
        return None;
    };
    match (type_name.as_str(), name.as_str()) {
        ("Int", "MIN" | "MAX") => Some(ir::Type::Int),
        ("Float", "MIN" | "MAX") => Some(ir::Type::Float),
        _ => None,
    }
}

fn constant_type(constant: &ir::Constant) -> ir::Type {
    match constant {
        ir::Constant::Unit => ir::Type::Unit,
        ir::Constant::OptionNone => ir::Type::option(ir::Type::Unknown),
        ir::Constant::Bool(_) => ir::Type::Bool,
        ir::Constant::Int(_) => ir::Type::Int,
        ir::Constant::Float(_) => ir::Type::Float,
        ir::Constant::Decimal(_) => ir::Type::named("Decimal"),
        ir::Constant::String(_) => ir::Type::Str,
        ir::Constant::List(_) => ir::Type::Unknown,
    }
}

/// Converts a declaration's type reference, mapping the declaration's own
/// type parameters to `ir::Type::TypeParam`.
fn type_ref_to_ir_with_params(reference: &TypeRef, params: &[String]) -> ir::Type {
    match reference {
        TypeRef::Named { name, args, .. } if args.is_empty() && params.contains(name) => {
            ir::Type::TypeParam(name.clone())
        }
        TypeRef::Named { name, args, .. } => ir::Type::Named {
            name: name.clone(),
            args: args
                .iter()
                .map(|arg| type_ref_to_ir_with_params(arg, params))
                .collect(),
        },
        other => type_ref_to_ir(other),
    }
}

/// The `(name, type)` fields of an ambient stdlib declaration, with its type
/// parameters as `ir::Type::TypeParam`.
fn ambient_declaration_fields(declaration: &ast::TypeDecl) -> Vec<(String, ir::Type)> {
    let params = declaration
        .type_params
        .iter()
        .map(|param| param.name.clone())
        .collect::<Vec<_>>();
    declaration
        .members
        .iter()
        .filter_map(|member| match member {
            ast::TypeMember::Field(field) => Some((
                field.name.clone(),
                field
                    .ty
                    .as_ref()
                    .map(|ty| type_ref_to_ir_with_params(ty, &params))
                    .unwrap_or(ir::Type::Unknown),
            )),
            _ => None,
        })
        .collect()
}

/// The type of constructing an ambient stdlib shape such as `Pair(a, b)`,
/// with type arguments inferred from the argument types.
fn ambient_shape_construction_type(
    name: &str,
    args: &[core::CallArg],
    mut arg_type: impl FnMut(&core::Expr) -> Option<ir::Type>,
) -> Option<ir::Type> {
    let declaration = crate::stdlib::type_declaration(name, TypeKind::Record)?;
    let fields = ambient_declaration_fields(declaration);
    let mut subst = HashMap::new();
    let mut positional = 0;
    for arg in args {
        let field = if let Some(arg_name) = &arg.name {
            fields.iter().find(|(field_name, _)| field_name == arg_name)
        } else {
            let field = fields.get(positional);
            positional += 1;
            field
        };
        if let Some((_, ir::Type::TypeParam(param))) = field
            && let Some(ty) = arg_type(&arg.value)
            && !matches!(ty, ir::Type::Unknown)
        {
            subst.entry(param.clone()).or_insert(ty);
        }
    }
    Some(ir::Type::Named {
        name: declaration.name.clone(),
        args: declaration
            .type_params
            .iter()
            .map(|param| subst.get(&param.name).cloned().unwrap_or(ir::Type::Unknown))
            .collect(),
    })
}

fn type_ref_to_ir(reference: &TypeRef) -> ir::Type {
    match reference {
        TypeRef::Wildcard { .. } => ir::Type::Unknown,
        TypeRef::Named { name, args, .. } if name == "Never" && args.is_empty() => ir::Type::Never,
        TypeRef::Named { name, args, .. } => ir::Type::Named {
            name: name.clone(),
            args: args.iter().map(type_ref_to_ir).collect(),
        },
        TypeRef::Union { members, .. } => {
            ir::Type::Union(members.iter().map(type_ref_to_ir).collect())
        }
        TypeRef::Record { fields, .. } => ir::Type::Record(
            fields
                .iter()
                .map(|field| ir::NamedType {
                    name: field.name.clone(),
                    ty: type_ref_to_ir(&field.ty),
                })
                .collect(),
        ),
        TypeRef::Function { params, ret, .. } => ir::Type::Function {
            params: params.iter().map(type_ref_to_ir).collect(),
            ret: Box::new(type_ref_to_ir(ret)),
        },
    }
}

fn java_float_literal(value: f64) -> String {
    let mut rendered = value.to_string();
    if !rendered.contains('.') && !rendered.contains('e') && !rendered.contains('E') {
        rendered.push_str(".0");
    }
    rendered
}

fn java_string_literal(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn decode_lume_string_literal(raw: &str) -> String {
    let (is_raw, quoted) = raw
        .strip_prefix("raw")
        .map_or((false, raw), |quoted| (true, quoted));
    let body = if quoted.starts_with("\"\"\"") && quoted.ends_with("\"\"\"") && quoted.len() >= 6 {
        &quoted[3..quoted.len() - 3]
    } else {
        quoted
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(quoted)
    };
    if is_raw {
        body.to_string()
    } else {
        decode_lume_string_contents(body)
    }
}

fn decode_lume_string_contents(body: &str) -> String {
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some('0') => out.push('\0'),
            Some('$') => out.push('$'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn sanitize_identifier(name: &str, style: IdentifierStyle) -> String {
    let mut pieces = name
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .filter(|piece| !piece.is_empty());
    let mut out = String::new();

    match style {
        IdentifierStyle::Type => {
            for piece in pieces {
                let mut chars = piece.chars();
                if let Some(first) = chars.next() {
                    out.push(first.to_ascii_uppercase());
                    out.extend(chars);
                }
            }
        }
        IdentifierStyle::Member => {
            if let Some(first_piece) = pieces.next() {
                out.push_str(first_piece);
            }
            for piece in pieces {
                let mut chars = piece.chars();
                if let Some(first) = chars.next() {
                    out.push(first.to_ascii_uppercase());
                    out.extend(chars);
                }
            }
        }
    }

    if out.is_empty() {
        out.push('_');
    }
    if out
        .chars()
        .next()
        .is_some_and(|first| !first.is_ascii_alphabetic() && first != '_')
    {
        out.insert(0, '_');
    }
    if is_java_reserved(&out) {
        out.push('_');
    }
    out
}

fn java_builtin_getter_type(
    receiver: &ir::Type,
    name: &str,
    names: &JavaNames,
) -> Option<ir::Type> {
    // Preserve dynamic predicate access when receiver inference has been erased.
    if matches!(receiver, ir::Type::Unknown) && java_known_getter_name(name) {
        return Some(ir::Type::Unknown);
    }
    names
        .native_method_signature(receiver, name, 0)
        .filter(|signature| signature.getter)
        .map(|signature| signature.return_ty)
}

fn java_known_getter_name(name: &str) -> bool {
    matches!(
        name,
        "hasNext"
            | "isSet"
            | "isDefined"
            | "isSuccess"
            | "isEmpty"
            | "nonEmpty"
            | "isBlank"
            | "isOk"
            | "isErr"
            | "isLeft"
            | "isRight"
    )
}

#[derive(Debug, Clone, Copy)]
enum IdentifierStyle {
    Type,
    Member,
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

struct JavaPackage {
    name: Option<String>,
    relative_dir: PathBuf,
}

impl JavaPackage {
    fn from_module(module: Option<&str>) -> Self {
        let segments = module
            .into_iter()
            .flat_map(|module| module.split('/'))
            .filter(|segment| !segment.is_empty())
            .map(sanitize_package_segment)
            .collect::<Vec<_>>();
        let name = (!segments.is_empty()).then(|| segments.join("."));
        let relative_dir = segments.iter().fold(PathBuf::new(), |path, segment| {
            path.join(Path::new(segment))
        });
        Self { name, relative_dir }
    }

    fn relative_file(&self, file_name: &str) -> PathBuf {
        self.relative_dir.join(file_name)
    }
}

fn sanitize_package_segment(segment: &str) -> String {
    let mut out = segment
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    if out.is_empty() {
        out.push('_');
    }
    if out
        .chars()
        .next()
        .is_some_and(|first| !first.is_ascii_alphabetic() && first != '_')
    {
        out.insert(0, '_');
    }
    if is_java_reserved(&out) {
        out.push('_');
    }
    out
}
