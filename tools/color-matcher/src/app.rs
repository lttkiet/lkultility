use crate::calibrator::{CalibrationPhase, Calibrator};
use crate::fiducial::{marker_grid, DetectedMarkerBox, DetectedMonitorSample};
use crate::monitor::MonitorManager;
use crate::server::{PhoneMonitorInfo, PhoneStatus, ServerHandle};
use eframe::egui;
use qrcode::QrCode;
use std::sync::{Arc, Mutex};

pub struct ColorMatcherApp {
    manager: MonitorManager,
    calibrator: Calibrator,
    server: ServerHandle,

    show_patterns: bool,
    reference_monitor: usize,

    qr_texture: Option<egui::TextureHandle>,
    preview_texture: Option<egui::TextureHandle>,
    latest_samples: Vec<DetectedMonitorSample>,
    latest_markers: Vec<DetectedMarkerBox>,
    was_showing_patterns: bool,
}

impl ColorMatcherApp {
    pub fn new(cc: &eframe::CreationContext<'_>, server: ServerHandle) -> Self {
        let manager = MonitorManager::discover();
        let qr_texture = build_qr_texture(&cc.egui_ctx, &server.url);

        Self {
            manager,
            calibrator: Calibrator::new(),
            server,
            show_patterns: false,
            reference_monitor: 0,
            qr_texture,
            preview_texture: None,
            latest_samples: Vec::new(),
            latest_markers: Vec::new(),
            was_showing_patterns: false,
        }
    }

