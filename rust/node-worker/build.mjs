// Builds the Node workers the Rust server starts for the two features that need Node (Cursor and
// Workflows) from T3 Code's own TypeScript, so they behave exactly as in the Node server.
//
//   node rust/node-worker/build.mjs [--src <t3 node checkout>] [--out <dir>] [--without-cursor]
//
// --src is a T3 Code checkout with dependencies installed (default $T3CODE_NODE_SRC, else this
// one); it is only read. --out defaults to rust/target/node-worker.
// --without-cursor leaves out @cursor/sdk, which is proprietary, and the worker that needs it.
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
  argument("--src") ?? process.env.T3CODE_NODE_SRC ?? path.join(here, "..", ".."),
);
const out = path.resolve(argument("--out") ?? path.join(here, "..", "target", "node-worker"));

const pnpm = path.join(src, "node_modules", ".pnpm");
if (!fs.existsSync(pnpm)) {
  throw new Error(`${src} has no installed dependencies: pass --src or set T3CODE_NODE_SRC.`);
}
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

const packageDir = (name) => {
  const found = fs
    .readdirSync(pnpm)
    .filter((entry) => entry.startsWith(`${name}@`))
    .sort()
    .at(-1);
  if (found === undefined) throw new Error(`No ${name} under ${pnpm}.`);
  return path.join(pnpm, found, "node_modules", name);
};
const { parseSync } = createRequire(import.meta.url)(packageDir("oxc-parser"));

/** Wraps each computed top-level constant and derived class in a pure call, so an unused one goes. */
const lazyConstants = (file, source) => {
  const parsed = parseSync(file, source);
  if (parsed.errors.length > 0) throw new Error(`${file}: ${parsed.errors[0].message}`);
  const edits = [];
  for (const statement of parsed.program.body) {
    const exported = statement.type === "ExportNamedDeclaration";
    const node = exported ? statement.declaration : statement;
    if (node?.type === "VariableDeclaration" && node.kind === "const" && !node.declare) {
      for (const { init } of node.declarations) {
        if (!init || /^(Arrow)?FunctionExpression$|^Literal$|^AwaitExpression$/.test(init.type)) {
          continue;
        }
        edits.push([init.start, "/* @__PURE__ */ (() => ("], [init.end, "))()"]);
      }
    } else if (node?.type === "ClassDeclaration" && node.superClass && !node.declare) {
      const { name } = node.id;
      edits.push(
        [node.start, `const ${name} = /* @__PURE__ */ (() => { `],
        [node.end, `; return ${name}; })();`],
      );
    }
  }
  let contents = source;
  for (const [at, text] of edits.toSorted((left, right) => right[0] - left[0])) {
    contents = contents.slice(0, at) + text + contents.slice(at);
  }
  return contents;
};

// The workflow worker imports many server modules only for their service tag. Marking the modules
// free of side effects, and their top-level constants pure, lets esbuild drop the implementations
// nothing here uses, and with them the native packages those load.
const treeShaken = {
  name: "t3-tree-shaken",
  setup(build) {
    const roots = [path.join(src, "apps", "server", "src"), path.join(src, "packages")];
    const owned = (file) => roots.some((root) => file.startsWith(root + path.sep));
    build.onResolve({ filter: /.*/ }, async (args) => {
      if (args.pluginData === treeShaken || args.kind === "entry-point") return undefined;
      const { path: specifier, ...rest } = args;
      const resolved = await build.resolve(specifier, { ...rest, pluginData: treeShaken });
      if (resolved.errors.length > 0 || resolved.external || !owned(resolved.path)) return resolved;
      return { ...resolved, sideEffects: false };
    });
    build.onLoad({ filter: /\.ts$/ }, async (args) => {
      if (!owned(args.path)) return undefined;
      const source = await fs.promises.readFile(args.path, "utf8");
      const contents = lazyConstants(args.path, source);
      return { contents, loader: "ts", resolveDir: path.dirname(args.path) };
    });
  },
};

fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(out, { recursive: true });

const withoutCursor = process.argv.includes("--without-cursor");
const entries = {
  ...(withoutCursor ? {} : { "cursor-worker": path.join(here, "cursor-worker.ts") }),
  "workflow-worker": path.join(here, "workflow-worker.ts"),
};
// One build for all entries: they share chunks, and splitting keeps lazily imported modules (the
// engine itself is one) tree-shaken instead of whole.
const result = await build({
  absWorkingDir: src,
  entryPoints: entries,
  bundle: true,
  splitting: true,
  platform: "node",
  format: "esm",
  target: "node22",
  outdir: out,
  outExtension: { ".js": ".mjs" },
  chunkNames: "chunks/[name]-[hash]",
  // Imports in this folder resolve through the checkout's server package, like apps/server/src.
  nodePaths: [path.join(src, "apps", "server", "node_modules"), path.join(src, "node_modules")],
  external: EXTERNAL,
  alias: { "#t3-server": path.join(src, "apps", "server", "src") },
  plugins: [treeShaken],
  metafile: true,
  minify: false,
  legalComments: "none",
  logLevel: "warning",
  // Bundled CommonJS dependencies call require; an ES module has none of its own.
  banner: {
    js: "import { createRequire as __t3CreateRequire } from 'node:module'; const require = __t3CreateRequire(import.meta.url);",
  },
});
const outputs = Object.values(result.metafile.outputs);
if (process.argv.includes("--analyze")) {
  const sizes = outputs
    .flatMap((output) => Object.entries(output.inputs))
    .map(([file, { bytesInOutput }]) => [bytesInOutput, file])
    .toSorted((left, right) => right[0] - left[0]);
  for (const [bytes, file] of sizes.slice(0, 60)) console.error(bytes, file);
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
if (!withoutCursor) stage("@cursor/sdk", path.join(src, "packages", "provider-cursor"));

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
const modules = path.join(out, "node_modules");
fs.mkdirSync(modules, { recursive: true });
pruneFiles(modules);

const du = (dir) => {
  let total = 0;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    total += entry.isDirectory() ? du(full) : fs.lstatSync(full).size;
  }
  return total;
};
const report = {
  node: process.version,
  workers: Object.keys(entries),
  externals: Object.fromEntries([...staged].map(([name, { version }]) => [name, version])),
  bytes: { total: du(out), code: outputs.reduce((sum, output) => sum + output.bytes, 0), nodeModules: du(modules) },
};
fs.writeFileSync(path.join(out, "BUILD.json"), `${JSON.stringify(report, null, 2)}\n`);
console.log(JSON.stringify(report, null, 2));
