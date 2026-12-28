use serde::Deserialize;

const USER_AGENT: &str = "ElevationFinder/1.0 (desktop terrain viewer)";

#[derive(Clone, Debug)]
pub struct SearchHit {
    pub name: String,
    pub label: String,
    pub lat: f64,
    pub lon: f64,
    pub zoom_hint: f64,
}

#[derive(Deserialize)]
struct NominatimHit {
    display_name: String,
    name: Option<String>,
    lat: String,
    lon: String,
    #[serde(rename = "type")]
    kind: Option<String>,
    addresstype: Option<String>,
}

#[derive(Deserialize)]
struct OpenMeteoResponse {
    results: Option<Vec<OpenMeteoHit>>,
}

#[derive(Deserialize)]
struct OpenMeteoHit {
    name: String,
    latitude: f64,
    longitude: f64,
    country: Option<String>,
    admin1: Option<String>,
    feature_code: Option<String>,
}

pub fn search_places(query: &str) -> Result<Vec<SearchHit>, String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    match search_nominatim(trimmed) {
        Ok(hits) if !hits.is_empty() => Ok(hits),
        _ => search_open_meteo(trimmed),
    }
}

fn search_nominatim(query: &str) -> Result<Vec<SearchHit>, String> {
    let url = format!(
        "https://nominatim.openstreetmap.org/search?format=jsonv2&addressdetails=1&limit=6&accept-language=en&q={}",
        urlencoding(query)
    );
    let response = ureq::get(&url)
        .set("User-Agent", USER_AGENT)
        .set("Accept", "application/json")
        .set("Accept-Language", "en")
        .call()
        .map_err(|err| err.to_string())?;
    let hits: Vec<NominatimHit> = response.into_json().map_err(|err| err.to_string())?;
    Ok(hits
        .into_iter()
        .filter_map(|hit| {
            Some(SearchHit {
                name: hit.name.unwrap_or_else(|| hit.display_name.clone()),
                label: hit.display_name,
                lat: hit.lat.parse().ok()?,
                lon: hit.lon.parse().ok()?,
                zoom_hint: zoom_for_kind(
                    hit.addresstype
                        .as_deref()
                        .or(hit.kind.as_deref())
                        .unwrap_or(""),
                ),
            })
        })
        .collect())
}

fn search_open_meteo(query: &str) -> Result<Vec<SearchHit>, String> {
    let url = format!(
        "https://geocoding-api.open-meteo.com/v1/search?count=6&language=en&name={}",
        urlencoding(query)
    );
    let response = ureq::get(&url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|err| err.to_string())?;
    let body: OpenMeteoResponse = response.into_json().map_err(|err| err.to_string())?;
    Ok(body
        .results
        .unwrap_or_default()
        .into_iter()
        .map(|hit| {
            let mut parts = vec![hit.name.clone()];
            if let Some(admin) = hit.admin1 {
                parts.push(admin);
            }
            if let Some(country) = hit.country {
                parts.push(country);
            }
            SearchHit {
                name: hit.name,
                label: parts.join(", "),
                lat: hit.latitude,
                lon: hit.longitude,
                zoom_hint: zoom_for_kind(hit.feature_code.as_deref().unwrap_or("")),
            }
        })
        .collect())
}

fn zoom_for_kind(kind: &str) -> f64 {
    let kind = kind.to_ascii_lowercase();
    if kind.contains("country") || kind.starts_with("pcl") {
        4.8
    } else if kind.contains("state") || kind.contains("region") || kind.starts_with("adm1") {
        6.4
    } else if kind.contains("city") || kind.starts_with("pplc") || kind.starts_with("ppla") {
        9.5
    } else {
        8.0
    }
}

fn urlencoding(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn lon_to_tile_x(lon: f64, zoom: u32) -> f64 {
    (lon + 180.0) / 360.0 * (1u32 << zoom) as f64
}

pub fn lat_to_tile_y(lat: f64, zoom: u32) -> f64 {
    let lat = lat.clamp(-85.05112878, 85.05112878).to_radians();
    let n = (1u32 << zoom) as f64;
    (1.0 - (lat.tan() + 1.0 / lat.cos()).ln() / std::f64::consts::PI) / 2.0 * n
}

pub fn tile_x_to_lon(x: f64, zoom: u32) -> f64 {
    x / (1u32 << zoom) as f64 * 360.0 - 180.0
}

pub fn tile_y_to_lat(y: f64, zoom: u32) -> f64 {
    let n = std::f64::consts::PI - 2.0 * std::f64::consts::PI * y / (1u32 << zoom) as f64;
    n.sinh().atan().to_degrees()
}

pub fn meters_per_degree(lat: f64) -> (f64, f64) {
    let lat_m = 111_320.0;
    let lon_m = 111_320.0 * lat.to_radians().cos().max(0.01);
    (lat_m, lon_m)
}
