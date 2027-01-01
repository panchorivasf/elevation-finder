#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod export;
mod geo;
mod imagery;
mod labels;
mod places;
mod roads;
mod terrain;

use export::{
    build_overlay, default_export_name, ensure_kmz_path, selected_export_range, write_kmz,
};
use geo::{local_to_lat_lon, local_xz, search_places, SearchHit};
use imagery::{
    bake_patch_overlay, bake_range_overlay, detail_covers, detail_window, imagery_zoom,
    load_detail_imagery, load_imagery, DetailWindow, ImageryPatch, ImagerySet, MapStyle,
    DETAIL_DISTANCE,
};
use labels::{load_area_labels, MapLabel};
use roads::{build_road_mesh, load_roads, roads_visible, RoadNetwork};
use places::LABELS;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use terrain::{
    build_imagery_patch_mesh, build_mesh, build_surface_mesh, load_heightfield, HeightField,
    SurfaceStyle,
};
use three_d::*;

const CAMERA_CLEARANCE: f32 = 180.0;
const MIN_ORBIT_DISTANCE: f32 = 800.0;
const MAX_ORBIT_DISTANCE: f32 = 400000.0;

struct AppState {
    query: String,
    results: Vec<SearchHit>,
    min_text: String,
    max_text: String,
    min_elev: f32,
    max_elev: f32,
    status: String,
    lat: f64,
    lon: f64,
    zoom_hint: f64,
    exaggeration: f32,
    field: Option<HeightField>,
    loading: bool,
    load_error: Option<String>,
    load_id: u64,
    pending_label: String,
    focus_label: String,
    tiles_done: usize,
    tiles_total: usize,
    missing_tiles: usize,
    area_labels: Vec<MapLabel>,
    cancel: Arc<AtomicBool>,
    flew_for_load: bool,
    retry_search: bool,
    panel_right: f32,
    exporting: bool,
    map_style: MapStyle,
    imagery: Option<ImagerySet>,
    imagery_loading: bool,
    imagery_error: Option<String>,
    detail: Option<ImageryPatch>,
    detail_loading: bool,
    roads: Option<RoadNetwork>,
    roads_loading: bool,
    road_width_bucket: i32,
    view_2d: bool,
    show_roads: bool,
    nav_pad: Option<(f32, f32, f32, f32)>,
}

enum WorkerMsg {
    Search {
        id: u64,
        result: Result<Vec<SearchHit>, String>,
    },
    TerrainProgress {
        id: u64,
        field: HeightField,
        done: usize,
        total: usize,
        painted: bool,
    },
    Terrain {
        id: u64,
        result: Result<HeightField, String>,
    },
    Labels {
        id: u64,
        labels: Vec<MapLabel>,
    },
    Export {
        result: Result<String, String>,
    },
    Imagery {
        id: u64,
        result: Result<ImagerySet, String>,
    },
    DetailImagery {
        id: u64,
        result: Result<ImageryPatch, String>,
    },
    Roads {
        id: u64,
        result: Result<RoadNetwork, String>,
    },
}

#[derive(Default)]
struct NavInput {
    zoom_in: bool,
    zoom_out: bool,
    pan_north: bool,
    pan_south: bool,
    pan_east: bool,
    pan_west: bool,
    tilt_up: bool,
    tilt_down: bool,
    reset: bool,
    toggle_2d: bool,
    north_up: bool,
}

