use crate::controller::AppController;
use crate::media_values::format_media_time;
use crate::model::Profile;
use crate::scan::ScanState;
use crate::views;
use eframe::egui::{self, Color32, RichText};
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Files,
    Video,
    Scale,
    Crop,
    Audio,
    Subtitles,
}

pub struct EncoderApp {
    controller: AppController,
    active_tab: SettingsTab,
    advanced_parameters: Vec<AdvancedParameter>,
    advanced_parameter_input: String,
    advanced_parameter_error: Option<String>,
    show_advanced_parameter_dialog: bool,
    new_preset_name: String,
    preset_dialog_error: Option<String>,
    show_save_preset_dialog: bool,
    pending_delete_preset: Option<String>,
    show_batch_trim_confirm_dialog: bool,
}

struct AdvancedParameter {
    display: String,
    arguments: Vec<String>,
}

fn apply_advanced_parameters(arguments: &mut Vec<String>, parameters: &[AdvancedParameter]) {
    for parameter in parameters {
        arguments.extend(parameter.arguments.iter().cloned());
    }
    crate::arguments::merge_svt_params(arguments);
}

#[derive(Default)]
struct CommandActions {
    add_advanced_parameter: bool,
    start_encode: bool,
}

impl EncoderApp {
    pub fn new(creation_context: &eframe::CreationContext<'_>) -> Self {
        creation_context.egui_ctx.set_visuals(egui::Visuals::dark());
        Self {
            controller: AppController::new(),
            active_tab: SettingsTab::Files,
            advanced_parameters: Vec::new(),
            advanced_parameter_input: String::new(),
            advanced_parameter_error: None,
            show_advanced_parameter_dialog: false,
            new_preset_name: String::new(),
            preset_dialog_error: None,
            show_save_preset_dialog: false,
            pending_delete_preset: None,
            show_batch_trim_confirm_dialog: false,
        }
    }

    fn preset_arguments_to_save(&self) -> Result<Vec<String>, String> {
        let profile = self
            .controller
            .selected_profile()
            .ok_or_else(|| "No preset is selected.".to_owned())?;
        let mut arguments = self.controller.video.effective_ffmpeg_args(profile);
        apply_advanced_parameters(&mut arguments, &self.advanced_parameters);
        Ok(arguments)
    }

    fn current_command_arguments(
        &self,
    ) -> Result<crate::controllers::encoding::EncodingOptions, String> {
        let profile = self
            .controller
            .selected_profile()
            .ok_or_else(|| "No preset is selected.".to_owned())?;
        let container = self
            .controller
            .model
            .as_ref()
            .map(|model| model.output_container)
            .unwrap_or(crate::model::OutputContainer::Mkv);
        let audio_reference = self.controller.audio.mapping_reference()?;
        let subtitle_reference = self.controller.subtitles.mapping_reference()?;
        let arguments = base_command_arguments(
            profile,
            container,
            &self.controller.video,
            &self.controller.scale,
            &self.controller.audio,
            &self.controller.subtitles,
        );
        Ok(crate::controllers::encoding::EncodingOptions {
            arguments,
            copy_all_audio: self.controller.audio.copies_all_audio(),
            audio_reference,
            subtitle_reference,
            advanced_arguments: self
                .advanced_parameters
                .iter()
                .flat_map(|parameter| parameter.arguments.iter().cloned())
                .collect(),
            crop: self.controller.crop.selection,
        })
    }

    fn output_settings(&self) -> Result<(PathBuf, crate::model::OutputContainer), String> {
        let model = self
            .controller
            .model
            .as_ref()
            .ok_or_else(|| "No folder is open.".to_owned())?;
        let output_directory = model.output_directory.trim();
        if output_directory.is_empty() {
            return Err("Enter an output folder before encoding.".to_owned());
        }
        Ok((PathBuf::from(output_directory), model.output_container))
    }

    fn start_preview_encode(&mut self, request: crate::views::files::PreviewEncodeRequest) {
        self.controller.crop.pause_playback();
        let result = self.current_command_arguments().and_then(|arguments| {
            let (output_directory, container) = self.output_settings()?;
            let clip_settings = self.controller.effective_clip_settings()?;
            let target_size_megabytes = self.controller.model.as_ref().and_then(|model| {
                model
                    .target_size_enabled
                    .then_some(model.target_size_megabytes)
            });
            self.controller.encoding.start_preview(
                request.input_path,
                request.file_name,
                request.duration_seconds,
                output_directory,
                container,
                arguments,
                target_size_megabytes,
                clip_settings,
            )
        });
        self.controller.status_message = match result {
            Ok(()) => "Starting 30-second preview encode…".to_owned(),
            Err(error) => error,
        };
    }

