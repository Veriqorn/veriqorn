import { MigrationInterface, QueryRunner, Table, TableForeignKey, TableIndex } from "typeorm";

export class CreateAiIndexJobShadowState1763900000000 implements MigrationInterface {
  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.createTable(
      new Table({
        name: "enterprise_ai_index_job_shadow_state",
        columns: [
          { name: "project_id", type: "varchar", length: "64", isPrimary: true },
          { name: "job_id", type: "varchar", length: "128", isPrimary: true },
          { name: "initial_state", type: "jsonb", isNullable: true },
          { name: "sequence", type: "bigint" },
          { name: "before_state", type: "jsonb" },
          { name: "event", type: "jsonb" },
          { name: "after_state", type: "jsonb" },
          { name: "updated_at", type: "timestamptz", default: "CURRENT_TIMESTAMP" },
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

    await queryRunner.query(
      'ALTER TABLE "enterprise_ai_index_job_shadow_state" ADD CONSTRAINT "CHK_enterprise_ai_index_job_shadow_sequence" CHECK ("sequence" >= 0)',
    );
    await queryRunner.createIndex(
      "enterprise_ai_index_job_shadow_state",
      new TableIndex({ name: "IDX_enterprise_ai_index_job_shadow_updated", columnNames: ["updated_at"] }),
    );
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.dropTable("enterprise_ai_index_job_shadow_state", true, true);
  }
}
