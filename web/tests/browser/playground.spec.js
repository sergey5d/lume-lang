import { test as base, expect } from '@playwright/test';
import { readFile } from 'node:fs/promises';

const test = base.extend({
  pageRequests: [async ({ page }, use) => {
    const requests = [];
    const recordRequest = request => requests.push(request.url());
    // Start before the first navigation; a reload may reuse Firefox's font cache.
    page.on('request', recordRequest);
    try {
      await use(requests);
    } finally {
      page.off('request', recordRequest);
    }
  }, { auto: true }],
});

test.beforeEach(async ({ page }) => {
  await page.goto('/');
  await expect(page.getByRole('button', { name: 'Run', exact: true })).toBeEnabled();
});

test('opening the HTML file directly explains how to serve it', async ({ page }) => {
  const moduleRequests = [];
  page.on('request', request => { if (request.url().endsWith('.js')) moduleRequests.push(request.url()); });
  await page.goto(new URL('../../index.html', import.meta.url).href);
  await expect(page.getByRole('alert')).toContainText('npm --prefix web run serve');
  await expect(page.locator('#status')).toHaveText('HTTP server required');
  for (const name of ['Run', 'Check', 'Format', 'Clear output']) {
    await expect(page.getByRole('button', { name, exact: true })).toBeDisabled();
  }
  await expect(page.getByRole('link', { name: 'http://127.0.0.1:8787/' })).toHaveAttribute('href', 'http://127.0.0.1:8787/');
  expect(moduleRequests).toEqual([]);
});

test('a startup module failure is visible instead of leaving inert controls', async ({ page }) => {
  await page.route('**/playground.js', route => route.abort());
  await page.reload();
  await expect(page.locator('#status')).toHaveText('Playground failed to load');
  await expect(page.getByLabel('Program output')).toContainText('Could not load the playground modules');
  await expect(page.getByRole('button', { name: 'Run', exact: true })).toBeDisabled();
});

test('clear output removes the printed output and return value without changing the program', async ({ page }) => {
  const editor = page.getByLabel('Source editor');
  const output = page.getByLabel('Program output');
  const returned = page.locator('#return-value');
  const diagnostics = page.getByLabel('Diagnostics');
  const run = page.getByRole('button', { name: 'Run', exact: true });
  await editor.fill('fn main() -> Int {\n    var result Int = 7\n    println("clear me")\n    result\n}');
  await run.click();
  await expect(output).toHaveText('clear me');
  await expect(returned).toHaveText('Returned / 7');
  await expect(diagnostics).toContainText('never reassigned');

  await page.getByRole('button', { name: 'Clear output', exact: true }).click();
  await expect(output).toBeEmpty();
  await expect(returned).toBeHidden();
  await expect(diagnostics).toContainText('never reassigned');
  await expect(page.locator('#status')).toHaveText('Finished');

  await run.click();
  await expect(output).toHaveText('clear me');
  await expect(returned).toHaveText('Returned / 7');
});