fn main() {
    // winit panics when no display backend is available, and some OpenGL
    // failures return Err. Either way the Windows release build has no console,
    // so show a dialog instead of exiting silently.
    let window = match catch_unwind(AssertUnwindSafe(open_window)) {
        Ok(Ok(window)) => window,
        Ok(Err(err)) => {
            show_startup_error(&format!(
                "Elevation Finder could not open a 3D view.\n\n{err}\n\nA working OpenGL driver is required."
            ));
            std::process::exit(1);
        }
        Err(payload) => {
            show_startup_error(&format!(
                "Elevation Finder could not open a 3D view.\n\n{}\n\nA working OpenGL driver is required.",
                panic_message(payload)
            ));
            std::process::exit(1);
        }
    };
    let context = window.gl();

    let mut camera = Camera::new_perspective(
        window.viewport(),
        vec3(0.0, 52000.0, 64000.0),
        vec3(0.0, 2500.0, 0.0),
        vec3(0.0, 1.0, 0.0),
        degrees(45.0),
        10.0,
        2500000.0,
    );
    let mut control = OrbitControl::new(camera.target(), MIN_ORBIT_DISTANCE, MAX_ORBIT_DISTANCE);
    let mut gui = GUI::new(&context);
    let ambient = AmbientLight::new(&context, 0.45, Srgba::WHITE);
    let sun = DirectionalLight::new(&context, 1.6, Srgba::WHITE, vec3(-0.6, -1.0, -0.4));

    let mut state = AppState {
        query: String::new(),
        results: Vec::new(),
        min_text: "500".to_string(),
        max_text: "3000".to_string(),
        min_elev: 500.0,
        max_elev: 3000.0,
        status: "Loading Colorado terrain…".to_string(),
        lat: 39.55,
        lon: -105.7,
        zoom_hint: 8.0,
        exaggeration: 1.6,
        field: None,
        loading: false,
        load_error: None,
        load_id: 0,
        pending_label: "Colorado".to_string(),
        focus_label: "Colorado".to_string(),
        tiles_done: 0,
        tiles_total: 25,
        missing_tiles: 0,
        area_labels: Vec::new(),
        cancel: Arc::new(AtomicBool::new(false)),
        flew_for_load: false,
        retry_search: false,
        panel_right: 385.0,
        exporting: false,
        map_style: MapStyle::Terrain,
        imagery: None,
        imagery_loading: false,
        imagery_error: None,
        detail: None,
        detail_loading: false,
        roads: None,
        roads_loading: false,
        road_width_bucket: 0,
        view_2d: false,
        show_roads: true,
        nav_pad: None,
    };

    let (tx, rx) = mpsc::channel();
    start_load(&mut state, &tx, "Colorado");
    let mut terrain_mesh: Option<Gm<Mesh, PhysicalMaterial>> = None;
    let mut imagery_mesh: Option<Gm<Mesh, ColorMaterial>> = None;
    let mut detail_mesh: Option<Gm<Mesh, ColorMaterial>> = None;
    let mut road_mesh: Option<Gm<Mesh, ColorMaterial>> = None;
    let pending: Option<Receiver<WorkerMsg>> = Some(rx);

    window.render_loop(move |mut frame_input| {
        if let Some(receiver) = pending.as_ref() {
            loop {
                let message = match receiver.try_recv() {
                    Ok(message) => message,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        if state.loading {
                            state.loading = false;
                            let err = "Terrain loading stopped unexpectedly.".to_string();
                            state.load_error = Some(err.clone());
                            state.status = err;
                        }
                        break;
                    }
                };
                match message {
                    WorkerMsg::Search { id, result } if id == state.load_id => match result {
                        Ok(hits) if hits.is_empty() => {
                            state.loading = false;
                            state.results.clear();
                            state.load_error = None;
                            state.retry_search = false;
                            state.status = "No matching place found.".to_string();
                        }
                        Ok(hits) => {
                            let hit = hits[0].clone();
                            state.results.clear();
                            state.retry_search = false;
                            begin_fly_to(&mut state, &tx, hit);
                        }
                        Err(err) => {
                            state.loading = false;
                            state.retry_search = true;
                            state.load_error = Some(err.clone());
                            state.status = err;
                        }
                    },
                    WorkerMsg::TerrainProgress {
                        id,
                        field,
                        done,
                        total,
                        painted,
                    } if id == state.load_id => {
                        state.tiles_done = done;
                        state.tiles_total = total;
                        state.status = format!(
                            "Loading terrain for {}… {done}/{total}",
                            state.pending_label
                        );
                        if painted {
                            state.field = Some(field.clone());
                            rebuild_view(
                                &context,
                                &field,
                                &state,
                                &mut terrain_mesh,
                                &mut imagery_mesh,
                                &mut road_mesh,
                            );
                            if !state.flew_for_load {
                                look_at_place(
                                    &mut camera,
                                    &mut control,
                                    &field,
                                    state.lat,
                                    state.lon,
                                    state.exaggeration,
                                    state.view_2d,
                                );
                                state.flew_for_load = true;
                            }
                            state.field = Some(field);
                        }
                    }
                    WorkerMsg::Terrain { id, result } if id == state.load_id => {
                        state.loading = false;
                        match result {
                            Ok(field) => {
                                state.field = Some(field.clone());
                                rebuild_view(
                                    &context,
                                    &field,
                                    &state,
                                    &mut terrain_mesh,
                                    &mut imagery_mesh,
                                    &mut road_mesh,
                                );
                                state.missing_tiles = field.missing_tiles;
                                state.tiles_total = field.tile_count;
                                let (low, high) = elevation_span(&field);
                                state.load_error = None;
                                state.status = terrain_ready_status(
                                    &field,
                                    low,
                                    high,
                                    state.min_elev,
                                    state.max_elev,
                                );
                                look_at_place(
                                    &mut camera,
                                    &mut control,
                                    &field,
                                    state.lat,
                                    state.lon,
                                    state.exaggeration,
                                    state.view_2d,
                                );
                                start_label_load(&state, &tx, &field);
                                start_imagery_load(&mut state, &tx, &field);
                                start_road_load(&mut state, &tx, &field);
                                state.field = Some(field);
                            }
                            Err(err) if err == "Terrain load cancelled." => {}
                            Err(err) => {
                                state.load_error = Some(err.clone());
                                state.status = err;
                            }
                        }
                    }
                    WorkerMsg::Labels { id, labels } if id == state.load_id => {
                        state.area_labels = labels;
                    }
                    WorkerMsg::Export { result } => {
                        state.exporting = false;
                        match result {
                            Ok(path) => {
                                state.status = format!("Saved Google Earth overlay to {path}.");
                            }
                            Err(err) => {
                                state.status = err;
                            }
                        }
                    }
                    WorkerMsg::Imagery { id, result } if id == state.load_id => {
                        state.imagery_loading = false;
                        match result {
                            Ok(imagery) => {
                                state.imagery = Some(imagery);
                                state.imagery_error = None;
                                if state.map_style != MapStyle::Terrain {
                                    if let Some(field) = state.field.as_ref() {
                                        rebuild_view(
                                            &context,
                                            field,
                                            &state,
                                            &mut terrain_mesh,
                                            &mut imagery_mesh,
                                            &mut road_mesh,
                                        );
                                    }
                                }
                            }
                            Err(err) if err == "Imagery load cancelled." => {}
                            Err(err) => {
                                state.imagery_error = Some(err.clone());
                                if state.map_style != MapStyle::Terrain {
                                    state.status = err;
                                }
                            }
                        }
                    }
                    WorkerMsg::DetailImagery { id, result } if id == state.load_id => {
                        state.detail_loading = false;
                        match result {
                            Ok(patch) => {
                                state.detail = Some(patch);
                                if state.map_style != MapStyle::Terrain {
                                    if let Some(field) = state.field.as_ref() {
                                        rebuild_detail_mesh(
                                            &context,
                                            field,
                                            &state,
                                            &mut detail_mesh,
                                        );
                                    }
                                }
                            }
                            Err(err) if err == "Imagery load cancelled." => {}
                            Err(_) => {}
                        }
                    }
                    WorkerMsg::Roads { id, result } if id == state.load_id => {
                        state.roads_loading = false;
                        match result {
                            Ok(network) => {
                                state.roads = Some(network);
                                if let Some(field) = state.field.as_ref() {
                                    rebuild_road_mesh(
                                        &context,
                                        field,
                                        state.roads.as_ref(),
                                        state.show_roads,
                                        state.map_style,
                                        state.exaggeration,
                                        &mut state.road_width_bucket,
                                        &camera,
                                        &mut road_mesh,
                                    );
                                }
                            }
                            Err(err) if err == "Road load cancelled." => {}
                            Err(_) => {
                                state.roads = Some(RoadNetwork::default());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let mut fly_to: Option<SearchHit> = None;
        let mut apply_range = false;
        let mut start_search = false;
        let mut retry_load = false;
        let mut start_export = false;
        let mut style_changed = false;
        let mut roads_changed = false;
        let mut nav = NavInput::default();

        camera.set_viewport(frame_input.viewport);

        let labels = state.field.as_ref().map(|field| {
            visible_labels(
                field,
                &state.area_labels,
                &state.focus_label,
                state.lat,
                state.lon,
                &camera,
                frame_input.viewport,
                frame_input.device_pixel_ratio,
                state.panel_right,
            )
        }).unwrap_or_default();
        let road_labels = if roads_visible(state.show_roads, state.map_style) {
            state.field.as_ref().and_then(|field| {
                state.roads.as_ref().map(|network| {
                    visible_road_labels(
                        field,
                        &network.names,
                        &camera,
                        frame_input.viewport,
                        frame_input.device_pixel_ratio,
                        state.panel_right,
                    )
                })
            }).unwrap_or_default()
        } else {
            Vec::new()
        };

        gui.update(
            &mut frame_input.events,
            frame_input.accumulated_time,
            frame_input.viewport,
            frame_input.device_pixel_ratio,
            |gui_context| {
                use three_d::egui::*;
                let panel = SidePanel::left("controls")
                    .resizable(false)
                    .default_width(300.0)
                    .show(gui_context, |ui| {
                        ui.heading("Elevation Finder");
                        ui.label("3D terrain with elevation highlighting");
                        ui.separator();
                        ui.label("Search a place, region, or country");
                        let response = ui.text_edit_singleline(&mut state.query);
                        if ui.button("Fly to").clicked()
                            || (response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)))
                        {
                            start_search = true;
                        }
                        egui::ScrollArea::vertical().max_height(120.0).show(ui, |ui| {
                            for hit in &state.results {
                                if ui.button(format!("{}\n{}", hit.name, hit.label)).clicked() {
                                    fly_to = Some(hit.clone());
                                }
                            }
                        });
                        ui.separator();
                        ui.label("Elevation range (meters above sea level)");
                        ui.horizontal(|ui| {
                            ui.label("Minimum");
                            ui.text_edit_singleline(&mut state.min_text);
                            ui.label("m");
                        });
                        ui.horizontal(|ui| {
                            ui.label("Maximum");
                            ui.text_edit_singleline(&mut state.max_text);
                            ui.label("m");
                        });
                        if ui.button("Update highlight").clicked() {
                            apply_range = true;
                        }
                        ui.separator();
                        ui.label("Map view");
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(state.map_style == MapStyle::Terrain, "Terrain")
                                .clicked()
                            {
                                state.map_style = MapStyle::Terrain;
                                style_changed = true;
                            }
                            if ui
                                .selectable_label(state.map_style == MapStyle::Satellite, "Satellite")
                                .clicked()
                            {
                                state.map_style = MapStyle::Satellite;
                                style_changed = true;
                            }
                            if ui
                                .selectable_label(state.map_style == MapStyle::Hybrid, "Hybrid")
                                .clicked()
                            {
                                state.map_style = MapStyle::Hybrid;
                                style_changed = true;
                            }
                        });
                        ui.label("Satellite shows imagery with only the selected elevation range overlaid. Hybrid keeps that imagery and draws OpenStreetMap locality names that stay sharp while zooming.");
                        if ui
                            .checkbox(&mut state.show_roads, "Show roads")
                            .on_hover_text("Draw vector roads and road names on Satellite and Hybrid. Turn this off to hide roads and road names.")
                            .changed()
                        {
                            roads_changed = true;
                        }
                        if state.imagery_loading {
                            ui.label("Loading satellite imagery…");
                        }
                        if state.roads_loading {
                            ui.label("Loading roads…");
                        }
                        if let Some(err) = &state.imagery_error {
                            ui.colored_label(Color32::from_rgb(255, 180, 120), err);
                        }
                        ui.separator();
                        ui.label("Google Earth");
                        if state.exporting {
                            ui.add_enabled(false, three_d::egui::Button::new("Exporting overlay…"));
                        } else if ui.button("Export overlay").clicked() {
                            start_export = true;
                        }
                        ui.label("Saves a KMZ of the selected elevation range for Google Earth.");
                        ui.separator();
                        if state.loading {
                            ui.colored_label(
                                Color32::from_rgb(255, 214, 120),
                                format!("Loading terrain for {}…", state.pending_label),
                            );
                        }
                        if let Some(err) = &state.load_error {
                            ui.colored_label(Color32::from_rgb(255, 120, 120), err);
                        }
                        if !state.loading && state.missing_tiles > 0 {
                            ui.colored_label(
                                Color32::from_rgb(210, 214, 220),
                                format!(
                                    "{} of {} tiles missing. Gray areas have no elevation data.",
                                    state.missing_tiles, state.tiles_total
                                ),
                            );
                        }
                        if !state.loading
                            && (state.missing_tiles > 0 || state.load_error.is_some())
                            && ui.button("Retry").clicked()
                        {
                            retry_load = true;
                        }
                        ui.label(&state.status);
                        ui.label("Drag to orbit, right-drag to pan, scroll to zoom toward the cursor.");
                        ui.label("The Navigate pane zooms, pans, tilts, and turns the view north-up.");
                        ui.label("Map data: Mapterhorn elevation, Nominatim search.");
                        ui.label("Place names © OpenStreetMap contributors, OpenFreeMap.");
                        ui.label("Imagery © Esri, Maxar, Earthstar Geographics.");
                        ui.label("Roads © OpenStreetMap contributors, OpenFreeMap.");
                    });
                state.panel_right = panel.response.rect.right();

                let viewport = frame_input.viewport;
                let dpr = frame_input.device_pixel_ratio;
                let width = viewport.width as f32 / dpr;
                let height = viewport.height as f32 / dpr;
                let map_left = state.panel_right;
                let map_width = (width - map_left).max(240.0);
                let pad = egui::Area::new(Id::new("nav-pad"))
                    .movable(true)
                    .constrain(true)
                    .pivot(Align2::CENTER_BOTTOM)
                    .default_size(vec2(250.0, 100.0))
                    .default_pos(pos2(map_left + map_width * 0.5, height - 16.0))
                    .show(gui_context, |ui| {
                        ui.set_max_width(250.0);
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.set_max_width(234.0);
                            ui.spacing_mut().item_spacing = vec2(4.0, 3.0);
                            ui.horizontal(|ui| {
                                ui.allocate_ui(vec2(26.0, 84.0), |ui| {
                                    ui.vertical(|ui| {
                                        ui.add_space(14.0);
                                        if icon_hold_button(ui, NavIcon::Plus, "Zoom in", true) {
                                            nav.zoom_in = true;
                                        }
                                        if icon_hold_button(ui, NavIcon::Minus, "Zoom out", true) {
                                            nav.zoom_out = true;
                                        }
                                    });
                                });
                                ui.allocate_ui(vec2(86.0, 84.0), |ui| {
                                    ui.vertical_centered(|ui| {
                                        if icon_hold_button(ui, NavIcon::North, "Pan north", true) {
                                            nav.pan_north = true;
                                        }
                                        ui.horizontal(|ui| {
                                            if icon_hold_button(ui, NavIcon::West, "Pan west", true)
                                            {
                                                nav.pan_west = true;
                                            }
                                            if icon_click_button(ui, NavIcon::NorthUp, "North up") {
                                                nav.north_up = true;
                                            }
                                            if icon_hold_button(ui, NavIcon::East, "Pan east", true)
                                            {
                                                nav.pan_east = true;
                                            }
                                        });
                                        if icon_hold_button(ui, NavIcon::South, "Pan south", true) {
                                            nav.pan_south = true;
                                        }
                                    });
                                });
                                ui.allocate_ui(vec2(26.0, 84.0), |ui| {
                                    ui.vertical(|ui| {
                                        ui.add_space(14.0);
                                        if icon_hold_button(
                                            ui,
                                            NavIcon::TiltUp,
                                            "Tilt up",
                                            !state.view_2d,
                                        ) {
                                            nav.tilt_up = true;
                                        }
                                        if icon_hold_button(
                                            ui,
                                            NavIcon::TiltDown,
                                            "Tilt down",
                                            !state.view_2d,
                                        ) {
                                            nav.tilt_down = true;
                                        }
                                    });
                                });
                                ui.allocate_ui(vec2(72.0, 84.0), |ui| {
                                    ui.vertical(|ui| {
                                        ui.add_space(14.0);
                                        let mode = if state.view_2d { "3D" } else { "2D" };
                                        if ui
                                            .add_sized([72.0, 26.0], egui::Button::new(mode))
                                            .on_hover_text(if state.view_2d {
                                                "Switch to 3D"
                                            } else {
                                                "Switch to 2D overhead"
                                            })
                                            .clicked()
                                        {
                                            nav.toggle_2d = true;
                                        }
                                        if ui
                                            .add_sized([72.0, 26.0], egui::Button::new("Reset"))
                                            .on_hover_text("Reset View")
                                            .clicked()
                                        {
                                            nav.reset = true;
                                        }
                                    });
                                });
                            });
                        });
                    });
                let pad_rect = pad.response.rect;
                state.nav_pad = Some((pad_rect.left(), pad_rect.top(), pad_rect.right(), pad_rect.bottom()));

                let status_message = if state.loading
                    || state.load_error.is_some()
                    || state.field.is_none()
                    || state.missing_tiles > 0
                {
                    Some(if let Some(err) = &state.load_error {
                        err.clone()
                    } else if state.loading {
                        if state.tiles_total > 0 {
                            format!(
                                "Loading terrain for {}… {}/{}",
                                state.pending_label, state.tiles_done, state.tiles_total
                            )
                        } else {
                            format!("Searching for {}…", state.pending_label)
                        }
                    } else if state.missing_tiles > 0 {
                        format!(
                            "{} of {} tiles missing. Gray areas have no data.",
                            state.missing_tiles, state.tiles_total
                        )
                    } else {
                        "Terrain is not available yet.".to_string()
                    })
                } else {
                    None
                };
                let status_rect = status_message.as_ref().map(|message| {
                    let painter = gui_context.layer_painter(LayerId::new(
                        Order::Tooltip,
                        Id::new("terrain-status-measure"),
                    ));
                    let galley = painter.layout(
                        message.clone(),
                        FontId::proportional(18.0),
                        Color32::WHITE,
                        (width - state.panel_right - 40.0).max(220.0),
                    );
                    let center = pos2(
                        state.panel_right + (width - state.panel_right) * 0.5,
                        height * 0.5,
                    );
                    Rect::from_center_size(center, galley.size() + vec2(28.0, 20.0))
                });

                let painter = gui_context.layer_painter(LayerId::new(
                    Order::Foreground,
                    Id::new("place-labels"),
                ));
                for (name, kind, pos) in &labels {
                    let (size, color) = if *kind == "country" {
                        (18.0, Color32::WHITE)
                    } else if *kind == "region" {
                        (16.0, Color32::from_rgb(255, 244, 214))
                    } else {
                        (14.0, Color32::WHITE)
                    };
                    let font = FontId::proportional(size);
                    let galley = painter.layout_no_wrap(name.clone(), font, color);
                    let rect = Rect::from_min_size(*pos, galley.size()).expand2(vec2(6.0, 3.0));
                    if rect.left() < state.panel_right + 4.0 {
                        continue;
                    }
                    if state.nav_pad.is_some_and(|(left, top, right, bottom)| {
                        rect.intersects(Rect::from_min_max(pos2(left, top), pos2(right, bottom)))
                    }) {
                        continue;
                    }
                    if status_rect.is_some_and(|status| status.intersects(rect)) {
                        continue;
                    }
                    painter.rect_filled(rect, 3.0, Color32::from_black_alpha(170));
                    painter.galley(rect.min + vec2(6.0, 3.0), galley, color);
                }

                let road_painter = gui_context.layer_painter(LayerId::new(
                    Order::Foreground,
                    Id::new("road-labels"),
                ));
                for (name, pos) in &road_labels {
                    let color = Color32::from_rgb(255, 236, 170);
                    let font = FontId::proportional(12.0);
                    let galley = road_painter.layout_no_wrap(name.clone(), font, color);
                    let rect = Rect::from_min_size(*pos, galley.size()).expand2(vec2(5.0, 2.0));
                    if rect.left() < state.panel_right + 4.0 {
                        continue;
                    }
                    if labels.iter().any(|(_, _, place)| {
                        rect.intersects(Rect::from_min_size(*place, vec2(80.0, 22.0)))
                    }) {
                        continue;
                    }
                    if state.nav_pad.is_some_and(|(left, top, right, bottom)| {
                        rect.intersects(Rect::from_min_max(pos2(left, top), pos2(right, bottom)))
                    }) {
                        continue;
                    }
                    if status_rect.is_some_and(|status| status.intersects(rect)) {
                        continue;
                    }
                    road_painter.rect_filled(rect, 3.0, Color32::from_black_alpha(150));
                    road_painter.galley(rect.min + vec2(5.0, 2.0), galley, color);
                }

                if let (Some(message), Some(rect)) = (status_message, status_rect) {
                    let painter = gui_context.layer_painter(LayerId::new(
                        Order::Tooltip,
                        Id::new("terrain-status"),
                    ));
                    let color = if state.load_error.is_some() {
                        Color32::from_rgb(255, 210, 210)
                    } else {
                        Color32::WHITE
                    };
                    let galley = painter.layout(
                        message,
                        FontId::proportional(18.0),
                        color,
                        (width - state.panel_right - 40.0).max(220.0),
                    );
                    painter.rect_filled(rect, 6.0, Color32::from_black_alpha(190));
                    painter.galley(rect.min + vec2(14.0, 10.0), galley, color);
                }
            },
        );

        handle_mouse_nav(
            &mut camera,
            &mut control,
            &mut frame_input.events,
            state.view_2d,
            state.field.as_ref(),
            state.exaggeration,
        );
        apply_nav_input(
            &mut camera,
            &mut control,
            &nav,
            state.view_2d,
            frame_input.elapsed_time as f32,
        );
        if nav.north_up {
            set_north_up_view(&mut camera, &mut control, state.view_2d);
        }
        if nav.toggle_2d {
            state.view_2d = !state.view_2d;
            if state.view_2d {
                set_overhead_view(&mut camera, &mut control);
            } else if let Some(field) = state.field.as_ref() {
                look_at_place(
                    &mut camera,
                    &mut control,
                    field,
                    state.lat,
                    state.lon,
                    state.exaggeration,
                    false,
                );
            }
        }
        if nav.reset {
            state.view_2d = false;
            if let Some(field) = state.field.as_ref() {
                look_at_place(
                    &mut camera,
                    &mut control,
                    field,
                    state.lat,
                    state.lon,
                    state.exaggeration,
                    false,
                );
            }
        }
        if let Some(field) = state.field.as_ref() {
            keep_camera_above_terrain(&mut camera, &mut control, field, state.exaggeration);
            if state.view_2d {
                set_overhead_view(&mut camera, &mut control);
                keep_camera_above_terrain(&mut camera, &mut control, field, state.exaggeration);
            }
            rebuild_road_mesh(
                &context,
                field,
                state.roads.as_ref(),
                state.show_roads,
                state.map_style,
                state.exaggeration,
                &mut state.road_width_bucket,
                &camera,
                &mut road_mesh,
            );
        }
        update_detail_imagery(
            &context,
            &mut state,
            &tx,
            &camera,
            &mut detail_mesh,
        );

        if let Some(hit) = fly_to {
            state.results.clear();
            begin_fly_to(&mut state, &tx, hit);
        }

        if retry_load {
            if state.retry_search {
                start_search = true;
            } else {
                let label = state.focus_label.clone();
                start_load(&mut state, &tx, &label);
            }
        }

        if start_search {
            state.cancel.store(true, Ordering::Relaxed);
            state.results.clear();
            state.load_error = None;
            state.retry_search = false;
            state.loading = true;
            state.pending_label = state.query.trim().to_string();
            state.status = format!("Searching for {}…", state.pending_label);
            state.tiles_done = 0;
            state.tiles_total = 0;
            state.load_id += 1;
            let id = state.load_id;
            let query = state.query.clone();
            let tx = tx.clone();
            thread::spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| search_places(&query)))
                    .unwrap_or_else(|_| Err("Place search stopped unexpectedly.".to_string()));
                let _ = tx.send(WorkerMsg::Search { id, result });
            });
        }

        if start_export {
            begin_export(&mut state, &tx);
        }

        if apply_range {
            match parse_range(&state.min_text, &state.max_text) {
                Ok((min, max)) => {
                    state.min_elev = min;
                    state.max_elev = max;
                    if let Some(field) = state.field.clone() {
                        rebuild_view(
                            &context,
                            &field,
                            &state,
                            &mut terrain_mesh,
                            &mut imagery_mesh,
                            &mut road_mesh,
                        );
                        rebuild_detail_mesh(&context, &field, &state, &mut detail_mesh);
                    }
                    state.status = format!("Highlight updated to {min:.0}–{max:.0} m.");
                }
                Err(err) => state.status = err,
            }
        }

        if style_changed || roads_changed {
            if style_changed
                && state.map_style != MapStyle::Terrain
                && state.imagery.is_none()
                && !state.imagery_loading
            {
                if let Some(field) = state.field.clone() {
                    start_imagery_load(&mut state, &tx, &field);
                }
            }
            if style_changed
                && state.map_style != MapStyle::Terrain
                && state.roads.is_none()
                && !state.roads_loading
            {
                if let Some(field) = state.field.clone() {
                    start_road_load(&mut state, &tx, &field);
                }
            }
            if style_changed {
                if let Some(field) = state.field.clone() {
                    rebuild_view(
                        &context,
                        &field,
                        &state,
                        &mut terrain_mesh,
                        &mut imagery_mesh,
                        &mut road_mesh,
                    );
                    rebuild_detail_mesh(&context, &field, &state, &mut detail_mesh);
                }
            }
            if style_changed {
                state.status = match state.map_style {
                    MapStyle::Terrain => "Terrain view.".to_string(),
                    MapStyle::Satellite => {
                        "Satellite imagery with the selected elevation range overlaid.".to_string()
                    }
                    MapStyle::Hybrid => {
                        "Hybrid imagery with locality names and the selected elevation range."
                            .to_string()
                    }
                };
            } else if state.map_style != MapStyle::Terrain {
                state.status = if state.show_roads {
                    "Road overlay on.".to_string()
                } else {
                    "Road overlay off.".to_string()
                };
            }
        }

        let screen = frame_input.screen();
        let screen = screen.clear(ClearState::color_and_depth(0.53, 0.74, 0.90, 1.0, 1.0));
        if let Some(mesh) = imagery_mesh.as_ref() {
            screen.render(&camera, std::iter::once(mesh), &[]);
            if state.map_style != MapStyle::Terrain {
                if let Some(detail) = detail_mesh.as_ref() {
                    screen.render(&camera, std::iter::once(detail), &[]);
                }
            }
        } else {
            screen.render(
                &camera,
                terrain_mesh.iter(),
                &[&ambient as &dyn Light, &sun],
            );
        }
        if roads_visible(state.show_roads, state.map_style) {
            if let Some(mesh) = road_mesh.as_ref() {
                screen.render(&camera, std::iter::once(mesh), &[]);
            }
        }

        frame_input.screen().write(|| gui.render()).unwrap();
        FrameOutput::default()
    });
}

