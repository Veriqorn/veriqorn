-- A rerun job is also the outbox entry of its CI or agent request.
-- NULL: nothing to send. 'pending': not sent yet. 'sending': a process is
-- sending it; after a crash the outcome is unknown, so it is never sent again.
ALTER TABLE public.test_rerun_job ADD COLUMN "dispatchState" varchar(16);
ALTER TABLE public.test_rerun_job ADD COLUMN "dispatchClaimedAt" timestamp;
CREATE INDEX "IDX_test_rerun_job_dispatch" ON public.test_rerun_job ("dispatchState")
    WHERE "dispatchState" IS NOT NULL;
