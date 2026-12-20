import { MigrationInterface, QueryRunner, Table, TableCheck, TableForeignKey, TableIndex } from "typeorm";

export class CreateAiIndexJobQueue1764000000000 implements MigrationInterface {
  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.createTable(
      new Table({
        name: "enterprise_ai_index_job_queue",
        columns: [
          { name: "project_id", type: "varchar", length: "64", isPrimary: true },
          { name: "job_id", type: "varchar", length: "128", isPrimary: true },
          { name: "created_order", type: "bigserial", isUnique: true },
          { name: "repository_ids", type: "jsonb" },
          { name: "job_state", type: "jsonb" },
          { name: "started_at", type: "timestamptz" },
          { name: "status", type: "varchar", length: "32", default: "'queued'" },
          { name: "execution_mode", type: "varchar", length: "32", default: "'receipt_only'" },
          { name: "accepted_at", type: "timestamptz", default: "CURRENT_TIMESTAMP" },
          { name: "lease_claim_id", type: "varchar", length: "128", isNullable: true },
          { name: "lease_owner", type: "varchar", length: "128", isNullable: true },
          { name: "lease_expires_at", type: "timestamptz", isNullable: true },
          { name: "fencing_token", type: "bigint", default: "0" },
          { name: "attempt_count", type: "bigint", default: "0" },
        ],
        checks: [
          new TableCheck({ name: "CHK_ai_index_job_execution_mode", expression: '"execution_mode" IN (\'receipt_only\', \'managed\')' }),
          new TableCheck({ name: "CHK_ai_index_job_claim_id", expression: '("lease_owner" IS NULL) = ("lease_claim_id" IS NULL)' }),
          new TableCheck({
            name: "CHK_enterprise_ai_index_job_queue_status",
            expression: "\"status\" IN ('queued', 'running', 'completed', 'failed')",
          }),
          new TableCheck({
            name: "CHK_enterprise_ai_index_job_queue_repository_ids",
            expression: "jsonb_typeof(\"repository_ids\") IN ('array', 'null')",
          }),
          new TableCheck({
            name: "CHK_enterprise_ai_index_job_queue_state",
            expression: "jsonb_typeof(\"job_state\") = 'object'",
          }),
          new TableCheck({
            name: "CHK_enterprise_ai_index_job_queue_lease",
            expression: "(\"status\" = 'queued' AND \"lease_owner\" IS NULL AND \"lease_expires_at\" IS NULL) OR (\"status\" = 'running' AND \"lease_owner\" IS NOT NULL AND \"lease_expires_at\" IS NOT NULL) OR (\"status\" IN ('completed', 'failed') AND \"lease_owner\" IS NULL AND \"lease_expires_at\" IS NULL)",
          }),
          new TableCheck({
            name: "CHK_enterprise_ai_index_job_queue_fencing",
            expression: "\"fencing_token\" >= 0 AND \"attempt_count\" >= 0",
          }),
        ],
        foreignKeys: [
          new TableForeignKey({
            columnNames: ["project_id"],
            referencedTableName: "project",
            referencedColumnNames: ["id"],
            onDelete: "CASCADE",
          }),
        ],
      }),
      true,
    );
    await queryRunner.createIndex(
      "enterprise_ai_index_job_queue",
      new TableIndex({ name: "IDX_enterprise_ai_index_job_queue_status", columnNames: ["status", "created_order"] }),
    );
    await queryRunner.createIndex(
      "enterprise_ai_index_job_queue",
      new TableIndex({ name: "IDX_enterprise_ai_index_job_queue_start_order", columnNames: ["started_at", "created_order"] }),
    );
    await queryRunner.createIndex(
      "enterprise_ai_index_job_queue",
      new TableIndex({ name: "IDX_enterprise_ai_index_job_queue_recovery", columnNames: ["status", "lease_expires_at", "created_order"] }),
    );
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.dropTable("enterprise_ai_index_job_queue", true, true);
  }
}
