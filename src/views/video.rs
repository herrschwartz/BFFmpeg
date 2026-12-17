use crate::controllers::video::{ClipSettings, VideoController, format_clip_time};
use crate::media_values::{format_frame_rate, frame_rates_match};
use crate::model::AppModel;
use eframe::egui::{self, RichText};

const COMMON_FRAME_RATES: [(f64, &str); 8] = [
    (24_000.0 / 1_001.0, "23.976 FPS"),
    (24.0, "24 FPS"),
    (25.0, "25 FPS"),
    (30_000.0 / 1_001.0, "29.97 FPS"),
    (30.0, "30 FPS"),
    (50.0, "50 FPS"),
    (60_000.0 / 1_001.0, "59.94 FPS"),
    (60.0, "60 FPS"),
];

pub fn show(
    ui: &mut egui::Ui,
    model: &AppModel,
    controller: &mut VideoController,
    snip_clip: Option<ClipSettings>,
) {
    ui.heading("Video");

    if let Some(settings) = controller.settings_mut() {
        ui.group(|ui| {
            ui.label(RichText::new(settings.encoder_label()).strong());
            ui.add_space(8.0);

            let quality_label = settings.quality_label();
            let quality_range = settings.quality_range();
            let quality_max = *quality_range.end();
            ui.scope(|ui| {
                ui.spacing_mut().slider_width = 360.0;
                ui.add_enabled_ui(!model.target_size_enabled, |ui| {
                    ui.add(
                        egui::Slider::new(&mut settings.quality, quality_range)
                            .text(quality_label)
                            .suffix(format!(" / {quality_max}")),
                    );
                });
            });
            if model.target_size_enabled {
                ui.label(
                    RichText::new(
                        "Target-size mode replaces CRF/CQ with a calculated per-file bitrate.",
                    )
                    .weak(),
                );
            } else {
                ui.label(
                    RichText::new(
                        "Lower values target higher quality and usually create larger files.",
                    )
                    .weak(),
                );
            }

            ui.add_space(12.0);
            let speed_range = settings.speed_range();
            ui.scope(|ui| {
                ui.spacing_mut().slider_width = 240.0;
                ui.add(
                    egui::Slider::new(&mut settings.speed, speed_range)
                        .text("Encoding speed")
                        .show_value(false),
                );
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new(settings.speed_left_label()).weak());
                ui.label(RichText::new(settings.speed_label()).strong());
                ui.label(RichText::new(settings.speed_right_label()).weak());
            });

            if settings.supports_tunes() {
                ui.add_space(12.0);
                let tune_options = settings.tune_options();
                ui.horizontal(|ui| {
                    ui.label("Encoder tune:");
                    egui::ComboBox::from_id_salt("video_encoder_tune")
                        .selected_text(settings.tune.label())
                        .show_ui(ui, |ui| {
                            for &tune in tune_options {
                                ui.selectable_value(&mut settings.tune, tune, tune.label());
                            }
                        });
                });
                ui.label(
                    RichText::new(
                        "Tunes optimize the encoder for a type of source or delivery goal.",
                    )
                    .weak(),
                );
            }
        });
    } else {
        ui.label("The selected preset does not use a supported H.264, H.265, or AV1 encoder yet.");
    }

    ui.add_space(12.0);
    show_frame_rate_settings(ui, model, controller);
    ui.add_space(12.0);
    show_clip_settings(ui, model, controller, snip_clip);
}

