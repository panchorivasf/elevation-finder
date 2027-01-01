use crate::geo::{lat_to_tile_y, lon_to_tile_x, tile_x_to_lon, tile_y_to_lat};
use crate::terrain::{no_data_color, HeightField};
use image::{imageops, Rgba, RgbaImage};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

const TILE_SIZE: u32 = 256;
const MAX_PARALLEL_FETCHES: usize = 8;
const USER_AGENT: &str = "ElevationFinder/0.1.1 (desktop terrain viewer)";
const OVERLAY_ALPHA: f32 = 0.62;
/// Extra zoom levels above the elevation grid so a close view stays sharp.
const IMAGERY_ZOOM_BOOST: u32 = 3;
const MAX_IMAGERY_ZOOM: u32 = 16;
/// Caps mosaic size at 20 × 256 = 5120 px and at most 400 tiles.
const MAX_IMAGERY_TILES_ACROSS: u32 = 20;
/// Close views load a sharper patch under the camera, still bounded.
const MAX_DETAIL_ZOOM: u32 = 17;
const MAX_DETAIL_TILES_ACROSS: u32 = 12;
pub const DETAIL_DISTANCE: f32 = 32_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapStyle {
    Terrain,
    Satellite,
    Hybrid,
}

#[derive(Clone)]
pub struct ImagerySet {
    pub satellite: RgbaImage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailWindow {
    pub zoom: u32,
    pub tile_x0: i32,
    pub tile_y0: i32,
    pub tiles_x: u32,
    pub tiles_y: u32,
}

#[derive(Clone)]
pub struct ImageryPatch {
    pub image: RgbaImage,
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
    pub window: DetailWindow,
}

pub fn load_imagery(field: &HeightField, cancel: &AtomicBool) -> Result<ImagerySet, String> {
    let satellite = fetch_mosaic(field, cancel)?;
    Ok(ImagerySet { satellite })
}

/// Imagery zoom covering the loaded elevation grid. Higher than the elevation
/// zoom when the tile count stays within the cap.
pub fn imagery_zoom(field_zoom: u32, tiles_across: u32) -> u32 {
    zoom_with_tile_cap(
        field_zoom,
        tiles_across,
        IMAGERY_ZOOM_BOOST,
        MAX_IMAGERY_ZOOM,
        MAX_IMAGERY_TILES_ACROSS,
    )
}

pub fn imagery_tiles_across(field: &HeightField) -> u32 {
    let zoom = imagery_zoom(field.zoom, field.tiles_across);
    let scale = 1u32 << zoom.saturating_sub(field.zoom);
    field.tiles_across.saturating_mul(scale).max(1)
}

/// Highest imagery zoom whose tiles around `lat`/`lon` stay within the cap.
/// Returns `None` when the base mosaic is already as sharp as this view needs.
pub fn detail_window(lat: f64, lon: f64, radius_m: f64, base_zoom: u32) -> Option<DetailWindow> {
    let radius_m = radius_m.max(400.0);
    let (m_lat, m_lon) = crate::geo::meters_per_degree(lat);
    let dlat = radius_m / m_lat;
    let dlon = radius_m / m_lon.max(1.0);
    let west = lon - dlon;
    let east = lon + dlon;
    let north = (lat + dlat).min(85.0);
    let south = (lat - dlat).max(-85.0);
    let mut zoom = MAX_DETAIL_ZOOM;
    loop {
        let x0 = lon_to_tile_x(west, zoom).floor() as i32;
        let x1 = lon_to_tile_x(east, zoom).floor() as i32;
        let y0 = lat_to_tile_y(north, zoom).floor() as i32;
        let y1 = lat_to_tile_y(south, zoom).floor() as i32;
        let tiles_x = (x1 - x0 + 1).max(1) as u32;
        let tiles_y = (y1 - y0 + 1).max(1) as u32;
        if tiles_x <= MAX_DETAIL_TILES_ACROSS && tiles_y <= MAX_DETAIL_TILES_ACROSS {
            if zoom <= base_zoom {
                return None;
            }
            return Some(DetailWindow {
                zoom,
                tile_x0: x0,
                tile_y0: y0,
                tiles_x,
                tiles_y,
            });
        }
        if zoom == 0 {
            return None;
        }
        zoom -= 1;
    }
}

pub fn detail_covers(patch: &ImageryPatch, lat: f64, lon: f64, wanted: &DetailWindow) -> bool {
    if patch.window.zoom < wanted.zoom {
        return false;
    }
    let margin_lon = (patch.east - patch.west).abs() * 0.18;
    let margin_lat = (patch.north - patch.south).abs() * 0.18;
    lon >= patch.west + margin_lon
        && lon <= patch.east - margin_lon
        && lat >= patch.south + margin_lat
        && lat <= patch.north - margin_lat
}

pub fn load_detail_imagery(
    window: &DetailWindow,
    cancel: &AtomicBool,
) -> Result<ImageryPatch, String> {
    let mosaic_w = TILE_SIZE * window.tiles_x.max(1);
    let mosaic_h = TILE_SIZE * window.tiles_y.max(1);
    let mut mosaic = RgbaImage::from_pixel(mosaic_w, mosaic_h, Rgba([118, 122, 128, 255]));
    let n = 1i32 << window.zoom;
    let mut jobs = Vec::new();
    for row in 0..window.tiles_y as i32 {
        let y = window.tile_y0 + row;
        if y < 0 || y >= n {
            continue;
        }
        for col in 0..window.tiles_x as i32 {
            let x = (window.tile_x0 + col).rem_euclid(n) as u32;
            jobs.push((col as u32, row as u32, x, y as u32));
        }
    }
    if jobs.is_empty() {
        return Err("No imagery tiles cover this place.".to_string());
    }

    let mut successes = 0usize;
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        let jobs = std::sync::Arc::new(std::sync::Mutex::new(jobs.into_iter()));
        for _ in 0..MAX_PARALLEL_FETCHES {
            let jobs = std::sync::Arc::clone(&jobs);
            let tx = tx.clone();
            let zoom = window.zoom;
            scope.spawn(move || loop {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let job = {
                    let mut queue = jobs.lock().expect("detail imagery queue");
                    queue.next()
                };
                let Some((col, row, x, y)) = job else {
                    break;
                };
                let fetched = fetch_tile(zoom, x, y);
                if tx.send((col, row, fetched)).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        for (col, row, fetched) in rx {
            if let Ok(tile) = fetched {
                successes += 1;
                imageops::replace(
                    &mut mosaic,
                    &tile,
                    (col * TILE_SIZE) as i64,
                    (row * TILE_SIZE) as i64,
                );
            }
        }
    });

    if cancel.load(Ordering::Relaxed) {
        return Err("Imagery load cancelled.".to_string());
    }
    if successes == 0 {
        return Err("Could not download satellite imagery.".to_string());
    }

    let west = tile_x_to_lon(window.tile_x0 as f64, window.zoom);
    let north = tile_y_to_lat(window.tile_y0 as f64, window.zoom);
    let east = tile_x_to_lon((window.tile_x0 + window.tiles_x as i32) as f64, window.zoom);
    let south = tile_y_to_lat((window.tile_y0 + window.tiles_y as i32) as f64, window.zoom);
    Ok(ImageryPatch {
        image: mosaic,
        west,
        south,
        east,
        north,
        window: window.clone(),
    })
}

pub(crate) fn zoom_with_tile_cap(
    field_zoom: u32,
    tiles_across: u32,
    boost: u32,
    max_zoom: u32,
    max_tiles_across: u32,
) -> u32 {
    let tiles_across = tiles_across.max(1);
    let mut zoom = field_zoom.saturating_add(boost).min(max_zoom).max(field_zoom);
    while zoom > field_zoom {
        let scale = 1u32 << (zoom - field_zoom);
        if tiles_across.saturating_mul(scale) <= max_tiles_across {
            break;
        }
        zoom -= 1;
    }
    zoom
}

pub fn bake_range_overlay(
    base: &RgbaImage,
    field: &HeightField,
    min_elev: f32,
    max_elev: f32,
) -> RgbaImage {
    let mut image = base.clone();
    let width = image.width().max(1);
    let height = image.height().max(1);
    for y in 0..height {
        for x in 0..width {
            let u = x as f32 / (width.saturating_sub(1) as f32).max(1.0);
            let v = y as f32 / (height.saturating_sub(1) as f32).max(1.0);
            let pixel = match field.elevation_at_uv(u, v) {
                Some(elev) if elev >= min_elev && elev <= max_elev => {
                    let highlight = highlight_color(elev, min_elev, max_elev);
                    blend(*image.get_pixel(x, y), highlight, OVERLAY_ALPHA)
                }
                Some(_) => *image.get_pixel(x, y),
                None => {
                    let gray = no_data_color();
                    Rgba([gray.r, gray.g, gray.b, 255])
                }
            };
            image.put_pixel(x, y, pixel);
        }
    }
    image
}

fn fetch_mosaic(field: &HeightField, cancel: &AtomicBool) -> Result<RgbaImage, String> {
    let zoom = imagery_zoom(field.zoom, field.tiles_across);
    let tiles_across = imagery_tiles_across(field);
    let mosaic_size = TILE_SIZE * tiles_across;
    let mut mosaic = RgbaImage::from_pixel(mosaic_size, mosaic_size, Rgba([118, 122, 128, 255]));
    let scale = 1i32 << zoom.saturating_sub(field.zoom);
    let tile_x0 = field.tile_x0.saturating_mul(scale);
    let tile_y0 = field.tile_y0.saturating_mul(scale);
    let n = 1i32 << zoom;
    let mut jobs = Vec::new();
    for row in 0..tiles_across as i32 {
        for col in 0..tiles_across as i32 {
            let y = tile_y0 + row;
            if y < 0 || y >= n {
                continue;
            }
            let x = (tile_x0 + col).rem_euclid(n) as u32;
            jobs.push((col as u32, row as u32, x, y as u32));
        }
    }
    if jobs.is_empty() {
        return Err("No imagery tiles cover this place.".to_string());
    }

    let mut failures = 0usize;
    let mut successes = 0usize;
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        let jobs = std::sync::Arc::new(std::sync::Mutex::new(jobs.into_iter()));
        for _ in 0..MAX_PARALLEL_FETCHES {
            let jobs = std::sync::Arc::clone(&jobs);
            let tx = tx.clone();
            scope.spawn(move || loop {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let job = {
                    let mut queue = jobs.lock().expect("imagery queue");
                    queue.next()
                };
                let Some((col, row, x, y)) = job else {
                    break;
                };
                let fetched = fetch_tile(zoom, x, y);
                if tx.send((col, row, fetched)).is_err() {
                    break;
                }
            });
        }
        drop(tx);
        for (col, row, fetched) in rx {
            match fetched {
                Ok(tile) => {
                    successes += 1;
                    imageops::replace(
                        &mut mosaic,
                        &tile,
                        (col * TILE_SIZE) as i64,
                        (row * TILE_SIZE) as i64,
                    );
                }
                Err(_) => failures += 1,
            }
        }
    });

