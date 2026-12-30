export const examples = {
  hello: {
    label: 'Hello, browser',
    entry: 'main.lum',
    files: {
      'main.lum': `fn main {
    println("Hello, browser.")
    println("Lume is running locally in WebAssembly.")

    total = [1, 2, 3, 4].fold(0, (sum, value) => sum + value)
    println("Total:", total)
}
`,
    },
  },
  types: {
    label: 'Base types',
    entry: 'main.lum',
    files: {
      'main.lum': `fn main {
    # Int is a 64-bit integer. Overflow panics; checked methods return an Option.
    count Int = 42
    println("Int:", count + 8, count / 5, count % 5, 2.pow(10))
    println("checked:", count.checkedMul(1000000000000000000) ?? -1)

    # Float is a 64-bit IEEE-754 number; its literals carry a decimal point.
    ratio Float = 2.5
    println("Float:", ratio * 2.0, ratio.floor(), 10.0 / 4.0)

    # Decimal is exact; its literals end in d.
    price Decimal = 19.99d
    println("Decimal:", price * 3d, price + 0.01d, price.scale)

    # Str supports interpolation with $name and \${expression}.
    name Str = "Lume"
    println("Str:", "Hello, $name", "\${name.size} chars", name.toUpper(), name.contains("um"))

    # Char is one Unicode scalar value, taken from a string.
    initial Char = name.charAt(0)!
    println("Char:", initial, initial.repeat(3))

    # Bool
    ready Bool = count > 40 && !name.isEmpty
    println("Bool:", ready, !ready)

    # Conversions are explicit method calls; parsing returns an Option.
    println("convert:", count.toFloat(), ratio.toInt(), count.toDecimal(), Int.parse("7") ?? 0, Float.parse("x") ?? 0.0)
}
`,
    },
  },
  guards: {
    label: 'Short guards & loops',
    entry: 'main.lum',
    files: {
      'main.lum': `fn describe(value Int) -> Str =
    if value < 0 then "negative"
    else if value == 0 then "zero"
    else "positive"

fn main {
    for value <- [-1, 0, 1] do println(value, describe(value))

    var count = 0
    for count < 3 do count += 1
    println("Count:", count)

    if count == 3 then println("Finished")
}
`,
    },
  },
  branching: {
    label: 'If & match',
    entry: 'main.lum',
    files: {
      'main.lum': `type Shape =
    class Circle { radius Float }
    | class Rect {
        width Float
        height Float
    }
    | object Empty {}

# match is an expression here; every alternative of the union is covered.
fn area(figure Shape) -> Float =
    match figure {
        case Circle { radius } => 3.0 * radius * radius
        case Rect { width, height } => width * height
        case Shape.Empty => 0.0
    }

fn describe(value Int) -> Str {
    # A braced if is a statement.
    if value < 0 {
        return "negative"
    }
    # "then" introduces a one-statement branch and may be omitted before
    # return, break, continue or yield; "else if" chains further tests.
    if value == 0 return "zero"
    else if value < 10 return "small"
    # An if used as a value needs an else.
    if value % 2 == 0 then "big even" else "big odd"
}

fn main {
    for value <- [-5, 0, 7, 12, 13] do println(value, "is", describe(value))

    # "if let" runs the branch when the pattern matches.
    maybe Int? = Some(4)
    missing Int? = None
    if let n <- maybe then println("got", n)

    # "&& let" chains extractions and Boolean checks left to right.
    if let n <- maybe && let m <- missing {
        println(n + m)
    } else {
        println("one value is missing")
    }

    # A runtime type test narrows the value inside the branch.
    anything Any = "text"
    if anything is Str then println("a string of size", anything.size)

    shapes [Shape] = [Circle(1.0), Rect(2.0, 3.0), Shape.Empty]
    for figure <- shapes do println("area", area(figure))

    # Literal patterns, alternatives with |, guards with if, and a wildcard.
    for n <- [0, 1, 2, 15, 40] {
        label = match n {
            case 0 => "zero"
            case 1 | 2 => "one or two"
            case _ if n > 20 => "large"
            case _ => "some"
        }
        println(n, label)
    }

    # Sequence patterns take a vector apart.
    lists [[Int]] = [[], [1], [1, 2, 3]]
    for list <- lists {
        println(match list {
            case [] => "empty"
            case [only] => "only \${only}"
            case [first, ...rest] => "first \${first} then \${rest.size} more"
        })
    }

    # ^value matches Some; None matches the absent case.
    println(match maybe {
        case ^v => "some \${v}"
        case None => "none"
    })
}
`,
    },
  },
  loops: {
    label: 'For loops & destructuring',
    entry: 'main.lum',
    files: {
      'main.lum': `class Employee {
    name Str
    salary Int
}

fn main {
    # A condition loop, "for condition { ... }", repeats while the Bool holds.
    var attempts = 0
    for attempts < 3 {
        attempts += 1
        println("Attempt", attempts)
    }

    # "for true" repeats until break; "?? break" leaves once the queue is empty.
    queue = ["first", "second"]
    var index = 0
    for true {
        task = queue.at(index) ?? break
        index += 1
        println("Task:", task)
    }

    # A generator loop, "for pattern <- source { ... }", visits every element.
    # "continue" skips to the next element and "break" leaves the loop early.
    for value <- [1, 2, 3, 4, 5] {
        if value == 2 continue
        if value > 4 break
        println("Value:", value)
    }

    # A pair destructures into its two halves; "do" takes a one-statement body.
    scores = [Pair("Ada", 91), Pair("Bob", 78)]
    for (name, score) <- scores do println(name, "scored", score)

    # An anonymous shape destructures by field name.
    points = [{ x: 1, y: 2 }, { x: 3, y: 4 }]
    for { x, y } <- points {
        println("Point:", x, y)
    }

    # A class destructures with its name and fields; "as" keeps the whole value.
    staff = [Employee("Cara", 5200), Employee("Dan", 4800)]
    for Employee { name, salary } <- staff {
        println(name, "earns", salary)
    }
    for Employee { name } as employee <- staff {
        println(name, "is", employee.salary > 5000)
    }

    # Either form is an expression when its body yields.
    doubled = for value <- [1, 2, 3] yield value * 2
    println("Doubled:", doubled)
    var left = 3
    countdown = for left > 0 {
        yield left
        left -= 1
    }
    println("Countdown:", countdown)
}
`,
    },
  },
  collections: {
    label: 'Collections & pairs',
    entry: 'main.lum',
    files: {
      'main.lum': `fn main {
    # Vector: short type [T], long type Vector[T]. A literal lists its items,
    # and [] is an empty vector when the type says so.
    names [Str] = ["Ada", "Grace"]
    more Vector[Str] = Vector("Linus")
    none [Str] = []
    names.add("Linus")
    println(names, names.size, names.first ?? "?", none.isEmpty)
    println(names.map(n => n.size), names.filter(n => n.size > 3), more)

    # Slices use half-open [start:end] brackets and return a fresh vector.
    # Either bound may be omitted.
    numbers [Int] = [10, 20, 30, 40, 50]
    println(numbers[: 2], numbers[1: 3], numbers[3:], numbers[:])

    # Map: short type [K: V], long type Map[K, V]. A literal is [key: value],
    # and [] is an empty map when the type says so.
    ages [Str: Int] = ["Ada": 36, "Grace": 45]
    lookup Map[Str, Int] = Map()
    noAges [Str: Int] = []
    ages["Linus"] := 55
    lookup["one"] := 1
    println(ages["Ada"] ?? 0, ages.contains("Bob"), ages.size, lookup, noAges.isEmpty)
    for (name, age) <- ages do println(name, age)
    println(ages.keys(), ages.values())

    # Pair: type Pair[A, B], built by name. There is no tuple literal.
    pair Pair[Str, Int] = Pair("answer", 42)
    let (label, number) = pair
    println(pair.first, pair.second, label, number)

    # Array: fixed size, type Array[T] only. Build it with Array(...),
    # Array.fill or Array.generate.
    fixed Array[Int] = Array(1, 2, 3)
    zeros Array[Int] = Array.fill(3, 0)
    squares Array[Int] = Array.generate(4, i => i * i)
    fixed.setAt(0, 10)
    println(fixed, zeros, squares, squares.at(2) ?? 0)

    # Range: Range(start, end) counts from start up to, but not including, end.
    # A third argument is the step; count down with a negative one. There is
    # no range literal.
    for i <- Range(1, 4) do println("step", i)
    evens = for i <- Range(0, 10, 2) yield i
    countdown = for i <- Range(3, 0, -1) yield i
    println(evens, countdown)

    # The shorthands nest.
    matrix [[Int]] = [[1, 2], [3, 4]]
    groups [Str: [Int]] = ["odd": [1, 3], "even": [2, 4]]
    println(matrix[1][0], groups["even"] ?? [])
}
`,
    },
  },
  shapes: {
    label: 'Shapes',
    entry: 'main.lum',
    files: {
      'main.lum': `# A shape is a named record: fields, plus optional getters and methods.
shape Point {
    x Int
    y Int

    fn moved(dx Int, dy Int) -> Point = Point { x: this.x + dx, y: this.y + dy }
}

shape Point3D {
    x Int
    y Int
    z Int
}

# Functions can take and return anonymous shapes; the type is written inline.
fn midpoint(a { x Int, y Int }, b { x Int, y Int }) -> { x Int, y Int } =
    { x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 }

# Destructure in match; a literal field value is a test, a bare name binds.
fn describe(point Point) -> Str = match point {
    case Point { x: 0, y } => "on the y axis at $y"
    case Point { x, y } => "at $x, $y"
}

fn main {
    # Named shapes construct by field name or by position.
    origin = Point { x: 0, y: 0 }
    corner = Point(4, 6)
    println("shape:", origin.x, corner.y, corner.moved(1, 1).x)

    # An anonymous shape is a value with named fields and no declaration.
    # Its type is inferred, or written inline as { x Int, y Int }.
    cursor = { x: 2, y: 3 }
    typed { x Int, y Int } = { x: 5, y: 5 }
    println("anonymous:", cursor.x, typed.y)

    # A named shape assigns to an anonymous shape with the same fields.
    plain { x Int, y Int } = corner
    println("to anonymous:", plain.x, plain.y)

    # A declared type turns an anonymous literal into that named shape.
    pinned Point = { x: 7, y: 8 }
    println("from literal:", pinned.moved(-7, -8).x)

    # Spread copies fields. Name the target to keep a named shape; bare braces
    # build a new anonymous shape. An explicit field wins over a spread.
    lifted = Point3D { ...corner, z: 9 }
    shifted = { ...corner, x: 10 }
    flattened Point = { ...lifted }
    println("spread:", lifted.z, shifted.x, shifted.y, flattened.x)

    # Named shapes flow into anonymous parameters; the result is anonymous.
    middle = midpoint(origin, corner)
    println("midpoint:", middle.x, middle.y)

    # Destructure by field name in let.
    let { x, y } = corner
    println("let:", x, y)

    println("match:", describe(origin), "/", describe(corner))
}
`,
    },
  },
  modules: {
    label: 'A two-file project',
    entry: 'main.lum',
    files: {
      'main.lum': `use pricing as prices

fn main {
    println("Price:", prices.discounted(25.00d))
}
`,
      'pricing.lum': `module pricing

public fn discounted(price Decimal) -> Decimal =
    price * 0.8d
`,
    },
  },
  functions: {
    label: 'Functions & lambdas',
    entry: 'main.lum',
    files: {
      'main.lum': `# A function has typed parameters and a return arrow.
fn square(value Int) -> Int = value * value

# A function type lists parameter types and the result. A bare fn is a
# callable that returns nothing.
fn applyTwice(op fn(Int) -> Int, value Int) -> Int = op(op(value))

fn repeat(times Int, action fn) {
    var left = times
    for left > 0 {
        action()
        left -= 1
    }
}

fn main {
    # A lambda takes its parameter types from the expected function type.
    println("Twice:", applyTwice(n => n + 3, 1))
    println("Named:", applyTwice(square, 3))

    # A lambda bound to a name declares its own parameter types.
    double = (n Int) => n * 2
    println("Doubled:", [1, 2, 3].map(double))

    # A zero-parameter lambda is a trailing block.
    repeat(2, { => println("Tick") })

    # A local function lives inside a body and may infer its return type.
    fn label(value Int) -> _ = if value > 2 then "big" else "small"
    println("Labels:", [1, 5].map(label))

    # A local function may omit parameter types and infer its return type;
    # each call checks the body for the argument types it receives.
    fn show(x) -> _ = "<" + x.toStr() + ">"
    println(show(7), show("seven"), show(true))

    # Used as a value, it needs a function type that selects one specialization.
    render fn(Decimal) -> Str = show
    println(render(1.5d))
}
`,
    },
  },
  json: {
    label: 'JSON & regular expressions',
    entry: 'main.lum',
    files: {
      'main.lum': `use lume/json/{Json}
use lume/regex/{Regex}

fn main {
    values [Int] = Json.decode[[Int]]("[2, 4, 6]")!
    println("Items:", values.size)
    println("Total:", values.fold(0, (sum, value) => sum + value))

    word = Regex.compile("[a-z]+")!
    println("Matches:", word.matches("hello"))
}
`,
    },
  },
  extraction: {
    label: 'Options, results & try',
    entry: 'main.lum',
    files: {
      'main.lum': `use lume/json/{Json}

fn increment(value Int?) -> Int? {
    number = value ?? return None
    ^(number + 1)
}

fn parseTotal(text Str) -> Result[Int, Str] {
    numbers [Int] = try Json.decode[[Int]](text)
    Ok(numbers.fold(0, (sum, value) => sum + value))
}

fn increase(value Either[Str, Int]) -> Either[Str, Int] {
    number = value ?? return value
    Right(number + 1)
}

fn main {
    println("Option:", increment(^4) ?? 0)
    println("Missing option:", increment(None) ?? 0)
    println("Result:", parseTotal("[2, 4, 6]")!)
    println("Invalid JSON:", parseTotal("invalid").isErr)
    println("Either:", increase(Right(8))!)
    println("Left:", increase(Left("missing")).isLeft)
}
`,
    },
  },
  limits: {
    label: 'Try the execution limit',
    entry: 'main.lum',
    files: {
      'main.lum': `fn main {
    defer println("Cleanup still runs on a managed limit error.")
    println("Starting a deliberately infinite loop...")
    for true {}
}
`,
    },
  },
};
