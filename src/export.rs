use crate::terrain::{color_for_elevation, HeightField};
use image::{ImageFormat, Rgba, RgbaImage};
use std::fs::File;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

const OVERLAY_IMAGE: &str = "overlay.png";
const OVERLAY_KML: &str = "doc.kml";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LatLonBox {
    pub north: f64,
    pub south: f64,
    pub east: f64,
    pub west: f64,
}

pub struct OverlayExport {
    pub kml: String,
    pub png: Vec<u8>,
}

pub fn overlay_bounds(field: &HeightField) -> LatLonBox {
    LatLonBox {
        north: field.north,
        south: field.south,
        east: field.east,
        west: field.west,
    }
}

/// North-up image of the selected elevation range. Row 0 is north, column 0 is west.
/// Samples outside the range, and samples with no elevation, are fully transparent.
pub fn render_overlay_image(field: &HeightField, min_elev: f32, max_elev: f32) -> RgbaImage {
    let mut image = RgbaImage::new(field.width as u32, field.height as u32);
    for y in 0..field.height {
        for x in 0..field.width {
            let index = y * field.width + x;
            let pixel = if field.valid.get(index).copied().unwrap_or(false) {
                let elev = field.elevations[index];
                if elev >= min_elev && elev <= max_elev {
                    let color = color_for_elevation(elev, min_elev, max_elev);
                    Rgba([color.r, color.g, color.b, 255])
                } else {
                    Rgba([0, 0, 0, 0])
                }
            } else {
                Rgba([0, 0, 0, 0])
            };
            image.put_pixel(x as u32, y as u32, pixel);
        }
    }
    image
}

pub fn selected_export_range(min_text: &str, max_text: &str) -> Result<(f32, f32), String> {
    if min_text.trim().is_empty() || max_text.trim().is_empty() {
        return Err(
            "Select a minimum and maximum elevation before exporting a Google Earth overlay."
                .to_string(),
        );
    }
    let min: f32 = min_text.trim().parse().map_err(|_| {
        "Enter numeric minimum and maximum elevations before exporting.".to_string()
    })?;
    let max: f32 = max_text.trim().parse().map_err(|_| {
        "Enter numeric minimum and maximum elevations before exporting.".to_string()
    })?;
    if min > max {
        return Err("Minimum elevation must be less than or equal to the maximum.".to_string());
    }
    Ok((min, max))
}

pub fn build_overlay(
    field: &HeightField,
    min_elev: f32,
    max_elev: f32,
    place_name: &str,
) -> Result<OverlayExport, String> {
    if field.width == 0 || field.height == 0 {
        return Err("There is no terrain image to export.".to_string());
    }
    if !(field.north > field.south) || (field.east - field.west).abs() < f64::EPSILON {
        return Err("The loaded area does not have usable map bounds.".to_string());
    }
    let bounds = overlay_bounds(field);
    let image = render_overlay_image(field, min_elev, max_elev);
    let mut png = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|_| "Could not encode the elevation image.".to_string())?;
    let kml = overlay_kml(place_name, bounds, min_elev, max_elev);
    Ok(OverlayExport { kml, png })
}

pub fn write_kmz(path: &Path, overlay: &OverlayExport) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|_| format!("Could not create the folder for {}.", path.display()))?;
        }
    }
    let file = File::create(path).map_err(|_| format!("Could not write {}.", path.display()))?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    zip.start_file(OVERLAY_KML, options)
        .map_err(|_| "Could not start the Google Earth overlay file.".to_string())?;
    zip.write_all(overlay.kml.as_bytes())
        .map_err(|_| "Could not write the Google Earth overlay description.".to_string())?;
    zip.start_file(OVERLAY_IMAGE, options)
        .map_err(|_| "Could not add the elevation image to the overlay file.".to_string())?;
    zip.write_all(&overlay.png)
        .map_err(|_| "Could not write the elevation image into the overlay file.".to_string())?;
    zip.finish()
        .map_err(|_| "Could not finish the Google Earth overlay file.".to_string())?;
    Ok(())
}

