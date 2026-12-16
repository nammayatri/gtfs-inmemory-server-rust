//! What GIMS does with feed data it did not write and cannot fix. The feeds come
//! from outside, so a feed can carry anything: BMTC numbers its stops from
//! 2553597249, past an `i32`, and one unreadable number must not cost the other
//! feeds, nor go unnoticed.
//!
//! A child of `gtfs_service`, so it can drive a refresh and write a snapshot the
//! way the service does.

use super::*;
use crate::environment::{read_dhall_config, AppState};
use crate::handlers::routes::create_routes;
use actix_web::{test, web, App};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const GOOD: &str = "good_feed";
const BMTC: &str = "bmtc_feed";

/// A preprocessed data directory, written as the Nandi preprocessor writes one.
/// Plain JSON, not our structs: the point is what our structs cannot hold.
struct DataDir {
    path: PathBuf,
    feeds: Vec<&'static str>,
    routes: Value,
    stops: Value,
    patterns: Value,
    shards: HashMap<&'static str, Value>,
}

impl DataDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("gims-feed-data-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(path.join("trip_stoptimes")).unwrap();
        Self {
            path,
            feeds: vec![],
            routes: json!({}),
            stops: json!({}),
            patterns: json!({}),
            shards: HashMap::new(),
        }
    }

    /// A feed of one route R1 and one trip T1, whose stops S0, S1, ... carry
    /// `sequences` as their stop_sequence.
    fn feed(mut self, feed: &'static str, sequences: Value) -> Self {
        let sequences = sequences.as_array().unwrap().clone();
        let stop = |i: usize| {
            json!({"id": format!("{feed}:S{i}"), "code": format!("S{i}"), "name": format!("Stop {i}"),
                   "lat": 12.9 + i as f64 / 100.0, "lon": 77.6})
        };
        let with = |mut v: Value, fields: Value| {
            let fields = fields.as_object().unwrap().clone();
            v.as_object_mut().unwrap().extend(fields);
            v
        };
        self.feeds.push(feed);
        self.routes[feed] = json!([{"id": format!("{feed}:R1"), "shortName": "1", "longName": "S0 To End",
            "mode": "BUS", "agencyName": "A", "tripCount": 1, "stopCount": sequences.len(),
            "startPoint": null, "endPoint": null, "serviceTierType": null}]);
        self.stops[feed] = (0..sequences.len())
            .map(|i| with(stop(i), json!({"stationId": null, "cluster": null, "hindiName": null, "regionalName": null})))
            .collect();
        self.patterns[feed] = json!([{"id": format!("{feed}:R1:0"), "desc": null, "routeId": format!("{feed}:R1"),
            "trips": [{"id": format!("{feed}:T1"), "direction": 0}],
            "stops": sequences.iter().enumerate().map(|(i, s)| with(stop(i), json!({
                "arrivalTime": 21600 + i * 60, "departureTime": 21600 + i * 60, "stopSequence": s}))).collect::<Vec<_>>()}]);
        self.shards.insert(feed, json!({"T1": {"tripId": "T1", "routeId": format!("{feed}:R1"), "direction": 0,
            "stops": sequences.iter().enumerate().map(|(i, s)| json!({
                "stopId": format!("{feed}:S{i}"), "stopCode": format!("S{i}"), "stopName": format!("Stop {i}"),
                "lat": 12.9, "lon": 77.6, "arrivalTime": 21600 + i * 60, "departureTime": 21600 + i * 60,
                "sequence": s})).collect::<Vec<_>>()}}));
        self
    }

    /// Write the files and, last, the manifest that vouches for them.
    fn write(&self) -> &Path {
        let mut files = serde_json::Map::new();
        let mut put = |name: String, value: &Value| {
            let bytes = serde_json::to_vec(value).unwrap();
            std::fs::write(self.path.join(&name), &bytes).unwrap();
            let mut hasher = Sha256::new();
            hasher.update(&bytes);
            files.insert(
                name,
                json!({"sha256": format!("{:x}", hasher.finalize()), "count": 1}),
            );
        };
        put("routes.json".into(), &self.routes);
        put("stops.json".into(), &self.stops);
        put("patterns.json".into(), &self.patterns);
        for (feed, shard) in &self.shards {
            put(format!("trip_stoptimes/{feed}.json"), shard);
        }
        let manifest = json!({"version": "test", "gtfs_feeds": self.feeds, "files": files});
        std::fs::write(
            self.path.join("metadata.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        &self.path
    }

    /// The config the image builds its snapshot with, on this directory.
    fn config(&self) -> AppConfig {
        let mut config = read_dhall_config("./dhall-configs/dev/build_snapshot.dhall").unwrap();
        config.preprocessed_data_dir = self.path.display().to_string();
        config
    }

    async fn service(&self) -> GTFSService {
        GTFSService::new(self.config()).await.unwrap()
    }
}

impl Drop for DataDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// GET each uri from a server booted on `dir`.
async fn get_all(dir: &DataDir, uris: &[String]) -> Vec<(u16, Value)> {
    let state = AppState::new(dir.config()).await.unwrap();
    let api = test::init_service(
        App::new()
            .app_data(web::Data::new(state))
            .configure(create_routes),
    )
    .await;
    let mut out = Vec::new();
    for uri in uris {
        let resp = test::call_service(&api, test::TestRequest::get().uri(uri).to_request()).await;
        let status = resp.status().as_u16();
        let body = test::read_body(resp).await;
        out.push((status, serde_json::from_slice(&body).unwrap_or(Value::Null)));
    }
    out
}

fn column(body: &Value, list: &str, field: &str) -> Vec<Value> {
    body[list]
        .as_array()
        .unwrap_or_else(|| panic!("no {list} in {body}"))
        .iter()
        .map(|s| s[field].clone())
        .collect()
}

fn bmtc_sequences() -> Value {
    json!([2553804832u64, 2553804833u64, 2553804834u64])
}

// ------------------------------------------------------- stop_sequence

#[actix_web::test]
async fn a_feed_numbering_its_stops_past_i32_is_served_numbered_from_1() {
    let dir = DataDir::new()
        .feed(GOOD, json!([1, 2, 3]))
        .feed(BMTC, bmtc_sequences());
    dir.write();

    let got = get_all(
        &dir,
        &[
            format!("/example-trip/{BMTC}/R1"),
            format!("/trip/T1?gtfs_id={BMTC}"),
            format!("/route-stop-mapping/{BMTC}/route/R1"),
            format!("/route-stop-mapping/{GOOD}/route/R1"),
        ],
    )
    .await;

    assert_eq!(got.iter().map(|g| g.0).collect::<Vec<_>>(), vec![200; 4]);
    assert_eq!(
        column(&got[0].1, "stops", "stopPosition"),
        vec![json!(1), json!(2), json!(3)]
    );
    for list in ["stops", "schedule"] {
        assert_eq!(
            column(&got[1].1, list, "sequence"),
            vec![json!(1), json!(2), json!(3)]
        );
    }
    assert_eq!(
        column(&got[1].1, "stops", "stopCode"),
        vec![json!("S0"), json!("S1"), json!("S2")]
    );
}

#[actix_web::test]
async fn a_usable_numbering_is_served_as_the_feed_has_it() {
    // real ones: bangalore_metro starts at 0, chennai_suburban at 3 and repeats
    let dir = DataDir::new().feed(GOOD, json!([0, 3, 3, 2147483647]));
    dir.write();

    let got = get_all(
        &dir,
        &[
            format!("/example-trip/{GOOD}/R1"),
            format!("/trip/T1?gtfs_id={GOOD}"),
        ],
    )
    .await;

    let want = vec![json!(0), json!(3), json!(3), json!(2147483647)];
    assert_eq!(column(&got[0].1, "stops", "stopPosition"), want);
    assert_eq!(column(&got[1].1, "stops", "sequence"), want);
}

#[actix_web::test]
async fn one_unusable_number_renumbers_the_whole_trip() {
    for unusable in [
        json!(2147483648u64),
        json!(u64::MAX),
        json!(1e30),
        json!(-4),
        json!(2.5),
        json!("7"),
        json!(""),
    ] {
        let dir = DataDir::new().feed(GOOD, json!([10, unusable, 30]));
        dir.write();
        let got = get_all(
            &dir,
            &[
                format!("/example-trip/{GOOD}/R1"),
                format!("/trip/T1?gtfs_id={GOOD}"),
            ],
        )
        .await;
        let want = vec![json!(1), json!(2), json!(3)];
        assert_eq!(
            column(&got[0].1, "stops", "stopPosition"),
            want,
            "{unusable}"
        );
        assert_eq!(column(&got[1].1, "stops", "sequence"), want, "{unusable}");
    }
}

// --------------------------------------------------------- trip shards

#[actix_web::test]
async fn one_unreadable_trip_does_not_hide_the_feeds_other_trips() {
    let mut dir = DataDir::new().feed(GOOD, json!([1, 2]));
    let shard = dir.shards.get_mut(GOOD).unwrap();
    shard["BAD"] = shard["T1"].clone();
    shard["BAD"]["stops"][0]["lat"] = json!("north");
    dir.write();

    let got = get_all(
        &dir,
        &[
            format!("/trip/T1?gtfs_id={GOOD}"),
            format!("/trip/BAD?gtfs_id={GOOD}"),
        ],
    )
    .await;

    assert_eq!((got[0].0, got[1].0), (200, 404));
}

// ------------------------------------------------- building the image

fn with_an_unreadable_feed() -> DataDir {
    let mut dir = DataDir::new()
        .feed(GOOD, json!([1, 2]))
        .feed(BMTC, json!([1, 2]));
    dir.patterns[BMTC][0]["stops"][1]["lat"] = json!("north");
    dir
}

#[actix_web::test]
async fn a_snapshot_is_built_of_every_feed() {
    let dir = DataDir::new()
        .feed(GOOD, json!([1, 2, 3]))
        .feed(BMTC, bmtc_sequences());
    dir.write();
    dir.service().await.build_snapshot().await.unwrap();

    // serve from the snapshot alone
    std::fs::remove_file(dir.path.join("patterns.json")).unwrap();
    let service = dir.service().await;
    service.load_initial_data().await.unwrap();

    for feed in [GOOD, BMTC] {
        assert!(service.get_route(feed, "R1").await.is_ok(), "{feed}");
    }
}

#[actix_web::test]
async fn no_snapshot_is_built_when_a_feed_is_unreadable_and_the_error_names_it() {
    let dir = with_an_unreadable_feed();
    dir.write();

    let error = dir
        .service()
        .await
        .build_snapshot()
        .await
        .unwrap_err()
        .to_string();

    assert!(
        error.contains(BMTC) && error.contains("patterns.json"),
        "{error}"
    );
    assert!(
        !error.contains(GOOD),
        "a readable feed is not blamed: {error}"
    );
    assert!(!dir.path.join(SNAPSHOT_FILE).exists());
}

#[actix_web::test]
async fn no_snapshot_is_built_when_a_feeds_trips_are_unreadable() {
    let mut dir = DataDir::new().feed(GOOD, json!([1, 2]));
    dir.shards.get_mut(GOOD).unwrap()["T1"]["stops"][0]["lat"] = json!("north");
    dir.write();

    let error = dir
        .service()
        .await
        .build_snapshot()
        .await
        .unwrap_err()
        .to_string();

    assert!(error.contains(GOOD) && error.contains("T1"), "{error}");
    assert!(!dir.path.join(SNAPSHOT_FILE).exists());
}

#[actix_web::test]
async fn no_snapshot_is_built_when_a_feed_lacks_its_routes_stops_or_patterns() {
    for file in ["routes", "stops", "patterns"] {
        let mut dir = DataDir::new()
            .feed(GOOD, json!([1, 2]))
            .feed(BMTC, json!([1, 2]));
        let table = match file {
            "routes" => &mut dir.routes,
            "stops" => &mut dir.stops,
            _ => &mut dir.patterns,
        };
        table[BMTC] = json!([]);
        dir.write();

        let built = dir.service().await.build_snapshot().await;

        let error = built.expect_err(file).to_string();
        assert!(error.contains(BMTC), "{file}: {error}");
    }
}

// ------------------------------------------------------------- booting

#[actix_web::test]
async fn a_server_does_not_boot_without_a_feed_it_was_given() {
    let dir = with_an_unreadable_feed();
    dir.write();
    let service = dir.service().await;

    let error = service.load_initial_data().await.unwrap_err().to_string();

    assert!(error.contains(BMTC), "{error}");
    assert!(!service.is_ready().await);
}

#[actix_web::test]
async fn a_server_does_not_boot_on_no_data() {
    let dir = DataDir::new().feed(GOOD, json!([1, 2]));
    dir.write();
    std::fs::remove_file(dir.path.join("metadata.json")).unwrap();
    let service = dir.service().await;

    assert!(service.load_initial_data().await.is_err());
    assert!(!service.is_ready().await);
}

/// A snapshot built of nothing is still well formed, and current.
#[actix_web::test]
async fn a_snapshot_lacking_a_feed_is_not_served() {
    let dir = DataDir::new()
        .feed(GOOD, json!([1, 2]))
        .feed(BMTC, json!([1, 2]));
    dir.write();
    let snapshot = Snapshot {
        format_version: SNAPSHOT_FORMAT_VERSION,
        manifest_version: "test".into(),
        gated_sha: sha256_of_file(&dir.path.join("metadata.json"))
            .await
            .unwrap(),
        data: GTFSData::new(),
        trip_details_cache: HashMap::new(),
    };
    let mut bytes = Vec::new();
    snapshot
        .serialize(&mut rmp_serde::Serializer::new(&mut bytes).with_struct_map())
        .unwrap();
    std::fs::write(dir.path.join(SNAPSHOT_FILE), bytes).unwrap();
    let service = dir.service().await;

    service.load_initial_data().await.unwrap();

    for feed in [GOOD, BMTC] {
        assert!(service.get_route(feed, "R1").await.is_ok(), "{feed}");
    }
}

// ---------------------------------------------------------- refreshing

#[actix_web::test]
async fn a_refresh_that_would_lose_a_feed_keeps_what_is_served() {
    let mut dir = DataDir::new()
        .feed(GOOD, json!([1, 2]))
        .feed(BMTC, json!([1, 2]));
    dir.write();
    let service = dir.service().await;
    service.load_initial_data().await.unwrap();

    dir.routes[GOOD][0]["longName"] = json!("Renamed");
    dir.patterns[BMTC][0]["stops"][1]["lat"] = json!("north");
    dir.write();
    let error = service.update_data().await.unwrap_err().to_string();

    assert!(error.contains(BMTC), "{error}");
    assert!(service.is_ready().await);
    assert!(service.get_route(BMTC, "R1").await.is_ok());
    let good = service.get_route(GOOD, "R1").await.unwrap();
    assert_eq!(good.long_name.as_deref(), Some("S0 To End"));
}
