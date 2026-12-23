// node rust/scripts/gen-settings-schema.mjs [checkout] > rust/crates/t3-server/src/host/settings_schema.json
// Describes the encoded form of every setting, of a client's `server.updateSettings` request and of
// `ProjectMutation`, from the contracts, so the Rust server checks them as Node's schemas do.
import { createRequire } from "node:module";
import { resolve } from "node:path";
const root = resolve(process.argv[2] ?? ".");
const contracts = `${root}/packages/contracts`;
const { DEFAULT_SERVER_SETTINGS, ProjectMutation, ProjectSettingsOverrides, ServerSettings, WS_METHODS, WsRpcGroup } = await import(`${contracts}/src/index.ts`);
const require = createRequire(`${contracts}/package.json`);
const Schema = await import(require.resolve("effect/Schema"));
const { toEncoded } = await import(require.resolve("effect/SchemaAST"));
const Exit = await import(require.resolve("effect/Exit"));

// Filters the schema leaves unnamed; `settings_schema.rs` implements each under this name.
const FILTERS = { ".speechProjectCustomWords": "uniqueTerms", eviceHosts: "uniqueIds", ".baseUrl": "httpUrl", "eviceHosts[].id": "notLocal", ".easDeviceHosts[]": "idleBelowSession", ".mcpServers.<key>": "notReserved" };
const filterAt = (path) => { const plain = path.replace(/\|\d+/g, ""); return Object.entries(FILTERS).find(([end]) => plain.endsWith(end))?.[1]; };
const decode = (ast, value) => {
  try { const exit = Schema.decodeUnknownExit(Schema.make(ast))(value); return Exit.isSuccess(exit) ? { value: exit.value } : undefined; } catch { return undefined; }
};
const Cause = await import(require.resolve("effect/Cause"));
// What the schema says of a value of the wrong type.
const says = (ast) => {
  const exit = Schema.decodeUnknownExit(Schema.make(ast))(Symbol());
  return Exit.isSuccess(exit) ? undefined : Cause.squash(exit.cause).message;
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
      else if (said === "a finite number" || said === "an array without holes") continue;
      else if ((m = /^a value with a length of at most (\d+)$/.exec(said))) out.max = Number(m[1]);
      else if ((m = /^a value with a length of at least (\d+)$/.exec(said))) out.min = Number(m[1]);
      else if ((m = /^a value between (-?[\d.]+) and (-?[\d.]+)$/.exec(said))) [out.min, out.max] = [Number(m[1]), Number(m[2])];
      else if ((m = /^a value greater than or equal to (-?[\d.]+)$/.exec(said))) out.min = Number(m[1]);
      else if ((m = /^a value greater than (-?[\d.]+)$/.exec(said))) out.above = Number(m[1]);
      else if ((m = /^a string matching the RegExp ([^]+)$/.exec(said))) (out.match ??= []).push(m[1]);
      else if (filterAt(path)) out.filter = filterAt(path);
      else unknown.push(`${path}: check ${JSON.stringify(one.annotations ?? {})}`);
    }
  }
  return out;
};