    fn start_batch_encode(&mut self) {
        self.controller.crop.pause_playback();
        let result = self.current_command_arguments().and_then(|arguments| {
            let (output_directory, container) = self.output_settings()?;
            let clip_settings = self.controller.effective_clip_settings()?;
            let model = self
                .controller
                .model
                .as_ref()
                .ok_or_else(|| "No folder is open.".to_owned())?;
            let video_files = model.selected_batch_files();
            let target_size_megabytes = model
                .target_size_enabled
                .then_some(model.target_size_megabytes);
            self.controller.encoding.start_batch(
                video_files,
                output_directory,
                container,
                arguments,
                target_size_megabytes,
                clip_settings,
            )
        });
        self.controller.status_message = match result {
            Ok(()) => "Starting batch encode…".to_owned(),
            Err(error) => error,
        };
    }

    fn show_encoding_overlay(&self, context: &egui::Context) {
        let Some(progress) = self.controller.encoding.progress() else {
            return;
        };

        let cancelling = self.controller.encoding.is_cancelling();
        let screen = context.content_rect();
        egui::Area::new(egui::Id::new("encoding_progress_overlay"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(context, |ui| {
                ui.set_min_size(screen.size());
                let rect = ui.max_rect();
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_black_alpha(180));
                ui.interact(
                    rect,
                    egui::Id::new("encoding_progress_overlay_blocker"),
                    egui::Sense::click(),
                );

                ui.add_space(screen.height() * 0.30);
                ui.vertical_centered(|ui| {
                    egui::Frame::window(ui.style()).show(ui, |ui| {
                        ui.set_width(480.0);
                        ui.heading(progress.kind.label());
                        ui.label(format!(
                            "File {} of {}: {}",
                            progress.current_file_index + 1,
                            progress.total_files,
                            progress.current_file_name
                        ));
                        ui.label(RichText::new(&progress.phase).strong());
                        ui.add_space(8.0);
                        ui.label("Current file");
                        ui.add(
                            egui::ProgressBar::new(progress.file_progress)
                                .show_percentage()
                                .desired_width(450.0),
                        );
                        if let Some(duration_seconds) = progress.duration_seconds {
                            ui.label(
                                RichText::new(format!(
                                    "{} / {} encoded",
                                    format_media_time(progress.encoded_seconds),
                                    format_media_time(duration_seconds)
                                ))
                                .weak(),
                            );
                        } else {
                            ui.label(RichText::new("Reading encoded position…").weak());
                        }
                        ui.label(
                            RichText::new(format!(
                                "BFFmpeg elapsed: {}",
                                format_media_time(progress.file_started_at.elapsed().as_secs_f64())
                            ))
                            .weak(),
                        );
                        if let Some(average_fps) = progress.average_fps {
                            ui.label(
                                RichText::new(format!("Average FPS: {average_fps:.1}")).weak(),
                            );
                        }
                        ui.add_space(8.0);
                        ui.label("Overall batch progress");
                        ui.add(
                            egui::ProgressBar::new(progress.overall_progress)
                                .show_percentage()
                                .desired_width(450.0),
                        );
                        ui.add_space(4.0);
                        if ui
                            .add_enabled(
                                !cancelling,
                                egui::Button::new(if cancelling {
                                    "Cancelling…"
                                } else {
                                    "Cancel encoding"
                                }),
                            )
                            .clicked()
                        {
                            self.controller.encoding.cancel();
                        }
                        ui.label(
                            RichText::new(
                                "Encoding is running. Controls are temporarily disabled.",
                            )
                            .weak(),
                        );
                    });
                });
            });
    }

    fn show_advanced_parameter_dialog(&mut self, context: &egui::Context) {
        if !self.show_advanced_parameter_dialog {
            return;
        }

        let mut open = true;
        let Some(profile) = self.controller.selected_profile() else {
            return;
        };
        let base = self.controller.video.effective_ffmpeg_args(profile);
        let mut active = base.clone();
        apply_advanced_parameters(&mut active, &self.advanced_parameters);
        let mut add_parameter = false;
        let mut cancel = false;
        egui::Window::new("Advanced FFmpeg parameters")
            .collapsible(false)
            .default_width(540.0)
            .vscroll(true)
            .open(&mut open)
            .show(context, |ui| {
                if views::advanced::editor(ui, &base, &active, &mut self.advanced_parameter_input) {
                    self.advanced_parameter_error = None;
                }
                if let Some(error) = &self.advanced_parameter_error {
                    ui.colored_label(Color32::LIGHT_RED, error);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Apply").clicked() {
                        add_parameter = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        if add_parameter {
            match views::advanced::parse(&self.advanced_parameter_input, &active) {
                Ok(arguments) => {
                    self.advanced_parameters.push(AdvancedParameter {
                        display: self.advanced_parameter_input.trim().to_owned(),
                        arguments,
                    });
                    self.advanced_parameter_input.clear();
                    self.advanced_parameter_error = None;
                    cancel = true;
                }
                Err(error) => self.advanced_parameter_error = Some(error),
            }
        }
        self.show_advanced_parameter_dialog = open && !cancel;
    }

    fn show_save_preset_dialog(&mut self, context: &egui::Context) {
        if !self.show_save_preset_dialog {
            return;
        }

        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        egui::Window::new("Save new preset")
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(context, |ui| {
                ui.label(
                    "Save the current video settings and advanced parameters as a new preset.",
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.new_preset_name)
                        .desired_width(320.0)
                        .hint_text("Preset name"),
                );
                if let Some(error) = &self.preset_dialog_error {
                    ui.colored_label(Color32::LIGHT_RED, error);
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Save preset").clicked() {
                        save = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        if save {
            match self.preset_arguments_to_save().and_then(|arguments| {
                self.controller
                    .save_new_preset(&self.new_preset_name, arguments)
            }) {
                Ok(()) => {
                    self.advanced_parameters.clear();
                    self.preset_dialog_error = None;
                    cancel = true;
                }
                Err(error) => self.preset_dialog_error = Some(error),
            }
        }
        self.show_save_preset_dialog = open && !cancel;
    }

    fn show_delete_preset_dialog(&mut self, context: &egui::Context) {
        let Some(preset_name) = self.pending_delete_preset.clone() else {
            return;
        };

        let mut open = true;
        let mut delete = false;
        let mut cancel = false;
        egui::Window::new("Delete preset?")
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(context, |ui| {
                ui.label(format!("Delete the preset \"{preset_name}\"?"));
                ui.colored_label(Color32::LIGHT_RED, "This cannot be undone.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Delete preset").clicked() {
                        delete = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        if delete {
            match self.controller.delete_selected_preset() {
                Ok(()) => cancel = true,
                Err(error) => self.controller.status_message = error,
            }
        }
        if !open || cancel {
            self.pending_delete_preset = None;
        }
    }

    fn show_batch_trim_confirm_dialog(&mut self, context: &egui::Context) {
        if !self.show_batch_trim_confirm_dialog {
            return;
        }
        let batch_count = self
            .controller
            .model
            .as_ref()
            .map(crate::model::AppModel::selected_batch_file_count)
            .unwrap_or(0);
        let mut open = true;
        let mut confirm = false;
        let mut cancel = false;
        egui::Window::new("Apply Snip Mode trim to all batch files?")
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(context, |ui| {
                ui.label(format!(
                    "{batch_count} videos are selected for batch encoding. Snip Mode only previews the first selected video, and its trim range will apply to all {batch_count} files."
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(format!("Encode all {batch_count} files"))
                        .clicked()
                    {
                        confirm = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });

        if confirm {
            self.show_batch_trim_confirm_dialog = false;
            self.start_batch_encode();
        } else if !open || cancel {
            self.show_batch_trim_confirm_dialog = false;
        }
    }
}

impl eframe::App for EncoderApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.controller.poll_background_tasks();
        if let Some(status_message) = self.controller.encoding.poll() {
            self.controller.status_message = status_message;
        }
        let encoding_is_running = self.controller.encoding.is_running();
        if encoding_is_running {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }

        if self.active_tab != SettingsTab::Crop {
            self.controller.crop.pause_playback();
        }
        if self.controller.crop.is_playing() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(33));
        } else if self.controller.is_inspecting() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }

        egui::Panel::top("app_header").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("BFFmpeg");
                match &self.controller.ffmpeg_version {
                    ScanState::Complete(Some(version)) => {
                        let short = version
                            .strip_suffix("-full_build-www.gyan.dev")
                            .or_else(|| version.strip_suffix("-essentials_build-www.gyan.dev"))
                            .unwrap_or(version);
                        let label = RichText::new(format!("FFmpeg {short}")).weak();
                        ui.vertical(|ui| {
                            ui.set_width(170.0);
                            ui.add(egui::Label::new(label).truncate())
                                .on_hover_text(format!("FFmpeg {version}"));
                            if let ScanState::Complete(Some(latest)) = &self.controller.ffmpeg_update {
                                let (label, url, hint) = crate::updates::SOURCE.link(latest);
                                ui.hyperlink_to(label, url).on_hover_text(hint);
                            }
                        });
                    }
                    ScanState::Complete(None) | ScanState::Failed(_) => {
                        ui.colored_label(Color32::LIGHT_RED, "No FFMPEG Version Found")
                            .on_hover_text("Check that ffmpeg -version runs from PATH, then restart BFFmpeg.");
                    }
                    ScanState::Idle | ScanState::Scanning { .. } => {
                        ui.weak("Checking FFmpeg…");
                    }
                }
                ui.add_space(20.0);
                let mut browse_for_folder = false;
                let mut select_video_file = false;
                ui.menu_button("File", |ui| {
                    if ui.button("Open folder...").clicked() {
                        browse_for_folder = true;
                    }
                    if ui.button("Select file...").clicked() {
                        select_video_file = true;
                        ui.close();
                    }
                });
                if browse_for_folder {
                    self.controller.browse_for_folder();
                }
                if select_video_file {
                    self.controller.browse_for_video_file();
                    self.active_tab = SettingsTab::Files;
                }
                ui.separator();
                tab_button(ui, &mut self.active_tab, SettingsTab::Files, "Files");
                tab_button(ui, &mut self.active_tab, SettingsTab::Video, "Video");
                tab_button(ui, &mut self.active_tab, SettingsTab::Scale, "Scale");
                tab_button(ui, &mut self.active_tab, SettingsTab::Crop, "Crop");
                tab_button(ui, &mut self.active_tab, SettingsTab::Audio, "Audio");
                tab_button(
                    ui,
                    &mut self.active_tab,
                    SettingsTab::Subtitles,
                    "Subtitles",
                );
            });
        });

        egui::Panel::bottom("status_bar").show(ui, |ui| {
            ui.label(RichText::new(&self.controller.status_message).weak());
        });

        let profile_names = self
            .controller
            .model
            .as_ref()
            .map(|model| model.config.profiles.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let selected_profile = self
            .controller
            .model
            .as_ref()
            .map(|model| model.selected_profile.clone())
            .unwrap_or_default();
        let selected_batch_file_count = self
            .controller
            .model
            .as_ref()
            .map(crate::model::AppModel::selected_batch_file_count)
            .unwrap_or(0);
        let can_start_batch = selected_batch_file_count > 0;
        let target_size_megabytes = self.controller.model.as_ref().and_then(|model| {
            model
                .target_size_enabled
                .then_some(model.target_size_megabytes)
        });

        let mut open_save_preset_dialog = false;
        let mut open_delete_preset_dialog = false;
        egui::Panel::left("profile_list")
            .resizable(true)
            .default_size(255.0)
            .show(ui, |ui| {
                ui.heading("Presets");
                ui.label(RichText::new("Loaded from config.json").weak());
                ui.separator();

                if profile_names.is_empty() {
                    ui.label("No profiles available.");
                }

                for name in &profile_names {
                    if ui
                        .selectable_label(name == &selected_profile, name)
                        .clicked()
                    {
                        self.controller.select_profile(name.clone());
                    }
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Save new preset").clicked() {
                            open_save_preset_dialog = true;
                        }
                        if ui
                            .add_enabled(
                                profile_names.len() > 1,
                                egui::Button::new(
                                    RichText::new("Delete preset").color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(142, 45, 45)),
                            )
                            .clicked()
                        {
                            open_delete_preset_dialog = true;
                        }
                    });
                });
            });

        if open_save_preset_dialog {
            self.new_preset_name = format!("{selected_profile} custom");
            self.preset_dialog_error = None;
            self.show_save_preset_dialog = true;
        }
        if open_delete_preset_dialog {
            self.pending_delete_preset = Some(selected_profile.clone());
        }

        let mut preview_encode_request = None;
        let mut batch_selection_changed = false;
        egui::Frame::central_panel(ui.style()).show(ui, |ui| {
            let selected_profile_data = self
                .controller
                .selected_profile()
                .cloned()
                .map(|profile| (selected_profile.clone(), profile));

            if let Some((name, profile)) = selected_profile_data {
                let output_container = self
                    .controller
                    .model
                    .as_ref()
                    .map(|model| model.output_container)
                    .unwrap_or(crate::model::OutputContainer::Mkv);

                let command_actions = profile_details(
                    ui,
                    &name,
                    &profile,
                    output_container,
                    &self.controller.video,
                    &self.controller.scale,
                    &self.controller.crop,
                    &self.controller.audio,
                    &self.controller.subtitles,
                    &mut self.advanced_parameters,
                    target_size_megabytes,
                    selected_batch_file_count,
                    can_start_batch,
                    encoding_is_running,
                );
                if command_actions.add_advanced_parameter {
                    self.advanced_parameter_input.clear();
                    self.advanced_parameter_error = None;
                    self.show_advanced_parameter_dialog = true;
                }
                if command_actions.start_encode {
                    if self.controller.crop.has_active_trim() && selected_batch_file_count > 1 {
                        self.show_batch_trim_confirm_dialog = true;
                    } else {
                        self.start_batch_encode();
                    }
                }
                ui.add_space(16.0);
            }

            let tab_content_height = ui.available_height();
            egui::Frame::NONE.fill(ui.visuals().window_fill).show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("settings_tab_content")
                    .max_height(tab_content_height)
                    .auto_shrink([false, false])
                    .show_viewport(ui, |ui, _viewport| {
                        let controller = &mut self.controller;
                        let crate::controller::AppController {
                            model,
                            files,
                            video,
                            scale,
                            crop,
                            audio,
                            subtitles,
                            ..
                        } = controller;

                        if let Some(model) = model {
                            match self.active_tab {
                                SettingsTab::Files => {
                                    let actions = views::files::show(ui, model, files);
                                    preview_encode_request = actions.preview_encode_request;
                                    batch_selection_changed = actions.batch_selection_changed;
                                }
                                SettingsTab::Video => {
                                    views::video::show(ui, model, video, crop.snip_clip_settings())
                                }
                                SettingsTab::Scale => views::scale::show(ui, model, scale),
                                SettingsTab::Crop => views::crop::show(ui, model, crop),
                                SettingsTab::Audio => views::audio::show(ui, model, audio),
                                SettingsTab::Subtitles => {
                                    views::subtitles::show(ui, model, subtitles)
                                }
                            }
                        } else {
                            ui.colored_label(
                                Color32::LIGHT_RED,
                                "The configuration could not be loaded. Add or repair config.json, then restart the application.",
                            );
                        }
                    });
            });
        });

        self.controller.sync_container_settings();
        self.show_advanced_parameter_dialog(ui.ctx());
        self.show_save_preset_dialog(ui.ctx());
        self.show_delete_preset_dialog(ui.ctx());
        self.show_batch_trim_confirm_dialog(ui.ctx());
        if batch_selection_changed {
            self.controller.refresh_for_batch_selection();
        }
        if let Some(request) = preview_encode_request {
            self.start_preview_encode(request);
        }
        self.show_encoding_overlay(ui.ctx());
    }
}

