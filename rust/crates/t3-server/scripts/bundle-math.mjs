// Packs the programs that read formulas aloud into `assets/math/engine.json.zst`: a JSON object
// from file name to text. Run it again when T3 changes the version of KaTeX or of Speech Rule
// Engine: `node rust/crates/t3-server/scripts/bundle-math.mjs` in a checkout with its packages.
import * as fs from "node:fs";
import { createRequire } from "node:module";
import * as path from "node:path";
import * as zlib from "node:zlib";

const here = import.meta.dirname;
const root = process.argv[2] ?? path.join(here, "../../../..");
const folder = (from, name) => {
  let at = path.dirname(createRequire(from).resolve(name));
  while (!fs.existsSync(path.join(at, "package.json")) || !fs.existsSync(path.join(at, "LICENSE")))
    at = path.dirname(at);
  return at;
};
const server = path.join(root, "apps/server/package.json");
const sre = folder(server, "speech-rule-engine");
const katex = folder(server, "katex");
const xmldom = folder(path.join(sre, "package.json"), "@xmldom/xmldom");
const xpath = folder(path.join(sre, "package.json"), "wicked-good-xpath");

const files = {
  "katex.js": path.join(katex, "dist/katex.min.js"),
  "sre.js": path.join(sre, "lib/sre.js"),
  "wgxpath.js": path.join(xpath, "dist/wgxpath.install-node.js"),
};
for (const name of fs.readdirSync(path.join(xmldom, "lib")).filter((n) => n.endsWith(".js")))
  files[`xmldom/${name}`] = path.join(xmldom, "lib", name);
for (const name of fs.readdirSync(path.join(sre, "lib/mathmaps")).filter((n) => n.endsWith(".json")))
  files[`mathmaps/${name}`] = path.join(sre, "lib/mathmaps", name);

const out = path.join(here, "../assets/math");
const bundle = Object.fromEntries(
  Object.entries(files).map(([name, file]) => [name, fs.readFileSync(file, "utf8")]),
);
const { ZSTD_c_compressionLevel } = zlib.constants;
fs.writeFileSync(
  path.join(out, "engine.json.zst"),
  zlib.zstdCompressSync(JSON.stringify(bundle), { params: { [ZSTD_c_compressionLevel]: 19 } }),
);
const licenses = [katex, sre, xmldom, xpath].map((at) => {
  const { name, version } = JSON.parse(fs.readFileSync(path.join(at, "package.json"), "utf8"));
  return `${name} ${version}\n\n${fs.readFileSync(path.join(at, "LICENSE"), "utf8").trim()}\n`;
});
fs.writeFileSync(path.join(out, "LICENSES"), licenses.join(`\n${"-".repeat(78)}\n\n`));
