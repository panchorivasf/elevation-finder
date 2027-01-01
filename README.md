# Elevation Finder

Desktop 3D terrain viewer. Navigate the landscape, search for a place, country, or region, and highlight terrain whose elevation sits between a minimum and maximum height in meters above sea level.

## Builds

GitHub Actions builds installers when a release is published. The workflow is `.github/workflows/build.yml`. The installers are attached to that release and are not committed to this repository.

Published installers:

- Windows: `ElevationFinder_0.1.1_x64-setup.exe`
- macOS Apple Silicon: `ElevationFinder_0.1.1_aarch64.dmg`
- macOS Intel: `ElevationFinder_0.1.1_x64.dmg`
- Linux: `ElevationFinder_0.1.1_amd64.deb`

You can also run the workflow manually with **Run workflow**. A manual run builds the installers as workflow artifacts and does not attach them to a release.

Local Linux build:

```bash
cargo build --release
```

The Linux binary is `target/release/elevation-finder`.

## Controls

- Drag to orbit
- Right-drag to pan
- Scroll to zoom toward the point under the cursor
- Compact floating Navigate pane at the bottom center: zoom, a pan cluster, a north-up arrow, tilt, **2D/3D**, and **Reset**. These work without a scroll wheel. Hold a zoom, pan, or tilt button to keep moving. Drag the pane to move it.
- The north-up arrow turns the view so north is up. It keeps the current zoom and 2D/3D mode.
- **2D/3D** switches between the overhead view and the 3D view. Pan and zoom still work in 2D.
- **Reset** restores the default 3D view of the current place.
- **Terrain**, **Satellite**, and **Hybrid** change the map surface. Satellite shows imagery with only the selected elevation range overlaid. Hybrid keeps that satellite imagery and draws OpenStreetMap locality names as screen labels, which stay sharp while zooming. **Show roads** draws vector roads on the terrain and road names as screen text. Turn it off to hide roads and road names.
- Search box flies the camera to a place
- Minimum and maximum elevation fields update the highlight
- Export overlay saves a KMZ of the selected elevation range that Google Earth can open as a map overlay

The 3D camera stays above the terrain and cannot move underground.

While terrain is loading, the 3D view shows how many elevation tiles have arrived. Tiles that are still loading or failed are drawn gray and are not treated as elevation. If some tiles are missing, the view says how many and offers Retry. If elevation tiles cannot be downloaded, the view shows the error.

**Export overlay** writes a `.kmz` file of the selected minimum and maximum elevation. Terrain outside that range is transparent. If no range is entered, the export stops and the status line asks for a range. In Google Earth, open that file to drape the overlay on the map. The overlay is north-up and uses the geographic bounds of the area currently loaded.

## Data sources

- Elevation: [Mapterhorn](https://mapterhorn.com/) Terrarium tiles
- Place search: [Nominatim](https://nominatim.openstreetmap.org/) with [Open-Meteo](https://open-meteo.com/) as a backup
- Locality labels: OpenStreetMap place names from OpenFreeMap, with the searched place always labeled. Hybrid uses these same screen labels.
- Satellite imagery: Esri World Imagery, loaded at a higher zoom than the elevation grid. A close view also loads a sharper patch under the camera, with a bounded tile count.
- Roads: OpenStreetMap vector roads from OpenFreeMap, drawn as lines on the terrain. Road names are screen text. **Show roads** can hide both.

No API key is required.

## Run from source

```bash
cargo run --release
```

On Windows the built program is `target\release\elevation-finder.exe`.
