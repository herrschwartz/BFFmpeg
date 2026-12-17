use crate::controllers::crop::{CropController, CropRect};
use crate::media_values::{format_clip_time, format_media_time};
use crate::model::AppModel;
use crate::scan::ScanState;
use eframe::egui::{self, Color32, RichText};
use std::path::PathBuf;

pub fn show(ui: &mut egui::Ui, model: &AppModel, controller: &mut CropController) {
    controller.sync_source(model);
    let Some(source_name) = controller.source_name().map(str::to_owned) else {
        ui.heading("Crop");
        ui.label("Select a video in the Files tab to inspect its frames.");
        return;
    };
    if controller.snip.active {
        crate::views::snip::show(ui, model, controller, &source_name);
        return;
    }

    ui.horizontal(|ui| {
        ui.heading("Crop");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Enter Snip Mode").clicked() {
                controller.snip.enter();
            }
        });
    });
    ui.label(format!("First selected video: {source_name}"));
    ui.label(RichText::new("Drag a box over the image to choose the crop. The same pixel coordinates apply to every selected video.").weak());
    if controller.has_active_trim() {
        show_active_trim_banner(ui, controller);
        let batch_count = model.selected_batch_file_count();
        if batch_count > 1 {
            show_multi_file_trim_warning(ui, batch_count);
        }
    }
    controller.ensure_frames();
    if let ScanState::Failed(error) = &controller.scan_state {
        ui.colored_label(Color32::LIGHT_RED, error);
        if ui.button("Retry frames").clicked() {
            controller.retry();
        }
        return;
    }
    let Some(samples) = controller.samples.as_ref() else {
        ui.spinner();
        ui.label("Pulling evenly spaced frames from the video…");
        return;
    };
    let source_width = samples.source_width;
    let source_height = samples.source_height;
    let frame_count = samples.frames.len();
    ui.add_space(8.0);
    ui.label(format!(
        "Original dimensions: {source_width} × {source_height}"
    ));
    ui.horizontal(|ui| {
        ui.label("Frame:");
        ui.add(
            egui::Slider::new(
                &mut controller.selected_frame,
                0..=frame_count.saturating_sub(1),
            )
            .show_value(false),
        );
        ui.label(format!(
            "{} / {}",
            controller.selected_frame + 1,
            frame_count
        ));
    });
    let Some((texture, dimensions, timestamp)) = controller.frame(ui.ctx()) else {
        return;
    };
    ui.horizontal(|ui| {
        ui.label(format!("At {}", format_media_time(timestamp)));
        let export_label = if controller.selection.is_some() {
            "Export cropped frame as JPEG…"
        } else {
            "Export this frame as JPEG…"
        };
        if ui
            .add_enabled(
                !controller.is_exporting(),
                egui::Button::new(export_label),
            )
            .clicked()
        {
            let stem = std::path::Path::new(&source_name)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("frame");
            let filename = format!("{stem}_frame_{:02}.jpg", controller.selected_frame + 1);
            if let Some(path) = prompt_export_jpeg_path(model, &filename) {
                controller.start_export(path);
            }
        }
    });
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
    let max_width = ui.available_width().max(160.0).min(dimensions[0] as f32);
    let image_size = egui::vec2(
        max_width,
        max_width * dimensions[1] as f32 / dimensions[0] as f32,
    );
    show_crop_overlay(
        ui,
        controller,
        texture,
        image_size,
        source_width,
        source_height,
    );
    ui.add_space(8.0);
    show_crop_controls(ui, controller, source_width, source_height);
}

pub(crate) fn show_active_trim_banner(ui: &mut egui::Ui, controller: &mut CropController) {
    let kept = (controller.snip.trim_end - controller.snip.trim_start).max(0.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(format!(
                "Snip Mode trim active: {} to {} (Kept: {})",
                format_clip_time(controller.snip.trim_start),
                format_clip_time(controller.snip.trim_end),
                format_clip_time(kept)
            ))
            .strong(),
        );
        if ui.button("Reset trim").clicked() {
            controller.snip.reset_trim();
        }
    });
}

pub(crate) fn show_multi_file_trim_warning(ui: &mut egui::Ui, batch_count: usize) {
    egui::Frame::group(ui.style())
        .stroke(egui::Stroke::new(1.0, Color32::from_rgb(245, 190, 75)))
        .show(ui, |ui| {
            ui.colored_label(
                Color32::from_rgb(245, 190, 75),
                format!(
                    "Warning: {batch_count} videos are selected for batch encoding. Snip Mode previews only the first selected video, and this trim range will apply to every selected file."
                ),
            );
        });
}

pub(crate) fn prompt_export_jpeg_path(model: &AppModel, filename: &str) -> Option<PathBuf> {
    let path = rfd::FileDialog::new()
        .set_directory(&model.current_folder)
        .set_file_name(filename)
        .add_filter("JPEG image", &["jpg", "jpeg"])
        .save_file()?;
    Some(if path.extension().is_none() {
        path.with_extension("jpg")
    } else {
        path
    })
}