    fn poll_server_frames(&mut self, ctx: &egui::Context) {
        let mut got_frame = false;
        if self.server.frame_rx.has_changed().unwrap_or(false) {
            let maybe_frame = self.server.frame_rx.borrow_and_update().clone();
            if let Some(frame) = maybe_frame {
                got_frame = true;
                self.latest_samples = frame.detection.monitors.clone();
                self.latest_markers = frame.detection.markers.clone();

                let rgb = frame.image.to_rgb8();
                let (w, h) = rgb.dimensions();
                let color_img = egui::ColorImage::from_rgb([w as usize, h as usize], rgb.as_raw());
                self.preview_texture = Some(ctx.load_texture(
                    "phone_preview",
                    color_img,
                    egui::TextureOptions::LINEAR,
                ));

                self.calibrator
                    .update(&self.latest_samples, &mut self.manager);

                let phase_str = match &self.calibrator.phase {
                    CalibrationPhase::Idle => "Idle",
                    CalibrationPhase::WhitePointDdc { .. } => "Phase 1/4: RGB Gain",
                    CalibrationPhase::ContrastDdc { .. } => "Phase 2/4: Contrast",
                    CalibrationPhase::GrayscaleRamp { .. } => "Phase 3/4: Grayscale",
                    CalibrationPhase::Verify => "Phase 4/4: Verifying",
                    CalibrationPhase::Done => "Done",
                    CalibrationPhase::Error(_) => "Error",
                };
                let phone_monitors: Vec<PhoneMonitorInfo> = self
                    .manager
                    .monitors
                    .iter()
                    .map(|m| {
                        let sample = self.latest_samples.iter().find(|s| s.monitor_id == m.index);
                        let ddc_rgb = match (m.red_gain, m.green_gain, m.blue_gain) {
                            (Some(r), Some(g), Some(b)) => Some([r, g, b]),
                            _ => None,
                        };
                        PhoneMonitorInfo {
                            id: m.index,
                            name: m.friendly_name.clone(),
                            is_ref: m.index == self.reference_monitor,
                            detected: sample.is_some(),
                            rgb: sample.map(|s| [
                                s.mean_rgb[0].round() as u8,
                                s.mean_rgb[1].round() as u8,
                                s.mean_rgb[2].round() as u8,
                            ]),
                            sample_box: sample.map(|s| [
                                s.sample_box_norm.0,
                                s.sample_box_norm.1,
                                s.sample_box_norm.2,
                                s.sample_box_norm.3,
                            ]),
                            ddc_rgb,
                            ddc_con: m.contrast,
                        }
                    })
                    .collect();

                let marker_boxes: Vec<[f32; 4]> = self
                    .latest_markers
                    .iter()
                    .map(|m| [m.box_norm.0, m.box_norm.1, m.box_norm.2, m.box_norm.3])
                    .collect();

                let _ = self.server.status_tx.send(PhoneStatus {
                    phase: phase_str.to_string(),
                    detected_count: self.latest_samples.len(),
                    total_count: self.manager.monitors.len(),
                    message: self.calibrator.status_message.clone(),
                    monitors: phone_monitors,
                    marker_boxes,
                });
            }
        }

        if got_frame || *self.server.connected_rx.borrow() {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }

    fn render_pattern_viewports(&mut self, ctx: &egui::Context) {
        if !self.show_patterns {
            return;
        }

        let patch = self.calibrator.patch_color;
        let status_text = self.calibrator.status_message.clone();
        let detected_mon_count = self.latest_samples.len();
        let total_mon_count = self.manager.monitors.len();
        let close_requested = Arc::new(Mutex::new(false));

        for mon in &self.manager.monitors {
            let mon_idx = mon.index;
            let mon_name = mon.friendly_name.clone();
            let vp_id = egui::ViewportId::from_hash_of(format!("pattern_mon_{}", mon_idx));
            let close_flag = Arc::clone(&close_requested);
            let hud_text = format!(
                "Mon #{} ({})  |  Detected: {}/{}  |  {}  |  ESC to hide",
                mon_idx, mon_name, detected_mon_count, total_mon_count, status_text
            );

            // Pattern windows stay at Normal window level so the main dashboard UI remains on top
            let builder = egui::ViewportBuilder::default()
                .with_title(format!("Color Matcher Pattern #{}", mon_idx))
                .with_position([mon.x as f32, mon.y as f32])
                .with_inner_size([mon.width.max(640) as f32, mon.height.max(480) as f32])
                .with_decorations(false);

            ctx.show_viewport_immediate(vp_id, builder, move |vp_ctx, _class| {
                if vp_ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                    *close_flag.lock().unwrap() = true;
                }

                let bg = egui::Color32::from_rgb(patch[0], patch[1], patch[2]);
                let frame = egui::Frame::NONE.fill(bg);

                egui::CentralPanel::default().frame(frame).show(vp_ctx, |ui| {
                    let rect = ui.max_rect();
                    let painter = ui.painter();

                    // Draw 4 corner fiducial markers
                    let marker_size = (rect.width().min(rect.height()) * 0.14).clamp(80.0, 180.0);
                    let margin = marker_size * 0.28;
                    let grid = marker_grid(mon_idx);

                    let corners = [
                        egui::pos2(rect.left() + margin, rect.top() + margin),
                        egui::pos2(rect.right() - margin - marker_size, rect.top() + margin),
                        egui::pos2(
                            rect.right() - margin - marker_size,
                            rect.bottom() - margin - marker_size,
                        ),
                        egui::pos2(rect.left() + margin, rect.bottom() - margin - marker_size),
                    ];

                    for top_left in corners {
                        draw_fiducial_marker(painter, top_left, marker_size, &grid);
                    }

                    // High-contrast status pill at top-center (away from center patch & corners)
                    let pill_w = (rect.width() * 0.52).clamp(320.0, 760.0);
                    let pill_rect = egui::Rect::from_center_size(
                        egui::pos2(rect.center().x, rect.top() + 26.0),
                        egui::vec2(pill_w, 28.0),
                    );
                    painter.rect_filled(
                        pill_rect,
                        6.0,
                        egui::Color32::from_rgba_unmultiplied(15, 17, 21, 210),
                    );
                    painter.text(
                        pill_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        &hud_text,
                        egui::FontId::proportional(13.0),
                        egui::Color32::WHITE,
                    );
                });
            });
        }

        if *close_requested.lock().unwrap() {
            self.show_patterns = false;
            if !matches!(self.calibrator.phase, CalibrationPhase::Idle | CalibrationPhase::Done) {
                self.calibrator.stop();
            }
        }
    }
}

