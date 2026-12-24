-- Serves the trip actuals catch-up, which lists online waybills of one or two duty dates. Covers only
-- online rows, so it stays tiny. On a live database run it as CREATE INDEX CONCURRENTLY.
CREATE INDEX IF NOT EXISTS idx_waybills_online_duty_date ON public.waybills_internal USING btree (duty_date) WHERE (((status)::text = 'online'::text) AND (deleted = false));
