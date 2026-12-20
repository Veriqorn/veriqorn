import "reflect-metadata";
import { afterAll, beforeAll, describe, expect, it } from "bun:test";
import { Column, CreateDateColumn, DataSource, Entity, Index, MigrationExecutor, PrimaryGeneratedColumn, Unique, UpdateDateColumn, type MigrationInterface, type QueryRunner } from "typeorm";
import { resolve } from "node:path";

import { createDataSource, resolveMigrationsGlob } from "../src/config";
import { prepareDatabase } from "../src/database";
import { createTestConfig } from "./test-helpers";
import { CreateAiIndexJobQueue1764000000000 } from "../migrations/1764000000000-CreateAiIndexJobQueue";
import { CreateAiIndexJobShadowState1763900000000 } from "../migrations/1763900000000-CreateAiIndexJobShadowState";
import { CreateAiIndexJobTerminal1764100000000 } from "../migrations/1764100000000-CreateAiIndexJobTerminal";

// These fixtures model only the Enterprise extension's TypeORM metadata. They
// are deliberately local to the test so the Community package stays independent
// of the sibling Enterprise repository.
@Entity("ai_analysis_chat_message")
class SyntheticAiAnalysisChatMessage {
  @PrimaryGeneratedColumn() id: number;
  @Index() @Column({ type: "varchar", length: 255 }) testResultId: string;
  @Column({ type: "int" }) testRunId: number;
  @Column({ type: "varchar", length: 20 }) role: string;
  @Column({ type: "text" }) content: string;
  @Column({ type: "varchar", length: 255, nullable: true }) authorName: string | null;
  @CreateDateColumn({ type: "timestamp" }) createdAt: Date;
}

@Entity("ai_analysis_result")
class SyntheticAiAnalysisResult {
  @PrimaryGeneratedColumn() id: number;
  @Index() @Column({ type: "varchar", length: 255 }) testResultId: string;
  @Index() @Column({ type: "varchar", length: 255, nullable: true }) allureId: string | null;
  @Column({ type: "int" }) testRunId: number;
  @Column({ type: "text" }) summary: string;
  @Column({ type: "jsonb" }) likelyRootCauses: string[];
  @Column({ type: "float" }) confidence: number;
  @Column({ type: "jsonb" }) evidence: unknown[];
  @Column({ type: "jsonb", nullable: true }) warnings: string[] | null;
  @Column({ type: "varchar", length: 255 }) model: string;
  @CreateDateColumn({ type: "timestamp" }) generatedAt: Date;
}

@Entity("kb_article")
@Unique(["projectId", "slug"])
class SyntheticKbArticle {
  @PrimaryGeneratedColumn() id: number;
  @Index() @Column({ type: "varchar", length: 64 }) projectId: string;
  @Column({ type: "varchar", length: 255 }) slug: string;
  @Column({ type: "varchar", length: 500 }) title: string;
  @Column({ type: "text" }) content: string;
  @Index() @Column({ type: "varchar", length: 100 }) category: string;
  @Column({ type: "int", default: 0 }) order: number;
  @Column({ type: "timestamp", default: () => "now()" }) generatedAt: Date;
  @Column({ type: "varchar", length: 100, nullable: true }) indexVersion: string | null;
  @Column({ type: "jsonb", default: {} }) metadata: Record<string, unknown>;
  @CreateDateColumn({ type: "timestamp" }) createdAt: Date;
  @UpdateDateColumn({ type: "timestamp" }) updatedAt: Date;
}

const extensionEntities = [
  SyntheticAiAnalysisChatMessage,
  SyntheticAiAnalysisResult,
  SyntheticKbArticle,
];
const requiredTables = [
  "ai_analysis_chat_message",
  "ai_analysis_result",
  "kb_article",
  "enterprise_ai_index_job_queue",
  "enterprise_ai_index_job_shadow_state",
  "enterprise_ai_index_job_terminal_receipt",
  "enterprise_ai_index_job_catalog_watermark",
  "test_case_id_sequence",
];
const requiredBaselineIndexes = [
  "IDX_test_run_projectId",
  "IDX_test_result_runId_status",
  "IDX_test_run_projectId_startTime",
  "IDX_settings_key",
].sort();
const legacyMigrationCutoff = 1764100000000;
const terminalFunctionSignature = "public.finish_enterprise_ai_index_job(text, text, text, text, bigint, text, bytea, text, text, text, text, jsonb, jsonb)";

