use crate::geo::{lat_to_tile_y, lon_to_tile_x, meters_per_degree, tile_x_to_lon, tile_y_to_lat};
use image::GenericImageView;
use std::collections::HashMap;
use std::io::Read;
use three_d::*;

const TILE_SIZE: u32 = 512;
const USER_AGENT: &str = "ElevationFinder/1.0 (desktop terrain viewer)";

#[derive(Clone)]
pub struct HeightField {
    pub origin_lat: f64,
    pub origin_lon: f64,
    pub width: usize,
    pub height: usize,
    pub meters_x: f32,
    pub meters_z: f32,
    pub elevations: Vec<f32>,
}

impl HeightField {
    pub fn elevation_at_local(&self, x: f32, z: f32) -> Option<f32> {
        let u = (x / self.meters_x) + (self.width as f32 - 1.0) * 0.5;
        let v = (self.height as f32 - 1.0) * 0.5 - (z / self.meters_z);
        if u < 0.0 || v < 0.0 || u > (self.width - 1) as f32 || v > (self.height - 1) as f32 {
            return None;
        }
        let x0 = u.floor() as usize;
        let z0 = v.floor() as usize;
        Some(self.elevations[z0 * self.width + x0])
    }
}

pub fn load_heightfield(lat: f64, lon: f64, zoom_hint: f64) -> Result<HeightField, String> {
    let zoom = zoom_hint.round().clamp(6.0, 10.0) as u32;
    let tile_radius = 2;
    let center_x = lon_to_tile_x(lon, zoom).floor() as i32;
    let center_y = lat_to_tile_y(lat, zoom).floor() as i32;
    let n = 1i32 << zoom;

    let mut tiles = HashMap::new();
    for dy in -tile_radius..=tile_radius {
        for dx in -tile_radius..=tile_radius {
            let x = (center_x + dx).rem_euclid(n);
            let y = center_y + dy;
            if y < 0 || y >= n {
                continue;
            }
            tiles.insert((dx, dy), fetch_tile(zoom, x as u32, y as u32)?);
        }
    }

    let step = 4usize;
    let tiles_across = (tile_radius * 2 + 1) as usize;
    let samples = (TILE_SIZE as usize / step) * tiles_across;
    let mut elevations = vec![0.0f32; samples * samples];

    let west = tile_x_to_lon((center_x - tile_radius) as f64, zoom);
    let north = tile_y_to_lat((center_y - tile_radius) as f64, zoom);
    let east = tile_x_to_lon((center_x + tile_radius + 1) as f64, zoom);
    let south = tile_y_to_lat((center_y + tile_radius + 1) as f64, zoom);
    let origin_lat = (north + south) * 0.5;
    let origin_lon = (west + east) * 0.5;
    let (m_lat, m_lon) = meters_per_degree(origin_lat);
    let meters_x = ((east - west).abs() * m_lon / (samples.saturating_sub(1) as f64)) as f32;
    let meters_z = ((north - south).abs() * m_lat / (samples.saturating_sub(1) as f64)) as f32;

    for ty in 0..tiles_across {
        for tx in 0..tiles_across {
            let dx = tx as i32 - tile_radius;
            let dy = ty as i32 - tile_radius;
            let tile = tiles.get(&(dx, dy));
            for py in (0..TILE_SIZE as usize).step_by(step) {
                for px in (0..TILE_SIZE as usize).step_by(step) {
                    let sx = tx * (TILE_SIZE as usize / step) + px / step;
                    let sy = ty * (TILE_SIZE as usize / step) + py / step;
                    let elev = tile
                        .map(|img| decode_terrarium(img, px as u32, py as u32))
                        .unwrap_or(0.0);
                    elevations[sy * samples + sx] = elev;
                }
            }
        }
    }

    Ok(HeightField {
        origin_lat,
        origin_lon,
        width: samples,
        height: samples,
        meters_x: meters_x.max(1.0),
        meters_z: meters_z.max(1.0),
        elevations,
    })
}

fn fetch_tile(zoom: u32, x: u32, y: u32) -> Result<image::DynamicImage, String> {
    let url = format!("https://tiles.mapterhorn.com/{zoom}/{x}/{y}.webp");
    let response = ureq::get(&url)
        .set("User-Agent", USER_AGENT)
        .call()
        .map_err(|err| format!("terrain tile {zoom}/{x}/{y}: {err}"))?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .read_to_end(&mut bytes)
        .map_err(|err| err.to_string())?;
    image::load_from_memory(&bytes).map_err(|err| err.to_string())
}

fn decode_terrarium(image: &image::DynamicImage, x: u32, y: u32) -> f32 {
    let pixel = image.get_pixel(x.min(image.width() - 1), y.min(image.height() - 1));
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
            let elev = field.elevations[z * w + x];
            let px = (x as f32 - (w as f32 - 1.0) * 0.5) * field.meters_x;
            let pz = ((h as f32 - 1.0) * 0.5 - z as f32) * field.meters_z;
            positions.push(vec3(px, elev * exaggeration, pz));
            colors.push(color_for_elevation(elev, min_elev, max_elev));
        }
    }

    for z in 0..h {
        for x in 0..w {
            let left = field.elevations[z * w + x.saturating_sub(1)];
            let right = field.elevations[z * w + (x + 1).min(w - 1)];
            let down = field.elevations[z.saturating_sub(1) * w + x];
            let up = field.elevations[(z + 1).min(h - 1) * w + x];
            let dx = (right - left) * exaggeration / (2.0 * field.meters_x);
            let dz = (up - down) * exaggeration / (2.0 * field.meters_z);
            normals[z * w + x] = vec3(-dx, 1.0, dz).normalize();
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

fn color_for_elevation(elev: f32, min_elev: f32, max_elev: f32) -> Srgba {
    let base = if elev < 0.0 {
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
