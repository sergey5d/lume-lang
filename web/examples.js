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
    while count < 3 do count += 1
    println("Count:", count)

    if count == 3 then println("Finished")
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
    let number <- value else return value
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
    while true {}
}
`,
    },
  },
};
