-- Deleting a run removes its results, steps and attachments.
--
-- Bun created these keys without a delete rule, so deleting a project that had
-- runs failed. Only the seven links listed here change. Any other key of the
-- installation keeps its rule. A link that is not as Bun made it stops the
-- migration, because then nobody knows what a delete should do.

DO $keys$
DECLARE
    link record;
    key record;
    total integer;
    names text;
BEGIN
    FOR link IN
        SELECT list.child, list.child_column, list.parent,
            child.attrelid, child.attnum, parent.attrelid AS parent_id, parent.attnum AS parent_attnum
        FROM (VALUES
            ('test_result', 'testRunId', 'test_run'),
            ('test_step', 'testResultId', 'test_result'),
            ('test_step', 'parentStepId', 'test_step'),
            ('test_attachment', 'testResultId', 'test_result'),
            ('test_attachment', 'stepId', 'test_step'),
            ('test_step_attachment', 'stepId', 'test_step'),
            ('test_artifact', 'testResultId', 'test_result')
        ) AS list (child, child_column, parent)
        JOIN pg_attribute AS child
            ON child.attrelid = ('public.' || list.child)::regclass AND child.attname = list.child_column
        JOIN pg_attribute AS parent
            ON parent.attrelid = ('public.' || list.parent)::regclass AND parent.attname = 'id'
    LOOP
        SELECT count(*), string_agg(quote_ident(con.conname), ', ' ORDER BY con.conname)
            INTO total, names
        FROM pg_constraint AS con
        WHERE con.contype = 'f' AND con.conrelid = link.attrelid AND link.attnum = ANY (con.conkey);

        IF total <> 1 THEN
            RAISE EXCEPTION 'The column %.% must have exactly one foreign key, found: %',
                link.child, link.child_column, COALESCE(names, 'none')
                USING HINT = 'Drop the keys that Veriqorn did not create, or restore the missing one.';
        END IF;

        SELECT con.* INTO STRICT key
        FROM pg_constraint AS con
        WHERE con.contype = 'f' AND con.conrelid = link.attrelid AND link.attnum = ANY (con.conkey);
        IF key.conkey <> ARRAY[link.attnum] OR key.confrelid <> link.parent_id
            OR key.confkey <> ARRAY[link.parent_attnum] OR key.confdeltype NOT IN ('a', 'c')
            OR key.confupdtype <> 'a' OR key.confmatchtype <> 's' OR key.condeferrable
            OR NOT key.convalidated
        THEN
            RAISE EXCEPTION 'The foreign key % of % is not the one that Veriqorn created: %',
                quote_ident(key.conname), link.child, pg_get_constraintdef(key.oid)
                USING HINT = 'Restore the original key.';
        END IF;

        IF key.confdeltype = 'a' THEN
            EXECUTE format('ALTER TABLE public.%I DROP CONSTRAINT %I', link.child, key.conname);
            EXECUTE format(
                'ALTER TABLE public.%I ADD CONSTRAINT %I FOREIGN KEY (%I) REFERENCES public.%I (id) ON DELETE CASCADE',
                link.child, key.conname, link.child_column, link.parent);
        END IF;
    END LOOP;
END
$keys$;

-- A step and an attachment have two parents: a result and a step. When these
-- belong to different results, the cascade of one run or project would delete
-- data of another. Such rows stop the migration, and the keys below keep new
-- ones out, whoever writes them.

DO $rows$
DECLARE
    stray record;
BEGIN
    FOR stray IN
        SELECT found.name, count(*) AS total, min(found.id::text) AS example,
            count(*) FILTER (WHERE COALESCE(own_run."projectId", 'default')
                IS DISTINCT FROM COALESCE(step_run."projectId", 'default')) AS between_projects
        FROM (
            SELECT 'test_step' AS name, id, "testResultId", "parentStepId" AS step_id FROM public.test_step
            UNION ALL
            SELECT 'test_attachment', id, "testResultId", "stepId" FROM public.test_attachment
        ) AS found
        JOIN public.test_step AS step ON step.id = found.step_id
        LEFT JOIN public.test_result AS own_result ON own_result.id = found."testResultId"
        LEFT JOIN public.test_run AS own_run ON own_run.id = own_result."testRunId"
        LEFT JOIN public.test_result AS step_result ON step_result.id = step."testResultId"
        LEFT JOIN public.test_run AS step_run ON step_run.id = step_result."testRunId"
        WHERE found."testResultId" IS NOT NULL AND found."testResultId" IS DISTINCT FROM step."testResultId"
        GROUP BY found.name
        ORDER BY found.name
    LOOP
        RAISE EXCEPTION 'The table % has % rows that belong to one test result and to a step of another, % of them in different projects, for example %',
            stray.name, stray.total, stray.between_projects, stray.example
            USING HINT = 'Decide which result owns these rows and clear the other link.';
    END LOOP;
END
$rows$;

ALTER TABLE public.test_step
    ADD CONSTRAINT "UQ_test_step_id_testResultId" UNIQUE (id, "testResultId");
ALTER TABLE public.test_step
    ADD CONSTRAINT "FK_test_step_parent_same_result" FOREIGN KEY ("parentStepId", "testResultId")
        REFERENCES public.test_step (id, "testResultId") ON DELETE CASCADE;
ALTER TABLE public.test_attachment
    ADD CONSTRAINT "FK_test_attachment_step_same_result" FOREIGN KEY ("stepId", "testResultId")
        REFERENCES public.test_step (id, "testResultId") ON DELETE CASCADE;

-- They keep the cascade, and reading the steps of a result, from scanning whole
-- tables.
CREATE INDEX IF NOT EXISTS "IDX_test_step_testResultId" ON public.test_step ("testResultId");
CREATE INDEX IF NOT EXISTS "IDX_test_step_parentStepId" ON public.test_step ("parentStepId");
CREATE INDEX IF NOT EXISTS "IDX_test_attachment_testResultId"
    ON public.test_attachment ("testResultId");
CREATE INDEX IF NOT EXISTS "IDX_test_attachment_stepId" ON public.test_attachment ("stepId");
CREATE INDEX IF NOT EXISTS "IDX_test_step_attachment_stepId" ON public.test_step_attachment ("stepId");
CREATE INDEX IF NOT EXISTS "IDX_test_artifact_testResultId" ON public.test_artifact ("testResultId");