for (const [example, expected] of [
  ['hello', 'Total: 10'],
  ['types', 'Int: 50 8 2 1024\nchecked: -1\nFloat: 5.0 2.0 2.5\nDecimal: 59.97 20.00 2\nStr: Hello, Lume 4 chars LUME true\nChar: L LLL\nBool: true false\nconvert: 42.0 2 42 7 0.0'],
  ['guards', '-1 negative\n0 zero\n1 positive\nCount: 3\nFinished'],
  ['branching', '-5 is negative\n0 is zero\n7 is small\n12 is big even\n13 is big odd\ngot 4\none value is missing\na string of size 4\narea 3.0\narea 6.0\narea 0.0\n0 zero\n1 one or two\n2 one or two\n15 some\n40 large\nempty\nonly 1\nfirst 1 then 2 more\nsome 4'],
  ['loops', 'Attempt 1\nAttempt 2\nAttempt 3\nTask: first\nTask: second\nValue: 1\nValue: 3\nValue: 4\nAda scored 91\nBob scored 78\nPoint: 1 2\nPoint: 3 4\nCara earns 5200\nDan earns 4800\nCara is true\nDan is false\nDoubled: [2,4,6]\nCountdown: [3,2,1]'],
  ['collections', '[Ada,Grace,Linus] 3 Ada true\n[3,5,5] [Grace,Linus] [Linus]\n[10,20] [20,30] [40,50] [10,20,30,40,50]\n36 false 3 Map(one: 1) true\nAda 36\nGrace 45\nLinus 55\n[Ada,Grace,Linus] [36,45,55]\nanswer 42 answer 42\n[10,2,3] [0,0,0] [0,1,4,9] 4\nstep 1\nstep 2\nstep 3\n[0,2,4,6,8] [3,2,1]\n3 [2,4]'],
  ['shapes', 'shape: 0 6 5\nanonymous: 2 5\nto anonymous: 4 6\nfrom literal: 0\nspread: 9 10 6 4\nmidpoint: 2 3\nlet: 4 6\nmatch: on the y axis at 0 / at 4, 6'],
  ['modules', 'Price: 20.000'],
  ['functions', 'Twice: 7\nNamed: 81\nDoubled: [2,4,6]\nTick\nTick\nLabels: [small,big]\n<7> <seven> <true>\n<1.5>'],
  ['json', 'Total: 12'],
  ['extraction', 'Option: 5\nMissing option: 0\nResult: 12\nInvalid JSON: true\nEither: 9\nLeft: true'],
  ['limits', 'Cleanup still runs'],
]) {
  test(`${example} checks, formats, and runs in a real Wasm worker`, async ({ page }) => {
    await page.getByLabel('Choose an example').selectOption(example);
    await page.getByRole('button', { name: 'Check', exact: true }).click();
    await expect(page.locator('#status')).toHaveText('No errors', { timeout: 30_000 });
    for (const path of await page.getByRole('tab').allTextContents()) {
      await page.getByRole('tab', { name: path, exact: true }).click();
      await page.getByRole('button', { name: 'Format', exact: true }).click();
      await expect(page.locator('#status')).toHaveText('Formatted', { timeout: 30_000 });
    }
    await page.getByRole('button', { name: 'Check', exact: true }).click();
    await expect(page.locator('#status')).toHaveText('No errors', { timeout: 30_000 });
    await page.getByRole('button', { name: 'Run', exact: true }).click();
    await expect(page.getByRole('button', { name: 'Stop', exact: true })).toBeDisabled({ timeout: 30_000 });
    await expect(page.getByLabel('Program output')).toContainText(expected);
    if (example === 'limits') await expect(page.locator('#diagnostics')).toContainText('execution_limit');
    else await expect(page.locator('#status')).toHaveText('Finished');
  });
}

test('short bodies preserve scope and control flow before and after formatting', async ({ page }) => {
  const source = await readFile(new URL('../../../examples/features/short_bodies.lum', import.meta.url), 'utf8');
  const results = await page.evaluate(async source => {
    const { LumeClient } = await import('/sdk.js');
    const sdk = new LumeClient({ timeoutMs: 30_000 });
    const project = { entry: 'main.lum', files: { 'main.lum': source } };
    const original = await sdk.run(project);
    const formatted = await sdk.format(source);
    const rerun = await sdk.run({ ...project, files: { 'main.lum': formatted.text } });
    return { original, formatted, rerun };
  }, source);
  expect(results.original.diagnostics).toEqual([]);
  expect(results.original.output).toBe('short bodies ok\n');
  expect(results.formatted.diagnostics).toEqual([]);
  expect(results.rerun.diagnostics).toEqual([]);
  expect(results.rerun.output).toBe(results.original.output);
});