fn tab_button(ui: &mut egui::Ui, active_tab: &mut SettingsTab, tab: SettingsTab, label: &str) {
    if ui.selectable_label(*active_tab == tab, label).clicked() {
        *active_tab = tab;
    }
}

fn profile_details(
    ui: &mut egui::Ui,
    name: &str,
    profile: &Profile,
    output_container: crate::model::OutputContainer,
    video_controller: &crate::controllers::video::VideoController,
    scale_controller: &crate::controllers::scale::ScaleController,
    crop_controller: &crate::controllers::crop::CropController,
    audio_controller: &crate::controllers::audio::AudioController,
    subtitles_controller: &crate::controllers::subtitles::SubtitlesController,
    advanced_parameters: &mut Vec<AdvancedParameter>,
    target_size_megabytes: Option<f64>,
    selected_batch_file_count: usize,
    can_start_batch: bool,
    encoding_is_running: bool,
) -> CommandActions {
    let mut actions = CommandActions::default();
    ui.group(|ui| {
        ui.horizontal(|ui| {
            ui.heading("FFmpeg command");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        can_start_batch && !encoding_is_running,
                        egui::Button::new(
                            RichText::new("Start Encode").color(Color32::from_rgb(20, 55, 20)),
                        )
                        .fill(Color32::from_rgb(166, 220, 166))
                        .min_size(egui::vec2(132.0, 30.0)),
                    )
                    .clicked()
                {
                    actions.start_encode = true;
                }
                ui.label(RichText::new(format!("Preset: {name}")).weak());
            });
        });
        ui.label(RichText::new("Updates as settings are adjusted.").weak());
        if let Some(megabytes) = target_size_megabytes {
            ui.label(
                RichText::new(format!(
                    "Target-size mode: {megabytes:.2} MB per file; -b:v and pass settings are calculated when each file starts."
                ))
                .strong(),
            );
        }
        match crop_controller.snip_clip_settings() {
            Some(clip) => {
                ui.label(
                    RichText::new(format!(
                        "Clip input (Snip Mode): -ss {} -t {}",
                        crate::controllers::video::format_clip_time(clip.start_seconds),
                        crate::controllers::video::format_clip_time(clip.duration_seconds)
                    ))
                    .code(),
                );
                if selected_batch_file_count > 1 {
                    ui.colored_label(
                        Color32::from_rgb(245, 190, 75),
                        format!(
                            "Warning: Snip Mode trim will be applied to all {selected_batch_file_count} selected batch files."
                        ),
                    );
                }
            }
            None => match video_controller.clip_settings() {
                Ok(Some(clip)) => {
                    ui.label(
                        RichText::new(format!(
                            "Clip input: -ss {} -t {}",
                            crate::controllers::video::format_clip_time(clip.start_seconds),
                            crate::controllers::video::format_clip_time(clip.duration_seconds)
                        ))
                        .code(),
                    );
                }
                Err(error) => {
                    ui.colored_label(Color32::LIGHT_RED, error);
                }
                Ok(None) => {}
            },
        }

        ui.horizontal_wrapped(|ui| {
            if ui.button("Add advanced parameter...").clicked() {
                actions.add_advanced_parameter = true;
            }

            let mut remove_parameter = None;
            for (index, parameter) in advanced_parameters.iter().enumerate() {
                ui.label(RichText::new(&parameter.display).code());
                if ui.small_button("×").clicked() {
                    remove_parameter = Some(index);
                }
            }
            if let Some(index) = remove_parameter {
                advanced_parameters.remove(index);
            }
        });

        let mut command_arguments = base_command_arguments(
            profile,
            output_container,
            video_controller,
            scale_controller,
            audio_controller,
            subtitles_controller,
        );
        apply_advanced_parameters(&mut command_arguments, advanced_parameters);
        crate::controllers::audio::enforce_audio_policy(&mut command_arguments, output_container, audio_controller.copies_all_audio());
        let command_arguments = crate::controllers::crop::apply_crop_filter(command_arguments, crop_controller.selection);
        let mut command_preview = command_arguments.join(" ");
        ui.add(
            egui::TextEdit::multiline(&mut command_preview)
                .code_editor()
                .desired_rows(5)
                .interactive(false)
                .desired_width(f32::INFINITY),
        );
    });
    actions
}

fn base_command_arguments(
    profile: &Profile,
    output_container: crate::model::OutputContainer,
    video_controller: &crate::controllers::video::VideoController,
    scale_controller: &crate::controllers::scale::ScaleController,
    audio_controller: &crate::controllers::audio::AudioController,
    subtitles_controller: &crate::controllers::subtitles::SubtitlesController,
) -> Vec<String> {
    subtitles_controller.apply_ffmpeg_args(
        audio_controller.apply_ffmpeg_args(
            scale_controller.apply_ffmpeg_args(video_controller.effective_ffmpeg_args(profile)),
        ),
        output_container,
    )
}
