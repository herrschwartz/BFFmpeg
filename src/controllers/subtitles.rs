use crate::arguments::set_scoped_values as replace_or_append_subtitle_codec;
use crate::media::inspect_cancellable;
use crate::media::matching_subtitle_tracks;

use crate::model::{AppModel, OutputContainer, SubtitleStreamInfo, VideoFile};
use crate::scan::{ScanState, ScanWorker};

pub struct SubtitlesController {
    history: super::TrackHistory<SubtitleStreamInfo, bool>,
    pub passthrough_all_subtitles: bool,
    scan_state: SubtitleScanState,
    selected_common_tracks: Vec<bool>,
    scan_receiver: Option<ScanWorker<SubtitleScanResult>>,
}

pub type SubtitleScanState = ScanState<SubtitleScanResult>;

#[derive(Clone)]
pub struct SubtitleScanResult {
    pub total_files: usize,
    pub common_tracks: Vec<SubtitleStreamInfo>,
    pub uncommon_files: Vec<SubtitleFileScan>,
}

#[derive(Clone)]
pub struct SubtitleFileScan {
    pub file_name: String,
    pub uncommon_tracks: Vec<SubtitleStreamInfo>,
    pub error: Option<String>,
}

impl Default for SubtitlesController {
    fn default() -> Self {
        Self {
            history: Default::default(),
            passthrough_all_subtitles: true,
            scan_state: SubtitleScanState::Idle,
            selected_common_tracks: Vec::new(),
            scan_receiver: None,
        }
    }
}

impl SubtitlesController {
    pub fn mapping_reference(&self) -> Result<Option<Vec<SubtitleStreamInfo>>, String> {
        if self.passthrough_all_subtitles {
            return Ok(None);
        }
        match &self.scan_state {
            SubtitleScanState::Failed(error) => Err(error.clone()),
            SubtitleScanState::Complete(result)
                if result.total_files > 0
                    && result
                        .uncommon_files
                        .iter()
                        .all(|file| file.error.is_none()) =>
            {
                Ok(Some(result.common_tracks.clone()))
            }
            SubtitleScanState::Complete(_) => {
                Err("Resolve subtitle inspection errors before encoding.".to_owned())
            }
            _ => Err("Wait for subtitle inspection to finish before encoding.".to_owned()),
        }
    }
    pub fn is_scanning(&self) -> bool {
        self.scan_receiver.is_some()
    }

    pub fn update_passthrough(&mut self, model: &AppModel) {
        if self.passthrough_all_subtitles {
            self.scan_receiver = None;
            self.scan_state = SubtitleScanState::Idle;
        } else if !model.folder_loading {
            self.start_subtitle_scan(&model.video_files);
        }
    }

    pub fn refresh_for_folder(&mut self, model: &AppModel) {
        self.scan_receiver = None;
        self.scan_state = SubtitleScanState::Idle;
        if model.folder_loading {
            self.history = Default::default();
            self.selected_common_tracks.clear();
        } else if !self.passthrough_all_subtitles {
            self.start_subtitle_scan(&model.video_files);
        }
    }

    pub fn poll_scan(&mut self) {
        if ScanWorker::poll(&mut self.scan_receiver, &mut self.scan_state)
            && let ScanState::Complete(result) = &self.scan_state
            && result
                .uncommon_files
                .iter()
                .all(|file| file.error.is_none())
        {
            self.history.reconcile(
                &mut self.selected_common_tracks,
                &result.common_tracks,
                matching_subtitle_tracks,
            );
        }
    }

    pub fn unavailable_choices(&self) -> impl Iterator<Item = &SubtitleStreamInfo> {
        self.history
            .unavailable
            .iter()
            .filter_map(|(track, selected)| selected.then_some(track))
    }

    pub fn view_parts(&mut self) -> (&SubtitleScanState, &mut [bool]) {
        (&self.scan_state, &mut self.selected_common_tracks)
    }

