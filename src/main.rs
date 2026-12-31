#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod export;
mod geo;
mod labels;
mod places;
mod terrain;

use export::{build_overlay, default_export_name, ensure_kmz_path, selected_export_range, write_kmz};
use geo::{local_xz, search_places, SearchHit};
use labels::{load_area_labels, MapLabel};
use places::LABELS;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use terrain::{build_mesh, load_heightfield, HeightField};
use three_d::*;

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
    let mut control = OrbitControl::new(camera.target(), 800.0, 400000.0);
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
    };

    let (tx, rx) = mpsc::channel();
    start_load(&mut state, &tx, "Colorado");
    let mut terrain_mesh: Option<Gm<Mesh, PhysicalMaterial>> = None;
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
                            rebuild_mesh(
                                &context,
                                &field,
                                state.min_elev,
                                state.max_elev,
                                state.exaggeration,
                                &mut terrain_mesh,
                            );
                            if !state.flew_for_load {
                                look_at_place(
                                    &mut camera,
                                    &mut control,
                                    &field,
                                    state.lat,
                                    state.lon,
                                    state.exaggeration,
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
                                rebuild_mesh(
                                    &context,
                                    &field,
                                    state.min_elev,
                                    state.max_elev,
                                    state.exaggeration,
                                    &mut terrain_mesh,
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
                                );
                                start_label_load(&state, &tx, &field);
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
                    _ => {}
                }
            }
        }

        let mut fly_to: Option<SearchHit> = None;
        let mut apply_range = false;
        let mut start_search = false;
        let mut retry_load = false;
        let mut start_export = false;

        camera.set_viewport(frame_input.viewport);
        handle_pan(&mut camera, &mut control, &frame_input.events);
        control.handle_events(&mut camera, &mut frame_input.events);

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
                        ui.label("Drag to orbit, right-drag to pan, scroll to zoom.");
                        ui.label("Map data: Mapterhorn elevation, Nominatim search.");
                        ui.label("Place names © OpenStreetMap contributors, OpenFreeMap.");
                    });
                state.panel_right = panel.response.rect.right();

                let viewport = frame_input.viewport;
                let dpr = frame_input.device_pixel_ratio;
                let width = viewport.width as f32 / dpr;
                let height = viewport.height as f32 / dpr;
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
                    if status_rect.is_some_and(|status| status.intersects(rect)) {
                        continue;
                    }
                    painter.rect_filled(rect, 3.0, Color32::from_black_alpha(170));
                    painter.galley(rect.min + vec2(6.0, 3.0), galley, color);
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
                    if let Some(field) = state.field.as_ref() {
                        rebuild_mesh(
                            &context,
                            field,
                            min,
                            max,
                            state.exaggeration,
                            &mut terrain_mesh,
                        );
                    }
                    state.status = format!("Highlight updated to {min:.0}–{max:.0} m.");
                }
                Err(err) => state.status = err,
            }
        }

        frame_input
            .screen()
            .clear(ClearState::color_and_depth(0.53, 0.74, 0.90, 1.0, 1.0))
            .render(
                &camera,
                terrain_mesh.iter(),
                &[&ambient as &dyn Light, &sun],
            );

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
    let window = builder
        .build(&event_loop)
        .map_err(|err| err.to_string())?;
    window.focus_window();
    Window::from_winit_window(window, event_loop, SurfaceSettings::default(), false)
        .map_err(|err| err.to_string())
}

fn window_icon() -> Option<winit::window::Icon> {
    let image = image::load_from_memory(include_bytes!("../assets/icon.png"))
        .ok()?
        .into_rgba8();
    // A small icon keeps the title-bar image sharp. The 512 px file is for the package.
    let image = image::imageops::resize(&image, 64, 64, image::imageops::FilterType::Triangle);
    let (width, height) = image.dimensions();
    winit::window::Icon::from_rgba(image.into_raw(), width, height).ok()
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

fn rebuild_mesh(
    context: &Context,
    field: &HeightField,
    min_elev: f32,
    max_elev: f32,
    exaggeration: f32,
    terrain_mesh: &mut Option<Gm<Mesh, PhysicalMaterial>>,
) {
    let cpu = build_mesh(field, min_elev, max_elev, exaggeration);
    let mut material = PhysicalMaterial::default();
    material.roughness = 0.92;
    material.metallic = 0.0;
    *terrain_mesh = Some(Gm::new(Mesh::new(context, &cpu), material));
}

fn look_at_place(
    camera: &mut Camera,
    control: &mut OrbitControl,
    field: &HeightField,
    lat: f64,
    lon: f64,
    exaggeration: f32,
) {
    let (x, z) = local_xz(field.origin_lat, field.origin_lon, lat, lon);
    let elev = field.elevation_at_local(x, z).unwrap_or(1500.0) * exaggeration;
    let target = vec3(x, elev, z);
    let span = (field.meters_x * field.width as f32)
        .max(field.meters_z * field.height as f32)
        .max(8000.0);
    let (position, _) = fly_to_view(target, span);
    camera.set_view(position, target, vec3(0.0, 1.0, 0.0));
    control.target = target;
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
    fn denver_fly_to_stays_above_the_plain_and_looks_from_the_southeast() {
        let target = vec3(-3700.0, 2550.0, -3600.0);
        let (position, back) = fly_to_view(target, 150_635.0);
        assert!(back > 40_000.0, "city view should stand back far enough to see nearby ranges");
        assert!(position.y > target.y + 8_000.0, "camera must stay well above Denver's plain");
        assert!(position.x > target.x, "camera should sit east of Denver so the Front Range stays in view");
        assert!(position.z > target.z, "camera should sit south of the target");
    }

    #[test]
    fn region_fly_to_does_not_clamp_inside_a_large_heightfield() {
        let target = vec3(0.0, 1200.0, 0.0);
        let (position, back) = fly_to_view(target, 2_170_910.0);
        assert!(back >= 200_000.0);
        assert!(position.y > 50_000.0);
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

fn handle_pan(camera: &mut Camera, control: &mut OrbitControl, events: &[Event]) {
    for event in events {
        if let Event::MouseMotion {
            button: Some(MouseButton::Right),
            delta,
            ..
        } = event
        {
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
        candidates.push((
            label.name.clone(),
            label.kind.clone(),
            label.lat,
            label.lon,
        ));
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
