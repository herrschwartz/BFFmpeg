use crate::controllers::crop::extract_ppm_frame_with_fallback;
use crate::controllers::video::ClipSettings;
use crate::media::inspect_cancellable;
use crate::process::{CancellationToken, command_without_window};
use crate::scan::{ScanState, ScanWorker};
use eframe::egui::{self, TextureHandle};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc, Mutex,
    mpsc::{self, Receiver, TryRecvError},
};
use std::thread;
use std::time::{Duration, Instant};

const FILMSTRIP_COUNT: usize = 14;
const THUMBNAIL_MAX_EDGE: u32 = 160;
const SCRUB_MAX_EDGE: u32 = 960;
const PLAYBACK_MAX_EDGE: u32 = 720;
const PLAYBACK_MAX_FPS: f64 = 15.0;
const SCRUB_THROTTLE: Duration = Duration::from_millis(120);
const MIN_TRIM_DURATION: f64 = 0.1;
const TRIM_EPSILON: f64 = 0.001;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineDragTarget {
    TrimStart,
    TrimEnd,
    Playhead,
}

pub struct SnipThumbnail {
    pub timestamp: f64,
    width: usize,
    height: usize,
    rgb: Option<Vec<u8>>,
    texture: Option<TextureHandle>,
}

impl SnipThumbnail {
    fn texture(&mut self, context: &egui::Context) -> Option<egui::TextureId> {
        if self.texture.is_none() {
            let rgb = self.rgb.take()?;
            let image = egui::ColorImage::from_rgb([self.width, self.height], &rgb);
            self.texture = Some(context.load_texture(
                format!("snip-thumb-{:.3}", self.timestamp),
                image,
                egui::TextureOptions::LINEAR,
            ));
        }
        self.texture.as_ref().map(TextureHandle::id)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SnipMetadata {
    pub source_width: u32,
    pub source_height: u32,
    pub duration: f64,
    pub frame_rate: f64,
}

#[derive(Clone, Debug)]
struct DecodedFrame {
    timestamp: f64,
    width: usize,
    height: usize,
    rgb: Vec<u8>,
}

/// Shared handle allowing a worker's running FFmpeg process to be killed immediately on drop.
#[derive(Default)]
struct ActiveProcess(Mutex<Option<Child>>);

impl ActiveProcess {
    fn set(&self, child: Child) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = Some(child);
        }
    }

    fn kill(&self) {
        if let Ok(mut guard) = self.0.lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.kill();
        }
    }

    fn take_and_reap(&self) {
        if let Ok(mut guard) = self.0.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

enum FilmstripUpdate {
    Ready(SnipMetadata),
    Thumbnail(SnipThumbnail),
    Done,
    Failed(String),
}

struct FilmstripWorker {
    receiver: Receiver<FilmstripUpdate>,
    cancel: CancellationToken,
}

impl FilmstripWorker {
    fn start(path: PathBuf) -> Self {
        let cancel = CancellationToken::default();
        let worker_cancel = cancel.clone();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let info = match inspect_cancellable(&path, &worker_cancel) {
                Ok(info) => info,
                Err(error) => {
                    if !worker_cancel.is_cancelled() {
                        let _ = sender.send(FilmstripUpdate::Failed(error));
                    }
                    return;
                }
            };
            let Some(dimensions) = info.info.video_dimensions else {
                let _ = sender.send(FilmstripUpdate::Failed(
                    "The selected video has no usable dimensions.".to_owned(),
                ));
                return;
            };
            if dimensions.width < 2 || dimensions.height < 2 {
                let _ = sender.send(FilmstripUpdate::Failed(
                    "The selected video is too small to edit.".to_owned(),
                ));
                return;
            }
            let Some(duration) = info
                .info
                .duration_seconds
                .filter(|value| value.is_finite() && *value > MIN_TRIM_DURATION)
            else {
                let _ = sender.send(FilmstripUpdate::Failed(
                    "Snip Mode requires a video with a usable duration.".to_owned(),
                ));
                return;
            };
            let frame_rate = info
                .info
                .video_frame_rate
                .filter(|rate| rate.is_finite() && *rate > 0.0)
                .unwrap_or(30.0);
            let metadata = SnipMetadata {
                source_width: dimensions.width,
                source_height: dimensions.height,
                duration,
                frame_rate,
            };
            if sender.send(FilmstripUpdate::Ready(metadata)).is_err() {
                return;
            }

            let (thumb_width, thumb_height) =
                preview_dimensions(dimensions.width, dimensions.height, THUMBNAIL_MAX_EDGE);
            for timestamp in filmstrip_timestamps(duration, FILMSTRIP_COUNT) {
                if worker_cancel.is_cancelled() {
                    return;
                }
                match extract_ppm_frame(
                    &path,
                    timestamp,
                    thumb_width,
                    thumb_height,
                    &worker_cancel,
                ) {
                    Ok(frame) => {
                        if sender
                            .send(FilmstripUpdate::Thumbnail(SnipThumbnail {
                                timestamp,
                                width: frame.width,
                                height: frame.height,
                                rgb: Some(frame.rgb),
                                texture: None,
                            }))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(_) => continue,
                }
            }
            if !worker_cancel.is_cancelled() {
                let _ = sender.send(FilmstripUpdate::Done);
            }
        });
        Self { receiver, cancel }
    }
}

