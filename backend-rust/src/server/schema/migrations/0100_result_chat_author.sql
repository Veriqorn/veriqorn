-- Who asked, so that a member can delete their own messages. Messages that Bun
-- wrote have no author here; maintainers delete them. Bun ignores the column.
ALTER TABLE public.ai_analysis_chat_message ADD COLUMN IF NOT EXISTS "userId" integer;

-- The questions about a result go with its run, whoever deletes the run. A
-- foreign key would refuse the rows that lost their run before.
CREATE FUNCTION public.veriqorn_delete_chat_of_removed_runs() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog
AS $function$
BEGIN
    DELETE FROM public.ai_analysis_chat_message
        WHERE "testRunId" IN (SELECT id FROM removed);
    RETURN NULL;
END;
$function$;

CREATE TRIGGER veriqorn_run_chat_cleanup
    AFTER DELETE ON public.test_run
    REFERENCING OLD TABLE AS removed
    FOR EACH STATEMENT
    EXECUTE FUNCTION public.veriqorn_delete_chat_of_removed_runs();
