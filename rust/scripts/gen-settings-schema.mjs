// node rust/scripts/gen-settings-schema.mjs [checkout] > rust/crates/t3-server/src/host/settings_schema.json
// Describes the encoded form of every setting a managed policy may set, from the contracts'
// `ServerSettings`, so the Rust server can check a policy's values as Node's schema does.
import { createRequire } from "node:module";
import { resolve } from "node:path";
const root = resolve(process.argv[2] ?? ".");
const contracts = `${root}/packages/contracts`;
const { DEFAULT_SERVER_SETTINGS, ProjectSettingsOverrides, ServerSettings } = await import(`${contracts}/src/index.ts`);
const require = createRequire(`${contracts}/package.json`);
const Schema = await import(require.resolve("effect/Schema"));
const Exit = await import(require.resolve("effect/Exit"));

const UNMANAGEABLE = ["projectSettingsOverrides", "projectAgentBrowserAccessOverrides", "projectAutoPullOverrides", "projectScriptOverrides", "observability", "compactIdleThreads"];
// Filters the schema leaves unnamed; `settings_schema.rs` implements each under this name.
const FILTERS = { ".speechProjectCustomWords": "uniqueTerms", ".deviceHosts": "uniqueIds", ".easDeviceHosts": "uniqueIds", ".simlockDeviceHosts": "uniqueIds", ".textGenerators.*.baseUrl": "httpUrl", ".deviceHosts[].id": "notLocal", ".easDeviceHosts[].id": "notLocal", ".simlockDeviceHosts[].id": "notLocal", ".easDeviceHosts[]": "idleBelowSession", ".mcpServers.<key>": "notReserved" };
const decode = (ast, value) => {
  try { const exit = Schema.decodeUnknownExit(Schema.make(ast))(value); return Exit.isSuccess(exit) ? { value: exit.value } : undefined; } catch { return undefined; }
};
const encode = (ast, value) => Schema.encodeUnknownSync(Schema.make(ast))(value);
const unknown = [];

const checksOf = (ast, out, path) => {
  for (const check of ast.checks ?? []) {
    for (const one of check.checks ?? [check]) {
      const said = one.annotations?.expected;
      let m;
      if (said === "a non-blank string") out.blank = false;
      else if (said === "an integer") out.int = true;
      else if (said === "a finite number") continue;
      else if ((m = /^a value with a length of at most (\d+)$/.exec(said))) out.max = Number(m[1]);
      else if ((m = /^a value with a length of at least (\d+)$/.exec(said))) out.min = Number(m[1]);
      else if ((m = /^a value between (-?[\d.]+) and (-?[\d.]+)$/.exec(said))) [out.min, out.max] = [Number(m[1]), Number(m[2])];
      else if ((m = /^a value greater than or equal to (-?[\d.]+)$/.exec(said))) out.min = Number(m[1]);
      else if ((m = /^a value greater than (-?[\d.]+)$/.exec(said))) out.above = Number(m[1]);
      else if ((m = /^a string matching the RegExp ([^]+)$/.exec(said))) (out.match ??= []).push(m[1]);
      else if (FILTERS[path]) out.filter = FILTERS[path];
      else unknown.push(`${path}: check ${JSON.stringify(one.annotations ?? {})}`);
    }
  }
  return out;
};

const describe = (ast, path) => {
  switch (ast._tag) {
    case "String": { const out = checksOf(ast, { is: "string" }, path); const spaced = ["  gpu:ab1 ", "  ab1 ", " 10:30 ", " http://a "].map((text) => [text, decode(ast, text)]).find(([, got]) => got); if (spaced && spaced[1].value === spaced[0].trim()) out.trim = true; return out; }
    case "Number": case "Declaration": { const out = checksOf(ast, { is: "number" }, path); const [low, high] = [-1e9, 1e9].map((n) => decode(ast, n)); if (ast.encoding && ast._tag === "Number" && low && high) out.clamp = [low.value, high.value]; if (ast._tag === "Declaration") out.duration = true; return out; }
    case "Boolean": return { is: "boolean" };
    case "Null": return { is: "null" };
    case "Undefined": return undefined;
    case "Unknown": return { is: "any" };
    case "Literal": return { is: "literal", value: ast.literal };
    case "Union": { const types = ast.types.map((type, i) => describe(type, `${path}|${i}`)).filter(Boolean); return types.length === 1 ? types[0] : types.every((t) => t.is === "literal") ? { is: "literals", values: types.map((t) => t.value) } : { is: "union", types }; }
    case "Arrays": { if (ast.elements.length) unknown.push(`${path}: tuple`); 
      const out = checksOf(ast, { is: "array", item: describe(ast.rest[0], `${path}[]`) }, path);
      // Some lists drop the entries they do not know.
      if (out.item.is !== "any" && [[true], [-1.5], ["\u0000"]].every((value) => decode(ast, value)?.value.length === 0)) out.drops = true;
      return out; }
    case "Objects": {
      const out = checksOf(ast, { is: "object" }, path);
      if (ast.propertySignatures.length) out.fields = ast.propertySignatures.map(({ name, type }) => {
        const field = { name: String(name), type: describe(type, `${path}.${String(name)}`) };
        const missing = decode(type, undefined);
        const optional = type.context?.isOptional === true || (missing && missing.value === undefined);
        if (missing && missing.value !== undefined) {
          try { field.default = encode(type, missing.value); } catch { unknown.push(`${path}.${String(name)}: default ${JSON.stringify(missing.value)}`); }
        }
        else if (optional) field.optional = true;
        // A forward-compatible field reads a value it does not know as null, or as left out.
        const struct = Schema.Struct({ [name]: Schema.make(type) });
        const inside = (value) => decode(struct.ast, { [name]: value })?.value;
        const odd = [true, -1.5, "\u0000"].map(inside);
        if (!["any", "string"].includes(field.type.is) && odd.every(Boolean)) field.unknownAs = odd[0][name] === null ? "null" : "missing";
        const none = inside(null);
        if (none && Schema.encodeUnknownSync(struct)(none)[name] === undefined) field.omitsNull = true;
        return field;
      });
      const [index] = ast.indexSignatures;
      if (index) out.entries = { key: describe(index.parameter, `${path}.<key>`), value: describe(index.type, `${path}.*`) };
      return out;
    }
    default: unknown.push(`${path}: ${ast._tag}`); return { is: "any" };
  }
};

const fields = describe(ServerSettings.ast, "").fields.filter((field) => !UNMANAGEABLE.includes(field.name));
for (const note of unknown) if (!UNMANAGEABLE.some((name) => note.startsWith(`.${name}`))) console.error(note);
const builtIn = Schema.encodeSync(ServerSettings)(DEFAULT_SERVER_SETTINGS);
for (const field of fields) if (builtIn[field.name] !== undefined) field.default = builtIn[field.name];
const projectKeys = Object.keys(ProjectSettingsOverrides.fields);
process.stdout.write(`${JSON.stringify({ projectKeys, fields })}\n`);
