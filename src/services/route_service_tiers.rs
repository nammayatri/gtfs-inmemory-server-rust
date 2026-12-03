use arc_swap::ArcSwap;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

use crate::models::{clean_identifier, NandiRoutesRes, ServiceTierType};
use crate::services::db_vehicle_reader::VehicleDataReader;
use crate::services::db_vehicle_reader_internal::VehicleDataReaderInternal;
use crate::services::gtfs_service::GTFSService;
use crate::services::operator::{is_external_only_gtfs_id, supported_operator_gtfs_ids};
use crate::tools::error::{AppError, AppResult};

const REFRESH_INTERVAL: Duration = Duration::from_secs(3600);
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(300);
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
const EXTERNAL_GTFS_ID: &str = "chennai_bus";
const ROUTE_SERVICE_TIERS_CSV: &str = "./assets/route_service_tiers.csv";

pub(crate) const EXTERNAL_ROUTE_SERVICE_TYPES_QUERY: &str = r#"
    WITH w AS MATERIALIZED (
        SELECT waybill_id, schedule_trip_id, is_flexi, service_type
        FROM waybills
        WHERE deleted = false
          AND duty_date >= $1
          AND COALESCE(service_type, '') <> ''
    ),
    fixed AS (
        SELECT schedule_trip_id, service_type, count(*) AS n
        FROM w
        WHERE NOT is_flexi
        GROUP BY 1, 2
    ),
    flexi AS (
        SELECT DISTINCT waybill_id, service_type FROM w WHERE is_flexi
    ),
    fixed_pairs AS (
        SELECT DISTINCT bstd.route_number_id, f.schedule_trip_id, f.service_type, f.n
        FROM fixed f
        JOIN bus_schedule_trip_detail bstd
            ON bstd.schedule_trip_id = f.schedule_trip_id
            AND bstd.trip_type <> 'dead-trip'
    ),
    flexi_pairs AS (
        SELECT DISTINCT bstf.route_number_id, f.waybill_id, f.service_type
        FROM flexi f
        JOIN bus_schedule_trip_flexi bstf
            ON bstf.waybill_id = f.waybill_id
            AND bstf.trip_type <> 'dead-trip'
    )
    SELECT route_id, service_type, sum(n)::bigint AS waybill_count
    FROM (
        SELECT route_number_id::text AS route_id, service_type, n FROM fixed_pairs
        UNION ALL
        SELECT route_number_id::text, service_type, 1 FROM flexi_pairs
    ) x
    WHERE route_id IS NOT NULL
    GROUP BY 1, 2
"#;

pub(crate) const INTERNAL_ROUTE_SERVICE_TYPES_QUERY: &str = r#"
    WITH w AS MATERIALIZED (
        SELECT waybill_id, schedule_trip_id, is_flexi, service_type
        FROM waybills_internal
        WHERE gtfs_id = $2
          AND deleted = false
          AND duty_date >= $1
          AND COALESCE(service_type, '') <> ''
    ),
    fixed AS (
        SELECT schedule_trip_id, service_type, count(*) AS n
        FROM w
        WHERE NOT is_flexi
        GROUP BY 1, 2
    ),
    flexi AS (
        SELECT DISTINCT waybill_id, service_type FROM w WHERE is_flexi
    ),
    fixed_pairs AS (
        SELECT DISTINCT bstd.route_number_id, f.schedule_trip_id, f.service_type, f.n
        FROM fixed f
        JOIN bus_schedule_trip_detail_internal bstd
            ON bstd.schedule_trip_id = f.schedule_trip_id
            AND bstd.gtfs_id = $2
            AND bstd.trip_type <> 'dead-trip'
            AND bstd.deleted = false
    ),
    flexi_pairs AS (
        SELECT DISTINCT bstf.route_number_id, f.waybill_id, f.service_type
        FROM flexi f
        JOIN bus_schedule_trip_flexi_internal bstf
            ON bstf.waybill_id = f.waybill_id
            AND bstf.gtfs_id = $2
            AND bstf.trip_type <> 'dead-trip'
            AND bstf.deleted = false
    )
    SELECT route_id, service_type, sum(n)::bigint AS waybill_count
    FROM (
        SELECT route_number_id::text AS route_id, service_type, n FROM fixed_pairs
        UNION ALL
        SELECT route_number_id::text, service_type, 1 FROM flexi_pairs
    ) x
    WHERE route_id IS NOT NULL
    GROUP BY 1, 2
