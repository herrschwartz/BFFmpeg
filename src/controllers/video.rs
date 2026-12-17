use crate::arguments::{
    dictionary_value, set as replace_or_append_argument,
    set_dictionary_value as replace_or_remove_dictionary_value,
    set_optional as replace_or_remove_argument, value as argument_value,
};
pub use crate::media_values::format_clip_time;
use crate::media_values::parse_time as parse_clip_time;
use crate::model::Profile;
use std::ops::RangeInclusive;

const X26X_SPEED_PRESETS: [&str; 10] = [
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
    "placebo",
];

const SVT_AV1_SPEED_PRESETS: [&str; 14] = [
    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13",
];

const X265_TUNES: [VideoTune; 7] = [
    VideoTune::None,
    VideoTune::Animation,
    VideoTune::Grain,
    VideoTune::Psnr,
    VideoTune::Ssim,
    VideoTune::FastDecode,
    VideoTune::ZeroLatency,
];

const X264_TUNES: [VideoTune; 9] = [
    VideoTune::None,
    VideoTune::Film,
    VideoTune::Animation,
    VideoTune::Grain,
    VideoTune::StillImage,
    VideoTune::Psnr,
    VideoTune::Ssim,
    VideoTune::FastDecode,
    VideoTune::ZeroLatency,
];

const SVT_AV1_TUNES: [VideoTune; 4] = [
    VideoTune::None,
    VideoTune::VisualQuality,
    VideoTune::Psnr,
    VideoTune::Ssim,
];

pub struct VideoController {
    settings: Option<VideoSettings>,
    pub retain_current_frame_rate: bool,
    pub target_frame_rate: f64,
    pub clip_enabled: bool,
    pub clip_start: String,
    pub clip_duration: String,
}

impl Default for VideoController {
    fn default() -> Self {
        Self {
            settings: None,
            retain_current_frame_rate: true,
            target_frame_rate: 23.976,
            clip_enabled: false,
            clip_start: "00:00:00".to_owned(),
            clip_duration: "00:00:30".to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClipSettings {
    pub start_seconds: f64,
    pub duration_seconds: f64,
}

#[derive(Clone, Debug)]
pub struct VideoSettings {
    encoder: VideoEncoder,
    pub quality: u8,
    pub speed: u8,
    pub tune: VideoTune,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoEncoder {
    Libx265,
    HevcNvenc,
    Libx264,
    LibsvtAv1,
    Av1Nvenc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoTune {
    None,
    VisualQuality,
    Film,
    Animation,
    Grain,
    StillImage,
    Psnr,
    Ssim,
    FastDecode,
    ZeroLatency,
}

impl VideoTune {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::VisualQuality => "Visual quality (VQ)",
            Self::Film => "Film",
            Self::Animation => "Animation",
            Self::Grain => "Grain",
            Self::StillImage => "Still image",
            Self::Psnr => "PSNR",
            Self::Ssim => "SSIM",
            Self::FastDecode => "Fast decode",
            Self::ZeroLatency => "Zero latency",
        }
    }

    fn ffmpeg_name(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::VisualQuality => None,
            Self::Film => Some("film"),
            Self::Animation => Some("animation"),
            Self::Grain => Some("grain"),
            Self::StillImage => Some("stillimage"),
            Self::Psnr => Some("psnr"),
            Self::Ssim => Some("ssim"),
            Self::FastDecode => Some("fastdecode"),
            Self::ZeroLatency => Some("zerolatency"),
        }
    }

    fn from_ffmpeg_name(value: &str) -> Option<Self> {
        match value {
            "film" => Some(Self::Film),
            "animation" => Some(Self::Animation),
            "grain" => Some(Self::Grain),
            "stillimage" => Some(Self::StillImage),
            "psnr" => Some(Self::Psnr),
            "ssim" => Some(Self::Ssim),
            "fastdecode" => Some(Self::FastDecode),
            "zerolatency" => Some(Self::ZeroLatency),
            _ => None,
        }
    }

    fn svt_av1_value(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::VisualQuality => Some("0"),
            Self::Psnr => Some("1"),
            Self::Ssim => Some("2"),
            _ => None,
        }
    }

    fn from_svt_av1_value(value: &str) -> Option<Self> {
        match value {
            "0" => Some(Self::VisualQuality),
            "1" => Some(Self::Psnr),
            "2" => Some(Self::Ssim),
            _ => None,
        }
    }
}

impl VideoController {
    pub fn load_profile(&mut self, profile: &Profile) {
        self.settings = VideoSettings::from_profile(profile);
    }

