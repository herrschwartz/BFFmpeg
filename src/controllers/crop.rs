use crate::media::inspect_cancellable;
use crate::model::AppModel;
use crate::process::{CancellationToken, command_without_window, output_with_timeout};
use crate::scan::{ScanState, ScanWorker};
use eframe::egui::{self, TextureHandle};
use std::path::{Path, PathBuf};
use std::time::Duration;

const SAMPLE_COUNT: usize = 9;
const FRAME_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl CropRect {
    pub fn fit(&mut self, source_width: u32, source_height: u32) {
        let width = source_width & !1;
        let height = source_height & !1;
        self.x = (self.x & !1).min(width.saturating_sub(2));
        self.y = (self.y & !1).min(height.saturating_sub(2));
        self.width = (self.width & !1).clamp(2, width.saturating_sub(self.x).max(2));
        self.height = (self.height & !1).clamp(2, height.saturating_sub(self.y).max(2));
    }

    pub fn validate(self, source_width: u32, source_height: u32) -> Result<(), String> {
        if self.width < 2
            || self.height < 2
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
            || !self.x.is_multiple_of(2)
            || !self.y.is_multiple_of(2)
            || self
                .x
                .checked_add(self.width)
                .is_none_or(|edge| edge > source_width)
            || self
                .y
                .checked_add(self.height)
                .is_none_or(|edge| edge > source_height)
        {
            return Err(format!(
                "Crop {}×{} at ({}, {}) does not fit this {}×{} video.",
                self.width, self.height, self.x, self.y, source_width, source_height
            ));
        }
        Ok(())
    }

    fn filter(self) -> String {
        format!("crop={}:{}:{}:{}", self.width, self.height, self.x, self.y)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct CropSource {
    path: PathBuf,
    name: String,
    size_bytes: u64,
}

pub struct CropFrame {
    pub timestamp: f64,
    width: usize,
    height: usize,
    rgb: Option<Vec<u8>>,
    texture: Option<TextureHandle>,
}

impl CropFrame {
    fn texture(&mut self, context: &egui::Context) -> Option<(egui::TextureId, [usize; 2])> {
        if self.texture.is_none() {
            let rgb = self.rgb.take()?;
            let image = egui::ColorImage::from_rgb([self.width, self.height], &rgb);
            self.texture =
                Some(context.load_texture("crop-frame", image, egui::TextureOptions::LINEAR));
        }
        Some((self.texture.as_ref()?.id(), [self.width, self.height]))
    }
}

pub struct CropSamples {
    pub source_width: u32,
    pub source_height: u32,
    pub frames: Vec<CropFrame>,
}

pub struct CropController {
    source: Option<CropSource>,
    pub selection: Option<CropRect>,
    pub selected_frame: usize,
    pub drag_origin: Option<egui::Pos2>,
    pub samples: Option<CropSamples>,
    pub scan_state: ScanState<Result<CropSamples, String>>,
    scan_worker: Option<ScanWorker<Result<CropSamples, String>>>,
    export_state: ScanState<Result<PathBuf, String>>,
    export_worker: Option<ScanWorker<Result<PathBuf, String>>>,
    pub snip: crate::controllers::snip::SnipController,
}

impl Default for CropController {
    fn default() -> Self {
        Self {
            source: None,
            selection: None,
            selected_frame: 0,
            drag_origin: None,
            samples: None,
            scan_state: ScanState::Idle,
            scan_worker: None,
            export_state: ScanState::Idle,
            export_worker: None,
            snip: crate::controllers::snip::SnipController::default(),
        }
    }
}

impl CropController {
    pub fn sync_source(&mut self, model: &AppModel) {
        let source = model
            .video_files
            .iter()
            .find(|file| file.selected_for_batch)
            .map(|file| CropSource {
                path: file.path.clone(),
                name: file.name.clone(),
                size_bytes: file.size_bytes,
            });
        if self.source != source {
            self.source = source;
            self.selection = None;
            self.selected_frame = 0;
            self.drag_origin = None;
            self.samples = None;
            self.scan_state = ScanState::Idle;
            self.scan_worker = None;
            self.export_worker = None;
            self.export_state = ScanState::Idle;
            self.snip
                .sync_source(self.source.as_ref().map(|source| source.path.clone()));
        }
    }

    pub fn source_name(&self) -> Option<&str> {
        self.source.as_ref().map(|source| source.name.as_str())
    }

    pub fn ensure_frames(&mut self) {
        if self.samples.is_some() || !matches!(self.scan_state, ScanState::Idle) {
            return;
        }
        let Some(source) = &self.source else { return };
        let path = source.path.clone();
        let worker = ScanWorker::task(move |cancel| sample_frames(&path, cancel));
        self.scan_state = worker.initial_state();
        self.scan_worker = Some(worker);
    }

    pub fn retry(&mut self) {
        self.scan_state = ScanState::Idle;
        self.ensure_frames();
    }

    pub fn poll(&mut self) {
        if ScanWorker::poll(&mut self.scan_worker, &mut self.scan_state)
            && let ScanState::Complete(result) =
                std::mem::replace(&mut self.scan_state, ScanState::Idle)
        {
            match result {
                Ok(samples) => self.samples = Some(samples),
                Err(error) => self.scan_state = ScanState::Failed(error),
            }
        }
        ScanWorker::poll(&mut self.export_worker, &mut self.export_state);
        self.snip.poll();
    }

    pub fn is_working(&self) -> bool {
        self.scan_worker.is_some() || self.export_worker.is_some() || self.snip.is_working()
    }

    pub fn is_playing(&self) -> bool {
        self.snip.is_playing()
    }

    pub fn pause_playback(&mut self) {
        self.snip.pause();
    }

    pub fn has_active_trim(&self) -> bool {
        self.snip.has_active_trim()
    }

    pub fn snip_clip_settings(&self) -> Option<crate::controllers::video::ClipSettings> {
        self.snip.clip_settings()
    }

    pub fn is_exporting(&self) -> bool {
        self.export_worker.is_some()
    }

    pub fn frame(&mut self, context: &egui::Context) -> Option<(egui::TextureId, [usize; 2], f64)> {
        let frame = self.samples.as_mut()?.frames.get_mut(self.selected_frame)?;
        let (texture, dimensions) = frame.texture(context)?;
        Some((texture, dimensions, frame.timestamp))
    }

    pub fn start_export(&mut self, destination: PathBuf) {
        let Some(samples) = &self.samples else {
            return;
        };
        let Some(frame) = samples.frames.get(self.selected_frame) else {
            return;
        };
        let timestamp = frame.timestamp;
        let dimensions = (samples.source_width, samples.source_height);
        self.start_export_at(timestamp, dimensions, destination);
    }

    pub fn start_export_at(
        &mut self,
        timestamp: f64,
        source_dimensions: (u32, u32),
        destination: PathBuf,
    ) {
        let Some(source) = &self.source else {
            return;
        };
        let crop = self.selection;
        if let Some(crop) = crop
            && let Err(error) = crop.validate(source_dimensions.0, source_dimensions.1)
        {
            self.export_worker = None;
            self.export_state = ScanState::Failed(error);
            return;
        }
        let path = source.path.clone();
        let worker = ScanWorker::task(move |cancel| {
            export_frame(&path, timestamp, crop, &destination, cancel)
        });
        self.export_state = worker.initial_state();
        self.export_worker = Some(worker);
    }

    pub fn export_message(&self) -> Option<Result<String, &str>> {
        match &self.export_state {
            ScanState::Scanning { .. } => Some(Ok("Exporting frame…".to_owned())),
            ScanState::Complete(Ok(path)) => Some(Ok(format!("Saved {}", path.display()))),
            ScanState::Complete(Err(error)) | ScanState::Failed(error) => Some(Err(error)),
            _ => None,
        }
    }
}

/// Put the crop before an existing scale or video filter, after all user overrides.
pub fn apply_crop_filter(mut arguments: Vec<String>, crop: Option<CropRect>) -> Vec<String> {
    let Some(crop) = crop else { return arguments };
    let existing = arguments
        .windows(2)
        .rev()
        .find(|pair| is_primary_video_filter(&pair[0]))
        .map(|pair| pair[1].clone());
    crate::arguments::remove_where(&mut arguments, is_primary_video_filter);
    arguments.push("-vf".to_owned());
    arguments.push(match existing {
        Some(existing) if !existing.is_empty() => format!("{},{}", crop.filter(), existing),
        _ => crop.filter(),
    });
    arguments
}

fn is_primary_video_filter(argument: &str) -> bool {
    matches!(argument, "-vf" | "-vf:0" | "-filter:v" | "-filter:v:0")
}

pub(crate) fn fallback_seek_timestamps(timestamp: f64) -> Vec<f64> {
    let start = if timestamp.is_finite() {
        timestamp.max(0.0)
    } else {
        0.0
    };
    let mut candidates = vec![start];
    if start <= 0.0 {
        return candidates;
    }
    for raw in [
        start - 0.1,
        start - 0.5,
        start - 1.5,
        start - 4.0,
        start * 0.5,
        start * 0.25,
        0.0,
    ] {
        let candidate = raw.max(0.0);
        let previous = *candidates.last().expect("at least one candidate");
        if candidate <= previous - 0.05 {
            candidates.push(candidate);
        }
    }
    if *candidates.last().expect("at least one candidate") > 0.0 {
        candidates.push(0.0);
    }
    candidates
}

pub(crate) fn build_ppm_frame_command(
    path: &Path,
    timestamp: f64,
    scale_filter: &str,
) -> std::process::Command {
    let mut command = command_without_window("ffmpeg");
    command.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-ss",
        &format!("{timestamp:.3}"),
    ]);
    command.arg("-i").arg(path);
    command.args([
        "-map",
        "0:V:0",
        "-frames:v",
        "1",
        "-vf",
        scale_filter,
        "-f",
        "image2pipe",
        "-vcodec",
        "ppm",
        "-",
    ]);
    command
}

