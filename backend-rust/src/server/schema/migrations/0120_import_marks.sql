-- Now every import has a row, also one that writes into a run that is there. So
-- a run can have several, and each import looks after its own.
--
-- The row of an import that has stopped in the middle of such a run stays: its
-- "statusBefore" is the status that the run had before it became failed. The row
-- goes away when an import with the same tests has been done, or when somebody
-- completes the run.

ALTER TABLE public.running_import
    DROP CONSTRAINT "PK_running_import",
    ADD COLUMN "importId" uuid NOT NULL DEFAULT gen_random_uuid()
        CONSTRAINT "PK_running_import" PRIMARY KEY,
    ADD COLUMN kind text NOT NULL DEFAULT 'new'
        CONSTRAINT "CHK_running_import_kind" CHECK (kind IN ('new', 'add', 'replace')),
    -- A checksum of what the tests are, not of their results.
    ADD COLUMN tests text NOT NULL DEFAULT '',
    -- Another import with the same tests was done after this one has started.
    ADD COLUMN repeated boolean NOT NULL DEFAULT false,
    ADD COLUMN "statusBefore" text;

CREATE INDEX "IDX_running_import_run" ON public.running_import ("runId");

-- The results that an import has written into a run that is there.
CREATE TABLE public.running_import_result (
    "importId" uuid NOT NULL CONSTRAINT "FK_running_import_result_import"
        REFERENCES public.running_import ("importId") ON DELETE CASCADE,
    "resultId" uuid NOT NULL,
    CONSTRAINT "PK_running_import_result" PRIMARY KEY ("importId", "resultId")
);
