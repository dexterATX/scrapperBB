//! Operator-safe stderr helpers (default paths avoid secrets, tokens, and PII).

/// True when `SCRAPE_VERBOSE=1` / `true` / `YES` (extra stderr detail allowed).
pub fn env_verbose() -> bool {
    matches!(
        std::env::var("SCRAPE_VERBOSE")
            .ok()
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

/// Last four characters of `doc_id` for stderr (full value never logged).
pub fn doc_id_suffix(doc_id: &str) -> String {
    let suffix: String = doc_id
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if suffix.is_empty() {
        "****".into()
    } else {
        format!("…{suffix}")
    }
}

/// Marketplace search URL without query or fragment (query terms withheld).
pub fn search_url_for_stderr(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut parsed) => {
            parsed.set_query(None);
            parsed.set_fragment(None);
            parsed.to_string()
        }
        Err(_) => {
            let (base, had_query) = match url.split_once('?') {
                Some((b, _)) => (b, true),
                None => (url, false),
            };
            if had_query {
                format!("{base}?…")
            } else {
                base.to_string()
            }
        }
    }
}

/// Listing id prefix for non-verbose stderr (default 8 chars).
pub fn listing_id_prefix(id: &str) -> String {
    const PREFIX: usize = 8;
    if id.len() <= PREFIX {
        return id.to_string();
    }
    let end = id.floor_char_boundary(PREFIX);
    format!("{}…", &id[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doc_id_suffix_shows_last_four_only() {
        assert_eq!(doc_id_suffix("12345678901234567"), "…4567");
        assert_eq!(doc_id_suffix("ab"), "…ab");
    }

    #[test]
    fn search_url_for_stderr_strips_query() {
        let url = "https://www.facebook.com/marketplace/103095296397919/search?query=dewalt";
        let redacted = search_url_for_stderr(url);
        assert!(!redacted.contains("dewalt"));
        assert!(redacted.contains("/search"));
    }

    #[test]
    fn listing_id_prefix_truncates() {
        assert_eq!(listing_id_prefix("112233445566778"), "11223344…");
        assert_eq!(listing_id_prefix("short"), "short");
    }
}