fn open_window() -> Result<Window, String> {
    let event_loop = winit::event_loop::EventLoop::new();
    let mut builder = winit::window::WindowBuilder::new()
        .with_title("Elevation Finder")
        .with_inner_size(winit::dpi::LogicalSize::new(1280.0, 800.0))
        .with_min_inner_size(winit::dpi::LogicalSize::new(720.0, 420.0))
        .with_max_inner_size(winit::dpi::LogicalSize::new(1600.0, 1000.0));
    if let Some(icon) = window_icon() {
        builder = builder.with_window_icon(Some(icon));
    }
    let window = builder.build(&event_loop).map_err(|err| err.to_string())?;
    window.focus_window();
    Window::from_winit_window(window, event_loop, SurfaceSettings::default(), false)
        .map_err(|err| err.to_string())
}

fn window_icon_rgba() -> Option<(Vec<u8>, u32, u32)> {
    let image = image::load_from_memory(include_bytes!("../assets/icon.png"))
        .ok()?
        .into_rgba8();
    // A small icon keeps the title-bar image sharp. The 512 px file is for the package.
    // Resize in premultiplied alpha so the transparent rounded corners stay clear.
    let image = resize_icon_rgba(&image, 64, 64);
    let (width, height) = image.dimensions();
    Some((image.into_raw(), width, height))
}

