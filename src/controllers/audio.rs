use crate::media::inspect_cancellable;

use crate::model::{AppModel, AudioStreamInfo, OutputContainer, VideoFile};
use crate::scan::{ScanState, ScanWorker};

/// Apply the application's container policy after presets and advanced overrides.
pub fn enforce_audio_policy(
    arguments: &mut Vec<String>,
    container: OutputContainer,
    copy_all: bool,
) {
    if copy_all && !container.requires_opus_audio() {
        strip_audio_output_arguments(arguments);
        arguments.retain(|argument| argument != "-an");
        crate::arguments::remove_where(arguments, |argument| {
            [
                "-af",
                "-filter:a",
                "-ar",
                "-vbr",
                "-application",
                "-mapping_family",
            ]
            .iter()
            .any(|option| crate::arguments::matches_scope(argument, option))
        });
        ensure_all_audio_mapped(arguments);
        arguments.extend(["-c:a".to_owned(), "copy".to_owned()]);
        return;
    }
    if !container.requires_opus_audio() {
        return;
    }
    crate::arguments::remove_where(arguments, |argument| {
        ["-c:a", "-codec:a", "-acodec"]
            .iter()
            .any(|option| crate::arguments::matches_scope(argument, option))
    });
    arguments.extend(["-c:a".to_owned(), "libopus".to_owned()]);
    if !arguments
        .iter()
        .any(|argument| crate::arguments::matches_scope(argument, "-b:a") || argument == "-ab")
    {
        arguments.extend([
            "-b:a".to_owned(),
            format!("{}k", AudioCodec::Opus.default_bitrate()),
        ]);
    }
}

fn ensure_all_audio_mapped(arguments: &mut Vec<String>) {
    let maps = crate::arguments::values(arguments, "-map");
    if maps.is_empty() || maps[0].starts_with('-') {
        arguments.splice(0..0, ["-map".to_owned(), "0".to_owned()]);
    }
    let maps = crate::arguments::values(arguments, "-map");
    let mut audio_maps = maps
        .iter()
        .map(|map| map.trim_end_matches('?'))
        .filter(|map| {
            // Typed mappings for other streams cannot change the audio selection.
            let selector = map.trim_start_matches('-');
            !["0:v", "0:V", "0:s", "0:t", "0:d"].iter().any(|kind| {
                selector == *kind
                    || selector
                        .strip_prefix(kind)
                        .is_some_and(|tail| tail.starts_with(':'))
            })
        });
    if matches!(audio_maps.next(), Some("0" | "0:a")) && audio_maps.next().is_none() {
        return;
    }
    if !maps.ends_with(&["-0:a?", "0:a?"]) {
        arguments.extend(["-map", "-0:a?", "-map", "0:a?"].map(str::to_owned));
    }
}

pub struct AudioController {
    history: super::TrackHistory<AudioStreamInfo, AudioTrackSettings>,
    container: OutputContainer,
    pub passthrough_all_audio: bool,
    scan_state: AudioScanState,
    track_settings: Vec<AudioTrackSettings>,
    scan_receiver: Option<ScanWorker<AudioScanResult>>,
}

pub type AudioScanState = ScanState<AudioScanResult>;

#[derive(Clone)]
pub struct AudioScanResult {
    pub total_files: usize,
    pub reference_streams: Vec<AudioStreamInfo>,
    pub mismatches: Vec<AudioMismatch>,
}

#[derive(Clone)]
pub struct AudioMismatch {
    pub file_name: String,
    pub streams: Vec<AudioStreamInfo>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    Passthrough,
    Aac,
    Eac3,
    Ac3,
    Opus,
    Flac,
}

