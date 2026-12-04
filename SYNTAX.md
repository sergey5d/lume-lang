# Syntax Reference

This file describes the language syntax that is available now.

## Reserved Keywords

The lexer reserves these words for language grammar:

```txt
annotation  as        break     case       class      continue
defer       do        else      ext        false      fn
for         get       if        interface  internal   is
let         match     mix       mixin      module     object
private     public    return    shape      then       true
try         type      use       var        vararg     when
while       with      yield
```

They are not ordinary identifiers. A grammar rule may explicitly reuse a
keyword spelling in a limited name position; otherwise using one as a name is
an error. `then` introduces an `if` body; `do` introduces an imperative `for`
or `while` body.

## Naming Conventions

Fixed named value constants use `UPPER_CASE`, with underscores between words,
whether exposed by a module or a named object. Examples include `Int.MIN`,
`Float.MAX`, and an application-defined `DEFAULT_TIMEOUT`. This is a naming
convention, not an additional declaration form; constants may use ordinary
immutable bindings or getters.

Ordinary fields, getters, functions, and parameters use `camelCase`. Runtime
properties such as `OS.args` and `OS.env` are not fixed value constants. Types,
named objects, and declared-union alternatives use `PascalCase`, including
singleton alternatives such as `None`.

## Built-In Data Types

Primitive types:

- `Int`
- `Float`
- `Decimal`
- `Bool`
- `Str`
- `Char`
- `Unit`

`Char` represents one Unicode scalar value: U+0000 through U+10FFFF, excluding
the surrogate range U+D800 through U+DFFF. It is not a byte, a UTF-16 code
unit, or necessarily a user-perceived character (grapheme cluster).
For example, precomposed `é` contains one scalar, while `e` followed by a
combining acute accent contains two. String indexing continues to use scalar
values, not grapheme clusters.

Intrinsic collection types:

- `[K: V]` (map; nominal spelling `Map[K, V]` is also accepted)
- `Vector[T]` or `[T]`

`Vector` and `Map` are concrete classes with intrinsic bracket type/literal
syntax. The remaining collection classes are provided by the standard library.

Vector and map shorthand can be nested, for example:

- `[[Int]]`
- `[[[(Str, Int)]]]`
- `[Str: [Int]]`
- `[Str: [Int: Bool]]`

`T?` is shorthand for `Option[T]` in every type position:

```txt
count Int? = Some(5)
fn find(id Int) User? = ...
values [Str?] = [Some("one"), None]
```

The shorthand may not be repeated. `Int??` is rejected because `??` is the
extract-or-fallback expression operator. Write `Option[Int?]` when a nested
optional type is intentional.

`lume fmt` prefers `T?` over `Option[T]`, adding parentheses for function or
union payloads, such as `(fn(Int) Str)?` and `(Int | Str)?`. Explicit wrappers
remain where needed for nested options, such as `Option[Int?]`.

### Qualified Type Paths

A module imported without a symbol selector exposes its visible types through
its local module qualifier in every type position. The qualifier defaults to
the final path component and may be renamed with `as`:

```txt
use app/models
use customers/storage as customerStore

fn display(user models.User) Str = user.name
fn choose(users Vector[models.User]) models.User | models.Guest = users[0]

if value is models.User {
    println(value.name)
}
```

The grammar is `Identifier ("." Identifier)*`, followed by any generic type
arguments. Qualified paths therefore work in parameter and return types,
generic arguments, unions, bounds, annotations, and runtime type tests. The
first identifier must resolve to a used module alias and the final name must be
a visible type from that module. Selective aliases remain available when a
short local name is preferable:

```txt
use app/models/{User as ModelUser}

fn display(user ModelUser) Str = user.name
```

### Type Aliases

`type` introduces a transparent name for supported non-declaration type
expressions such as primitives, named types, functions, collections, and
unions:

```txt
type UserId = Int
type Handler = fn(Request) Response
type Users = [User]
type Companion = Pet
type AppResult[T] = Result[T, AppError]
type Lookup[K with Hashed[K], V] = Map[K, V]
type Transform[A, B] = fn(A) B
```

An alias introduces no new nominal type. The alias and its recursively expanded
target are the same type for assignment, calls, inference, and code generation.
Aliases may refer to aliases declared before or after them; direct and indirect
cycles are rejected.

Generic aliases use ordinary type parameters and bounds. Supply exactly the
declared number of type arguments; substitution is transparent throughout the
target, including function, collection, optional, tuple, and union types.
For example, `AppResult[Customer]` is exactly `Result[Customer, AppError]`.
Alias bounds are checked at each use, and cycles remain invalid after
substitution. Aliases do not introduce runtime metadata, constructors,
conversions, or a separate equality contract.

Aliases may be nested in declaration scopes and imported or qualified like
other named type declarations. Their existing visibility rules apply.

An anonymous shape schema cannot be a `type` alias target. Declare a reusable
record with `shape Name { ... }`, or keep the anonymous schema inline.

### Union Types

Use `|` to declare a value that may have any one of several types:

```txt
value Cat | Dog = Cat("Milo")

fn describe(value Cat | Dog) Str = match value {
    case Cat { name } => "cat " + name
    case Dog { name } => "dog " + name
}
```

A union may be given an alias like any other type expression:

```txt
type Pet = Cat | Dog

pet Pet = Dog("Pip")
```

A union may also declare its alternatives inline. Each alternative states what
kind of value it is:

```txt
type Outcome =
    class Success { value Str }
    | shape Failure { message Str }
    | object Cancelled {}

ext Outcome {
    fn result() Str = match this {
        case Success { value } => value
        case Failure { message } => "Failed: " + message
        case Cancelled => "Cancelled"
    }
}
```

Inline union rules:

- there is no `enum` declaration keyword; closed variants use declared unions
- a declared union contains at least two alternatives
- alternatives use `class`, `shape`, or `object`
- a class alternative has nominal class semantics
- a shape alternative has structural shape semantics with read-only field bindings
- an object alternative is fieldless and denotes one singleton value
- alternatives declare data only; shared behavior belongs in `ext UnionName`
- a declared union may list shared interfaces after its type parameters; the
  union's same-module extension methods may implement those contracts:

  ```txt
  type Option[T] with Iterable[T] =
      class Some { value T }
      | object None {}
  ```

- generic parameters belong to the union and are available to every alternative,
  for example `type Option[T] with Iterable[T] = class Some { value T } | object None {}`
- payload alternatives use their normal construction syntax, while object
  alternatives are referenced by name
- `match` over a declared union is exhaustive over its alternatives

### Union alternative names

Every declared-union alternative has a qualified name, `Union.Alternative`.
Its bare name may be used when that name resolves uniquely in the current
scope. Qualified and bare references identify the same alternative and have
identical construction, singleton-value, annotation-value, and pattern
semantics:

```txt
first OptionX[Int] = SomeX(5)
second OptionX[Int] = OptionX.SomeX(5)

empty OptionX[Int] = NoneX
alsoEmpty OptionX[Int] = OptionX.NoneX
```

Alternatives declared in the current module and prelude alternatives are bare
name candidates. An explicitly imported alternative is available under its
imported name or alias. Importing only the owning union does not introduce its
alternatives as bare names:

```txt
use states/{ConnectionState}

ready ConnectionState = ConnectionState.Ready
```

Import an alternative explicitly when an unqualified local spelling is useful:

```txt
use states/{ConnectionState.Ready as ConnectionReady}

ready = ConnectionReady
```

When multiple visible alternatives have the same bare name, the bare name is
ambiguous even if an expected type or match scrutinee could suggest one of
them. Qualify the name or import one alternative under an alias:

```txt
type ConnectionState = object Ready {} | object Closed {}
type JobState = object Ready {} | object Running {}

connection = ConnectionState.Ready
job = JobState.Ready
ambiguous = Ready # error: choose ConnectionState.Ready or JobState.Ready
```

`Pet`, `Cat | Dog`, and `Dog | Cat` are the same type. Union members are flattened
and de-duplicated, and their written order has no semantic effect.

Union assignment follows a subset rule. Every possible source alternative
must be assignable to at least one destination alternative:

```txt
source Cat | Dog = Cat("Milo")

same Dog | Cat = source             # valid: same alternatives
wider Bird | Dog | Cat = source     # valid: destination covers both
narrower Bird | Dog = source        # error: Cat is not covered
```

A concrete value is assignable to a union when it is assignable to at least
one member. A union is assignable to a non-union type only when every member is
assignable to that type. Narrow a union with `match` or `is` before using
members that are not shared by its alternatives. A union itself is not a
runtime type-test target.

Shape assignment into a union cannot drop fields. An exact member type is kept;
otherwise, an exact structural schema is preferred. If none matches exactly,
one compatible target with the same complete field-name set is required.
Multiple equally preferred schemas are ambiguous and rejected. This rule is
applied independently to every concrete alternative of a source union, and
union-member order never breaks a tie. Construct a narrower shape explicitly
before assigning it to the union.

```txt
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

original = XYZ(1, 2, 3)
selected XY | XZ = original                 # error: assignment would drop fields
selected XY | XZ = XY { ...original }       # valid: target chosen explicitly
```

Common stdlib/prelude types:

- `Array[T]`
- `Set[T]`
- `LinkedList[T]`
- `Option[T]`
- `T?` (shorthand for `Option[T]`)
- `Result[T, E]`
- `Either[L, R]`
- `Iterable[T]`
- `Iterator[T]`
- `Type[T]`
- `TypeKind`
- `Comparable[T]`
- `Printer`
- `OS`

`Option[T]` implements `Iterable[T]`: `Some(value)` iterates once and `None`
iterates zero times. Consequently, iterable APIs can consume options directly.
The collection `flatMap` methods all accept callbacks returning `Iterable[X]`,
so a callback may return a vector, set, linked list, option, or another iterable.
The receiver determines the result container: `Vector.flatMap` returns a
`Vector`, `LinkedList.flatMap` returns a `LinkedList`, `Set.flatMap` returns a
deduplicated `Set`, and `Map.flatMap` returns a `Vector`.

## Any Type

`Any` is the top value type: any value can be assigned to `Any`, but `Any` is
not assignable back to a narrower type without an explicit safe form.

`Any(value)` is the explicit expression form of that widening:

```txt
number = Any(42)
text = Any("hello")
point = Any(Point(1, 2))
```

It accepts exactly one positional value and produces `Any`. It preserves the
operand's current static view and equality witness; it does not clone, convert,
or downcast the underlying value. A backend may box the value when its runtime
representation requires it. Applying it to a value that is already `Any` is
idempotent. Its lowering is identical to implicit assignment to `Any`.

These forms are invalid:

```txt
Any()                 # error: one value is required
Any(1, 2)             # error: only one value is accepted
Any { value: 1 }      # error: Any is not constructed with fields
```

Implicit widening remains the normal convenient form:

```txt
fn printAnything(value Any) = ...

value Any = "hello"
printAnything("hello")
printAnything(Any("hello")) # valid, but usually unnecessary
```

`Any(value)` is not a general cast. Constructing a narrower type from an `Any`
value does not downcast it:

```txt
user = User(anyValue) # constructor call, not a downcast

if let user User = anyValue {
    println(user.name)
}

user = match anyValue {
    case value User => value
    case _ => return Err(NotAUser)
}
```

Universal value operations:

- `value.toStr()` returns a `Str` rendering of the value
- `value.equals(other)` returns `Bool` and has the same statically typed equality semantics as `value == other`

`Any` does not support ordinary equality because it erases the static equality
domain. Narrow it before using `==`:

```txt
unknown Any = Point(1, 2)
point = Point(1, 2)

unknown == point # error

equal = match unknown {
    case other Point => other == point
    case _ => false
}
```

Reference identity is explicit instance metadata rather than an equality
operator:

```txt
first = DatabaseRecord(7)
alias = first
separate = DatabaseRecord(7)

first.referenceId == alias.referenceId    # true
first.referenceId == separate.referenceId # false, even when `first == separate`
```

`referenceId` returns an opaque `ReferenceId`. Two such values compare equal if
and only if they identify the same instance. `ReferenceId` has built-in stable
equality and hashing, so it may be used in sets and as a map key. The token
retains a strong reference to its instance.

## Wildcard Capture

`_` inside a type argument is an existential capture, not a normal concrete type.
It means "some definite type, but this code does not know which one."

```txt
a Vector[_] = Vector(1, 2, 3)
b [_: Str] = intStrMap()
c [_: _] = strIntMap()
```

When a value is viewed through `_`, the unknown type is captured at that source:

```txt
first Any = a[0]      # allowed; Any accepts every captured value
captured = a[0]       # captured has the existential element type from a
sameCapture = captured
```

The captured type is only equal to itself when it comes from the same unknown
source:

```txt
fn same[T](left T, right T) {}

same(a[0], a[1])      # allowed; both values come from a
same(a[0], b[0])      # rejected if b is a different Vector[_] source
```

Capture is read-safe but not write-open. Methods that do not mention the
captured type can be called, while methods that consume it cannot accept an
arbitrary concrete value:

```txt
a.size                # allowed
a.add(7)              # rejected; add expects the captured element type, not Int

value Any = a[0]      # allowed
value SomeType = a[0] # rejected; captured element type is not SomeType
```

Tuple types:

- `(Int, Str)`

Singleton tuple types are not supported. `(Int,)` is invalid; use `Int`
directly.

Function types:

- `fn(Int) Str`
- `fn(Int, Bool) Unit`
- `fn() Unit`

Function types use `fn` with a parenthesized parameter-type list, followed by
the return type without an arrow. Whitespace between `fn` and `(` is
insignificant; `fn(Int) Int` is the canonical spelling, while `fn (Int) Int`
is also valid. Arrow forms such as `fn(Int) => Int`, `(Int) => Int`, and
`Int => Int` are invalid.
The return type may itself be a function type, as in
`fn() fn(Int) Str`. Lambda expressions remain keyword-free, for example
`value => value + 1`.

Function parameters are contravariant and return types are covariant. Assigning
an actual function to an expected function type requires every argument accepted
by the expected type to be accepted by the actual function, while the actual
return value must be assignable to the expected return type:

```txt
fn ignore(value Any) Str = "ignored"

acceptsAny fn(Any) Str = ignore
acceptsStr fn(Str) Any = acceptsAny # valid

onlyText fn(Str) Int = textLength
unsafe fn(Any) Int = onlyText       # invalid
```

## Runtime Metadata

Runtime metadata is exposed through the `Type[A]` hierarchy declared in
`stdlib/runtime.lum`.

Use `typeOf[T]` to get metadata for a type:

```txt
userType Type[User] = typeOf[User]
```

Every value also has a synthetic `runtimeType` field:

```txt
user User = User { name: "Ada", age: 42 }
actual Type[User] = user.runtimeType
```

Reference-bearing values also expose a synthetic `referenceId` field:

```txt
first = User(7)
alias = first
separate = User(7)

id ReferenceId = first.referenceId
first.referenceId == alias.referenceId    # true
first.referenceId == separate.referenceId # false
```

`referenceId` is available on classes, objects, and concrete identity-bearing
collections. It is not available on primitives, tuples, shapes, declared-union
values, or unconstrained interface values. Narrow an interface value to a
reference-bearing concrete type before reading it.

Like `runtimeType`, `referenceId` is synthetic read-only metadata. It cannot be
declared, assigned, supplied to a constructor, reflected as a stored field, or
included implicitly by a spread. It participates in a shape only when included
under an explicit field label.

Runtime metadata types are generic over the represented type:

```txt
Type[A]   # exact typed metadata for A
Type[Any] # exact typed metadata specifically for Any
```

`typeOf[T]` returns `Type[T]`. `value.runtimeType` returns `Type[A]` for a
concrete statically known value type `A`. If the value is statically `Any` or
otherwise not known precisely, the represented type is captured and may be
written at use sites as `Type[_]`. This is still `Type[T]` with wildcard
capture, not a separate metadata type.

Closed declared unions use `UnionType`, `UnionAlternative`, `TypeKind.Union`,
and `asUnion()` in the reflection API.

Common metadata operations:

```txt
println(typeOf[User].name !)
println(typeOf[User].kind)

classType ClassType[User] = typeOf[User].asClass() !
fields = classType.fields
let Some { value as nameField } = classType.field("name") else panic("expected name field")
println(nameField.fieldType.name !)
println(nameField.isPrivate)

unionType UnionType[Status] = typeOf[Status].asUnion() !
let Some { value as pending } = unionType.alternative("Pending") else panic("expected Pending alternative")
println(pending.name)
constructedAlternative Result[Any, ReflectionError] = pending.construct()
```

Safe reflective invocation uses `Result` values:

```txt
constructed Result[User, ReflectionError] = classType.construct("Ada", 42)

user User = constructed !
nameValue Result[Any, ReflectionError] = nameField.get(user)

let Some { value as greetMethod } = classType.method("greet") else panic("expected greet method")
greeting Result[Any, ReflectionError] = greetMethod.call(user)
```

Use postfix extraction when reflective failure should panic instead of remaining
in the value model:

```txt
greeting Any = greetMethod.call(user) !
```

Rules:

- `typeOf[T]` is a built-in type metadata operator, not an index operation
- `runtimeType` is available as a read-only synthetic field on values
- `TypeKind` includes `Class`, `Shape`, `Union`, `Interface`, `Object`, `Annotation`, `Primitive`, `Tuple`, `Function`, and `AnonymousShape`
- field, method, parameter, and declared-union alternative metadata are runtime
  values; their read-only metadata uses getters such as `name`, `fieldType`,
  `isPrivate`, `params`, and `returnType`
- annotation lookup is typed: use `metadata.hasAnnotation[Route]()` and `metadata.annotation[Route]()`
- reflective construction is supported for class and named shape metadata through `construct(args...)`
- reflective declared-union alternative construction is supported through `UnionAlternative.construct(args...)`
- annotations are metadata only; they cannot be constructed as runtime values in source code or through reflection
- reflective field reads use `Field.get(receiver)` and reflective safe method calls use `Method.call(receiver, args...)`

## Strings

String literals have interpreted and raw forms:

```txt
"hello"
"""hello
world"""
raw"hello"
raw"""hello
world"""
```

Interpreted strings support escapes and interpolation:

```txt
"hello $name"
"next ${count + 1}"
"money \$5"
"""hello $name
next ${count + 1}"""
```

Rules:

- `$name` interpolates a simple identifier expression
- `${...}` interpolates a full expression
- `\$` inserts a literal dollar sign

Raw strings preserve their contents without escapes or interpolation:

```txt
raw"$name\n"
raw"""$name
\n"""
```

Multiline strings use triple quotes and preserve their line breaks. Use
`raw"""..."""` when `$` and `\` should remain literal.
Ordinary `"..."` and `raw"..."` strings cannot cross a physical newline; use
the `\n` escape for a line break inside an ordinary string or triple quotes for
multiline source text.

String methods and getters are documented in the
[string library reference](stdlib/str.md).

## Compiled Regular Expressions

Import `Regex` from `lume/regex` to compile a reusable pattern. This API is
implemented by the Rust interpreter and the Java core runtime; no application
Java helper or additional application jar is needed.

```txt
use lume/regex/{Regex, RegexMatch}