"#;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RouteServiceTypeRow {
    pub route_id: String,
    pub service_type: String,
    pub waybill_count: i64,
}

#[derive(Debug, serde::Deserialize)]
struct RouteServiceTiersCsvRow {
    gtfs_id: String,
    route_id: String,
    service_tiers: String,
}

type TiersByRoute = HashMap<String, Vec<ServiceTierType>>;
pub type CsvTiersByGtfs = HashMap<String, HashMap<String, Vec<String>>>;

#[derive(Default)]
pub struct RouteServiceTiers {
    by_gtfs: ArcSwap<HashMap<String, TiersByRoute>>,
}

impl RouteServiceTiers {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&self, gtfs_id: &str, route: &mut NandiRoutesRes) {
        let by_gtfs = self.by_gtfs.load();
        let waybill_tiers = by_gtfs
            .get(clean_identifier(gtfs_id).as_str())
            .and_then(|routes| routes.get(&route.id))
            .map(Vec::as_slice)
            .unwrap_or_default();
        route.applicable_service_types =
            merge_tiers(route.service_tier_type.as_ref(), waybill_tiers);
    }

    pub fn apply_all(&self, gtfs_id: &str, routes: &mut [NandiRoutesRes]) {
        for route in routes {
            self.apply(gtfs_id, route);
        }
    }

    pub fn spawn_refresh(
        self: Arc<Self>,
        external: Arc<dyn VehicleDataReader>,
        internal: Arc<dyn VehicleDataReaderInternal>,
        gtfs_service: Arc<GTFSService>,
        window_days: i64,
    ) {
        tokio::spawn(async move {
            loop {
                let ok = self
                    .refresh(
                        external.as_ref(),
                        internal.as_ref(),
                        &gtfs_service,
                        window_days,
                    )
                    .await;
                tokio::time::sleep(if ok {
                    REFRESH_INTERVAL
                } else {
                    RETRY_AFTER_FAILURE
                })
                .await;
            }
        });
    }

    async fn refresh(
        &self,
        external: &dyn VehicleDataReader,
        internal: &dyn VehicleDataReaderInternal,
        gtfs_service: &GTFSService,
        window_days: i64,
    ) -> bool {
        let started = Instant::now();
        let cutoff = (chrono::Utc::now() + chrono::Duration::minutes(330)
            - chrono::Duration::days(window_days))
        .format("%Y-%m-%d")
        .to_string();

        let mut rows_by_gtfs: HashMap<String, Vec<RouteServiceTypeRow>> = HashMap::new();
        let mut failed: HashSet<String> = HashSet::new();

        match with_timeout("external", external.get_route_service_types(&cutoff)).await {
            Ok(rows) => rows_by_gtfs
                .entry(EXTERNAL_GTFS_ID.to_string())
                .or_default()
                .extend(rows),
            Err(e) => {
                error!("route service tiers: external load failed: {}", e);
                failed.insert(EXTERNAL_GTFS_ID.to_string());
            }
        }

        for gtfs_id in supported_operator_gtfs_ids() {
            if is_external_only_gtfs_id(gtfs_id) {
                continue;
            }
            match with_timeout(gtfs_id, internal.get_route_service_types(gtfs_id, &cutoff)).await {
                Ok(rows) => rows_by_gtfs
                    .entry(gtfs_id.clone())
                    .or_default()
                    .extend(rows),
                Err(e) => {
                    error!("route service tiers: {} load failed: {}", gtfs_id, e);
                    failed.insert(gtfs_id.clone());
                }
            }
        }

        let previous = self.by_gtfs.load_full();
        let mut next: HashMap<String, TiersByRoute> = HashMap::new();
        for (gtfs_id, rows) in rows_by_gtfs {
            if failed.contains(&gtfs_id) {
                continue;
            }
            let tiers = build_tiers(&gtfs_id, rows);
            let known: HashSet<String> = gtfs_service
                .get_routes(&gtfs_id)
                .await
                .map(|routes| routes.into_iter().map(|r| r.id).collect())
                .unwrap_or_default();
            let matched = tiers.keys().filter(|r| known.contains(*r)).count();
            info!(
                "route service tiers {}: {} routes ({} matched GTFS, {} unmatched)",
                gtfs_id,
                tiers.len(),
                matched,
                tiers.len() - matched
            );
            next.insert(gtfs_id, tiers);
        }
        for gtfs_id in &failed {
            if let Some(prior) = previous.get(gtfs_id) {
                next.insert(gtfs_id.clone(), prior.clone());
            }
        }
        add_csv_tiers(&mut next, read_route_service_tiers_csv().await);
        self.by_gtfs.store(Arc::new(next));
        info!(
            "route service tiers refreshed in {:?}, {} feeds failed",
            started.elapsed(),
            failed.len()
        );
        failed.is_empty()
    }
}

