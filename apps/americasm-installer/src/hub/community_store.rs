//! Community Scripts catalog and pinned resource downloads.

mod pack;
pub use pack::download_pack;

use std::time::Duration;

use serde_json::Value;

use crate::InstallerError;

const API_URL: &str = "https://americasm.tech/scripts-api/scripts";
const MAX_JSON_BYTES: usize = 256 * 1024;
const MAX_PAGE_SIZE: usize = 24;

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum Category {
    #[default]
    All,
    Scripts,
    Maps,
    Vehicles,
}

impl Category {
    pub const CHOICES: [(Self, &'static str); 4] = [
        (Self::All, "All"),
        (Self::Scripts, "Scripts"),
        (Self::Maps, "Maps"),
        (Self::Vehicles, "Cars"),
    ];

    fn query(self) -> &'static str {
        match self {
            Self::All => "",
            Self::Scripts => "scripts",
            Self::Maps => "maps",
            Self::Vehicles => "vehicles",
        }
    }
}

pub fn catalog_url(category: Category, page: u32) -> String {
    let mut url = format!("{API_URL}?page={}", page.clamp(1, 500));
    if category != Category::All {
        url.push_str("&category=");
        url.push_str(category.query());
    }
    url
}

/// The public website resolves the post by ID and presents its source and comments.
pub fn detail_url(id: u64) -> String {
    format!("https://americasm.tech/scripts#script-{id}")
}

#[derive(Clone, Debug, PartialEq)]
pub struct CatalogItem {
    pub id: u64,
    pub repo: Option<String>,
    pub title: String,
    pub category: String,
    pub summary: String,
    pub author: String,
    pub version: Option<String>,
    pub github_stars: Option<u64>,
    pub rating_count: Option<u64>,
    pub rating_average: Option<f64>,
    pub comments: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CatalogPage {
    pub items: Vec<CatalogItem>,
    pub total: u64,
    pub page: u32,
    pub pages: u32,
}

fn text(value: &Value, limit: usize) -> Option<String> {
    let text = value.as_str()?.trim();
    if text.is_empty() || text.chars().any(char::is_control) || text.chars().count() > limit {
        return None;
    }
    Some(text.to_owned())
}

pub fn parse_catalog(bytes: &[u8]) -> Result<CatalogPage, String> {
    if bytes.len() > MAX_JSON_BYTES {
        return Err("The catalog response is too large.".to_owned());
    }
    let error = || "The catalog returned an invalid response.".to_owned();
    let data: Value = serde_json::from_slice(bytes).map_err(|_| error())?;
    let rows = data["scripts"].as_array().ok_or_else(error)?;
    if rows.len() > MAX_PAGE_SIZE {
        return Err(error());
    }
    let page = data["page"]
        .as_u64()
        .filter(|n| (1..=500).contains(n))
        .ok_or_else(error)?;
    let pages = data["pages"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or_else(error)?;
    let total = data["total"].as_u64().ok_or_else(error)?;
    if u64::try_from(rows.len()).map_err(|_| error())? > total {
        return Err(error());
    }
    let mut items = Vec::with_capacity(rows.len());
    let mut ids = std::collections::HashSet::new();
    for row in rows {
        let id = row["id"].as_u64().filter(|&id| id > 0).ok_or_else(error)?;
        if !ids.insert(id) {
            return Err(error());
        }
        // Older catalogs omit both fields. Never present an average without its sample size.
        let rating = row["rating_count"].as_u64().filter(|&count| count > 0).zip(
            row["rating_average"]
                .as_f64()
                .filter(|avg| (1.0..=5.0).contains(avg)),
        );
        let (rating_count, rating_average) = rating.unzip();
        items.push(CatalogItem {
            id,
            repo: row["repo"]
                .as_str()
                .filter(|s| pack::valid_repo(s))
                .map(str::to_owned),
            title: text(&row["title"], 80).ok_or_else(error)?,
            category: text(&row["category"], 32).ok_or_else(error)?,
            summary: text(&row["summary"], 160).ok_or_else(error)?,
            author: text(&row["author"]["name"], 80).ok_or_else(error)?,
            version: text(&row["version"], 24),
            github_stars: row["stars"].as_u64(),
            rating_count,
            rating_average,
            comments: row["comment_count"].as_u64().ok_or_else(error)?,
        });
    }
    Ok(CatalogPage {
        items,
        total,
        page: u32::try_from(page).map_err(|_| error())?,
        pages: u32::try_from(pages.min(500)).map_err(|_| error())?,
    })
}

pub fn fetch_catalog(category: Category, page: u32) -> Result<CatalogPage, InstallerError> {
    let url = catalog_url(category, page);
    let bytes = crate::winhttp::https_get_bytes(
        &url,
        &["americasm.tech"],
        "application/json",
        MAX_JSON_BYTES,
        Duration::from_secs(8),
    )?;
    parse_catalog(&bytes).map_err(InstallerError::Manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"scripts":[{"id":42,"title":"Example script","category":"scripts","summary":"An example from the catalog.","version":"1.2.0","author":{"name":"Example"},"stars":7,"comment_count":3}],"total":1,"page":1,"pages":1}"#;

    #[test]
    fn displays_only_service_metadata_and_links_to_official_detail() {
        let page = parse_catalog(SAMPLE.as_bytes()).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].version.as_deref(), Some("1.2.0"));
        assert_eq!(page.items[0].github_stars, Some(7));
        assert_eq!(page.items[0].comments, 3);
        assert_eq!(
            detail_url(page.items[0].id),
            "https://americasm.tech/scripts#script-42"
        );
    }