pattern = Regex.compile(raw"(?<name>[A-Za-z]+)(?:-(?<number>[0-9]+))?")!
hit = pattern.fullMatch("Ada")!
hit.groups       # [Some("Ada"), Some("Ada"), None]
hit.groupMap     # ["name": "Ada"]
hit.group("name") # Some("Ada")
```

- `Regex.compile(pattern)` returns `Result[Regex, RegexError]`. Invalid patterns
  are errors, not ordinary non-matches. `RegexError.message` describes the error;
  `offset` is an optional Unicode-scalar position within the pattern.
- `Regex.escape(text)` quotes literal text for use as a pattern.
- `contains(text)` searches anywhere; `matches(text)` requires the entire input
  to match. `find(text)` returns the first `RegexMatch?`, and `fullMatch(text)`
  returns a match only when the entire input matches.
- `findAll(text)` returns a vector of non-overlapping matches in input order.
  Empty matches terminate safely and occur only at Unicode-scalar boundaries;
  an empty match immediately following another match at the same boundary is
  skipped.
- `RegexMatch.text` contains the whole match. `start` and exclusive `end` are
  Unicode-scalar indexes suitable for `input[start:end]`.
- `group(index)` and `group(name)` return `Str?`. Group `0` is the whole match.
  An unknown group or an optional group that did not participate returns `None`;
  a participating empty group returns `Some("")`. Repeated captures expose the
  final participating capture, not a history of captures.
- `groups` is a `[Str?]` snapshot including group `0`, then all capturing groups
  in opening-parenthesis order. Named groups also occupy numbered positions;
  non-capturing groups do not. Unmatched groups retain their `None` slots.
- `groupMap` is a `[Str: Str]` snapshot containing only participating named
  groups, including matched empty strings. Unmatched named groups are omitted.
  Normal map lookup therefore returns `Str?`, not `Str??`.
- Changing either returned collection does not change the match or later reads.
  Regex and match handles cannot be directly constructed by application code.

Patterns currently use the runtime's regex engine: Rust `regex` in the
interpreter and `java.util.regex.Pattern` in Java. Common named captures, ordinary
character classes, repetitions, and inline `(?i)` flags work on both. An identical
extended pattern dialect is not guaranteed; in particular, Java-only look-around
and backreferences are not portable. The existing string split/replacement APIs
retain their current contracts.

## OS / Printing

Console printing is available through `OS`:

```txt
OS.print("hello")
OS.println("hello")
OS.printf("value=%d\n", 42)
OS.stdout.println("hello")
OS.stderr.println("oops")
for argument <- OS.args {
    println(argument)
}
path Str? = OS.env["PATH"]
```

`OS.stdout` and `OS.stderr` implement `Printer`.

`OS.args` is a `Vector[Str]` snapshot of the program arguments. Pass arguments
to the interpreter after `--`; the command, source path, optional entry name,
and separator are not included:

```sh
lume run app.lum -- first "two words"
lume run app.lum alternateEntry -- first "two words"
```

Each `OS.args` access returns a fresh vector, so mutating it does not change the
process argument snapshot.

`OS.env` is a `[Str: Str]` snapshot getter containing environment variables
whose names and values can be represented as Lume strings. Each access returns
a fresh map; mutating it does not modify the process environment.

`Math.min` and `Math.max` select the smaller or larger of two values. Both
arguments must be the same numeric type; overloads are available for `Int` and
`Float`, and the result preserves that type:

```txt
smaller Int = Math.min(8, 3)
larger Float = Math.max(1.5, 2.25)
```

Square root is available as a numeric member and always returns `Float`.
`Float.log()` returns the natural logarithm:

```txt
rootFromInt Float = 9.sqrt()
rootFromFloat Float = 2.25.sqrt()
naturalLog Float = 1.0.log()
```

These methods follow IEEE-754 behavior: a negative square root or logarithm is
NaN, and `0.0.log()` is negative infinity.

Numeric magnitude, powers, and rounding are available as members:

```txt
positiveInt Int = (-7).abs()
positiveFloat Float = (-2.5).abs()
integerPower Int = 3.pow(4)
floatPower Float = 9.0.pow(0.5)
down Float = 2.75.floor()
up Float = 2.25.ceil()
nearest Float = 2.5.round()
```

`Int.pow(exponent)` requires a non-negative `Int` exponent and panics on
overflow; use `checkedPow` to handle overflow as `None`. `Float.pow` accepts an `Int` or
`Float` exponent and follows IEEE-754 behavior. `floor`, `ceil`, and `round`
return integral-valued `Float`s; halfway values round away from zero.

Explicit numeric conversion uses member methods:

```txt
whole Int = 3.7.toInt()     # 3
decimal Float = 3.toFloat() # 3.0
```

The finite numeric bounds are available as intrinsic type members:

```txt
smallestInt Int = Int.MIN
largestInt Int = Int.MAX
mostNegativeFloat Float = Float.MIN
largestFloat Float = Float.MAX
```

`Int.MIN` and `Int.MAX` are the signed 64-bit bounds. `Float.MIN` and
`Float.MAX` are respectively the most negative and most positive finite
IEEE-754 binary64 values; neither constant denotes infinity.

`Float.toInt()` truncates toward zero. NaN converts to `0`; values outside the
signed 64-bit range, including infinities, clamp to `Int.MIN` or `Int.MAX`.
`Int.toFloat()` converts to IEEE-754 binary64 and can lose precision for large
integers. Primitive constructor syntax does not perform conversion, so
`Int(3.7)` remains invalid.

`Int.parse(text)` and `Float.parse(text)` parse complete strings and return an
`Option` rather than panicking. Invalid input produces `None`:

```txt
whole Int? = Int.parse("42")
decimal Float? = Float.parse("2.5")
invalid Int? = Int.parse("forty-two") # None
```

These methods are declared on the same-named `object Int` and `object Float`
declarations. They are not members of numeric instances, so `5.parse("3")` is
invalid.

`panic(...)` and `assert(...)` are prelude functions, not `OS` methods:

```txt
panic("boom")
assert(ready)
assert(ready, "not ready")
```

`assert` has one ordinary callable signature:

```txt
fn assert(condition Bool, message Str = "assert condition was false")
```

The message is optional but not variadic. Normal positional and named-argument
rules apply, so `assert(message = "not ready", condition = ready)` is valid,
while unknown argument names and multiple message values are rejected.

## Use

Supported use forms:

```txt
use module/sub
use module/sub as localName
use module/sub/*
use module/sub/A
use module/sub/A as B
use module/sub/{A, B as D, C}
```

Meaning:

- `use module/sub`
  qualified access through the module name, for example `sub.A`
- `use module/sub as localName`
  qualified access through a local module alias, for example `localName.A`
- `use module/sub/*`
  use all visible symbols unqualified; extension methods declared by that module are also available as receiver methods in this file
- `use module/sub/A`
  use one symbol unqualified
- `use module/sub/A as B`
  use one symbol with a local alias
- `use module/sub/{A, B as D, C}`
  use a selected symbol set
- `use module/sub/SingletonName/*`
  use all visible singleton methods unqualified
- `use module/sub/SingletonName/{println as printN, print}`
  use selected visible singleton methods from a singleton

Built-in `OS` methods are available implicitly in every file, so `print(...)`, `println(...)`, and `printf(...)` work without writing `use OS/*`. Prelude functions like `panic(...)`, `assert(...)`, `ensure(...)`, and `identity(...)` are also available in every file. Fields like `OS.stdout` and `OS.stderr` still use explicit member access.

Extension methods are made available only by wildcard module use. They are visible in
the module where the `ext` block is declared and in files that write
`use module/sub/*`. Plain or aliased module imports and selective use forms
such as `use module/sub/Name` do not make extension methods available.

Module aliases change only the local qualifier. They do not rename the module,
alter visibility or initialization, re-export its symbols, or activate its
extensions. Distinct modules may share a final path component when imported
under different aliases:

```txt
use customers/storage as customerStore
use audit/storage as auditStore

customer = try customerStore.load(id)
try auditStore.recordAccess(id)
```

The standard spec helper module is brought in explicitly by test files. It is
not part of the prelude; specs are executed by the test runner:

```txt
use spec/*

class PrimitiveSpec with Spec {
    fn it() {
        5.shouldBe(5)
        "ok".shouldBe("ok")
    }
}
```

`spec` provides `Spec` and primitive `shouldBe` extension methods. A failed
`shouldBe` panics. `lume test file.lum` discovers every class or named object that
implements `Spec`, constructs it, and calls `it()`.

## Top-Level Declarations

Annotations are declared with `annotation`. They are shape-like metadata types:
- only visible immutable fields are allowed
- fields may have default values
- methods and custom constructors are not allowed

Examples:

```txt
annotation Route {
    path Str
    method Str = "GET"
}

type RouteVisibility =
    object External {}
    | object Internal {}

annotation Metadata {
    text Str
    code Int
    enabled Bool
    visibility RouteVisibility
    joinedPath Str
    total Int
    tags [Str]
    nested { name Str, value Int }
}

ROUTE_PATH Str = "/status"

object Routes {
    HEALTH Str = "/health"
}

@Route { path: ROUTE_PATH }
fn status() Str = "ok"

@Route { path: "/health" }
fn health() Str = "ok"

@Route { path: Routes.HEALTH }
fn healthFromObject() Str = "ok"

@Route { path: "/health", method: "POST" }
fn health2() Str = "ok"

@Metadata {
    text: "literal",
    code: 123,
    enabled: true,
    visibility: RouteVisibility.External,
    joinedPath: "/api" + "/health",
    total: 1 + 2,
    tags: ["a", "b"],
    nested: { name: Routes.HEALTH, value: 1 }
}
fn richMetadata() Str = "ok"
```

`object Routes { ... }` declares one shared value named `Routes`, so `Routes.HEALTH`
is ordinary field access on that stable object value.

Annotation arguments are compile-time metadata values. They may only be literals, stable constants, aggregate literals made from allowed values, or constant expressions composed from allowed values:

- immutable top-level constants, including constants brought in with `use`
- immutable fields on named `object` values, such as `Routes.HEALTH`
- immutable constants through a module alias, such as `routes.HEALTH_PATH`
- declared-union object alternatives, such as `RouteVisibility.External`
- arithmetic, comparison, boolean, and string-concatenation expressions whose operands are also annotation-safe

Calls, constructors, indexing, mutable object fields, ordinary instance field reads, `try`, `for ... yield`, `match`, `if`, lambdas, and blocks are rejected in annotation arguments. Top-level mutable bindings are not allowed at all, so they are rejected before annotation argument checking.

Supported annotation targets:

- top-level and nested `annotation`, `interface`, `class`, `shape`, and `object`
- declared unions introduced by `type Name = class ... | object ...`
- fields
- methods
- interface methods
- declared-union alternatives

Transparent aliases do not introduce runtime metadata and cannot be annotated:

```txt
@Serializable
type UserId = Int # invalid
```

Declared unions and their alternatives do introduce runtime metadata, so both
levels may carry annotations:

```txt
@Serializable
type Outcome =
    @Payload
    class Success { value Str }
    | @Payload object Cancelled {}
```

Module declaration:

```txt
module app
```

Top-level forms (EBNF outline; square brackets mark optional parts):

```ebnf
<top-level-form> ::= [<visibility>] <declaration>
                   | "ext" <extension-definition>
<visibility> ::= "public" | "internal" | "private"
<declaration> ::= "fn" <function-definition>
                | <type-keyword> <type-definition>
                | <binding>
<type-keyword> ::= "annotation" | "interface" | "mixin" | "class"
                 | "shape" | "object" | "type"
<binding> ::= <name> "=" <expression>
            | <name> <type> "=" <expression>
```

Omitted visibility defaults to `private`. Extension blocks do not accept
visibility modifiers. Annotation placement follows the target rules above.

Examples:

```txt
fn greet(name Str) Str = "hello, " + name

interface Named {
    fn label() Str
}

annotation Route {
    path Str
    method Str = "GET"
}

class Box[T] {
    value T
}

shape Point {
    x Int
    y Int
}

private shape InternalPoint {
    x Int
    y Int
}

object Counter {
    var count Int = 0
}

class Amount {
    value Int
    label Str
}

type OptionX[T] =
    class SomeX { value T }
    | object NoneX {}
```

### Nested Declarations

Named `class`, `shape`, `interface`, `mixin`, `object`, and `annotation`
declarations, as well as `type` aliases and declared unions, may appear inside
named classes, shapes, objects, or annotations. Interfaces contain only `get`
and `fn` signatures; mixin bodies may contain stored fields, constructors, getters,
and method implementations.
Neither supports nested declarations:

```txt
class Parser {
    shape Position {
        line Int
        column Int
    }

    private class State {
        position Position
    }

    interface Input {
        fn read() Str?
    }

    object Defaults {
        maximumDepth Int = 100
    }

    annotation Rule {
        name Str
    }

    type Offset = Int

    type Outcome =
        class Parsed { text Str }
        | object Empty {}
}
```

Inside the enclosing declaration, use the short name such as `Position`.
Outside it, use the qualified name such as `Parser.Position` or
`Parser.Outcome`. Normal visibility rules still apply. Visibility is
transitive through the declaration path: a public child of a private or
internal parent does not bypass that parent's visibility.

Nesting is lexical organization only. A nested declaration:

- is not an instance field and does not affect the enclosing constructor,
  storage, equality, or hashing
- does not capture an enclosing `this`, value, or generic parameter
- must declare and receive its own dependencies and generic parameters
- retains its ordinary semantics; in particular, a nested named `object` is one
  singleton rather than one value per enclosing instance

Named declarations, including `type` aliases and declared unions, are not
allowed in functions, methods, constructors, getters, lambdas, or nested
executable blocks:

```txt
fn process() {
    shape Entry { value Int } # invalid
}
```

Anonymous shape construction, anonymous `object` expressions, and lambdas
remain valid in executable blocks because they construct values without
introducing named declarations. Local functions are allowed only directly in a
function, method, constructor, getter, or lambda body. A `fn` inside an `if`,
`while`, `for`, `match` arm, or another nested block is invalid; move it to the
direct callable body.

Arbitrary statements such as `if`, `for`, `match`, `defer`, or expression statements are not valid at top level. Put executable code inside a function such as `fn main() { ... }`.

## Variable Declarations

Immutable local binding:

```txt
value = 1
name Str = "Ada"
```

Mutable local binding:

```txt
var count = 0
var total Int = 10
```

The compiler warns when a local binding is declared with `var` but is never
reassigned. Use an ordinary immutable binding in that case. Mutating an object
referenced by a binding does not reassign the binding itself:

```txt
values = [1]
values.add(2) # `values` does not need `var`
```

Top-level immutable bindings are also supported:

```txt
seed Int = 1
private internalSeed Int = 0
```

Top-level mutable bindings are not allowed. Mutable module state must live
inside a named `object`, class instance, or function local.

Fields without initializers are only valid in class-like field declarations:

```txt
class Box {
    private var cached Int
    private label Str
}
```

`private` and `internal` fields in classes and named objects may infer their
type from an initializer:

```txt
class Box {
    private count = 0
    internal var hits = 0
}

object Greeter {
    private hello = "Hello"
}
```

Visible class fields, shape fields, union-variant fields, and object fields still require explicit field types.

## Assignment and Update

Reassignment:

```txt
count := count + 1
```

`=` is for bindings and initialization, including field initialization inside a
constructor; `:=` is for statement-level reassignment.

Compound assignment:

```txt
count += 1
count -= 1
count *= 2
count /= 2
count %= 2
```

Compound assignments are mutation operators despite containing `=`. They
require an existing mutable binding or mutable field, and they never introduce a
new binding.

Constructor field initialization:

```txt
this.value = value
```

Inside `new`, direct writes to fields use `=` even for `var` fields or fields
that already have defaults. Constructor initialization should use `this.field`
because a bare `name = value` statement is a local binding. `:=` and compound
assignment are for post-construction mutation. Field reads and reassignments may
be bare when no local binding with the same name is in scope; use `this.field`
when a parameter/local shadows the field or when explicit receiver access reads
better.

Receiver field scope rules:

- Parameters may shadow receiver fields.
- Local bindings may not shadow parameters.
- Local bindings may not shadow receiver fields.
- Local bindings may not shadow another live local binding.
- Local bindings in disjoint scopes may reuse the same name.
- Unqualified field access is allowed only when no parameter/local with that name is in scope.
- `this.field` is always available inside instance methods and constructors.

Member reassignment:

```txt
count := count + 1
this.count := this.count + 1
```

Index assignment:

```txt
values[0] := 1
values[1] := values[0] + 4
```

Bracket access and assignment are unsafe operations supported by `Vector[T]`
and `Array[T]`; an invalid index panics. `LinkedList[T]` deliberately does not
support brackets because indexed traversal is linear.

Tuples support zero-based, read-only bracket access with a compile-time integer
literal. The compiler checks the bound and returns the exact element type:

```txt
pair (Int, Str) = (7, "seven")
number Int = pair[0]
text Str = pair[1]
```

A dynamic index such as `pair[index]`, a negative index, or an out-of-bounds
literal is rejected during compilation. Tuple indexed assignment is not
supported because tuples are immutable.

Vector and string slicing use a half-open range: the start is included and the
end is excluded. Either bound may be omitted:

```txt
prefix = values[:5]      # values.slice(0, 5)
middle = values[1:5]     # values.slice(1, 5)
suffix = values[5:]      # values.slice(5)
copy = values[:]         # values.slice()
text = "lume"
prefixText = text[:2]    # text.slice(0, 2)
```

A vector slice returns a fresh shallow `Vector`. A string slice selects text
by Unicode-scalar index. Both evaluate the receiver once. Bounds must satisfy
`0 <= start <= end <= value.size`; an invalid range panics. Slice brackets are
available on `Vector` and `Str`; step syntax such as `values[1:5:2]` is not
supported. At expression start, `[]` remains the contextual empty vector/map
literal; `[:]` is meaningful only after a sliceable expression.

Shape copying and composition use field spreads:

```txt
updated = Amount {
    ...value
    age: 42
    name: "Bob"
}

patch = { age: 43 }
updated2 = Amount {
    ...value
    ...patch
    age: patch.age
}
```

An expected shape target supplies field-specific context to replacement values:

```txt
cleared Batch = {
    ...batch
    items: []
    position: new(0, 0)
}
```

Here `items` is checked as `[Int]` and `position` receives the concrete `Point`
target from `Batch`. Without an expected shape target, spread construction
infers a fresh anonymous shape from the resulting fields.

The first spread never implicitly selects the result type. Name the target when
the result must retain a named shape; omit it when a fresh anonymous schema is
intended:

```txt
named = Event { ...event, gender: 5 } # Event
anonymous = { ...event, gender: 5 }  # inferred anonymous shape
```

```txt
copy = { ...value }

extended = {
    ...value
    location: "New York"
}

merged = {
    ...namePart
    ...agePart
}

selected = {
    ...point
    ...dot
    x: point.x
}

layered = {
    ...defaults
    ...environment
    ...commandLine
    host: commandLine.host
    port: commandLine.port
}
```

Spread entries copy fields from a class, shape, or anonymous-shape value.
Without a concrete expected shape target they produce a new anonymous shape;
with one, they construct that target. Ordinary spreads are collision-protected.
The compiler checks the complete literal, and every resulting field must have
one unambiguous final provider. A field has a final provider when it comes from
only one source or an explicit `field: value` selects it.

An explicit field resolves that field regardless of whether it appears before
or after the colliding spreads. Duplicate explicit fields remain invalid. This
strict rule prevents newly added source fields from silently changing an
existing merge: a new overlap requires another explicitly named winner.

For example, `{ ...point, ...dot }` is invalid when both values provide `x`.
Use `{ ...point, ...dot, x: point.x }` or
`{ ...point, ...dot, x: dot.x }` to select the intended value.

Classes are not copy-updated implicitly. A class that needs copy-style behavior
should expose an explicit method:

```txt
updated = account.withBalance(42)
```

## Construction

This section defines target selection and brace interpretation for every
construction expression. Class input contracts are defined once under
[Constructors](#constructors).

### Brace classification

Braces carry several meanings. Classification is syntactic and uses the tokens
before the braces and the first entry inside them:

```txt
{ field: value }                 # shape construction, or directly typed class initializer
{ ...source }                    # same target rules; spread supplies named inputs
{ expression }                   # block expression
{}                               # empty construction; target required
Type { field: value }            # named field construction or union payload
Type { field }                   # named construction with field punning
call { x => ... }                # trailing lambda
object { field Type = value; fn method() Type = value }
object with Interface { field Type = value; fn method() Type = value }
new(value, other)                # positional construction; class target comes from declaration type
```

`new` accepts parentheses, not braces. Named-field construction uses bare
braces in a directly typed declaration or an explicit `Type { ... }` target.

A single-expression brace such as `{ value }` is a block, not an anonymous
shape. Write `{ value: value }` or `Type { value }` for construction. Unit values use `()`.
Braces required by declarations and control-flow constructs remain body
delimiters:

```txt
class Marker {}
fn noop() {}
fn noop2() = ()
fn invalid() = {}            # error: construction, not Unit
fn make() EmptyUser = EmptyUser {} # explicit class construction
```

A leading labeled field or spread selects construction; otherwise bare braces
select a block. An explicit lambda head after a callee takes precedence over
field construction. Commas appearing later inside a block do not reclassify it:

```txt
result = {
    left, right = 1, 2
    left + right
}

consume { value =>
    left, right = 1, 2
    value + left + right
}
```

The same rule applies after a callable-body `=`, lambda `=>`, match-case `=>`,
and `yield`:

```txt
fn origin() Point = { x: 0, y: 0 }
mapper = value => { x: value, y: 0 }

point Point = match ready {
    case true => { x: 1, y: 2 }
    case false => { ...fallback }
}

points = for value <- values yield {
    x: value
    y: 0
}
```

### Target selection

An explicitly typed binding or stored-field declaration may supply a class
construction target to its direct initializer. This is declaration shorthand:
`user User = { name: "Ada" }` invokes the same constructor as
`user User = User { name: "Ada" }`. Constructor inputs, visibility, defaults,
and execution are unchanged. Transparent parentheses do not change this rule.

At other sites, a class construction must name the class. Bare fields can still
use an expected named or anonymous shape schema, or infer an anonymous shape
when their fields supply the schema:

```txt
point Point = {
    x: 10
    y: 20
}

user User = {
    name: "Ada"
    age: 42
}

anonymous = {
    x: 10
    y: 20
}

copy = { ...source }

nothing Unit = ()          # Unit value
user EmptyUser = {}        # direct declaration; ordinary zero-input constructor
names [Str] = []           # empty Vector literal

empty = {}                 # error: no construction target
```

Empty braces require a concrete target. A directly typed declaration may supply
a class or concrete collection; other expression sites may supply a shape.
The target's normal zero-input construction rules apply. Braces never produce
`Unit`; write `()` for Unit. `Any`, an interface, a union, or no expected type
does not identify an empty construction target:

```txt
unknown Any = {}       # error: Any is not a concrete target
nothing Unit = {}      # error: write () for Unit
empty {} = {}          # explicit empty structural target
point { x Int } = {}   # error: required field x is missing
```

An exact empty direct callable body produces `Unit` because the braces delimit
the callable body rather than an expression. An `=` body must use `()` when it
produces Unit:

```txt
fn noop() {}
fn noop2() = ()
fn invalid() = {} # error: empty construction has no target
```

An explicit return type supplies shape context, but does not select a class
constructor. Name the class in a return expression:

```txt
fn createCache() Cache = Cache {} # construct Cache explicitly
fn invalidCache() Cache = {}      # error: not a directly typed declaration
fn createCache() Cache {}   # error: empty Unit body does not return Cache
```

Shape context flows from typed bindings, return types, indexed assignments, and
known function parameters. Class targets do not flow through those expressions:

```txt
fn makePoint(x Int, y Int) Point = {
    x: x
    y: y
}

rollups[key] := {
    count: 0
    total: 0
}

save(User { name: "Ada", age: 42 })
save({ name: "Ada", age: 42 }) # invalid when save expects a class
```

Expected input types still flow into nested shape construction. A nested class
construction must name its own target, even inside a directly typed initializer:

```txt
class Person {
    name Str
    age Int
}

class Team {
    leader Person
}

team Team = {
    leader: Person {
        name: "Ada"
        age: 10
    }
}
```

Field punning is ambiguous inside bare braces because `{ x }` is a block.
Write a named target to use punning. A punned field `x` means `x: x` and is
matched by name, never by position:

```txt
point = Point { x, y }
user = User { name, age }
anonymous = { x: x, y: y }
empty {} = {}
```

A nonempty construction without a target infers an anonymous shape from its
fields. An inferred shape may widen to `Any`, but does not implicitly implement
an interface or choose a nominal union alternative:

```txt
value Any = { x: x, y: y }                 # anonymous shape widened to Any
value Printable = { x: x, y: y }           # invalid
value Success | Failure = { message: text } # invalid: no nominal alternative is chosen
```

Expected types continue through parentheses and into corresponding tuple
elements. Once a `for ... yield` source has established its collection family,
the expected result supplies the yielded element or success type. Context does
not choose the source family:

```txt
grouped [Str] = ([])
pair (Point, Point) = (new(1, 2), new(3, 4))
points [Point] = for value <- [1, 2] yield new(value, 0)
rows [[Int]] = for value <- [1, 2] yield []
```

Omitted construction inputs use their declared field or parameter defaults.
Otherwise the input must be supplied explicitly; a primitive, optional, or
collection field type does not implicitly supply a value:

```txt
shape Person {
    name Str = "Alex"
    family Str
    nickname Str?
}

person Person = { family: "", nickname: None } # preserves name == "Alex"
missing Person = {} # invalid: family and nickname must be supplied
```

Overload resolution first uses argument count, argument names, and the ordinary
types of independently typed argument expressions. Contextual shape construction may
then use a parameter type only when one best overload remains. It never breaks a
remaining tie between concrete targets:

```txt
class Saver {
    fn save(user User) = ()
    fn save(admin Admin) = ()
}

saver.save({ name: "Ada" }) # invalid: class target must be named
saver.save(User { name: "Ada" }) # explicit and valid
```

Other arguments select an overload, but do not make implicit class construction
available:

```txt
class Saver {
    fn save(tag Int, user User) = ()
    fn save(tag Str, admin Admin) = ()
}

saver.save(1, User { name: "Ada" }) # valid: explicit class construction
```

The target can always be named explicitly. `Type { ... }` is named-field
construction and supports punning:

```txt
point = Point { x, y }
user = User { name, age }

point = Point { x }          # valid: punned identifier means `x: x`
point = Point { makeX() }    # invalid: arbitrary expressions need a field label
```

Qualification and explicit generic arguments do not change named-field
construction. Only the final path segment names the type; preceding segments
may be lowercase module aliases:

```txt
point = models.Point { x, y }
nested = Outer.Point { x, y }
box = Box[Int] { value }
qualifiedBox = models.Box[Int] { value }
aliased = ModelPoint { x, y }
```

Name resolution verifies that the complete target denotes a constructible type;
qualification and explicit generic arguments do not alter that decision.

Classifying leading braces selects the first expression; it does not terminate
the surrounding expression body. In callable bodies, lambdas, and match cases,
construction and ordinary block expressions continue through normal postfix and
infix parsing:

```txt
fn readX() Int = { x: 1 }.x
fn answer() Int = { 40 } + 2
fn render() Str = { 42 }.toStr()

fn choose(flag Bool) Int = match flag {
    case true => { 40 } + 2
    case false => 0
}
```

A bare block with no following operation remains a block body, and a direct
callable body without `=` remains unchanged:

```txt
fn calculation() Int = { 40 }

fn procedure() {
    println("done")
}
```

Class construction uses a named constructor or the direct-declaration shorthand
defined above. Assigning an already-created structural value remains ordinary
assignment and never invokes a class constructor:

```txt
user User = { name: "Ada" }     # valid: directly typed declaration
other = User { name: "Grace" }  # valid: target is named explicitly

data = { name: "Ada" }
user User = data             # invalid: a shape does not become a class
```

Parentheses are for positional construction and calls:

```txt
user User = User("Ada", 10)
maybe = Some(5)
```

`new(...)` uses a known positional input order. A class target must come from
the direct declaration's explicit type; a shape target may come from ordinary
expected-type propagation:

```txt
worker Worker = new("Ada", 42)
point { x Int, y Int } = new(10, 20)
save(new("Ada", 42)) # invalid when save expects a class; use User("Ada", 42)
```

Positional `new(...)` cannot invent field names and does not infer an anonymous
shape. A named shape uses declaration order; an explicit
anonymous shape uses the schema's written field order. Positional `new(...)` is
rejected without such a target and cannot target an interface, `Any`, union, or
unconstrained type parameter.

Single-payload declared-union alternatives conventionally use parenthesized
construction:

```txt
maybe = Some(5)
```

Object alternatives are values, not calls. Their names may be bare or qualified:

```txt
none = None
```

`shape` is not an expression keyword. It remains available for named shape
declarations and shape alternatives inside declared unions. Expression-level
`shape { ... }`, `shape {}`, and
`shape with Interface { ... }` are invalid. Use field braces with an appropriate
target, and `object with Interface { ... }` for interface implementations.

### Shape conversion

Construction can project a wider shape by visible field name. This includes
expected types flowing through generic callbacks such as `Option.map`. Given
`StoredRollup` with all `Rollup` fields plus additional fields, these forms all
construct the same narrower `Rollup` value:

```txt
fn named() Rollup? = source().map(r => Rollup { ...r })
fn fieldBraces() Rollup? = source().map(r => { ...r })
```

`Rollup { ...r }` names the target directly. Bare field braces obtain `Rollup`
from the callback's expected return type. In each case,
required target fields must exist with assignable types; extra source fields
are discarded rather than copied into the narrower result.

Dropping fields from an existing shape requires explicit construction. Either
name the target directly or supply it through an expected type:

```txt
stored = StoredRollup { total: 7, label: "week", internalId: 99 }
implicit Rollup = stored        # error: assignment cannot discard internalId
rollup = Rollup { ...stored }   # explicit target
contextual Rollup = { ...stored } # expected target

rollup.total       # valid
rollup.internalId  # error: not present in Rollup
rollup.runtimeType # Rollup
```

Projection is a shallow copy. Field bindings are copied into the new shape;
nested classes and mutable collections retain their existing references. The
source value itself is unchanged.

Structural assignment requires the same complete field-name set, with assignable
field types. Field order and shape declaration names may differ. It neither
drops extra fields nor creates missing ones. A target field's construction
default is used only during explicit construction:

```txt
shape Small { x Int }
shape Full { x Int, y Int = 42 }

source = Small(1)
target Full = source        # invalid: source does not provide y
target = Full { ...source } # valid: construction supplies y = 42
```

Class-to-shape conversion is also explicit: construct the target shape with
`{ ...instance }`, using only visible class fields. Shape values satisfy only
interfaces declared through their `with` bounds; conversion through an
intermediate shape does not make a class implement that interface. A shape does
not implicitly become a class, and tuples do not convert to shapes or classes.
Use the target's ordinary construction syntax for those boundaries.

An anonymous shape literal can still be supplied as an ordinary call argument,
for example `describe({ name: "Cara", age: 14 })`, when the parameter provides
the expected shape schema.

Parameter passing, returns, and collection storage also reject implicit field
dropping. Use explicit construction at each such boundary. A projected value has
no hidden source shape and cannot later be narrowed back to it:

```txt
original = Point3D(1, 2, 3)
point Point = { ...original }
point.z # error: Point does not expose z

match point {
    case Point3D { z } => println(z) # does not match
    case _ => println(point.runtimeType.name !) # Point
}
```

Spreading a projected value sees only the fields retained by that value.
Every explicit construction entry must name an accepted field or constructor
input, so likely misspellings are rejected:

```txt
larger = { x: 1, y: 2, yy: 3 }
point Point = { ...larger }       # valid: `yy` is projected away

point Point = {
    x: 1
    y: 2
    yy: 3                         # invalid: no `yy` construction input
}

anonymous { x Int, y Int } = {
    x: 1
    y: 2
    yy: 3                         # invalid for anonymous targets too
}
```

This restriction applies equally to named and anonymous target schemas. It
checks only explicitly written construction entries. A wider source supplied
through a spread may provide extra fields that construction discards; assigning
the wider value directly is not a projection operation.

A member expression in a construction entry must have an explicit field label:

```txt
fn selected() Rollup? = source().map(r => Rollup {
    total: r.total
    label: r.label
})
```

Only bare identifiers support field punning. Forms such as
`Rollup { r.total }` is invalid;
write `total: r.total`. This keeps the constructed field name explicit when the
value comes from member access. Other unlabeled expressions also remain invalid
inside construction braces.

Anonymous behavior uses `object with`:

```txt
value = object with Printable {
    x Int = 10

    fn print() = println(x)
}
```

`object { ... }` and `object with Interface { ... }` synthesize anonymous
nominal object implementations. These forms determine their own concrete type;
they are not constructor calls.

Anonymous shape fields may infer their type from the initializer:

```txt
a = 1
b = {
    count: a
}
```

Fields in construction braces may be separated by commas, newlines, or both:

```txt
user = { name: "Ada",
    age: 10
}
```

Anonymous shape type:

```txt
fn describe(user { name Str, age Int }) Str =
    user.name + " is " + user.age

fn project(user { name Str, age Int }) { name Str } =
    { name: user.name }
```

Anonymous shape types in parameters, return types, fields, and local bindings
use bare braces. The `shape` prefix is not valid in those inline type positions.

Anonymous shape schemas cannot be named with `type`:

```txt
type Result = { x Str } # invalid
```

Use a named shape declaration when the schema needs a reusable name.

A named shape uses a shape declaration:

```txt
shape Session {
    start Int
    end Int

    fn duration() Int = this.end - this.start
}

session = Session(10, 20)
```

Every named declaration kind has one declaration form:

```txt
class A { ... }
interface B { ... }
shape C { ... }
object D { ... }
annotation E { ... }
```

Declaration-valued aliases are not supported. For example, these are invalid:

```txt
type A = class { ... }
type B = interface { ... }
type C = shape { ... }
type D = object { ... }
type E = annotation { ... }
```

Use `type` for transparent aliases such as `type UserId = Int`,
`type Users = [User]`, and `type Handler = fn(Request) Response`.

Declaration keywords may follow `=` only as named alternatives of a declared
union, for example:

```txt
type Outcome =
    class Success { value Str }
    | shape Failure { message Str }
    | object Cancelled {}
```

A declared union requires at least two alternatives. Each alternative supplies
its own name; the union name does not stand in for an omitted alternative name.

`shape` is not a construction expression. Anonymous structural values use
labeled/spread field braces. Positional construction
requires an existing concrete target, written as `Point(...)` or supplied by a
unique expected type to `new(...)`.

Tuples do not construct shapes or classes. Class construction follows the
target-selection rules in [Construction](#construction): a directly typed
declaration supplies the target, or construction names the class explicitly.

```txt
user User = { name: "Ada", age: 10 }
person Person = Person("Ben", 12, "NYC")
profile MixedProfile = {
    name: "Liam"
    age: 8
}
tail HiddenTail = new("Ada", 4)
settings Settings = {}
```

Named shapes are data-only structural field views:
- fields are read-only; they are public by default and may be `internal` or `private`
- fields are declared in the `shape` body
- methods are declared directly in the `shape` body
- custom `new` constructors are not allowed
- shapes may declare interface bounds with `shape Name with Interface`
- brace field construction uses `ShapeName { field: value }`
- positional construction uses `ShapeName(...)`

Shapes are shallowly immutable: their field bindings cannot be replaced, but a
value reached through a field keeps its own mutability rules. Read-only fields
do not imply deeply immutable values or pure methods:

```txt
shape Batch {
    items [Int]
}

batch Batch = Batch([1])
otherItems = [2]

batch.items := otherItems # error: `items` is a read-only field
batch.items.add(42)        # valid: Vector remains mutable
```

```txt
shape Point {
    x Int
    y Int
    fn sum() Int = this.x + this.y
}

interface Named {
    fn label() Str
}

shape NamedPoint with Named {
    x Int
    y Int
    fn label() Str = this.x + "," + this.y
}

origin = Point(0, 0)
named = Point { x: 3, y: 4 }
positional Point = Point(5, 6)
```

Class and shape call sites use the expression model in
[Construction](#construction). Runtime-backed collections such as `Vector`,
`Map`, `Array`, `LinkedList`, and `Set` use ordinary class construction;
`Range(...)` is a stdlib factory. Class input contracts are defined under
[Constructors](#constructors).

```txt
class Holder {
    payload { x Int }
}

payload = { x: 7 }
fromValue = Holder(payload)     # one positional shape argument
fromLiteral = Holder({ x: 7 }) # one positional shape argument
named = Holder { payload }      # one named input using field punning
```

### Shape equality

Shape equality is structural across shape declarations:

- a shape derives `Eq` only when every stored field is public and its type satisfies `Eq`
- a shape with an `internal` or `private` field does not derive equality, even when that field's type satisfies `Eq`
- a shape that cannot derive equality remains a valid data type; only operations requiring `Eq` are rejected
- such a shape may declare `with Eq[ShapeName]` and implement `equals(other ShapeName)` explicitly
- comparing two implicitly equality-capable shapes with `==`, `!=`, or `equals(...)` requires the same complete set of field names and normalized field types
- field declaration order may differ
- the right operand is converted to the left operand's shape by field name, then ordinary value equality is applied
- neither equality nor ordinary assignment ignores extra fields
- width-compatible shapes must first be projected through explicit construction, such as `Point { ...value }` or `point Point = { ...value }`
- generated Java for implicit shape equality compares fields through their equality contracts; hash inputs are ordered by field name so declaration order does not change the hash

```txt
shape Point { x Int, y Int }
shape Position { y Int, x Int }
shape Point3D { x Int, y Int, z Int }

Point(1, 2) == Position(2, 1) # true: fields match by name
Point(1, 2) == Point3D(1, 2, 3) # error: schemas differ

point3d = Point3D(1, 2, 3)
point2d Point = { ...point3d }
point2d.runtimeType.name ! # Point
point2d == Point(1, 2)     # true
point2d is Point3D         # false: z was discarded
```

Other equality domains are nominal. The operands must have the same normalized
type. Classes may use equality only when they explicitly implement
`Eq[ClassName]`; interface values require a compatible explicit `Eq` contract.
Different classes are not directly comparable. Values widened to `Any` must be
narrowed before comparison.

| Operands | `==` / `!=` |
| --- | --- |
| same shape schema, with derived `Eq` on both sides | field equality |
| different shape names, same schema | field equality by name |
| width-compatible shape schemas | error; project to a common narrower shape first |
| class and shape | error; project explicitly before erasure |
| same class with `Eq[Class]` | declared class equality |
| different classes | error |
| `Any` and a typed value | error; narrow first |
| `Any` and `Any` | error; narrow first |
| interface values | requires an explicit compatible `Eq` domain |

Every equality path uses the same contract recursively. Shape fields, tuple
items, union payloads, `Set` membership and deduplication, and `Map` keys invoke
the participating type's declared equality. Collections never replace a
class's `equals` method with direct comparison of its stored fields.

`Hashed[T]` extends `Eq[T]` and declares `hash() Int`. Equal values must return
the same hash. A shape derives `Eq` structurally only under the public-field
rule above, and derives `Hashed[Shape]` only when it derives `Eq` and every
field type is hashable. A shape with an explicit `Eq` implementation must also
implement `Hashed` explicitly if it is to be hashable, because a structural
hash might not match its custom equality:

```txt
interface Eq[T] {
    fn equals(other T) Bool
}

interface Hashed[T] with Eq[T] {
    fn hash() Int
}

class Map[K with Hashed[K], V] {
    # ...
}
```

- primitives and singleton object values are intrinsically hashable
- a tuple derives `Eq` when every item type satisfies `Eq`, and derives `Hashed` when every item type satisfies `Hashed`
- a declared union derives `Hashed` only when every shared field and every payload field of every alternative is hashable; zero-payload object alternatives are always safe
- nested shapes participate through their own derived or explicit equality contracts; the outer shape does not inspect class storage
- nested shapes are hashable when their own fields are recursively hashable
- a class is hashable only when it explicitly implements `Hashed[ClassName]`, including `equals` and `hash`
- a type parameter is hashable only when it has a `Hashed[T]` bound
- interfaces, functions, `Any`, and arbitrary classes do not implicitly satisfy `Hashed`

Hash derivation is separate from shallow field immutability. It establishes
that each field type supplies compatible equality and hashing operations; it
does not freeze reachable values or guarantee that user-defined mutable hashed
objects retain the same hash after mutation.

```txt
class StableId with Hashed[StableId] {
    value Int

    fn equals(other StableId) Bool = this.value == other.value
    fn hash() Int = this.value
}

shape CacheKey {
    id StableId
    version Int
}

fn cache[T with Hashed[T]](key T) = ()

cache(CacheKey(StableId(1), 2))

pair = (StableId(1), 2)
cache(pair)

type LookupKey =
    class Named { value Str }
    | object Default {}

keys [LookupKey: Int] = [LookupKey.Named("primary"): 1]
```

`Map[K, V]` (normally written `[K: V]`) requires `K` to satisfy `Hashed[K]`.
This makes semantic equality and compatible hashing part of the key type's
public contract, regardless of the storage strategy used by a particular
runtime. `Map.size`, `Map.isEmpty`, and `Map.nonEmpty` are read-only getters.

```txt
shape Point {
    x Int
    label Str
}

shape ReorderedPoint {
    label Str
    x Int
}

same = Point(1, "one") == ReorderedPoint("one", 1) # true
```

Examples:

```txt
shape Point {
    x Int
    y Int
}

class Pixel {
    x Int
    y Int
}

point Point = Point(1, 2)              # explicit named-shape positional construction
contextual Point = new(1, 2)           # contextual named-shape positional construction
anon = { x: 1, y: 2 }                  # anonymous structural construction
pixel = Pixel { x: 1, y: 2 }           # explicitly named class construction
fromClass Point = { ...pixel }         # explicit class -> shape snapshot
backToClass Pixel = Pixel { ...fromClass } # normal class construction
named Point = { x: 1, y: 2 }           # contextual named-shape construction

user User = ("Ada", 10)                # invalid: tuple -> class
point Point = (1, 2)                   # invalid: tuple -> named shape
anon { x Int, y Int } = new(1, 2)      # x = 1, y = 2 from schema order
reversed { y Int, x Int } = new(1, 2)  # y = 1, x = 2
unknown = new(1, 2)                    # invalid: no concrete expected target
user User = { name: "Ada", age: 10 }     # directly typed class construction
empty = {}                             # invalid: no construction target
emptyShape {} = {}                     # explicit empty anonymous shape
nothing Unit = ()                      # explicit Unit value
```

Anonymous shape field types come from the surrounding declaration:

```txt
user { name Str, age Int } = {
    name: "Ada"
    age: 42
}
```

Explicitly labeled construction fields use `field: value`; a bare identifier
uses field punning and means `field: field`. The combined `field Type: value`
form is invalid. Put the anonymous shape type on the binding, parameter, or
return value, or introduce a named `shape` declaration.

## Functions and Methods

`fn` declares top-level functions, local functions, and methods. `get` declares
getters, and `new` declares constructors.

After `fn`, a callable name or operator introduces a declaration; `(` introduces
a function type. Consecutive interface signatures remain separate declarations,
including when a signature omits its `Unit` return type:

```txt
interface Worker {
    fn start()
    fn status() Str
    fn createCallback() fn() Str
}
```

```txt
fn greet(name Str) Str = "hello, " + name
```

Function-valued bindings carry the explicit `fn` type marker, as in
`mapper fn(Int) Int`. Whitespace between `fn` and the parameter list is
insignificant, so `fn (Int) Int` is equivalent; `fn(Int) Int` is the canonical
spelling.

Expression-bodied function:

```txt
fn greet(name Str) Str = "hello, " + name
```

Block-bodied function:

```txt
fn add(left Int, right Int) Int {
    return left + right
}

fn addWithEquals(left Int, right Int) Int = {
    return left + right
}
```

Callable block bodies may include `=` or omit it. Expression-bodied callables
still use `=`.

When the return type is omitted, the callable returns `Unit` regardless of its
body spelling:

```txt
fn reset() {
    this.value := 0
}

private fn addEmbeddingLine(lines [Str], label Str, value Str?) {
    if let text <- value {
        lines.add(label + ": " + text)
    }
}

fn announce() = println("ready")

fn isMissing(value Int?) Bool = value is None
```

The compiler does not infer a named function or method's return type from its
body. A missing annotation always means `Unit`; any callable that produces a
different value must declare that return type. This keeps signatures stable
when their bodies change. The `=` token selects an expression-style body but
does not enable return-type inference.

Prefer omitting `Unit` in named declarations, although writing it explicitly
is valid. Function types spell out the return type, as in `fn() Unit` for a
callback that returns no useful value. See the
[runnable example](examples/interface_unit_returns.lum) for both forms.

### Getters

Methods use `fn` and getters use `get`. A method always has a parameter list,
including an empty `()`, while a getter has no parameter list:

```txt
fn coordinates() (Int, Int) = (x, y)  # method returning a tuple
get coordinates (Int, Int) = (x, y)    # getter returning a tuple

fn values() [Int] = items             # method returning a vector
get values [Int] = items               # getter returning a vector

fn callback() fn() Int = action       # method returning a function
get callback fn() Int = action         # getter returning a function
```

`get` is contextual:

- At the start of a member declaration inside a class, interface, object, or
  `ext` block, `get` always starts a getter.
- `fn get(...)` remains a method named `get`, because the declaration starts
  with `fn`.
- A field cannot be named `get`. A field-shaped declaration such as
  `get Int = 1` reports `get starts a getter; a field cannot be named get`.
- Everywhere else, including locals, parameters, named argument labels, method
  names after `fn`, member access after `.`, and pattern bindings, `get` is an
  ordinary identifier.

Getters use the ordinary type grammar, including bracket collection shorthand
and anonymous shape types:

```txt
get counts [Str: Int] = counters
get rows [[Int]] = nestedRows
get optionalValues [Int?] = values
get callbacks [fn(Int) Int] = handlers

interface Positioned {
    get position { x Int, y Int }
}
```

The keyword makes bracket-leading return types unambiguous. A bracket touching
a method name begins a generic clause; after a getter name it is the return
type:

```txt
fn map[T](value T) T = value          # generic method
get values [Int] = items               # getter returning Vector[Int]
```

Horizontal whitespace before a function or method parameter list is
insignificant. The formatter removes it and uses the touching form as canonical
style:

```txt
fn calculate(input Int) Int = input
fn convert[T](input T) T = input

fn calculate (input Int) Int = input  # valid; formats as calculate(...)
fn convert[T] (input T) T = input     # valid; formats as convert[T](...)
```

Getters are read through ordinary member access and still lower to
zero-argument methods at runtime:

```txt
class Account {
    name Str
    balance Int

    get displayName Str = this.name

    get isPositive Bool {
        current = this.balance
        current > 0
    }
}

account Account = Account("Cash", 25)
println(account.displayName, account.isPositive)
```

Inside the declaring type, a getter may also be read through the implicit
receiver:

```txt
get summary Str = displayName + ": " + this.balance.toStr()
```

Getter rules:

- getters are declared with `get`; `fn` always declares a method
- getters require an explicit return type
- getters cannot return `Unit`; use a method for behavior that does not produce
  a value
- getters have no parameter list and are accessed without parentheses
- getters cannot declare type parameters or generic conditions
- getters may declare local bindings
- direct mutation of class or shape fields is rejected, including indexed
  mutation rooted in a field
- a non-function getter value cannot be called; `value.getter()` is valid only
  when `getter` returns a function, in which case member access reads the getter
  and `()` invokes that returned function

Getters may be declared by classes, shapes, interfaces, mixins, objects, and
extension blocks. The current compiler enforces direct read-only field access. Proving
that a getter is transitively read-only requires following aliases, called
methods, callbacks, interface dispatch, and foreign calls. That is a separate
effect-analysis subsystem, not a local scan for assignment statements. Effect
information can remain compiler-internal initially; user-facing effect syntax
is a separate design decision.

An argument list after getter access never invokes the getter itself. It calls
the value returned by the getter, so function-valued getters compose normally:

```txt
class Factory {
    get creator fn() Int = () => 42
}

answer = Factory().creator() # read `creator`, then call the returned function
```

Generic function:

```txt
fn id[T](value T) T = value
```

Generic clauses:

```txt
fn identity[T](value T) T = value

fn invoke[T with Callable](value T) =
    value.call()

class Merger[L, R] {
    fn merge[when L = R]() L =
        ...
}

class Context[GlobalT, GlobalR] {
    fn something[
        LocalT with Callable,
        LocalR
        when GlobalT with Callable,
             LocalR = GlobalR
    ](value LocalT) GlobalT =
        ...
}
```

A direct bound stays attached to a type parameter declared by that clause:
`T with Callable`. Conditions involving multiple parameters or an enclosing
type parameter follow one `when`, inside the same brackets.

Rules:

- ordinary local type parameters use `T`
- a local parameter may carry a direct interface bound: `T with Callable`
- `when` introduces broader bound and exact-type equality conditions
- a clause contains at most one `when`; separate its conditions with commas
- write `[when L with Callable, L = R]`, not multiple `when` keywords
- a bound condition's left side must be a local or enclosing type parameter
- bounds must name interfaces
- `L = R` requires both sides to resolve to exactly the same type
- conditions are checked after explicit type arguments and argument inference

Generic type declarations use the same direct-bound and `when` rules. A use of
the resulting type must satisfy its conditions:

```txt
class Box[T with Callable] {
    value T
}

box Box[Action] = Box { value: Action {} }
```

The core `Either[L, R]` uses an owner equality condition for `merge`:

```txt
merge[when L = R]() L

left Either[Str, Str] = Left("problem")
value Str = left.merge()
```

`merge` is unavailable when the left and right types differ.

### Generic Runtime Metadata

Runtime type metadata is available for ordinary generic parameters:

```txt
fn metadata[T]() Type[T] = typeOf[T]

fn decode[T](text Str) Result[T, Str] = Json.decode[T](text)

fn loadRows[T](text Str) Result[[T], Str] = decode[[T]](text)

class Repository[T] {
    fn load(text Str) Result[T, Str] = decode[T](text)
}

userType = metadata[User]()
userTypeFromContext Type[User] = metadata()
repository = Repository[User]()
```

Lume passes the metadata through generic calls and keeps it on generic class
and shape instances. A type argument can be supplied explicitly or inferred;
if the compiler cannot determine it, write it explicitly.

`typeOf[T]` describes the selected type argument, not the concrete runtime
type of a value. If `T` is an interface, `typeOf[T]` describes the interface.
Use `value.runtimeType` to inspect the value's concrete type.

At a Java boundary, an erased Java type argument cannot provide this
metadata automatically. Java callers that need Lume generic metadata must
supply descriptors or call a Lume adapter with a known type argument.

Bracket application is resolved from the expression before the brackets, not
from the presence of a following call. A generic function, method, or type uses
the brackets as explicit type arguments. An indexable value uses them as an
index or key expression. Parentheses then invoke whichever callable value that
operation produces:

```txt
metadata[User]()       # explicit generic call
entries["a"]           # indexing
handlers[key]()        # index, then call the selected function value
service.handlers[key]() # read a getter, index its result, then call it
```

The receiver and the bracket contents are resolved semantically. A type name is
a type argument only when the receiver supports generic application; a value
such as `typeOf[User]` remains an ordinary index expression when the receiver is
indexable. Getter-local type parameters are not supported, so a non-generic
getter returning a collection is always read before its result is indexed.

Generic types follow the same explicit-or-inferred construction rule. A
constructor invocation may provide every type argument, or omit the complete
type-argument list and let Lume infer it from constructor arguments and the
expected type:

```txt
users Vector[User] = Vector()          # User comes from the expected type
lookup Map[Str, User] = Map()          # both arguments come from the expected type
result Result[Int, Error] = Ok(42)     # remaining context determines Error
box Box[Str] = Box("hello")            # Str agrees with the argument and context

explicitSet = Set[Str]()
explicitMap = Map[Str, User]()
explicitNames = [Str]()                  # equivalent to Vector[Str]()
explicitCounts = [Str: Int]()           # equivalent to Map[Str, Int]()
inferredBox = Box("hello")
contextualBox Box[Str] = new("hello")  # new infers the complete target type
contextualSet Set[Str] = new()
```

Vector and map type shorthand can be used directly as an explicit constructor
target when followed by a call:

```txt
[Str]()          # empty Vector[Str]
[Str: Int]()     # empty Map[Str, Int]
[[Str]]()        # empty Vector[Vector[Str]]
[Str: [Int]]()   # empty Map[Str, Vector[Int]]
```

The parentheses are required. In expression position, bare `[Str]` is not an
empty constructor; bracket expressions without `()` retain their ordinary
literal and type-context meanings. This keeps nested forms unambiguous:
`[[Str]]()` is an empty nested vector, while `[[Str]()]` is a one-element vector
containing an empty `Vector[Str]`.

Generic type arguments are invariant by default. An existing `Container[A]`
value cannot be assigned to `Container[B]` merely because `A` is assignable to
`B`; the wider alias could otherwise write a `B` into storage that still has an
`A` view:

```txt
integers [Int] = [1]
arbitrary [Any] = integers # invalid: both names would share mutable storage
```

Fresh construction is different because the expected type determines the new
storage contract:

```txt
arbitrary [Any] = [1] # valid: constructs a new Vector[Any]
arbitrary.add("text")
```

User-defined generic types are also invariant unless the language gives them a
separate variance contract. The core read-only producer interfaces `Iterable`
and `Iterator`, and the immutable containers `Option`, `Result`, and `Either`,
are covariant. This permits read-only widening without widening a writable
collection:

```txt
integers [Int] = [1]
values Iterable[Any] = integers # valid: Iterable cannot insert values
```

An existential `_` remains a safe erasure target, such as `Vector[_]`, because
its captured element type cannot be used to write a concrete value.

Construction requires all generic arguments or none. Partial application and
existential placeholders are not constructor inference syntax:

```txt
Map[Str]()     # invalid: Map requires both K and V
Set[_]()       # invalid: omit [..] to infer, or provide a concrete type
Set[]()        # invalid: an explicit type-argument list cannot be empty
value = Set()  # invalid: neither arguments nor an expected type determine T
```

An empty generic constructor therefore needs either explicit arguments or an
expected type. Lume does not infer `Any` as a fallback:

```txt
names Set[Str] = Set()
names = Set[Str]()
anything Set[Any] = Set()
```

### Callable parameters

Function and method parameters may end with one variadic vector parameter. `vararg`
is written after the parameter type:

```txt
println(value [Str] vararg)
printf(format Str, value [Str] vararg)
```

The parameter is available as `[T]` inside the body, and call sites pass the
extra values positionally.

```txt
callable-parameter    = name Type [vararg] [= default]
constructor-parameter = name Type [vararg] [= default]
```

Rules:

- `vararg` is postfix-only: write `values [T] vararg`; `vararg values [T]` is invalid.
- A variadic parameter must have an explicit vector type `[T]`.
- Only the final parameter may be variadic.
- A parameter list may contain at most one variadic parameter.
- Defaults may appear anywhere in a parameter list.
- Positional arguments bind a contiguous declaration-order prefix.
- A positional call may stop only when every remaining parameter has a default.
- Named calls may omit defaulted parameters anywhere.
- Positional arguments never skip a parameter.
- A variadic parameter may have a default vector value, written after `vararg`.

The minimum positional arity is the position of the last required parameter.
If every parameter has a default, the minimum is zero:

| Declaration | Valid positional arities |
| --- | --- |
| `(default, required)` | 2 |
| `(required, default)` | 1, 2 |
| `(required, default, required)` | 3 |
| `(default, default)` | 0, 1, 2 |

```txt
fn connect(protocol Str = "https", host Str, port Int = 443) Connection = ...

connect("https", "example.com")
connect("https", "example.com", 8443)
connect(host = "example.com")
connect(host = "example.com", port = 8443)

# Invalid: the argument initializes protocol, leaving host unset.
# connect("example.com")
```

```txt
new(segments [Str] vararg = ["tmp"]) {
    this.segments = segments
}
```

Call sites may spread an existing vector into a variadic tail with `...`:

```txt
extra = ["beta", "gamma"]

describe("task", "alpha", ...extra, "omega")
```

Vector spreads are positional arguments for a `vararg` parameter. A vector
cannot supply fixed-arity inputs.

A statically known shape can instead expand into named arguments:

```txt
fn report(value Str, error Int, amount Decimal)

options = { error: 6, amount: 11d }
report(...{ value: "ready", error: 5, amount: 10d })
report("ready", ...options)
report("ready", 5, ...options)          # explicit error wins
report("ready", error = 5, ...options)  # explicit named error wins
report("ready", ...options, error = 5)  # same winner, different evaluation order
```

For calls containing shape spreads:

- Write positional inputs first. After the first named input or shape spread, explicit named inputs and shape spreads may be interleaved; no further positional inputs are allowed.
- Explicit inputs take precedence over fields supplied by any spread. Duplicate explicit inputs are errors.
- Two spreads supplying the same input conflict unless an explicit input chooses its value. Spread order never chooses a winner.
- Every expanded field must name an accepted parameter. Ordinary defaults fill omitted parameters; missing required inputs remain errors.
- Only named and anonymous shapes expand into named inputs, not classes, maps, `Any`, or unions. A function value without parameter names cannot accept named expansion.
- Known parameter types supply context to fresh inline shape fields, including empty collections and shape constructors. Class construction still requires an explicit class name at the call site.

An explicit input resolves overlapping spreads regardless of where it appears:

```txt
report("ready", ...options, ...{ error: 8 }, error = 5)
# Without the explicit error argument, the overlapping spreads are an error.
```

This expands function and method arguments, not positional constructor inputs.
Named construction retains its existing spread syntax, such as `User { ...data }`.

The receiver is evaluated first. Explicit argument expressions and spread sources
are then evaluated once, in written order, before their values are arranged into
parameter slots. A spread source is evaluated even when all its fields are
overridden. Function values are passed without invoking their bodies, including
when supplied through a shape spread.

### Explicit Deferred Work

Deferred work uses ordinary zero-argument function parameters. The caller
explicitly supplies a function; the implementation explicitly invokes it:

```txt
fn twice(value fn() Int) Int =
    value() + value()

twice { => calculate() }
twice(() => calculate())
```

`{ => expression }` is an ordinary [zero-argument lambda](#lambdas), not a special
argument mode. Ordinary values are never implicitly wrapped into callbacks.
Reading a function parameter obtains the function itself; forwarding it does
not invoke it:

```txt
fn inner(value fn() Int) Int = value()

fn outer(value fn() Int) Int =
    inner(value)
```

Callbacks are not memoized: invoking one twice executes its body twice. To
evaluate it once, bind its result explicitly:

```txt
fn cached(value fn() Int) Int {
    item = value()
    item + item
}
```

Normal callable boundaries apply. `return` exits the callback, `try` uses its
return contract, and loop jumps cannot escape it.

`Option.orElse`, `Result.orElse`, and `Either.orElse` accept zero-argument
callbacks returning their respective container. `Option.toResult` and
`Option.toEither` accept callbacks producing the error or left value. `ensure`
accepts a zero-argument error callback. These APIs invoke the callback only on
the missing or failure branch. Existing function references may be passed
directly when their signatures match.

`??` remains a short-circuiting operator, not a callback API. Its right operand
can perform control flow in the enclosing callable or loop:

```txt
value = maybe ?? expensiveDefault()
user = maybeUser ?? return None
result = maybe.toResult { => makeError() }
next = result.orElse { => recover() }
mapped = maybe.map(value => value + 1)
leftMapped = either.mapLeft(error => error.toStr())
```

Classes, shapes, and named objects declare methods directly in their declaration
bodies. Canonical member ordering is described under
[Constructors](#constructors). Declared unions put shared behavior in an
extension block:

```txt
class Counter {
    value Int
    fn inc() Int = this.value + 1
}
```

Extension methods attach receiver-call syntax from outside the target type's
own implementation:

```txt
ext Counter {
    fn doubled() Int = this.value * 2
}

counter = Counter { value: 3 }
println(counter.doubled())
```

Extension rules:

- extension blocks use `ext TypeName { fn method(...) ... }`
- extension targets may be classes, shapes, declared unions, interfaces, or built-in primitive types such as `Int`, `Float`, `Bool`, `Str`, and `Char`
- extension targets cannot be named objects, annotations, or individual union alternatives
- extension blocks cannot declare constructors
- a module may declare multiple `ext` blocks for the same target type
- extension methods use the same call syntax as regular methods
- `this` is the extended receiver
- extension methods can access only the visible members available from the extension module
- extension methods are visible in their declaring module and in files that use that module with `use module/*`
- extension visibility is file-local; using a module that itself uses extensions does not re-export those extension methods

```txt
use model/user/{User}
use model/user_extensions/*

user User = User { name: "Ada" }
label = user.displayName()
```

### Mixins

A `mixin` supplies reusable storage, methods, and getters that a class explicitly
adopts. It is not a value type or interface and cannot be constructed independently.

```txt
interface Sized {
    get size Int
}

mixin CollectionParts with Sized {
    get nonEmpty Bool = this.size > 0

    fn describe() Str =
        if this.nonEmpty { "has elements" } else { "empty" }
}

class Bag with Sized {
    mix CollectionParts

    items [Int]
    get size Int = items.size
    get nonEmpty Bool = items.nonEmpty
}
```

- `with Sized` on a mixin requires the consuming class to implement `Sized`.
  It does not automatically add that interface to the class's declared bounds.
- A class adopts a mixin inside its body. `mix MixinName` supplies zero arguments;
  `mix MixinName(arguments)` supplies positional constructor inputs;
  `mix MixinName { field: value }` supplies named inputs. Imports of mixin
  declarations use the ordinary module visibility and `use` rules.
- Top-level mixins are private by default. `private mixin` is file-local;
  `internal mixin` may be imported only within the same declared module;
  `public mixin` may be imported externally. A public class may adopt a private
  or internal mixin without exposing the mixin itself. Its supplied members
  retain their declared member visibility.
- Mixins may have type parameters, for example `mix ValueParts[Int]`. Their
  methods may have their own type parameters; getters follow normal getter rules.
- Mixin bodies may contain stored fields and `new` constructors, as well as
  implemented methods and getters. They cannot contain nested declarations.
  Without an explicit constructor, public fields are constructor inputs and
  non-public fields require initializers, as for classes. With an explicit
  constructor, its parameters define the inputs.
- Adoption uses ordinary constructor visibility, overload selection, parameter
  defaults, and positional-prefix rules. Bare `mix MixinName` is valid whenever
  an accessible constructor accepts zero supplied arguments, including when
  all its parameters have defaults. Adoption arguments currently support
  individual positional or named inputs, not spreads.
- Each class instance owns its mixin storage. Mixin fields do not become inputs
  to the class's implicit constructor. Stored field names must not collide
  with class members or storage supplied by another mixin.
- Initialization runs in this order: class field initialization (including
  implicit constructor inputs), mixin initialization in written `mix` order,
  then the class constructor body. Each adoption evaluates its supplied
  expressions once in source order. Constructor delegation does not initialize
  mixins again. Adoption arguments may read initialized class fields or earlier
  mixin state, but not fields assigned only by the class constructor body.
- Supplied implicit-constructor inputs suppress their field defaults. Omitted
  inputs retain their declared defaults, evaluated separately for each instance.
- Supplied members become ordinary members of the consuming class and may
  satisfy its interface requirements. There is one receiver: `this` is always
  the consuming class instance, including inside nested calls and callbacks.
- A class declaration replaces a matching supplied member when their member
  kinds and callable contracts are compatible. It must preserve parameter
  names, accepted inputs and defaults, visibility, and a compatible return type.
  Stored fields cannot replace mixin getters; ordinary public fields can still
  satisfy getters in the mixin's required interfaces.
- Competing mixin implementations of the same signature require a compatible
  declaration in the class. There is no first- or last-mixin winner, so
  adoption order does not choose an implementation. Initialization still follows
  written adoption order. Distinct method overloads may coexist.
- Internal calls use the class's final members. In the example,
  `bag.describe()` calls `Bag.nonEmpty`, not a separate mixin receiver.
- An adoption may end with `as alias`, including after constructor arguments.
  Inside the consuming class, `alias.method(...)` or `alias.getter` selects that
  mixin's original implementation, even when the class replaces it. Method
  references and generic methods work through the alias too. Calls through
  `this` inside the selected implementation still use the class's final members.
  Aliases are class-local selectors for methods and getters, not stored fields,
  values, or separate objects. They must be unique and cannot share a member name.
  Parameters and local bindings may shadow them normally. Aliases do not resolve
  conflicts by themselves: the class must still declare a compatible replacement.
- Only classes adopt mixins. There is no mixin-to-mixin adoption or `super`
  chain. A mixin has no instance identity or runtime type metadata, and mixin
  declarations cannot be annotated.

Interfaces contain only public `get` and `fn` signatures, not stored fields,
constructors, nested declarations, or mixin adoption. Shared implementations
belong in explicitly adopted mixins, or in extensions for helpers that do not
supply class members.
Implementing an interface does not implicitly adopt a mixin. Extension visibility
is independent of mixin adoption.
For stateful adoption:

```txt
mixin CounterParts {
    private var count Int
    new(start Int = 0) { this.count = start }
    get current Int = count
    fn increment() { count := count + 1 }
}

class Counter { mix CounterParts }
class OffsetCounter { mix CounterParts(10) }
class NamedCounter { mix CounterParts { start: 20 } }
```

To combine competing implementations explicitly:

```txt
class Pipeline {
    mix FirstParts as first
    mix SecondParts as second

    fn process(value Str) Str {
        intermediate = first.process(value)
        second.process(intermediate)
    }
}
```

See `examples/features/mixins.lum`, `examples/features/mixin_constructors.lum`,
and `examples/features/mixin_aliases.lum` for executable examples.

### Constructors

Classes and mixins may declare custom constructors with `new(...)` in their
bodies. Mixins are initialized only through [adoption](#mixins), not standalone
construction. Shapes, union alternatives, objects, annotations, and interfaces
cannot declare constructors.

- `new(...) { body }` declares a block-bodied constructor.
- `new(...) = expression` declares an expression-bodied constructor.
- Constructor parameters use `name Type`; they are inputs to the body and do not have to correspond to stored fields.
- Defaults, named arguments, positional-prefix binding, and `vararg` follow the shared [callable parameter rules](#callable-parameters).
- `Type {}` is valid when the selected constructor has no required inputs.
- Declaring any explicit `new` disables the implicit public-field constructor for that class.
- A variadic constructor input can be supplied as one vector-valued named construction field.
- `internal new(...)` is callable only from the same module; `private new(...)` is callable only from the declaring class.
- Every constructor must initialize each field without a field initializer or delegate to another constructor.
- `this(...)` delegates positionally; `this { field: value }` delegates by input name.
- Delegating constructors use expression bodies, for example `new(label Str) = this { name: label }`.
- Direct and indirect delegation cycles are rejected.
- In a class declaration, `new(...)` declares a constructor. In expression position, `new(...)` performs contextual construction and does not delegate.

Explicit and contextual call-site syntax, target selection, and named versus
positional construction are defined in [Construction](#construction).

Inside a constructor, `this` is the instance receiver. Instance fields on
classes and named objects may be accessed bare when they are not shadowed; use
`this.field` when a parameter or local has the same name.

```txt
class Person {
    age Int
    name Str

    new(age Int, name Str) {
        this.age = age
        this.name = name
    }

    new(age Int) = this(age, "unknown")

    new(name Str) = this {
        age: 0
        name: name
    }
}
```

Defaults do not need to form a trailing suffix. Named construction can omit a
defaulted input anywhere, while positional construction still fills one
contiguous prefix:

```txt
class Article {
    body Str
    title Str

    new(body Str = "body", title Str) {
        this.body = body
        this.title = title
    }
}

full = Article("custom body", "Intro")
named = Article { title: "Intro" }
custom = Article { body: "custom body", title: "Intro" }
Article("Intro") # invalid: initializes body and leaves title unset
```

When a class declares no explicit `new`, the compiler synthesizes one stable
contract from its public fields:

- Public fields without initializers are required inputs.
- Public fields with initializers are optional inputs and may appear anywhere in the declaration.
- `private` and `internal` fields are never constructor inputs and must have initializers; otherwise the class must declare an explicit constructor.
- The contract is identical in every module and at every call site.
- Named construction checks the public-field names and may omit initialized fields.
- Positional construction follows public-field declaration order and may stop only when every remaining public field has an initializer.
- Initialized non-public fields do not affect positional order.
- Field mutability does not affect explicit spread construction.
- Named class values do not structurally convert to other named class values.

```txt
class Account {
    owner Str
    internal region Str = "US"
    balance Int
    private cache Cache = Cache()
}

account = Account("Ada", 100) # same public contract in every module

class SecuredAccount {
    owner Str
    private token Str
}

# Invalid without an explicit constructor: token has no initializer.
```

Member order does not affect validity or semantics. Canonical formatting places
storage fields first, constructors next, and methods last. Declared-union
alternatives contain fields only; shared methods belong in `ext UnionName`.

Variadic constructor parameters collect positional arguments into a `[T]`
inside the constructor body:

```txt
class Path {
    segments [Str]
    new(segments [Str] vararg = ["tmp"]) {
        this.segments = segments
    }
}

path Path = Path("usr", "local", "bin")
named Path = Path { segments: ["etc", "hosts"] }
empty Path = Path()
```

## Lambdas

Accepted lambda parameter forms are deliberately small:

```txt
() => expr
{ => expr }
x => expr
_ => expr
(x) => expr
(x, y) => expr
(x Int) => expr
(x Int, y Int) => expr
(_) => expr
(x, _) => expr
(_ Int, value Int) => expr
```

Typed single-parameter lambdas must use parentheses, so write
`(x Int) => x + 1`, not `x Int => x + 1`. Parenthesized parameter lists
must also be either fully typed or fully untyped; `(x Int, y) => ...` is
invalid. Plain `(x, y) => ...` always means two parameters.

An empty parameter section before `=>` in a braced lambda means exactly zero
parameters. This form works in any expression position, not just trailing calls:

```txt
fallback fn() Str = { => loadDefault() }
consume({ => 5 })
option.orElse { => recover() }
```

`items.map { => 42 }` is invalid when `map` requires one parameter; write
`items.map { _ => 42 }` to explicitly ignore that parameter. A braced lambda may
contain multiple statements after its arrow, and they execute only when invoked.

Single-parameter lambda:

```txt
x => x + 1
```

Explicitly typed lambda:

```txt
(x Int) => x + 1
```

Multi-parameter lambda:

```txt
(left Int, right Int) => left + right
```

Tuple-destructuring inside a one-argument lambda:

```txt
pairs.map(pair => {
    let (key, value) = pair
    key + value
})

pairs.map(pair => {
    let (key, _) = pair
    key
})
```

Class or anonymous-shape destructuring inside a lambda:

```txt
users.map { user =>
    let { name, age } = user
    "$name is $age"
}
```

Lambda parameters cannot use `let` destructuring. If a lambda receives a tuple,
class, or anonymous-shape value, name the parameter normally and destructure it
inside the body:

```txt
pairs.mapWithIndex((pair, index) => {
    let (x, y) = pair
    "$index: ${x + y}"
})

source.combine((name, pair) => {
    let (x, y) = pair
    "$name: ${x + y}"
})

source.combine((left, right) => {
    let (a, b) = left
    let (x, y) = right
    a + b + x + y
})
```

Rules:

- `_` inside an explicit lambda parameter list means "ignore this parameter slot"
- `_` is not a readable value, so `(_, value) => _ + value` is invalid
- `_ => expr` is valid as a one-parameter lambda whose parameter is ignored
- placeholder-expression lambdas such as `_ + 1` and `items.map(_ + 1)` are not supported
- tuple, class, and anonymous-shape values are destructured inside the lambda body with normal `let`
- `let` destructuring is not allowed in lambda parameter lists

Callable references can be passed where a function value is expected. They are
eta-expanded to the same forwarding lambda you would otherwise write:

```txt
fn mapUser(user User) UserDto =
    UserDto { id: user.id, name: user.name }

dtos = users.map(mapUser)
# same as: users.map(user => mapUser(user))

mapper UserMapper = UserMapper()
dtos = users.map(mapper.mapUser)
# same as: users.map(user => mapper.mapUser(user))

dtos = users.map(this.mapUser)
# same as: users.map(user => this.mapUser(user))

dtos = users.map(User.toDto)
# named object method reference
```

Supported callable references:

- top-level function name
- bound instance method, such as `mapper.mapUser`
- bound `this` method, such as `this.mapUser`
- named object method, such as `User.toDto`

Stored fields, computed getters, and methods share one member-name namespace.
A type cannot reuse a name across those categories, including through an
`ext` block, so member access and callable references never need
field-versus-method precedence:

```txt
class Amount {
    label Str

    fn label() Str = this.label  # invalid: field/method collision
}
```

Ordinary methods may still overload one another. Getters cannot be overloaded
and cannot share a name with an ordinary method. A function-valued field remains
an ordinary field value and can be called normally.

Calls resolve overloads from the semantic types of their complete argument
expressions, including unary expressions, indexing, `if`, `match`, and block
expressions with local bindings. A temporary binding does not change which
overload is selected. If multiple best candidates remain, the call is ambiguous;
declaration order never selects one silently.

An overloaded callable reference is resolved from its expected function type.
An exact signature match is preferred; otherwise exactly one assignable overload
must remain. Missing context or multiple compatible overloads are ambiguous:

```txt
class Formatter {
    fn render(value Int) Str = value.toStr()
    fn render(value Str) Str = value
}

formatter = Formatter()

renderText fn(Str) Str = formatter.render  # selects render(Str)
untyped = formatter.render                 # error: ambiguous callable reference
```

Block lambda:

```txt
(x Int) => {
    next = x + 1
    next
}
```

After `=>`, a standalone lambda accepts exactly one body unit: an expression, a
statement, or a `{ ... }` block. If the body is an expression, normal multiline
expression continuation rules apply:

```txt
mapper = item =>
    item +
        1
```

Exact empty braces follow the same construction rule as other expression-body
positions. They do not become an empty Unit block; use `()` for a Unit callback:

```txt
callback fn() Unit = () => () # valid
callback fn() Unit = () => {} # error: empty construction has no shape target
```

To put multiple statements inside the lambda, use an explicit block. Lambda
scope is determined by tokens and braces, never by indentation:

```txt
# `next` belongs to the enclosing block despite the misleading indentation.
mapper = item =>
    item + 1
    next = 2

# Both statements belong to the lambda.
mapper = item => {
    next = item + 1
    next * 2
}
```

A formatter may correct suspicious indentation, but indentation alone does not
change scope or make a program invalid.

Trailing lambda call syntax is also allowed when passing a lambda as an argument. The trailing brace body must contain an explicit lambda head with `=>`. Layout before that head is insignificant:

```txt
items.map { x => x + 1 }

items.map {
    x => x + 1
}

items.repeat { => 5 }

runner.zero { => 26 }

items.zipMap { (left, right) => left + right }

items.forEach { x =>
    next = x + 1
    println(next)
}

items.map { (x Int) =>
    x + 1
}

items.zipMap { (left,
    right) => left + right }
```

Headless trailing blocks are rejected. Write the zero-argument lambda head explicitly:

```txt
# invalid
runner.zero {
    26
}

# valid
runner.zero { => 26 }
```

If a callback is passed alongside ordinary arguments, include it in the same
parenthesized argument list. Do not write a trailing block after an already
completed `(...)` call; that would imply currying or calling the result of the
first call.

```txt
processNamed("compares values", { => println("inside callback") })
```

In a control-flow header, trailing brace-call syntax is disabled only at the
header's outer nesting level so the header body remains unambiguous. Ordinary
expression syntax is restored inside explicit delimiters such as parentheses,
argument lists, indexes, and collection literals. Nested construction and an
explicitly grouped trailing-lambda call are therefore valid:

```txt
if positive(Box { value: 1 }) {
    println("positive")
}

if (check { () => true }) {
    println("ready")
}
```

The same nesting rule applies to `while` conditions, `for` iterables, and
`match` scrutinees.

Trailing brace call syntax on non-constructor calls is only for lambda arguments.
Constructor braces fill constructor inputs by field name. Unary payloads use
the concise parenthesized form:

```txt
maybeOrder = Some(Order { id: 7 })
```

Use an explicit lambda when mapping with a `match`:

```txt
options.map(value => match value {
    case SomeX { value as x } => x + 1
    case NoneX => 0
})
```

Nested blocks are also valid expressions:

```txt
a1 = {
    1 + 7
}

v := {
    a = 5
    {
        a + 1
    }
}
```

Rules:

- braced blocks may appear as standalone statements or as expressions
- block expressions evaluate to the value of their last statement
- successive statements in a braced block must be separated by a newline; a
  closing `}` may immediately follow the final statement
- named function and method block bodies may be written as `fn name(...) { ... }` or `fn name(...) = { ... }`; without an explicit return type, either form returns `Unit`
- if you want a block value, the last statement must be value-producing
- value-producing tail forms include ordinary expressions, `if / else`, `match`, and `for ... yield`
- blocks can nest arbitrarily

## Classes, Shapes, Objects, Interfaces, Declared Unions

Class:

```txt
class Box[T] with Named {
    value T
    fn label() Str = "box"
}
```

When a class, shape, or named object implements an interface method inside
its body, it uses an ordinary `fn` method declaration.

Named object:

```txt
object MathBox {
    value Int = 5

    fn valuePlusOne() Int = this.value + 1
    fn double(value Int) Int = value * 2
}

box = MathBox
answer = box.valuePlusOne()
```

`object Name { ... }` declares one named object type and one value `Name`.
The expression `Name` evaluates to that value, so named objects can be passed to functions, stored in locals, and called through later like any other value.
Named objects cannot be constructed with `Name()` or `Name {}`; reference `Name` directly.

Anonymous objects use an expression form:

```txt
value = object {
    count Int = 4
    label Str = "items"

    fn describe() Str = this.label + ": " + this.count.toStr()
}
```

Rules:

- every anonymous-object field has an initializer
- anonymous-object fields are immutable; use a named class for owned mutable state
- field and method order does not affect validity; canonical formatting places fields before methods
- anonymous objects cannot declare `new` constructors
- fields and methods are statically typed and use ordinary member access
- `this.field` and unqualified `field` are both available inside methods

To create an anonymous nominal interface implementation, use `object with`:

```txt
greeter Greeter = object with Greeter {
    greeting Str = "hello"

    fn greet() Str = greeting
}
```

`object` and `object with` use the same body grammar. Both accept initialized
immutable fields and methods; `with` only adds the interfaces implemented by
the synthesized nominal object.

Built-in primitive types are closed runtime types. `Int`, `Float`, `Str`,
`Bool`, and `Char` cannot appear as implementation targets after `with`, either
on a named declaration, an anonymous object, or a generic parameter. User code
cannot synthesize values that impersonate primitives. Extension blocks such as
`ext Int { ... }` remain valid because they add checked API surface without
implementing or constructing the primitive type.

An interface name followed directly by braces is not anonymous implementation
syntax. `Greeter { ... }` is rejected because interfaces cannot be constructed.

Another class example:

```txt
class Amount with Named {
    value Int
    labelText Str

    fn label() Str = this.labelText
}
```

The stored field uses a distinct name because fields and methods share the
member-name namespace described in [Functions and Methods](#functions-and-methods).

Interfaces:

Interface instance members are method (`fn`) and read-only getter (`get`)
signatures only. Interfaces cannot declare stored fields, field initializers,
constructors, or member bodies. Nested type declarations remain declaration-scope
organization, not instance storage.

```txt
interface Named {
    fn label() Str
}
```

A public stored field, whether immutable or `var`, satisfies a read-only interface
getter with the same name when the field type is assignable to the getter's
return type:

```txt
interface Identified {
    get id Int
}

class User with Identified {
    id Int
    name Str
}
```

No forwarding `get id Int = this.id` declaration is required. The interface
exposes only read access, even when the backing field is mutable. Mutating the
field through its concrete type is visible through existing interface views.
Private and internal fields do not satisfy the contract, and an ordinary
zero-argument method such as `fn id() Int` is not a getter implementation.
Classes, shapes, and named or anonymous objects may instead compute the value
with an explicit getter. This choice belongs to the implementation, not the
interface. A getter or stored field does not implement an ordinary `fn` method.
See `examples/features/interface_getter_implementations.lum` for all three
concrete declaration kinds and both implementation styles.

Interface implementation and inheritance lists use one `with`, followed by
comma-separated interface types:

```txt
class Service with Readable, Writable {
}

value = object with Readable, Writable {
    fn read() Str = "value"
    fn write(value Str) = ()
}
```

Anonymous implementations start with `object with`. Repeating `with`, such as
`object with Readable with Writable`, is invalid; write `object with Readable,
Writable` instead. Expression-level `shape with` is not supported.

Interfaces declare contracts, not default implementations. Put shared method
and getter bodies in a mixin and adopt it explicitly:

```txt
interface Named {
    fn label() Str
    fn greeting() Str
}

mixin Greetings with Named {
    fn greeting() Str = "Hello " + this.label()
}

class Box with Named {
    mix Greetings

    fn label() Str = "box"
}
```

Anonymous interface implementation expressions:

```txt
handler = object with Reader, Closer {
    fn read() Str = "x"
    fn close() = ()
}
```

Declared unions:

```txt
type OptionX[T] =
    class SomeX { value T }
    | object NoneX {}

ext OptionX[T] {
    fn isSet() Bool = match this {
        case SomeX { value: _ } => true
        case NoneX => false
    }
}
```

Declared alternatives are data-only. Class and shape alternatives may declare
payload fields; object alternatives are singleton values and therefore have no
instance fields. Alternatives do not declare methods or custom constructors.
Put behavior for the complete union in `ext UnionName` and distinguish
alternatives with `match`.

## Calls

Normal call:

```txt
add(1, 2)
```

Named arguments:

```txt
format(prefix = "item", value = 5)
```

Explicit argument expressions are evaluated exactly once in written source
order. Their resulting values are then bound to parameters by position or name.
For a member call, the receiver is evaluated before any argument expression:

```txt
combine(second = mark(2), first = mark(1))
# evaluates mark(2), then mark(1), then calls combine(firstValue, secondValue)

makeService().send(makeRequest())
# evaluates makeService(), then makeRequest(), then invokes send
```

Named class construction, contextual `new` construction, and shape construction
follow the same evaluation-order rule: supplied field expressions evaluate in
written order, even though their values are placed into constructor inputs or
shape fields in declaration order. Defaults are supplied after explicit
arguments have been evaluated. Passing a callback constructs a function value;
its body executes only when that function is explicitly invoked.

Methods are called explicitly:

```txt
adder Adder = Adder(5)
adder.add(7)
```

Range construction is explicit:

```txt
Range(10, 0, -1)
```

## Vectors, Arrays, Maps, Tuples

Vector literal:

```txt
[1, 2, 3]
["a", "b"]
[0, ...items, 5, ...more]
copy = [...items]
```

`...items` inside a vector literal copies each element from an iterable into the
new vector. The copy is shallow: element values are reused, but the outer vector
is new. Multiple spreads may appear in one literal. A map is not a vector-spread
source; use `map.entries()` when a vector of `(key, value)` tuples is wanted:

```txt
parts = [1, 2]
more = [3, 4]
combined = [0, ...parts, ...more, 5]

entryVector [(Str, Int)] = [...map.entries()]
```

`LinkedList[T]` is a mutable doubly linked list. Use it when adding or removing
values at either end is more important than random-access performance:

```txt
queue LinkedList[Int] = LinkedList {}
queue.add(10)
queue.add(20)

first Option[Int] = queue.at(0)
removed Option[Int] = queue.removeFirst()

populated = LinkedList(1, 2, 3)
```

`at`, `first`, `last`, `removeFirst()`, and `removeLast()` are safe and
return `Option[T]`. `indexOf(value)` returns `Some(index)` for the first match
and `None` when the value is absent. Indexed mutations return `Result` with an
`InvalidIndex` that records the rejected index and the collection size. `setAt`
returns the replaced value, `removeAt` returns the removed value, and `insertAt`
accepts indices from zero through the current size and returns `Unit`:

```txt
shape InvalidIndex {
    index Int
    size Int
}

previous Result[Int, InvalidIndex] = queue.setAt(0, 20)
inserted Result[Unit, InvalidIndex] = queue.insertAt(1, 30)
removedAt Result[Int, InvalidIndex] = queue.removeAt(0)
```

`LinkedList {}` is named empty construction and `LinkedList()` is its positional
equivalent; non-empty values use `LinkedList(...)`. Indexed access uses `at`,
and removal uses `removeFirst`; `get` and `remove` are not collection methods.

Array construction:

```txt
ints Array[Int] = Array.fill(3, 0)
floats Array[Float] = Array.fill(3, 0.0)
bools Array[Bool] = Array.fill(3, false)
texts Array[Str] = Array.fill(3, "")
filled Array[Int] = Array.fill(3, 7)
generated Array[Int] = Array.generate(3, idx => idx * 2)

filledVector [Int] = Vector.fill(3, 7)
generatedVector [Int] = Vector.generate(3, idx => idx * 2)
```

Arrays have fixed size and always contain initialized values. Use
`Array.generate` when each slot should be produced independently. Arrays expose
`at(index)` and `setAt(index, value)`, but not insertion or removal because
their size cannot change.

`Vector.fill` and `Vector.generate` follow the same evaluation rules and return
mutable, growable vectors. `fill` evaluates its value once and repeats it;
`generate` invokes its producer once for every index from zero up to the length.

Array elements can also be constructed directly:

```txt
values Array[Int] = Array(1, 2, 3)
boxes Array[Box] = Array(Box(1), Box(2))
takeArray(Array(4, 5, 6))
```

Vectors expose the optional `first` and `last` getters plus `at`, `setAt`,
`insertAt`, and `removeAt` with the same safe return types as LinkedList. Vector
and Array bracket access remains available as the explicit unsafe alternative:

```txt
first = values.first ?? fallback
last = values.last ?? fallback
```

`add(value)` mutates the receiver and returns that same collection. `map`,
`filter`, and `take` return new vectors without changing the source;
`take(count)` returns at most the first `count` values, and a non-positive count
produces an empty vector.

`fold(initial, combine)` always uses the caller-supplied initial accumulator.
`reduce(combine)` instead uses the first element as its accumulator and returns
`Option[T]`, because an empty collection has no value to reduce:

```txt
total = values.fold(0, (sum, value) => sum + value)
nonEmptyTotal = values.reduce((left, right) => left + right)
```

`sort` mutates the vector and returns that same vector. Values implementing
`Comparable[T]` can use the parameterless form; an explicit comparator function
provides an ad hoc ordering:

```txt
values.sort()
values.sort((left, right) => left.score.compareTo(right.score))
firstTen = values.take(10)
```

To preserve the original order, copy first and sort the copy:

```txt
ordered = [...values]
ordered.sort((left, right) => left.score.compareTo(right.score))
```

`Vector`, `LinkedList`, and `Set` provide `makeStr`. The one-argument form uses
each value's normal string rendering. The two-argument form accepts an explicit
formatter:

```txt
names.makeStr(", ")
evidence.makeStr(", ", value => value.label())
```

A comparator returns a negative value when `left` belongs before `right`, zero
when they compare equally, and a positive value when `left` belongs after
`right`. `Int`, `Float`, and `Str` implement `Comparable` directly. Prefer
`left.compareTo(right)` to subtracting numeric sort keys: subtraction can
overflow and panic for `Int` values near the limits of its range.

`flatten()` removes one iterable layer. The vector element type must implement
`Iterable[X]`; this includes nested vectors, sets, and `Option[X]`. An absent
option contributes no value:

```txt
present [Int] = [Some(1), None, Some(3)].flatten() # [1, 3]
nested [Int] = [[1, 2], [3]].flatten()             # [1, 2, 3]
```

Map construction:

```txt
entries [Str: Int] = ["a": 1, "b": 2]
empty [Str: Int] = []
value Option[Int] = entries["a"]
allKeys [Str] = entries.keys()
allValues [Int] = entries.values()

totals [Str: Int] = ["Ada": 10]
totals["Ada"] += 5
totals["Ada"] -= 2

defaults [Str: Int] = ["port": 80, "secure": 0]
overrides [Str: Int] = ["port": 443]
copy = [...defaults]
merged = [...defaults, "retries": 3, ...overrides]
```

Indexed map compound assignment updates an existing entry and supports the same
`+=`, `-=`, `*=`, `/=`, and `%=` operators as ordinary mutable numeric targets.
It panics when the key is absent; use `map[key] := initial` when insertion is
intended.

`[K: V]` is the concise map type syntax and is equivalent to `Map[K, V]`.
The colon belongs to type grammar here; it does not construct a pair value.

Non-empty map literals use `[key: value, ...]`. Keys are expressions, so
computed and tuple keys do not need a separate marker:

```txt
dynamic = "name"
scores [Str: Int] = [dynamic: 10, makeKey(): 20]
positions [(Int, Int): Str] = [(10, 20): "start"]
```

Map entries and spreads are comma-separated and may be interleaved. Spreading
a map copies its entries into a fresh map. Parts are evaluated from left to
right, and a later entry or spread replaces an earlier value with the same key.

Map entries cannot be mixed with vector items. The spread source determines the
collection family when a literal contains only spreads: `[...vector]` is a vector
and `[...map]` is a map. Multiple spread sources must belong to the same family.
A map cannot be spread directly into a vector, and an iterable/vector cannot be
spread into a map.

Collection literals are distinguished by their contents and spread sources:

```txt
[]                    # contextual empty vector or map
[value, ...]          # vector
[key: value, ...]     # map
[...vector]           # vector copy
[...map]              # map copy
```

Trailing commas are allowed in delimited comma-separated forms. They are
particularly useful for multiline values because adding or reordering the final
entry does not require editing the preceding line:

```txt
values = [
    1,
    2,
]

lookup = [
    "left": 1,
    "right": 2,
]

point = {
    x: 10,
    y: 20,
}

fn process(
    name Str,
    amount Int,
) {}

fn(Int,) Int
Box[Int,]
(1, 2,)
let (left, right,) = pair
```

Lume has no singleton tuples. `(value,)`, `(Type,)`, and singleton tuple
patterns such as `(value,)` are errors. Remove the comma for ordinary grouping
or add a second tuple element. Trailing commas remain valid in unambiguous
parenthesized lists such as calls, callable parameter lists, and function types.

An empty `[]` literal contains no elements that identify its collection family
or type arguments. It therefore requires an immediate expected vector or map
type:

```txt
names [Str] = []                 # empty vector
counts [Str: Int] = []          # empty map

fn emptyNames() [Str] = []
fn emptyCounts() [Str: Int] = []

consumeNames([])                  # valid when the parameter is [Str]
consumeCounts([])                 # valid when the parameter is [Str: Int]

values = []                       # invalid: collection type is unknown
```

The compiler does not default `[]` to a vector, infer `[Any]` or `[Any: Any]`,
or infer its type from later mutations. Only `[T]` and `[K: V]` provide valid
contexts; `Set[T]`, `Array[T]`, and custom collection types retain their own
construction syntax. If overloaded vector and map parameters both match `[]`,
the call is ambiguous and requires an intermediate typed binding. `[:]` is not
a map literal; use `[]` with an expected map type.

Map construction belongs only to bracket literals. Forms such as
`Map { "key": value }` and `Map { [key]: value }` are invalid. Braces remain
reserved for construction fields and shape literals.

Tuple literal:

```txt
(1, "x")
pair (Str, Int) = ("a", 1)
```

Tuples always contain at least two elements. A trailing comma is accepted only
after at least two tuple elements:

```txt
value = (1,)                 # invalid: Lume has no singleton tuples
value (Int,) = 1             # invalid: Lume has no singleton tuple types
let (value,) = tuple         # invalid: Lume has no singleton tuple patterns
(1, 2,)                      # valid
let (value, _, _) = tuple3   # valid full-arity extraction
```

`:` is not a general expression operator. It appears in map types, map
literals, and construction field lists:

- `[K: V]` separates the key and value types of a map
- `[key: value]` constructs a map entry
- `field: value` binds a value to a construction field

Tuple values inside field initializers should use tuple syntax:

```txt
holder = Holder {
    entry: ("a", 1)
}
```

## Statements

Main statement forms:

- value binding
- assignment / reassignment
- local function
- `if`
- `match`
- `for`
- `while`
- `defer`
- `return`
- `break`
- `continue`
- expression statement

Pure expression statements with no effect are rejected.

Standalone nested blocks are valid expression statements:

```txt
{
    println("xxx")
}
```

## `defer`

`defer` registers cleanup for the current callable. Deferred actions run in
LIFO order whenever the enclosing function, method, or lambda exits normally
or through a language-managed runtime error such as `panic`.

All pending deferred actions are attempted even when one of them fails. When
the callable body has already failed, that original diagnostic remains primary
and cleanup failures are attached as notes. On an otherwise successful exit,
the first cleanup failure is reported as the primary diagnostic and later
cleanup failures are attached as notes. A hard process abort is outside this
guarantee.

`defer` is not block-bound. A `defer` inside an inner `{ ... }` block still runs
when the enclosing callable exits.

A lambda has its own defer queue. A `defer` inside a lambda runs when that
lambda returns, not when the outer function returns.

Supported forms:

```txt
defer cleanup()

defer {
    println("closing")
}
```

Only a call expression or a block is allowed after `defer`. Deferred blocks may
not contain `return`, `break`, or `continue`.

## `if`

### Short Bodies

`then` introduces one statement after an `if` condition. Each `else if` uses
the same rule; `else` needs no additional separator:

```txt
if invalid then return
if value < 0 then println("negative")
else if value == 0 then println("zero")
else println("positive")

if let item <- maybeValue then println(item)
```

An expression `if` requires an `else` and produces a value:

```txt
label = if active then "enabled" else "disabled"
```

Short branch expressions use the same brace classification and continuation
rules in expression bodies and block tails. Labeled braces construct a value;
postfix and infix operations after a brace expression remain inside that branch.

`lume fmt` omits `then` before ordinary brace-delimited blocks when this
preserves both branches. It also omits `do` before braced `while` and
single-generator `for` bodies. Unbraced bodies keep their introducer, and
grouped imperative `for` headers still require `do`.

A body is one complete statement or expression, not an indentation-based
scope. Multiple statements require braces. Newlines after `then`, `do`, and
`else` are layout; a newline before `else` is also allowed. An `else` belongs
to the nearest unmatched `if`; use braces when an outer conditional needs its
own `else` around a nested conditional.

Short bodies keep ordinary block scope and control flow. Local declarations
remain inside the body; `return`, `break`, and `continue` target the enclosing
callable or loop, not a synthetic lambda. Colon is not a control-body marker.

The same one-statement body rule applies to loops:

```txt
while pending do processNext()
for item <- items do process(item)
for { item <- items } do process(item)
```

### Brace Bodies

Statement form:

```txt
if value > 0 {
    println("positive")
} else {
    println("non-positive")
}
```

Pattern-test form:

```txt
if let Some { value as item } = maybeValue {
    println(item)
}
```

`if let` also accepts the shorthand for the success case:

```txt
if let item <- maybeValue {
    println(item)
}
```

Runtime type patterns also work in `if let`:

```txt
if let worker Worker = value {
    println(worker)
}

if let _ Worker = value {
    println("value is a Worker")
}
```

Runtime type tests use `is`; direct negative tests use `is not`:

```txt
if value is Str {
    println(value.size)
}

if value is not Worker {
    return "not a worker"
}

if value is { x Int } {
    println("value has the anonymous shape { x Int }")
}
```

`not` is contextual after `is`; it is not a second general Boolean-negation
operator. `value is not Worker` means exactly `!(value is Worker)`. The right
side is always a type reference, so value comparisons continue to use `!=`;
reference identity compares the operands' `referenceId` values.
Anonymous-shape type references use the same rule without requiring the
condition to be parenthesized; their braces are part of the type, not the `if`
body.

`is` is non-associative. A type test has the grammar
`comparison ["is" ["not"] type]`, so chained tests are rejected:

```txt
value is Str                     # valid
value is not Worker              # valid
value is Str is Any              # invalid
value is not Worker is Any       # invalid
(value is Str) && otherCheck     # valid
```

Inside the successful branch, an immutable local binding or parameter tested
directly by name is narrowed to the tested type. Parentheses and a leading `!`
are recognized. When the opposite branch exits, the positive narrowing remains
available afterward:

```txt
fn size(value Any) Int {
    if value is not Str {
        return 0
    }

    value.size
}
```

Inside the `else` branch of `value is not Type`, the value is narrowed to
`Type`. The true branch keeps its original type because Lume does not currently
represent negative types. The parenthesized `!(value is Type)` spelling remains
legal and is useful when negating a larger condition, but `is not` is canonical
for a direct negative type test.

This narrowing is intentionally local and conservative:

- mutable bindings are not narrowed, because another read may observe a different value
- member reads, indexes, and arbitrary expressions are not narrowed
- narrowing is propagated across top-level `&&` condition clauses, but nested
  compound Boolean expressions do not currently combine narrowing facts
- the checker does not currently infer negative types or report unreachable type-test branches

Runtime type arguments are erased. Generic runtime tests and type patterns must
name only the outer type: `value is Box` and `_ Box` are valid, while
`value is Box[Int]` and `_ Box[Int]` are rejected.

`if let` is intended for refutable matches. If the compiler can prove the
pattern always succeeds for the scrutinee type, it rejects the construct and
asks you to use plain `let` instead.

When the payload needs more destructuring, prefer doing that on the next line inside the branch:

```txt
if let Some { value as pair } = maybePair {
    let (x, y) = pair
    println(x)
    println(y)
}
```

Statement form may omit `else`:

```txt
if value > 0 {
    println("positive")
}
```

Expression form must include `else`, because it has to produce a value on both
paths:

```txt
result = if value > 0 {
    1
} else {
    0
}
```

The body after `else` may begin on the next line without changing its scope:

```txt
result = if value > 0 { 1 } else
    0
```

Statement `if`, expression `if`, and `while` use the same condition grammar.
Boolean expressions keep the ordinary operator precedence in every context,
so a Boolean-only condition such as `a || b && c` means `a || (b && c)`.
Extraction clauses may be mixed with Boolean segments in either order by
writing `&& let`:

```txt
if ready && let user <- maybeUser && user.active {
    println(user.name)
}

if ready &&
    let user <- maybeUser &&
    user.active {
    println(user.name)
}

if let user <- maybeUser && ready && user.active {
    println(user.name)
}

name = if ready && let user <- maybeUser {
    user.name
} else {
    "unknown"
}
```

When a condition contains an extraction clause, every disjunction in its
Boolean segments must be parenthesized. This makes the sequential clause
boundary explicit:

```txt
if (cached || ready) && let user <- maybeUser {
    println(user.name)
}

if let user <- maybeUser && (user.active || overrideEnabled) {
    println(user.name)
}
```

This visually familiar but misleading form is rejected:

```txt
if cached || ready && let user <- maybeUser {  # invalid
    println(user.name)
}
```

Clauses are evaluated from left to right and short-circuit on the first false
Boolean expression or failed pattern. A binding introduced by a `let` clause is
available to every later clause and to the successful branch, but not to
`else`. An outer `&& let` starts an extraction clause; every other `&&` remains
part of its ordinary Boolean expression.

Invalid:

```txt
result = if value > 0 {
    1
}
```

Brace-delimited branches are the preferred `if` form.

## Irrefutable and Refutable Bindings

Plain `let` is the irrefutable binding form. Use it when the pattern is known
to match:

```txt
pair (Int, Int) = (1, 2)
let (left, right) = pair
```

If the pattern can fail, plain `let` without `else` is rejected. Add an `else`
fallback for recoverable refutable binding.

`let ... else` is the refutable binding form with an explicit fallback path.
The fallback may either exit control flow or supply values for the bindings:

```txt
let Some { value as item } = maybeValue else {
    return Err("missing")
}

let Some { value as item } = maybeValue else defaultItem
```

For success-carrying values, `<-` is shorthand for the success case:

```txt
let item <- maybeValue else {
    return Err("missing")
}
```

This is equivalent to:
- `let Some { value as item } = maybeValue else { ... }` for `Option[T]`
- `let Ok { value as item } = maybeResult else { ... }` for `Result[T, E]`
- `let Right { value as item } = maybeEither else { ... }` for `Either[L, R]`

The shorthand requires the source type to be statically known as one of these
forms. If the source type is unknown, use an explicit pattern instead.

For a single untyped name, the formatter prefers an ordinary binding with `??`:

```txt
let minutes <- Int.parse(minutesText) else return None
# formats as:
minutes = Int.parse(minutesText) ?? return None
```

Both spellings remain valid. Typed patterns, destructuring, and grouped `let`
bindings retain their pattern syntax.

Type-pattern binding is also supported:

```txt
let worker Worker = value else {
    return Err("wrong kind")
}

let _ Worker = value else {
    return Err("wrong kind")
}
```

Sequence-pattern binding is supported for `Vector[T]` / `[T]` and `Array[T]`
values:

```txt
let [left, right] = values else {
    return Err("expected exactly two values")
}

let [name Str, age Int] = valuesOfAny else {
    return Err("wrong value shape")
}

let [head, ...tail] = values else {
    return Err("empty vector")
}

let [left, right, ...] = values else {
    return Err("expected at least two values")
}

let [...all] = values
```

Sequence pattern rules:

- `[a, b]` matches exactly two elements.
- `[]` matches an empty vector or array.
- `[a, ...rest]` matches one or more elements and binds `rest` as a fresh `[T]`.
- `[...rest]` matches any vector or array and binds a shallow vector copy as `[T]`.
- Only one `...rest` is allowed, and it must be last.
- Bare `...` ignores the remaining elements; `..._` is the equivalent explicit spelling.
- Sequence patterns are limited to `Vector[T]` / `[T]` and `Array[T]`. They do
  not consume arbitrary `Iterable[T]` values.

An array rest is still a vector, so the tail has the same contract regardless
of the source storage:

```txt
values Array[Int] = Array(1, 2, 3)
let [first, ...rest] = values else return

rest.add(4) # rest is Vector[Int]; values remains an Array[Int]
```

Grouped refutable bindings share one fallback:

```txt
let {
    Some { value as left } = maybeLeft
    Some { value as right } = maybeRight
} else {
    return Err("missing")
}
```

Value-producing fallbacks require a **flat pattern**: at most one layer of
unpacking, with only direct bindings, typed bindings, field renames, wildcards,
literal checks, or singleton cases inside it. Another record, tuple, sequence,
or payload pattern inside that layer is nested destructuring and requires an
exiting fallback instead. `<-` extraction and `^pattern` each count as an
unpacking layer. In grouped `let`, every clause must satisfy the same rule.

When the fallback supplies a value, it is evaluated lazily only after a failed
match. A flat pattern with one binding accepts one assignable fallback value.
A tuple is still one value when that binding itself has a tuple type:

```txt
let item <- maybeItem else defaultItem

let Some { value as pair } = maybePair else (1, 2)
```

A flat pattern or grouped extraction with multiple bindings requires a shape
whose fields exactly match the introduced local names:

```txt
let User { name, label as title } = value else {
    name: "Unknown"
    title: "Untitled"
}

let User { name, value } = candidate else {
    name = defaultName
    value = defaultValue
    { name: name, value: value }
}

let {
    user <- maybeUser
    account <- maybeAccount
} else {
    user: fallbackUser
    account: fallbackAccount
}
```

Shape values map by local binding names, including aliases (`title` above), not
by source field names. The shape field set must match exactly, and every field
must be assignable to its corresponding binding type. A tuple is never
distributed positionally across multiple bindings:

```txt
let User { name, value } = candidate else (defaultName, defaultValue)
# error: use a shape with fields {name, value}
```

Nested patterns remain valid with an exiting fallback, regardless of how many
bindings they introduce:

```txt
let Some { value: User { name } } = candidate else return # valid
let Some { value: User { name } } = candidate else "Unknown" # invalid
let User { name } <- maybeUser else "Unknown" # invalid: extraction plus destructuring
```

Use `match` when a nested match needs a default result:

```txt
name = match candidate {
    case Some { value: User { name } } => name
    case _ => "Unknown"
}
```

When a pattern aliases a whole value and also binds components inside that
value, its fallback must exit control flow. A value fallback could otherwise
initialize the whole and its components independently, breaking the
relationship expressed by the successful pattern:

```txt
let User { name } as user = candidate else return       # valid

let User { name } as user = candidate else {            # invalid
    name: "Unknown"
    user: User("Ada")
}
```

To recover with another whole value, select it first and then destructure it:

```txt
let user User = candidate else User("Unknown")
let { name } = user
```

`let ... else` remains statement-oriented:
- the pattern is matched against the right-hand value
- if the match succeeds, bindings remain visible after the statement
- if the match fails, the `else` body is evaluated lazily
- a value fallback requires flat patterns and must initialize every introduced binding; otherwise it must exit the current control-flow path with `return`, `break`, `continue`, or an expression whose type is `Never`

Success-case extraction shorthand in `let` always requires an explicit
fallback, even when the source expression visibly constructs a successful
case:

```txt
let item <- Some(5) else panic("expected value")  # ok

maybe Option[Int] = Some(5)
let item <- maybe          # error: '<-' extraction requires else
```

For assertive extraction, write an explicit `panic(...)` fallback:

```txt
let Some { value as item } = maybeValue else panic("expected Some")
let item <- maybeValue else panic("expected value")
```

Grouped assertive extraction uses the same `let { ... } else` form:

```txt
let {
    Some { value as left } = maybeLeft
    Some { value as right } = maybeRight
} else panic("expected both values")
```

Use the runtime/prelude `assert(...)` function for plain boolean assertions:

```txt
assert(split.size == 3)
assert(split.size == 3, "split must have 3 parts")
```

The first argument must be `Bool`. When the condition is `false`, `assert`
panics. The optional second argument is the panic message.

Propagation form:

```txt
item = try maybeValue
```

`try` unwraps the success side of:
- `Option[T]`
- `Result[T, E]`
- `Either[L, R]`

and returns early with the original failure value when the source is empty / error / left.

`try` is only valid when the enclosing callable returns a compatible propagation
type:
- `Option[T]` may propagate from any `Option[...]` return type
- enclosing `Result[T, E]` may propagate from `Result[..., E2]` when `E2` is assignable to `E`
- enclosing `Either[L, R]` may propagate from `Either[L2, ...]` when `L2` is assignable to `L`

The success type may differ; the propagated failure side must still be compatible.

Failure mapping is ordinary container transformation before `try`:

```txt
user = try maybeUser.toResult { => AppError.NotFound(id) }
row = try Db.query(id).mapError { err => AppError.Db(err) }
value = try sourceEither.mapLeft { left => AppError.FromLeft(left) }
```

`try` propagates the value it receives. If the source has the wrong failure type,
transform the container first:

- `Option[T].toResult(error)` invokes the zero-argument `error` callback on absence and returns `Err(error())`.
- `Result[T, E].mapError(f)` maps `Err(E)` into another error type.
- `Result[T, E].expectErr()` extracts `E` and panics when the result is `Ok`.
- `Either[L, R].mapLeft(f)` maps `Left(L)` into another left type.

When the chain gets visually noisy, split before the mapping call:

```txt
row = try Db.query(id)
    .mapError { err => AppError.Db(err) }
```

Extract-or-fallback form:

```txt
value = wrapped ?? fallback
```

`??` unwraps the success side of `Option[T]`, `Result[T, E]`, or
`Either[L, T]`. If the wrapped value is empty / error / left, the right-hand
fallback is evaluated lazily and used instead. The fallback must be assignable
to the extracted success type, or have type `Never`.

```txt
name = maybeName ?? "unknown"
row = queryRow() ?? defaultRow()

value = maybeValue ?? {
    println("missing value")
    0
}
```

Control-flow expressions have type `Never`, so they work naturally as
fallbacks:

```txt
user = findUser(id) ?? return
user = findUser(id) ?? return Err(UserNotFound(id))

for request <- requests {
    user = findUser(request.userId) ?? continue
    process(user, request)
}

while true {
    item = queue.next() ?? break
    process(item)
}
```

`return` targets the current callable. `break` and `continue` require an
enclosing loop and cannot jump across lambda boundaries. `continue` and
`break` inside `for ... yield` are valid only for
iterable comprehensions; `Option`, `Result`, and `Either` comprehensions have no
“skip item” or “early-exit item” state.

`try` and `??` intentionally do different jobs:

- `try` propagates the original failure.
- `??` discards/replaces the failure with an explicit fallback.

`Some(value)` is the canonical spelling for constructing a present optional:

```txt
optional Int? = Some(5)
```

`Some` is still an ordinary single-field union alternative, so the general
named-field construction form remains valid:

```txt
sameOptional Int? = Some { value: 5 }
```

The prefix optional-wrapping operator `^` is an exact shorthand for
`Some(value)`:

```txt
optional Int? = ^5
inferred = ^"ready" # Option[Str]
```

Named-value patterns use braces, including single-field alternatives such as
`Some`. `^value` remains optional-payload shorthand:

```txt
let Some { value as canonicalValue } = optional else return
let ^shortValue = optional else return
```

It always constructs `Option`; it never selects `Ok` or `Right` from the
surrounding type. Construct those alternatives explicitly:

```txt
result Result[Int, DbError] = Ok(5)
either Either[AppError, Int] = Right(42)
```

An expected `Option[T]` may still supply `T` as context for the operand. It
refines the payload type without changing the meaning of `^`:

```txt
point Point? = ^new(10, 20)
```

The operator evaluates its operand once and wraps exactly one layer. Repeating
it explicitly wraps multiple layers:

```txt
nested Option[Option[Int]] = ^^5
nestedMissing Option[Option[Int]] = ^None
```

`^` does not flatten an existing `Option`, `Result`, or `Either`. Use `map`,
`flatMap`, `try`, or `??` when transforming or extracting an existing lifted
value.

Unsafe extraction uses postfix `!`:

```txt
value = wrapped!
```

It extracts the success value from `Option[T]`, `Result[T, E]`, or
`Either[L, T]` and panics when the value is empty / error / left. Use it only
when failure is a programming error; prefer `try`, `??`, or `let ... else` for
recoverable control flow.

`!` is a normal postfix operator. Whitespace before it is optional, and calls,
indexing, member access, and further extraction may follow it directly:

```txt
item = values[index]!
item = values[index] !
name = wrapped!.name
result = callback!()
first = wrappedVector!.at(0)!
entry = wrappedMap!["key"]!
nestedValue = nested!!
```

Each postfix `!` extracts exactly one layer, so `nested!!` means
`(nested!)!`. Prefix `!` remains Boolean negation; position distinguishes the
two forms, and `!maybeReady!` means `!(maybeReady!)`.

`!=` is an indivisible binary operator. Extraction followed by equality is
written `maybe! == expected`. The formatter places spaces around binary
operators.

Multiple dependent unwraps can be written as sequential `let ... else` / `try`
statements or as a grouped `let` block with `else`:

```txt
left = try maybeLeft

let Some { value as right } = maybeRight else {
    return Err("missing")
}

let {
    Some { value as left } = maybeLeft
    Some { value as right } = maybeRight
} else {
    return Err("missing")
}
```

`if let` also supports a grouped form:

```txt
if let {
    Some { value as left } = maybeLeft
    Some { value as right } = maybeRight
} {
    println(left + right)
}
```

A headless record pattern remains one condition rather than a grouped clause
block when its closing brace is followed by `=` or `<-`:

```txt
if let { age: 18 } = user {
    println("eighteen")
}

while let { status: Active } = user {
    process(user)
}
```

And grouped clauses can use `<-` too:

```txt
if let {
    left <- maybeLeft
    right <- maybeRight
} {
    println(left + right)
}
```

Condition clauses can be chained so later clauses can use earlier bindings.
An outer `&& let` begins another extraction clause. Boolean segments retain
ordinary operator precedence, but any `||` in a condition that also contains
an extraction clause must be grouped explicitly. Newlines after `&&` do not
change clause recognition:

```txt
if let Some { value as left } = maybeLeft && let Ok { value as right } = compute() && right > left {
    println(left + right)
}

if ready && let left <- maybeLeft && left > 0 {
    println(left)
}

if ready &&
    let left <- maybeLeft &&
    left > 0 {
    println(left)
}

if (cached || ready) && let user <- maybeUser && (user.active || overrideEnabled) {
    println(user.name)
}
```

Extraction clauses are joined with `&&`; `||` remains an ordinary Boolean
operator inside a Boolean segment but requires parentheses in a mixed
condition.

## `for`

Simple loop:

```txt
for item <- [1, 2, 3] {
    println(item)
}
```

Range loop:

```txt
for i <- Range(0, 10) {
    println(i)
}
```

`Range(start, end)` is start-inclusive and end-exclusive and uses a step of
`1`. Descending iteration requires an explicit negative step, such as
`Range(10, 0, -1)`. A range whose step points away from its end is empty, and
the step cannot be zero.

Generator heads normally bind one plain identifier, or `_` when the item is
intentionally ignored:

```txt
for row <- rows {
    println(row)
}

for _ <- events {
    incrementCount()
}
```

Use `for let` for explicitly marked irrefutable patterns. Tuple and shape
destructuring are the common forms:

```txt
for let (x, y, char) <- rows {
    println(char)
}
```

The same rule applies to class and anonymous-shape values. Shape
destructuring matches by field name, not by position:

```txt
for let { name, location } <- users {
    println(name, location)
}

for let { location as loc, name } <- users {
    println(name, loc)
}
```

Refutable logic goes in the loop body:

```txt
for maybeItem <- items {
    let Some { value as item } = maybeItem else {
        continue
    }
    println(item)
}
```

These generator heads are invalid:

```txt
for (x, y) <- pairs { ... }
for { name, age } <- users { ... }
for Some { value as item } <- values { ... }
for let Some { value as item } <- values { ... }
for let worker Worker <- values { ... }
for item Int <- items { ... }
```

`do` executes one statement or a block without collecting its result. It is
available after a single-generator header:

```txt
for item <- items do process(item)

for item <- items do
    if let result <- assess(item) {
        results.add(result)
    }
```

The traditional braced loop remains shorthand for an explicit `do` block:

```txt
for item <- items {
    process(item)
}

for item <- items do {
    process(item)
}
```

After a single-generator header, `do` may be omitted only when the body is a
brace-delimited block. A single unbraced statement always requires `do`.

Yield form:

```txt
items = for item <- [1, 2, 3] yield {
    item * 2
}
```

The short yield form uses the same generator-binding grammar as an ordinary
loop. Use `for let` for an irrefutable tuple or shape pattern:

```txt
sums = for let (left, right) <- pairs yield left + right

names = for let { name } <- users yield name
```

The short form is an ordinary expression in initializers, expression-bodied
callables, and block-tail positions:

```txt
fn names(users [User]) [Str] {
    for let { name } <- users yield name
}
```

This has the same generator capability as the grouped form:

```txt
sums = for {
    let (left, right) <- pairs
} yield left + right
```

Refutable generator patterns remain invalid in every form. Extract or match
inside the body instead.

Multi-clause yield form:

```txt
items = for {
    x <- [1, 2]
    doubled = x * 2
    y <- [10, 20]
} yield {
    doubled + y
}
```

The same grouped generator head can drive an imperative loop. Its generators
are nested in source order, and the body runs for each resulting combination:

```txt
for {
    left <- leftValues
    right <- rightValues
} do {
    println(left, right)
}
```

`do` and `yield` are available after either header form. A grouped header must
use one of them; adjacent header and body braces without an introducer are
invalid:

```txt
for { item <- items } do process(item)
values = for { item <- items } yield transform(item)

for { item <- items } { process(item) } # invalid: expected do or yield
```

`do` accepts either one complete statement or a block. An `if`, including its
`else` branch, is one statement, and a newline after `do` is only layout:

```txt
for {
    source <- left
    target <- right
} do if let result <- assess(source, target) {
    store(result)
} else {
    reportMissing(source, target)
}
```

This is equivalent to placing the `if` on the next line after `do`. For more
than one statement per iteration, use an explicit block:

```txt
for {
    source <- left
    target <- right
} do {
    process(source, target)
    recordAttempt(source, target)
}
```

The single statement is the entire loop body; indentation does not extend its
scope. `do` does not create a lambda, so `return`, `break`, and `continue` keep
their ordinary control-flow meaning.

`yield` accepts one expression, beginning on the same line or after a newline:

```txt
items = for item <- [1, 2, 3] yield item * 2

items = for item <- [1, 2, 3] yield
    item * 2
```

The same rule applies after grouped headers. Multiple statements in the body
require an explicit block; indentation does not extend the body.

A leading brace body is the first primary expression of the yielded value; it
does not terminate that expression. Postfix and infix operations following the
closing brace therefore remain inside `yield`, for both blocks and construction:

```txt
lengths = for item <- [1, 2] yield { "abc" }.size
values = for item <- [1, 2] yield { text: "abc" }.text.size
```

Both examples produce a vector of integers. Parenthesize the complete
comprehension when an operation should instead apply to the resulting
collection.

`for ... yield` may also pull success values from lifted containers:
`Option[T]`, `Result[T, E]`, and `Either[L, T]`. The first generator source
chooses the result family:

```txt
maybeName Option[Str] =
    for user <- maybeUser yield user.name

total Result[Int, DbError] =
    for {
        left <- loadLeft()
        right <- loadRight()
    } yield left + right
```

For lifted comprehensions, every `<-` generator must use the same lifted
family. `Result` failure types and `Either` left types from later generators
must be assignable to the first generator's failure or left type. Convert
failures explicitly before the generator when needed:

```txt
value = for {
    row <- dbRow.mapError(err => AppError.Db(err))
    user <- decodeUser(row)
} yield user
```

Only these clause kinds are allowed inside `for { ... } yield`:

```txt
name <- source
let (x, y) <- iterable
let { name, age } <- iterable
name = expr
let (x, y) = pair
let { name, age } = user
```

Plain local bindings do not use `let`:

```txt
value = expr      # ordinary binding
let (x, y) = pair # destructuring
```

`let` clauses must be statically irrefutable:

```txt
values = for {
    pair <- pairs
    let (x, y) = pair
} yield x + y
```

Refutable `let ... else`, reassignment, mutation, and expression statements are
not clause forms. Put that logic in the body or use helpers such as `filterMap`:

```txt
result = items.filterMap(item => match item {
    case Some { value } => Some(value)
    case None => None
})
```

Mental model:

```txt
for      = pulls values from iterables; in yield form, also from lifted success values
do       = executes one statement or block for each generated value
let      = destructures irrefutable values, or exits early with `else`
match    = handles refutable cases
yield    = produces values
```

`for item <- items yield item * 2` lowers approximately to
`items.map(item => item * 2)`.

If `items` is `Option`, `Result`, or `Either`, the same spelling lowers to that
type's `map`.

Nested generators lower approximately through `flatMap` and `map`:

```txt
for {
    x <- xs
    y <- ys
} yield x + y
```

is approximately:

```txt
xs.flatMap(x => {
    ys.map(y => {
        x + y
    })
})
```

`break` and `continue` are valid in `while`, `for`, and iterable
`for ... yield`.
Inside iterable `for ... yield`, `continue` skips the current iteration without
producing a value, and `break` exits the current generator loop.

`break` and `continue` are invalid inside `Option`, `Result`, and `Either`
comprehensions. Those families lower through `map` / `flatMap`, not real
iteration, and they do not have skip or early-exit states. Choose absence or
failure explicitly with `match`, `map`, `flatMap`, `None`, `Err`, or `Left`.

Condition-controlled loops use `while`. Use a brace-delimited body or `do`
followed by one statement or block (see [Short Bodies](#short-bodies)):

```txt
while current < 10 {
    current += 1
}

while current < 10 do current += 1
```

`while let` repeats while a refutable pattern continues to match. The source is
evaluated before every iteration, and bindings are visible only in the loop
body:

```txt
while let candidate <- current.next {
    println(candidate.value)
    current := candidate
}
```

Conditions use the same freely ordered Boolean/`let` clause grammar as `if`.
They are evaluated from left to right, short-circuit on the first failure, and
later clauses may use bindings created by earlier `let` clauses:

```txt
while let candidate <- current.next && candidate.value == expected {
    current := candidate
}

while running && let candidate <- current.next && candidate.value == expected {
    current := candidate
}
```

Both refutable pattern forms are supported:

```txt
while let Some { value as item } = nextItem() {
    consume(item)
}

while let item <- nextItem() {
    consume(item)
}
```

An irrefutable `while let` pattern is rejected; use a Boolean `while` condition
or bind the value inside the body instead.

Infinite loop:

```txt
while true {
    if done {
        break
    }
}
```

Skipping to the next iteration:

```txt
for item <- [1, 2, 3] {
    if item == 2 {
        continue
    }
    println(item)
}
```

## `match`

Statement form:

```txt
match value {
    case SomeX { value as x } => {
        println(x)
    }
    case OptionX.NoneX => {
        println("none")
    }
}
```

Expression form:

```txt
result = match value {
    case SomeX { value as x } => x
    case OptionX.NoneX => 0
}
```

Guards are supported on cases with `if ... =>`:

```txt
result = match value {
    case SomeX { value as x } if x > 10 => x
    case SomeX { value: _ } => 10
    case OptionX.NoneX => 0
}
```

The depth-zero `=>` terminates the guard and starts the case body. Arrows inside
explicitly delimited nested expressions retain their normal meaning, so a guard
may call a lambda such as `values.exists(value => value > 0)`.

Case alternatives use `|` between patterns. The alternatives share one guard and
one body:

```txt
result = match value {
    case Size.Small | Size.Medium => "common"
    case Size.Large => "large"
}
```

Alternatives are tried from left to right. Once one alternative matches, the
shared guard is evaluated exactly once. If the guard is false, matching proceeds
to the next written case rather than trying another alternative from the same
case:

```txt
result = match pair {
    case (0, _) | (_, 0) if allowed() => "accepted"
    case _ => "rejected"
}
```

For `(0, 0)`, `allowed()` is called once even though both alternatives could
match.

Sequence patterns can be used with both `Vector[T]` and `Array[T]` values in
`match` cases:

```txt
result = match values {
    case [] => "empty"
    case [only] => "single"
    case [first, second, ...rest] => "many"
}
```

`match` is always exhaustive; there is no separate partial-match form. Optional
results are ordinary values and must be expressed explicitly:

```txt
result Int? = match value {
    case SomeX { value as x } => Some(x)
    case OptionX.NoneX => None
}
```

To perform work for only one case, cover the remaining values explicitly:

```txt
match value {
    case SomeX { value as x } => println(x)
    case _ => ()
}
```

`match` always requires an explicit value and a block of cases: `match value { ... }`.

Every `match` branch must start with `case`.

Every case must have an explicit body after `=>`: an expression, `()` for Unit,
or a nonempty block. In an expression body, `{}` is empty construction and uses
the match expression's expected type. Without a concrete target, use `()` for
Unit.

```txt
match value {
    case Skip => ()
    case Empty => ()
    case Log { message } => {
        println(message)
    }
    case Other { message } => println(message)
}
```

Supported pattern families:

- wildcard: `_`
- whole-value alias: `_ as x`, `42 as value`, `None as none`,
  `Some { value } as some`, `[first, ...rest] as list`,
  `User { name } as user`
- literal/value patterns: `1`, `-1`, `-3.5`, `"hello"`, `true`
- case alternatives: `case A | B => ...`
- tuple patterns: `(x, y)`
- zero-payload cases and singletons: `None`, `Pending`, `Ready`
- optional payload shorthand: `^value`, equivalent to `Some { value }`
- named-field record patterns: `User { name }`, `Ok { value }`
- unheaded record patterns for statically known values: `{ name, age }`
- type patterns: `item Worker`, `_ Other`

Type patterns use erased outer-type matching at runtime. For generic declared types, match on the outer name only:

```txt
match value {
    case _ Box => ...
    case _ Bag => ...
}
```

Generic arguments inside runtime type patterns are intentionally rejected for now, so use `_ Box` rather than `_ Box[Int]`.

Rules:

- declared-union exhaustiveness is checked
- every `match` must be exhaustive; use a wildcard case when all remaining values share one result
- a bare case-head identifier is a named zero-payload case or singleton, never
  a new local binding; use `_ as value` to bind an otherwise unrestricted value
- object alternatives use their alternative name, bare or qualified;
  `Alternative()` is invalid
- class, shape, primitive, and interface type tests use `_ Type` or `value Type`
- named-field patterns must select at least one field; `Type {}` is invalid
- negative numeric patterns are limited to `-` followed by an integer or float
  literal; arbitrary negated expressions are not patterns

### Record Patterns

Classes, named shapes, anonymous shapes, and payload alternatives use the same
name-based record pattern language:

```txt
case User { name }                    # bind field 'name' as local 'name'
case User { location as home }        # bind field 'location' as local 'home'
case User { age: 18 }                 # apply a literal pattern to field 'age'
case User { location: Location { city } }
case Ok { value }
case Err { error }
```

The forms compose recursively. `field: pattern` may contain a literal, tuple,
list, type, union-alternative, class, shape, or another record pattern.

Rules:

- fields match by name, never declaration order
- omitted fields are ignored; record patterns are partial by default
- at least one field must be selected
- only visible fields may be named
- constructor parameters do not participate in matching
- `field` binds a local with the same name
- `field as local` binds the field under another local name
- `field: pattern` applies a nested pattern to the field value
- `Type { fields } as value` also binds the complete matched value
- duplicate fields are invalid and field order is irrelevant
- a record pattern with only binding fields is irrefutable after its type or case test succeeds
- literals, nested refutable patterns, and runtime type tests make the containing pattern refutable
- generic runtime patterns use erased outer names; write `Box { value }`, not `Box[Int] { value }`

The same typed pattern is accepted everywhere patterns are used:

```txt
let User { name, age } = unknown else return Err(NotAUser)

if let User { name } = value {
    println(name)
}

for let User { name } <- users {
    println(name)
}

match value {
    case User { name } => println(name)
}
```

When the value's concrete class, shape, anonymous-shape, or declared-union type is
already known, omit the type head:

```txt
let { name, age } = user
let { city } = location
let { tag } = outcome

let { name, age: 18 } = user else {
    return Err("expected an 18-year-old user")
}

match profile {
    case { name, age: 18 } => println(name)
    case _ => ()
}

```

For declared unions, alternative-specific payload fields require the
alternative head because the payload is not present on every alternative.
Interface values do not provide a concrete record layout and therefore require
a type or case pattern before record fields can be matched.

Named-value unpacking always uses braces, even when there is only one field.
Parenthesized constructor syntax is for construction, not patterns:

```txt
case Some { value as x } => ...
case Ok { value } => ...
case Err { error } => ...
case Box { value as item } => ...
case UserId { value as id } => ...

case Ok(value) => ... # invalid: use Ok { value }
```

This applies in every pattern position, including `let`, `if let`, `while let`,
and generators. Tuple patterns such as `(left, right)` and construction
expressions such as `Ok(value)` are unchanged.

Because prefix `^` constructs `Some` in expressions, it also matches `Some`
in pattern positions:

```txt
let ^value = maybeValue else return

if let ^value = maybeValue {
    println(value)
}

match maybeValue {
    case ^value => println(value)
    case None => ()
}
```

`^pattern` is exactly shorthand for `Some { value: pattern }`. It accepts any nested
pattern, supports whole-pattern aliases, and composes one layer at a time, so
`^^value` matches `Some { value: Some { value } }`. The source must have a compatible
`Option` type, and refutable `let` forms still require an `else` fallback.

Each named field accepts a complete nested pattern, not merely a binding:

```txt
case Some { value: 0 } => ...
case Some { value: _ } => ...
case Some { value: User { name } } => ...
case Box { value: Some { value as x } } => ...
case Ok { value Worker } => ...
case Some { value as x } as some => println(x, some.value)
```

Typed wildcard patterns compose at every nesting depth. Replacing a binding
name with `_` discards that binding without changing the available pattern
forms:

```txt
case _ Int => ...
case Some { value: _ Int } => ...
case (_ Int, _) => ...
case [_ Int, _ Str] => ...
case User { age: _ Int } => ...
```

Aliasing a union-alternative record pattern retains that concrete alternative view,
so the complete alias exposes the matched fields while the nested pattern
continues to bind or test its payload.

At any pattern site, `as` may alias the complete matched value. This includes
literals and list patterns:

```txt
case 42 as value => println(value)
case "str" as text => println(text)
case [first, second, third] as list => println(first, list.size)
case [first, second, ...rest] as list => println(rest.size, list.size)
```

The alias is introduced only when the complete inner pattern succeeds.
The same alias form works in `let`, `if let`, `while let`, `for let`, and
`match`:

```txt
let User { name } as user = value else return

if let User { name } as user = value {
    println(name, user.name)
}

while let Some { value } as some = current {
    println(value, some.value)
}

for let User { name } as user <- users {
    println(name, user.name)
}
```

Every pattern position uses this same grammar, including tuple and record
patterns. The surrounding construct determines whether the pattern may fail:

```txt
let (left, right) as pair = source

let (Some { value }, label) = pair else return

if let (Some { value }, label) = pair {
    println(value, label)
}

for let (left, right) as pair <- pairs {
    println(left + right, pair)
}

values = for {
    let (left, right) as pair <- pairs
} yield left + right + pair[0]
```

`let pattern = value` requires an irrefutable pattern. Adding `else` handles
a refutable pattern. `if let` permits refutable branching, while `for let`
requires the pattern to be irrefutable for every generated element. `match`
permits refutable patterns and checks coverage where the matched type is
closed.

Field aliases remain available inside record patterns, for example
`let { location as home } = user`.

Named data uses braces regardless of its number of fields. Fields are selected
by name; constructor parameters never participate in matching:

```txt
case User {
    name
    location as home
} => ...

case HttpError {
    status
    message
} => ...

case User(name, location) => ...       # invalid
case HttpError(status, message) => ... # invalid
```

Brace patterns must select at least one field. Omitted fields are ignored, but
an empty pattern such as `User {}` is redundant and rejected. Use a type
pattern when no fields are needed:

```txt
case _ User => ...       # match User and ignore the complete value
case user User => ...    # match User and bind the complete value
case User { name } => ...
case User { name } as user => ...
```

`User { name }` uses exactly the same runtime type test as `_ User`; braces add
field matching and do not select a different nominal or structural rule.
Interfaces and primitives support type patterns but not field patterns:

```txt
case value Str => ...
case reader Readable => ...
case _ Worker => ...
```

Use `_ as value` to bind a value without restricting its type:

```txt
case _ => ...
case _ as other => println(other)
```

Bare names match object alternatives or other singleton objects:

```txt
case None => ...
case Pending => ...
case Ready => ...
```

Zero-field classes and shapes use ordinary type patterns rather than empty
parentheses or braces:

```txt
case _ Marker => ...
case marker Marker => ...
```

`Type()` and `Type {}` are invalid patterns. Tuples remain positional because
tuples are positional data.

## Destructuring

Tuple destructuring:

```txt
let (left Int, right Str) = (5, "hello")
let (first, _, _) = tuple3
```

Tuple patterns must match the tuple's full arity. Use `_` for positions that
should be ignored; singleton tuple patterns such as `(first,)` are invalid.

Anonymous-shape and class destructuring use braces:

```txt
let { value Int, label Str } = { value: 7, label: "world" }
```

Class destructuring also uses braces:

```txt
let { left Int, right Str } = Box(9, "boxed")
```

Aliases use `as`:

```txt
let { location Str as loc, name as user } = user
```

Field pattern forms:

```txt
fieldName
fieldName Type
fieldName as localName
fieldName Type as localName
```

Brace destructuring for classes and anonymous shapes matches by field name.
That means:

- field order on the left does not matter
- partial destructuring is allowed by omission
- local aliases use `as`
- fields inaccessible at the destructuring site cannot be named
- `_` is not needed; just leave fields out

Examples:

```txt
let { name, location } = user
let { location, name } = user
let { location Str as loc, name as userName } = user
let { name } = user
```

Invalid because the names do not match fields:

```txt
let { usr, address } = user
```

Use the same name-based rule after binding an item in a `for` body or a
`for { ... } yield` `let` clause.

## Numeric semantics

`Int` is a signed 64-bit two's-complement integer. Integer arithmetic does not
silently change representation:

- `Int` versus `Int` arithmetic and ordering operate directly on 64-bit integers
- integer `+`, `-`, `*`, unary `-`, and their compound assignments panic when
  the mathematical result does not fit in a signed 64-bit integer
- integer `/` truncates toward zero and `%` has the sign of the dividend
- integer division or remainder by zero is a runtime error
- `Int.MIN / -1` panics; `Int.MIN % -1` is zero
- `Int.abs()` panics for `Int.MIN`; `Int.pow` panics when the result overflows
- `wrappingAdd`, `wrappingSub`, `wrappingMul`, and `wrappingNeg` perform explicit
  two's-complement wrapping modulo 2^64
- `checkedAdd`, `checkedSub`, `checkedMul`, and `checkedPow` return `None` on
  overflow; `checkedPow` also returns `None` for a negative exponent
- integer literals outside the signed 64-bit range are rejected

Overflow is an ordinary runtime panic, independent of build mode, with messages
such as `integer overflow: 9223372036854775807 + 1`. Use explicit checking when
failure is recoverable, or wrapping when modular arithmetic is intentional:

```txt
total = amount.checkedAdd(fee) ?? return Err("total too large")
hash = name.hash().wrappingMul(31).wrappingAdd(age)
```

Each checked binary method accepts one `Int` and returns `Int?`; `checkedPow`
accepts an `Int` exponent and returns `Int?`. The wrapping binary methods accept
one `Int` and return `Int`; `wrappingNeg()` takes no arguments and returns `Int`.

Decimal numeric literals may use `_` separators between digits. Separators do
not change the value and may appear independently in the integer, fractional,
and exponent digit sequences:

```txt
1_000_000
12.345_678
1.2e1_0
```

A separator must have a decimal digit on both sides. Forms such as `1__000`,
`1_`, and `1_.0` are invalid.

Literal range checking accounts for a directly applied unary minus. Therefore
`9223372036854775807` and `-9223372036854775808` are valid boundaries, while
`9223372036854775808` and `-9223372036854775809` are rejected.

`Float` is an IEEE-754 binary64 value. Float arithmetic, division, remainder,
and ordering follow IEEE-754 behavior. Division by zero may produce positive or
negative infinity, `0.0 / 0.0` produces NaN, and NaN is unordered: every
ordering comparison with NaN is false. Float equality with NaN is false and
float inequality with NaN is true.

Default float rendering, including `toStr()`, printing, and string
interpolation, uses decimal notation for zero and magnitudes from `0.001`
inclusive to `10_000_000` exclusive. Other finite values use scientific
notation with uppercase `E`, no redundant exponent sign or leading zeroes,
and a decimal point in the mantissa. Finite output preserves enough digits to
parse back to the same binary64 value; negative zero renders as `-0.0`.
Non-finite values render as `NaN`, `Infinity`, or `-Infinity`, without a `.0`
suffix. For example, `Float.MAX.toStr()` is `"1.7976931348623157E308"` and
`(1e-9).toStr()` is `"1.0E-9"`.

Scientific notation uses `e` or `E`, an optional exponent sign, and at least
one exponent digit. Without the decimal suffix `d`, an exponent makes the literal
a `Float`, even when the mantissa has no decimal point:

```txt
1e3
1.0e3
1e-9
2.5E+6
```

Mixed `Int`/`Float` arithmetic and ordering widen the `Int` operand to `Float`;
the result of mixed arithmetic is `Float`. That conversion can lose integer
precision. Equality remains stricter: `==` and `!=` require the same static
equality domain, so an `Int` and a `Float` are not directly comparable for
equality.

### Decimal Arithmetic

`Decimal` is an immutable arbitrary-precision decimal value, separate from
binary64 `Float`. A `d` suffix constructs a decimal directly from the source
digits, without an intermediate float. Separators and exponents are supported:

```txt
price = 19.99d
quantity = 3d
total = price * quantity             # exactly 59.97
small = 1e-9d
large = 1_000_000.00d
```

Addition, subtraction, multiplication, unary negation, and remainder are exact.
`/` is exact too: `1d / 8d` is `0.125d`, but `1d / 3d` panics because its
expansion does not terminate. Division and remainder by zero panic.
Rounded division and rescaling require an explicit scale and rounding mode:

```txt
third = 1d.divide(3d, scale = 2, rounding = Rounding.HalfEven)
rounded = 2.345d.round(2, HalfUp)     # 2.35
```

Scale counts digits after the decimal point; a negative scale rounds to tens,
hundreds, and so on. `Rounding` has these singleton alternatives:

- `Up`: away from zero.
- `Down`: toward zero.
- `Ceiling`: toward positive infinity.
- `Floor`: toward negative infinity.
- `HalfUp`: nearest, with ties away from zero.
- `HalfDown`: nearest, with ties toward zero.
- `HalfEven`: nearest, with ties to an even final digit.
- `Unnecessary`: panic if any nonzero digits must be discarded.

There is no ambient precision or rounding context. Scale is stored metadata:
`1.00d.scale` is `2`, and `1.00d.toStr()` is `"1.00"`. Arithmetic preserves
scale: addition and remainder use the larger operand scale, multiplication adds
scales, and exact division uses the scale difference, increasing it only as
needed for an exact result. Printing uses plain notation when scale is
nonnegative and the adjusted exponent is at least `-6`; otherwise it uses
scientific notation with uppercase `E` and an explicit exponent sign.

`Decimal` satisfies `Eq[Decimal]`, `Hashed[Decimal]`, and `Comparable[Decimal]`.
Equality and ordering are numeric, not scale-sensitive: `1.0d == 1.00d`, and
their hashes agree. This also applies inside shapes, tuples, sets, and map keys.
`abs()` returns a decimal; `compareTo(other)` returns a negative, zero, or
positive `Int`.

Construction and conversions are explicit:

```txt
parsed Decimal? = Decimal.parse("12345678901234567890.12345")
whole Decimal = 42.toDecimal()
converted Decimal? = 0.1.toDecimal()
integer Int? = 12.00d.toInt()        # Some(12); fractions/overflow yield None
approximation Float = 1.25d.toFloat()
```

`Decimal.parse` accepts signed decimal text with an optional exponent; invalid
text, separators, whitespace, NaN, infinities, or an out-of-range scale yield
`None`. `Float.toDecimal()` returns `None` for non-finite values. For finite
values it uses the ordinary round-trip `Float` rendering and removes redundant
trailing zeroes; it does not recover decimal digits already lost in a float.
`Decimal.toFloat()` may lose precision, underflow to zero, or overflow to infinity.
Mixed arithmetic, ordering, equality, and assignments involving `Decimal` and
`Int` or `Float` require explicit conversion. `Decimal(0.1)` is not a conversion.

`Json.decode[Decimal](text)` and `Json.stringify(value)` preserve decimal digits
without an intermediate binary float, including decimal fields in models.

The coefficient has arbitrary precision, subject to memory limits. Scale is a
signed 32-bit integer; scale overflow panics. Both runtimes bound temporary
power-of-ten alignment and exact-division expansion to 1,000,000 digits and
report a resource-limit panic instead of silently rounding. This does not cap
the stored coefficient precision or exponent: `1e1000001d` can be represented
and printed without constructing a million zeroes.

## Operators

Arithmetic:

- `+`
- `-`
- `*`
- `/`
- `%`

Comparison:

- `==`
- `!=`
- `<`
- `<=`
- `>`
- `>=`

Boolean:

- `!`
- `&&`
- `||`

Other operators / constructs:

- `.` for member access; `..` has no combined meaning and is rejected rather
  than being treated as one dot
- `is` and contextual `is not` for positive and negative runtime type checks
- `<-` for `for` iteration and success-case extraction in `if let` and `let ... else`
- `??` for extract-or-fallback through `Option`, `Result`, and `Either`
- `^` as shorthand for wrapping a value in `Some`
- `!` for unsafe extraction through `Option`, `Result`, and `Either`
- `fn(...) T` for function types
- `=>` for lambdas
- `=>` for match cases
- `with` for interface implementation and generic bounds
- `when` for generic bound and equality conditions
- `|` between type alternatives in a union and between alternatives in a match case
- `:` inside map types, map literals, and construction field lists

Expression precedence, from highest to lowest:

| Level | Forms | Associativity |
| --- | --- | --- |
| Primary | literals, groups, blocks, value-producing control flow | n/a |
| Postfix | calls, member access, indexing, slicing, `!` | left |
| Unary | `-`, `!`, `^`, `try` | right |
| Multiplicative | `*`, `/`, `%` | left |
| Additive | `+`, `-` | left |
| Comparison | `<`, `<=`, `>`, `>=` | non-associative |
| Type test | `is`, `is not` | non-associative |
| Equality | `==`, `!=` | non-associative |
| Boolean AND | `&&` | left |
| Boolean OR | `||` | left |
| Extract or fallback | `??` | right |

Comparison, equality, and runtime type-test operators cannot be chained without
parentheses:

```txt
a < b < c       # invalid
a == b == c     # invalid

a < b && b < c  # valid
(a == b) == c   # valid when the operand types permit it
```

Parenthesized subexpressions start a new comparison level, making unusual but
intentional Boolean comparisons explicit.

Value-producing `if / else`, `match`, and `for ... yield` are
primary expressions. After the control-flow expression closes, surrounding
postfix and infix parsing continues normally, and these forms may also appear as
operator operands:

```txt
value = if flag { 10 } else { 20 } - 1

value = match flag {
    case true => 10
    case false => 20
} - 1

value = 1 + if flag { 2 } else { 3 }
```

Examples:

```txt
counter is Counter
for item <- items {
}
fn(Int) Str
case SomeX { value as x } => x
class Box[T] with Named
pair = ("a", 1)
name = maybeName ?? "unknown"
```

Shape copy, extension, and collision-protected merge:

```txt
copy = { ...user }
extended = {
    ...user
    location: "New York"
}
merged = {
    ...named
    ...located
}
```

Operator declarations use symbolic `fn` forms on interfaces and classes. Shared
declared-union behavior belongs in an extension block on the union:

```txt
fn +(other Vec) Vec = Vec(this[0] + other[0], this[1] + other[1])
fn -() Vec = Vec(-this[0], -this[1])
fn [](index Int) Int = this.items[index]
```

Current operator overloading constraints:

- Allowed to overload:
  - arithmetic: `+`, `-`, `*`, `/`, `%`
  - unary: unary `-`
  - indexing: `[]`
- Not allowed to overload:
  - logical operators: `&&`, `||`, `!`
  - equality operators: `==`, `!=`
  - symbolic collection/custom forms: `:+`, `:-`, `++`, `--`, `::`
- Comparison operators use intrinsic numeric and string ordering, or `Comparable[T]` for user-defined values. `Comparable[T]` declares `compareTo(other T) Int`.
- `==` and `!=` use the applicable `Eq[T]` contract and cannot be overloaded independently.
- Reference identity is expressed by equality between opaque `referenceId` values; `ReferenceId` equality and hashing cannot be overloaded.
- Standard collections do not define symbolic operators like `:+`, `:-`, `++`, or `--`; collection APIs should prefer searchable method names.
- `:` is brace-entry syntax only, not an overloadable operator.
- The spellings `:+`, `:-`, `++`, `--`, and `::` are unsupported operators and produce `unsupported_operator` lexer diagnostics.

Newline continuation:

- Ordinary expressions are newline-sensitive except at explicit continuation points.
- A newline continues the current expression only when the previous line clearly ends in a continuation form, except postfix chains may continue when the next line starts with `.`.
- Continuation tokens:
  - binary operators: `+`, `-`, `*`, `/`, `%`, `&&`, `||`, `==`, `!=`, `<`, `<=`, `>`, `>=`
  - extraction/fallback operators: `??`
  - unary prefixes: unary `-`, `!`, `^`, `try`
  - runtime type check keywords: `is`, and contextual `not` after `is`
  - match arrow: `=>`
  - separators / chaining markers: `,`, `.`
- Delimited forms allow layout after opening delimiters and after commas, but they do not make leading binary operators valid by themselves.
- Operators that require a right-hand expression may start that expression on
  the same line or the next indented line: `=`, `:=`, `+=`, `-=`, `*=`, `/=`,
  `%=`, and `<-`.
- Named function and method declarations require `fn` and have three accepted body forms:
  - `fn name(...) { ... }` for direct block bodies
  - `fn name(...) = { ... }` for expression-style block bodies
  - `fn name(...) = expr` for expression bodies
- A named function or method without an explicit return type returns `Unit` in all three forms. Non-`Unit` return types are never inferred from named callable bodies.
- Getter declarations begin with `get`, omit a parameter list, require a return type, and use the same block or expression body forms.
- Constructor declarations begin with `new` and use the constructor body forms documented above.
- A newline after `then`, `do`, `else`, or `yield` is layout. `yield` takes one expression;
  expression `else` takes one expression, while statement `else` and
  `let ... else` take one statement or their permitted brace body. Multiple
  statements require an explicit block; indentation does not determine scope.
- So this is valid:

```txt
a =
    1 + 2

var total = 0
total +=
    calculateTotal()

let item <-
    findItem()
else return
```

- while this stays valid:

```txt
a = 1 +
    2

updated = User {
    ...user
    age: 42
}
```

- but this is invalid:

```txt
a = 1
    + 2
```

- and this also stays valid:

```txt
fn value() Int =
    1 + 2

if flag {
    return 1
}
```

- Dot chaining allows both trailing-dot and line-leading postfix styles:

```txt
size = "hello".
    size

size = "hello"
    .size
```

## Visibility

Top-level definitions are private by default. Use `public` deliberately for an
external API and `internal` for declarations shared by files with the same
`module` name:

```txt
fn normalize(value Str) Str = value.trim()       # source-file private
internal fn normalizeRecord(value Str) Str = ... # visible in this module
public fn parse(value Str) Result[Data, Str] = ...
```

This default applies to top-level functions, immutable bindings, annotations,
interfaces, mixins, classes, shapes, objects, transparent aliases, and declared
unions. Top-level mutable bindings are not allowed; mutable module state must
live inside named objects, class instances, or function locals.

Members use the opposite default: fields, methods, getters, constructors,
nested declarations, and extension methods are public unless marked
`internal` or `private`. A public member does not publish its containing type,
and a nested declaration cannot be more visible than any declaration that
contains it.

```txt
public class Client {
    private endpoint Str = "local"

    fn send(message Str) = ...            # public
    private fn normalize(value Str) Str = ...
}
```

Interface contract members are always public. Declaring an interface itself
as private or internal is valid, but `private` and `internal` are rejected on
its members. Implementations cannot satisfy a public interface method or
getter with a less-visible member. A compatible public field is the one
exception described in the interface section: it may implement a read-only
getter requirement directly.

An exposed signature cannot name a less-visible type. Public signatures may
name only public types; internal signatures may name public or internal types.
This applies recursively to parameters, return types, fields, generic
arguments and bounds, transparent aliases, and exported immutable bindings.
Reduce the API visibility or raise the named type's visibility to resolve such
an error.

`private` top-level declarations are local to their source file. Private
members are local to their declaring type; a class method may access private
members on another instance of that class. Extension methods cannot access
private members.

Shape fields are public by default and may be restricted explicitly.
Annotation fields are always public metadata and cannot be `internal` or
`private`.

## Notes

This file is meant to describe the current surface syntax.

Ideas that are still under discussion belong in `features.md`, not here.
