//! Trip actuals against the internal table shapes, built as temporary tables. Runs only when
//! `TRIP_ACTUALS_TEST_DATABASE_URL` points at a local database.

use chrono::NaiveDate;
use gtfs_routes_service::services::trip_actuals::{
    create_missing_scheduled_rows, create_scheduled_rows, ist_duty_dates, list, record_cancel,
    record_end, record_rollback, record_start, TripActualsRequest,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

const GTFS: &str = "kolkata_bus";
// 2026-10-15 06:00 IST and 06:30 IST as epoch ms.
const START_0600: i64 = 1_792_024_200_000;
const END_0630: i64 = START_0600 + 30 * 60_000;

async fn local_pool() -> Option<PgPool> {
    let Ok(url) = std::env::var("TRIP_ACTUALS_TEST_DATABASE_URL") else {
        eprintln!("TRIP_ACTUALS_TEST_DATABASE_URL not set; skipping");
        return None;
    };
    assert!(
        url.contains("@127.0.0.1") || url.contains("@localhost"),
        "the trip actuals tests only run against a local database"
    );
    // One connection: temporary tables live in the session that created them.
    Some(
        PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap(),
    )
}

const FIXTURE: &[&str] = &[
    "CREATE TEMP TABLE waybills_internal (gtfs_id text, waybill_id text, waybill_no text, entity_id text, duty_date text, vehicle_no text, driver_token_no text, conductor_token_no text, schedule_trip_id text, is_flexi boolean, deleted boolean, status text)",
    "CREATE TEMP TABLE bus_schedule_trip_detail_internal (gtfs_id text, schedule_trip_id text, trip_number int, trip_type text, route_number_id text, start_time text, end_time text, status text, deleted boolean)",
    "CREATE TEMP TABLE bus_schedule_trip_flexi_internal (gtfs_id text, waybill_id text, trip_number int, trip_type text, route_number_id text, start_time text, end_time text, deleted boolean)",
    "CREATE TEMP TABLE bus_trip_actual_internal (gtfs_id text NOT NULL, waybill_id text NOT NULL, trip_number int NOT NULL, duty_date text NOT NULL, waybill_no text, entity_id text, route_id text, vehicle_no text, driver_token_no text, conductor_token_no text, scheduled_start bigint, scheduled_end bigint, actual_start bigint, actual_end bigint, status text NOT NULL DEFAULT 'scheduled', cancelled_at bigint, cancel_reason text, created_at timestamptz DEFAULT now(), updated_at timestamptz DEFAULT now(), PRIMARY KEY (gtfs_id, waybill_id, trip_number))",
    // W1 regular, depot 7. Trips: 1 at 06:00-06:30, 2 at 23:30-00:15 (overnight), 3 dead, 4 inactive, 5 malformed time.
    "INSERT INTO waybills_internal VALUES ('kolkata_bus','W1','WB-1','7','2026-10-15','WB1234','D1','C1','ST1',false,false), ('kolkata_bus','W2','WB-2','8','2026-10-15','WB9999','D2','C2',NULL,true,false)",
    "INSERT INTO bus_schedule_trip_detail_internal VALUES \
        ('kolkata_bus','ST1',1,'regular-trip','R1','06:00','06:30',NULL,false), \
        ('kolkata_bus','ST1',2,'regular-trip','R1','23:30','00:15','active',false), \
        ('kolkata_bus','ST1',3,'dead-trip','R1','07:00','07:10',NULL,false), \
        ('kolkata_bus','ST1',4,'regular-trip','R1','08:00','08:30','inactive',false), \
        ('kolkata_bus','ST1',5,'regular-trip','R1','soon','later',NULL,false)",
    "INSERT INTO bus_schedule_trip_flexi_internal VALUES ('kolkata_bus','W2',1,'regular-trip','R2','9:05','9:50',false)",
];

async fn fixture(pool: &PgPool) {
    for sql in FIXTURE {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
}

fn request(depot: Option<&str>, status: Option<&str>) -> TripActualsRequest {
    TripActualsRequest::new(
        GTFS,
        NaiveDate::from_ymd_opt(2026, 10, 15).unwrap(),
        depot.map(str::to_owned),
        None,
        status.map(str::to_owned),
        Some(5),
        None,
        None,
        None,
        None,
        None,
    )
    .unwrap()
}

fn sorted(sort: &str, order: &str, late_only: bool) -> TripActualsRequest {
    TripActualsRequest::new(
        GTFS,
        NaiveDate::from_ymd_opt(2026, 10, 15).unwrap(),
        None,
        None,
        None,
        Some(5),
        Some(late_only),
        Some(sort.to_owned()),
        Some(order.to_owned()),
        None,
        None,
    )
    .unwrap()
}

#[tokio::test]
async fn creating_scheduled_rows_builds_ist_times_and_skips_dead_and_inactive_trips() {
    let Some(pool) = local_pool().await else {
        return;
    };
    fixture(&pool).await;
    create_scheduled_rows(&pool, GTFS, "W1").await;
    create_scheduled_rows(&pool, GTFS, "W1").await; // repeating changes nothing
    create_scheduled_rows(&pool, GTFS, "W2").await;

    let page = list(&pool, &request(None, None)).await.unwrap();
    let numbers: Vec<_> = page
        .trips
        .iter()
        .map(|t| (t.waybill_no.clone().unwrap(), t.trip_number))
        .collect();
    assert_eq!(page.counts.planned, 4, "{numbers:?}");

    let t1 = page
        .trips
        .iter()
        .find(|t| t.trip_number == 1 && t.waybill_id == "W1")
        .unwrap();
    assert_eq!(t1.scheduled_start, Some(START_0600));
    assert_eq!(t1.scheduled_end, Some(END_0630));
    // Overnight: 00:15 is the next morning, so the end lands after the start.
    let t2 = page.trips.iter().find(|t| t.trip_number == 2).unwrap();
    assert_eq!(
        t2.scheduled_end.unwrap() - t2.scheduled_start.unwrap(),
        45 * 60_000
    );
    // A malformed time leaves the schedule empty without losing the trip.
    let t5 = page.trips.iter().find(|t| t.trip_number == 5).unwrap();
    assert_eq!((t5.scheduled_start, t5.scheduled_end), (None, None));
    // Flexi waybill, single-digit hour.
    assert!(page
        .trips
        .iter()
        .any(|t| t.waybill_id == "W2" && t.route_id.as_deref() == Some("R2")));
}

#[tokio::test]
async fn start_and_end_record_delays_and_a_second_start_keeps_the_first() {
    let Some(pool) = local_pool().await else {
        return;
    };
    fixture(&pool).await;
    record_start(&pool, GTFS, "W1", 1, START_0600 + 7 * 60_000).await;
    record_end(&pool, GTFS, "W1", 1, END_0630 + 10 * 60_000).await;
    // Restarting after a wrong end keeps the genuine first start and clears the end.
    record_start(&pool, GTFS, "W1", 1, START_0600 + 20 * 60_000).await;

    let page = list(&pool, &request(Some("7"), None)).await.unwrap();
    let t1 = page.trips.iter().find(|t| t.trip_number == 1).unwrap();
    assert_eq!(t1.status, "started");
    assert_eq!(t1.start_delay_sec, Some(7 * 60));
    assert_eq!(t1.actual_end, None);

    record_end(&pool, GTFS, "W1", 1, END_0630 + 10 * 60_000).await;
    let page = list(&pool, &request(Some("7"), Some("completed")))
        .await
        .unwrap();
    assert_eq!(page.trips[0].end_delay_sec, Some(10 * 60));
    assert_eq!(page.counts.started, 1);
    assert_eq!(page.counts.completed, 1);
    assert_eq!(
        page.counts.started_on_time, 0,
        "7 minutes is past the 5 minute limit"
    );
}

#[tokio::test]
async fn starting_an_earlier_trip_and_rollback_put_trips_back_to_scheduled() {
    let Some(pool) = local_pool().await else {
        return;
    };
    fixture(&pool).await;
    record_start(&pool, GTFS, "W1", 2, START_0600).await;
    record_start(&pool, GTFS, "W1", 1, START_0600).await; // trip 2's start was a wrong tap
    let page = list(&pool, &request(Some("7"), None)).await.unwrap();
    assert_eq!(
        page.trips
            .iter()
            .find(|t| t.trip_number == 2)
            .unwrap()
            .status,
        "scheduled"
    );

    record_rollback(&pool, GTFS, "W1", 1).await;
    let page = list(&pool, &request(Some("7"), None)).await.unwrap();
    let t1 = page.trips.iter().find(|t| t.trip_number == 1).unwrap();
    assert_eq!((t1.status.as_str(), t1.actual_start), ("scheduled", None));
}

#[tokio::test]
async fn cancel_wins_over_later_actions_and_overdue_counts_only_unstarted_trips() {
    let Some(pool) = local_pool().await else {
        return;
    };
    fixture(&pool).await;
    record_cancel(&pool, GTFS, "W1", 1, START_0600 - 60_000).await;
    record_start(&pool, GTFS, "W1", 1, START_0600).await;
    let page = list(&pool, &request(Some("7"), Some("cancelled")))
        .await
        .unwrap();
    assert_eq!(page.trips.len(), 1);
    assert_eq!(page.trips[0].actual_start, None);
    assert_eq!(page.counts.cancelled, 1);

    // Everything else on the old day is scheduled and long past its start.
    assert!(page.counts.not_started_overdue >= 1);
    let overdue = list(&pool, &request(Some("7"), Some("scheduled")))
        .await
        .unwrap();
    assert!(overdue.trips.iter().any(|t| t.overdue_start_sec.is_some()));
}

const MIN: i64 = 60_000;

// route, status, scheduled offset in minutes, start delay, end delay.
type SortRow = (&'static str, &'static str, i64, Option<i64>, Option<i64>);

// Routes A..F: a=2/3 min late, b=20/8, c=6 and still running, d=never left, e=cancelled, f=on time.
async fn insert_sort_rows(pool: &PgPool) {
    sqlx::query(
        "CREATE TEMP TABLE bus_trip_actual_internal (gtfs_id text NOT NULL, waybill_id text NOT NULL, trip_number int NOT NULL, duty_date text NOT NULL, waybill_no text, entity_id text, route_id text, vehicle_no text, driver_token_no text, conductor_token_no text, scheduled_start bigint, scheduled_end bigint, actual_start bigint, actual_end bigint, status text NOT NULL DEFAULT 'scheduled', cancelled_at bigint, cancel_reason text, created_at timestamptz DEFAULT now(), updated_at timestamptz DEFAULT now(), PRIMARY KEY (gtfs_id, waybill_id, trip_number))",
    )
    .execute(pool)
    .await
    .unwrap();
    let rows: [SortRow; 6] = [
        ("A", "completed", 0, Some(2), Some(3)),
        ("B", "completed", 10, Some(20), Some(8)),
        ("C", "started", 20, Some(6), None),
        ("D", "scheduled", 30, None, None),
        ("E", "cancelled", 40, None, None),
        ("F", "completed", 50, Some(0), Some(0)),
    ];
    for (route, status, offset, start_late, end_late) in rows {
        let (ss, se) = (
            START_0600 + offset * MIN,
            START_0600 + offset * MIN + 30 * MIN,
        );
        sqlx::query(
            "INSERT INTO bus_trip_actual_internal (gtfs_id, waybill_id, trip_number, duty_date, route_id, scheduled_start, scheduled_end, actual_start, actual_end, status) \
             VALUES ($1, $2, 1, '2026-10-15', $2, $3, $4, $5, $6, $7)",
        )
        .bind(GTFS)
        .bind(route)
        .bind(ss)
        .bind(se)
        .bind(start_late.map(|m| ss + m * MIN))
        .bind(end_late.map(|m| se + m * MIN))
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    }
}

fn routes(page: &gtfs_routes_service::services::trip_actuals::TripActualsPage) -> String {
    page.trips
        .iter()
        .filter_map(|t| t.route_id.clone())
        .collect()
}

#[tokio::test]
async fn sorting_ranks_by_delay_with_never_started_trips_worst_and_cancelled_last() {
    let Some(pool) = local_pool().await else {
        return;
    };
    insert_sort_rows(&pool).await;
    // D never left and is hours overdue, so it outranks B's 20 minutes.
    assert_eq!(
        routes(
            &list(&pool, &sorted("startDelay", "desc", false))
                .await
                .unwrap()
        ),
        "DBCAFE"
    );
    assert_eq!(
        routes(
            &list(&pool, &sorted("startDelay", "asc", false))
                .await
                .unwrap()
        ),
        "FACBDE"
    );
    assert_eq!(
        routes(
            &list(&pool, &sorted("endDelay", "desc", false))
                .await
                .unwrap()
        ),
        "BAFCDE"
    );
    assert_eq!(
        routes(&list(&pool, &sorted("route", "desc", false)).await.unwrap()),
        "FEDCBA"
    );
    assert_eq!(
        routes(
            &list(&pool, &sorted("scheduledStart", "asc", false))
                .await
                .unwrap()
        ),
        "ABCDEF"
    );
}

#[tokio::test]
async fn late_only_keeps_late_trips_and_the_total_follows_it() {
    let Some(pool) = local_pool().await else {
        return;
    };
    insert_sort_rows(&pool).await;
    let page = list(&pool, &sorted("startDelay", "desc", true))
        .await
        .unwrap();
    // B and C started past 5 minutes, D never left; A and F are within it, E is cancelled.
    assert_eq!(routes(&page), "DBC");
    assert_eq!(page.counts.total_filtered, 3);
    assert_eq!(
        page.counts.planned, 6,
        "the summary ignores the late filter"
    );
}

#[tokio::test]
async fn an_unknown_sort_or_order_is_a_bad_request() {
    for (sort, order) in [("delay; DROP TABLE x", "asc"), ("route", "sideways")] {
        let r = TripActualsRequest::new(
            GTFS,
            NaiveDate::from_ymd_opt(2026, 10, 15).unwrap(),
            None,
            None,
            None,
            None,
            None,
            Some(sort.to_owned()),
            Some(order.to_owned()),
            None,
            None,
        );
        assert!(r.is_err(), "{sort} {order}");
    }
}

#[tokio::test]
async fn a_tap_on_a_trip_missing_from_the_schedule_keeps_the_actual() {
    let Some(pool) = local_pool().await else {
        return;
    };
    fixture(&pool).await;
    // W3 points at a schedule trip that is gone, so no schedule rows can be built for it.
    sqlx::query("INSERT INTO waybills_internal VALUES ('kolkata_bus','W3','WB-3','7','2026-10-15','WB3333','D3','C3','GONE',false,false)")
        .execute(&pool)
        .await
        .unwrap();
    record_start(&pool, GTFS, "W3", 1, START_0600).await;
    record_end(&pool, GTFS, "W3", 1, END_0630).await;
    record_cancel(&pool, GTFS, "W3", 2, START_0600).await;
    // An unknown waybill has nothing to attach to: no row and no panic.
    record_start(&pool, GTFS, "NOPE", 1, START_0600).await;

    let page = list(&pool, &request(Some("7"), None)).await.unwrap();
    assert_eq!(page.trips.len(), 2, "{:?}", page.trips);
    let t1 = page.trips.iter().find(|t| t.trip_number == 1).unwrap();
    assert_eq!(t1.status, "completed");
    assert_eq!(
        (t1.actual_start, t1.actual_end),
        (Some(START_0600), Some(END_0630))
    );
    assert_eq!((t1.scheduled_start, t1.start_delay_sec), (None, None));
    let t2 = page.trips.iter().find(|t| t.trip_number == 2).unwrap();
    assert_eq!(t2.status, "cancelled");
    // A bare row has no schedule to be late against.
    let late = list(&pool, &sorted("startDelay", "desc", true))
        .await
        .unwrap();
    assert!(late.trips.is_empty(), "{:?}", late.trips);
}

#[tokio::test]
async fn the_catch_up_fills_online_waybills_that_have_no_rows() {
    let Some(pool) = local_pool().await else {
        return;
    };
    fixture(&pool).await;
    sqlx::query("UPDATE waybills_internal SET status = CASE waybill_id WHEN 'W1' THEN 'online' ELSE 'upcoming' END")
        .execute(&pool)
        .await
        .unwrap();
    // Online but on an older duty date than the catch-up covers.
    sqlx::query("INSERT INTO waybills_internal VALUES ('kolkata_bus','W9','WB-9','7','2026-10-01','WB9','D9','C9','ST1',false,false,'online')")
        .execute(&pool)
        .await
        .unwrap();

    let dates = vec!["2026-10-15".to_string()];
    assert_eq!(
        create_missing_scheduled_rows(&pool, &dates).await.unwrap(),
        1
    );
    let page = list(&pool, &request(None, None)).await.unwrap();
    assert_eq!(page.counts.planned, 3, "trips 1, 2 and 5 of W1 only");
    assert!(page.trips.iter().all(|t| t.waybill_id == "W1"));
    assert_eq!(
        create_missing_scheduled_rows(&pool, &dates).await.unwrap(),
        0,
        "nothing is left to fill"
    );
}

#[test]
fn catch_up_dates_are_today_and_yesterday_in_ist() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-10-15T20:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert_eq!(ist_duty_dates(now), vec!["2026-10-16", "2026-10-15"]);
}
