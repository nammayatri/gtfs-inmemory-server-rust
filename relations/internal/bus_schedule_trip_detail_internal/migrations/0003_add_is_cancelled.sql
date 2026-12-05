ALTER TABLE public.bus_schedule_trip_detail_internal ADD COLUMN IF NOT EXISTS is_cancelled boolean DEFAULT false NOT NULL;
