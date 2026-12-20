import type { Repository } from "typeorm";

import { TestCaseIdRegistry, type TestCaseIdRegistryStatus } from "../entities/test-case-id-registry.entity";

export type TestCaseIdObservation = {
  status: "claimed" | "conflict";
  ownerIdentity: string;
};

type SequenceQueryPort = {
  query(query: string, parameters?: unknown[]): Promise<unknown>;
};

const normalize = (value: string) => value.trim();

export const isNumericTestCaseId = (value: string): boolean => /^\d+$/.test(normalize(value));

export class TestCaseIdRegistryService {
  constructor(
    private readonly repository: Repository<TestCaseIdRegistry>,
    private readonly dataSource: SequenceQueryPort,
  ) {}

  private async takeNextNumber(projectId: string): Promise<string> {
    const rows = await this.dataSource.query(
      `INSERT INTO test_case_id_sequence ("projectId", "nextValue") VALUES ($1, 2)
       ON CONFLICT ("projectId") DO UPDATE SET "nextValue" = test_case_id_sequence."nextValue" + 1
       RETURNING "nextValue" - 1 AS "testCaseId"`,
      [projectId],
    ) as Array<{ testCaseId: string | number }>;
    return String(rows[0]?.testCaseId ?? "");
  }

  async reserve(projectId: string, testIdentity: string, testName: string | undefined, reservedBy: string): Promise<TestCaseIdRegistry> {
    const identity = normalize(testIdentity);
    const name = testName ? normalize(testName) : null;
    // PostgreSQL atomically increments this per-project counter, starting from 1.
    // Old imported numeric IDs may already occupy a number, in which case skip it.
    for (;;) {
      const testCaseId = await this.takeNextNumber(projectId);
      if (!isNumericTestCaseId(testCaseId)) throw new Error("Test case ID sequence returned an invalid value");
      try {
        return await this.repository.save(this.repository.create({
          projectId,
          testCaseId,
          testIdentity: identity,
          testName: name,
          reservedBy,
          status: "reserved",
          lastSeenAt: new Date(),
          conflictCount: 0,
        }));
      } catch (error: unknown) {
        const occupied = await this.repository.findOneBy({ projectId, testCaseId });
        if (!occupied) throw error;
      }
    }
  }

  async observe(projectId: string, testCaseId: string, testIdentity: string, testName?: string): Promise<TestCaseIdObservation> {
    const id = normalize(testCaseId);
    if (!isNumericTestCaseId(id)) throw new Error("Test case ID must contain digits only");
    const identity = normalize(testIdentity);
    const name = testName ? normalize(testName) : null;
    const rows = await this.dataSource.query(
      `INSERT INTO test_case_id_registry ("projectId", "testCaseId", "testIdentity", "testName", status, "claimedAt", "lastSeenAt", "conflictCount")
       VALUES ($1, $2, $3, $4, 'claimed', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, 0)
       ON CONFLICT ("projectId", "testCaseId") DO UPDATE SET
         status = CASE WHEN test_case_id_registry."testIdentity" = $3 THEN CASE WHEN test_case_id_registry."conflictCount" > 0 THEN 'conflicted' ELSE 'claimed' END ELSE 'conflicted' END,
         "claimedAt" = CASE WHEN test_case_id_registry."testIdentity" = $3 THEN COALESCE(test_case_id_registry."claimedAt", CURRENT_TIMESTAMP) ELSE test_case_id_registry."claimedAt" END,
         "lastSeenAt" = CURRENT_TIMESTAMP,
         "testName" = CASE WHEN test_case_id_registry."testIdentity" = $3 AND $4::text IS NOT NULL THEN $4 ELSE test_case_id_registry."testName" END,
         "conflictCount" = test_case_id_registry."conflictCount" + CASE WHEN test_case_id_registry."testIdentity" = $3 THEN 0 ELSE 1 END,
         "lastConflictingIdentity" = CASE WHEN test_case_id_registry."testIdentity" = $3 THEN test_case_id_registry."lastConflictingIdentity" ELSE $3 END,
         "lastConflictingName" = CASE WHEN test_case_id_registry."testIdentity" = $3 THEN test_case_id_registry."lastConflictingName" ELSE $4 END,
         "lastConflictAt" = CASE WHEN test_case_id_registry."testIdentity" = $3 THEN test_case_id_registry."lastConflictAt" ELSE CURRENT_TIMESTAMP END,
         "updatedAt" = CURRENT_TIMESTAMP
       RETURNING "testIdentity" AS owner`,
      [projectId, id, identity, name],
    ) as Array<{ owner: string }>;
    const ownerIdentity = rows[0]?.owner;
    if (typeof ownerIdentity !== "string") throw new Error("Test case ID observation returned an invalid owner");
    return { status: ownerIdentity === identity ? "claimed" : "conflict", ownerIdentity };
  }

  async list(projectId: string, status?: TestCaseIdRegistryStatus): Promise<TestCaseIdRegistry[]> {
    return this.repository.find({ where: { projectId, ...(status ? { status } : {}) }, order: { updatedAt: "DESC", id: "ASC" } });
  }
}