    #[test]
    fn preserves_unknown_metadata_and_empty_catalog() {
        let raw = SAMPLE.replace("1.2.0", "").replace(",\"stars\":7", "");
        let page = parse_catalog(raw.as_bytes()).unwrap();
        assert_eq!(page.items[0].version, None);
        assert_eq!(page.items[0].github_stars, None);
        assert!(
            parse_catalog(br#"{"scripts":[],"total":0,"page":1,"pages":1}"#)
                .unwrap()
                .items
                .is_empty()
        );
    }

    #[test]
    fn ratings_are_independent_of_github_stars() {
        for average in [1.0, 4.25, 5.0] {
            let raw = SAMPLE.replace(
                "\"stars\":7",
                &format!("\"stars\":7,\"rating_count\":12,\"rating_average\":{average}"),
            );
            let page = parse_catalog(raw.as_bytes()).unwrap();
            let item = &page.items[0];
            assert_eq!(item.github_stars, Some(7));
            assert_eq!(item.rating_count, Some(12));
            assert_eq!(item.rating_average, Some(average));
        }
    }

    #[test]
    fn incomplete_or_invalid_ratings_do_not_hide_the_listing() {
        for fields in [
            r#""stars":7"#,
            r#""rating_count":3"#,
            r#""rating_average":4.0"#,
            r#""rating_count":0,"rating_average":null"#,
            r#""rating_count":0,"rating_average":3"#,
            r#""rating_count":-1,"rating_average":4"#,
            r#""rating_count":2.5,"rating_average":3"#,
            r#""rating_count":2,"rating_average":"5""#,
            r#""rating_count":2,"rating_average":0.99"#,
            r#""rating_count":2,"rating_average":5.01"#,
        ] {
            let raw = SAMPLE.replace("\"stars\":7", fields);
            let page = parse_catalog(raw.as_bytes()).unwrap();
            assert_eq!(page.items[0].rating_count, None, "{fields}");
            assert_eq!(page.items[0].rating_average, None, "{fields}");
        }
    }

    #[test]
    fn rejects_invalid_response_and_bounds_requests() {
        assert!(parse_catalog(br#"{"error":"Unavailable"}"#).is_err());
        assert!(parse_catalog(SAMPLE.replace("42", "0").as_bytes()).is_err());
        assert_eq!(
            catalog_url(Category::Maps, 2),
            "https://americasm.tech/scripts-api/scripts?page=2&category=maps"
        );
        assert_eq!(
            catalog_url(Category::All, 0),
            "https://americasm.tech/scripts-api/scripts?page=1"
        );
        assert_eq!(
            catalog_url(Category::Vehicles, 999),
            "https://americasm.tech/scripts-api/scripts?page=500&category=vehicles"
        );
    }
}
