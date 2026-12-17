use crate::controllers::crop::CropController;
use crate::controllers::snip::TimelineDragTarget;
use crate::media_values::format_clip_time;
use crate::model::AppModel;
use crate::views::crop::{
    prompt_export_jpeg_path, show_crop_controls, show_crop_overlay, show_multi_file_trim_warning,
};
use eframe::egui::{self, Color32, RichText};

const TIMELINE_HEIGHT: f32 = 76.0;
const HANDLE_WIDTH: f32 = 12.0;

pub fn show(ui: &mut egui::Ui, model: &AppModel, controller: &mut CropController, source_name: &str) {
    ui.horizontal(|ui| {
        ui.heading("Crop — Snip Mode");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Exit Snip Mode").clicked() {
                controller.snip.exit();
            }
        });
    });

    if let Some(metadata) = controller.snip.metadata {
        ui.label(
            RichText::new(format!(
                "Editing: {source_name} ({} × {}, {})",
                metadata.source_width,
                metadata.source_height,
                format_clip_time(metadata.duration)
            ))
            .weak(),
        );
    } else {
        ui.label(RichText::new(format!("Editing: {source_name}")).weak());
    }

    let batch_count = model.selected_batch_file_count();
    if batch_count > 1 {
        show_multi_file_trim_warning(ui, batch_count);
    }

    controller.snip.ensure_loaded();
    if let Some(error) = &controller.snip.load_error {
        ui.colored_label(Color32::LIGHT_RED, error);
        if ui.button("Retry timeline").clicked() {
            controller.snip.retry();
        }
        return;
    }
    let Some(metadata) = controller.snip.metadata else {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Loading timeline…");
        });
        return;
    };

    handle_keyboard_shortcuts(ui, controller);

    ui.add_space(6.0);
    if let Some((texture, dims)) = controller.snip.preview_texture(ui.ctx()) {
        let image_size = fitted_preview_size(
            dims,
            ui.available_width().clamp(200.0, 760.0),
            360.0,
        );
        show_crop_overlay(
            ui,
            controller,
            texture,
            image_size,
            metadata.source_width,
            metadata.source_height,
        );
    } else {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Decoding preview frame…");
        });
    }

    ui.add_space(8.0);
    show_transport_bar(ui, model, controller, source_name, metadata);
    if let Some(error) = controller.snip.playback_error() {
        ui.colored_label(Color32::LIGHT_RED, error);
    }
    if let Some(message) = controller.export_message() {
        match message {
            Ok(message) => {
                ui.label(message);
            }
            Err(error) => {
                ui.colored_label(Color32::LIGHT_RED, error);
            }
        }
    }

    ui.add_space(6.0);
    show_timeline(ui, controller, metadata.duration);

    let kept_duration = (controller.snip.trim_end - controller.snip.trim_start).max(0.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(format!(
            "Playhead: {} / {}",
            format_clip_time(controller.snip.playhead),
            format_clip_time(metadata.duration)
        ));
        ui.separator();
        ui.label(format!(
            "Trim: {} – {} (Kept: {})",
            format_clip_time(controller.snip.trim_start),
            format_clip_time(controller.snip.trim_end),
            format_clip_time(kept_duration)
        ));
    });

    ui.add_space(8.0);
    show_crop_controls(
        ui,
        controller,
        metadata.source_width,
        metadata.source_height,
    );
}

fn handle_keyboard_shortcuts(ui: &mut egui::Ui, controller: &mut CropController) {
    if ui.ctx().egui_wants_keyboard_input() {
        return;
    }
    let (space, left, right) = ui.input(|input| {
        (
            input.key_pressed(egui::Key::Space),
            input.key_pressed(egui::Key::ArrowLeft),
            input.key_pressed(egui::Key::ArrowRight),
        )
    });
    if space {
        controller.snip.toggle_playback();
    } else if left {
        controller.snip.step_frames(-1);
    } else if right {
        controller.snip.step_frames(1);
    }
}

fn show_transport_bar(
    ui: &mut egui::Ui,
    model: &AppModel,
    controller: &mut CropController,
    source_name: &str,
    metadata: crate::controllers::snip::SnipMetadata,
) {
    ui.horizontal_wrapped(|ui| {
        let play_label = if controller.snip.is_playing() {
            "Pause"
        } else {
            "Play"
        };
        if ui.button(play_label).clicked() {
            controller.snip.toggle_playback();
        }
        if ui.button("-1s").clicked() {
            controller.snip.step_seconds(-1.0);
        }
        if ui.button("-1f").clicked() {
            controller.snip.step_frames(-1);
        }
        if ui.button("+1f").clicked() {
            controller.snip.step_frames(1);
        }
        if ui.button("+1s").clicked() {
            controller.snip.step_seconds(1.0);
        }
        ui.separator();
        if ui.button("Set Start").clicked() {
            controller.snip.set_start_to_playhead();
        }
        if ui.button("Set End").clicked() {
            controller.snip.set_end_to_playhead();
        }
        if ui
            .add_enabled(
                controller.snip.has_active_trim(),
                egui::Button::new("Reset Trim"),
            )
            .clicked()
        {
            controller.snip.reset_trim();
        }
        ui.separator();
        let export_label = if controller.selection.is_some() {
            "Export cropped frame as JPEG…"
        } else {
            "Export this frame as JPEG…"
        };
        if ui
            .add_enabled(!controller.is_exporting(), egui::Button::new(export_label))
            .clicked()
        {
            let stem = std::path::Path::new(source_name)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("frame");
            let filename = format!("{stem}_snip_{}ms.jpg", (controller.snip.playhead * 1_000.0).round() as u64);
            if let Some(path) = prompt_export_jpeg_path(model, &filename) {
                controller.start_export_at(
                    controller.snip.playhead,
                    (metadata.source_width, metadata.source_height),
                    path,
                );
            }
        }
    });
}

