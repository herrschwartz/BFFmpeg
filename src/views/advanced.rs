use crate::arguments::{SVT_PARAMS, dictionary_value, merge_svt_params, value};
use crate::controller::parse_advanced_ffmpeg_args;
use eframe::egui;

// Examples populate the editor only. The user can change the value before applying.
const SVT_OPTIONS: &[(&str, &str, &str)] = &[
    ("film-grain", "8", "Film grain synthesis strength"),
    ("film-grain-denoise", "0", "Denoise before grain synthesis"),
    ("sharpness", "1", "Adjust sharpness"),
    ("tune", "0", "0 for visual quality, 1 for PSNR, 2 for SSIM"),
    ("enable-qm", "1", "Enable quantization matrices"),
    ("qm-min", "0", "Minimum quantization matrix level"),
    ("qm-max", "15", "Maximum quantization matrix level"),
    ("enable-variance-boost", "1", "Enable variance boost"),
    ("variance-boost-strength", "2", "Variance boost strength"),
    ("variance-octile", "6", "Variance octile for the boost"),
    (
        "luminance-qp-bias",
        "10",
        "Adjust quantization by brightness",
    ),
    ("enable-tf", "1", "Enable temporal filtering"),
    ("lookahead", "32", "Lookahead in frames"),
    ("lp", "4", "Encoder parallelism level"),
];

const NVENC_OPTIONS: &[(&str, &str, &str)] = &[
    ("-rc-lookahead", "32", "Rate control lookahead in frames"),
    ("-spatial-aq", "1", "Enable spatial adaptive quantization"),
    ("-temporal-aq", "1", "Enable temporal adaptive quantization"),
    ("-aq-strength", "8", "Spatial AQ strength from 1 to 15"),
    ("-multipass", "fullres", "Full resolution multipass"),
];

fn is_svt(arguments: &[String]) -> bool {
    value(arguments, "-c:v") == Some("libsvtav1")
}

pub fn parse(input: &str, active: &[String]) -> Result<Vec<String>, String> {
    let input = input.trim();
    let args = if is_svt(active) && !input.starts_with('-') && input.contains('=') {
        vec![SVT_PARAMS.to_owned(), input.to_owned()]
    } else {
        parse_advanced_ffmpeg_args(input)?
    };
    for (index, option) in args.iter().enumerate() {
        if option != SVT_PARAMS {
            continue;
        }
        let block = args
            .get(index + 1)
            .ok_or("Enter an SVT-AV1 key and value.")?;
        for entry in block.split(':') {
            if !entry.split_once('=').is_some_and(|(key, value)| {
                !key.is_empty()
                    && !key.starts_with('-')
                    && !value.is_empty()
                    && !entry.contains(char::is_whitespace)
                    && !value.contains('=')
            }) {
                return Err(
                    "Use key=value pairs separated by colons, such as film-grain=8:sharpness=1."
                        .into(),
                );
            }
        }
    }
    Ok(args)
}

