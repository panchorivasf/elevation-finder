use crate::geo::{lat_to_tile_y, lon_to_tile_x, tile_x_to_lon, tile_y_to_lat};
use crate::terrain::HeightField;
use mvt_reader::feature::Value;
use mvt_reader::Reader;
use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;

const USER_AGENT: &str = "ElevationFinder/0.1.1 (desktop terrain viewer)";

#[derive(Clone, Debug)]
pub struct MapLabel {
    pub name: String,
    pub kind: String,
    pub lat: f64,
    pub lon: f64,
}

pub fn load_area_labels(field: &HeightField, zoom_hint: f64) -> Result<Vec<MapLabel>, String> {
    let (west, south, east, north) = field_bounds(field);
    let zoom = label_zoom(zoom_hint);
    let template = tile_template()?;
    let x0 = lon_to_tile_x(west, zoom).floor() as i32;
    let x1 = lon_to_tile_x(east, zoom).floor() as i32;
    let y0 = lat_to_tile_y(north, zoom).floor() as i32;
    let y1 = lat_to_tile_y(south, zoom).floor() as i32;
    let n = 1i32 << zoom;

    let mut labels = Vec::new();
    for y in y0..=y1 {
        if y < 0 || y >= n {
            continue;
        }
        for x in x0..=x1 {
            let tile_x = x.rem_euclid(n) as u32;
            let url = template
                .replace("{z}", &zoom.to_string())
                .replace("{x}", &tile_x.to_string())
                .replace("{y}", &y.to_string());
            let Ok(bytes) = fetch_bytes(&url) else {
                continue;
            };
            if bytes.is_empty() {
                continue;
            }
            if let Ok(parsed) = parse_place_tile(&bytes, zoom, tile_x, y as u32) {
                labels.extend(parsed);
            }
        }
    }
    labels.retain(|label| {
        label.lon >= west && label.lon <= east && label.lat >= south && label.lat <= north
    });
    Ok(select_labels(
        labels,
        zoom_hint,
        (north + south) * 0.5,
        (west + east) * 0.5,
    ))
}

pub fn select_labels(
    mut labels: Vec<MapLabel>,
    zoom_hint: f64,
    center_lat: f64,
    center_lon: f64,
) -> Vec<MapLabel> {
    let max_rank = if zoom_hint >= 9.0 {
        3
    } else if zoom_hint >= 7.0 {
        2
    } else {
        1
    };
    let limit = if zoom_hint >= 9.0 {
        28
    } else if zoom_hint >= 7.0 {
        16
    } else {
        10
    };
    labels.retain(|label| rank(&label.kind) <= max_rank);
    labels.sort_by(|a, b| {
        rank(&a.kind).cmp(&rank(&b.kind)).then_with(|| {
            distance2(a, center_lat, center_lon)
                .partial_cmp(&distance2(b, center_lat, center_lon))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    let mut kept: Vec<MapLabel> = Vec::new();
    for label in labels {
        if kept.iter().any(|other| other.name == label.name) {
            continue;
        }
        kept.push(label);
        if kept.len() >= limit {
            break;
        }
    }
    kept
}

fn rank(kind: &str) -> u8 {
    match kind {
        "country" | "state" | "city" => 1,
        "town" => 2,
        "village" => 3,
        _ => 4,
    }
}

fn distance2(label: &MapLabel, lat: f64, lon: f64) -> f64 {
    let dlat = label.lat - lat;
    let dlon = label.lon - lon;
    dlat * dlat + dlon * dlon
}

fn label_zoom(zoom_hint: f64) -> u32 {
    (zoom_hint.round() as i32 - 2).clamp(4, 8) as u32
}

fn field_bounds(field: &HeightField) -> (f64, f64, f64, f64) {
    let (m_lat, m_lon) = crate::geo::meters_per_degree(field.origin_lat);
    let half_w = field.meters_x as f64 * field.width as f64 * 0.5;
    let half_h = field.meters_z as f64 * field.height as f64 * 0.5;
    let west = field.origin_lon - half_w / m_lon;
    let east = field.origin_lon + half_w / m_lon;
    // North is -z, so the north edge is origin_lat + half height.
    let north = field.origin_lat + half_h / m_lat;
    let south = field.origin_lat - half_h / m_lat;
    (west, south, east, north)
}

pub(crate) fn tile_template() -> Result<String, String> {
    static TEMPLATE: OnceLock<String> = OnceLock::new();
    if let Some(template) = TEMPLATE.get() {
        return Ok(template.clone());
    }
    let body = fetch_bytes("https://tiles.openfreemap.org/planet")?;
    let json: serde_json::Value =
        serde_json::from_slice(&body).map_err(|err| format!("Place-name index failed: {err}"))?;
    let template = json
        .get("tiles")
        .and_then(|tiles| tiles.get(0))
        .and_then(|tile| tile.as_str())
        .ok_or_else(|| "Place-name index did not include a tile URL.".to_string())?
        .to_string();
    let _ = TEMPLATE.set(template.clone());
    Ok(template)
}

fn label_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(8))
            .timeout_read(Duration::from_secs(12))
            .timeout_write(Duration::from_secs(12))
            .timeout(Duration::from_secs(15))
            .build()
    })
}

