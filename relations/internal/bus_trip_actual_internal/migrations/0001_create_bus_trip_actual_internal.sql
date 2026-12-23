-- One row per trip of a waybill, kept after the run. The trip_start_time / trip_end_time on
-- bus_schedule_trip_detail_internal are shared by every day's run of a schedule trip, so the next
-- run overwrites them; this table is the per-day record that survives that.
--
-- scheduled_* and actual_* are epoch milliseconds, the same unit as trip_start_time. The scheduled
-- times are the schedule's HH:MM on duty_date in IST. status is one of scheduled, started,
-- completed, cancelled. A trip that never started stays scheduled; "missed" is derived by readers.
CREATE TABLE IF NOT EXISTS public.bus_trip_actual_internal (
    gtfs_id            character varying(100) NOT NULL,
    waybill_id         text NOT NULL,
    trip_number        integer NOT NULL,
    duty_date          character varying(20) NOT NULL,
    waybill_no         character varying(100),
    entity_id          text,
    route_id           text,
    vehicle_no         character varying(20),
    driver_token_no    character varying(100),
    conductor_token_no character varying(100),
    scheduled_start    bigint,
    scheduled_end      bigint,
    actual_start       bigint,
    actual_end         bigint,
    status             character varying(20) DEFAULT 'scheduled' NOT NULL,
    cancelled_at       bigint,
    cancel_reason      text,
    created_at         timestamp(6) with time zone DEFAULT now(),
    updated_at         timestamp(6) with time zone DEFAULT now(),
    CONSTRAINT bus_trip_actual_internal_pkey PRIMARY KEY (gtfs_id, waybill_id, trip_number)
);

CREATE INDEX IF NOT EXISTS idx_bus_trip_actual_gtfs_date_entity
    ON public.bus_trip_actual_internal (gtfs_id, duty_date, entity_id);