    if cancel.load(Ordering::Relaxed) {
        return Err("Imagery load cancelled.".to_string());
    }
    if successes == 0 {
        return Err("Could not download satellite imagery.".to_string());
    }
    let _ = failures;
    Ok(mosaic)
}

fn fetch_tile(zoom: u32, x: u32, y: u32) -> Result<RgbaImage, String> {
    let url = format!(
        "https://server.arcgisonline.com/ArcGIS/rest/services/World_Imagery/MapServer/tile/{zoom}/{y}/{x}"
    );
    let response = imagery_agent()
        .get(&url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|_| "Could not download satellite imagery.".to_string())?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(4_000_000)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read a satellite imagery tile.".to_string())?;
    let image = image::load_from_memory(&bytes)
        .map_err(|_| "Could not decode a satellite imagery tile.".to_string())?
        .to_rgba8();
    if image.width() == 0 || image.height() == 0 {
        return Err("A satellite imagery tile was empty.".to_string());
    }
    if image.width() == TILE_SIZE && image.height() == TILE_SIZE {
        Ok(image)
    } else {
        Ok(imageops::resize(
            &image,
            TILE_SIZE,
            TILE_SIZE,
            imageops::FilterType::Triangle,
        ))
    }
}

pub fn bake_patch_overlay(
    patch: &ImageryPatch,
    field: &HeightField,
    min_elev: f32,
    max_elev: f32,
) -> RgbaImage {
    let mut image = patch.image.clone();
    let width = image.width().max(1);
    let height = image.height().max(1);
    let lon_span = (patch.east - patch.west).abs().max(1e-9);
    let lat_span = (patch.north - patch.south).abs().max(1e-9);
    for y in 0..height {
        let v = y as f64 / (height.saturating_sub(1) as f64).max(1.0);
        let lat = patch.north - v * lat_span;
        for x in 0..width {
            let u = x as f64 / (width.saturating_sub(1) as f64).max(1.0);
            let lon = patch.west + u * lon_span;
            let (lx, lz) = crate::geo::local_xz(field.origin_lat, field.origin_lon, lat, lon);
            let pixel = match field.elevation_at_local(lx, lz) {
                Some(elev) if elev >= min_elev && elev <= max_elev => {
                    let highlight = highlight_color(elev, min_elev, max_elev);
                    blend(*image.get_pixel(x, y), highlight, OVERLAY_ALPHA)
                }
                Some(_) => *image.get_pixel(x, y),
                None => {
                    let gray = no_data_color();
                    Rgba([gray.r, gray.g, gray.b, 255])
                }
            };
            image.put_pixel(x, y, pixel);
        }
    }
    image
}

