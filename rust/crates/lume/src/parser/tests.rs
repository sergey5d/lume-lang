use super::*;
use crate::{lexer::lex, source::SourceFile};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn parse(src: &str) -> ParseResult {
    let file = SourceFile::new("test.lum", src);
    let lexed = lex(&file);
    assert!(
        lexed.diagnostics.is_empty(),
        "lexer diagnostics: {:#?}",
        lexed.diagnostics
    );
    parse_program(&lexed.tokens)
}

#[test]
fn parses_mixins_and_rejects_nonclass_adoption() {
    let parsed = parse("mixin Parts { count -> Int = 0 }\nclass Bag { mix Parts }");
    assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
    let program = parsed.program.unwrap();
    assert!(matches!(&program.items[0], Item::Type(decl) if decl.kind == TypeKind::Mixin));
    assert!(matches!(&program.items[1], Item::Type(decl) if decl.mixins.len() == 1));
    for (source, code) in [
        ("shape S { mix Parts }", "invalid_mixin_use"),
        ("interface I { mix Parts }", "invalid_mixin_use"),
        (
            "fn f() { mixin Parts {} }",
            "nested_declaration_in_callable",
        ),
    ] {
        let parsed = parse(source);
        assert!(
            parsed
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == code),
            "expected {code} for {source}: {:#?}",
            parsed.diagnostics
        );
    }
}

#[test]
fn parses_mixin_constructor_adoption_forms() {
    let parsed = parse(
        "mixin Parts { value Int\nnew(value Int) { this.value = value } }\nclass C {\nmix Parts\nmix Parts()\nmix Parts(1)\nmix Parts { value: 2 }\n}",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let Item::Type(class) = &parsed.program.unwrap().items[1] else {
        panic!("class")
    };
    assert_eq!(class.mixins.len(), 4);
    assert!(class.mixins[0].args.is_empty());
    assert!(class.mixins[1].args.is_empty());
    assert_eq!(class.mixins[2].args.len(), 1);
    assert!(class.mixins[3].uses_brace_syntax);
}

#[test]
fn parses_mixin_aliases_and_rejects_old_use_adoption() {
    let parsed = parse(
        "class C {\nmix First as first\nmix Second(1) as second\nmix Third { value: 2 } as third\n}",
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let Item::Type(class) = &parsed.program.unwrap().items[0] else {
        panic!("class")
    };
    assert_eq!(
        class
            .mixins
            .iter()
            .map(|adoption| adoption.alias.as_ref().unwrap().name.as_str())
            .collect::<Vec<_>>(),
        ["first", "second", "third"],
    );
    let parsed = parse("class C { use Parts }");
    assert!(
        parsed
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "mixin_use_renamed")
    );
}

#[test]
fn interfaces_are_signatures_only_and_mixins_accept_visibility() {
    let parsed = parse(
        "private mixin Hidden { fn answer() -> Int = 42 }\ninternal mixin Shared { ready -> Bool = true }\npublic mixin Exported {}",
    );
    assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
    let program = parsed.program.unwrap();
    let visibilities = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Type(decl) => Some(decl.visibility),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        visibilities,
        vec![
            Visibility::Private,
            Visibility::Internal,
            Visibility::Default
        ]
    );

    for source in [
        "interface I { fn answer() -> Int = 42 }",
        "interface I { fn answer() -> Int { 42 } }",
        "interface I { answer -> Int = 42 }",
        "interface I { answer -> Int { 42 } }",
        "class Outer { interface I { fn run() {} } }",
    ] {
        let parsed = parse(source);
        let diagnostic = parsed
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "interface_member_body")
            .unwrap_or_else(|| {
                panic!(
                    "expected interface_member_body for {source}: {:?}",
                    parsed.diagnostics
                )
            });
        assert!(diagnostic.helps.iter().any(|help| help.contains("mixin")));
    }
}

#[test]
fn interfaces_reject_storage_but_allow_getter_and_method_signatures() {
    let accepted = parse("interface Contract {\nid -> Int\nfn read() -> Str\n}");
    assert!(
        accepted.diagnostics.is_empty(),
        "{:?}",
        accepted.diagnostics
    );
    let program = accepted.program.expect("program");
    let Item::Type(contract) = &program.items[0] else {
        panic!("expected Contract interface");
    };
    assert_eq!(contract.members.len(), 2);
    assert!(
        contract.members.iter().all(|member| {
            matches!(member, TypeMember::Method(method) if method.body.is_none())
        })
    );
    for field in [
        "id Int",
        "id Int = 1",
        "var id Int",
        "private id Int",
        "internal id Int",
    ] {
        let parsed = parse(&format!("interface Contract {{ {field} }}"));
        let diagnostic = parsed
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.code == "interface_field")
            .unwrap_or_else(|| panic!("accepted {field}: {:?}", parsed.diagnostics));
        assert!(
            diagnostic
                .helps
                .iter()
                .any(|help| help.contains("id -> Type"))
        );
    }
}

#[test]
fn interfaces_reject_all_nested_declaration_kinds() {
    for declaration in [
        "class Nested {}",
        "shape Nested { value Int }",
        "interface Nested {}",
        "object Nested {}",
        "annotation Nested {}",
        "mixin Nested {}",
        "type Nested = Str",
        "type Nested = class Present { value Str } | object Missing {}",
    ] {
        for owner in ["interface Contract", "class Outer { interface Contract"] {
            let closing = if owner.starts_with("class") {
                "}}"
            } else {
                "}"
            };
            let parsed = parse(&format!("{owner} {{\n{declaration}\n{closing}"));
            let diagnostic = parsed
                .diagnostics
                .iter()
                .find(|diagnostic| diagnostic.code == "interface_nested_declaration")
                .unwrap_or_else(|| {
                    panic!(
                        "accepted {declaration} in {owner}: {:?}",
                        parsed.diagnostics
                    )
                });
            assert!(
                diagnostic
                    .message
                    .contains("getter (`name -> Type`) and 'fn' signatures")
            );
            assert!(
                diagnostic
                    .helps
                    .iter()
                    .any(|help| help.contains("module scope"))
            );
        }
    }
}

fn parse_expr_only(src: &str) -> Expr {
    let file = SourceFile::new("test.lum", src);
    let lexed = lex(&file);
    assert!(
        lexed.diagnostics.is_empty(),
        "lexer diagnostics: {:#?}",
        lexed.diagnostics
    );
    let mut parser = Parser::new(&lexed.tokens);
    let expr = parser.parse_expr().expect("expression");
    parser.skip_newlines();
    assert!(parser.at(TokenKind::Eof), "unexpected trailing tokens");
    assert!(
        parser.diagnostics.is_empty(),
        "parser diagnostics: {:#?}",
        parser.diagnostics
    );
    expr
}

fn parse_pattern_only(src: &str) -> (Pattern, Vec<Diagnostic>) {
    let file = SourceFile::new("test.lum", src);
    let lexed = lex(&file);
    assert!(
        lexed.diagnostics.is_empty(),
        "lexer diagnostics: {:#?}",
        lexed.diagnostics
    );
    let mut parser = Parser::new(&lexed.tokens);
    let pattern = parser.parse_pattern().expect("pattern");
    parser.skip_newlines();
    assert!(parser.at(TokenKind::Eof), "unexpected trailing tokens");
    (pattern, parser.diagnostics)
}

fn assert_lexes_unsupported_operator(src: &str, operator: &str) {
    let file = SourceFile::new("test.lum", src);
    let lexed = lex(&file);
    assert!(
        lexed
            .diagnostics
            .iter()
            .any(|diag| diag.code == "unsupported_operator" && diag.message.contains(operator)),
        "expected unsupported operator rejection for {operator}, got {:#?}",
        lexed.diagnostics
    );
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("workspace root")
}

fn collect_lum_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).expect("read dir");
    for entry in entries {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "failures") {
                continue;
            }
            collect_lum_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "lum") {
            out.push(path);
        }
    }
}

