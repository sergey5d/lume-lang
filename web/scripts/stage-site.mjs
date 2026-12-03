import { access, copyFile, cp, mkdir, readFile, rm, writeFile } from 'node:fs/promises';

const web = new URL('../', import.meta.url);
const docs = new URL('../docs/', web);
const site = new URL('build/site/', web);
const playground = new URL('playground/', site);
const production = 'https://lume-lang.dev/';
// GitHub Pages can report an HTTP URL while provisioning the certificate.
const baseUrl = (process.env.LUME_SITE_URL || production).replace(/^http:/, 'https:').replace(/\/+$/, '') + '/';

const assets = ['examples.js', 'playground.js', 'sdk.js', 'sdk.d.ts', 'style.css', 'worker.js'];
const generated = [
  'editor.js', 'lume_web.js', 'lume_web.d.ts', 'lume_web_bg.wasm', 'lume_web_bg.wasm.d.ts',
  'ibm-plex-sans.woff2', 'ibm-plex-sans-LICENSE.txt',
  'jetbrains-mono.woff2', 'jetbrains-mono-LICENSE.txt',
].map(file => `pkg/${file}`);

// Fail before publishing if the editor or Wasm build is missing.
for (const file of generated) await access(new URL(file, web));
await rm(site, { recursive: true, force: true });
await cp(docs, site, { recursive: true });
await mkdir(new URL('pkg/', playground), { recursive: true });
for (const file of [...assets, ...generated]) {
  await copyFile(new URL(file, web), new URL(file, playground));
}

let html = await readFile(new URL('index.html', web), 'utf8');
html = html.replace('href="../docs/site-header.css?', 'href="../site-header.css?');
for (const page of ['', 'getting-started.html', 'language-tour.html']) {
  html = html.replaceAll(`href="${production}${page}"`, `href="../${page}"`);
}
await writeFile(new URL('index.html', playground), html);

// Pages may still be serving from its default project URL before the DNS cutover.
for (const file of ['index.html', 'getting-started.html', 'language-tour.html', 'robots.txt', 'sitemap.xml', 'playground/index.html']) {
  const target = new URL(file, site);
  await writeFile(target, (await readFile(target, 'utf8')).replaceAll(production, baseUrl));
}
