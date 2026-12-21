// Builds the Node workers the Rust server starts for the two features that need Node (Cursor and
// Workflows) from T3 Code's own TypeScript, so they behave exactly as in the Node server.
//
//   node rust/node-worker/build.mjs [--src <t3 node checkout>] [--out <dir>]
//
// --src is a T3 Code checkout with dependencies installed (default $T3CODE_NODE_SRC, else
// /home/kuba001/t3code-node-ref); it is only read. --out defaults to rust/target/node-worker.
// The output is the worker tree a release ships beside (or inside) the binary:
//   cursor-worker.mjs, workflow-worker.mjs, node_modules/ (runtime externals), BUILD.json
import * as fs from "node:fs";
import { createRequire } from "node:module";
import * as path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const argument = (name) => {
  const index = process.argv.indexOf(name);
  return index === -1 ? undefined : process.argv[index + 1];
};
const src = path.resolve(
  argument("--src") ?? process.env.T3CODE_NODE_SRC ?? "/home/kuba001/t3code-node-ref",
);
const out = path.resolve(argument("--out") ?? path.join(here, "..", "target", "node-worker"));

const pnpm = path.join(src, "node_modules", ".pnpm");
const esbuildDir = fs
  .readdirSync(pnpm)
  .filter((name) => /^esbuild@\d/.test(name))
  .sort()
  .at(-1);
if (esbuildDir === undefined) throw new Error(`No esbuild under ${pnpm}.`);
const { build } = await import(
  path.join(pnpm, esbuildDir, "node_modules", "esbuild", "lib", "main.js")
);

// Loaded from disk at run time, as the Node release does (scripts/lib/cli-external-packages.ts):
// the SDK ships computed Webpack imports and per-platform helper packages.
const EXTERNAL = ["@cursor/sdk", "@cursor/sdk/*"];

fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(out, { recursive: true });

const entries = {
  "cursor-worker": path.join(here, "cursor-worker.ts"),
  "workflow-worker": path.join(here, "workflow-worker.ts"),
};
const built = {};
for (const [name, entry] of Object.entries(entries)) {
  if (!fs.existsSync(entry)) continue;
  const outfile = path.join(out, `${name}.mjs`);
  const result = await build({
    entryPoints: [entry],
    bundle: true,
    platform: "node",
    format: "esm",
    target: "node22",
    outfile,
    // Imports in this folder resolve through the checkout's server package, like apps/server/src.
    nodePaths: [path.join(src, "apps", "server", "node_modules"), path.join(src, "node_modules")],
    external: EXTERNAL,
    metafile: true,
    minify: false,
    legalComments: "none",
    logLevel: "warning",
    // Bundled CommonJS dependencies call require; an ES module has none of its own.
    banner: {
      js: "import { createRequire as __t3CreateRequire } from 'node:module'; const require = __t3CreateRequire(import.meta.url);",
    },
  });
  built[name] = {
    bytes: fs.statSync(outfile).size,
    modules: Object.keys(result.metafile.inputs).length,
  };
}

// Copies a package and what it needs at run time, as installed in the checkout (patches applied).
const staged = new Map();
const stage = (name, fromDir) => {
  if (staged.has(name)) return;
  const require = createRequire(path.join(fromDir, "noop.js"));
  let manifestPath;
  try {
    manifestPath = require.resolve(`${name}/package.json`);
  } catch {
    // Packages whose exports hide package.json: walk up from the entry to the named manifest
    // (dist folders carry nameless ones that only set the module type).
    let dir = path.dirname(require.resolve(name));
    const named = (candidate) => {
      try {
        return JSON.parse(fs.readFileSync(path.join(candidate, "package.json"), "utf8")).name;
      } catch {
        return undefined;
      }
    };
    while (named(dir) !== name && path.dirname(dir) !== dir) dir = path.dirname(dir);
    manifestPath = path.join(dir, "package.json");
  }
  const dir = fs.realpathSync(path.dirname(manifestPath));
  const manifest = JSON.parse(fs.readFileSync(path.join(dir, "package.json"), "utf8"));
  if (manifest.name !== name) throw new Error(`${name} resolved to ${manifest.name} at ${dir}.`);
  const target = path.join(out, "node_modules", ...name.split("/"));
  fs.mkdirSync(path.dirname(target), { recursive: true });
  fs.cpSync(dir, target, {
    recursive: true,
    dereference: true,
    // A package's own node_modules holds pnpm links; its dependencies are staged at the top.
    filter: (file) => !path.relative(dir, file).split(path.sep).includes("node_modules"),
  });
  staged.set(name, { version: manifest.version, dir });
  const wanted = { ...manifest.dependencies, ...manifest.peerDependencies };
  for (const dependency of Object.keys(wanted)) stage(dependency, dir);
  for (const dependency of Object.keys(manifest.optionalDependencies ?? {})) {
    const platform = `${process.platform}-${process.arch}`;
    if (!dependency.endsWith(platform)) continue;
    try {
      stage(dependency, dir);
    } catch {
      // Not installed for this platform.
    }
  }
};
stage("@cursor/sdk", path.join(src, "packages", "provider-cursor"));

// Never loaded by the worker: the SDK is required (its `require` export is dist/cjs), zod's
// TypeScript sources only serve a custom `@zod/source` condition, and types and maps are for tools.
const PRUNE = ["@cursor/sdk/dist/esm", "@cursor/sdk/dist/bundled", "zod/src"];
for (const relative of PRUNE) {
  fs.rmSync(path.join(out, "node_modules", ...relative.split("/")), {
    recursive: true,
    force: true,
  });
}
const pruneFiles = (dir) => {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) pruneFiles(full);
    else if (/\.(d\.[cm]?ts|map)$/.test(entry.name)) fs.rmSync(full);
  }
};
pruneFiles(path.join(out, "node_modules"));

const du = (dir) => {
  let total = 0;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    total += entry.isDirectory() ? du(full) : fs.lstatSync(full).size;
  }
  return total;
};
const report = {
  source: src,
  node: process.version,
  workers: built,
  externals: Object.fromEntries([...staged].map(([name, { version }]) => [name, version])),
  bytes: { total: du(out), nodeModules: du(path.join(out, "node_modules")) },
};
fs.writeFileSync(path.join(out, "BUILD.json"), `${JSON.stringify(report, null, 2)}\n`);
console.log(JSON.stringify(report, null, 2));
