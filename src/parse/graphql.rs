//! Extract [`Listing`] rows from GraphQL JSON using artifact `listing_json_paths`.

use crate::bootstrap::graphql_parse::{
    count_scoped_listing_edges, is_fixture_redacted_placeholder,
};
use crate::parse::Listing;
use serde_json::Value;

const FB_ORIGIN: &str = "https://www.facebook.com";

/// Parse listings from a GraphQL response body using frozen dot paths from the bootstrap artifact.
pub fn parse_listings_from_response(
    body: &str,
    listing_json_paths: &[String],
) -> Result<Vec<Listing>, String> {
    let value = crate::bootstrap::graphql_parse::parse_fb_json_value(body)?;
    parse_listings_from_value(&value, listing_json_paths)
}

/// Parse listings from an already-parsed JSON value.
pub fn parse_listings_from_value(
    value: &Value,
    listing_json_paths: &[String],
) -> Result<Vec<Listing>, String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for path in listing_json_paths {
        let Some(edges) = value_at_path(value, path).and_then(Value::as_array) else {
            continue;
        };
        for edge in edges {
            if let Some(listing) = listing_from_edge(edge) {
                if seen.insert(listing.id.clone()) {
                    out.push(listing);
                }
            }
        }
    }
    if out.is_empty() && count_scoped_listing_edges(value) > 0 {
        return Err(format!(
            "listing_json_paths {:?} matched no edges despite scoped listing count > 0",
            listing_json_paths
        ));
    }
    Ok(out)
}

fn listing_from_edge(edge: &Value) -> Option<Listing> {
    let node = edge.get("node").unwrap_or(edge);
    let listing = listing_object_for_edge(node)?;
    let id = listing_id(listing)?;
    let title = pick_string(
        listing,
        &["marketplace_listing_title", "title", "custom_title", "name"],
    );
    let price = pick_price(listing, false);
    let orig_price = pick_price(listing, true);
    let location = pick_location(listing);
    let image = pick_image(listing);
    let url = pick_url(listing, &id);
    let (creation_time, creation_ts) = pick_creation_fields(listing);
    Some(Listing {
        id,
        title,
        price,
        orig_price,
        location,
        url,
        image,
        creation_time,
        creation_ts,
    })
}

/// Same object selection as bootstrap `listing_id_from_edge`: use `listing` only when it
/// carries a parseable id; otherwise fall back to `node` (empty `listing: {}` does not block
/// node-level ids).
fn listing_object_for_edge(node: &Value) -> Option<&Value> {
    if let Some(listing) = node.get("listing") {
        if listing_id(listing).is_some() {
            return Some(listing);
        }
    }
    if listing_id(node).is_some() {
        return Some(node);
    }
    None
}

fn listing_id(value: &Value) -> Option<String> {
    if let Some(id) = value.get("id").and_then(Value::as_str) {
        if id.chars().all(|c| c.is_ascii_digit()) && id.len() >= 8 {
            return Some(id.to_string());
        }
        if is_fixture_redacted_placeholder(id) {
            return Some(id.to_string());
        }
    }
    if let Some(listing) = value.get("listing") {
        return listing_id(listing);
    }
    None
}

