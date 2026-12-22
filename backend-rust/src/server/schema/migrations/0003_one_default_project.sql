-- At most one project is marked as default.
--
-- Two projects created at the same time could both get the mark. The migration
-- does not choose between them.

DO $guard$
DECLARE
    marked text;
BEGIN
    SELECT string_agg(id, ', ' ORDER BY id) INTO marked FROM public.project WHERE "isDefault";
    IF (SELECT count(*) FROM public.project WHERE "isDefault") > 1 THEN
        RAISE EXCEPTION 'Several projects are marked as default: %', marked
            USING HINT = 'Leave "isDefault" set on one of them.';
    END IF;
END
$guard$;

CREATE UNIQUE INDEX "UQ_project_isDefault" ON public.project ("isDefault") WHERE "isDefault";

-- The Bun backend marks the new default project first and clears the old one
-- after that. The index alone would refuse this, and Bun would not start.
CREATE FUNCTION public.veriqorn_clear_other_default_projects() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog
AS $function$
BEGIN
    UPDATE public.project SET "isDefault" = false, "updatedAt" = now()
        WHERE "isDefault" AND id <> NEW.id;
    RETURN NEW;
END;
$function$;

CREATE TRIGGER veriqorn_one_default_project
    BEFORE INSERT OR UPDATE OF "isDefault" ON public.project
    FOR EACH ROW WHEN (NEW."isDefault")
    EXECUTE FUNCTION public.veriqorn_clear_other_default_projects();
