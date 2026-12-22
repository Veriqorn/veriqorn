-- Brings a database of the Bun backend to the state of 0001_baseline.sql.
--
-- It accepts every released schema, starting with the first public release
-- (TypeORM migration ScopeKbArticlesToProjects1763600000000). Bun created those
-- databases from its entities, so tables without an entity can be missing.
--
-- Only missing objects are added. No table is rebuilt and no row is changed.

CREATE EXTENSION IF NOT EXISTS "uuid-ossp";

ALTER TABLE public.test_attachment ADD COLUMN IF NOT EXISTS "storageConnectionId" varchar(64);

CREATE INDEX IF NOT EXISTS "IDX_settings_key" ON public.settings (key);
CREATE INDEX IF NOT EXISTS "IDX_test_run_projectId" ON public.test_run ("projectId");
CREATE INDEX IF NOT EXISTS "IDX_test_run_projectId_startTime"
    ON public.test_run ("projectId", "startTime" DESC);
CREATE INDEX IF NOT EXISTS "IDX_test_result_runId_status"
    ON public.test_result ("testRunId", status);

DO $guard$
BEGIN
    IF to_regclass('public.test_case_id_registry') IS NULL THEN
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
    END IF;
END
$guard$;

DO $guard$
BEGIN
    IF to_regclass('public.test_case_id_sequence') IS NULL THEN
        CREATE TABLE public.test_case_id_sequence (
            "projectId" varchar(64) PRIMARY KEY,
            "nextValue" bigint NOT NULL
        );
    END IF;
END
$guard$;

DO $guard$
BEGIN
    IF to_regclass('public.ai_analysis_result') IS NULL THEN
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
    END IF;
END
$guard$;

DO $guard$
BEGIN
    IF to_regclass('public.ai_analysis_chat_message') IS NULL THEN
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
    END IF;
END
$guard$;

DO $guard$
BEGIN
    IF to_regclass('public.kb_article') IS NULL THEN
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
    END IF;
END
$guard$;

-- A kb_article table that Bun created from its entity has neither of these. The
-- key is checked at once: articles of a deleted project stop the migration.
DO $guard$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'FK_kb_article_project' AND conrelid = 'public.kb_article'::regclass
    ) THEN
        ALTER TABLE public.kb_article ADD CONSTRAINT "FK_kb_article_project"
            FOREIGN KEY ("projectId") REFERENCES public.project (id) ON DELETE RESTRICT;
    END IF;
END
$guard$;
CREATE INDEX IF NOT EXISTS "IDX_kb_article_projectId_category_order"
    ON public.kb_article ("projectId", category, "order");

DO $guard$
BEGIN
    IF to_regclass('public.enterprise_ai_index_job_shadow_state') IS NULL THEN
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
    END IF;
END
$guard$;

DO $guard$
BEGIN
    IF to_regclass('public.enterprise_ai_index_job_queue') IS NULL THEN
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
    END IF;
END
$guard$;

-- The two tables and the function belong together. The schema check after the
-- migration reports a partial set.
DO $guard$
BEGIN
    IF to_regclass('public.enterprise_ai_index_job_terminal_receipt') IS NULL THEN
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
    END IF;
END
$guard$;

-- Tells Bun that its own migrations are done, so an installation can still go back.
INSERT INTO public.migrations ("timestamp", name)
SELECT entry."timestamp", entry.name FROM (VALUES
    (1763700000000, 'CreateTestCaseIdRegistry1763700000000'),
    (1763800000000, 'AddAttachmentStorageConnection1763800000000'),
    (1763900000000, 'CreateAiIndexJobShadowState1763900000000'),
    (1764000000000, 'CreateAiIndexJobQueue1764000000000'),
    (1764100000000, 'CreateAiIndexJobTerminal1764100000000'),
    (1764200000000, 'RepairBundledSchema1764200000000')
) AS entry ("timestamp", name)
WHERE NOT EXISTS (SELECT 1 FROM public.migrations AS known WHERE known.name = entry.name);