const kindOf = (ast, path) => {
  switch (ast._tag) {
    case "String": { const out = checksOf(ast, { is: "string" }, path); const spaced = ["  gpu:ab1 ", "  ab1 ", " 10:30 ", " http://a "].map((text) => [text, decode(ast, text)]).find(([, got]) => got); if (spaced && spaced[1].value === spaced[0].trim()) out.trim = true; return out; }
    case "Number": case "Declaration": { const out = checksOf(ast, { is: "number" }, path); const [low, high] = [-1e9, 1e9].map((n) => decode(ast, n)); if (ast.encoding && ast._tag === "Number" && low && high) out.clamp = [low.value, high.value]; if (ast._tag === "Declaration") out.duration = true; return out; }
    case "Boolean": return { is: "boolean" };
    case "Null": return { is: "null" };
    case "Undefined": return undefined;
    case "Unknown": return { is: "any" };
    case "Literal": return { is: "literal", value: ast.literal };
    case "Union": { const types = ast.types.map((type, i) => describe(type, `${path}|${i}`)).filter(Boolean); return types.length === 1 && types[0].is !== "union" ? types[0] : types.every((t) => t.is === "literal") ? { is: "literals", values: types.map((t) => t.value) } : { is: "union", types }; }
    case "Arrays": { if (ast.elements.length) unknown.push(`${path}: tuple`); 
      const out = checksOf(ast, { is: "array", item: describe(ast.rest[0], `${path}[]`) }, path);
      // Some lists drop the entries they do not know.
      if (out.item.is !== "any" && [[true], [-1.5], [out.item.is === "string" ? null : "\u0000"]].every((value) => decode(ast, value)?.value.length === 0)) {
        out.drops = true;
        if (decode(ast, [" a "])?.value[0] === "a") out.item.trim = true;
      }
      return out; }
    case "Objects": {
      const out = checksOf(ast, { is: "object" }, path);
      if (ast.propertySignatures.length) out.fields = ast.propertySignatures.map(({ name, type }) => {
        const field = { name: String(name), type: describe(type, `${path}.${String(name)}`) };
        const struct = Schema.Struct({ [name]: Schema.make(type) });
        const read = (value) => decode(struct.ast, value)?.value;
        const missing = read({});
        const optional = type.context?.isOptional === true || (missing && missing[name] === undefined);
        if (missing && missing[name] !== undefined) {
          // A default that is written as nothing stays out.
          const written = encode(struct.ast, missing)[name];
          if (written === undefined) field.optional = true; else field.default = written;
        }
        else if (optional) field.optional = true;
        // The types inside are checked before anything else.
        if (type.encoding) field.twice = true;
        // A forward-compatible field reads a value it does not know as null, or as left out.
        const inside = (value) => read({ [name]: value });
        const odd = [true, -1.5, "\u0000"].map(inside);
        if (!["any", "string"].includes(field.type.is) && odd.every(Boolean)) field.unknownAs = encode(struct.ast, odd[0])[name] === null ? "null" : "missing";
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

// Shapes a value is rewritten from before its type applies; `settings_schema.rs` has each.
const olderSelection = (ast) => ast.encoding?.map(({ to }) => to).find((to) => to._tag === "Objects" && to.propertySignatures.some(({ name }) => name === "provider"));
const rewrittenFrom = (ast, kind) => {
  const from = ast.encoding?.[0]?.to;
  const names = (kind?.fields ?? []).map(({ name }) => name).join();
  if (names === "instanceId,model,options" && olderSelection(ast)) return "modelSelection";
  if (names === "mode,customInstructions,followChangeRequestTemplates" && from?._tag === "String") return "writingStyle";
  if (kind?.is === "array" && from?._tag === "Objects") return "optionsById";
  if (from?._tag === "Objects" && from.propertySignatures.some(({ name }) => name === "secret")) return "environmentVariable";
};
const USUAL = { string: "string", number: "number", boolean: "boolean", array: "array", object: "object", null: "null" };
const describe = (ast, path) => {
  let kind = kindOf(ast, path);
  const from = rewrittenFrom(ast, kind);
  if (from === "environmentVariable") kind = kindOf(ast.encoding[0].to, path);
  if (from) kind.from = from;
  if (!kind || kind.is === "any") return kind;
  // Checks on a type stored as it is come before any default applies.
  const bare = checksOf(toEncoded(ast), {}, path);
  if (Object.keys(bare).length > 0) kind.early = true;
  if (from === "modelSelection") kind.optionsSay = says(olderSelection(ast).propertySignatures.find(({ name }) => name === "options").type);
  const usual = kind.is === "literal" ? JSON.stringify(kind.value) : kind.is === "literals" ? kind.values.map((value) => JSON.stringify(value)).join(" | ") : USUAL[kind.is];
  const said = says(ast);
  return said === undefined || said === `Expected ${usual}` ? kind : { ...kind, says: said };
};

const { fields } = describe(ServerSettings.ast, "");
// `PersistedServerSettings` still reads the retired "token".
for (const owner of [fields, fields.find(({ name }) => name === "projectSettingsOverrides").type.entries.value.fields]) {
  const { type } = owner.find(({ name }) => name === "responseStreamingMode");
  type.says = (type.says ?? 'Expected "turn" | "paragraph"').replace('"paragraph"', '"paragraph" | "token"');
}
const update = describe(WsRpcGroup.requests.get(WS_METHODS.serverUpdateSettings).payloadSchema.ast, "update");
const projectMutation = describe(ProjectMutation.ast, "projectMutation");
for (const note of unknown) console.error(note);
const builtIn = Schema.encodeSync(ServerSettings)(DEFAULT_SERVER_SETTINGS);
for (const field of fields) if (builtIn[field.name] !== undefined) field.default = builtIn[field.name];
const projectKeys = Object.keys(ProjectSettingsOverrides.fields);
process.stdout.write(`${JSON.stringify({ is: "object", projectKeys, fields, update, projectMutation })}\n`);
