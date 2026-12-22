# Feature Notes

This file captures the main language gaps and near-term design directions.
It is for unsettled or proposed features only; settled syntax and behavior
belong in `SYNTAX.md`.

## Highest Priority

### 1. Pattern Analysis

Open checker/runtime work:
- generic type-aware type patterns at runtime
- unreachable-case detection
- deeper exhaustiveness for nested declared unions and finite pair domains
- clearer missing-case diagnostics for richer patterns

Possible later ergonomics, after the analysis model is complete:

```txt
values.map(match {
    case Some { value } => value
    case None => 0
})
```

This would be contextual lambda sugar, not a second match model.

## Important Next Tier

### 2. Derived Protocols

Classes should eventually support auto-derived protocols when they stay value-like.

Likely targets:
- `Eq`
- `Hashed[Class]` when all fields are hashable
- maybe `Show` / `Stringify` later

This reduces boilerplate and helps stdlib types feel native.

### 3. Collection / Query APIs

Open stdlib collection/query ergonomics:
- clearer `Map` update ergonomics beyond `put`
- maybe collection partitioning helpers
- maybe unzip style helpers later
- whether fixed-size `Array[T]` should grow `flatMap` and `filter`; if yes, decide whether those return `Vector[...]`, `Iterable[...]`, `Array[...]`, or should stay omitted

These can mostly live in the stdlib, but may still need runtime support in places.

Open construction helper naming direction:
- whether collection/custom construction helpers should consistently prefer names like `of`, `from`, `empty`, `create`, or `make`
- whether any collection-like type deserves special construction sugar, or whether descriptive factory names are enough

Open extraction model:
- formalize the protocol behind `<-` so user-defined containers and classes can
  participate without compiler special cases
- define how success type, failure behavior, and iteration differ when one type
  supports both extraction and `Iterable`

## Medium Priority

### 4. Module / Visibility Polish

Open module/use questions:
- whether named-object methods should ever be usable directly beyond explicit `use module/Object/*` and builtin `OS` prelude behavior
- if both a wide module use and a renamed selective use target the same module, the wide use should come first and the `as` use should come after it
- decide how declared-union alternatives are imported: if `Outcome` is imported, should users write `Outcome.Success`, or should `Success` also become directly available
- decide whether extension-method imports should keep using ordinary wildcard module use, or get a dedicated import surface such as `use ext app/module/*` or `use ext app/module/TypeName`
- decide whether extension methods should also be allowed on named `object` types

### 5. Interface Contract Checking

Interfaces contain signatures only; shared implementations use explicit mixin
adoption. Mixin conflicts require a compatible class implementation, with no
adoption-order precedence or `super` chain. Private and internal mixins follow
ordinary declaration visibility.

Remaining checker work:
- ensure every required overload has a compatible implementation when several interfaces share a method name
- keep extension dispatch independent of explicit mixin composition (see `ext_interface_dispatch.md`)

### Getter Effect Architecture

Current getters reject direct writes to class or shape fields, but the compiler
does not yet prove that methods called from a getter are read-only. Add effect
checking before treating getters as transitively read-only. This analysis must
follow aliases, called methods, callbacks, interface dispatch, and foreign
calls; it is a compiler subsystem rather than a scan for assignment syntax.

Proposed model:
- infer a small effect set for each callable, initially `read`, `write`, `io`,
  `async`, and `unsafe`; a pure callable has an empty effect set
- a field read contributes `read`, a field or indexed-field mutation contributes
  `write`, and a call contributes the callee's effects
- getters may have only the empty set or `read`; reject any path that can produce
  `write`, `io`, `async`, or `unsafe`
- include effects in interface method contracts and function types so calls
  through interfaces, generic bounds, and callbacks remain checkable
- implementations and overrides may preserve or narrow a declared effect set,
  but may not widen it
- infer mutually recursive callables as a strongly connected component and
  solve their effects to a fixed point
- persist inferred public effects in module metadata so imported calls do not
  require rechecking source
- treat unannotated Java/external calls conservatively; permit them in getters
  only when bridge metadata declares an allowed effect contract
- report the shortest call chain from a getter to the disallowed effect, rather
  than only flagging the outer call

Keep inferred effect information internal initially. Possible explicit contract
syntax should be settled separately; reserve annotations or an `effects` clause
for public API guarantees once real examples show which spelling is clearest.

### 6. Function Type Variance

Open checker work:
- make sure function/lambda type assignability follows the usual variance rule
- parameter types are contravariant
- return types are covariant

Example:

```txt
# If Dog <: Animal, then this is safe:
expected fn(Dog) Animal = (animal Animal) => Dog()
```

Reason:
- the assigned function can accept at least every argument the caller may pass
- the assigned function returns a value no wider than the expected return type

This is the same core rule used by Scala function types such as
`Function1[-A, +B]`. Java does not have first-class function types in quite the
same way, but functional-interface APIs express the same idea through wildcard
positions such as `? super T` for consumed argument types and `? extends R` for
produced return types.

### 7. Annotation Targets

Open question:
- do we want annotations on global functions/method-like top-level `fn` declarations as a first-class supported target
- do we want annotations on global variables/top-level bindings
- if top-level bindings become annotatable, immutable constants are the only viable target because top-level mutable bindings are not allowed
- whether annotated globals should affect module export/import metadata, runtime reflection, generated code, or only checker/tooling behavior

