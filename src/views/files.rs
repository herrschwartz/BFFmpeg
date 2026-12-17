use crate::controllers::files::FilesController;
use crate::media_values::{format_bitrate, format_duration, format_file_size, format_frame_rate};
use crate::model::{AppModel, OutputContainer, VideoBitrate, VideoDimensions};
use eframe::egui::{self, RichText};
use std::path::PathBuf;

pub struct PreviewEncodeRequest {
    pub input_path: PathBuf,
    pub file_name: String,
    pub duration_seconds: f64,
}

#[derive(Default)]
pub struct FilesViewActions {
    pub preview_encode_request: Option<PreviewEncodeRequest>,
    pub batch_selection_changed: bool,
}

pub fn show(
    ui: &mut egui::Ui,
    model: &mut AppModel,
    controller: &mut FilesController,
) -> FilesViewActions {
    let mut actions = FilesViewActions::default();

    ui.heading("Files");
    ui.label(
        RichText::new(format!(
            "Current folder: {}",
            model.current_folder.display()
        ))
        .weak(),
    );
    ui.add_space(12.0);

    ui.horizontal(|ui| {
        ui.label("Output folder:");
        ui.add(
            egui::TextEdit::singleline(&mut model.output_directory)
                .desired_width(f32::INFINITY)
                .hint_text(model.current_folder.join("out").display().to_string()),
        );
    });

    egui::ComboBox::from_label("Output container")
        .selected_text(model.output_container.label())
        .show_ui(ui, |ui| {
            for container in OutputContainer::ALL {
                ui.selectable_value(&mut model.output_container, container, container.label());
            }
        });

    if model.output_container.requires_opus_audio() {
        ui.label("WebM output encodes audio as Opus. Adjust track settings in Audio.");
    }
    ui.add_space(10.0);
    ui.group(|ui| {
        ui.checkbox(
            &mut model.target_size_enabled,
            "Target a maximum file size",
        );
        if model.target_size_enabled {
            ui.horizontal(|ui| {
                ui.label("Target size per video:");
                ui.add(
                    egui::DragValue::new(&mut model.target_size_megabytes)
                        .range(0.5..=100_000.0)
                        .speed(0.5)
                        .max_decimals(2)
                        .suffix(" MB"),
                );
            });
            ui.label(
                RichText::new(
                    "BFFmpeg calculates a separate video bitrate from each file's effective clip duration and selected audio, then leaves headroom for container overhead. Scaling is applied during the sizing passes. 1 MB = 1,000,000 bytes.",
                )
                .weak(),
            );
        } else {
            ui.label(
                RichText::new("The preset's quality-based rate control is used.").weak(),
            );
        }
    });

    ui.add_space(16.0);
    ui.horizontal(|ui| {
        ui.heading("Video files");
        let mut selected_count = model.selected_batch_file_count();
        let all_selected = selected_count > 0 && selected_count == model.video_files.len();
        if ui
            .add_enabled(
                !model.folder_loading && !model.video_files.is_empty(),
                egui::Button::new(if all_selected {
                    "Deselect all"
                } else {
                    "Select all"
                }),
            )
            .clicked()
        {
            for file in &mut model.video_files {
                file.selected_for_batch = !all_selected;
            }
            selected_count = if all_selected {
                0
            } else {
                model.video_files.len()
            };
            actions.batch_selection_changed = true;
        }
        ui.label(
            RichText::new(format!(
                "({} of {} selected)",
                selected_count,
                model.video_files.len()
            ))
            .weak(),
        );
    });

    if let Some(error) = &model.folder_scan_error {
        ui.colored_label(egui::Color32::LIGHT_RED, error);
    }

    if model.folder_loading {
        ui.spinner();
        ui.label("Reading folder…");
        return actions;
    }

    if model.video_files.is_empty() {
        ui.label("There are no supported video files in the current folder.");
        return actions;
    }

    let mut newly_selected = None;
    let row_height = ui.spacing().interact_size.y;
    let table_height = ((model.video_files.len() + 1) as f32
        * (row_height + ui.spacing().item_spacing.y))
        .min(ui.available_height().max(180.0));
    egui::ScrollArea::vertical()
        .id_salt(("video_files", &model.current_folder))
        .max_height(table_height)
        .auto_shrink([false, false])
        .show_rows(ui, row_height, model.video_files.len() + 1, |ui, rows| {
            let name_width =
                (ui.available_width() - 160.0 - 2.0 * ui.spacing().item_spacing.x).max(40.0);
            for row in rows {
                if row > 0 && row % 2 == 0 {
                    let rect = egui::Rect::from_min_size(
                        ui.next_widget_position(),
                        egui::vec2(ui.available_width(), row_height),
                    );
                    ui.painter()
                        .rect_filled(rect, 0.0, ui.visuals().faint_bg_color);
                }
                ui.push_id(row, |ui| {
                    ui.horizontal(|ui| {
                        if row == 0 {
                            ui.add_sized(
                                [name_width, row_height],
                                egui::Label::new(RichText::new("File").strong()),
                            );
                            ui.add_sized(
                                [100.0, row_height],
                                egui::Label::new(RichText::new("Size").strong()),
                            );
                            ui.add_sized(
                                [60.0, row_height],
                                egui::Label::new(RichText::new("Batch").strong()),
                            );
                        } else {
                            let index = row - 1;
                            let file = &mut model.video_files[index];
                            if ui
                                .add_sized(
                                    [name_width, row_height],
                                    egui::Button::selectable(
                                        model.selected_video_index == Some(index),
                                        &file.name,
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&file.name)
                                .clicked()
                            {
                                newly_selected = Some(index);
                            }
                            ui.add_sized(
                                [100.0, row_height],
                                egui::Label::new(format_file_size(file.size_bytes)).truncate(),
                            );
                            if ui
                                .add_sized(
                                    [60.0, row_height],
                                    egui::Checkbox::without_text(&mut file.selected_for_batch),
                                )
                                .on_hover_text("Include this file in the batch encode")
                                .changed()
                            {
                                actions.batch_selection_changed = true;
                            }
                        }
                    });
                });
            }
        });

    if let Some(index) = newly_selected {
        controller.select_video_file(model, index);
    }

    actions.preview_encode_request = show_selected_file_details(ui, model);
    actions
}

fn show_selected_file_details(ui: &mut egui::Ui, model: &AppModel) -> Option<PreviewEncodeRequest> {
    let index = model.selected_video_index?;
    let file = model.video_files.get(index)?;

    let mut preview_request = None;
    ui.add_space(16.0);
    ui.group(|ui| {
        ui.heading("Selected file");
        ui.label(RichText::new(&file.name).strong());

        if let Some(error) = &model.media_info_error {
            ui.colored_label(egui::Color32::LIGHT_RED, error);
            return;
        }

        if model.media_info_loading {
            ui.label("Reading media information…");
            return;
        }

        let Some(info) = &model.selected_media_info else {
            ui.label("Media information is unavailable.");
            return;
        };

        info_row(ui, "Duration", info.duration_seconds.map(format_duration));
        info_row(
            ui,
            "Resolution",
            info.video_dimensions.map(format_video_dimensions),
        );
        info_row(
            ui,
            "Frame rate",
            info.video_frame_rate.map(format_frame_rate),
        );
        info_row(ui, "Video codec", info.video_codec.clone());
        info_row(ui, "Dynamic range", info.dynamic_range.clone());
        info_row(
            ui,
            "Video bitrate",
            info.video_bitrate.as_ref().map(format_video_bitrate),
        );
        ui.add_space(6.0);
        ui.strong("Audio streams");

        if info.audio_streams.is_empty() {
            ui.label("No audio streams found.");
        } else {
            for stream in &info.audio_streams {
                let bitrate = stream
                    .bitrate
                    .map(|bitrate| {
                        let label = format_bitrate(bitrate);
                        if stream.bitrate_is_estimated {
                            format!("{label} estimated")
                        } else {
                            label
                        }
                    })
                    .unwrap_or_else(|| "bitrate unavailable".to_owned());
                let channels = stream
                    .channels
                    .map(|channels| format!("{channels} channels"))
                    .unwrap_or_else(|| "channels unavailable".to_owned());
                ui.label(format!(
                    "#{}{}  {}  ({bitrate}, {channels})",
                    stream.index,
                    stream
                        .language
                        .as_deref()
                        .map(|language| format!(" ({language})"))
                        .unwrap_or_default(),
                    stream.codec,
                ));
            }
        }

        ui.add_space(10.0);
        if let Some(duration_seconds) = info.duration_seconds.filter(|duration| *duration > 0.0) {
            if ui.button("Encode 30-second preview").clicked() {
                preview_request = Some(PreviewEncodeRequest {
                    input_path: file.path.clone(),
                    file_name: file.name.clone(),
                    duration_seconds,
                });
            }
        } else {
            ui.add_enabled(false, egui::Button::new("Encode 30-second preview"));
            ui.label(RichText::new("A usable duration is required for a preview encode.").weak());
        }
    });

    preview_request
}

fn info_row(ui: &mut egui::Ui, label: &str, value: Option<String>) {
    ui.horizontal(|ui| {
        ui.strong(label);
        ui.label(value.unwrap_or_else(|| "Unavailable".to_owned()));
    });
}

fn format_video_bitrate(bitrate: &VideoBitrate) -> String {
    let bitrate_label = format_bitrate(bitrate.bits_per_second);
    if bitrate.is_estimated {
        format!("{bitrate_label} (estimated from container bitrate)")
    } else {
        bitrate_label
    }
}

fn format_video_dimensions(dimensions: VideoDimensions) -> String {
    format!("{} × {}", dimensions.width, dimensions.height)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn large_folder_renders_only_a_viewport_of_rows() {
        let mut model = crate::test_support::model();
        model.video_files = (0..50_000)
            .map(|index| crate::model::VideoFile {
                name: format!("Video {index:05}.mkv"),
                path: format!("{index}.mkv").into(),
                size_bytes: 1024,
                selected_for_batch: true,
            })
            .collect();
        let mut controller = FilesController::default();
        let context = egui::Context::default();
        let output = context.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..Default::default()
            },
            |ui| {
                show(ui, &mut model, &mut controller);
            },
        );
        assert!(!output.shapes.is_empty());
        assert!(
            output.shapes.len() < 1000,
            "offscreen rows must not generate rendering work"
        );
    }
}