test('short if block tails keep shape construction and expression continuation', async ({ page }) => {
  const source = await readFile(new URL('../../../examples/issues/short_if_expression_block_body.lum', import.meta.url), 'utf8');
  const results = await page.evaluate(async source => {
    const { LumeClient } = await import('/sdk.js');
    const sdk = new LumeClient({ timeoutMs: 30_000 });
    const project = { entry: 'main.lum', files: { 'main.lum': source } };
    const original = await sdk.run(project);
    const formatted = await sdk.format(source);
    const rerun = await sdk.run({ ...project, files: { 'main.lum': formatted.text } });
    return { original, formatted, rerun };
  }, source);
  expect(results.original.diagnostics).toEqual([]);
  expect(results.original.output).toBe('short if block bodies ok\n');
  expect(results.formatted.diagnostics).toEqual([]);
  expect(results.rerun.diagnostics).toEqual([]);
  expect(results.rerun.output).toBe(results.original.output);
});

test('nested short conditionals format according to their actual else ownership', async ({ page }) => {
  const expected = await readFile(new URL('../../../examples/issues/nested_short_if_formatting.lum', import.meta.url), 'utf8');
  const source = expected.split('\n').map(line => line.trimStart()).join('\n');
  const results = await page.evaluate(async source => {
    const { LumeClient } = await import('/sdk.js');
    const sdk = new LumeClient({ timeoutMs: 30_000 });
    const project = { entry: 'main.lum', files: { 'main.lum': source } };
    const original = await sdk.run(project);
    const formatted = await sdk.format(source);
    const second = await sdk.format(formatted.text);
    const rerun = await sdk.run({ ...project, files: { 'main.lum': formatted.text } });
    return { original, formatted, second, rerun };
  }, source);
  expect(results.original.diagnostics).toEqual([]);
  expect(results.original.output).toBe('inner else\nafter\n');
  expect(results.formatted.diagnostics).toEqual([]);
  expect(results.formatted.text).toBe(expected);
  expect(results.second.diagnostics).toEqual([]);
  expect(results.second.text).toBe(results.formatted.text);
  expect(results.rerun.diagnostics).toEqual([]);
  expect(results.rerun.output).toBe(results.original.output);
});

test('the README order report runs with JSON decoding and error propagation', async ({ page }) => {
  const source = await readFile(new URL('../../../examples/readme_order_report.lum', import.meta.url), 'utf8');
  const result = await page.evaluate(async source => {
    const { LumeClient } = await import('/sdk.js');
    const sdk = new LumeClient({ timeoutMs: 30_000 });
    return sdk.run({ entry: 'examples/readme_order_report.lum', files: { 'examples/readme_order_report.lum': source } });
  }, source);
  expect(result.diagnostics).toEqual([]);
  expect(result.output).toBe('Daily orders\nMira: orders=2, total=30.00\nNoah: orders=1, total=8.75\nInvalid orders: order 1: quantity must be positive\n');
});

test('mixin aliases select original implementations on the consuming receiver', async ({ page }) => {
  const files = {};
  for (const name of ['mixin_aliases', 'mixins_support']) {
    files[`examples/${name}.lum`] = await readFile(new URL(`../../../examples/features/${name}.lum`, import.meta.url), 'utf8');
  }
  const result = await page.evaluate(async files => {
    const { LumeClient } = await import('/sdk.js');
    const sdk = new LumeClient({ timeoutMs: 30_000 });
    return sdk.run({ entry: 'examples/mixin_aliases.lum', files });
  }, files);
  expect(result.diagnostics).toEqual([]);
  expect(result.output).toBe('mixin aliases ok\n');
});

test('anonymous object members shadow enclosing mixin aliases', async ({ page }) => {
  const source = await readFile(new URL('../../../examples/issues/mixin_alias_anonymous_object_members.lum', import.meta.url), 'utf8');
  const result = await page.evaluate(async source => {
    const { LumeClient } = await import('/sdk.js');
    return new LumeClient({ timeoutMs: 30_000 }).run({ entry: 'main.lum', files: { 'main.lum': source } });
  }, source);
  expect(result.diagnostics).toEqual([]);
  expect(result.output).toBe('mixin alias anonymous object scope ok\n');
});

