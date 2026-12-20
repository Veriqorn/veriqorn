import type { MigrationInterface, QueryRunner } from "typeorm";

import { CreateAiAnalysisResultTable1762800000000 } from "./1762800000000-CreateAiAnalysisResultTable";
import { CreateAiAnalysisChatMessageTable1762900000000 } from "./1762900000000-CreateAiAnalysisChatMessageTable";
import { CreateKbArticleTable1763200000000 } from "./1763200000000-CreateKbArticleTable";
import { ScopeKbArticlesToProjects1763600000000 } from "./1763600000000-ScopeKbArticlesToProjects";
import { CreateAiIndexJobShadowState1763900000000 } from "./1763900000000-CreateAiIndexJobShadowState";
import { CreateAiIndexJobQueue1764000000000 } from "./1764000000000-CreateAiIndexJobQueue";
import { CreateAiIndexJobTerminal1764100000000 } from "./1764100000000-CreateAiIndexJobTerminal";

/** Repair objects skipped by the historical synchronize-and-baseline bootstrap. */
export class RepairBundledSchema1764200000000 implements MigrationInterface {
  public async up(queryRunner: QueryRunner): Promise<void> {
    // Existing tables and their data are never rebuilt or synchronized here.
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
  }

  public async down(): Promise<void> {
    throw new Error("RepairBundledSchema cannot be reversed without risking existing data");
  }
}
