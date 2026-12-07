//! Whether GIMS serves a route to passengers, and with how many trips
//! (docs/gtfs-editor.md section 35).
//!
//! The editor's tables cannot say: a feed whose `trips_source` is
//! `preprocessed` takes its trips from the nightly GTFS build, and GIMS serves
//! a route only when that build gives it trips (`GtfsDbSource::load_feed` drops
//! the rest). So the answer is read from the data GIMS has loaded, through the
//! same lookup the public `/route/{g}/{r}` uses.

use crate::environment::AppState;
use crate::models::NandiRoutesRes;
use serde_json::{json, Value};

/// `served` of one route: `{in_feed, trip_count, active}` from GIMS's loaded
/// data, or null when this API has none (an editor run without GIMS).
pub async fn route(app: Option<&AppState>, gtfs_id: &str, route_id: &str) -> Value {
    let Some(app) = app else {
        return Value::Null;
    };
    status(
        app.gtfs_service
            .get_route(gtfs_id, route_id)
            .await
            .ok()
            .as_ref(),
    )
}

/// Adds `served` to every item of a routes page (`{items: [{route_id, ..}]}`).
pub async fn add_to_items(app: Option<&AppState>, gtfs_id: &str, page: &mut Value) {
    let Some(items) = page.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    for item in items {
        let served = match item.get("route_id").and_then(Value::as_str) {
            Some(id) => route(app, gtfs_id, id).await,
            None => Value::Null,
        };
        item["served"] = served;
    }
}

/// A route GIMS serves is `in_feed` with its trip count; one it does not is
/// not, with none. An inactive route is still answered by id, so `active` says
/// whether passengers can find it.
fn status(route: Option<&NandiRoutesRes>) -> Value {
    match route {
        Some(r) => json!({
            "in_feed": true,
            "trip_count": r.trip_count.unwrap_or(0),
            "active": r.is_active,
        }),
        None => json!({ "in_feed": false, "trip_count": 0, "active": false }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn served(trip_count: Option<i32>, is_active: bool) -> NandiRoutesRes {
        NandiRoutesRes {
            id: "6737".into(),
            short_name: Some("221K".into()),
            long_name: None,
            mode: "BUS".into(),
            agency_name: None,
            color: None,
            trip_count,
            stop_count: Some(61),
            start_point: None,
            end_point: None,
            service_tier_type: None,
            applicable_service_types: None,
            encoded_polyline: None,
            route_tag: None,
            is_active,
        }
    }

    #[test]
    fn a_served_route_carries_its_served_trips() {
        assert_eq!(
            status(Some(&served(Some(4), true))),
            json!({"in_feed": true, "trip_count": 4, "active": true})
        );
    }

    #[test]
    fn a_route_gims_does_not_serve_is_not_in_the_feed() {
        assert_eq!(
            status(None),
            json!({"in_feed": false, "trip_count": 0, "active": false})
        );
    }

    #[test]
    fn an_inactive_route_is_answered_but_not_active() {
        assert_eq!(
            status(Some(&served(None, false))),
            json!({"in_feed": true, "trip_count": 0, "active": false})
        );
    }

    #[actix_web::test]
    async fn without_gims_data_the_answer_is_unknown() {
        assert_eq!(route(None, "chennai_bus", "6737").await, Value::Null);
        let mut page = json!({"items": [{"route_id": "6737"}], "next_cursor": null});
        add_to_items(None, "chennai_bus", &mut page).await;
        assert_eq!(page["items"][0]["served"], Value::Null);
    }
}
