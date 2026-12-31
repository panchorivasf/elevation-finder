use crate::geo::{lat_to_tile_y, lon_to_tile_x, meters_per_degree, tile_x_to_lon, tile_y_to_lat};
use image::GenericImageView;
use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;
use three_d::*;

const TILE_SIZE: u32 = 512;
const TILE_RADIUS: i32 = 2;
const MAX_PARALLEL_FETCHES: usize = 8;
const USER_AGENT: &str = "ElevationFinder/0.1.1 (desktop terrain viewer)";

#[derive(Clone)]
pub struct HeightField {
    pub origin_lat: f64,
    pub origin_lon: f64,
    pub width: usize,
    pub height: usize,
    pub meters_x: f32,
    pub meters_z: f32,
    pub elevations: Vec<f32>,
    /// False where a tile has not arrived or failed. Those samples are not elevations.
    pub valid: Vec<bool>,
    pub missing_tiles: usize,
    pub tile_count: usize,
    /// Geographic edges of the loaded tile grid. North is the top of row 0.
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

impl HeightField {
    pub fn elevation_at_local(&self, x: f32, z: f32) -> Option<f32> {
        let (_, _, index) = self.sample_index(x, z)?;
        if !self.valid.get(index).copied().unwrap_or(false) {
            return None;
        }
        Some(self.elevations[index])
    }

    fn sample_index(&self, x: f32, z: f32) -> Option<(usize, usize, usize)> {
        let u = (x / self.meters_x) + (self.width as f32 - 1.0) * 0.5;
        // North is -z, and row 0 of the elevation grid is the north edge.
        let v = (self.height as f32 - 1.0) * 0.5 + (z / self.meters_z);
        if u < 0.0 || v < 0.0 || u > (self.width - 1) as f32 || v > (self.height - 1) as f32 {
            return None;
        }
        let x0 = u.floor() as usize;
        let z0 = v.floor() as usize;
        Some((x0, z0, z0 * self.width + x0))
    }