pub fn editor(ui: &mut egui::Ui, base: &[String], active: &[String], input: &mut String) -> bool {
    let encoder = value(active, "-c:v").unwrap_or("FFmpeg");
    let svt = is_svt(active);
    let mut changed = false;
    ui.strong(format!("Current settings · {encoder}"));
    if svt {
        if let Some(block) = value(active, SVT_PARAMS) {
            ui.label("Select a parameter to edit its value.");
            egui::Grid::new("svt_settings")
                .striped(true)
                .show(ui, |ui| {
                    ui.strong("Parameter");
                    ui.strong("Preset / Video");
                    ui.strong("Active");
                    ui.end_row();
                    for entry in block.split(':') {
                        let Some((key, current)) = entry.split_once('=') else {
                            continue;
                        };
                        let original = dictionary_value(base, SVT_PARAMS, key);
                        if ui.link(key).clicked() {
                            *input = entry.to_owned();
                            changed = true;
                        }
                        ui.monospace(original.unwrap_or("—"));
                        if original == Some(current) {
                            ui.monospace(current);
                        } else {
                            ui.strong(format!("{current}  (override)"));
                        }
                        ui.end_row();
                    }
                });
        } else {
            ui.weak("No explicit SVT-AV1 parameters.");
        }
    }
    ui.collapsing("Video preset and advanced arguments", |ui| {
        ui.monospace(active.join(" "));
    });
    ui.separator();
    let suggestions = if svt {
        SVT_OPTIONS
    } else if encoder.ends_with("_nvenc") {
        NVENC_OPTIONS
    } else {
        &[]
    };
    if !suggestions.is_empty() {
        egui::ComboBox::from_id_salt("encoder_options")
            .selected_text("Browse common parameters…")
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for &(key, example, description) in suggestions {
                    let current = if svt {
                        dictionary_value(active, SVT_PARAMS, key)
                    } else {
                        value(active, key)
                    };
                    let separator = if svt { "=" } else { " " };
                    let text = format!("{key}{separator}{}", current.unwrap_or(example));
                    let label = if current.is_some() {
                        "Active"
                    } else {
                        "Example"
                    };
                    if ui
                        .selectable_label(false, format!("{text}  ·  {description}  ({label})"))
                        .clicked()
                    {
                        *input = text;
                        changed = true;
                    }
                }
            });
    }
    let hint = if svt {
        "film-grain=8:sharpness=1 or an FFmpeg option"
    } else {
        "Enter FFmpeg output options"
    };
    changed |= ui
        .add(
            egui::TextEdit::singleline(input)
                .code_editor()
                .hint_text(hint)
                .desired_width(f32::INFINITY),
        )
        .changed();
    if !input.trim().is_empty()
        && let Ok(args) = parse(input, active)
    {
        let only_svt = args.len() == 2 && args[0] == SVT_PARAMS;
        let mut preview = active.to_vec();
        preview.extend(args);
        merge_svt_params(&mut preview);
        ui.strong("After applying");
        if only_svt {
            ui.horizontal_wrapped(|ui| {
                for entry in value(&preview, SVT_PARAMS).unwrap_or_default().split(':') {
                    let modified = entry.split_once('=').is_some_and(|(key, new)| {
                        dictionary_value(active, SVT_PARAMS, key) != Some(new)
                    });
                    if modified {
                        ui.label(
                            egui::RichText::new(entry)
                                .code()
                                .strong()
                                .color(ui.visuals().hyperlink_color),
                        );
                    } else {
                        ui.monospace(entry);
                    }
                }
            });
        } else {
            ui.monospace(preview.join(" "));
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_preset_renders_and_keeps_all_keys_when_adding_grain() {
        let config: crate::model::Config =
            serde_json::from_str(include_str!("../../config.json")).unwrap();
        let profile = &config.profiles["AV1 SVT 10bit HDR"];
        let mut video = crate::controllers::video::VideoController::default();
        video.load_profile(profile);
        let base = video.effective_ffmpeg_args(profile);
        let mut input = "film-grain=8:sharpness=2".to_owned();
        egui::__run_test_ui(|ui| {
            editor(ui, &base, &base, &mut input);
        });
        let mut result = base.clone();
        result.extend(parse(&input, &base).unwrap());
        merge_svt_params(&mut result);
        assert_eq!(
            dictionary_value(&result, SVT_PARAMS, "film-grain"),
            Some("8")
        );
        assert_eq!(
            dictionary_value(&result, SVT_PARAMS, "sharpness"),
            Some("2")
        );
        for setting in value(&base, SVT_PARAMS).unwrap().split(':') {
            let (key, original) = setting.split_once('=').unwrap();
            if key != "sharpness" {
                assert_eq!(dictionary_value(&result, SVT_PARAMS, key), Some(original));
            }
        }
    }

    #[test]
    fn accepts_svt_shorthand_and_preserves_raw_options() {
        let active = ["-c:v", "libsvtav1"].map(str::to_owned);
        assert_eq!(
            parse("film-grain=8:sharpness=1", &active).unwrap(),
            [SVT_PARAMS, "film-grain=8:sharpness=1"]
        );
        assert!(parse("film-grain=8", &[]).is_err());
        assert!(parse("-svtav1-params", &active).is_err());
        assert!(parse("film-grain=8:tune=", &active).is_err());
        assert_eq!(
            parse("-metadata title=\"My Video\"", &active).unwrap(),
            ["-metadata", "title=My Video"]
        );
    }
}