fn show_clip_settings(
    ui: &mut egui::Ui,
    model: &AppModel,
    controller: &mut VideoController,
    snip_clip: Option<ClipSettings>,
) {
    ui.group(|ui| {
        ui.label(RichText::new("Clip").strong());
        if let Some(clip) = snip_clip {
            ui.colored_label(
                egui::Color32::from_rgb(245, 200, 50),
                format!(
                    "Snip Mode trim is active ({} to {}). Edit or reset it in the Crop tab.",
                    format_clip_time(clip.start_seconds),
                    format_clip_time(clip.start_seconds + clip.duration_seconds)
                ),
            );
        }
        ui.add_enabled_ui(snip_clip.is_none(), |ui| {
            ui.checkbox(&mut controller.clip_enabled, "Create a clip from each video");
            if !controller.clip_enabled {
                ui.label(
                    RichText::new("The full duration of each selected file is encoded.").weak(),
                );
                return;
            }

            ui.horizontal(|ui| {
                ui.label("Start time:");
                ui.add(
                    egui::TextEdit::singleline(&mut controller.clip_start)
                        .desired_width(110.0)
                        .hint_text("HH:MM:SS"),
                );
                ui.label("Clip duration:");
                ui.add(
                    egui::TextEdit::singleline(&mut controller.clip_duration)
                        .desired_width(110.0)
                        .hint_text("HH:MM:SS"),
                );
            });

            match controller.clip_settings() {
                Ok(Some(clip)) => {
                    let end_seconds = clip.start_seconds + clip.duration_seconds;
                    ui.label(
                        RichText::new(format!(
                            "Output range: {} to {}",
                            format_clip_time(clip.start_seconds),
                            format_clip_time(end_seconds)
                        ))
                        .weak(),
                    );
                    if let Some(source_duration) = model
                        .selected_media_info
                        .as_ref()
                        .and_then(|info| info.duration_seconds)
                    {
                        if clip.start_seconds >= source_duration {
                            ui.colored_label(
                                egui::Color32::LIGHT_RED,
                                "The clip starts after the selected file ends.",
                            );
                        } else if end_seconds > source_duration {
                            ui.label(
                                RichText::new(format!(
                                    "The selected file ends at {}; its clip will stop there.",
                                    format_clip_time(source_duration)
                                ))
                                .weak(),
                            );
                        }
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    ui.colored_label(egui::Color32::LIGHT_RED, error);
                }
            }
            ui.label(
                RichText::new(
                    "Use seconds, MM:SS, or HH:MM:SS. The same window is applied to every selected file.",
                )
                .weak(),
            );
        });
    });
}

fn show_frame_rate_settings(ui: &mut egui::Ui, model: &AppModel, controller: &mut VideoController) {
    let detected_frame_rate = model
        .selected_media_info
        .as_ref()
        .and_then(|info| info.video_frame_rate);

    ui.group(|ui| {
        ui.label(RichText::new("Frame rate").strong());
        match detected_frame_rate {
            Some(frame_rate) => ui.label(format!(
                "Selected source: {}",
                format_frame_rate(frame_rate)
            )),
            None if model.media_info_loading => ui.label("Detecting selected source frame rate…"),
            None => ui.label("Selected source frame rate is unavailable."),
        };

        let response = ui.checkbox(
            &mut controller.retain_current_frame_rate,
            "Retain current frame rate",
        );
        if response.changed()
            && !controller.retain_current_frame_rate
            && let Some(frame_rate) = detected_frame_rate
        {
            controller.target_frame_rate = frame_rate;
        }

        if controller.retain_current_frame_rate {
            ui.label(RichText::new("Each source keeps its detected frame rate.").weak());
            return;
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("Output frame rate:");
            egui::ComboBox::from_id_salt("video_output_frame_rate")
                .selected_text(common_frame_rate_label(controller.target_frame_rate))
                .show_ui(ui, |ui| {
                    for &(frame_rate, label) in &COMMON_FRAME_RATES {
                        if ui
                            .selectable_label(
                                frame_rates_match(controller.target_frame_rate, frame_rate),
                                label,
                            )
                            .clicked()
                        {
                            controller.target_frame_rate = frame_rate;
                        }
                    }
                });
            ui.add(
                egui::DragValue::new(&mut controller.target_frame_rate)
                    .range(1.0..=240.0)
                    .speed(0.001)
                    .fixed_decimals(3)
                    .suffix(" FPS"),
            );
        });
        ui.label(
            RichText::new(
                "FFmpeg will produce constant-frame-rate output, dropping or duplicating frames when needed.",
            )
            .weak(),
        );
    });
}

fn common_frame_rate_label(frame_rate: f64) -> String {
    COMMON_FRAME_RATES
        .iter()
        .find(|(candidate, _)| frame_rates_match(frame_rate, *candidate))
        .map(|(_, label)| (*label).to_owned())
        .unwrap_or_else(|| format_frame_rate(frame_rate))
}
