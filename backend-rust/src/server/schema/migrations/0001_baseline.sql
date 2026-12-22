-- The complete schema for an empty database.
--
-- It is what the Bun backend (TypeORM migration RepairBundledSchema1764200000000)
-- creates, with the same names for constraints and indexes. A database from Bun
-- does not run this file: 0001_adopt_bun.sql brings it to the same state.
--
-- Columns of type `timestamp` hold UTC.

CREATE EXTENSION IF NOT EXISTS "uuid-ossp";

CREATE TYPE public.user_role_enum AS ENUM ('admin', 'user', 'kb_viewer');
CREATE TYPE public.project_membership_projectrole_enum AS ENUM ('owner', 'maintainer', 'viewer');
CREATE TYPE public.test_result_status_enum AS ENUM ('passed', 'failed', 'skipped', 'broken');

-- Accounts and projects

CREATE TABLE public."user" (
    id serial CONSTRAINT "PK_cace4a159ff9f2512dd42373760" PRIMARY KEY,
    name varchar NOT NULL,
    email varchar NOT NULL CONSTRAINT "UQ_e12875dfb3b1d92d7d7c5377e22" UNIQUE,
    password varchar NOT NULL,
    role public.user_role_enum NOT NULL DEFAULT 'user',
    "sessionVersion" integer NOT NULL DEFAULT 0
);

CREATE TABLE public.api_key (
    id serial CONSTRAINT "PK_b1bd840641b8acbaad89c3d8d11" PRIMARY KEY,
    "userId" integer NOT NULL,
    "keyHash" varchar(64) NOT NULL,
    "keyPrefix" varchar(12) NOT NULL,
    name varchar(255) NOT NULL,
    "lastUsedAt" timestamp,
    "createdAt" timestamp NOT NULL DEFAULT now(),
    "expiresAt" timestamp
);
CREATE UNIQUE INDEX "IDX_4aacb7c1641a74534c8a96c4dc" ON public.api_key ("keyHash");

CREATE TABLE public.project (
    id varchar(64) CONSTRAINT "PK_4d68b1358bb5b766d3e78f32f57" PRIMARY KEY,
    name varchar(120) NOT NULL,
    key varchar(120) NOT NULL CONSTRAINT "UQ_2db22c052f9ffdd51a6c113b37b" UNIQUE,
    description text,
    "isDefault" boolean NOT NULL DEFAULT false,
    "isArchived" boolean NOT NULL DEFAULT false,
    "createdAt" timestamp NOT NULL DEFAULT now(),
    "updatedAt" timestamp NOT NULL DEFAULT now()
);

CREATE TABLE public.project_membership (
    id serial CONSTRAINT "PK_014d8d8717bd042113ffac67159" PRIMARY KEY,
    "userId" integer NOT NULL CONSTRAINT "FK_1d39ce9fa517b1123d11a87d24f"
        REFERENCES public."user" (id) ON DELETE CASCADE,
    "projectId" varchar(64) NOT NULL CONSTRAINT "FK_64f251ee61ba7531396f34ba8af"
        REFERENCES public.project (id) ON DELETE CASCADE,
    "projectRole" public.project_membership_projectrole_enum NOT NULL DEFAULT 'viewer',
    "createdAt" timestamp NOT NULL DEFAULT now(),
    "updatedAt" timestamp NOT NULL DEFAULT now(),
    CONSTRAINT "project-membership-unique" UNIQUE ("userId", "projectId")
);

CREATE TABLE public.settings (
    id serial CONSTRAINT "PK_0669fe20e252eb692bf4d344975" PRIMARY KEY,
    key varchar(255) NOT NULL CONSTRAINT "UQ_c8639b7626fa94ba8265628f214" UNIQUE,
    value text NOT NULL,
    "updatedAt" timestamp NOT NULL DEFAULT now()
);
CREATE INDEX "IDX_settings_key" ON public.settings (key);

-- Test runs and results