fn resize_icon_rgba(src: &image::RgbaImage, width: u32, height: u32) -> image::RgbaImage {
    let mut premul = src.clone();
    for pixel in premul.pixels_mut() {
        let alpha = u16::from(pixel[3]);
        pixel[0] = ((u16::from(pixel[0]) * alpha) / 255) as u8;
        pixel[1] = ((u16::from(pixel[1]) * alpha) / 255) as u8;
        pixel[2] = ((u16::from(pixel[2]) * alpha) / 255) as u8;
    }
    let mut resized =
        image::imageops::resize(&premul, width, height, image::imageops::FilterType::Triangle);
    for pixel in resized.pixels_mut() {
        let alpha = u16::from(pixel[3]);
        if alpha == 0 {
            pixel[0] = 28;
            pixel[1] = 70;
            pixel[2] = 59;
        } else {
            pixel[0] = ((u16::from(pixel[0]) * 255) / alpha).min(255) as u8;
            pixel[1] = ((u16::from(pixel[1]) * 255) / alpha).min(255) as u8;
            pixel[2] = ((u16::from(pixel[2]) * 255) / alpha).min(255) as u8;
        }
    }
    resized
}

fn window_icon() -> Option<winit::window::Icon> {
    let (rgba, width, height) = window_icon_rgba()?;
    winit::window::Icon::from_rgba(rgba, width, height).ok()
}

fn begin_fly_to(state: &mut AppState, tx: &mpsc::Sender<WorkerMsg>, hit: SearchHit) {
    state.lat = hit.lat;
    state.lon = hit.lon;
    state.zoom_hint = hit.zoom_hint;
    state.focus_label = hit.name.clone();
    state.status = format!("Flying to {}", hit.label);
    start_load(state, tx, &hit.name);
}

fn start_load(state: &mut AppState, tx: &mpsc::Sender<WorkerMsg>, label: &str) {
    state.cancel.store(true, Ordering::Relaxed);
    state.cancel = Arc::new(AtomicBool::new(false));
    state.loading = true;
    state.load_error = None;
    state.retry_search = false;
    state.pending_label = label.to_string();
    state.tiles_done = 0;
    state.tiles_total = 25;
    state.missing_tiles = 0;
    state.area_labels.clear();
    state.imagery = None;
    state.imagery_loading = false;
    state.imagery_error = None;
    state.detail = None;
    state.detail_loading = false;
    state.roads = None;
    state.roads_loading = false;
    state.road_width_bucket = 0;
    state.flew_for_load = false;
    state.load_id += 1;
    let id = state.load_id;
    let lat = state.lat;
    let lon = state.lon;
    let zoom = state.zoom_hint;
    let cancel = Arc::clone(&state.cancel);
    let tx = tx.clone();
    thread::spawn(move || {
        let progress_tx = tx.clone();
        let result = catch_unwind(AssertUnwindSafe(|| {
            load_heightfield(lat, lon, zoom, &cancel, |field, done, total, painted| {
                let _ = progress_tx.send(WorkerMsg::TerrainProgress {
                    id,
                    field: field.clone(),
                    done,
                    total,
                    painted,
                });
            })
        }))
        .unwrap_or_else(|_| Err("Terrain loading stopped unexpectedly.".to_string()));
        let _ = tx.send(WorkerMsg::Terrain { id, result });
    });
}

fn begin_export(state: &mut AppState, tx: &mpsc::Sender<WorkerMsg>) {
    if state.exporting {
        return;
    }
    let Some(field) = state.field.clone() else {
        state.status = "Load terrain before exporting a Google Earth overlay.".to_string();
        return;
    };
    let (min_elev, max_elev) = match selected_export_range(&state.min_text, &state.max_text) {
        Ok(range) => range,
        Err(err) => {
            state.status = err;
            return;
        }
    };
    let default_name = default_export_name(&state.focus_label);
    let picked = rfd::FileDialog::new()
        .set_title("Export Google Earth overlay")
        .set_file_name(&default_name)
        .add_filter("Google Earth overlay", &["kmz"])
        .save_file();
    let Some(path) = picked else {
        state.status = "Google Earth export cancelled.".to_string();
        return;
    };
    let path = ensure_kmz_path(path);
    let place_name = state.focus_label.clone();
    state.exporting = true;
    state.status = "Exporting Google Earth overlay…".to_string();
    let tx = tx.clone();
    thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| {
            let overlay = build_overlay(&field, min_elev, max_elev, &place_name)?;
            write_kmz(&path, &overlay)?;
            Ok(path.display().to_string())
        }))
        .unwrap_or_else(|_| Err("Google Earth export stopped unexpectedly.".to_string()));
        let _ = tx.send(WorkerMsg::Export { result });
    });
}

