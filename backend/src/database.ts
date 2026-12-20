import { hash } from "bcrypt";
import { DataSource, MigrationExecutor } from "typeorm";

import type { AppConfig } from "./config";
import { ProjectMembership } from "./entities/project-membership.entity";
import { Project } from "./entities/project.entity";
import { User } from "./entities/user.entity";

const DEFAULT_PROJECT_ID = "default";
const DEFAULT_PROJECT_NAME = "Default Project";
const DEFAULT_PROJECT_KEY = "default";
const DEFAULT_PROJECT_DESCRIPTION = "System default project for legacy and shared data";
// Synchronization represents the historical entity schema only. Later SQL-only
// migrations must run instead of being silently recorded as already applied.
const SYNCHRONIZED_BASELINE_BEFORE = 1764200000000;
// Fixed historical Core migrations only. Extension migrations must never be
// recorded as executed just because entity synchronization succeeded.
const SYNCHRONIZED_CORE_MIGRATIONS = new Set([
  "UpdateAllureRunStatus1703520000001", "AddInitialUser1703520000002", "DropUsersTable1703520000003",
  "UpdateTestResultUuid1708150000000", "InitialSchema1709123456789", "AddTestExecutionFields1709123456790",
  "AddTestExecutionIndexes1709123456791", "AddAvatarToUser1739335044434", "CreateSettingsTable1739335044435",
  "UpdateTestRunSchema1746646612000", "DropUnusedTables1746669000000", "FixTestStepForeignKey1746669600000",
  "FixTestStepRelationship1746669700000", "RenameTablesToBeSingular1746669800000", "RemovePluralTables1746670000000",
  "AddTestStepTable1746724521343", "AddTestStepAttachment1746724600000", "CreateNotificationDeliveryTable1761775000000",
  "AddProjectScopeMigration1762400000000", "AddTestResultLabels1762501000000", "CreateTestRerunJobTables1762600000000",
  "AddCompositePerformanceIndexes1762700000000", "CreateAiAnalysisResultTable1762800000000",
  "CreateAiAnalysisChatMessageTable1762900000000", "CreateChatTables1763000000000", "CreateApiKeyTable1763100000000",
  "CreateKbArticleTable1763200000000", "AddKbViewerRole1763300000000", "AddHybridAttachmentStorage1763400000000",
  "AddUserSessionVersion1763500000000", "ScopeKbArticlesToProjects1763600000000", "CreateTestCaseIdRegistry1763700000000",
  "AddAttachmentStorageConnection1763800000000", "CreateAiIndexJobShadowState1763900000000",
  "CreateAiIndexJobQueue1764000000000", "CreateAiIndexJobTerminal1764100000000",
]);

const listPublicTables = async (dataSource: DataSource): Promise<string[]> => {
  const rows = await dataSource.query(`
    SELECT table_name
    FROM information_schema.tables
    WHERE table_schema = 'public' AND table_type = 'BASE TABLE'
  `) as Array<{ table_name?: string }>;

  return rows
    .map((row) => row.table_name?.trim() || "")
    .filter(Boolean);
};

const ensureUuidExtension = async (dataSource: DataSource): Promise<void> => {
  if (dataSource.options.type !== "postgres") {
    return;
  }

  await dataSource.query(`CREATE EXTENSION IF NOT EXISTS "uuid-ossp"`);
};

const baselineCurrentMigrations = async (dataSource: DataSource): Promise<void> => {
  // `synchronize()` creates application tables on a fresh installation but
  // deliberately does not create TypeORM's migration bookkeeping table.
  // Create it before recording the synchronized schema as the migration
  // baseline, otherwise an empty production database cannot start.
  await dataSource.query(`
    CREATE TABLE IF NOT EXISTS "migrations" (
      "id" SERIAL NOT NULL,
      "timestamp" bigint NOT NULL,
      "name" character varying NOT NULL,
      CONSTRAINT "PK_8c82d7f526340ab734260ea46be" PRIMARY KEY ("id")
    )
  `);

  const executor = new MigrationExecutor(dataSource);
  for (const migration of await executor.getPendingMigrations()) {
    if (migration.timestamp < SYNCHRONIZED_BASELINE_BEFORE && SYNCHRONIZED_CORE_MIGRATIONS.has(migration.name)) {
      await executor.insertMigration(migration);
    }
  }
};