test('mixin aliases do not capture type arguments or become index values', async ({ page }) => {
  const source = await readFile(new URL('../../../examples/issues/mixin_alias_type_arguments.lum', import.meta.url), 'utf8');
  const results = await page.evaluate(async source => {
    const { LumeClient } = await import('/sdk.js');
    const sdk = new LumeClient({ timeoutMs: 30_000 });
    const valid = await sdk.run({ entry: 'main.lum', files: { 'main.lum': source } });
    const invalid = await sdk.check({ entry: 'main.lum', files: { 'main.lum': `
mixin Parts {}
class Host {
    mix Parts as Int
    fn run() -> Int = [42][Int]
}
fn main() { println(Host().run()) }
` } });
    return { valid, invalid };
  }, source);
  expect(results.valid.diagnostics).toEqual([]);
  expect(results.valid.output).toBe('mixin alias type arguments ok\n');
  expect(results.invalid.diagnostics.some(diagnostic => diagnostic.code === 'invalid_mixin_alias_value')).toBe(true);
});

test('typed declarations construct classes without propagating class targets', async ({ page }) => {
  const source = await readFile(new URL('../../../examples/features/declaration_construction.lum', import.meta.url), 'utf8');
  const result = await page.evaluate(async source => {
    const { LumeClient } = await import('/sdk.js');
    return new LumeClient({ timeoutMs: 30_000 }).run({ entry: 'main.lum', files: { 'main.lum': source } });
  }, source);
  expect(result.diagnostics).toEqual([]);
  expect(result.output).toBe('declaration construction ok\n');
});

test('SDK preserves numeric precision, host inputs, and collection allocation behavior', async ({ page }) => {
  const result = await page.evaluate(async () => {
    const { LumeClient } = await import('/sdk.js');
    const sdk = new LumeClient({ timeoutMs: 30_000 });
    let streamed = '';
    const result = await sdk.run({ entry: 'main.lum', files: { 'main.lum': `fn main() -> Int {
    rows [[Int]] = Vector.generate(2, index => [])
    rows[0].add(7)
    println(rows[0].size, rows[1].size)
    println(OS.args[0], OS.env["MODE"]!)
    println(0.1d + 0.2d)
    println(9.sqrt(), 1.0.log(), (-7).abs(), "😀é".size)
    9007199254740993
}` } }, { args: ['first'], environment: { MODE: 'browser' }, onOutput: text => { streamed += text; } });
    return { ...result, streamed };
  });
  expect(result.ok, JSON.stringify(result)).toBe(true);
  expect(result.output).toBe('1 0\nfirst browser\n0.3\n3.0 0.0 7 2\n');
  expect(result.streamed).toBe(result.output);
  expect(result.returnValue).toBe('9007199254740993');
});

test('formatting, located diagnostics, and Unicode selection work', async ({ page }) => {
  const editor = page.getByLabel('Source editor');
  await editor.fill('fn main(){println( 1 )}');
  await page.getByRole('button', { name: 'Format', exact: true }).click();
  await expect(page.locator('#status')).toHaveText('Formatted', { timeout: 30_000 });
  await expect(editor).toContainText('println(1)');
  await editor.fill('fn main() {\n    text = "😀"\n    println(missing)\n}');
  await page.getByRole('button', { name: 'Check', exact: true }).click();
  await expect(page.locator('#diagnostics')).toContainText('undefined_name', { timeout: 30_000 });
  await page.locator('.diagnostic').filter({ hasText: 'undefined_name' }).first().click();
  expect(await page.evaluate(() => window.getSelection().toString())).toBe('missing');
});

