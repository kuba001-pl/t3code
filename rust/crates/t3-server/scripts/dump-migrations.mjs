// node dump-migrations.mjs <T3 Code checkout> <out.sql>
// Writes src/persistence/migrations/migrations.sql: every statement the Node server's migrations run
// on an empty database, word for word, since SQLite keeps the text of what it creates.
import { writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { DatabaseSync, StatementSync } from "node:sqlite";

const [checkout, out] = process.argv.slice(2).map((path) => resolve(path));
const server = `${checkout}/apps/server/`;
const effect = createRequire(`${server}package.json`).resolve("effect/Effect");

let statements = [];
for (const method of ["run", "all", "get", "iterate"]) {
  const original = StatementSync.prototype[method];
  StatementSync.prototype[method] = function (...values) {
    statements.push([this.sourceSQL.trimStart(), values]);
    return original.apply(this, values);
  };
}
const exec = DatabaseSync.prototype.exec;
DatabaseSync.prototype.exec = function (sql) {
  statements.push([sql.trimStart(), []]);
  return exec.call(this, sql);
};

const Effect = await import(effect);
const { migrationManifest, runMigrations } = await import(`${server}src/persistence/Migrations.ts`);
const Client = await import(`${checkout}/packages/shared/src/nodeSqliteClient.ts`);

// What the runner itself does, and reads, which leave nothing behind.
const skipped = /^(SELECT|WITH\s+legacy_settlements|PRAGMA|BEGIN|COMMIT|(CREATE TABLE IF NOT EXISTS|INSERT INTO) "effect_sql_)/;
const parts = [];
const program = Effect.gen(function* () {
  for (const [id, name] of migrationManifest) {
    statements = [];
    yield* runMigrations({ toMigrationInclusive: id });
    const kept = statements
      .filter(([sql]) => !skipped.test(sql))
      .map(([sql, values]) => {
        for (const value of values) {
          if (typeof value !== "string") throw new Error(`migration ${id} binds ${value}`);
          sql = sql.replace("?", () => `'${value.replaceAll("'", "''")}'`);
        }
        return sql;
      });
    parts.push(`--- ${id} ${name}\n${kept.join("\n--;\n")}\n`);
  }
});
await Effect.runPromise(Effect.provide(program, Client.layer({ filename: ":memory:" })));
writeFileSync(out, parts.join("\n"));
