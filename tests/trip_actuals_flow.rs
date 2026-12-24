//! Real trip start/end/cancel against the real internal table definitions (relations/internal),
//! checking the actuals survive the next day's run. Runs only when
//! `TRIP_ACTUALS_FLOW_DATABASE_URL` points at a local database holding those tables.

use gtfs_routes_service::services::db_vehicle_reader_internal::{
    DBVehicleReaderInternal, VehicleDataReaderInternal,
};
use gtfs_routes_service::services::fleet_operator::{
    DBFleetOperatorService, FleetOperatorService, TripAction, WaybillAnchor,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

const GTFS: &str = "kolkata_bus";
const DAY1_0600: i64 = 1_792_024_200_000; // 2026-10-15 06:00 IST

async fn local_pool() -> Option<PgPool> {
    let Ok(url) = std::env::var("TRIP_ACTUALS_FLOW_DATABASE_URL") else {
        eprintln!("TRIP_ACTUALS_FLOW_DATABASE_URL not set; skipping");
        return None;
    };
    assert!(
        url.contains("@127.0.0.1") || url.contains("@localhost"),
        "the trip actuals flow test only runs against a local database"
    );
    Some(
        PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap(),
    )
}

async fn exec(pool: &PgPool, sql: &str) {
    sqlx::query(sql).execute(pool).await.unwrap();
}

async fn reset(pool: &PgPool) {
    for t in [
        "bus_trip_actual_internal",
        "bus_schedule_trip_detail_internal",
        "waybills_internal",
    ] {
        exec(pool, &format!("DELETE FROM {t}")).await;
    }
    // One schedule trip run on two days: two waybills share the same trip rows.
    for (id, no, date, driver) in [
        ("WB-DAY1", "NO-DAY1", "2026-10-15", "DRV1"),
        ("WB-DAY2", "NO-DAY2", "2026-10-16", "DRV2"),
    ] {
        exec(
            pool,
            &format!(
                "INSERT INTO waybills_internal (waybill_id, waybill_no, gtfs_id, duty_date, vehicle_no, \
                 driver_token_no, conductor_token_no, schedule_trip_id, schedule_id, is_flexi, status, \
                 no_of_device, entity_id) \
                 VALUES ('{id}', '{no}', '{GTFS}', '{date}', 'WB1234', '{driver}', 'C1', 'ST-E2E', 'SCH', \
                 false, 'online', 1, '7')"
            ),
        )
        .await;
    }
    exec(
        pool,
        &format!(
            "INSERT INTO bus_schedule_trip_detail_internal (schedule_trip_detail_id, gtfs_id, schedule_trip_id, \
             route_number_id, trip_number, trip_order, trip_type, start_time, end_time, distance, deleted) \
             VALUES ('d1', '{GTFS}', 'ST-E2E', 'R1', 1, 1, 'regular-trip', '06:00', '06:30', 10, false), \
                    ('d2', '{GTFS}', 'ST-E2E', 'R1', 2, 2, 'regular-trip', '07:00', '07:30', 10, false)"
        ),
    )
    .await;
}

async fn actual(pool: &PgPool, waybill: &str, trip: i32) -> (String, Option<i64>, Option<i64>) {
    sqlx::query_as(
        "SELECT status, actual_start, actual_end FROM bus_trip_actual_internal \
         WHERE gtfs_id = $1 AND waybill_id = $2 AND trip_number = $3",
    )
    .bind(GTFS)
    .bind(waybill)
    .bind(trip)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn actuals_survive_the_next_days_run_and_cancel_is_recorded() {
    let Some(pool) = local_pool().await else {
        return;
    };
    reset(&pool).await;
    let ops = DBFleetOperatorService::new(pool.clone());
    let reader = DBVehicleReaderInternal::new(pool.clone());
    let anchor = |t: &str| WaybillAnchor::DriverToken(t.to_string());

    // Day 1: trip 1 starts seven minutes late and ends on time.
    ops.trip_action(
        GTFS,
        anchor("DRV1"),
        TripAction::Start,
        1,
        Some(DAY1_0600 + 7 * 60_000),
    )
    .await
    .unwrap();
    ops.trip_action(
        GTFS,
        anchor("DRV1"),
        TripAction::End,
        1,
        Some(DAY1_0600 + 30 * 60_000),
    )
    .await
    .unwrap();
    let day1 = actual(&pool, "WB-DAY1", 1).await;
    assert_eq!(
        day1,
        (
            "completed".into(),
            Some(DAY1_0600 + 7 * 60_000),
            Some(DAY1_0600 + 30 * 60_000)
        )
    );
    // The whole waybill was seeded, so trip 2 is already visible as scheduled.
    assert_eq!(actual(&pool, "WB-DAY1", 2).await.0, "scheduled");

    // Day 2 runs the same schedule trip and overwrites the shared schedule row.
    let day2_ts = DAY1_0600 + 86_400_000 + 60_000;
    ops.trip_action(GTFS, anchor("DRV2"), TripAction::Start, 1, Some(day2_ts))
        .await
        .unwrap();
    let shared: (Option<i64>,) = sqlx::query_as(
        "SELECT trip_start_time FROM bus_schedule_trip_detail_internal WHERE schedule_trip_id = 'ST-E2E' AND trip_number = 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        shared.0,
        Some(day2_ts),
        "the schedule row now holds day 2 only"
    );
    assert_eq!(
        actual(&pool, "WB-DAY1", 1).await,
        day1,
        "day 1's record is untouched"
    );
    assert_eq!(actual(&pool, "WB-DAY2", 1).await.1, Some(day2_ts));

    // An operator cancel of trip 2 on day 2 is recorded with a time.
    assert!(reader.cancel_trip(GTFS, "NO-DAY2", 2).await.unwrap());
    assert_eq!(actual(&pool, "WB-DAY2", 2).await.0, "cancelled");
    let cancelled_at: (Option<i64>,) = sqlx::query_as(
        "SELECT cancelled_at FROM bus_trip_actual_internal WHERE waybill_id = 'WB-DAY2' AND trip_number = 2",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(cancelled_at.0.is_some());

    // A writer that set both waybills online without creating rows: the catch-up fills them.
    exec(&pool, "DELETE FROM bus_trip_actual_internal").await;
    let dates = vec!["2026-10-15".to_string(), "2026-10-16".to_string()];
    assert_eq!(
        reader
            .create_missing_trip_actual_rows(&dates)
            .await
            .unwrap(),
        2
    );
    assert_eq!(actual(&pool, "WB-DAY1", 2).await.0, "scheduled");
    assert_eq!(actual(&pool, "WB-DAY2", 1).await.0, "scheduled");
    assert_eq!(
        reader
            .create_missing_trip_actual_rows(&dates)
            .await
            .unwrap(),
        0
    );
}
