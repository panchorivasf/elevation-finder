# Elevation Finder

Desktop 3D terrain viewer. Navigate the landscape, search for a place, country, or region, and highlight terrain whose elevation sits between a minimum and maximum height in meters above sea level.

## Builds

GitHub Actions builds the Linux, Windows, and macOS executables on GitHub's runners when a release is published. The workflow is `.github/workflows/build.yml`. The built binaries are attached to that release and are not committed to this repository.

Local Linux build:

```bash
cargo build --release
```

The Linux binary is `target/release/elevation-finder`.

## Controls

- Drag to orbit
- Right-drag to pan
- Scroll to zoom
- Search box flies the camera to a place
- Minimum and maximum elevation fields update the highlight

## Data sources

- Elevation: [Mapterhorn](https://mapterhorn.com/) Terrarium tiles
- Place search: [Nominatim](https://nominatim.openstreetmap.org/) with [Open-Meteo](https://open-meteo.com/) as a backup
- Locality labels: built-in country, region, city, and peak names

No API key is required.
