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
        if value == 2 then continue
        if value > 4 then break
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
  records: {
    label: 'Shapes & collections',
    entry: 'main.lum',
    files: {
      'main.lum': `shape Quote {
    name Str
    price Decimal

    # A getter has a return arrow and no parameters; read it like a field.
    tier -> Str = if this.price > 10d then "premium" else "standard"

    fn describe -> Str =
        this.name + " costs " + this.price.toStr()
}

fn main {
    # Shapes have generated named and positional field constructors.
    north = Quote { name: "North", price: 12.50d }
    south = Quote("South", 8.25d)
    quotes = [north, south]
    for quote <- quotes {
        println(quote.describe(), "-", quote.tier)
    }

    total = quotes.fold(0d, (sum, quote) => sum + quote.price)
    println("Total:", total)

    byName [Str: Quote] = ["North": north]
    byName["South"] := south
    selected = byName["South"] ?? Quote("Unknown", 0d)
    println("Lookup:", selected.describe())
    println("Entries:", byName.size)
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