impl Drop for FilmstripWorker {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

enum PlaybackUpdate {
    Frame(DecodedFrame),
    Ended,
    Failed(String),
}

struct PlaybackWorker {
    receiver: Receiver<PlaybackUpdate>,
    cancel: CancellationToken,
    process: Arc<ActiveProcess>,
}

impl PlaybackWorker {
    fn start(
        path: PathBuf,
        start: f64,
        duration: f64,
        fps: f64,
        width: u32,
        height: u32,
    ) -> Self {
        let cancel = CancellationToken::default();
        let worker_cancel = cancel.clone();
        let process = Arc::new(ActiveProcess::default());
        let worker_process = Arc::clone(&process);
        let (sender, receiver) = mpsc::sync_channel(2);

        thread::spawn(move || {
            let mut command = build_playback_command(&path, start, duration, fps, width, height);
            command.stdout(Stdio::piped()).stderr(Stdio::null());
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    if !worker_cancel.is_cancelled() {
                        let _ = sender.send(PlaybackUpdate::Failed(format!(
                            "Could not start playback: {error}"
                        )));
                    }
                    return;
                }
            };
            let Some(mut stdout) = child.stdout.take() else {
                let _ = child.kill();
                let _ = child.wait();
                let _ = sender.send(PlaybackUpdate::Failed(
                    "Could not read playback video stream.".to_owned(),
                ));
                return;
            };
            worker_process.set(child);
            if worker_cancel.is_cancelled() {
                worker_process.take_and_reap();
                return;
            }

            let frame_bytes = (width as usize) * (height as usize) * 3;
            let started_at = Instant::now();
            let mut frame_index = 0_u64;
            loop {
                if worker_cancel.is_cancelled() {
                    break;
                }
                let mut buffer = vec![0_u8; frame_bytes];
                match stdout.read_exact(&mut buffer) {
                    Ok(()) => {}
                    Err(error)
                        if error.kind() == std::io::ErrorKind::UnexpectedEof
                            && !worker_cancel.is_cancelled() =>
                    {
                        let _ = sender.send(PlaybackUpdate::Ended);
                        break;
                    }
                    Err(_) => break,
                }
                if worker_cancel.is_cancelled() {
                    break;
                }
                let target_elapsed = Duration::from_secs_f64(frame_index as f64 / fps);
                while !worker_cancel.is_cancelled() {
                    let elapsed = started_at.elapsed();
                    if elapsed >= target_elapsed {
                        break;
                    }
                    thread::sleep((target_elapsed - elapsed).min(Duration::from_millis(10)));
                }
                if worker_cancel.is_cancelled() {
                    break;
                }
                let timestamp = (start + frame_index as f64 / fps).min(start + duration);
                if sender
                    .send(PlaybackUpdate::Frame(DecodedFrame {
                        timestamp,
                        width: width as usize,
                        height: height as usize,
                        rgb: buffer,
                    }))
                    .is_err()
                {
                    break;
                }
                frame_index += 1;
            }
            worker_process.take_and_reap();
        });