pub fn default_export_name(place_name: &str) -> String {
    let mut slug = String::new();
    for ch in place_name.chars() {
        if ch.is_alphanumeric() {
            slug.extend(ch.to_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "elevation-finder-overlay.kmz".to_string()
    } else {
        format!("elevation-finder-{slug}.kmz")
    }
}

pub fn ensure_kmz_path(path: PathBuf) -> PathBuf {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("kmz") => path,
        _ => path.with_extension("kmz"),
    }
}

fn overlay_kml(place_name: &str, bounds: LatLonBox, min_elev: f32, max_elev: f32) -> String {
    let title = xml_escape(&format!("Elevation Finder — {place_name}"));
    let description = xml_escape(&format!(
        "Selected elevation range {min_elev:.0}–{max_elev:.0} m for {place_name}. Areas outside that range are transparent."
    ));
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<kml xmlns="http://www.opengis.net/kml/2.2">
  <Document>
    <name>{title}</name>
    <description>{description}</description>
    <GroundOverlay>
      <name>{title}</name>
      <Icon>
        <href>{OVERLAY_IMAGE}</href>
      </Icon>
      <LatLonBox>
        <north>{north:.8}</north>
        <south>{south:.8}</south>
        <east>{east:.8}</east>
        <west>{west:.8}</west>
        <rotation>0</rotation>
      </LatLonBox>
    </GroundOverlay>
  </Document>
</kml>
"#,
        north = bounds.north,
        south = bounds.south,
        east = bounds.east,
        west = bounds.west,
    )
}

fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use zip::ZipArchive;

    fn sample_field() -> HeightField {
        // 3×3 field. Distinct corner elevations make orientation checks unambiguous.
        // Row 0 is north, column 0 is west.
        HeightField {
            origin_lat: 9.0,
            origin_lon: 21.0,
            width: 3,
            height: 3,
            meters_x: 100.0,
            meters_z: 100.0,
            elevations: vec![
                0.0, 200.0, 800.0, // north: ocean, lowland, highland
                40.0, 1500.0, 2500.0, //
                4000.0, 50.0, 10.0, // south: snow, lowland, ocean-edge
            ],
            valid: vec![true; 9],
            missing_tiles: 0,
            tile_count: 1,
            west: 20.0,
            south: 8.0,
            east: 22.0,
            north: 10.0,
            zoom: 8,
            tile_x0: 0,
            tile_y0: 0,
            tiles_across: 1,
        }
    }

    fn pixel_rgba(image: &RgbaImage, x: u32, y: u32) -> (u8, u8, u8, u8) {
        let pixel = image.get_pixel(x, y);
        (pixel[0], pixel[1], pixel[2], pixel[3])
    }

    fn pixel_rgb(image: &RgbaImage, x: u32, y: u32) -> (u8, u8, u8) {
        let pixel = image.get_pixel(x, y);
        (pixel[0], pixel[1], pixel[2])
    }

    fn color_rgb(elev: f32, min_elev: f32, max_elev: f32) -> (u8, u8, u8) {
        let color = color_for_elevation(elev, min_elev, max_elev);
        (color.r, color.g, color.b)
    }

    #[test]
    fn overlay_bounds_match_the_loaded_area_and_image_is_north_up() {
        let field = sample_field();
        let min_elev = 500.0;
        let max_elev = 3000.0;
        let overlay = build_overlay(&field, min_elev, max_elev, "Test Range").expect("overlay");
        let bounds = overlay_bounds(&field);
        let image = render_overlay_image(&field, min_elev, max_elev);

        assert_eq!(
            bounds,
            LatLonBox {
                north: 10.0,
                south: 8.0,
                east: 22.0,
                west: 20.0,
            }
        );
        assert!(bounds.north > bounds.south);
        assert!(bounds.east > bounds.west);
        assert!(overlay.kml.contains("<north>10.00000000</north>"));
        assert!(overlay.kml.contains("<south>8.00000000</south>"));
        assert!(overlay.kml.contains("<east>22.00000000</east>"));
        assert!(overlay.kml.contains("<west>20.00000000</west>"));
        assert!(overlay.kml.contains("<rotation>0</rotation>"));
        assert!(overlay.kml.contains("<href>overlay.png</href>"));

        // North-up, west-left. Only elevations inside 500–3000 m stay opaque.
        assert_eq!(
            pixel_rgba(&image, 0, 0),
            (0, 0, 0, 0),
            "northwest 0 m is outside the selected range and must be transparent"
        );
        assert_eq!(
            pixel_rgb(&image, 2, 0),
            color_rgb(800.0, min_elev, max_elev),
            "top-right pixel must be the northeast sample"
        );
        assert_eq!(image.get_pixel(2, 0)[3], 255);
        assert_eq!(
            pixel_rgba(&image, 0, 2),
            (0, 0, 0, 0),
            "southwest 4000 m is outside the selected range and must be transparent"
        );
        assert_eq!(
            pixel_rgba(&image, 2, 2),
            (0, 0, 0, 0),
            "southeast 10 m is outside the selected range and must be transparent"
        );
        assert_ne!(
            image.get_pixel(2, 0)[3],
            image.get_pixel(2, 2)[3],
            "a vertically flipped image would move the opaque northeast sample south"
        );
        assert_ne!(
            image.get_pixel(2, 0)[3],
            image.get_pixel(0, 0)[3],
            "a horizontally flipped image would move the opaque northeast sample west"
        );

        // Highlighted elevations use the same colors as the 3D view.
        assert_eq!(
            pixel_rgb(&image, 1, 1),
            color_rgb(1500.0, min_elev, max_elev)
        );
        assert_eq!(image.get_pixel(1, 1)[3], 255);
        let highlighted = color_for_elevation(1500.0, min_elev, max_elev);
        let plain = color_for_elevation(1500.0, 8000.0, 9000.0);
        assert_ne!(
            (highlighted.r, highlighted.g, highlighted.b),
            (plain.r, plain.g, plain.b)
        );
    }

    #[test]
    fn kmz_contains_kml_and_north_up_png() {
        let field = sample_field();
        let overlay = build_overlay(&field, 500.0, 3000.0, "Curicó & Andes").expect("overlay");
        let path = std::env::temp_dir().join("elevation-finder-overlay-test.kmz");
        write_kmz(&path, &overlay).expect("write kmz");

        let file = File::open(&path).expect("open kmz");
        let mut archive = ZipArchive::new(file).expect("kmz is a zip");
        let mut kml = String::new();
        archive
            .by_name("doc.kml")
            .expect("doc.kml")
            .read_to_string(&mut kml)
            .expect("read kml");
        assert!(kml.contains("<GroundOverlay>"));
        assert!(kml.contains("Curicó &amp; Andes"));
        assert!(kml.contains("<north>10.00000000</north>"));
        assert!(kml.contains("<west>20.00000000</west>"));

        let mut png = Vec::new();
        archive
            .by_name("overlay.png")
            .expect("overlay.png")
            .read_to_end(&mut png)
            .expect("read png");
        let image = image::load_from_memory(&png).expect("png").into_rgba8();
        assert_eq!(image.dimensions(), (3, 3));
        assert_eq!(
            pixel_rgba(&image, 0, 0),
            (0, 0, 0, 0),
            "KMZ image must stay north-up and transparent outside the range"
        );
        assert_eq!(
            pixel_rgb(&image, 2, 0),
            color_rgb(800.0, 500.0, 3000.0),
            "KMZ image must stay west-to-east"
        );
        assert_eq!(image.get_pixel(2, 0)[3], 255);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn default_export_name_is_a_kmz_filename() {
        assert_eq!(
            default_export_name("Colorado"),
            "elevation-finder-colorado.kmz"
        );
        assert_eq!(default_export_name("Curicó"), "elevation-finder-curicó.kmz");
        assert_eq!(
            ensure_kmz_path(PathBuf::from("overlay"))
                .file_name()
                .unwrap(),
            "overlay.kmz"
        );
    }

    #[test]
    fn missing_elevation_range_does_not_export() {
        let err = selected_export_range("", "3000").expect_err("empty minimum");
        assert!(err.contains("Select a minimum and maximum elevation"));
        let err = selected_export_range("500", "  ").expect_err("empty maximum");
        assert!(err.contains("Select a minimum and maximum elevation"));
        assert_eq!(
            selected_export_range("500", "3000").unwrap(),
            (500.0, 3000.0)
        );
    }

    #[test]
    fn no_data_samples_are_transparent() {
        let mut field = sample_field();
        field.valid[4] = false;
        let image = render_overlay_image(&field, 500.0, 3000.0);
        assert_eq!(pixel_rgba(&image, 1, 1), (0, 0, 0, 0));
    }
}