#[test]
fn parses_top_level_bindings() {
    let result = parse(
        r#"
seed Int = 1
private internalSeed Int = 0
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    assert_eq!(program.items.len(), 2);
    assert!(matches!(
        &program.items[0],
        Item::Statement(Stmt::Binding(_))
    ));
    assert!(matches!(
        &program.items[1],
        Item::Statement(Stmt::Binding(_))
    ));
}

#[test]
fn applies_contextual_visibility_defaults() {
    let result = parse(
        r#"
helper Int = 1
public exposed Int = 2

class Hidden {
    value Int
    private secret Int = 0

    fn read() -> Int = this.value
}

public class Exposed {}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");

    let Item::Statement(Stmt::Binding(helper)) = &program.items[0] else {
        panic!("expected private helper binding")
    };
    assert_eq!(helper.visibility, Visibility::Private);

    let Item::Statement(Stmt::Binding(exposed)) = &program.items[1] else {
        panic!("expected public binding")
    };
    assert_eq!(exposed.visibility, Visibility::Default);

    let Item::Type(hidden) = &program.items[2] else {
        panic!("expected private class")
    };
    assert_eq!(hidden.visibility, Visibility::Private);
    let TypeMember::Field(value) = &hidden.members[0] else {
        panic!("expected public field")
    };
    assert_eq!(value.visibility, Visibility::Default);
    let TypeMember::Field(secret) = &hidden.members[1] else {
        panic!("expected private field")
    };
    assert_eq!(secret.visibility, Visibility::Private);
    let TypeMember::Method(read) = &hidden.members[2] else {
        panic!("expected public method")
    };
    assert_eq!(read.visibility, Visibility::Default);

    let Item::Type(exposed) = &program.items[3] else {
        panic!("expected public class")
    };
    assert_eq!(exposed.visibility, Visibility::Default);
}

#[test]
fn rejects_non_public_interface_members() {
    let result = parse(
        r#"
interface Reader {
    private fn read() -> Str
    internal closed -> Bool
}
"#,
    );
    let diagnostics = result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code == "interface_member_visibility")
        .count();
    assert_eq!(diagnostics, 2, "{:#?}", result.diagnostics);
}

#[test]
fn parses_internal_declarations_and_members() {
    let result = parse(
        r#"
internal seed Int = 1

internal class Counter {
    internal var value Int = 0
    internal fn increment() -> Unit = this.value += 1
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Statement(Stmt::Binding(seed)) = &program.items[0] else {
        panic!("expected internal binding")
    };
    assert_eq!(seed.visibility, Visibility::Internal);
    let Item::Type(counter) = &program.items[1] else {
        panic!("expected internal class")
    };
    assert_eq!(counter.visibility, Visibility::Internal);
    assert!(counter.members.iter().all(|member| match member {
        TypeMember::Field(field) => field.visibility == Visibility::Internal,
        TypeMember::Method(method) => method.visibility == Visibility::Internal,
        TypeMember::Case(_) => false,
    }));
}

#[test]
fn rejects_top_level_mutable_bindings() {
    let result = parse(
        r#"
var counter Int = 0
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "top_level_mutable_binding"
                && diag
                    .message
                    .contains("top-level mutable bindings are not allowed")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_top_level_control_flow_statements() {
    let result = parse(
        r#"
if true {
    println("nope")
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "unexpected_top_level_statement"
                && diag.message.contains("fn main { ... }")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_top_level_expression_statements() {
    let result = parse(
        r#"
println("nope")
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "unexpected_top_level_statement"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_function_with_range_loop() {
    let result = parse(
        r#"
fn run(limit Int) -> Int {
    var total Int = 0
    for i <- Range(0, limit) {
        total += i
    }
    total %= 1000
    return total
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    assert_eq!(program.items.len(), 1);
    match &program.items[0] {
        Item::Function(function) => {
            assert_eq!(function.name, "run");
            match &function.body {
                CallableBody::Block(block) => {
                    assert_eq!(block.statements.len(), 4);
                }
                other => panic!("expected block body, got {other:#?}"),
            }
        }
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_nested_imperative_for_loops() {
    let result = parse(
        r#"
fn run(leftValues [Int], rightValues [Int]) -> Int {
    var total Int = 0
    for left <- leftValues {
        for right <- rightValues {
            total += left + right
        }
    }
    total
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block body");
    };
    let Stmt::For(loop_stmt) = &block.statements[1] else {
        panic!("expected for statement");
    };
    assert_eq!(loop_stmt.bindings.len(), 1);
    assert!(matches!(
        loop_stmt.body.statements.as_slice(),
        [Stmt::For(_)]
    ));
}

#[test]
fn rejects_grouped_for_header() {
    let result = parse(
        r#"
fn run(values [Int]) -> Unit {
    for {
        value <- values
    } do {
        println(value)
    }
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == "missing_loop_head"
                && diagnostic
                    .message
                    .contains("for needs a condition or a generator")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_then_and_do_short_bodies() {
    for source in [
        "fn run(flag Bool) { if flag then println(1) else if !flag then println(2) else println(3) }",
        "fn run(flag Bool) { if flag then return else println(1) }",
        "fn run(flag Bool) { if flag then\n println(1)\nelse println(2)\nprintln(3) }",
        "fn run(flag Bool) -> Int = if flag then 1 else 2",
        "fn run(flag Bool) { rows = [if flag then 1 else 2]\nvalues = [\"key\": if flag then 1 else 2] }",
        "fn run(flag Bool) { if flag then if flag then println(1) else println(2) }",
        "fn run(flag Bool) { for flag do break\nprintln(1) }",
        "fn run(flag Bool) { for flag do\n if flag then break }",
        "fn run(value Int?) { if let item <- value then println(item) }",
        "fn run(value Int?) { for item <- value do println(item) }",
        "fn run(values [Pair[Int, Int]]) { for (x, y) <- values do println(x + y) }",
        "fn run(values [{ x Int }]) { for { x } <- values do println(x) }",
        "fn run(flag Bool) { result = { if flag then 1 else 2 } }",
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.is_empty(),
            "{source}\n{:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn parses_control_keyword_if_bodies_without_then() {
    let result = parse(
        r#"
fn run(flag Bool, value Int?, values [Int]) -> Int {
    if flag return
    if flag return 1
    if let item <- value return item
    if flag && value.isSome return 2 else println(0)
    if value.isNone return 3
    else if flag return 4
    else if !flag then return 5
    else return 6
    total = for item <- values {
        if item < 0 continue
        if item > 100 break
        if (value ?? continue) > item yield item
    }
    total.size
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(body) = &function.body else {
        panic!("expected block body");
    };
    assert_eq!(body.statements.len(), 7, "{:#?}", body.statements);
    let branch = |index: usize| {
        let Stmt::If(stmt) = &body.statements[index] else {
            panic!("expected if at {index}");
        };
        stmt
    };
    let returns = |block: &Block, value: bool| matches!(block.statements.as_slice(), [Stmt::Return(stmt)] if stmt.value.is_some() == value);
    assert!(returns(&branch(0).then_block, false));
    assert!(branch(0).else_branch.is_none());
    assert!(returns(&branch(1).then_block, true));
    assert!(
        branch(2)
            .condition_clauses
            .iter()
            .any(|clause| matches!(clause, IfConditionClause::Let(_)))
    );
    assert!(returns(&branch(2).then_block, true));
    assert!(branch(3).condition.is_some());
    assert!(
        matches!(&branch(3).else_branch, Some(ElseBranch::Block(block)) if matches!(block.statements.as_slice(), [Stmt::Expr(_)]))
    );
    let chained = branch(4);
    let Some(ElseBranch::If(second)) = &chained.else_branch else {
        panic!("expected else if");
    };
    assert!(returns(&second.then_block, true));
    let Some(ElseBranch::If(third)) = &second.else_branch else {
        panic!("expected second else if");
    };
    assert!(returns(&third.then_block, true));
    assert!(matches!(&third.else_branch, Some(ElseBranch::Block(block)) if returns(block, true)));
    let Stmt::Binding(binding) = &body.statements[5] else {
        panic!("expected binding");
    };
    let [
        Expr::ForYield {
            yield_body: loop_body,
            ..
        },
    ] = binding.values.as_slice()
    else {
        panic!("expected loop expression: {:#?}", binding.values);
    };
    assert_eq!(loop_body.statements.len(), 3);
    assert!(
        matches!(&loop_body.statements[0], Stmt::If(stmt) if matches!(stmt.then_block.statements.as_slice(), [Stmt::Continue(_)]))
    );
    assert!(
        matches!(&loop_body.statements[1], Stmt::If(stmt) if matches!(stmt.then_block.statements.as_slice(), [Stmt::Break(_)]))
    );
    let Stmt::If(guarded) = &loop_body.statements[2] else {
        panic!("expected if");
    };
    assert!(matches!(
        guarded.then_block.statements.as_slice(),
        [Stmt::Yield(_)]
    ));
    // The fallback `continue` belongs to the condition, not the body.
    assert!(format!("{:?}", guarded.condition).contains("Continue"));
}

#[test]
fn rejects_control_keyword_if_bodies_on_the_next_line() {
    for (source, line) in [
        (
            "fn main {\n    if flag\n        return\n    println(\"after\")\n}",
            3,
        ),
        (
            "fn main {\n    if flag then return\n    else if !flag\n        break\n    println(\"after\")\n}",
            4,
        ),
        (
            "fn main {\n    if let item <- value\n        return item\n    println(\"after\")\n}",
            3,
        ),
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.message == "expected 'then' or '{' after if condition"
                    && diagnostic.span.start_pos.line == line
            }),
            "{source}: {:#?}",
            result.diagnostics
        );
        let program = result.program.expect("program");
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        let CallableBody::Block(body) = &function.body else {
            panic!("expected block body");
        };
        // The intended body never becomes a statement of its own.
        assert!(
            body.statements
                .iter()
                .all(|stmt| !matches!(stmt, Stmt::Return(_) | Stmt::Break(_))),
            "{source}: {:#?}",
            body.statements
        );
    }
}

#[test]
fn short_if_branches_keep_construction_in_block_bodies() {
    let result = parse(
        "fn choose(flag Bool) -> { x Int } { if flag then { x: 1 } else { x: 2 } }\nfn answer(flag Bool) -> Int { if flag then { 40 } else { 0 } }\n",
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.unwrap();
    let conditional = |index| {
        let Item::Function(function) = &program.items[index] else {
            panic!("expected function")
        };
        let CallableBody::Block(block) = &function.body else {
            panic!("expected block")
        };
        let Stmt::If(stmt) = &block.statements[0] else {
            panic!("expected conditional")
        };
        stmt
    };
    let branch_expr = |block: &Block| match block.statements.as_slice() {
        [Stmt::Expr(stmt)] => stmt.expr.clone(),
        other => panic!("expected one expression, got {other:?}"),
    };
    for (index, expected) in [(0, "record"), (1, "integer")] {
        let stmt = conditional(index);
        let Some(ElseBranch::Block(else_block)) = &stmt.else_branch else {
            panic!("expected else block")
        };
        for block in [&stmt.then_block, else_block] {
            let expr = branch_expr(block);
            assert!(
                match expected {
                    "record" => matches!(expr, Expr::RecordLiteral { .. }),
                    "integer" => matches!(expr, Expr::Integer { .. }),
                    _ => unreachable!(),
                },
                "unexpected {expected} branch: {expr:?}"
            );
        }
    }
}

#[test]
fn rejects_operations_after_braced_if_branches() {
    for source in [
        "fn run(flag Bool) -> Int = if flag then { 1 } else { 2 } + 3",
        "fn run(flag Bool) -> Int = if flag { 1 } else { 2 } + 3",
        "fn run(flag Bool) -> Int { if flag then { 40 } + 2 else { 0 } }",
        "fn run(flag Bool) -> Int { if flag { 40 } + 2 else { 0 } }",
        "fn run(flag Bool) -> Str = if flag then { \"a\" } else { \"b\" }.toUpper()",
        "fn run(flag Bool) -> Str = if flag { \"a\" } else { \"b\" }\n.toUpper()",
        "fn run(flag Bool) -> Int { if flag then { x: 1 }.x else { x: 2 }.x }",
        "fn run(flag Bool) -> Int = if flag then { 1 } else if !flag then { 2 } else { 3 } * 2",
        "fn run(flag Bool) { if flag { println(1) } else { println(2) } + 3 }",
    ] {
        let result = parse(source);
        let count = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "ambiguous_if_continuation")
            .count();
        assert_eq!(count, 1, "{source}\n{:#?}", result.diagnostics);
    }
    for source in [
        "fn run(flag Bool) -> Int = (if flag then { 1 } else { 2 }) + 3",
        "fn run(flag Bool) -> Int = (if flag { 1 } else { 2 }) + 3",
        "fn run(flag Bool) -> Int = if flag { 1 } else { 2 + 3 }",
        "fn run(flag Bool) -> Int = if flag then 1 else 2 + 3",
        "fn run(flag Bool) -> Str = (if flag then { \"a\" } else { \"b\" }).toUpper()",
        "fn run(flag Bool) -> { x Int } = if flag then { x: 1 } else { x: 2 }",
        "fn run(flag Bool) { if flag { println(1) } else { println(2) }\nprintln(3) }",
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.is_empty(),
            "{source}\n{:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn rejects_binary_operators_after_try_operands() {
    for (source, operator) in [
        ("fn run(a Int?) -> Int? = Some(try a + 1)", "+"),
        ("fn run(a Int?) -> Int? = Some(try a * 2 + 1)", "*"),
        ("fn run(a Int?, b Int) -> Int? = Some(b + try a + 1)", "+"),
        ("fn run(a Int?, b Int?) -> Int? = Some(try a + try b)", "+"),
        ("fn run(a Int?) -> Bool? = Some(try a == 1)", "=="),
        ("fn run(a Int?) -> Bool? = Some(try a < 1)", "<"),
        ("fn run(a Any?) -> Bool? = Some(try a is Str)", "is"),
        (
            "fn run(a Int?, b Bool) -> Bool? = Some(try a > 0 && b)",
            ">",
        ),
        ("fn run(a Int??) -> Int? = Some(try a ?? 0)", "??"),
        ("fn run(a Int?) -> Int? = Some(try a.abs() - 1)", "-"),
        ("fn run(a Int?, c Int) -> Int? = f(try a + 1, c)", "+"),
        ("fn run(a Int?) -> Int? = Some(try try a + 1)", "+"),
        ("fn run(a Int?) -> Int? = Some(try a +\n 1)", "+"),
    ] {
        let result = parse(source);
        let found: Vec<_> = result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "ambiguous_try_operand")
            .collect();
        assert_eq!(found.len(), 1, "{source}\n{:#?}", result.diagnostics);
        assert_eq!(
            found[0].message,
            format!(
                "'try' next to '{operator}' is ambiguous: the operator could apply before or after the unwrap"
            ),
            "{source}"
        );
    }
    for source in [
        "fn run(a Int?) -> Int? = Some((try a) + 1)",
        "fn run(a Int?) -> Int? = Some(try (a + 1))",
        "fn run(a Int?, b Int) -> Int? = Some(b + try a)",
        "fn run(a Int?, b Int?) -> Int? = Some((try a) + try b)",
        "fn run(a Int?, b Int?) -> Int? = Some(try (if a.isSome() then a else b))",
        "fn run(a Int?) -> Int? = Some(try a.abs().toInt())",
        "fn run(a Int?, c Int) -> Int? = f(try a, c + 1)",
        "fn run(a Int?) -> [Int]? = Some([try a, 1 + 2])",
        "fn run(a Int?) -> Int? = Some(-try a)",
        "fn run(a Int?) -> Int? { value = try a\n Some(value + 1) }",
    ] {
        let result = parse(source);
        assert!(
            result
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.code != "ambiguous_try_operand"),
            "{source}\n{:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn short_if_statement_bodies_keep_empty_blocks_and_control_flow() {
    for source in [
        "fn run() { if true then {} }",
        "fn run() { if true then {} else {} }",
        "fn run(flag Bool) { if flag then {\n} else {\n} }",
        "fn run(flag Bool) { if flag then return else println(1) }",
        "fn run(flag Bool) { var x = 0\nif flag then x += 1 else x += 2 }",
        "fn run(flag Bool) { for true do if flag then break else continue }",
        "fn run(flag Bool) { if flag then { value = 1\nprintln(value) } }",
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.is_empty(),
            "{source}\n{:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn short_bodies_do_not_consume_following_statements() {
    let result = parse(
        "fn run() {\nif true then println(1)\nprintln(2)\nfor false do println(3)\nprintln(4)\nfor x <- [1] do println(x)\nprintln(5)\n}",
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.unwrap();
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function")
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block")
    };
    assert_eq!(block.statements.len(), 6);
    let Stmt::If(stmt) = &block.statements[0] else {
        panic!("expected if")
    };
    assert_eq!(stmt.then_block.statements.len(), 1);
    let Stmt::Loop(stmt) = &block.statements[2] else {
        panic!("expected condition loop")
    };
    assert_eq!(stmt.body.statements.len(), 1);
    let Stmt::For(stmt) = &block.statements[4] else {
        panic!("expected for")
    };
    assert_eq!(stmt.body.statements.len(), 1);
}

#[test]
fn short_if_else_binds_to_the_nearest_if() {
    let result = parse("fn run(a Bool, b Bool) { if a then if b then println(1) else println(2) }");
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.unwrap();
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function")
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block")
    };
    let Stmt::If(outer) = &block.statements[0] else {
        panic!("expected outer if")
    };
    assert!(outer.else_branch.is_none());
    let Stmt::If(inner) = &outer.then_block.statements[0] else {
        panic!("expected inner if")
    };
    assert!(inner.else_branch.is_some());
}

#[test]
fn rejects_wrong_or_missing_short_body_markers() {
    for source in [
        "fn run() { if true: println(1) }",
        "fn run() { for true: break }",
        "fn run() { for x <- [1]: println(x) }",
        "fn run() { if true do println(1) }",
        "fn run() { for true then break }",
        "fn run() { for { x <- [1] } then println(x) }",
        "fn run() { if true then }",
        "fn run() { for true do }",
        "fn run() -> Int = if true then 1",
        "fn run(flag Bool) -> Int = if flag return 1 else 2",
        "fn run(flag Bool) { value = if flag return else 1 }",
        "fn run(flag Bool) { if flag println(1) }",
        "fn run(flag Bool) { if flag\n return }",
        "fn run(flag Bool) { if flag then return else if !flag\n break }",
    ] {
        let result = parse(source);
        assert!(
            !result.diagnostics.is_empty(),
            "unexpectedly parsed: {source}"
        );
    }
    let result = parse("fn run() { then = 1 }");
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.message == "then is a keyword")
    );
}

#[test]
fn parses_single_generator_do_bodies_and_block_shorthand() {
    for source in [
        r#"
fn run(values [Int]) -> Unit {
    for value <- values do println(value)
}
"#,
        r#"
fn run(values [Int]) -> Unit {
    for value <- values do
        if value > 0 {
            println(value)
        }
}
"#,
        r#"
fn run(values [Int]) -> Unit {
    for value <- values do {
        println(value)
    }
}
"#,
        r#"
fn run(values [Int]) -> Unit {
    for value <- values {
        println(value)
    }
}
"#,
    ] {
        let result = parse(source);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let program = result.program.expect("program");
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        let CallableBody::Block(block) = &function.body else {
            panic!("expected function block");
        };
        let Stmt::For(loop_stmt) = &block.statements[0] else {
            panic!("expected for statement");
        };
        assert_eq!(loop_stmt.bindings.len(), 1);
        assert_eq!(loop_stmt.body.statements.len(), 1);
    }
}

#[test]
fn parses_for_with_single_statement_do_body() {
    for source in [
        r#"
fn run(values [Int]) -> Unit {
    for value <- values do println(value)
}
"#,
        r#"
fn run(values [Int]) -> Unit {
    for value <- values do
        if value > 0 {
            println(value)
        } else {
            println(0)
        }
}
"#,
    ] {
        let result = parse(source);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let program = result.program.expect("program");
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        let CallableBody::Block(block) = &function.body else {
            panic!("expected function block");
        };
        let Stmt::For(loop_stmt) = &block.statements[0] else {
            panic!("expected for statement");
        };
        assert_eq!(loop_stmt.body.statements.len(), 1);
    }
}

#[test]
fn parses_condition_loops() {
    let result = parse(
        r#"
fn consume(start Int) -> Unit {
    var current = start
    for current > 0 {
        println(current)
        current -= 1
    }
    for true {
        break
    }
    for (current < 10) && !false do current += 1
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function declaration");
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block body");
    };
    let Stmt::Loop(counting) = &block.statements[1] else {
        panic!("expected condition loop");
    };
    assert!(matches!(counting.condition, Expr::Binary { .. }));
    assert_eq!(counting.body.statements.len(), 2);
    let Stmt::Loop(endless) = &block.statements[2] else {
        panic!("expected condition loop");
    };
    assert!(matches!(endless.condition, Expr::Bool { value: true, .. }));
    let Stmt::Loop(short) = &block.statements[3] else {
        panic!("expected condition loop");
    };
    assert!(matches!(short.condition, Expr::Binary { .. }));
    assert_eq!(short.body.statements.len(), 1);
}

#[test]
fn freely_mixes_boolean_and_let_condition_clauses() {
    let result = parse(
        r#"
fn choose(ready Bool, maybe Int?) -> Int {
    if ready &&
        let first <- maybe &&
        first > 0 {
        println(first)
    }

    if let second <- maybe && ready && second > 0 {
        println(second)
    }

    return if ready &&
        let selected <- maybe &&
        selected > 0 {
        selected
    } else {
        0
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function declaration");
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block body");
    };

    let Stmt::If(boolean_first) = &block.statements[0] else {
        panic!("expected if statement");
    };
    assert_eq!(boolean_first.condition_clauses.len(), 3);
    assert!(matches!(
        boolean_first.condition_clauses[0],
        IfConditionClause::Expr(_)
    ));
    assert!(matches!(
        boolean_first.condition_clauses[1],
        IfConditionClause::Let(_)
    ));
    assert!(matches!(
        boolean_first.condition_clauses[2],
        IfConditionClause::Expr(_)
    ));

    let Stmt::If(let_first) = &block.statements[1] else {
        panic!("expected if statement");
    };
    assert_eq!(let_first.condition_clauses.len(), 2);
    assert!(matches!(
        let_first.condition_clauses[0],
        IfConditionClause::Let(_)
    ));
    assert!(matches!(
        let_first.condition_clauses[1],
        IfConditionClause::Expr(_)
    ));
    let Stmt::Return(return_stmt) = &block.statements[2] else {
        panic!("expected return statement");
    };
    assert!(matches!(
        return_stmt.value,
        Some(Expr::If {
            ref condition_clauses,
            ..
        }) if condition_clauses.len() == 3
            && matches!(condition_clauses[0], IfConditionClause::Expr(_))
            && matches!(condition_clauses[1], IfConditionClause::Let(_))
            && matches!(condition_clauses[2], IfConditionClause::Expr(_))
    ));
}

#[test]
fn parses_multiline_boolean_condition_after_operators() {
    let result = parse(
        r#"
fn valid(a Bool, b Bool, c Bool) -> Bool {
    if a &&
        b &&
        c {
        return true
    }
    false
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn preserves_boolean_precedence_in_control_flow_headers() {
    let result = parse(
        r#"
fn choose(a Bool, b Bool, c Bool) -> Int {
    if a || b && c {
        println("statement")
    }

    for a || b && c {
        break
    }

    return if a || b && c {
        1
    } else {
        0
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function declaration");
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block body");
    };

    let Stmt::If(stmt) = &block.statements[0] else {
        panic!("expected if statement");
    };
    assert!(matches!(
        stmt.condition,
        Some(Expr::Binary {
            op: BinaryOp::Or,
            ref right,
            ..
        }) if matches!(right.as_ref(), Expr::Binary { op: BinaryOp::And, .. })
    ));

    let Stmt::Loop(stmt) = &block.statements[1] else {
        panic!("expected condition loop");
    };
    assert!(matches!(
        stmt.condition,
        Expr::Binary {
            op: BinaryOp::Or,
            ref right,
            ..
        } if matches!(right.as_ref(), Expr::Binary { op: BinaryOp::And, .. })
    ));

    let Stmt::Return(stmt) = &block.statements[2] else {
        panic!("expected return statement");
    };
    assert!(matches!(
        stmt.value,
        Some(Expr::If {
            ref condition_clauses,
            ..
        }) if matches!(
            condition_clauses.as_slice(),
            [IfConditionClause::Expr(Expr::Binary {
                op: BinaryOp::Or,
                right,
                ..
            })] if matches!(right.as_ref(), Expr::Binary { op: BinaryOp::And, .. })
        )
    ));
}

#[test]
fn requires_grouped_disjunctions_with_extraction_clauses() {
    let invalid = [
        "fn run(cached Bool, ready Bool, maybeUser User?) -> Unit { if cached || ready && let user <- maybeUser { println(user) } }",
        "fn run(ready Bool, overrideEnabled Bool, maybeUser User?) -> Unit { if let user <- maybeUser && user.active || overrideEnabled { println(user) } }",
        "fn run(cached Bool, ready Bool, maybeUser User?) -> Int = if cached || ready && let user <- maybeUser { 1 } else { 0 }",
    ];

    for source in invalid {
        let result = parse(source);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "ambiguous_condition_grouping"),
            "expected grouping diagnostic for {source:?}, got {:#?}",
            result.diagnostics
        );
    }

    let grouped = parse(
        r#"
fn run(cached Bool, ready Bool, overrideEnabled Bool, maybeUser User?) -> Unit {
    if (cached || ready) && let user <- maybeUser {
        println(user)
    }

    if let user <- maybeUser && (user.active || overrideEnabled) {
        println(user)
    }

    value = if let user <- maybeUser && (user.active || overrideEnabled) {
        user
    } else {
        return
    }
}
"#,
    );
    assert!(grouped.diagnostics.is_empty(), "{:#?}", grouped.diagnostics);
}

#[test]
fn distinguishes_fn_declarations_from_function_types() {
    let result = parse(
        r#"
interface Worker {
    fn start()
    fn status() -> Str
    fn createCallback() -> fn() -> Str
    callback -> fn (Int) -> Int
    fn finish()
    fn restart()
}

class Processor {
    action fn(Int) -> Int
    fn run(value Int) -> Int = action(value)
}

fn makeAdder(base Int) -> fn(Int) -> Int = value => base + value
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Type(worker) = &program.items[0] else {
        panic!("expected Worker interface");
    };
    assert_eq!(worker.members.len(), 6);
    let methods = worker
        .members
        .iter()
        .map(|member| match member {
            TypeMember::Method(method) => method,
            _ => panic!("expected a callable signature"),
        })
        .collect::<Vec<_>>();
    assert!(methods[0].return_type.is_none());
    assert_eq!(methods[1].name, "status");
    assert!(matches!(
        methods[2].return_type,
        Some(TypeRef::Function { .. })
    ));
    assert!(methods[3].getter);
    assert!(matches!(
        methods[3].return_type,
        Some(TypeRef::Function { .. })
    ));
    assert!(methods[4].return_type.is_none());
    assert!(methods[5].return_type.is_none());
    let Item::Type(processor) = &program.items[1] else {
        panic!("expected Processor class");
    };
    assert!(matches!(&processor.members[0], TypeMember::Field(field)
        if matches!(field.ty, Some(TypeRef::Function { .. }))));
    assert!(matches!(&processor.members[1], TypeMember::Method(method) if method.name == "run"));
}

#[test]
fn rejects_def_as_a_function_declaration_keyword() {
    for source in [
        "def run() {}",
        "public def run() {}",
        "internal def run() {}",
        "@Tag private def run() {}",
        "def run (value Int) -> Int = value",
        "def run[T] (value T) -> T = value",
        "class Worker { def run() {} }",
        "shape Worker { value Int\nprivate def run() {} }",
        "object Worker { def run() {} }",
        "mixin Worker { def run() {} }",
        "interface Worker { def run()\nfn stop() }",
        "ext Worker { def run() {} }",
        "class Worker { def [](index Int) -> Int = index }",
        "fn main() { def run() {} }",
        "fn main() { worker = object with Worker { def run() {} } }",
    ] {
        let result = parse(source);
        assert_eq!(
            result.diagnostics.len(),
            1,
            "{source}: {:?}",
            result.diagnostics
        );
        let diagnostic = &result.diagnostics[0];
        assert_eq!(diagnostic.code, "renamed_def_keyword", "{source}");
        assert_eq!(diagnostic.message, "def was renamed to fn", "{source}");
        assert_eq!(
            diagnostic.span.start,
            source.find("def ").unwrap(),
            "{source}"
        );
        assert_eq!(diagnostic.span.end - diagnostic.span.start, 3, "{source}");
        assert!(
            diagnostic
                .helps
                .iter()
                .any(|help| help.contains("replace 'def' with 'fn'"))
        );
    }
}

#[test]
fn def_remains_usable_as_an_ordinary_identifier() {
    let result = parse(
        r#"
def Int = 1

class Reader {
    def Str
    fn read() -> Str = def
}

fn def(value Int) -> Int = value
fn apply(def fn(Int) -> Int) -> Int = def(5)

fn main() {
    def Reader = Reader("value")
    println(def.read())
    pair = Pair(1, 2)
    let (def, other) = pair
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
}

#[test]
fn rejects_top_level_function_without_fn() {
    let result = parse(
        r#"
main() Unit {
    println("ok")
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "missing_fn"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_methods_without_fn_in_declaration_contexts() {
    let result = parse(
        r#"
interface Named {
    label() Str
}

class Box with Named {
    value Int

    doubled() Int = this.value * 2

    label() Str = "box"
}


ext Box {
    tripled() Int = this.value * 3
}
"#,
    );
    assert_eq!(
        result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "missing_fn")
            .count(),
        4,
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn callable_lookahead_does_not_reclassify_pair_or_function_fields() {
    let result = parse(
        r#"
class Holder {
    pair Pair[Int, Int]
    mapper fn(Int) -> Int
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_for_positional_destructuring_generator() {
    let result = parse(
        r#"
fn run(rows Vector[Pair[Int, Int]]) -> Unit {
    for (value, idx) <- rows {
        println(value + idx)
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => match &block.statements[0] {
                Stmt::For(for_stmt) => {
                    assert_eq!(for_stmt.bindings.len(), 1);
                    assert_eq!(for_stmt.bindings[0].destructure, None);
                    assert!(for_stmt.bindings[0].bindings.is_empty());
                    assert!(matches!(
                        &for_stmt.bindings[0].pattern,
                        Some(Pattern::Tuple { elements, .. }) if elements.len() == 2
                    ));
                }
                other => panic!("expected for stmt, got {other:#?}"),
            },
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_for_shape_destructuring_generator() {
    let result = parse(
        r#"
fn run(users Vector[User]) -> Unit {
    for { name, age Int } <- users {
        println(name)
        println(age)
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => match &block.statements[0] {
                Stmt::For(for_stmt) => {
                    assert_eq!(for_stmt.bindings.len(), 1);
                    assert_eq!(for_stmt.bindings[0].destructure, None);
                    assert!(for_stmt.bindings[0].bindings.is_empty());
                    assert!(matches!(
                        &for_stmt.bindings[0].pattern,
                        Some(Pattern::Record { path, fields, .. })
                            if path.is_empty() && fields.len() == 2
                    ));
                }
                other => panic!("expected for stmt, got {other:#?}"),
            },
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_for_refutable_generator_pattern() {
    let result = parse(
        r#"
fn run(values Vector[Option[Int]]) -> Unit {
    for Some { value } <- values {
        println(value)
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => match &block.statements[0] {
                Stmt::For(for_stmt) => {
                    assert!(matches!(
                        for_stmt.bindings[0].pattern,
                        Some(Pattern::Record { .. })
                    ));
                    assert!(for_stmt.bindings[0].iterable.is_some());
                }
                other => panic!("expected for stmt, got {other:#?}"),
            },
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_for_ignored_generator() {
    let result = parse(
        r#"
fn run(events [Str]) -> Unit {
    for _ <- events {
        println("event")
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => match &block.statements[0] {
                Stmt::For(for_stmt) => {
                    assert_eq!(for_stmt.bindings[0].bindings[0].name, "_");
                    assert!(for_stmt.bindings[0].iterable.is_some());
                }
                other => panic!("expected for stmt, got {other:#?}"),
            },
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_for_named_shape_destructuring_generator() {
    let result = parse(
        r#"
fn run(users Vector[User]) -> Unit {
    for { name, location Str as loc, country as skipped } <- users {
        OS.println(name, loc)
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn rejects_for_constructor_pattern_in_generator() {
    let result = parse(
        r#"
fn run(values Vector[Option[Int]]) -> Unit {
    for Some(value) <- values {
        OS.println(value)
    }
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "parenthesized_pattern"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_for_positional_destructuring_without_parentheses() {
    let result = parse(
        r#"
fn run(rows Vector[Pair[Int, Int]]) -> Unit {
    for value, idx <- rows {
        OS.println(value, idx)
    }
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "for_body_required"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_parenthesized_for_generator_header_with_specific_diagnostic() {
    let result = parse(
        r#"
fn run(items [Int]) -> Unit {
    for (item <- items) {
        println(item)
    }
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "parenthesized_for_generator"
                && diag
                    .message
                    .contains("for generator headers cannot be parenthesized")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_parenthesized_for_yield_generator_header_with_specific_diagnostic() {
    let result = parse(
        r#"
fn run(items [Int]) -> [Int] = for (item <- items) yield {
    item + 1
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "parenthesized_for_generator"
                && diag
                    .message
                    .contains("for generator headers cannot be parenthesized")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_loop_expression_with_bindings_and_nested_yield() {
    let result = parse(
        r#"
fn run(pairs Vector[Pair[Int, Int]], users Vector[User]) -> [Int] {
    values = for pair <- pairs {
        let (left Int, right Int) = pair
        sum = left + right
        yield ...for user <- users {
            let { name, age Int } = user
            yield sum + age
        }
    }
    return values
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block body");
    };
    let Stmt::Binding(binding) = &block.statements[0] else {
        panic!("expected binding stmt");
    };
    let Expr::ForYield {
        bindings,
        yield_body,
        ..
    } = &binding.values[0]
    else {
        panic!("expected loop expression");
    };
    assert_eq!(bindings.len(), 1);
    assert_eq!(bindings[0].bindings[0].name, "pair");
    assert_eq!(yield_body.statements.len(), 3);
    let Stmt::Yield(outer) = &yield_body.statements[2] else {
        panic!("expected yield statement");
    };
    assert!(outer.spread);
    let Expr::ForYield {
        yield_body: inner_body,
        ..
    } = &outer.value
    else {
        panic!("expected nested loop expression");
    };
    assert!(matches!(
        inner_body.statements.last(),
        Some(Stmt::Yield(inner)) if !inner.spread
    ));
}

#[test]
fn parses_loop_expression_with_destructuring_generators() {
    let result = parse(
        r#"
fn run(pairs Vector[Pair[Int, Int]], users Vector[User]) -> [Int] {
    values = for (left, right) <- pairs {
        yield ...for { age Int } <- users yield left + right + age
    }
    return values
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block body");
    };
    let Stmt::Binding(binding) = &block.statements[0] else {
        panic!("expected binding stmt");
    };
    let Expr::ForYield {
        bindings,
        yield_body,
        ..
    } = &binding.values[0]
    else {
        panic!("expected loop expression");
    };
    assert!(matches!(
        &bindings[0].pattern,
        Some(Pattern::Tuple { elements, .. }) if elements.len() == 2
    ));
    let [Stmt::Yield(outer)] = yield_body.statements.as_slice() else {
        panic!("expected a single yield");
    };
    let Expr::ForYield {
        bindings: inner_bindings,
        ..
    } = &outer.value
    else {
        panic!("expected nested loop expression");
    };
    assert!(matches!(
        &inner_bindings[0].pattern,
        Some(Pattern::Record { path, fields, .. }) if path.is_empty() && fields.len() == 1
    ));
}

#[test]
fn parses_short_for_yield_with_destructuring_generator() {
    let result = parse(
        r#"
fn pairSums(pairs [Pair[Int, Int]]) -> [Int] =
    for (left, right) <- pairs yield left + right

fn ages(users [User]) -> [Int] =
    for { age } <- users yield age
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");

    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Expr(Expr::ForYield { bindings, .. }) => {
                assert_eq!(bindings.len(), 1);
                assert!(matches!(
                    &bindings[0].pattern,
                    Some(Pattern::Tuple { elements, .. }) if elements.len() == 2
                ));
                assert!(bindings[0].iterable.is_some());
            }
            other => panic!("expected for-yield expression body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }

    match &program.items[1] {
        Item::Function(function) => match &function.body {
            CallableBody::Expr(Expr::ForYield { bindings, .. }) => {
                assert_eq!(bindings.len(), 1);
                assert!(matches!(
                    &bindings[0].pattern,
                    Some(Pattern::Record { path, fields, .. })
                        if path.is_empty() && fields.len() == 1
                ));
                assert!(bindings[0].iterable.is_some());
            }
            other => panic!("expected for-yield expression body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_short_for_yield_record_pattern_as_block_tail_expression() {
    let result = parse(
        r#"
shape Point {
    x Int
    y Int
}

fn xs(points [Point]) -> [Int] {
    for { x } <- points yield x
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[1] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => match &block.statements[0] {
                Stmt::Expr(ExprStmt {
                    expr: Expr::ForYield { bindings, .. },
                    ..
                }) => {
                    assert_eq!(bindings.len(), 1);
                    assert!(matches!(
                        &bindings[0].pattern,
                        Some(Pattern::Record { path, fields, .. })
                            if path.is_empty() && fields.len() == 1
                    ));
                }
                other => panic!("expected for-yield tail expression, got {other:#?}"),
            },
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_loop_expression_refutable_generator_pattern() {
    let result = parse(
        r#"
fn run(values Vector[Option[Int]]) -> [Int] {
    mapped = for Some { value } <- values yield value
    return mapped
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block body");
    };
    let Stmt::Binding(binding) = &block.statements[0] else {
        panic!("expected binding stmt");
    };
    let Expr::ForYield { bindings, .. } = &binding.values[0] else {
        panic!("expected loop expression");
    };
    assert!(matches!(bindings[0].pattern, Some(Pattern::Record { .. })));
    assert!(bindings[0].iterable.is_some());
}

#[test]
fn rejects_for_yield_plain_let_binding_clause() {
    let result = parse(
        r#"
fn run(items [Int]) -> [Int] {
    values = for {
        item <- items
        let doubled = item * 2
    } yield doubled
    return values
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "plain_let_binding"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_class_members() {
    let result = parse(
        r#"
class Counter {
    private var count Int

    new(count Int) {
        this.count = count
    }

    fn bump(delta Int) -> Int = this.count + delta
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    assert_eq!(program.items.len(), 1);
    assert!(matches!(program.items[0], Item::Type(_)));
}

#[test]
fn parses_named_declarations_nested_in_declaration_bodies() {
    let result = parse(
        r#"
class Namespace {
    class Worker {}
    shape Point { x Int }
    interface Reader { fn read() -> Str }
    object Defaults { prefix Str = "v" }
    annotation Label { value Str }
    type Key = Str
    type Outcome =
        class Parsed { text Str }
        | object Empty {}

    fn worker() -> Worker = Worker()
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let type_names = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Type(decl) => Some((decl.name.as_str(), decl.kind)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        type_names,
        vec![
            ("Namespace", TypeKind::Class),
            ("Namespace.Worker", TypeKind::Class),
            ("Namespace.Point", TypeKind::Record),
            ("Namespace.Reader", TypeKind::Interface),
            ("Namespace.Defaults", TypeKind::Object),
            ("Namespace.Label", TypeKind::Annotation),
            ("Namespace.Outcome", TypeKind::Enum),
        ]
    );
    assert!(
        program
            .items
            .iter()
            .any(|item| matches!(item, Item::TypeAlias(alias) if alias.name == "Namespace.Key"))
    );
}

#[test]
fn allows_named_declarations_in_concrete_declaration_bodies() {
    for owner_kind in ["class", "shape", "object", "annotation"] {
        for nested_kind in ["class", "shape", "interface", "object", "annotation"] {
            // Shapes must declare a field; the other kinds may be empty.
            let field = |kind: &str| if kind == "shape" { "value Int" } else { "" };
            let source = format!(
                "{owner_kind} Outer {{\n    {}\n    {nested_kind} Inner {{ {} }}\n}}",
                field(owner_kind),
                field(nested_kind)
            );
            let result = parse(&source);
            assert!(
                result.diagnostics.is_empty(),
                "failed to nest {nested_kind} in {owner_kind}: {:#?}",
                result.diagnostics
            );
            let program = result.program.expect("program");
            assert!(
                program
                    .items
                    .iter()
                    .any(|item| { matches!(item, Item::Type(decl) if decl.name == "Outer.Inner") })
            );
        }

        let field = if owner_kind == "shape" {
            "value Int\n"
        } else {
            ""
        };
        let source = format!(
            r#"{owner_kind} Outer {{
    {field}type Alias = Str
    type Outcome =
        class Present {{ value Alias }}
        | object Missing {{}}
}}"#
        );
        let result = parse(&source);
        assert!(
            result.diagnostics.is_empty(),
            "failed to nest aliases/unions in {owner_kind}: {:#?}",
            result.diagnostics
        );
        let program = result.program.expect("program");
        assert!(
            program
                .items
                .iter()
                .any(|item| matches!(item, Item::TypeAlias(alias) if alias.name == "Outer.Alias"))
        );
        assert!(program.items.iter().any(
            |item| matches!(item, Item::Type(decl) if decl.name == "Outer.Outcome" && decl.kind == TypeKind::Enum)
        ));
    }
}

#[test]
fn rejects_named_declarations_inside_callable_bodies() {
    for declaration in [
        "type Local = Str",
        "type Local = class Present {} | object Missing {}",
        "class Local {}",
        "shape Local { value Int }",
        "interface Local {}",
        "object Local {}",
        "annotation Local {}",
    ] {
        let result = parse(&format!("fn main() -> Unit {{\n    {declaration}\n}}"));
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "nested_declaration_in_callable"),
            "expected callable-local declaration error for {declaration}, got {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn parses_extension_block() {
    let result = parse(
        r#"
class User {
    name Str
}

ext User {
    fn label() -> Str = this.name
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    assert_eq!(program.items.len(), 2);
    let Item::Extension(block) = &program.items[1] else {
        panic!("expected extension block, got {:#?}", program.items[1]);
    };
    match &block.target {
        TypeRef::Named { name, .. } => assert_eq!(name, "User"),
        other => panic!("expected named extension target, got {other:#?}"),
    }
    assert_eq!(block.methods.len(), 1);
    assert_eq!(block.methods[0].name, "label");
}

#[test]
fn allows_member_order_with_class_field_after_method() {
    let result = parse(
        r#"
class User {
    fn label() -> Str = "user"
    name Str
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn allows_member_order_with_class_field_after_inline_constructor() {
    let result = parse(
        r#"
class User {
    new(name Str) {
        this.name = name
    }

    name Str
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn allows_member_order_with_inline_constructor_after_class_method() {
    let result = parse(
        r#"
class User {
    fn label() -> Str = "user"

    new(name Str) {
        this.name = name
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn allows_constructor_in_class_body() {
    let result = parse(
        r#"
class User {
    name Str

    new(name Str) {
        this.name = name
    }

    fn label() -> Str = this.name
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_expression_bodied_constructor() {
    let result = parse(
        r#"
class User {
    name Str

    new(name Str) = this { name: name }
}

"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Type(decl) = &program.items[0] else {
        panic!("expected class declaration");
    };
    let TypeMember::Method(constructor) = &decl.members[1] else {
        panic!("expected constructor");
    };
    assert!(matches!(
        constructor.body,
        Some(CallableBody::Expr(Expr::Call { .. }))
    ));
}

#[test]
fn parses_variadic_function_parameter() {
    let result = parse("fn collect(values [Str] vararg) -> Unit = {}");
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    assert_eq!(function.params.len(), 1);
    assert!(function.params[0].variadic);
}

#[test]
fn parses_defaulted_function_parameter() {
    let result = parse("fn range(start Int, step Int = 1) -> Int = start + step");
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    assert_eq!(function.params.len(), 2);
    assert!(function.params[0].initializer.is_none());
    assert!(function.params[1].initializer.is_some());
}

#[test]
fn parses_defaulted_variadic_constructor_parameter() {
    let result = parse(
        r#"
class Path {
    segments [Str]

    new(segments [Str] vararg = ["tmp"]) {
        this.segments = segments
    }
}

"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Type(decl) = &program.items[0] else {
        panic!("expected class declaration");
    };
    let TypeMember::Method(constructor) = &decl.members[1] else {
        panic!("expected constructor");
    };
    assert_eq!(constructor.params.len(), 1);
    assert!(constructor.params[0].variadic);
    assert!(constructor.params[0].initializer.is_some());
}

#[test]
fn rejects_prefix_variadic_parameter_marker() {
    let result = parse(
        r#"
fn bad(vararg values [Str]) -> Unit = {}

class Path {
    segments [Str]

    new(vararg segments [Str]) {
        this.segments = segments
    }
}

"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "invalid_variadic_param"
                && diag
                    .message
                    .contains("vararg must follow the parameter type")
        }),
        "{:#?}",
        result.diagnostics
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "invalid_variadic_param"
                && diag
                    .message
                    .contains("vararg must follow the constructor parameter type")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_by_name_parameters_in_every_callable_kind() {
    for source in [
        "fn debug(message => Str) = {}",
        "class Logger { fn write(message => Str) = {} }",
        "interface Logger { fn write(message => Str) }",
        "class Box { new(value => Int) {} }",
        "class Box { new { value => Int } {} }",
        "fn main() { fn local(value => Int) = {} }",
        "mixin Logger { fn write(message => Str) = {} }",
        "fn bad(values => [Int] vararg) = {}",
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "by_name_parameter" && diag.message.contains("fn -> T")
            }),
            "{source}: {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn parses_zero_argument_braced_lambdas_in_expression_positions() {
    let result = parse(
        r#"
fn invoke(work fn() -> Int) -> Int = work()
fn create() -> fn() -> Int = { => 5 }
fn main() {
    work fn() -> Int = { => 1 }
    invoke({ => 2 })
    invoke { => 3 }
    invoke {
        => 4
    }
    callbacks [fn() -> Int] = [{ => 5 }, { () => 6 }]
    record = { work: { => 7 } }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn rejects_ellipsis_constructor_parameter() {
    let result = parse(
        r#"
class Path {
    segments [Str]

    new(segments Str...) {
        this.segments = segments
    }
}

"#,
    );
    assert!(!result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn rejects_unsupported_symbolic_operator_methods_at_lexer() {
    for operator in ["++", "--", ":-", "::"] {
        let source = format!(
            r#"
class Vec {{
    fn {operator}(other Vec) Vec = this
}}
"#
        );
        assert_lexes_unsupported_operator(&source, operator);
    }
}

#[test]
fn rejects_unsupported_symbolic_infix_operators_at_lexer() {
    for operator in ["++", "--", ":-", "::"] {
        let source = format!(
            r#"
fn main() -> Unit {{
    left = 1
    right = 2
    value = left {operator} right
}}
"#
        );
        assert_lexes_unsupported_operator(&source, operator);
    }
}

#[test]
fn parses_empty_method_body() {
    let result = parse(
        r#"
class Counter {

    fn reset() {
    }
}

"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_empty_function_body() {
    let result = parse(
        r#"
fn main() {
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_named_object_with_body_methods() {
    let result = parse(
        r#"
object Counter {
    private value = 0

    fn next() -> Int = this.value + 1
}

"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    assert_eq!(program.items.len(), 1);
    match &program.items[0] {
        Item::Type(decl) => assert_eq!(decl.kind, TypeKind::Object),
        other => panic!("expected object type, got {other:#?}"),
    }
}

#[test]
fn parses_annotation_decl_with_default_field_values() {
    let result = parse(
        r#"
annotation Route {
    path Str
    method Str = "GET"
}

@Route { path: "/health" }
fn health() -> Str = "ok"
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Type(decl) => {
            assert_eq!(decl.kind, TypeKind::Annotation);
            assert_eq!(decl.name, "Route");
            assert_eq!(decl.members.len(), 2);
        }
        other => panic!("expected annotation type, got {other:#?}"),
    }
}

#[test]
fn parses_annotations_on_declared_unions_and_their_alternatives() {
    let result = parse(
        r#"
annotation Serializable {}
annotation Payload {}

@Serializable
type Outcome =
    @Payload
    class Success { value Str }
    | @Payload object Cancelled {}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Type(outcome) = &program.items[2] else {
        panic!("expected declared union");
    };
    assert_eq!(outcome.kind, TypeKind::Enum);
    assert_eq!(outcome.annotations.len(), 1);
    let cases = outcome
        .members
        .iter()
        .filter_map(|member| match member {
            TypeMember::Case(case) => Some(case),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(cases.len(), 2);
    assert!(cases.iter().all(|case| case.annotations.len() == 1));
}

#[test]
fn rejects_annotations_on_transparent_type_aliases() {
    let result = parse(
        r#"
annotation Serializable {}

@Serializable
type UserId = Int
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == "invalid_alias_annotation"
                && diagnostic
                    .message
                    .contains("introduces no runtime metadata")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_methods_in_named_object_body() {
    let result = parse(
        r#"
object Counter {
    private value = 0

    fn next() -> Int = 1
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Type(decl) => {
            assert_eq!(decl.kind, TypeKind::Object);
            assert_eq!(decl.members.len(), 2);
        }
        other => panic!("expected object type, got {other:#?}"),
    }
}

#[test]
fn parses_anonymous_object_fields_and_methods() {
    let result = parse(
        r#"
value = object {
    count Int = 4
    label Str = "items"

    fn describe() -> Str = this.label + this.count.toStr()
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Statement(Stmt::Binding(binding)) = &program.items[0] else {
        panic!("expected binding");
    };
    let Expr::AnonymousObject {
        fields, methods, ..
    } = &binding.values[0]
    else {
        panic!("expected anonymous object");
    };
    assert_eq!(fields.len(), 2);
    assert_eq!(methods.len(), 1);
}

#[test]
fn anonymous_members_allow_method_overloads_but_reject_other_name_collisions() {
    let overloaded = parse(
        r#"
fn main() -> Unit {
    formatter = object {
        fn format(value Int) -> Str = value.toStr()
        fn format(value Str) -> Str = value
    }
}
"#,
    );
    assert!(
        overloaded.diagnostics.is_empty(),
        "{:#?}",
        overloaded.diagnostics
    );

    for source in [
        r#"
fn main() -> Unit {
    value = object {
        label Str = "x"
        fn label() -> Str = this.label
    }
}
"#,
        r#"
fn main() -> Unit {
    value = object {
        label -> Str = "x"
        fn label() -> Str = this.label
    }
}
"#,
        r#"
fn main() -> Unit {
    value = object {
        label -> Str = "x"
        label -> Str = "y"
    }
}
"#,
    ] {
        let result = parse(source);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "member_name_collision"),
            "expected member collision for {source:?}, got {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn allows_member_order_with_anonymous_fields_after_methods() {
    for source in [
        r#"object {
    fn value() -> Int = this.count
    count Int = 2
}"#,
        r#"object with Value {
    fn value() -> Int = this.count
    count Int = 2
}"#,
    ] {
        assert!(matches!(
            parse_expr_only(source),
            Expr::AnonymousObject {
                fields,
                methods,
                ..
            } if fields.len() == 1 && methods.len() == 1
        ));
    }
}

#[test]
fn parses_object_with_fields_and_interface_methods() {
    let result = parse(
        r#"
interface Greeter {
    fn greet() -> Str
}

greeter Greeter = object with Greeter {
    source Str = "hello"

    fn greet() -> Str = source
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Statement(Stmt::Binding(binding)) = &program.items[1] else {
        panic!("expected binding");
    };
    assert!(matches!(
        &binding.values[0],
        Expr::AnonymousObject {
            kind: TypeKind::Object,
            interfaces,
            fields,
            methods,
            ..
        } if interfaces.len() == 1 && fields.len() == 1 && methods.len() == 1
    ));
}

#[test]
fn parses_object_with_empty_marker_interface() {
    let result = parse(
        r#"
interface Marker {
}

marker Marker = object with Marker {}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Statement(Stmt::Binding(binding)) = &program.items[1] else {
        panic!("expected marker binding");
    };
    assert!(matches!(
        &binding.values[0],
        Expr::AnonymousObject {
            kind: TypeKind::Object,
            interfaces,
            fields,
            methods,
            ..
        } if interfaces.len() == 1 && fields.is_empty() && methods.is_empty()
    ));
}

#[test]
fn parses_comma_separated_interface_lists() {
    let result = parse(
        r#"
interface First {
    fn first() -> Str
}

interface Second {
    fn second() -> Str
}

class Combined with First, Second {
}

objectValue = object with First, Second {
    fn first() -> Str = "first"
    fn second() -> Str = "second"
}

"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");

    let Item::Statement(Stmt::Binding(object_binding)) = &program.items[3] else {
        panic!("expected object binding");
    };
    assert!(matches!(
        &object_binding.values[0],
        Expr::AnonymousObject {
            kind: TypeKind::Object,
            interfaces,
            ..
        } if interfaces.len() == 2
    ));
}

#[test]
fn rejects_repeated_with_in_interface_lists() {
    let result = parse(
        r#"
interface First {
    fn first() -> Str
}

interface Second {
    fn second() -> Str
}

class Combined with First with Second {
}

objectValue = object with First with Second {
    fn first() -> Str = "first"
    fn second() -> Str = "second"
}

"#,
    );
    assert_eq!(
        result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "repeated_interface_with")
            .count(),
        2,
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_interface_led_anonymous_implementations() {
    let result = parse(
        r#"
interface First {
    fn first() -> Str
}

interface Second {
    fn second() -> Str
}

value = First {
    fn first() -> Str = "first"
}

other = First with Second {
    fn first() -> Str = "first"
    fn second() -> Str = "second"
}

marker = First with Second {}
"#,
    );
    assert_eq!(
        result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "interface_led_construction")
            .count(),
        3,
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_comma_separated_interface_list_inside_equals_block_body() {
    let result = parse(
        r#"
interface First {
    fn first() -> Str
}

interface Second {
    fn second() -> Str
}

fn main() -> Unit = {
    value First = object with First, Second {
        fn first() -> Str = "first"
        fn second() -> Str = "second"
    }
    println(value.first())
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn rejects_keyword_free_local_function_declarations() {
    let result = parse(
        r#"
main() Int {
    add(left Int, right Int) Int = left + right
    zero() Int {
        0
    }
    add(zero(), 2)
}
"#,
    );
    assert_eq!(
        result
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == "missing_fn")
            .count(),
        3,
        "{:#?}",
        result.diagnostics
    );
    let program = result.program.expect("program");
    let Item::Function(main) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(body) = &main.body else {
        panic!("expected block body");
    };
    assert!(matches!(body.statements[0], Stmt::LocalFunction(_)));
    assert!(matches!(body.statements[1], Stmt::LocalFunction(_)));
    assert!(matches!(body.statements[2], Stmt::Expr(_)));
}

#[test]
fn control_flow_headers_do_not_consume_their_body_as_construction() {
    let result = parse(
        r#"
fn main() -> Unit {
    new = [3]
    for item <- new {
        println(item)
    }
    match new {
        case [only] => println(only)
        case _ => {}
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(main) = &program.items[0] else {
        panic!("expected main function");
    };
    let CallableBody::Block(body) = &main.body else {
        panic!("expected block body");
    };
    assert!(matches!(body.statements[1], Stmt::For(_)));
    assert!(matches!(body.statements[2], Stmt::Match(_)));
}

#[test]
fn default_is_an_ordinary_identifier() {
    let result = parse(
        r#"
fn main() -> Unit {
    default = [1, 2]
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn do_is_reserved_and_reports_a_keyword_diagnostic() {
    for source in [
        "fn main() -> Unit {\n    do = 1\n}\n",
        "fn example(do Int) Unit = {}\n",
        "class Example {\n    do Int\n}\n",
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "reserved_keyword" && diagnostic.message == "do is a keyword"
            }),
            "expected reserved-keyword diagnostic, got {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn loop_body_local_function_is_not_misread_as_interface_led_construction() {
    let result = parse(
        r#"
fn main() -> Unit {
    values = [1, 2]
    for value <- values {
        fn twice(input Int) -> Int = input * 2
        println(twice(value))
    }
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.code != "interface_led_construction"),
        "{:#?}",
        result.diagnostics
    );
    let program = result.program.expect("program");
    let Item::Function(main) = &program.items[0] else {
        panic!("expected main function");
    };
    let CallableBody::Block(body) = &main.body else {
        panic!("expected block body");
    };
    let Stmt::For(loop_stmt) = &body.statements[1] else {
        panic!("expected for statement");
    };
    assert!(matches!(
        loop_stmt.body.statements[0],
        Stmt::LocalFunction(_)
    ));
}

#[test]
fn keeps_direct_trailing_lambda_calls_as_expressions() {
    let result = parse(
        r#"
fn run(block fn() -> Int) -> Int = block()

fn main() -> Int {
    run() { () => 5 }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(main) = &program.items[1] else {
        panic!("expected main function");
    };
    let CallableBody::Block(body) = &main.body else {
        panic!("expected block body");
    };
    assert!(matches!(body.statements[0], Stmt::Expr(_)));
}

#[test]
fn rejects_question_field_placeholder() {
    let result = parse(
        r#"
class Box {
    private label Str = ?
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "expected_expression"),
        "expected parser rejection for '?' as a value, got {:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_shape_literal_forms() {
    match parse_expr_only(r#"{ name: "Ana", age: 10 }"#) {
        Expr::RecordLiteral { fields, values, .. } => {
            assert!(values.is_empty());
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].name.as_deref(), Some("name"));
            assert_eq!(fields[1].name.as_deref(), Some("age"));
            assert!(fields[0].ty.is_none());
        }
        other => panic!("expected named shape literal, got {other:#?}"),
    }

    for source in ["Pair(name, age)", r#"Pair(1, "x")"#] {
        match parse_expr_only(source) {
            Expr::Call { callee, args, .. } => {
                assert!(matches!(callee.as_ref(), Expr::Identifier { name, .. } if name == "Pair"));
                assert_eq!(args.len(), 2);
            }
            other => panic!("expected pair construction, got {other:#?}"),
        }
    }

    match parse_expr_only(r#"{ entry: Pair("a", 1) }"#) {
        Expr::RecordLiteral { fields, values, .. } => {
            assert!(values.is_empty());
            assert_eq!(fields.len(), 1);
        }
        other => panic!("expected shape literal, got {other:#?}"),
    }

    match parse_expr_only(r#"{ ...base, age: 42 }"#) {
        Expr::RecordLiteral { fields, values, .. } => {
            assert!(values.is_empty());
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].name, None);
            assert_eq!(fields[1].name.as_deref(), Some("age"));
        }
        other => panic!("expected spread shape literal, got {other:#?}"),
    }

    match parse_expr_only("Person { name: name, age: age }") {
        Expr::Call {
            args,
            uses_brace_syntax,
            ..
        } => {
            assert_eq!(args.len(), 1);
            assert!(uses_brace_syntax);
            match &args[0].value {
                Expr::RecordLiteral { fields, values, .. } => {
                    assert_eq!(fields.len(), 2);
                    assert!(values.is_empty());
                }
                other => panic!("expected shape literal call arg, got {other:#?}"),
            }
        }
        other => panic!("expected call, got {other:#?}"),
    }

    match parse_expr_only("Person { name, age, city: home }") {
        Expr::Call {
            args,
            uses_brace_syntax,
            ..
        } => {
            assert!(uses_brace_syntax);
            let Expr::RecordLiteral { fields, values, .. } = &args[0].value else {
                panic!("expected shape literal call argument");
            };
            assert!(values.is_empty());
            assert_eq!(fields.len(), 3);
            assert_eq!(fields[0].name.as_deref(), Some("name"));
            assert_eq!(fields[1].name.as_deref(), Some("age"));
            assert_eq!(fields[2].name.as_deref(), Some("city"));
            assert!(matches!(
                &fields[0].value,
                Expr::Identifier { name, .. } if name == "name"
            ));
            assert!(matches!(
                &fields[1].value,
                Expr::Identifier { name, .. } if name == "age"
            ));
        }
        other => panic!("expected field-punned constructor call, got {other:#?}"),
    }

    let file = SourceFile::new("test.lum", r#"Map { "a": 1 }"#);
    let lexed = lex(&file);
    let mut parser = Parser::new(&lexed.tokens);
    let _ = parser.parse_expr();
    assert!(
        parser
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "invalid_construction_entry"),
        "expected map-brace diagnostic, got {:#?}",
        parser.diagnostics
    );

    match parse_expr_only("Settings {}") {
        Expr::Call {
            args,
            uses_brace_syntax,
            ..
        } => {
            assert_eq!(args.len(), 1);
            assert!(uses_brace_syntax);
            match &args[0].value {
                Expr::RecordLiteral { fields, values, .. } => {
                    assert!(fields.is_empty());
                    assert!(values.is_empty());
                }
                other => panic!("expected empty shape literal call arg, got {other:#?}"),
            }
        }
        other => panic!("expected call, got {other:#?}"),
    }

    match parse_expr_only("Box(5)") {
        Expr::Call {
            args,
            uses_brace_syntax,
            ..
        } => {
            assert_eq!(args.len(), 1);
            assert!(!uses_brace_syntax);
        }
        other => panic!("expected call, got {other:#?}"),
    }

    let file = SourceFile::new("test.lum", r#"fn run() -> Unit = class(1, "x")"#);
    let lexed = lex(&file);
    assert!(
        lexed.diagnostics.is_empty(),
        "lexer diagnostics: {:#?}",
        lexed.diagnostics
    );
    let result = parse_program(&lexed.tokens);
    assert!(
        result.diagnostics.iter().any(|diag| diag
            .message
            .contains("'class' is a declaration keyword, not an expression")),
        "expected class(...) rejection, got diagnostics: {:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_punned_qualified_and_generic_constructors() {
    for source in [
        "Point { x, y }",
        "models.Point { x, y }",
        "Outer.Point { x, y }",
        "Box[Int] { value }",
        "models.Box[Int] { value }",
        "ModelPoint { x, y }",
        "ModelBox[Int] { value }",
    ] {
        let Expr::Call {
            args,
            uses_brace_syntax,
            ..
        } = parse_expr_only(source)
        else {
            panic!("expected brace constructor call for {source}");
        };
        assert!(uses_brace_syntax, "expected brace syntax for {source}");
        assert!(matches!(
            args.as_slice(),
            [CallArg {
                from_shape_spread: false,
                value: Expr::RecordLiteral { fields, values, .. },
                ..
            }] if !fields.is_empty() && values.is_empty()
        ));
    }
}

#[test]
fn named_arguments_use_a_colon() {
    let Expr::Call { args, .. } = parse_expr_only("format(\"item\", value: 5, type: 7)") else {
        panic!("expected a call");
    };
    let names: Vec<Option<&str>> = args.iter().map(|arg| arg.name.as_deref()).collect();
    assert_eq!(names, vec![None, Some("value"), Some("type")]);

    // The old `name = value` spelling is reported and still bound by name, so
    // later checks see the call the author meant.
    let file = SourceFile::new("test.lum", "format(value = 5)");
    let lexed = lex(&file);
    let mut parser = Parser::new(&lexed.tokens);
    let Some(Expr::Call { args, .. }) = parser.parse_expr() else {
        panic!("expected a call");
    };
    assert_eq!(args[0].name.as_deref(), Some("value"));
    assert!(
        parser
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "named_argument_equals"),
        "{:#?}",
        parser.diagnostics
    );
}

#[test]
fn rejects_member_expression_punning() {
    for source in ["Rollup { source.total }"] {
        let file = SourceFile::new("test.lum", source);
        let lexed = lex(&file);
        let mut parser = Parser::new(&lexed.tokens);
        let _ = parser.parse_expr();
        assert!(
            parser.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "member_expression_punning"
                    && diagnostic.message.contains("explicit field label")
            }),
            "{source}: {:#?}",
            parser.diagnostics
        );
    }
}

#[test]
fn rejects_typed_anonymous_shape_literal_fields() {
    for source in [r#"{ name Str: "Ana" }"#] {
        let file = SourceFile::new("test.lum", source);
        let lexed = lex(&file);
        let mut parser = Parser::new(&lexed.tokens);
        let _ = parser.parse_expr();
        assert!(
            parser.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "typed_construction_field"
                    && diagnostic.message.contains("cannot declare a type")
            }),
            "{source}: {:#?}",
            parser.diagnostics
        );
    }
}

#[test]
fn parses_contextual_new_forms() {
    assert!(matches!(
        parse_expr_only("new()"),
        Expr::ContextualNew { args, .. } if args.is_empty()
    ));
    assert!(matches!(
        parse_expr_only("new(\"Ada\", 42)"),
        Expr::ContextualNew {
            ref args,
            ..
        } if args.len() == 2
    ));

    for source in ["new { x: 10, y: 20 }", "new { x, y }", "new {}"] {
        let result = parse(&format!("value = {source}"));
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "expected_expression"),
            "{source}: {:?}",
            result.diagnostics
        );
    }
}

#[test]
fn default_braces_are_an_ordinary_call() {
    assert!(matches!(
        parse_expr_only("default { name: \"Ada\" }"),
        Expr::Call {
            ref callee,
            uses_brace_syntax: true,
            ref args,
            ..
        } if matches!(callee.as_ref(), Expr::Identifier { name, .. } if name == "default")
            && matches!(args.as_slice(), [CallArg { value: Expr::RecordLiteral { fields, .. }, .. }] if fields.len() == 1)
    ));
}

#[test]
fn parses_empty_braces_as_unit_even_with_an_expected_type() {
    assert!(matches!(parse_expr_only("{}"), Expr::Unit { .. }));

    let result = parse(
        r#"
class Empty {}

fn expressionBody() -> Empty = {}
fn emptyExpression() = {}
fn blockBody() -> Unit {}

fn lambdas() -> Unit {
    emptyCallback = () => {}
    shapeCallback = () => { value: 1 }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");

    let Item::Function(expression_body) = &program.items[1] else {
        panic!("expected expressionBody function");
    };
    assert!(matches!(
        expression_body.body,
        CallableBody::Expr(Expr::Unit { .. })
    ));

    let Item::Function(empty_expression) = &program.items[2] else {
        panic!("expected emptyExpression function");
    };
    assert!(matches!(
        empty_expression.body,
        CallableBody::Expr(Expr::Unit { .. })
    ));

    let Item::Function(block_body) = &program.items[3] else {
        panic!("expected blockBody function");
    };
    assert!(matches!(block_body.body, CallableBody::Block(_)));

    let Item::Function(lambdas) = &program.items[4] else {
        panic!("expected lambdas function");
    };
    let CallableBody::Block(body) = &lambdas.body else {
        panic!("expected lambdas block body");
    };
    let Stmt::Binding(empty_callback) = &body.statements[0] else {
        panic!("expected empty callback binding");
    };
    assert!(matches!(
        empty_callback.values.as_slice(),
        [Expr::Lambda {
            body: LambdaBody::Expr(expr),
            ..
        }] if matches!(expr.as_ref(), Expr::Unit { .. })
    ));
    let Stmt::Binding(shape_callback) = &body.statements[1] else {
        panic!("expected shape callback binding");
    };
    assert!(matches!(
        shape_callback.values.as_slice(),
        [Expr::Lambda {
            body: LambdaBody::Expr(expr),
            ..
        }] if matches!(expr.as_ref(), Expr::RecordLiteral { .. })
    ));
}

#[test]
fn parses_empty_lambda_braces_as_unit_across_newline_layout() {
    let result = parse(
        r#"
fn main() -> Unit {
    sameLine fn() -> Unit = () => {}
    nextLine fn() -> Unit = () =>
        {}
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(body) = &function.body else {
        panic!("expected block body");
    };

    for statement in &body.statements {
        let Stmt::Binding(binding) = statement else {
            panic!("expected callback binding");
        };
        assert!(matches!(
            binding.values.as_slice(),
            [Expr::Lambda {
                body: LambdaBody::Expr(expr),
                ..
            }] if matches!(expr.as_ref(), Expr::Unit { .. })
        ));
    }
}

#[test]
fn rejects_expression_level_shape_forms() {
    for source in [
        r#"fn main() -> Unit = shape { x: 10 }"#,
        r#"fn main() -> Unit = shape { x }"#,
        r#"fn main() -> Unit = shape {}"#,
        r#"fn main() -> Unit = shape with Printable {
    x: 10

    fn print() -> Str = x.toStr()
}"#,
    ] {
        let result = parse(source);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "unexpected_token"),
            "{source}: {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn parses_bracket_map_literal_as_map_construction() {
    match parse_expr_only(r#"["fixed": 1, dynamicKey: 2, makeKey(): 3, Pair(x, y): 4]"#) {
        Expr::Call {
            callee,
            args,
            uses_brace_syntax,
            ..
        } => {
            assert!(!uses_brace_syntax);
            assert_eq!(args.len(), 4);
            assert!(matches!(
                callee.as_ref(),
                Expr::Identifier { name, .. } if name == "Map"
            ));
            assert!(args.iter().all(
                |arg| matches!(&arg.value, Expr::RecordLiteral { fields, .. } if fields.len() == 2)
            ));
        }
        other => panic!("expected Map call, got {other:#?}"),
    }
}

#[test]
fn allows_trailing_commas_in_delimited_forms() {
    let cases = [
        "class Box[T,] { value T }",
        "class Box[T when T with Eq[T],] { value T }",
        "fn identity(value Int,) -> Int = value",
        "fn useCallback(callback fn(Int,) -> Int) -> Int = callback(1)",
        "type Twin = Pair[Int, Str,]",
        "class Box[T] { value T }\nfn main() -> Unit { box Box[Int,] = Box(1) }",
        "fn consume(left Int, right Int) -> Unit {}\nfn main() -> Unit { consume(1, 2,) }",
        "fn main() -> Unit { pair = Pair(1, 2,) }",
        "fn main() -> Unit { mapper = (left, right,) => left + right }",
        "fn main() -> Unit { let (left, right,) = Pair(1, 2) }",
        "fn main(value Int?) -> Unit { match value { case Some { value as item, } => println(item) case None => {} } }",
        "fn main(values [Int]) -> Unit { match values { case [left, right,] => println(left + right) case _ => {} } }",
        "class User { name Str age Int }\nfn main(user User) -> Unit { match user { case User { name, } => println(name) case _ => {} } }",
        "use app/models/{User, Account,}",
        "interface First {}\ninterface Second {}\nclass Both with First, Second, {}",
        "fn main() -> Unit { value { left Int, right Int, } = { left: 1, right: 2 } }",
        "class Pair { left Int right Int new(left Int, right Int,) { this.left = left\nthis.right = right } }",
        "fn main(values [[Int]]) -> Unit { value = values[0, 1,] }",
        "fn main() -> Unit { values = [1, 2,] }",
        "fn main() -> Unit { lookup = [\"left\": 1, \"right\": 2,] }",
        "fn main() -> Unit { point = { x: 10, y: 20, } }",
    ];

    for source in cases {
        let result = parse(source);
        assert!(
            result.diagnostics.is_empty(),
            "expected trailing comma to parse for {source:?}, got {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn rejects_singleton_parenthesized_forms() {
    for (source, code) in [
        ("fn main() -> Unit { value = (1,) }", "unexpected_token"),
        ("fn main() -> Unit { value (Int,) = 1 }", "unexpected_token"),
        (
            "fn main(value Int) -> Unit { let (item,) = value }",
            "singleton_pattern",
        ),
    ] {
        let result = parse(source);
        assert_eq!(
            result.diagnostics.len(),
            1,
            "expected singleton diagnostic for {source:?}, got {:#?}",
            result.diagnostics
        );
        assert_eq!(result.diagnostics[0].code, code);
    }
}

#[test]
fn rejects_tuple_types_and_wide_pair_literals() {
    for (source, code) in [
        ("fn describe(value (Str, Int)) -> Unit {}", "tuple_type"),
        ("fn main() -> Unit { value = (1, 2) }", "pair_literal"),
        ("fn main() -> Unit { value = (1, 2, 3) }", "pair_literal"),
        (
            "fn main() -> Unit { pairs = [(1, 2), Pair(3, 4)] }",
            "pair_literal",
        ),
        (
            "fn main() -> Unit { value [Int, Str, Bool] = Pair(1, \"x\") }",
            "bracket_type_elements",
        ),
        (
            "fn main() -> Unit { value [Int, Str] = Pair(1, \"x\") }",
            "bracket_type_elements",
        ),
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.iter().any(|diag| diag.code == code),
            "expected {code} for {source:?}, got {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn parses_whole_module_aliases_separately_from_symbol_aliases() {
    let result = parse(
        "use customers/storage as customerStore\nuse audit/storage as auditStore\nuse models/User as Customer\nuse storage\n",
    );
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    let imports = result.program.unwrap().imports;
    assert_eq!(imports[0].path, "customers/storage");
    assert_eq!(imports[0].alias.as_deref(), Some("customerStore"));
    assert!(imports[0].symbols.is_empty());
    assert_eq!(imports[1].path, "audit/storage");
    assert_eq!(imports[1].alias.as_deref(), Some("auditStore"));
    assert!(imports[2].alias.is_none());
    assert_eq!(imports[2].symbols[0].alias.as_deref(), Some("Customer"));
    assert!(imports[3].alias.is_none());
}

#[test]
fn parses_qualified_union_alternative_import_aliases() {
    let result = parse("use states/{ConnectionState.Ready as ConnectionReady}");
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let import = program.imports.first().expect("import");
    let symbol = import.symbols.first().expect("imported symbol");
    assert_eq!(symbol.name, "ConnectionState.Ready");
    assert_eq!(symbol.alias.as_deref(), Some("ConnectionReady"));
}

#[test]
fn parses_map_literal_with_interleaved_spreads() {
    match parse_expr_only(r#"[...defaults, "fixed": 1, ...overrides]"#) {
        Expr::Call {
            callee,
            args,
            uses_brace_syntax,
            ..
        } => {
            assert!(!uses_brace_syntax);
            assert!(matches!(
                callee.as_ref(),
                Expr::Identifier { name, .. } if name == "Map"
            ));
            assert_eq!(args.len(), 3);
            assert!(matches!(&args[0].value, Expr::Spread { .. }));
            assert!(matches!(
                &args[1].value,
                Expr::RecordLiteral { fields, .. } if fields.len() == 2
            ));
            assert!(matches!(&args[2].value, Expr::Spread { .. }));
        }
        other => panic!("expected Map call with spreads, got {other:#?}"),
    }
}

#[test]
fn parses_empty_bracket_collection_literal() {
    assert!(
        matches!(parse_expr_only("[]"), Expr::ListLiteral { items, .. } if items.is_empty()),
        "expected empty bracket collection literal"
    );
}

#[test]
fn parses_collection_type_shorthand_constructor_targets() {
    for (source, expected_name, expected_arity) in [
        ("[Str]()", "Vector", 1),
        ("[Str: Int]()", "Map", 2),
        ("[[Str]]()", "Vector", 1),
        ("[Str: [Int]]()", "Map", 2),
    ] {
        let Expr::Call { callee, args, .. } = parse_expr_only(source) else {
            panic!("expected constructor call for {source}");
        };
        assert!(args.is_empty(), "{source}");
        let Expr::Index {
            receiver,
            explicit_type_args: Some(type_args),
            ..
        } = callee.as_ref()
        else {
            panic!("expected explicit generic target for {source}");
        };
        assert!(
            matches!(receiver.as_ref(), Expr::Identifier { name, .. } if name == expected_name),
            "{source}: {receiver:#?}"
        );
        assert_eq!(type_args.len(), expected_arity, "{source}");
    }

    assert!(
        matches!(parse_expr_only("[Str]"), Expr::ListLiteral { items, .. } if items.len() == 1),
        "bare [Str] must remain a one-element vector literal"
    );
    assert!(
        matches!(
            parse_expr_only("[[Str]()]"),
            Expr::ListLiteral { items, .. }
                if matches!(items.as_slice(), [Expr::Call { .. }])
        ),
        "nested construction must remain a one-element vector literal"
    );
}

#[test]
fn rejects_empty_map_literal_and_missing_map_value() {
    let cases = [
        ("[:]", "empty_map_literal"),
        ("[ : ]", "empty_map_literal"),
        ("[: 5]", "empty_map_literal"),
        (r#"["a":]"#, "missing_map_literal_value"),
    ];

    for (source, expected_code) in cases {
        let file = SourceFile::new("test.lum", source);
        let lexed = lex(&file);
        let mut parser = Parser::new(&lexed.tokens);
        let _ = parser.parse_expr();
        assert!(
            parser
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == expected_code),
            "expected {expected_code} diagnostic for {source}, got {:#?}",
            parser.diagnostics
        );
    }
}

#[test]
fn rejects_mixed_list_and_map_literal_entries() {
    for source in [r#"[1, "two": 2]"#, r#"["one": 1, 2]"#] {
        let file = SourceFile::new("test.lum", source);
        let lexed = lex(&file);
        let mut parser = Parser::new(&lexed.tokens);
        let _ = parser.parse_expr();
        assert!(
            parser
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "mixed_collection_literal_entries"),
            "expected mixed collection literal diagnostic for {source}, got {:#?}",
            parser.diagnostics
        );
    }
}

#[test]
fn colon_outside_supported_syntax_uses_normal_parser_errors() {
    for source in [
        r#"fn main() -> Unit { entries = Map("a": 1) }"#,
        r#"fn main() -> Unit { value = "a": 1: true }"#,
        r#"fn main() -> Unit { holder = Holder { entry: "a": 1 } }"#,
    ] {
        let result = parse(source);
        assert!(!result.diagnostics.is_empty(), "{source}");
    }
}

#[test]
fn rejects_equals_in_named_shape_literal_fields() {
    let result = parse(r#"fn run() -> Unit = { name = "Ana", age = 10 }"#);
    assert!(
        !result.diagnostics.is_empty(),
        "expected parser diagnostics for '=' construction fields"
    );
}

#[test]
fn parses_override_as_an_ordinary_field_name() {
    match parse_expr_only("{ override: true }") {
        Expr::RecordLiteral { fields, .. } => {
            assert_eq!(fields.len(), 1);
            assert_eq!(fields[0].name.as_deref(), Some("override"));
        }
        other => panic!("expected shape literal, got {other:#?}"),
    }
}

#[test]
fn rejects_unsupported_merge_operator() {
    let file = SourceFile::new("test.lum", r#"fn run() Unit = left :+ right"#);
    let result = lex(&file);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "unsupported_operator" && diag.message.contains(":+")),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_shape_field_after_parallel_block_binding() {
    let result = parse(r#"fn run() -> Unit = { amount = 42, label: "x" }"#);
    assert!(!result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_shape_literal_arguments_inside_parens() {
    let result = parse(
        r#"
class User {
    name Str
}

fn describe(user { name Str }) -> Str = user.name

fn run() -> Unit {
    _ = describe({
        name: "Ana"
    })
}
"#,
    );
    assert!(
        result.diagnostics.is_empty(),
        "expected parser to accept shape literal call args, got diagnostics: {:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_single_expression_braces_as_block_not_shape() {
    match parse_expr_only("{ value }") {
        Expr::Block { body, .. } => {
            assert_eq!(body.statements.len(), 1);
        }
        other => panic!("expected block, got {other:#?}"),
    }
}

#[test]
fn parses_brace_destructuring_binding() {
    let result = parse(
        r#"
fn run(box Box) -> Int {
    let { value Int, label Str } = box
    return value
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => match &block.statements[0] {
                Stmt::PatternBinding(binding) => {
                    assert!(matches!(
                        &binding.pattern,
                        Pattern::Record { path, fields, .. }
                            if path.is_empty()
                                && fields.len() == 2
                                && matches!(&fields[0].pattern, Pattern::Type { name: Some(name), .. } if name == "value")
                                && matches!(&fields[1].pattern, Pattern::Type { name: Some(name), .. } if name == "label")
                    ));
                }
                other => panic!("expected pattern binding, got {other:#?}"),
            },
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_named_brace_destructuring_binding() {
    let result = parse(
        r#"
fn run(user User) -> Str {
    let { name, location Str as loc, country as skipped } = user
    return name + loc
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => match &block.statements[0] {
                Stmt::PatternBinding(binding) => {
                    let Pattern::Record { path, fields, .. } = &binding.pattern else {
                        panic!("expected record pattern, got {:#?}", binding.pattern);
                    };
                    assert!(path.is_empty());
                    assert_eq!(fields.len(), 3);
                    assert!(matches!(
                        &fields[0].pattern,
                        Pattern::Binding { name, .. } if name == "name"
                    ));
                    assert!(matches!(
                        &fields[1].pattern,
                        Pattern::Type { name: Some(name), .. } if name == "loc"
                    ));
                    assert!(matches!(
                        &fields[2].pattern,
                        Pattern::Binding { name, .. } if name == "skipped"
                    ));
                }
                other => panic!("expected pattern binding, got {other:#?}"),
            },
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn rejects_at_style_brace_destructuring() {
    let result = parse(
        r#"
fn run(user User) -> Unit {
    let { @name } = user
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "unexpected_token"
                && diag
                    .message
                    .contains("brace destructuring uses 'field', 'field Type', 'field as local', or 'field Type as local'")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_wildcard_brace_destructuring_entry() {
    let result = parse(
        r#"
fn run(user User) -> Unit {
    let { _, location } = user
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "unexpected_token" && diag.message.contains("omit fields you do not need")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_try_with_mapped_source() {
    match parse_expr_only(r#"try source.mapError { err => mapped(err) }"#) {
        Expr::Try { value, .. } => {
            assert!(matches!(*value, Expr::Call { .. }));
        }
        other => panic!("expected try expression, got {other:#?}"),
    }
}

#[test]
fn parses_extract_or_with_return_fallback() {
    match parse_expr_only("source ?? return fallback") {
        Expr::ExtractOr {
            value, fallback, ..
        } => {
            assert!(matches!(*value, Expr::Identifier { .. }));
            match *fallback {
                Expr::Return {
                    value: Some(value), ..
                } => assert!(matches!(*value, Expr::Identifier { .. })),
                other => panic!("expected return fallback, got {other:#?}"),
            }
        }
        other => panic!("expected extract-or expression, got {other:#?}"),
    }
}

#[test]
fn parses_single_expression_function_body() {
    let result = parse("fn zero() -> Int = 0\n");
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Expr(Expr::Integer { raw, .. }) => assert_eq!(raw, "0"),
            other => panic!("expected integer expr body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_same_line_if_expression_function_body() {
    let result = parse(
        r#"
fn pick(flag Bool) -> Int = if flag { 5 } else { 6 }
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Expr(Expr::If { .. }) => {}
            other => panic!("expected if expr body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn composes_control_flow_expressions_with_postfix_and_infix_operators() {
    let result = parse(
        r#"
fn run(flag Bool) -> Unit {
    ifValue = (if flag { 10 } else { 20 }) - 1
    matchValue = match flag {
        case true => 10
        case false => 20
    } - 1
    rightIf = 1 + if flag { 2 } else { 3 }
    optionMatch = match flag {
        case true => Some(10)
        case false => None
    } == Some(10)
    yielded = for item <- [1] yield { item } + [2]
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    let CallableBody::Block(body) = &function.body else {
        panic!("expected block body, got {:#?}", function.body);
    };

    let binding_value = |index: usize| match &body.statements[index] {
        Stmt::Binding(binding) => &binding.values[0],
        other => panic!("expected binding, got {other:#?}"),
    };
    assert!(matches!(
        binding_value(0),
        Expr::Binary {
            left,
            op: BinaryOp::Sub,
            ..
        } if matches!(left.as_ref(), Expr::Group { .. })
    ));
    assert!(matches!(
        binding_value(1),
        Expr::Binary {
            left,
            op: BinaryOp::Sub,
            ..
        } if matches!(left.as_ref(), Expr::Match { .. })
    ));
    assert!(matches!(
        binding_value(2),
        Expr::Binary {
            right,
            op: BinaryOp::Add,
            ..
        } if matches!(right.as_ref(), Expr::If { .. })
    ));
    assert!(matches!(
        binding_value(3),
        Expr::Binary {
            left,
            op: BinaryOp::Eq,
            ..
        } if matches!(left.as_ref(), Expr::Match { .. })
    ));
    let Expr::ForYield { yield_body, .. } = binding_value(4) else {
        panic!("expected for-yield expression");
    };
    assert!(matches!(
        yield_body.statements.as_slice(),
        [Stmt::Yield(YieldStmt {
            value: Expr::Binary {
                left,
                op: BinaryOp::Add,
                ..
            },
            ..
        })] if matches!(left.as_ref(), Expr::Block { .. })
    ));
}

#[test]
fn composes_leading_control_flow_expressions_at_block_tail() {
    let result = parse(
        r#"
fn ifAnswer(flag Bool) -> Int {
    (if flag { 40 } else { 0 }) + 2
}

fn matchAnswer(flag Bool) -> Int {
    match flag {
        case true => 40
        case false => 0
    } + 2
}

fn statements(flag Bool) -> Unit {
    if flag {
        println("if")
    }
    if flag {
        println("then")
    } else {
        println("else")
    }
    match flag {
        case true => println("true")
        case false => println("false")
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");

    let body = |index: usize| match &program.items[index] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(body) => body,
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    };

    assert!(matches!(
        &body(0).statements[0],
        Stmt::Expr(ExprStmt {
            expr: Expr::Binary {
                left,
                op: BinaryOp::Add,
                ..
            },
            ..
        }) if matches!(left.as_ref(), Expr::Group { .. })
    ));
    assert!(matches!(
        &body(1).statements[0],
        Stmt::Expr(ExprStmt {
            expr: Expr::Binary {
                left,
                op: BinaryOp::Add,
                ..
            },
            ..
        }) if matches!(left.as_ref(), Expr::Match { .. })
    ));
    assert!(matches!(&body(2).statements[0], Stmt::If(_)));
    assert!(matches!(&body(2).statements[1], Stmt::If(_)));
    assert!(matches!(&body(2).statements[2], Stmt::Match(_)));
}

#[test]
fn rejects_same_line_statements_without_separator() {
    let result = parse(
        r#"
fn main() -> Unit {
    println("first") println("second")
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "missing_statement_separator"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_double_dot_member_access() {
    let result = parse(
        r#"
fn main() -> Unit {
    value = user..name
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.message.contains("expected member name after '.'")),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_newline_after_equals_before_callable_expression_body() {
    let result = parse(
        r#"
fn pick(flag Bool) -> Int =
    if flag { 5 } else { 6 }
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Expr(Expr::If { .. }) => {}
            other => panic!("expected if expr body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_newline_after_equals_before_binding_value() {
    let result = parse(
        r#"
fn run() -> Unit {
    value =
        5
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_equals_before_block_callable_body() {
    let result = parse(
        r#"
fn run() -> Unit = {
    OS.println("old block form")
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => assert_eq!(block.statements.len(), 1),
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_equals_before_assignment_statement_callable_body() {
    let result = parse(
        r#"
class Counter {
    private var value Int = 0

    fn reset() -> Unit =
        this.value := 0
}

"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Type(decl) => match &decl.members[1] {
            TypeMember::Method(method) => match method.body.as_ref() {
                Some(CallableBody::Block(block)) => match &block.statements[0] {
                    Stmt::Assignment(_) => {}
                    other => panic!("expected assignment statement, got {other:#?}"),
                },
                other => panic!("expected block body, got {other:#?}"),
            },
            other => panic!("expected method, got {other:#?}"),
        },
        other => panic!("expected class declaration, got {other:#?}"),
    }
}

#[test]
fn allows_equals_before_shape_expression_callable_body() {
    let result = parse(
        r#"
fn user() -> { name Str, age Int } = { name: "Ada", age: 10 }
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Expr(Expr::RecordLiteral { fields, .. }) => {
                assert_eq!(fields.len(), 2);
            }
            other => panic!("expected shape literal expr body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn classifies_braces_consistently_in_expression_bodies() {
    let result = parse(
        r#"
shape Point {
    x Int
    y Int
}

fn fromCallable(value Int) -> Point = {
    x: value
    y: 0
}

fn run(flag Bool, fallback Point, values [Int]) -> Unit {
    mapper fn(Int) -> Point = value => {
        x: value
        y: 0
    }
    selected Point = match flag {
        case true => { x: 1, y: 2 }
        case false => { ...fallback }
    }
    points [Point] = for value <- values yield {
        x: value
        y: 0
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");

    let Item::Function(callable) = &program.items[1] else {
        panic!("expected callable function");
    };
    assert!(matches!(
        callable.body,
        CallableBody::Expr(Expr::RecordLiteral { .. })
    ));

    let Item::Function(run) = &program.items[2] else {
        panic!("expected run function");
    };
    let CallableBody::Block(body) = &run.body else {
        panic!("expected run block body");
    };

    let Stmt::Binding(mapper) = &body.statements[0] else {
        panic!("expected mapper binding");
    };
    assert!(matches!(
        &mapper.values[0],
        Expr::Lambda {
            body: LambdaBody::Expr(expr),
            ..
        } if matches!(expr.as_ref(), Expr::RecordLiteral { .. })
    ));

    let Stmt::Binding(selected) = &body.statements[1] else {
        panic!("expected selected binding");
    };
    let Expr::Match { cases, .. } = &selected.values[0] else {
        panic!("expected match expression");
    };
    assert!(
        cases
            .iter()
            .all(|case| matches!(case.body, MatchCaseBody::Expr(Expr::RecordLiteral { .. })))
    );

    let Stmt::Binding(points) = &body.statements[2] else {
        panic!("expected points binding");
    };
    let Expr::ForYield { yield_body, .. } = &points.values[0] else {
        panic!("expected for-yield expression");
    };
    assert!(matches!(
        yield_body.statements.as_slice(),
        [Stmt::Yield(YieldStmt {
            value: Expr::RecordLiteral { .. },
            ..
        })]
    ));
}

#[test]
fn continues_expression_parsing_after_leading_brace_construction() {
    let result = parse(
        r#"
fn readX() -> Int =
    { x: 1 }.x

fn invoke() -> Int =
    { callback: () => 2 }.callback()

fn extract() -> Int =
    { value: Some(3) }.value!

fn increment() -> Int =
    { x: 4 }.x + 1

fn choose(flag Bool) -> Int = match flag {
    case true => { x: 5 }.x
    case false => 0
}

fn run(values [Int]) -> Unit {
    mapper fn() -> Int = () => { x: 6 }.x
    projected [Int] = for value <- values yield { x: value }.x
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");

    let Item::Function(read_x) = &program.items[0] else {
        panic!("expected readX function");
    };
    assert!(matches!(
        read_x.body,
        CallableBody::Expr(Expr::Member { .. })
    ));

    let Item::Function(choose) = &program.items[4] else {
        panic!("expected choose function");
    };
    let CallableBody::Expr(Expr::Match { cases, .. }) = &choose.body else {
        panic!("expected match expression body");
    };
    assert!(matches!(
        cases[0].body,
        MatchCaseBody::Expr(Expr::Member { .. })
    ));
}

#[test]
fn continues_expression_parsing_after_leading_block_expression() {
    let result = parse(
        r#"
fn answer() -> Int =
    { 40 } + 2

fn render() -> Str =
    { 42 }.toStr()

fn choose(flag Bool) -> Int = match flag {
    case true => { 40 } + 2
    case false => 0
}

fn calculation() = {
    40
}

fn run() -> Unit {
    mapper fn() -> Int = () => { 40 } + 2
    lengths [Int] = for value <- [1] yield { "abc" }.size
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");

    let Item::Function(answer) = &program.items[0] else {
        panic!("expected answer function");
    };
    assert!(matches!(
        &answer.body,
        CallableBody::Expr(Expr::Binary {
            left,
            op: BinaryOp::Add,
            ..
        }) if matches!(left.as_ref(), Expr::Block { .. })
    ));

    let Item::Function(render) = &program.items[1] else {
        panic!("expected render function");
    };
    assert!(matches!(render.body, CallableBody::Expr(Expr::Call { .. })));

    let Item::Function(choose) = &program.items[2] else {
        panic!("expected choose function");
    };
    let CallableBody::Expr(Expr::Match { cases, .. }) = &choose.body else {
        panic!("expected match expression body");
    };
    assert!(matches!(
        cases[0].body,
        MatchCaseBody::Expr(Expr::Binary {
            op: BinaryOp::Add,
            ..
        })
    ));

    let Item::Function(calculation) = &program.items[3] else {
        panic!("expected calculation function");
    };
    assert!(matches!(calculation.body, CallableBody::Block(_)));

    let Item::Function(run) = &program.items[4] else {
        panic!("expected run function");
    };
    let CallableBody::Block(body) = &run.body else {
        panic!("expected run block body");
    };
    let Stmt::Binding(mapper) = &body.statements[0] else {
        panic!("expected mapper binding");
    };
    assert!(matches!(
        &mapper.values[0],
        Expr::Lambda {
            body: LambdaBody::Expr(expr),
            ..
        } if matches!(expr.as_ref(), Expr::Binary { op: BinaryOp::Add, .. })
    ));
    let Stmt::Binding(lengths) = &body.statements[1] else {
        panic!("expected lengths binding");
    };
    let Expr::ForYield { yield_body, .. } = &lengths.values[0] else {
        panic!("expected for-yield expression");
    };
    assert!(matches!(
        yield_body.statements.as_slice(),
        [Stmt::Yield(YieldStmt {
            value: Expr::Member { receiver, .. },
            ..
        })] if matches!(receiver.as_ref(), Expr::Block { .. })
    ));
}

#[test]
fn parses_if_expression_and_calls() {
    let result = parse(
        r#"
fn run(flag Bool) -> Int {
    value Int = if flag {
        foo(1)
    } else {
        bar(2)
    }
    return value
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => match &block.statements[0] {
                Stmt::Binding(binding) => {
                    assert_eq!(binding.bindings[0].name, "value");
                }
                other => panic!("expected binding, got {other:#?}"),
            },
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_if_type_pattern_bindings() {
    let result = parse(
        r#"
class Worker {
}

fn run(value Worker) -> Unit {
    if let item Worker = value {
        OS.println(item)
    }
    if let _ Worker = value {
        OS.println("matched")
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[1] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Block(block) => {
            match &block.statements[0] {
                Stmt::If(stmt) => match stmt.condition_clauses.first() {
                    Some(IfConditionClause::Let(RefutableClause {
                        pattern: Pattern::Type { name, .. },
                        ..
                    })) => assert_eq!(name.as_deref(), Some("item")),
                    other => panic!("expected first if-let type pattern, got {other:#?}"),
                },
                other => panic!("expected if statement, got {other:#?}"),
            }
            match &block.statements[1] {
                Stmt::If(stmt) => match stmt.condition_clauses.first() {
                    Some(IfConditionClause::Let(RefutableClause {
                        pattern: Pattern::Type { name, .. },
                        ..
                    })) => assert!(name.is_none()),
                    other => panic!("expected second if-let wildcard type pattern, got {other:#?}"),
                },
                other => panic!("expected if statement, got {other:#?}"),
            }
        }
        other => panic!("expected block body, got {other:#?}"),
    }
}

#[test]
fn parses_let_else_type_patterns() {
    let result = parse(
        r#"
class Worker {
}

fn run(value Worker) -> Int {
    let item Worker = value else {
        return 1
    }
    let _ Worker = value else {
        return 2
    }
    return 0
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[1] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Block(block) => {
            match &block.statements[0] {
                Stmt::LetElse(stmt) => match &stmt.pattern {
                    Pattern::Type { name, .. } => assert_eq!(name.as_deref(), Some("item")),
                    other => panic!("expected first let else type pattern, got {other:#?}"),
                },
                other => panic!("expected let else statement, got {other:#?}"),
            }
            match &block.statements[1] {
                Stmt::LetElse(stmt) => match &stmt.pattern {
                    Pattern::Type { name, .. } => assert!(name.is_none()),
                    other => {
                        panic!("expected second let else wildcard type pattern, got {other:#?}")
                    }
                },
                other => panic!("expected let else statement, got {other:#?}"),
            }
        }
        other => panic!("expected block body, got {other:#?}"),
    }
}

#[test]
fn parses_inline_let_else_return_body() {
    let result = parse(
        r#"
fn run(value Option[Int]) -> Unit {
    let Some { value as item } = value else return {}
    OS.println(item)
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Block(block) => match &block.statements[0] {
            Stmt::LetElse(stmt) => {
                assert_eq!(stmt.else_block.statements.len(), 1);
                match &stmt.else_block.statements[0] {
                    Stmt::Return(_) => {}
                    other => panic!("expected inline return body, got {other:#?}"),
                }
            }
            other => panic!("expected let else statement, got {other:#?}"),
        },
        other => panic!("expected block body, got {other:#?}"),
    }
}

#[test]
fn parses_let_else_recoverable_binding() {
    let result = parse(
        r#"
fn run(value Option[Int]) -> Unit {
    let Some { value as item } = value else return {}
    OS.println(item)
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_let_else_value_fallbacks() {
    let result = parse(
        r#"
class SomeClass {
    field1 Str
    field2 Str
}

fn run(value Any, left Str?, right Str?, maybePair Pair[Str, Str]?) -> Unit {
    let SomeClass { field1, field2 as length } = value else {
        field1: "fallback"
        length: "fallback"
    }
    let SomeClass { field1 as first, field2 as second } = value else {
        first: "left"
        second: "right"
    }
    let Some { value as pair } = maybePair else Pair("left", "right")
    let item <- left else "fallback"
    let {
        a <- left
        c <- right
    } else {
        a: "left"
        c: "right"
    }
    println(field1, length, first, second, pair, item, a, c)
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[1] else {
        panic!("expected function")
    };
    let CallableBody::Block(body) = &function.body else {
        panic!("expected block body")
    };
    let Stmt::LetElse(record) = &body.statements[0] else {
        panic!("expected record fallback")
    };
    assert!(matches!(
        record.else_block.statements.as_slice(),
        [Stmt::Expr(ExprStmt {
            expr: Expr::RecordLiteral { .. },
            ..
        })]
    ));
    let Stmt::LetElse(named) = &body.statements[1] else {
        panic!("expected named fallback")
    };
    assert!(matches!(
        named.else_block.statements.as_slice(),
        [Stmt::Expr(ExprStmt {
            expr: Expr::RecordLiteral { .. },
            ..
        })]
    ));
    let Stmt::LetElse(single_pair) = &body.statements[2] else {
        panic!("expected single pair-valued fallback")
    };
    assert!(matches!(
        single_pair.else_block.statements.as_slice(),
        [Stmt::Expr(ExprStmt {
            expr: Expr::Call { .. },
            ..
        })]
    ));
    let Stmt::LetElse(grouped) = &body.statements[4] else {
        panic!("expected grouped fallback")
    };
    assert_eq!(grouped.clauses.len(), 2);
    assert!(matches!(
        grouped.else_block.statements.as_slice(),
        [Stmt::Expr(ExprStmt {
            expr: Expr::RecordLiteral { .. },
            ..
        })]
    ));
}

#[test]
fn parses_option_extract_let_else_shorthand() {
    let result = parse(
        r#"
fn run(value Option[Int]) -> Unit {
    let item <- value else return {}
    OS.println(item)
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Block(block) => match &block.statements[0] {
            Stmt::LetElse(stmt) => match &stmt.pattern {
                Pattern::Extract { inner, .. } => {
                    assert!(
                        matches!(inner.as_ref(), Pattern::Binding { name, .. } if name == "item")
                    );
                }
                other => panic!("expected extract shorthand pattern, got {other:#?}"),
            },
            other => panic!("expected let else statement, got {other:#?}"),
        },
        other => panic!("expected block body, got {other:#?}"),
    }
}

#[test]
fn parses_plain_let_pattern_binding() {
    let result = parse(
        r#"
fn run(value Option[Int]) -> Int {
    let Some { value as item } = value
    return item
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Block(block) => match &block.statements[0] {
            Stmt::PatternBinding(stmt) => match &stmt.pattern {
                Pattern::Record { path, fields, .. } => {
                    assert_eq!(path, &vec!["Some".to_string()]);
                    assert_eq!(fields.len(), 1);
                }
                other => panic!("expected pattern binding, got {other:#?}"),
            },
            other => panic!("expected pattern binding statement, got {other:#?}"),
        },
        other => panic!("expected block body, got {other:#?}"),
    }
}

#[test]
fn parses_named_record_patterns_with_aliases_literals_and_nesting() {
    let (pattern, diagnostics) = parse_pattern_only(
        r#"User {
            name
            location as home
            age: 18
            address: Location { city: "Tampa", country }
        }"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let Pattern::Record { path, fields, .. } = pattern else {
        panic!("expected record pattern");
    };
    assert_eq!(path, vec!["User"]);
    assert_eq!(
        fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        vec!["name", "location", "age", "address"]
    );
    assert!(matches!(
        &fields[0].pattern,
        Pattern::Binding { name, .. } if name == "name"
    ));
    assert!(matches!(
        &fields[1].pattern,
        Pattern::Binding { name, .. } if name == "home"
    ));
    assert!(matches!(&fields[2].pattern, Pattern::Literal { .. }));
    assert!(matches!(
        &fields[3].pattern,
        Pattern::Record { path, fields, .. }
            if path == &vec!["Location".to_string()] && fields.len() == 2
    ));

    let (_, duplicate_diagnostics) = parse_pattern_only("User { name, name }");
    assert!(
        duplicate_diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "duplicate_pattern_field")
    );
}

#[test]
fn parses_refutable_headless_record_pattern_in_let() {
    let result = parse(
        r#"
fn run(user User) -> Str {
    let { name as matchedName, age: 18 } = user else return "other"
    matchedName
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block body");
    };
    let Stmt::LetElse(stmt) = &block.statements[0] else {
        panic!("expected let else statement");
    };
    assert!(matches!(
        &stmt.pattern,
        Pattern::Record { path, fields, .. }
            if path.is_empty() && fields.len() == 2
    ));
}

#[test]
fn distinguishes_headless_record_conditions_from_grouped_let_clauses() {
    let result = parse(
        r#"
fn run(user User, maybeUser User?, maybeLeft Int?, maybeRight Int?) -> Unit {
    if let { age: 18 } = user {
        println("eighteen")
    }
    if let {
        left <- maybeLeft
        right <- maybeRight
    } {
        println(left + right)
    }
    if let { age } as matched <- maybeUser {
        println(age, matched.age)
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(body) = &function.body else {
        panic!("expected block body");
    };

    let Stmt::If(if_stmt) = &body.statements[0] else {
        panic!("expected if statement");
    };
    assert!(matches!(
        if_stmt.condition_clauses.as_slice(),
        [IfConditionClause::Let(RefutableClause {
            pattern: Pattern::Record { path, fields, .. },
            ..
        })] if path.is_empty() && fields.len() == 1
    ));

    let Stmt::If(grouped_if) = &body.statements[1] else {
        panic!("expected grouped if statement");
    };
    assert_eq!(grouped_if.condition_clauses.len(), 2);
    assert!(
        grouped_if
            .condition_clauses
            .iter()
            .all(|clause| matches!(clause, IfConditionClause::Let(_)))
    );

    let Stmt::If(extracted_if) = &body.statements[2] else {
        panic!("expected extracted record if statement");
    };
    assert!(matches!(
        extracted_if.condition_clauses.as_slice(),
        [IfConditionClause::Let(RefutableClause {
            pattern: Pattern::Extract { inner, .. },
            ..
        })] if matches!(
            inner.as_ref(),
            Pattern::Alias { inner, name, .. }
                if name == "matched"
                    && matches!(inner.as_ref(), Pattern::Record { path, fields, .. }
                        if path.is_empty() && fields.len() == 1)
        )
    ));
}

#[test]
fn parses_typed_wildcards_in_nested_patterns() {
    let cases = [
        "Some { value: _ Int }",
        "(_ Int, _)",
        "[_ Int]",
        "User { age: _ Int }",
    ];

    for source in cases {
        let (pattern, diagnostics) = parse_pattern_only(source);
        assert!(diagnostics.is_empty(), "{source}: {diagnostics:#?}");
        let nested = match &pattern {
            Pattern::Constructor { args, .. } => &args[0],
            Pattern::Tuple { elements, .. } | Pattern::List { elements, .. } => &elements[0],
            Pattern::Record { fields, .. } => &fields[0].pattern,
            other => panic!("expected nested pattern for {source}, got {other:#?}"),
        };
        assert!(matches!(
            nested,
            Pattern::Type {
                name: None,
                target: TypeRef::Named { name, .. },
                ..
            } if name == "Int"
        ));
    }
}

#[test]
fn rejects_parenthesized_named_unpacking_in_every_pattern_context() {
    for pattern in [
        "Ok(value)",
        "Err(error)",
        "Some(item)",
        "models.Box(item)",
        "Pair(left, right)",
        "None()",
    ] {
        for body in [
            format!("match input {{\ncase {pattern} => {{}}\ncase _ => {{}}\n}}"),
            format!("let {pattern} = input else return"),
            format!("let {{\n{pattern} = input\n}} else return"),
            format!("if let {pattern} = input {{}}"),
            format!("for {pattern} <- inputs {{}}"),
            format!("items = for {pattern} <- inputs yield 1"),
        ] {
            let result = parse(&format!("fn run(input Any, inputs [Any]) {{\n{body}\n}}"));
            let diagnostic = result
                .diagnostics
                .iter()
                .find(|diagnostic| diagnostic.code == "parenthesized_pattern")
                .unwrap_or_else(|| panic!("accepted {body}: {:?}", result.diagnostics));
            assert!(diagnostic.message.contains("uses braces"));
            assert!(
                diagnostic
                    .helps
                    .iter()
                    .any(|help| help.contains("as binding"))
            );
        }
    }
}

#[test]
fn checker_rejects_parenthesized_unpacking_when_parser_diagnostics_are_ignored() {
    let parsed = parse("fn run(input Any) { let Ok(value) = input else return }");
    let checked = crate::check_program(&parsed.program.expect("recovered program"));
    assert!(
        checked
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "parenthesized_pattern"),
        "{:?}",
        checked.diagnostics
    );
}

#[test]
fn parses_bare_cases_and_whole_pattern_aliases() {
    let result = parse(
        r#"
fn run(status Status) -> Unit {
    match status {
        case Pending => {}
        case User { name } as user => println(name, user)
        case _ as other => println(other)
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block body");
    };
    let Stmt::Match(stmt) = &block.statements[0] else {
        panic!("expected match statement");
    };
    assert!(matches!(
        &stmt.cases[0].pattern,
        Pattern::Constructor {
            parenthesized: false,
            args,
            ..
        } if args.is_empty()
    ));
    assert!(matches!(
        &stmt.cases[1].pattern,
        Pattern::Alias { inner, name, .. }
            if name == "user" && matches!(inner.as_ref(), Pattern::Record { fields, .. } if fields.len() == 1)
    ));
    assert!(matches!(
        &stmt.cases[2].pattern,
        Pattern::Alias { inner, name, .. }
            if name == "other" && matches!(inner.as_ref(), Pattern::Wildcard { .. })
    ));
}

#[test]
fn parses_whole_pattern_aliases_in_every_pattern_context() {
    let cases = [
        r#"
class User {
    name Str
}

fn run(value User) -> Unit {
    let User { name } as user = value
}
"#,
        r#"
class User {
    name Str
}

fn run(value User) -> Unit {
    if let User { name } as user = value {
        println(name)
    }
}
"#,
        r#"
class User {
    name Str
}

fn run(users [User]) -> Unit {
    for User { name } as user <- users {
        println(name)
    }
}
"#,
        r#"
class User {
    name Str
}

fn run(users [User]) -> [Str] =
    for User { name } as user <- users yield name
"#,
    ];

    for source in cases {
        let result = parse(source);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    }
}

#[test]
fn composes_positional_patterns_with_aliases_and_refutable_elements() {
    let result = parse(
        r#"
fn run(pair Pair[Int?, Str], pairs [Pair[Int, Int]]) -> [Int] {
    let (left, right) as whole = Pair(10, 20)
    let (Some { value }, label) = pair else return []
    return for (x, y) as item <- pairs yield x + y + item.first + value + label.size
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block body");
    };
    assert!(matches!(
        &block.statements[0],
        Stmt::PatternBinding(PatternBindingStmt {
            pattern: Pattern::Alias { inner, name, .. },
            ..
        }) if name == "whole" && matches!(inner.as_ref(), Pattern::Tuple { .. })
    ));
    assert!(matches!(
        &block.statements[1],
        Stmt::LetElse(LetElseStmt {
            pattern: Pattern::Tuple { elements, .. },
            ..
        }) if matches!(&elements[0], Pattern::Record { .. })
    ));
}

#[test]
fn parses_list_pattern_binding_with_typed_elements_and_rest() {
    let result = parse(
        r#"
fn run(values [Any]) -> Unit {
    let [name Str, age Int, ...rest] = values else return {}
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Block(block) => match &block.statements[0] {
            Stmt::LetElse(stmt) => match &stmt.pattern {
                Pattern::List {
                    elements,
                    rest: Some(rest),
                    ..
                } => {
                    assert_eq!(elements.len(), 2);
                    assert!(matches!(
                        &elements[0],
                        Pattern::Type { name: Some(name), .. } if name == "name"
                    ));
                    assert!(matches!(
                        &elements[1],
                        Pattern::Type { name: Some(name), .. } if name == "age"
                    ));
                    assert_eq!(rest.name, "rest");
                }
                other => panic!("expected sequence pattern, got {other:#?}"),
            },
            other => panic!("expected let else statement, got {other:#?}"),
        },
        other => panic!("expected block body, got {other:#?}"),
    }
}

#[test]
fn parses_bare_list_pattern_rest_as_ignored() {
    let result = parse(
        r#"
fn run(values [Int]) -> Unit {
    let [first, second, ...] = values else return {}
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(block) = &function.body else {
        panic!("expected block body");
    };
    assert!(matches!(
        &block.statements[0],
        Stmt::LetElse(LetElseStmt {
            pattern: Pattern::List {
                elements,
                rest: Some(rest),
                ..
            },
            ..
        }) if elements.len() == 2 && rest.name == "_"
    ));
}

#[test]
fn rejects_plain_let_identifier_binding() {
    let result = parse(
        r#"
fn run() -> Int {
    let value = 5
    return value
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "plain_let_binding"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_plain_let_option_extract_shorthand_without_else() {
    let result = parse(
        r#"
fn run(value Option[Int]) -> Int {
    let item <- value
    return item
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "missing_let_extract_fallback"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_visibly_successful_let_extract_without_else() {
    let result = parse(
        r#"
fn run() -> Int {
    let item <- Some(5)
    return item
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "missing_let_extract_fallback"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_grouped_plain_let_option_extract_shorthand_without_else() {
    let result = parse(
        r#"
fn run(value Option[Int]) -> Int {
    let {
        item <- value
    }
    return item
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "missing_let_extract_fallback"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_defer_call_and_block_statements() {
    let result = parse(
        r#"
fn run() -> Unit {
    defer cleanup()
    defer {
        OS.println("later")
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Block(block) => {
            match &block.statements[0] {
                Stmt::Defer(stmt) => {
                    assert!(matches!(stmt.action, DeferAction::Call(Expr::Call { .. })));
                }
                other => panic!("expected defer statement, got {other:#?}"),
            }
            match &block.statements[1] {
                Stmt::Defer(stmt) => {
                    assert!(matches!(stmt.action, DeferAction::Block(_)));
                }
                other => panic!("expected defer statement, got {other:#?}"),
            }
        }
        other => panic!("expected block body, got {other:#?}"),
    }
}

#[test]
fn rejects_non_call_defer_target() {
    let result = parse(
        r#"
fn run() -> Unit {
    value = 1
    defer value
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "invalid_defer_target"
                && diag.message.contains("call expression or block")),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_grouped_option_extract_shorthand() {
    let result = parse(
        r#"
fn run(left Option[Int], right Option[Int]) -> Int {
    let {
        first <- left
        second <- right
    } else return 0
    return first + second
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Block(block) => match &block.statements[0] {
            Stmt::LetElse(stmt) => {
                assert_eq!(stmt.clauses.len(), 2);
                for (clause, expected) in stmt.clauses.iter().zip(["first", "second"]) {
                    match &clause.pattern {
                        Pattern::Extract { inner, .. } => {
                            assert!(
                                matches!(inner.as_ref(), Pattern::Binding { name, .. } if name == expected)
                            );
                        }
                        other => panic!("expected extract shorthand clause, got {other:#?}"),
                    }
                }
            }
            other => panic!("expected let else statement, got {other:#?}"),
        },
        other => panic!("expected block body, got {other:#?}"),
    }
}

#[test]
fn parses_if_let_option_extract_shorthand() {
    let result = parse(
        r#"
fn run(value Option[Int]) -> Unit {
    if let item <- value {
        OS.println(item)
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Block(block) => match &block.statements[0] {
            Stmt::If(stmt) => match stmt.condition_clauses.first() {
                Some(IfConditionClause::Let(RefutableClause {
                    pattern: Pattern::Extract { inner, .. },
                    ..
                })) => {
                    assert!(
                        matches!(inner.as_ref(), Pattern::Binding { name, .. } if name == "item")
                    );
                }
                other => panic!("expected extract shorthand if-let pattern, got {other:#?}"),
            },
            other => panic!("expected if statement, got {other:#?}"),
        },
        other => panic!("expected block body, got {other:#?}"),
    }
}

#[test]
fn parses_assert_runtime_call() {
    let result = parse(
        r#"
fn run(split [Str]) -> Unit {
    assert(split.size() == 3)
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Block(block) => match &block.statements[0] {
            Stmt::Expr(stmt) => match &stmt.expr {
                Expr::Call { callee, args, .. } => {
                    assert_eq!(args.len(), 1);
                    assert!(
                        matches!(callee.as_ref(), Expr::Identifier { name, .. } if name == "assert")
                    );
                    assert!(matches!(
                        args[0].value,
                        Expr::Binary {
                            op: BinaryOp::Eq,
                            ..
                        }
                    ));
                }
                other => panic!("expected assert call, got {other:#?}"),
            },
            other => panic!("expected expression statement, got {other:#?}"),
        },
        other => panic!("expected block body, got {other:#?}"),
    }
}

#[test]
fn rejects_if_expression_without_else() {
    let result = parse(
        r#"
fn run(flag Bool) -> Int {
    value = if flag {
        1
    }
    return value
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "if_expression_requires_else"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_omitted_match_case_body() {
    let result = parse(
        r#"
fn run(flag Bool) -> Unit = match flag {
    case true =>
    case false => {}
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "expected_match_case_body"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_match_case_or_patterns_as_case_alternatives() {
    let result = parse(
        r#"
type Size =
    object Small {}
    | object Medium {}
    | object Large {}

fn run(size Size) -> Str = match size {
    case Size.Small | Size.Medium => "common"
    case Size.Large => "large"
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[1] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Expr(Expr::Match { cases, .. }) => {
            assert_eq!(cases.len(), 3);
            assert_eq!(cases[0].remaining_alternatives, 1);
            assert_eq!(cases[1].remaining_alternatives, 0);
            assert_eq!(cases[2].remaining_alternatives, 0);
            assert!(matches!(
                &cases[0].pattern,
                Pattern::Constructor { path, .. } if path == &vec!["Size".to_string(), "Small".to_string()]
            ));
            assert!(matches!(
                &cases[1].pattern,
                Pattern::Constructor { path, .. } if path == &vec!["Size".to_string(), "Medium".to_string()]
            ));
        }
        other => panic!("expected match expression body, got {other:#?}"),
    }
}

#[test]
fn parses_negative_numeric_literal_patterns() {
    for (source, expected_inner) in [("-1", TokenKind::Integer), ("-3.5", TokenKind::Float)] {
        let (pattern, diagnostics) = parse_pattern_only(source);
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
        assert!(matches!(
            pattern,
            Pattern::Literal {
                value: Expr::Unary {
                    op: UnaryOp::Neg,
                    expr,
                    ..
                },
                ..
            } if matches!(
                (expected_inner, expr.as_ref()),
                (TokenKind::Integer, Expr::Integer { .. })
                    | (TokenKind::Float, Expr::Float { .. })
            )
        ));
    }

    let nested = parse(
        r#"
shape Reading {
    value Float
}

fn describe(reading Reading) -> Str = match reading {
    case Reading { value: -3.5 } => "negative"
    case _ => "other"
}
"#,
    );
    assert!(nested.diagnostics.is_empty(), "{:#?}", nested.diagnostics);
}

#[test]
fn parses_option_wrap_pattern_shorthand() {
    let (pattern, diagnostics) = parse_pattern_only("^User { name } as present");
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert!(matches!(
        pattern,
        Pattern::Alias { inner, name, .. }
            if name == "present"
                && matches!(
                    inner.as_ref(),
                    Pattern::Constructor { path, args, parenthesized: true, .. }
                        if path == &vec!["Option".to_string(), "Some".to_string()]
                            && matches!(args.as_slice(), [Pattern::Record { path, fields, .. }]
                                if path == &vec!["User".to_string()] && fields.len() == 1)
                )
    ));

    let (nested, diagnostics) = parse_pattern_only("^^item");
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert!(matches!(
        nested,
        Pattern::Constructor { path, args, .. }
            if path == vec!["Option".to_string(), "Some".to_string()]
                && matches!(args.as_slice(), [Pattern::Constructor { path, args, .. }]
                    if path == &vec!["Option".to_string(), "Some".to_string()]
                        && matches!(args.as_slice(), [Pattern::Binding { name, .. }] if name == "item"))
    ));
}

#[test]
fn rejects_non_numeric_negated_patterns() {
    let result = parse(
        r#"
fn describe(code Int, threshold Int) -> Str = match code {
    case -threshold => "threshold"
    case _ => "other"
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == "expected_pattern" && diagnostic.message.contains("numeric")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_match_guards_without_consuming_the_case_arrow() {
    let result = parse(
        r#"
fn run(value Any, ready Bool, values [Int]) -> Int = match value {
    case _ if ready => 1
    case _ if value is Int => 2
    case _ if values.exists(item => item > 0) => 3
    case _ if values.exists { item => item > 0 } => 4
    case _ => 0
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    let CallableBody::Expr(Expr::Match { cases, .. }) = &function.body else {
        panic!("expected match expression body");
    };

    assert!(matches!(
        &cases[0].guard,
        Some(Expr::Identifier { name, .. }) if name == "ready"
    ));
    assert!(matches!(&cases[1].guard, Some(Expr::Is { .. })));
    assert!(matches!(&cases[2].guard, Some(Expr::Call { .. })));
    assert!(matches!(&cases[3].guard, Some(Expr::Call { .. })));
    assert!(cases[4].guard.is_none());
}

#[test]
fn rejects_match_without_value() {
    let result = parse(
        r#"
fn run() -> Int = match {
    case true => 1
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "missing_match_value"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_postfix_match_expression() {
    let result = parse(
        r#"
fn run(flag Bool) -> Int {
    value = flag match {
        case true => 1
        case false => 0
    }

    return value
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "postfix_match_not_supported"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_unsafe_extract_as_a_composable_postfix_operator() {
    let result = parse(
        r#"
shape User {
    name Str
}

fn extract(value Option[Int]) -> Int = value !
fn compactName(value Option[User]) -> Str = value!.name
fn spacedName(value Option[User]) -> Str = value !.name
fn invoke(value Option[fn() -> Str]) -> Str = value!()
fn indexed(value Option[[Int]]) -> Int = value![0]!
fn compactIndex(value [Str: Int]) -> Int = value["first"]!
fn spacedIndex(value [Str: Int]) -> Int = value["first"] !
fn nested(value Option[Option[Int]]) -> Int = value!!
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

    let repeated = parse_expr_only("nested!!");
    assert!(matches!(
        repeated,
        Expr::Unary {
            op: UnaryOp::UnsafeExtract,
            expr,
            ..
        } if matches!(
            expr.as_ref(),
            Expr::Unary {
                op: UnaryOp::UnsafeExtract,
                ..
            }
        )
    ));

    let negated = parse_expr_only("!maybe!");
    assert!(matches!(
        negated,
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
            ..
        } if matches!(
            expr.as_ref(),
            Expr::Unary {
                op: UnaryOp::UnsafeExtract,
                ..
            }
        )
    ));

    let compared = parse_expr_only("maybe! == expected");
    assert!(matches!(
        compared,
        Expr::Binary {
            op: BinaryOp::Eq,
            left,
            ..
        } if matches!(
            left.as_ref(),
            Expr::Unary {
                op: UnaryOp::UnsafeExtract,
                ..
            }
        )
    ));
}

#[test]
fn parses_option_wrap_as_a_prefix_operator() {
    let result = parse(
        r#"
fn optionValue() -> Option[Int] = ^5
fn nestedValue() -> Option[Option[Int]] = ^^5
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

    let wrapped = parse_expr_only("^5");
    assert!(matches!(
        wrapped,
        Expr::Unary {
            op: UnaryOp::OptionWrap,
            expr,
            ..
        } if matches!(expr.as_ref(), Expr::Integer { raw, .. } if raw == "5")
    ));

    let nested = parse_expr_only("^^5");
    assert!(matches!(
        nested,
        Expr::Unary {
            op: UnaryOp::OptionWrap,
            expr,
            ..
        } if matches!(
            expr.as_ref(),
            Expr::Unary {
                op: UnaryOp::OptionWrap,
                ..
            }
        )
    ));
}

#[test]
fn parses_single_statement_match_case_body_without_braces() {
    let result = parse(
        r#"
fn run(flag Bool) -> Unit {
    var total Int = 0
    match flag {
        case true => total += 1
        case false => total += 2
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Block(block) => match &block.statements[1] {
            Stmt::Match(stmt) => match &stmt.cases[0].body {
                MatchCaseBody::Block(body) => match &body.statements[0] {
                    Stmt::Assignment(_) => {}
                    other => panic!("expected assignment statement, got {other:#?}"),
                },
                other => panic!("expected block-wrapped statement arm, got {other:#?}"),
            },
            other => panic!("expected match statement, got {other:#?}"),
        },
        other => panic!("expected block body, got {other:#?}"),
    }
}

#[test]
fn parses_lambda_expression() {
    let result = parse("fn make() -> Unit = values.map((x, y) => x + y)\n");
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_standalone_lambda_body_as_multiline_expression() {
    let result = parse(
        r#"
fn main() -> Unit {
    mapper = (x Int) =>
        x +
            5
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn lambda_indentation_does_not_extend_its_body() {
    for source in [
        r#"
fn calculate() -> Int {
    mapper fn(Int) -> Int = value =>
        value + 1
    next = 2
    mapper(next)
}
"#,
        r#"
fn calculate() -> Int {
    mapper fn(Int) -> Int = value =>
        value + 1
        next = 2
    mapper(next)
}
"#,
    ] {
        let result = parse(source);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let program = result.program.expect("program");
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        let CallableBody::Block(block) = &function.body else {
            panic!("expected block body");
        };
        assert_eq!(block.statements.len(), 3);
        assert!(matches!(
            &block.statements[0],
            Stmt::Binding(binding)
                if matches!(&binding.values[0], Expr::Lambda { body: LambdaBody::Expr(_), .. })
        ));
        assert!(matches!(&block.statements[1], Stmt::Binding(_)));
        assert!(matches!(&block.statements[2], Stmt::Expr(_)));
    }
}

#[test]
fn parses_supported_lambda_parameter_forms() {
    let result = parse(
        r#"
fn main() -> Unit {
    empty = () => 0
    bare = x => x
    bareIgnored = _ => 1
    one = (x) => x
    pair = (x, y) => x + y
    typed = (x Int) => x + 1
    typedPair = (x Int, y Int) => x + y
    ignored = (_) => 1
    ignoredPair = (x, _) => x
    typedIgnored = (_ Int, value Int) => value
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn rejects_destructured_lambda_parameter_forms() {
    let pair = parse(
        r#"
fn main() -> Unit {
    mapper = let (x Int, y Int) => x + y
}
"#,
    );
    assert!(
        pair.diagnostics.iter().any(|diag| {
            diag.code == "invalid_lambda_params"
                && diag
                    .message
                    .contains("lambda parameters cannot use 'let' destructuring")
        }),
        "{:#?}",
        pair.diagnostics
    );

    let shape = parse(
        r#"
fn main() -> Unit {
    mapper = let { name, age } => name
}
"#,
    );
    assert!(
        shape.diagnostics.iter().any(|diag| {
            diag.code == "invalid_lambda_params"
                && diag
                    .message
                    .contains("lambda parameters cannot use 'let' destructuring")
        }),
        "{:#?}",
        shape.diagnostics
    );
}

#[test]
fn rejects_parenthesized_let_destructuring_lambda_param() {
    let result = parse(
        r#"
fn main() -> Unit {
    mapper = (let (x, y)) => x + y
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "invalid_lambda_params"
                && diag
                    .message
                    .contains("lambda parameters cannot use 'let' destructuring")),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_let_destructuring_inside_multi_parameter_lambdas() {
    let result = parse(
        r#"
fn main() -> Unit {
    mapper = (let (x, y), index) => x + y + index
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "invalid_lambda_params"
                && diag
                    .message
                    .contains("lambda parameters cannot use 'let' destructuring")),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_trailing_block_lambda_call_syntax() {
    let result = parse(
        r#"
fn make() -> Unit = values.map { value => value + 5 }
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Expr(Expr::Call {
            args,
            uses_brace_syntax,
            ..
        }) => {
            assert!(uses_brace_syntax);
            assert_eq!(args.len(), 1);
            match &args[0].value {
                Expr::Lambda { params, .. } => {
                    assert_eq!(params.len(), 1);
                    assert_eq!(params[0].name, "value");
                }
                other => panic!("expected trailing block arg, got {other:#?}"),
            }
        }
        other => panic!("expected trailing block call expression, got {other:#?}"),
    }
}

#[test]
fn parses_trailing_block_lambda_with_multiline_body() {
    let result = parse(
        r#"
fn make() -> Unit = values.forEach { value =>
    plusOne = value + 1
    println(plusOne)
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match &function.body {
        CallableBody::Expr(Expr::Call {
            args,
            uses_brace_syntax,
            ..
        }) => {
            assert!(uses_brace_syntax);
            assert_eq!(args.len(), 1);
            match &args[0].value {
                Expr::Lambda {
                    params,
                    body: LambdaBody::Block(block),
                    ..
                } => {
                    assert_eq!(params.len(), 1);
                    assert_eq!(params[0].name, "value");
                    assert_eq!(block.statements.len(), 2);
                }
                other => panic!("expected trailing block arg, got {other:#?}"),
            }
        }
        other => panic!("expected trailing block call expression, got {other:#?}"),
    }
}

#[test]
fn parses_pair_unpacking_inside_block_expression() {
    let result = parse(
        r#"
fn main() -> Unit {
    result = {
        let (left, right) = Pair(1, 2)
        left + right
    }
    println(result)
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_pair_unpacking_inside_trailing_lambda() {
    let result = parse(
        r#"
fn consume(block fn(Int) -> Int) -> Int = block(5)

fn main() -> Unit {
    result = consume { value =>
        let (left, right) = Pair(1, 2)
        value + left + right
    }
    println(result)
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn rejects_comma_separated_declarations() {
    for source in [
        "left, right = 1, 2",
        "public left Int, right Int = 1, 2",
        "fn main() { left, right = 1, 2 }",
        "fn main() { var left Int, right Int = 1, 2 }",
        "fn main() { left, = 1 }",
    ] {
        let result = parse(source);
        assert_eq!(
            result.diagnostics.len(),
            1,
            "{source}: {:#?}",
            result.diagnostics
        );
        assert_eq!(result.diagnostics[0].code, "parallel_binding", "{source}");
    }
}

#[test]
fn rejects_bare_multiple_initializers_for_one_binding() {
    for source in ["pair = 1, 2", "fn main() { var pair = 1, 2 }"] {
        let result = parse(source);
        assert_eq!(
            result.diagnostics.len(),
            1,
            "{source}: {:#?}",
            result.diagnostics
        );
        assert_eq!(
            result.diagnostics[0].code, "multiple_binding_initializers",
            "{source}"
        );
    }
}

#[test]
fn rejects_comma_separated_assignments() {
    for source in [
        "fn main() { left, right := right, left }",
        "fn main() { left, right := Pair(1, 2) }",
        "fn main() { left := 1, 2 }",
        "fn main() { left, right += 1, 2 }",
        "class Pair {\nleft Int\nright Int\nnew() { this.left, this.right = 1, 2 }\n}",
    ] {
        let result = parse(source);
        assert_eq!(
            result.diagnostics.len(),
            1,
            "{source}: {:#?}",
            result.diagnostics
        );
        assert_eq!(
            result.diagnostics[0].code, "parallel_assignment",
            "{source}"
        );
    }
}

#[test]
fn parses_trailing_block_lambda_with_typed_single_param() {
    let result = parse(
        r#"
fn make() -> Unit = values.map { (value Int) => value + 5 }
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_brace_construction_inside_control_flow_header_delimiters() {
    let result = parse(
        r#"
class Box {
    value Int
}

fn positive(box Box) -> Bool = box.value > 0
fn boxes(box Box) -> [Box] = [box]

fn main() -> Unit {
    if positive(Box { value: 1 }) {
        println("if")
    }

    for positive((Box { value: 1 })) {
        break
    }

    for box <- boxes(Box { value: 1 }) {
        println(box.value)
    }

    match boxes(Box { value: 1 })[0] {
        case Some { value as box } => println(box.value)
        case None => {}
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_grouped_trailing_lambda_inside_if_condition() {
    let result = parse(
        r#"
fn check(block fn() -> Bool) -> Bool = block()

fn main() -> Unit {
    if (check { () => true }) {
        println("ok")
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn keeps_trailing_lambda_disabled_at_if_header_depth() {
    let result = parse(
        r#"
fn main() -> Unit {
    if check { () => true }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    let CallableBody::Block(body) = &function.body else {
        panic!("expected block body, got {:#?}", function.body);
    };
    let Stmt::If(if_stmt) = &body.statements[0] else {
        panic!("expected if statement, got {:#?}", body.statements[0]);
    };
    assert!(matches!(
        if_stmt.condition,
        Some(Expr::Identifier { ref name, .. }) if name == "check"
    ));
}

#[test]
fn parses_trailing_block_lambda_head_on_next_line() {
    let result = parse(
        r#"
fn make() -> Unit = values.map {
    value => value + 5
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn rejects_headless_trailing_lambda_block() {
    let result = parse(
        r#"
fn make() -> Unit = runner.zero {
    26
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "invalid_trailing_lambda"
                && diag
                    .message
                    .contains("requires an explicit parameter arrow")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_trailing_block_lambda_with_zero_or_multiple_params() {
    let zero = parse(
        r#"
fn make() -> Unit = values.map { () => 5 }
"#,
    );
    assert!(zero.diagnostics.is_empty(), "{:#?}", zero.diagnostics);

    let multi = parse(
        r#"
fn make() -> Unit = values.map { (left, right) => left + right }
"#,
    );
    assert!(multi.diagnostics.is_empty(), "{:#?}", multi.diagnostics);
}

#[test]
fn parses_trailing_block_lambda_when_parameter_list_starts_on_opening_line() {
    let result = parse(
        r#"
fn make() -> Unit = values.map { (left,
    right) => left + right }
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_qualified_type_paths_in_all_type_positions() {
    let result = parse(
        r#"
fn display(user models.User, users Vector[models.User]) -> models.User | models.Guest = user

fn isUser(value Any) -> Bool = value is models.User
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

    let program = result.program.expect("program");
    let display = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    assert!(matches!(
        display.params[0].ty.as_ref(),
        Some(TypeRef::Named { name, args, .. }) if name == "models.User" && args.is_empty()
    ));
    assert!(matches!(
        display.params[1].ty.as_ref(),
        Some(TypeRef::Named { name, args, .. })
            if name == "Vector"
                && matches!(&args[0], TypeRef::Named { name, .. } if name == "models.User")
    ));
    assert!(matches!(
        display.return_type.as_ref(),
        Some(TypeRef::Union { members, .. })
            if matches!(&members[0], TypeRef::Named { name, .. } if name == "models.User")
                && matches!(&members[1], TypeRef::Named { name, .. } if name == "models.Guest")
    ));

    let is_user = match &program.items[1] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    assert!(matches!(
        &is_user.body,
        CallableBody::Expr(Expr::Is { target, .. })
            if matches!(target, TypeRef::Named { name, .. } if name == "models.User")
    ));
}

#[test]
fn parses_list_type_ref_shorthand() {
    let result = parse(
        r#"
class Store[T] {
    values [T]
    matrix [[T]]
}

fn wrap(input Map[Str, [Int]]) -> [[[Pair[Str, Int]]]] {
    cache Map[Str, [Int]] = input
    return []
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

    let program = result.program.expect("program");
    let store = match &program.items[0] {
        Item::Type(ty) => ty,
        other => panic!("expected type declaration, got {other:#?}"),
    };
    match &store.members[0] {
        TypeMember::Field(field) => match field.ty.as_ref().expect("field type") {
            TypeRef::Named { name, args, .. } => {
                assert_eq!(name, "Vector");
                assert_eq!(args.len(), 1);
                assert!(matches!(&args[0], TypeRef::Named { name, .. } if name == "T"));
            }
            other => panic!("expected Vector[T], got {other:#?}"),
        },
        other => panic!("expected field, got {other:#?}"),
    }
    match &store.members[1] {
        TypeMember::Field(field) => match field.ty.as_ref().expect("field type") {
            TypeRef::Named { name, args, .. } => {
                assert_eq!(name, "Vector");
                assert!(
                    matches!(&args[0], TypeRef::Named { name, args, .. } if name == "Vector" && matches!(&args[0], TypeRef::Named { name, .. } if name == "T"))
                );
            }
            other => panic!("expected nested vector shorthand, got {other:#?}"),
        },
        other => panic!("expected field, got {other:#?}"),
    }

    let function = match &program.items[1] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match function.params[0].ty.as_ref().expect("parameter type") {
        TypeRef::Named { name, args, .. } => {
            assert_eq!(name, "Map");
            assert!(matches!(&args[0], TypeRef::Named { name, .. } if name == "Str"));
            assert!(
                matches!(&args[1], TypeRef::Named { name, args, .. } if name == "Vector" && matches!(&args[0], TypeRef::Named { name, .. } if name == "Int"))
            );
        }
        other => panic!("expected Map[Str, Vector[Int]], got {other:#?}"),
    }
    match function.return_type.as_ref().expect("return type") {
        TypeRef::Named { name, args, .. } => {
            assert_eq!(name, "Vector");
            let level2 = &args[0];
            let level3 = match level2 {
                TypeRef::Named { name, args, .. } => {
                    assert_eq!(name, "Vector");
                    &args[0]
                }
                other => panic!("expected second vector layer, got {other:#?}"),
            };
            match level3 {
                TypeRef::Named { name, args, .. } => {
                    assert_eq!(name, "Vector");
                    match &args[0] {
                        TypeRef::Named { name, args, .. } if name == "Pair" => {
                            assert_eq!(args.len(), 2)
                        }
                        other => {
                            panic!("expected pair payload inside nested vectors, got {other:#?}")
                        }
                    }
                }
                other => panic!("expected third vector layer, got {other:#?}"),
            }
        }
        other => panic!("expected nested vector shorthand return type, got {other:#?}"),
    }
}

#[test]
fn parses_map_type_ref_shorthand() {
    let result = parse(
        r#"
class Store {
    counts [Str: Int]
    nested [Str: [Int: Bool]]
}

fn lookup(values [Str: Int], key Str) -> Option[Int] = values[key]
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

    let program = result.program.expect("program");
    let store = match &program.items[0] {
        Item::Type(ty) => ty,
        other => panic!("expected type declaration, got {other:#?}"),
    };

    match &store.members[0] {
        TypeMember::Field(field) => match field.ty.as_ref().expect("field type") {
            TypeRef::Named { name, args, .. } => {
                assert_eq!(name, "Map");
                assert_eq!(args.len(), 2);
                assert!(matches!(&args[0], TypeRef::Named { name, .. } if name == "Str"));
                assert!(matches!(&args[1], TypeRef::Named { name, .. } if name == "Int"));
            }
            other => panic!("expected Map[Str, Int], got {other:#?}"),
        },
        other => panic!("expected field, got {other:#?}"),
    }

    match &store.members[1] {
        TypeMember::Field(field) => match field.ty.as_ref().expect("field type") {
            TypeRef::Named { name, args, .. } => {
                assert_eq!(name, "Map");
                assert!(matches!(&args[0], TypeRef::Named { name, .. } if name == "Str"));
                assert!(matches!(&args[1], TypeRef::Named { name, args, .. }
                        if name == "Map"
                            && matches!(&args[0], TypeRef::Named { name, .. } if name == "Int")
                            && matches!(&args[1], TypeRef::Named { name, .. } if name == "Bool")));
            }
            other => panic!("expected nested map shorthand, got {other:#?}"),
        },
        other => panic!("expected field, got {other:#?}"),
    }

    let function = match &program.items[1] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    assert!(matches!(
        function.params[0].ty.as_ref(),
        Some(TypeRef::Named { name, args, .. }) if name == "Map" && args.len() == 2
    ));
}

#[test]
fn parses_optional_type_ref_shorthand() {
    let result = parse(
        r#"
fn convert(value Int?, labels [Str?], lookup [Str: Int?]) -> Str? = None
fn nested(value Option[Int?]) -> Option[Int?] = value
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    assert!(matches!(
        function.params[0].ty.as_ref(),
        Some(TypeRef::Named { name, args, .. })
            if name == "Option"
                && matches!(&args[0], TypeRef::Named { name, .. } if name == "Int")
    ));
    assert!(matches!(
        function.params[1].ty.as_ref(),
        Some(TypeRef::Named { name, args, .. })
            if name == "Vector"
                && matches!(&args[0], TypeRef::Named { name, args, .. }
                    if name == "Option"
                        && matches!(&args[0], TypeRef::Named { name, .. } if name == "Str"))
    ));
    assert!(matches!(
        function.params[2].ty.as_ref(),
        Some(TypeRef::Named { name, args, .. })
            if name == "Map"
                && matches!(&args[0], TypeRef::Named { name, .. } if name == "Str")
                && matches!(&args[1], TypeRef::Named { name, args, .. }
                    if name == "Option"
                        && matches!(&args[0], TypeRef::Named { name, .. } if name == "Int"))
    ));
    assert!(matches!(
        function.return_type.as_ref(),
        Some(TypeRef::Named { name, args, .. })
            if name == "Option"
                && matches!(&args[0], TypeRef::Named { name, .. } if name == "Str")
    ));

    let nested = match &program.items[1] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    assert!(matches!(
        nested.params[0].ty.as_ref(),
        Some(TypeRef::Named { name, args, .. })
            if name == "Option"
                && matches!(&args[0], TypeRef::Named { name, args, .. }
                    if name == "Option"
                        && matches!(&args[0], TypeRef::Named { name, .. } if name == "Int"))
    ));
}

#[test]
fn rejects_repeated_optional_type_shorthand() {
    let result = parse(
        r#"
fn invalid(value Int??) -> Unit = {}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "double_optional_type"
                && diagnostic.message.contains("Option[Int?]")),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_wildcard_type_argument() {
    let result = parse(
        r#"
fn inspect(value Type[_]) -> Unit {}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match function.params[0].ty.as_ref().expect("parameter type") {
        TypeRef::Named { name, args, .. } => {
            assert_eq!(name, "Type");
            assert_eq!(args.len(), 1);
            assert!(matches!(&args[0], TypeRef::Wildcard { .. }));
        }
        other => panic!("expected Type[_], got {other:#?}"),
    }
}

#[test]
fn parses_fn_function_type_refs() {
    let result = parse(
        r#"
fn apply(
    f fn(Int) -> Int,
    both fn(Int, Str) -> Bool,
    empty fn() -> Unit,
    nested fn() -> fn(Int) -> Str
) -> Unit {}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match function.params[0].ty.as_ref().expect("first param type") {
        TypeRef::Function { params, ret, .. } => {
            assert_eq!(params.len(), 1);
            assert!(matches!(&params[0], TypeRef::Named { name, .. } if name == "Int"));
            assert!(matches!(ret.as_ref(), TypeRef::Named { name, .. } if name == "Int"));
        }
        other => panic!("expected single-param function type, got {other:#?}"),
    }
    match function.params[1].ty.as_ref().expect("second param type") {
        TypeRef::Function { params, ret, .. } => {
            assert_eq!(params.len(), 2);
            assert!(matches!(&params[0], TypeRef::Named { name, .. } if name == "Int"));
            assert!(matches!(&params[1], TypeRef::Named { name, .. } if name == "Str"));
            assert!(matches!(ret.as_ref(), TypeRef::Named { name, .. } if name == "Bool"));
        }
        other => panic!("expected multi-param function type, got {other:#?}"),
    }
    assert!(matches!(
        function.params[2].ty.as_ref().expect("empty param type"),
        TypeRef::Function { params, ret, .. }
            if params.is_empty()
                && matches!(ret.as_ref(), TypeRef::Named { name, .. } if name == "Unit")
    ));
    assert!(matches!(
        function.params[3].ty.as_ref().expect("nested param type"),
        TypeRef::Function { params, ret, .. }
            if params.is_empty()
                && matches!(ret.as_ref(), TypeRef::Function { params, ret, .. }
                    if params.len() == 1
                        && matches!(&params[0], TypeRef::Named { name, .. } if name == "Int")
                        && matches!(ret.as_ref(), TypeRef::Named { name, .. } if name == "Str"))
    ));
}

#[test]
fn rejects_named_fields_inside_parenthesized_types() {
    let result = parse(
        r#"
fn describe(value (name Str, age Int)) -> Unit {}
"#,
    );
    assert!(
        !result.diagnostics.is_empty(),
        "expected a diagnostic for a parenthesized field list"
    );
}

#[test]
fn rejects_bare_function_type_refs() {
    let result = parse(
        r#"
fn apply(f Int => Int) -> Unit {}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "invalid_function_type" && diag.message.contains("fn(T) -> U")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_parenthesized_function_type_refs() {
    let result = parse(
        r#"
fn apply(f (Int) => Int) -> Unit {}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "parenthesized_function_type" && diag.message.contains("fn(...) -> T")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_space_between_fn_and_parameter_types() {
    let result = parse(
        r#"
fn apply(f fn (Int) -> Int, empty fn () -> Unit) -> Unit {}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);

    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function declaration");
    };
    assert!(matches!(
        function.params[0].ty.as_ref().expect("spaced function type"),
        TypeRef::Function { params, ret, .. }
            if params.len() == 1
                && matches!(&params[0], TypeRef::Named { name, .. } if name == "Int")
                && matches!(ret.as_ref(), TypeRef::Named { name, .. } if name == "Int")
    ));
    assert!(matches!(
        function.params[1].ty.as_ref().expect("spaced empty function type"),
        TypeRef::Function { params, ret, .. }
            if params.is_empty()
                && matches!(ret.as_ref(), TypeRef::Named { name, .. } if name == "Unit")
    ));
}

#[test]
fn rejects_fat_arrow_in_fn_function_type() {
    let result = parse(
        r#"
fn apply(f fn(Int) => Int) -> Unit {}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "invalid_function_type"
                && diag
                    .message
                    .contains("function types use '->' before the return type")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_single_param_typed_lambda_without_parens() {
    let result = parse(
        r#"
fn main() -> Unit {
    value = item Int => item + 1
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "invalid_lambda_params"
                && diag
                    .message
                    .contains("typed single-parameter lambdas must use parentheses")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_mixed_typed_and_untyped_lambda_params() {
    let result = parse(
        r#"
fn main() -> Unit {
    value = (left Int, right) => left + right
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "invalid_lambda_params"
                && diag
                    .message
                    .contains("lambda parameters must be either all typed or all untyped")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_mixed_typed_and_untyped_ignored_lambda_params() {
    let result = parse(
        r#"
fn main() -> Unit {
    value = (left Int, _) => left
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "invalid_lambda_params"
                && diag
                    .message
                    .contains("lambda parameters must be either all typed or all untyped")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_newline_continuation_after_operator_or_postfix_dot() {
    let result = parse(
        r#"
fn main() -> Unit {
    sum Int = 1 +
        2
    size Int = "haha".
        size()
    leadingSize Int = "haha"
        .size()
    user = { name: "Ada", age: 41 }
    updated = {
        ...user
        age: 42
    }
    named = { name: "Ada" }
    located = { location: "Tampa" }
    merged = {
        ...named
        ...located
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_newline_continuation_after_type_test_keywords_in_conditions() {
    let result = parse(
        r#"
fn classify(value Any) -> Int {
    direct Bool = value is
        Str
    negative Bool = value is not
        Int

    if value is
        Str {
        return 1
    }
    if value is
        not
        Int {
        return 2
    }
    3
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(body) = &function.body else {
        panic!("expected block body");
    };

    assert!(matches!(&body.statements[2], Stmt::If(_)));
    assert!(matches!(&body.statements[3], Stmt::If(_)));
}

#[test]
fn anonymous_shape_type_tests_do_not_consume_condition_bodies() {
    let result = parse(
        r#"
fn classify(value Any) -> Int {
    if value is { x Int } {
        return 1
    }
    if value is not { x Int, nested { name Str } } {
        return 2
    }
    if value is Str | { x Int } {
        return 3
    }
    4
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(body) = &function.body else {
        panic!("expected block body");
    };

    assert!(matches!(&body.statements[0], Stmt::If(_)));
    assert!(matches!(&body.statements[1], Stmt::If(_)));
    assert!(matches!(&body.statements[2], Stmt::If(_)));
}

#[test]
fn parses_newline_continuation_after_assignment_and_extraction_operators() {
    let result = parse(
        r#"
fn run(maybe Int?, values [Int], pairs [Pair[Int, Int]]) -> Unit {
    var total = 0
    total :=
        10
    total +=
        5
    total -=
        3
    total *=
        2
    total /=
        4
    total %=
        4

    let item <-
        maybe
    else return

    let {
        grouped <-
            maybe
    }
    else return

    if let selected <-
        maybe && selected > 0 {
        println(selected)
    }

    for value <-
        values {
        total += value
    }

    for (left, right) <-
        pairs {
        total += left + right
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_newline_after_yield_without_extending_body() {
    for header in ["item <- [1, 2]", "(item, _) <- [Pair(1, 2)]"] {
        for expression in [
            "item * 2",
            "{ value: item }.value",
            "{ next = item + 1\nnext * 2 }",
        ] {
            let source = format!(
                "fn run() {{\n    values = for {header} yield\n        # body starts after layout\n        {expression}\n        after = 3\n}}"
            );
            let result = parse(&source);
            assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
            let program = result.program.unwrap();
            let Item::Function(function) = &program.items[0] else {
                panic!("expected function");
            };
            let CallableBody::Block(body) = &function.body else {
                panic!("expected block body");
            };
            assert_eq!(body.statements.len(), 2);
            let Stmt::Binding(binding) = &body.statements[0] else {
                panic!("expected values binding");
            };
            let Expr::ForYield { yield_body, .. } = &binding.values[0] else {
                panic!("expected comprehension");
            };
            // The one-line form always wraps its expression in a single yield.
            assert!(matches!(yield_body.statements.as_slice(), [Stmt::Yield(_)]));
            assert!(matches!(
                &body.statements[1],
                Stmt::Binding(binding) if binding.bindings[0].name == "after"
            ));
        }
    }
}

#[test]
fn parses_newline_after_expression_else() {
    for fallback in ["2", "{ 2 }", "if other { 2 } else\n3"] {
        let source = format!(
            "fn pick(flag Bool, other Bool) -> Int = if flag {{ 1 }} else\n    # body starts after layout\n    {fallback}\n"
        );
        let result = parse(&source);
        assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
        let program = result.program.unwrap();
        assert!(matches!(
            &program.items[0],
            Item::Function(FunctionDecl {
                body: CallableBody::Expr(Expr::If { .. }),
                ..
            })
        ));
    }
}

#[test]
fn parses_newline_after_statement_and_let_else_without_extending_body() {
    let result = parse(
        r#"
fn run(flag Bool, maybe Int?, candidate Any) {
    if flag { println("then") } else
        if flag { println("other") } else
            println("else")
            after = 1
    let Some { value } = maybe else
        return
        following = 2
    let { count Int, label Str } = candidate else
        { count: 0, label: "missing" }
        last = 3
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.unwrap();
    let Item::Function(function) = &program.items[0] else {
        panic!("expected function");
    };
    let CallableBody::Block(body) = &function.body else {
        panic!("expected block body");
    };
    assert_eq!(body.statements.len(), 6);
    let Stmt::If(condition) = &body.statements[0] else {
        panic!("expected statement if");
    };
    assert!(matches!(&condition.else_branch, Some(ElseBranch::If(_))));
    let Stmt::LetElse(binding) = &body.statements[2] else {
        panic!("expected let else");
    };
    assert!(matches!(
        binding.else_block.statements.as_slice(),
        [Stmt::Return(ReturnStmt { value: None, .. })]
    ));
    let Stmt::LetElse(binding) = &body.statements[4] else {
        panic!("expected let else with construction fallback");
    };
    assert!(matches!(
        binding.else_block.statements.as_slice(),
        [Stmt::Expr(ExprStmt {
            expr: Expr::RecordLiteral { .. },
            ..
        })]
    ));
}

#[test]
fn rejects_newline_continuation_before_non_postfix_operators() {
    let leading_operator = parse(
        r#"
fn main() -> Unit {
    sum Int = 1
        + 2
}
"#,
    );
    assert!(
        leading_operator
            .diagnostics
            .iter()
            .any(|diag| diag.code == "expected_expression"),
        "{:#?}",
        leading_operator.diagnostics
    );

    let leading_with = parse(
        r#"
fn main() -> Unit {
    user = { age: 41 }
    updated = user
        with Printable
}
"#,
    );
    assert!(
        leading_with
            .diagnostics
            .iter()
            .any(|diag| diag.code == "expected_expression"),
        "{:#?}",
        leading_with.diagnostics
    );
}

#[test]
fn parses_string_interpolation_as_binary_concat() {
    let result = parse(
        r#"
fn run(name Str, count Int) -> Str {
    return "hello $name ${count + 1} \$done"
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => match &block.statements[0] {
                Stmt::Return(ret) => {
                    assert!(matches!(ret.value, Some(Expr::Binary { .. })));
                }
                other => panic!("expected return statement, got {other:#?}"),
            },
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn simple_string_interpolation_uses_identifier_rules() {
    fn collect_identifiers(expr: &Expr, out: &mut Vec<String>) {
        match expr {
            Expr::Identifier { name, .. } => out.push(name.clone()),
            Expr::Binary { left, right, .. } => {
                collect_identifiers(left, out);
                collect_identifiers(right, out);
            }
            _ => {}
        }
    }

    let expr = parse_expr_only(r#""$user_name $_name $name2 ${user_name} \$user_name""#);
    let mut identifiers = Vec::new();
    collect_identifiers(&expr, &mut identifiers);

    assert_eq!(
        identifiers,
        vec![
            "user_name".to_string(),
            "_name".to_string(),
            "name2".to_string(),
            "user_name".to_string(),
        ]
    );
}

#[test]
fn parses_multiline_string_interpolation_as_binary_concat() {
    let result = parse(
        r#"
fn run(name Str) -> Str {
    return """
hello
$name
\n
"""
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => match &block.statements[0] {
                Stmt::Return(ret) => {
                    assert!(matches!(ret.value, Some(Expr::Binary { .. })));
                }
                other => panic!("expected return statement, got {other:#?}"),
            },
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn keeps_raw_strings_as_literals() {
    let result = parse(
        r#"
fn run() -> Unit {
    rawSingle = raw"$name\n"
    rawMulti = raw"""
$name
\n
"""
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    match &program.items[0] {
        Item::Function(function) => match &function.body {
            CallableBody::Block(block) => {
                assert!(matches!(
                    &block.statements[0],
                    Stmt::Binding(binding)
                        if matches!(&binding.values[0], Expr::String { raw, .. } if raw.starts_with("raw\""))
                ));
                assert!(matches!(
                    &block.statements[1],
                    Stmt::Binding(binding)
                        if matches!(&binding.values[0], Expr::String { raw, .. } if raw.starts_with("raw\"\"\""))
                ));
            }
            other => panic!("expected block body, got {other:#?}"),
        },
        other => panic!("expected function, got {other:#?}"),
    }
}

#[test]
fn parses_advanced_generic_bound_clauses() {
    let result = parse(
        r#"
interface Callable {
    fn call() -> Unit
}

fn something[
    LocalT with Callable,
    LocalR
    when GlobalT with Callable,
         LocalR = GlobalR
](t LocalT, r LocalR) -> GlobalT = t.call()
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[1] else {
        panic!("expected generic function");
    };
    assert_eq!(function.type_params.len(), 2);
    assert_eq!(function.type_params[0].bounds.len(), 1);
    assert_eq!(function.type_conditions.len(), 2);
    assert!(matches!(
        function.type_conditions[0],
        GenericCondition::Bound { .. }
    ));
    assert!(matches!(
        function.type_conditions[1],
        GenericCondition::Equal { .. }
    ));
}

#[test]
fn rejects_repeated_when_in_generic_clause() {
    let result = parse("merge[T when T with Any, when T = T](value T) T = value");
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "duplicate_when_clause"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_single_runtime_type_test() {
    let expr = parse_expr_only("value is Str");
    assert!(matches!(expr, Expr::Is { .. }));
}

#[test]
fn parses_negative_runtime_type_test_as_negated_is() {
    let expr = parse_expr_only("value is not Str");
    assert!(matches!(
        expr,
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
            ..
        } if matches!(expr.as_ref(), Expr::Is { .. })
    ));
}

#[test]
fn keeps_not_contextual_to_runtime_type_tests() {
    let expr = parse_expr_only("not");
    assert!(matches!(
        expr,
        Expr::Identifier { name, .. } if name == "not"
    ));
}

#[test]
fn rejects_value_expression_after_is_not() {
    let result = parse("fn main(value Any) -> Bool = value is not 5\n");
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("expected type name")),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_chained_runtime_type_tests() {
    let result = parse("fn test(value Any) -> Bool = value is Str is Any");
    assert!(
        result.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == "non_associative_type_test"
                && diagnostic.message.contains("'is' is non-associative")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_chained_comparison_operators() {
    for expression in ["a < b < c", "a <= b > c", "a >= b <= c"] {
        let result = parse(&format!(
            "fn test(a Int, b Int, c Int) -> Bool = {expression}"
        ));
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "non_associative_comparison"
                    && diagnostic.message.contains("non-associative")
            }),
            "{expression}: {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn rejects_chained_equality_operators() {
    for expression in ["a == b == c", "a != b == c"] {
        let result = parse(&format!(
            "fn test(a Any, b Any, c Any) -> Bool = {expression}"
        ));
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "non_associative_equality"
                    && diagnostic.message.contains("non-associative")
            }),
            "{expression}: {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn allows_separate_or_explicitly_grouped_comparisons() {
    for source in [
        "fn ordered(a Int, b Int, c Int) -> Bool = a < b && b < c",
        "fn grouped(a Bool, b Bool, c Bool) -> Bool = (a == b) == c",
        "fn nested(a Bool, b Bool, c Bool) -> Bool = a == (b == c)",
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.is_empty(),
            "{source}: {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn parses_repo_sources_except_skipped_and_failures() {
    let root = workspace_root();
    let mut files = Vec::new();
    collect_lum_files(&root.join("stdlib"), &mut files);
    collect_lum_files(&root.join("examples"), &mut files);
    files.sort();

    let mut failures = Vec::new();
    for path in files {
        let text = fs::read_to_string(&path).expect("source text");
        if text
            .lines()
            .next()
            .is_some_and(|line| line.trim() == "# SKIP")
        {
            continue;
        }
        let file = SourceFile::new(path.display().to_string(), text);
        let lexed = lex(&file);
        if !lexed.diagnostics.is_empty() {
            failures.push(format!(
                "lex {}: {:#?}",
                path.strip_prefix(&root).unwrap_or(&path).display(),
                lexed.diagnostics
            ));
            continue;
        }
        let parsed = parse_program(&lexed.tokens);
        if !parsed.diagnostics.is_empty() {
            failures.push(format!(
                "parse {}: {:#?}",
                path.strip_prefix(&root).unwrap_or(&path).display(),
                parsed.diagnostics
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "repo parse failures:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn parses_union_aliases_and_inline_union_types() {
    let result = parse(
        r#"
class Cat {}
class Dog {}
class Bird {}

type Pet = Cat | Dog

fn widen(value Pet) -> Bird | Dog | Cat = value
fn inline(value Cat | Bird) -> Cat | Bird = value
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::TypeAlias(alias) = &program.items[3] else {
        panic!("expected type alias");
    };
    assert_eq!(alias.name, "Pet");
    assert!(matches!(
        &alias.target,
        TypeRef::Union { members, .. } if members.len() == 2
    ));
    let Item::Function(widen) = &program.items[4] else {
        panic!("expected function");
    };
    assert!(matches!(
        &widen.return_type,
        Some(TypeRef::Union { members, .. }) if members.len() == 3
    ));
}

#[test]
fn keeps_type_contextual_in_data_field_positions() {
    let result = parse(
        r#"
shape Entry {
    type Str
}

fn read(entry Entry) -> Str {
    copied Entry = Entry { type: entry.type }
    let { type as kind } = copied
    match copied {
        case Entry { type as matched } => kind + matched
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_declared_union_variants_and_preserves_their_kinds() {
    let result = parse(
        r#"
type Outcome =
    class Success { value Str }
    | shape Failure { message Str }
    | object Cancelled {}

ext Outcome {
    fn result() -> Str = "ok"
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Type(outcome) = &program.items[0] else {
        panic!("expected declared union type");
    };
    assert_eq!(outcome.kind, TypeKind::Enum);
    let kinds = outcome
        .members
        .iter()
        .filter_map(|member| match member {
            TypeMember::Case(case) => Some(case.kind),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        vec![TypeKind::Class, TypeKind::Record, TypeKind::Object]
    );
    assert!(matches!(&program.items[1], Item::Extension(_)));
}

#[test]
fn parses_methods_and_getters_on_declared_union_alternatives() {
    let result = parse(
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

        fn fits(limit Int) -> Bool = this.diameter <= limit
    }
    | object Empty {
        fn label -> Str = "nothing"
    }
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Type(shape) = &program.items[0] else {
        panic!("expected declared union type");
    };
    let cases = shape
        .members
        .iter()
        .filter_map(|member| match member {
            TypeMember::Case(case) => Some(case),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(cases.len(), 3);
    assert_eq!(cases[0].fields.len(), 2);
    assert_eq!(cases[0].methods.len(), 1);
    assert!(cases[0].methods[0].getter);
    assert_eq!(cases[0].methods[0].name, "area");
    assert_eq!(cases[1].fields.len(), 1);
    let names = cases[1]
        .methods
        .iter()
        .map(|method| (method.name.as_str(), method.getter))
        .collect::<Vec<_>>();
    assert_eq!(names, vec![("radius", true), ("fits", false)]);
    assert!(cases[2].fields.is_empty());
    assert_eq!(cases[2].methods.len(), 1);
    assert!(!cases[2].methods[0].getter);
}

#[test]
fn parses_shared_interface_bounds_on_declared_unions() {
    let result = parse(
        r#"
type Maybe[T] with Iterable[T] =
    class Present { value T }
    | object Missing {}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Type(maybe) = &program.items[0] else {
        panic!("expected declared union type");
    };
    assert!(matches!(
        maybe.with_bounds.as_slice(),
        [TypeRef::Named { name, args, .. }]
            if name == "Iterable"
                && matches!(args.as_slice(), [TypeRef::Named { name, .. }] if name == "T")
    ));
}

#[test]
fn rejects_invalid_declared_union_variant_bodies() {
    let object_field = parse(
        r#"
type Outcome =
    object Cancelled { reason Str }
    | object Pending {}
"#,
    );
    assert!(
        object_field
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "object_union_variant_fields"),
        "{:#?}",
        object_field.diagnostics
    );

    let constructor = parse(
        r#"
type Outcome =
    class Success {
        value Str
        new(text Str) {
            this.value = text
        }
    }
    | object Cancelled {}
"#,
    );
    assert!(
        constructor
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "union_variant_constructor"),
        "{:#?}",
        constructor.diagnostics
    );
    assert!(
        !constructor
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "unexpected_top_level_statement"),
        "{:#?}",
        constructor.diagnostics
    );

    let single = parse("type Outcome = class Success { value Str }");
    assert!(
        single
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "union_variant_count"),
        "{:#?}",
        single.diagnostics
    );
}

#[test]
fn parses_general_transparent_type_aliases() {
    let result = parse(
        r#"
type UserId = Int
type Handler = fn(UserId) -> Str
type Users = [Str]
type Scores = [Str: Int]
type Pet = Cat | Dog
type Companion = Pet
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    assert!(matches!(
        &program.items[0],
        Item::TypeAlias(TypeAliasDecl {
            target: TypeRef::Named { name, .. },
            ..
        }) if name == "Int"
    ));
    assert!(matches!(
        &program.items[1],
        Item::TypeAlias(TypeAliasDecl {
            target: TypeRef::Function { .. },
            ..
        })
    ));
    assert!(matches!(
        &program.items[2],
        Item::TypeAlias(TypeAliasDecl {
            target: TypeRef::Named { name, args, .. },
            ..
        }) if name == "Vector" && args.len() == 1
    ));
    assert!(matches!(
        &program.items[3],
        Item::TypeAlias(TypeAliasDecl {
            target: TypeRef::Named { name, args, .. },
            ..
        }) if name == "Map" && args.len() == 2
    ));
    assert!(matches!(
        &program.items[4],
        Item::TypeAlias(TypeAliasDecl {
            target: TypeRef::Union { members, .. },
            ..
        }) if members.len() == 2
    ));
    assert!(matches!(
        &program.items[5],
        Item::TypeAlias(TypeAliasDecl {
            target: TypeRef::Named { name, .. },
            ..
        }) if name == "Pet"
    ));
}

#[test]
fn parses_generic_transparent_type_aliases() {
    let result = parse(
        "type AppResult[T] = Result[T, Str]\ntype Lookup[K with Hashed[K], V] = Map[K, V]\ntype Transform[A, B] = fn(A) -> B\n",
    );
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    let program = result.program.unwrap();
    let Item::TypeAlias(alias) = &program.items[1] else {
        panic!("expected alias")
    };
    assert_eq!(alias.type_params.len(), 2);
    assert_eq!(alias.type_params[0].bounds.len(), 1);
    assert!(
        matches!(&alias.target, TypeRef::Named { name, args, .. } if name == "Map" && args.len() == 2)
    );
}

#[test]
fn parses_anonymous_shape_types_in_inline_positions() {
    let result = parse(
        r#"
fn project(value { position Str, start Int }) -> { position Str } =
    { position: value.position }
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(project) = &program.items[0] else {
        panic!("expected project function");
    };
    assert!(matches!(
        project.params[0].ty,
        Some(TypeRef::Record { ref fields, .. }) if fields.len() == 2
    ));
    assert!(matches!(
        project.return_type,
        Some(TypeRef::Record { ref fields, .. }) if fields.len() == 1
    ));
}

#[test]
fn rejects_anonymous_shape_type_alias() {
    let result = parse("type Profile = { name Str, age Int }");
    assert!(
        result.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == "anonymous_shape_alias"
                && diagnostic
                    .helps
                    .iter()
                    .any(|help| help.contains("shape Profile"))
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_shape_prefix_on_anonymous_shape_types() {
    for source in [
        "value shape { x Str } = { x: \"hello\" }",
        "fn value() -> shape { x Str } = { x: \"hello\" }",
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "anonymous_shape_type_prefix"
                    && diagnostic.message.contains("write '{ ... }'")
            }),
            "expected shape-type-prefix diagnostic for {source:?}, got {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn rejects_type_equals_forms_for_named_declaration_kinds() {
    for (source, keyword, name) in [
        ("type A = class { value Int }", "class", "A"),
        ("type B = interface { fn value() -> Int }", "interface", "B"),
        ("type C = shape { value Int }", "shape", "C"),
        ("type D = object { value Int = 5 }", "object", "D"),
        ("type E = annotation { value Str }", "annotation", "E"),
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.iter().any(|diagnostic| {
                diagnostic.code == "type_alias_declaration"
                    && diagnostic
                        .message
                        .contains(&format!("type {name} = {keyword}"))
                    && diagnostic
                        .helps
                        .iter()
                        .any(|help| help.contains(&format!("{keyword} {name}")))
            }),
            "expected removed declaration diagnostic for {source:?}, got {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn parses_vector_slice_syntax_as_slice_calls() {
    for (source, expected_arg_count) in [
        ("values[:]", 0),
        ("values[2:]", 1),
        ("values[:5]", 2),
        ("values[2:5]", 2),
    ] {
        let expr = parse_expr_only(source);
        let Expr::Call { callee, args, .. } = expr else {
            panic!("expected slice call for {source}");
        };
        assert_eq!(args.len(), expected_arg_count, "{source}");
        assert!(
            matches!(
                callee.as_ref(),
                Expr::Member { name, .. } if name == "slice"
            ),
            "{source}"
        );
    }
}

#[test]
fn parses_multiple_explicit_generic_call_arguments() {
    let expr = parse_expr_only("Map[Str, Int]()");
    let Expr::Call { callee, args, .. } = expr else {
        panic!("expected generic constructor call");
    };
    assert!(args.is_empty());
    assert!(matches!(
        callee.as_ref(),
        Expr::Index {
            receiver,
            index,
            explicit_type_args: Some(type_args),
            ..
        }
            if matches!(receiver.as_ref(), Expr::Identifier { name, .. } if name == "Map")
                && matches!(index.as_ref(), Expr::ExprList { items, .. } if items.len() == 2)
                && type_args.len() == 2
    ));
}

#[test]
fn parses_complete_types_as_explicit_generic_call_arguments() {
    let optional = parse_expr_only("keepValue[Int?](^5)");
    let Expr::Call { callee, .. } = optional else {
        panic!("expected optional generic call");
    };
    assert!(matches!(
        callee.as_ref(),
        Expr::Index {
            explicit_type_args: Some(type_args),
            ..
        } if matches!(type_args.as_slice(), [
            TypeRef::Named { name, args, .. }
        ] if name == "Option"
            && matches!(args.as_slice(), [TypeRef::Named { name, .. }] if name == "Int"))
    ));

    let function = parse_expr_only("keepValue[fn(Int) -> Int]((value Int) => value)");
    let Expr::Call { callee, .. } = function else {
        panic!("expected function-type generic call");
    };
    assert!(matches!(
        callee.as_ref(),
        Expr::Index {
            explicit_type_args: Some(type_args),
            ..
        } if matches!(type_args.as_slice(), [TypeRef::Function { params, ret, .. }]
            if matches!(params.as_slice(), [TypeRef::Named { name, .. }] if name == "Int")
                && matches!(ret.as_ref(), TypeRef::Named { name, .. } if name == "Int"))
    ));

    for (source, expected) in [
        ("keepValue[Pair[Int, Str]](pair)", "pair"),
        ("keepValue[{ value Int }](record)", "record"),
        ("keepValue[Int | Str](value)", "union"),
        ("keepValue[[Str: Int]](lookup)", "map"),
    ] {
        let Expr::Call { callee, .. } = parse_expr_only(source) else {
            panic!("expected generic call for {source}");
        };
        let Expr::Index {
            explicit_type_args: Some(type_args),
            ..
        } = callee.as_ref()
        else {
            panic!("expected parsed type arguments for {source}");
        };
        let matches_expected = match (expected, type_args.as_slice()) {
            ("pair", [TypeRef::Named { name, args, .. }]) => name == "Pair" && args.len() == 2,
            ("record", [TypeRef::Record { fields, .. }]) => fields.len() == 1,
            ("union", [TypeRef::Union { members, .. }]) => members.len() == 2,
            ("map", [TypeRef::Named { name, args, .. }]) => name == "Map" && args.len() == 2,
            _ => false,
        };
        assert!(matches_expected, "unexpected type arguments for {source}");
    }
}

#[test]
fn keeps_indexed_callable_invocation_as_value_indexing() {
    let expr = parse_expr_only("handlers[0]()");
    let Expr::Call { callee, .. } = expr else {
        panic!("expected indexed callable invocation");
    };
    assert!(matches!(
        callee.as_ref(),
        Expr::Index {
            index,
            explicit_type_args: None,
            ..
        } if matches!(index.as_ref(), Expr::Integer { raw, .. } if raw == "0")
    ));
}

#[test]
fn parses_getter_declarations_with_get_keyword() {
    let result = parse(
        r#"
interface Sized {
    size -> Int
}

class Box {
    values [Int]

    size -> Int = this.values.size()
    items -> [Int] = this.values
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Type(interface) = &program.items[0] else {
        panic!("expected interface");
    };
    let TypeMember::Method(interface_getter) = &interface.members[0] else {
        panic!("expected interface getter");
    };
    assert!(interface_getter.getter);
    assert!(interface_getter.params.is_empty());

    let Item::Type(class) = &program.items[1] else {
        panic!("expected class");
    };
    let getters = class
        .members
        .iter()
        .filter_map(|member| match member {
            TypeMember::Method(method) => Some(method),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(getters.len(), 2);
    assert!(getters.iter().all(|method| method.getter));
    assert!(matches!(
        getters[1].return_type,
        Some(TypeRef::Named { ref name, ref args, .. }) if name == "Vector" && args.len() == 1
    ));
}

#[test]
fn treats_get_as_an_identifier_outside_member_declaration_starts() {
    let result = parse(
        r#"
class Box {
    fn get() -> Int = 1
}

fn identity(get Int) -> Int = get

fn main() -> Unit {
    get = Box()
    value = get.get()
    positional = identity(5)
    named = identity(get: 6)
    match Some(value) {
        case Some { value as get } => println(get)
        case None => {}
    }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn getters_accept_collection_function_and_anonymous_shape_return_types() {
    let result = parse(
        r#"
interface Accessors {
    counts -> [Str: Int]
    rows -> [[Int]]
    optionalValues -> [Int?]
    callbacks -> [fn(Int) -> Int]
    position -> { x Int, y Int }
}

class Values {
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
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");

    for item in &program.items {
        let Item::Type(decl) = item else {
            continue;
        };
        let getters = decl
            .members
            .iter()
            .filter_map(|member| match member {
                TypeMember::Method(method) => Some(method),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(getters.len(), 5);
        assert!(getters.iter().all(|getter| getter.getter));
        assert!(getters.iter().all(|getter| getter.type_params.is_empty()));

        assert!(matches!(
            getters[0].return_type,
            Some(TypeRef::Named { ref name, ref args, .. })
                if name == "Map" && args.len() == 2
        ));
        assert!(matches!(
            getters[1].return_type,
            Some(TypeRef::Named { ref name, ref args, .. })
                if name == "Vector"
                    && matches!(args.as_slice(), [TypeRef::Named { name, args, .. }]
                        if name == "Vector" && args.len() == 1)
        ));
        assert!(matches!(
            getters[2].return_type,
            Some(TypeRef::Named { ref name, ref args, .. })
                if name == "Vector"
                    && matches!(args.as_slice(), [TypeRef::Named { name, args, .. }]
                        if name == "Option" && args.len() == 1)
        ));
        assert!(matches!(
            getters[3].return_type,
            Some(TypeRef::Named { ref name, ref args, .. })
                if name == "Vector"
                    && matches!(args.as_slice(), [TypeRef::Function { .. }])
        ));
        assert!(matches!(
            getters[4].return_type,
            Some(TypeRef::Record { ref fields, .. }) if fields.len() == 2
        ));
    }
}

#[test]
fn anonymous_shape_signatures_end_before_following_interface_members() {
    for (callable, getter) in [
        ("position -> { x Int, y Int }", true),
        ("fn position() -> { x Int, y Int }", false),
    ] {
        for (following, description, expected_error) in [
            ("label -> Str", "getter", None),
            ("fn label() -> Str", "method", None),
            (
                "shape Metadata { value Str }",
                "nested declaration",
                Some("interface_nested_declaration"),
            ),
        ] {
            let result = parse(&format!(
                r#"
interface Positioned {{
    {callable}
    {following}
}}
"#,
            ));
            assert_eq!(
                result
                    .diagnostics
                    .iter()
                    .map(|diagnostic| diagnostic.code)
                    .collect::<Vec<_>>(),
                expected_error.into_iter().collect::<Vec<_>>(),
                "{callable} followed by {description}: {:#?}",
                result.diagnostics
            );
            let program = result.program.expect("program");
            let declaration = program
                .items
                .iter()
                .find_map(|item| match item {
                    Item::Type(declaration) if declaration.name == "Positioned" => {
                        Some(declaration)
                    }
                    _ => None,
                })
                .expect("Positioned interface");
            let TypeMember::Method(position) = &declaration.members[0] else {
                panic!("expected position callable");
            };
            assert_eq!(position.getter, getter, "{callable}");
            assert!(matches!(
                position.return_type,
                Some(TypeRef::Record { ref fields, .. }) if fields.len() == 2
            ));
            assert!(position.body.is_none(), "{callable}");
        }
    }

    let result = parse(
        r#"
interface Defaults {
    fn noop() {}
    label -> Str
}
"#,
    );
    assert_eq!(result.diagnostics.len(), 1, "{:#?}", result.diagnostics);
    assert_eq!(result.diagnostics[0].code, "interface_member_body");
    let program = result.program.expect("program");
    let Item::Type(declaration) = &program.items[0] else {
        panic!("expected Defaults interface");
    };
    let TypeMember::Method(noop) = &declaration.members[0] else {
        panic!("expected noop method");
    };
    assert!(noop.return_type.is_none());
    assert!(noop.body.is_some());
}

#[test]
fn distinguishes_methods_from_getters_by_keyword() {
    let result = parse(
        r#"
interface Positioned {
    coordinates -> Pair[Int, Int]
}

class Accessors {
    fn coordinates() -> Pair[Int, Int] = Pair(1, 2)
    coordinateValue -> Pair[Int, Int] = Pair(1, 2)
    fn values() -> [Int] = [1]
    valueList -> [Int] = [1]
    fn callback() -> fn() -> Int = () => 41
    callbackValue -> fn() -> Int = () => 42
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");

    let Item::Type(interface) = &program.items[0] else {
        panic!("expected interface");
    };
    let TypeMember::Method(interface_getter) = &interface.members[0] else {
        panic!("expected interface getter");
    };
    assert!(interface_getter.getter);
    assert!(matches!(
        interface_getter.return_type,
        Some(TypeRef::Named { ref name, ref args, .. }) if name == "Pair" && args.len() == 2
    ));

    let Item::Type(class) = &program.items[1] else {
        panic!("expected class");
    };
    let methods = class
        .members
        .iter()
        .filter_map(|member| match member {
            TypeMember::Method(method) => Some(method),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(methods.len(), 6);
    assert!(!methods[0].getter);
    assert!(methods[1].getter);
    assert!(!methods[2].getter);
    assert!(methods[3].getter);
    assert!(!methods[4].getter);
    assert!(methods[5].getter);
}

#[test]
fn allows_whitespace_before_function_and_method_parameter_lists() {
    let result = parse(
        r#"
fn calculate (input Int) -> Int = input
fn identity[T] (input T) -> T = input

class Calculator {
    fn calculate (input Int) -> Int = input
    fn convert[T] () -> T = panic("missing")
}

fn main() -> Unit {
    fn local (input Int) -> Int = input
    calculator = Calculator()
    println(calculate(1), identity[Int](2), calculator.calculate(3), local(4))
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn rejects_generic_getters_and_getters_without_return_types() {
    let result = parse(
        r#"
class Invalid {
    generic[T] -> T = panic("no")
}
"#,
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "generic_getter"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn rejects_retired_get_keyword_and_mutable_getters() {
    let result = parse(
        r#"
class Legacy {
    value Int
    get doubled -> Int = value * 2
    var tripled -> Int = value * 3
}
"#,
    );
    let retired = result
        .diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "retired_get_keyword")
        .expect("retired get keyword is reported");
    assert_eq!(
        retired.message,
        "the get keyword was retired; a getter is `doubled -> Type`, written without a keyword"
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "mutable_getter"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn get_is_an_ordinary_identifier() {
    let result = parse(
        r#"
class Cache {
    get Int = 1
    fn fetch(key Str) -> Int = get
}
fn main {
    get = Cache().fetch("a")
    println(get, ["a": 1].get("a"))
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn generic_clauses_accept_horizontal_whitespace_before_the_bracket() {
    let result = parse(
        r#"
fn id [T](value T) -> T = value

class Box [L, R] {
    left L
    values [Int] = []

    fn pick [U](value U) -> U = value
    same [when L = R] -> L = left
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(id) = &program.items[0] else {
        panic!("expected function");
    };
    assert_eq!(id.type_params.len(), 1);
    let Item::Type(class) = &program.items[1] else {
        panic!("expected class");
    };
    assert_eq!(class.type_params.len(), 2);
    let TypeMember::Field(values) = &class.members[1] else {
        panic!(
            "expected a field for the spaced bracket type, got {:#?}",
            class.members[1]
        );
    };
    assert!(matches!(&values.ty, Some(TypeRef::Named { name, .. }) if name == "Vector"));
    let TypeMember::Method(pick) = &class.members[2] else {
        panic!("expected method");
    };
    assert_eq!(pick.type_params.len(), 1);
    assert!(!pick.getter);
    let TypeMember::Method(same) = &class.members[3] else {
        panic!("expected getter");
    };
    assert!(same.getter);
    assert_eq!(same.type_conditions.len(), 1);
}

#[test]
fn parses_zero_parameter_declarations_without_parens() {
    let result = parse(
        r#"
fn status -> Str = "ok"
fn names -> [Str] = []
fn empty[T] -> [T] = []
fn run { println(status()) }

class Holder {
    fn label -> Str = "holder"
    fn reset { println(1) }
    fn make[T] -> [T] = []
    size -> Int = 0
}

interface Labeled {
    fn label -> Str
    size -> Int
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(status) = &program.items[0] else {
        panic!("expected function");
    };
    assert!(status.params.is_empty());
    assert!(matches!(&status.return_type, Some(TypeRef::Named { name, .. }) if name == "Str"));
    let Item::Function(names) = &program.items[1] else {
        panic!("expected function");
    };
    assert!(names.type_params.is_empty());
    assert!(matches!(&names.return_type, Some(TypeRef::Named { name, .. }) if name == "Vector"));
    let Item::Function(empty) = &program.items[2] else {
        panic!("expected function");
    };
    assert_eq!(empty.type_params.len(), 1);
    assert!(matches!(&empty.return_type, Some(TypeRef::Named { name, .. }) if name == "Vector"));
    let Item::Function(run) = &program.items[3] else {
        panic!("expected function");
    };
    assert!(run.params.is_empty() && run.return_type.is_none());
    let Item::Type(holder) = &program.items[4] else {
        panic!("expected class");
    };
    let methods = holder
        .members
        .iter()
        .filter_map(|member| match member {
            TypeMember::Method(method) => Some((method.name.as_str(), method.getter)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        methods,
        vec![
            ("label", false),
            ("reset", false),
            ("make", false),
            ("size", true)
        ]
    );
}

#[test]
fn reports_named_parameters_in_function_typed_bindings() {
    let result = parse(
        r#"
fn main {
    printQ fn(q Quote) -> Unit = println(q.amount)
}
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "invalid_function_type"
                && diag
                    .message
                    .contains("write 'fn(Quote) ...', not 'fn(q Quote) ...'")
        }),
        "{:#?}",
        result.diagnostics
    );
    assert!(
        !result
            .diagnostics
            .iter()
            .any(|diag| diag.code == "missing_statement_separator"),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_unit_function_types_without_return_type() {
    let result = parse(
        r#"
fn invoke(work fn) = work()
fn say(log fn(Str), message Str) = log(message)
fn callback -> fn = { => println("x") }
fn logger -> fn(Int, Str) = (n Int, s Str) => println(s)
class Button {
    onClick fn
    onKey fn(Str)
    maybe fn?
}
interface Hooks {
    fn onDone -> fn
    fn legacy -> fn()
}
fn main {
    printQ fn(Quote) = q => println(q.amount)
    var work fn = { => 1 }
    handlers [fn] = [work]
    option Option[fn(Int)] = None
    explicit fn(Str) -> Unit = s => println(s)
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let function = match &program.items[0] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match function.params[0].ty.as_ref().expect("type") {
        TypeRef::Function { params, ret, .. } => {
            assert!(params.is_empty());
            assert!(matches!(ret.as_ref(), TypeRef::Named { name, .. } if name == "Unit"));
        }
        other => panic!("expected fn type, got {other:#?}"),
    }
    let function = match &program.items[1] {
        Item::Function(function) => function,
        other => panic!("expected function, got {other:#?}"),
    };
    match function.params[0].ty.as_ref().expect("type") {
        TypeRef::Function { params, ret, .. } => {
            assert_eq!(params.len(), 1);
            assert!(matches!(ret.as_ref(), TypeRef::Named { name, .. } if name == "Unit"));
        }
        other => panic!("expected fn type, got {other:#?}"),
    }
}

#[test]
fn reports_named_parameters_in_function_type_parameters() {
    let result = parse(
        r#"
fn apply(f fn(q Int) -> Int) -> Int = f(1)
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "invalid_function_type" && diag.message.contains("not 'fn(q Int) ...'")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn parses_zero_parameter_function_types_without_parens() {
    let result = parse(
        r#"
interface Factory {
    fn start
    fn status -> Str
    fn createCallback -> fn -> Str
    fn legacy -> fn() -> Int
}
fn invoke(work fn -> Int) -> Int = work()
fn create -> fn -> Int = { => 5 }
fn nested -> fn -> fn(Int) -> Str = { => (n Int) => "n" }
fn main {
    work fn -> Int = { => 9 }
    callbacks [fn -> Int] = [work]
    maybe Option[fn -> Str] = None
    list fn -> [Int] = { => [1] }
    legacy fn() -> Str = { => "legacy" }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_return_type_arrows_on_declarations_and_function_types() {
    let result = parse(
        r#"
fn add(left Int, right Int) -> Int = left + right
fn zero -> Str = "zero"
fn nothing { println("x") }
fn callback -> fn -> Str = { => "cb" }
fn wrapped(value Int) ->
    Int = value
class Box {
    value Int
    fn describe(prefix Str) -> Str = prefix
}
interface Worker {
    fn start
    fn status -> Str
    fn make -> fn(Int) -> Str
}
fn main {
    mapper fn(Int) -> Int = x => x + 1
    legacy fn(Int) -> Int = x => x + 1
    thunk fn -> Int = { => 1 }
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn reports_return_types_without_arrow() {
    for (source, snippet) in [
        (
            "fn add(left Int, right Int) Int = left + right\n",
            "fn add(...) -> Type",
        ),
        ("fn zero Str = \"zero\"\n", "fn zero -> Type"),
        ("fn run() Unit {}\n", "fn run -> Type"),
        (
            "class Box {\n    fn label(prefix Str) Str = prefix\n}\n",
            "fn label(...) -> Type",
        ),
        (
            "interface Factory {\n    fn status Str\n}\n",
            "fn status -> Type",
        ),
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "missing_return_arrow" && diag.message.contains(snippet)
            }),
            "{source}\n{:#?}",
            result.diagnostics
        );
        assert!(
            result.program.is_some(),
            "{source} should still produce a program"
        );
    }
    for source in [
        "fn apply(f fn(Int) Int) -> Int = f(1)\n",
        "fn main {\n    work fn Str = { => \"x\" }\n}\n",
        "fn main {\n    legacy fn() Str = { => \"x\" }\n}\n",
        "fn make -> fn fn(Int) Str = { => (n Int) => \"n\" }\n",
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.iter().any(|diag| {
                diag.code == "invalid_function_type"
                    && diag
                        .message
                        .contains("function types use '->' before the return type")
            }),
            "{source}\n{:#?}",
            result.diagnostics
        );
    }
    // Getters take the arrow too.
    let result = parse("class Box {\n    value Int\n    doubled -> Int = value * 2\n}\n");
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn reports_missing_return_type_after_arrow() {
    let result = parse(
        r#"
fn broken(value Int) -> = value
"#,
    );
    assert!(
        result.diagnostics.iter().any(|diag| {
            diag.code == "missing_return_type"
                && diag.message.contains("expected a return type after '->'")
        }),
        "{:#?}",
        result.diagnostics
    );
}

#[test]
fn getters_are_declared_by_the_arrow_alone() {
    let result = parse(
        r#"
class Box {
    value Int
    doubled -> Int = value * 2
    same[when L = R] -> L = left
    private secret -> Int = value
    described -> Str {
        return "box"
    }
}
interface Named {
    name -> Str
}
object Config {
    url -> Str = "x"
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.as_ref().expect("program parses");
    let class = program
        .items
        .iter()
        .find_map(|item| match item {
            Item::Type(decl) if decl.name == "Box" => Some(decl),
            _ => None,
        })
        .expect("Box is declared");
    let getters: Vec<&str> = class
        .members
        .iter()
        .filter_map(|member| match member {
            TypeMember::Method(method) if method.getter => Some(method.name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(getters, vec!["doubled", "same", "secret", "described"]);
    assert!(
        class
            .members
            .iter()
            .any(|member| matches!(member, TypeMember::Field(field) if field.name == "value"))
    );
}

#[test]
fn interface_signature_before_fn_on_next_line_has_no_return_type() {
    let result = parse(
        r#"
interface Factory {
    fn start
    fn status -> Str
    fn callback -> fn -> Str
    fn other
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
}

#[test]
fn parses_unpack_declarations() {
    let result = parse(
        r#"
class User {
    id Int
    fullName -> Str = "x"
    unpack(id, fullName)
}
shape Point {
    x Int
    y Int
    unpack(
        x,
        y,
    )
}
class Codec {
    fn unpack(data Str) -> Str = data
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let unpacks: Vec<Vec<&str>> = program
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Type(decl) => Some(
                decl.unpack
                    .as_ref()
                    .map(|unpack| unpack.names.iter().map(|name| name.name.as_str()).collect())
                    .unwrap_or_default(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        unpacks,
        vec![vec!["id", "fullName"], vec!["x", "y"], Vec::<&str>::new()]
    );
    let codec = program
        .items
        .iter()
        .find_map(|item| match item {
            Item::Type(decl) if decl.name == "Codec" => Some(decl),
            _ => None,
        })
        .expect("Codec");
    assert!(matches!(
        codec.members.first(),
        Some(TypeMember::Method(method)) if method.name == "unpack"
    ));
}

#[test]
fn reports_misplaced_and_repeated_unpack() {
    for (source, code) in [
        (
            "shape Point {\n    x Int\n    unpack(x)\n    unpack(x)\n}\n",
            "duplicate_unpack",
        ),
        ("interface Named {\n    unpack(name)\n}\n", "invalid_unpack"),
        (
            "object Config {\n    port Int = 1\n    unpack(port)\n}\n",
            "invalid_unpack",
        ),
        (
            "shape Point {\n    x Int\n    unpack()\n}\n",
            "empty_unpack",
        ),
        (
            "class Point {\n    x Int\n    private unpack(x)\n}\n",
            "unpack_visibility",
        ),
        (
            "class Tag {\n    id Int\n    label -> Str = \"\"\n    unpack(id, label())\n}\n",
            "unpack_call_syntax",
        ),
        (
            "class Tag {\n    id Int\n    unpack(id, new)\n}\n",
            "unpack_constructor",
        ),
    ] {
        let result = parse(source);
        assert!(
            result.diagnostics.iter().any(|diag| diag.code == code),
            "{source}: {:#?}",
            result.diagnostics
        );
    }
}

#[test]
fn parses_newline_continuation_after_unary_prefixes_in_conditions() {
    let result = parse(
        r#"
fn ready -> Bool? = None
fn check(value Int) -> Int {
    if try
        ready()
    { return 2 }
    if !
        (value > 0)
    { return 3 }
    if -
        value < 0 then return 4
    for !
        (value == 0)
    { value -= 1 }
    1
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:#?}", result.diagnostics);
    let program = result.program.expect("program");
    let Item::Function(function) = &program.items[1] else {
        panic!("expected function");
    };
    let CallableBody::Block(body) = &function.body else {
        panic!("expected block body");
    };
    assert_eq!(body.statements.len(), 5, "{:#?}", body.statements);
    assert!(matches!(&body.statements[0], Stmt::If(_)));
    assert!(matches!(&body.statements[1], Stmt::If(_)));
    assert!(matches!(&body.statements[2], Stmt::If(_)));
    assert!(matches!(&body.statements[3], Stmt::Loop(_)));
}

#[test]
fn reports_a_malformed_condition_and_drops_its_body() {
    for source in [
        "fn main {\n    if true && then println(\"guarded\")\n    println(\"after\")\n}",
        "fn main {\n    if true &&\n    { println(\"guarded\") } else { println(\"other\") }\n    println(\"after\")\n}",
        "fn main {\n    for true &&\n    { println(\"guarded\") }\n    println(\"after\")\n}",
        "fn main {\n    for true && do println(\"guarded\")\n    println(\"after\")\n}",
    ] {
        let result = parse(source);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.code == "expected_expression"),
            "{source}: {:#?}",
            result.diagnostics
        );
        let program = result.program.expect("program");
        let Item::Function(function) = &program.items[0] else {
            panic!("expected function");
        };
        let CallableBody::Block(body) = &function.body else {
            panic!("expected block body");
        };
        // Only the statement after the broken guard survives; the guarded
        // body is never left behind as a block that would run on its own.
        assert_eq!(body.statements.len(), 1, "{source}: {:#?}", body.statements);
        assert!(
            matches!(
                &body.statements[0],
                Stmt::Expr(ExprStmt {
                    expr: Expr::Call { .. },
                    ..
                })
            ),
            "{source}: {:#?}",
            body.statements
        );
    }
}