fn start_label_load(state: &AppState, tx: &mpsc::Sender<WorkerMsg>, field: &HeightField) {
    let id = state.load_id;
    let zoom = state.zoom_hint;
    let field = field.clone();
    let tx = tx.clone();
    thread::spawn(move || {
        let labels = catch_unwind(AssertUnwindSafe(|| load_area_labels(&field, zoom)))
            .unwrap_or_else(|_| Ok(Vec::new()))
            .unwrap_or_default();
        let _ = tx.send(WorkerMsg::Labels { id, labels });
    });
}

fn start_imagery_load(state: &mut AppState, tx: &mpsc::Sender<WorkerMsg>, field: &HeightField) {
    if state.imagery_loading {
        return;
    }
    state.imagery_loading = true;
    state.imagery_error = None;
    let id = state.load_id;
    let field = field.clone();
    let cancel = Arc::clone(&state.cancel);
    let tx = tx.clone();
    thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| load_imagery(&field, &cancel)))
            .unwrap_or_else(|_| Err("Satellite imagery loading stopped unexpectedly.".to_string()));
        let _ = tx.send(WorkerMsg::Imagery { id, result });
    });
}

fn start_detail_load(
    state: &mut AppState,
    tx: &mpsc::Sender<WorkerMsg>,
    window: DetailWindow,
) {
    if state.detail_loading {
        return;
    }
    state.detail_loading = true;
    let id = state.load_id;
    let cancel = Arc::clone(&state.cancel);
    let tx = tx.clone();
    thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| load_detail_imagery(&window, &cancel)))
            .unwrap_or_else(|_| Err("Satellite imagery loading stopped unexpectedly.".to_string()));
        let _ = tx.send(WorkerMsg::DetailImagery { id, result });
    });
}

fn update_detail_imagery(
    context: &Context,
    state: &mut AppState,
    tx: &mpsc::Sender<WorkerMsg>,
    camera: &Camera,
    detail_mesh: &mut Option<Gm<Mesh, ColorMaterial>>,
) {
    let request = {
        let Some(field) = state.field.as_ref() else {
            *detail_mesh = None;
            return;
        };
        if state.map_style == MapStyle::Terrain || state.imagery.is_none() {
            None
        } else {
            let distance = camera.position().distance(camera.target()).max(1.0);
            if distance > DETAIL_DISTANCE {
                None
            } else {
                let target = camera.target();
                let (lat, lon) =
                    local_to_lat_lon(field.origin_lat, field.origin_lon, target.x, target.z);
                let base_zoom = imagery_zoom(field.zoom, field.tiles_across);
                // Oblique views see farther than the orbit distance, so load a
                // wider patch and let the tile cap choose the zoom.
                let radius = (distance * 1.8).clamp(900.0, 18_000.0) as f64;
                detail_window(lat, lon, radius, base_zoom).map(|window| (window, lat, lon))
            }
        }
    };
    let Some((window, lat, lon)) = request else {
        *detail_mesh = None;
        return;
    };
    let covered = state
        .detail
        .as_ref()
        .is_some_and(|patch| detail_covers(patch, lat, lon, &window));
    if covered {
        if detail_mesh.is_none() {
            if let Some(field) = state.field.as_ref() {
                rebuild_detail_mesh(context, field, state, detail_mesh);
            }
        }
        return;
    }
    if !state.detail_loading {
        start_detail_load(state, tx, window);
    }
}

fn rebuild_detail_mesh(
    context: &Context,
    field: &HeightField,
    state: &AppState,
    detail_mesh: &mut Option<Gm<Mesh, ColorMaterial>>,
) {
    if state.map_style == MapStyle::Terrain {
        *detail_mesh = None;
        return;
    }
    let Some(patch) = state.detail.as_ref() else {
        *detail_mesh = None;
        return;
    };
    let painted = bake_patch_overlay(patch, field, state.min_elev, state.max_elev);
    let cpu = build_imagery_patch_mesh(
        field,
        patch.west,
        patch.south,
        patch.east,
        patch.north,
        state.exaggeration,
    );
    let has_geometry = match &cpu.positions {
        Positions::F32(positions) => positions.len() >= 4,
        _ => false,
    };
    if !has_geometry {
        *detail_mesh = None;
        return;
    }
    *detail_mesh = Some(Gm::new(
        Mesh::new(context, &cpu),
        imagery_material_with_mipmap(context, &painted, false),
    ));
}

fn start_road_load(state: &mut AppState, tx: &mpsc::Sender<WorkerMsg>, field: &HeightField) {
    if state.roads_loading {
        return;
    }
    state.roads_loading = true;
    let id = state.load_id;
    let field = field.clone();
    let cancel = Arc::clone(&state.cancel);
    let tx = tx.clone();
    thread::spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(|| load_roads(&field, &cancel)))
            .unwrap_or_else(|_| Err("Road loading stopped unexpectedly.".to_string()));
        let _ = tx.send(WorkerMsg::Roads { id, result });
    });
}

fn rebuild_view(
    context: &Context,
    field: &HeightField,
    state: &AppState,
    terrain_mesh: &mut Option<Gm<Mesh, PhysicalMaterial>>,
    imagery_mesh: &mut Option<Gm<Mesh, ColorMaterial>>,
    road_mesh: &mut Option<Gm<Mesh, ColorMaterial>>,
) {
    let use_imagery = state.map_style != MapStyle::Terrain && state.imagery.is_some();
    if use_imagery {
        let imagery = state.imagery.as_ref().expect("imagery");
        let painted = bake_range_overlay(&imagery.satellite, field, state.min_elev, state.max_elev);
        let cpu = build_surface_mesh(
            field,
            state.min_elev,
            state.max_elev,
            state.exaggeration,
            SurfaceStyle::Imagery,
        );
        *terrain_mesh = None;
        *imagery_mesh = Some(Gm::new(
            Mesh::new(context, &cpu),
            imagery_material(context, &painted),
        ));
    } else {
        let cpu = build_mesh(field, state.min_elev, state.max_elev, state.exaggeration);
        let mut material = PhysicalMaterial::default();
        material.roughness = 0.92;
        material.metallic = 0.0;
        *imagery_mesh = None;
        *terrain_mesh = Some(Gm::new(Mesh::new(context, &cpu), material));
    }
    if !roads_visible(state.show_roads, state.map_style) {
        *road_mesh = None;
    }
}

fn rebuild_road_mesh(
    context: &Context,
    field: &HeightField,
    network: Option<&RoadNetwork>,
    show_roads: bool,
    map_style: MapStyle,
    exaggeration: f32,
    road_width_bucket: &mut i32,
    camera: &Camera,
    road_mesh: &mut Option<Gm<Mesh, ColorMaterial>>,
) {
    if !roads_visible(show_roads, map_style) {
        *road_mesh = None;
        return;
    }
    let distance = camera.position().distance(camera.target()).max(1.0);
    let bucket = (distance.log2() * 4.0) as i32;
    if road_mesh.is_some() && bucket == *road_width_bucket {
        return;
    }
    let Some(network) = network else {
        *road_mesh = None;
        return;
    };
    if network.lines.is_empty() {
        *road_mesh = None;
        return;
    }
    let cpu = build_road_mesh(field, network, exaggeration, distance);
    let has_geometry = match &cpu.positions {
        Positions::F32(positions) => positions.len() >= 4,
        _ => false,
    };
    if !has_geometry {
        *road_mesh = None;
        return;
    }
    *road_mesh = Some(Gm::new(Mesh::new(context, &cpu), road_material()));
    *road_width_bucket = bucket;
}

fn road_material() -> ColorMaterial {
    ColorMaterial {
        color: Srgba::WHITE,
        texture: None,
        render_states: RenderStates {
            cull: Cull::None,
            depth_test: DepthTest::LessOrEqual,
            ..Default::default()
        },
        is_transparent: false,
    }
}

fn imagery_material(context: &Context, image: &image::RgbaImage) -> ColorMaterial {
    imagery_material_with_mipmap(context, image, true)
}

fn imagery_material_with_mipmap(
    context: &Context,
    image: &image::RgbaImage,
    mipmap: bool,
) -> ColorMaterial {
    let mut data = Vec::with_capacity((image.width() * image.height()) as usize);
    for pixel in image.pixels() {
        data.push([pixel[0], pixel[1], pixel[2], pixel[3]]);
    }
    let mut cpu_texture = CpuTexture {
        name: "imagery".to_string(),
        data: TextureData::RgbaU8(data),
        width: image.width(),
        height: image.height(),
        min_filter: Interpolation::Linear,
        mag_filter: Interpolation::Linear,
        mipmap: if mipmap {
            Some(Mipmap::default())
        } else {
            None
        },
        wrap_s: Wrapping::ClampToEdge,
        wrap_t: Wrapping::ClampToEdge,
    };
    cpu_texture.data.to_linear_srgb();
    ColorMaterial {
        color: Srgba::WHITE,
        texture: Some(Texture2DRef::from_cpu_texture(context, &cpu_texture)),
        render_states: RenderStates {
            depth_test: DepthTest::LessOrEqual,
            ..Default::default()
        },
        is_transparent: false,
    }
}