test('CodeMirror highlights Lume without interpreting comments and strings as code', async ({ page }) => {
  const editor = page.getByLabel('Source editor');
  await editor.fill('public fn main() {\n    # public fn if\n    text Str = "public fn if"\n    amount = 12.5d\n}');
  await expect(editor.locator('.lume-keyword')).toHaveText(['public', 'fn']);
  await expect(editor.locator('.lume-comment')).toHaveText('# public fn if');
  await expect(editor.locator('.lume-string')).toHaveText('"public fn if"');
  await expect(editor.locator('.lume-number')).toHaveText('12.5d');
  await expect(editor.locator('.lume-type')).toHaveText('Str');
  await expect(page.locator('.cm-lineNumbers')).toContainText('5');
  await expect(page.locator('.cm-editor')).toHaveCount(1);
});

test('editor history stays with its file and formatting can be undone', async ({ page }) => {
  await page.getByLabel('Choose an example').selectOption('modules');
  const editor = page.getByLabel('Source editor');
  const firstFile = await page.getByRole('tab').first().textContent();
  const secondFile = await page.getByRole('tab').nth(1).textContent();
  await editor.fill('fn main(){println( 42 )}');
  await page.getByRole('button', { name: 'Format', exact: true }).click();
  await expect(page.locator('#status')).toHaveText('Formatted', { timeout: 30_000 });
  await expect(editor).toContainText('println(42)');
  await page.getByRole('tab', { name: secondFile, exact: true }).click();
  await editor.fill('# other file');
  await page.getByRole('tab', { name: firstFile, exact: true }).click();
  await expect(editor).toContainText('println(42)');
  await editor.press('ControlOrMeta+z');
  await expect(editor).toHaveText('fn main(){println( 42 )}');
  await page.getByRole('tab', { name: secondFile, exact: true }).click();
  await expect(editor).toHaveText('# other file');
  await page.getByLabel('Choose an example').selectOption('hello');
  await expect(editor).not.toContainText('# other file');
  await expect(editor).not.toContainText('println( 42 )');
});

test('keyboard editing, bracket matching, and run shortcut remain available', async ({ page }) => {
  const editor = page.getByLabel('Source editor');
  await editor.fill('fn main() {\nprintln(7)\n}');
  await editor.press('ControlOrMeta+Home');
  await editor.press('ArrowDown');
  await editor.press('Home');
  await editor.press('Tab');
  await expect(editor.locator('.cm-line').nth(1)).toHaveText(/^ {4}println\(7\)$/);
  await editor.press('Shift+Tab');
  await expect(editor.locator('.cm-line').nth(1)).toHaveText('println(7)');
  await editor.press('ControlOrMeta+End');
  await expect(editor.locator('.cm-matchingBracket')).toHaveCount(2);
  await editor.press('ControlOrMeta+Enter');
  await expect(page.locator('#status')).toHaveText('Finished', { timeout: 30_000 });
  await expect(page.getByLabel('Program output')).toHaveText('7');
  await expect(editor.locator('.cm-line')).toHaveCount(3);
});

test('long code scrolls within the editor on mobile', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const editor = page.getByLabel('Source editor');
  await editor.fill(`# ${'source '.repeat(100)}\n${'fn main() {}\n'.repeat(80)}`);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
  const scroller = page.locator('.cm-scroller');
  expect(await scroller.evaluate(element => element.scrollWidth > element.clientWidth)).toBe(true);
  expect(await scroller.evaluate(element => element.scrollHeight > element.clientHeight)).toBe(true);
});

test('native files are rejected before executing any output', async ({ page }) => {
  const result = await page.evaluate(async () => {
    const { LumeClient } = await import('/sdk.js');
    return new LumeClient({ timeoutMs: 30_000 }).run({ entry: 'main.lum', files: { 'main.lum': 'fn main() {\n println("should not run")\n File.readText("secret")\n}' } });
  });
  expect(result.ok).toBe(false);
  expect(result.output).toBe('');
  expect(result.diagnostics.some(error => error.code === 'unsupported_target')).toBe(true);
});