fn show_timeline(ui: &mut egui::Ui, controller: &mut CropController, duration: f64) {
    let available_width = ui.available_width().max(200.0);
    let (outer_rect, response) =
        ui.allocate_exact_size(egui::vec2(available_width, TIMELINE_HEIGHT), egui::Sense::click_and_drag());
    let strip_rect = outer_rect.shrink2(egui::vec2(HANDLE_WIDTH, 6.0));

    let painter = ui.painter_at(outer_rect);
    painter.rect_filled(outer_rect, 6.0, Color32::from_gray(24));

    let thumbnail_ids = controller.snip.thumbnail_textures(ui.ctx());
    if !thumbnail_ids.is_empty() && strip_rect.width() > 2.0 {
        let cell_width = strip_rect.width() / thumbnail_ids.len() as f32;
        for (index, texture_id) in thumbnail_ids.iter().enumerate() {
            let left = strip_rect.left() + index as f32 * cell_width;
            let cell_rect = egui::Rect::from_min_max(
                egui::pos2(left, strip_rect.top()),
                egui::pos2(left + cell_width, strip_rect.bottom()),
            );
            painter.image(
                *texture_id,
                cell_rect,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
    } else {
        painter.text(
            strip_rect.center(),
            egui::Align2::CENTER_CENTER,
            "Building filmstrip…",
            egui::FontId::default(),
            Color32::from_gray(170),
        );
    }

    let start_x = time_to_x(controller.snip.trim_start, duration, strip_rect);
    let end_x = time_to_x(controller.snip.trim_end, duration, strip_rect);
    let playhead_x = time_to_x(controller.snip.playhead, duration, strip_rect);

    if start_x > strip_rect.left() {
        painter.rect_filled(
            egui::Rect::from_min_max(
                strip_rect.min,
                egui::pos2(start_x, strip_rect.bottom()),
            ),
            0.0,
            Color32::from_black_alpha(175),
        );
    }
    if end_x < strip_rect.right() {
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(end_x, strip_rect.top()),
                strip_rect.max,
            ),
            0.0,
            Color32::from_black_alpha(175),
        );
    }

    let trim_color = Color32::from_rgb(245, 200, 50);
    let active_rect = egui::Rect::from_min_max(
        egui::pos2(start_x, strip_rect.top()),
        egui::pos2(end_x, strip_rect.bottom()),
    );
    painter.line_segment(
        [active_rect.left_top(), active_rect.right_top()],
        egui::Stroke::new(3.0, trim_color),
    );
    painter.line_segment(
        [active_rect.left_bottom(), active_rect.right_bottom()],
        egui::Stroke::new(3.0, trim_color),
    );

    paint_trim_handle(
        &painter,
        egui::Rect::from_min_max(
            egui::pos2(start_x - HANDLE_WIDTH, strip_rect.top() - 2.0),
            egui::pos2(start_x, strip_rect.bottom() + 2.0),
        ),
        trim_color,
    );
    paint_trim_handle(
        &painter,
        egui::Rect::from_min_max(
            egui::pos2(end_x, strip_rect.top() - 2.0),
            egui::pos2(end_x + HANDLE_WIDTH, strip_rect.bottom() + 2.0),
        ),
        trim_color,
    );

    // Playhead vertical line + top cap.
    painter.line_segment(
        [
            egui::pos2(playhead_x, outer_rect.top() + 2.0),
            egui::pos2(playhead_x, outer_rect.bottom() - 2.0),
        ],
        egui::Stroke::new(2.0, Color32::WHITE),
    );
    painter.rect_filled(
        egui::Rect::from_center_size(
            egui::pos2(playhead_x, outer_rect.top() + 4.0),
            egui::vec2(8.0, 6.0),
        ),
        2.0,
        Color32::WHITE,
    );

    let hover_handle = response.hover_pos().is_some_and(|pointer| {
        matches!(
            hit_test_timeline(pointer.x, start_x, end_x),
            TimelineDragTarget::TrimStart | TimelineDragTarget::TrimEnd
        )
    });
    let cursor = if matches!(
        controller.snip.drag_target,
        Some(TimelineDragTarget::TrimStart | TimelineDragTarget::TrimEnd)
    ) || hover_handle
    {
        egui::CursorIcon::ResizeHorizontal
    } else {
        egui::CursorIcon::PointingHand
    };
    let response = response.on_hover_cursor(cursor);

    if response.drag_started() {
        let target = response
            .interact_pointer_pos()
            .map(|pointer| hit_test_timeline(pointer.x, start_x, end_x))
            .unwrap_or(TimelineDragTarget::Playhead);
        controller.snip.drag_target = Some(target);
        controller.snip.pause();
    }
    if response.dragged()
        && let Some(pointer) = response.interact_pointer_pos()
        && let Some(target) = controller.snip.drag_target
    {
        let time = x_to_time(pointer.x, duration, strip_rect);
        match target {
            TimelineDragTarget::TrimStart => controller.snip.set_trim_start(time, false),
            TimelineDragTarget::TrimEnd => controller.snip.set_trim_end(time, false),
            TimelineDragTarget::Playhead => controller.snip.seek(time, false),
        }
    }
    if response.drag_stopped() {
        controller.snip.drag_target = None;
        controller.snip.seek(controller.snip.playhead, true);
    } else if response.clicked()
        && let Some(pointer) = response.interact_pointer_pos()
    {
        let time = x_to_time(pointer.x, duration, strip_rect);
        controller.snip.seek(time, true);
    }
}