        Self {
            receiver,
            cancel,
            process,
        }
    }
}

impl Drop for PlaybackWorker {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.process.kill();
    }
}

#[derive(Default)]
pub struct SnipController {
    source_path: Option<PathBuf>,
    pub active: bool,
    pub metadata: Option<SnipMetadata>,
    pub load_error: Option<String>,
    pub thumbnails: Vec<SnipThumbnail>,
    pub trim_start: f64,
    pub trim_end: f64,
    pub playhead: f64,
    pub drag_target: Option<TimelineDragTarget>,
    filmstrip_worker: Option<FilmstripWorker>,
    filmstrip_loading: bool,
    scrub_worker: Option<ScanWorker<Result<DecodedFrame, String>>>,
    scrub_state: ScanState<Result<DecodedFrame, String>>,
    pending_scrub: Option<f64>,
    last_scrub_dispatch: Option<Instant>,
    playback_worker: Option<PlaybackWorker>,
    playback_error: Option<String>,
    preview_frame: Option<DecodedFrame>,
    preview_texture: Option<TextureHandle>,
    preview_dimensions: Option<[usize; 2]>,
}

impl SnipController {
    pub fn sync_source(&mut self, path: Option<PathBuf>) {
        if self.source_path == path {
            return;
        }
        *self = Self {
            source_path: path,
            ..Default::default()
        };
    }

    pub fn enter(&mut self) {
        self.active = true;
        self.ensure_loaded();
        if self.metadata.is_some() && self.preview_frame.is_none() && self.preview_texture.is_none()
        {
            self.pending_scrub = Some(self.playhead);
        }
    }

    pub fn exit(&mut self) {
        self.pause();
        self.scrub_worker = None;
        self.scrub_state = ScanState::Idle;
        self.pending_scrub = None;
        self.drag_target = None;
        self.active = false;
    }

    pub fn ensure_loaded(&mut self) {
        if self.metadata.is_some()
            || self.filmstrip_loading
            || self.load_error.is_some()
            || self.source_path.is_none()
        {
            return;
        }
        let Some(path) = self.source_path.clone() else {
            return;
        };
        self.filmstrip_loading = true;
        self.filmstrip_worker = Some(FilmstripWorker::start(path));
    }

    pub fn retry(&mut self) {
        self.load_error = None;
        self.metadata = None;
        self.thumbnails.clear();
        self.filmstrip_worker = None;
        self.filmstrip_loading = false;
        self.ensure_loaded();
    }

    #[cfg(test)]
    pub fn is_loading(&self) -> bool {
        self.filmstrip_loading && self.metadata.is_none()
    }

    pub fn is_playing(&self) -> bool {
        self.playback_worker.is_some()
    }

    pub fn is_working(&self) -> bool {
        self.filmstrip_loading
            || self.scrub_worker.is_some()
            || self.pending_scrub.is_some()
            || self.playback_worker.is_some()
    }

    pub fn pause(&mut self) {
        self.playback_worker = None;
    }

    pub fn toggle_playback(&mut self) {
        if self.is_playing() {
            self.pause();
            return;
        }
        let Some(metadata) = self.metadata else {
            return;
        };
        let Some(path) = self.source_path.clone() else {
            return;
        };
        self.playback_error = None;
        self.scrub_worker = None;
        self.scrub_state = ScanState::Idle;
        self.pending_scrub = None;

        if self.playhead < self.trim_start || self.playhead >= self.trim_end - 0.05 {
            self.playhead = self.trim_start;
        }
        let duration = (self.trim_end - self.playhead).max(MIN_TRIM_DURATION);
        let fps = metadata.frame_rate.clamp(1.0, PLAYBACK_MAX_FPS);
        let (width, height) = preview_dimensions(
            metadata.source_width,
            metadata.source_height,
            PLAYBACK_MAX_EDGE,
        );
        self.playback_worker = Some(PlaybackWorker::start(
            path,
            self.playhead,
            duration,
            fps,
            width,
            height,
        ));
    }