    pub fn settings_mut(&mut self) -> Option<&mut VideoSettings> {
        self.settings.as_mut()
    }

    pub fn clip_settings(&self) -> Result<Option<ClipSettings>, String> {
        if !self.clip_enabled {
            return Ok(None);
        }
        let start_seconds = parse_clip_time(&self.clip_start)
            .ok_or_else(|| "Enter a valid clip start time, such as 00:01:30.500.".to_owned())?;
        let duration_seconds = parse_clip_time(&self.clip_duration)
            .filter(|duration| *duration > 0.0)
            .ok_or_else(|| "Enter a clip duration greater than zero.".to_owned())?;
        Ok(Some(ClipSettings {
            start_seconds,
            duration_seconds,
        }))
    }

    pub fn effective_ffmpeg_args(&self, profile: &Profile) -> Vec<String> {
        let mut arguments = profile.ffmpeg_args.clone();
        crate::arguments::merge_svt_params(&mut arguments);
        if let Some(settings) = &self.settings {
            replace_or_append_argument(
                &mut arguments,
                settings.quality_argument(),
                settings.quality.to_string(),
            );
            replace_or_append_argument(
                &mut arguments,
                "-preset",
                settings.speed_argument().to_owned(),
            );
            match settings.encoder {
                VideoEncoder::LibsvtAv1 => {
                    // Preserve custom tune values the Video tab cannot represent.
                    let original = dictionary_value(&profile.ffmpeg_args, "-svtav1-params", "tune");
                    let custom = original.filter(|value| VideoTune::from_svt_av1_value(value).is_none());
                    replace_or_remove_dictionary_value(
                        &mut arguments,
                        "-svtav1-params",
                        "tune",
                        settings.tune.svt_av1_value().or(custom),
                    );
                }
                _ => {
                    replace_or_remove_argument(&mut arguments, "-tune", settings.tune.ffmpeg_name())
                }
            }
        }
        strip_frame_rate_arguments(&mut arguments);
        if !self.retain_current_frame_rate {
            arguments.push("-r".to_owned());
            arguments.push(frame_rate_argument(self.target_frame_rate));
            arguments.push("-fps_mode".to_owned());
            arguments.push("cfr".to_owned());
        }
        arguments
    }
}

impl VideoSettings {
    fn from_profile(profile: &Profile) -> Option<Self> {
        let encoder = match argument_value(&profile.ffmpeg_args, "-c:v")? {
            "libx265" => VideoEncoder::Libx265,
            "hevc_nvenc" => VideoEncoder::HevcNvenc,
            "libx264" => VideoEncoder::Libx264,
            "libsvtav1" => VideoEncoder::LibsvtAv1,
            "av1_nvenc" => VideoEncoder::Av1Nvenc,
            _ => return None,
        };

        let quality_argument = match encoder {
            VideoEncoder::Libx265 | VideoEncoder::Libx264 | VideoEncoder::LibsvtAv1 => "-crf",
            VideoEncoder::HevcNvenc | VideoEncoder::Av1Nvenc => "-cq",
        };
        let quality = argument_value(&profile.ffmpeg_args, quality_argument)
            .and_then(|value| value.parse::<u8>().ok())
            .filter(|value| (0..=encoder.quality_max()).contains(value))
            .unwrap_or(match encoder {
                VideoEncoder::LibsvtAv1 => 32,
                _ => 23,
            });
        let speed = match encoder {
            VideoEncoder::Libx265 | VideoEncoder::Libx264 => {
                argument_value(&profile.ffmpeg_args, "-preset")
                    .and_then(|value| {
                        X26X_SPEED_PRESETS
                            .iter()
                            .position(|preset| preset == &value)
                    })
                    .map(|index| index as u8)
                    .unwrap_or(5)
            }
            VideoEncoder::HevcNvenc | VideoEncoder::Av1Nvenc => {
                argument_value(&profile.ffmpeg_args, "-preset")
                    .and_then(|value| value.strip_prefix('p'))
                    .and_then(|value| value.parse::<u8>().ok())
                    .filter(|value| (1..=7).contains(value))
                    .unwrap_or(4)
            }
            VideoEncoder::LibsvtAv1 => argument_value(&profile.ffmpeg_args, "-preset")
                .and_then(|value| value.parse::<u8>().ok())
                .filter(|value| (0..=13).contains(value))
                .unwrap_or(6),
        };
        let tune = match encoder {
            VideoEncoder::LibsvtAv1 => {
                dictionary_value(&profile.ffmpeg_args, "-svtav1-params", "tune")
                    .and_then(VideoTune::from_svt_av1_value)
            }
            _ => {
                argument_value(&profile.ffmpeg_args, "-tune").and_then(VideoTune::from_ffmpeg_name)
            }
        };
        let tune = tune
            .filter(|tune| encoder.tune_options().contains(tune))
            .unwrap_or(VideoTune::None);

        Some(Self {
            encoder,
            quality,
            speed,
            tune,
        })
    }