    fn sample_valid(&self, x: usize, z: usize) -> bool {
        self.valid
            .get(z * self.width + x)
            .copied()
            .unwrap_or(false)
    }
}

pub fn load_heightfield<F>(
    lat: f64,
    lon: f64,
    zoom_hint: f64,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<HeightField, String>
where
    F: FnMut(&HeightField, usize, usize, bool),
{
    let grid = TileGrid::new(lat, lon, zoom_hint)?;
    let mut field = grid.empty_field();
    let total = grid.jobs.len();
    on_progress(&field, 0, total, false);

    let (result_tx, result_rx) = mpsc::channel();
    let jobs = Arc::new(Mutex::new(grid.jobs.clone().into_iter()));
    let mut tiles = HashMap::new();
    let mut failures = Vec::new();
    let mut finished = 0usize;
    let abort = AtomicBool::new(false);
    let succeeded = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);

    thread::scope(|scope| {
        for _ in 0..MAX_PARALLEL_FETCHES.min(total.max(1)) {
            let jobs = Arc::clone(&jobs);
            let result_tx = result_tx.clone();
            let abort = &abort;
            let succeeded = &succeeded;
            let failed = &failed;
            scope.spawn(move || loop {
                if cancel.load(Ordering::Relaxed) || abort.load(Ordering::Relaxed) {
                    break;
                }
                let job = {
                    let mut queue = jobs.lock().expect("tile queue");
                    queue.next()
                };
                let Some((dx, dy, x, y)) = job else {
                    break;
                };
                let fetched = fetch_tile_with_retry(grid.zoom, x, y, cancel, abort);
                match &fetched {
                    Ok(_) => {
                        succeeded.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        // Stop before taking another tile. Waiting for the
                        // collector would let each worker start a third round.
                        if succeeded.load(Ordering::Relaxed) == 0
                            && failed.fetch_add(1, Ordering::Relaxed) + 1 >= MAX_PARALLEL_FETCHES
                        {
                            abort.store(true, Ordering::Relaxed);
                        }
                    }
                }
                if result_tx.send((dx, dy, fetched)).is_err() {
                    break;
                }
            });
        }
        drop(result_tx);

        for (dx, dy, fetched) in result_rx {
            finished += 1;
            match fetched {
                Ok(image) => {
                    grid.stamp(&mut field, dx, dy, &image);
                    tiles.insert((dx, dy), ());
                    if !cancel.load(Ordering::Relaxed) {
                        on_progress(&field, finished, total, true);
                    }
                }
                Err(err) => {
                    failures.push(err);
                    // A fully stalled host should not keep the view blank while
                    // the remaining tiles each wait out their own timeout.
                    if tiles.is_empty() && failures.len() >= MAX_PARALLEL_FETCHES {
                        abort.store(true, Ordering::Relaxed);
                    }
                    if !cancel.load(Ordering::Relaxed) {
                        on_progress(&field, finished, total, !tiles.is_empty());
                    }
                }
            }
        }
    });

    if cancel.load(Ordering::Relaxed) {
        return Err("Terrain load cancelled.".to_string());
    }
    if tiles.is_empty() {
        return Err(failures
            .into_iter()
            .next()
            .unwrap_or_else(|| "No elevation tiles could be downloaded.".to_string()));
    }
    field.missing_tiles = total.saturating_sub(tiles.len());
    field.tile_count = total;
    on_progress(&field, finished, total, true);
    Ok(field)
}

struct TileGrid {
    zoom: u32,
    jobs: Vec<(i32, i32, u32, u32)>,
    origin_lat: f64,
    origin_lon: f64,
    west: f64,
    south: f64,
    east: f64,
    north: f64,
    samples: usize,
    meters_x: f32,
    meters_z: f32,
}

impl TileGrid {
    fn new(lat: f64, lon: f64, zoom_hint: f64) -> Result<Self, String> {
        let zoom = zoom_hint.round().clamp(6.0, 10.0) as u32;
        let center_x = lon_to_tile_x(lon, zoom).floor() as i32;
        let center_y = lat_to_tile_y(lat, zoom).floor() as i32;
        let n = 1i32 << zoom;
        let mut jobs = Vec::new();
        for dy in -TILE_RADIUS..=TILE_RADIUS {
            for dx in -TILE_RADIUS..=TILE_RADIUS {
                let x = (center_x + dx).rem_euclid(n);
                let y = center_y + dy;
                if y < 0 || y >= n {
                    continue;
                }
                jobs.push((dx, dy, x as u32, y as u32));
            }
        }
        if jobs.is_empty() {
            return Err("No elevation tiles cover this place.".to_string());
        }
        let step = 4usize;
        let tiles_across = (TILE_RADIUS * 2 + 1) as usize;
        let samples = (TILE_SIZE as usize / step) * tiles_across;
        let west = tile_x_to_lon((center_x - TILE_RADIUS) as f64, zoom);
        let north = tile_y_to_lat((center_y - TILE_RADIUS) as f64, zoom);
        let east = tile_x_to_lon((center_x + TILE_RADIUS + 1) as f64, zoom);
        let south = tile_y_to_lat((center_y + TILE_RADIUS + 1) as f64, zoom);
        let origin_lat = (north + south) * 0.5;
        let origin_lon = (west + east) * 0.5;
        let (m_lat, m_lon) = meters_per_degree(origin_lat);
        let meters_x = ((east - west).abs() * m_lon / (samples.saturating_sub(1) as f64)) as f32;
        let meters_z = ((north - south).abs() * m_lat / (samples.saturating_sub(1) as f64)) as f32;
        Ok(Self {
            zoom,
            jobs,
            origin_lat,
            origin_lon,
            west,
            south,
            east,
            north,
            samples,
            meters_x: meters_x.max(1.0),
            meters_z: meters_z.max(1.0),
        })
    }

    fn empty_field(&self) -> HeightField {
        HeightField {
            origin_lat: self.origin_lat,
            origin_lon: self.origin_lon,
            width: self.samples,
            height: self.samples,
            meters_x: self.meters_x,
            meters_z: self.meters_z,
            elevations: vec![0.0; self.samples * self.samples],
            valid: vec![false; self.samples * self.samples],
            missing_tiles: 0,
            tile_count: self.jobs.len(),
            west: wrap_longitude(self.west),
            south: self.south,
            east: wrap_longitude(self.east),
            north: self.north,
        }
    }