    pub fn seek(&mut self, seconds: f64, immediate: bool) {
        let Some(metadata) = self.metadata else {
            return;
        };
        self.pause();
        self.playback_error = None;
        self.playhead = seconds.clamp(0.0, metadata.duration);
        self.pending_scrub = Some(self.playhead);
        if immediate {
            self.scrub_worker = None;
            self.scrub_state = ScanState::Idle;
            self.last_scrub_dispatch = None;
            self.dispatch_pending_scrub();
        }
    }

    pub fn step_frames(&mut self, delta: i32) {
        let Some(metadata) = self.metadata else {
            return;
        };
        let step = delta as f64 / metadata.frame_rate.max(1.0);
        self.seek(self.playhead + step, true);
    }

    pub fn step_seconds(&mut self, delta: f64) {
        self.seek(self.playhead + delta, true);
    }

    pub fn set_trim_start(&mut self, seconds: f64, immediate_preview: bool) {
        let Some(metadata) = self.metadata else {
            return;
        };
        let min_span = MIN_TRIM_DURATION.min(metadata.duration);
        let max_start = (self.trim_end - min_span).max(0.0);
        self.trim_start = seconds.clamp(0.0, max_start);
        self.seek(self.trim_start, immediate_preview);
    }

    pub fn set_trim_end(&mut self, seconds: f64, immediate_preview: bool) {
        let Some(metadata) = self.metadata else {
            return;
        };
        let min_span = MIN_TRIM_DURATION.min(metadata.duration);
        let min_end = (self.trim_start + min_span).min(metadata.duration);
        self.trim_end = seconds.clamp(min_end, metadata.duration);
        self.seek(self.trim_end, immediate_preview);
    }

    pub fn set_start_to_playhead(&mut self) {
        let Some(metadata) = self.metadata else {
            return;
        };
        let min_span = MIN_TRIM_DURATION.min(metadata.duration);
        let max_start = (metadata.duration - min_span).max(0.0);
        self.trim_start = self.playhead.clamp(0.0, max_start);
        if self.trim_end < self.trim_start + min_span {
            self.trim_end = (self.trim_start + min_span).min(metadata.duration);
        }
        self.seek(self.trim_start, true);
    }

    pub fn set_end_to_playhead(&mut self) {
        let Some(metadata) = self.metadata else {
            return;
        };
        let min_span = MIN_TRIM_DURATION.min(metadata.duration);
        let min_end = min_span.min(metadata.duration);
        self.trim_end = self.playhead.clamp(min_end, metadata.duration);
        if self.trim_start > self.trim_end - min_span {
            self.trim_start = (self.trim_end - min_span).max(0.0);
        }
        self.seek(self.trim_end, true);
    }

    pub fn reset_trim(&mut self) {
        let Some(metadata) = self.metadata else {
            return;
        };
        self.pause();
        self.trim_start = 0.0;
        self.trim_end = metadata.duration;
        self.playhead = self.playhead.clamp(0.0, metadata.duration);
        if self.active {
            self.seek(self.playhead, true);
        }
    }

    pub fn has_active_trim(&self) -> bool {
        let Some(metadata) = self.metadata else {
            return false;
        };
        self.trim_start > TRIM_EPSILON || (metadata.duration - self.trim_end) > TRIM_EPSILON
    }

    pub fn clip_settings(&self) -> Option<ClipSettings> {
        if !self.has_active_trim() {
            return None;
        }
        Some(ClipSettings {
            start_seconds: self.trim_start,
            duration_seconds: (self.trim_end - self.trim_start).max(0.001),
        })
    }

    pub fn playback_error(&self) -> Option<&str> {
        self.playback_error.as_deref()
    }

    pub fn poll(&mut self) {
        self.poll_filmstrip();
        self.poll_playback();
        if ScanWorker::poll(&mut self.scrub_worker, &mut self.scrub_state)
            && let ScanState::Complete(result) =
                std::mem::replace(&mut self.scrub_state, ScanState::Idle)
        {
            match result {
                Ok(frame) => {
                    self.playback_error = None;
                    self.preview_frame = Some(frame);
                }
                Err(error) => self.playback_error = Some(error),
            }
        }
        self.dispatch_pending_scrub();
    }