CREATE TABLE public.test_run (
    id serial CONSTRAINT "PK_011c050f566e9db509a0fadb9b9" PRIMARY KEY,
    uuid varchar,
    name varchar NOT NULL,
    status varchar NOT NULL DEFAULT 'running',
    tags json,
    environment varchar,
    branch varchar,
    "projectId" varchar(64) DEFAULT 'default',
    "startTime" timestamp,
    "endTime" timestamp
);
CREATE INDEX "IDX_test_run_projectId" ON public.test_run ("projectId");
CREATE INDEX "IDX_test_run_projectId_startTime" ON public.test_run ("projectId", "startTime" DESC);

CREATE TABLE public.test_result (
    id uuid CONSTRAINT "PK_95770fb76248f4c3def5de11a72" PRIMARY KEY DEFAULT uuid_generate_v4(),
    uuid uuid NOT NULL DEFAULT uuid_generate_v4(),
    name varchar NOT NULL,
    status public.test_result_status_enum NOT NULL DEFAULT 'broken',
    "startTime" timestamp NOT NULL,
    "endTime" timestamp NOT NULL,
    duration integer,
    "testRunId" integer CONSTRAINT "FK_1ba66eb1dc9a13b2415ecfee861" REFERENCES public.test_run (id),
    labels json,
    parameters json
);
CREATE INDEX "IDX_test_result_runId_status" ON public.test_result ("testRunId", status);

CREATE TABLE public.test_step (
    id uuid CONSTRAINT "PK_4adaa768d0c74f0f8cde6a55764" PRIMARY KEY DEFAULT uuid_generate_v4(),
    name varchar NOT NULL,
    status varchar NOT NULL,
    "statusDetails" json,
    stage varchar NOT NULL,
    "startTime" timestamp NOT NULL,
    "endTime" timestamp NOT NULL,
    parameters json,
    "testResultId" uuid CONSTRAINT "FK_c1995ece1b1fdcaff159ef4cc6c" REFERENCES public.test_result (id),
    "parentStepId" uuid CONSTRAINT "FK_c06381ebda99bef78b58dc010e0" REFERENCES public.test_step (id)
);

CREATE TABLE public.test_attachment (
    id uuid CONSTRAINT "PK_878d8e139038521723290498b83" PRIMARY KEY DEFAULT uuid_generate_v4(),
    name varchar NOT NULL,
    type varchar NOT NULL,
    source varchar NOT NULL,
    content bytea,
    "storageType" varchar(16) NOT NULL DEFAULT 'database',
    -- NULL means the storage from the MINIO_* environment variables.
    "storageConnectionId" varchar(64),
    "storageBucket" varchar(255),
    "objectKey" varchar(1024),
    size integer,
    checksum varchar(64),
    "testResultId" uuid CONSTRAINT "FK_552f3de05406c5c1e7f52aadb25" REFERENCES public.test_result (id),
    "stepId" uuid CONSTRAINT "FK_2344ee3b43883447abd614927aa" REFERENCES public.test_step (id)
);

CREATE TABLE public.test_step_attachment (
    id serial CONSTRAINT "PK_ba557f5dcea2543491dcd4a13a5" PRIMARY KEY,
    name varchar NOT NULL,
    type varchar NOT NULL,
    source varchar,
    content text,
    "stepId" uuid CONSTRAINT "FK_da48de8abe0d951356bf8da496f" REFERENCES public.test_step (id)
);

CREATE TABLE public.test_artifact (
    id uuid CONSTRAINT "PK_1bc2a3a2fd262dacadf2f31e376" PRIMARY KEY DEFAULT uuid_generate_v4(),
    name varchar NOT NULL,
    type varchar NOT NULL,
    path varchar NOT NULL,
    "uploadedAt" timestamp NOT NULL,
    "testResultId" uuid CONSTRAINT "FK_593700addd6468122841d8e88de" REFERENCES public.test_result (id)
);

