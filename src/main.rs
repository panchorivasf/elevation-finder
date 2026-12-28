#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod geo;
mod places;
mod terrain;

use geo::{meters_per_degree, search_places, SearchHit};
use places::LABELS;
use std::sync::mpsc::{self, Receiver};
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
}

fn main() {
    let window = Window::new(WindowSettings {
        title: "Elevation Finder".to_string(),
        max_size: Some((1440, 900)),
        ..Default::default()
    })
    .expect("open window");
    let context = window.gl();

    let mut camera = Camera::new_perspective(
        window.viewport(),
        vec3(0.0, 52000.0, 64000.0),
        vec3(0.0, 2500.0, 0.0),
        vec3(0.0, 1.0, 0.0),
        degrees(45.0),
        10.0,
        800000.0,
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
    };

    let (tx, rx) = mpsc::channel();
    start_load(&mut state, &tx);
    let mut terrain_mesh: Option<Gm<Mesh, PhysicalMaterial>> = None;
    let mut pending: Option<Receiver<Result<HeightField, String>>> = Some(rx);

    window.render_loop(move |mut frame_input| {
        if let Some(receiver) = pending.as_ref() {
            if let Ok(result) = receiver.try_recv() {
                state.loading = false;
                pending = None;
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
                        let (low, high) = elevation_span(&field);
                        state.status = format!(
                            "Terrain ready around {:.2}, {:.2}. Elevation {:.0}–{:.0} m. Highlighting {:.0}–{:.0} m.",
                            field.origin_lat, field.origin_lon, low, high, state.min_elev, state.max_elev
                        );
                        look_at_place(
                            &mut camera,
                            &mut control,
                            &field,
                            state.lat,
                            state.lon,
                            state.exaggeration,
                        );
                        state.field = Some(field);
                    }
                    Err(err) => state.status = err,
                }
            }
        }

        let mut fly_to: Option<SearchHit> = None;
        let mut apply_range = false;
        let mut start_search = false;

        camera.set_viewport(frame_input.viewport);
        handle_pan(&mut camera, &mut control, &frame_input.events);
        control.handle_events(&mut camera, &mut frame_input.events);

        let labels = state.field.as_ref().map(|field| {
            visible_labels(field, &camera, frame_input.viewport, frame_input.device_pixel_ratio)
        }).unwrap_or_default();

        gui.update(
            &mut frame_input.events,
            frame_input.accumulated_time,
            frame_input.viewport,
            frame_input.device_pixel_ratio,
            |gui_context| {
                use three_d::egui::*;
                SidePanel::left("controls")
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
                        for hit in &state.results {
                            if ui.button(format!("{}\n{}", hit.name, hit.label)).clicked() {
                                fly_to = Some(hit.clone());
                            }
                        }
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
                        ui.label(&state.status);
                        ui.label("Drag to orbit, right-drag to pan, scroll to zoom.");
                        ui.label("Map data: Mapterhorn elevation, Nominatim search.");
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
                    painter.rect_filled(rect, 3.0, Color32::from_black_alpha(170));
                    painter.galley(rect.min + vec2(6.0, 3.0), galley, color);
                }
            },
        );

        if start_search {
            match search_places(&state.query) {
                Ok(hits) if hits.is_empty() => {
                    state.results.clear();
                    state.status = "No matching place found.".to_string();
                }
                Ok(hits) => {
                    state.status = format!("{} place(s) found.", hits.len());
                    fly_to = hits.first().cloned();
                    state.results = hits;
                }
                Err(err) => state.status = err,
            }
        }

        if let Some(hit) = fly_to {
            state.lat = hit.lat;
            state.lon = hit.lon;
            state.zoom_hint = hit.zoom_hint;
            state.results.clear();
            state.status = format!("Flying to {}", hit.label);
            let (tx, rx) = mpsc::channel();
            start_load(&mut state, &tx);
            pending = Some(rx);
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

fn start_load(state: &mut AppState, tx: &mpsc::Sender<Result<HeightField, String>>) {
    state.loading = true;
    let lat = state.lat;
    let lon = state.lon;
    let zoom = state.zoom_hint;
    let tx = tx.clone();
    thread::spawn(move || {
        let _ = tx.send(load_heightfield(lat, lon, zoom));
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
    let (m_lat, m_lon) = meters_per_degree(field.origin_lat);
    let x = ((lon - field.origin_lon) * m_lon) as f32;
    let z = ((lat - field.origin_lat) * m_lat) as f32;
    let elev = field.elevation_at_local(x, z).unwrap_or(1500.0) * exaggeration;
    let target = vec3(x, elev, z);
    let span = (field.meters_x * field.width as f32)
        .max(field.meters_z * field.height as f32)
        .max(8000.0);
    let back = (span * 0.38).clamp(9000.0, 140000.0);
    let height = back * 0.72;
    let position = target + vec3(0.0, height, back);
    camera.set_view(position, target, vec3(0.0, 1.0, 0.0));
    control.target = target;
}

fn elevation_span(field: &HeightField) -> (f32, f32) {
    let mut low = f32::INFINITY;
    let mut high = f32::NEG_INFINITY;
    for elev in &field.elevations {
        low = low.min(*elev);
        high = high.max(*elev);
    }
    (low, high)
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
    camera: &Camera,
    viewport: Viewport,
    dpr: f32,
) -> Vec<(String, &'static str, three_d::egui::Pos2)> {
    let (m_lat, m_lon) = meters_per_degree(field.origin_lat);
    let mut labels = Vec::new();
    for place in LABELS {
        let x = ((place.lon - field.origin_lon) * m_lon) as f32;
        let z = ((place.lat - field.origin_lat) * m_lat) as f32;
        let half_w = field.meters_x * field.width as f32 * 0.5;
        let half_h = field.meters_z * field.height as f32 * 0.5;
        if x.abs() > half_w || z.abs() > half_h {
            continue;
        }
        let elev = field.elevation_at_local(x, z).unwrap_or(0.0) * 1.6 + 80.0;
        let pixel = camera.pixel_at_position(vec3(x, elev, z));
        let sx = pixel.x / dpr;
        let sy = (viewport.height as f32 - pixel.y) / dpr;
        if sx > 310.0
            && sx < viewport.width as f32 / dpr - 20.0
            && sy > 10.0
            && sy < viewport.height as f32 / dpr - 10.0
        {
            labels.push((place.name.to_string(), place.kind, three_d::egui::pos2(sx, sy)));
        }
    }
    labels
}