fn fetch_bytes(url: &str) -> Result<Vec<u8>, String> {
    let response = label_agent()
        .get(url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|err| format!("Could not download place names: {err}"))?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(4_000_000)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Could not read place names: {err}"))?;
    Ok(bytes)
}

fn parse_place_tile(
    bytes: &[u8],
    zoom: u32,
    tile_x: u32,
    tile_y: u32,
) -> Result<Vec<MapLabel>, String> {
    let reader =
        Reader::new(bytes.to_vec()).map_err(|err| format!("Place-name tile failed: {err}"))?;
    let layers = reader
        .get_layer_metadata()
        .map_err(|err| format!("Place-name tile failed: {err}"))?;
    let Some(layer) = layers.iter().find(|layer| layer.name == "place") else {
        return Ok(Vec::new());
    };
    let features = reader
        .get_features(layer.layer_index)
        .map_err(|err| format!("Place-name tile failed: {err}"))?;
    let extent = layer.extent.max(1) as f64;
    let mut labels = Vec::new();
    for feature in features {
        let Some(properties) = feature.properties.as_ref() else {
            continue;
        };
        let Some(name) =
            string_prop(properties, "name:en").or_else(|| string_prop(properties, "name"))
        else {
            continue;
        };
        let kind = string_prop(properties, "class").unwrap_or_else(|| "place".to_string());
        let Some((px, py)) = point_xy(&feature.geometry) else {
            continue;
        };
        let lon = tile_x_to_lon(tile_x as f64 + px / extent, zoom);
        let lat = tile_y_to_lat(tile_y as f64 + py / extent, zoom);
        labels.push(MapLabel {
            name,
            kind,
            lat,
            lon,
        });
    }
    Ok(labels)
}

fn string_prop(properties: &std::collections::HashMap<String, Value>, key: &str) -> Option<String> {
    match properties.get(key) {
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.clone()),
        _ => None,
    }
}

fn point_xy(geometry: &geo_types::Geometry<f32>) -> Option<(f64, f64)> {
    match geometry {
        geo_types::Geometry::Point(point) => Some((point.x() as f64, point.y() as f64)),
        geo_types::Geometry::MultiPoint(points) => points
            .0
            .first()
            .map(|point| (point.x() as f64, point.y() as f64)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(name: &str, kind: &str, lat: f64, lon: f64) -> MapLabel {
        MapLabel {
            name: name.to_string(),
            kind: kind.to_string(),
            lat,
            lon,
        }
    }

    #[test]
    fn city_zoom_keeps_towns_and_drops_hamlets() {
        let labels = vec![
            label("Curicó", "city", -34.98, -71.24),
            label("Teno", "town", -34.87, -71.16),
            label("Tiny", "hamlet", -34.99, -71.23),
        ];
        let kept = select_labels(labels, 9.5, -34.98, -71.24);
        let names: Vec<_> = kept.iter().map(|label| label.name.as_str()).collect();
        assert!(names.contains(&"Curicó"));
        assert!(names.contains(&"Teno"));
        assert!(!names.contains(&"Tiny"));
    }

    #[test]
    fn region_zoom_keeps_only_major_places() {
        let labels = vec![
            label("Santiago", "city", -33.45, -70.67),
            label("Curicó", "town", -34.98, -71.24),
        ];
        let kept = select_labels(labels, 6.4, -35.0, -71.0);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "Santiago");
    }
}
