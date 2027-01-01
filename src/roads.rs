use crate::geo::{lat_to_tile_y, local_xz, lon_to_tile_x, tile_x_to_lon, tile_y_to_lat};
use crate::imagery::zoom_with_tile_cap;
use crate::labels;
use crate::terrain::HeightField;
use mvt_reader::feature::Value;
use mvt_reader::Reader;
use std::collections::HashSet;
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;
use three_d::*;

const USER_AGENT: &str = "ElevationFinder/0.1.1 (desktop terrain viewer)";
const MAX_PARALLEL_FETCHES: usize = 8;
const MAX_ROAD_ZOOM: u32 = 14;
const ROAD_ZOOM_BOOST: u32 = 4;
/// Caps coverage at 20 tiles across, 400 tiles total.
const MAX_ROAD_TILES_ACROSS: u32 = 20;
const MAX_ROAD_NAMES: usize = 18;
/// High-resolution imagery sits 2.5 m above the base mesh. Keep a little more
/// clearance so draped ribbons stay visible on slopes and at distance.
const DETAIL_MESH_LIFT: f32 = 2.5;
const MIN_ROAD_LIFT: f32 = 8.0;

#[derive(Clone, Debug)]
pub struct RoadLine {
    pub class: String,
    pub points: Vec<(f64, f64)>,
}

#[derive(Clone, Debug)]
pub struct RoadName {
    pub name: String,
    pub class: String,
    pub lat: f64,
    pub lon: f64,
}

#[derive(Clone, Debug, Default)]
pub struct RoadNetwork {
    pub lines: Vec<RoadLine>,
    pub names: Vec<RoadName>,
}

pub fn road_zoom(field_zoom: u32, tiles_across: u32) -> u32 {
    zoom_with_tile_cap(
        field_zoom,
        tiles_across,
        ROAD_ZOOM_BOOST,
        MAX_ROAD_ZOOM,
        MAX_ROAD_TILES_ACROSS,
    )
}