pub(crate) fn show_crop_overlay(
    ui: &mut egui::Ui,
    controller: &mut CropController,
    texture: egui::TextureId,
    image_size: egui::Vec2,
    source_width: u32,
    source_height: u32,
) {
    let (image_rect, response) = ui.allocate_exact_size(image_size, egui::Sense::drag());
    let response = response.on_hover_cursor(egui::CursorIcon::Crosshair);
    ui.painter().image(
        texture,
        image_rect,
        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
        Color32::WHITE,
    );

    if response.drag_started() {
        controller.drag_origin = response
            .interact_pointer_pos()
            .map(|point| point.clamp(image_rect.min, image_rect.max));
    }
    if (response.dragged() || response.drag_stopped())
        && let (Some(origin), Some(pointer)) =
            (controller.drag_origin, response.interact_pointer_pos())
    {
        let current = pointer.clamp(image_rect.min, image_rect.max);
        if origin.distance(current) >= 3.0 {
            let mut crop =
                selection_from_points(origin, current, image_rect, source_width, source_height);
            crop.fit(source_width, source_height);
            controller.selection = Some(crop);
        }
    }
    if response.drag_stopped() {
        controller.drag_origin = None;
    }

    if let Some(crop) = controller.selection {
        let visible = crop_to_screen(crop, image_rect, source_width, source_height);
        ui.painter().rect_stroke(
            visible,
            0.0,
            egui::Stroke::new(2.0, Color32::YELLOW),
            egui::StrokeKind::Outside,
        );
        ui.painter().rect_filled(
            visible,
            0.0,
            Color32::from_rgba_unmultiplied(255, 220, 50, 24),
        );
    }
}

pub(crate) fn show_crop_controls(
    ui: &mut egui::Ui,
    controller: &mut CropController,
    source_width: u32,
    source_height: u32,
) {
    let mut clear_crop = false;
    if let Some(crop) = &mut controller.selection {
        ui.horizontal(|ui| {
            ui.label("New dimensions (before scaling):");
            ui.add(
                egui::DragValue::new(&mut crop.width)
                    .range(2..=source_width)
                    .suffix(" px wide"),
            );
            ui.add(
                egui::DragValue::new(&mut crop.height)
                    .range(2..=source_height)
                    .suffix(" px high"),
            );
        });
        ui.horizontal(|ui| {
            ui.label("Position:");
            ui.add(
                egui::DragValue::new(&mut crop.x)
                    .range(0..=source_width)
                    .prefix("x "),
            );
            ui.add(
                egui::DragValue::new(&mut crop.y)
                    .range(0..=source_height)
                    .prefix("y "),
            );
            if ui.button("Clear crop").clicked() {
                clear_crop = true;
            }
        });
        if let Some(crop) = &mut controller.selection {
            crop.fit(source_width, source_height);
        }
    } else {
        ui.label(RichText::new("No crop selected. Output keeps the full frame.").weak());
    }
    if clear_crop {
        controller.selection = None;
    }
}

fn selection_from_points(
    start: egui::Pos2,
    end: egui::Pos2,
    image: egui::Rect,
    width: u32,
    height: u32,
) -> CropRect {
    let left =
        ((start.x.min(end.x) - image.left()) / image.width() * width as f32).floor() as u32 & !1;
    let top =
        ((start.y.min(end.y) - image.top()) / image.height() * height as f32).floor() as u32 & !1;
    let right =
        (((start.x.max(end.x) - image.left()) / image.width() * width as f32).ceil() as u32 + 1)
            & !1;
    let bottom =
        (((start.y.max(end.y) - image.top()) / image.height() * height as f32).ceil() as u32 + 1)
            & !1;
    CropRect {
        x: left,
        y: top,
        width: right.saturating_sub(left).max(2),
        height: bottom.saturating_sub(top).max(2),
    }
}

fn crop_to_screen(crop: CropRect, image: egui::Rect, width: u32, height: u32) -> egui::Rect {
    let point = |x: u32, y: u32| {
        egui::pos2(
            image.left() + x as f32 / width as f32 * image.width(),
            image.top() + y as f32 / height as f32 * image.height(),
        )
    };
    egui::Rect::from_min_max(
        point(crop.x, crop.y),
        point(crop.x + crop.width, crop.y + crop.height),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn drag_coordinates_scale_to_original_pixels() {
        let image = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(960.0, 540.0));
        let rect = selection_from_points(
            egui::pos2(110.0, 70.0),
            egui::pos2(590.0, 340.0),
            image,
            1920,
            1080,
        );
        assert_eq!(
            rect,
            CropRect {
                x: 200,
                y: 100,
                width: 960,
                height: 540
            }
        );
    }
}