class SyntheticExtensionSqlMarker1700000000000 implements MigrationInterface {
  name = "SyntheticExtensionSqlMarker1700000000000";

  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`CREATE TABLE public.synthetic_extension_migration_marker (
      marker text PRIMARY KEY
    )`);
    await queryRunner.query(`INSERT INTO public.synthetic_extension_migration_marker (marker)
      VALUES ('executed-by-migration')`);
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query("DROP TABLE public.synthetic_extension_migration_marker");
  }
}

const databaseUrl = process.env.VERIQORN_SCHEMA_MIGRATION_TEST_DATABASE_URL;
if (databaseUrl) {
  const parsed = new URL(databaseUrl);
  if (!["127.0.0.1", "localhost"].includes(parsed.hostname) || parsed.username !== "postgres") {
    throw new Error("Schema migration matrix requires an isolated loopback PostgreSQL admin URL");
  }
}

describe.skipIf(!databaseUrl)("PostgreSQL schema migration matrix", () => {
  let admin: DataSource;
  const createdDatabases = new Set<string>();
  const baseConfig = createTestConfig({
    migrationsGlob: resolveMigrationsGlob(resolve(import.meta.dir, "..")),
    runMigrations: true,
  });

  beforeAll(async () => {
    admin = new DataSource({ type: "postgres", url: databaseUrl });
    await admin.initialize();
  });

  afterAll(async () => {
    try {
      for (const name of createdDatabases) {
        await admin.query(`DROP DATABASE IF EXISTS "${name}"`);
      }
    } finally {
      if (admin?.isInitialized) await admin.destroy();
    }
  }, { timeout: 30_000 });

  const withDatabase = async <T>(enterprise: boolean, action: (db: DataSource, config: ReturnType<typeof createTestConfig>) => Promise<T>): Promise<T> => {
    const name = `veriqorn_schema_matrix_${crypto.randomUUID().replaceAll("-", "")}`;
    createdDatabases.add(name);
    await admin.query(`CREATE DATABASE "${name}"`);
    const target = new URL(databaseUrl!);
    target.pathname = `/${name}`;
    const config = { ...baseConfig, databaseUrl: target.toString() };
    const db = createDataSource(
      config,
      enterprise ? [{ entities: extensionEntities }] : [],
    );
    await db.initialize();
    try {
      await db.query('CREATE EXTENSION IF NOT EXISTS "uuid-ossp"');
      return await action(db, config);
    } finally {
      if (db.isInitialized) await db.destroy();
    }
  };

  const schemaContract = async (db: DataSource) => {
    const tables = await db.query(
      "SELECT tablename FROM pg_tables WHERE schemaname = 'public' AND tablename = ANY($1::text[]) ORDER BY tablename",
      [requiredTables],
    ) as Array<{ tablename: string }>;
    const functionRows = await db.query(
      "SELECT to_regprocedure($1) IS NOT NULL AS available",
      [terminalFunctionSignature],
    ) as Array<{ available: boolean }>;
    return {
      tables: tables.map((row) => row.tablename),
      terminalFunction: functionRows[0]?.available ?? false,
    };
  };

  const baselineIndexNames = async (db: DataSource): Promise<string[]> => {
    const rows = await db.query(`
      SELECT indexname
      FROM pg_indexes
      WHERE schemaname = 'public' AND indexname = ANY($1::text[])
      ORDER BY indexname
    `, [requiredBaselineIndexes]) as Array<{ indexname: string }>;
    return rows.map((row) => row.indexname);
  };

  const applyQueueObjects = async (db: DataSource, includeTerminal = true) => {
    const runner = db.createQueryRunner();
    await runner.connect();
    try {
      // Entity synchronization includes the registry table but omits the
      // sequence table created only by migration 176370.
      await runner.query(`CREATE TABLE IF NOT EXISTS public.test_case_id_sequence (
        "projectId" varchar(64) PRIMARY KEY,
        "nextValue" bigint NOT NULL
      )`);
      await new CreateAiIndexJobQueue1764000000000().up(runner);
      await new CreateAiIndexJobShadowState1763900000000().up(runner);
      if (includeTerminal) await new CreateAiIndexJobTerminal1764100000000().up(runner);
    } finally {
      await runner.release();
    }
  };

  const seedLegacyMigrationsAsApplied = async (db: DataSource) => {
    // Match the historical candidate ledger, but leave every forward repair
    // added after the terminal migration pending for the upgrade path to run.
    await db.query(`CREATE TABLE "migrations" (
      "id" SERIAL NOT NULL,
      "timestamp" bigint NOT NULL,
      "name" character varying NOT NULL,
      CONSTRAINT "PK_8c82d7f526340ab734260ea46be" PRIMARY KEY ("id")
    )`);
    const executor = new MigrationExecutor(db);
    for (const migration of await executor.getPendingMigrations()) {
      if (migration.timestamp > legacyMigrationCutoff) continue;
      await executor.insertMigration(migration);
    }
  };

  const seedProject = async (db: DataSource, projectId: string) => {
    await db.query(`INSERT INTO public.project (id, name, key, description, "isDefault", "isArchived")
      VALUES ($1, $2, $3, $4, false, false)`, [
      projectId,
      "Synthetic schema-matrix project",
      `schema-${projectId}`,
      "Synthetic migration compatibility fixture",
    ]);
  };

  const readSettingsValue = async (db: DataSource, key: string): Promise<string | null> => {
    const rows = await db.query("SELECT value FROM public.settings WHERE key = $1", [key]) as Array<{ value: string }>;
    return rows[0]?.value ?? null;
  };

  const aiResultDefaults = async (db: DataSource) => await db.query(`
    SELECT a.attname AS column_name, pg_get_expr(d.adbin, d.adrelid) AS default_expression
    FROM pg_attribute a
    LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
    WHERE a.attrelid = 'public.ai_analysis_result'::regclass
      AND a.attname = ANY($1::text[]) AND NOT a.attisdropped
    ORDER BY a.attname
  `, [["likelyRootCauses", "confidence", "evidence", "warnings"]]) as Array<{
    column_name: string;
    default_expression: string | null;
  }>;

  const kbProjectForeignKeys = async (db: DataSource) => await db.query(`
    SELECT pg_get_constraintdef(c.oid) AS definition
    FROM pg_constraint c
    WHERE c.conrelid = 'public.kb_article'::regclass AND c.contype = 'f'
    ORDER BY pg_get_constraintdef(c.oid)
  `) as Array<{ definition: string }>;

  it("requires the full schema after a clean Enterprise bootstrap and repeated startup", async () => {
    await withDatabase(true, async (db, config) => {
      config.bootstrapEmptyDatabase = true;
      config.runMigrations = true;
      expect(await prepareDatabase(config, db)).toBe("bootstrapped");
      const first = await schemaContract(db);
      expect(await baselineIndexNames(db)).toEqual(requiredBaselineIndexes);
      expect(await prepareDatabase(config, db)).toBe("migrated");
      const second = await schemaContract(db);
      expect(second).toEqual(first);
      expect(await baselineIndexNames(db)).toEqual(requiredBaselineIndexes);
      expect(first).toEqual({
        tables: [...requiredTables].sort(),
        terminalFunction: true,
      });
    });
  });

  it("executes an old-timestamp extension SQL migration instead of baselining it", async () => {
    const name = `veriqorn_schema_matrix_${crypto.randomUUID().replaceAll("-", "")}`;
    createdDatabases.add(name);
    await admin.query(`CREATE DATABASE "${name}"`);
    const target = new URL(databaseUrl!);
    target.pathname = `/${name}`;
    const config = { ...baseConfig, databaseUrl: target.toString(), bootstrapEmptyDatabase: true, runMigrations: true };
    const db = createDataSource(config, [{ migrations: [SyntheticExtensionSqlMarker1700000000000] }]);
    await db.initialize();
    try {
      await db.query(`CREATE EXTENSION IF NOT EXISTS "uuid-ossp"`);
      expect(await prepareDatabase(config, db)).toBe("bootstrapped");
      const marker = await db.query("SELECT marker FROM public.synthetic_extension_migration_marker") as Array<{ marker: string }>;
      expect(marker).toEqual([{ marker: "executed-by-migration" }]);
      const applied = await db.query('SELECT name FROM "migrations" WHERE name = $1', ["SyntheticExtensionSqlMarker1700000000000"]);
      expect(applied).toEqual([{ name: "SyntheticExtensionSqlMarker1700000000000" }]);

      expect(await prepareDatabase(config, db)).toBe("migrated");
      const markersAfterRetry = await db.query("SELECT marker FROM public.synthetic_extension_migration_marker") as Array<{ marker: string }>;
      expect(markersAfterRetry).toEqual([{ marker: "executed-by-migration" }]);
    } finally {
      if (db.isInitialized) await db.destroy();
    }
  });

  it("leaves the forward repair pending when migrations are disabled", async () => {
    await withDatabase(true, async (db, config) => {
      config.bootstrapEmptyDatabase = true;
      config.runMigrations = false;
      await expect(prepareDatabase(config, db)).rejects.toThrow(/RepairBundledSchema1764200000000.*pending|pending.*RepairBundledSchema1764200000000/i);
      const rows = await db.query(
        'SELECT name FROM "migrations" WHERE name = $1',
        ["RepairBundledSchema1764200000000"],
      ) as Array<{ name: string }>;
      expect(rows).toEqual([]);
      const pending = await new MigrationExecutor(db).getPendingMigrations();
      expect(pending.some((migration) => migration.name === "RepairBundledSchema1764200000000")).toBe(true);

      config.runMigrations = true;
      expect(await prepareDatabase(config, db)).toBe("migrated");
      expect(await schemaContract(db)).toEqual({
        tables: [...requiredTables].sort(),
        terminalFunction: true,
      });
      const appliedRows = await db.query(
        'SELECT name FROM "migrations" WHERE name = $1',
        ["RepairBundledSchema1764200000000"],
      ) as Array<{ name: string }>;
      expect(appliedRows).toEqual([{ name: "RepairBundledSchema1764200000000" }]);
    });
  });

  for (const partialTable of [
    "ai_analysis_result",
    "kb_article",
    "enterprise_ai_index_job_queue",
    "test_case_id_sequence",
    "enterprise_ai_index_job_shadow_state",
  ]) {
    it(`fails closed without changing sentinel data when ${partialTable} exists only partially`, async () => {
      await withDatabase(false, async (db, config) => {
        await db.synchronize();
        await db.query(`CREATE TABLE public."${partialTable}" (sentinel text NOT NULL)`);
        await db.query(`INSERT INTO public."${partialTable}" (sentinel) VALUES ($1)`, [`preserve-${partialTable}`]);

        const runner = db.createQueryRunner();
        await runner.connect();
        try {
          if (partialTable !== "test_case_id_sequence") {
            await runner.query(`CREATE TABLE IF NOT EXISTS public.test_case_id_sequence (
              "projectId" varchar(64) PRIMARY KEY,
              "nextValue" bigint NOT NULL
            )`);
          }
          if (partialTable !== "enterprise_ai_index_job_shadow_state") {
            await new CreateAiIndexJobShadowState1763900000000().up(runner);
          }
          if (partialTable !== "enterprise_ai_index_job_queue") {
            await new CreateAiIndexJobQueue1764000000000().up(runner);
          }
          // A partial queue intentionally lacks the composite key required by
          // the terminal migration's foreign keys. The repair must reject the
          // queue before terminal creation can run.
          if (partialTable !== "enterprise_ai_index_job_queue") {
            await new CreateAiIndexJobTerminal1764100000000().up(runner);
          }
        } finally {
          await runner.release();
        }
        await seedLegacyMigrationsAsApplied(db);

        await expect(prepareDatabase(config, db)).rejects.toThrow(/incomplete|partial|schema contract/i);
        const repairLedgerRows = await db.query(
          'SELECT name FROM "migrations" WHERE name = $1',
          ["RepairBundledSchema1764200000000"],
        ) as Array<{ name: string }>;
        expect(repairLedgerRows).toEqual([]);
        expect((await new MigrationExecutor(db).getPendingMigrations()).some(
          (migration) => migration.name === "RepairBundledSchema1764200000000",
        )).toBe(true);
        const sentinelRows = await db.query(`SELECT sentinel FROM public."${partialTable}"`);
        expect(sentinelRows).toEqual([{ sentinel: `preserve-${partialTable}` }]);
      });
    });
  }

  it("requires an upgrade from the Community schema to contain Enterprise and Rust objects", async () => {
    await withDatabase(false, async (db, config) => {
      await db.synchronize();
      const projectId = "community-schema-fixture";
      const settingKey = "schema-matrix-community-sentinel";
      await seedProject(db, projectId);
      await db.query("INSERT INTO public.settings (key, value) VALUES ($1, $2)", [settingKey, "preserve-community-value"]);
      await applyQueueObjects(db);
      await seedLegacyMigrationsAsApplied(db);
      expect(await prepareDatabase(config, db)).toBe("migrated");
      const first = await schemaContract(db);
      expect(await baselineIndexNames(db)).toEqual(requiredBaselineIndexes);
      const projectRows = await db.query("SELECT name, key, description FROM public.project WHERE id = $1", [projectId]);
      expect(projectRows).toEqual([{
        name: "Synthetic schema-matrix project",
        key: `schema-${projectId}`,
        description: "Synthetic migration compatibility fixture",
      }]);
      expect(await readSettingsValue(db, settingKey)).toBe("preserve-community-value");
      expect(await aiResultDefaults(db)).toEqual([
        { column_name: "confidence", default_expression: null },
        { column_name: "evidence", default_expression: null },
        { column_name: "likelyRootCauses", default_expression: null },
        { column_name: "warnings", default_expression: null },
      ]);
      expect(await kbProjectForeignKeys(db)).toEqual([
        { definition: 'FOREIGN KEY ("projectId") REFERENCES project(id) ON DELETE RESTRICT' },
      ]);
      expect(await prepareDatabase(config, db)).toBe("migrated");
      expect(await schemaContract(db)).toEqual(first);
      expect(await baselineIndexNames(db)).toEqual(requiredBaselineIndexes);
      expect(await readSettingsValue(db, settingKey)).toBe("preserve-community-value");
      expect(first).toEqual({
        tables: [...requiredTables].sort(),
        terminalFunction: true,
      });
    });
  });

  it("keeps an Enterprise upgrade complete and schema-idempotent on repeated startup", async () => {
    await withDatabase(true, async (db, config) => {
      await db.synchronize();
      const projectId = "enterprise-schema-fixture";
      await seedProject(db, projectId);
      await db.query(`INSERT INTO public.kb_article ("projectId", slug, title, content, category, metadata)
        VALUES ($1, $2, $3, $4, $5, $6::jsonb)`, [
        projectId,
        "sentinel-article",
        "Synthetic KB sentinel",
        "Preserve this content across schema repair.",
        "schema-test",
        JSON.stringify({ marker: "enterprise-kb-sentinel" }),
      ]);
      await applyQueueObjects(db);
      await seedLegacyMigrationsAsApplied(db);
      const defaultsBefore = await aiResultDefaults(db);
      expect(await prepareDatabase(config, db)).toBe("migrated");
      expect(await baselineIndexNames(db)).toEqual(requiredBaselineIndexes);
      expect(await aiResultDefaults(db)).toEqual(defaultsBefore);
      expect(defaultsBefore).toEqual([
        { column_name: "confidence", default_expression: null },
        { column_name: "evidence", default_expression: null },
        { column_name: "likelyRootCauses", default_expression: null },
        { column_name: "warnings", default_expression: null },
      ]);
      const first = await schemaContract(db);
      const articles = await db.query(`SELECT "projectId", slug, title, content, category, metadata
        FROM public.kb_article WHERE "projectId" = $1`, [projectId]);
      expect(articles).toEqual([{
        projectId,
        slug: "sentinel-article",
        title: "Synthetic KB sentinel",
        content: "Preserve this content across schema repair.",
        category: "schema-test",
        metadata: { marker: "enterprise-kb-sentinel" },
      }]);
      expect(await prepareDatabase(config, db)).toBe("migrated");
      const second = await schemaContract(db);
      expect(second).toEqual(first);
      expect(await baselineIndexNames(db)).toEqual(requiredBaselineIndexes);
      const articlesAfterRepeat = await db.query(`SELECT "projectId", slug, title, content, category, metadata
        FROM public.kb_article WHERE "projectId" = $1`, [projectId]);
      expect(articlesAfterRepeat).toEqual(articles);
      expect(first).toEqual({
        tables: [...requiredTables].sort(),
        terminalFunction: true,
      });
    });
  });

  it("fails closed and rolls back repair DDL when only part of terminal schema exists", async () => {
    await withDatabase(false, async (db, config) => {
      await db.synchronize();
      await applyQueueObjects(db, false);
      await db.query(`CREATE TABLE public.enterprise_ai_index_job_terminal_receipt (
        project_id varchar(64) NOT NULL,
        job_id varchar(128) NOT NULL,
        request_digest bytea NOT NULL,
        receipt jsonb NOT NULL,
        PRIMARY KEY (project_id, job_id)
      )`);
      await seedLegacyMigrationsAsApplied(db);

      await expect(prepareDatabase(config, db)).rejects.toThrow("Incomplete AI index terminal schema");
      const remaining = await db.query(`SELECT tablename FROM pg_tables WHERE schemaname = 'public'
        AND tablename = ANY($1::text[]) ORDER BY tablename`, [
        ["ai_analysis_chat_message", "ai_analysis_result", "kb_article", "enterprise_ai_index_job_catalog_watermark"],
      ]) as Array<{ tablename: string }>;
      expect(remaining).toEqual([]);
      const repairLedgerRows = await db.query('SELECT name FROM "migrations" WHERE name = $1', ["RepairBundledSchema1764200000000"]);
      expect(repairLedgerRows).toEqual([]);
      expect((await new MigrationExecutor(db).getPendingMigrations()).some(
        (migration) => migration.name === "RepairBundledSchema1764200000000",
      )).toBe(true);
    });
  });
});