test('imported functions and callbacks retain source ownership in diagnostics', async ({ page }) => {
  const result = await page.evaluate(async () => {
    const { LumeClient } = await import('/sdk.js');
    return new LumeClient({ timeoutMs: 30_000 }).run({ entry: 'main.lum', files: {
      'main.lum': 'use helpers/{fail}\nfn main() { fail() }',
      'helpers.lum': 'module helpers\npublic fn fail() { [1].forEach(value => panic("from helper")) }',
    } });
  });
  expect(result.ok).toBe(false);
  expect(result.diagnostics[0].path).toBe('helpers.lum');
  expect(result.diagnostics[0].message).toContain('from helper');
});

test('cancellation and timeout discard a session and allow a fresh run', async ({ page }) => {
  const result = await page.evaluate(async () => {
    const { LumeClient } = await import('/sdk.js');
    const sdk = new LumeClient({ timeoutMs: 30_000 });
    const project = { entry: 'main.lum', files: { 'main.lum': 'fn main() { for true {} }' } };
    const controller = new AbortController();
    const cancelled = sdk.run(project, { signal: controller.signal }).catch(error => error.code);
    controller.abort();
    const cancellation = await cancelled;
    const timeout = await sdk.run(project, { timeoutMs: 1 }).catch(error => error.code);
    const recovered = await sdk.run({ entry: 'main.lum', files: { 'main.lum': 'fn main() { println(42) }' } });
    return { cancellation, timeout, recovered };
  });
  expect(result.cancellation).toBe('cancelled');
  expect(result.timeout).toBe('timeout');
  expect(result.recovered.output).toBe('42\n');
});

test('a fatal Wasm stack trap is isolated from subsequent runs', async ({ page }) => {
  const result = await page.evaluate(async () => {
    const { LumeClient } = await import('/sdk.js');
    const sdk = new LumeClient({ timeoutMs: 10_000 });
    const failure = await sdk.run({ entry: 'main.lum', files: { 'main.lum': 'fn main() {\n values [Any] = []\n values.add(values)\n println(values)\n}' } }).catch(error => error.code);
    const recovered = await sdk.run({ entry: 'main.lum', files: { 'main.lum': 'fn main() { println("fresh") }' } });
    return { failure, recovered };
  });
  expect(['fatal', 'timeout']).toContain(result.failure);
  expect(result.recovered.output).toBe('fresh\n');
});

test('the mobile layout fits the viewport', async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
  await expect(page.getByRole('button', { name: 'Run', exact: true })).toBeVisible();
  await expect(page.getByRole('button', { name: 'Clear output', exact: true })).toBeVisible();
  await expect(page.getByLabel('Source editor')).toBeVisible();
});

test('the editor fills spare viewport height and keeps its minimum on short screens', async ({ page }) => {
  const editor = page.locator('#editor');
  for (const [width, minHeight] of [[1200, 355], [390, 310]]) {
    await page.setViewportSize({ width, height: 440 });
    const minimum = await editor.boundingBox();
    expect(minimum.height).toBeCloseTo(minHeight);
    expect(await page.evaluate(() => document.documentElement.scrollHeight)).toBeGreaterThan(440);

    await page.setViewportSize({ width, height: 1000 });
    const medium = await editor.boundingBox();
    expect(medium.height).toBeGreaterThan(minimum.height);

    await page.setViewportSize({ width, height: 1200 });
    const tall = await editor.boundingBox();
    expect(tall.height).toBeCloseTo(medium.height + 200);
    const note = await page.locator('.execution-note').boundingBox();
    expect(note.y + note.height).toBeCloseTo(1200 - 24);
    expect(await page.evaluate(() => document.documentElement.scrollHeight)).toBe(1200);
  }
});

test('long output scrolls within the viewport-filling workspace', async ({ page }) => {
  await page.setViewportSize({ width: 1200, height: 1000 });
  await page.getByLabel('Source editor').fill('fn main() {\n    for item <- Range(0, 200) do println(item)\n}');
  await page.getByRole('button', { name: 'Run', exact: true }).click();
  await expect(page.locator('#status')).toHaveText('Finished');
  expect(await page.locator('.output-wrap').evaluate(element => element.scrollHeight > element.clientHeight)).toBe(true);
  expect(await page.evaluate(() => document.documentElement.scrollHeight)).toBe(1000);
});