impl AudioCodec {
    pub fn available(container: OutputContainer) -> &'static [Self] {
        if container.requires_opus_audio() {
            &[Self::Opus]
        } else {
            &Self::ALL
        }
    }
    pub fn bitrates_for_channels(self, channels: u32) -> &'static [u32] {
        let values = self.bitrate_options();
        if self == Self::Opus {
            &values[..values.partition_point(|value| *value <= channels.max(1).saturating_mul(256))]
        } else {
            values
        }
    }

    pub const ALL: [Self; 6] = [
        Self::Passthrough,
        Self::Aac,
        Self::Eac3,
        Self::Ac3,
        Self::Opus,
        Self::Flac,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Passthrough => "Passthrough",
            Self::Aac => "AAC",
            Self::Eac3 => "E-AC-3",
            Self::Ac3 => "AC-3",
            Self::Opus => "Opus",
            Self::Flac => "FLAC",
        }
    }

    pub fn uses_bitrate(self) -> bool {
        !matches!(self, Self::Passthrough | Self::Flac)
    }

    pub fn bitrate_options(self) -> &'static [u32] {
        match self {
            Self::Aac => &[112, 128, 160, 192, 224, 256, 320, 384, 512],
            Self::Eac3 => &[192, 256, 384, 448, 512, 576, 640, 768, 1_024],
            Self::Ac3 => &[192, 256, 384, 448, 512, 576, 640],
            Self::Opus => &[
                6, 8, 12, 16, 20, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192,
                224, 256, 288, 320, 352, 384, 448, 480, 510, 512, 576, 640, 768, 896, 1024, 1280,
                1536, 1792, 2048,
            ],
            Self::Passthrough | Self::Flac => &[],
        }
    }

    pub fn default_bitrate(self) -> u32 {
        match self {
            Self::Aac => 256,
            Self::Eac3 | Self::Ac3 => 640,
            Self::Opus => 192,
            Self::Passthrough | Self::Flac => 0,
        }
    }

    pub fn ffmpeg_encoder(self) -> &'static str {
        match self {
            Self::Passthrough => "copy",
            Self::Aac => "aac",
            Self::Eac3 => "eac3",
            Self::Ac3 => "ac3",
            Self::Opus => "libopus",
            Self::Flac => "flac",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioChannels {
    Original,
    Stereo,
    Surround51,
    Mono,
}

impl AudioChannels {
    pub const ALL: [Self; 4] = [Self::Original, Self::Stereo, Self::Surround51, Self::Mono];

    pub fn label(self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::Stereo => "Stereo (2.0)",
            Self::Surround51 => "5.1 Surround",
            Self::Mono => "Mono (1.0)",
        }
    }

    pub fn channel_count(self) -> Option<u32> {
        match self {
            Self::Original => None,
            Self::Stereo => Some(2),
            Self::Surround51 => Some(6),
            Self::Mono => Some(1),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AudioTrackSettings {
    pub selected: bool,
    pub codec: AudioCodec,
    pub bitrate_kbps: u32,
    pub channels: AudioChannels,
    webm_bitrate_kbps: u32,
}

impl AudioTrackSettings {
    pub fn for_container(mut self, container: OutputContainer) -> Self {
        if container.requires_opus_audio() && self.codec != AudioCodec::Opus {
            self.codec = AudioCodec::Opus;
            self.bitrate_kbps = self.webm_bitrate_kbps;
        }
        self
    }

    pub fn store_edits(&mut self, edited: Self, container: OutputContainer) {
        if container.requires_opus_audio() && self.codec != AudioCodec::Opus {
            self.selected = edited.selected;
            self.channels = edited.channels;
            self.webm_bitrate_kbps = edited.bitrate_kbps;
        } else {
            *self = edited;
        }
    }

    pub fn normalize_bitrate(&mut self, source_channels: Option<u32>) {
        if self.codec == AudioCodec::Opus {
            let channels = self
                .channels
                .channel_count()
                .or(source_channels)
                .unwrap_or(2);
            let maximum = *self.codec.bitrates_for_channels(channels).last().unwrap();
            self.bitrate_kbps = self.bitrate_kbps.clamp(6, maximum);
        }
    }
}

impl Default for AudioTrackSettings {
    fn default() -> Self {
        Self {
            selected: true,
            codec: AudioCodec::Passthrough,
            bitrate_kbps: 0,
            channels: AudioChannels::Original,
            webm_bitrate_kbps: AudioCodec::Opus.default_bitrate(),
        }
    }
}

impl Default for AudioController {
    fn default() -> Self {
        Self {
            container: OutputContainer::Mkv,
            history: Default::default(),
            passthrough_all_audio: true,
            scan_state: AudioScanState::Idle,
            track_settings: Vec::new(),
            scan_receiver: None,
        }
    }
}

impl AudioController {
    pub fn sync_container(&mut self, model: &AppModel) {
        let was_copying = self.copies_all_audio();
        self.container = model.output_container;
        if was_copying != self.copies_all_audio() {
            self.update_passthrough(model);
        }
    }

    pub fn copies_all_audio(&self) -> bool {
        self.passthrough_all_audio && !self.container.requires_opus_audio()
    }

    pub fn unavailable_choices(&self) -> impl Iterator<Item = &AudioStreamInfo> {
        self.history
            .unavailable
            .iter()
            .filter_map(|(track, settings)| {
                (*settings != AudioTrackSettings::default()).then_some(track)
            })
    }

    pub fn mapping_reference(&self) -> Result<Option<Vec<AudioStreamInfo>>, String> {
        if self.copies_all_audio() {
            return Ok(None);
        }
        match &self.scan_state {
            AudioScanState::Failed(error) => Err(error.clone()),
            AudioScanState::Complete(result)
                if result.total_files > 0 && result.mismatches.is_empty() =>
            {
                Ok(Some(result.reference_streams.clone()))
            }
            AudioScanState::Complete(_) => {
                Err("Resolve the audio track mismatches before encoding.".to_owned())
            }
            _ => Err("Wait for audio inspection to finish before encoding.".to_owned()),
        }
    }
    pub fn is_scanning(&self) -> bool {
        self.scan_receiver.is_some()
    }

    pub fn update_passthrough(&mut self, model: &AppModel) {
        if self.copies_all_audio() {
            self.scan_receiver = None;
            self.scan_state = AudioScanState::Idle;
        } else if !model.folder_loading {
            self.start_audio_scan(&model.video_files);
        }
    }

    pub fn refresh_for_folder(&mut self, model: &AppModel) {
        self.scan_receiver = None;
        self.scan_state = AudioScanState::Idle;
        if model.folder_loading {
            self.history = Default::default();
            self.track_settings.clear();
        } else if !self.copies_all_audio() {
            self.start_audio_scan(&model.video_files);
        }
    }

    pub fn poll_scan(&mut self) {
        if ScanWorker::poll(&mut self.scan_receiver, &mut self.scan_state)
            && let ScanState::Complete(result) = &self.scan_state
            && result.mismatches.is_empty()
        {
            self.history.reconcile(
                &mut self.track_settings,
                &result.reference_streams,
                crate::media::matching_audio_tracks,
            );
        }
    }

    pub fn view_parts(&mut self) -> (&AudioScanState, &mut [AudioTrackSettings]) {
        (&self.scan_state, &mut self.track_settings)
    }

    pub fn apply_ffmpeg_args(&self, mut arguments: Vec<String>) -> Vec<String> {
        let AudioScanState::Complete(result) = &self.scan_state else {
            return arguments;
        };
        if self.copies_all_audio() || !result.mismatches.is_empty() {
            return arguments;
        }

        strip_audio_output_arguments(&mut arguments);
        arguments.push("-map".to_owned());
        arguments.push("-0:a".to_owned());
        let mut output_track_index = 0;
        for (source_track_index, settings) in self.track_settings.iter().enumerate() {
            let mut settings = settings.for_container(self.container);
            settings.normalize_bitrate(
                result
                    .reference_streams
                    .get(source_track_index)
                    .and_then(|stream| stream.channels),
            );
            if !settings.selected {
                continue;
            }

            arguments.push("-map".to_owned());
            arguments.push(format!("0:a:{source_track_index}?"));
            arguments.push(format!("-c:a:{output_track_index}"));
            arguments.push(settings.codec.ffmpeg_encoder().to_owned());
            if settings.codec.uses_bitrate() {
                arguments.push(format!("-b:a:{output_track_index}"));
                arguments.push(format!("{}k", settings.bitrate_kbps));
            }
            let channels_to_apply = match settings.channels.channel_count() {
                Some(channels) => Some(channels),
                None if settings.codec == AudioCodec::Opus
                    && result
                        .reference_streams
                        .get(source_track_index)
                        .and_then(|stream| stream.channels)
                        == Some(6) =>
                {
                    Some(6)
                }
                None => None,
            };
            if settings.codec != AudioCodec::Passthrough
                && let Some(channels) = channels_to_apply
            {
                arguments.push(format!("-ac:a:{output_track_index}"));
                arguments.push(channels.to_string());
            }
            output_track_index += 1;
        }
        arguments
    }

    fn start_audio_scan(&mut self, video_files: &[VideoFile]) {
        let worker = ScanWorker::start(
            video_files,
            |file, cancel| {
                (
                    file.name.clone(),
                    inspect_cancellable(&file.path, cancel)
                        .map(|info| info.info.audio_streams.clone()),
                )
            },
            |files| {
                let total_files = files.len();
                let mut reference_streams: Option<Vec<AudioStreamInfo>> = None;
                let mut mismatches = Vec::new();
                for (file_name, result) in files {
                    match result {
                        Ok(streams) => {
                            if let Some(reference) = &reference_streams {
                                if !matching_stream_codecs(reference, &streams) {
                                    mismatches.push(AudioMismatch {
                                        file_name,
                                        streams,
                                        error: None,
                                    });
                                }
                            } else {
                                reference_streams = Some(streams);
                            }
                        }
                        Err(error) => mismatches.push(AudioMismatch {
                            file_name,
                            streams: Vec::new(),
                            error: Some(error),
                        }),
                    }
                }
                AudioScanResult {
                    total_files,
                    reference_streams: reference_streams.unwrap_or_default(),
                    mismatches,
                }
            },
        );
        self.scan_state = worker.initial_state();
        self.scan_receiver = Some(worker);
    }
}

fn strip_audio_output_arguments(arguments: &mut Vec<String>) {
    crate::arguments::remove_where(arguments, |argument| {
        ["-c:a", "-codec:a", "-b:a", "-ac", "-acodec", "-ab"]
            .iter()
            .any(|option| crate::arguments::matches_scope(argument, option))
    });
}

fn matching_stream_codecs(first: &[AudioStreamInfo], second: &[AudioStreamInfo]) -> bool {
    first.len() == second.len() && crate::media::resolve_audio_tracks(first, second).is_ok()
}

#[cfg(test)]
mod tests {
    use super::{
        AudioChannels, AudioCodec, AudioController, AudioScanResult, AudioScanState,
        AudioTrackSettings,
    };
    use crate::model::{AudioStreamInfo, OutputContainer};

    #[test]
    fn webm_switches_existing_tracks_to_opus_and_preserves_choices() {
        let mut model = crate::test_support::model();
        model.output_container = OutputContainer::Webm;
        let mut controller = AudioController {
            passthrough_all_audio: false,
            track_settings: vec![
                AudioTrackSettings {
                    selected: false,
                    codec: AudioCodec::Aac,
                    bitrate_kbps: 320,
                    channels: AudioChannels::Mono,
                    ..Default::default()
                },
                AudioTrackSettings {
                    codec: AudioCodec::Opus,
                    bitrate_kbps: 384,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        controller.sync_container(&model);
        assert!(
            controller
                .track_settings
                .iter()
                .all(|track| track.for_container(model.output_container).codec == AudioCodec::Opus)
        );
        assert_eq!(
            controller.track_settings[0]
                .for_container(model.output_container)
                .bitrate_kbps,
            192
        );
        assert!(!controller.track_settings[0].selected);
        assert_eq!(controller.track_settings[0].channels, AudioChannels::Mono);
        assert_eq!(controller.track_settings[1].bitrate_kbps, 384);
        assert!(AudioCodec::available(model.output_container) == [AudioCodec::Opus]);
        model.output_container = OutputContainer::Mkv;
        controller.sync_container(&model);
        assert_eq!(
            AudioCodec::available(model.output_container).len(),
            AudioCodec::ALL.len()
        );
        assert_eq!(controller.track_settings[1].bitrate_kbps, 384);
    }

    #[test]
    fn webm_disables_passthrough_without_waiting_for_the_audio_tab() {
        let mut model = crate::test_support::model();
        model.output_container = OutputContainer::Webm;
        model.folder_loading = true;
        let mut controller = AudioController::default();
        controller.sync_container(&model);
        assert!(!controller.copies_all_audio());
        assert!(controller.mapping_reference().is_err());
        model.output_container = OutputContainer::Mp4;
        controller.sync_container(&model);
        assert!(controller.copies_all_audio());
        assert!(controller.mapping_reference().unwrap().is_none());
    }

    #[test]
    fn copy_all_overrides_legacy_opus_settings_and_advanced_audio_options() {
        for container in [OutputContainer::Mkv, OutputContainer::Mp4] {
            let mut args = [
                "-map",
                "0:v",
                "-map",
                "0:a:0?",
                "-c:v",
                "libsvtav1",
                "-codec:a:0",
                "libopus",
                "-b:a:0",
                "128k",
                "-vbr",
                "on",
                "-ac:a:0",
                "2",
                "-af",
                "volume=2",
                "-an",
            ]
            .map(str::to_owned)
            .to_vec();
            super::enforce_audio_policy(&mut args, container, true);
            assert_eq!(
                args,
                [
                    "-map",
                    "0:v",
                    "-map",
                    "0:a:0?",
                    "-c:v",
                    "libsvtav1",
                    "-map",
                    "-0:a?",
                    "-map",
                    "0:a?",
                    "-c:a",
                    "copy"
                ]
            );
        }
    }

    #[test]
    fn opus_rates_follow_output_channels_and_clamp_after_downmixing() {
        assert_eq!(AudioCodec::Opus.bitrates_for_channels(1).last(), Some(&256));
        assert_eq!(AudioCodec::Opus.bitrates_for_channels(2).last(), Some(&512));
        assert_eq!(
            AudioCodec::Opus.bitrates_for_channels(6).last(),
            Some(&1536)
        );
        assert_eq!(
            AudioCodec::Opus.bitrates_for_channels(8).last(),
            Some(&2048)
        );
        let mut settings = AudioTrackSettings {
            codec: AudioCodec::Opus,
            bitrate_kbps: 1536,
            ..Default::default()
        };
        settings.normalize_bitrate(Some(6));
        assert_eq!(settings.bitrate_kbps, 1536);
        settings.channels = AudioChannels::Stereo;
        settings.normalize_bitrate(Some(6));
        assert_eq!(settings.bitrate_kbps, 512);
        settings.channels = AudioChannels::Mono;
        settings.normalize_bitrate(Some(6));
        assert_eq!(settings.bitrate_kbps, 256);
    }

    #[test]
    fn webm_policy_overrides_audio_codecs_but_retains_mapping_and_bitrate() {
        let mut args: Vec<String> = [
            "-map",
            "0:a:1",
            "-c:a",
            "copy",
            "-codec:a:0",
            "aac",
            "-acodec",
            "ac3",
            "-b:a:0",
            "384k",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let original = args.clone();
        super::enforce_audio_policy(&mut args, OutputContainer::Mkv, false);
        assert_eq!(args, original);
        super::enforce_audio_policy(&mut args, OutputContainer::Webm, false);
        assert_eq!(args, ["-map", "0:a:1", "-b:a:0", "384k", "-c:a", "libopus"]);
        let once = args.clone();
        super::enforce_audio_policy(&mut args, OutputContainer::Webm, false);
        assert_eq!(args, once);
        let mut defaults = Vec::new();
        super::enforce_audio_policy(&mut defaults, OutputContainer::Webm, false);
        assert_eq!(defaults, ["-c:a", "libopus", "-b:a", "192k"]);
    }

    #[test]
    fn excludes_unselected_audio_tracks_from_the_ffmpeg_mapping() {
        let controller = AudioController {
            container: OutputContainer::Mkv,
            passthrough_all_audio: false,
            scan_state: AudioScanState::Complete(AudioScanResult {
                total_files: 1,
                reference_streams: Vec::new(),
                mismatches: Vec::new(),
            }),
            track_settings: vec![
                AudioTrackSettings {
                    selected: false,
                    codec: AudioCodec::Passthrough,
                    bitrate_kbps: 0,
                    channels: AudioChannels::Original,
                    ..Default::default()
                },
                AudioTrackSettings {
                    selected: true,
                    codec: AudioCodec::Eac3,
                    bitrate_kbps: 640,
                    channels: AudioChannels::Original,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let arguments = controller.apply_ffmpeg_args(vec![
            "-map".to_owned(),
            "0".to_owned(),
            "-c:a".to_owned(),
            "copy".to_owned(),
        ]);

        assert_eq!(
            arguments,
            vec![
                "-map", "0", "-map", "-0:a", "-map", "0:a:1?", "-c:a:0", "eac3", "-b:a:0", "640k"
            ]
        );
    }

    #[test]
    fn applies_audio_downmix_channels() {
        let controller = AudioController {
            container: OutputContainer::Mkv,
            passthrough_all_audio: false,
            scan_state: AudioScanState::Complete(AudioScanResult {
                total_files: 1,
                reference_streams: Vec::new(),
                mismatches: Vec::new(),
            }),
            track_settings: vec![AudioTrackSettings {
                selected: true,
                codec: AudioCodec::Aac,
                bitrate_kbps: 192,
                channels: AudioChannels::Stereo,
                ..Default::default()
            }],
            ..Default::default()
        };

        let arguments = controller.apply_ffmpeg_args(vec![
            "-map".to_owned(),
            "0".to_owned(),
            "-c:a".to_owned(),
            "copy".to_owned(),
        ]);

        assert_eq!(
            arguments,
            vec![
                "-map", "0", "-map", "-0:a", "-map", "0:a:0?", "-c:a:0", "aac", "-b:a:0", "192k",
                "-ac:a:0", "2"
            ]
        );
    }

    #[test]
    fn maps_6_channel_audio_to_5_1_for_opus_even_when_original_is_selected() {
        let controller = AudioController {
            container: OutputContainer::Mkv,
            passthrough_all_audio: false,
            scan_state: AudioScanState::Complete(AudioScanResult {
                total_files: 1,
                reference_streams: vec![AudioStreamInfo {
                    index: 1,
                    language: Some("eng".to_owned()),
                    codec: "eac3".to_owned(),
                    bitrate: Some(448_000),
                    bitrate_is_estimated: false,
                    channels: Some(6),
                }],
                mismatches: Vec::new(),
            }),
            track_settings: vec![AudioTrackSettings {
                selected: true,
                codec: AudioCodec::Opus,
                bitrate_kbps: 128,
                channels: AudioChannels::Original,
                ..Default::default()
            }],
            ..Default::default()
        };

        let arguments = controller.apply_ffmpeg_args(vec!["-c:a".to_owned(), "copy".to_owned()]);
        assert_eq!(
            arguments,
            vec![
                "-map", "-0:a", "-map", "0:a:0?", "-c:a:0", "libopus", "-b:a:0", "128k", "-ac:a:0",
                "6"
            ]
        );
    }
}
