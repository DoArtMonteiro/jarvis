// Fails the build when development preview code reaches the production
// bundle. The preview (preview.html, src/preview/) answers Tauri commands
// with fixture data; shipped, it would show invented state as if it were real.
// Run after `vite build`: node scripts/check-dist.mjs [dist directory]

import { readFileSync, readdirSync } from "node:fs";
import { join, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";

/** Set by src/preview/preview.tsx; a string literal survives minification. */
export const PREVIEW_MARKER = "donna-preview-fixture";

const TEXT = /\.(html|js|mjs|css|json|map|txt)$/i;

function files(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    return entry.isDirectory() ? files(path) : [path];
  });
}

/** Every reason the directory is not a clean production build; empty when it is. */
export function previewLeaks(dir) {
  const problems = [];
  for (const path of files(dir)) {
    const name = relative(dir, path).split(sep).join("/");
    if (/preview/i.test(name)) problems.push(`${name}: preview file in the build`);
    if (/\.html$/i.test(name) && name !== "index.html") problems.push(`${name}: page other than index.html`);
    if (TEXT.test(name) && readFileSync(path, "utf8").includes(PREVIEW_MARKER)) {
      problems.push(`${name}: contains preview fixture code`);
    }
  }
  return problems;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const dir = process.argv[2] ?? fileURLToPath(new URL("../dist", import.meta.url));
  const problems = previewLeaks(dir);
  if (problems.length > 0) {
    console.error(`Preview code found in ${dir}:\n  ${problems.join("\n  ")}`);
    process.exit(1);
  }
  console.log(`${dir}: no preview code`);
}