test('the runtime note sits directly after the playground box without a divider', async ({ page }) => {
  const workspace = page.getByRole('region', { name: 'Lume playground', exact: true });
  const note = page.getByRole('main').locator(':scope > .workspace + .execution-note');
  await expect(note).toHaveText('Native files and Java interop are unavailable here. Runs have resource limits; Stop discards the worker.');
  await expect(note).toHaveCSS('border-top-width', '0px');
  await expect(note).toHaveCSS('text-align', 'start');
  await expect(page.getByRole('contentinfo')).toHaveCount(0);
  for (const width of [390, 1024, 1440]) {
    await page.setViewportSize({ width, height: 900 });
    const box = await workspace.boundingBox();
    const bottomNote = await note.boundingBox();
    expect(bottomNote.y).toBeCloseTo(box.y + box.height + 12);
    expect(bottomNote.x).toBe(box.x);
    expect(bottomNote.width).toBe(box.width);
  }
});

test('the personal-site theme uses local fonts and its charcoal and amber palette', async ({ page, pageRequests }) => {
  const fonts = await page.evaluate(async () => {
    await document.fonts.ready;
    return [...document.fonts].filter(font => font.status === 'loaded').map(font => font.family);
  });
  expect(fonts).toEqual(expect.arrayContaining(['IBM Plex Sans', 'JetBrains Mono']));
  await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(36, 37, 38)');
  await expect(page.getByRole('button', { name: 'Run', exact: true })).toHaveCSS('background-color', 'rgb(214, 162, 75)');
  await expect(page.getByRole('navigation').getByRole('link', { name: 'Playground' })).toHaveAttribute('aria-current', 'page');
  const selectedFile = page.getByRole('tab', { selected: true });
  await expect(selectedFile).toHaveAccessibleName(await selectedFile.textContent());
  const origin = new URL(page.url()).origin;
  expect(pageRequests.every(url => new URL(url).origin === origin)).toBe(true);
  expect(pageRequests).toEqual(expect.arrayContaining([`${origin}/pkg/ibm-plex-sans.woff2`, `${origin}/pkg/jetbrains-mono.woff2`]));
});

test('the navigation and toolbar remain usable from narrow phones to desktops', async ({ page }) => {
  await expect(page.locator('.wordmark')).toHaveText('lumeprogramming language');
  for (const width of [320, 360, 361, 390, 480, 481, 560, 768, 1024, 1440]) {
    await page.setViewportSize({ width, height: 900 });
    await expect(page.getByRole('main')).toHaveCSS('padding-top', '24px');
    await expect(page.getByRole('main')).toHaveCSS('padding-bottom', '24px');
    expect(await page.evaluate(() => document.documentElement.scrollWidth), `${width}px page`).toBeLessThanOrEqual(width);
    const wordmark = await page.locator('.wordmark').boundingBox();
    const navigation = await page.getByRole('navigation').boundingBox();
    if (width <= 620) {
      expect(wordmark.y + wordmark.height, `${width}px wordmark`).toBeLessThanOrEqual(navigation.y);
    } else {
      expect(wordmark.x + wordmark.width, `${width}px wordmark`).toBeLessThanOrEqual(navigation.x);
    }
    const toolbar = await page.locator('.toolbar').boundingBox();
    for (const name of ['Check', 'Format', 'Stop', 'Run']) {
      const box = await page.getByRole('button', { name, exact: true }).boundingBox();
      expect(box.x, `${width}px ${name} left`).toBeGreaterThanOrEqual(toolbar.x);
      expect(box.x + box.width, `${width}px ${name} right`).toBeLessThanOrEqual(toolbar.x + toolbar.width);
    }
    for (const link of await page.getByRole('navigation').getByRole('link').all()) {
      const box = await link.boundingBox();
      expect(box.x).toBeGreaterThanOrEqual(0);
      expect(box.x + box.width).toBeLessThanOrEqual(width);
    }
  }
});