    pub fn encoder_label(&self) -> &'static str {
        match self.encoder {
            VideoEncoder::Libx265 => "H.265 / x265 (software)",
            VideoEncoder::HevcNvenc => "H.265 / NVENC (hardware)",
            VideoEncoder::Libx264 => "H.264 / x264 (software)",
            VideoEncoder::LibsvtAv1 => "AV1 / SVT-AV1 (software)",
            VideoEncoder::Av1Nvenc => "AV1 / NVENC (hardware)",
        }
    }

    pub fn quality_label(&self) -> &'static str {
        match self.encoder {
            VideoEncoder::Libx265 | VideoEncoder::Libx264 | VideoEncoder::LibsvtAv1 => {
                "Quality (CRF)"
            }
            VideoEncoder::HevcNvenc | VideoEncoder::Av1Nvenc => "Quality (CQ)",
        }
    }

    pub fn quality_range(&self) -> RangeInclusive<u8> {
        0..=self.encoder.quality_max()
    }

    pub fn speed_range(&self) -> RangeInclusive<u8> {
        match self.encoder {
            VideoEncoder::Libx265 | VideoEncoder::Libx264 => 0..=9,
            VideoEncoder::HevcNvenc | VideoEncoder::Av1Nvenc => 1..=7,
            VideoEncoder::LibsvtAv1 => 0..=13,
        }
    }

    pub fn speed_label(&self) -> &'static str {
        match self.encoder {
            VideoEncoder::Libx265 | VideoEncoder::Libx264 => {
                X26X_SPEED_PRESETS[self.speed as usize]
            }
            VideoEncoder::HevcNvenc | VideoEncoder::Av1Nvenc => match self.speed {
                1 => "p1 (fastest)",
                2 => "p2",
                3 => "p3",
                4 => "p4",
                5 => "p5",
                6 => "p6",
                7 => "p7 (slowest / highest quality)",
                _ => "p4",
            },
            VideoEncoder::LibsvtAv1 => SVT_AV1_SPEED_PRESETS[self.speed as usize],
        }
    }

    pub fn speed_left_label(&self) -> &'static str {
        match self.encoder {
            VideoEncoder::LibsvtAv1 => "Slower / higher quality",
            _ => "Faster",
        }
    }

    pub fn speed_right_label(&self) -> &'static str {
        match self.encoder {
            VideoEncoder::LibsvtAv1 => "Faster",
            _ => "Slower / higher quality",
        }
    }

    pub fn tune_options(&self) -> &'static [VideoTune] {
        self.encoder.tune_options()
    }

    pub fn supports_tunes(&self) -> bool {
        !self.tune_options().is_empty()
    }

    fn quality_argument(&self) -> &'static str {
        match self.encoder {
            VideoEncoder::Libx265 | VideoEncoder::Libx264 | VideoEncoder::LibsvtAv1 => "-crf",
            VideoEncoder::HevcNvenc | VideoEncoder::Av1Nvenc => "-cq",
        }
    }

    fn speed_argument(&self) -> &'static str {
        match self.encoder {
            VideoEncoder::Libx265 | VideoEncoder::Libx264 => {
                X26X_SPEED_PRESETS[self.speed as usize]
            }
            VideoEncoder::HevcNvenc | VideoEncoder::Av1Nvenc => match self.speed {
                1 => "p1",
                2 => "p2",
                3 => "p3",
                4 => "p4",
                5 => "p5",
                6 => "p6",
                7 => "p7",
                _ => "p4",
            },
            VideoEncoder::LibsvtAv1 => SVT_AV1_SPEED_PRESETS[self.speed as usize],
        }
    }
}

impl VideoEncoder {
    fn quality_max(self) -> u8 {
        match self {
            Self::LibsvtAv1 => 63,
            _ => 51,
        }
    }