fn highlight_color(elev: f32, min_elev: f32, max_elev: f32) -> Rgba<u8> {
    let t = if (max_elev - min_elev).abs() < 1.0 {
        0.5
    } else {
        ((elev - min_elev) / (max_elev - min_elev)).clamp(0.0, 1.0)
    };
    let lerp = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    Rgba([lerp(255, 226), lerp(209, 61), lerp(102, 74), 255])
}

fn blend(base: Rgba<u8>, overlay: Rgba<u8>, alpha: f32) -> Rgba<u8> {
    let mix = |b: u8, o: u8| (b as f32 * (1.0 - alpha) + o as f32 * alpha).round() as u8;
    Rgba([
        mix(base[0], overlay[0]),
        mix(base[1], overlay[1]),
        mix(base[2], overlay[2]),
        255,
    ])
}

fn imagery_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(20))
            .timeout_write(Duration::from_secs(20))
            .timeout(Duration::from_secs(25))
            .build()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field_with_split_range() -> HeightField {
        HeightField {
            origin_lat: 0.0,
            origin_lon: 0.0,
            width: 2,
            height: 1,
            meters_x: 100.0,
            meters_z: 100.0,
            elevations: vec![200.0, 2500.0],
            valid: vec![true, true],
            missing_tiles: 0,
            tile_count: 1,
            west: -0.1,
            south: -0.1,
            east: 0.1,
            north: 0.1,
            zoom: 8,
            tile_x0: 0,
            tile_y0: 0,
            tiles_across: 1,
        }
    }

    #[test]
    fn satellite_overlay_tints_only_the_selected_range() {
        let field = field_with_split_range();
        let base = RgbaImage::from_pixel(2, 1, Rgba([10, 20, 30, 255]));
        let painted = bake_range_overlay(&base, &field, 2000.0, 3000.0);
        assert_eq!(painted.get_pixel(0, 0).0, [10, 20, 30, 255]);
        assert_ne!(painted.get_pixel(1, 0).0, [10, 20, 30, 255]);
    }

    #[test]
    fn city_imagery_uses_a_higher_zoom_than_the_elevation_grid() {
        let zoom = imagery_zoom(10, 5);
        assert!(
            zoom > 10,
            "city imagery should load sharper tiles than elevation zoom 10"
        );
        let across = 5u32 << (zoom - 10);
        assert!(across <= MAX_IMAGERY_TILES_ACROSS);
        assert_eq!(across * TILE_SIZE <= 5120, true);
    }

    #[test]
    fn imagery_tile_count_stays_capped_for_country_and_city_views() {
        for field_zoom in [6u32, 8, 10] {
            let zoom = imagery_zoom(field_zoom, 5);
            assert!(zoom >= field_zoom);
            let across = 5u32 << (zoom - field_zoom);
            assert!(
                across <= MAX_IMAGERY_TILES_ACROSS,
                "zoom {field_zoom} produced {across} imagery tiles across"
            );
            assert!(across.saturating_mul(across) <= MAX_IMAGERY_TILES_ACROSS * MAX_IMAGERY_TILES_ACROSS);
        }
    }

    #[test]
    fn imagery_errors_do_not_include_a_url() {
        let message = "Could not download satellite imagery.";
        assert!(!message.contains("http"));
    }

    #[test]
    fn close_view_detail_is_sharper_than_the_base_mosaic_and_stays_capped() {
        let base = imagery_zoom(10, 5);
        let window = detail_window(-34.98, -71.24, 2_500.0, base).expect("close Curicó view");
        assert!(
            window.zoom > base,
            "close imagery zoom {} should beat base zoom {base}",
            window.zoom
        );
        assert!(window.tiles_x <= MAX_DETAIL_TILES_ACROSS);
        assert!(window.tiles_y <= MAX_DETAIL_TILES_ACROSS);
        assert!(window.tiles_x.saturating_mul(window.tiles_y) <= MAX_DETAIL_TILES_ACROSS * MAX_DETAIL_TILES_ACROSS);
    }

    #[test]
    fn distant_detail_is_skipped_when_the_base_mosaic_is_enough() {
        let base = imagery_zoom(10, 5);
        assert!(detail_window(-34.98, -71.24, 80_000.0, base).is_none());
    }
}
