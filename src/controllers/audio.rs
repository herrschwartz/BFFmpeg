use crate::media::inspect_cancellable;

use crate::model::{AppModel, AudioStreamInfo, VideoFile};
use crate::scan::{ScanState, ScanWorker};

pub struct AudioController {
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
            Self::Opus => &[80, 96, 128, 160, 192, 256, 320, 384, 512],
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
}

impl Default for AudioTrackSettings {
    fn default() -> Self {
        Self {
            selected: true,
            codec: AudioCodec::Passthrough,
            bitrate_kbps: 0,
            channels: AudioChannels::Original,
        }
    }
}

impl Default for AudioController {
    fn default() -> Self {
        Self {
            passthrough_all_audio: true,
            scan_state: AudioScanState::Idle,
            track_settings: Vec::new(),
            scan_receiver: None,
        }
    }
}

impl AudioController {
    pub fn mapping_reference(&self) -> Result<Option<Vec<AudioStreamInfo>>, String> {
        if self.passthrough_all_audio {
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
        if self.passthrough_all_audio {
            self.scan_receiver = None;
            self.scan_state = AudioScanState::Idle;
            self.track_settings.clear();
        } else {
            self.start_audio_scan(&model.video_files);
        }
    }

    pub fn refresh_for_folder(&mut self, model: &AppModel) {
        self.scan_receiver = None;
        self.scan_state = AudioScanState::Idle;
        self.track_settings.clear();

        if !self.passthrough_all_audio && !model.folder_loading {
            self.start_audio_scan(&model.video_files);
        }
    }

    pub fn poll_scan(&mut self) {
        if ScanWorker::poll(&mut self.scan_receiver, &mut self.scan_state) {
            self.track_settings = if let ScanState::Complete(result) = &self.scan_state {
                vec![AudioTrackSettings::default(); result.reference_streams.len()]
            } else {
                Vec::new()
            };
        }
    }

    pub fn view_parts(&mut self) -> (&AudioScanState, &mut [AudioTrackSettings]) {
        (&self.scan_state, &mut self.track_settings)
    }

    pub fn apply_ffmpeg_args(&self, mut arguments: Vec<String>) -> Vec<String> {
        let AudioScanState::Complete(result) = &self.scan_state else {
            return arguments;
        };
        if self.passthrough_all_audio || !result.mismatches.is_empty() {
            return arguments;
        }

        strip_audio_output_arguments(&mut arguments);
        arguments.push("-map".to_owned());
        arguments.push("-0:a".to_owned());
        let mut output_track_index = 0;
        for (source_track_index, settings) in self.track_settings.iter().enumerate() {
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
        self.track_settings.clear();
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
        ["-c:a", "-b:a", "-ac", "-acodec", "-ab"]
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
    use crate::model::AudioStreamInfo;

    #[test]
    fn excludes_unselected_audio_tracks_from_the_ffmpeg_mapping() {
        let controller = AudioController {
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
                },
                AudioTrackSettings {
                    selected: true,
                    codec: AudioCodec::Eac3,
                    bitrate_kbps: 640,
                    channels: AudioChannels::Original,
                },
            ],
            scan_receiver: None,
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
            }],
            scan_receiver: None,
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
            }],
            scan_receiver: None,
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
