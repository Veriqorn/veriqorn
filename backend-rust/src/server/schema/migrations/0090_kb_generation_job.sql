-- The knowledge-base generation of a project: one row holds its last job.
-- A 'queued' job waits for a worker. A 'running' one belongs to the worker that
-- holds "leaseToken" and renews "updatedAt"; when that stops, another worker
-- takes the job over, and the first one can no longer change anything.
CREATE TABLE public.kb_generation_job (
    "projectId" varchar(64) NOT NULL,
    "jobId" uuid NOT NULL,
    status varchar(16) NOT NULL,
    "enqueuedAt" timestamp NOT NULL DEFAULT now(),
    "startedAt" timestamp,
    "finishedAt" timestamp,
    "updatedAt" timestamp NOT NULL DEFAULT now(),
    message text,
    "progressCurrent" integer NOT NULL DEFAULT 0,
    "progressTotal" integer NOT NULL DEFAULT 0,
    "progressTopic" text NOT NULL DEFAULT '',
    attempts integer NOT NULL DEFAULT 0,
    "leaseToken" uuid,
    CONSTRAINT "PK_kb_generation_job" PRIMARY KEY ("projectId"),
    CONSTRAINT "FK_kb_generation_job_project" FOREIGN KEY ("projectId")
        REFERENCES public.project (id) ON DELETE CASCADE,
    CONSTRAINT "CHK_kb_generation_job_status"
        CHECK (status IN ('queued', 'running', 'done', 'failed'))
);
