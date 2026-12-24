// node rust/scripts/gen-cli.mjs [checkout]
// Writes `commands.json`, `completions.json.gz`, the files `t3 policy` prints or writes and the
// script the service runs after systemd reloads, in rust/crates/t3-server/src/cli.
// The `t3` command tree as `apps/server/src/binCli.ts` declares it: names, flags, arguments, help
// text and completion scripts. `cli/parser.rs` parses against it as effect/cli does.
import { createRequire } from "node:module";
import { mkdirSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { gzipSync } from "node:zlib";
const root = resolve(process.argv[2] ?? ".");
const server = `${root}/apps/server`;
const { makeCli } = await import(`${server}/src/binCli.ts`);
const require = createRequire(`${server}/package.json`);
const CommandSpec = await import(require.resolve("effect/cli/CommandSpec"));
const Completions = await import(require.resolve("effect/cli/Completions"));
const Option = await import(require.resolve("effect/Option"));

// Schemas a value has to pass after its type; `cli/values.rs` implements each under this name.
const CHECKS = {
  port: "port", "tailscale-serve-port": "port", "dev-url": "url", "base-url": "httpUrl",
  ttl: "duration", since: "duration", messages: "nonNegative",
  "pairing revoke id": "nonBlank", "session revoke session-id": "nonBlank",
  "environment unlink environment-id": "nonBlank",
  "trace summary limit": "positive", "workflow list limit": "upTo500",
  "__ssh-helper wait-ready port": false,
};
const checkOf = (path, name) => CHECKS[`${path.slice(-2).join(" ")} ${name}`] ?? CHECKS[name];

const text = (value) => (typeof value === "string" ? value : undefined);
const compact = (object) => Object.fromEntries(Object.entries(object).filter(([, value]) => value !== undefined && value !== false && !(Array.isArray(value) && value.length === 0)));
const singlesOf = (param) => {
  const names = [];
  const visit = (node) => {
    if (node._tag === "Single") names.push(`${node.kind} ${node.name}`);
    else { visit(node.param); for (const alternative of node.alternatives ?? []) visit(alternative()); }
  };
  visit(param);
  return names;
};
const describe = (entry, kind, path = []) => compact({
  kind,
  name: entry.name,
  aliases: entry.aliases,
  type: entry.type._tag === "Path" ? `${entry.type.pathType}Path` : entry.type._tag,
  values: entry.type.values,
  shown: entry.metavar ?? entry.typeName,
  description: entry.description,
  hidden: entry.hidden,
  required: entry.required,
  variadic: entry.variadic && compact({ many: true, ...entry.variadic }),
  negation: entry.negation,
  check: checkOf(path, entry.name),
});

const dump = (cli, command, path) => {
  const spec = Option.getOrThrow(CommandSpec.resolve(cli, path));
  const own = spec.flags.filter((flag) => flag.scope._tag === "Local");
  if (spec.flags.some((flag) => flag.scope._tag === "Inherited")) throw new Error(`${path}: inherited flags`);
  if (spec.flags.some((flag) => flag.optionalValue !== undefined)) throw new Error(`${path}: optional values`);
  const byName = new Map([...own.map((flag) => [`flag ${flag.name}`, describe(flag, "flag", path)]), ...spec.arguments.map((argument) => [`argument ${argument.name}`, describe(argument, "argument", path)])]);
  // Values are checked in the order they are declared, and the first bad one is reported.
  const params = command.config.orderedParams.flatMap(singlesOf).map((name) => byName.get(name));
  if (params.length !== byName.size) throw new Error(`${path}: ${params.length} of ${byName.size} parameters`);
  return compact({
    name: spec.name,
    alias: spec.alias,
    description: spec.description,
    shortDescription: spec.shortDescription,
    unlisted: spec.unlisted,
    examples: spec.examples.map((example) => compact({ command: example.command, description: text(example.description) })),
    params,
    subcommands: command.subcommands.flatMap((group) => {
      if (group.group !== undefined) throw new Error(`${path}: subcommand groups`);
      return group.commands.map((sub) => dump(cli, sub, [...path, sub.name]));
    }),
  });
};

const cli = makeCli({ cloudEnabled: true });
const spec = Option.getOrThrow(CommandSpec.resolve(cli, ["t3"]));
const tree = dump(cli, cli, ["t3"]);
const withoutConnect = makeCli({ cloudEnabled: false });
const connect = withoutConnect.subcommands[0].commands.find(({ name }) => name === "connect");
const scripts = (command) => Object.fromEntries(["bash", "zsh", "fish", "powershell"].map((shell) => [shell, Completions.generate("t3", shell, Completions.fromCommand(command))]));
const out = resolve(import.meta.dirname, "../crates/t3-server/src/cli");
writeFileSync(`${out}/commands.json`, `${JSON.stringify({
  globals: spec.flags.filter((flag) => flag.scope._tag === "Global").map((flag) => describe(flag, "flag")),
  tree,
  connectUnavailable: dump(withoutConnect, connect, ["t3", "connect"]),
}, null, 1)}\n`);
writeFileSync(`${out}/completions.json.gz`, gzipSync(JSON.stringify({ withConnect: scripts(cli), withoutConnect: scripts(withoutConnect) }), { level: 9 }));
const { listManageableSettings } = await import(`${server}/src/policy/managedSettings.ts`);
const { windowsAdml, windowsAdmx } = await import(`${server}/src/policy/policyTemplates.ts`);
mkdirSync(`${out}/policy`, { recursive: true });
writeFileSync(`${out}/policy/t3code.admx`, windowsAdmx());
writeFileSync(`${out}/policy/t3code.adml`, windowsAdml());
writeFileSync(`${out}/policy/settings.txt`, listManageableSettings().map(([path, value]) => `${path} = ${value === undefined ? "(no default)" : JSON.stringify(value)}\n`).join(""));
const { RESTORE_OOMD_WATCH_SCRIPT } = await import(`${server}/src/cloud/userManagerOom.ts`);
mkdirSync(`${out}/service`, { recursive: true });
writeFileSync(`${out}/service/restore_oomd_watch.sh`, RESTORE_OOMD_WATCH_SCRIPT);
process.exit(0);