Leaning:
- global functions are probably useful annotation targets for routing, tests, effects, permissions, and generated bindings
- immutable top-level constants may be useful too, but annotation metadata should describe stable declarations, not changing state

### 8. Primitive Type Definitions

Primitive types such as `Int`, `Float`, `Str`, `Char`, `Bool`, and `Unit` should eventually have their public companion/static-style signatures defined in Lume source instead of being scattered through checker, interpreter, and backend special cases.

Possible direction:
- define core/predef singleton-style surfaces such as `IntExt`, `FloatExt`, `StrExt`, `CharExt`, and `BoolExt`
- keep the user-facing syntax as `Int.parse(...)`, `Float.parse(...)`, etc.
- lower or resolve those user-facing primitive companion calls to the corresponding Lume-defined implementation
- keep tiny native bridges only where the platform boundary requires it, such as parsing through Java exceptions

Goal:
- make primitive APIs discoverable in ordinary Lume files
- let typechecking, docs, and Java generation share the same signatures
- reduce ad-hoc hardcoded primitive method knowledge in compiler phases

## Longer-Term Ideas

### 9. Result / Either Style Error Values

Still open:
- whether `try`-style propagation should stay hardcoded to these builtins or later grow a broader protocol

Important design constraint:
- expressing "same container family, different success type" is hard without higher-kinded types
- a future generalized propagation protocol would need a way to express compatible container families and failure conversion without losing clarity

Clarification on "failure conversion":
- this does not necessarily mean superclass/subclass conversion
- the more likely model is wrapper-style conversion into a broader application error type
- example:
  - `readFile() Result[Str, IoError]`
  - enclosing function returns `Result[Int, AppError]`
  - failure conversion would mean allowing `IoError` to be turned into something like `AppError.Io(...)` during propagation

### 10. Advanced Flow Analysis

The settled conservative `is` narrowing rules live in `SYNTAX.md`. Possible
later flow-analysis work is limited to broader deductions:

- combining narrowing facts through `&&` and carefully selected `||` forms
- representing negative narrowing once the type system has useful union/subtraction semantics
- detecting unreachable type-test branches and match cases
- deciding whether stable field paths deserve narrowing, rather than only immutable identifiers

### 11. Generic Runtime Metadata

Implemented. See [Generic Runtime Metadata](SYNTAX.md#generic-runtime-metadata)
for inference, forwarding, and the Java interop boundary.

### 12. Positional Views

Tuples were removed in favour of the stdlib `Pair[A, B]` shape (constructed
as `Pair(a, b)`; parentheses only group, and brackets are for vectors and maps
only) and positional patterns over
any shape or class that declares `unpack(a, b, ...)`, which read the listed
fields and getters in that order; methods and the constructor cannot be
listed. A type without `unpack` destructures by name only, and anonymous
shapes never destructure positionally. Collection results are the
stdlib shapes `Entry[K, V]`, `Zipped[A, B]`, and `Indexed[T]`, each with an
`unpack` contract.

## TBD

### Irrefutable and Refutable Binding

Open follow-up:
- keep `if let` chaining limited to `&&` joins; if we ever extend it, do that deliberately rather than broadening it implicitly through general boolean syntax

### Lambda Surface

Possible explicit lambda keyword direction:

```txt
x => x + 1
(x, y) => x + y
```

Open question:
- should lambda declarations stay keyword-free
- or should the language grow an explicit `lambda` keyword for some or all lambda forms

Possible motivations for revisiting this:
- making lambdas more visually explicit to new readers
- reducing ambiguity in more complex nested expressions
- giving room for future lambda-surface variants if the arrow-only form starts feeling overloaded

Leaning:
- keep the keyword-free arrow form unless real readability problems show up
- only add a `lambda` keyword if it solves a concrete ambiguity or makes larger expressions meaningfully clearer

### Anonymous-Shape Binding From String Templates

One possible future feature is anonymous-shape binding from interpolated-looking string templates, where a template shape declares the fields to extract.

Example direction:

```txt
parsed = "$time_local-$agent"
```

Possible meaning:
- produce something like `{ time_local Str, agent Str }`
- use the template itself as the binding/extraction surface

Possible larger example:

```txt
"$remote_addr - $remote_user [$time_local] \"$request\" $status $body_bytes_sent \"$http_referer\" \"$http_user_agent\""
```

This could be useful for:
- log parsing
- simple structured extraction from line-oriented text
- lightweight structured value creation without repeating field names separately

Open questions:
- whether this should be a pure binding/extraction feature, a parser combinator surface, or just syntax sugar over regex/string parsing
- how field types would be inferred
- whether all extracted fields should default to `Str`
- how escaping and delimiter ambiguity should work
- whether the result should be an anonymous shape or a named type when a context type is available
- whether failure should produce `Option`, `Result`, or a runtime error

### Named Object Factory Questions

- whether same-named `object` declarations should act as privileged factory companions
- whether singleton factory methods should ever get private-field access to class internals

Leaning:
- named-object factory methods are useful as ordinary namespaced helpers, but private-field companion privileges should be a separate deliberate decision

## Suggested Priority Order

1. declared-union + pattern ergonomics
2. derived `Eq[T]` / `Hashed[T]`
3. stdlib collection/query growth
