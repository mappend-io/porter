// The docs to hand round (bun run export): built for files on disk
// (DOCS_EXPORT: see .vitepress/config.mts), then their addresses made
// relative, so they open from a folder, unzipped, with no server. A page's
// "/api/layers.html" is "../api/layers.html" from guide/, "./api/layers.html"
// from the top; the home page's "/" is index.html, as a folder's address
// shows a listing from disk, not its index.

import { execFileSync } from "node:child_process";
import { readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join, relative, sep } from "node:path";

const OUT = new URL(".vitepress/export/", import.meta.url).pathname;

rmSync(OUT, { recursive: true, force: true });
execFileSync(
  new URL("node_modules/.bin/vitepress", import.meta.url).pathname,
  ["build", "."],
  {
    cwd: new URL(".", import.meta.url).pathname,
    stdio: "inherit",
    env: { ...process.env, DOCS_EXPORT: "1" },
  },
);

function* files(dir: string): Generator<string> {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) yield* files(path);
    else yield path;
  }
}

// VitePress's own, for its server and client: nothing a page here reads
for (const name of ["package.json", "hashmap.json"]) rmSync(join(OUT, name), { force: true });

let changed = 0;
for (const path of files(OUT)) {
  // The way back to the top from the file's folder: "./", "../", ...
  const depth = relative(OUT, path).split(sep).length - 1;
  const top = depth === 0 ? "./" : "../".repeat(depth);
  let text: string;
  if (path.endsWith(".html"))
    text = readFileSync(path, "utf8")
      .replace(/(href|src)="\/(#[^"]*)?"/g, `$1="${top}index.html$2"`)
      .replace(/(href|src|content)="\/(?!\/)/g, `$1="${top}`);
  // Stylesheets' fonts and icons: from the top's assets/
  else if (path.endsWith(".css"))
    text = readFileSync(path, "utf8").replace(/url\(\/assets\//g, `url(${top}assets/`);
  else continue;
  writeFileSync(path, text);
  changed++;
}
// Anything still addressed from the root would load from the disk's root
const left = [...files(OUT)]
  .filter((path) => /\.(html|css)$/.test(path))
  .filter((path) => /(href|src|content)="\/(?!\/)|url\(\/(?!\/)/.test(readFileSync(path, "utf8")));
if (left.length) {
  console.error(`Addresses from the root left in: ${left.map((p) => relative(OUT, p)).join(", ")}`);
  process.exit(1);
}
console.log(`docs exported to .vitepress/export/ (${changed} files made relative)`);