const requireSchemaRepairApplied = async (dataSource: DataSource): Promise<void> => {
  const pending = await new MigrationExecutor(dataSource).getPendingMigrations();
  if (pending.some((migration) => migration.name === "RepairBundledSchema1764200000000")) {
    throw new Error("RepairBundledSchema1764200000000 is pending; enable BACKEND_RUN_MIGRATIONS or apply migrations before starting");
  }
};

const ensureBootstrapSeedData = async (dataSource: DataSource, config: AppConfig): Promise<void> => {
  const userRepository = dataSource.getRepository(User);
  const projectRepository = dataSource.getRepository(Project);
  const membershipRepository = dataSource.getRepository(ProjectMembership);

  let project = await projectRepository.findOne({
    where: { id: DEFAULT_PROJECT_ID },
  });

  if (!project) {
    project = projectRepository.create({
      id: DEFAULT_PROJECT_ID,
      name: DEFAULT_PROJECT_NAME,
      key: DEFAULT_PROJECT_KEY,
      description: DEFAULT_PROJECT_DESCRIPTION,
      isArchived: false,
      isDefault: true,
    });
  } else {
    project.name = project.name || DEFAULT_PROJECT_NAME;
    project.key = project.key || DEFAULT_PROJECT_KEY;
    project.description = project.description || DEFAULT_PROJECT_DESCRIPTION;
    project.isArchived = false;
    project.isDefault = true;
  }

  project = await projectRepository.save(project);

  await projectRepository
    .createQueryBuilder()
    .update(Project)
    .set({ isDefault: false })
    .where("id <> :id", { id: project.id })
    .andWhere("isDefault = true")
    .execute();

  const existingUserCount = await userRepository.count();
  const bootstrapUsers = existingUserCount === 0 && config.bootstrapAdminEmail && config.bootstrapAdminPassword
    ? [{ email: config.bootstrapAdminEmail, name: "Administrator", password: config.bootstrapAdminPassword, projectRole: "owner" as const, role: "admin" as const }]
    : [];
  if (process.env.NODE_ENV === "production" && bootstrapUsers.length === 0 && existingUserCount === 0) {
    throw new Error("BACKEND_BOOTSTRAP_ADMIN_EMAIL and BACKEND_BOOTSTRAP_ADMIN_PASSWORD are required for an empty production database");
  }

  for (const bootstrapUser of bootstrapUsers) {
    let user = await userRepository.findOne({
      where: { email: bootstrapUser.email },
    });

    if (!user) {
      user = userRepository.create({
        email: bootstrapUser.email,
        name: bootstrapUser.name,
        password: await hash(bootstrapUser.password, 12),
        role: bootstrapUser.role,
      });
      user = await userRepository.save(user);
    }

    const membership = await membershipRepository.findOne({
      where: {
        projectId: project.id,
        userId: user.id,
      },
    });

    if (!membership) {
      await membershipRepository.save(
        membershipRepository.create({
          projectId: project.id,
          projectRole: bootstrapUser.projectRole,
          userId: user.id,
        }),
      );
    }
  }
};

export const prepareDatabase = async (
  config: AppConfig,
  dataSource: DataSource,
): Promise<"bootstrapped" | "migrated" | "ready"> => {
  await ensureUuidExtension(dataSource);

  const publicTables = await listPublicTables(dataSource);
  const appTables = publicTables.filter(
    (tableName) =>
      tableName !== "migrations" && tableName !== "typeorm_metadata",
  );

  if (appTables.length === 0 && config.bootstrapEmptyDatabase) {
    await dataSource.synchronize();
    await baselineCurrentMigrations(dataSource);
    await ensureBootstrapSeedData(dataSource, config);
    if (config.runMigrations) {
      await new MigrationExecutor(dataSource).executePendingMigrations();
    } else {
      await requireSchemaRepairApplied(dataSource);
    }
    return "bootstrapped";
  }

  if (config.runMigrations) {
    const executor = new MigrationExecutor(dataSource);
    await executor.executePendingMigrations();
    await ensureBootstrapSeedData(dataSource, config);
    return "migrated";
  }

  await requireSchemaRepairApplied(dataSource);
  await ensureBootstrapSeedData(dataSource, config);
  return "ready";
};