fn pick_string(obj: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn pick_price(obj: &Value, strikethrough: bool) -> Option<String> {
    if strikethrough {
        if let Some(p) = obj.get("strikethrough_price").and_then(price_formatted) {
            return Some(p);
        }
        if let Some(p) = obj
            .get("listing_price")
            .and_then(|lp| lp.get("strikethrough_price"))
            .and_then(price_formatted)
        {
            return Some(p);
        }
        if let Some(p) = obj
            .get("listing_price")
            .and_then(|lp| lp.get("original_price"))
            .and_then(price_formatted)
        {
            return Some(p);
        }
        return None;
    }
    if let Some(p) = obj.get("listing_price").and_then(price_formatted) {
        return Some(p);
    }
    pick_string(
        obj,
        &["formatted_price", "display_price", "price", "price_text"],
    )
}

fn price_formatted(price: &Value) -> Option<String> {
    price
        .get("formatted_amount")
        .or_else(|| price.get("amount"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn pick_location(obj: &Value) -> Option<String> {
    if let Some(loc) = obj.get("location") {
        if let Some(s) = loc.as_str() {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
        if let Some(rg) = loc.get("reverse_geocode") {
            let city = rg.get("city").and_then(Value::as_str).unwrap_or("").trim();
            let state = rg.get("state").and_then(Value::as_str).unwrap_or("").trim();
            if !city.is_empty() && !state.is_empty() {
                return Some(format!("{city}, {state}"));
            }
            if let Some(city_page) = rg.get("city_page").and_then(|c| c.get("display_name")) {
                if let Some(s) = city_page.as_str() {
                    let t = s.trim();
                    if !t.is_empty() {
                        return Some(t.to_string());
                    }
                }
            }
        }
    }
    pick_string(obj, &["location_text", "location_name"])
}

fn pick_image(obj: &Value) -> Option<String> {
    if let Some(uri) = obj
        .get("primary_listing_photo")
        .and_then(|p| p.get("image"))
        .and_then(|i| i.get("uri"))
        .and_then(Value::as_str)
    {
        return non_empty(uri);
    }
    if let Some(uri) = obj
        .get("listing_photo")
        .and_then(|p| p.get("image"))
        .and_then(|i| i.get("uri"))
        .and_then(Value::as_str)
    {
        return non_empty(uri);
    }
    pick_string(obj, &["image_url", "thumbnail_url"])
}

fn pick_url(obj: &Value, id: &str) -> String {
    for key in ["listing_url", "story_url", "share_url", "url"] {
        if let Some(path) = obj.get(key).and_then(Value::as_str) {
            return normalize_marketplace_url(path, id);
        }
    }
    format!("{FB_ORIGIN}/marketplace/item/{id}/")
}

/// `scrape.js:157` parity — `https://www.facebook.com` + path, strip query string.
pub fn normalize_marketplace_url(path_or_url: &str, fallback_id: &str) -> String {
    let trimmed = path_or_url.trim();
    if trimmed.is_empty() {
        return format!("{FB_ORIGIN}/marketplace/item/{fallback_id}/");
    }
    let path = trimmed
        .split_once("facebook.com")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let path = path.split('?').next().unwrap_or(path);
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    if !path.contains("/marketplace/item/") {
        return format!("{FB_ORIGIN}/marketplace/item/{fallback_id}/");
    }
    format!("{FB_ORIGIN}{path}")
}

fn pick_creation_fields(obj: &Value) -> (Option<String>, Option<i64>) {
    let creation_time = obj
        .get("creation_time")
        .or_else(|| obj.get("listing_creation_time"))
        .and_then(Value::as_str)
        .and_then(non_empty);
    let creation_ts = obj
        .get("creation_ts")
        .or_else(|| obj.get("creation_timestamp"))
        .and_then(creation_ts_value);
    (creation_time, creation_ts)
}

fn creation_ts_value(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

fn value_at_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for part in path.split('.') {
        current = match current {
            Value::Object(map) => map.get(part)?,
            Value::Array(arr) => part.parse::<usize>().ok().and_then(|i| arr.get(i))?,
            _ => return None,
        };
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/graphql")
    }

    fn listing_paths() -> Vec<String> {
        vec!["data.marketplace_search.feed_units.edges".into()]
    }

    #[test]
    fn parses_page1_fixture_listings() {
        let body = std::fs::read_to_string(fixture_dir().join("response_page1.json")).unwrap();
        let listings = parse_listings_from_response(&body, &listing_paths()).unwrap();
        assert_eq!(listings.len(), 2);
        assert_eq!(listings[0].id, "112233445566778");
        assert_eq!(
            listings[0].title.as_deref(),
            Some("REDACTED Dewalt Drill 20V")
        );
        assert_eq!(listings[0].price.as_deref(), Some("$45"));
        assert_eq!(listings[0].location.as_deref(), Some("Largo, FL"));
        assert_eq!(
            listings[0].url,
            "https://www.facebook.com/marketplace/item/112233445566778/"
        );
        assert!(listings[0].image.as_ref().unwrap().contains("REDACTED_1"));
    }

    #[test]
    fn parses_extended_row_with_mixed_case_serialization() {
        let body = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [{
                            "node": {
                                "listing": {
                                    "id": "112233445566778",
                                    "marketplace_listing_title": "Extended Fixture Ring",
                                    "listing_price": {
                                        "formatted_amount": "$65",
                                        "strikethrough_price": { "formatted_amount": "$75" }
                                    },
                                    "location": {
                                        "reverse_geocode": { "city": "Largo", "state": "FL" }
                                    },
                                    "primary_listing_photo": {
                                        "image": { "uri": "https://scontent.example/extended.jpg" }
                                    },
                                    "creation_time": "2026-05-28T23:26:19.000Z",
                                    "creation_ts": 1780010779000_i64
                                }
                            }
                        }]
                    }
                }
            }
        });
        let listings =
            parse_listings_from_value(&body, &listing_paths()).expect("parse extended row");
        assert_eq!(listings.len(), 1);
        let listing = &listings[0];
        assert_eq!(listing.orig_price.as_deref(), Some("$75"));
        assert_eq!(
            listing.creation_time.as_deref(),
            Some("2026-05-28T23:26:19.000Z")
        );
        assert_eq!(listing.creation_ts, Some(1_780_010_779_000));
        let json = serde_json::to_string(listing).unwrap();
        assert!(json.contains("\"origPrice\""));
        assert!(json.contains("\"creation_time\""));
        assert!(json.contains("\"creation_ts\""));
        assert!(!json.contains("creationTime"));
        assert!(!json.contains("creationTs"));
    }

    #[test]
    fn normalize_marketplace_url_strips_query() {
        assert_eq!(
            normalize_marketplace_url(
                "/marketplace/item/112233445566778/?ref=search",
                "112233445566778"
            ),
            "https://www.facebook.com/marketplace/item/112233445566778/"
        );
    }

    #[test]
    fn node_id_with_empty_listing_aligns_count_and_parse() {
        let value = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [{
                            "node": {
                                "id": "112233445566778",
                                "listing": {},
                                "marketplace_listing_title": "Node-level title"
                            }
                        }],
                        "page_info": {
                            "has_next_page": true,
                            "end_cursor": "CURSOR_NODE_ID"
                        }
                    }
                }
            }
        });
        assert_eq!(count_scoped_listing_edges(&value), 1);
        let listings = parse_listings_from_value(&value, &listing_paths()).unwrap();
        assert_eq!(listings.len(), 1);
        assert_eq!(listings[0].id, "112233445566778");
        assert_eq!(listings[0].title.as_deref(), Some("Node-level title"));
    }

    #[test]
    fn listing_id_rejects_non_numeric_non_redacted_short_id() {
        let body = serde_json::json!({
            "data": {
                "marketplace_search": {
                    "feed_units": {
                        "edges": [{
                            "node": {
                                "listing": {
                                    "id": "short-id",
                                    "marketplace_listing_title": "X"
                                }
                            }
                        }]
                    }
                }
            }
        });
        let listings = parse_listings_from_value(&body, &listing_paths()).unwrap();
        assert!(listings.is_empty());
    }

    #[test]
    fn parses_redacted_page1_listing_ids() {
        let body = crate::bootstrap::graphql_parse::redact_graphql_response_body(
            &std::fs::read_to_string(fixture_dir().join("response_page1.json")).unwrap(),
        )
        .unwrap();
        let listings = parse_listings_from_response(&body, &listing_paths()).unwrap();
        assert_eq!(listings.len(), 2);
        assert_eq!(listings[0].id, "REDACTED_LISTING_ID_1");
        assert_eq!(listings[1].id, "REDACTED_LISTING_ID_2");
    }

    #[test]
    fn parse_uses_committed_artifact_listing_paths() {
        let body = std::fs::read_to_string(fixture_dir().join("response_page1.json")).unwrap();
        let meta = std::fs::read_to_string(fixture_dir().join("capture_meta.json")).unwrap();
        let meta: serde_json::Value = serde_json::from_str(&meta).unwrap();
        let paths: Vec<String> = meta["listing_json_paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let listings = parse_listings_from_response(&body, &paths).unwrap();
        assert_eq!(listings.len(), 2);
    }
}