CREATE TABLE public.test_rerun_job (
    id uuid CONSTRAINT "PK_e06a96f520fa1a012cc84af81ad" PRIMARY KEY DEFAULT uuid_generate_v4(),
    "parentRunId" integer NOT NULL,
    "childRunId" integer,
    "projectId" varchar(64) NOT NULL,
    "requestedByUserId" varchar(64) NOT NULL,
    status varchar(16) NOT NULL DEFAULT 'queued',
    framework varchar(32) NOT NULL,
    "executionMode" varchar(32) NOT NULL,
    "selectionMode" varchar(32) NOT NULL,
    "executionProfileId" varchar(64),
    "triggerMode" varchar(32) NOT NULL DEFAULT 'tests_only',
    selectors json NOT NULL DEFAULT '[]',
    metadata json,
    message text,
    "startedAt" timestamp,
    "completedAt" timestamp,
    "createdAt" timestamp NOT NULL DEFAULT now(),
    "updatedAt" timestamp NOT NULL DEFAULT now()
);
CREATE INDEX "IDX_test_rerun_job_parent_run" ON public.test_rerun_job ("parentRunId");
CREATE INDEX "IDX_test_rerun_job_project_created" ON public.test_rerun_job ("projectId", "createdAt");
CREATE INDEX "IDX_test_rerun_job_status" ON public.test_rerun_job (status);

CREATE TABLE public.test_rerun_job_item (
    id uuid CONSTRAINT "PK_09a01ed7a0e67a4459f0a6b80e7" PRIMARY KEY DEFAULT uuid_generate_v4(),
    "rerunJobId" uuid NOT NULL CONSTRAINT "FK_226525c8b473a508bb11cc4086b"
        REFERENCES public.test_rerun_job (id) ON DELETE CASCADE,
    "selectorKind" varchar(32) NOT NULL,
    "selectorValue" varchar(400) NOT NULL,
    "testResultId" uuid,
    status varchar(16) NOT NULL DEFAULT 'queued',
    message text,
    "createdAt" timestamp NOT NULL DEFAULT now(),
    "updatedAt" timestamp NOT NULL DEFAULT now()
);
CREATE INDEX "IDX_test_rerun_job_item_job" ON public.test_rerun_job_item ("rerunJobId");
CREATE INDEX "IDX_test_rerun_job_item_status" ON public.test_rerun_job_item (status);

