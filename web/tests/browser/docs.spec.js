import { test, expect } from '@playwright/test';
import { createServer } from 'node:http';
import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const root = fileURLToPath(new URL('../../build/site/', import.meta.url));
const types = {
  '.html': 'text/html', '.css': 'text/css', '.svg': 'image/svg+xml',
  '.woff2': 'font/woff2', '.js': 'text/javascript', '.wasm': 'application/wasm',
};
let server;
let origin;

test.beforeAll(async () => {
  server = createServer(async (request, response) => {
    try {
      const pathname = decodeURIComponent(new URL(request.url, 'http://localhost').pathname);
      const file = path.resolve(root, `.${pathname.endsWith('/') ? pathname + 'index.html' : pathname}`);
      const relative = path.relative(root, file);
      if (relative.startsWith('..') || path.isAbsolute(relative)) throw new Error('outside documentation');
      const contents = await readFile(file);
      response.writeHead(200, { 'Content-Type': types[path.extname(file)] ?? 'application/octet-stream' });
      response.end(contents);
    } catch {
      response.writeHead(404);
      response.end('Not found');
    }
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  origin = `http://127.0.0.1:${server.address().port}`;
});

test.afterAll(async () => {
  if (server) await new Promise((resolve, reject) => server.close(error => error ? reject(error) : resolve()));
});

for (const [file, active] of [
  ['index.html', 'Overview'],
  ['getting-started.html', 'Get started'],
  ['language-tour.html', 'Language tour'],
]) {
  test(`${file} matches the playground theme without overflowing on mobile`, async ({ page }, testInfo) => {
    const requests = [];
    const failures = [];
    page.on('request', request => requests.push(request.url()));
    page.on('response', response => { if (response.status() >= 400) failures.push(response.url()); });
    await page.goto(`${origin}/${file}`);
    await page.evaluate(() => document.fonts.ready);
    await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(36, 37, 38)');
    await expect(page.locator('body')).toHaveCSS('background-image', 'none');
    await expect(page.locator('body')).toHaveCSS('font-family', /^(?:"IBM Plex Sans"|IBM Plex Sans),\s*sans-serif$/);
    await expect(page.locator('.wordmark')).toHaveText('lumeprogramming language');
    await expect(page.locator('.site-nav a[aria-current="page"]')).toHaveText(active);
    await expect(page.locator('.site-nav a[aria-current="page"]')).toHaveCSS('color', 'rgb(232, 185, 106)');
    const fonts = await page.evaluate(() => [...document.fonts].filter(font => font.status === 'loaded').map(font => font.family));
    expect(fonts).toEqual(expect.arrayContaining(['IBM Plex Sans', 'JetBrains Mono']));
    expect(requests.every(url => new URL(url).origin === origin)).toBe(true);
    expect(failures).toEqual([]);
    for (const width of [320, 390, 481, 620, 621, 768, 900, 901, 1024, 1440]) {
      await page.setViewportSize({ width, height: 900 });
      expect(await page.evaluate(() => document.documentElement.scrollWidth), `${width}px page`).toBeLessThanOrEqual(width);
      const wordmark = await page.locator('.wordmark').boundingBox();
      for (const link of await page.locator('.site-nav a').all()) {
        const box = await link.boundingBox();
        expect(box.x).toBeGreaterThanOrEqual(0);
        expect(box.x + box.width).toBeLessThanOrEqual(width);
        expect(box.y >= wordmark.y + wordmark.height || box.x >= wordmark.x + wordmark.width).toBe(true);
      }
    }
    await page.screenshot({ path: testInfo.outputPath('desktop.png'), fullPage: true });
    await page.setViewportSize({ width: 390, height: 844 });
    await page.screenshot({ path: testInfo.outputPath('mobile.png'), fullPage: true });
  });
}

test('documentation navigation and section anchors remain usable', async ({ page }) => {
  await page.goto(`${origin}/index.html`);
  await page.getByRole('link', { name: 'Run your first program', exact: true }).click();
  await expect(page).toHaveURL(`${origin}/getting-started.html`);
  await page.getByRole('navigation', { name: 'On this page' }).getByRole('link', { name: 'CLI commands' }).click();
  await expect(page).toHaveURL(`${origin}/getting-started.html#commands`);
  await expect.poll(async () => (await page.locator('#commands').boundingBox()).y).toBeGreaterThanOrEqual(48);
  await page.getByRole('navigation', { name: 'Documentation', exact: true }).getByRole('link', { name: 'Language tour' }).click();
  await expect(page.getByRole('heading', { level: 1 })).toHaveText('Language tour');
});

test('the packaged playground runs from the documentation site', async ({ page }) => {
  await page.goto(origin);
  await page.getByRole('link', { name: 'Try the playground', exact: true }).click();
  await expect(page).toHaveURL(`${origin}/playground/`);
  await page.getByRole('button', { name: 'Run', exact: true }).click();
  await expect(page.getByLabel('Program output')).toContainText('Total: 10');
  await expect(page.locator('#status')).toHaveText('Finished');
  await page.getByRole('link', { name: 'Overview', exact: true }).click();
  await expect(page).toHaveURL(`${origin}/`);
});

test('the playground header matches the documentation header at every breakpoint', async ({ page, context }) => {
  const overview = await context.newPage();
  await overview.goto(origin);
  await page.goto(`${origin}/playground/`);
  const links = ['Overview', 'Get started', 'Language tour', 'Playground', 'GitHub'];
  const nav = page.getByRole('navigation', { name: 'Documentation', exact: true });
  await expect(nav.getByRole('link')).toHaveText(links);
  await expect(nav.locator('[aria-current="page"]')).toHaveText('Playground');
  await expect(nav.locator('[aria-current="page"]')).toHaveCSS('color', 'rgb(232, 185, 106)');
  await expect(nav.getByRole('link', { name: 'Get started' })).toHaveAttribute('href', '../getting-started.html');
  await expect(nav.getByRole('link', { name: 'Language tour' })).toHaveAttribute('href', '../language-tour.html');

  const selectors = '.site-header, .wordmark, .site-nav a';
  const boxes = view => view.locator(selectors).evaluateAll(elements =>
    elements.map(element => {
      const { x, y, width, height } = element.getBoundingClientRect();
      return [x, y, width, height];
    })
  );
  for (const width of [320, 390, 480, 481, 620, 621, 780, 781, 900, 901, 1440]) {
    const viewport = { width, height: 900 };
    await overview.setViewportSize(viewport);
    await page.setViewportSize(viewport);
    await overview.evaluate(() => document.fonts.ready);
    await page.evaluate(() => document.fonts.ready);
    expect(await boxes(page), `${width}px header layout`).toEqual(await boxes(overview));
  }
});