impl eframe::App for ColorMatcherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_server_frames(ctx);
        self.render_pattern_viewports(ctx);

        let is_running = !matches!(
            self.calibrator.phase,
            CalibrationPhase::Idle | CalibrationPhase::Done | CalibrationPhase::Error(_)
        );

        // Auto-hide patterns when calibration finishes so the full dashboard returns
        if matches!(self.calibrator.phase, CalibrationPhase::Done) && self.show_patterns {
            self.show_patterns = false;
        }

        // When patterns are shown, dock the dashboard as a compact bar at the bottom of Monitor #0
        // so it NEVER covers Monitor #0's center sample patch!
        if self.show_patterns != self.was_showing_patterns {
            self.was_showing_patterns = self.show_patterns;
            if self.show_patterns {
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                    egui::WindowLevel::AlwaysOnTop,
                ));
                if let Some(m0) = self.manager.monitors.first() {
                    let bar_w = 560.0f32.min(m0.width as f32 * 0.6);
                    let bar_h = 88.0f32;
                    let x = m0.x as f32 + (m0.width as f32 - bar_w) * 0.5;
                    let y = m0.y as f32 + m0.height as f32 - bar_h - 14.0;
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(bar_w, bar_h)));
                }
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                    egui::WindowLevel::Normal,
                ));
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(960.0, 620.0)));
                if let Some(m0) = self.manager.monitors.first() {
                    let x = m0.x as f32 + (m0.width as f32 - 960.0).max(0.0) * 0.5;
                    let y = m0.y as f32 + (m0.height as f32 - 620.0).max(0.0) * 0.5;
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
                }
            }
        }

        if self.show_patterns {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "Detected: {}/{} monitors",
                            self.latest_samples.len(),
                            self.manager.monitors.len()
                        ))
                        .strong(),
                    );
                    ui.separator();
                    if is_running {
                        if ui.button("Stop Calibration").clicked() {
                            self.calibrator.stop();
                        }
                    } else {
                        let can_start = self.manager.monitors.len() >= 2;
                        if ui
                            .add_enabled(can_start, egui::Button::new("Start Auto-Calibration"))
                            .clicked()
                        {
                            self.calibrator.start(self.reference_monitor, &mut self.manager);
                        }
                    }
                    if ui.button("Hide Patterns").clicked() {
                        self.show_patterns = false;
                        if is_running {
                            self.calibrator.stop();
                        }
                    }
                });
                ui.add_space(4.0);
                ui.label(&self.calibrator.status_message);
            });
            return;
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Color Matcher — Multi-Monitor Calibration");
            ui.add_space(6.0);

            ui.columns(2, |cols| {
                // Left Column: Connection & Monitors
                cols[0].group(|ui| {
                    ui.label(egui::RichText::new("1. Connect Phone Camera").strong());
                    let connected = *self.server.connected_rx.borrow();
                    if connected {
                        ui.colored_label(
                            egui::Color32::LIGHT_GREEN,
                            "● Phone connected and streaming",
                        );
                    } else {
                        ui.colored_label(egui::Color32::YELLOW, "○ Waiting for phone...");
                    }

                    ui.horizontal(|ui| {
                        if let Some(tex) = &self.qr_texture {
                            ui.image((tex.id(), egui::vec2(128.0, 128.0)));
                        }
                        ui.vertical(|ui| {
                            ui.label("Scan QR or open on your phone:");
                            ui.monospace(&self.server.url);
                            ui.add_space(4.0);
                            ui.small("Accept the self-signed HTTPS certificate prompt on your phone to allow camera access.");
                        });
                    });
                });

                cols[0].add_space(8.0);

                cols[0].group(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("2. Monitors & Reference").strong());
                        if ui.button("Refresh").clicked() && !is_running {
                            self.manager = MonitorManager::discover();
                        }
                    });

                    for mon in &self.manager.monitors {
                        ui.horizontal(|ui| {
                            ui.radio_value(
                                &mut self.reference_monitor,
                                mon.index,
                                format!("Ref #{}", mon.index),
                            );
                            let ddc_tag = if mon.ddc_supported {
                                format!(
                                    "DDC (Bri: {})",
                                    mon.brightness.map(|b| b.to_string()).unwrap_or_else(|| "?".into())
                                )
                            } else {
                                "LUT-only".to_string()
                            };
                            ui.label(format!(
                                "{} ({}x{}) [{}]",
                                mon.friendly_name, mon.width, mon.height, ddc_tag
                            ));
                        });
                    }
                });

                cols[0].add_space(8.0);

                cols[0].group(|ui| {
                    ui.label(egui::RichText::new("3. Calibrate").strong());
                    ui.horizontal(|ui| {
                        let pat_label = if self.show_patterns {
                            "Hide Test Patterns"
                        } else {
                            "Show Test Patterns"
                        };
                        if ui.button(pat_label).clicked() {
                            self.show_patterns = !self.show_patterns;
                        }

                        if is_running {
                            if ui.button("Stop Calibration").clicked() {
                                self.calibrator.stop();
                            }
                        } else {
                            let can_start = self.manager.monitors.len() >= 2;
                            if ui
                                .add_enabled(can_start, egui::Button::new("Start Auto-Calibration"))
                                .clicked()
                            {
                                self.show_patterns = true;
                                self.calibrator.start(self.reference_monitor, &mut self.manager);
                            }
                        }

                        if ui.button("Reset LUTs & DDC").clicked() && !is_running {
                            self.manager.reset_all_luts();
                            self.manager.restore_initial_ddc();
                        }
                    });

                    ui.add_space(4.0);
                    ui.label(&self.calibrator.status_message);

                    if !self.calibrator.results.is_empty() {
                        ui.separator();
                        for res in &self.calibrator.results {
                            let path_str = res
                                .icc_path
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "Applied live LUT only".to_string());
                            ui.small(format!(
                                "Monitor #{}: ΔRGB={:.1} → {}",
                                res.monitor_index, res.final_delta_rgb, path_str
                            ));
                        }
                    }
                });

                // Right Column: Live Camera Preview + Detected Regions
                cols[1].group(|ui| {
                    ui.label(egui::RichText::new("Live Phone Camera Preview").strong());
                    if let Some(tex) = &self.preview_texture {
                        let avail = ui.available_size();
                        let tex_size = tex.size_vec2();
                        let scale = (avail.x / tex_size.x).min((avail.y - 60.0).max(180.0) / tex_size.y);
                        let disp_size = tex_size * scale;

                        let (rect, _) = ui.allocate_exact_size(disp_size, egui::Sense::hover());
                        ui.painter().image(
                            tex.id(),
                            rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            egui::Color32::WHITE,
                        );

                        // Overlay individual detected corner markers (yellow) with their decoded monitor ID
                        for m in &self.latest_markers {
                            let b = m.box_norm;
                            let m_rect = egui::Rect::from_min_max(
                                egui::pos2(
                                    rect.left() + b.0 * rect.width(),
                                    rect.top() + b.1 * rect.height(),
                                ),
                                egui::pos2(
                                    rect.left() + b.2 * rect.width(),
                                    rect.top() + b.3 * rect.height(),
                                ),
                            );
                            ui.painter().rect_stroke(
                                m_rect,
                                1.0,
                                egui::Stroke::new(1.5, egui::Color32::YELLOW),
                                egui::StrokeKind::Outside,
                            );
                            ui.painter().text(
                                m_rect.left_top() - egui::vec2(0.0, 2.0),
                                egui::Align2::LEFT_BOTTOM,
                                format!("M{}", m.monitor_id),
                                egui::FontId::proportional(11.0),
                                egui::Color32::YELLOW,
                            );
                        }

                        // Overlay detected monitor sample boxes
                        for s in &self.latest_samples {
                            let b = s.sample_box_norm;
                            let box_rect = egui::Rect::from_min_max(
                                egui::pos2(
                                    rect.left() + b.0 * rect.width(),
                                    rect.top() + b.1 * rect.height(),
                                ),
                                egui::pos2(
                                    rect.left() + b.2 * rect.width(),
                                    rect.top() + b.3 * rect.height(),
                                ),
                            );
                            let color = if s.monitor_id == self.reference_monitor {
                                egui::Color32::CYAN
                            } else {
                                egui::Color32::LIGHT_GREEN
                            };
                            ui.painter().rect_stroke(
                                box_rect,
                                2.0,
                                egui::Stroke::new(2.0, color),
                                egui::StrokeKind::Outside,
                            );
                            ui.painter().text(
                                box_rect.left_top() - egui::vec2(0.0, 14.0),
                                egui::Align2::LEFT_BOTTOM,
                                format!(
                                    "Mon #{} ({:.0},{:.0},{:.0})",
                                    s.monitor_id, s.mean_rgb[0], s.mean_rgb[1], s.mean_rgb[2]
                                ),
                                egui::FontId::proportional(12.0),
                                color,
                            );
                        }
                    } else {
                        ui.centered_and_justified(|ui| {
                            ui.label("No frames received yet.\nConnect your phone and tap Start Streaming.");
                        });
                    }
                });
            });
        });
    }
}