CREATE TABLE public.test_case_id_registry (
    id uuid CONSTRAINT "PK_3b99ab87afe4346515670af6529" PRIMARY KEY DEFAULT uuid_generate_v4(),
    "projectId" varchar(64) NOT NULL,
    "testCaseId" varchar(128) NOT NULL,
    "testIdentity" varchar(400) NOT NULL,
    "testName" varchar(400),
    status varchar(16) NOT NULL DEFAULT 'reserved',
    "reservedBy" varchar(128),
    "claimedAt" timestamp,
    "lastSeenAt" timestamp NOT NULL,
    "conflictCount" integer NOT NULL DEFAULT 0,
    "lastConflictingIdentity" varchar(400),
    "lastConflictingName" varchar(400),
    "lastConflictAt" timestamp,
    "createdAt" timestamp NOT NULL DEFAULT now(),
    "updatedAt" timestamp NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX "UQ_test_case_id_registry_project_id"
    ON public.test_case_id_registry ("projectId", "testCaseId");
CREATE INDEX "IDX_test_case_id_registry_project_status"
    ON public.test_case_id_registry ("projectId", status);

CREATE TABLE public.test_case_id_sequence (
    "projectId" varchar(64) PRIMARY KEY,
    "nextValue" bigint NOT NULL
);

-- Notifications

CREATE TABLE public.notification_delivery (
    id uuid CONSTRAINT "PK_109dea88c25343da49d86de6bfd" PRIMARY KEY DEFAULT uuid_generate_v4(),
    "projectId" varchar(64) NOT NULL,
    event varchar(64) NOT NULL,
    "destinationId" varchar(64) NOT NULL,
    "destinationType" varchar(32) NOT NULL,
    status varchar(16) NOT NULL,
    attempt integer NOT NULL DEFAULT 1,
    "dedupeKey" varchar(255) NOT NULL,
    "runId" integer,
    "responseCode" integer,
    "requestPayload" text,
    "responseBody" text,
    "errorMessage" text,
    "triggeredBy" varchar(32) NOT NULL DEFAULT 'run-completion',
    "deliveredAt" timestamp,
    "createdAt" timestamp NOT NULL DEFAULT now()
);
CREATE INDEX "IDX_notification_delivery_dedupe" ON public.notification_delivery ("dedupeKey");
CREATE INDEX "IDX_notification_delivery_project_created"
    ON public.notification_delivery ("projectId", "createdAt");

-- Chat

CREATE TABLE public.chat_conversation (
    id serial CONSTRAINT "PK_0c5b7697e69f674eb983b1e83cc" PRIMARY KEY,
    title varchar(255) NOT NULL DEFAULT 'New Chat',
    "userId" integer NOT NULL,
    "projectId" integer,
    "createdAt" timestamp NOT NULL DEFAULT now(),
    "updatedAt" timestamp NOT NULL DEFAULT now()
);
CREATE INDEX "IDX_aaa70476dbb225d969deacfc2c" ON public.chat_conversation ("userId");
CREATE INDEX "IDX_9295096a8d565b4637da31e6da" ON public.chat_conversation ("projectId");

CREATE TABLE public.chat_message (
    id serial CONSTRAINT "PK_3cc0d85193aade457d3077dd06b" PRIMARY KEY,
    "conversationId" integer NOT NULL CONSTRAINT "FK_71d77a16df3f16e830d645f31f6"
        REFERENCES public.chat_conversation (id) ON DELETE CASCADE,
    role varchar(20) NOT NULL,
    content text NOT NULL,
    "codeReferences" jsonb,
    "tokenUsage" jsonb,
    model varchar(255),
    "createdAt" timestamp NOT NULL DEFAULT now()
);
CREATE INDEX "IDX_71d77a16df3f16e830d645f31f" ON public.chat_message ("conversationId");

-- AI analysis and knowledge base

CREATE TABLE public.ai_analysis_result (
    id serial PRIMARY KEY,
    "testResultId" varchar(255) NOT NULL,
    "allureId" varchar(255),
    "testRunId" integer NOT NULL,
    summary text NOT NULL,
    "likelyRootCauses" jsonb NOT NULL,
    confidence double precision NOT NULL,
    evidence jsonb NOT NULL,
    warnings jsonb,
    model varchar(255) NOT NULL,
    "generatedAt" timestamp NOT NULL DEFAULT now()
);
CREATE INDEX "IDX_ai_analysis_result_testResultId" ON public.ai_analysis_result ("testResultId");
CREATE INDEX "IDX_ai_analysis_result_allureId" ON public.ai_analysis_result ("allureId");

CREATE TABLE public.ai_analysis_chat_message (
    id serial PRIMARY KEY,
    "testResultId" varchar(255) NOT NULL,
    "testRunId" integer NOT NULL,
    role varchar(20) NOT NULL,
    content text NOT NULL,
    "authorName" varchar(255),
    "createdAt" timestamp NOT NULL DEFAULT now()
);
CREATE INDEX "IDX_ai_analysis_chat_message_testResultId"
    ON public.ai_analysis_chat_message ("testResultId");

CREATE TABLE public.kb_article (
    id serial PRIMARY KEY,
    "projectId" varchar(64) NOT NULL,
    slug varchar(255) NOT NULL,
    title varchar(500) NOT NULL,
    content text NOT NULL,
    category varchar(100) NOT NULL,
    "order" integer NOT NULL DEFAULT 0,
    "generatedAt" timestamp NOT NULL DEFAULT now(),
    "indexVersion" varchar(100),
    metadata jsonb NOT NULL DEFAULT '{}',
    "createdAt" timestamp NOT NULL DEFAULT now(),
    "updatedAt" timestamp NOT NULL DEFAULT now(),
    CONSTRAINT "UQ_kb_article_project_slug" UNIQUE ("projectId", slug),
    CONSTRAINT "FK_kb_article_project" FOREIGN KEY ("projectId")
        REFERENCES public.project (id) ON DELETE RESTRICT
);
CREATE INDEX "IDX_kb_article_category" ON public.kb_article (category);
CREATE INDEX "IDX_kb_article_projectId" ON public.kb_article ("projectId");
CREATE INDEX "IDX_kb_article_projectId_category_order"
    ON public.kb_article ("projectId", category, "order");

-- AI index jobs

CREATE TABLE public.enterprise_ai_index_job_shadow_state (
    project_id varchar(64) NOT NULL,
    job_id varchar(128) NOT NULL,
    initial_state jsonb,
    sequence bigint NOT NULL,
    before_state jsonb NOT NULL,
    event jsonb NOT NULL,
    after_state jsonb NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT CURRENT_TIMESTAMP,
    CONSTRAINT "PK_e697b8ec33e5bf6b05757902cea" PRIMARY KEY (project_id, job_id),
    CONSTRAINT "CHK_enterprise_ai_index_job_shadow_sequence" CHECK (sequence >= 0),
    CONSTRAINT "FK_73adc33941370a1d1733b709360" FOREIGN KEY (project_id)
        REFERENCES public.project (id) ON DELETE CASCADE
);
CREATE INDEX "IDX_enterprise_ai_index_job_shadow_updated"
    ON public.enterprise_ai_index_job_shadow_state (updated_at);

CREATE TABLE public.enterprise_ai_index_job_queue (
    project_id varchar(64) NOT NULL,
    job_id varchar(128) NOT NULL,
    created_order bigserial NOT NULL CONSTRAINT "UQ_cc3a9c1876e0febc9a1d9e8dedc" UNIQUE,
    repository_ids jsonb NOT NULL,
    job_state jsonb NOT NULL,
    started_at timestamptz NOT NULL,
    status varchar(32) NOT NULL DEFAULT 'queued',
    execution_mode varchar(32) NOT NULL DEFAULT 'receipt_only',
    accepted_at timestamptz NOT NULL DEFAULT CURRENT_TIMESTAMP,
    lease_claim_id varchar(128),
    lease_owner varchar(128),
    lease_expires_at timestamptz,
    fencing_token bigint NOT NULL DEFAULT 0,
    attempt_count bigint NOT NULL DEFAULT 0,
    CONSTRAINT "PK_ec23bae3307ae919f8d39330b5e" PRIMARY KEY (project_id, job_id),
    CONSTRAINT "FK_5ff9a86121385b7b8b884e92927" FOREIGN KEY (project_id)
        REFERENCES public.project (id) ON DELETE CASCADE,
    CONSTRAINT "CHK_ai_index_job_execution_mode"
        CHECK (execution_mode IN ('receipt_only', 'managed')),
    CONSTRAINT "CHK_ai_index_job_claim_id"
        CHECK ((lease_owner IS NULL) = (lease_claim_id IS NULL)),
    CONSTRAINT "CHK_enterprise_ai_index_job_queue_status"
        CHECK (status IN ('queued', 'running', 'completed', 'failed')),
    CONSTRAINT "CHK_enterprise_ai_index_job_queue_repository_ids"
        CHECK (jsonb_typeof(repository_ids) IN ('array', 'null')),
    CONSTRAINT "CHK_enterprise_ai_index_job_queue_state"
        CHECK (jsonb_typeof(job_state) = 'object'),
    CONSTRAINT "CHK_enterprise_ai_index_job_queue_lease" CHECK (
        (status = 'queued' AND lease_owner IS NULL AND lease_expires_at IS NULL)
        OR (status = 'running' AND lease_owner IS NOT NULL AND lease_expires_at IS NOT NULL)
        OR (status IN ('completed', 'failed') AND lease_owner IS NULL AND lease_expires_at IS NULL)
    ),
    CONSTRAINT "CHK_enterprise_ai_index_job_queue_fencing"
        CHECK (fencing_token >= 0 AND attempt_count >= 0)
);
CREATE INDEX "IDX_enterprise_ai_index_job_queue_status"
    ON public.enterprise_ai_index_job_queue (status, created_order);
CREATE INDEX "IDX_enterprise_ai_index_job_queue_start_order"
    ON public.enterprise_ai_index_job_queue (started_at, created_order);
CREATE INDEX "IDX_enterprise_ai_index_job_queue_recovery"
    ON public.enterprise_ai_index_job_queue (status, lease_expires_at, created_order);

CREATE TABLE public.enterprise_ai_index_job_terminal_receipt (
    project_id varchar(64) NOT NULL,
    job_id varchar(128) NOT NULL,
    request_digest bytea NOT NULL CHECK (octet_length(request_digest) = 32),
    receipt jsonb NOT NULL CHECK (jsonb_typeof(receipt -> 'state') IS NOT DISTINCT FROM 'object'),
    PRIMARY KEY (project_id, job_id),
    FOREIGN KEY (project_id, job_id)
        REFERENCES public.enterprise_ai_index_job_queue (project_id, job_id) ON DELETE CASCADE
);
CREATE TABLE public.enterprise_ai_index_job_catalog_watermark (
    project_id varchar(64) PRIMARY KEY REFERENCES public.project (id) ON DELETE CASCADE,
    created_order bigint NOT NULL CHECK (created_order > 0)
);
CREATE FUNCTION public.finish_enterprise_ai_index_job(
    p_project text, p_job text, p_worker text, p_claim text, p_fence bigint,
    p_status text, p_digest bytea, p_summary_key text, p_summary text, p_full_key text, p_full text,
    p_repository_ids jsonb, p_state jsonb
) RETURNS jsonb LANGUAGE plpgsql SET search_path = pg_catalog
AS $function$
DECLARE
  job public.enterprise_ai_index_job_queue%ROWTYPE;
  saved public.enterprise_ai_index_job_terminal_receipt%ROWTYPE;
  result jsonb;
  published boolean := false;
BEGIN
  -- Serialize terminal retries and lease mutations for this job before checking the database clock.
  SELECT * INTO job FROM public.enterprise_ai_index_job_queue
    WHERE project_id = p_project AND job_id = p_job FOR UPDATE;
  IF NOT FOUND OR job.execution_mode <> 'managed' THEN
    RAISE EXCEPTION USING ERRCODE = 'P5101', MESSAGE = 'Index job lease is unavailable';
  END IF;

  SELECT * INTO saved FROM public.enterprise_ai_index_job_terminal_receipt
    WHERE project_id = p_project AND job_id = p_job;
  IF FOUND THEN
    IF saved.request_digest = p_digest THEN
      RETURN saved.receipt;
    END IF;
    RAISE EXCEPTION USING ERRCODE = 'P5102', MESSAGE = 'Index job already finalized with different input';
  END IF;

  IF job.status <> 'running' OR job.lease_owner IS DISTINCT FROM p_worker
     OR job.lease_claim_id IS DISTINCT FROM p_claim OR job.fencing_token IS DISTINCT FROM p_fence
     OR job.lease_expires_at IS NULL OR job.lease_expires_at <= clock_timestamp() THEN
    RAISE EXCEPTION USING ERRCODE = 'P5101', MESSAGE = 'Index job lease is unavailable';
  END IF;

  IF (p_status IS DISTINCT FROM 'completed' AND p_status IS DISTINCT FROM 'failed')
     OR jsonb_typeof(p_state) IS DISTINCT FROM 'object'
     OR p_state ->> 'projectId' IS DISTINCT FROM p_project
     OR p_state ->> 'id' IS DISTINCT FROM p_job
     OR p_state ->> 'status' IS DISTINCT FROM p_status
     OR p_state -> 'progress' ->> 'phase' IS DISTINCT FROM p_status
     OR p_state ->> 'startedAt' IS DISTINCT FROM job.job_state ->> 'startedAt'
     OR octet_length(p_state::text) > 131072
     OR ((p_status = 'completed') AND (p_summary IS NULL OR p_full IS NULL
       OR jsonb_typeof(p_repository_ids) IS DISTINCT FROM 'array'
       OR p_summary_key IS DISTINCT FROM ('aiAnalysisIndexCatalog:' || p_project)
       OR p_full_key IS DISTINCT FROM ('aiAnalysisIndexCatalogFull:' || p_project)))
     OR ((p_status = 'failed') AND (p_summary IS NOT NULL OR p_full IS NOT NULL)) THEN
    RAISE EXCEPTION USING ERRCODE = 'P5100', MESSAGE = 'Invalid terminal index job input';
  END IF;

  IF p_status = 'completed' AND job.repository_ids NOT IN ('null'::jsonb, '[]'::jsonb)
     AND NOT (p_repository_ids <@ job.repository_ids) THEN
    RAISE EXCEPTION USING ERRCODE = 'P5100', MESSAGE = 'Catalog repositories exceed requested job scope';
  END IF;

  UPDATE public.enterprise_ai_index_job_queue SET
    status = p_status, lease_owner = NULL, lease_claim_id = NULL, lease_expires_at = NULL
    WHERE project_id = p_project AND job_id = p_job;

  IF p_status = 'completed' THEN
    -- The unique project row serializes publication across different jobs, including the first insert.
    INSERT INTO public.enterprise_ai_index_job_catalog_watermark AS marker (project_id, created_order)
      VALUES (p_project, job.created_order)
      ON CONFLICT (project_id) DO UPDATE SET created_order = EXCLUDED.created_order
      WHERE marker.created_order < EXCLUDED.created_order;
    published := FOUND;
    IF published THEN
      INSERT INTO public.settings (key, value) VALUES (p_summary_key, p_summary)
        ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
      INSERT INTO public.settings (key, value) VALUES (p_full_key, p_full)
        ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;
    END IF;
  END IF;

  result := jsonb_build_object('projectId', p_project, 'jobId', p_job, 'status', p_status,
    'fence', p_fence::text, 'createdOrder', job.created_order::text, 'published', published, 'state', p_state);
  INSERT INTO public.enterprise_ai_index_job_terminal_receipt (project_id, job_id, request_digest, receipt)
    VALUES (p_project, p_job, p_digest, result);
  RETURN result;
END;
$function$;

-- The migration journal of the Bun backend. With these rows Bun accepts the
-- database as its own, so an installation can still go back.

CREATE TABLE IF NOT EXISTS public.migrations (
    id serial CONSTRAINT "PK_8c82d7f526340ab734260ea46be" PRIMARY KEY,
    "timestamp" bigint NOT NULL,
    name varchar NOT NULL
);
INSERT INTO public.migrations ("timestamp", name) VALUES
    (1703520000001, 'UpdateAllureRunStatus1703520000001'),
    (1703520000002, 'AddInitialUser1703520000002'),
    (1703520000003, 'DropUsersTable1703520000003'),
    (1708150000000, 'UpdateTestResultUuid1708150000000'),
    (1709123456789, 'InitialSchema1709123456789'),
    (1709123456790, 'AddTestExecutionFields1709123456790'),
    (1709123456791, 'AddTestExecutionIndexes1709123456791'),
    (1739335044434, 'AddAvatarToUser1739335044434'),
    (1739335044435, 'CreateSettingsTable1739335044435'),
    (1746646612000, 'UpdateTestRunSchema1746646612000'),
    (1746669000000, 'DropUnusedTables1746669000000'),
    (1746669600000, 'FixTestStepForeignKey1746669600000'),
    (1746669700000, 'FixTestStepRelationship1746669700000'),
    (1746669800000, 'RenameTablesToBeSingular1746669800000'),
    (1746670000000, 'RemovePluralTables1746670000000'),
    (1746724521343, 'AddTestStepTable1746724521343'),
    (1746724600000, 'AddTestStepAttachment1746724600000'),
    (1761775000000, 'CreateNotificationDeliveryTable1761775000000'),
    (1762400000000, 'AddProjectScopeMigration1762400000000'),
    (1762501000000, 'AddTestResultLabels1762501000000'),
    (1762600000000, 'CreateTestRerunJobTables1762600000000'),
    (1762700000000, 'AddCompositePerformanceIndexes1762700000000'),
    (1762800000000, 'CreateAiAnalysisResultTable1762800000000'),
    (1762900000000, 'CreateAiAnalysisChatMessageTable1762900000000'),
    (1763000000000, 'CreateChatTables1763000000000'),
    (1763100000000, 'CreateApiKeyTable1763100000000'),
    (1763200000000, 'CreateKbArticleTable1763200000000'),
    (1763300000000, 'AddKbViewerRole1763300000000'),
    (1763400000000, 'AddHybridAttachmentStorage1763400000000'),
    (1763500000000, 'AddUserSessionVersion1763500000000'),
    (1763600000000, 'ScopeKbArticlesToProjects1763600000000'),
    (1763700000000, 'CreateTestCaseIdRegistry1763700000000'),
    (1763800000000, 'AddAttachmentStorageConnection1763800000000'),
    (1763900000000, 'CreateAiIndexJobShadowState1763900000000'),
    (1764000000000, 'CreateAiIndexJobQueue1764000000000'),
    (1764100000000, 'CreateAiIndexJobTerminal1764100000000'),
    (1764200000000, 'RepairBundledSchema1764200000000');
