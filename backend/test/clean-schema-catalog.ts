import "reflect-metadata";
import { writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import { createDataSource, resolveMigrationsGlob } from "../src/config";
import { prepareDatabase } from "../src/database";
import { createTestConfig } from "./test-helpers";

const rawUrl = process.env.VERIQORN_CLEAN_SCHEMA_TEST_URL;
const output = process.env.VERIQORN_CLEAN_SCHEMA_OUTPUT;
if (!rawUrl || !output) throw new Error("Synthetic clean schema URL and output required");
const parsed = new URL(rawUrl);
if (parsed.hostname !== "127.0.0.1" || parsed.pathname !== "/veriqorn_rust_clean_schema_test" || parsed.username !== "postgres") throw new Error("Refusing non-isolated clean schema target");
const config = createTestConfig({ databaseUrl: rawUrl, bootstrapEmptyDatabase: true, runMigrations: false, migrationsGlob: resolveMigrationsGlob(resolve(import.meta.dir, "..")) });
const db = createDataSource(config);
await db.initialize();
try {
  const existing = await db.query("SELECT tablename FROM pg_tables WHERE schemaname='public'");
  if (existing.length) throw new Error("Refusing nonempty schema");
  const outcome = await prepareDatabase(config, db);
  if (outcome !== "bootstrapped") throw new Error(`Unexpected bootstrap outcome: ${outcome}`);
  const names = ["test_result", "test_step", "test_run"];
  const columns = await db.query(`SELECT c.relname AS table_name, a.attnum AS ordinal, a.attname AS name,
    format_type(a.atttypid, a.atttypmod) AS type, a.attnotnull AS not_null, pg_get_expr(d.adbin, d.adrelid) AS default_expression
    FROM pg_attribute a JOIN pg_class c ON c.oid=a.attrelid JOIN pg_namespace n ON n.oid=c.relnamespace
    LEFT JOIN pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum
    WHERE n.nspname='public' AND c.relname=ANY($1::text[]) AND a.attnum>0 AND NOT a.attisdropped ORDER BY c.relname,a.attnum`, [names]);
  const constraints = await db.query(`SELECT c.relname AS table_name, con.conname AS name, con.contype AS type, pg_get_constraintdef(con.oid) AS definition
    FROM pg_constraint con JOIN pg_class c ON c.oid=con.conrelid JOIN pg_namespace n ON n.oid=c.relnamespace
    WHERE n.nspname='public' AND c.relname=ANY($1::text[]) ORDER BY c.relname,con.conname`, [names]);
  const indexes = await db.query(`SELECT tablename AS table_name, indexname AS name, indexdef AS definition FROM pg_indexes WHERE schemaname='public' AND tablename=ANY($1::text[]) ORDER BY tablename,indexname`, [names]);
  const enums = await db.query(`SELECT t.typname AS name, array_agg(e.enumlabel ORDER BY e.enumsortorder) AS labels
    FROM pg_type t JOIN pg_namespace n ON n.oid=t.typnamespace JOIN pg_enum e ON e.enumtypid=t.oid
    WHERE n.nspname='public' GROUP BY t.typname ORDER BY t.typname`);
  const version = (await db.query("SELECT version() AS version"))[0].version;
  await writeFile(output, JSON.stringify({ scope: "isolated clean Community bootstrap; no upgrade or Enterprise image", outcome, postgresVersion: version, bunVersion: Bun.version, columns, constraints, indexes, enums }, null, 2) + "\n", "utf8");
  console.log(`Clean bootstrap catalog: ${output}; columns=${columns.length}; constraints=${constraints.length}; indexes=${indexes.length}; enums=${enums.length}`);
} finally { await db.destroy(); }