async fn with_timeout<F>(key: &str, load: F) -> AppResult<Vec<RouteServiceTypeRow>>
where
    F: Future<Output = AppResult<Vec<RouteServiceTypeRow>>>,
{
    tokio::time::timeout(LOAD_TIMEOUT, load)
        .await
        .unwrap_or_else(|_| {
            Err(AppError::Internal(format!(
                "route service tiers {} load timed out after {:?}",
                key, LOAD_TIMEOUT
            )))
        })
}

pub fn build_tiers(gtfs_id: &str, mut rows: Vec<RouteServiceTypeRow>) -> TiersByRoute {
    rows.sort_by(|a, b| {
        b.waybill_count
            .cmp(&a.waybill_count)
            .then_with(|| a.service_type.cmp(&b.service_type))
    });
    let mut unknown: HashSet<String> = HashSet::new();
    let mut tiers: TiersByRoute = HashMap::new();
    for row in rows {
        match parse_service_tier(&row.service_type) {
            Some(tier) => {
                let route_tiers = tiers.entry(row.route_id).or_default();
                if !route_tiers.contains(&tier) {
                    route_tiers.push(tier);
                }
            }
            None => {
                if unknown.insert(row.service_type.clone()) {
                    warn!(
                        "route service tiers {}: unknown service_type '{}', skipped",
                        gtfs_id, row.service_type
                    );
                }
            }
        }
    }
    tiers
}

pub fn parse_service_tier(raw: &str) -> Option<ServiceTierType> {
    serde_json::from_value::<ServiceTierType>(serde_json::Value::String(raw.to_string())).ok()
}

pub async fn read_route_service_tiers_csv() -> CsvTiersByGtfs {
    let contents = match tokio::fs::read_to_string(ROUTE_SERVICE_TIERS_CSV).await {
        Ok(contents) => contents,
        Err(e) => {
            warn!(
                "{} not readable ({}), proceeding without route service tiers",
                ROUTE_SERVICE_TIERS_CSV, e
            );
            return HashMap::new();
        }
    };
    let mut by_gtfs: CsvTiersByGtfs = HashMap::new();
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(true)
        .from_reader(contents.as_bytes());
    for result in reader.deserialize::<RouteServiceTiersCsvRow>() {
        match result {
            Ok(row) => {
                let tiers = row
                    .service_tiers
                    .split(',')
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
                    .collect();
                by_gtfs
                    .entry(row.gtfs_id.trim().to_string())
                    .or_default()
                    .insert(row.route_id.trim().to_string(), tiers);
            }
            Err(e) => error!("Error parsing route service tiers CSV row: {}", e),
        }
    }
    by_gtfs
}

