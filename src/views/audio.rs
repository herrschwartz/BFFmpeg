use crate::controllers::audio::{
    AudioChannels, AudioCodec, AudioController, AudioScanResult, AudioScanState, AudioTrackSettings,
};
use crate::media_values::format_bitrate;
use crate::model::{AppModel, AudioStreamInfo, OutputContainer};
use eframe::egui::{self, RichText};

pub fn show(ui: &mut egui::Ui, model: &AppModel, controller: &mut AudioController) {
    ui.heading("Audio");
    controller.sync_container(model);
    let mut copy_all = controller.copies_all_audio();
    let response = ui
        .add_enabled_ui(!model.output_container.requires_opus_audio(), |ui| {
            ui.checkbox(&mut copy_all, "Copy all audio tracks (passthrough)")
        })
        .inner;
    if model.output_container.requires_opus_audio() {
        ui.label(
            RichText::new("WebM output encodes selected audio tracks as Opus. Choose the bitrate and channels below.")
                .weak(),
        );
    }
    if response.changed() {
        controller.passthrough_all_audio = copy_all;
        controller.update_passthrough(model);
    }

    if controller.copies_all_audio() {
        ui.label(
            RichText::new("All source audio streams will be copied without re-encoding.").weak(),
        );
        return;
    }

    ui.add_space(12.0);
    if !controller.is_scanning() {
        for track in controller.unavailable_choices() {
            ui.label(format!(
                "Saved audio settings unavailable in this batch: {} {}",
                stream_identifier(track),
                format_track(track)
            ));
        }
    }
    let (scan_state, settings) = controller.view_parts();
    match scan_state {
        AudioScanState::Idle => {}
        AudioScanState::Failed(error) => {
            ui.colored_label(egui::Color32::LIGHT_RED, error);
        }
        AudioScanState::Scanning { scanned, total } => {
            ui.label(format!(
                "Scanning audio streams: {scanned} of {total} files…"
            ));
        }
        AudioScanState::Complete(result) => {
            show_scan_result(ui, settings, result, model.output_container)
        }
    }
}

fn show_scan_result(
    ui: &mut egui::Ui,
    settings: &mut [AudioTrackSettings],
    result: &AudioScanResult,
    container: OutputContainer,
) {
    if result.total_files == 0 {
        ui.label("No video files are available to scan.");
    } else if result.mismatches.is_empty() {
        ui.label(format!(
            "All {} video files have matching audio streams.",
            result.total_files
        ));
        ui.add_space(8.0);

        for (index, stream) in result.reference_streams.iter().enumerate() {
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    if let Some(settings) = settings.get_mut(index) {
                        ui.checkbox(&mut settings.selected, format!("Track {}", index + 1));
                    }
                    ui.label(stream_identifier(stream));
                });
                ui.label(format_track(stream));

                if let Some(stored) = settings.get_mut(index) {
                    let mut settings = stored.for_container(container);
                    ui.add_enabled_ui(settings.selected, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Codec:");
                            let previous_codec = settings.codec;
                            egui::ComboBox::from_id_salt(("audio_track_codec", index))
                                .selected_text(settings.codec.label())
                                .show_ui(ui, |ui| {
                                    for &candidate in AudioCodec::available(container) {
                                        ui.selectable_value(
                                            &mut settings.codec,
                                            candidate,
                                            candidate.label(),
                                        );
                                    }
                                });

                            if settings.codec != previous_codec {
                                settings.bitrate_kbps = settings.codec.default_bitrate();
                            }

                            settings.normalize_bitrate(stream.channels);
                            if settings.codec.uses_bitrate() {
                                ui.label("Bitrate:");
                                egui::ComboBox::from_id_salt(("audio_track_bitrate", index))
                                    .selected_text(format!("{} kbps", settings.bitrate_kbps))
                                    .show_ui(ui, |ui| {
                                        for &bitrate in settings.codec.bitrates_for_channels(
                                            settings
                                                .channels
                                                .channel_count()
                                                .or(stream.channels)
                                                .unwrap_or(2),
                                        ) {
                                            ui.selectable_value(
                                                &mut settings.bitrate_kbps,
                                                bitrate,
                                                format!("{bitrate} kbps"),
                                            );
                                        }
                                    });
                            }

                            if settings.codec != AudioCodec::Passthrough {
                                ui.label("Channels:");
                                egui::ComboBox::from_id_salt(("audio_track_channels", index))
                                    .selected_text(settings.channels.label())
                                    .show_ui(ui, |ui| {
                                        for &candidate in &AudioChannels::ALL {
                                            ui.selectable_value(
                                                &mut settings.channels,
                                                candidate,
                                                candidate.label(),
                                            );
                                        }
                                    });
                            }
                            settings.normalize_bitrate(stream.channels);
                        });
                    });
                    stored.store_edits(settings, container);
                }
            });
            ui.add_space(6.0);
        }
    } else {
        ui.colored_label(
            egui::Color32::LIGHT_RED,
            "Audio mismatch — this batch cannot be re-encoded together until the audio tracks are reconciled.",
        );
        ui.label(format!(
            "Reference streams: {}",
            stream_list(&result.reference_streams)
        ));

        for mismatch in &result.mismatches {
            if let Some(error) = &mismatch.error {
                ui.label(format!("{}: {error}", mismatch.file_name));
            } else {
                ui.label(format!(
                    "{}: {}",
                    mismatch.file_name,
                    stream_list(&mismatch.streams)
                ));
            }
        }
    }
}

fn format_track(stream: &AudioStreamInfo) -> String {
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
    format!("{} • {bitrate} • {channels}", stream.codec)
}

fn stream_identifier(stream: &AudioStreamInfo) -> String {
    let language = stream
        .language
        .as_deref()
        .map(|language| format!(" ({language})"))
        .unwrap_or_default();
    format!("Stream #0:{}{language}", stream.index)
}

fn stream_list(streams: &[AudioStreamInfo]) -> String {
    if streams.is_empty() {
        "no audio streams".to_owned()
    } else {
        streams
            .iter()
            .map(|stream| format!("{} {}", stream_identifier(stream), stream.codec))
            .collect::<Vec<_>>()
            .join(", ")
    }
}