fn look_at_place(
    camera: &mut Camera,
    control: &mut OrbitControl,
    field: &HeightField,
    lat: f64,
    lon: f64,
    exaggeration: f32,
    view_2d: bool,
) {
    let (x, z) = local_xz(field.origin_lat, field.origin_lon, lat, lon);
    let elev = field.elevation_at_local(x, z).unwrap_or(1500.0) * exaggeration;
    let target = vec3(x, elev, z);
    let span = (field.meters_x * field.width as f32)
        .max(field.meters_z * field.height as f32)
        .max(8000.0);
    control.target = target;
    if view_2d {
        let (_, back) = fly_to_view(target, span);
        camera.set_view(
            vec3(target.x, target.y + back, target.z),
            target,
            vec3(0.0, 0.0, -1.0),
        );
    } else {
        let (position, _) = fly_to_view(target, span);
        camera.set_view(position, target, vec3(0.0, 1.0, 0.0));
    }
}

/// Place the camera southeast of the destination so a city on a plain still
/// shows the higher ground beside it, and keep the eye above the terrain.
fn fly_to_view(target: Vec3, span: f32) -> (Vec3, f32) {
    let back = (span * 0.42).clamp(14000.0, 220000.0);
    let height = (back * 0.62).max(target.y + 2500.0);
    let position = target + vec3(back * 0.72, height, back * 0.48);
    (position, back)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_icon_decodes_from_the_png() {
        assert!(window_icon().is_some());
    }

    #[test]
    fn window_icon_has_transparent_corners() {
        let (rgba, width, height) = window_icon_rgba().expect("window icon");
        let alpha = |x: u32, y: u32| rgba[((y * width + x) * 4 + 3) as usize];
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(width - 1, 0), 0);
        assert_eq!(alpha(0, height - 1), 0);
        assert_eq!(alpha(width - 1, height - 1), 0);
    }

    #[test]
    fn denver_fly_to_stays_above_the_plain_and_looks_from_the_southeast() {
        let target = vec3(-3700.0, 2550.0, -3600.0);
        let (position, back) = fly_to_view(target, 150_635.0);
        assert!(
            back > 40_000.0,
            "city view should stand back far enough to see nearby ranges"
        );
        assert!(
            position.y > target.y + 8_000.0,
            "camera must stay well above Denver's plain"
        );
        assert!(
            position.x > target.x,
            "camera should sit east of Denver so the Front Range stays in view"
        );
        assert!(
            position.z > target.z,
            "camera should sit south of the target"
        );
    }

    #[test]
    fn region_fly_to_does_not_clamp_inside_a_large_heightfield() {
        let target = vec3(0.0, 1200.0, 0.0);
        let (position, back) = fly_to_view(target, 2_170_910.0);
        assert!(back >= 200_000.0);
        assert!(position.y > 50_000.0);
    }

    #[test]
    fn underground_camera_is_lifted_above_the_terrain() {
        let lifted = clamp_camera_height(vec3(10.0, 200.0, -4.0), 900.0);
        assert!(lifted.y >= 900.0 + CAMERA_CLEARANCE);
        assert_eq!(lifted.x, 10.0);
        assert_eq!(lifted.z, -4.0);
        let kept = clamp_camera_height(vec3(10.0, 4000.0, -4.0), 900.0);
        assert_eq!(kept.y, 4000.0);
    }

    #[test]
    fn overhead_view_looks_straight_down_with_north_up() {
        let target = vec3(100.0, 1500.0, -80.0);
        let position = vec3(target.x, target.y + 20_000.0, target.z);
        assert_eq!(position.x, target.x);
        assert_eq!(position.z, target.z);
        assert!(position.y > target.y);
        let up = vec3(0.0, 0.0, -1.0);
        assert!(
            up.z < 0.0,
            "north is -z, so the overhead up vector keeps north at the top"
        );
    }

    #[test]
    fn north_up_places_the_camera_south_of_the_target_and_keeps_distance() {
        let target = vec3(10.0, 1500.0, -20.0);
        let position = vec3(8010.0, 6500.0, 3980.0);
        let distance = position.distance(target);
        let (north_up, up) = north_up_pose(position, target);
        assert!((north_up.distance(target) - distance).abs() < 1.0);
        assert!(
            (north_up.y - position.y).abs() < 1.0,
            "tilt height should stay the same"
        );
        assert!((north_up.x - target.x).abs() < 0.01);
        assert!(
            north_up.z > target.z,
            "camera should sit south of the target so north is up"
        );
        assert_eq!(up, vec3(0.0, 1.0, 0.0));
    }

    fn flat_field() -> HeightField {
        HeightField {
            origin_lat: 0.0,
            origin_lon: 0.0,
            width: 41,
            height: 41,
            meters_x: 100.0,
            meters_z: 100.0,
            elevations: vec![100.0; 41 * 41],
            valid: vec![true; 41 * 41],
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
    fn cursor_ray_hits_the_terrain_under_the_middle_of_the_view() {
        let field = flat_field();
        let viewport = Viewport::new_at_origo(800, 600);
        let camera = Camera::new_perspective(
            viewport,
            vec3(0.0, 4000.0, 4000.0),
            vec3(0.0, 100.0, 0.0),
            vec3(0.0, 1.0, 0.0),
            degrees(45.0),
            10.0,
            250000.0,
        );
        let hit = pick_terrain(&camera, &field, 1.0, PhysicalPoint { x: 400.0, y: 300.0 })
            .expect("the center of the view should hit the terrain");
        assert!((hit.y - 100.0).abs() < 2.0);
        assert!(hit.x.abs() < 80.0);
        assert!(hit.z.abs() < 80.0);
    }

    #[test]
    fn zooming_toward_a_picked_point_moves_closer_to_that_point() {
        let field = flat_field();
        let viewport = Viewport::new_at_origo(800, 600);
        let mut camera = Camera::new_perspective(
            viewport,
            vec3(0.0, 4000.0, 4000.0),
            vec3(0.0, 100.0, 0.0),
            vec3(0.0, 1.0, 0.0),
            degrees(45.0),
            10.0,
            250000.0,
        );
        let mut control =
            OrbitControl::new(camera.target(), MIN_ORBIT_DISTANCE, MAX_ORBIT_DISTANCE);
        let pixel = PhysicalPoint { x: 520.0, y: 280.0 };
        let focus =
            pick_terrain(&camera, &field, 1.0, pixel).expect("the cursor should hit the terrain");
        let before = camera.position().distance(focus);
        zoom_toward_cursor(&mut camera, &mut control, Some(&field), 1.0, pixel, 400.0);
        let after = camera.position().distance(focus);
        assert!(
            after < before,
            "zoom should move the camera toward the point under the cursor"
        );
        assert!(camera.position().y > 100.0 + CAMERA_CLEARANCE);
        zoom_toward_cursor(
            &mut camera,
            &mut control,
            Some(&field),
            1.0,
            pixel,
            50_000.0,
        );
        let held = camera.position().distance(focus);
        assert!(
            held + 1.0 >= CAMERA_CLEARANCE,
            "zoom must stop before the camera reaches the terrain under the cursor"
        );
        assert!(camera.position().y > 100.0);
    }
}

fn elevation_span(field: &HeightField) -> (f32, f32) {
    let mut low = f32::INFINITY;
    let mut high = f32::NEG_INFINITY;
    for (elev, valid) in field.elevations.iter().zip(field.valid.iter()) {
        if *valid {
            low = low.min(*elev);
            high = high.max(*elev);
        }
    }
    if !low.is_finite() || !high.is_finite() {
        (0.0, 0.0)
    } else {
        (low, high)
    }
}

fn terrain_ready_status(
    field: &HeightField,
    low: f32,
    high: f32,
    min_elev: f32,
    max_elev: f32,
) -> String {
    let missing = if field.missing_tiles > 0 {
        format!(
            " {} of {} tiles missing. Gray areas have no elevation data.",
            field.missing_tiles, field.tile_count
        )
    } else {
        String::new()
    };
    format!(
        "Terrain ready around {:.2}, {:.2}. Elevation {:.0}–{:.0} m. Highlighting {:.0}–{:.0} m.{missing}",
        field.origin_lat, field.origin_lon, low, high, min_elev, max_elev
    )
}

fn parse_range(min_text: &str, max_text: &str) -> Result<(f32, f32), String> {
    if min_text.trim().is_empty() || max_text.trim().is_empty() {
        return Err("Enter both a minimum and a maximum elevation.".to_string());
    }
    let min: f32 = min_text
        .trim()
        .parse()
        .map_err(|_| "Enter numeric minimum and maximum elevations.".to_string())?;
    let max: f32 = max_text
        .trim()
        .parse()
        .map_err(|_| "Enter numeric minimum and maximum elevations.".to_string())?;
    if min > max {
        return Err("Minimum elevation must be less than or equal to the maximum.".to_string());
    }
    Ok((min, max))
}

#[derive(Clone, Copy)]
enum NavIcon {
    Plus,
    Minus,
    North,
    South,
    East,
    West,
    TiltUp,
    TiltDown,
    NorthUp,
}

fn icon_click_button(ui: &mut three_d::egui::Ui, icon: NavIcon, tooltip: &str) -> bool {
    use three_d::egui::*;
    let size = vec2(26.0, 26.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let response = response.on_hover_text(tooltip);
    let visuals = ui.style().interact(&response);
    ui.painter()
        .rect(rect, 4.0, visuals.bg_fill, visuals.bg_stroke);
    paint_nav_icon(
        ui.painter(),
        rect.shrink(5.0),
        icon,
        visuals.fg_stroke.color,
    );
    response.clicked()
}

fn icon_hold_button(
    ui: &mut three_d::egui::Ui,
    icon: NavIcon,
    tooltip: &str,
    enabled: bool,
) -> bool {
    use three_d::egui::*;
    let size = vec2(26.0, 26.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let response = response.on_hover_text(tooltip);
    let visuals = ui.style().interact(&response);
    let fill = if enabled {
        visuals.bg_fill
    } else {
        ui.visuals().widgets.noninteractive.bg_fill
    };
    let stroke = if enabled {
        visuals.fg_stroke
    } else {
        ui.visuals().widgets.noninteractive.fg_stroke
    };
    ui.painter().rect(rect, 4.0, fill, visuals.bg_stroke);
    paint_nav_icon(ui.painter(), rect.shrink(7.0), icon, stroke.color);
    enabled && (response.is_pointer_button_down_on() || (response.clicked() && !response.hovered()))
}

fn paint_nav_icon(
    painter: &three_d::egui::Painter,
    rect: three_d::egui::Rect,
    icon: NavIcon,
    color: three_d::egui::Color32,
) {
    use three_d::egui::*;
    let stroke = Stroke::new(2.0, color);
    let c = rect.center();
    match icon {
        NavIcon::Plus => {
            painter.line_segment([pos2(rect.left(), c.y), pos2(rect.right(), c.y)], stroke);
            painter.line_segment([pos2(c.x, rect.top()), pos2(c.x, rect.bottom())], stroke);
        }
        NavIcon::Minus => {
            painter.line_segment([pos2(rect.left(), c.y), pos2(rect.right(), c.y)], stroke);
        }
        NavIcon::North => fill_triangle(
            painter,
            pos2(c.x, rect.top()),
            pos2(rect.left(), rect.bottom()),
            pos2(rect.right(), rect.bottom()),
            color,
        ),
        NavIcon::South => fill_triangle(
            painter,
            pos2(c.x, rect.bottom()),
            pos2(rect.left(), rect.top()),
            pos2(rect.right(), rect.top()),
            color,
        ),
        NavIcon::West => fill_triangle(
            painter,
            pos2(rect.left(), c.y),
            pos2(rect.right(), rect.top()),
            pos2(rect.right(), rect.bottom()),
            color,
        ),
        NavIcon::East => fill_triangle(
            painter,
            pos2(rect.right(), c.y),
            pos2(rect.left(), rect.top()),
            pos2(rect.left(), rect.bottom()),
            color,
        ),
        NavIcon::TiltUp => {
            painter.line_segment(
                [
                    pos2(rect.left(), rect.bottom() - 1.0),
                    pos2(c.x, rect.top()),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(c.x, rect.top()),
                    pos2(rect.right(), rect.bottom() - 1.0),
                ],
                stroke,
            );
        }
        NavIcon::TiltDown => {
            painter.line_segment(
                [
                    pos2(rect.left(), rect.top() + 1.0),
                    pos2(c.x, rect.bottom()),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(c.x, rect.bottom()),
                    pos2(rect.right(), rect.top() + 1.0),
                ],
                stroke,
            );
        }
        NavIcon::NorthUp => {
            painter.circle_stroke(c, rect.width() * 0.48, stroke);
            fill_triangle(
                painter,
                pos2(c.x, rect.top() + 1.0),
                pos2(rect.left() + 2.0, c.y + 1.0),
                pos2(rect.right() - 2.0, c.y + 1.0),
                color,
            );
            painter.line_segment(
                [pos2(c.x, c.y + 1.0), pos2(c.x, rect.bottom() - 1.0)],
                stroke,
            );
        }
    }
}

fn fill_triangle(
    painter: &three_d::egui::Painter,
    a: three_d::egui::Pos2,
    b: three_d::egui::Pos2,
    c: three_d::egui::Pos2,
    color: three_d::egui::Color32,
) {
    use three_d::egui::*;
    painter.add(Shape::convex_polygon(vec![a, b, c], color, Stroke::NONE));
}

fn handle_mouse_nav(
    camera: &mut Camera,
    control: &mut OrbitControl,
    events: &mut [Event],
    view_2d: bool,
    field: Option<&HeightField>,
    exaggeration: f32,
) {
    handle_pan(camera, control, events, view_2d);
    handle_wheel_zoom(camera, control, events, field, exaggeration);
    if !view_2d {
        control.handle_events(camera, events);
    }
}

fn handle_pan(
    camera: &mut Camera,
    control: &mut OrbitControl,
    events: &mut [Event],
    left_also: bool,
) {
    for event in events {
        if let Event::MouseMotion {
            button,
            delta,
            handled,
            ..
        } = event
        {
            if *handled {
                continue;
            }
            let pan_button = *button == Some(MouseButton::Right)
                || (left_also && *button == Some(MouseButton::Left));
            if !pan_button {
                continue;
            }
            let right = camera.right_direction();
            let up = camera.up();
            let position = camera.position();
            let target = camera.target();
            let scale = position.distance(control.target) * 0.002;
            let shift = -right * delta.0 * scale + up * delta.1 * scale;
            camera.set_view(position + shift, target + shift, up);
            control.target = camera.target();
        }
    }
}

fn handle_wheel_zoom(
    camera: &mut Camera,
    control: &mut OrbitControl,
    events: &mut [Event],
    field: Option<&HeightField>,
    exaggeration: f32,
) {
    for event in events {
        match event {
            Event::MouseWheel {
                delta,
                position,
                handled,
                ..
            } => {
                if *handled {
                    continue;
                }
                let speed = 0.01 * control.target.distance(camera.position()) + 0.001;
                zoom_toward_cursor(
                    camera,
                    control,
                    field,
                    exaggeration,
                    *position,
                    speed * delta.1,
                );
                *handled = true;
            }
            Event::PinchGesture {
                delta,
                position,
                handled,
                ..
            } => {
                if *handled {
                    continue;
                }
                let speed = control.target.distance(camera.position()) + 0.1;
                zoom_toward_cursor(
                    camera,
                    control,
                    field,
                    exaggeration,
                    *position,
                    speed * *delta,
                );
                *handled = true;
            }
            _ => {}
        }
    }
}

fn zoom_toward_cursor(
    camera: &mut Camera,
    control: &mut OrbitControl,
    field: Option<&HeightField>,
    exaggeration: f32,
    pixel: PhysicalPoint,
    delta: f32,
) {
    let focus = field
        .and_then(|field| pick_terrain(camera, field, exaggeration, pixel))
        .unwrap_or(control.target);
    // zoom_towards clamps against the orbit distance, not the picked point.
    // Cap inward zoom so the camera cannot pass through the point under the cursor.
    let delta = if delta > 0.0 {
        let room = (camera.position().distance(focus) - CAMERA_CLEARANCE).max(0.0);
        delta.min(room)
    } else {
        delta
    };
    camera.zoom_towards(focus, delta, MIN_ORBIT_DISTANCE, MAX_ORBIT_DISTANCE);
    control.target = camera.target();
}

fn pick_terrain(
    camera: &Camera,
    field: &HeightField,
    exaggeration: f32,
    pixel: PhysicalPoint,
) -> Option<Vec3> {
    let origin = camera.position();
    let dir = camera.view_direction_at_pixel(pixel);
    let half_w = field.meters_x * (field.width.saturating_sub(1) as f32) * 0.5;
    let half_h = field.meters_z * (field.height.saturating_sub(1) as f32) * 0.5;
    let (mut t0, mut t1) = ray_xz_interval(origin, dir, half_w, half_h)?;
    t0 = t0.max(camera.z_near());
    t1 = t1.min(camera.z_far());
    if t1 <= t0 {
        return None;
    }
    let step = field.meters_x.min(field.meters_z).max(8.0);
    let mut prev_t = t0;
    let mut prev_above = {
        let p = origin + dir * t0;
        p.y > field.ground_elevation(p.x, p.z) * exaggeration
    };
    let mut t = t0 + step;
    while t <= t1 + step {
        let sample_t = t.min(t1);
        let p = origin + dir * sample_t;
        let above = p.y > field.ground_elevation(p.x, p.z) * exaggeration;
        if prev_above && !above {
            let mut lo = prev_t;
            let mut hi = sample_t;
            for _ in 0..18 {
                let mid = (lo + hi) * 0.5;
                let q = origin + dir * mid;
                if q.y > field.ground_elevation(q.x, q.z) * exaggeration {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let hit = origin + dir * hi;
            let ground = field.ground_elevation(hit.x, hit.z) * exaggeration;
            return Some(vec3(hit.x, ground, hit.z));
        }
        if sample_t >= t1 {
            break;
        }
        prev_above = above;
        prev_t = sample_t;
        t += step;
    }
    None
}

fn ray_xz_interval(origin: Vec3, dir: Vec3, half_w: f32, half_h: f32) -> Option<(f32, f32)> {
    let mut t0 = 0.0f32;
    let mut t1 = f32::INFINITY;
    for (origin_a, dir_a, min_a, max_a) in [
        (origin.x, dir.x, -half_w, half_w),
        (origin.z, dir.z, -half_h, half_h),
    ] {
        if dir_a.abs() < 1e-8 {
            if origin_a < min_a || origin_a > max_a {
                return None;
            }
            continue;
        }
        let mut ta = (min_a - origin_a) / dir_a;
        let mut tb = (max_a - origin_a) / dir_a;
        if ta > tb {
            std::mem::swap(&mut ta, &mut tb);
        }
        t0 = t0.max(ta);
        t1 = t1.min(tb);
        if t1 < t0 {
            return None;
        }
    }
    Some((t0, t1))
}

fn apply_nav_input(
    camera: &mut Camera,
    control: &mut OrbitControl,
    nav: &NavInput,
    view_2d: bool,
    elapsed_ms: f32,
) {
    let dt = (elapsed_ms / 1000.0).clamp(0.008, 0.05);
    let distance = camera
        .position()
        .distance(control.target)
        .max(MIN_ORBIT_DISTANCE);
    if nav.zoom_in {
        camera.zoom_towards(
            control.target,
            distance * 1.6 * dt,
            MIN_ORBIT_DISTANCE,
            MAX_ORBIT_DISTANCE,
        );
        control.target = camera.target();
    }
    if nav.zoom_out {
        camera.zoom_towards(
            control.target,
            -distance * 1.6 * dt,
            MIN_ORBIT_DISTANCE,
            MAX_ORBIT_DISTANCE,
        );
        control.target = camera.target();
    }
    let pan_step = distance * 0.9 * dt;
    let mut shift = vec3(0.0, 0.0, 0.0);
    if nav.pan_east {
        shift.x += pan_step;
    }
    if nav.pan_west {
        shift.x -= pan_step;
    }
    if nav.pan_south {
        shift.z += pan_step;
    }
    if nav.pan_north {
        shift.z -= pan_step;
    }
    if shift.x != 0.0 || shift.z != 0.0 {
        let up = camera.up();
        let position = camera.position();
        let target = camera.target();
        camera.set_view(position + shift, target + shift, up);
        control.target = camera.target();
    }
    if !view_2d {
        if nav.tilt_up {
            camera.rotate_around_with_fixed_up(control.target, 0.0, 1.4 * dt);
        }
        if nav.tilt_down {
            camera.rotate_around_with_fixed_up(control.target, 0.0, -1.4 * dt);
        }
    }
}

fn set_overhead_view(camera: &mut Camera, control: &mut OrbitControl) {
    let target = control.target;
    let distance = camera.position().distance(target).max(MIN_ORBIT_DISTANCE);
    camera.set_view(
        vec3(target.x, target.y + distance, target.z),
        target,
        vec3(0.0, 0.0, -1.0),
    );
}

fn set_north_up_view(camera: &mut Camera, control: &mut OrbitControl, view_2d: bool) {
    if view_2d {
        set_overhead_view(camera, control);
        return;
    }
    let target = control.target;
    let (position, up) = north_up_pose(camera.position(), target);
    camera.set_view(position, target, up);
}

/// Keep the same orbit distance and height, and place the camera south of the
/// target so north (-z) is up. A near-nadir 3D view is nudged south so north-up
/// stays well-defined without switching to 2D.
fn north_up_pose(position: Vec3, target: Vec3) -> (Vec3, Vec3) {
    let offset = position - target;
    let distance = position.distance(target).max(MIN_ORBIT_DISTANCE);
    let mut horiz = (offset.x * offset.x + offset.z * offset.z).sqrt();
    let mut height = offset.y;
    if horiz < distance * 0.05 {
        horiz = distance * 0.05;
        let signed = if height < 0.0 { -1.0 } else { 1.0 };
        height = signed * (distance * distance - horiz * horiz).max(0.0).sqrt();
    }
    (
        vec3(target.x, target.y + height, target.z + horiz),
        vec3(0.0, 1.0, 0.0),
    )
}

fn keep_camera_above_terrain(
    camera: &mut Camera,
    control: &mut OrbitControl,
    field: &HeightField,
    exaggeration: f32,
) {
    let mut target = control.target;
    let ground_target = field.ground_elevation(target.x, target.z) * exaggeration;
    if target.y < ground_target {
        target.y = ground_target;
    }
    let ground_camera =
        field.ground_elevation(camera.position().x, camera.position().z) * exaggeration;
    let position = clamp_camera_height(camera.position(), ground_camera);
    let up = camera.up();
    camera.set_view(position, target, up);
    control.target = target;
}

fn clamp_camera_height(position: Vec3, ground: f32) -> Vec3 {
    let min_y = ground + CAMERA_CLEARANCE;
    if position.y < min_y {
        vec3(position.x, min_y, position.z)
    } else {
        position
    }
}

fn visible_labels(
    field: &HeightField,
    area_labels: &[MapLabel],
    focus_label: &str,
    focus_lat: f64,
    focus_lon: f64,
    camera: &Camera,
    viewport: Viewport,
    dpr: f32,
    panel_right: f32,
) -> Vec<(String, String, three_d::egui::Pos2)> {
    let mut candidates: Vec<(String, String, f64, f64)> = Vec::new();
    if !focus_label.trim().is_empty() {
        candidates.push((
            focus_label.to_string(),
            "city".to_string(),
            focus_lat,
            focus_lon,
        ));
    }
    for label in area_labels {
        if label.name.eq_ignore_ascii_case(focus_label) {
            continue;
        }
        candidates.push((label.name.clone(), label.kind.clone(), label.lat, label.lon));
    }
    if candidates.len() <= 1 {
        for place in LABELS {
            candidates.push((
                place.name.to_string(),
                place.kind.to_string(),
                place.lat,
                place.lon,
            ));
        }
    }

    let half_w = field.meters_x * field.width as f32 * 0.5;
    let half_h = field.meters_z * field.height as f32 * 0.5;
    let mut labels = Vec::new();
    let mut placed: Vec<three_d::egui::Pos2> = Vec::new();
    for (name, kind, lat, lon) in candidates {
        let (x, z) = local_xz(field.origin_lat, field.origin_lon, lat, lon);
        if x.abs() > half_w || z.abs() > half_h {
            continue;
        }
        // No-data samples have no elevation, so the label sits just above the flat patch.
        let elev = field.elevation_at_local(x, z).unwrap_or(0.0) * 1.6 + 80.0;
        let pixel = camera.pixel_at_position(vec3(x, elev, z));
        let sx = pixel.x / dpr;
        let sy = (viewport.height as f32 - pixel.y) / dpr;
        if sx > panel_right + 8.0
            && sx < viewport.width as f32 / dpr - 20.0
            && sy > 10.0
            && sy < viewport.height as f32 / dpr - 10.0
        {
            let pos = three_d::egui::pos2(sx, sy);
            let crowded = placed.iter().any(|other| other.distance(pos) < 46.0);
            if crowded && !name.eq_ignore_ascii_case(focus_label) {
                continue;
            }
            placed.push(pos);
            labels.push((name, kind, pos));
        }
    }
    labels
}

fn visible_road_labels(
    field: &HeightField,
    names: &[roads::RoadName],
    camera: &Camera,
    viewport: Viewport,
    dpr: f32,
    panel_right: f32,
) -> Vec<(String, three_d::egui::Pos2)> {
    let half_w = field.meters_x * field.width as f32 * 0.5;
    let half_h = field.meters_z * field.height as f32 * 0.5;
    let mut labels = Vec::new();
    let mut placed: Vec<three_d::egui::Pos2> = Vec::new();
    for road in names {
        let (x, z) = local_xz(field.origin_lat, field.origin_lon, road.lat, road.lon);
        if x.abs() > half_w || z.abs() > half_h {
            continue;
        }
        let elev = field.elevation_at_local(x, z).unwrap_or(0.0) * 1.6 + 40.0;
        let pixel = camera.pixel_at_position(vec3(x, elev, z));
        let sx = pixel.x / dpr;
        let sy = (viewport.height as f32 - pixel.y) / dpr;
        if sx > panel_right + 8.0
            && sx < viewport.width as f32 / dpr - 20.0
            && sy > 10.0
            && sy < viewport.height as f32 / dpr - 10.0
        {
            let pos = three_d::egui::pos2(sx, sy);
            if placed.iter().any(|other| other.distance(pos) < 78.0) {
                continue;
            }
            placed.push(pos);
            labels.push((road.name.clone(), pos));
        }
    }
    labels
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "The 3D view failed to start.".to_string()
    }
}

fn show_startup_error(message: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let text: Vec<u16> = std::ffi::OsStr::new(message)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let caption: Vec<u16> = std::ffi::OsStr::new("Elevation Finder")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), 0x10);
        }
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display alert \"Elevation Finder\" message \"{}\"",
            message.replace('\\', "\\\\").replace('"', "\\\"")
        );
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .status();
        return;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let shown = std::process::Command::new("zenity")
            .args(["--error", "--title", "Elevation Finder", "--text", message])
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !shown {
            eprintln!("{message}");
        }
    }
}

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn MessageBoxW(
        hwnd: *mut std::ffi::c_void,
        text: *const u16,
        caption: *const u16,
        flags: u32,
    ) -> i32;
}
