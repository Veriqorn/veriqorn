-- The imports that work at the moment. An import that starts a run adds a row
-- and deletes it when it ends the run. The row of a server that was stopped in
-- the middle stays and grows old. Another start, or another server, then marks
-- the run as failed, so it does not stay "running" forever.

CREATE TABLE public.running_import (
    "runId" integer CONSTRAINT "PK_running_import" PRIMARY KEY
        CONSTRAINT "FK_running_import_run" REFERENCES public.test_run (id) ON DELETE CASCADE,
    "seenAt" timestamp NOT NULL
);

-- Before an object is deleted, the server looks for other rows that name it.
CREATE INDEX "IDX_test_attachment_objectKey"
    ON public.test_attachment ("objectKey") WHERE "objectKey" IS NOT NULL;