    fn tune_options(self) -> &'static [VideoTune] {
        match self {
            Self::Libx265 => &X265_TUNES,
            Self::Libx264 => &X264_TUNES,
            Self::LibsvtAv1 => &SVT_AV1_TUNES,
            Self::HevcNvenc | Self::Av1Nvenc => &[],
        }
    }
}

fn strip_frame_rate_arguments(arguments: &mut Vec<String>) {
    crate::arguments::remove_where(arguments, |argument| {
        ["-r", "-fps_mode"]
            .iter()
            .any(|option| crate::arguments::matches_scope(argument, option))
    });
}

fn frame_rate_argument(frame_rate: f64) -> String {
    const STANDARD_RATES: [(f64, &str); 3] = [
        (24_000.0 / 1_001.0, "24000/1001"),
        (30_000.0 / 1_001.0, "30000/1001"),
        (60_000.0 / 1_001.0, "60000/1001"),
    ];
    let frame_rate = if frame_rate.is_finite() && (1.0..=240.0).contains(&frame_rate) {
        frame_rate
    } else {
        24_000.0 / 1_001.0
    };
    if let Some((_, argument)) = STANDARD_RATES
        .iter()
        .find(|(standard, _)| (frame_rate - standard).abs() < 0.001)
    {
        return (*argument).to_owned();
    }

    let formatted = format!("{frame_rate:.3}");
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::{
        VideoController, VideoEncoder, VideoSettings, VideoTune, argument_value, dictionary_value,
        format_clip_time, parse_clip_time,
    };
    use crate::model::Profile;

    #[test]
    fn loads_nvenc_quality_and_speed_from_a_profile() {
        let profile = Profile {
            ffmpeg_args: ["-c:v", "hevc_nvenc", "-preset", "p7", "-cq", "23"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        };

        let settings = VideoSettings::from_profile(&profile).expect("H.265 settings");

        assert!(matches!(settings.encoder, VideoEncoder::HevcNvenc));
        assert_eq!(settings.quality, 23);
        assert_eq!(settings.speed, 7);
    }

    #[test]
    fn bundled_av1_presets_retain_encoder_quality_and_speed_in_the_editor() {
        let config: crate::model::Config =
            serde_json::from_str(include_str!("../../config.json")).unwrap();
        for (name, encoder, speed, quality_option, quality) in [
            ("AV1 SVT 10bit Fast", "libsvtav1", "8", "-crf", "34"),
            ("AV1 SVT 10bit Balanced", "libsvtav1", "6", "-crf", "28"),
            ("AV1 SVT 10bit Film", "libsvtav1", "4", "-crf", "20"),
            ("AV1 SVT 10bit HDR", "libsvtav1", "4", "-crf", "22"),
            ("AV1 NVENC 10bit Fast", "av1_nvenc", "p3", "-cq", "32"),
            ("AV1 NVENC 10bit Balanced", "av1_nvenc", "p5", "-cq", "28"),
            (
                "AV1 NVENC 10bit High Quality",
                "av1_nvenc",
                "p7",
                "-cq",
                "24",
            ),
        ] {
            let profile = &config.profiles[name];
            let mut controller = VideoController::default();
            controller.load_profile(profile);
            assert!(controller.settings_mut().is_some(), "{name}");
            let args = controller.effective_ffmpeg_args(profile);
            assert_eq!(argument_value(&args, "-c:v"), Some(encoder), "{name}");
            assert_eq!(argument_value(&args, "-preset"), Some(speed), "{name}");
            assert_eq!(
                argument_value(&args, quality_option),
                Some(quality),
                "{name}"
            );
            assert_eq!(argument_value(&args, "-c:a"), Some("copy"), "{name}");
            if name == "AV1 SVT 10bit Film" {
                assert_eq!(
                    dictionary_value(&args, "-svtav1-params", "film-grain"),
                    Some("8"),
                    "{name}"
                );
            }
            if name == "AV1 SVT 10bit HDR" {
                assert_eq!(argument_value(&args, "-pix_fmt"), Some("yuv420p10le"), "{name}");
                assert_eq!(
                    argument_value(&args, "-color_primaries"),
                    Some("bt2020"),
                    "{name}"
                );
                assert_eq!(
                    argument_value(&args, "-color_trc"),
                    Some("smpte2084"),
                    "{name}"
                );
                assert_eq!(
                    argument_value(&args, "-colorspace"),
                    Some("bt2020nc"),
                    "{name}"
                );
                assert_eq!(argument_value(&args, "-color_range"), Some("tv"), "{name}");
                for (key, expected) in [
                    ("enable-qm", "1"),
                    ("qm-min", "0"),
                    ("qm-max", "15"),
                    ("enable-variance-boost", "1"),
                    ("variance-boost-strength", "2"),
                    ("variance-octile", "6"),
                    ("luminance-qp-bias", "10"),
                    ("sharpness", "1"),
                    ("tune", "0"),
                ] {
                    assert_eq!(
                        dictionary_value(&args, "-svtav1-params", key),
                        Some(expected),
                        "{name} {key}"
                    );
                }
            }
        }
    }

    #[test]
    fn loads_an_x264_tune_from_a_profile() {
        let profile = Profile {
            ffmpeg_args: [
                "-c:v", "libx264", "-preset", "veryslow", "-crf", "16", "-tune", "film",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        };

        let settings = VideoSettings::from_profile(&profile).expect("H.264 settings");

        assert!(matches!(settings.encoder, VideoEncoder::Libx264));
        assert_eq!(settings.quality, 16);
        assert_eq!(settings.speed, 8);
        assert_eq!(settings.tune, VideoTune::Film);
    }

    #[test]
    fn loads_and_updates_svt_av1_settings() {
        let profile = Profile {
            ffmpeg_args: [
                "-c:v",
                "libsvtav1",
                "-preset",
                "6",
                "-crf",
                "32",
                "-svtav1-params",
                "film-grain=8:tune=0",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        };
        let mut controller = VideoController::default();
        controller.load_profile(&profile);
        let settings = controller.settings_mut().expect("AV1 settings");
        assert!(matches!(settings.encoder, VideoEncoder::LibsvtAv1));
        assert_eq!(settings.quality, 32);
        assert_eq!(settings.speed, 6);
        assert_eq!(settings.tune, VideoTune::VisualQuality);
        settings.quality = 35;
        settings.speed = 8;
        settings.tune = VideoTune::Ssim;

        let arguments = controller.effective_ffmpeg_args(&profile);
        assert_eq!(argument_value(&arguments, "-crf"), Some("35"));
        assert_eq!(argument_value(&arguments, "-preset"), Some("8"));
        assert_eq!(
            dictionary_value(&arguments, "-svtav1-params", "film-grain"),
            Some("8")
        );
        assert_eq!(
            dictionary_value(&arguments, "-svtav1-params", "tune"),
            Some("2")
        );
    }

    #[test]
    fn applies_a_fractional_constant_output_frame_rate() {
        let profile = Profile {
            ffmpeg_args: ["-c:v", "libsvtav1", "-r", "24", "-fps_mode", "vfr"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        };
        let mut controller = VideoController::default();
        controller.load_profile(&profile);
        controller.retain_current_frame_rate = false;
        controller.target_frame_rate = 30_000.0 / 1_001.0;

        let arguments = controller.effective_ffmpeg_args(&profile);

        assert_eq!(argument_value(&arguments, "-r"), Some("30000/1001"));
        assert_eq!(argument_value(&arguments, "-fps_mode"), Some("cfr"));
        assert_eq!(
            arguments
                .iter()
                .filter(|argument| *argument == "-r")
                .count(),
            1
        );
    }

    #[test]
    fn parses_and_formats_clip_timecodes() {
        assert_eq!(parse_clip_time("90.5"), Some(90.5));
        assert_eq!(parse_clip_time("01:30.500"), Some(90.5));
        assert_eq!(parse_clip_time("01:02:03.250"), Some(3_723.25));
        assert_eq!(parse_clip_time("00:60"), None);
        assert_eq!(format_clip_time(3_723.25), "01:02:03.250");
        assert_eq!(format_clip_time(59.9996), "00:01:00");
    }

    #[test]
    fn validates_enabled_clip_settings() {
        let mut controller = VideoController::default();
        assert_eq!(controller.clip_settings().expect("disabled clip"), None);
        controller.clip_enabled = true;
        controller.clip_start = "00:10".to_owned();
        controller.clip_duration = "00:00:20.5".to_owned();

        let clip = controller
            .clip_settings()
            .expect("valid clip")
            .expect("enabled clip");
        assert_eq!(clip.start_seconds, 10.0);
        assert_eq!(clip.duration_seconds, 20.5);
    }
}