fn paint_trim_handle(painter: &egui::Painter, rect: egui::Rect, color: Color32) {
    painter.rect_filled(rect, 3.0, color);
    let grip_x = rect.center().x;
    painter.line_segment(
        [
            egui::pos2(grip_x, rect.top() + 14.0),
            egui::pos2(grip_x, rect.bottom() - 14.0),
        ],
        egui::Stroke::new(2.0, Color32::from_gray(40)),
    );
}

fn fitted_preview_size(dims: [usize; 2], max_width: f32, max_height: f32) -> egui::Vec2 {
    let w = (dims[0].max(2)) as f32;
    let h = (dims[1].max(2)) as f32;
    let scale = (max_width / w).min(max_height / h).min(1.0);
    egui::vec2((w * scale).max(60.0), (h * scale).max(40.0))
}

fn time_to_x(time: f64, duration: f64, rect: egui::Rect) -> f32 {
    if duration <= 0.0 || rect.width() <= 0.0 {
        return rect.left();
    }
    let fraction = (time / duration).clamp(0.0, 1.0) as f32;
    rect.left() + fraction * rect.width()
}

fn x_to_time(x: f32, duration: f64, rect: egui::Rect) -> f64 {
    if duration <= 0.0 || rect.width() <= 0.0 {
        return 0.0;
    }
    let fraction = ((x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64;
    fraction * duration
}

fn hit_test_timeline(pointer_x: f32, start_x: f32, end_x: f32) -> TimelineDragTarget {
    let on_start = pointer_x >= start_x - 14.0 && pointer_x <= start_x + 6.0;
    let on_end = pointer_x >= end_x - 6.0 && pointer_x <= end_x + 14.0;
    match (on_start, on_end) {
        (true, true) => {
            if (pointer_x - start_x).abs() <= (pointer_x - end_x).abs() {
                TimelineDragTarget::TrimStart
            } else {
                TimelineDragTarget::TrimEnd
            }
        }
        (true, false) => TimelineDragTarget::TrimStart,
        (false, true) => TimelineDragTarget::TrimEnd,
        (false, false) => TimelineDragTarget::Playhead,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_coordinates_round_trip_and_hit_test_handles() {
        let rect = egui::Rect::from_min_max(egui::pos2(20.0, 0.0), egui::pos2(420.0, 60.0));
        let duration = 100.0;
        let x = time_to_x(25.0, duration, rect);
        assert!((x - 120.0).abs() < 0.001);
        assert!((x_to_time(x, duration, rect) - 25.0).abs() < 0.001);
        assert!((x_to_time(0.0, duration, rect) - 0.0).abs() < 0.001);
        assert!((x_to_time(500.0, duration, rect) - 100.0).abs() < 0.001);

        assert_eq!(
            hit_test_timeline(112.0, 120.0, 320.0),
            TimelineDragTarget::TrimStart
        );
        assert_eq!(
            hit_test_timeline(328.0, 120.0, 320.0),
            TimelineDragTarget::TrimEnd
        );
        assert_eq!(
            hit_test_timeline(220.0, 120.0, 320.0),
            TimelineDragTarget::Playhead
        );
        // Tie-breaker when start and end handles are very close together.
        assert_eq!(
            hit_test_timeline(121.0, 120.0, 125.0),
            TimelineDragTarget::TrimStart
        );
        assert_eq!(
            hit_test_timeline(124.0, 120.0, 125.0),
            TimelineDragTarget::TrimEnd
        );
    }
}
