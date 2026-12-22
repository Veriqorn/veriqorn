-- The index jobs of the source index. A 'queued' job waits for a worker. A
-- 'running' one belongs to the worker that holds "leaseToken" and renews
-- "updatedAt"; when that stops, another worker takes the job over, and the first
-- one can no longer change anything. A project has one running job at a time.
CREATE TABLE public.index_job (
    "jobId" varchar(32) NOT NULL,
    -- The order in which the jobs were added.
    "sequence" bigint GENERATED ALWAYS AS IDENTITY,
    "projectId" varchar(64) NOT NULL,
    -- All repositories of the project when empty.
    "repositoryIds" text[] NOT NULL,
    status varchar(16) NOT NULL,
    "createdAt" timestamp NOT NULL DEFAULT now(),
    "finishedAt" timestamp,
    "updatedAt" timestamp NOT NULL DEFAULT now(),
    message text,
    "catalogChunks" integer NOT NULL DEFAULT 0,
    "progressCurrent" integer NOT NULL DEFAULT 0,
    "progressTotal" integer NOT NULL DEFAULT 0,
    "progressPhase" varchar(16) NOT NULL DEFAULT 'queued',
    "progressRepository" text,
    attempts integer NOT NULL DEFAULT 0,
    "leaseToken" uuid,
    CONSTRAINT "PK_index_job" PRIMARY KEY ("jobId"),
    CONSTRAINT "FK_index_job_project" FOREIGN KEY ("projectId")
        REFERENCES public.project (id) ON DELETE CASCADE,
    CONSTRAINT "CHK_index_job_status"
        CHECK (status IN ('queued', 'running', 'completed', 'failed'))
);

CREATE UNIQUE INDEX "IDX_index_job_running_project"
    ON public.index_job ("projectId") WHERE status = 'running';