pub fn load_roads(field: &HeightField, cancel: &AtomicBool) -> Result<RoadNetwork, String> {
    let zoom = road_zoom(field.zoom, field.tiles_across);
    let template = labels::tile_template()?;
    let (west, south, east, north) = field_bounds(field);
    let x0 = lon_to_tile_x(west, zoom).floor() as i32;
    let x1 = lon_to_tile_x(east, zoom).floor() as i32;
    let y0 = lat_to_tile_y(north, zoom).floor() as i32;
    let y1 = lat_to_tile_y(south, zoom).floor() as i32;
    let n = 1i32 << zoom;
    let mut jobs = Vec::new();
    for y in y0..=y1 {
        if y < 0 || y >= n {
            continue;
        }
        for x in x0..=x1 {
            jobs.push((x.rem_euclid(n) as u32, y as u32));
        }
    }
    if jobs.is_empty() {
        return Ok(RoadNetwork::default());
    }

    let mut lines = Vec::new();
    let mut names = Vec::new();
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        let jobs = std::sync::Arc::new(std::sync::Mutex::new(jobs.into_iter()));
        for _ in 0..MAX_PARALLEL_FETCHES {
            let jobs = std::sync::Arc::clone(&jobs);
            let tx = tx.clone();
            let template = template.clone();
            scope.spawn(move || loop {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let job = {
                    let mut queue = jobs.lock().expect("road queue");
                    queue.next()
                };
                let Some((x, y)) = job else {
                    break;
                };
                let url = template
                    .replace("{z}", &zoom.to_string())
                    .replace("{x}", &x.to_string())
                    .replace("{y}", &y.to_string());
                let parsed = fetch_bytes(&url)
                    .ok()
                    .and_then(|bytes| parse_road_tile(&bytes, zoom, x, y).ok());
                if tx.send(parsed).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        for parsed in rx {
            if let Some((tile_lines, tile_names)) = parsed {
                lines.extend(tile_lines);
                names.extend(tile_names);
            }
        }
    });

    if cancel.load(Ordering::Relaxed) {
        return Err("Road load cancelled.".to_string());
    }

    lines.retain(|line| line_in_bounds(line, west, south, east, north));
    names.retain(|name| {
        name.lon >= west && name.lon <= east && name.lat >= south && name.lat <= north
    });
    Ok(RoadNetwork {
        lines,
        names: select_road_names(names, (north + south) * 0.5, (west + east) * 0.5),
    })
}

pub fn select_road_names(
    mut names: Vec<RoadName>,
    center_lat: f64,
    center_lon: f64,
) -> Vec<RoadName> {
    names.retain(|name| !name.name.trim().is_empty() && road_name_rank(&name.class) <= 3);
    names.sort_by(|a, b| {
        road_name_rank(&a.class)
            .cmp(&road_name_rank(&b.class))
            .then_with(|| {
                distance2(a.lat, a.lon, center_lat, center_lon)
                    .partial_cmp(&distance2(b.lat, b.lon, center_lat, center_lon))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    let mut kept = Vec::new();
    let mut seen = HashSet::new();
    for name in names {
        let key = name.name.to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        kept.push(name);
        if kept.len() >= MAX_ROAD_NAMES {
            break;
        }
    }
    kept
}

pub fn half_width_meters(class: &str, camera_distance: f32) -> f32 {
    let scale = match class {
        "motorway" | "trunk" => 1.35,
        "primary" => 1.15,
        "secondary" => 1.0,
        "tertiary" => 0.88,
        _ => 0.72,
    };
    // Keep a few pixels of width at the current camera distance, then clamp so
    // a close view still looks like a road rather than a painted strip.
    (camera_distance * 0.0034 * scale).clamp(5.0, 280.0)
}

pub fn build_road_mesh(
    field: &HeightField,
    network: &RoadNetwork,
    exaggeration: f32,
    camera_distance: f32,
) -> CpuMesh {
    let mut positions = Vec::new();
    let mut colors = Vec::new();
    let mut indices = Vec::new();
    // Follow the terrain more closely than one sample per elevation cell.
    let step = (field.meters_x.min(field.meters_z) * 0.25).clamp(12.0, 48.0);
    let lift = road_lift_meters(camera_distance);
    for line in &network.lines {
        if line.points.len() < 2 {
            continue;
        }
        let half = half_width_meters(&line.class, camera_distance);
        let color = road_color(&line.class);
        let draped = drape_line(field, &line.points, exaggeration, step, lift);
        append_ribbon(
            field,
            &draped,
            half,
            exaggeration,
            lift,
            color,
            &mut positions,
            &mut colors,
            &mut indices,
        );
    }
    CpuMesh {
        positions: Positions::F32(positions),
        indices: Indices::U32(indices),
        colors: Some(colors),
        ..Default::default()
    }
}

pub fn roads_visible(show_roads: bool, style: crate::imagery::MapStyle) -> bool {
    show_roads && style != crate::imagery::MapStyle::Terrain
}

fn drape_line(
    field: &HeightField,
    points: &[(f64, f64)],
    exaggeration: f32,
    step: f32,
    lift: f32,
) -> Vec<Vec3> {
    let mut draped = Vec::new();
    for pair in points.windows(2) {
        let (x0, z0) = local_xz(field.origin_lat, field.origin_lon, pair[0].0, pair[0].1);
        let (x1, z1) = local_xz(field.origin_lat, field.origin_lon, pair[1].0, pair[1].1);
        let dx = x1 - x0;
        let dz = z1 - z0;
        let length = (dx * dx + dz * dz).sqrt();
        let pieces = ((length / step).ceil() as usize).max(1);
        for i in 0..pieces {
            if i == 0 && !draped.is_empty() {
                continue;
            }
            let t = i as f32 / pieces as f32;
            let x = x0 + dx * t;
            let z = z0 + dz * t;
            draped.push(surface_point(field, x, z, exaggeration, lift));
        }
        draped.push(surface_point(field, x1, z1, exaggeration, lift));
    }
    draped
}

fn road_lift_meters(camera_distance: f32) -> f32 {
    let depth_margin = (camera_distance * 0.0004).clamp(MIN_ROAD_LIFT - DETAIL_MESH_LIFT, 40.0);
    DETAIL_MESH_LIFT + depth_margin
}

fn surface_point(field: &HeightField, x: f32, z: f32, exaggeration: f32, lift: f32) -> Vec3 {
    let elev = field.mesh_elevation(x, z) * exaggeration + lift;
    vec3(x, elev, z)
}

fn append_ribbon(
    field: &HeightField,
    points: &[Vec3],
    half_width: f32,
    exaggeration: f32,
    lift: f32,
    color: Srgba,
    positions: &mut Vec<Vec3>,
    colors: &mut Vec<Srgba>,
    indices: &mut Vec<u32>,
) {
    if points.len() < 2 {
        return;
    }
    let start = positions.len() as u32;
    for i in 0..points.len() {
        let prev = points[i.saturating_sub(1)];
        let next = points[(i + 1).min(points.len() - 1)];
        let mut dir_x = next.x - prev.x;
        let mut dir_z = next.z - prev.z;
        let len = (dir_x * dir_x + dir_z * dir_z).sqrt();
        if len < 0.01 {
            dir_x = 1.0;
            dir_z = 0.0;
        } else {
            dir_x /= len;
            dir_z /= len;
        }
        let px = -dir_z * half_width;
        let pz = dir_x * half_width;
        let p = points[i];
        let left = surface_point(field, p.x + px, p.z + pz, exaggeration, lift);
        let right = surface_point(field, p.x - px, p.z - pz, exaggeration, lift);
        positions.push(left);
        positions.push(right);
        colors.push(color);
        colors.push(color);
    }
    for i in 0..points.len() - 1 {
        let i0 = start + (i as u32) * 2;
        indices.extend_from_slice(&[i0, i0 + 1, i0 + 2, i0 + 1, i0 + 3, i0 + 2]);
    }
}

fn road_color(class: &str) -> Srgba {
    match class {
        "motorway" | "trunk" => Srgba::new(255, 206, 84, 255),
        "primary" => Srgba::new(255, 232, 168, 255),
        "secondary" => Srgba::new(248, 248, 242, 255),
        _ => Srgba::new(236, 236, 230, 255),
    }
}

fn parse_road_tile(
    bytes: &[u8],
    zoom: u32,
    tile_x: u32,
    tile_y: u32,
) -> Result<(Vec<RoadLine>, Vec<RoadName>), String> {
    if bytes.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let reader = Reader::new(bytes.to_vec()).map_err(|err| format!("Road tile failed: {err}"))?;
    let layers = reader
        .get_layer_metadata()
        .map_err(|err| format!("Road tile failed: {err}"))?;
    let mut lines = Vec::new();
    let mut names = Vec::new();
    if let Some(layer) = layers.iter().find(|layer| layer.name == "transportation") {
        let features = reader
            .get_features(layer.layer_index)
            .map_err(|err| format!("Road tile failed: {err}"))?;
        let extent = layer.extent.max(1) as f64;
        for feature in features {
            let Some(properties) = feature.properties.as_ref() else {
                continue;
            };
            let class = string_prop(properties, "class").unwrap_or_else(|| "road".to_string());
            if !is_road_class(&class) {
                continue;
            }
            for coords in line_coords(&feature.geometry) {
                let points = coords
                    .into_iter()
                    .map(|(px, py)| tile_point_to_lat_lon(px, py, extent, zoom, tile_x, tile_y))
                    .collect::<Vec<_>>();
                if points.len() >= 2 {
                    lines.push(RoadLine {
                        class: class.clone(),
                        points,
                    });
                }
            }
        }
    }
    if let Some(layer) = layers
        .iter()
        .find(|layer| layer.name == "transportation_name")
    {
        let features = reader
            .get_features(layer.layer_index)
            .map_err(|err| format!("Road tile failed: {err}"))?;
        let extent = layer.extent.max(1) as f64;
        for feature in features {
            let Some(properties) = feature.properties.as_ref() else {
                continue;
            };
            let Some(name) =
                string_prop(properties, "name:en").or_else(|| string_prop(properties, "name"))
            else {
                continue;
            };
            let class = string_prop(properties, "class").unwrap_or_else(|| "road".to_string());
            if !is_road_class(&class) {
                continue;
            }
            let Some((lat, lon)) = line_midpoint(&feature.geometry, extent, zoom, tile_x, tile_y)
            else {
                continue;
            };
            names.push(RoadName {
                name,
                class,
                lat,
                lon,
            });
        }
    }
    Ok((lines, names))
}

fn is_road_class(class: &str) -> bool {
    matches!(
        class,
        "motorway"
            | "trunk"
            | "primary"
            | "secondary"
            | "tertiary"
            | "minor"
            | "street"
            | "residential"
            | "service"
            | "unclassified"
            | "living_street"
            | "road"
            | "motorway_link"
            | "trunk_link"
            | "primary_link"
            | "secondary_link"
            | "tertiary_link"
    )
}

fn road_name_rank(class: &str) -> u8 {
    match class {
        "motorway" | "trunk" => 1,
        "primary" => 2,
        "secondary" | "tertiary" => 3,
        _ => 4,
    }
}

fn line_coords(geometry: &geo_types::Geometry<f32>) -> Vec<Vec<(f64, f64)>> {
    match geometry {
        geo_types::Geometry::LineString(line) => {
            vec![line.0.iter().map(|c| (c.x as f64, c.y as f64)).collect()]
        }
        geo_types::Geometry::MultiLineString(lines) => lines
            .0
            .iter()
            .map(|line| line.0.iter().map(|c| (c.x as f64, c.y as f64)).collect())
            .collect(),
        _ => Vec::new(),
    }
}

fn line_midpoint(
    geometry: &geo_types::Geometry<f32>,
    extent: f64,
    zoom: u32,
    tile_x: u32,
    tile_y: u32,
) -> Option<(f64, f64)> {
    let lines = line_coords(geometry);
    let line = lines.into_iter().max_by_key(|line| line.len())?;
    if line.is_empty() {
        return None;
    }
    let (px, py) = line[line.len() / 2];
    Some(tile_point_to_lat_lon(px, py, extent, zoom, tile_x, tile_y))
}

fn tile_point_to_lat_lon(
    px: f64,
    py: f64,
    extent: f64,
    zoom: u32,
    tile_x: u32,
    tile_y: u32,
) -> (f64, f64) {
    let lon = tile_x_to_lon(tile_x as f64 + px / extent, zoom);
    let lat = tile_y_to_lat(tile_y as f64 + py / extent, zoom);
    (lat, lon)
}

fn string_prop(properties: &std::collections::HashMap<String, Value>, key: &str) -> Option<String> {
    match properties.get(key) {
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.clone()),
        _ => None,
    }
}

fn field_bounds(field: &HeightField) -> (f64, f64, f64, f64) {
    (field.west, field.south, field.east, field.north)
}

fn line_in_bounds(line: &RoadLine, west: f64, south: f64, east: f64, north: f64) -> bool {
    line.points.iter().any(|(lat, lon)| {
        *lon >= west && *lon <= east && *lat >= south && *lat <= north
    })
}

fn distance2(lat: f64, lon: f64, center_lat: f64, center_lon: f64) -> f64 {
    let dlat = lat - center_lat;
    let dlon = lon - center_lon;
    dlat * dlat + dlon * dlon
}

fn road_agent() -> &'static ureq::Agent {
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
    let response = road_agent()
        .get(url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|_| "Could not download roads.".to_string())?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(4_000_000)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read a road tile.".to_string())?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imagery::MapStyle;

    fn field() -> HeightField {
        HeightField {
            origin_lat: -35.0,
            origin_lon: -71.2,
            width: 3,
            height: 3,
            meters_x: 100.0,
            meters_z: 100.0,
            elevations: vec![200.0; 9],
            valid: vec![true; 9],
            missing_tiles: 0,
            tile_count: 1,
            west: -71.3,
            south: -35.1,
            east: -71.1,
            north: -34.9,
            zoom: 10,
            tile_x0: 0,
            tile_y0: 0,
            tiles_across: 5,
        }
    }

    #[test]
    fn city_roads_use_a_higher_zoom_than_elevation_without_unbounded_tiles() {
        let zoom = road_zoom(10, 5);
        assert!(zoom > 10);
        assert!(zoom <= MAX_ROAD_ZOOM);
        let across = 5u32 << (zoom - 10);
        assert!(across <= MAX_ROAD_TILES_ACROSS);
    }

    #[test]
    fn hiding_roads_hides_the_overlay_on_satellite_and_hybrid() {
        assert!(roads_visible(true, MapStyle::Hybrid));
        assert!(roads_visible(true, MapStyle::Satellite));
        assert!(!roads_visible(false, MapStyle::Hybrid));
        assert!(!roads_visible(true, MapStyle::Terrain));
    }

    #[test]
    fn road_names_keep_major_routes_and_drop_duplicates() {
        let names = vec![
            RoadName {
                name: "Ruta 5".to_string(),
                class: "motorway".to_string(),
                lat: -34.98,
                lon: -71.24,
            },
            RoadName {
                name: "Ruta 5".to_string(),
                class: "motorway".to_string(),
                lat: -34.97,
                lon: -71.23,
            },
            RoadName {
                name: "Camino local".to_string(),
                class: "residential".to_string(),
                lat: -34.99,
                lon: -71.25,
            },
        ];
        let kept = select_road_names(names, -34.98, -71.24);
        let labels: Vec<_> = kept.iter().map(|name| name.name.as_str()).collect();
        assert_eq!(labels, vec!["Ruta 5"]);
    }

    #[test]
    fn draped_road_mesh_sits_above_the_terrain() {
        let field = field();
        let network = RoadNetwork {
            lines: vec![RoadLine {
                class: "primary".to_string(),
                points: vec![(-35.0, -71.22), (-35.0, -71.18)],
            }],
            names: Vec::new(),
        };
        let mesh = build_road_mesh(&field, &network, 1.6, 20_000.0);
        let positions = match mesh.positions {
            Positions::F32(positions) => positions,
            _ => panic!("road mesh positions should be f32"),
        };
        assert!(positions.len() >= 4);
        for point in positions {
            assert!(
                point.y > 200.0 * 1.6 + DETAIL_MESH_LIFT,
                "road vertices must stay above the terrain"
            );
        }
        match mesh.indices {
            Indices::U32(indices) => assert!(!indices.is_empty()),
            _ => panic!("road mesh should use u32 indices"),
        }
    }

    #[test]
    fn close_camera_uses_a_narrower_road_than_a_distant_view() {
        let far = half_width_meters("primary", 60_000.0);
        let near = half_width_meters("primary", 1_200.0);
        assert!(far > near);
        assert!(near >= 5.0);
    }

    #[test]
    fn draped_roads_stay_above_sloped_terrain_and_detail_imagery() {
        let width = 9usize;
        let mut elevations = Vec::new();
        for z in 0..width {
            for x in 0..width {
                elevations.push(180.0 + x as f32 * 18.0 + z as f32 * 7.0);
            }
        }
        let field = HeightField {
            origin_lat: -35.0,
            origin_lon: -71.2,
            width,
            height: width,
            meters_x: 250.0,
            meters_z: 250.0,
            elevations,
            valid: vec![true; width * width],
            missing_tiles: 0,
            tile_count: 1,
            west: -71.3,
            south: -35.1,
            east: -71.1,
            north: -34.9,
            zoom: 10,
            tile_x0: 0,
            tile_y0: 0,
            tiles_across: 5,
        };
        let exaggeration = 1.6;
        let network = RoadNetwork {
            lines: vec![RoadLine {
                class: "residential".to_string(),
                points: vec![(-35.008, -71.208), (-34.992, -71.192)],
            }],
            names: Vec::new(),
        };
        let mesh = build_road_mesh(&field, &network, exaggeration, 8_000.0);
        let positions = match mesh.positions {
            Positions::F32(positions) => positions,
            _ => panic!("road mesh positions should be f32"),
        };
        assert!(
            positions.len() >= 16,
            "a long road should be subdivided so it can follow the terrain"
        );
        for point in &positions {
            let terrain = field.mesh_elevation(point.x, point.z) * exaggeration + DETAIL_MESH_LIFT;
            assert!(
                point.y > terrain,
                "road vertex {:.2} sank into terrain {:.2} at ({:.1}, {:.1})",
                point.y,
                terrain,
                point.x,
                point.z
            );
        }
        match mesh.indices {
            Indices::U32(indices) => {
                assert!(indices.len() >= 12, "the draped road should form a continuous ribbon")
            }
            _ => panic!("road mesh should use u32 indices"),
        }
    }
}