pub fn add_csv_tiers(by_gtfs: &mut HashMap<String, TiersByRoute>, csv_tiers: CsvTiersByGtfs) {
    for (gtfs_id, routes) in csv_tiers {
        let tiers_by_route = by_gtfs.entry(gtfs_id.clone()).or_default();
        for (route_id, raw_tiers) in routes {
            let route_tiers = tiers_by_route.entry(route_id.clone()).or_default();
            for raw in raw_tiers {
                match parse_service_tier(&raw) {
                    Some(tier) if !route_tiers.contains(&tier) => route_tiers.push(tier),
                    Some(_) => {}
                    None => warn!(
                        "route service tiers CSV {}:{}: unknown service tier '{}', skipped",
                        gtfs_id, route_id, raw
                    ),
                }
            }
        }
    }
}

pub fn merge_tiers(
    route_tier: Option<&ServiceTierType>,
    waybill_tiers: &[ServiceTierType],
) -> Option<Vec<ServiceTierType>> {
    let mut tiers: Vec<ServiceTierType> = route_tier.into_iter().cloned().collect();
    for tier in waybill_tiers {
        if !tiers.contains(tier) {
            tiers.push(tier.clone());
        }
    }
    (!tiers.is_empty()).then_some(tiers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(route_id: &str, service_type: &str, waybill_count: i64) -> RouteServiceTypeRow {
        RouteServiceTypeRow {
            route_id: route_id.to_string(),
            service_type: service_type.to_string(),
            waybill_count,
        }
    }

    #[test]
    fn build_tiers_maps_dedupes_and_orders_by_count() {
        let tiers = build_tiers(
            "chennai_bus",
            vec![
                row("1", "A/C", 5),
                row("1", "Deluxe", 40),
                row("1", "A/C EV", 9),
                row("1", "Hovercraft", 50),
                row("2", "Ordinary", 3),
            ],
        );
        assert_eq!(
            tiers.get("1"),
            Some(&vec![ServiceTierType::Executive, ServiceTierType::Ac])
        );
        assert_eq!(tiers.get("2"), Some(&vec![ServiceTierType::Ordinary]));
    }

    #[test]
    fn add_csv_tiers_appends_after_waybill_tiers_and_dedupes() {
        let mut by_gtfs: HashMap<String, TiersByRoute> = HashMap::from([(
            "chennai_bus".to_string(),
            HashMap::from([("1".to_string(), vec![ServiceTierType::Executive])]),
        )]);
        let csv_tiers: CsvTiersByGtfs = HashMap::from([
            (
                "chennai_bus".to_string(),
                HashMap::from([(
                    "1".to_string(),
                    vec![
                        "AC".to_string(),
                        "Deluxe".to_string(),
                        "Hovercraft".to_string(),
                    ],
                )]),
            ),
            (
                "kolkata_bus".to_string(),
                HashMap::from([("2".to_string(), vec!["SHUTTLE".to_string()])]),
            ),
        ]);
        add_csv_tiers(&mut by_gtfs, csv_tiers);
        assert_eq!(
            by_gtfs["chennai_bus"]["1"],
            vec![ServiceTierType::Executive, ServiceTierType::Ac]
        );
        assert_eq!(by_gtfs["kolkata_bus"]["2"], vec![ServiceTierType::SHUTTLE]);
    }

    #[test]
    fn merge_tiers_lists_every_distinct_tier_with_route_tier_first() {
        assert_eq!(merge_tiers(None, &[]), None);
        assert_eq!(
            merge_tiers(Some(&ServiceTierType::SHUTTLE), &[]),
            Some(vec![ServiceTierType::SHUTTLE])
        );
        assert_eq!(
            merge_tiers(Some(&ServiceTierType::SHUTTLE), &[ServiceTierType::SHUTTLE]),
            Some(vec![ServiceTierType::SHUTTLE])
        );
        assert_eq!(
            merge_tiers(
                Some(&ServiceTierType::Ordinary),
                &[ServiceTierType::Ac, ServiceTierType::Ordinary]
            ),
            Some(vec![ServiceTierType::Ordinary, ServiceTierType::Ac])
        );
        assert_eq!(
            merge_tiers(None, &[ServiceTierType::Ac, ServiceTierType::Express]),
            Some(vec![ServiceTierType::Ac, ServiceTierType::Express])
        );
    }
}
