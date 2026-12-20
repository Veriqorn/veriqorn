import { MigrationInterface, QueryRunner } from "typeorm";

const functionSignature = "public.finish_enterprise_ai_index_job(text, text, text, text, bigint, text, bytea, text, text, text, text, jsonb, jsonb)";

export class CreateAiIndexJobTerminal1764100000000 implements MigrationInterface {
  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`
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
      ) RETURNS jsonb LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog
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
      REVOKE EXECUTE ON FUNCTION ${functionSignature} FROM PUBLIC;
    `);
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`
      DROP FUNCTION ${functionSignature};
      DROP TABLE public.enterprise_ai_index_job_catalog_watermark;
      DROP TABLE public.enterprise_ai_index_job_terminal_receipt;
    `);
  }
}