    pub fn preview_texture(&mut self, context: &egui::Context) -> Option<(egui::TextureId, [usize; 2])> {
        if let Some(frame) = self.preview_frame.take() {
            let dims = [frame.width, frame.height];
            let image = egui::ColorImage::from_rgb(dims, &frame.rgb);
            if let Some(texture) = &mut self.preview_texture
                && self.preview_dimensions == Some(dims)
            {
                texture.set(image, egui::TextureOptions::LINEAR);
            } else {
                self.preview_texture = Some(context.load_texture(
                    "snip-preview",
                    image,
                    egui::TextureOptions::LINEAR,
                ));
                self.preview_dimensions = Some(dims);
            }
        }
        if let (Some(texture), Some(dims)) = (&self.preview_texture, self.preview_dimensions) {
            return Some((texture.id(), dims));
        }

        // Fall back to the nearest loaded filmstrip thumbnail until the high-res frame arrives.
        let nearest = self.thumbnails.iter_mut().min_by(|left, right| {
            (left.timestamp - self.playhead)
                .abs()
                .total_cmp(&(right.timestamp - self.playhead).abs())
        })?;
        let dims = [nearest.width, nearest.height];
        let id = nearest.texture(context)?;
        Some((id, dims))
    }

    pub fn thumbnail_textures(&mut self, context: &egui::Context) -> Vec<egui::TextureId> {
        self.thumbnails
            .iter_mut()
            .filter_map(|thumbnail| thumbnail.texture(context))
            .collect()
    }

    fn poll_filmstrip(&mut self) {
        let Some(worker) = self.filmstrip_worker.as_ref() else {
            return;
        };
        let mut finished = false;
        loop {
            match worker.receiver.try_recv() {
                Ok(FilmstripUpdate::Ready(metadata)) => {
                    self.metadata = Some(metadata);
                    self.trim_start = 0.0;
                    self.trim_end = metadata.duration;
                    self.playhead = 0.0;
                    self.pending_scrub = Some(0.0);
                }
                Ok(FilmstripUpdate::Thumbnail(thumbnail)) => {
                    self.thumbnails.push(thumbnail);
                }
                Ok(FilmstripUpdate::Done) => {
                    finished = true;
                    break;
                }
                Ok(FilmstripUpdate::Failed(error)) => {
                    if self.metadata.is_none() {
                        self.load_error = Some(error);
                    }
                    finished = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.metadata.is_none() && self.load_error.is_none() {
                        self.load_error = Some("Timeline loader ended unexpectedly.".to_owned());
                    }
                    finished = true;
                    break;
                }
            }
        }
        if finished {
            self.filmstrip_worker = None;
            self.filmstrip_loading = false;
        }
    }

    fn poll_playback(&mut self) {
        let Some(worker) = self.playback_worker.as_ref() else {
            return;
        };
        let mut stop_worker = false;
        let mut snap_to_end = false;
        loop {
            match worker.receiver.try_recv() {
                Ok(PlaybackUpdate::Frame(frame)) => {
                    self.playhead = frame.timestamp.clamp(self.trim_start, self.trim_end);
                    self.preview_frame = Some(frame);
                }
                Ok(PlaybackUpdate::Ended) => {
                    snap_to_end = true;
                    stop_worker = true;
                    break;
                }
                Ok(PlaybackUpdate::Failed(error)) => {
                    self.playback_error = Some(error);
                    stop_worker = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    stop_worker = true;
                    break;
                }
            }
        }
        if stop_worker {
            self.playback_worker = None;
            if snap_to_end {
                self.playhead = self.trim_end;
            }
        }
    }

    fn dispatch_pending_scrub(&mut self) {
        if self.is_playing() {
            return;
        }
        let Some(timestamp) = self.pending_scrub else {
            return;
        };
        let Some(metadata) = self.metadata else {
            return;
        };
        let Some(path) = self.source_path.clone() else {
            return;
        };
        if self.scrub_worker.is_some() {
            return;
        }
        if let Some(last) = self.last_scrub_dispatch
            && last.elapsed() < SCRUB_THROTTLE
        {
            return;
        }
        self.pending_scrub = None;
        self.last_scrub_dispatch = Some(Instant::now());
        let (width, height) =
            preview_dimensions(metadata.source_width, metadata.source_height, SCRUB_MAX_EDGE);
        let worker = ScanWorker::task(move |cancel| {
            extract_ppm_frame(&path, timestamp, width, height, cancel)
        });
        self.scrub_state = worker.initial_state();
        self.scrub_worker = Some(worker);
    }
}