    fn stamp(&self, field: &mut HeightField, dx: i32, dy: i32, image: &image::DynamicImage) {
        let step = 4usize;
        let tx = (dx + TILE_RADIUS) as usize;
        let ty = (dy + TILE_RADIUS) as usize;
        for py in (0..TILE_SIZE as usize).step_by(step) {
            for px in (0..TILE_SIZE as usize).step_by(step) {
                let sx = tx * (TILE_SIZE as usize / step) + px / step;
                let sy = ty * (TILE_SIZE as usize / step) + py / step;
                let index = sy * self.samples + sx;
                field.elevations[index] = decode_terrarium(image, px as u32, py as u32);
                field.valid[index] = true;
            }
        }
    }
}

fn wrap_longitude(lon: f64) -> f64 {
    let mut wrapped = lon;
    while wrapped > 180.0 {
        wrapped -= 360.0;
    }
    while wrapped < -180.0 {
        wrapped += 360.0;
    }
    wrapped
}

fn tile_agent() -> &'static ureq::Agent {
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

fn fetch_tile_with_retry(
    zoom: u32,
    x: u32,
    y: u32,
    cancel: &AtomicBool,
    abort: &AtomicBool,
) -> Result<image::DynamicImage, String> {
    match fetch_tile(zoom, x, y) {
        Ok(image) => Ok(image),
        Err(first) => {
            if cancel.load(Ordering::Relaxed) || abort.load(Ordering::Relaxed) {
                return Err(first);
            }
            fetch_tile(zoom, x, y).map_err(|_| first)
        }
    }
}

fn fetch_tile(zoom: u32, x: u32, y: u32) -> Result<image::DynamicImage, String> {
    let url = format!("https://tiles.mapterhorn.com/{zoom}/{x}/{y}.webp");
    let response = tile_agent()
        .get(&url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|_| {
            format!("Could not download elevation tiles. The connection timed out or failed.")
        })?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(8_000_000)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read an elevation tile. The connection timed out or failed.".to_string())?;
    let image = image::load_from_memory(&bytes)
        .map_err(|_| format!("Could not decode elevation tile {zoom}/{x}/{y}."))?;
    if image.width() == 0 || image.height() == 0 {
        return Err(format!("Elevation tile {zoom}/{x}/{y} was empty."));
    }
    Ok(image)
}

pub(crate) fn no_data_color() -> Srgba {
    Srgba::new(118, 122, 128, 255)
}

fn decode_terrarium(image: &image::DynamicImage, x: u32, y: u32) -> f32 {
    let pixel = image.get_pixel(
        x.min(image.width().saturating_sub(1)),
        y.min(image.height().saturating_sub(1)),
    );
    let r = pixel[0] as f32;
    let g = pixel[1] as f32;
    let b = pixel[2] as f32;
    (r * 256.0 + g + b / 256.0) - 32768.0
}

pub fn build_mesh(field: &HeightField, min_elev: f32, max_elev: f32, exaggeration: f32) -> CpuMesh {
    let w = field.width;
    let h = field.height;
    let mut positions = Vec::with_capacity(w * h);
    let mut colors = Vec::with_capacity(w * h);
    let mut normals = vec![vec3(0.0, 1.0, 0.0); w * h];

    for z in 0..h {
        for x in 0..w {
            let valid = field.sample_valid(x, z);
            let elev = if valid { field.elevations[z * w + x] } else { 0.0 };
            let px = (x as f32 - (w as f32 - 1.0) * 0.5) * field.meters_x;
            // Row 0 is north. North is -z so the map is not mirrored.
            let pz = (z as f32 - (h as f32 - 1.0) * 0.5) * field.meters_z;
            positions.push(vec3(px, elev * exaggeration, pz));
            colors.push(if valid {
                color_for_elevation(elev, min_elev, max_elev)
            } else {
                no_data_color()
            });
        }
    }

    for z in 0..h {
        for x in 0..w {
            if !field.sample_valid(x, z) {
                normals[z * w + x] = vec3(0.0, 1.0, 0.0);
                continue;
            }
            let left = neighbor_elevation(field, x.saturating_sub(1), z, x, z);
            let right = neighbor_elevation(field, (x + 1).min(w - 1), z, x, z);
            let north = neighbor_elevation(field, x, z.saturating_sub(1), x, z);
            let south = neighbor_elevation(field, x, (z + 1).min(h - 1), x, z);
            let dx = (right - left) * exaggeration / (2.0 * field.meters_x);
            // +z points south, so the southward slope is the z derivative.
            let dz = (south - north) * exaggeration / (2.0 * field.meters_z);
            normals[z * w + x] = vec3(-dx, 1.0, -dz).normalize();
        }
    }

    let mut indices = Vec::with_capacity((w - 1) * (h - 1) * 6);
    for z in 0..h - 1 {
        for x in 0..w - 1 {
            let i = (z * w + x) as u32;
            let right = i + 1;
            let down = i + w as u32;
            let down_right = down + 1;
            indices.extend_from_slice(&[i, down, right, right, down, down_right]);
        }
    }

    CpuMesh {
        positions: Positions::F32(positions),
        indices: Indices::U32(indices),
        normals: Some(normals),
        colors: Some(colors),
        ..Default::default()
    }
}

fn neighbor_elevation(field: &HeightField, x: usize, z: usize, fallback_x: usize, fallback_z: usize) -> f32 {
    if field.sample_valid(x, z) {
        field.elevations[z * field.width + x]
    } else {
        field.elevations[fallback_z * field.width + fallback_x]
    }
}

pub(crate) fn color_for_elevation(elev: f32, min_elev: f32, max_elev: f32) -> Srgba {
    let base = if elev <= 0.5 {
        Srgba::new(46, 92, 138, 255)
    } else if elev < 400.0 {
        Srgba::new(92, 138, 78, 255)
    } else if elev < 1200.0 {
        Srgba::new(126, 148, 82, 255)
    } else if elev < 2200.0 {
        Srgba::new(150, 132, 92, 255)
    } else if elev < 3500.0 {
        Srgba::new(168, 164, 156, 255)
    } else {
        Srgba::new(232, 236, 240, 255)
    };

    if elev >= min_elev && elev <= max_elev {
        let t = if (max_elev - min_elev).abs() < 1.0 {
            0.5
        } else {
            ((elev - min_elev) / (max_elev - min_elev)).clamp(0.0, 1.0)
        };
        let highlight = lerp_color(
            Srgba::new(255, 209, 102, 255),
            Srgba::new(226, 61, 74, 255),
            t,
        );
        mix(base, highlight, 0.72)
    } else {
        base
    }
}

fn mix(a: Srgba, b: Srgba, t: f32) -> Srgba {
    lerp_color(a, b, t)
}

fn lerp_color(a: Srgba, b: Srgba, t: f32) -> Srgba {
    let lerp = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Srgba::new(lerp(a.r, b.r), lerp(a.g, b.g), lerp(a.b, b.b), 255)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn terrarium_decode_matches_known_sea_level_and_rejects_empty_extent() {
        let mut image = RgbImage::new(2, 2);
        // Terrarium encoding of 0 m is RGB (128, 0, 0).
        image.put_pixel(0, 0, Rgb([128, 0, 0]));
        // 1000 m = 32768 + 1000 = 33768 = 131 * 256 + 232.
        image.put_pixel(1, 0, Rgb([131, 232, 0]));
        image.put_pixel(1, 1, Rgb([131, 232, 0]));
        let dynamic = image::DynamicImage::ImageRgb8(image);
        assert!((decode_terrarium(&dynamic, 0, 0) - 0.0).abs() < 0.01);
        assert!((decode_terrarium(&dynamic, 1, 0) - 1000.0).abs() < 0.01);
        // Coordinates past the edge clamp instead of panicking.
        assert!((decode_terrarium(&dynamic, 50, 50) - 1000.0).abs() < 0.01);
    }

    #[test]
    fn southern_hemisphere_place_lands_inside_its_heightfield() {
        let field = HeightField {
            origin_lat: -35.11,
            origin_lon: -71.28,
            width: 128,
            height: 128,
            meters_x: 800.0,
            meters_z: 800.0,
            elevations: vec![420.0; 128 * 128],
            valid: vec![true; 128 * 128],
            missing_tiles: 0,
            tile_count: 25,
            west: -71.8,
            south: -35.6,
            east: -70.8,
            north: -34.6,
        };
        let (m_lat, m_lon) = meters_per_degree(field.origin_lat);
        let lat = -34.9853680;
        let lon = -71.2393705;
        let (x, z) = crate::geo::local_xz(field.origin_lat, field.origin_lon, lat, lon);
        let _ = (m_lat, m_lon);
        let elev = field
            .elevation_at_local(x, z)
            .expect("Curicó should fall inside a field centered nearby");
        assert!((elev - 420.0).abs() < 0.01);
        assert!(z < 0.0, "a point north of the origin should have negative z");
    }

    #[test]
    fn mesh_places_north_on_negative_z_and_east_on_positive_x() {
        let field = HeightField {
            origin_lat: -35.0,
            origin_lon: -71.2,
            width: 3,
            height: 3,
            meters_x: 100.0,
            meters_z: 100.0,
            elevations: vec![10.0; 9],
            valid: vec![true; 9],
            missing_tiles: 0,
            tile_count: 1,
            west: -71.3,
            south: -35.1,
            east: -71.1,
            north: -34.9,
        };
        let mesh = build_mesh(&field, 0.0, 100.0, 1.0);
        let positions = match mesh.positions {
            Positions::F32(positions) => positions,
            _ => panic!("mesh positions should be f32"),
        };
        let northwest = positions[0];
        let northeast = positions[2];
        let southwest = positions[6];
        assert!(northwest.z < 0.0 && northeast.z < 0.0, "north edge must be -z");
        assert!(southwest.z > 0.0, "south edge must be +z");
        assert!(northwest.x < 0.0, "west edge must be -x");
        assert!(northeast.x > 0.0, "east edge must be +x");
        // Looking north, east is on the right: northeast is to the right of northwest.
        assert!(northeast.x > northwest.x);
    }

    #[test]
    fn city_zoom_for_curico_uses_valid_southern_tiles() {
        let zoom = 9.5f64.round().clamp(6.0, 10.0) as u32;
        assert_eq!(zoom, 10);
        let lat = -34.9853680;
        let lon = -71.2393705;
        let x = lon_to_tile_x(lon, zoom).floor() as i32;
        let y = lat_to_tile_y(lat, zoom).floor() as i32;
        let n = 1i32 << zoom;
        assert!(x >= 0 && x < n);
        assert!(y > n / 2, "southern latitudes sit in the lower half of the tile grid");
        assert!(y >= 0 && y < n);
    }

    #[test]
    fn no_data_is_never_highlighted() {
        let field = HeightField {
            origin_lat: 0.0,
            origin_lon: 0.0,
            width: 2,
            height: 1,
            meters_x: 100.0,
            meters_z: 100.0,
            elevations: vec![0.0, 0.0],
            valid: vec![true, false],
            missing_tiles: 1,
            tile_count: 2,
            west: -0.1,
            south: -0.1,
            east: 0.1,
            north: 0.1,
        };
        // A range that includes 0 m would highlight a false sea-level fill.
        let mesh = build_mesh(&field, 0.0, 3000.0, 1.0);
        let colors = mesh.colors.expect("mesh colors");
        let measured = colors[0];
        let missing = colors[1];
        assert_eq!((missing.r, missing.g, missing.b), (118, 122, 128));
        assert_ne!(
            (missing.r, missing.g, missing.b),
            (measured.r, measured.g, measured.b),
            "no-data must not use the highlight or ocean color of a measured 0 m sample"
        );
        assert!(field.elevation_at_local(-50.0, 0.0).is_some());
        assert!(
            field.elevation_at_local(50.0, 0.0).is_none(),
            "no-data must not report an elevation"
        );
    }

    #[test]
    fn sea_level_samples_use_the_ocean_color() {
        let ocean = color_for_elevation(0.0, 500.0, 3000.0);
        assert_eq!((ocean.r, ocean.g, ocean.b), (46, 92, 138));
        let land = color_for_elevation(40.0, 500.0, 3000.0);
        assert_ne!((land.r, land.g, land.b), (46, 92, 138));
    }
}