    pub fn apply_ffmpeg_args(
        &self,
        mut arguments: Vec<String>,
        container: OutputContainer,
    ) -> Vec<String> {
        let SubtitleScanState::Complete(result) = &self.scan_state else {
            if container != OutputContainer::Mkv {
                replace_or_append_subtitle_codec(
                    &mut arguments,
                    "-c:s",
                    container.default_subtitle_codec(),
                );
            }
            return arguments;
        };

        if self.passthrough_all_subtitles {
            if container != OutputContainer::Mkv {
                replace_or_append_subtitle_codec(
                    &mut arguments,
                    "-c:s",
                    container.default_subtitle_codec(),
                );
            }
            return arguments;
        }

        strip_subtitle_codec_arguments(&mut arguments);
        arguments.push("-map".to_owned());
        arguments.push("-0:s".to_owned());
        let mut has_selected = false;
        for (stream, selected) in result
            .common_tracks
            .iter()
            .zip(&self.selected_common_tracks)
        {
            if *selected {
                if !container.supports_bitmap_subtitles() && stream.is_bitmap() {
                    continue;
                }
                arguments.push("-map".to_owned());
                arguments.push(format!("0:{}?", stream.index));
                has_selected = true;
            }
        }
        if has_selected {
            arguments.push("-c:s".to_owned());
            arguments.push(container.default_subtitle_codec().to_owned());
        }
        arguments
    }

    fn start_subtitle_scan(&mut self, video_files: &[VideoFile]) {
        let worker = ScanWorker::start(
            video_files,
            |file, cancel| match inspect_cancellable(&file.path, cancel) {
                Ok(info) => SubtitleFileScan {
                    file_name: file.name.clone(),
                    uncommon_tracks: info.info.subtitle_streams.clone(),
                    error: None,
                },
                Err(error) => SubtitleFileScan {
                    file_name: file.name.clone(),
                    uncommon_tracks: Vec::new(),
                    error: Some(error),
                },
            },
            |mut files| {
                let common_tracks = common_subtitle_tracks(&files);
                for scan in &mut files {
                    if scan.error.is_none() {
                        scan.uncommon_tracks =
                            without_common_tracks(&scan.uncommon_tracks, &common_tracks);
                    }
                }
                SubtitleScanResult {
                    total_files: files.len(),
                    common_tracks,
                    uncommon_files: files,
                }
            },
        );
        self.scan_state = worker.initial_state();
        self.scan_receiver = Some(worker);
    }
}

fn strip_subtitle_codec_arguments(arguments: &mut Vec<String>) {
    crate::arguments::remove(arguments, "-c:s");
}

fn common_subtitle_tracks(file_scans: &[SubtitleFileScan]) -> Vec<SubtitleStreamInfo> {
    if file_scans.is_empty() || file_scans.iter().any(|scan| scan.error.is_some()) {
        return Vec::new();
    }

    let (reference, other_files) = match file_scans.split_first() {
        Some(files) => files,
        None => return Vec::new(),
    };
    let mut used_tracks = other_files
        .iter()
        .map(|file| vec![false; file.uncommon_tracks.len()])
        .collect::<Vec<_>>();
    let mut common_tracks = Vec::new();

    for candidate in &reference.uncommon_tracks {
        let mut matches = Vec::with_capacity(other_files.len());
        for (file_index, file) in other_files.iter().enumerate() {
            let matching_track = file
                .uncommon_tracks
                .iter()
                .enumerate()
                .find(|(track_index, track)| {
                    !used_tracks[file_index][*track_index]
                        && matching_subtitle_tracks(candidate, track)
                })
                .map(|(track_index, _)| track_index);
            let Some(track_index) = matching_track else {
                matches.clear();
                break;
            };
            matches.push((file_index, track_index));
        }

        if matches.len() == other_files.len() {
            for (file_index, track_index) in matches {
                used_tracks[file_index][track_index] = true;
            }
            common_tracks.push(candidate.clone());
        }
    }

    common_tracks
}

