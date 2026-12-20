import type { MigrationInterface, QueryRunner } from "typeorm";

import { CreateAiAnalysisResultTable1762800000000 } from "./1762800000000-CreateAiAnalysisResultTable";
import { CreateAiAnalysisChatMessageTable1762900000000 } from "./1762900000000-CreateAiAnalysisChatMessageTable";
import { CreateKbArticleTable1763200000000 } from "./1763200000000-CreateKbArticleTable";
import { ScopeKbArticlesToProjects1763600000000 } from "./1763600000000-ScopeKbArticlesToProjects";
import { CreateAiIndexJobShadowState1763900000000 } from "./1763900000000-CreateAiIndexJobShadowState";
import { CreateAiIndexJobQueue1764000000000 } from "./1764000000000-CreateAiIndexJobQueue";
import { CreateAiIndexJobTerminal1764100000000 } from "./1764100000000-CreateAiIndexJobTerminal";

const requireTableShape = async (
  runner: QueryRunner,
  name: string,
  columns: string[],
  primary: string[],
): Promise<void> => {
  const table = await runner.getTable(name);
  const missing = columns.filter((column) => !table?.findColumnByName(column));
  const actualPrimary = table?.primaryColumns.map((column) => column.name).sort() ?? [];
  if (!table || missing.length > 0 || actualPrimary.join(",") !== [...primary].sort().join(",")) {
    throw new Error(`Incomplete bundled schema table ${name}; restore or repair it before migration`);
  }
};

