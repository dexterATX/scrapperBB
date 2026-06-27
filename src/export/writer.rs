//! Atomic leads export (reference `scrape.js:197–229`).

use crate::parse::{Listing, ScrapeOutput};
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("failed to write export file: {0}")]
    Io(#[from] io::Error),
    #[error("failed to serialize JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Destination paths for one run (`leads-{location}-{query}-{ts}.json` + `.csv`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPaths {
    pub json: PathBuf,
    pub csv: PathBuf,
}

impl ExportPaths {
    pub fn new(json: PathBuf, csv: PathBuf) -> Self {
        Self { json, csv }
    }
}

/// Write `payload` to `path` via `path.tmp` + rename (reference `atomicWrite`).
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), ExportError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp = PathBuf::from(format!("{}{}", path.display(), ".tmp"));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// CSV field escaping (reference `scrape.js` `csvEscape`).
pub fn csv_escape(value: &str) -> String {
    if value.contains(['"', ',', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn listing_field(listing: &Listing, field: &str) -> String {
    match field {
        "id" => listing.id.clone(),
        "title" => listing.title.clone().unwrap_or_default(),
        "price" => listing.price.clone().unwrap_or_default(),
        "origPrice" => listing.orig_price.clone().unwrap_or_default(),
        "location" => listing.location.clone().unwrap_or_default(),
        "url" => listing.url.clone(),
        "image" => listing.image.clone().unwrap_or_default(),
        "creation_time" => listing.creation_time.clone().unwrap_or_default(),
        "creation_ts" => listing
            .creation_ts
            .map(|v| v.to_string())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn extended_csv_columns(listings: &[Listing]) -> bool {
    listings.iter().any(|l| {
        l.creation_time.as_ref().is_some_and(|s| !s.is_empty())
            || l.creation_ts.is_some()
    })
}

fn build_csv(output: &ScrapeOutput) -> String {
    let mut headers = vec![
        "id", "title", "price", "origPrice", "location", "url", "image",
    ];
    let extended = extended_csv_columns(&output.listings);
    if extended {
        headers.push("creation_time");
        headers.push("creation_ts");
    }
    let mut lines = vec![headers.join(",")];
    for listing in &output.listings {
        let mut row = Vec::with_capacity(headers.len());
        for h in &headers {
            row.push(csv_escape(&listing_field(listing, h)));
        }
        lines.push(row.join(","));
    }
    lines.join("\n")
}

/// Write JSON (pretty) and CSV for one harvest snapshot.
pub fn write_leads(output: &ScrapeOutput, paths: &ExportPaths) -> Result<(), ExportError> {
    let json = serde_json::to_string_pretty(output)?;
    atomic_write(&paths.json, json.as_bytes())?;
    let csv = build_csv(output);
    atomic_write(&paths.csv, csv.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::ScrapeOutput;
    use tempfile::tempdir;

    #[test]
    fn atomic_write_uses_tmp_suffix() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("leads-test.json");
        atomic_write(&path, b"{}").unwrap();
        assert!(path.is_file());
        assert!(!dir.path().join("leads-test.json.tmp").exists());
    }

    #[test]
    fn csv_base_tier_matches_reference_header() {
        let output = ScrapeOutput::new(
            "dewalt",
            "largo",
            "https://www.facebook.com/marketplace/largo/search?query=dewalt",
            vec![Listing {
                id: "1".into(),
                title: Some("Tool".into()),
                price: Some("$10".into()),
                orig_price: None,
                location: None,
                url: "https://www.facebook.com/marketplace/item/1/".into(),
                image: None,
                creation_time: None,
                creation_ts: None,
            }],
        );
        let csv = build_csv(&output);
        let first = csv.lines().next().unwrap();
        assert_eq!(
            first,
            "id,title,price,origPrice,location,url,image"
        );
        assert!(!csv.contains("creation_time"));
    }

    #[test]
    fn csv_extended_columns_when_any_listing_has_creation_fields() {
        let output = ScrapeOutput::new(
            "gold",
            "loc",
            "https://example.com",
            vec![
                Listing {
                    id: "1".into(),
                    title: None,
                    price: None,
                    orig_price: None,
                    location: None,
                    url: "https://www.facebook.com/marketplace/item/1/".into(),
                    image: None,
                    creation_time: Some("2026-01-01T00:00:00.000Z".into()),
                    creation_ts: Some(1_700_000_000_000),
                },
                Listing {
                    id: "2".into(),
                    title: None,
                    price: None,
                    orig_price: None,
                    location: None,
                    url: "https://www.facebook.com/marketplace/item/2/".into(),
                    image: None,
                    creation_time: None,
                    creation_ts: None,
                },
            ],
        );
        let csv = build_csv(&output);
        assert!(csv.starts_with("id,title,price,origPrice,location,url,image,creation_time,creation_ts"));
    }

    #[test]
    fn json_uses_mixed_case_envelope() {
        let output = ScrapeOutput::new("q", "loc", "https://example.com", vec![]);
        let json = serde_json::to_string(&output).unwrap();
        assert!(json.contains("\"scrapedAt\""));
        assert!(json.contains("\"count\""));
    }
}