fn without_common_tracks(
    tracks: &[SubtitleStreamInfo],
    common_tracks: &[SubtitleStreamInfo],
) -> Vec<SubtitleStreamInfo> {
    let mut common_matches = vec![false; tracks.len()];
    for common_track in common_tracks {
        if let Some((index, _)) = tracks.iter().enumerate().find(|(index, track)| {
            !common_matches[*index] && matching_subtitle_tracks(common_track, track)
        }) {
            common_matches[index] = true;
        }
    }

    tracks
        .iter()
        .zip(common_matches)
        .filter_map(|(track, is_common)| (!is_common).then_some(track.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        SubtitleFileScan, SubtitleScanResult, SubtitleScanState, SubtitlesController,
        common_subtitle_tracks, without_common_tracks,
    };
    use crate::model::{OutputContainer, SubtitleStreamInfo};

    fn subtitle(index: usize, language: &str) -> SubtitleStreamInfo {
        SubtitleStreamInfo {
            index,
            language: Some(language.to_owned()),
            codec: "subrip".to_owned(),
            title: None,
        }
    }

    #[test]
    fn finds_only_the_subtitles_shared_by_every_file() {
        let files = vec![
            SubtitleFileScan {
                file_name: "one.mkv".to_owned(),
                uncommon_tracks: vec![subtitle(2, "eng"), subtitle(3, "spa")],
                error: None,
            },
            SubtitleFileScan {
                file_name: "two.mkv".to_owned(),
                uncommon_tracks: vec![subtitle(2, "eng"), subtitle(5, "fra")],
                error: None,
            },
        ];

        let common = common_subtitle_tracks(&files);
        assert_eq!(common, vec![subtitle(2, "eng")]);
        assert_eq!(
            without_common_tracks(&files[0].uncommon_tracks, &common),
            vec![subtitle(3, "spa")]
        );
    }

    #[test]
    fn adapts_subtitle_codec_for_mp4_and_webm() {
        let controller = SubtitlesController::default();
        let base_args = vec!["-c:s".to_owned(), "copy".to_owned()];

        let mp4_args = controller.apply_ffmpeg_args(base_args.clone(), OutputContainer::Mp4);
        assert_eq!(mp4_args, vec!["-c:s", "mov_text"]);

        let webm_args = controller.apply_ffmpeg_args(base_args.clone(), OutputContainer::Webm);
        assert_eq!(webm_args, vec!["-c:s", "webvtt"]);

        let mkv_args = controller.apply_ffmpeg_args(base_args, OutputContainer::Mkv);
        assert_eq!(mkv_args, vec!["-c:s", "copy"]);
    }

    #[test]
    fn filters_bitmap_subtitles_for_mp4() {
        let pgs_track = SubtitleStreamInfo {
            index: 3,
            language: Some("eng".to_owned()),
            codec: "hdmv_pgs_subtitle".to_owned(),
            title: None,
        };
        let srt_track = SubtitleStreamInfo {
            index: 4,
            language: Some("eng".to_owned()),
            codec: "subrip".to_owned(),
            title: None,
        };
        let controller = SubtitlesController {
            passthrough_all_subtitles: false,
            scan_state: SubtitleScanState::Complete(SubtitleScanResult {
                total_files: 1,
                common_tracks: vec![pgs_track, srt_track],
                uncommon_files: Vec::new(),
            }),
            selected_common_tracks: vec![true, true],
            ..Default::default()
        };

        // For MP4: PGS bitmap track 3 should be omitted, text track 4 kept with mov_text
        let mp4_args = controller.apply_ffmpeg_args(Vec::new(), OutputContainer::Mp4);
        assert_eq!(
            mp4_args,
            vec!["-map", "-0:s", "-map", "0:4?", "-c:s", "mov_text"]
        );

        // For MKV: both tracks kept with copy
        let mkv_args = controller.apply_ffmpeg_args(Vec::new(), OutputContainer::Mkv);
        assert_eq!(
            mkv_args,
            vec![
                "-map", "-0:s", "-map", "0:3?", "-map", "0:4?", "-c:s", "copy"
            ]
        );
    }
}