/// Scale dimensions to fit within `max_edge` without upscaling, keeping even pixel bounds >= 2.
pub fn preview_dimensions(source_width: u32, source_height: u32, max_edge: u32) -> (u32, u32) {
    let long_edge = source_width.max(source_height).max(2);
    let max_edge = max_edge.max(2);
    let (width, height) = if long_edge <= max_edge {
        (source_width, source_height)
    } else {
        let scale = max_edge as f64 / long_edge as f64;
        (
            (source_width as f64 * scale).floor() as u32,
            (source_height as f64 * scale).floor() as u32,
        )
    };
    ((width & !1).max(2), (height & !1).max(2))
}

/// Compute `count` evenly spaced sample timestamps centered inside equal slices of `duration`.
pub fn filmstrip_timestamps(duration: f64, count: usize) -> Vec<f64> {
    if count == 0 || !duration.is_finite() || duration <= 0.0 {
        return Vec::new();
    }
    let max_time = (duration - 0.001).max(0.0);
    (0..count)
        .map(|index| (duration * (index as f64 + 0.5) / count as f64).clamp(0.0, max_time))
        .collect()
}

fn build_playback_command(
    path: &Path,
    start: f64,
    duration: f64,
    fps: f64,
    width: u32,
    height: u32,
) -> Command {
    let mut command = command_without_window("ffmpeg");
    command.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-ss",
        &format!("{start:.3}"),
    ]);
    command.arg("-i").arg(path);
    command.args([
        "-t",
        &format!("{duration:.3}"),
        "-map",
        "0:V:0",
        "-vf",
        &format!("fps={fps:.3},scale={width}:{height}:flags=fast_bilinear"),
        "-pix_fmt",
        "rgb24",
        "-f",
        "rawvideo",
        "pipe:1",
    ]);
    command
}