/** Repair objects skipped by the historical synchronize-and-baseline bootstrap. */
export class RepairBundledSchema1764200000000 implements MigrationInterface {
  public async up(queryRunner: QueryRunner): Promise<void> {
    // Existing tables and their data are never rebuilt or synchronized here.
    // These historical SQL-only indexes are not produced by entity sync.
    await queryRunner.query(`CREATE INDEX IF NOT EXISTS "IDX_test_run_projectId" ON "test_run" ("projectId")`);
    await queryRunner.query(`CREATE INDEX IF NOT EXISTS "IDX_test_result_runId_status" ON "test_result" ("testRunId", "status")`);
    await queryRunner.query(`CREATE INDEX IF NOT EXISTS "IDX_test_run_projectId_startTime" ON "test_run" ("projectId", "startTime" DESC)`);
    await queryRunner.query(`CREATE INDEX IF NOT EXISTS "IDX_settings_key" ON "settings" ("key")`);
    if (!(await queryRunner.hasTable("ai_analysis_result"))) {
      await new CreateAiAnalysisResultTable1762800000000().up(queryRunner);
      // The bundled Enterprise entity has no defaults for these fields. The
      // older creation migration did; align only this newly created table.
      await queryRunner.query(`ALTER TABLE "ai_analysis_result"
        ALTER COLUMN "likelyRootCauses" DROP DEFAULT,
        ALTER COLUMN "confidence" DROP DEFAULT,
        ALTER COLUMN "evidence" DROP DEFAULT,
        ALTER COLUMN "warnings" DROP DEFAULT`);
    }
    if (!(await queryRunner.hasTable("ai_analysis_chat_message"))) {
      await new CreateAiAnalysisChatMessageTable1762900000000().up(queryRunner);
    }
    if (!(await queryRunner.hasTable("kb_article"))) {
      await new CreateKbArticleTable1763200000000().up(queryRunner);
      // This table has just been created and is empty: the legacy conversion
      // cannot reassign an existing customer's KB articles.
      await new ScopeKbArticlesToProjects1763600000000().up(queryRunner);
    }
    if (!(await queryRunner.hasTable("test_case_id_sequence"))) {
      await queryRunner.query(`CREATE TABLE "test_case_id_sequence" (
        "projectId" varchar(64) PRIMARY KEY,
        "nextValue" bigint NOT NULL
      )`);
    }
    if (!(await queryRunner.hasTable("enterprise_ai_index_job_shadow_state"))) {
      await new CreateAiIndexJobShadowState1763900000000().up(queryRunner);
    }
    if (!(await queryRunner.hasTable("enterprise_ai_index_job_queue"))) {
      await new CreateAiIndexJobQueue1764000000000().up(queryRunner);
    }

    // Entity synchronization declares the unique pair and the single-column
    // indexes but neither the foreign key nor the composite index, so a table it
    // created lacks both while a migrated one has them. Referential integrity
    // must not depend on how the installation was created. Adding the key
    // validates immediately, so an installation with orphaned articles fails
    // here rather than carrying a constraint that was never checked.
    await queryRunner.query(`DO $$ BEGIN
      IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'FK_kb_article_project' AND conrelid = 'public.kb_article'::regclass
      ) THEN
        ALTER TABLE public.kb_article ADD CONSTRAINT "FK_kb_article_project"
          FOREIGN KEY ("projectId") REFERENCES public.project("id") ON DELETE RESTRICT;
      END IF;
    END $$`);
    await queryRunner.query(`CREATE INDEX IF NOT EXISTS "IDX_kb_article_projectId_category_order"
      ON public.kb_article ("projectId", category, "order")`);

    await requireTableShape(queryRunner, "ai_analysis_result", [
      "id", "testResultId", "allureId", "testRunId", "summary", "likelyRootCauses",
      "confidence", "evidence", "warnings", "model", "generatedAt",
    ], ["id"]);
    await requireTableShape(queryRunner, "ai_analysis_chat_message", [
      "id", "testResultId", "testRunId", "role", "content", "authorName", "createdAt",
    ], ["id"]);
    await requireTableShape(queryRunner, "kb_article", [
      "id", "projectId", "slug", "title", "content", "category", "order", "generatedAt",
      "indexVersion", "metadata", "createdAt", "updatedAt",
    ], ["id"]);
    await requireTableShape(queryRunner, "test_case_id_sequence", ["projectId", "nextValue"], ["projectId"]);
    await requireTableShape(queryRunner, "enterprise_ai_index_job_shadow_state", [
      "project_id", "job_id", "initial_state", "sequence", "before_state", "event", "after_state", "updated_at",
    ], ["project_id", "job_id"]);
    await requireTableShape(queryRunner, "enterprise_ai_index_job_queue", [
      "project_id", "job_id", "created_order", "repository_ids", "job_state", "started_at", "status",
      "execution_mode", "accepted_at", "lease_claim_id", "lease_owner", "lease_expires_at", "fencing_token", "attempt_count",
    ], ["project_id", "job_id"]);

    const receipt = await queryRunner.hasTable("enterprise_ai_index_job_terminal_receipt");
    const watermark = await queryRunner.hasTable("enterprise_ai_index_job_catalog_watermark");
    const rows = await queryRunner.query(`SELECT to_regprocedure(
      'public.finish_enterprise_ai_index_job(text,text,text,text,bigint,text,bytea,text,text,text,text,jsonb,jsonb)'
    ) IS NOT NULL AS present`) as Array<{ present: boolean }>;
    const terminal = rows[0]?.present === true;
    if (!receipt && !watermark && !terminal) {
      await new CreateAiIndexJobTerminal1764100000000().up(queryRunner);
    } else if (!receipt || !watermark || !terminal) {
      throw new Error("Incomplete AI index terminal schema; restore or repair it before migration");
    }
    await requireTableShape(queryRunner, "enterprise_ai_index_job_terminal_receipt", [
      "project_id", "job_id", "request_digest", "receipt",
    ], ["project_id", "job_id"]);
    await requireTableShape(queryRunner, "enterprise_ai_index_job_catalog_watermark", [
      "project_id", "created_order",
    ], ["project_id"]);

    const kbGuards = await queryRunner.query(`SELECT
      EXISTS (SELECT 1 FROM pg_constraint
              WHERE conname = 'FK_kb_article_project' AND conrelid = 'public.kb_article'::regclass) AS has_key,
      EXISTS (SELECT 1 FROM pg_indexes
              WHERE schemaname = 'public' AND tablename = 'kb_article'
                AND indexdef LIKE '%("projectId", category, "order")%') AS has_index`) as Array<{
      has_key: boolean;
      has_index: boolean;
    }>;
    if (kbGuards[0]?.has_key !== true || kbGuards[0]?.has_index !== true) {
      throw new Error("kb_article is missing its project foreign key or ordering index after repair");
    }
  }

  public async down(): Promise<void> {
    throw new Error("RepairBundledSchema cannot be reversed without risking existing data");
  }
}
