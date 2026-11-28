import { build } from 'esbuild';
import { copyFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { lumeKeywords } from './lume-keywords.mjs';

await build({
  entryPoints: [fileURLToPath(new URL('../editor.js', import.meta.url))],
  outfile: fileURLToPath(new URL('../pkg/editor.js', import.meta.url)),
  bundle: true,
  format: 'esm',
  platform: 'browser',
  target: 'es2022',
  minify: true,
  legalComments: 'eof',
  define: { LUME_KEYWORDS: JSON.stringify(lumeKeywords()) },
  logLevel: 'info',
});

for (const family of ['ibm-plex-sans', 'jetbrains-mono']) {
  const source = new URL(`../node_modules/@fontsource-variable/${family}/`, import.meta.url);
  await copyFile(new URL(`files/${family}-latin-wght-normal.woff2`, source), new URL(`../pkg/${family}.woff2`, import.meta.url));
  await copyFile(new URL('LICENSE', source), new URL(`../pkg/${family}-LICENSE.txt`, import.meta.url));
}