fn extract_ppm_frame(
    path: &Path,
    timestamp: f64,
    width: u32,
    height: u32,
    cancel: &CancellationToken,
) -> Result<DecodedFrame, String> {
    let scale_filter = format!("scale={width}:{height}:flags=fast_bilinear");
    let (decoded_width, decoded_height, rgb) =
        extract_ppm_frame_with_fallback(path, timestamp, &scale_filter, cancel)?;
    Ok(DecodedFrame {
        timestamp,
        width: decoded_width,
        height: decoded_height,
        rgb,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controllers::crop::build_ppm_frame_command;
    use crate::process::output_with_timeout;
    use crate::test_support::TestDirectory;

    #[test]
    fn preview_dimensions_preserves_aspect_ratio_and_even_bounds() {
        assert_eq!(preview_dimensions(1920, 1080, 960), (960, 540));
        assert_eq!(preview_dimensions(1920, 1080, 160), (160, 90));
        assert_eq!(preview_dimensions(640, 360, 960), (640, 360));
        assert_eq!(preview_dimensions(1080, 1920, 720), (404, 720));
        assert_eq!(preview_dimensions(1, 1, 160), (2, 2));
    }

    #[test]
    fn filmstrip_timestamps_cover_duration_evenly() {
        let times = filmstrip_timestamps(14.0, 14);
        assert_eq!(times.len(), 14);
        assert!((times[0] - 0.5).abs() < 0.001);
        assert!((times[13] - 13.5).abs() < 0.001);
        assert!(filmstrip_timestamps(0.0, 14).is_empty());
    }

    #[test]
    fn trim_bounds_enforce_minimum_duration_and_active_flag() {
        let mut controller = SnipController {
            source_path: Some(PathBuf::from("video.mkv")),
            metadata: Some(SnipMetadata {
                source_width: 1920,
                source_height: 1080,
                duration: 20.0,
                frame_rate: 24.0,
            }),
            trim_start: 0.0,
            trim_end: 20.0,
            ..Default::default()
        };
        assert!(!controller.has_active_trim());
        assert!(controller.clip_settings().is_none());

        controller.set_trim_start(5.0, false);
        controller.set_trim_end(15.0, false);
        assert!(controller.has_active_trim());
        let clip = controller.clip_settings().expect("active trim");
        assert!((clip.start_seconds - 5.0).abs() < 0.001);
        assert!((clip.duration_seconds - 10.0).abs() < 0.001);

        // Enforce minimum trim span when pushing handles past each other.
        controller.set_trim_start(19.0, false);
        assert!((controller.trim_end - controller.trim_start) >= MIN_TRIM_DURATION - 0.001);

        controller.reset_trim();
        assert!(!controller.has_active_trim());
        assert!(controller.clip_settings().is_none());
    }

    #[test]
    fn playback_and_scrub_commands_include_expected_ffmpeg_flags() {
        let source = Path::new("movie.mkv");
        let scrub =
            build_ppm_frame_command(source, 4.25, "scale=640:360:flags=fast_bilinear");
        let scrub_args: Vec<_> = scrub
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(scrub_args.windows(2).any(|w| w == ["-ss", "4.250"]));
        assert!(
            scrub_args
                .windows(2)
                .any(|w| w == ["-vf", "scale=640:360:flags=fast_bilinear"])
        );
        assert!(scrub_args.windows(2).any(|w| w == ["-vcodec", "ppm"]));

        let play = build_playback_command(source, 2.5, 8.0, 15.0, 640, 360);
        let play_args: Vec<_> = play
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(play_args.windows(2).any(|w| w == ["-ss", "2.500"]));
        assert!(play_args.windows(2).any(|w| w == ["-t", "8.000"]));
        assert!(
            play_args
                .windows(2)
                .any(|w| w == ["-vf", "fps=15.000,scale=640:360:flags=fast_bilinear"])
        );
        assert!(play_args.windows(2).any(|w| w == ["-pix_fmt", "rgb24"]));
        assert!(play_args.windows(2).any(|w| w == ["-f", "rawvideo"]));
    }

    #[test]
    #[ignore = "requires locally installed FFmpeg"]
    fn extracts_filmstrip_scrub_and_playback_frames() {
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
            "testsrc2=size=320x180:rate=15",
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

        let mut controller = SnipController::default();
        controller.sync_source(Some(source.clone()));
        controller.enter();

        let deadline = Instant::now() + Duration::from_secs(20);
        while (controller.is_loading() || controller.thumbnails.len() < FILMSTRIP_COUNT)
            && Instant::now() < deadline
        {
            controller.poll();
            thread::sleep(Duration::from_millis(20));
        }
        assert!(controller.load_error.is_none(), "{:?}", controller.load_error);
        let metadata = controller.metadata.expect("snip metadata");
        assert_eq!((metadata.source_width, metadata.source_height), (320, 180));
        assert!(metadata.duration >= 1.8);
        assert_eq!(controller.thumbnails.len(), FILMSTRIP_COUNT);

        // Scrub to midpoint and verify decoded frame arrives.
        controller.seek(1.0, true);
        let scrub_deadline = Instant::now() + Duration::from_secs(10);
        while controller.preview_frame.is_none() && Instant::now() < scrub_deadline {
            controller.poll();
            thread::sleep(Duration::from_millis(20));
        }
        let scrubbed = controller.preview_frame.take().expect("scrubbed frame");
        assert_eq!((scrubbed.width, scrubbed.height), (320, 180));

        // Start playback from 0.2s and confirm streaming frames arrive, then drop cleanly.
        controller.seek(0.2, false);
        controller.toggle_playback();
        assert!(controller.is_playing());
        let play_deadline = Instant::now() + Duration::from_secs(10);
        while controller.preview_frame.is_none() && Instant::now() < play_deadline {
            controller.poll();
            thread::sleep(Duration::from_millis(20));
        }
        assert!(controller.preview_frame.is_some());
        controller.pause();
        assert!(!controller.is_playing());
    }
}
