//! GraphQL response parsing and mixed-case export types (PR6).

pub mod graphql;

use serde::{Deserialize, Serialize};

/// Single marketplace listing (mixed-case JSON export per DESIGN KD12).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    pub id: String,
    pub title: Option<String>,
    pub price: Option<String>,
    pub orig_price: Option<String>,
    pub location: Option<String>,
    pub url: String,
    pub image: Option<String>,
    #[serde(rename = "creation_time", skip_serializing_if = "Option::is_none")]
    pub creation_time: Option<String>,
    #[serde(rename = "creation_ts", skip_serializing_if = "Option::is_none")]
    pub creation_ts: Option<i64>,
}

/// Harvest output envelope (reference `leads-*.json` shape).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScrapeOutput {
    pub query: String,
    pub location: String,
    pub url: String,
    pub scraped_at: String,
    pub count: usize,
    pub listings: Vec<Listing>,
}

impl ScrapeOutput {
    pub fn new(
        query: impl Into<String>,
        location: impl Into<String>,
        url: impl Into<String>,
        listings: Vec<Listing>,
    ) -> Self {
        let count = listings.len();
        Self {
            query: query.into(),
            location: location.into(),
            url: url.into(),
            scraped_at: chrono::Utc::now().to_rfc3339(),
            count,
            listings,
        }
    }
}

/// Parse `query` and marketplace location slug from a search URL.
pub fn search_meta_from_url(search_url: &str) -> (String, String) {
    let parsed = url::Url::parse(search_url).ok();
    let location = parsed
        .as_ref()
        .and_then(|u| {
            u.path()
                .split('/')
                .find(|seg| !seg.is_empty() && *seg != "marketplace")
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".into());
    let query = parsed
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "query")
                .map(|(_, v)| v.into_owned())
        })
        .unwrap_or_else(|| "search".into());
    (query, location)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn search_meta_from_marketplace_url() {
        let url = "https://www.facebook.com/marketplace/103095296397919/search?query=dewalt";
        assert_eq!(
            search_meta_from_url(url),
            ("dewalt".into(), "103095296397919".into())
        );
    }

    /// Golden mixed-case keys (DESIGN PR6 / enrich.js names). Synthetic row — field names match
    /// reference `leads-*.json` extended tier; no committed diamond_ring file in-repo (wontfix #7).
    #[test]
    fn golden_extended_listing_mixed_case_keys() {
        let listing = Listing {
            id: "112233445566778".into(),
            title: Some("Extended Fixture Ring".into()),
            price: Some("$65".into()),
            orig_price: Some("$75".into()),
            location: Some("Largo, FL".into()),
            url: "https://www.facebook.com/marketplace/item/112233445566778/".into(),
            image: Some("https://scontent.example/extended.jpg".into()),
            creation_time: Some("2026-05-28T23:26:19.000Z".into()),
            creation_ts: Some(1_780_010_779_000),
        };
        let json = serde_json::to_string(&listing).expect("serialize listing");
        let value: Value = serde_json::from_str(&json).expect("parse keys");
        let obj = value.as_object().expect("object");
        assert!(obj.contains_key("origPrice"));
        assert!(obj.contains_key("creation_time"));
        assert!(obj.contains_key("creation_ts"));
        assert!(!obj.contains_key("creationTime"));
        assert!(!obj.contains_key("creationTs"));
        assert!(!obj.contains_key("orig_price"));
    }
}