pub(crate) fn extract_ppm_frame_with_fallback(
    path: &Path,
    timestamp: f64,
    scale_filter: &str,
    cancel: &CancellationToken,
) -> Result<(usize, usize, Vec<u8>), String> {
    for candidate in fallback_seek_timestamps(timestamp) {
        cancel.check().map_err(|error| error.to_string())?;
        let mut command = build_ppm_frame_command(path, candidate, scale_filter);
        let output = output_with_timeout(&mut command, FRAME_TIMEOUT, cancel)
            .map_err(|error| format!("Could not read a video frame: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "Could not read a video frame: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        if output.stdout.is_empty() {
            continue;
        }
        return parse_ppm(&output.stdout);
    }
    Err("Could not read a video frame from FFmpeg.".to_owned())
}

fn sample_frames(path: &Path, cancel: &CancellationToken) -> Result<CropSamples, String> {
    let info = inspect_cancellable(path, cancel)?;
    let dimensions = info
        .info
        .video_dimensions
        .ok_or("The selected video has no usable dimensions.")?;
    if dimensions.width < 2 || dimensions.height < 2 {
        return Err("The selected video is too small to crop.".to_owned());
    }
    let duration = info
        .info
        .duration_seconds
        .filter(|value| value.is_finite() && *value > 0.0);
    let timestamps = sample_times(duration);
    let mut frames = Vec::with_capacity(timestamps.len());
    let mut first_error = None;
    for timestamp in timestamps {
        cancel.check().map_err(|error| error.to_string())?;
        match extract_ppm_frame_with_fallback(
            path,
            timestamp,
            "scale=960:960:force_original_aspect_ratio=decrease:force_divisible_by=2",
            cancel,
        ) {
            Ok((width, height, rgb)) => frames.push(CropFrame {
                timestamp,
                width,
                height,
                rgb: Some(rgb),
                texture: None,
            }),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    if frames.is_empty() {
        return Err(first_error.unwrap_or_else(|| "Could not read any sample frames.".to_owned()));
    }
    Ok(CropSamples {
        source_width: dimensions.width,
        source_height: dimensions.height,
        frames,
    })
}

fn sample_times(duration: Option<f64>) -> Vec<f64> {
    match duration {
        Some(duration) if duration > 0.1 => (0..SAMPLE_COUNT)
            .map(|index| duration * (0.05 + 0.9 * index as f64 / (SAMPLE_COUNT - 1) as f64))
            .collect(),
        _ => vec![0.0],
    }
}

pub(crate) fn parse_ppm(bytes: &[u8]) -> Result<(usize, usize, Vec<u8>), String> {
    let mut cursor = 0;
    let mut next_token = || -> Result<&[u8], String> {
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        while cursor < bytes.len() && bytes[cursor] == b'#' {
            while cursor < bytes.len() && bytes[cursor] != b'\n' {
                cursor += 1;
            }
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
        }
        let start = cursor;
        while cursor < bytes.len() && !bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        (cursor > start)
            .then_some(&bytes[start..cursor])
            .ok_or_else(|| "Invalid frame image from FFmpeg.".to_owned())
    };
    if next_token()? != b"P6" {
        return Err("FFmpeg returned an unsupported frame image.".to_owned());
    }
    let width = std::str::from_utf8(next_token()?)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or("Invalid frame width.")?;
    let height = std::str::from_utf8(next_token()?)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .ok_or("Invalid frame height.")?;
    if next_token()? != b"255" {
        return Err("Unsupported frame color depth.".to_owned());
    }
    if cursor >= bytes.len() || !bytes[cursor].is_ascii_whitespace() {
        return Err("Invalid frame image header.".to_owned());
    }
    let separator = bytes[cursor];
    cursor += 1;
    if separator == b'\r' && bytes.get(cursor) == Some(&b'\n') {
        cursor += 1;
    }
    let size = width
        .checked_mul(height)
        .and_then(|value| value.checked_mul(3))
        .filter(|size| *size <= 50_000_000)
        .ok_or("Frame image is too large.")?;
    if bytes.len() - cursor != size {
        return Err("Incomplete frame image from FFmpeg.".to_owned());
    }
    Ok((width, height, bytes[cursor..].to_vec()))
}

fn build_export_frame_command(
    path: &Path,
    timestamp: f64,
    crop: Option<CropRect>,
    destination: &Path,
) -> std::process::Command {
    let mut command = command_without_window("ffmpeg");
    command.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-ss",
        &format!("{timestamp:.3}"),
    ]);
    command.arg("-i").arg(path);
    command.args(["-map", "0:V:0", "-frames:v", "1"]);
    if let Some(crop) = crop {
        command.args(["-vf", &crop.filter()]);
    }
    command.args(["-pix_fmt", "yuvj420p", "-q:v", "2", "-update", "1", "-y"]);
    command.arg(destination);
    command
}

fn export_frame(
    path: &Path,
    timestamp: f64,
    crop: Option<CropRect>,
    destination: &Path,
    cancel: &CancellationToken,
) -> Result<PathBuf, String> {
    for candidate in fallback_seek_timestamps(timestamp) {
        cancel.check().map_err(|error| error.to_string())?;
        let mut command = build_export_frame_command(path, candidate, crop, destination);
        let output = output_with_timeout(&mut command, FRAME_TIMEOUT, cancel)
            .map_err(|error| format!("Could not export the frame: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "Could not export the frame: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        if std::fs::metadata(destination).is_ok_and(|meta| meta.len() > 0) {
            return Ok(destination.to_path_buf());
        }
        let _ = std::fs::remove_file(destination);
    }
    Err("Could not export a frame at this position.".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::VideoFile;
    use crate::test_support::TestDirectory;

    #[test]
    fn sample_times_cover_the_video_evenly() {
        let times = sample_times(Some(100.0));
        assert_eq!(times.len(), 9);
        assert!((times[0] - 5.0).abs() < 0.001);
        assert!((times[8] - 95.0).abs() < 0.001);
        assert!(
            times
                .windows(2)
                .all(|pair| (pair[1] - pair[0] - 11.25).abs() < 0.001)
        );
        assert_eq!(sample_times(None), [0.0]);
    }

    #[test]
    fn crop_precedes_scale_and_preserves_other_arguments() {
        let crop = CropRect {
            x: 10,
            y: 20,
            width: 800,
            height: 400,
        };
        let args = ["-map", "0", "-vf", "scale=1280:720", "-c:v", "libsvtav1"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(
            apply_crop_filter(args, Some(crop)),
            [
                "-map",
                "0",
                "-c:v",
                "libsvtav1",
                "-vf",
                "crop=800:400:10:20,scale=1280:720"
            ]
        );
        assert!(crop.validate(1920, 1080).is_ok());
        assert!(crop.validate(640, 480).is_err());
        let with_second_stream = ["-filter:v:1", "hflip", "-filter:v:0", "scale=120:80"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(
            apply_crop_filter(with_second_stream, Some(crop)),
            [
                "-filter:v:1",
                "hflip",
                "-vf",
                "crop=800:400:10:20,scale=120:80"
            ]
        );
    }

    #[test]
    fn changing_the_first_selected_video_clears_the_old_crop() {
        let mut model = crate::test_support::model();
        model.video_files = ["first.mkv", "second.mkv"]
            .into_iter()
            .enumerate()
            .map(|(index, name)| VideoFile {
                name: name.to_owned(),
                path: name.into(),
                size_bytes: 1,
                selected_for_batch: index == 0,
            })
            .collect();
        let mut controller = CropController::default();
        controller.sync_source(&model);
        controller.selection = Some(CropRect {
            x: 2,
            y: 2,
            width: 40,
            height: 20,
        });
        model.video_files[0].selected_for_batch = false;
        model.video_files[1].selected_for_batch = true;
        controller.sync_source(&model);
        assert!(controller.selection.is_none());
        assert_eq!(controller.source_name(), Some("second.mkv"));
    }

    #[test]
    fn parses_ppm_without_treating_pixel_whitespace_as_header() {
        let ppm = b"P6\n2 1\n255\n \n\t\0\xff\x7f";
        let (width, height, rgb) = parse_ppm(ppm).unwrap();
        assert_eq!((width, height), (2, 1));
        assert_eq!(rgb, b" \n\t\0\xff\x7f");
    }

    #[test]
    fn export_frame_command_applies_crop_when_selected() {
        let source = Path::new("source.mkv");
        let destination = Path::new("out.jpg");

        let uncropped = build_export_frame_command(source, 12.5, None, destination);
        let uncropped_args: Vec<_> = uncropped
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!uncropped_args.iter().any(|arg| arg == "-vf"));

        let cropped = build_export_frame_command(
            source,
            12.5,
            Some(CropRect {
                x: 10,
                y: 20,
                width: 800,
                height: 400,
            }),
            destination,
        );
        let cropped_args: Vec<_> = cropped
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let vf_position = cropped_args
            .iter()
            .position(|arg| arg == "-vf")
            .expect("expected -vf argument");
        assert_eq!(
            cropped_args.get(vf_position + 1).map(String::as_str),
            Some("crop=800:400:10:20")
        );
    }

    #[test]
    fn start_export_rejects_out_of_bounds_crop() {
        let mut controller = CropController {
            source: Some(CropSource {
                path: PathBuf::from("source.mkv"),
                name: "source.mkv".to_owned(),
                size_bytes: 1,
            }),
            selection: Some(CropRect {
                x: 200,
                y: 0,
                width: 200,
                height: 100,
            }),
            samples: Some(CropSamples {
                source_width: 320,
                source_height: 180,
                frames: vec![CropFrame {
                    timestamp: 1.0,
                    width: 320,
                    height: 180,
                    rgb: None,
                    texture: None,
                }],
            }),
            ..Default::default()
        };

        controller.start_export(PathBuf::from("out.jpg"));

        assert!(!controller.is_exporting());
        assert!(matches!(controller.export_message(), Some(Err(_))));
    }

    #[test]
    #[ignore = "requires locally installed FFmpeg"]
    fn samples_and_exports_actual_video_frames() {
        let directory = TestDirectory::new();
        let source = directory.path().join("source.mkv");
        let mut generate = command_without_window("ffmpeg");
        generate.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=12",
            "-t",
            "2",
            "-c:v",
            "mpeg4",
            "-y",
        ]);
        generate.arg(&source);
        let output = output_with_timeout(
            &mut generate,
            Duration::from_secs(30),
            &CancellationToken::default(),
        )
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let samples = sample_frames(&source, &CancellationToken::default()).unwrap();
        assert_eq!((samples.source_width, samples.source_height), (320, 180));
        assert_eq!(samples.frames.len(), SAMPLE_COUNT);
        assert!(
            samples
                .frames
                .iter()
                .all(|frame| frame.width <= 960 && frame.height <= 960)
        );
        let image = directory.path().join("export.jpg");
        export_frame(
            &source,
            samples.frames[4].timestamp,
            None,
            &image,
            &CancellationToken::default(),
        )
        .unwrap();
        assert!(std::fs::metadata(&image).unwrap().len() > 0);
        let exported = inspect_cancellable(&image, &CancellationToken::default()).unwrap();
        let exported_dimensions = exported.info.video_dimensions.unwrap();
        assert_eq!(
            (exported_dimensions.width, exported_dimensions.height),
            (320, 180)
        );

        let cropped_image = directory.path().join("export_cropped.jpg");
        export_frame(
            &source,
            samples.frames[4].timestamp,
            Some(CropRect {
                x: 40,
                y: 20,
                width: 160,
                height: 100,
            }),
            &cropped_image,
            &CancellationToken::default(),
        )
        .unwrap();
        assert!(std::fs::metadata(&cropped_image).unwrap().len() > 0);
        let cropped = inspect_cancellable(&cropped_image, &CancellationToken::default()).unwrap();
        let cropped_dimensions = cropped.info.video_dimensions.unwrap();
        assert_eq!(
            (cropped_dimensions.width, cropped_dimensions.height),
            (160, 100)
        );
    }

    #[test]
    fn fallback_seek_timestamps_descends_cleanly_to_zero() {
        let times = fallback_seek_timestamps(10.0);
        assert_eq!(times, vec![10.0, 9.9, 9.5, 8.5, 6.0, 5.0, 2.5, 0.0]);
        assert!(fallback_seek_timestamps(0.03) == vec![0.03, 0.0]);
        assert_eq!(fallback_seek_timestamps(0.0), vec![0.0]);
    }

    #[test]
    #[ignore = "requires locally installed FFmpeg"]
    fn extracts_and_exports_frames_past_short_h265_video_tail() {
        let directory = TestDirectory::new();
        let source = directory.path().join("short_h265_34fps.mp4");
        let mut generate = command_without_window("ffmpeg");
        generate.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=34:duration=2.5",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=3.0",
            "-c:v",
            "libx265",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-y",
        ]);
        generate.arg(&source);
        let output = output_with_timeout(
            &mut generate,
            Duration::from_secs(30),
            &CancellationToken::default(),
        )
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let samples = sample_frames(&source, &CancellationToken::default()).unwrap();
        assert!(!samples.frames.is_empty());

        let (width, height, rgb) = extract_ppm_frame_with_fallback(
            &source,
            2.95,
            "scale=320:180:flags=fast_bilinear",
            &CancellationToken::default(),
        )
        .unwrap();
        assert_eq!((width, height), (320, 180));
        assert_eq!(rgb.len(), 320 * 180 * 3);

        let exported = directory.path().join("tail_export.jpg");
        export_frame(
            &source,
            2.95,
            None,
            &exported,
            &CancellationToken::default(),
        )
        .unwrap();
        assert!(std::fs::metadata(&exported).unwrap().len() > 0);
    }
}
