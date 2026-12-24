-- CONCURRENTLY builds without an ACCESS EXCLUSIVE write lock; must NOT run inside a transaction.
-- Serves the trip actuals catch-up, which lists online waybills of one or two duty dates.
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_waybills_online_duty_date ON public.waybills_internal USING btree (duty_date) WHERE (((status)::text = 'online'::text) AND (deleted = false));