fn draw_fiducial_marker(
    painter: &egui::Painter,
    top_left: egui::Pos2,
    size: f32,
    grid: &[[bool; 6]; 6],
) {
    // White quiet zone around marker
    let pad = size * 0.14;
    let outer = egui::Rect::from_min_size(
        top_left - egui::vec2(pad, pad),
        egui::vec2(size + 2.0 * pad, size + 2.0 * pad),
    );
    painter.rect_filled(outer, 0.0, egui::Color32::WHITE);

    let cell = size / 6.0;
    for (r, row) in grid.iter().enumerate() {
        for (c, &is_white) in row.iter().enumerate() {
            let color = if is_white {
                egui::Color32::WHITE
            } else {
                egui::Color32::BLACK
            };
            let cell_rect = egui::Rect::from_min_size(
                egui::pos2(top_left.x + c as f32 * cell, top_left.y + r as f32 * cell),
                egui::vec2(cell + 0.5, cell + 0.5),
            );
            painter.rect_filled(cell_rect, 0.0, color);
        }
    }
}

fn build_qr_texture(ctx: &egui::Context, url: &str) -> Option<egui::TextureHandle> {
    let code = QrCode::new(url.as_bytes()).ok()?;
    let img = code.render::<image::Luma<u8>>().min_dimensions(160, 160).build();
    let (w, h) = img.dimensions();
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for p in img.pixels() {
        let v = p[0];
        pixels.extend_from_slice(&[v, v, v, 255]);
    }
    let color_img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &pixels);
    Some(ctx.load_texture("qr_code", color_img, egui::TextureOptions::NEAREST))
}
